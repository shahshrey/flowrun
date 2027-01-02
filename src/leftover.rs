//! Steps that outlive flowrun. Windows ends them with flowrun (Job Objects); on Linux and macOS a
//! killed flowrun leaves them running, so the next runner must end them before it starts anything.
//!
//! Every process that run_process starts has a record next to its log while it runs: `logs/<token>.proc` with the lines token, boot id, step, process id, start time.
//! On Linux and macOS the child writes its own process id before it becomes the command, and on
//! Windows it is still suspended then, so nothing ever runs without a record.
//!
//! A process id alone proves nothing, because it can be used again. A process is ours only if its
//! start time is the recorded one or if it carries our random token in its environment, which
//! everything it starts inherits. One such process in the recorded group proves the whole group, since
//! a group's id is not used again while the group has a member.
//!
//! When a command ends or is stopped, its group is killed, but what moved to another group or session
//! may live on, for example a server for the step's check. The record then becomes `<token>.left`, and
//! with the next runner `<token>.old`: that runner ends it only if it starts the same work again.
use crate::err::{Error, R};
use crate::pyfmt::uuid4;
use crate::sys;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const TOKEN: &str = "FLOW_PROC_ID";

pub struct Record {
    path: PathBuf,
    file: File,
    token: String,
}

impl Record {
    pub fn create(log_path: &Path, step: &str) -> R<Record> {
        let token = uuid4();
        let path = log_path.with_file_name(format!("{token}.proc"));
        let mut file = OpenOptions::new().write(true).create_new(true).open(&path)?;
        file.write_all(format!("{token}\n{}\n{step}\n", sys::boot_id()).as_bytes())?;
        Ok(Record { path, file, token })
    }

    /// The value of TOKEN for the process.
    pub fn env(&self) -> String {
        match std::env::var(TOKEN) {
            Ok(outer) if !outer.is_empty() => format!("{outer}/{}", self.token),
            _ => self.token.clone(),
        }
    }

    /// The same open file, to write the process id from the child.
    #[cfg(unix)]
    pub fn handle(&self) -> std::io::Result<File> {
        self.file.try_clone()
    }

    pub fn line(&self, text: &str) -> std::io::Result<()> {
        (&self.file).write_all(format!("{text}\n").as_bytes())
    }

    /// The first process `pid` has ended and its group was killed.
    pub fn close(self, pid: u32) {
        #[cfg(unix)]
        {
            let group = sys::group_members(pid); // first: they are dying, and must not look like strays
            if sys::find_by_env(&|e| carries(e, &self.token)).iter().any(|p| !group.iter().any(|m| m.0 == *p)) {
                let _ = std::fs::rename(&self.path, self.path.with_extension("left"));
                return;
            }
        }
        let _ = pid;
        self.remove();
    }

    pub fn remove(self) {
        drop(self.file);
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg_attr(windows, allow(dead_code))] // Windows needs only the process id and the start time
struct Saved {
    token: String,
    boot: String,
    step: String,
    pid: u32,
    /// Empty when flowrun died before it could write it.
    start: String,
}

/// None: it never became the command.
fn parse(text: &str) -> Option<Saved> {
    let mut l = text.lines();
    let mut next = || l.next().map(str::to_string);
    let (token, boot, step) = (next()?, next()?, next()?);
    let pid = next()?.parse().ok().filter(|p| *p > 1)?;
    Some(Saved { token, boot, step, pid, start: next().unwrap_or_default() })
}

/// For a new runner: end what was running when the last one died. The caller holds the run's lock. A
/// child shares that lock until it becomes the command, so no record can still be waiting for its
/// process id. Returns (step, process id) of what was alive; Error::LockHeld when something stays alive.
pub fn end_interrupted(logs: &Path) -> R<Vec<(String, u32)>> {
    #[cfg(unix)]
    if let Ok(mine) = std::env::var(TOKEN) {
        let mine = format!("{TOKEN}={mine}");
        for path in [records(logs, "proc")?, records(logs, "left")?, records(logs, "old")?].concat() {
            if let Some(s) = parse(&String::from_utf8_lossy(&std::fs::read(&path)?)).filter(|s| carries(mine.as_bytes(), &s.token)) {
                return Err(Error::LockHeld(format!("this terminal or program was started by step {} of the run and may have to end first. Resume from another terminal, or with --detach", s.step)));
            }
        }
    }
    let ended = end_records(logs, "proc", None)?;
    for path in records(logs, "left")? {
        std::fs::rename(&path, path.with_extension("old"))?;
    }
    Ok(ended)
}

/// Before work starts again: end what it left behind under an earlier runner.
pub fn end_old(logs: &Path, work: &str) -> R<Vec<(String, u32)>> {
    end_records(logs, "old", Some(work))
}

fn records(logs: &Path, ext: &str) -> R<Vec<PathBuf>> {
    let dir = match std::fs::read_dir(logs) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.into()),
    };
    let mut out = vec![];
    for entry in dir {
        out.push(entry?.path());
    }
    out.retain(|p| p.extension().is_some_and(|x| x == ext));
    Ok(out)
}

