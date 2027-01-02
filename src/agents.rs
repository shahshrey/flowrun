//! Agent providers, step prompts and the contained process runner.
//!
//! Providers: claude (Claude Code CLI, prompt on stdin, JSON result, session ids),
//! codex (OpenAI Codex CLI, prompt on stdin, JSONL thread_id, exec/resume),
//! copilot (GitHub Copilot CLI, prompt as argument or via a file behind a .cmd shim),
//! command (any argv, prompt on stdin).
//! Every child runs in its own kill-on-close Job Object (Windows), created CREATE_SUSPENDED,
//! assigned, then resumed; fail closed (ContainmentError) unless FLOW_ALLOW_UNCONTAINED=1.
use crate::err::{Error, R};
use crate::leftover::{Record, TOKEN};
use crate::pyfmt::{self, head, read_text_lossy, repr, tail, tail_bytes, with_suffix};
use serde_json::Value as J;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const PROVIDERS: &[&str] = &["claude", "codex", "copilot", "command"];
pub const MAX_ARG_PROMPT: usize = 24_000;
pub const KILL_WAIT: f64 = 10.0;

/// Only the Claude CLI tells what a call cost.
pub fn reports_cost(provider: &str) -> bool {
    provider == "claude"
}

/// Validate that a provider name is supported.
pub fn check_provider_policy(provider: &str, _environ: Option<&HashMap<String, String>>) -> R<()> {
    if !PROVIDERS.contains(&provider) {
        return Err(Error::Policy(format!(
            "unknown provider {}; choose from {}",
            repr(provider),
            PROVIDERS.join(", ")
        )));
    }
    Ok(())
}

pub fn check_context(v: &str, w: &str) -> R<()> {
    if v != "default" && v != "long" {
        return Err(Error::Flow(format!("{w}: context must be default or long, got {}", repr(v))));
    }
    Ok(())
}

/// Codex takes a token count and lowers it to the model's own maximum.
const CODEX_LONG_CONTEXT: i64 = 9_000_000;

#[derive(Debug, Clone)]
pub struct AgentSpec {
    pub name: String,
    pub provider: String,
    /// What agents.toml says about this agent itself, before any override.
    pub own_provider: String,
    pub own_model: String,
    pub own_effort: String,
    pub own_context: String,
    pub role: String,
    pub model: String,
    pub effort: String,
    /// "" (the CLI decides), "default" or "long".
    pub context: String,
    pub max_parallel: i64,
    pub timeout: f64,
    pub max_budget_usd: f64,
    pub command: Vec<String>,
    pub extra_args: Vec<String>,
}

