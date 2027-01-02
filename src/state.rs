//! Run state in one SQLite file (WAL), shared by every run under the runs root. 
//!
//! One connection per State, guarded by a re-entrant lock: a transaction holds the lock for its
//! whole duration (other threads wait), single statements take it briefly. Prepared statements
//! are cached on the connection.
use crate::err::{Error, R};
use crate::pyfmt::{dumps, duration, head, now, usd};
use crate::sqlite::{Conn, Val};
use serde_json::Value as J;
use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

pub const SCHEMA: &str = "
create table if not exists runs (
  id text primary key, flow text not null, vars text not null, parent text,
  parent_step text, item_index integer, run_dir text not null, status text not null,
  created real not null, updated real not null, reason text default '', abort integer default 0,
  provider text default '',
  time_limit real default 0, cost_limit real default 0, active real default 0, cost real default 0,
  uncosted integer default 0, no_cost text default '', limit_hit text default ''
);
create table if not exists steps (
  run text not null, path text not null, status text not null, attempts integer default 0,
  check_attempts integer default 0, outcome text default '', failure_class text default '',
  reason text default '', feedback text default '', phase text default '', started real, finished real,
  outputs text default '',
  primary key (run, path)
);
create table if not exists sessions (
  run text not null, agent text not null, grp text not null, provider text not null,
  session_id text not null, primary key (run, agent, grp)
);
create table if not exists events (
  id integer primary key autoincrement, run text not null, path text, ts real not null,
  kind text not null, detail text
);
create index if not exists events_run on events(run);
create table if not exists for_each_manifests (
  run text not null, path text not null, sha256 text not null, manifest text not null,
  created real not null, primary key (run, path)
);
create table if not exists for_each_rejects (
  run text not null, path text not null, item_index integer not null, files text not null,
  created real not null, primary key (run, path, item_index)
);
";

/// `not_needed`: the step's `when` was false, or every step it waits for was not needed.
pub const DONE: [&str; 5] = ["passed", "soft_failed", "failed", "skipped", "not_needed"];
pub const OK: [&str; 3] = ["passed", "soft_failed", "not_needed"];