fn end_records(logs: &Path, ext: &str, work: Option<&str>) -> R<Vec<(String, u32)>> {
    let mut ended = vec![];
    for path in records(logs, ext)? {
        let text = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue, // a step beside this one removed its own
            Err(e) => return Err(e.into()),
        };
        if let Some(s) = parse(&String::from_utf8_lossy(&text)) {
            if work.is_some_and(|w| w != s.step) {
                continue;
            }
            match end(&s, ext == "proc") {
                Ok(true) => ended.push((s.step, s.pid)),
                Ok(false) => {}
                Err(pids) => {
                    let pids: Vec<String> = pids.iter().map(u32::to_string).collect();
                    let force = if work.is_some() { " with --force" } else { "" }; // see run_step_safe
                    return Err(Error::LockHeld(format!(
                        "step {} still has running processes from before flowrun stopped (pid {}), and flowrun could not end them or make sure that they are its own. End them and resume again{force}. If they have nothing to do with this run, delete {}",
                        s.step, pids.join(", "), path.display())));
                }
            }
        }
        std::fs::remove_file(&path)?;
    }
    Ok(ended)
}

/// Ok(true): it was alive and has ended. Err: these processes are still alive.
#[cfg(windows)]
fn end(s: &Saved, _group: bool) -> Result<bool, Vec<u32>> {
    match sys::end_process(s.pid, &s.start, (crate::agents::KILL_WAIT * 1000.0) as u32) {
        Some(false) => Err(vec![s.pid]),
        x => Ok(x.is_some()),
    }
}

/// An entry of a process's environment names our token. A flowrun inside a step adds its own token
/// after the one it got, so the outer run also knows what the inner one started.
#[cfg(unix)]
fn carries(entry: &[u8], token: &str) -> bool {
    entry.strip_prefix(TOKEN.as_bytes()).and_then(|v| v.strip_prefix(b"=")).is_some_and(|v| v.split(|c| *c == b'/').any(|t| t == token.as_bytes()))
}

