//! flowrun CLI: run TOML flows with agent CLIs.
//!
//!   flowrun show <flow> [--var k=v ...]             validate + print the step graph
//!   flowrun start <flow> [--var k=v ...] [--detach] [--provider claude|codex|copilot|command] [--run-id ID]
//!   flowrun resume <run id> [--detach] [--force]    --force: go on after an abort or a reached limit
//!   flowrun status [<run id>]                       one run in detail, or the recent runs
//!   flowrun abort <run id>                          stop a run (kills running agents and checks)
//!   flowrun events <run id> [--n 50]
//!   flowrun done pass | retry <reason> | fail <reason>

mod agents;
mod engine;
#[cfg(test)]
mod engine_tests;
mod err;
mod flow;
mod homecfg;
mod leftover;
mod lock;
mod pyfmt;
mod regex;
mod sha256;
mod sqlite;
mod state;
mod sys;

use engine::{Config, Engine};
use err::Error;
use pyfmt::{head, pstr};
use std::io::Write;
use std::path::{Path, PathBuf};

const PROG: &str = "flowrun";
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn out(s: &str) {
    let o = std::io::stdout();
    let mut l = o.lock();
    let _ = l.write_all(s.as_bytes());
    let _ = l.write_all(b"\n");
    let _ = l.flush();
}

fn eout(s: &str) {
    let o = std::io::stderr();
    let mut l = o.lock();
    let _ = l.write_all(s.as_bytes());
    let _ = l.write_all(b"\n");
    let _ = l.flush();
}

/// Python's f"{s:N}" (left-aligned, padded by code points).
fn pad(s: &str, n: usize) -> String {
    let c = s.chars().count();
    if c >= n {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(n - c))
    }
}

fn envv(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|s| !s.is_empty())
}

fn config(provider: Option<&str>) -> Result<Config, Error> {
    let home = envv("FLOW_HOME").map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let home = pyfmt::resolve(&home);
    let hc = homecfg::load(&home, envv("FLOW_CONFIG").as_deref())?;
    let mut c = Config::new(home.clone());
    c.flows_dir = envv("FLOW_FLOWS_DIR").map(PathBuf::from).or_else(|| hc.flows_dir.clone()).unwrap_or_else(|| home.join("flows"));
    c.agents_dir = envv("FLOW_AGENTS_DIR").map(PathBuf::from).or_else(|| hc.agents_dir.clone()).unwrap_or_else(|| home.join("agents"));
    c.runs_root = envv("FLOW_RUNS_ROOT").map(PathBuf::from).or_else(|| hc.runs_root.clone()).unwrap_or_else(|| home.join("flow-runs"));
    if std::env::var("FLOW_PYTHON").map_or(true, |p| p.trim().is_empty()) {
        c.python = hc.python.clone();
    }
    c.home_cfg = hc;
    let forced = provider.map(str::to_string).or_else(|| envv("FLOW_PROVIDER"));
    c.provider_forced = forced.is_some();
    c.provider_override = forced.or_else(|| c.home_cfg.provider.clone());
    if let Some(raw) = envv("FLOW_AGENT_COMMAND") {
        let v: Vec<String> = serde_json::from_str(&raw).map_err(|e| Error::Other(format!("FLOW_AGENT_COMMAND: {e}")))?;
        c.command_override = Some(v);
    }
    Ok(c)
}

// ---------------------------------------------------------------- argparse-like parsing
struct Spec {
    positionals: &'static [(&'static str, bool)], // (name, required)
    flags: &'static [&'static str],               // store_true
    opts: &'static [&'static str],                // take a value
    appends: &'static [&'static str],             // take a value, repeatable
    choices: &'static [(&'static str, &'static [&'static str])],
}

#[derive(Default, Debug)]
struct Args {
    pos: Vec<String>,
    flags: Vec<String>,
    opts: Vec<(String, String)>,
}

impl Args {
    fn flag(&self, f: &str) -> bool {
        self.flags.iter().any(|x| x == f)
    }
    fn opt(&self, o: &str) -> Option<&str> {
        self.opts.iter().rev().find(|(k, _)| k == o).map(|(_, v)| v.as_str())
    }
    fn all(&self, o: &str) -> Vec<String> {
        self.opts.iter().filter(|(k, _)| k == o).map(|(_, v)| v.clone()).collect()
    }
}

fn usage_error(cmd: &str, msg: &str) -> ! {
    eout(&format!("usage: {PROG} {cmd} [-h] ...\n{PROG} {cmd}: error: {msg}"));
    std::process::exit(2)
}