impl AgentSpec {
    #[allow(dead_code)]
    pub fn new(name: &str, provider: &str, role: &str) -> AgentSpec {
        AgentSpec {
            name: name.into(),
            provider: provider.into(),
            own_provider: provider.into(),
            own_model: String::new(),
            own_effort: String::new(),
            own_context: String::new(),
            role: role.into(),
            model: String::new(),
            effort: String::new(),
            context: String::new(),
            max_parallel: 2,
            timeout: 3600.0,
            max_budget_usd: 0.0,
            command: vec![],
            extra_args: vec![],
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgentResult {
    pub rc: i64,
    pub session_id: Option<String>,
    pub cost_usd: J,
    pub timed_out: bool,
    #[allow(dead_code)]
    pub log_path: PathBuf,
    pub summary: String,
}

fn tget<'a>(t: &'a toml::Table, k: &str) -> Option<&'a toml::Value> {
    t.get(k)
}

fn tnum(v: Option<&toml::Value>, default: f64) -> R<f64> {
    match v {
        None => Ok(default),
        Some(toml::Value::Integer(i)) => Ok(*i as f64),
        Some(toml::Value::Float(f)) => Ok(*f),
        Some(toml::Value::Boolean(b)) => Ok(*b as i64 as f64),
        Some(toml::Value::String(s)) => s.trim().parse().map_err(|_| Error::Other(format!("could not convert string to float: {}", repr(s)))),
        Some(o) => Err(Error::Other(format!("float() argument must be a string or a real number, not {}", crate::flow::trepr(o)))),
    }
}

fn truthy(v: Option<&toml::Value>) -> bool {
    match v {
        None => false,
        Some(toml::Value::String(s)) => !s.is_empty(),
        Some(toml::Value::Integer(i)) => *i != 0,
        Some(toml::Value::Float(f)) => *f != 0.0,
        Some(toml::Value::Boolean(b)) => *b,
        Some(toml::Value::Array(a)) => !a.is_empty(),
        Some(toml::Value::Table(t)) => !t.is_empty(),
        Some(_) => true,
    }
}

fn str_list(v: Option<&toml::Value>) -> Vec<String> {
    match v {
        Some(toml::Value::Array(a)) => a.iter().map(crate::flow::tstr).collect(),
        Some(x) if truthy(Some(x)) => vec![crate::flow::tstr(x)],
        _ => vec![],
    }
}

const AGENT_KEYS: &[&str] = &["provider", "model", "effort", "context", "max_parallel", "timeout_s", "max_budget_usd", "command"];

/// A misspelled section or key in agents.toml is an error, as it is in a flow.
fn check_keys(cfg: &toml::Table) -> R<()> {
    use crate::flow::{as_table, keys};
    keys("agents.toml", cfg, &["default", "agents", "providers", "decisions"])?;
    if let Some(d) = cfg.get("default") {
        keys("agents.toml [default]", as_table("agents.toml [default]", d)?, AGENT_KEYS)?;
    }
    for (section, allowed) in [("agents", AGENT_KEYS), ("providers", &["model", "effort", "context", "args"][..])] {
        let Some(all) = cfg.get(section) else { continue };
        let w = format!("agents.toml [{section}]");
        let all = as_table(&w, all)?;
        if section == "providers" {
            keys(&w, all, PROVIDERS)?;
        }
        for (name, t) in all {
            let w = format!("agents.toml [{section}.{name}]");
            keys(&w, as_table(&w, t)?, allowed)?;
        }
    }
    Ok(())
}

/// <agents dir>/agents.toml + <name>.md role prompts -> specs (in file order).
pub fn load_agents(agents_dir: &Path, provider_override: Option<&str>, command_override: Option<&[String]>) -> R<Vec<AgentSpec>> {
    let cfg_path = agents_dir.join("agents.toml");
    let text = std::fs::read_to_string(&cfg_path)
        .map_err(|e| Error::Other(format!("{}: {}", py_oserror(&e), repr(&pyfmt::pstr(&cfg_path)))))?;
    let cfg: toml::Table = toml::from_str(&text).map_err(|e| Error::Other(format!("{}: {}", cfg_path.display(), e.to_string().trim_end())))?;
    check_keys(&cfg)?;
    let empty = toml::Table::new();
    let default = cfg.get("default").and_then(|v| v.as_table()).unwrap_or(&empty);
    let providers = cfg.get("providers").and_then(|v| v.as_table()).unwrap_or(&empty);
    let mut out = vec![];
    if let Some(agents) = cfg.get("agents").and_then(|v| v.as_table()) {
        for (name, spec) in agents {
            let mut merged = default.clone();
            if let Some(t) = spec.as_table() {
                for (k, v) in t {
                    merged.insert(k.clone(), v.clone());
                }
            }
            let role_file = agents_dir.join(format!("{name}.md"));
            if !role_file.exists() {
                return Err(Error::Other(format!("agent {name}: role prompt {} missing", role_file.display())));
            }
            let own_provider = tget(&merged, "provider").map(crate::flow::tstr).unwrap_or_else(|| "claude".into());
            let own = |k: &str| merged.get(k).filter(|v| truthy(Some(*v))).map(crate::flow::tstr).unwrap_or_default();
            let role = std::fs::read(&role_file)?;
            let role = String::from_utf8(role).map_err(|e| Error::Other(format!("{}: {e}", role_file.display())))?;
            let budget = if truthy(merged.get("max_budget_usd")) { tnum(merged.get("max_budget_usd"), 0.0)? } else { 0.0 };
            let max_parallel = tnum(merged.get("max_parallel"), 2.0)? as i64;
            if max_parallel < 1 {
                return Err(Error::Other(format!("agent {name}: max_parallel must be at least 1, got {max_parallel}")));
            }
            let own_context = own("context");
            if !own_context.is_empty() {
                check_context(&own_context, &format!("agent {name}"))?;
            }
            let spec = AgentSpec {
                name: name.clone(),
                provider: String::new(),
                own_provider,
                own_model: own("model"),
                own_effort: own("effort"),
                own_context,
                role: pyfmt::universal_newlines(role),
                model: String::new(),
                effort: String::new(),
                context: String::new(),
                max_parallel,
                timeout: tnum(merged.get("timeout_s"), 3600.0)?,
                max_budget_usd: budget,
                command: match command_override {
                    Some(c) if !c.is_empty() => c.to_vec(),
                    _ => str_list(merged.get("command")),
                },
                extra_args: vec![],
            };
            let spec = for_step(&spec, &Default::default(), None, provider_override.filter(|s| !s.is_empty()), providers);
            check_provider_policy(&spec.provider, None)?; // fail before any run row exists
            out.push(spec);
        }
    }
    Ok(out)
}

pub const PROTOCOL: &str = "## How this step works (flowrun)
- You are running ONE step of an automated flow. Do exactly that step and nothing else.
- These environment variables are already set in every shell you open:
  FLOW_HOME (project root), RUN_DIR (this run's directory), RUN_JSON ($RUN_DIR/run.json),
  PY (the Python to use for every script), FLOWRUN (the flowrun binary, records the result).
  Shell variables you set do not persist between tool calls; the variables above always exist.
- Shell: bash (git-bash on Windows). Quote paths: \"$RUN_DIR/...\". Run Python as \"$PY\" -X utf8 -I <script>.
- When you finish, record the result as your LAST action, in its own command:
    \"$FLOWRUN\" done pass
    \"$FLOWRUN\" done retry <short_reason>   (network, rate limit, tool timeout)
    \"$FLOWRUN\" done fail <short_reason>    (bad input, missing resource: retrying cannot help)
  Never record pass for a failed step. A check script runs after pass and decides if the step
  really passed; if it fails you get this step again with its output. Fix only what it names.
- Never publish, send or deploy anything unless the step itself says to. Never print secrets,
  cookies or tokens.
- You decide which files the step needs. Do not make unrelated changes.
- Never run wide filesystem searches (find /, find ~, a whole drive); use the paths the step gives.
";

/// The agent as one step runs it. The CLI is `forced` (--provider, FLOW_PROVIDER), else the step's,
/// else the project's (flowrun.toml), else the agent's own. A model or effort counts only for the CLI
/// it was written for; `context` means the same for every CLI.
pub fn for_step(spec: &AgentSpec, cli: &crate::flow::Cli, project: Option<&str>, forced: Option<&str>, providers: &toml::Table) -> AgentSpec {
    let planned = cli.provider.as_deref().or(project).unwrap_or(&spec.own_provider);
    let provider = forced.unwrap_or(planned);
    let section = providers.get(provider).and_then(|v| v.as_table());
    let from = |k: &str| section.and_then(|t| t.get(k)).filter(|v| truthy(Some(*v))).map(crate::flow::tstr).unwrap_or_default();
    let pick = |step: &Option<String>, own: &str, k: &str| match step {
        Some(v) if provider == planned => v.clone(),
        _ if provider == spec.own_provider && !own.is_empty() => own.to_string(),
        _ => from(k),
    };
    let mut out = spec.clone();
    out.provider = provider.to_string();
    out.model = pick(&cli.model, &spec.own_model, "model");
    out.effort = pick(&cli.effort, &spec.own_effort, "effort");
    out.context = match &cli.context {
        Some(c) => c.clone(),
        None if !spec.own_context.is_empty() => spec.own_context.clone(),
        None => from("context"),
    };
    out.extra_args = str_list(section.and_then(|t| t.get("args")));
    out
}

/// agents.toml `[providers]`, for steps that choose their own CLI.
pub fn load_providers(agents_dir: &Path) -> R<toml::Table> {
    let p = agents_dir.join("agents.toml");
    let cfg: toml::Table = toml::from_str(&std::fs::read_to_string(&p)?).map_err(|e| Error::Other(format!("{}: {e}", p.display())))?;
    let all = cfg.get("providers").and_then(|v| v.as_table()).cloned().unwrap_or_default();
    for (name, t) in &all {
        if let Some(c) = t.get("context") {
            check_context(&crate::flow::tstr(c), &format!("agents.toml [providers.{name}]"))?;
        }
    }
    Ok(all)
}

/// agents.toml `[decisions]`: who answers decision questions. `--provider` does not change it.
#[derive(Debug, Clone)]
pub struct Decider {
    pub provider: String,
    pub model: String,
    pub command: Vec<String>,
}

pub fn load_decider(agents_dir: &Path) -> R<Decider> {
    let p = agents_dir.join("agents.toml");
    let cfg: toml::Table = toml::from_str(&std::fs::read_to_string(&p)?).map_err(|e| Error::Other(format!("{}: {e}", p.display())))?;
    let empty = toml::Table::new();
    let t = match cfg.get("decisions") {
        None => &empty,
        Some(v) => v.as_table().ok_or_else(|| Error::Other("agents.toml: decisions must be a table".into()))?,
    };
    if let Some(k) = t.keys().find(|k| !["provider", "model", "command"].contains(&k.as_str())) {
        return Err(Error::Other(format!("agents.toml [decisions]: unknown key {}; allowed command, model, provider", repr(k))));
    }
    let text = |k: &str| t.get(k).map(crate::flow::tstr).unwrap_or_default();
    let provider = if text("provider").is_empty() { "copilot".into() } else { text("provider") };
    let d = Decider { provider, model: text("model"), command: str_list(t.get("command")) };
    match d.provider.as_str() {
        "copilot" if d.command.is_empty() => Ok(d),
        "command" if !d.command.is_empty() && d.model.is_empty() => Ok(d),
        "copilot" => Err(Error::Other("agents.toml [decisions]: command needs provider = \"command\"".into())),
        "command" => Err(Error::Other("agents.toml [decisions]: provider = \"command\" needs command = [...] and no model".into())),
        o => Err(Error::Other(format!("agents.toml [decisions]: provider must be copilot or command, got {}", repr(o)))),
    }
}

/// (argv, stdin) for one question. A command gets {question, choices, input} as JSON.
pub fn decision_command(d: &Decider, question: &str, choices: &[String], input: &str) -> (Vec<String>, String) {
    let question = &question.split_whitespace().collect::<Vec<_>>().join(" "); // an inserted output may have line breaks
    if d.provider == "command" {
        return (d.command.clone(), serde_json::json!({"question": question, "choices": choices, "input": input}).to_string());
    }
    let kind = if choices.is_empty() { "boolean" } else { "choice" };
    let mut cmd: Vec<String> = ["copilot", "-p", question.as_str(), "--decision", kind, "--output-format", "json", "--no-auto-update"].iter().map(|s| s.to_string()).collect();
    for c in choices {
        cmd.extend(["--choice".into(), c.clone()]);
    }
    if !d.model.is_empty() {
        cmd.extend(["--model".into(), d.model.clone()]);
    }
    (cmd, input.to_string())
}

/// {"value": ..., "probability": ...} (or Copilot's decision.result line) -> (value, probability).
/// For yes/no the probability is that of yes; for a choice, that of the chosen one.
pub fn parse_decision(stdout: &str, choices: &[String]) -> Result<(J, f64), String> {
    let d = std::iter::once(stdout).chain(stdout.lines().rev())
        .find_map(|l| serde_json::from_str::<J>(l).ok().filter(|v| v.get("value").is_some() || v.get("answer").is_some_and(J::is_object)))
        .ok_or("it printed no JSON answer")?;
    let a = d.get("answer").filter(|a| a.is_object()).unwrap_or(&d);
    let value = a.get("value").cloned().unwrap_or(J::Null);
    let known = if choices.is_empty() { value.is_boolean() } else { value.as_str().is_some_and(|v| choices.iter().any(|c| c == v)) };
    if !known {
        return Err(format!("unexpected answer {value}"));
    }
    let of = |v: &J| a.get("probabilities")?.as_array()?.iter().find(|p| p.get("value") == Some(v))?.get("probability")?.as_f64();
    let listed = || if choices.is_empty() { of(&J::Bool(true)).or_else(|| Some(1.0 - of(&J::Bool(false))?)) } else { of(&value) };
    match listed().or_else(|| a.get("probability")?.as_f64()) {
        Some(p) if (0.0..=1.0).contains(&p) => Ok((value, p)),
        _ => Err("the answer has no probability from 0 to 1".into()),
    }
}

const BASH: &str = "- Shell: bash (git-bash on Windows). Quote paths: \"$RUN_DIR/...\". Run Python as \"$PY\" -X utf8 -I <script>.\n";
const POWERSHELL: &str = "- Shell: PowerShell. Where the step says $NAME, write $env:NAME ($NAME alone is empty), for example \"$env:RUN_DIR/out.txt\".
  A program in a variable needs & in front. Run Python as & $env:PY -X utf8 -I <script>.
  A curly apostrophe (’) ends a '...' string like a normal one: put text with any apostrophe in \"...\".
  Exit code 1 without output means a syntax error: nothing ran, so fix the command and run it again.\n";

/// Sent once, in the same conversation, to an agent that ended without recording a result.
const REMINDER: &str = "You ended without recording a result. Your last command probably failed, and then nothing in it ran.
First check that your work is really there (for example, read the file you had to write) and redo what is missing.
Then run this as your last action, in its own command:
    \"$FLOWRUN\" done pass
If the step did not succeed, use one of these instead:
    \"$FLOWRUN\" done retry <short_reason>
    \"$FLOWRUN\" done fail <short_reason>
";

/// Our instructions are written for bash. Codex and Copilot run PowerShell on Windows, where
/// `"$FLOWRUN" done pass` is a syntax error and `"$RUN_DIR/x"` means `/x`.
fn for_shell(text: String, provider: &str, windows: bool) -> String {
    if !windows || !matches!(provider, "codex" | "copilot") {
        return text;
    }
    text.replace(BASH, POWERSHELL).replace("\"$FLOWRUN\" done", "& $env:FLOWRUN done").replace("\"$FLOW_OUTPUTS\"", "\"$env:FLOW_OUTPUTS\"")
}

pub fn reminder(spec: &AgentSpec) -> String {
    for_shell(REMINDER.to_string(), &spec.provider, cfg!(windows))
}

/// Python str.strip() (whitespace).
pub fn pystrip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// `protocol`: flowrun.toml protocol_file text, replacing the generic PROTOCOL block.
pub fn build_prompt(spec: &AgentSpec, title: &str, prompt: &str, feedback: &str, attempt: i64, continuing: bool,
                    protocol: Option<&str>) -> String {
    let mut parts: Vec<String> = vec![];
    if !continuing {
        parts.push(pystrip(&spec.role).to_string());
        parts.push(protocol.unwrap_or(PROTOCOL).to_string());
    } else {
        parts.push("Next step of the same flow, same rules as before (record the result with \"$FLOWRUN\" done pass|retry|fail ... as your last action).".into());
    }
    parts.push(format!("## Step: {title}{}", if attempt > 1 { format!(" (attempt {attempt})") } else { String::new() }));
    parts.push(pystrip(prompt).to_string());
    if !feedback.is_empty() {
        parts.push(format!("## The check failed on the previous attempt. Fix exactly this:\n{}", tail(pystrip(feedback), 6000)));
    }
    for_shell(parts.join("\n\n") + "\n", &spec.provider, cfg!(windows))
}

// ---------------------------------------------------------------- exe resolution
pub fn is_shim(exe: &str) -> bool {
    cfg!(windows) && {
        let l = exe.to_lowercase();
        l.ends_with(".cmd") || l.ends_with(".bat")
    }
}

fn access_ok(p: &Path) -> bool {
    match std::fs::metadata(p) {
        Ok(m) if !m.is_dir() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                m.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                true
            }
        }
        _ => false,
    }
}

