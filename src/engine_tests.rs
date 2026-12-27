//! Engine tests (white-box, with the Python fake agent tests/fake_agent.py through provider = "command").
use crate::engine::{find_python, Config, Engine};
use crate::err::Error;
use crate::lock::FileLock;
use crate::pyfmt::{posix, pstr};
use crate::state::F;
use serde_json::{json, Value as J};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const AGENTS_TOML: &str = "[default]\nprovider = \"command\"\nmax_parallel = 3\ntimeout_s = 60\n[agents.worker]\n[agents.checker]\n[agents.ops]\nmax_parallel = 1\n";

struct T {
    tmp: PathBuf,
    flows: PathBuf,
    runs: PathBuf,
    script: PathBuf,
    log: PathBuf,
}

fn fake() -> String {
    posix(pstr(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fake_agent.py")))
}

impl T {
    fn new() -> T {
        let tmp = crate::pyfmt::resolve(&std::env::temp_dir().join(format!("flowtest-rs-{:x}", crate::pyfmt::rand_u64())));
        let (flows, agents, runs) = (tmp.join("flows"), tmp.join("agents"), tmp.join("runs"));
        for d in [&flows, &agents, &runs] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(agents.join("agents.toml"), AGENTS_TOML).unwrap();
        for a in ["worker", "checker", "ops"] {
            std::fs::write(agents.join(format!("{a}.md")), format!("# {a}\nRole text for {a}.\n")).unwrap();
        }
        let t = T { script: tmp.join("script.json"), log: tmp.join("calls.jsonl"), tmp, flows, runs };
        t.plan(json!({}));
        t
    }

    fn engine(&self) -> Engine {
        let mut c = Config::new(self.tmp.clone());
        c.flows_dir = self.flows.clone();
        c.agents_dir = self.tmp.join("agents");
        c.runs_root = self.runs.clone();
        c.command_override = Some(vec![find_python(), "-X".into(), "utf8".into(), "-I".into(), fake()]);
        c.extra_env = vec![("FAKE_SCRIPT".into(), pstr(&self.script)), ("FAKE_LOG".into(), pstr(&self.log))];
        let bin = self.tmp.join("bin"); // see fake_claude
        if bin.exists() {
            let sep = if cfg!(windows) { ";" } else { ":" };
            c.extra_env.push(("PATH".into(), format!("{}{sep}{}", pstr(&bin), std::env::var("PATH").unwrap())));
        }
        c.log = false;
        Engine::new(c).unwrap()
    }

    /// Every agent uses the `claude` provider, and `claude` on PATH is the fake agent: it reports a cost.
    fn fake_claude(&self) {
        let bin = self.tmp.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        if cfg!(windows) {
            std::fs::write(bin.join("claude.cmd"), format!("@\"{}\" -X utf8 -I \"{}\" %*\r\n", find_python(), fake())).unwrap();
        } else {
            let p = bin.join("claude");
            std::fs::write(&p, format!("#!/bin/sh\nexec \"{}\" -X utf8 -I \"{}\" \"$@\"\n", find_python(), fake())).unwrap();
            assert!(std::process::Command::new("chmod").arg("+x").arg(&p).status().unwrap().success());
        }
        std::fs::write(self.tmp.join("agents").join("agents.toml"), AGENTS_TOML.replace("\"command\"", "\"claude\"")).unwrap();
    }

    fn flow(&self, name: &str, text: &str) {
        std::fs::write(self.flows.join(format!("{name}.toml")), text).unwrap();
    }

    fn script_file(&self, name: &str, body: &str) -> String {
        let p = self.tmp.join(format!("{name}.py"));
        std::fs::write(&p, body).unwrap();
        posix(pstr(&p))
    }

    fn plan(&self, d: J) {
        std::fs::write(&self.script, d.to_string()).unwrap();
    }

    fn calls(&self) -> Vec<J> {
        std::fs::read_to_string(&self.log).unwrap_or_default().lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn steps_called(&self) -> Vec<String> {
        self.calls().iter().map(|c| c["step"].as_str().unwrap().to_string()).collect()
    }

    fn statuses(&self, e: &Engine, rid: &str) -> Vec<(String, String)> {
        e.state().unwrap().steps(rid).unwrap().into_iter().map(|s| (s.path, s.status)).collect()
    }

    fn run(&self, name: &str) -> (Engine, String, String) {
        let e = self.engine();
        let rid = e.start(name, &[], None, None, None, None).unwrap();
        let st = e.execute(&rid).unwrap();
        (e, rid, st)
    }
}

impl Drop for T {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.tmp);
    }
}

fn st(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

const AG: &str = "agent = \"worker\"";

#[test]
fn dag_order_and_parallel_barrier() {
    let t = T::new();
    t.flow("f", &format!("flow = \"f\"\n[[steps]]\nid = \"a\"\n{AG}\n[[steps]]\nid = \"b\"\nafter = [\"a\"]\n{AG}\n[[steps]]\nid = \"c\"\nafter = [\"a\"]\n{AG}\n[[steps]]\nid = \"d\"\nafter = [\"b\", \"c\"]\n{AG}\n"));
    t.plan(json!({"b": {"barrier": "bc", "parties": 2}, "c": {"barrier": "bc", "parties": 2}, "*": {}}));
    let (_e, _rid, s) = t.run("f");
    assert_eq!(s, "passed");
    let order = t.steps_called();
    assert_eq!(order[0], "a");
    assert_eq!(order[3], "d");
    assert!(t.calls().iter().all(|c| c["env_ok"] == json!(true) && c["prompt_has_role"] == json!(true)));
}

#[test]
fn check_retries_with_feedback_then_passes_and_attempts_are_atomic() {
    let t = T::new();
    let chk = t.script_file("chk", "import os, sys\nfrom pathlib import Path\np = Path(os.environ['FLOW_RUN_DIR']) / 'out.txt'\nif p.exists() and p.read_text() == 'good':\n    print('ok'); sys.exit(0)\nprint('FAIL: out.txt must say good'); sys.exit(1)\n");
    t.flow("f", &format!("flow = \"f\"\n[[steps]]\nid = \"a\"\n{AG}\n[steps.check]\ncommand = [\"{chk}\"]\nmax_attempts = 3\n"));
    t.plan(json!({"a": [{"write": {"out.txt": "bad"}}, {"write": {"out.txt": "good"}, "require_feedback": "out.txt must say good"}]}));
    let (e, rid, s) = t.run("f");
    assert_eq!(s, "passed");
    let c = t.calls();
    assert_eq!(c.len(), 2);
    assert!(c[1]["feedback"].as_str().unwrap().contains("out.txt must say good"));
    let row = e.state().unwrap().step(&rid, "a").unwrap();
    assert_eq!((row.attempts, row.check_attempts, row.outcome.as_str()), (2, 2, "pass"));
    let passed = e.state().unwrap().events(&rid, 200).unwrap().into_iter().filter(|x| x.kind == "passed").count();
    assert_eq!(passed, 1);
}

const REVIEWED: &str = "flow = \"f\"\n[[steps]]\nid = \"a\"\nagent = \"worker\"\nthread = \"t\"\nprompt = \"WRITE-IT\"\n[steps.check]\nCMDagent = \"checker\"\nprompt = \"IS-IT-RIGHT\"\nmax_attempts = 2\n";

#[test]
fn agent_check_rejects_with_feedback_then_approves() {
    let t = T::new();
    t.flow("f", &REVIEWED.replace("CMD", ""));
    t.plan(json!({"a": [{}, {"require_feedback": "name the Moon"}], "a.check": [{"outcome": "fail name the Moon"}, {}]}));
    let (e, rid, s) = t.run("f");
    assert_eq!(s, "passed");
    assert_eq!(t.steps_called(), ["a", "a.check", "a", "a.check"]);
    let c = t.calls();
    assert_eq!(c[0]["session"], c[2]["session"], "the author keeps its thread");
    assert_ne!(c[1]["session"], c[3]["session"], "each review is a fresh session");
    assert_eq!((&c[3]["feedback"], &c[3]["resume"]), (&json!(""), &json!(false)));
    let row = e.state().unwrap().step(&rid, "a").unwrap();
    assert_eq!((row.attempts, row.check_attempts), (2, 2));
    assert_eq!(t.statuses(&e, &rid), st(&[("a", "passed")]), "a review is not a step of its own");
}

#[test]
fn script_check_runs_before_the_reviewer() {
    let t = T::new();
    let chk = t.script_file("chk", "import os, sys\nfrom pathlib import Path\nok = (Path(os.environ['RUN_DIR']) / 'ok').exists()\nprint('tests ' + ('ok' if ok else 'red')); sys.exit(0 if ok else 1)\n");
    t.flow("f", &REVIEWED.replace("CMD", &format!("command = [\"{chk}\"]\n")));
    t.plan(json!({"a": [{}, {"write": {"ok": "1"}}], "a.check": {}}));
    assert_eq!(t.run("f").2, "passed");
    assert_eq!(t.steps_called(), ["a", "a", "a.check"], "no review is spent on red tests");
}

#[test]
fn check_without_a_verdict_does_not_use_an_attempt() {
    let t = T::new();
    // the reviewer crashes once, then approves: the author is not asked again
    t.flow("f", &REVIEWED.replace("CMD", ""));
    t.plan(json!({"a": {}, "a.check": [{"outcome": "none", "exit": 1}, {}]}));
    let (e, rid, s) = t.run("f");
    assert_eq!(s, "passed");
    assert_eq!(t.steps_called(), ["a", "a.check", "a.check"]);
    assert_eq!(e.state().unwrap().step(&rid, "a").unwrap().attempts, 1);
    // a script that always exits 75 never judged the work: fail with that reason
    let t = T::new();
    let chk = t.script_file("chk", "import sys; print('service down'); sys.exit(75)\n");
    t.flow("f", &format!("flow = \"f\"\n[[steps]]\nid = \"a\"\n{AG}\n[steps.check]\ncommand = [\"{chk}\"]\nmax_attempts = 5\n"));
    let (e, rid, s) = t.run("f");
    assert_eq!((s.as_str(), t.steps_called().len()), ("failed", 1));
    let row = e.state().unwrap().step(&rid, "a").unwrap();
    assert!(row.reason.contains("no verdict") && row.reason.contains("service down"), "{}", row.reason);
}

#[test]
fn agent_check_gates_a_loop() {
    let t = T::new();
    t.flow("f", "flow = \"f\"\n[[steps]]\nid = \"l\"\n[steps.check]\nagent = \"checker\"\nprompt = \"OK?\"\nmax_attempts = 2\n[[steps.loop]]\nid = \"w\"\nagent = \"worker\"\n");
    t.plan(json!({"w": [{}, {"require_feedback": "too long"}], "l.check": [{"outcome": "fail too long"}, {}]}));
    assert_eq!(t.run("f").2, "passed");
    assert_eq!(t.steps_called(), ["l/w", "l.check", "l/w", "l.check"]);
}

#[test]
fn outputs_choose_the_branch_and_reach_later_steps() {
    let t = T::new();
    let save = t.script_file("save", "import os, sys\nfrom pathlib import Path\n(Path(os.environ['RUN_DIR']) / 'got.txt').write_text(sys.argv[1])\n");
    t.flow("f", &format!("flow = \"f\"\n[[steps]]\nid = \"triage\"\n{AG}\n[steps.outputs]\nkind = [\"bug\", \"idea\"]\nn = \"number\"\n[steps.retry]\nmax_attempts = 2\n\
        [[steps]]\nid = \"fix\"\nafter = [\"triage\"]\nwhen = \"{{{{steps.triage.kind}}}} == bug\"\n{AG}\n\
        [[steps]]\nid = \"build\"\nafter = [\"triage\"]\nwhen = \"{{{{steps.triage.kind}}}} == idea\"\n{AG}\n\
        [[steps]]\nid = \"try-build\"\nafter = [\"build\"]\n{AG}\n\
        [[steps]]\nid = \"end\"\nafter = [\"fix\", \"try-build\"]\n[steps.run]\ncommand = [\"{save}\", \"{{{{steps.triage.kind}}}}-{{{{ steps.triage.n }}}}\"]\n"));
    // a wrong value is rejected with feedback, then the corrected one is used
    t.plan(json!({"triage": [{"write": {"outputs/triage.json": "{\"kind\": \"bgu\", \"n\": 3}"}},
                             {"write": {"outputs/triage.json": "{\"kind\": \"bug\", \"n\": 3}"}, "require_feedback": "must be one of"}]}));
    let (e, rid, s) = t.run("f");
    assert_eq!(t.statuses(&e, &rid), st(&[("triage", "passed"), ("fix", "passed"), ("build", "not_needed"), ("try-build", "not_needed"), ("end", "passed")]));
    assert_eq!(s, "passed");
    assert_eq!(t.steps_called(), ["triage", "triage", "fix"]);
    let dir = std::path::PathBuf::from(e.state().unwrap().run(&rid).unwrap().unwrap().run_dir);
    assert_eq!(std::fs::read_to_string(dir.join("got.txt")).unwrap(), "bug-3");
}

/// Answers from the input text: "ERR" fails, "UNSURE" is a weak yes, else yes/first choice only if it says "good".
fn fake_decider(t: &T) {
    let p = t.script_file("dec", "import json, sys\nq = json.load(sys.stdin)\ni = q['input']\nprint(q['question'], file=sys.stderr)\nif 'ERR' in i: sys.exit(3)\ngood = 'good' in i\nv = q['choices'][0 if good else 1] if q['choices'] else good\nprint(json.dumps({'value': v, 'probability': 0.6 if 'UNSURE' in i else (0.95 if good or q['choices'] else 0.05)}))\n");
    let a = t.tmp.join("agents").join("agents.toml");
    std::fs::write(&a, format!("{AGENTS_TOML}[decisions]\nprovider = \"command\"\ncommand = [\"{p}\"]\n")).unwrap();
}

#[test]
fn decision_model_checks_a_step() {
    let t = T::new();
    fake_decider(&t);
    t.flow("f", &format!("flow = \"f\"\n[[steps]]\nid = \"a\"\n{AG}\n[steps.check]\nquestion = \"Is it GOOD-Q?\"\ninput = \"out.txt\"\nmin_probability = 0.9\nmax_attempts = 4\n"));
    t.plan(json!({"a": [{}, {"write": {"out.txt": "bad"}, "require_feedback": "cannot read out.txt"},
                        {"write": {"out.txt": "good UNSURE"}, "require_feedback": "GOOD-Q"},
                        {"write": {"out.txt": "good"}, "require_feedback": "needed 0.90"}]}));
    let (e, rid, s) = t.run("f");
    let row = e.state().unwrap().step(&rid, "a").unwrap();
    assert_eq!((s.as_str(), row.attempts), ("passed", 4), "{}", row.reason);
    // no answer: the work is not blamed and the author is not asked again
    let t = T::new();
    fake_decider(&t);
    t.flow("f", &format!("flow = \"f\"\n[[steps]]\nid = \"a\"\n{AG}\n[steps.check]\nquestion = \"q\"\ntext = \"ERR\"\nmax_attempts = 4\n"));
    let (e, rid, s) = t.run("f");
    assert_eq!((s.as_str(), t.steps_called().len()), ("failed", 1));
    assert!(e.state().unwrap().step(&rid, "a").unwrap().reason.contains("gave no answer: exit 3"));
}

#[test]
fn decision_model_chooses_the_branch() {
    let t = T::new();
    fake_decider(&t);
    t.flow("f", &format!("flow = \"f\"\n[vars]\nissue = \"good\"\n[[steps]]\nid = \"d\"\n[steps.decide]\nquestion = \"Which?\"\ntext = \"{{{{issue}}}}\"\nchoices = [\"bug\", \"idea\"]\n\
        [[steps]]\nid = \"fix\"\nafter = [\"d\"]\nwhen = \"{{{{steps.d.answer}}}} == bug\"\n{AG}\n\
        [[steps]]\nid = \"plan\"\nafter = [\"d\"]\nwhen = \"{{{{steps.d.answer}}}} == idea\"\n{AG}\n\
        [[steps]]\nid = \"empty\"\n[steps.decide]\nquestion = \"Any?\"\ntext = \"  \"\n"));
    let (e, rid, _) = t.run("f");
    assert_eq!(t.statuses(&e, &rid), st(&[("d", "passed"), ("fix", "passed"), ("plan", "not_needed"), ("empty", "failed")]));
    assert_eq!(t.steps_called(), ["fix"]);
}

#[test]
fn a_no_from_the_decision_model_never_passes() {
    let t = T::new();
    let p = t.script_file("dec", "print('{\"value\": false, \"probability\": 0.4}')\n");
    std::fs::write(t.tmp.join("agents").join("agents.toml"), format!("{AGENTS_TOML}[decisions]\nprovider = \"command\"\ncommand = [\"{p}\"]\n")).unwrap();
    t.flow("f", &format!("flow = \"f\"\n[[steps]]\nid = \"a\"\n{AG}\n[steps.check]\nquestion = \"q\"\ntext = \"t\"\nmin_probability = 0.3\n"));
    assert_eq!(t.run("f").2, "failed");
}

#[test]
fn resume_after_a_crash_in_the_check_does_not_repeat_the_work() {
    let t = T::new();
    t.flow("f", &REVIEWED.replace("CMD", ""));
    let e = t.engine();
    let rid = e.start("f", &[], None, None, None, None).unwrap();
    let s = e.state().unwrap();
    s.ensure_step(&rid, "a").unwrap();
    s.update_step(&rid, "a", &[F::Status("running"), F::Phase("check")]).unwrap();
    assert_eq!(e.execute(&rid).unwrap(), "passed");
    assert_eq!(t.steps_called(), ["a.check"]);
}

#[test]
fn inner_loop_that_is_not_needed_later_does_not_fail_the_run() {
    let t = T::new();
    let n = t.script_file("n", "import json, os\nfrom pathlib import Path\np = Path(os.environ['RUN_DIR']) / 'n'\nn = int(p.read_text()) + 1 if p.exists() else 1\np.write_text(str(n)); Path(os.environ['FLOW_OUTPUTS']).write_text(json.dumps({'n': n}))\n");
    let two = t.script_file("two", "import os, sys\nfrom pathlib import Path\nsys.exit(0 if (Path(os.environ['RUN_DIR']) / 'n').read_text() == '2' else 1)\n");
    let ok = t.script_file("ok", "print('ok')\n");
    t.flow("f", &"flow = \"f\"\n[[steps]]\nid = \"o\"\n[steps.check]\ncommand = [\"<two>\"]\nmax_attempts = 3\n[[steps.loop]]\nid = \"c\"\n[steps.loop.run]\ncommand = [\"<n>\"]\n[steps.loop.outputs]\nn = \"number\"\n\
        [[steps.loop]]\nid = \"i\"\nafter = [\"c\"]\nwhen = \"{{steps.c.n}} == 1\"\n[steps.loop.check]\ncommand = [\"<ok>\"]\n[[steps.loop.loop]]\nid = \"x\"\nagent = \"worker\"\n"
        .replace("<two>", &two).replace("<n>", &n).replace("<ok>", &ok));
    let (e, rid, s) = t.run("f");
    assert_eq!((s.as_str(), t.steps_called().len()), ("passed", 1));
    assert_eq!(t.statuses(&e, &rid), st(&[("o", "passed"), ("o/c", "passed"), ("o/i", "not_needed")]));
}

#[test]
fn plain_finally_waits_for_every_other_step() {
    let t = T::new();
    t.flow("f", &format!("flow = \"f\"\n[[steps]]\nid = \"z\"\n{AG}\nfinally = true\n[[steps]]\nid = \"a\"\n{AG}\n[[steps]]\nid = \"b\"\nafter = [\"a\"]\n{AG}\n"));
    t.plan(json!({"a": {"outcome": "fail x"}}));
    t.run("f");
    assert_eq!(t.steps_called(), ["a", "z"]);
    // a group's own finally step comes before it, and a step may still wait for it
    let t = T::new();
    t.flow("f", &format!("flow = \"f\"\n[[steps]]\nid = \"after-z\"\nafter = [\"z\"]\n{AG}\n[[steps]]\nid = \"z\"\n{AG}\nfinally = true\n[[steps]]\nid = \"g-end\"\n{AG}\nfinally = \"g\"\n[[steps]]\nid = \"a\"\n{AG}\ngroup = \"g\"\n"));
    assert_eq!(t.run("f").2, "passed");
    assert_eq!(t.steps_called(), ["a", "g-end", "z", "after-z"]);
    let t = T::new();
    t.flow("f", &["z1", "z2"].iter().map(|z| format!("[[steps]]\nid = \"{z}\"\n{AG}\nfinally = true\n[[steps]]\nid = \"after-{z}\"\nafter = [\"{z}\"]\n{AG}\n")).fold("flow = \"f\"\n".to_string(), |a, b| a + &b));
    assert_eq!(t.run("f").2, "passed", "two finally steps with a step after each");
}

#[test]
fn a_forgotten_outcome_is_left_to_the_check() {
    let t = T::new();
    t.flow("f", &REVIEWED.replace("CMD", ""));
    t.plan(json!({"a": {"outcome": "none"}, "a.check": {}}));
    assert_eq!(t.run("f").2, "passed");
    assert_eq!(t.steps_called(), ["a", "a", "a.check"], "asked once, then the check decides");
    // the reminder is enough: same conversation, same attempt
    let t = T::new();
    t.flow("f", &format!("flow = \"f\"\n[[steps]]\nid = \"a\"\n{AG}\n"));
    t.plan(json!({"a": [{"outcome": "none"}, {}]}));
    let (e, rid, s) = t.run("f");
    let c = t.calls();
    assert_eq!((s.as_str(), c.len(), &c[1]["resume"]), ("passed", 2, &json!(true)));
    assert_eq!((&c[0]["session"], e.state().unwrap().step(&rid, "a").unwrap().attempts), (&c[1]["session"], 1));
}

#[test]
fn item_vars_do_not_expand_braces_in_outputs() {
    let t = T::new();
    let o = t.script_file("o", "import json, os\nfrom pathlib import Path\n(Path(os.environ['RUN_DIR']) / 'items.json').write_text(json.dumps([{'id': 'one'}]))\nPath(os.environ['FLOW_OUTPUTS']).write_text(json.dumps({'t': '{id} {zz}'}))\n");
    t.flow("item", &format!("flow = \"item\"\n[vars.t]\nrequired = true\n[[steps]]\nid = \"s\"\n{AG}\n"));
    t.flow("f", &"flow = \"f\"\n[[steps]]\nid = \"o\"\n[steps.outputs]\nt = \"text\"\n[steps.run]\ncommand = [\"OO\"]\n[[steps]]\nid = \"fe\"\nafter = [\"o\"]\n[steps.for_each]\nflow = \"item\"\nitems = \"{{run_dir}}/items.json\"\nitem_vars = { t = \"{id}={{steps.o.t}}\" }\n".replace("OO", &o));
    let (e, rid, s) = t.run("f");
    assert_eq!(s, "passed");
    assert!(e.state().unwrap().children_of(&rid).unwrap()[0].vars.contains("one={id} {zz}"));
}

#[test]
fn missing_outputs_fail_the_step() {
    let t = T::new();
    t.flow("f", &format!("flow = \"f\"\n[[steps]]\nid = \"a\"\n{AG}\n[steps.outputs]\nx = \"text\"\n"));
    let (e, rid, s) = t.run("f");
    assert_eq!(s, "failed");
    assert!(e.state().unwrap().step(&rid, "a").unwrap().reason.contains("$FLOW_OUTPUTS is missing"));
}

#[test]
fn hard_fail_does_not_retry_transient_does_and_soft_fail_counts() {
    let t = T::new();
    t.flow("f", &format!("flow = \"f\"\n[[steps]]\nid = \"a\"\n{AG}\n[steps.retry]\nmax_attempts = 3\n[[steps]]\nid = \"b\"\n{AG}\n[steps.retry]\nmax_attempts = 3\n[[steps]]\nid = \"c\"\n{AG}\n[steps.retry]\nmax_attempts = 2\non_exhausted = \"continue\"\n[[steps]]\nid = \"d\"\nafter = [\"c\"]\n{AG}\n"));
    t.plan(json!({"a": [{"outcome": "retry net"}, {"outcome": "none", "exit": 1}, {}], "b": {"outcome": "fail item_closed"},
                  "c": {"outcome": "retry x"}, "d": {}}));
    let (e, rid, s) = t.run("f");
    assert_eq!(t.statuses(&e, &rid), st(&[("a", "passed"), ("b", "failed"), ("c", "soft_failed"), ("d", "passed")]));
    assert_eq!(s, "failed");
    assert_eq!(e.state().unwrap().step(&rid, "b").unwrap().reason, "item_closed");
    let called = t.steps_called();
    assert_eq!(called.iter().filter(|x| *x == "a").count(), 3);
    assert_eq!(called.iter().filter(|x| *x == "b").count(), 1);
}

#[test]
fn loop_reruns_steps_and_threads() {
    let t = T::new();
    let chk = t.script_file("chk", "import os, sys, json\nfrom pathlib import Path\nv = json.loads((Path(os.environ['FLOW_RUN_DIR']) / 'verdict.json').read_text())\nprint('PASS' if v['ok'] else 'FAIL: reviewer said revise: fix Q3'); sys.exit(0 if v['ok'] else 1)\n");
    t.flow("f", &format!(r#"flow = "f"
[[steps]]
id = "research"
agent = "worker"
thread = "content"
[[steps]]
id = "questions"
after = ["research"]
[steps.check]
command = ["{chk}"]
max_attempts = 3
[[steps.loop]]
id = "write"
agent = "worker"
thread = "content"
[[steps.loop]]
id = "review"
after = ["write"]
agent = "checker"
"#));
    t.plan(json!({"research": {}, "write": [{}, {"require_feedback": "fix Q3"}],
                  "review": [{"write": {"verdict.json": "{\"ok\": false}"}}, {"write": {"verdict.json": "{\"ok\": true}"}}]}));
    let (e, rid, s) = t.run("f");
    assert_eq!(s, "passed");
    assert_eq!(t.steps_called(), ["research", "questions/write", "questions/review", "questions/write", "questions/review"]);
    let c = t.calls();
    let w: Vec<&J> = c.iter().filter(|x| x["step"] == "research" || x["step"] == "questions/write").collect();
    assert!(w.iter().all(|x| x["session"] == w[0]["session"]));
    assert_eq!(w.iter().map(|x| x["resume"].as_bool().unwrap()).collect::<Vec<_>>(), [false, true, true]);
    assert_eq!(w[1]["prompt_has_role"], json!(false));
    let r: Vec<&J> = c.iter().filter(|x| x["step"] == "questions/review").collect();
    assert_ne!(r[0]["session"], r[1]["session"]);
    // Only the loop's first step gets the failed check's output: the reviewer stays independent.
    assert!(w[2]["feedback"].as_str().unwrap().contains("fix Q3"));
    assert_eq!(r[1]["feedback"], json!(""), "the reviewer must not see the previous verdict");
    assert_eq!(e.state().unwrap().step(&rid, "questions").unwrap().attempts, 2);
}

#[test]
fn group_stop_and_cleanup_runs_on_failure() {
    let t = T::new();
    t.flow("f", r#"flow = "f"
[[steps]]
id = "m1"
agent = "worker"
group = "ship"
on_fail = "stop_group"
[[steps]]
id = "m2"
after = ["m1"]
agent = "worker"
group = "ship"
on_fail = "stop_group"
[[steps]]
id = "m3"
after = ["m2"]
agent = "worker"
group = "ship"
on_fail = "stop_group"
[[steps]]
id = "summary"
agent = "ops"
finally = "ship"
"#);
    t.plan(json!({"m2": {"outcome": "fail boom"}, "*": {}}));
    let (e, rid, s) = t.run("f");
    assert_eq!(t.statuses(&e, &rid), st(&[("m1", "passed"), ("m2", "failed"), ("m3", "skipped"), ("summary", "passed")]));
    assert_eq!(s, "failed");
}

#[test]
fn run_step_codes() {
    let t = T::new();
    let ok = t.script_file("ok", "print('done')\n");
    let tr = t.script_file("tr", "import os, sys\nfrom pathlib import Path\np = Path(os.environ['RUN_DIR']) / 'n'\nn = int(p.read_text()) if p.exists() else 0\np.write_text(str(n + 1))\nsys.exit(0 if n >= 1 else 75)\n");
    let hard = t.script_file("hard", "import sys; print('item is closed'); sys.exit(1)\n");
    t.flow("f", &format!("flow = \"f\"\n[[steps]]\nid = \"a\"\n[steps.run]\ncommand = [\"{ok}\"]\n[[steps]]\nid = \"b\"\n[steps.run]\ncommand = [\"{tr}\"]\n[steps.retry]\nmax_attempts = 3\n[[steps]]\nid = \"c\"\n[steps.run]\ncommand = [\"{hard}\"]\n[steps.retry]\nmax_attempts = 3\n"));
    let (e, rid, _) = t.run("f");
    assert_eq!(t.statuses(&e, &rid), st(&[("a", "passed"), ("b", "passed"), ("c", "failed")]));
    let s = e.state().unwrap();
    assert_eq!(s.step(&rid, "b").unwrap().attempts, 2);
    assert_eq!(s.step(&rid, "c").unwrap().attempts, 1);
    assert!(s.step(&rid, "c").unwrap().reason.contains("item is closed"));
    assert!(t.calls().is_empty());
}

#[test]
fn agent_timeout_kills_and_retries_and_pass_then_timeout_is_not_a_pass() {
    let t = T::new();
    t.flow("f", &format!("flow = \"f\"\n[[steps]]\nid = \"a\"\ntimeout = \"5s\"\n{AG}\n[steps.retry]\nmax_attempts = 2\n"));
    t.plan(json!({"a": [{"sleep": 30}, {}]}));
    let t0 = Instant::now();
    let (_e, _rid, s) = t.run("f");
    assert_eq!(s, "passed");
    assert!(t0.elapsed() < Duration::from_secs(28));
    t.flow("g", &format!("flow = \"g\"\n[[steps]]\nid = \"a\"\ntimeout = \"5s\"\n{AG}\n"));
    t.plan(json!({"a": {"sleep_after": 60}}));
    let e = t.engine();
    let rid = e.start("g", &[], None, None, None, None).unwrap();
    assert_eq!(e.execute(&rid).unwrap(), "failed");
    assert!(e.state().unwrap().step(&rid, "a").unwrap().reason.contains("recorded pass but timed out"));
}

fn for_each_flows(t: &T, on_item_fail: &str, parallel: i64) {
    t.flow("item", "flow = \"item\"\n[vars.key]\nrequired = true\n[[steps]]\nid = \"work\"\ntitle = \"Work on {{key}}\"\nagent = \"worker\"\n");
    t.flow("batch", &format!("flow = \"batch\"\n[[steps]]\nid = \"run-items\"\n[steps.for_each]\nflow = \"item\"\nitems = \"{{{{run_dir}}}}/batch.json\"\nitems_key = \"items\"\nitem_vars = {{ key = \"{{key}}\" }}\non_item_fail = \"{on_item_fail}\"\nparallel = {parallel}\n"));
}

fn start_batch(t: &T, e: &Engine, n: usize) -> String {
    let rid = e.start("batch", &[], None, None, None, None).unwrap();
    let items: Vec<J> = (0..n).map(|i| json!({"key": format!("k{i}")})).collect();
    std::fs::write(t.runs.join(&rid).join("batch.json"), json!({"items": items}).to_string()).unwrap();
    rid
}

#[test]
fn for_each_continue_soft_fails_and_manifest_resume() {
    let t = T::new();
    for_each_flows(&t, "continue", 2);
    t.plan(json!({"*": {}}));
    let e = t.engine();
    let rid = start_batch(&t, &e, 3);
    assert_eq!(e.execute(&rid).unwrap(), "passed");
    let kids: Vec<(String, String)> = e.state().unwrap().child_runs(&rid, "run-items").unwrap().into_iter().map(|r| (r.id, r.status)).collect();
    assert_eq!(kids, st(&[(&format!("{rid}.1"), "passed"), (&format!("{rid}.2"), "passed"), (&format!("{rid}.3"), "passed")]));
    let (_, m) = e.state().unwrap().for_each_manifest(&rid, "run-items").unwrap().unwrap();
    let m: J = serde_json::from_str(&m).unwrap();
    assert_eq!(m["items"], json!([{"key": "k0"}, {"key": "k1"}, {"key": "k2"}]));
    // crash after for_each ran: unchanged resume passes without re-running items
    let n = t.calls().len();
    let s = e.state().unwrap();
    s.update_step(&rid, "run-items", &[F::Status("running"), F::Finished(None)]).unwrap();
    s.set_run(&rid, "running", "").unwrap();
    assert_eq!(t.engine().execute(&rid).unwrap(), "passed");
    assert_eq!(t.calls().len(), n);
    // changed batch.json on resume fails for_each
    let s = e.state().unwrap();
    s.update_step(&rid, "run-items", &[F::Status("running"), F::Finished(None)]).unwrap();
    s.set_run(&rid, "running", "").unwrap();
    std::fs::write(t.runs.join(&rid).join("batch.json"), json!({"items": [{"key": "k1"}, {"key": "k0"}, {"key": "k2"}]}).to_string()).unwrap();
    let e2 = t.engine();
    assert_eq!(e2.execute(&rid).unwrap(), "failed");
    let row = e2.state().unwrap().step(&rid, "run-items").unwrap();
    assert_eq!(row.failure_class, "hard");
    assert!(row.reason.contains("changed since the batch started (items [0, 1] differ"), "{}", row.reason);
}

#[test]
fn for_each_stop_mode_failure_and_max_items() {
    let t = T::new();
    for_each_flows(&t, "stop", 1);
    t.plan(json!({"work": {"outcome": "fail item_closed"}}));
    let e = t.engine();
    let rid = start_batch(&t, &e, 3);
    assert_eq!(e.execute(&rid).unwrap(), "failed");
    let kids: Vec<(String, String)> = e.state().unwrap().child_runs(&rid, "run-items").unwrap().into_iter().map(|r| (r.id, r.status)).collect();
    assert_eq!(kids, st(&[(&format!("{rid}.1"), "failed"), (&format!("{rid}.2"), "skipped"), (&format!("{rid}.3"), "skipped")]));
    assert_eq!(t.calls().len(), 1);
    let text = std::fs::read_to_string(t.flows.join("batch.toml")).unwrap().replace("parallel = 1", "parallel = 1\nmax_items = 2");
    std::fs::write(t.flows.join("batch.toml"), text).unwrap();
    let e = t.engine();
    let rid = start_batch(&t, &e, 3);
    assert_eq!(e.execute(&rid).unwrap(), "failed");
    let row = e.state().unwrap().step(&rid, "run-items").unwrap();
    assert!(row.reason.contains("3 items exceed max_items = 2"));
    assert!(e.state().unwrap().child_runs(&rid, "run-items").unwrap().is_empty());
}

#[test]
fn for_each_empty_items_fail_unless_allow_empty() {
    let t = T::new();
    for_each_flows(&t, "continue", 2);
    t.plan(json!({"*": {}}));
    let e = t.engine();
    let rid = start_batch(&t, &e, 0);
    assert_eq!(e.execute(&rid).unwrap(), "failed");
    let row = e.state().unwrap().step(&rid, "run-items").unwrap();
    assert_eq!((row.failure_class.as_str(), row.reason.as_str()), ("hard", "for_each: no items"));
    let text = std::fs::read_to_string(t.flows.join("batch.toml")).unwrap().replace("parallel = 2", "parallel = 2\nallow_empty = true");
    std::fs::write(t.flows.join("batch.toml"), text).unwrap();
    let e = t.engine();
    let rid = start_batch(&t, &e, 0);
    assert_eq!(e.execute(&rid).unwrap(), "passed");
    let row = e.state().unwrap().step(&rid, "run-items").unwrap();
    assert_eq!(row.status, "passed");
    assert!(e.state().unwrap().child_runs(&rid, "run-items").unwrap().is_empty());
    assert!(t.calls().is_empty());
    // allow_empty still fails a missing list (items_key absent) and still runs a non-empty one
    let rid = e.start("batch", &[], None, None, None, None).unwrap();
    std::fs::write(t.runs.join(&rid).join("batch.json"), json!({"other": []}).to_string()).unwrap();
    assert_eq!(e.execute(&rid).unwrap(), "failed");
    let rid = start_batch(&t, &e, 2);
    assert_eq!(e.execute(&rid).unwrap(), "passed");
    assert_eq!(e.state().unwrap().child_runs(&rid, "run-items").unwrap().len(), 2);
}

#[test]
fn resume_after_crash_skips_passed_steps_and_second_runner_is_refused() {
    let t = T::new();
    t.flow("f", &format!("flow = \"f\"\n[[steps]]\nid = \"a\"\n{AG}\n[[steps]]\nid = \"b\"\nafter = [\"a\"]\n{AG}\n"));
    t.plan(json!({"*": {}}));
    let e = t.engine();
    let rid = e.start("f", &[], None, None, None, None).unwrap();
    let s = e.state().unwrap();
    s.ensure_step(&rid, "a").unwrap();
    s.ensure_step(&rid, "b").unwrap();
    s.update_step(&rid, "a", &[F::Status("passed"), F::Attempts(1)]).unwrap();
    s.update_step(&rid, "b", &[F::Status("running")]).unwrap();
    {
        let _l = FileLock::acquire(&t.runs.join(&rid).join(".runner.lock")).unwrap();
        assert!(matches!(e.execute(&rid), Err(Error::LockHeld(_))));
    }
    assert_eq!(t.engine().execute(&rid).unwrap(), "passed");
    assert_eq!(t.steps_called(), ["b"]);
}

#[test]
fn prompt_file_is_snapshotted_at_start() {
    let t = T::new();
    std::fs::create_dir_all(t.tmp.join("prompts")).unwrap();
    let pf = t.tmp.join("prompts/task.md");
    std::fs::write(&pf, "Frozen prompt for {{run_id}}\n").unwrap();
    t.flow("f", "flow = \"f\"\n[[steps]]\nid = \"a\"\nagent = \"worker\"\nprompt_file = \"prompts/task.md\"\n");
    t.plan(json!({"*": {}}));
    let e = t.engine();
    let rid = e.start("f", &[], None, None, None, None).unwrap();
    // Delete the original prompt_file after start; execute must use the snapshot.
    std::fs::remove_file(&pf).unwrap();
    assert_eq!(t.engine().execute(&rid).unwrap(), "passed");
    assert_eq!(t.steps_called(), ["a"]);
}

#[test]
fn abort_kills_running_agent_cleanup_runs_and_forced_resume_reruns_cleanup() {
    let t = T::new();
    t.flow("f", "flow = \"f\"\n[[steps]]\nid = \"a\"\nagent = \"worker\"\n[[steps]]\nid = \"summary\"\nafter = [\"a\"]\nagent = \"ops\"\nfinally = true\n");
    t.plan(json!({"a": [{"sleep": 60}, {}], "summary": {"append": {"summary.txt": "x"}}}));
    let e = t.engine();
    let rid = e.start("f", &[], None, None, None, None).unwrap();
    let t0 = Instant::now();
    std::thread::scope(|sc| {
        sc.spawn(|| {
            let end = Instant::now() + Duration::from_secs(30);
            while Instant::now() < end && t.calls().is_empty() {
                std::thread::sleep(Duration::from_millis(100));
            }
            std::thread::sleep(Duration::from_millis(500));
            e.state().unwrap().request_abort(&rid).unwrap();
        });
        assert_eq!(e.execute(&rid).unwrap(), "aborted");
    });
    assert!(t0.elapsed() < Duration::from_secs(20));
    assert_eq!(t.statuses(&e, &rid), st(&[("a", "skipped"), ("summary", "passed")]));
    let e2 = t.engine();
    assert!(e2.reopen_aborted(&rid).unwrap() >= 2);
    assert_eq!(e2.execute(&rid).unwrap(), "passed");
    assert_eq!(std::fs::read_to_string(t.runs.join(&rid).join("summary.txt")).unwrap(), "xx");
    assert_eq!(t.steps_called(), ["a", "summary", "a", "summary"]);
}

#[test]
fn resumed_session_that_is_gone_falls_back_to_fresh() {
    let t = T::new();
    t.flow("f", "flow = \"f\"\n[[steps]]\nid = \"a\"\nagent = \"worker\"\nthread = \"g\"\n[[steps]]\nid = \"b\"\nafter = [\"a\"]\nagent = \"worker\"\nthread = \"g\"\n");
    t.plan(json!({"a": {}, "b": [{"outcome": "none", "exit": 1}, {}]}));
    let (_e, _rid, s) = t.run("f");
    assert_eq!(s, "passed");
    let b: Vec<J> = t.calls().into_iter().filter(|c| c["step"] == "b").collect();
    assert_eq!(b.iter().map(|x| x["resume"].as_bool().unwrap()).collect::<Vec<_>>(), [true, false]);
    assert_eq!(b[1]["prompt_has_role"], json!(true));
}

#[test]
fn creating_run_is_refused_and_case_insensitive_ids() {
    let t = T::new();
    t.flow("f", &format!("flow = \"f\"\n[vars]\nx = \"1\"\n[[steps]]\nid = \"a\"\n{AG}\n"));
    let e = t.engine();
    e.state().unwrap().reserve_run("half", "f", &json!({"x": "A"}), &pstr(&t.runs.join("half")), None, None, None).unwrap();
    assert!(matches!(e.execute("half"), Err(Error::NotReady(_))));
    let x = vec![("x".to_string(), "A".to_string())];
    assert_eq!(e.start("f", &x, None, None, None, Some("half")).unwrap(), "half");
    t.plan(json!({"*": {}}));
    assert_eq!(e.execute("half").unwrap(), "passed");
    e.start("f", &x, None, None, None, Some("Demo")).unwrap();
    assert!(matches!(e.start("f", &x, None, None, None, Some("demo")), Err(Error::Exists(m)) if m.contains("already exists")));
}

#[test]
fn inherited_run_scoped_env_does_not_leak() {
    let t = T::new();
    let e = t.engine();
    let env = e.env(&t.tmp, "r", "a", &[]);
    assert!(!env.iter().any(|(k, _)| k == "FLOW_OUTCOME" || k == "FLOW_ITERATION"));
    assert!(env.iter().any(|(k, v)| k == "FLOW_DONE" && Path::new(v).is_file()));
}

#[test]
fn step_env_has_flowrun_exe() {
    let t = T::new();
    let e = t.engine();
    for extra in [vec![], vec![("FLOW_OUTCOME", "x".to_string())]] {
        let env = e.env(&t.tmp, "r", "a", &extra);
        let v = &env.iter().find(|(k, _)| k == "FLOWRUN").expect("FLOWRUN in step env").1;
        assert!(Path::new(v).is_file(), "{v}");
        assert!(!v.contains('\\'), "forward slashes: {v}");
        assert_eq!(Path::new(v).canonicalize().unwrap(), std::env::current_exe().unwrap().canonicalize().unwrap());
    }
}

/// "<id> <agent>" for each step, one after the other, below `head`.
fn chain(head: &str, ids: &[&str]) -> String {
    let mut out = format!("flow = \"f\"\n{head}\n");
    for (i, id) in ids.iter().enumerate() {
        let after = if i == 0 { String::new() } else { format!("after = [\"{}\"]\n", ids[i - 1]) };
        out.push_str(&format!("[[steps]]\nid = \"{id}\"\n{after}{AG}\n"));
    }
    out
}

/// (active seconds, cost) that the database holds for a run.
fn used(e: &Engine, rid: &str) -> (f64, f64) {
    let r = e.state().unwrap().q("select active, cost from runs where id = ?", &[rid.into()]).unwrap();
    (r[0][0].f(), r[0][1].f())
}

fn reason(e: &Engine, rid: &str) -> String {
    e.state().unwrap().run(rid).unwrap().unwrap().reason
}

fn near(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6
}

fn wait_for_call(t: &T) {
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end && t.calls().is_empty() {
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn time_limit_stops_a_running_step_and_finally_still_runs() {
    let t = T::new();
    t.flow("f", &(chain("[limits]\ntime = \"3s\"", &["a", "b"]) + &format!("[[steps]]\nid = \"z\"\n{AG}\nfinally = true\n")));
    t.plan(json!({"a": {"sleep": 60}}));
    let t0 = Instant::now();
    let (e, rid, s) = t.run("f");
    assert!(t0.elapsed() < Duration::from_secs(25), "the running agent was stopped");
    assert_eq!(s, "failed");
    assert_eq!(t.statuses(&e, &rid), st(&[("a", "skipped"), ("b", "skipped"), ("z", "passed")]));
    assert_eq!(t.steps_called(), ["a", "z"]);
    let why = reason(&e, &rid);
    assert!(why.starts_with("limits.time reached: used 3") && why.ends_with("s of 3s"), "{why}");
    assert_eq!(e.state().unwrap().step(&rid, "a").unwrap().reason, "run limit reached");
    assert_eq!(e.state().unwrap().events(&rid, 200).unwrap().iter().filter(|x| x.kind == "limit_reached").count(), 1);
}

#[test]
fn cost_limit_stops_the_next_step() {
    let t = T::new();
    t.fake_claude();
    t.flow("f", &chain("[limits]\ncost_usd = 1.0", &["a", "b", "c"]));
    t.plan(json!({"*": {"cost": 0.75}}));
    let (e, rid, s) = t.run("f");
    assert_eq!(s, "failed");
    assert_eq!(t.statuses(&e, &rid), st(&[("a", "passed"), ("b", "passed"), ("c", "skipped")]));
    assert_eq!(reason(&e, &rid), "limits.cost_usd reached: used $1.50 of $1.00");
    assert!(near(used(&e, &rid).1, 1.5));
}

#[test]
fn a_run_with_nothing_left_to_do_passes_over_its_limit() {
    let t = T::new();
    t.fake_claude();
    t.flow("f", &chain("[limits]\ncost_usd = 1.0", &["a"]));
    t.plan(json!({"*": {"cost": 1.5}}));
    assert_eq!(t.run("f").2, "passed");
}

#[test]
fn loops_reviewers_and_retries_count_toward_the_cost_limit() {
    let t = T::new();
    t.fake_claude();
    t.flow("f", "flow = \"f\"\n[limits]\ncost_usd = 1.0\n[[steps]]\nid = \"l\"\n[steps.check]\nagent = \"checker\"\nprompt = \"OK?\"\nmax_attempts = 9\n[[steps.loop]]\nid = \"w\"\nagent = \"worker\"\n[steps.loop.retry]\nmax_attempts = 2\n");
    t.plan(json!({"w": [{"cost": 0.3, "outcome": "retry x"}, {"cost": 0.3}], "l.check": {"cost": 0.3, "outcome": "fail no"}}));
    let (e, rid, s) = t.run("f");
    assert_eq!((s.as_str(), t.steps_called()), ("failed", ["l/w", "l/w", "l.check", "l/w"].map(String::from).to_vec()));
    assert_eq!(reason(&e, &rid), "limits.cost_usd reached: used $1.20 of $1.00");
}

fn add_limits(t: &T, flow: &str, limits: &str) {
    let p = t.flows.join(format!("{flow}.toml"));
    let text = std::fs::read_to_string(&p).unwrap().replacen("\n", &format!("\n[limits]\n{limits}\n"), 1);
    std::fs::write(&p, text).unwrap();
}

fn kids(e: &Engine, rid: &str) -> Vec<String> {
    e.state().unwrap().child_runs(rid, "run-items").unwrap().into_iter().map(|r| r.status).collect()
}

#[test]
fn for_each_children_count_toward_the_parent_and_a_forced_resume_finishes_them() {
    let t = T::new();
    t.fake_claude();
    for_each_flows(&t, "continue", 1);
    add_limits(&t, "batch", "cost_usd = 1.0");
    t.plan(json!({"*": {"cost": 0.6}}));
    let e = t.engine();
    let rid = start_batch(&t, &e, 4);
    assert_eq!(e.execute(&rid).unwrap(), "failed");
    assert_eq!(kids(&e, &rid), ["passed", "passed", "aborted", "aborted"]);
    assert_eq!(reason(&e, &rid), "limits.cost_usd reached: used $1.20 of $1.00");
    assert!(near(used(&e, &rid).1, 1.2) && near(used(&e, &format!("{rid}.1")).1, 0.6));
    // without --force a new runner starts nothing and says the same again
    assert_eq!(t.engine().execute(&rid).unwrap(), "failed");
    assert_eq!((t.calls().len(), reason(&e, &rid).as_str()), (2, "limits.cost_usd reached: used $1.20 of $1.00"));
    // a forced resume may use the limit once more, on top of what was used
    let e = t.engine();
    e.reopen_aborted(&rid).unwrap();
    assert_eq!(e.execute(&rid).unwrap(), "passed", "{}", reason(&e, &rid));
    assert_eq!((t.calls().len(), kids(&e, &rid)), (4, vec!["passed".to_string(); 4]));
    assert!(near(used(&e, &rid).1, 2.4));
}

#[test]
fn parent_time_limit_stops_a_running_child() {
    let t = T::new();
    for_each_flows(&t, "continue", 1);
    add_limits(&t, "batch", "time = \"3s\"");
    t.plan(json!({"*": {"sleep": 60}}));
    let e = t.engine();
    let rid = start_batch(&t, &e, 2);
    let t0 = Instant::now();
    assert_eq!(e.execute(&rid).unwrap(), "failed");
    assert!(t0.elapsed() < Duration::from_secs(25));
    assert_eq!((t.calls().len(), kids(&e, &rid)), (1, vec!["aborted".to_string(); 2]));
    assert!(reason(&e, &rid).starts_with("limits.time reached"), "{}", reason(&e, &rid));
    let child = reason(&e, &format!("{rid}.1"));
    assert!(child.contains(&format!("run {rid}: limits.time reached")), "{child}");
}

#[test]
fn a_childs_own_limit_fails_only_that_item() {
    for (mode, want, calls) in [("continue", ["failed", "failed"], 2), ("stop", ["failed", "skipped"], 1)] {
        let t = T::new();
        t.fake_claude();
        for_each_flows(&t, mode, 1);
        add_limits(&t, "item", "cost_usd = 0.5");
        let p = t.flows.join("item.toml");
        let text = std::fs::read_to_string(&p).unwrap() + &format!("[[steps]]\nid = \"more\"\nafter = [\"work\"]\n{AG}\n");
        std::fs::write(&p, text).unwrap();
        t.plan(json!({"*": {"cost": 0.6}}));
        let e = t.engine();
        let rid = start_batch(&t, &e, 2);
        assert_eq!(e.execute(&rid).unwrap(), "failed");
        assert_eq!((kids(&e, &rid), t.calls().len()), (want.map(String::from).to_vec(), calls), "{mode}");
        assert_eq!(reason(&e, &format!("{rid}.1")), "limits.cost_usd reached: used $0.60 of $0.50");
        assert!(reason(&e, &rid).contains("item(s) failed"), "{}", reason(&e, &rid));
    }
}

#[test]
fn time_and_cost_survive_resume_and_the_gap_does_not_count() {
    let t = T::new();
    t.fake_claude();
    t.flow("f", &chain("[limits]\ntime = \"100s\"\ncost_usd = 9", &["a", "b", "c"]));
    t.plan(json!({"a": {"cost": 0.5}, "b": [{"sleep": 60}, {"cost": 0.25}], "c": {"cost": 0.125}}));
    let e = t.engine();
    let rid = e.start("f", &[], None, None, None, None).unwrap();
    let live = std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            while !t.steps_called().contains(&"b".to_string()) {
                std::thread::sleep(Duration::from_millis(50));
            }
            std::thread::sleep(Duration::from_millis(2500));
            let live = used(&t.engine(), &rid).0; // what a crash would leave in the database
            e.state().unwrap().request_abort(&rid).unwrap();
            live
        });
        assert_eq!(e.execute(&rid).unwrap(), "aborted");
        h.join().unwrap()
    });
    let (time1, cost1) = used(&e, &rid);
    assert!(live >= 1.0 && live <= time1, "saved while a step runs: {live}, at the end: {time1}");
    assert!(near(cost1, 0.5));
    std::thread::sleep(Duration::from_millis(2000));
    let e = t.engine();
    e.reopen_aborted(&rid).unwrap();
    let t0 = Instant::now();
    assert_eq!(e.execute(&rid).unwrap(), "passed");
    let (time2, cost2) = used(&e, &rid);
    let ran = t0.elapsed().as_secs_f64();
    assert!(time2 > time1 && time2 <= time1 + ran + 0.01, "{time1} + {ran} != {time2}");
    assert!(near(cost2, 0.875), "{cost2}");
}

#[test]
fn a_crashed_run_keeps_its_used_time() {
    let t = T::new();
    t.flow("f", &chain("[limits]\ntime = \"100s\"", &["a"]));
    let e = t.engine();
    let rid = e.start("f", &[], None, None, None, None).unwrap();
    // what a killed runner leaves: a running run with its last saved time
    e.state().unwrap().w("update runs set status = 'running', active = 100.5 where id = ?", &[rid.as_str().into()]).unwrap();
    assert_eq!(t.engine().execute(&rid).unwrap(), "failed");
    assert!(t.calls().is_empty(), "nothing starts after the limit");
    assert!(reason(&e, &rid).ends_with("used 1m 40s of 1m 40s"), "{}", reason(&e, &rid));
}

#[test]
fn a_resumed_session_reports_its_total_which_is_not_counted_twice() {
    let t = T::new();
    t.fake_claude();
    let th = |id: &str, after: &str| format!("[[steps]]\nid = \"{id}\"\nafter = [{after}]\n{AG}\nthread = \"t\"\n");
    t.flow("f", &format!("flow = \"f\"\n{}{}{}", th("a", ""), th("b", "\"a\""), th("c", "\"b\"")));
    // b forgets its result first; c's CLI lost the total and starts at zero again
    t.plan(json!({"a": {"cost": 0.4}, "b": [{"cost": 0.6, "outcome": "none"}, {"cost": 0.7}], "c": {"cost": 0.1}}));
    let (e, rid, s) = t.run("f");
    assert_eq!((s.as_str(), t.steps_called().len()), ("passed", 4));
    assert!(near(used(&e, &rid).1, 0.8), "{:?}", used(&e, &rid));
}

#[test]
fn an_earlier_failure_or_abort_is_not_hidden_by_a_limit() {
    // the step failed first; only the finally step used up the time
    let t = T::new();
    let text = chain("[limits]\ntime = \"3s\"", &["a"]) + &format!("[[steps]]\nid = \"z\"\n{AG}\nfinally = true\n");
    t.flow("f", &text);
    t.plan(json!({"a": {"outcome": "fail boom"}, "z": {"sleep": 4}}));
    let (e, rid, s) = t.run("f");
    assert_eq!(s, "failed");
    let why = reason(&e, &rid);
    assert!(why.starts_with("limits.time reached") && why.ends_with("; a: boom"), "{why}");
    // the user aborted first
    let t = T::new();
    t.flow("f", &text);
    t.plan(json!({"a": {"sleep": 60}, "z": {"sleep": 4}}));
    let e = t.engine();
    let rid = e.start("f", &[], None, None, None, None).unwrap();
    std::thread::scope(|sc| {
        sc.spawn(|| {
            wait_for_call(&t);
            e.state().unwrap().request_abort(&rid).unwrap();
        });
        assert_eq!(e.execute(&rid).unwrap(), "aborted");
    });
}

fn force(t: &T, rid: &str) -> (Engine, String) {
    let e = t.engine();
    e.reopen_aborted(rid).unwrap();
    let s = e.execute(rid).unwrap();
    (e, s)
}

#[test]
fn a_failure_that_reaches_the_limit_is_kept_and_not_paid_again() {
    let t = T::new();
    t.fake_claude();
    t.flow("f", &chain("[limits]\ncost_usd = 1.0", &["a", "b"]));
    t.plan(json!({"a": {"cost": 1.2, "outcome": "fail bad_input"}}));
    let (e, rid, s) = t.run("f");
    assert_eq!((s.as_str(), t.statuses(&e, &rid)), ("failed", st(&[("a", "failed"), ("b", "skipped")])));
    assert!(reason(&e, &rid).contains("a: bad_input"), "{}", reason(&e, &rid));
    assert_eq!(force(&t, &rid).1, "failed");
    assert_eq!(t.steps_called(), ["a"]);
}

#[test]
fn a_rejection_that_reaches_the_limit_keeps_its_feedback() {
    let t = T::new();
    t.fake_claude();
    t.flow("f", &format!("flow = \"f\"\n[limits]\ncost_usd = 1.0\n[[steps]]\nid = \"a\"\n{AG}\n[steps.check]\nagent = \"checker\"\nprompt = \"OK?\"\nmax_attempts = 2\n"));
    t.plan(json!({"a": [{"cost": 0.5}, {"require_feedback": "add_MANGO"}], "a.check": [{"cost": 0.6, "outcome": "fail add_MANGO"}, {}]}));
    let (e, rid, s) = t.run("f");
    let row = e.state().unwrap().step(&rid, "a").unwrap();
    assert_eq!((s.as_str(), row.status.as_str(), row.attempts), ("failed", "skipped", 1));
    let (e, s) = force(&t, &rid);
    assert_eq!(s, "passed", "{}", reason(&e, &rid));
    assert_eq!(t.steps_called(), ["a", "a.check", "a", "a.check"]);
}

#[test]
fn a_forced_resume_repeats_a_finally_step_only_for_reopened_work() {
    // a step after the finally step was stopped, not the work before it
    let t = T::new();
    t.fake_claude();
    t.flow("f", &(chain("[limits]\ncost_usd = 1.0", &["a"]) + &format!("[[steps]]\nid = \"z\"\n{AG}\nfinally = true\n[[steps]]\nid = \"y\"\nafter = [\"z\"]\n{AG}\n")));
    t.plan(json!({"z": {"cost": 1.0}}));
    let (_, rid, s) = t.run("f");
    assert_eq!((s.as_str(), t.steps_called()), ("failed", vec!["a".to_string(), "z".into()]));
    let (e, s) = force(&t, &rid);
    assert_eq!(s, "passed", "{}", reason(&e, &rid));
    assert_eq!(t.steps_called(), ["a", "z", "y"]);
    // a loop that was stopped at its check
    let t = T::new();
    t.fake_claude();
    t.flow("f", &format!("flow = \"f\"\n[limits]\ncost_usd = 1.0\n[[steps]]\nid = \"l\"\n[steps.check]\nagent = \"checker\"\nprompt = \"OK?\"\n[[steps.loop]]\nid = \"w\"\n{AG}\n[[steps.loop]]\nid = \"z\"\n{AG}\nfinally = true\n"));
    t.plan(json!({"w": {"cost": 0.5}, "z": {"cost": 0.6}}));
    let (_, rid, s) = t.run("f");
    assert_eq!(s, "failed");
    let (e, s) = force(&t, &rid);
    assert_eq!(s, "passed", "{}", reason(&e, &rid));
    assert_eq!(t.steps_called(), ["l/w", "l/z", "l.check"]);
}

#[test]
fn a_batch_whose_items_all_finished_is_not_stopped_by_the_limit() {
    for (bad, want) in [("work@1", ["failed", "passed"]), ("work@2", ["passed", "failed"])] {
        let t = T::new();
        t.fake_claude();
        for_each_flows(&t, "continue", 1);
        add_limits(&t, "batch", "cost_usd = 1.0");
        t.plan(json!({"work": {"cost": 0.6}, bad: {"cost": 0.6, "outcome": "fail x"}}));
        let e = t.engine();
        let rid = start_batch(&t, &e, 2);
        assert_eq!(e.execute(&rid).unwrap(), "passed", "{want:?} {}", reason(&e, &rid));
        assert_eq!(kids(&e, &rid), want);
        assert_eq!(t.statuses(&e, &rid), st(&[("run-items", "soft_failed")]));
    }
}

#[test]
fn steps_behind_a_failure_are_not_stopped_by_the_limit() {
    for (mode, bad, want) in [("continue", "work@2", ["passed", "failed"]), ("stop", "work@1", ["failed", "skipped"])] {
        let t = T::new();
        t.fake_claude();
        for_each_flows(&t, mode, 1);
        let p = t.flows.join("item.toml");
        let more = format!("[[steps]]\nid = \"b\"\nafter = [\"work\"]\n{AG}\n[[steps]]\nid = \"c\"\nafter = [\"b\"]\n{AG}\n");
        std::fs::write(&p, std::fs::read_to_string(&p).unwrap() + &more).unwrap();
        add_limits(&t, "batch", "cost_usd = 1.0");
        t.plan(json!({"*": {"cost": 0.0}, "work": {"cost": 0.1}, bad: {"cost": 1.0, "outcome": "fail x"}}));
        let e = t.engine();
        let rid = start_batch(&t, &e, 2);
        e.execute(&rid).unwrap();
        assert_eq!(kids(&e, &rid), want, "{mode}: {}", reason(&e, &rid));
        let batch = e.state().unwrap().step(&rid, "run-items").unwrap();
        assert_eq!(batch.status, if mode == "stop" { "failed" } else { "soft_failed" }, "{}", batch.reason);
    }
}

#[test]
fn a_failure_in_a_loop_or_a_resumed_thread_that_reaches_the_limit_is_kept() {
    let t = T::new();
    t.fake_claude();
    t.flow("f", &format!("flow = \"f\"\n[limits]\ncost_usd = 1.0\n[[steps]]\nid = \"l\"\n[steps.check]\nagent = \"checker\"\nprompt = \"OK?\"\nmax_attempts = 3\n[[steps.loop]]\nid = \"w\"\n{AG}\n"));
    t.plan(json!({"w": {"cost": 1.2, "outcome": "fail x"}}));
    let (e, rid, _) = t.run("f");
    assert_eq!(t.statuses(&e, &rid), st(&[("l", "failed"), ("l/w", "failed")]));
    // the CLI ends with an error after the agent recorded its failure
    let t = T::new();
    t.fake_claude();
    t.flow("f", &format!("flow = \"f\"\n[limits]\ncost_usd = 1.0\n[[steps]]\nid = \"a\"\n{AG}\nthread = \"t\"\n[[steps]]\nid = \"b\"\nafter = [\"a\"]\n{AG}\nthread = \"t\"\n"));
    t.plan(json!({"a": {"cost": 0.5}, "b": {"cost": 1.2, "outcome": "fail x", "exit": 1}}));
    let (e, rid, _) = t.run("f");
    assert_eq!(t.statuses(&e, &rid), st(&[("a", "passed"), ("b", "failed")]));
}

#[test]
fn a_step_that_is_stopped_during_the_reminder_goes_on_after_a_forced_resume() {
    let t = T::new();
    t.flow("f", &format!("flow = \"f\"\n[limits]\ntime = \"5s\"\n[[steps]]\nid = \"a\"\n{AG}\n[steps.outputs]\nk = \"text\"\n[steps.check]\nagent = \"checker\"\nprompt = \"OK?\"\n"));
    t.plan(json!({"a": [{"outcome": "none"}, {"outcome": "none", "sleep": 60}]}));
    let (e, rid, _) = t.run("f");
    assert_eq!(t.statuses(&e, &rid), st(&[("a", "skipped")]));
}

#[test]
fn the_time_of_finally_steps_is_saved_while_they_run() {
    let t = T::new();
    t.flow("f", &(chain("[limits]\ntime = \"2s\"", &["a"]) + &format!("[[steps]]\nid = \"z\"\n{AG}\nfinally = true\n")));
    t.plan(json!({"a": {"sleep": 60}, "z": {"sleep": 6}}));
    let e = t.engine();
    let rid = e.start("f", &[], None, None, None, None).unwrap();
    std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            while !t.steps_called().contains(&"z".to_string()) {
                std::thread::sleep(Duration::from_millis(50));
            }
            let a = used(&t.engine(), &rid).0;
            std::thread::sleep(Duration::from_millis(3000));
            (a, used(&t.engine(), &rid).0)
        });
        assert_eq!(e.execute(&rid).unwrap(), "failed");
        let (a, b) = h.join().unwrap();
        assert!(b >= a + 1.0, "{a} then {b}");
    });
}

#[test]
fn a_forced_resume_after_an_abort_also_renews_a_limit_that_is_used_up() {
    let t = T::new();
    t.flow("f", &chain("[limits]\ntime = \"100s\"", &["a"]));
    let e = t.engine();
    let rid = e.start("f", &[], None, None, None, None).unwrap();
    e.state().unwrap().request_abort(&rid).unwrap();
    assert_eq!(e.execute(&rid).unwrap(), "aborted");
    e.state().unwrap().w("update runs set active = 100.5 where id = ?", &[rid.as_str().into()]).unwrap(); // a long finally step
    let (e, s) = force(&t, &rid);
    assert_eq!(s, "passed", "{}", reason(&e, &rid));
}