fn parse(cmd: &str, spec: &Spec, argv: &[String]) -> Args {
    let mut a = Args::default();
    let mut i = 0;
    let mut only_pos = false;
    let long: Vec<&str> = spec.flags.iter().chain(spec.opts).chain(spec.appends).copied().collect();
    while i < argv.len() {
        let x = &argv[i];
        i += 1;
        if only_pos || !x.starts_with("--") || x == "--" {
            if x == "--" && !only_pos {
                only_pos = true;
                continue;
            }
            if x.starts_with('-') && x.len() > 1 && !only_pos && x != "-" {
                if x == "-h" {
                    help(cmd);
                }
                if spec.flags.contains(&x.as_str()) {
                    a.flags.push(x.clone());
                    continue;
                }
                usage_error(cmd, &format!("unrecognized arguments: {x}"));
            }
            a.pos.push(x.clone());
            continue;
        }
        let (name, inline) = match x.split_once('=') {
            Some((n, v)) => (n.to_string(), Some(v.to_string())),
            None => (x.clone(), None),
        };
        if name == "--help" {
            help(cmd);
        }
        // argparse accepts unambiguous prefixes
        let hits: Vec<&str> = long.iter().copied().filter(|l| *l == name || (l.starts_with(&name) && name.len() > 2)).collect();
        let exact = long.iter().copied().find(|l| *l == name);
        let opt = match (exact, hits.len()) {
            (Some(e), _) => e,
            (None, 1) => hits[0],
            (None, 0) => usage_error(cmd, &format!("unrecognized arguments: {x}")),
            _ => usage_error(cmd, &format!("ambiguous option: {name} could match {}", hits.join(", "))),
        };
        if spec.flags.contains(&opt) {
            if inline.is_some() {
                usage_error(cmd, &format!("argument {opt}: ignored explicit argument '{}'", inline.unwrap()));
            }
            a.flags.push(opt.to_string());
            continue;
        }
        let v = match inline {
            Some(v) => v,
            None => {
                if i >= argv.len() || (argv[i].starts_with('-') && argv[i].len() > 1 && argv[i].parse::<f64>().is_err()) {
                    usage_error(cmd, &format!("argument {opt}: expected one argument"));
                }
                i += 1;
                argv[i - 1].clone()
            }
        };
        if let Some((_, ch)) = spec.choices.iter().find(|(o, _)| *o == opt) {
            if !ch.contains(&v.as_str()) {
                let q: Vec<String> = ch.iter().map(|c| format!("'{c}'")).collect();
                usage_error(cmd, &format!("argument {opt}: invalid choice: '{v}' (choose from {})", q.join(", ")));
            }
        }
        a.opts.push((opt.to_string(), v));
    }
    let req: Vec<&str> = spec.positionals.iter().filter(|(_, r)| *r).map(|(n, _)| *n).collect();
    if a.pos.len() < req.len() {
        usage_error(cmd, &format!("the following arguments are required: {}", req[a.pos.len()..].join(", ")));
    }
    if a.pos.len() > spec.positionals.len() {
        usage_error(cmd, &format!("unrecognized arguments: {}", a.pos[spec.positionals.len()..].join(" ")));
    }
    a
}

fn help(cmd: &str) -> ! {
    let _ = cmd;
    out(HELP);
    std::process::exit(0)
}

const HELP: &str = "usage: flowrun [-h] [-V] {init,show,start,resume,status,logs,abort,events,done} ...

flowrun CLI: run TOML flows with agent CLIs.

  flowrun init [<dir>]                            scaffold flows/, agents/ and flowrun.toml
  flowrun show <flow> [--var k=v ...]             validate + print the step graph
  flowrun start <flow> [--var k=v ...] [--detach] [--provider claude|codex|copilot|command] [--run-id ID]
  flowrun resume <run id> [--detach] [--force]    --force: go on after an abort or a reached limit
  flowrun status [<run id>] [--json] [--timings]  one run in detail (with timings/JSON), or recent runs
  flowrun logs <run id> [<step>] [--follow]       print or stream step logs for a run
  flowrun abort <run id>                          stop a run (kills running agents and checks)
  flowrun events <run id> [--n 50]
  flowrun done pass | retry <reason> | fail <reason>
  flowrun --version (-V)                          print the flowrun version

FLOW_HOME (default: the current directory) holds flows/, agents/ and flow-runs/.
Each run gets its own dir, flow-runs/<run id>/ (flow snapshot, logs/, outcomes/, work/,
flow_status.json). State is in flow-runs/flowrun.db. A detached runner's own output goes to
flow-runs/runner-logs/<run id>.runner.log.
Env: FLOW_FLOWS_DIR, FLOW_AGENTS_DIR, FLOW_RUNS_ROOT override the dirs under FLOW_HOME;
FLOW_PROVIDER forces a provider for every agent; FLOW_PYTHON sets the Python given to steps as $PY.
<FLOW_HOME>/flowrun.toml (or FLOW_CONFIG): optional per-home config (dirs, provider, max_parallel,
python, protocol_file, clear_env, inherit_env, [vars], [env]); see the README.
FLOW_ALLOW_UNCONTAINED=1 (emergency only, Windows): run agents/commands/checks even when they cannot
be put in a kill-on-close Job Object.";