static WHICH_CACHE: Mutex<Option<HashMap<(String, String), String>>> = Mutex::new(None);

/// shutil.which(name, path=path) (Python 3.12+ semantics on Windows: cwd first, PATHEXT).
pub fn which(name: &str, path: Option<&str>) -> Option<String> {
    let has_dir = name.contains('/') || (cfg!(windows) && (name.contains('\\') || name.contains(':')));
    if has_dir {
        return access_ok(Path::new(name)).then(|| name.to_string());
    }
    let key = (name.to_string(), path.unwrap_or("").to_string());
    if let Some(hit) = WHICH_CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&key)).cloned() {
        if access_ok(Path::new(&hit)) {
            return Some(hit);
        }
    }
    let path_s = match path {
        Some(p) => p.to_string(),
        None => std::env::var("PATH").unwrap_or_default(),
    };
    let sep = if cfg!(windows) { ';' } else { ':' };
    let mut dirs: Vec<String> = path_s.split(sep).filter(|d| !d.is_empty()).map(|d| d.to_string()).collect();
    let mut files = vec![name.to_string()];
    if cfg!(windows) {
        if std::env::var_os("NoDefaultCurrentDirectoryInExePath").is_none() {
            dirs.insert(0, ".".into());
        }
        let pathext = std::env::var("PATHEXT").ok().filter(|s| !s.is_empty())
            .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD;.VBS;.JS;.WS;.MSC".into());
        let exts: Vec<&str> = pathext.split(';').filter(|e| !e.is_empty()).collect();
        let up = name.to_uppercase();
        files = exts.iter().map(|e| format!("{name}{e}")).collect();
        if exts.iter().any(|e| up.ends_with(&e.to_uppercase())) {
            files.insert(0, name.to_string());
        }
    }
    let mut seen = std::collections::HashSet::new();
    for d in dirs {
        let norm = if cfg!(windows) { d.to_lowercase() } else { d.clone() };
        if !seen.insert(norm) {
            continue;
        }
        for f in &files {
            let p = Path::new(&d).join(f);
            if access_ok(&p) {
                let s = pyfmt::pstr(&p);
                WHICH_CACHE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(key, s.clone());
                return Some(s);
            }
        }
    }
    None
}

/// Full path of an executable; an npm .cmd shim resolves to the native .exe it launches when that
/// .exe IS the CLI (same stem). Never to node.exe.
pub fn resolve_exe(name: &str, path: Option<&str>) -> String {
    let exe = which(name, path).unwrap_or_else(|| name.to_string());
    if is_shim(&exe) {
        let text = match std::fs::read(&exe) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(_) => return exe,
        };
        let p = Path::new(&exe);
        let want = p.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
        for cap in shim_targets(&text) {
            let real = p.parent().unwrap_or(Path::new("")).join(&cap);
            let stem = real.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
            if stem == want && real.exists() {
                return pyfmt::pstr(&real);
            }
        }
    }
    exe
}

/// re.finditer(r'"%(?:dp0|~dp0)%\\?([^"%]+\.exe)"', text, re.I) group 1
fn shim_targets(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut out = vec![];
    let mut i = 0;
    while let Some(off) = lower[i..].find("\"%") {
        let at = i + off + 2;
        i = at;
        let rest = &lower[at..];
        let skip = if rest.starts_with("dp0%") {
            4
        } else if rest.starts_with("~dp0%") {
            5
        } else {
            continue;
        };
        let mut s = at + skip;
        if lower[s..].starts_with('\\') {
            s += 1;
        }
        let end = lower[s..].find(['"', '%']).map(|e| s + e);
        if let Some(e) = end {
            if lower.as_bytes()[e] == b'"' && e > s + 4 && lower[s..e].ends_with(".exe") {
                out.push(text[s..e].to_string());
            }
        }
    }
    out
}

// ---------------------------------------------------------------- programs that are missing
fn env_path(env: &[(String, String)]) -> Option<&str> {
    env.iter().find(|(k, _)| if cfg!(windows) { k.eq_ignore_ascii_case("PATH") } else { k == "PATH" }).map(|(_, v)| v.as_str())
}

/// How to install an agent CLI, as its maker documents it.
fn install_command(tool: &str) -> &'static str {
    match (tool, cfg!(windows)) {
        ("claude", false) => "curl -fsSL https://claude.ai/install.sh | bash",
        ("claude", true) => "winget install Anthropic.ClaudeCode",
        ("codex", false) => "curl -fsSL https://chatgpt.com/codex/install.sh | sh",
        ("codex", true) => "powershell -ExecutionPolicy ByPass -c \"irm https://chatgpt.com/codex/install.ps1 | iex\"",
        (_, false) => "curl -fsSL https://gh.io/copilot-install | bash",
        (_, true) => "winget install GitHub.Copilot",
    }
}