pub fn is_done(s: &str) -> bool {
    DONE.contains(&s)
}
pub fn is_ok(s: &str) -> bool {
    OK.contains(&s)
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunRow {
    pub id: String,
    pub flow: String,
    pub vars: String,
    pub parent: Option<String>,
    pub parent_step: Option<String>,
    pub item_index: Option<i64>,
    pub run_dir: String,
    pub status: String,
    pub created: f64,
    pub updated: f64,
    pub reason: String,
    pub abort: i64,
}

const RUN_COLS: &str = "id, flow, vars, parent, parent_step, item_index, run_dir, status, created, updated, reason, abort";

fn run_row(r: &[Val]) -> RunRow {
    RunRow {
        id: r[0].s(),
        flow: r[1].s(),
        vars: r[2].s(),
        parent: r[3].opt_s(),
        parent_step: r[4].opt_s(),
        item_index: r[5].opt_i(),
        run_dir: r[6].s(),
        status: r[7].s(),
        created: r[8].f(),
        updated: r[9].f(),
        reason: r[10].s(),
        abort: r[11].i(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StepRow {
    pub path: String,
    pub status: String,
    pub attempts: i64,
    pub check_attempts: i64,
    pub outcome: String,
    pub failure_class: String,
    pub reason: String,
    pub feedback: String,
    pub phase: String,
    pub started: Option<f64>,
    pub finished: Option<f64>,
}

const STEP_COLS: &str = "path, status, attempts, check_attempts, outcome, failure_class, reason, feedback, phase, started, finished";

fn opt_f(v: &Val) -> Option<f64> {
    match v {
        Val::Null => None,
        _ => Some(v.f()),
    }
}

fn step_row(r: &[Val]) -> StepRow {
    StepRow {
        path: r[0].s(),
        status: r[1].s(),
        attempts: r[2].i(),
        check_attempts: r[3].i(),
        outcome: r[4].s(),
        failure_class: r[5].s(),
        reason: r[6].s(),
        feedback: r[7].s(),
        phase: r[8].s(),
        started: opt_f(&r[9]),
        finished: opt_f(&r[10]),
    }
}

#[derive(Debug, Clone)]
pub struct EventRow {
    pub path: Option<String>,
    pub ts: f64,
    pub kind: String,
    pub detail: Option<String>,
}

/// A step column update (`update_step(**kw)`).
#[derive(Debug, Clone)]
pub enum F {
    Status(&'static str),
    StatusS(String),
    Attempts(i64),
    CheckAttempts(i64),
    Outcome(&'static str),
    FailureClass(String),
    Reason(String),
    Feedback(String),
    Outputs(String),
    Phase(&'static str),
    Started(Option<f64>),
    Finished(Option<f64>),
}

impl F {
    fn col(&self) -> &'static str {
        match self {
            F::Status(_) | F::StatusS(_) => "status",
            F::Attempts(_) => "attempts",
            F::CheckAttempts(_) => "check_attempts",
            F::Outcome(_) => "outcome",
            F::FailureClass(_) => "failure_class",
            F::Reason(_) => "reason",
            F::Feedback(_) => "feedback",
            F::Outputs(_) => "outputs",
            F::Phase(_) => "phase",
            F::Started(_) => "started",
            F::Finished(_) => "finished",
        }
    }
    fn val(&self) -> Val {
        match self {
            F::Status(s) | F::Outcome(s) | F::Phase(s) => Val::from(*s),
            F::StatusS(s) | F::FailureClass(s) | F::Reason(s) | F::Feedback(s) | F::Outputs(s) => Val::from(s.as_str()),
            F::Attempts(i) | F::CheckAttempts(i) => Val::Int(*i),
            F::Started(f) | F::Finished(f) => Val::from(*f),
        }
    }
}

struct RLock {
    m: Mutex<(Option<ThreadId>, usize)>,
    cv: Condvar,
}

impl RLock {
    fn lock(&self) -> RGuard<'_> {
        let me = std::thread::current().id();
        let mut g = self.m.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match g.0 {
                None => {
                    *g = (Some(me), 1);
                    break;
                }
                Some(t) if t == me => {
                    g.1 += 1;
                    break;
                }
                _ => g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner()),
            }
        }
        RGuard(self)
    }
}

struct RGuard<'a>(&'a RLock);

impl Drop for RGuard<'_> {
    fn drop(&mut self) {
        let mut g = self.0.m.lock().unwrap_or_else(|e| e.into_inner());
        g.1 -= 1;
        if g.1 == 0 {
            g.0 = None;
            self.0.cv.notify_one();
        }
    }
}

/// What a run used so far, and its `[limits]` (0: none). A run's use includes the runs below it.
#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub abort: bool,
    parent: Option<String>,
    pub time_limit: f64,
    pub cost_limit: f64,
    /// Seconds that a runner worked on this run, over all resumes.
    pub active: f64,
    pub cost: f64,
    /// Agent calls that ended without telling their cost.
    pub uncosted: i64,
    /// What the flow uses that never tells its cost.
    pub no_cost: String,
    /// Which limit stopped the run ("" while none did).
    pub limit_hit: String,
}

impl Usage {
    fn time_up(&self) -> bool {
        self.time_limit > 0.0 && self.active >= self.time_limit
    }

    /// Costs are sums of fractions: ten times 0.1 is a little less than 1.
    fn cost_up(&self) -> bool {
        self.cost_limit > 0.0 && self.cost >= self.cost_limit - 1e-9
    }

    pub fn used_up(&self) -> bool {
        self.time_up() || self.cost_up()
    }
}

/// Why a run must not go on.
#[derive(Debug, Clone, PartialEq)]
pub enum Stop {
    Abort,
    /// `run` (this run or one above it) reached a limit.
    Limit { run: String, reason: String },
}

/// The time of a run that this process executes. `active` in the database follows it.
struct Clock {
    before: f64,
    start: Instant,
    saved: Instant,
}

impl Clock {
    fn active(&self) -> f64 {
        self.before + self.start.elapsed().as_secs_f64()
    }
}

/// How often the used time is saved: a crash loses no more than this.
const SAVE_EVERY: Duration = Duration::from_secs(1);

pub struct State {
    pub db: PathBuf,
    clocks: Mutex<HashMap<String, Clock>>,
    lock: RLock,
    conn: UnsafeCell<Option<Conn>>,
}

// The connection is only touched while `lock` is held by the current thread.
unsafe impl Sync for State {}
unsafe impl Send for State {}