const PROVIDERS: &[&str] = agents::PROVIDERS;

fn parse_vars(items: &[String]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    for it in items {
        let Some((k, v)) = it.split_once('=') else {
            eout(&format!("--var needs key=value, got {}", pyfmt::repr(it)));
            std::process::exit(1);
        };
        let k = agents::pystrip(k).to_string();
        if let Some(x) = out.iter_mut().find(|(a, _)| *a == k) {
            x.1 = v.to_string();
        } else {
            out.push((k, v.to_string()));
        }
    }
    out
}

/// Start this CLI again in the background, fully detached; its output goes to a UTF-8 log.
fn detach(args: &[String], log_dir: &Path, run_id: &str) -> Result<(u32, PathBuf), Error> {
    std::fs::create_dir_all(log_dir)?;
    let log_path = log_dir.join(format!("{run_id}.runner.log"));
    let mut log = std::fs::OpenOptions::new().append(true).create(true).open(&log_path)?;
    log.write_all(format!("=== {} detached: {}\n", pyfmt::ymd_hms(pyfmt::now()), args.join(" ")).as_bytes())?;
    log.flush()?;
    let exe = std::env::current_exe()?;
    let mut c = std::process::Command::new(exe);
    c.args(args).stdin(std::process::Stdio::null()).stdout(log.try_clone()?).stderr(log)
        .env("PYTHONUTF8", "1").env("PYTHONIOENCODING", "utf-8")
        .env_remove(leftover::TOKEN); // started inside a step, it still is a run of its own
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(sys::win::DETACHED_PROCESS | sys::win::CREATE_NEW_PROCESS_GROUP | sys::win::CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            c.pre_exec(|| {
                sys::setsid();
                Ok(())
            });
        }
    }
    let child = c.spawn()?;
    Ok((child.id(), log_path))
}

fn short_cmd(cmd: &[String]) -> String {
    let parts: Vec<String> = cmd.iter().map(|c| {
        if c.contains('/') || c.contains('\\') {
            Path::new(&pyfmt::path_str(c)).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        } else {
            c.clone()
        }
    }).collect();
    head(&parts.join(" "), 80).to_string()
}

fn print_graph(steps: &[flow::Step], indent: &str) {
    let ordered = flow::topo(steps, "show").unwrap_or_else(|_| steps.iter().collect());
    for s in ordered {
        let mut bits: Vec<String> = vec![];
        if s.kind() == flow::Kind::Loop {
            bits.push("loop".into());
        }
        if let Some(a) = s.agent() {
            bits.push(format!("agent={a}"));
        }
        if s.cli != flow::Cli::default() {
            bits.push(s.cli.text());
        }
        if let Some(t) = s.thread() {
            bits.push(format!("thread={t}"));
        }
        if let Some(e) = &s.run {
            bits.push(format!("run={}", short_cmd(&e.command)));
        }
        if let Some(q) = &s.decide {
            bits.push(format!("decide={}", if q.choices.is_empty() { "yes/no".into() } else { q.choices.join("|") }));
        }
        if let Some(fe) = &s.for_each {
            bits.push(format!("for_each={} on_item_fail={}", fe.flow, fe.on_item_fail));
        }
        if let Some(c) = &s.check {
            let script = (!c.command.is_empty()).then(|| short_cmd(&c.command));
            let by: Vec<String> = script.into_iter().chain(c.question.iter().map(|_| "question".to_string())).chain(c.agent.iter().map(|a| format!("agent:{a} {}", c.cli.text()).trim_end().to_string())).collect();
            bits.push(format!("check={} (x{})", by.join(" + "), c.max_attempts));
        }
        if let Some(c) = &s.when {
            bits.push(format!("when={}", c.text()));
        }
        if !s.outputs.is_empty() {
            bits.push(format!("outputs={}", s.outputs.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(",")));
        }
        if let Some(r) = &s.retry {
            bits.push(format!("retry=x{} ({})", r.max_attempts, r.on_exhausted));
        }
        if let Some(g) = &s.group {
            let extra = if s.on_fail.as_deref() == Some("stop_group") { "/stop_group" } else { "" };
            bits.push(format!("group={g}{extra}"));
        }
        if let Some(cl) = &s.finally_group {
            bits.push(format!("finally={cl}"));
        } else if s.finally {
            bits.push("finally".into());
        }
        let after = if s.after.is_empty() { String::new() } else { format!("  <- after: {}", s.after.join(", ")) };
        out(&format!("{indent}{}: {}{after}", s.id, bits.join(" ")));
        if !s.loop_steps.is_empty() {
            print_graph(&s.loop_steps, &format!("{indent}    "));
        }
    }
}