/// Ok(true): it was alive and has ended. Err: these processes are still alive. Without `group`, the
/// recorded group has ended before, and its id may belong to others now.
#[cfg(unix)]
fn end(s: &Saved, group: bool) -> Result<bool, Vec<u32>> {
    use std::time::{Duration, Instant};
    if s.boot != sys::boot_id() {
        return Ok(false); // the computer was restarted
    }
    let mut ours = vec![(s.pid, s.start.clone())];
    let begun = Instant::now();
    let mut asked: Option<Instant> = None;
    let mut quiet = 0;
    loop {
        let mut group = if group { sys::group_members(s.pid) } else { vec![] };
        if !s.start.is_empty() && group.iter().any(|(pid, start)| *pid == s.pid && !start.is_empty() && *start != s.start) {
            group.clear(); // another process has the id of our first one: our group had ended before that
        }
        // also what moved to a group or session of its own, as `timeout` and the tools of an agent do
        let carriers = sys::find_by_env(&|e| carries(e, &s.token));
        let strays: Vec<u32> = carriers.iter().copied().filter(|p| !group.iter().any(|m| m.0 == *p)).collect();
        if group.is_empty() && strays.is_empty() {
            quiet += 1;
            if quiet == 2 {
                return Ok(asked.is_some()); // looked twice: a process has no environment for a moment when it becomes a new program
            }
        } else {
            quiet = 0;
        }
        let proven = group.iter().any(|m| (!m.1.is_empty() && ours.contains(m)) || carriers.contains(&m.0));
        if proven {
            ours.extend(group.iter().cloned());
        }
        if proven || !strays.is_empty() {
            let sig = match asked {
                None => 15, // SIGTERM first, as for a step that is stopped
                Some(t) if t.elapsed() >= Duration::from_secs(1) => 9,
                Some(_) => 0,
            };
            asked.get_or_insert_with(Instant::now);
            if sig != 0 {
                if proven {
                    sys::killpg(s.pid, sig);
                }
                for p in &strays {
                    sys::kill_one(*p, sig);
                }
            }
        }
        if begun.elapsed().as_secs_f64() > crate::agents::KILL_WAIT {
            return Err(group.into_iter().map(|m| m.0).chain(strays).collect());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::run_process;
    use crate::engine::find_python;
    use crate::pyfmt::{pstr, rand_u64};
    use std::process::{Child, Command};
    use std::time::Duration;

    const SLEEP: &str = "import time; time.sleep(60)";

    fn logs() -> PathBuf {
        let d = std::env::temp_dir().join(format!("flowrun-left-{:x}", rand_u64())).join("logs");
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Python in a process group of its own, as flowrun starts it. It has no token.
    fn python(code: &str) -> Child {
        let mut c = Command::new(find_python());
        c.args(["-I", "-c", code]);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut c, 0);
        c.spawn().unwrap()
    }

    fn start_time(c: &Child) -> String {
        #[cfg(windows)]
        return sys::start_of(std::os::windows::io::AsRawHandle::as_raw_handle(c) as sys::Handle);
        #[cfg(unix)]
        sys::start_time(c.id())
    }

    fn record(logs: &Path, boot: &str, pid: u32, start: &str) -> PathBuf {
        let p = logs.join("a.1.t.proc");
        std::fs::write(&p, format!("no-such-token\n{boot}\na\n{pid}\n{start}\n")).unwrap();
        p
    }

    #[test]
    fn a_process_that_got_the_recorded_id_later_is_left_alone() {
        let logs = logs();
        let mut other = python(SLEEP);
        for (boot, start) in [(sys::boot_id(), "1".to_string()), ("an earlier boot".into(), if cfg!(windows) { "1".into() } else { start_time(&other) })] {
            let p = record(&logs, &boot, other.id(), &start);
            assert_eq!(end_interrupted(&logs).unwrap(), []);
            assert!(!p.exists(), "nothing of ours is left, so the record goes away");
            assert!(other.try_wait().unwrap().is_none(), "a process that flowrun did not start was ended");
        }
        other.kill().unwrap();
        other.wait().unwrap();
        let _ = std::fs::remove_dir_all(logs.parent().unwrap());
    }

    #[test]
    fn the_recorded_process_is_ended_even_if_it_ignores_a_polite_request() {
        let logs = logs();
        let ready = logs.join("ready");
        let mut ours = python(&format!("import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); open({:?}, 'w').close(); time.sleep(60)", pstr(&ready)));
        while !ready.exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let p = record(&logs, &sys::boot_id(), ours.id(), &start_time(&ours));
        assert_eq!(end_interrupted(&logs).unwrap(), [("a".to_string(), ours.id())]);
        assert!(!p.exists());
        assert!(ours.try_wait().unwrap().is_some());
        let _ = std::fs::remove_dir_all(logs.parent().unwrap());
    }

    /// The first process of the group is gone and the rest does not carry our token: it may be
    /// somebody else's group, so flowrun neither ends it nor starts the step beside it.
    #[cfg(unix)]
    #[test]
    fn a_group_that_cannot_be_proven_is_not_ended_and_blocks_the_run() {
        let logs = logs();
        let pidfile = logs.join("member");
        let mut first = python(&format!("import subprocess, sys; p = subprocess.Popen([sys.executable, '-I', '-c', {SLEEP:?}]); open({:?}, 'w').write(str(p.pid))", pstr(&pidfile)));
        let start = start_time(&first);
        first.wait().unwrap();
        let member: u32 = std::fs::read_to_string(&pidfile).unwrap().parse().unwrap();
        let p = record(&logs, &sys::boot_id(), first.id(), &start);
        let Err(Error::LockHeld(why)) = end_interrupted(&logs) else { panic!("the run must not go on") };
        assert!(why.contains(&format!("(pid {member})")) && why.contains(&pstr(&p)), "{why}");
        assert_eq!(sys::group_members(first.id()).iter().map(|m| m.0).collect::<Vec<_>>(), [member], "it still runs");
        sys::killpg(first.id(), 9);
        while !sys::group_members(first.id()).is_empty() {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(end_interrupted(&logs).unwrap(), []);
        assert!(!p.exists());
        let _ = std::fs::remove_dir_all(logs.parent().unwrap());
    }

    #[test]
    fn a_process_is_recorded_before_it_runs_and_only_while_it_runs() {
        let logs = logs();
        let code = "import glob, os, sys; print(open(glob.glob(sys.argv[1] + '/*.proc')[0]).read().split('\\n')[3] == str(os.getpid()))";
        let env: Vec<(String, String)> = std::env::vars().collect();
        let argv = [find_python(), "-I".into(), "-c".into(), code.into(), pstr(&logs)];
        let r = run_process(&argv, None, &env, &logs, 60.0, &logs.join("a.1.log"), None).unwrap();
        assert_eq!(r.stdout.trim(), "True", "{}", r.stderr);
        assert!(run_process(&["no-such-program".into()], None, &env, &logs, 60.0, &logs.join("b.1.log"), None).is_err());
        let left: Vec<PathBuf> = std::fs::read_dir(&logs).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|x| x == "proc")).collect();
        assert_eq!(left, Vec::<PathBuf>::new());
        let _ = std::fs::remove_dir_all(logs.parent().unwrap());
    }
}