impl State {
    pub fn open(db: &Path) -> R<State> {
        if let Some(p) = db.parent() {
            std::fs::create_dir_all(p)?;
        }
        let s = State {
            db: db.to_path_buf(),
            clocks: Mutex::default(),
            lock: RLock { m: Mutex::new((None, 0)), cv: Condvar::new() },
            conn: UnsafeCell::new(None),
        };
        s.with(|c| {
            let cols = c.query("pragma table_info(runs)", &[])?;
            if !cols.is_empty() && !cols.iter().any(|r| r[1].s() == "run_dir") {
                return Err(Error::Other(format!(
                    "{} was created by an incompatible flowrun version; move it away or set FLOW_RUNS_ROOT",
                    db.display()
                )));
            }
            c.exec(SCHEMA)?;
            const ADDED: &[(&str, &str, &str)] = &[
                ("runs", "provider", "text default ''"), ("steps", "outputs", "text default ''"),
                ("runs", "time_limit", "real default 0"), ("runs", "cost_limit", "real default 0"),
                ("runs", "active", "real default 0"), ("runs", "cost", "real default 0"),
                ("runs", "uncosted", "integer default 0"), ("runs", "no_cost", "text default ''"), ("runs", "limit_hit", "text default ''"),
            ];
            let missing = || -> R<Vec<String>> {
                let mut out = vec![];
                for (table, col, kind) in ADDED {
                    if !c.query(&format!("pragma table_info({table})"), &[])?.iter().any(|r| r[1].s() == *col) {
                        out.push(format!("alter table {table} add column {col} {kind}"));
                    }
                }
                Ok(out)
            };
            if !missing()?.is_empty() {
                // a database made by 0.1.0; another process may upgrade it at the same time
                c.exec("begin immediate")?;
                for sql in missing()? {
                    c.exec(&sql)?;
                }
                c.exec("commit")?;
            }
            c.exec("pragma user_version = 1")?;
            Ok(())
        })?;
        Ok(s)
    }

    fn with<T>(&self, f: impl FnOnce(&Conn) -> R<T>) -> R<T> {
        let _g = self.lock.lock();
        // SAFETY: exclusive access while the re-entrant lock is held by this thread; re-entrant
        // calls only ever take shared references.
        let slot = unsafe { &mut *self.conn.get() };
        if slot.is_none() {
            let c = Conn::open(&self.db)?;
            // SQLite does not wait here when another process opens a new database at the same moment
            let end = Instant::now() + Duration::from_secs(30);
            while let Err(e) = c.query("pragma journal_mode=wal", &[]) {
                if !e.msg.contains("locked") || Instant::now() > end {
                    return Err(e.into());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            c.exec("pragma busy_timeout=30000")?;
            // Opt-in: WAL + synchronous=NORMAL keeps every commit across a process crash (resume is
            // unaffected) but may lose the last commits on power loss; default FULL.
            if std::env::var("FLOW_DB_SYNC").is_ok_and(|v| v.eq_ignore_ascii_case("normal")) {
                c.exec("pragma synchronous=NORMAL")?;
            }
            *slot = Some(c);
        }
        let c: &Conn = slot.as_ref().unwrap();
        f(c)
    }

    /// Close the connection (reopened lazily). Only when no other thread uses this State.
    pub fn close(&self) {
        let _g = self.lock.lock();
        let slot = unsafe { &mut *self.conn.get() };
        *slot = None;
    }

    /// Group several writes into one transaction (all or nothing). Nested: the outer tx commits.
    /// Rolls back on both returned errors and panics.
    pub fn tx<T>(&self, f: impl FnOnce() -> R<T>) -> R<T> {
        let _g = self.lock.lock();
        let nested = self.with(|c| Ok(c.in_transaction()))?;
        if nested {
            return f();
        }
        struct TxGuard<'a> {
            st: &'a State,
            committed: bool,
        }
        impl Drop for TxGuard<'_> {
            fn drop(&mut self) {
                if !self.committed {
                    let _ = self.st.with(|c| Ok(c.exec("rollback")?));
                }
            }
        }
        self.with(|c| Ok(c.exec("begin immediate")?))?;
        let mut guard = TxGuard { st: self, committed: false };
        let res = f()?;
        self.with(|c| Ok(c.exec("commit")?))?;
        guard.committed = true;
        Ok(res)
    }

    pub fn w(&self, sql: &str, args: &[Val]) -> R<i64> {
        self.with(|c| Ok(c.run(sql, args)?))
    }

    pub fn q(&self, sql: &str, args: &[Val]) -> R<Vec<Vec<Val>>> {
        self.with(|c| Ok(c.query(sql, args)?))
    }

    // runs ---------------------------------------------------------------
    #[allow(clippy::too_many_arguments)]
    pub fn create_run(&self, rid: &str, flow: &str, vars: &J, run_dir: &str, parent: Option<&str>,
                      parent_step: Option<&str>, item_index: Option<i64>) -> R<()> {
        let t = now();
        self.w("insert into runs (id, flow, vars, parent, parent_step, item_index, run_dir, status, created, updated) values (?,?,?,?,?,?,?,?,?,?)",
               &[rid.into(), flow.into(), dumps(vars).into(), parent.into(), parent_step.into(), item_index.into(),
                 run_dir.into(), "running".into(), t.into(), t.into()])?;
        Ok(())
    }