fn fmt_dur(started: Option<f64>, finished: Option<f64>) -> String {
    match (started, finished) {
        (Some(s), Some(f)) if f >= s => format!("{:.1}s", f - s),
        (Some(s), None) => format!("{:.1}s...", (pyfmt::now() - s).max(0.0)),
        _ => "-".into(),
    }
}

fn cmd_init(dir: Option<&str>) -> Result<i32, Error> {
    let root = match dir {
        Some(d) => PathBuf::from(d),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let files: &[(&str, &str)] = &[
        ("flowrun.toml", "# flowrun project config\nflows_dir = \"flows\"\nagents_dir = \"agents\"\nruns_root = \"flow-runs\"\n"),
        ("agents/agents.toml", "[default]\nprovider = \"claude\"\nmax_parallel = 2\ntimeout_s = 1800\n\n# Without a model, each CLI uses its own default. To pin one:\n# [providers.claude]\n# model = \"<model id>\"\n# effort = \"high\"\n\n[agents.writer]\nmax_parallel = 2\n\n[agents.reviewer]\n"),
        ("agents/writer.md", "# Writer\n\nYou write clear, concise plain-language text and follow the step prompt exactly.\n"),
        ("agents/reviewer.md", include_str!("../agents/reviewer.md")),
        ("flows/hello.toml", "flow = \"hello\"\ndescription = \"Write a short greeting for {{name}}\"\n\n[vars]\nname = \"world\"\n\n[[steps]]\nid = \"write-greeting\"\ntitle = \"Write a greeting for {{name}}\"\nagent = \"writer\"\nprompt = \"\"\"\nWrite a two-sentence greeting for {{name}} to $RUN_DIR/work/hello.md.\n\"\"\"\n"),
        ("flows/review-loop.toml", include_str!("../flows/review-loop.toml")),
    ];
    let mut created = 0usize;
    for (rel, content) in files {
        let p = root.join(rel);
        if p.exists() {
            out(&format!("skip (exists): {}", pstr(&p)));
            continue;
        }
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&p, content)?;
        out(&format!("created: {}", pstr(&p)));
        created += 1;
    }
    out(&format!("\nInitialized flowrun workspace ({created} file(s) created). Next, in that folder:\n\
        \x20 flowrun start hello                          one short agent call: does the setup work?\n\
        \x20 flowrun start review-loop --var topic=tides  a reviewer must approve the draft before the next step starts"));
    if !std::fs::read_to_string(root.join("agents/agents.toml")).unwrap_or_default().contains("[agents.reviewer]") {
        out("\nYour agents/agents.toml was kept. review-loop needs this line in it: [agents.reviewer]");
    }
    Ok(0)
}

/// Run it; after a pass, say where the result is.
fn execute(e: &Engine, rid: &str) -> Result<i32, Error> {
    if e.execute(rid)? != "passed" {
        return Ok(1);
    }
    const MAX: usize = 10;
    let found = step_files(e.state()?, rid).unwrap_or_default();
    if !found.is_empty() {
        out("Files from this run:");
    }
    for f in found.iter().take(MAX) {
        out(&format!("  {f}"));
    }
    if found.len() > MAX {
        out(&format!("  and {} more: flowrun status {rid} shows the directory and the items", found.len() - MAX));
    }
    Ok(0)
}

/// What the steps left in the run directory and its `work` and `outputs` directories, without flowrun's
/// own files, and the same for each for_each item that passed.
fn step_files(st: &state::State, rid: &str) -> Result<Vec<String>, Error> {
    let Some(r) = st.run(rid)? else { return Ok(vec![]) };
    let run_dir = Path::new(&r.run_dir);
    let own = ["flow.toml", "vars.json", "prompts.json", "flow_status.json", "logs", "outcomes", "outputs", "work"].map(String::from);
    let reported: Vec<String> = st.steps(rid)?.iter().map(|s| format!("{}.json", pyfmt::safe_name(&s.path))).collect();
    let mut found: Vec<String> = vec![];
    for (dir, own) in [(run_dir.to_path_buf(), &own[..]), (run_dir.join("work"), &[]), (run_dir.join("outputs"), &reported[..])] {
        let mut names: Vec<String> = std::fs::read_dir(&dir).into_iter().flatten().flatten()
            .map(|x| (x.file_name().to_string_lossy().into_owned(), x.path().is_dir()))
            .filter(|(n, _)| !n.starts_with('.') && !own.contains(n))
            .map(|(n, is_dir)| format!("{n}{}", if is_dir { std::path::MAIN_SEPARATOR_STR } else { "" }))
            .collect();
        names.sort();
        found.extend(names.iter().map(|n| pstr(&dir.join(n))));
    }
    for c in st.children_of(rid)?.iter().filter(|c| c.status == "passed") {
        found.extend(step_files(st, &c.id)?);
    }
    Ok(found)
}

