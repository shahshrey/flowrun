//! The flowrun scheduler: step dependencies, agent / run steps, check loops, retry, groups,
//! for_each batches, abort and resume.
//!
//! Concurrency: sibling steps run on scoped std threads; the scheduler blocks on a channel until a
//! worker finishes (no polling). for_each items run on `parallel` scoped threads pulling a shared
//! queue in item order. All threads share one State (one SQLite connection, cached statements).
use crate::agents::{self as ag, pystrip, AgentSpec};
use crate::err::{Error, R};
use crate::flow::{self as fl, Flow, Kind, Step};
use crate::lock::FileLock;
use crate::pyfmt::{self, dumps_indent1, head, list_repr, posix, pstr, repr, tail, unique};
use crate::sha256;
use crate::state::{is_done, is_ok, State, Stop, F};
use serde_json::{json, Map, Value as J};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

/// Env vars that point at ONE run's files (or one attempt): cleared from the inherited environment.
/// $FLOWRUN: this running flowrun executable (forward slashes); agents record outcomes with
/// `"$FLOWRUN" done pass|retry|fail ...`.
pub fn flowrun_exe() -> String {
    std::env::current_exe().map(|p| posix(pstr(&p))).unwrap_or_else(|_| "flowrun".into())
}

pub const RUN_SCOPED_ENV: [&str; 3] = ["FLOW_OUTCOME", "FLOW_ITERATION", "FLOW_OUTPUTS"];
pub const OUTCOME_PY: &str = include_str!("../outcome.py");

#[derive(Debug, Clone)]
pub struct Config {
    pub home: PathBuf,
    pub flows_dir: PathBuf,
    pub agents_dir: PathBuf,
    pub runs_root: PathBuf,
    pub provider_override: Option<String>,
    /// The override came from --provider or FLOW_PROVIDER, so it also beats a step's own provider.
    pub provider_forced: bool,
    pub command_override: Option<Vec<String>>,
    pub check_timeout_scale: f64,
    pub extra_env: Vec<(String, String)>,
    pub log: bool,
    /// flowrun.toml python (FLOW_PYTHON wins; resolved by the CLI). None: find_python().
    pub python: Option<String>,
    /// flowrun.toml: protocol text, clear_env, [vars], [env].
    pub home_cfg: crate::homecfg::HomeCfg,
}

impl Config {
    pub fn new(home: PathBuf) -> Config {
        Config {
            flows_dir: home.join("flows"),
            agents_dir: home.join("agents"),
            runs_root: home.join("flow-runs"),
            home,
            provider_override: None,
            provider_forced: false,
            command_override: None,
            check_timeout_scale: 1.0,
            extra_env: vec![],
            log: true,
            python: None,
            home_cfg: Default::default(),
        }
    }
}

/// The Python interpreter handed to steps as $PY / {{py}} (checks and .py execs run with it).
/// FLOW_PYTHON wins; else python / python3 / py on PATH (skipping the WindowsApps Store stub).
pub fn find_python() -> String {
    static PY: OnceLock<String> = OnceLock::new();
    PY.get_or_init(|| {
        if let Ok(p) = std::env::var("FLOW_PYTHON") {
            if !p.trim().is_empty() {
                return p;
            }
        }
        for n in ["python", "python3", "py"] {
            if let Some(p) = ag::which(n, None) {
                if !p.to_lowercase().contains("windowsapps") {
                    return pstr(&pyfmt::resolve(Path::new(&p)));
                }
            }
        }
        "python".to_string()
    })
    .clone()
}

struct Sem {
    n: Mutex<i64>,
    cv: Condvar,
}

impl Sem {
    /// None: the run stopped while it waited.
    fn acquire(&self, stopped: &dyn Fn() -> bool) -> Option<SemGuard<'_>> {
        loop {
            let g = self.n.lock().unwrap_or_else(|e| e.into_inner());
            let mut g = self.cv.wait_timeout_while(g, std::time::Duration::from_millis(200), |n| *n <= 0).unwrap_or_else(|e| e.into_inner()).0;
            if *g > 0 {
                *g -= 1;
                return Some(SemGuard(self));
            }
            drop(g);
            if stopped() {
                return None;
            }
        }
    }
}

struct SemGuard<'a>(&'a Sem);

impl Drop for SemGuard<'_> {
    fn drop(&mut self) {
        *self.0.n.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.0.cv.notify_one();
    }
}

type Outcome = (String, String, String); // (pass|fail, failure class, reason)

fn fail(c: &str, r: impl Into<String>) -> Outcome {
    ("fail".into(), c.into(), r.into())
}

fn pass() -> Outcome {
    ("pass".into(), String::new(), String::new())
}

/// What a [steps.check] said about one attempt.
enum Verdict {
    Pass,
    /// Rejected: the text is the feedback for the next attempt.
    Fail(String),
    /// The check itself could not judge (exit 75, reviewer crashed or timed out).
    None(String),
}

/// What came back from a decision model.
enum Reply {
    Answer(J, f64),
    /// The text to judge is missing or empty: asking would only give a made-up answer.
    BadInput(String),
    None(String),
}

/// How often a check that gives no verdict is run before the step fails.
const CHECK_TRIES: u32 = 3;
/// Reasons of a step that was skipped because the whole run stops. A forced resume opens them again.
const ABORTED: &str = "run aborted";
const LIMITED: &str = "run limit reached";
/// How the reason of a step starts that was skipped because a step before it failed.
const AFTER_FAILED: &str = "after failed: ";
/// Exit code of a script (EX_TEMPFAIL) that could not do its job right now.
const TEMPFAIL: i64 = 75;

/// Sleep, but stop early when the run is aborted.
fn pause(secs: f64, aborted: &dyn Fn() -> bool) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs_f64(secs);
    while std::time::Instant::now() < until && !aborted() {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Tell the agent up front how its work is judged, so it can verify before it finishes.
fn acceptance(c: &fl::Check, resolved: &[String]) -> String {
    let mut out = String::from("\n\n## How this step is accepted\n");
    if !resolved.is_empty() {
        out.push_str(&format!("- This command must exit 0 (run it yourself before you finish): {}\n", list_repr(resolved)));
    }
    if let Some(q) = &c.question {
        let about = q.input.as_ref().map(|i| format!(" (about the file {i}; a relative path starts at $RUN_DIR)")).unwrap_or_default();
        out.push_str(&format!("- The answer to this question must be yes{about}: {}\n", q.question));
    }
    if c.agent.is_some() {
        out.push_str(&format!("- Afterwards an independent reviewer judges the result. The reviewer (not you) is asked: {}\n", c.prompt));
    }
    out
}

fn outputs_file(run_dir: &Path, path: &str) -> PathBuf {
    run_dir.join("outputs").join(format!("{}.json", pyfmt::safe_name(path)))
}

/// Start an attempt without the values of an earlier one.
fn clear_outputs(run_dir: &Path, path: &str) -> R<PathBuf> {
    let p = outputs_file(run_dir, path);
    std::fs::create_dir_all(p.parent().unwrap())?;
    match std::fs::remove_file(&p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(p),
    }
}

/// Read and validate what a step reported. The error text is feedback for the next attempt.
fn read_outputs(file: &Path, want: &[(String, fl::OutType)]) -> Result<serde_json::Map<String, J>, String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("outputs file $FLOW_OUTPUTS is missing or unreadable: {e}"))?;
    let d = match serde_json::from_str::<J>(text.trim_start_matches('\u{feff}')) {
        Ok(J::Object(d)) => d,
        Ok(_) => return Err("$FLOW_OUTPUTS must hold one JSON object".into()),
        Err(e) => return Err(format!("$FLOW_OUTPUTS is not valid JSON: {e}")),
    };
    for (k, t) in want {
        match d.get(k) {
            None => return Err(format!("output {} is missing; it must be {}", repr(k), t.describe())),
            Some(v) if !t.accepts(v) => return Err(format!("output {} is {v}; it must be {}", repr(k), t.describe())),
            _ => {}
        }
    }
    if let Some(k) = d.keys().find(|k| !want.iter().any(|(w, _)| w == *k)) {
        return Err(format!("output {} is not declared by this step", repr(k)));
    }
    Ok(d)
}

/// Tell the agent which values to report.
fn outputs_request(want: &[(String, fl::OutType)]) -> String {
    let mut out = String::from("\n\n## Values to report\nBefore you finish, write one JSON object to the file \"$FLOW_OUTPUTS\" with exactly these keys:\n");
    for (k, t) in want {
        out.push_str(&format!("- {k}: {}\n", t.describe()));
    }
    out
}

/// The reviewer's task: the original request, the criteria and how to record a verdict.
fn review_prompt(s: &Step, c: &fl::Check) -> String {
    let mut out = String::from("You are the independent reviewer of a step that another agent did. Judge the result itself; do not change it.\n");
    if !pystrip(&s.prompt).is_empty() {
        out.push_str(&format!("\n### What the other agent was asked to do\n{}\n", pystrip(&s.prompt)));
    }
    out.push_str(&format!("\n### What to judge\n{}\n\n### Your verdict (this replaces the general meaning of `done`)\n\
        - \"$FLOWRUN\" done pass                  approve\n\
        - \"$FLOWRUN\" done fail \"<issues>\"       reject; name every issue and what to change, the author gets this text\n\
        - \"$FLOWRUN\" done retry \"<reason>\"      you could not judge it (a tool or the network failed)\n", c.prompt));
    out
}

pub struct Engine {
    pub cfg: Config,
    state: OnceLock<State>,
    state_init: Mutex<()>,
    pub agents: Vec<AgentSpec>,
    decider: ag::Decider,
    providers: toml::Table,
    agent_names: HashSet<String>,
    sems: HashMap<String, Sem>,
    global_sem: Option<Sem>,
    session_locks: Mutex<HashMap<(String, String, String), Arc<Mutex<()>>>>,
    depth: Mutex<usize>,
    snapshots: Mutex<HashMap<String, Arc<Flow>>>,
    base_env: Vec<(String, String)>,
    flow_done: OnceLock<String>,
}

fn panic_msg(p: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic".into()
    }
}