    /// Claim a run id (status 'creating'); Error::Exists when a run with the same id ignoring
    /// case exists, except this run's own 'creating' row left by a crash, which is reused.
    #[allow(clippy::too_many_arguments)]
    pub fn reserve_run(&self, rid: &str, flow: &str, vars: &J, run_dir: &str, parent: Option<&str>,
                       parent_step: Option<&str>, item_index: Option<i64>) -> R<()> {
        self.tx(|| {
            let rows: Vec<RunRow> = self
                .q(&format!("select {RUN_COLS} from runs where lower(id) = lower(?)"), &[rid.into()])?
                .iter()
                .map(|r| run_row(r))
                .collect();
            for r in &rows {
                if !(r.id == rid && r.status == "creating" && r.parent.as_deref() == parent
                    && r.parent_step.as_deref() == parent_step && r.item_index == item_index)
                {
                    let extra = if r.id == rid {
                        String::new()
                    } else {
                        format!(" (run ids must differ in more than case: {})", crate::pyfmt::repr(rid))
                    };
                    return Err(Error::Exists(format!("run {} already exists{}", r.id, extra)));
                }
            }
            if !rows.is_empty() {
                self.w("update runs set flow = ?, vars = ?, run_dir = ?, updated = ? where id = ?",
                       &[flow.into(), dumps(vars).into(), run_dir.into(), now().into(), rid.into()])?;
                return Ok(());
            }
            self.create_run(rid, flow, vars, run_dir, parent, parent_step, item_index)?;
            self.w("update runs set status = 'creating' where id = ?", &[rid.into()])?;
            Ok(())
        })
    }

    /// creating -> pending, with the 'created' event, in one transaction.
    pub fn publish_run(&self, rid: &str, detail: &J) -> R<()> {
        self.tx(|| {
            let n = self.w("update runs set status = 'pending', reason = '', updated = ? where id = ? and status = 'creating'",
                           &[now().into(), rid.into()])?;
            if n != 1 {
                return Err(Error::Other(format!("run {rid} is not being created; not publishing it")));
            }
            self.event_j(rid, None, "created", detail)
        })
    }

    pub fn run(&self, rid: &str) -> R<Option<RunRow>> {
        Ok(self.q(&format!("select {RUN_COLS} from runs where id = ?"), &[rid.into()])?.first().map(|r| run_row(r)))
    }

    pub fn child_runs(&self, rid: &str, parent_step: &str) -> R<Vec<RunRow>> {
        Ok(self
            .q(&format!("select {RUN_COLS} from runs where parent = ? and parent_step = ? order by item_index"),
               &[rid.into(), parent_step.into()])?
            .iter()
            .map(|r| run_row(r))
            .collect())
    }

    pub fn children_of(&self, rid: &str) -> R<Vec<RunRow>> {
        Ok(self
            .q(&format!("select {RUN_COLS} from runs where parent = ? order by item_index"), &[rid.into()])?
            .iter()
            .map(|r| run_row(r))
            .collect())
    }

    pub fn set_run(&self, rid: &str, status: &str, reason: &str) -> R<()> {
        self.w("update runs set status = ?, reason = ?, updated = ? where id = ?",
               &[status.into(), reason.into(), now().into(), rid.into()])?;
        Ok(())
    }

    pub fn request_abort(&self, rid: &str) -> R<()> {
        self.w("update runs set abort = 1, updated = ? where id = ? or parent = ?", &[now().into(), rid.into(), rid.into()])?;
        Ok(())
    }

    /// Abort the whole run that this run belongs to.
    pub fn abort_top(&self, rid: &str) -> R<()> {
        match self.chain(rid)?.last() {
            Some((top, _)) => self.request_abort(top),
            None => Ok(()),
        }
    }

    /// Forced resume: clear the abort flag on the run and every run below it.
    pub fn clear_abort(&self, rid: &str) -> R<()> {
        self.tx(|| {
            let mut todo = vec![rid.to_string()];
            while let Some(r) = todo.pop() {
                self.w("update runs set abort = 0, updated = ? where id = ?", &[now().into(), r.as_str().into()])?;
                for c in self.q("select id from runs where parent = ?", &[r.as_str().into()])? {
                    todo.push(c[0].s());
                }
            }
            Ok(())
        })
    }