fn not_found(program: &str) -> String {
    let has_dir = program.contains('/') || (cfg!(windows) && program.contains('\\'));
    format!("{program} {}", if has_dir { "does not exist" } else { "is not installed or not on PATH" })
}

/// What to do when the program of this agent is not there. The command to copy comes last.
fn agent_missing(spec: &AgentSpec, program: &str) -> String {
    let others: Vec<String> = PROVIDERS.iter().filter(|p| **p != spec.provider && **p != "command").map(|p| format!("--provider {p}")).collect();
    let others = others.join(" or ");
    if spec.provider == "command" {
        return format!("{}. Install it, or correct the command of agent {}. Have another tool? Add {others}", not_found(program), spec.name);
    }
    format!("{}. Have another tool? Add {others}. To install {program}: {}", not_found(program), install_command(program))
}

/// The same for a decision model, which `--provider` does not change.
pub fn decider_missing(d: &Decider, program: &str) -> String {
    if d.provider == "command" {
        return format!("{}. Install it, or correct the command in agents.toml [decisions]", not_found(program));
    }
    format!("{}. Questions to a decision model need it, or a command of your own in agents.toml [decisions]. To install {program}: {}",
            not_found(program), install_command(program))
}

/// Why this agent cannot start, if its program is certainly missing. In doubt None: then starting it tells.
pub fn missing_tool(spec: &AgentSpec, env: &[(String, String)]) -> Option<String> {
    let program = if spec.provider == "command" { spec.command.first()? } else { &spec.provider };
    let path = env_path(env)?; // without one, the system has a default
    let mut dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
    if cfg!(windows) {
        // it also looks on flowrun's own PATH and next to flowrun.exe
        dirs.extend(std::env::split_paths(&std::env::var_os("PATH")?));
        dirs.push(std::env::current_exe().ok()?.parent()?.to_path_buf());
    }
    dirs.retain(|d| !d.as_os_str().is_empty());
    // a relative folder starts where the agent runs; a file that cannot be run has an error of its own
    let in_doubt = |d: &PathBuf| !d.is_absolute() || d.join(program).exists() || (cfg!(windows) && d.join(format!("{program}.exe")).exists());
    let found = which(program, Some(path)).is_some() || dirs.iter().any(in_doubt);
    (!found).then(|| agent_missing(spec, program))
}

fn spawn_error(e: &std::io::Error) -> Error {
    match e.kind() {
        std::io::ErrorKind::NotFound => Error::Missing(py_oserror(e)),
        _ => Error::Other(py_oserror(e)),
    }
}

// ---------------------------------------------------------------- process runner
/// Python's OSError str for an io::Error: "[WinError N] Message" / "[Errno N] message".
pub fn py_oserror(e: &std::io::Error) -> String {
    let full = e.to_string();
    let msg = match full.rfind(" (os error ") {
        Some(i) => full[..i].to_string(),
        None => full,
    };
    match e.raw_os_error() {
        Some(c) if cfg!(windows) => format!("[WinError {c}] {msg}"),
        Some(c) => format!("[Errno {c}] {msg}"),
        None => msg,
    }
}

#[allow(dead_code)]
pub fn allow_uncontained() -> bool {
    std::env::var("FLOW_ALLOW_UNCONTAINED").map(|v| v.trim() == "1").unwrap_or(false)
}

pub struct Proc {
    pub child: Child,
    #[cfg(windows)]
    pub job: Option<crate::sys::Job>,
    #[cfg(not(windows))]
    pub job: Option<()>,
}

fn exit_code(st: ExitStatus) -> i64 {
    #[cfg(windows)]
    {
        st.code().map(|c| c as u32 as i64).unwrap_or(-1)
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        st.code().map(|c| c as i64).or(st.signal().map(|s| -(s as i64))).unwrap_or(-1)
    }
}

/// Wait up to `secs` for the child; Some(rc) once it exited.
pub fn wait_timeout(child: &mut Child, secs: f64) -> Option<i64> {
    if let Ok(Some(st)) = child.try_wait() {
        return Some(exit_code(st));
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let ms = if secs <= 0.0 { 0 } else { ((secs * 1000.0).ceil() as u64).min(0xFFFF_FFFE) as u32 };
        crate::sys::wait_handle(child.as_raw_handle() as crate::sys::Handle, ms);
        child.try_wait().ok().flatten().map(exit_code)
    }
    #[cfg(not(windows))]
    {
        let end = Instant::now() + Duration::from_secs_f64(secs.max(0.0));
        let mut sleep_ms = 5u64;
        loop {
            if let Ok(Some(st)) = child.try_wait() {
                return Some(exit_code(st));
            }
            if Instant::now() >= end {
                return None;
            }
            std::thread::sleep(Duration::from_millis(sleep_ms));
            sleep_ms = (sleep_ms * 2).min(25);
        }
    }
}

/// Kill proc and its children, bounded: TerminateJobObject/taskkill on Windows; SIGTERM then SIGKILL to -pgid on Unix.
pub fn kill_tree(p: &mut Proc) {
    #[cfg(windows)]
    {
        if p.job.is_none() && matches!(p.child.try_wait(), Ok(Some(_))) {
            return;
        }
        if let Some(j) = &p.job {
            j.terminate();
            if wait_timeout(&mut p.child, 2.0).is_some() {
                return;
            }
        }
        if let Ok(mut tk) = Command::new("taskkill").args(["/F", "/T", "/PID", &p.child.id().to_string()])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
        {
            if wait_timeout(&mut tk, 15.0).is_none() {
                let _ = tk.kill();
                let _ = tk.wait();
            }
        }
    }
    #[cfg(unix)]
    {
        use crate::sys::killpg;
        let pgid = p.child.id();
        killpg(pgid, 15); // SIGTERM first for graceful shutdown
        if wait_timeout(&mut p.child, 1.0).is_none() {
            killpg(pgid, 9); // SIGKILL whole process group
        } else {
            // Reap any remaining grandchildren in the process group
            killpg(pgid, 9);
            return;
        }
    }
    if wait_timeout(&mut p.child, KILL_WAIT).is_some() {
        return;
    }
    let _ = p.child.kill();
}

/// Spawn with the whole process tree contained (Windows Job Object; POSIX: own process group).
/// The process is in `rec` before it runs: see leftover.rs.
pub fn popen_contained(mut cmd: Command, rec: &Record) -> R<Proc> {
    #[cfg(windows)]
    {
        use crate::sys::{win, Job};
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;
        let job = match Job::kill_on_close() {
            Ok(j) => Some(j),
            Err(err) => {
                if !allow_uncontained() {
                    return Err(Error::Containment(format!(
                        "process containment failed: cannot create a kill-on-close Job Object (winerror {err}); set FLOW_ALLOW_UNCONTAINED=1 to override")));
                }
                None
            }
        };
        cmd.creation_flags(win::CREATE_NEW_PROCESS_GROUP | win::CREATE_SUSPENDED);
        let mut child = cmd.spawn().map_err(|e| spawn_error(&e))?;
        let h = child.as_raw_handle() as crate::sys::Handle;
        let mut job = job;
        if let Some(j) = &job {
            if let Err(err) = j.assign(h) {
                job = None; // closes the handle
                if !allow_uncontained() {
                    // Still suspended: it never ran. Terminate it and fail closed.
                    let _ = child.kill();
                    let _ = wait_timeout(&mut child, KILL_WAIT);
                    return Err(Error::Containment(format!(
                        "process containment failed: AssignProcessToJobObject failed (winerror {err}); the child was terminated before it ran; set FLOW_ALLOW_UNCONTAINED=1 to override")));
                }
            }
        }
        if let Err(e) = rec.line(&format!("{}\n{}", child.id(), crate::sys::start_of(h))) {
            let _ = child.kill(); // still suspended: it never ran
            return Err(e.into());
        }
        if !crate::sys::resume_process(h) {
            match &job {
                Some(j) => {
                    j.terminate();
                }
                None => {
                    let _ = child.kill();
                }
            }
        }
        Ok(Proc { child, job })
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        let f = rec.handle()?;
        // SAFETY: between fork and exec, this only calls getpid and write
        unsafe {
            cmd.pre_exec(move || writeln!(&f, "{}", std::process::id()));
        }
        let child = cmd.spawn().map_err(|e| spawn_error(&e))?;
        let _ = rec.line(&crate::sys::start_time(child.id())); // without it, the token still proves the process
        Ok(Proc { child, job: None })
    }
}