fn cmd_logs(st: &state::State, rid: &str, step_filter: Option<&str>, follow: bool) -> Result<i32, Error> {
    let Some(r) = st.run(rid)? else {
        eout(&format!("no run {rid}"));
        return Ok(1);
    };
    let logs_dir = PathBuf::from(&r.run_dir).join("logs");
    let safe_prefix = step_filter.map(|s| format!("{}.", pyfmt::safe_name(s)));
    let mut offsets: std::collections::HashMap<PathBuf, u64> = std::collections::HashMap::new();
    let stdout_handle = std::io::stdout();
    loop {
        if logs_dir.is_dir() {
            let mut entries: Vec<PathBuf> = std::fs::read_dir(&logs_dir)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    name.ends_with(".log") && safe_prefix.as_ref().map_or(true, |pre| name.starts_with(pre))
                })
                .collect();
            entries.sort();
            for p in entries {
                let off = *offsets.get(&p).unwrap_or(&0);
                if let Ok(mut f) = std::fs::File::open(&p) {
                    use std::io::{Read, Seek, SeekFrom};
                    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                    if len > off {
                        if off == 0 {
                            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            out(&format!("=== {name} ==="));
                        }
                        if f.seek(SeekFrom::Start(off)).is_ok() {
                            let mut buf = Vec::new();
                            if f.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                                let mut l = stdout_handle.lock();
                                let _ = l.write_all(&buf);
                                let _ = l.flush();
                                offsets.insert(p, off + buf.len() as u64);
                            }
                        }
                    }
                }
            }
        }
        if !follow || sys::interrupted() {
            break;
        }
        if let Some(cur) = st.run(rid)? {
            if matches!(cur.status.as_str(), "passed" | "failed" | "aborted" | "skipped") {
                break;
            }
        } else {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Ok(0)
}

/// "limits: time 2h, cost $5.00" for `show`, with the used amounts for `status`.
fn print_limits(time: Option<String>, cost: Option<String>, no_cost: &str) {
    let parts: Vec<String> = time.map(|t| format!("time {t}")).into_iter().chain(cost.map(|c| format!("cost {c}"))).collect();
    if !parts.is_empty() {
        out(&format!("  limits: {}", parts.join(", ")));
    }
    if !no_cost.is_empty() {
        out(&format!("  warning: {}", engine::no_cost_warning(no_cost)));
    }
}