    /// Why the run must stop: the run or a run above it was aborted or reached a limit; whichever
    /// came first stays. A SIGINT / SIGTERM to this process is recorded here as an abort of the
    /// top-level run, so it behaves exactly like `flowrun abort`. A limit that is reached is recorded
    /// here too, and so is the used time: every running process asks this a few times per second.
    pub fn stopping(&self, rid: &str) -> R<Option<Stop>> {
        let mut chain = self.chain(rid)?;
        for (run, u) in &mut chain {
            u.active = self.save_time(run, u.active, u.time_limit > 0.0)?; // also after a stop, for finally steps
        }
        if let Some((run, u)) = chain.iter().find(|(_, u)| !u.limit_hit.is_empty()) {
            return Ok(Some(Stop::Limit { run: run.clone(), reason: u.limit_hit.clone() }));
        }
        if chain.iter().any(|(_, u)| u.abort) {
            return Ok(Some(Stop::Abort));
        }
        if let Some((top, _)) = chain.last().filter(|_| crate::sys::interrupted()) {
            self.request_abort(top)?;
            return Ok(Some(Stop::Abort));
        }
        for (run, u) in &chain {
            let reason = if u.time_up() {
                format!("limits.time reached: used {} of {}", duration(u.active), duration(u.time_limit))
            } else if u.cost_up() {
                format!("limits.cost_usd reached: used {} of {}", usd(u.cost), usd(u.cost_limit))
            } else {
                continue;
            };
            self.tx(|| {
                self.set_active(run, u.active)?;
                let n = self.w("update runs set limit_hit = ?, updated = ? where id = ? and limit_hit = '' and abort = 0",
                               &[reason.as_str().into(), now().into(), run.as_str().into()])?;
                if n == 1 { self.event(run, None, "limit_reached", &reason) } else { Ok(()) }
            })?;
            return self.stopping(rid); // another thread or an abort may have been first
        }
        Ok(None)
    }

    // time and cost ------------------------------------------------------
    pub fn usage(&self, rid: &str) -> R<Option<Usage>> {
        let rows = self.q("select abort, parent, time_limit, cost_limit, active, cost, uncosted, no_cost, limit_hit from runs where id = ?", &[rid.into()])?;
        Ok(rows.first().map(|r| Usage {
            abort: r[0].i() != 0,
            parent: r[1].opt_s().filter(|p| !p.is_empty()),
            time_limit: r[2].f(),
            cost_limit: r[3].f(),
            active: r[4].f(),
            cost: r[5].f(),
            uncosted: r[6].i(),
            no_cost: r[7].s(),
            limit_hit: r[8].s(),
        }))
    }

    /// The run and every run above it (bounded against a cycle).
    fn chain(&self, rid: &str) -> R<Vec<(String, Usage)>> {
        let mut out = vec![];
        let mut next = Some(rid.to_string());
        while let Some(id) = next.take().filter(|_| out.len() < 1000) {
            let Some(u) = self.usage(&id)? else { break };
            next = u.parent.clone();
            out.push((id, u));
        }
        Ok(out)
    }

    /// Give a run its limits, counted from what it used so far, and forget a limit that stopped it.
    pub fn set_limits(&self, rid: &str, l: &crate::flow::Limits) -> R<()> {
        let u = self.usage(rid)?.unwrap_or_default();
        let from = |used: f64, limit: Option<f64>| limit.map_or(0.0, |x| used + x);
        self.w("update runs set time_limit = ?, cost_limit = ?, limit_hit = '' where id = ?",
               &[from(u.active, l.time).into(), from(u.cost, l.cost_usd).into(), rid.into()])?;
        Ok(())
    }

    pub fn set_no_cost(&self, rid: &str, what: &str) -> R<()> {
        self.w("update runs set no_cost = ? where id = ?", &[what.into(), rid.into()])?;
        Ok(())
    }

    /// From now on, time counts for this run.
    pub fn start_clock(&self, rid: &str) -> R<()> {
        let before = self.usage(rid)?.map_or(0.0, |u| u.active);
        let t = Instant::now();
        self.clocks.lock().unwrap_or_else(|e| e.into_inner()).insert(rid.to_string(), Clock { before, start: t, saved: t });
        Ok(())
    }

    pub fn stop_clock(&self, rid: &str) -> R<()> {
        let c = self.clocks.lock().unwrap_or_else(|e| e.into_inner()).remove(rid);
        match c {
            Some(c) => self.set_active(rid, c.active()),
            None => Ok(()),
        }
    }

    /// The used time now; `saved` is what the database holds. Saves it when that is due.
    fn save_time(&self, rid: &str, saved: f64, save: bool) -> R<f64> {
        let (active, due) = match self.clocks.lock().unwrap_or_else(|e| e.into_inner()).get_mut(rid) {
            None => return Ok(saved),
            Some(c) => {
                let due = save && c.saved.elapsed() >= SAVE_EVERY;
                if due {
                    c.saved = Instant::now();
                }
                (c.active(), due)
            }
        };
        if due {
            self.set_active(rid, active)?;
        }
        Ok(active)
    }