pub struct ProcResult {
    pub rc: i64,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

fn append(log: &Path, data: &[u8]) {
    if let Ok(mut f) = OpenOptions::new().append(true).create(true).open(log) {
        let _ = f.write_all(data);
    }
}

/// A temp file holding the prompt, deleted when the last handle closes (stdin is a FILE, never a
/// pipe: a child that does not read stdin can never block the timeout / abort loop).
fn stdin_file(text: &str) -> R<File> {
    let dir = std::env::temp_dir();
    let p = dir.join(format!("flowrun-stdin-{:016x}.tmp", pyfmt::rand_u64()));
    let mut o = OpenOptions::new();
    o.read(true).write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        o.share_mode(7).custom_flags(0x0400_0000 /* DELETE_ON_CLOSE */).attributes(0x100 /* TEMPORARY */);
    }
    let mut f = o.open(&p)?;
    #[cfg(unix)]
    let _ = std::fs::remove_file(&p);
    f.write_all(text.as_bytes())?;
    f.flush()?;
    f.seek(SeekFrom::Start(0))?;
    Ok(f)
}

/// Run cmd; returns (rc, stdout, stderr, timed_out). Both streams are kept in log_path. The whole
/// process tree is killed on timeout or when abort_check() turns true. Error::Containment when
/// the Windows Job Object cannot be established (nothing ran).
pub fn run_process(cmd: &[String], stdin_text: Option<&str>, env: &[(String, String)], cwd: &Path, timeout: f64,
                   log_path: &Path, abort_check: Option<&dyn Fn() -> bool>) -> R<ProcResult> {
    if let Some(p) = log_path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let joined = cmd.join(" ");
    if abort_check.is_some_and(|f| f()) {
        append(log_path, format!("\n=== {} not started (abort requested): {}\n", pyfmt::ymd_hms(pyfmt::now()), head(&joined, 500)).as_bytes());
        return Ok(ProcResult { rc: -1, stdout: String::new(), stderr: "not started: abort requested".into(), timed_out: false });
    }
    let exe = resolve_exe(&cmd[0], env_path(env));
    let out_path = with_suffix(log_path, ".out");
    let err_path = with_suffix(log_path, ".err");
    let stdin = match stdin_text {
        Some(t) => Some(stdin_file(t)?),
        None => None,
    };
    append(log_path, format!("\n=== {} $ {}\n", pyfmt::ymd_hms(pyfmt::now()), head(&joined, 500)).as_bytes());
    let result = (|| -> R<ProcResult> {
        let out = File::create(&out_path)?;
        let err = File::create(&err_path)?;
        let var = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
        let check = if var("FLOW_ITERATION").is_some() { ".check" } else { "" }; // as the reviewer's own path
        let rec = Record::create(log_path, &format!("{}{check}", var("FLOW_STEP").unwrap_or("?")))?;
        let mut c = Command::new(&exe);
        c.args(&cmd[1..]).env_clear().envs(env.iter().map(|(k, v)| (k, v))).env(TOKEN, rec.env()).current_dir(cwd)
            .stdin(match stdin {
                Some(f) => Stdio::from(f),
                None => Stdio::null(),
            })
            .stdout(out)
            .stderr(err);
        let mut p = match popen_contained(c, &rec) {
            Ok(p) => p,
            Err(e) => {
                rec.remove();
                if matches!(e, Error::Containment(_)) {
                    append(log_path, format!("=== not run: {e}\n").as_bytes());
                }
                return Err(e);
            }
        };
        let start = Instant::now();
        let deadline = start + Duration::from_secs_f64(timeout.max(0.0));
        let mut timed_out = false;
        // Probe once before waiting: a short process must not finish (and pass) after an abort
        // that was already requested.
        let aborted = abort_check.is_some_and(|f| f());
        if aborted {
            kill_tree(&mut p);
            if Instant::now() > deadline {
                timed_out = true;
            }
        }
        if !aborted {
            loop {
                let now = Instant::now();
                if now >= deadline {
                    timed_out = true;
                    kill_tree(&mut p);
                    break;
                }
                let remaining = (deadline - now).as_secs_f64();
                if wait_timeout(&mut p.child, remaining.min(0.2)).is_some() {
                    // returns the moment the child exits: one that exits after its deadline timed out
                    if Instant::now() > deadline {
                        timed_out = true;
                    }
                    break;
                }
                if abort_check.is_some_and(|f| f()) || crate::sys::force_quit() {
                    kill_tree(&mut p);
                    break;
                }
            }
        }
        let rc = match wait_timeout(&mut p.child, KILL_WAIT) {
            Some(rc) => rc,
            None => {
                timed_out = true;
                -9
            }
        };
        // The step is over: nothing it started may outlive it.
        if p.job.is_some() {
            kill_tree(&mut p);
        } else {
            #[cfg(unix)]
            crate::sys::killpg(p.child.id(), 9);
        }
        if matches!(p.child.try_wait(), Ok(Some(_))) {
            rec.close(p.child.id());
        }
        drop(p); // closes the job handle (KILL_ON_JOB_CLOSE)
        let stdout = read_text_lossy(&out_path).unwrap_or_default();
        let stderr = read_text_lossy(&err_path).unwrap_or_default();
        let mut buf = Vec::with_capacity(stdout.len().min(200_000) + stderr.len().min(50_000) + 64);
        buf.extend_from_slice(b"--- stdout\n");
        buf.extend_from_slice(tail_bytes(stdout.as_bytes(), 200_000));
        buf.extend_from_slice(b"\n--- stderr\n");
        buf.extend_from_slice(tail_bytes(stderr.as_bytes(), 50_000));
        buf.extend_from_slice(format!("\n=== exit {rc}{}\n", if timed_out { " (timeout)" } else { "" }).as_bytes());
        append(log_path, &buf);
        Ok(ProcResult { rc, stdout, stderr, timed_out })
    })();
    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&err_path);
    result.map_err(|e| match e {
        Error::Missing(os) if !cwd.is_dir() => Error::Other(os),
        Error::Missing(_) if std::fs::read(&exe).is_ok_and(|b| b.starts_with(b"#!")) => Error::Other(format!("{exe} exists, but the program in its first line (#!) does not")),
        Error::Missing(os) if Path::new(&exe).is_file() => Error::Other(os),
        Error::Missing(_) => Error::Missing(format!("{}. Install it, or correct the command", not_found(&cmd[0]))),
        e => e,
    })
}