/// os.environ-style key equality (case-insensitive on Windows).
fn key_eq(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

pub fn env_set(env: &mut Vec<(String, String)>, k: &str, v: impl Into<String>) {
    let v = v.into();
    if let Some(e) = env.iter_mut().find(|(x, _)| key_eq(x, k)) {
        e.1 = v;
    } else {
        env.push((k.to_string(), v));
    }
}

fn env_del(env: &mut Vec<(String, String)>, k: &str) {
    env.retain(|(x, _)| !key_eq(x, k));
}

fn now() -> f64 {
    pyfmt::now()
}

impl Engine {
    pub fn new(mut cfg: Config) -> R<Engine> {
        // Every path handed to agents and checks must be absolute (agents run with cwd = <run_dir>/work).
        cfg.home = pyfmt::resolve(&cfg.home);
        cfg.flows_dir = pyfmt::resolve(&cfg.flows_dir);
        cfg.agents_dir = pyfmt::resolve(&cfg.agents_dir);
        cfg.runs_root = pyfmt::resolve(&cfg.runs_root);
        let agents = ag::load_agents(&cfg.agents_dir, cfg.provider_override.as_deref(), cfg.command_override.as_deref())?;
        let decider = ag::load_decider(&cfg.agents_dir)?;
        let providers = ag::load_providers(&cfg.agents_dir)?;
        let sems = agents.iter().map(|a| (a.name.clone(), Sem { n: Mutex::new(a.max_parallel), cv: Condvar::new() })).collect();
        let agent_names = agents.iter().map(|a| a.name.clone()).collect();
        let base_env: Vec<(String, String)> = match &cfg.home_cfg.inherit_env {
            Some(allow) => std::env::vars()
                .filter(|(k, _)| allow.iter().any(|a| if cfg!(windows) { a.eq_ignore_ascii_case(k) } else { a == k }))
                .collect(),
            None => std::env::vars().collect(),
        };
        let global_sem = cfg.home_cfg.max_parallel.map(|n| Sem { n: Mutex::new(n.max(1)), cv: Condvar::new() });
        Ok(Engine {
            cfg,
            state: OnceLock::new(),
            state_init: Mutex::new(()),
            agents,
            decider,
            providers,
            agent_names,
            sems,
            global_sem,
            session_locks: Mutex::new(HashMap::new()),
            depth: Mutex::new(0),
            snapshots: Mutex::new(HashMap::new()),
            base_env,
            flow_done: OnceLock::new(),
        })
    }

    /// Opened on first use: `show` never creates run state.
    pub fn state(&self) -> R<&State> {
        if let Some(s) = self.state.get() {
            return Ok(s);
        }
        let _g = self.state_init.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = self.state.get() {
            return Ok(s);
        }
        let s = State::open(&self.cfg.runs_root.join("flowrun.db"))?;
        let _ = self.state.set(s);
        Ok(self.state.get().unwrap())
    }

    fn st(&self) -> &State {
        self.state().expect("state opened")
    }

    pub fn close(&self) {
        if let Some(s) = self.state.get() {
            s.close();
        }
    }

    pub fn agent(&self, name: &str) -> Option<&AgentSpec> {
        self.agents.iter().find(|a| a.name == name)
    }

    // ------------------------------------------------------------------ helpers
    /// Progress line on stdout. Never fails.
    pub fn say(&self, msg: &str) {
        if !self.cfg.log {
            return;
        }
        use std::io::Write;
        let line = format!("[{}] {msg}\n", pyfmt::hms(now()));
        let out = std::io::stdout();
        let mut l = out.lock();
        let _ = l.write_all(line.as_bytes());
        let _ = l.flush();
    }

    /// The Python given to steps: flowrun.toml `python` (unless FLOW_PYTHON is set), else find_python().
    pub fn python(&self) -> String {
        self.cfg.python.clone().unwrap_or_else(find_python)
    }

    fn core_builtins(&self, run_dir: &str, run_id: &str) -> Vec<(String, String)> {
        vec![
            ("home".into(), posix(pstr(&self.cfg.home))),
            ("run_dir".into(), posix(run_dir)),
            ("py".into(), posix(self.python())),
            ("run_id".into(), run_id.into()),
        ]
    }

    /// flowrun.toml [vars] and [env], expanded for one run (validated when the config was loaded).
    fn home_expanded(&self, run_dir: &str, run_id: &str) -> (Vec<(String, String)>, Vec<(String, String)>) {
        let hc = &self.cfg.home_cfg;
        if hc.vars.is_empty() && hc.env.is_empty() {
            return (vec![], vec![]);
        }
        let mut b = self.core_builtins(run_dir, run_id);
        b.push(("home_native".into(), pstr(&self.cfg.home)));
        hc.expand(&b).unwrap_or_default()
    }

    /// Placeholders every flow gets: home, run_dir, py, run_id + flowrun.toml [vars].
    pub fn builtins(&self, run_dir: &str, run_id: &str) -> Vec<(String, String)> {
        let mut b = self.core_builtins(run_dir, run_id);
        b.extend(self.home_expanded(run_dir, run_id).0);
        b
    }

    pub fn new_run_id(&self, flow: &str) -> String {
        const AL: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
        let mut r = pyfmt::rand_u64();
        let sfx: String = (0..4).map(|_| {
            let c = AL[(r % 36) as usize] as char;
            r /= 36;
            c
        }).collect();
        format!("{flow}-{}-{sfx}", pyfmt::compact_stamp(now()))
    }

    pub fn flow_path(&self, name: &str) -> R<PathBuf> {
        let p = self.cfg.flows_dir.join(format!("{name}.toml"));
        if !p.exists() {
            return Err(Error::Flow(format!("flow {} not found in {}", repr(name), self.cfg.flows_dir.display())));
        }
        Ok(p)
    }

    pub fn load(&self, name_or_path: &str, vars: &[(String, String)], run_dir: &str, run_id: &str) -> R<Flow> {
        let p = Path::new(name_or_path);
        let p = if !name_or_path.is_empty() && p.exists() { p.to_path_buf() } else { self.flow_path(name_or_path)? };
        let f = fl::load(&p, vars, &self.builtins(run_dir, run_id), Some(&self.agent_names))?;
        self.check_threads(&f.steps, &f.name, &mut HashMap::new())?;
        Ok(f)
    }

    fn forced_provider(&self) -> Option<&str> {
        self.cfg.provider_override.as_deref().filter(|_| self.cfg.provider_forced)
    }

    /// An agent with the CLI, model, effort and context that a step (or its reviewer) runs it with.
    fn spec_for(&self, agent: &str, cli: &fl::Cli) -> Option<AgentSpec> {
        let mut spec = ag::for_step(self.agent(agent)?, cli, self.cfg.home_cfg.provider.as_deref(), self.forced_provider(), &self.providers);
        if !spec.command.is_empty() {
            spec.command = self.resolve_cmd(&spec.command);
        }
        Some(spec)
    }

    /// One CLI cannot continue another CLI's conversation.
    fn check_threads(&self, steps: &[Step], flow: &str, seen: &mut HashMap<(String, String), (String, String)>) -> R<()> {
        for s in steps {
            if let (Some(a), Some(t)) = (s.agent(), s.thread()) {
                let provider = self.spec_for(a, &s.cli).map(|x| x.provider).unwrap_or_default();
                let first = seen.entry((a.into(), t.into())).or_insert((s.id.clone(), provider.clone()));
                if first.1 != provider {
                    return Err(Error::Flow(format!("{flow}: steps {} ({}) and {} ({provider}) share thread {}, but a conversation cannot move to another CLI",
                                                   first.0, first.1, s.id, repr(t))));
                }
            }
            self.check_threads(&s.loop_steps, flow, seen)?;
        }
        Ok(())
    }

    /// $FLOW_DONE: outcome.py next to the exe, else a copy materialized under the runs root.
    fn flow_done(&self) -> String {
        self.flow_done
            .get_or_init(|| {
                if let Some(d) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
                    let p = d.join("outcome.py");
                    if p.is_file() {
                        return posix(pstr(&p));
                    }
                }
                let p = self.cfg.runs_root.join(".flowrun").join("outcome.py");
                let same = std::fs::read(&p).map(|b| b == OUTCOME_PY.as_bytes()).unwrap_or(false);
                if !same {
                    let _ = std::fs::create_dir_all(p.parent().unwrap());
                    let tmp = p.with_extension(format!("py.{}.tmp", std::process::id()));
                    if std::fs::write(&tmp, OUTCOME_PY).is_ok() && std::fs::rename(&tmp, &p).is_err() {
                        let _ = std::fs::remove_file(&tmp);
                    }
                }
                posix(pstr(&p))
            })
            .clone()
    }

    pub fn env(&self, run_dir: &Path, run_id: &str, path: &str, extra: &[(&str, String)]) -> Vec<(String, String)> {
        let mut e = self.base_env.clone();
        let m = pstr(run_dir);
        for (k, v) in [
            ("FLOW_HOME", posix(pstr(&self.cfg.home))),
            ("RUN_DIR", posix(&m)),
            ("RUN_JSON", posix(pstr(&run_dir.join("run.json")))),
            ("PY", posix(self.python())),
            ("FLOW_DONE", self.flow_done()),
            ("FLOWRUN", flowrun_exe()),
            ("FLOW_RUN_ID", run_id.to_string()),
            ("FLOW_STEP", path.to_string()),
            ("FLOW_RUN_DIR", m.clone()),
            ("PYTHONUTF8", "1".into()),
            ("PYTHONIOENCODING", "utf-8".into()),
            ("ENABLE_CLAUDEAI_MCP_SERVERS", "false".into()),
        ] {
            env_set(&mut e, k, v);
        }
        for k in RUN_SCOPED_ENV {
            env_del(&mut e, k);
        }
        for k in &self.cfg.home_cfg.clear_env {
            env_del(&mut e, k);
        }
        for (k, v) in self.home_expanded(&m, run_id).1 {
            env_set(&mut e, &k, v);
        }
        for (k, v) in &self.cfg.extra_env {
            env_set(&mut e, k, v.clone());
        }
        for (k, v) in extra {
            env_set(&mut e, k, v.clone());
        }
        e
    }

    // ------------------------------------------------------------------ start / resume
    /// Create the run (validates the flow first) and return its id. Does not execute.
    pub fn start(&self, name: &str, vars: &[(String, String)], parent: Option<&str>, parent_step: Option<&str>,
                 item_index: Option<i64>, run_id: Option<&str>) -> R<String> {
        let rid = match run_id {
            Some(r) => r.to_string(),
            None => self.new_run_id(name),
        };
        let run_dir = self.cfg.runs_root.join(&rid);
        let run_dir_s = pstr(&run_dir);
        let f = self.load(name, vars, &run_dir_s, &rid)?; // raises before anything is created
        let vars_j = J::Object(vars.iter().map(|(k, v)| (k.clone(), J::String(v.clone()))).collect::<Map<_, _>>());
        let _lock = FileLock::acquire(&self.cfg.runs_root.join(".locks").join(format!("{rid}.create.lock")))?;
        let st = self.state()?;
        if parent.is_none() && st.run(&rid)?.is_none() {
            self.check_first_agents(&f.steps, &self.env(&run_dir, &rid, "", &[]))?;
        }
        st.reserve_run(&rid, &f.name, &vars_j, &run_dir_s, parent, parent_step, item_index)?;
        st.set_limits(&rid, &f.limits)?;
        st.set_no_cost(&rid, &self.no_cost(&f))?;
        if let Some(p) = self.forced_provider() {
            st.set_forced_provider(&rid, p)?;
        }
        if run_dir.is_dir() {
            if run_id.is_none() {
                return Err(Error::Exists(format!("{}: {}", if cfg!(windows) { "[WinError 183] Cannot create a file when that file already exists" } else { "[Errno 17] File exists" }, repr(&run_dir_s))));
            }
        } else {
            std::fs::create_dir_all(&run_dir).map_err(|e| Error::Other(format!("{}: {}", ag::py_oserror(&e), repr(&run_dir_s))))?;
        }
        let ftext = pyfmt::read_text_lossy(&f.path)?;
        let mut snapshots = vec![("flow.toml", ftext), ("vars.json", dumps_indent1(&vars_j))];
        if !f.prompt_files.is_empty() {
            let mut pm = Map::new();
            for (k, v) in &f.prompt_files {
                pm.insert(k.clone(), J::String(v.clone()));
            }
            snapshots.push(("prompts.json", dumps_indent1(&J::Object(pm))));
        }
        for (fname, text) in snapshots {
            let tmp = run_dir.join(format!("{fname}.tmp"));
            pyfmt::write_text(&tmp, &text)?;
            std::fs::rename(&tmp, run_dir.join(fname))?;
        }
        st.publish_run(&rid, &json!({"flow": f.name, "vars": vars_j}))?;
        Ok(rid)
    }

    /// Refuse a run that is certain to fail at once because an agent's program is missing. Only steps that
    /// start first count: a later step may not be needed, or a step before it may install the program.
    fn check_first_agents(&self, steps: &[Step], env: &[(String, String)]) -> R<()> {
        for s in steps.iter().filter(|s| s.after.is_empty() && s.when.is_none() && !s.is_finally()) {
            if let Some(why) = s.agent().and_then(|a| self.spec_for(a, &s.cli)).and_then(|spec| ag::missing_tool(&spec, env)) {
                return Err(Error::Missing(why));
            }
            self.check_first_agents(&s.loop_steps, env)?;
        }
        Ok(())
    }

    pub fn snapshot_flow(&self, rid: &str) -> R<Arc<Flow>> {
        if let Some(f) = self.snapshots.lock().unwrap_or_else(|e| e.into_inner()).get(rid) {
            return Ok(f.clone());
        }
        let r = self.state()?.run(rid)?.ok_or_else(|| Error::Other(format!("'no run {rid}'")))?;
        let vars: Vec<(String, String)> = match serde_json::from_str::<J>(&r.vars) {
            Ok(J::Object(m)) => m.iter().map(|(k, v)| (k.clone(), pyfmt::json_str(v))).collect(),
            _ => vec![],
        };
        let run_dir = PathBuf::from(&r.run_dir);
        let frozen_prompts: HashMap<String, String> = {
            let pp = run_dir.join("prompts.json");
            if pp.is_file() {
                let raw = std::fs::read_to_string(&pp)
                    .map_err(|e| Error::Flow(format!("{}: {e}", pp.display())))?;
                serde_json::from_str::<HashMap<String, String>>(&raw)
                    .map_err(|e| Error::Flow(format!("{}: invalid prompts snapshot: {e}", pp.display())))?
            } else {
                HashMap::new()
            }
        };
        let f = Arc::new(fl::load_with_prompts(&run_dir.join("flow.toml"), &vars, &self.builtins(&r.run_dir, rid),
                                               Some(&self.agent_names), Some(&frozen_prompts))?);
        self.snapshots.lock().unwrap_or_else(|e| e.into_inner()).insert(rid.to_string(), f.clone());
        Ok(f)
    }

    fn refuse_creating(r: &crate::state::RunRow) -> R<()> {
        if r.status == "creating" {
            return Err(Error::NotReady(format!(
                "run {} is still being created (or its creation was interrupted) and cannot run; re-run the same start (e.g. flowrun start <flow> --run-id {}) to finish creating it",
                r.id, r.id)));
        }
        Ok(())
    }

    /// Run (or resume) a run to the end. Returns the final run status.
    pub fn execute(&self, rid: &str) -> R<String> {
        let r = self.state()?.run(rid)?.ok_or_else(|| Error::Other(format!("'no run {rid}'")))?;
        Self::refuse_creating(&r)?;
        *self.depth.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        let res = self.execute_inner(rid, Path::new(&r.run_dir));
        let mut d = self.depth.lock().unwrap_or_else(|e| e.into_inner());
        *d -= 1;
        if *d == 0 {
            drop(d);
            self.close();
        }
        res
    }

    /// Forced resume of a run that was aborted or reached a limit: clear that, and re-open what it
    /// skipped. If a limit is used up, the run may use its limits once more on top of what it used.
    pub fn reopen_aborted(&self, rid: &str) -> R<i64> {
        let r = self.state()?.run(rid)?.ok_or_else(|| Error::Other(format!("'no run {rid}'")))?;
        let _l = FileLock::acquire(&Path::new(&r.run_dir).join(".runner.lock"))?;
        let st = self.st();
        st.tx(|| self.reopen_aborted_tx(rid))
    }

    fn reopen_aborted_tx(&self, rid: &str) -> R<i64> {
        let st = self.st();
        let _ = self.snapshot_flow(rid)?;
        st.clear_abort(rid)?;
        let mut renewed = false;
        let mut n = 0i64;
        let mut todo = vec![rid.to_string()];
        while let Some(r) = todo.pop() {
            let u = st.usage(&r)?.unwrap_or_default();
            let hit = !u.limit_hit.is_empty();
            if hit && r != rid {
                continue; // an item that failed on its own limit stays failed
            }
            if hit || u.used_up() {
                st.set_limits(&r, &self.snapshot_flow(&r)?.limits)?;
                renewed |= r == rid;
            }
            let kids = st.tx(|| {
                let mut rows: Vec<(String, String)> = st
                    .q("select path, reason from steps where run = ? and status = 'skipped' and reason in (?, ?, 'never became ready')", &[r.as_str().into(), ABORTED.into(), LIMITED.into()])?
                    .iter()
                    .map(|x| (x[0].s(), x[1].s()))
                    .collect();
                let row_r = st.run(&r)?;
                if r != rid && row_r.as_ref().is_some_and(|x| x.status != "aborted") && !rows.iter().any(|x| x.1 == ABORTED || x.1 == LIMITED) {
                    rows.clear(); // a descendant the abort never reached
                }
                let mut reopened: Vec<String> = vec![];
                let mut seen = HashSet::new();
                for (p, _) in &rows {
                    if seen.insert(p.clone()) {
                        reopened.push(p.clone());
                    }
                }
                for p in &reopened {
                    st.update_step(&r, p, &[F::Status("pending"), F::Reason(String::new()), F::Finished(None)])?;
                }
                if !rows.is_empty() {
                    let finallys = self.finally_paths(&r)?;
                    for row in st.q("select path from steps where run = ? and status = 'skipped'", &[r.as_str().into()])? {
                        let p = row[0].s();
                        let pre = format!("{p}/");
                        if reopened.iter().any(|x| x.starts_with(&pre)) {
                            st.update_step(&r, &p, &[F::Status("pending"), F::Reason(String::new()), F::Finished(None)])?;
                            if seen.insert(p.clone()) {
                                reopened.push(p);
                            }
                        }
                    }
                    let done: HashSet<String> = st.steps(&r)?.into_iter().filter(|x| is_done(&x.status)).map(|x| x.path).collect();
                    for (p, waits_for) in finallys {
                        // it ran after the stop; run it again only if work before it goes on
                        if !seen.contains(&p) && done.contains(&p) && waits_for.iter().any(|x| seen.contains(x)) {
                            st.update_step(&r, &p, &[F::Status("pending"), F::Reason(String::new()), F::Finished(None), F::Started(None),
                                                    F::Attempts(0), F::CheckAttempts(0), F::Outcome(""), F::FailureClass(String::new()),
                                                    F::Feedback(String::new()), F::Phase("")])?;
                            seen.insert(p.clone());
                            reopened.push(p);
                            n += 1;
                        }
                    }
                }
                n += rows.len() as i64;
                Ok(st.q("select id, status from runs where parent = ?", &[r.as_str().into()])?.iter().map(|x| x[0].s()).collect::<Vec<_>>())
            })?;
            todo.extend(kids);
        }
        st.event_j(rid, None, if renewed { "limits_renewed" } else { "abort_cleared" }, &json!({"reopened_steps": n}))?;
        Ok(n)
    }

    /// Every finally step with the steps that come before it.
    fn finally_paths(&self, rid: &str) -> R<Vec<(String, Vec<String>)>> {
        let mut out = vec![];
        let f = self.snapshot_flow(rid)?;
        fn walk(steps: &[Step], prefix: &str, out: &mut Vec<(String, Vec<String>)>) {
            for s in steps {
                if s.is_finally() {
                    let mut before = s.after.clone();
                    let mut i = 0;
                    while i < before.len() {
                        for a in steps.iter().filter(|x| x.id == before[i]).flat_map(|x| x.after.clone()).collect::<Vec<_>>() {
                            if !before.contains(&a) {
                                before.push(a);
                            }
                        }
                        i += 1;
                    }
                    out.push((format!("{prefix}{}", s.id), before.iter().map(|a| format!("{prefix}{a}")).collect()));
                }
                walk(&s.loop_steps, &format!("{prefix}{}/", s.id), out);
            }
        }
        walk(&f.steps, "", &mut out);
        Ok(out)
    }

    fn execute_inner(&self, rid: &str, run_dir: &Path) -> R<String> {
        let _lock = FileLock::acquire(&run_dir.join(".runner.lock"))?;
        let st = self.st();
        if let Some(r) = st.run(rid)? {
            Self::refuse_creating(&r)?; // re-read under the lock: nothing changed yet
        }
        self.end_leftovers(rid, run_dir)?;
        if let Some(p) = self.forced_provider() {
            st.set_forced_provider(rid, p)?;
        }
        let f = self.snapshot_flow(rid)?;
        let n = st.reset_running(rid)?;
        if n > 0 {
            st.event_j(rid, None, "resumed", &json!({"reset_running": n}))?;
            self.say(&format!("{rid}: resumed, {n} interrupted step(s) back to pending"));
        }
        let no_cost = self.no_cost(&f);
        let changed = st.usage(rid)?.is_some_and(|u| u.no_cost != no_cost); // resumed with another --provider
        st.set_no_cost(rid, &no_cost)?;
        if !no_cost.is_empty() && (changed || st.run(rid)?.is_some_and(|r| r.parent.is_some())) {
            self.say(&format!("{rid}: warning: {}", no_cost_warning(&no_cost))); // `start` told the rest
        }
        st.start_clock(rid)?;
        st.set_run(rid, "running", "")?;
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> R<(String, String)> {
            let (mut status, mut reason) = self.run_steps(rid, run_dir, &f.steps, "", "")?;
            if status == "passed" {
                let not_ok: Vec<String> = st.steps(rid)?.into_iter().filter(|x| !is_ok(&x.status)).map(|x| x.path).collect();
                if !not_ok.is_empty() {
                    status = "failed".into();
                    reason = format!("steps not passed: {}", list_repr(&not_ok[..not_ok.len().min(10)]));
                }
            }
            Ok((status, reason))
        }));
        let (mut status, mut reason) = match res {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => {
                st.event(rid, None, "engine_error", &format!("Traceback: {e}"))?;
                ("failed".into(), format!("engine error: {e}"))
            }
            Err(p) => {
                let m = panic_msg(&*p);
                st.event(rid, None, "engine_error", &format!("panic: {m}"))?;
                ("failed".into(), format!("engine error: {m}"))
            }
        };
        if status != "passed" {
            match st.stopping(rid)? {
                Some(Stop::Limit { run, reason: limit }) if run == rid => {
                    // keep what failed for another reason
                    reason = if status == "failed" { format!("{limit}; {reason}") } else { limit };
                    status = "failed".into();
                }
                // an item whose own work failed, and nothing in it was stopped
                Some(Stop::Limit { .. }) if status == "failed" && !st.steps(rid)?.iter().any(|x| x.status == "skipped" && x.reason == LIMITED) => {}
                Some(stop) => {
                    status = "aborted".into();
                    if let Stop::Limit { run, reason: limit } = stop {
                        reason = format!("stopped with run {run}: {limit}");
                    } else if reason.is_empty() {
                        reason = "aborted by request".into();
                    }
                }
                None => {}
            }
        }
        st.stop_clock(rid)?;
        st.set_run(rid, &status, &reason)?;
        st.event_j(rid, None, "finished", &json!({"status": status, "reason": reason}))?;
        self.write_status(rid, run_dir)?;
        self.say(&format!("{rid}: {status}{}", if reason.is_empty() { String::new() } else { format!(" ({reason})") }));
        Ok(status)
    }

    /// A runner that was killed can leave agents and commands running. End them, also those of the
    /// runs below this one, before anything starts.
    fn end_leftovers(&self, rid: &str, run_dir: &Path) -> R<()> {
        self.tell_ended(rid, crate::leftover::end_interrupted(&run_dir.join("logs"))?)?;
        for c in self.st().children_of(rid)? {
            self.end_leftovers(&c.id, Path::new(&c.run_dir))?;
        }
        Ok(())
    }

    /// This work starts again: end what it left in the background before the run was resumed.
    fn end_old(&self, rid: &str, run_dir: &Path, work: &str) -> R<()> {
        self.tell_ended(rid, crate::leftover::end_old(&run_dir.join("logs"), work)?)
    }

    fn tell_ended(&self, rid: &str, ended: Vec<(String, u32)>) -> R<()> {
        for (step, pid) in ended {
            self.st().event_j(rid, Some(&step), "leftover_ended", &json!({"pid": pid}))?;
            self.say(&format!("{rid} {step}: ended what was still running from before flowrun stopped (pid {pid})"));
        }
        Ok(())
    }

    fn write_status(&self, rid: &str, run_dir: &Path) -> R<()> {
        let st = self.st();
        let r = st.run(rid)?;
        let steps: Vec<J> = st
            .steps(rid)?
            .into_iter()
            .map(|s| json!({"path": s.path, "status": s.status, "attempts": s.attempts, "check_attempts": s.check_attempts,
                            "failure_class": s.failure_class, "reason": s.reason}))
            .collect();
        let d = json!({
            "run": rid,
            "status": r.as_ref().map(|x| x.status.clone()).unwrap_or_else(|| "?".into()),
            "reason": r.as_ref().map(|x| x.reason.clone()).unwrap_or_default(),
            "steps": steps,
        });
        let tmp = run_dir.join("flow_status.json.tmp");
        pyfmt::write_text(&tmp, &dumps_indent1(&d))?;
        std::fs::rename(&tmp, run_dir.join("flow_status.json"))?;
        Ok(())
    }

    // ------------------------------------------------------------------ the DAG
    /// Run a list of sibling steps to completion. (status, reason): passed only when every step
    /// ended passed or soft_failed.
    fn run_steps(&self, rid: &str, run_dir: &Path, steps: &[Step], prefix: &str, feedback: &str) -> R<(String, String)> {
        let st = self.st();
        st.tx(|| {
            for s in steps {
                st.ensure_step(rid, &format!("{prefix}{}", s.id))?;
            }
            Ok(())
        })?;
        let mut crashed: HashMap<String, String> = HashMap::new();
        let status_of = |sid: &str, crashed: &HashMap<String, String>| -> R<String> {
            if crashed.contains_key(sid) {
                return Ok("failed".into());
            }
            Ok(st.step(rid, &format!("{prefix}{sid}"))?.status)
        };
        let by_id: HashMap<&str, &Step> = steps.iter().map(|s| (s.id.as_str(), s)).collect();
        std::thread::scope(|sc| -> R<()> {
            let (tx, rx) = std::sync::mpsc::channel::<(String, Result<R<()>, String>)>();
            let mut running: HashSet<String> = HashSet::new();
            loop {
                let aborting = st.stopping(rid)?.is_some();
                let mut progressed = false;
                // statuses of this list, refreshed per scan; this thread's own writes update it
                let mut stat: HashMap<String, String> = HashMap::new();
                let all = st.step_statuses(rid)?;
                for s in steps {
                    let v = if crashed.contains_key(&s.id) { "failed".into() } else { all.get(&format!("{prefix}{}", s.id)).cloned().unwrap_or_default() };
                    stat.insert(s.id.clone(), v);
                }
                for s in steps {
                    if stat[&s.id] != "pending" || running.contains(&s.id) {
                        continue;
                    }
                    let needs: Vec<&str> = s.after.iter().map(|n| stat.get(n).map(|x| x.as_str()).unwrap_or("")).collect();
                    if needs.iter().any(|n| !is_done(n)) {
                        continue;
                    }
                    let bad: Vec<String> = s.after.iter().zip(&needs).filter(|(_, x)| !is_ok(x)).map(|(n, _)| n.clone()).collect();
                    let path = format!("{prefix}{}", s.id);
                    // behind a step that failed by itself: not the stop's doing, and a forced resume leaves it
                    let mut failed_before = false;
                    for n in bad.iter().filter(|_| aborting) {
                        failed_before |= stat[n] == "failed" || st.step(rid, &format!("{prefix}{n}"))?.reason.starts_with(AFTER_FAILED);
                    }
                    if aborting && !failed_before && !s.is_finally() {
                        self.finish(rid, &path, "skipped", &[F::Reason(self.stop_word(rid)?.into())])?;
                        stat.insert(s.id.clone(), "skipped".into());
                        progressed = true;
                        continue;
                    }
                    if !bad.is_empty() && !s.is_finally() {
                        self.finish(rid, &path, "skipped", &[F::Reason(format!("{AFTER_FAILED}{}", list_repr(&bad)))])?;
                        stat.insert(s.id.clone(), "skipped".into());
                        progressed = true;
                        continue;
                    }
                    if self.group_stopped(s, steps, &stat) {
                        let r = format!("group {} stopped", s.group.as_deref().unwrap_or(""));
                        self.finish(rid, &path, "skipped", &[F::Reason(r)])?;
                        stat.insert(s.id.clone(), "skipped".into());
                        progressed = true;
                        continue;
                    }
                    if let Some(why) = self.not_needed(rid, s, prefix, &needs)? {
                        self.finish(rid, &path, "not_needed", &[F::Reason(why)])?;
                        stat.insert(s.id.clone(), "not_needed".into());
                        progressed = true;
                        continue;
                    }
                    st.update_step(rid, &path, &[F::Status("running"), F::Started(Some(now()))])?;
                    stat.insert(s.id.clone(), "running".into());
                    running.insert(s.id.clone());
                    let tx = tx.clone();
                    let sid = s.id.clone();
                    let step: &Step = by_id[s.id.as_str()];
                    // Loop feedback goes to the first steps only, so a later reviewer judges afresh.
                    let feedback = if s.after.is_empty() { feedback } else { "" };
                    std::thread::Builder::new()
                        .name(format!("flow-{}", tail(rid, 4)))
                        .spawn_scoped(sc, move || {
                            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run_step_safe(rid, run_dir, step, prefix, feedback)))
                                .map_err(|p| panic_msg(&*p));
                            let _ = tx.send((sid, r));
                        })
                        .map_err(|e| Error::Other(format!("can't start new thread: {e}")))?;
                    progressed = true;
                }
                if running.is_empty() {
                    if progressed {
                        continue;
                    }
                    break;
                }
                let (sid, res) = rx.recv().map_err(|e| Error::Other(e.to_string()))?;
                running.remove(&sid);
                let path = format!("{prefix}{sid}");
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => self.worker_died(rid, &path, &e.to_string(), &mut crashed, &sid),
                    Err(m) => self.worker_died(rid, &path, &m, &mut crashed, &sid),
                }
                let x = status_of(&sid, &crashed)?;
                if !is_done(&x) {
                    self.worker_died(rid, &path, &format!("worker left the step {x}"), &mut crashed, &sid);
                }
            }
            Ok(())
        })?;
        // Anything never started (unreachable) is skipped.
        for s in steps {
            if status_of(&s.id, &crashed)? == "pending" {
                self.finish(rid, &format!("{prefix}{}", s.id), "skipped", &[F::Reason("never became ready".into())])?;
            }
        }
        let mut stats = vec![];
        for s in steps {
            stats.push((s.id.clone(), status_of(&s.id, &crashed)?));
        }
        let failed: Vec<&String> = stats.iter().filter(|(_, x)| !is_done(x) || x == "failed").map(|(i, _)| i).collect();
        let skipped: Vec<String> = stats.iter().filter(|(_, x)| x == "skipped").map(|(i, _)| i.clone()).collect();
        if let Some(first) = failed.first() {
            if let Some(c) = crashed.get(*first) {
                return Ok(("failed".into(), head(&format!("{first}: {c}"), 500).to_string()));
            }
            let row = st.step(rid, &format!("{prefix}{first}"))?;
            return Ok(("failed".into(), head(&format!("{first}: {}", row.reason), 500).to_string()));
        }
        if !skipped.is_empty() && st.stopping(rid)?.is_none() {
            return Ok(("failed".into(), format!("skipped: {}", list_repr(&skipped))));
        }
        if !skipped.is_empty() {
            return Ok(("aborted".into(), self.stop_word(rid)?.into()));
        }
        if stats.iter().any(|(_, x)| !is_ok(x)) {
            return Ok(("failed".into(), "a step ended without an OK status".into()));
        }
        Ok(("passed".into(), String::new()))
    }

    fn worker_died(&self, rid: &str, path: &str, e: &str, crashed: &mut HashMap<String, String>, sid: &str) {
        let st = self.st();
        let r = st.event(rid, Some(path), "engine_error", e).and_then(|_| {
            self.finish(rid, path, "failed", &[F::FailureClass("hard".into()), F::Reason(head(&format!("engine error: {e}"), 1000).to_string())])
        });
        if let Err(e2) = r {
            crashed.insert(sid.to_string(), format!("engine error: {e}; recording it failed: {e2}"));
        }
    }

    fn group_members<'a>(&self, group_name: &str, steps: &'a [Step]) -> Vec<&'a Step> {
        steps.iter().filter(|s| s.group.as_deref() == Some(group_name)).collect()
    }

    fn group_stopped(&self, s: &Step, steps: &[Step], stat: &HashMap<String, String>) -> bool {
        let Some(r) = s.group.as_deref().filter(|r| !r.is_empty()) else { return false };
        self.group_members(r, steps)
            .iter()
            .any(|m| stat.get(&m.id).map(|x| x.as_str()) == Some("failed") && m.on_fail.as_deref() == Some("stop_group"))
    }

    fn finish(&self, rid: &str, path: &str, status: &str, kw: &[F]) -> R<()> {
        let st = self.st();
        let mut all = vec![F::StatusS(status.to_string()), F::Finished(Some(now()))];
        all.extend(kw.iter().cloned());
        let reason = kw.iter().find_map(|f| if let F::Reason(r) = f { Some(r.clone()) } else { None }).unwrap_or_default();
        st.tx(|| {
            st.update_step(rid, path, &all)?;
            st.event(rid, Some(path), status, &reason)
        })?;
        self.say(&format!("{rid} {path}: {status}{}", if reason.is_empty() { String::new() } else { format!(" - {reason}") }));
        Ok(())
    }

    /// Fill in `{{steps.<id>.<output>}}`. The nearest step with that id wins, from the step's own
    /// list outwards; a step that did not pass (for example not needed) has empty values.
    fn render(&self, rid: &str, prefix: &str, text: &str) -> R<String> {
        fl::render_refs(text, &mut |id, name| self.output(rid, prefix, id, name))
    }

    fn output(&self, rid: &str, prefix: &str, id: &str, name: &str) -> R<String> {
        let all = self.st().step_statuses(rid)?;
        let mut pre = prefix;
        let path = loop {
            let p = format!("{pre}{id}");
            if all.contains_key(&p) {
                break p;
            }
            if pre.is_empty() {
                return Err(Error::Other(format!("no step {} to read {name} from", repr(id))));
            }
            pre = pre[..pre.len() - 1].rfind('/').map_or("", |i| &pre[..=i]);
        };
        if all[&path] != "passed" {
            return Ok(String::new());
        }
        let d: J = serde_json::from_str(&self.st().outputs(rid, &path)?).map_err(|e| Error::Other(format!("outputs of {path}: {e}")))?;
        match d.get(name) {
            Some(J::String(s)) => Ok(s.clone()),
            Some(v) => Ok(v.to_string()),
            None => Err(Error::Other(format!("step {path} has no output {}", repr(name)))),
        }
    }

    fn render_step(&self, rid: &str, s: &Step, prefix: &str) -> R<Step> {
        let mut s = s.clone();
        // run_for_each fills item_vars together with the item's {fields}
        let item_vars = s.for_each.as_mut().map(|f| std::mem::take(&mut f.item_vars));
        for t in s.texts_mut() {
            *t = self.render(rid, prefix, t)?;
        }
        if let (Some(f), Some(v)) = (&mut s.for_each, item_vars) {
            f.item_vars = v;
        }
        Ok(s)
    }

    /// Why this ready step need not run, if so.
    fn not_needed(&self, rid: &str, s: &Step, prefix: &str, needs: &[&str]) -> R<Option<String>> {
        if !s.is_finally() && !needs.is_empty() && needs.iter().all(|n| *n == "not_needed") {
            return Ok(Some("nothing it waits for was needed".into()));
        }
        let Some(w) = &s.when else { return Ok(None) };
        let left = self.render(rid, prefix, &w.left)?;
        let right = self.render(rid, prefix, &w.right)?;
        Ok(((left == right) != w.equal).then(|| format!("when {} is false ({} vs {})", w.text(), repr(head(&left, 100)), repr(head(&right, 100)))))
    }

    fn run_step_safe(&self, rid: &str, run_dir: &Path, s: &Step, prefix: &str, feedback: &str) -> R<()> {
        let path = format!("{prefix}{}", s.id);
        let r = self.render_step(rid, s, prefix).and_then(|s| self.run_step(rid, run_dir, &s, prefix, feedback));
        if let Err(Error::LockHeld(m)) = &r {
            // end_old could not clear the way: stop the run, so that a forced resume can still do this step
            self.st().event(rid, Some(&path), "still_running", m)?;
            self.say(&format!("{rid} {path}: {m}"));
            self.st().abort_top(rid)?;
            return self.finish(rid, &path, "skipped", &[F::Reason(self.stop_word(rid)?.into())]);
        }
        if let Err(e) = r {
            let reason = if let Error::Missing(m) = e {
                m
            } else {
                self.st().event(rid, Some(&path), "engine_error", &format!("Traceback: {e}"))?;
                format!("engine error: {e}")
            };
            self.finish(rid, &path, "failed", &[F::FailureClass("hard".into()), F::Reason(reason)])?;
        }
        Ok(())
    }

    /// True when the step must stop: abort, or a limit of the run or a run above it. Finally steps
    /// run on, but they ask too, because that saves the used time. `told` becomes true with the first
    /// yes. While it is false, everything the step started has ended by itself, so its result counts,
    /// even if just that result reached the limit.
    fn abort_probe<'a>(&'a self, rid: &'a str, s: &Step, told: &'a Cell<bool>) -> impl Fn() -> bool + 'a {
        let finally = s.is_finally();
        move || {
            let stop = self.st().stopping(rid).is_ok_and(|x| x.is_some()) && !finally;
            told.set(told.get() || stop);
            stop
        }
    }

    /// The reason of the steps that a stopping run skips.
    fn stop_word(&self, rid: &str) -> R<&'static str> {
        Ok(if matches!(self.st().stopping(rid)?, Some(Stop::Limit { .. })) { LIMITED } else { ABORTED })
    }

    /// What this flow (with its for_each flows) runs that never tells its cost; "" without a cost limit.
    pub fn no_cost(&self, f: &Flow) -> String {
        let mut out = std::collections::BTreeSet::new();
        if f.limits.cost_usd.is_some() {
            self.find_no_cost(&f.steps, &mut HashSet::new(), &mut out);
        }
        out.into_iter().collect::<Vec<_>>().join(", ")
    }

    fn find_no_cost(&self, steps: &[Step], seen: &mut HashSet<String>, out: &mut std::collections::BTreeSet<String>) {
        for s in steps {
            let reviewer = s.check.as_ref().and_then(|c| Some((c.agent.as_deref()?, &c.cli)));
            for (agent, cli) in s.agent().map(|a| (a, &s.cli)).into_iter().chain(reviewer) {
                out.extend(self.spec_for(agent, cli).map(|x| x.provider).filter(|p| !ag::reports_cost(p)));
            }
            if s.decide.is_some() || s.check.as_ref().is_some_and(|c| c.question.is_some()) {
                out.insert("decision models".into());
            }
            if let Some(fe) = s.for_each.as_ref().filter(|fe| seen.insert(fe.flow.clone())) {
                match self.load(&fe.flow, &fe.item_vars, "<run_dir>", "<run>") {
                    Ok(f) => self.find_no_cost(&f.steps, seen, out),
                    Err(_) => out.extend([format!("perhaps flow {} (not readable without its items)", fe.flow)]),
                }
            }
            self.find_no_cost(&s.loop_steps, seen, out);
        }
    }

    // ------------------------------------------------------------------ one step
    fn attempts(s: &Step) -> i64 {
        if let Some(c) = &s.check {
            c.max_attempts.max(1)
        } else if let Some(r) = &s.retry {
            r.max_attempts.max(1)
        } else {
            1
        }
    }

    fn run_step(&self, rid: &str, run_dir: &Path, s: &Step, prefix: &str, outer_feedback: &str) -> R<()> {
        let path = format!("{prefix}{}", s.id);
        match s.kind() {
            Kind::Loop => return self.run_loop(rid, run_dir, s, prefix, outer_feedback),
            Kind::ForEach => return self.run_for_each(rid, run_dir, s, prefix),
            _ => {}
        }
        let st = self.st();
        let row = st.step(rid, &path)?;
        let mut feedback = if row.feedback.is_empty() { outer_feedback.to_string() } else { row.feedback.clone() };
        let mut attempts_done = row.attempts;
        let mut checks_done = row.check_attempts;
        let max_att = Self::attempts(s);
        let soft = s.retry.as_ref().is_some_and(|r| r.on_exhausted == "continue");
        let (mut last_reason, mut last_class) = (row.reason.clone(), row.failure_class.clone());
        let told = Cell::new(false);
        let probe = self.abort_probe(rid, s, &told);
        let abort: Option<&dyn Fn() -> bool> = Some(&probe);
        let aborted = || abort.is_some_and(|f| f());
        let mut resume_check = s.check.is_some() && row.phase == "check"; // stopped while the finished work was judged
        while attempts_done < max_att {
            if aborted() {
                return self.finish(rid, &path, "skipped", &[F::Reason(self.stop_word(rid)?.into())]);
            }
            let n = attempts_done + 1;
            let work_done = std::mem::take(&mut resume_check);
            if !work_done {
                self.end_old(rid, run_dir, &path)?;
                self.end_old(rid, run_dir, &format!("{path}.check"))?;
            }
            st.event_j(rid, Some(&path), if work_done { "check_resumed" } else { "attempt" }, &json!({"n": n}))?;
            let outcome = match s.kind() {
                _ if work_done => Ok(pass()),
                Kind::Run => self.run_cmd(rid, run_dir, s, &path, n, abort),
                Kind::Decide => self.decide(rid, run_dir, s, &path, n, abort),
                _ => self.agent_attempt(rid, run_dir, s, &path, n, &feedback, abort),
            };
            let (mut res, mut fclass, mut reason) = match outcome {
                Ok(o) => o,
                Err(Error::Containment(m)) => self.containment_failed(rid, &path, &m)?,
                Err(e) => return Err(e),
            };
            if res != "pass" && told.get() {
                return self.finish(rid, &path, "skipped", &[F::Reason(self.stop_word(rid)?.into())]);
            }
            if res == "pass" && !work_done && !s.outputs.is_empty() {
                match read_outputs(&outputs_file(run_dir, &path), &s.outputs) {
                    Ok(d) => st.update_step(rid, &path, &[F::Outputs(J::Object(d).to_string())])?,
                    Err(why) => {
                        feedback = why.clone();
                        (res, fclass, reason) = fail("transient", why);
                    }
                }
            }
            if res == "pass" && s.check.is_some() {
                st.update_step(rid, &path, &[F::Phase("check")])?;
                let r = match self.check(rid, run_dir, s, &path, n, abort) {
                    Ok(x) => Some(x),
                    Err(Error::Containment(m)) => {
                        (res, fclass, reason) = self.containment_failed(rid, &path, &m)?;
                        None
                    }
                    Err(e) => return Err(e),
                };
                if let Some(verdict) = r {
                    let ok = matches!(verdict, Verdict::Pass);
                    if !ok && told.get() {
                        return self.finish(rid, &path, "skipped", &[F::CheckAttempts(checks_done), F::Reason(self.stop_word(rid)?.into())]);
                    }
                    let check_out = match verdict {
                        Verdict::Pass => String::new(),
                        Verdict::Fail(out) => out,
                        Verdict::None(why) => return self.no_verdict(rid, &path, n, checks_done, &why),
                    };
                    checks_done += 1;
                    if ok {
                        return self.finish(rid, &path, "passed", &[F::Attempts(n), F::CheckAttempts(checks_done), F::Phase(""), F::Outcome("pass"),
                                                                   F::Feedback(String::new()), F::FailureClass(String::new()), F::Reason(String::new())]);
                    }
                    res = "fail".into();
                    fclass = "check".into();
                    reason = format!("check failed: {}", tail(pystrip(&check_out), 400));
                    feedback = check_out;
                }
            } else if res == "pass" {
                return self.finish(rid, &path, "passed", &[F::Attempts(n), F::CheckAttempts(checks_done), F::Outcome("pass"),
                                                           F::Feedback(String::new()), F::FailureClass(String::new()), F::Reason(String::new())]);
            }
            let _ = res;
            attempts_done = n;
            last_reason = reason.clone();
            last_class = fclass.clone();
            let fb = if feedback.is_empty() { reason.clone() } else { feedback.clone() };
            let fields = [F::Attempts(n), F::CheckAttempts(checks_done), F::Phase(""), F::Outcome("fail"), F::FailureClass(fclass.clone()),
                          F::Reason(head(&reason, 1000).to_string()), F::Feedback(tail(&fb, 6000).to_string())];
            if fclass == "hard" || attempts_done >= max_att {
                return self.finish(rid, &path, if soft { "soft_failed" } else { "failed" }, &fields);
            }
            st.update_step(rid, &path, &fields)?;
            if fclass == "transient" && feedback.is_empty() {
                feedback = format!("The previous attempt failed (transient): {reason}");
            }
            self.say(&format!("{rid} {path}: attempt {n} failed ({fclass}): {}; retrying", head(&reason, 200)));
            let base_backoff = s.retry.as_ref().map(|r| r.backoff).unwrap_or(0.0);
            if base_backoff > 0.0 {
                pause((base_backoff * 2.0_f64.powi((n - 1).min(10) as i32)).min(60.0), &aborted);
            }
        }
        // resumed with every attempt already used
        self.finish(rid, &path, if soft { "soft_failed" } else { "failed" },
                    &[F::FailureClass(last_class), F::Reason(head(&last_reason, 1000).to_string())])
    }

    fn containment_failed(&self, rid: &str, path: &str, e: &str) -> R<Outcome> {
        self.st().event(rid, Some(path), "containment_failed", e)?;
        Ok(fail("transient", head(&format!("process containment failed: {e}"), 1000)))
    }

    fn session_lock(&self, key: (String, String, String)) -> Arc<Mutex<()>> {
        self.session_locks.lock().unwrap_or_else(|e| e.into_inner()).entry(key).or_default().clone()
    }

    #[allow(clippy::too_many_arguments)]
    fn agent_attempt(&self, rid: &str, run_dir: &Path, s: &Step, path: &str, n: i64, feedback: &str,
                     abort: Option<&dyn Fn() -> bool>) -> R<Outcome> {
        let Some(spec) = &s.agent().and_then(|a| self.spec_for(a, &s.cli)) else {
            return Ok(fail("hard", format!("unknown agent {}", s.agent().map(repr).unwrap_or("None".into()))));
        };
        let st = self.st();
        let grp = s.thread().unwrap_or("").to_string();
        let safe = pyfmt::safe_name(path);
        let outcome_file = run_dir.join("outcomes").join(format!("{safe}.{n}.{}.json", (now() * 1000.0) as i64));
        std::fs::create_dir_all(outcome_file.parent().unwrap())?;
        let timeout = s.timeout.filter(|t| *t != 0.0).unwrap_or(spec.timeout);
        let lock = (!grp.is_empty()).then(|| self.session_lock((rid.to_string(), spec.name.clone(), grp.clone())));
        let _g = lock.as_ref().map(|l| l.lock().unwrap_or_else(|e| e.into_inner()));
        let mut sid: Option<String> = None;
        if !grp.is_empty() {
            if let Some((prov, id)) = st.session(rid, &spec.name, &grp)? {
                if prov == spec.provider {
                    sid = Some(id);
                } else {
                    self.say(&format!("{rid} {path}: thread {} was on {prov}; it starts a new conversation on {}", repr(&grp), spec.provider));
                }
            }
        }
        let task = match &s.check {
            Some(c) => {
                let cmd = if c.command.is_empty() { vec![] } else { self.resolve_cmd(&c.command) };
                format!("{}{}", pystrip(&s.prompt), acceptance(c, &cmd))
            }
            None => s.prompt.clone(),
        };
        let task = if s.outputs.is_empty() { task } else { format!("{}{}", pystrip(&task), outputs_request(&s.outputs)) };
        let mut res: Option<ag::AgentResult> = None;
        for fresh_retry in [false, true] {
            clear_outputs(run_dir, path)?;
            let prompt = ag::build_prompt(spec, &s.title, &task, feedback, n, sid.is_some(), self.cfg.home_cfg.protocol.as_deref());
            let Some(r) = self.agent_turn(rid, run_dir, spec, path, n, &prompt, sid.as_deref(), &outcome_file, timeout, abort)? else {
                return Ok(fail("transient", "not started: the run stops"));
            };
            if !grp.is_empty() && r.rc == 0 {
                if let Some(id) = r.session_id.as_deref().filter(|x| !x.is_empty()) {
                    st.save_session(rid, &spec.name, &grp, &spec.provider, id)?;
                }
            }
            let failed = r.rc != 0 && !r.timed_out;
            res = Some(r);
            if let Some(old) = sid.clone() {
                let stopping = !s.is_finally() && st.stopping(rid)?.is_some();
                if failed && !stopping && !outcome_file.exists() && !fresh_retry {
                    // A resumed session can be gone: start a fresh one once (never after a timeout or an abort).
                    st.drop_session(rid, &spec.name, &grp)?;
                    st.event_j(rid, Some(path), "session_reset", &json!({"old": old}))?;
                    sid = None;
                    continue;
                }
            }
            break;
        }
        let Some(mut res) = res else { return Ok(fail("transient", "agent did not start")) };
        if let (0, false, false, Some(id)) = (res.rc, res.timed_out, outcome_file.exists(), res.session_id.clone()) {
            st.event(rid, Some(path), "reminder", "the agent ended without recording a result")?;
            let Some(r) = self.agent_turn(rid, run_dir, spec, path, n, &ag::reminder(spec), Some(&id), &outcome_file, timeout, abort)? else {
                return Ok(fail("transient", "not started: the run stops"));
            };
            let killed = r.rc != 0 && !s.is_finally() && st.stopping(rid)?.is_some();
            if outcome_file.exists() || r.timed_out || killed {
                res = r;
            }
        }
        if outcome_file.exists() {
            let d: J = match std::fs::read(&outcome_file).ok().and_then(|b| String::from_utf8(b).ok()).and_then(|t| serde_json::from_str(&t).ok()) {
                Some(d) => d,
                None => return Ok(fail("transient", "outcome file unreadable")),
            };
            let J::Object(d) = d else { return Err(Error::Other("outcome file is not a JSON object".into())) };
            if d.get("outcome").and_then(|x| x.as_str()) != Some("pass") {
                let fc = d.get("failure_class").map(pyfmt::json_str).unwrap_or_else(|| "transient".into());
                let fc = if fc == "transient" || fc == "hard" { fc } else { "transient".into() };
                return Ok(fail(&fc, d.get("reason").map(pyfmt::json_str).unwrap_or_default()));
            }
            if res.timed_out {
                return Ok(fail("transient", format!("agent recorded pass but timed out after {timeout:.0}s")));
            }
            if res.rc != 0 {
                return Ok(fail("transient", format!("agent recorded pass but exited {}: {}", res.rc, tail(&res.summary, 300))));
            }
            return Ok(pass());
        }
        if res.timed_out {
            return Ok(fail("transient", format!("agent timed out after {timeout:.0}s")));
        }
        if res.rc == 0 && s.check.is_some() {
            // it ended normally and only forgot to record the result: let the check decide
            st.event(rid, Some(path), "no_outcome", "the agent recorded no result; the check decides")?;
            return Ok(pass());
        }
        Ok(fail("transient", format!("agent exited {} without recording an outcome: {}", res.rc, tail(&res.summary, 300))))
    }

    /// One call of the agent's CLI. None: the run was aborted or reached a limit before it could start.
    #[allow(clippy::too_many_arguments)]
    fn agent_turn(&self, rid: &str, run_dir: &Path, spec: &AgentSpec, path: &str, n: i64, prompt: &str, sid: Option<&str>, outcome_file: &Path,
                  timeout: f64, abort: Option<&dyn Fn() -> bool>) -> R<Option<ag::AgentResult>> {
        let st = self.st();
        let env = self.env(run_dir, rid, path, &[("FLOW_OUTCOME", pstr(outcome_file)), ("FLOW_OUTPUTS", posix(pstr(&outputs_file(run_dir, path))))]);
        let workdir = run_dir.join("work");
        let _ = std::fs::create_dir(&workdir);
        let log = unique(&run_dir.join("logs").join(format!("{}.{n}.log", pyfmt::safe_name(path))));
        // held until the cost is recorded: the next agent must see it
        let stopped = || abort.is_some_and(|f| f());
        let _gslot = self.global_sem.as_ref().map(|g| g.acquire(&stopped));
        let _slot = self.sems[&spec.name].acquire(&stopped);
        if stopped() {
            st.event(rid, Some(path), "not_started", &format!("{} while waiting for an agent slot", self.stop_word(rid)?))?;
            return Ok(None);
        }
        let model = if spec.model.is_empty() { String::new() } else { format!(" {}", spec.model) };
        self.say(&format!("{rid} {path}: agent {} ({}{model}{}) attempt {n}", spec.name, spec.provider, if sid.is_some() { ", resume" } else { "" }));
        let r = ag::run_agent(spec, prompt, sid, &env, &workdir, &log, abort, Some(timeout))?;
        st.agent_exit(rid, path,
                   &json!({"rc": r.rc, "provider": spec.provider, "model": spec.model, "effort": spec.effort, "context": spec.context, "session": r.session_id, "cost_usd": r.cost_usd, "timed_out": r.timed_out}), sid)?;
        Ok(Some(r))
    }

    /// Shared command resolution for `[steps.run]`, `[steps.check]`, agents and decisions:
    /// expands `$PY`/`{py}`, resolves relative script paths against `FLOW_HOME` (files only, never directories),
    /// and auto-prefixes `.py` and `.sh` scripts.
    fn resolve_cmd(&self, raw: &[String]) -> Vec<String> {
        let py = posix(self.python());
        let mut cmd: Vec<String> = raw.iter().map(|c| if c == "$PY" || c == "{py}" { py.clone() } else { c.clone() }).collect();
        if !pyfmt::is_abs(&cmd[0]) {
            let first = &cmd[0];
            let under_home = self.cfg.home.join(pyfmt::path_str(first));
            let is_script = first.contains('/') || first.contains('\\') || first.ends_with(".py") || first.ends_with(".sh");
            if under_home.is_file() || (is_script && !under_home.is_dir()) {
                cmd[0] = pstr(&under_home);
            }
        }
        if cmd[0].ends_with(".py") {
            let mut c = vec![py, "-X".into(), "utf8".into(), "-I".into()];
            c.extend(cmd);
            c
        } else if cmd[0].ends_with(".sh") {
            let mut c = vec!["bash".into()];
            c.extend(cmd);
            c
        } else {
            cmd
        }
    }

    fn run_cmd(&self, rid: &str, run_dir: &Path, s: &Step, path: &str, n: i64, abort: Option<&dyn Fn() -> bool>) -> R<Outcome> {
        let ex = s.run.as_ref().unwrap();
        let cmd = self.resolve_cmd(&ex.command);
        let safe = pyfmt::safe_name(path);
        let timeout = s.timeout.filter(|t| *t != 0.0).unwrap_or(ex.timeout);
        let env = self.env(run_dir, rid, path, &[("FLOW_OUTPUTS", posix(pstr(&clear_outputs(run_dir, path)?)))]);
        let r = ag::run_process(&cmd, None, &env, run_dir, timeout, &unique(&run_dir.join("logs").join(format!("{safe}.{n}.log"))), abort)?;
        self.st().event_j(rid, Some(path), "exec_exit",
                          &json!({"rc": r.rc, "timed_out": r.timed_out, "out": tail(&r.stdout, 600), "err": tail(&r.stderr, 600)}))?;
        if r.rc == 0 && !r.timed_out {
            return Ok(pass());
        }
        if r.timed_out {
            return Ok(fail("transient", format!("timed out after {timeout:.0}s")));
        }
        let text = pystrip(&format!("{}\n{}", pystrip(&r.stderr), pystrip(&r.stdout))).to_string();
        let reason = format!("exit {}: {}", r.rc, tail(&text, 400));
        if ex.retry_codes.contains(&r.rc) {
            return Ok(fail("transient", reason));
        }
        Ok(fail("hard", reason))
    }

    /// Judge one attempt: the script first, then (only if it passed) the reviewer. A part that gives
    /// no verdict is tried again, without using up one of the step's attempts.
    fn check(&self, rid: &str, run_dir: &Path, s: &Step, path: &str, n: i64, abort: Option<&dyn Fn() -> bool>) -> R<Verdict> {
        let c = s.check.as_ref().unwrap();
        self.end_old(rid, run_dir, &format!("{path}.check"))?; // a reviewer and a check script both run as this
        let aborted = || abort.is_some_and(|f| f());
        let retried = |part: &dyn Fn() -> R<Verdict>| -> R<Verdict> {
            let mut v = part()?;
            for t in 1..CHECK_TRIES {
                let Verdict::None(why) = &v else { break };
                if aborted() {
                    break;
                }
                self.say(&format!("{rid} {path}: check gave no verdict ({}); trying again", head(why, 200)));
                pause(t as f64, &aborted);
                v = part()?;
            }
            Ok(v)
        };
        if !c.command.is_empty() {
            let v = retried(&|| self.check_command(rid, run_dir, c, path, n, abort))?;
            if !matches!(v, Verdict::Pass) {
                return Ok(v);
            }
        }
        if let Some(q) = &c.question {
            let v = retried(&|| {
                Ok(match self.ask(rid, run_dir, q, path, &format!("check.{n}"), c.timeout, abort)? {
                    Reply::Answer(J::Bool(true), p) if p >= c.min_probability => Verdict::Pass,
                    Reply::Answer(_, p) => Verdict::Fail(format!("A decision model did not answer yes to: {}\n(probability of yes {p:.2}, needed {:.2})", q.question, c.min_probability)),
                    Reply::BadInput(why) => Verdict::Fail(why),
                    Reply::None(why) => Verdict::None(why),
                })
            })?;
            if !matches!(v, Verdict::Pass) {
                return Ok(v);
            }
        }
        match &c.agent {
            Some(a) => retried(&|| self.check_agent(rid, run_dir, s, c, a, path, n, abort)),
            None => Ok(Verdict::Pass),
        }
    }

    /// Ask the decision model one question, once.
    #[allow(clippy::too_many_arguments)]
    fn ask(&self, rid: &str, run_dir: &Path, q: &fl::Question, path: &str, tag: &str, timeout: Option<f64>, abort: Option<&dyn Fn() -> bool>) -> R<Reply> {
        let input = match (&q.input, &q.text) {
            (Some(f), _) => match std::fs::read(run_dir.join(f)) {
                Ok(b) => String::from_utf8_lossy(&b).into_owned(),
                Err(e) => return Ok(Reply::BadInput(format!("cannot read {f} to answer the question about it: {}", ag::py_oserror(&e)))),
            },
            (_, t) => t.clone().unwrap_or_default(),
        };
        if pystrip(&input).is_empty() {
            return Ok(Reply::BadInput(format!("{} is empty, so the question about it was not asked", q.input.as_deref().unwrap_or("the text"))));
        }
        // in a check, it is recorded as the check's work: see leftover.rs
        let n = tag.strip_prefix("check.").map(|n| ("FLOW_ITERATION", n.to_string()));
        let (mut cmd, stdin) = ag::decision_command(&self.decider, &q.question, &q.choices, &input);
        if self.decider.provider == "command" {
            cmd = self.resolve_cmd(&cmd);
        }
        let timeout = timeout.filter(|t| *t != 0.0).unwrap_or(60.0);
        let log = unique(&run_dir.join("logs").join(format!("{}.{tag}.decision.log", pyfmt::safe_name(path))));
        let r = {
            let _slot = self.global_sem.as_ref().map(|g| g.acquire(&|| abort.is_some_and(|f| f())));
            ag::run_process(&cmd, Some(&stdin), &self.env(run_dir, rid, path, n.as_slice()), run_dir, timeout, &log, abort).map_err(|e| match e {
                Error::Missing(_) => Error::Missing(ag::decider_missing(&self.decider, &cmd[0])),
                e => e,
            })?
        };
        let reply = if r.timed_out {
            Err(format!("timed out after {timeout:.0}s"))
        } else if r.rc != 0 {
            Err(format!("exit {}: {}", r.rc, tail(pystrip(&format!("{}\n{}", r.stdout, r.stderr)), 400)))
        } else {
            ag::parse_decision(&r.stdout, &q.choices)
        };
        let seen = match &reply {
            Ok((v, p)) => json!({"question": q.question, "answer": v, "probability": p}),
            Err(e) => json!({"question": q.question, "error": e}),
        };
        self.st().event_j(rid, Some(path), "decision", &seen)?;
        Ok(match reply {
            Ok((v, p)) => Reply::Answer(v, p),
            Err(e) => Reply::None(format!("the decision model ({}) gave no answer: {e}", self.decider.provider)),
        })
    }

    /// A `[steps.decide]` step: the answer becomes the step's outputs `answer` and `probability`.
    fn decide(&self, rid: &str, run_dir: &Path, s: &Step, path: &str, n: i64, abort: Option<&dyn Fn() -> bool>) -> R<Outcome> {
        let out = clear_outputs(run_dir, path)?;
        let aborted = || abort.is_some_and(|f| f());
        let mut t = 1;
        loop {
            match self.ask(rid, run_dir, s.decide.as_ref().unwrap(), path, &n.to_string(), s.timeout, abort)? {
                Reply::Answer(v, p) => {
                    pyfmt::write_text(&out, &json!({"answer": v, "probability": p}).to_string())?;
                    return Ok(pass());
                }
                Reply::BadInput(why) => return Ok(fail("hard", why)),
                Reply::None(why) if t >= CHECK_TRIES || aborted() => return Ok(fail("transient", why)),
                Reply::None(_) => pause(t as f64, &aborted),
            }
            t += 1;
        }
    }

    /// A reviewer is an agent step of its own: fresh session, own log, path `<step>.check`.
    #[allow(clippy::too_many_arguments)]
    fn check_agent(&self, rid: &str, run_dir: &Path, s: &Step, c: &fl::Check, agent: &str, path: &str, n: i64,
                   abort: Option<&dyn Fn() -> bool>) -> R<Verdict> {
        let mut review = s.clone();
        review.title = format!("Review: {}", s.title);
        review.prompt = review_prompt(s, c);
        review.agent = Some(agent.to_string());
        review.cli = c.cli.clone();
        review.thread = None;
        review.check = None;
        if !s.outputs.is_empty() {
            let values = self.st().outputs(rid, path)?;
            review.prompt.push_str(&format!("\n### Values the other agent reported\n{}\n", pystrip(&values)));
            review.outputs = vec![];
        }
        // next to a script or a question, `timeout` is their limit; the reviewer has its agent's own
        review.timeout = c.timeout.filter(|_| c.command.is_empty() && c.question.is_none());
        let (res, class, reason) = self.agent_attempt(rid, run_dir, &review, &format!("{path}.check"), n, "", abort)?;
        let v = match (res.as_str(), class.as_str()) {
            ("pass", _) => Verdict::Pass,
            (_, "hard") => Verdict::Fail(format!("The reviewer rejected the result: {reason}")),
            _ => Verdict::None(format!("reviewer {agent}: {reason}")),
        };
        let word = match v { Verdict::Pass => "approved", Verdict::Fail(_) => "rejected", Verdict::None(_) => "no verdict" };
        self.st().event_j(rid, Some(path), "review", &json!({"agent": agent, "verdict": word, "out": tail(&reason, 1500)}))?;
        Ok(v)
    }

    /// The step's work may be fine, but nothing could judge it: fail it with that reason. "hard", so
    /// that a loop around it does not do all the work again.
    fn no_verdict(&self, rid: &str, path: &str, n: i64, checks_done: i64, why: &str) -> R<()> {
        self.finish(rid, path, "failed", &[F::Attempts(n), F::CheckAttempts(checks_done), F::Phase(""), F::Outcome("fail"), F::FailureClass("hard".into()),
                                           F::Reason(head(&format!("the check gave no verdict after {CHECK_TRIES} tries: {why}"), 1000).to_string())])
    }

    fn check_command(&self, rid: &str, run_dir: &Path, c: &fl::Check, path: &str, n: i64, abort: Option<&dyn Fn() -> bool>) -> R<Verdict> {
        let timeout = c.timeout.unwrap_or(120.0);
        let cmd = self.resolve_cmd(&c.command);
        let safe = pyfmt::safe_name(path);
        let env = self.env(run_dir, rid, path, &[("FLOW_ITERATION", n.to_string())]);
        let r = ag::run_process(&cmd, None, &env, run_dir, timeout * self.cfg.check_timeout_scale,
                                &unique(&run_dir.join("logs").join(format!("{safe}.check.{n}.log"))), abort)?;
        let text = pystrip(&format!("{}\n{}", pystrip(&r.stdout), pystrip(&r.stderr))).to_string();
        self.st().event_j(rid, Some(path), "check", &json!({"rc": r.rc, "timed_out": r.timed_out, "out": tail(&text, 1500)}))?;
        if r.timed_out {
            return Ok(Verdict::Fail(format!("check timed out after {timeout:.0}s")));
        }
        let text = if text.is_empty() { format!("check exited {}", r.rc) } else { text };
        Ok(match r.rc {
            0 => Verdict::Pass,
            TEMPFAIL => Verdict::None(text),
            _ => Verdict::Fail(text),
        })
    }

    // ------------------------------------------------------------------ loops
    fn run_loop(&self, rid: &str, run_dir: &Path, s: &Step, prefix: &str, outer_feedback: &str) -> R<()> {
        let st = self.st();
        let path = format!("{prefix}{}", s.id);
        let c = s.check.as_ref().unwrap();
        let row = st.step(rid, &path)?;
        let mut passes_done = row.attempts;
        let mut checks_done = row.check_attempts;
        let mut phase = row.phase.clone();
        let mut feedback = if row.feedback.is_empty() { outer_feedback.to_string() } else { row.feedback.clone() };
        let max_pass = c.max_attempts.max(1);
        let told = Cell::new(false);
        let probe = self.abort_probe(rid, s, &told);
        let abort: Option<&dyn Fn() -> bool> = Some(&probe);
        let aborted = || abort.is_some_and(|f| f());
        let sub = format!("{path}/");
        while passes_done < max_pass {
            let n = passes_done + 1;
            if aborted() {
                return self.finish(rid, &path, "skipped", &[F::Reason(self.stop_word(rid)?.into())]);
            }
            if phase != "check" {
                if phase != "children" {
                    st.tx(|| {
                        st.reset_subtree(rid, &sub)?;
                        st.update_step(rid, &path, &[F::Phase("children")])
                    })?;
                    st.event_j(rid, Some(&path), "loop_pass", &json!({"n": n}))?;
                    self.say(&format!("{rid} {path}: loop pass {n}/{max_pass}"));
                } else {
                    st.event_j(rid, Some(&path), "loop_pass_resumed", &json!({"n": n}))?;
                }
                let (status, reason) = self.run_steps(rid, run_dir, &s.loop_steps, &sub, &feedback)?;
                if status == "aborted" {
                    return self.finish(rid, &path, "skipped", &[F::Reason(self.stop_word(rid)?.into())]);
                }
                if status != "passed" {
                    let hard = st.steps(rid)?.iter().any(|r| r.failure_class == "hard" && r.status == "failed" && r.path.starts_with(&sub));
                    passes_done = n;
                    phase = String::new();
                    feedback = format!("Pass {n} did not finish: {reason}");
                    let fields = |reason: String| {
                        vec![F::Attempts(n), F::Phase(""), F::Outcome("fail"), F::Reason(reason), F::Feedback(feedback.clone()),
                             F::FailureClass(if hard { "hard" } else { "transient" }.into())]
                    };
                    if hard {
                        return self.finish(rid, &path, "failed", &fields(head(&format!("child failed: {reason}"), 1000).to_string()));
                    }
                    if passes_done >= max_pass {
                        return self.finish(rid, &path, "failed", &fields(head(&format!("{max_pass} pass(es) used: {reason}"), 1000).to_string()));
                    }
                    st.update_step(rid, &path, &fields(head(&reason, 1000).to_string()))?;
                    continue;
                }
                st.update_step(rid, &path, &[F::Phase("check")])?;
            }
            let verdict = match self.check(rid, run_dir, s, &path, n, abort) {
                Ok(x) => x,
                Err(Error::Containment(m)) => {
                    let (_, _, out) = self.containment_failed(rid, &path, &m)?;
                    passes_done = n;
                    phase = String::new();
                    let fb = if feedback.is_empty() { out.clone() } else { feedback.clone() };
                    let fields = |reason: String| {
                        vec![F::Attempts(n), F::CheckAttempts(checks_done), F::Phase(""), F::Outcome("fail"), F::FailureClass("transient".into()),
                             F::Reason(reason), F::Feedback(fb.clone())]
                    };
                    if passes_done >= max_pass {
                        return self.finish(rid, &path, "failed", &fields(head(&format!("{max_pass} pass(es) used: {out}"), 1000).to_string()));
                    }
                    st.update_step(rid, &path, &fields(out))?;
                    continue;
                }
                Err(e) => return Err(e),
            };
            let ok = matches!(verdict, Verdict::Pass);
            if !ok && told.get() {
                return self.finish(rid, &path, "skipped", &[F::CheckAttempts(checks_done), F::Reason(self.stop_word(rid)?.into())]);
            }
            let out = match verdict {
                Verdict::Pass => String::new(),
                Verdict::Fail(out) => out,
                Verdict::None(why) => return self.no_verdict(rid, &path, n, checks_done, &why),
            };
            checks_done += 1;
            passes_done = n;
            phase = String::new();
            if ok {
                return self.finish(rid, &path, "passed", &[F::Attempts(n), F::CheckAttempts(checks_done), F::Phase(""), F::Outcome("pass"),
                                                           F::Feedback(String::new()), F::FailureClass(String::new()), F::Reason(String::new())]);
            }
            feedback = out.clone();
            let reason = format!("check failed: {}", tail(pystrip(&out), 400));
            let fields = |reason: String| {
                vec![F::Attempts(n), F::CheckAttempts(checks_done), F::Phase(""), F::Outcome("fail"), F::FailureClass("check".into()),
                     F::Reason(reason), F::Feedback(tail(&out, 6000).to_string())]
            };
            if passes_done >= max_pass {
                return self.finish(rid, &path, "failed", &fields(head(&format!("{max_pass} pass(es) used: {reason}"), 1000).to_string()));
            }
            st.update_step(rid, &path, &fields(reason))?;
        }
        let row = st.step(rid, &path)?; // resumed with every pass already used
        let fc = if row.failure_class.is_empty() { "check".to_string() } else { row.failure_class.clone() };
        self.finish(rid, &path, "failed", &[F::FailureClass(fc), F::Reason(head(&format!("{max_pass} pass(es) used: {}", row.reason), 1000).to_string())])
    }

    // ------------------------------------------------------------------ for_each
    fn run_for_each(&self, rid: &str, _mol: &Path, s: &Step, prefix: &str) -> R<()> {
        let st = self.st();
        let path = format!("{prefix}{}", s.id);
        let fe = s.for_each.as_ref().unwrap();
        let hard = |r: String| [F::FailureClass("hard".into()), F::Reason(r)];
        let rejects = st.for_each_rejects(rid, &path)?;
        if !rejects.is_empty() {
            let drift: Vec<(i64, Vec<String>)> = rejects.iter().map(|(i, f)| (*i, serde_json::from_str::<Vec<String>>(f).unwrap_or_default())).collect();
            return self.finish(rid, &path, "failed", &hard(format!("for_each: files referenced by items changed after validation: {}", drift_text(&drift))));
        }
        let items_path = pyfmt::path_str(&fe.items);
        let raw = match std::fs::read(&fe.items) {
            Ok(b) => b,
            Err(e) => return self.finish(rid, &path, "failed", &hard(format!("for_each items unreadable: {}: {}", ag::py_oserror(&e), repr(&items_path)))),
        };
        let data: J = match std::str::from_utf8(&raw).map_err(|e| e.to_string()).and_then(|t| serde_json::from_str(t).map_err(|e| e.to_string())) {
            Ok(d) => d,
            Err(e) => return self.finish(rid, &path, "failed", &hard(format!("for_each items unreadable: {e}"))),
        };
        if fe.items_key.is_some() && !data.is_object() {
            return self.finish(rid, &path, "failed", &hard(format!("for_each: {} is not a JSON object (items_key = {})", fe.items, repr(fe.items_key.as_deref().unwrap()))));
        }
        let items = match &fe.items_key {
            Some(k) => data.get(k).cloned().unwrap_or(J::Null),
            None => data,
        };
        let items: Vec<J> = match items {
            J::Array(a) if !a.is_empty() => a,
            J::Array(_) if fe.allow_empty => {
                if let Some(v) = &fe.verify {
                    let why = verify_reason(v, &sha256::hex(&raw));
                    if !why.is_empty() {
                        return self.finish(rid, &path, "failed", &hard(format!("for_each: batch.json changed after validation ({why}); nothing was started (re-run the batch check)")));
                    }
                }
                st.event_j(rid, Some(&path), "for_each_empty", &json!({"items": items_path}))?;
                self.say(&format!("{rid} {path}: for_each 0 item(s) of {} (allow_empty)", fe.flow));
                return self.finish(rid, &path, "passed", &[F::Reason("for_each: no items (allow_empty)".into())]);
            }
            _ => return self.finish(rid, &path, "failed", &hard("for_each: no items".into())),
        };
        if items.len() as i64 > fe.max_items {
            return self.finish(rid, &path, "failed", &hard(format!("for_each: {} items exceed max_items = {}; nothing was started (split the batch or raise max_items)", items.len(), fe.max_items)));
        }
        if let Some(c) = fe.count {
            if items.len() as i64 != c {
                return self.finish(rid, &path, "failed", &hard(format!("for_each: {} items but count = {c}", items.len())));
            }
        }
        let mut item_vars: Vec<Vec<(String, String)>> = vec![];
        for item in &items {
            let mut v = vec![];
            for (k, t) in &fe.item_vars {
                match fl::render_parts(t, &mut |x| fill(x, item).map_err(Error::Other), &mut |id, name| self.output(rid, prefix, id, name)) {
                    Ok(x) => v.push((k.clone(), x)),
                    Err(e) => return self.finish(rid, &path, "failed", &hard(format!("for_each: {e}"))),
                }
            }
            item_vars.push(v);
        }
        let sha = sha_of(&J::Array(items.clone()));
        let saved = st.for_each_manifest(rid, &path)?;
        let files: Vec<Vec<(String, String)>> = match saved {
            None => {
                if let Some(v) = &fe.verify {
                    let why = verify_reason(v, &sha256::hex(&raw));
                    if !why.is_empty() {
                        return self.finish(rid, &path, "failed", &hard(format!("for_each: batch.json changed after validation ({why}); nothing was started (re-run the batch check)")));
                    }
                }
                let mut ref_files = vec![];
                for v in &item_vars {
                    match ref_files_of(v) {
                        Ok(x) => ref_files.push(x),
                        Err(e) => return self.finish(rid, &path, "failed", &hard(format!("for_each: cannot hash a file referenced by an item ({e}); nothing was started"))),
                    }
                }
                let manifest = json!({
                    "items": items,
                    "keys": items.iter().map(|x| J::String(sha_of(x))).collect::<Vec<_>>(),
                    "files": ref_files.iter().map(|m| J::Object(m.iter().map(|(k, v)| (k.clone(), J::String(v.clone()))).collect())).collect::<Vec<_>>(),
                });
                st.save_for_each_manifest(rid, &path, &sha, &manifest)?;
                ref_files
            }
            Some((saved_sha, manifest)) if saved_sha != sha => {
                let m: J = serde_json::from_str(&manifest).unwrap_or(J::Null);
                let old: Vec<String> = m.get("keys").and_then(|k| k.as_array()).map(|a| a.iter().map(pyfmt::json_str).collect()).unwrap_or_default();
                let changed: Vec<i64> = (0..old.len().max(items.len()))
                    .filter(|&i| i >= old.len() || i >= items.len() || old[i] != sha_of(&items[i]))
                    .map(|i| i as i64)
                    .collect();
                return self.finish(rid, &path, "failed", &hard(format!(
                    "for_each: {} changed since the batch started (items {} differ: {} item(s) then, {} now); not re-associating existing item runs with different items",
                    fe.items, pyfmt::int_list_repr(&changed), old.len(), items.len())));
            }
            Some((_, manifest)) => {
                let m: J = serde_json::from_str(&manifest).unwrap_or(J::Null);
                match m.get("files").and_then(|f| f.as_array()).filter(|a| !a.is_empty()) {
                    Some(a) => a.iter().map(|o| o.as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), pyfmt::json_str(v))).collect()).unwrap_or_default()).collect(),
                    None => items.iter().map(|_| vec![]).collect(),
                }
            }
        };
        let existing: HashMap<i64, crate::state::RunRow> = st.child_runs(rid, &path)?.into_iter().filter_map(|r| r.item_index.map(|i| (i, r))).collect();
        let mut stray: Vec<i64> = existing.keys().copied().filter(|i| *i >= items.len() as i64).collect();
        let bad: Vec<i64> = existing.iter().filter(|(i, r)| {
            (**i as usize) < items.len() && serde_json::from_str::<J>(&r.vars).ok() != Some(vars_json(&item_vars[**i as usize]))
        }).map(|(i, _)| *i).collect();
        if !stray.is_empty() || !bad.is_empty() {
            stray.extend(bad);
            stray.sort();
            return self.finish(rid, &path, "failed", &hard(format!("for_each: existing item runs do not match the items (index {}); not re-associating them", pyfmt::int_list_repr(&stray))));
        }
        let mut child_ids: Vec<String> = vec![];
        let base = self.for_each_id_base(rid, &path)?;
        for (i, _) in items.iter().enumerate() {
            let ii = i as i64;
            if let Some(e) = existing.get(&ii) {
                if e.status != "creating" {
                    child_ids.push(e.id.clone());
                    continue;
                }
            }
            let vars = &item_vars[i];
            let mut cid = format!("{base}.{}", i + 1);
            match self.start(&fe.flow, vars, Some(rid), Some(&path), Some(ii), Some(&cid)) {
                Ok(c) => cid = c,
                Err(e) => {
                    st.event_j(rid, Some(&path), "item_start_failed", &json!({"index": i, "error": e.to_string()}))?;
                    let row = st.run(&cid)?;
                    if let Some(row) = &row {
                        if !(row.parent.as_deref() == Some(rid) && row.parent_step.as_deref() == Some(path.as_str()) && row.item_index == Some(ii)) {
                            return self.finish(rid, &path, "failed", &hard(format!("for_each: item run id {cid} already belongs to another run; not touching it")));
                        }
                    }
                    if row.is_none() {
                        let mol_c = pstr(&self.cfg.runs_root.join(&cid));
                        if let Err(e2) = st.reserve_run(&cid, &fe.flow, &vars_json(vars), &mol_c, Some(rid), Some(&path), Some(ii)) {
                            if let Error::Exists(m) = &e2 {
                                return self.finish(rid, &path, "failed", &hard(format!("for_each: {m}")));
                            }
                            return Err(e2);
                        }
                    }
                    st.set_run(&cid, "failed", &format!("start failed: {e}"))?;
                }
            }
            child_ids.push(cid);
        }
        let status_of = |c: &str| -> R<String> { Ok(st.run(c)?.map(|r| r.status).unwrap_or_else(|| "failed".into())) };
        let stop = AtomicBool::new(false);
        if fe.on_item_fail == "stop" {
            for c in &child_ids {
                if status_of(c)? == "failed" {
                    stop.store(true, Ordering::SeqCst);
                }
            }
        }
        let mut todo = vec![];
        for c in &child_ids {
            let x = status_of(c)?;
            if x != "passed" && x != "failed" {
                todo.push(c.clone());
            }
        }
        let index: HashMap<&str, usize> = child_ids.iter().enumerate().map(|(i, c)| (c.as_str(), i)).collect();
        let unstarted = |c: &str| -> R<bool> { Ok(!st.steps(c)?.iter().any(|x| is_done(&x.status))) };
        let mut drift: Vec<(i64, Vec<String>)> = vec![];
        for c in &todo {
            if unstarted(c)? {
                let i = index[c.as_str()];
                let d = ref_drift(files.get(i).map(|v| v.as_slice()).unwrap_or(&[]));
                if !d.is_empty() {
                    drift.push((i as i64, d));
                }
            }
        }
        if !drift.is_empty() {
            for (i, d) in &drift {
                st.add_for_each_reject(rid, &path, *i, d)?;
            }
            drift.sort_by_key(|x| x.0);
            return self.finish(rid, &path, "failed", &hard(format!("for_each: files referenced by items changed after validation: {}; nothing was started", drift_text(&drift))));
        }
        let drifted: Mutex<Vec<(i64, Vec<String>)>> = Mutex::new(vec![]);
        self.say(&format!("{rid} {path}: for_each {} item(s) of {}, {} to run", child_ids.len(), fe.flow, todo.len()));
        // stopped by a run above it or by an abort; not by a limit of its own
        let stopped = |c: &str| -> R<bool> { Ok(st.stopping(c)?.is_some_and(|x| !matches!(x, Stop::Limit { run, .. } if run == c))) };
        let run_item = |c: &str| -> R<()> {
            if stop.load(Ordering::SeqCst) {
                return st.set_run(c, "skipped", "an earlier item failed (on_item_fail = stop)");
            }
            if stopped(c)? {
                return st.set_run(c, "aborted", self.stop_word(c)?);
            }
            let i = index[c];
            let d = if unstarted(c)? { ref_drift(files.get(i).map(|v| v.as_slice()).unwrap_or(&[])) } else { vec![] };
            if !d.is_empty() {
                drifted.lock().unwrap_or_else(|e| e.into_inner()).push((i as i64, d.clone()));
                stop.store(true, Ordering::SeqCst);
                st.tx(|| {
                    st.add_for_each_reject(rid, &path, i as i64, &d)?;
                    st.set_run(c, "failed", &format!("not run: referenced file(s) changed after validation: {}", list_repr(&d)))
                })?;
                st.event_j(rid, Some(&path), "item_files_changed", &json!({"index": i, "files": d}))?;
                return Ok(());
            }
            self.child(c);
            if fe.on_item_fail == "stop" && status_of(c)? == "failed" {
                stop.store(true, Ordering::SeqCst);
            }
            Ok(())
        };
        let next = AtomicUsize::new(0);
        let first_err: Mutex<Option<Error>> = Mutex::new(None);
        let workers = (fe.parallel.max(1) as usize).min(todo.len());
        std::thread::scope(|sc| {
            for _ in 0..workers {
                sc.spawn(|| loop {
                    let k = next.fetch_add(1, Ordering::SeqCst);
                    let Some(c) = todo.get(k) else { break };
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_item(c)))
                        .unwrap_or_else(|p| Err(Error::Other(panic_msg(&*p))));
                    if let Err(e) = r {
                        first_err.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(e);
                    }
                });
            }
        });
        if let Some(e) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(e);
        }
        let mut res = Map::new();
        let mut failed: Vec<String> = vec![];
        let mut not_started = 0;
        for c in &child_ids {
            let x = status_of(c)?;
            match x.as_str() {
                "passed" => {}
                "skipped" => not_started += 1,
                _ => failed.push(c.clone()),
            }
            res.insert(c.clone(), J::String(x));
        }
        st.event_j(rid, Some(&path), "for_each_result", &J::Object(res))?;
        let mut drifted = drifted.into_inner().unwrap_or_else(|e| e.into_inner());
        if !drifted.is_empty() {
            drifted.sort_by_key(|x| x.0);
            return self.finish(rid, &path, "failed", &hard(format!("for_each: files referenced by items changed after validation: {}; remaining items were not started", drift_text(&drifted))));
        }
        let mut cut_off = false;
        for c in &child_ids {
            cut_off |= status_of(c)? == "aborted";
        }
        if cut_off && st.stopping(rid)?.is_some() {
            return self.finish(rid, &path, "skipped", &[F::Reason(self.stop_word(rid)?.into())]);
        }
        if failed.is_empty() && not_started == 0 {
            return self.finish(rid, &path, "passed", &[]);
        }
        let mut msg = format!("{}/{} item(s) failed: {}", failed.len(), child_ids.len(), list_repr(&failed));
        if not_started > 0 {
            msg.push_str(&format!("; {not_started} not started"));
        }
        if fe.on_item_fail == "continue" && failed.len() < child_ids.len() {
            return self.finish(rid, &path, "soft_failed", &[F::Reason(msg)]);
        }
        self.finish(rid, &path, "failed", &hard(msg))
    }

    /// Item run ids are <base>.<n>: <rid> with one for_each in the flow, else namespaced by path.
    fn for_each_id_base(&self, rid: &str, path: &str) -> R<String> {
        fn count(steps: &[Step]) -> usize {
            steps.iter().map(|s| s.for_each.is_some() as usize + count(&s.loop_steps)).sum()
        }
        let n = count(&self.snapshot_flow(rid)?.steps);
        Ok(if n <= 1 { rid.to_string() } else { format!("{rid}.{}", path.replace('/', ".")) })
    }

    fn child(&self, cid: &str) {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.execute(cid))).unwrap_or_else(|p| Err(Error::Other(panic_msg(&*p))));
        if let Err(e) = r {
            let st = self.st();
            let _ = st.event(cid, None, "engine_error", &format!("Traceback: {e}"));
            let _ = st.set_run(cid, "failed", &format!("engine error: {e}"));
        }
    }
}