    fn set_active(&self, rid: &str, active: f64) -> R<()> {
        self.w("update runs set active = ? where id = ?", &[active.into(), rid.into()])?;
        Ok(())
    }

    /// Record the end of an agent call, and add its cost to the run and every run above it.
    /// `resumed`: the session that the call continued.
    pub fn agent_exit(&self, rid: &str, path: &str, detail: &J, resumed: Option<&str>) -> R<()> {
        self.tx(|| {
            let (cost, uncosted) = match detail["cost_usd"].as_f64().filter(|c| c.is_finite() && *c >= 0.0) {
                Some(total) => (total - self.counted(rid, resumed, total)?, 0),
                None => (0.0, 1),
            };
            self.event_j(rid, Some(path), "agent_exit", detail)?;
            for (run, _) in self.chain(rid)? {
                self.w("update runs set cost = cost + ?, uncosted = uncosted + ? where id = ?", &[cost.into(), uncosted.into(), run.into()])?;
            }
            Ok(())
        })
    }

    /// Claude reports the total of the whole session, so a resumed call repeats the cost of the
    /// calls before it. A total below the last one means that the CLI started at zero again.
    fn counted(&self, rid: &str, session: Option<&str>, total: f64) -> R<f64> {
        let Some(session) = session else { return Ok(0.0) };
        let rows = self.q("select detail from events where run = ? and kind = 'agent_exit' order by id desc", &[rid.into()])?;
        let last = rows.iter()
            .filter_map(|r| serde_json::from_str::<J>(&r[0].s()).ok())
            .filter(|d| d["session"].as_str() == Some(session))
            .find_map(|d| d["cost_usd"].as_f64().filter(|c| *c > 0.0));
        Ok(last.filter(|c| *c <= total).unwrap_or(0.0))
    }

    pub fn list_runs(&self, limit: i64) -> R<Vec<RunRow>> {
        Ok(self
            .q(&format!("select {RUN_COLS} from runs where parent is null order by created desc limit ?"), &[limit.into()])?
            .iter()
            .map(|r| run_row(r))
            .collect())
    }

    // steps --------------------------------------------------------------
    pub fn ensure_step(&self, rid: &str, path: &str) -> R<()> {
        self.w("insert or ignore into steps (run, path, status) values (?, ?, 'pending')", &[rid.into(), path.into()])?;
        Ok(())
    }

    pub fn step(&self, rid: &str, path: &str) -> R<StepRow> {
        self.q(&format!("select {STEP_COLS} from steps where run = ? and path = ?"), &[rid.into(), path.into()])?
            .first()
            .map(|r| step_row(r))
            .ok_or_else(|| Error::Other("list index out of range".into()))
    }

    pub fn steps(&self, rid: &str) -> R<Vec<StepRow>> {
        Ok(self
            .q(&format!("select {STEP_COLS} from steps where run = ? order by rowid"), &[rid.into()])?
            .iter()
            .map(|r| step_row(r))
            .collect())
    }

    /// {path: status} of every step of a run (one query per scheduler scan).
    pub fn step_statuses(&self, rid: &str) -> R<std::collections::HashMap<String, String>> {
        Ok(self
            .q("select path, status from steps where run = ?", &[rid.into()])?
            .iter()
            .map(|r| (r[0].s(), r[1].s()))
            .collect())
    }

    pub fn update_step(&self, rid: &str, path: &str, kw: &[F]) -> R<()> {
        if kw.is_empty() {
            return Ok(());
        }
        let cols: Vec<String> = kw.iter().map(|f| format!("{} = ?", f.col())).collect();
        let mut args: Vec<Val> = kw.iter().map(F::val).collect();
        args.push(rid.into());
        args.push(path.into());
        self.w(&format!("update steps set {} where run = ? and path = ?", cols.join(", ")), &args)?;
        Ok(())
    }

    /// The checked outputs of a step (a JSON object), or "".
    pub fn outputs(&self, rid: &str, path: &str) -> R<String> {
        Ok(self.q("select outputs from steps where run = ? and path = ?", &[rid.into(), path.into()])?.first().map(|r| r[0].s()).unwrap_or_default())
    }

    /// The provider that --provider or FLOW_PROVIDER forced on this run, so that a resume keeps it.
    pub fn forced_provider(&self, rid: &str) -> R<Option<String>> {
        Ok(self.q("select provider from runs where id = ?", &[rid.into()])?.first().map(|r| r[0].s()).filter(|p| !p.is_empty()))
    }