/// (argv, stdin text) for one agent turn.
pub fn agent_command(spec: &AgentSpec, prompt: &str, session_id: &str, resume: bool, prompt_file: &Path) -> R<(Vec<String>, Option<String>)> {
    match spec.provider.as_str() {
        "claude" => {
            let mut cmd: Vec<String> = ["claude", "-p", "--output-format", "json", "--dangerously-skip-permissions",
                                        "--strict-mcp-config", "--mcp-config", "{\"mcpServers\":{}}"].iter().map(|s| s.to_string()).collect();
            cmd.extend([if resume { "--resume" } else { "--session-id" }.to_string(), session_id.to_string()]);
            if !spec.model.is_empty() {
                let long = spec.context == "long" && !spec.model.ends_with("[1m]");
                cmd.extend(["--model".into(), format!("{}{}", spec.model, if long { "[1m]" } else { "" })]);
            }
            if !spec.effort.is_empty() {
                cmd.extend(["--effort".into(), spec.effort.clone()]);
            }
            if spec.max_budget_usd != 0.0 {
                cmd.extend(["--max-budget-usd".into(), pyfmt::float_repr(spec.max_budget_usd)]);
            }
            cmd.extend(spec.extra_args.iter().cloned());
            Ok((cmd, Some(prompt.to_string())))
        }
        "codex" => {
            let mut cmd: Vec<String> = vec!["codex".into(), "exec".into()];
            if resume {
                cmd.push("resume".into());
            }
            cmd.extend([
                "--json".into(),
                "--skip-git-repo-check".into(),
                "--dangerously-bypass-approvals-and-sandbox".into(),
            ]);
            if !spec.model.is_empty() {
                cmd.extend(["--model".into(), spec.model.clone()]);
            }
            if !spec.effort.is_empty() {
                cmd.extend(["-c".into(), format!("model_reasoning_effort={}", spec.effort)]);
            }
            if spec.context == "long" {
                cmd.extend(["-c".into(), format!("model_context_window={CODEX_LONG_CONTEXT}")]);
            }
            cmd.extend(spec.extra_args.iter().cloned());
            if resume {
                cmd.push(session_id.to_string());
            }
            cmd.push("-".into());
            Ok((cmd, Some(prompt.to_string())))
        }
        "copilot" => {
            let mut cmd: Vec<String> = ["copilot", "--yolo", "--no-ask-user", "--session-id", session_id, "--no-auto-update",
                                        "--disable-builtin-mcps"].iter().map(|s| s.to_string()).collect();
            if !spec.model.is_empty() {
                cmd.extend(["--model".into(), spec.model.clone()]);
            }
            if !spec.effort.is_empty() {
                cmd.extend(["--reasoning-effort".into(), spec.effort.clone()]);
            }
            if !spec.context.is_empty() {
                cmd.extend(["--context".into(), if spec.context == "long" { "long_context" } else { "default" }.into()]);
            }
            cmd.extend(spec.extra_args.iter().cloned());
            let shim = is_shim(&resolve_exe("copilot", std::env::var("PATH").ok().as_deref()));
            let mut p = prompt.to_string();
            if shim || prompt.chars().count() > MAX_ARG_PROMPT {
                pyfmt::write_text(prompt_file, prompt)?;
                p = format!("Your full instructions for this step are in the file {}. Read the whole file first, then follow it exactly.",
                            pyfmt::posix(pyfmt::pstr(prompt_file)));
            }
            cmd.extend(["-p".into(), p]);
            Ok((cmd, None))
        }
        "command" => {
            if spec.command.is_empty() {
                return Err(Error::Other(format!("agent {}: provider=command needs command = [...]", spec.name)));
            }
            let mut cmd = spec.command.clone();
            cmd.extend(["--session".into(), session_id.into()]);
            if resume {
                cmd.push("--resume".into());
            }
            Ok((cmd, Some(prompt.to_string())))
        }
        p => Err(Error::Other(format!("agent {}: unknown provider {}", spec.name, repr(p)))),
    }
}

/// (session id, cost, short summary) from the provider's stdout.
pub fn parse_result(spec: &AgentSpec, stdout: &str) -> (Option<String>, J, String) {
    if spec.provider == "claude" {
        for line in pystrip(stdout).lines().rev() {
            if let Ok(J::Object(d)) = serde_json::from_str::<J>(line) {
                if d.contains_key("session_id") {
                    let sid = match &d["session_id"] {
                        J::Null => None,
                        J::String(s) => Some(s.clone()),
                        o => Some(pyfmt::json_str(o)),
                    };
                    let res = d.get("result").map(pyfmt::json_str).unwrap_or_default();
                    return (sid, d.get("total_cost_usd").cloned().unwrap_or(J::Null), tail(&res, 1500).to_string());
                }
            }
        }
    } else if spec.provider == "codex" {
        let mut sid: Option<String> = None;
        let mut last_msg: Option<String> = None;
        for line in pystrip(stdout).lines() {
            if let Ok(J::Object(d)) = serde_json::from_str::<J>(line) {
                if d.get("type").and_then(J::as_str) == Some("thread.started") {
                    if let Some(tid) = d.get("thread_id").and_then(J::as_str).filter(|s| !s.is_empty()) {
                        sid = Some(tid.to_string());
                    }
                } else if d.get("type").and_then(J::as_str) == Some("item.completed") {
                    if let Some(item) = d.get("item").and_then(J::as_object) {
                        if item.get("type").and_then(J::as_str) == Some("agent_message") {
                            if let Some(text) = item.get("text").and_then(J::as_str) {
                                last_msg = Some(text.to_string());
                            }
                        }
                    }
                }
            }
        }
        let summary = last_msg.map(|s| tail(&s, 1500).to_string()).unwrap_or_else(|| tail(stdout, 1500).to_string());
        return (sid, J::Null, summary);
    }
    (None, J::Null, tail(stdout, 1500).to_string())
}