fn cmd_status(st: &state::State, rid: Option<&str>, as_json: bool, timings: bool) -> Result<i32, Error> {
    let Some(rid) = rid else {
        let runs = st.list_runs(30)?;
        if as_json {
            let items: Vec<serde_json::Value> = runs.iter().map(|r| serde_json::json!({
                "id": r.id, "flow": r.flow, "status": r.status,
                "created": r.created, "updated": r.updated,
                "elapsed_s": ((r.updated - r.created).max(0.0) * 10.0).round() / 10.0,
                "reason": r.reason,
            })).collect();
            out(&serde_json::to_string_pretty(&items).unwrap_or_default());
            return Ok(0);
        }
        for r in runs {
            let dur = if timings { format!(" {:>7}", format!("{:.1}s", (r.updated - r.created).max(0.0))) } else { String::new() };
            out(&format!("{} {} {}{}  {}", pad(&r.id, 55), pad(&r.status, 9), pyfmt::md_hm(r.created), dur, head(&r.reason, 80)));
        }
        return Ok(0);
    };
    let Some(r) = st.run(rid)? else {
        if as_json {
            out(&serde_json::json!({"error": format!("no run {rid}")}).to_string());
        } else {
            out(&format!("no run {rid}"));
        }
        return Ok(1);
    };
    let steps = st.steps(rid)?;
    let children = st.children_of(rid)?;
    let u = st.usage(rid)?.unwrap_or_default();
    let limit = |x: f64| Some(x).filter(|x| *x > 0.0);
    if as_json {
        let limits = (u.time_limit + u.cost_limit > 0.0).then(|| serde_json::json!({
            "time_s": limit(u.time_limit), "time_used_s": limit(u.time_limit).map(|_| (u.active * 10.0).round() / 10.0),
            "cost_usd": limit(u.cost_limit), "cost_used_usd": limit(u.cost_limit).map(|_| u.cost),
            "calls_without_cost": limit(u.cost_limit).map(|_| u.uncosted), "no_cost": u.no_cost,
        }));
        let step_json: Vec<serde_json::Value> = steps.iter().map(|s| {
            let dur = match (s.started, s.finished) {
                (Some(a), Some(b)) if b >= a => Some(((b - a) * 10.0).round() / 10.0),
                _ => None,
            };
            serde_json::json!({
                "path": s.path, "status": s.status, "attempts": s.attempts,
                "check_attempts": s.check_attempts, "started": s.started, "finished": s.finished,
                "duration_s": dur, "reason": s.reason,
            })
        }).collect();
        let child_json: Vec<serde_json::Value> = children.iter().map(|c| serde_json::json!({
            "id": c.id, "item_index": c.item_index, "status": c.status,
            "elapsed_s": ((c.updated - c.created).max(0.0) * 10.0).round() / 10.0,
            "reason": c.reason,
        })).collect();
        let payload = serde_json::json!({
            "id": r.id, "flow": r.flow, "status": r.status, "dir": r.run_dir,
            "created": r.created, "updated": r.updated,
            "elapsed_s": ((r.updated - r.created).max(0.0) * 10.0).round() / 10.0,
            "reason": r.reason, "limits": limits, "steps": step_json, "items": child_json,
        });
        out(&serde_json::to_string_pretty(&payload).unwrap_or_default());
        return Ok(0);
    }
    let elapsed = if timings { format!("  elapsed={:.1}s", (r.updated - r.created).max(0.0)) } else { String::new() };
    out(&format!("{rid}  {}  {}{elapsed}  {}", r.flow, r.status, r.reason));
    out(&format!("  dir: {}", r.run_dir));
    let unknown = match u.uncosted {
        0 => String::new(),
        n => format!(" ({n} call{} without a known cost)", if n == 1 { "" } else { "s" }),
    };
    print_limits(limit(u.time_limit).map(|t| format!("{} of {}", pyfmt::duration(u.active), pyfmt::duration(t))),
                 limit(u.cost_limit).map(|c| format!("{} of {}{unknown}", pyfmt::usd(u.cost), pyfmt::usd(c))), &u.no_cost);
    for s in steps {
        let extra = if s.attempts != 0 { format!(" attempts={}", s.attempts) } else { String::new() };
        let dur = if timings { format!(" {:>8}", fmt_dur(s.started, s.finished)) } else { String::new() };
        out(&format!("  {} {}{dur}{extra} {}", pad(&s.path, 40), pad(&s.status, 11), head(&s.reason, 100)));
    }
    for c in children {
        let dur = if timings { format!(" ({:.1}s)", (c.updated - c.created).max(0.0)) } else { String::new() };
        out(&format!("  item {}: {}  {}{dur}  {}", c.item_index.unwrap_or(0) + 1, c.id, c.status, head(&c.reason, 100)));
    }
    Ok(0)
}