    pub fn set_forced_provider(&self, rid: &str, provider: &str) -> R<()> {
        self.w("update runs set provider = ? where id = ?", &[provider.into(), rid.into()])?;
        Ok(())
    }

    /// A new loop pass: the loop's own steps back to a clean pending. Rows of deeper steps go away:
    /// an inner loop that is not needed this time must not leave them unfinished.
    pub fn reset_subtree(&self, rid: &str, prefix: &str) -> R<()> {
        let n: Val = (prefix.chars().count() as i64).into();
        self.w("delete from steps where run = ? and substr(path, 1, ?) = ? and instr(substr(path, ? + 1), '/') > 0", &[rid.into(), n.clone(), prefix.into(), n])?;
        self.w("update steps set status = 'pending', attempts = 0, check_attempts = 0, outcome = '', failure_class = '', reason = '', feedback = '', phase = '', outputs = '', started = null, finished = null where run = ? and substr(path, 1, ?) = ?",
               &[rid.into(), (prefix.chars().count() as i64).into(), prefix.into()])?;
        Ok(())
    }

    /// Resume: every step left 'running' by a crash goes back to pending.
    pub fn reset_running(&self, rid: &str) -> R<i64> {
        self.w("update steps set status = 'pending' where run = ? and status = 'running'", &[rid.into()])
    }

    // for_each_manifests -------------------------------------------------------------
    pub fn for_each_manifest(&self, rid: &str, path: &str) -> R<Option<(String, String)>> {
        Ok(self
            .q("select sha256, manifest from for_each_manifests where run = ? and path = ?", &[rid.into(), path.into()])?
            .first()
            .map(|r| (r[0].s(), r[1].s())))
    }

    pub fn save_for_each_manifest(&self, rid: &str, path: &str, sha: &str, manifest: &J) -> R<()> {
        self.w("insert or ignore into for_each_manifests (run, path, sha256, manifest, created) values (?,?,?,?,?)",
               &[rid.into(), path.into(), sha.into(), dumps(manifest).into(), now().into()])?;
        Ok(())
    }

    pub fn add_for_each_reject(&self, rid: &str, path: &str, item_index: i64, files: &[String]) -> R<()> {
        let j = J::Array(files.iter().map(|f| J::String(f.clone())).collect());
        self.w("insert or ignore into for_each_rejects (run, path, item_index, files, created) values (?,?,?,?,?)",
               &[rid.into(), path.into(), item_index.into(), dumps(&j).into(), now().into()])?;
        Ok(())
    }

    /// [(item_index, files json)]
    pub fn for_each_rejects(&self, rid: &str, path: &str) -> R<Vec<(i64, String)>> {
        Ok(self
            .q("select item_index, files from for_each_rejects where run = ? and path = ? order by item_index",
               &[rid.into(), path.into()])?
            .iter()
            .map(|r| (r[0].i(), r[1].s()))
            .collect())
    }

    // sessions -----------------------------------------------------------
    /// (provider, session_id)
    pub fn session(&self, rid: &str, agent: &str, grp: &str) -> R<Option<(String, String)>> {
        Ok(self
            .q("select provider, session_id from sessions where run = ? and agent = ? and grp = ?",
               &[rid.into(), agent.into(), grp.into()])?
            .first()
            .map(|r| (r[0].s(), r[1].s())))
    }

    pub fn save_session(&self, rid: &str, agent: &str, grp: &str, provider: &str, sid: &str) -> R<()> {
        self.w("insert or replace into sessions (run, agent, grp, provider, session_id) values (?,?,?,?,?)",
               &[rid.into(), agent.into(), grp.into(), provider.into(), sid.into()])?;
        Ok(())
    }

    pub fn drop_session(&self, rid: &str, agent: &str, grp: &str) -> R<()> {
        self.w("delete from sessions where run = ? and agent = ? and grp = ?", &[rid.into(), agent.into(), grp.into()])?;
        Ok(())
    }

    // events -------------------------------------------------------------
    pub fn event(&self, rid: &str, path: Option<&str>, kind: &str, detail: &str) -> R<()> {
        self.w("insert into events (run, path, ts, kind, detail) values (?,?,?,?,?)",
               &[rid.into(), path.into(), now().into(), kind.into(), head(detail, 4000).into()])?;
        Ok(())
    }

    /// event() with a non-str detail: json.dumps(detail)
    pub fn event_j(&self, rid: &str, path: Option<&str>, kind: &str, detail: &J) -> R<()> {
        match detail {
            J::String(s) => self.event(rid, path, kind, s),
            d => self.event(rid, path, kind, &dumps(d)),
        }
    }