pub fn no_cost_warning(what: &str) -> String {
    format!("limits.cost_usd counts only what Claude reports. No cost is known for: {what}")
}

fn vars_json(v: &[(String, String)]) -> J {
    J::Object(v.iter().map(|(k, x)| (k.clone(), J::String(x.clone()))).collect())
}

/// Stable identity of a JSON value (a for_each item or the whole item list).
pub fn sha_of(v: &J) -> String {
    sha256::hex(pyfmt::dumps_canonical(v).as_bytes())
}

fn file_sha(p: &str) -> Option<String> {
    std::fs::read(p).ok().map(|b| sha256::hex(&b))
}

/// {path: sha256} of every item_vars value that is an existing absolute file path.
fn ref_files_of(vars: &[(String, String)]) -> Result<Vec<(String, String)>, String> {
    let mut out: Vec<(String, String)> = vec![];
    for (_, v) in vars {
        if !v.trim().is_empty() && pyfmt::is_abs(v) && Path::new(v).is_file() {
            let h = std::fs::read(v).map_err(|e| format!("{}: {}", ag::py_oserror(&e), repr(&pyfmt::path_str(v))))?;
            let h = sha256::hex(&h);
            if let Some(x) = out.iter_mut().find(|(k, _)| k == v) {
                x.1 = h;
            } else {
                out.push((v.clone(), h));
            }
        }
    }
    Ok(out)
}