/// `flowrun done ...`: record a step result (pass | retry <reason> | fail <reason>).
fn cmd_done(argv: &[String]) -> i32 {
    let Some(target) = envv("FLOW_OUTCOME") else {
        eout("FLOW_OUTCOME is not set: run this only inside a flowrun step");
        return 2;
    };
    let usage = "Record this step's result. Agents call it as the last thing they do:\n\n  \"$FLOWRUN\" done pass\n  \"$FLOWRUN\" done retry <short_reason>\n  \"$FLOWRUN\" done fail <short_reason>\n";
    if argv.is_empty() || !matches!(argv[0].as_str(), "pass" | "retry" | "fail") {
        eout(usage);
        return 2;
    }
    let mut data = serde_json::Map::new();
    match argv[0].as_str() {
        "pass" => {
            data.insert("outcome".into(), "pass".into());
        }
        "retry" | "fail" => {
            data.insert("outcome".into(), "fail".into());
            data.insert("failure_class".into(), if argv[0] == "retry" { "transient" } else { "hard" }.into());
            let r = head(agents::pystrip(&argv[1..].join(" ")), 4000).to_string();
            data.insert("reason".into(), if r.is_empty() { "unspecified".to_string() } else { r }.into());
        }
        _ => unreachable!(),
    }
    let d = serde_json::Value::Object(data);
    let p = PathBuf::from(&target);
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = p.with_file_name(format!("{}.tmp", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
    if std::fs::write(&tmp, pyfmt::dumps(&d)).and_then(|_| std::fs::rename(&tmp, &p)).is_err() {
        eout(&format!("cannot write {target}"));
        return 1;
    }
    out(&format!("done recorded: {}", pyfmt::json_repr(&d)));
    0
}

fn run(argv: Vec<String>) -> Result<i32, Error> {
    if argv.is_empty() {
        eout(&format!("usage: {PROG} [-h] {{init,show,start,resume,status,logs,abort,events,done}} ...\n{PROG}: error: the following arguments are required: cmd"));
        return Ok(2);
    }
    let cmd = argv[0].as_str();
    let rest = &argv[1..];
    if cmd == "-h" || cmd == "--help" {
        help("");
    }
    if cmd == "-V" || cmd == "--version" {
        out(&format!("{PROG} {VERSION}"));
        return Ok(0);
    }
    if cmd == "done" {
        return Ok(cmd_done(rest));
    }
    let init_spec = Spec { positionals: &[("dir", false)], flags: &[], opts: &[], appends: &[], choices: &[] };
    let show_start = Spec { positionals: &[("flow", true)], flags: &["--detach"], opts: &["--provider", "--run-id"], appends: &["--var"],
                            choices: &[("--provider", PROVIDERS)] };
    let show = Spec { positionals: &[("flow", true)], flags: &[], opts: &["--provider"], appends: &["--var"], choices: &[("--provider", PROVIDERS)] };
    let resume = Spec { positionals: &[("run_id", true)], flags: &["--detach", "--force"], opts: &["--provider"], appends: &[],
                        choices: &[("--provider", PROVIDERS)] };
    let status = Spec { positionals: &[("run_id", false)], flags: &["--json", "--timings"], opts: &[], appends: &[], choices: &[] };
    let logs = Spec { positionals: &[("run_id", true), ("step", false)], flags: &["--follow", "-f"], opts: &[], appends: &[], choices: &[] };
    let abort = Spec { positionals: &[("run_id", true)], flags: &[], opts: &[], appends: &[], choices: &[] };
    let events = Spec { positionals: &[("run_id", true)], flags: &[], opts: &["--n"], appends: &[], choices: &[] };
    let exec = Spec { positionals: &[("run_id", true)], flags: &[], opts: &["--provider"], appends: &[], choices: &[] };
    let a = match cmd {
        "init" => parse(cmd, &init_spec, rest),
        "show" => parse(cmd, &show, rest),
        "start" => parse(cmd, &show_start, rest),
        "resume" => parse(cmd, &resume, rest),
        "status" => parse(cmd, &status, rest),
        "logs" => parse(cmd, &logs, rest),
        "abort" => parse(cmd, &abort, rest),
        "events" => parse(cmd, &events, rest),
        "_exec" => parse(cmd, &exec, rest),
        other => {
            eout(&format!("usage: {PROG} [-h] {{init,show,start,resume,status,logs,abort,events,done}} ...\n{PROG}: error: argument cmd: invalid choice: '{other}' (choose from 'init', 'show', 'start', 'resume', 'status', 'logs', 'abort', 'events', 'done', '_exec')"));
            return Ok(2);
        }
    };
    if cmd == "init" {
        return cmd_init(a.pos.first().map(|s| s.as_str()));
    }
    let n_events: i64 = match a.opt("--n") {
        Some(v) => match v.trim().parse() {
            Ok(n) => n,
            Err(_) => usage_error(cmd, &format!("argument --n: invalid int value: '{v}'")),
        },
        None => 50,
    };
    let provider = a.opt("--provider");
    let mut cfg = config(provider)?;
    match cmd {
        "status" => {
            let st = state::State::open(&cfg.runs_root.join("flowrun.db"))?;
            return cmd_status(&st, a.pos.first().map(|s| s.as_str()), a.flag("--json"), a.flag("--timings"));
        }
        "logs" => {
            let st = state::State::open(&cfg.runs_root.join("flowrun.db"))?;
            return cmd_logs(&st, &a.pos[0], a.pos.get(1).map(|s| s.as_str()), a.flag("--follow") || a.flag("-f"));
        }
        "abort" => {
            let rid = &a.pos[0];
            let st = state::State::open(&cfg.runs_root.join("flowrun.db"))?;
            if st.run(rid)?.is_none() {
                out(&format!("no run {rid}"));
                return Ok(1);
            }
            st.request_abort(rid)?;
            out(&format!("abort requested for {rid}; running agents and checks are killed within seconds"));
            return Ok(0);
        }
        "events" => {
            let st = state::State::open(&cfg.runs_root.join("flowrun.db"))?;
            for ev in st.events(&a.pos[0], n_events)? {
                out(&format!("{} {} {} {}", pyfmt::hms(ev.ts), pad(ev.path.as_deref().filter(|p| !p.is_empty()).unwrap_or("-"), 35),
                             pad(&ev.kind, 14), head(ev.detail.as_deref().unwrap_or(""), 160)));
            }
            return Ok(0);
        }
        _ => {}
    }
    if matches!(cmd, "resume" | "_exec") && provider.is_none() {
        // keep the provider that the run was started with, also when FLOW_PROVIDER names another one
        if let Some(p) = state::State::open(&cfg.runs_root.join("flowrun.db"))?.forced_provider(&a.pos[0])? {
            cfg.provider_override = Some(p);
            cfg.provider_forced = true;
        }
    }
    let e = Engine::new(cfg)?;
    match cmd {
        "show" => {
            let vars = parse_vars(&a.all("--var"));
            let f = e.load(&a.pos[0], &vars, "<run_dir>", "<run>")?;
            out(&format!("{}: {}", f.name, f.description));
            print_limits(f.limits.time.map(pyfmt::duration), f.limits.cost_usd.map(pyfmt::usd), &e.no_cost(&f));
            out("");
            print_graph(&f.steps, "");
            Ok(0)
        }
        "start" => {
            if let Some(id) = a.opt("--run-id") {
                let ok = id.chars().next().map_or(false, |c| c.is_ascii_alphanumeric())
                    && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                    && !id.contains("..");
                if !ok {
                    eout(&format!("invalid run id '{id}': use letters, digits, '.', '_' or '-', start with a letter or digit, and no '..'"));
                    return Ok(2);
                }
            }
            let vars = parse_vars(&a.all("--var"));
            let rid = e.start(&a.pos[0], &vars, None, None, None, a.opt("--run-id"))?;
            out(&format!("run {rid}  dir {}", pstr(&e.cfg.runs_root.join(&rid))));
            let no_cost = e.state()?.usage(&rid)?.unwrap_or_default().no_cost;
            if !no_cost.is_empty() {
                eout(&format!("warning: {}", engine::no_cost_warning(&no_cost)));
            }
            if a.flag("--detach") {
                let mut args = vec!["_exec".to_string(), rid.clone()];
                if let Some(p) = provider {
                    args.extend(["--provider".into(), p.into()]);
                }
                let (pid, log) = detach(&args, &e.cfg.runs_root.join("runner-logs"), &rid)?;
                out(&format!("detached pid {pid}"));
                out(&format!("runner log {}", pstr(&log)));
                return Ok(0);
            }
            execute(&e, &rid)
        }
        "resume" | "_exec" => {
            let rid = a.pos[0].clone();
            let st = e.state()?;
            let Some(r) = st.run(&rid)? else {
                eout(&format!("no run {rid}"));
                return Ok(1);
            };
            if r.status == "creating" {
                eout(&format!("run {rid} is still being created (or its creation was interrupted) and cannot run; re-run the same start with --run-id {rid} to finish creating it"));
                return Ok(2);
            }
            if cmd == "resume" {
                if let Some(parent) = &r.parent {
                    eout(&format!("run {rid} is an item of run {parent} (step {}); resume the parent run instead: flowrun resume {parent}",
                                  r.parent_step.as_deref().unwrap_or("None")));
                    return Ok(2);
                }
                let hit = st.usage(&rid)?.unwrap_or_default().limit_hit;
                if r.status == "aborted" || r.abort != 0 {
                    if !a.flag("--force") {
                        eout(&format!("run {rid} was aborted; resume it with --force to clear the abort and continue"));
                        return Ok(3);
                    }
                    let n = e.reopen_aborted(&rid)?;
                    out(&format!("abort cleared for {rid}; {n} skipped step(s) re-opened"));
                } else if !hit.is_empty() && (r.status == "failed" || a.flag("--force")) {
                    if !a.flag("--force") {
                        eout(&format!("run {rid} stopped: {hit}; resume it with --force to let it use its limits once more, on top of what it used"));
                        return Ok(3);
                    }
                    let n = e.reopen_aborted(&rid)?;
                    out(&format!("limits start again for {rid}, on top of what it used; {n} skipped step(s) re-opened"));
                }
                if a.flag("--detach") {
                    let mut args = vec!["_exec".to_string(), rid.clone()];
                    if let Some(p) = provider {
                        args.extend(["--provider".into(), p.into()]);
                    }
                    let (pid, log) = detach(&args, &e.cfg.runs_root.join("runner-logs"), &rid)?;
                    out(&format!("detached pid {pid}"));
                    out(&format!("runner log {}", pstr(&log)));
                    return Ok(0);
                }
            }
            execute(&e, &rid)
        }
        _ => Ok(0),
    }
}

fn main() {
    sys::std_handles_not_inheritable();
    sys::install_signal_handlers();
    let argv: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    let code = match run(argv) {
        Ok(c) => c,
        Err(Error::Flow(m)) => {
            eout(&format!("flow error: {m}"));
            2
        }
        Err(Error::LockHeld(m)) => {
            eout(&format!("run is busy: {m}"));
            4
        }
        Err(Error::Policy(m)) => {
            eout(&format!("provider refused: {m}"));
            2
        }
        Err(Error::Config(m)) => {
            eout(&format!("config error: {m}"));
            2
        }
        Err(Error::Missing(m)) => {
            eout(&format!("error: {m}"));
            2
        }
        Err(Error::Exists(m)) | Err(Error::NotReady(m)) => {
            eout(&m);
            2
        }
        Err(e) => {
            // Python: an uncaught exception (traceback, exit 1)
            eout(&format!("error: {e}"));
            1
        }
    };
    std::process::exit(code);
}