    pub fn events(&self, rid: &str, limit: i64) -> R<Vec<EventRow>> {
        let mut v: Vec<EventRow> = self
            .q("select path, ts, kind, detail from events where run = ? order by id desc limit ?", &[rid.into(), limit.into()])?
            .iter()
            .map(|r| EventRow { path: r[0].opt_s(), ts: r[1].f(), kind: r[2].s(), detail: r[3].opt_s() })
            .collect();
        v.reverse();
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incompatible_db_is_refused() {
        let d = std::env::temp_dir().join(format!("flowrun-st-{}", crate::pyfmt::rand_u64()));
        std::fs::create_dir_all(&d).unwrap();
        let db = d.join("flowrun.db");
        Conn::open(&db).unwrap().exec("create table runs (id text primary key)").unwrap();
        let err = State::open(&db).err().expect("must refuse").to_string();
        assert!(err.contains("incompatible flowrun version"), "{err}");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn ten_times_ten_cents_is_one_dollar() {
        let d = std::env::temp_dir().join(format!("flowrun-st-{}", crate::pyfmt::rand_u64()));
        let st = State::open(&d.join("flowrun.db")).unwrap();
        st.w("insert into runs (id, flow, vars, run_dir, status, created, updated, cost_limit) values ('r', 'f', '{}', 'd', 'running', 1, 2, 1.0)", &[]).unwrap();
        for i in 0..10 {
            assert!(st.stopping("r").unwrap().is_none(), "after {i} calls");
            st.agent_exit("r", "a", &serde_json::json!({"cost_usd": 0.1}), None).unwrap();
        }
        assert!(matches!(st.stopping("r").unwrap(), Some(Stop::Limit { .. })));
        st.close();
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn many_processes_may_open_a_new_or_an_old_database_at_once() {
        for i in 0..20 {
            let d = std::env::temp_dir().join(format!("flowrun-st-{}", crate::pyfmt::rand_u64()));
            std::fs::create_dir_all(&d).unwrap();
            let db = d.join("flowrun.db");
            let old = Conn::open(&db).unwrap();
            let sql = "create table runs (id text primary key, flow text not null, vars text not null, parent text, parent_step text, item_index integer, run_dir text not null, status text not null, created real not null, updated real not null, reason text default '', abort integer default 0)";
            old.exec(if i % 2 == 0 { sql } else { "" }).unwrap();
            drop(old);
            let go = std::sync::Barrier::new(8);
            std::thread::scope(|sc| {
                for _ in 0..8 {
                    sc.spawn(|| {
                        go.wait();
                        State::open(&db).unwrap().close();
                    });
                }
            });
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn a_database_without_limits_is_upgraded() {
        let d = std::env::temp_dir().join(format!("flowrun-st-{}", crate::pyfmt::rand_u64()));
        std::fs::create_dir_all(&d).unwrap();
        let db = d.join("flowrun.db");
        let old = Conn::open(&db).unwrap();
        old.exec("create table runs (id text primary key, flow text not null, vars text not null, parent text, parent_step text, item_index integer, run_dir text not null, status text not null, created real not null, updated real not null, reason text default '', abort integer default 0)").unwrap();
        old.exec("insert into runs (id, flow, vars, run_dir, status, created, updated) values ('r', 'f', '{}', 'd', 'failed', 1, 2)").unwrap();
        drop(old);
        let st = State::open(&db).unwrap();
        assert!(st.stopping("r").unwrap().is_none());
        st.agent_exit("r", "a", &serde_json::json!({"cost_usd": 0.5}), None).unwrap();
        st.agent_exit("r", "a", &serde_json::json!({"cost_usd": null}), None).unwrap();
        let u = st.usage("r").unwrap().unwrap();
        assert_eq!((u.time_limit, u.cost_limit, u.active, u.cost, u.uncosted, u.no_cost.as_str()), (0.0, 0.0, 0.0, 0.5, 1, ""));
        drop(State::open(&db).unwrap()); // and opening it again is fine
        st.close();
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn tx_rolls_back_on_panic_and_sets_user_version() {
        let d = std::env::temp_dir().join(format!("flowrun-st-{}", crate::pyfmt::rand_u64()));
        let db = d.join("flowrun.db");
        let st = State::open(&db).unwrap();
        let ver: i64 = st.q("pragma user_version", &[]).unwrap()[0][0].i();
        assert_eq!(ver, 1);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = st.tx::<()>(|| {
                st.create_run("r1", "f", &serde_json::json!({}), "m", None, None, None).unwrap();
                panic!("boom inside tx");
            });
        }));
        assert!(res.is_err());
        assert!(st.run("r1").unwrap().is_none(), "panicking tx must roll back");
        let _ = std::fs::remove_dir_all(d);
    }
}