fn ref_drift(files: &[(String, String)]) -> Vec<String> {
    files.iter().filter(|(f, h)| file_sha(f).as_deref() != Some(h.as_str())).map(|(f, _)| f.clone()).collect()
}

fn drift_text(drift: &[(i64, Vec<String>)]) -> String {
    let mut d = drift.to_vec();
    d.sort_by_key(|x| x.0);
    let s: Vec<String> = d.iter().map(|(i, fs)| format!("item {i}: {}", fs.join(", "))).collect();
    head(&s.join("; "), 600).to_string()
}

/// '' when the file at p holds the sha256 `want`, else why not.
fn verify_reason(p: &str, want: &str) -> String {
    let ps = pyfmt::path_str(p);
    let got = match std::fs::read(p) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(_) => return format!("validation stamp {ps} missing"),
    };
    match got.split_whitespace().next() {
        Some(g) if g.to_lowercase() == want => String::new(),
        _ => format!("{ps} does not hold the sha256 of the items file"),
    }
}

/// {field} -> the item's field ({item} for a scalar item).
fn fill(template: &str, item: &J) -> Result<String, String> {
    let J::Object(m) = item else { return Ok(template.replace("{item}", &pyfmt::json_str(item))) };
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let mut chars = after.char_indices();
        let ok_start = matches!(chars.next(), Some((_, c)) if c.is_ascii_alphabetic() || c == '_');
        let end = if ok_start {
            after.char_indices().find(|(_, c)| !(c.is_alphanumeric() || *c == '_')).map(|(j, _)| j).unwrap_or(after.len())
        } else {
            0
        };
        if ok_start && after[end..].starts_with('}') {
            let k = &after[..end];
            match m.get(k) {
                Some(v) => out.push_str(&pyfmt::json_str(v)),
                None => {
                    let mut keys: Vec<&String> = m.keys().collect();
                    keys.sort();
                    return Err(format!("for_each item has no field {}: {}", repr(k), list_repr(&keys)));
                }
            }
            rest = &after[end + 1..];
        } else {
            out.push('{');
            rest = after;
        }
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn waiting_for_a_slot_ends_when_the_run_stops() {
        let s = Sem { n: Mutex::new(1), cv: Condvar::new() };
        let held = s.acquire(&|| true).expect("a free slot needs no wait");
        assert!(s.acquire(&|| true).is_none());
        drop(held);
        assert!(s.acquire(&|| false).is_some());
    }
    #[test]
    fn fill_items() {
        let it = json!({"key": "a", "n": 2});
        assert_eq!(fill("{key}-{n} {not a var} {", &it).unwrap(), "a-2 {not a var} {");
        assert!(fill("{nope}", &it).unwrap_err().contains("for_each item has no field 'nope': ['key', 'n']"));
        assert_eq!(fill("x{item}", &json!(5)).unwrap(), "x5");
    }
}