#[allow(clippy::too_many_arguments)]
pub fn run_agent(spec: &AgentSpec, prompt: &str, session_id: Option<&str>, env: &[(String, String)], cwd: &Path, log_path: &Path,
                 abort_check: Option<&dyn Fn() -> bool>, timeout: Option<f64>) -> R<AgentResult> {
    let resume = session_id.is_some_and(|s| !s.is_empty());
    let sid = match session_id {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => pyfmt::uuid4(),
    };
    if let Some(p) = log_path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let pf = with_suffix(log_path, ".prompt.md");
    let (cmd, stdin) = agent_command(spec, prompt, &sid, resume, &pf)?;
    pyfmt::write_text(&pf, prompt)?;
    let t = timeout.filter(|t| *t != 0.0).unwrap_or(spec.timeout);
    let r = run_process(&cmd, stdin.as_deref(), env, cwd, t, log_path, abort_check).map_err(|e| match e {
        Error::Missing(_) => Error::Missing(agent_missing(spec, &cmd[0])),
        e => e,
    })?;
    let (got, cost, mut summary) = parse_result(spec, &r.stdout);
    if pystrip(&summary).is_empty() {
        summary = tail(pystrip(&r.stderr), 1500).to_string(); // some CLIs explain a failure only there
    }
    Ok(AgentResult {
        rc: r.rc,
        session_id: Some(got.filter(|s| !s.is_empty()).unwrap_or(sid)),
        cost_usd: cost,
        timed_out: r.timed_out,
        log_path: log_path.to_path_buf(),
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("flowrun-ag-{}", pyfmt::rand_u64()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn py() -> String {
        crate::engine::find_python()
    }

    fn env() -> Vec<(String, String)> {
        std::env::vars().collect()
    }

    #[test]
    fn claude_deny_rules_are_passed_as_disallowed_tools() {
        let d = tmpdir();
        std::fs::write(d.join("agents.toml"), "[default]\nprovider = \"claude\"\n[providers.claude]\nargs = [\"--disallowedTools\", \"WebFetch(domain:example.com)\", \"Bash(*curl*example.com*)\"]\n[agents.writer]\n").unwrap();
        std::fs::write(d.join("writer.md"), "# writer\n").unwrap();
        let specs = load_agents(&d, Some("claude"), None).unwrap();
        let (cmd, stdin) = agent_command(&specs[0], "prompt", "sid", false, &d.join("p.md")).unwrap();
        let i = cmd.iter().position(|x| x == "--disallowedTools").unwrap();
        assert_eq!(&cmd[i + 1..i + 3], &["WebFetch(domain:example.com)", "Bash(*curl*example.com*)"]);
        assert_eq!(stdin.as_deref(), Some("prompt"));
        assert_eq!(&cmd[..10], &["claude", "-p", "--output-format", "json", "--dangerously-skip-permissions", "--strict-mcp-config", "--mcp-config", "{\"mcpServers\":{}}", "--session-id", "sid"]);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_tool_is_missing_only_if_no_path_entry_can_have_it() {
        let d = tmpdir();
        let bin = d.join("my bin");
        std::fs::create_dir_all(&bin).unwrap();
        let mut spec = AgentSpec::new("writer", "command", "");
        spec.command = vec!["no-such-agent".into()];
        let missing = |spec: &AgentSpec, path: &str| missing_tool(spec, &[("PATH".into(), path.into())]);
        let bin_s = pyfmt::pstr(&bin);
        assert!(missing(&spec, &bin_s).unwrap().starts_with("no-such-agent is not installed or not on PATH. "));
        assert_eq!(missing_tool(&spec, &[]), None, "the system has a default PATH");
        assert_eq!(missing(&spec, "../../../bin"), None, "relative to where the agent runs");
        let file = bin.join(if cfg!(windows) { "no-such-agent.exe" } else { "no-such-agent" });
        std::fs::write(&file, "").unwrap();
        assert_eq!(missing(&spec, &bin_s), None, "not executable is another error");
        if cfg!(windows) {
            assert_eq!(missing(&spec, &format!("C:\\;\"{bin_s}\"")), None, "a quoted folder");
        }
        spec.command = vec![pyfmt::pstr(&file)];
        assert_eq!(missing(&spec, &pyfmt::pstr(&d)), None);
        std::fs::remove_file(&file).unwrap();
        assert!(missing(&spec, &pyfmt::pstr(&d)).unwrap().contains(" does not exist. "));
        let _ = std::fs::remove_dir_all(d);
    }

    #[cfg(unix)]
    #[test]
    fn a_script_whose_interpreter_is_missing_is_not_called_missing() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmpdir();
        let run = |text: &str| {
            let p = d.join(format!("s{}", pyfmt::rand_u64()));
            std::fs::write(&p, text).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            run_process(&[pyfmt::pstr(&p)], None, &env(), &d, 10.0, &d.join("a.log"), None).err().unwrap()
        };
        assert!(matches!(run("#!/no/such/sh\n"), Error::Other(m) if m.ends_with("exists, but the program in its first line (#!) does not")));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn provider_policy_and_codex_copilot_switching() {
        assert!(check_provider_policy("claude", None).is_ok());
        assert!(check_provider_policy("codex", None).is_ok());
        assert!(check_provider_policy("copilot", None).is_ok());
        assert!(check_provider_policy("command", None).is_ok());
        assert!(matches!(check_provider_policy("unknown", None), Err(Error::Policy(m)) if m.contains("unknown provider")));

        let d = tmpdir();
        std::fs::write(d.join("agents.toml"), concat!(
            "[default]\nprovider = \"claude\"\nmodel = \"claude-model\"\n",
            "[providers.codex]\nmodel = \"codex-model\"\neffort = \"high\"\n",
            "[providers.copilot]\nmodel = \"copilot-model\"\neffort = \"medium\"\n",
            "[agents.writer]\n"
        )).unwrap();
        std::fs::write(d.join("writer.md"), "# writer\n").unwrap();

        // Switching from claude -> codex picks [providers.codex] model/effort, not claude's default model.
        // a step's own CLI and model
        let provs = load_providers(&d).unwrap();
        let cli = |p: &str, m: &str| crate::flow::Cli { provider: Some(p.to_string()).filter(|x| !x.is_empty()), model: Some(m.to_string()).filter(|x| !x.is_empty()), ..Default::default() };
        let base = load_agents(&d, None, None).unwrap().remove(0);
        let pm = |s: &AgentSpec| (s.provider.clone(), s.model.clone(), s.effort.clone());
        let is = |p: &str, m: &str, e: &str| (p.to_string(), m.to_string(), e.to_string());
        assert_eq!(pm(&for_step(&base, &cli("", ""), None, None, &provs)), is("claude", "claude-model", ""));
        assert_eq!(pm(&for_step(&base, &cli("", "mine"), None, None, &provs)), is("claude", "mine", ""));
        assert_eq!(pm(&for_step(&base, &cli("codex", ""), None, None, &provs)), is("codex", "codex-model", "high"));
        assert_eq!(pm(&for_step(&base, &cli("copilot", "mine"), None, None, &provs)), is("copilot", "mine", "medium"));
        // the project says codex, the step goes back to the agent's own CLI: the agent's own model counts
        assert_eq!(pm(&for_step(&base, &cli("claude", ""), Some("codex"), None, &provs)), is("claude", "claude-model", ""));
        let long = crate::flow::Cli { context: Some("long".into()), ..cli("claude", "mine") };
        assert_eq!(for_step(&base, &long, None, Some("codex"), &provs).context, "long");
        // one word for a long context, three ways to ask for it
        let args = |p: &str, m: &str, c: &str| {
            let mut s = AgentSpec::new("a", p, "r");
            (s.model, s.context) = (m.into(), c.into());
            agent_command(&s, "p", "sid", false, &d.join("p.md")).unwrap().0.join(" ")
        };
        assert!(args("claude", "m", "long").contains("--model m[1m]"));
        assert!(!args("claude", "m[1m]", "long").contains("[1m][1m]"));
        assert!(args("codex", "", "long").contains("-c model_context_window="));
        assert!(!args("codex", "", "default").contains("model_context_window"));
        assert!(args("copilot", "", "long").contains("--context long_context"));
        assert!(args("copilot", "", "default").contains("--context default"));
        // forced to codex: only a model written for codex survives
        let forced = load_agents(&d, Some("codex"), None).unwrap().remove(0);
        assert_eq!(pm(&for_step(&forced, &cli("copilot", "mine"), None, Some("codex"), &provs)), is("codex", "codex-model", "high"));
        assert_eq!(pm(&for_step(&forced, &cli("", "mine"), None, Some("codex"), &provs)), is("codex", "codex-model", "high"));
        assert_eq!(pm(&for_step(&forced, &cli("codex", "mine"), None, Some("codex"), &provs)), is("codex", "mine", "high"));
        assert_eq!(pm(&for_step(&forced, &cli("", "mine"), Some("codex"), Some("codex"), &provs)), is("codex", "mine", "high"));
        // decisions: Copilot without a model unless one is set
        let dec = load_decider(&d).unwrap();
        let (cmd, stdin) = decision_command(&dec, "Is it?", &[], "text");
        assert_eq!((cmd[0].as_str(), cmd.contains(&"--model".to_string()), stdin.as_str()), ("copilot", false, "text"));
        let ab = ["a".to_string(), "b".to_string()];
        assert_eq!(parse_decision("noise\n{\"answer\":{\"value\":\"b\",\"probabilities\":[{\"probability\":0.9,\"value\":\"b\"}]}}\n", &ab), Ok((J::from("b"), 0.9)));
        assert_eq!(parse_decision("{\"value\": false, \"probability\": 0.1}", &[]), Ok((J::from(false), 0.1)));
        let no = "{\"type\":\"x\",\"answer\":{\"value\":false,\"probability\":0.98,\"probabilities\":[{\"value\":true,\"probability\":0.02},{\"value\":false,\"probability\":0.98}]}}\n{\"type\":\"usage\"}\n";
        assert_eq!(parse_decision(no, &[]), Ok((J::from(false), 0.02)), "the probability is always that of yes");
        for bad in ["", "yes", "{\"value\": \"c\", \"probability\": 1}", "{\"value\": \"a\"}", "{\"value\": \"a\", \"probability\": 7}"] {
            assert!(parse_decision(bad, &ab).is_err(), "{bad}");
        }
        let codex_specs = load_agents(&d, Some("codex"), None).unwrap();
        assert_eq!(codex_specs[0].provider, "codex");
        assert_eq!(codex_specs[0].model, "codex-model");
        assert_eq!(codex_specs[0].effort, "high");
        let (cmd, stdin) = agent_command(&codex_specs[0], "hello", "sid-1", false, &d.join("p.md")).unwrap();
        assert_eq!(cmd, vec!["codex", "exec", "--json", "--skip-git-repo-check", "--dangerously-bypass-approvals-and-sandbox", "--model", "codex-model", "-c", "model_reasoning_effort=high", "-"]);
        assert_eq!(stdin.as_deref(), Some("hello"));
        let (rcmd, _) = agent_command(&codex_specs[0], "next", "tid-99", true, &d.join("p.md")).unwrap();
        assert_eq!(rcmd, vec!["codex", "exec", "resume", "--json", "--skip-git-repo-check", "--dangerously-bypass-approvals-and-sandbox", "--model", "codex-model", "-c", "model_reasoning_effort=high", "tid-99", "-"]);
        let jsonl = "{\"type\":\"thread.started\",\"thread_id\":\"tid-99\"}\n{\"type\":\"item.completed\",\"item\":{\"id\":\"i0\",\"type\":\"agent_message\",\"text\":\"all done\"}}\n";
        let (got_sid, _, summary) = parse_result(&codex_specs[0], jsonl);
        assert_eq!(got_sid.as_deref(), Some("tid-99"));
        assert_eq!(summary, "all done");

        // Switching from claude -> copilot works directly without opt-in and picks [providers.copilot].
        let copilot_specs = load_agents(&d, Some("copilot"), None).unwrap();
        assert_eq!(copilot_specs[0].provider, "copilot");
        assert_eq!(copilot_specs[0].model, "copilot-model");
        assert_eq!(copilot_specs[0].effort, "medium");
        let (ccmd, cstdin) = agent_command(&copilot_specs[0], "hi", "sid-2", false, &d.join("p.md")).unwrap();
        assert_eq!(ccmd[0], "copilot");
        assert!(ccmd.contains(&"--model".to_string()) && ccmd.contains(&"copilot-model".to_string()));
        assert!(ccmd.contains(&"--reasoning-effort".to_string()) && ccmd.contains(&"medium".to_string()));
        assert!(cstdin.is_none());

        // max_parallel < 1 is rejected at load time (prevents semaphore deadlock)
        std::fs::write(d.join("agents.toml"), "[default]\nmax_parallel = 0\n[agents.writer]\n").unwrap();
        assert!(load_agents(&d, None, None).unwrap_err().to_string().contains("max_parallel must be at least 1"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn prompt_building() {
        let s = AgentSpec::new("w", "command", "  # Role\n");
        let p = build_prompt(&s, "T", " D ", "", 1, false, None);
        assert!(p.starts_with("# Role\n\n## How this step works"));
        assert!(p.ends_with("## Step: T\n\nD\n"));
        // PowerShell gets no bash commands from us
        for provider in ["codex", "copilot"] {
            let ps = for_shell(format!("{PROTOCOL}{REMINDER}"), provider, true);
            assert!(ps.contains("Shell: PowerShell") && ps.contains("& $env:FLOWRUN done retry"));
            assert!(!ps.contains("bash") && !ps.contains("\"$FLOWRUN\"") && !ps.contains("\"$PY\""), "{ps}");
        }
        assert_eq!(for_shell(PROTOCOL.into(), "claude", true), PROTOCOL);
        assert_eq!(for_shell(PROTOCOL.into(), "codex", false), PROTOCOL);
        let p = build_prompt(&s, "T", "D", "fix it", 2, true, None);
        assert!(p.starts_with("Next step of the same flow"));
        assert!(p.contains("## Step: T (attempt 2)"));
        assert!(p.ends_with("Fix exactly this:\nfix it\n"));
        let p = build_prompt(&s, "T", "D", "", 1, false, Some("CUSTOM PROTOCOL\n"));
        assert_eq!(p, "# Role\n\nCUSTOM PROTOCOL\n\n\n## Step: T\n\nD\n");
        let p = build_prompt(&s, "T", "D", "", 1, true, Some("CUSTOM PROTOCOL\n"));
        assert!(!p.contains("CUSTOM"));
    }

    #[cfg(windows)]
    #[test]
    fn cmd_shim_resolves_only_to_the_cli_exe() {
        let d = tmpdir();
        std::fs::create_dir_all(d.join("node_modules/pkg/bin")).unwrap();
        std::fs::write(d.join("node_modules/pkg/bin/mycli.exe"), b"MZ").unwrap();
        std::fs::write(d.join("node.exe"), b"MZ").unwrap();
        std::fs::write(d.join("mycli.cmd"), "@ECHO off\r\n\"%dp0%\\node_modules\\pkg\\bin\\mycli.exe\"   %*\r\n").unwrap();
        std::fs::write(d.join("jscli.cmd"), "@ECHO off\r\n\"%dp0%\\node.exe\"  \"%dp0%\\node_modules\\pkg\\cli.js\" %*\r\n").unwrap();
        let path = pyfmt::pstr(&d);
        assert!(resolve_exe("mycli", Some(&path)).to_lowercase().ends_with("mycli.exe"));
        assert!(resolve_exe("jscli", Some(&path)).to_lowercase().ends_with("jscli.cmd"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn stdin_prompt_is_delivered_and_never_blocks_the_timeout() {
        let d = tmpdir();
        let big = "é".repeat(50_000);
        let r = run_process(&[py(), "-X".into(), "utf8".into(), "-I".into(), "-c".into(), "import sys; print(len(sys.stdin.read()))".into()],
                            Some(&big), &env(), &d, 30.0, &d.join("logs/q.log"), None).unwrap();
        assert_eq!((r.rc, r.stdout.trim(), r.timed_out), (0, "50000", false));
        let t0 = Instant::now();
        let r = run_process(&[py(), "-c".into(), "import time; time.sleep(60)".into()], Some(&"x".repeat(1_000_000)), &env(), &d, 2.0,
                            &d.join("logs/p.log"), None).unwrap();
        assert!(r.timed_out);
        assert!(t0.elapsed().as_secs() < 30);
        let log = std::fs::read_to_string(d.join("logs/p.log")).unwrap();
        assert!(log.contains("--- stdout\n") && log.contains("(timeout)"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn process_finishing_after_its_deadline_is_timed_out() {
        let d = tmpdir();
        let r = run_process(&[py(), "-c".into(), "import time; time.sleep(0.09)".into()], None, &env(), &d, 0.05, &d.join("logs/late.log"), None).unwrap();
        assert!(r.timed_out, "rc={}", r.rc);
        let r = run_process(&[py(), "-c".into(), "pass".into()], None, &env(), &d, 60.0, &d.join("logs/ok.log"), None).unwrap();
        assert_eq!((r.rc, r.timed_out), (0, false));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn abort_before_launch_never_starts_and_overlap_is_timeout() {
        let d = tmpdir();
        let marker = d.join("ran.txt");
        let code = format!("open({}, 'w').write('x')", repr(&pyfmt::posix(pyfmt::pstr(&marker))));
        let yes = || true;
        let r = run_process(&[py(), "-c".into(), code], None, &env(), &d, 60.0, &d.join("logs/a.log"), Some(&yes)).unwrap();
        assert_ne!(r.rc, 0);
        assert!(!r.timed_out);
        assert!(!marker.exists());
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let probe = || {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return false;
            }
            std::thread::sleep(Duration::from_millis(150));
            true
        };
        let r = run_process(&[py(), "-c".into(), "import time; time.sleep(0.09)".into()], None, &env(), &d, 0.05,
                            &d.join("logs/o.log"), Some(&probe)).unwrap();
        assert!(r.timed_out);
        let _ = std::fs::remove_dir_all(d);
    }

    /// A child that starts a heartbeat grandchild; the timeout (job kill) must take both down.
    #[test]
    fn timeout_and_finished_step_kill_child_and_grandchild() {
        let d = tmpdir();
        let gc = d.join("gc.py");
        std::fs::write(&gc, "import sys, time\nhb = sys.argv[1]\nwhile True:\n    open(hb, 'w').write(repr(time.time()))\n    time.sleep(0.2)\n").unwrap();
        let child = d.join("child.py");
        std::fs::write(&child, "import subprocess, sys, time, os\ngc, hb, mode = sys.argv[1:4]\np = subprocess.Popen([sys.executable, '-I', gc, hb])\nif mode == 'sleep':\n    time.sleep(120)\nelse:\n    end = time.time() + 20\n    while not os.path.exists(hb) and time.time() < end:\n        time.sleep(0.05)\n").unwrap();
        for (mode, timeout) in [("sleep", 4.0), ("exit", 60.0)] {
            let hb = d.join(format!("hb-{mode}.txt"));
            let r = run_process(&[py(), "-I".into(), pyfmt::pstr(&child), pyfmt::pstr(&gc), pyfmt::pstr(&hb), mode.into()], None, &env(), &d,
                                timeout, &d.join(format!("logs/{mode}.log")), None).unwrap();
            assert_eq!(r.timed_out, mode == "sleep");
            std::thread::sleep(Duration::from_millis(600));
            let a = std::fs::read_to_string(&hb).unwrap_or_default();
            std::thread::sleep(Duration::from_millis(1500));
            let b = std::fs::read_to_string(&hb).unwrap_or_default();
            assert_eq!(a, b, "grandchild still alive after {mode}");
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[cfg(windows)]
    #[test]
    fn failed_job_assignment_fails_closed_and_child_never_runs() {
        let d = tmpdir();
        let marker = d.join("ran.txt");
        let code = format!("open({}, 'w').write('x')", repr(&pyfmt::posix(pyfmt::pstr(&marker))));
        crate::sys::TEST_FAIL_ASSIGN.with(|c| c.set(true));
        let r = run_process(&[py(), "-c".into(), code], None, &env(), &d, 30.0, &d.join("logs/c.log"), None);
        crate::sys::TEST_FAIL_ASSIGN.with(|c| c.set(false));
        assert!(matches!(r, Err(Error::Containment(_))));
        std::thread::sleep(Duration::from_millis(800));
        assert!(!marker.exists(), "the uncontained child must never run");
        assert!(std::fs::read_to_string(d.join("logs/c.log")).unwrap().contains("not run: process containment failed"));
        let _ = std::fs::remove_dir_all(d);
    }
}
