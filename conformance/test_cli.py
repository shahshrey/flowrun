"""Black-box conformance suite for the flowrun CLI.

Runs flowrun through the CLI only. Default: this repo's target/release/flowrun[.exe] (build it first);
set FLOWRUN_CMD (a JSON argv list) to test another build.

  python -X utf8 -I conformance/test_cli.py [-v] [-k pattern]

The suite only talks to the implementation through:
  * the CLI (subprocess): exit codes, stdout/stderr text (decoded as UTF-8)
  * files a run produces: <runs root>/<run id>/{flow.toml, vars.json, flow_status.json},
    <runs root>/runner-logs/<run id>.runner.log, and files written by steps
  * the fake agent's call log (conformance/fake_agent.py)
It never opens flow-runs/flowrun.db (no SQLite schema contract).

Output contracts relied on :
  start        prints a line "run <run id>  dir <run dir>"; --detach also prints "detached pid <N>"
               after a pass, start and resume end with "Files from this run:" and one "  <path>" per file
  status <id>  first line: "<id>  <flow>  <status>  <reason>"; one line per step:
               "  <path> <status> [attempts=N] <reason>"; one per for_each item:
               "  item <n>: <child id>  <status>  <reason>"
  status       one line per top-level run: "<id> <status> <date> <time>  <reason>"
  events <id>  one line per event: "<HH:MM:SS> <path or -> <kind> <detail>"; kinds used: created,
               attempt, passed, failed, finished
  flow_status.json  {"run", "status", "reason", "steps": [{"path", "status", "attempts",
               "check_attempts", "failure_class", "reason"}]} written when a runner finishes
  exit codes   0 passed, 1 failed, 2 flow/provider/usage error, 3 aborted without --force,
               4 run busy
Every test uses FLOW_PROVIDER=command + FLOW_AGENT_COMMAND (absolute fake agent) and its own temp
FLOW_HOME / FLOW_RUNS_ROOT. The real claude/copilot CLIs are never started.
"""
from __future__ import annotations

import json
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
PY = Path(sys.executable).as_posix()
FAKE = (HERE / "fake_agent.py").as_posix()


def find_bash() -> str | None:
    """git-bash on Windows (not the WSL System32 bash.exe), else bash on PATH."""
    if os.name == "nt":
        for c in (os.environ.get("FLOW_TEST_BASH"), r"C:\Program Files\Git\bin\bash.exe",
                  r"C:\Program Files\Git\usr\bin\bash.exe"):
            if c and Path(c).is_file():
                return c
        w = shutil.which("bash")
        return w if w and "system32" not in w.lower() else None
    return shutil.which("bash")


BASH = find_bash()


def flowrun_cmd() -> list[str]:
    raw = os.environ.get("FLOWRUN_CMD")
    if raw:
        cmd = json.loads(raw)
        assert isinstance(cmd, list) and cmd and all(isinstance(x, str) for x in cmd), "FLOWRUN_CMD: JSON argv list"
        return cmd
    return [(ROOT / "target" / "release" / ("flowrun.exe" if os.name == "nt" else "flowrun")).as_posix()]


CMD = flowrun_cmd()

AGENTS_TOML = """\
[default]
provider = "command"
max_parallel = 3
timeout_s = 60

[agents.worker]

[agents.checker]

[agents.solo]
max_parallel = 1
"""

STATUSES = ("pending", "running", "passed", "soft_failed", "failed", "skipped", "aborted", "creating")
UNI = "Grüße – 日本語 🚀"


def norm(p) -> str:
    """Comparable form of a path (case, separators, trailing slash)."""
    return os.path.normcase(os.path.normpath(str(p))).rstrip("\\/")


def kill_tree(pid: int) -> None:
    if os.name == "nt":
        subprocess.run(["taskkill", "/F", "/T", "/PID", str(pid)], capture_output=True)
    else:
        try:
            os.killpg(os.getpgid(pid), signal.SIGKILL)
        except OSError:
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass


def crash(pid: int) -> None:
    """Kill only the runner, as a crash does. On Windows, killing the tree ends the agent first, and a
    busy runner then still has the time to record that as a failed step."""
    if os.name == "nt":
        subprocess.run(["taskkill", "/F", "/PID", str(pid)], capture_output=True)
    else:
        kill_tree(pid)


class Base(unittest.TestCase):
    maxDiff = None

    def setUp(self):
        self.home = Path(tempfile.mkdtemp(prefix="flowconf-", dir=os.environ.get("TMPDIR"))).resolve()
        self.flows = self.home / "flows"
        self.agents = self.home / "agents"
        self.runs = self.home / "flow-runs"
        self.scripts = self.home / "scripts"
        for d in (self.flows, self.agents, self.scripts):
            d.mkdir()
        (self.agents / "agents.toml").write_text(AGENTS_TOML, encoding="utf-8")
        for a in ("worker", "checker", "solo"):
            (self.agents / f"{a}.md").write_text(f"# {a}\nROLE-MARKER-{a} role text.\n", encoding="utf-8")
        self.script_file = self.home / "fake_script.json"
        self.log = self.home / "fake_calls.jsonl"
        self.plan({})
        self.env = {k: v for k, v in os.environ.items()
                    if not k.startswith(("FLOW_", "FAKE_")) and k not in ("RUN_DIR", "RUN_JSON", "PY")}
        self.env.update({
            "FLOW_HOME": str(self.home), "FLOW_FLOWS_DIR": str(self.flows),
            "FLOW_AGENTS_DIR": str(self.agents), "FLOW_RUNS_ROOT": str(self.runs),
            "FLOW_PROVIDER": "command",
            "FLOW_AGENT_COMMAND": json.dumps([PY, "-X", "utf8", "-I", FAKE]),
            "FAKE_SCRIPT": str(self.script_file), "FAKE_LOG": str(self.log),
            "PYTHONUTF8": "1", "PYTHONIOENCODING": "utf-8",
        })
        self._pids: list[int] = []

    def tearDown(self):
        for pid in self._pids:
            kill_tree(pid)
        for _ in range(20):
            shutil.rmtree(self.home, ignore_errors=True)
            if not self.home.exists():
                break
            time.sleep(0.25)

    # ---------------------------------------------------------------- helpers
    def cli(self, *args, env=None, timeout=90) -> subprocess.CompletedProcess:
        e = dict(self.env)
        if env:
            for k, v in env.items():
                if v is None:
                    e.pop(k, None)
                else:
                    e[k] = v
        p = subprocess.run([*CMD, *args], cwd=self.home, env=e, capture_output=True, timeout=timeout,
                           stdin=subprocess.DEVNULL)
        p.stdout = p.stdout.decode("utf-8", "replace")
        p.stderr = p.stderr.decode("utf-8", "replace")
        p.out = p.stdout + p.stderr
        return p

    def flow(self, name: str, text: str) -> None:
        (self.flows / f"{name}.toml").write_text(textwrap.dedent(text), encoding="utf-8")

    def pyscript(self, name: str, body: str) -> str:
        p = self.scripts / f"{name}.py"
        p.write_text(textwrap.dedent(body), encoding="utf-8")
        return p.as_posix()

    def plan(self, d: dict) -> None:
        self.script_file.write_text(json.dumps(d), encoding="utf-8")

    def calls(self, step: str | None = None) -> list[dict]:
        if not self.log.exists():
            return []
        out = [json.loads(l) for l in self.log.read_text(encoding="utf-8").splitlines() if l.strip()]
        return [c for c in out if step is None or c["step"] == step]

    def start(self, name: str, rid: str, *extra, expect: int | None = 0, **kw) -> subprocess.CompletedProcess:
        p = self.cli("start", name, "--run-id", rid, *extra, **kw)
        if expect is not None:
            self.assertEqual(p.returncode, expect, p.out)
        return p

    def final(self, rid: str) -> dict:
        p = self.runs / rid / "flow_status.json"
        self.assertTrue(p.exists(), f"{p} missing")
        d = json.loads(p.read_text(encoding="utf-8"))
        d["by"] = {s["path"]: s for s in d["steps"]}
        return d

    def status(self, rid: str) -> tuple[str | None, dict]:
        """(run status, {step path: (status, attempts)}) parsed from `status <rid>`."""
        p = self.cli("status", rid)
        lines = p.stdout.splitlines()
        run_status = None
        steps: dict = {}
        if lines:
            toks = lines[0].split()
            run_status = next((t for t in toks[1:] if t in STATUSES), None)
        for l in lines[1:]:
            t = l.split()
            if len(t) >= 2 and t[1] in STATUSES and not l.strip().startswith("item "):
                att = next((int(x.split("=")[1]) for x in t[2:] if re.fullmatch(r"attempts=\d+", x)), 0)
                steps[t[0]] = (t[1], att)
        return run_status, steps

    def wait_for(self, fn, timeout=30.0, what="condition"):
        deadline = time.time() + timeout
        while time.time() < deadline:
            v = fn()
            if v:
                return v
            time.sleep(0.2)
        self.fail(f"timed out waiting for {what}")

    def detached_pid(self, p) -> int:
        m = re.search(r"detached pid (\d+)", p.stdout)
        self.assertIsNotNone(m, p.out)
        pid = int(m.group(1))
        self._pids.append(pid)
        return pid

    def wait_run(self, rid: str, want=("passed", "failed", "aborted"), timeout=40.0) -> str:
        return self.wait_for(lambda: (s := self.status(rid)[0]) in want and s, timeout, f"{rid} in {want}")


AGENT = 'agent = "worker"'


# ===================================================================== show / loader
class Show(Base):
    def test_show_prints_expanded_graph_with_vars(self):
        chk = self.pyscript("ok", "import sys; sys.exit(0)")
        noop = self.pyscript("noop", "pass")
        self.flow("g", f"""
            flow = "g"
            description = "Greets {{{{who}}}} at {{{{slot}}}}"
            [vars]
            who = "world"
            [vars.slot]
            required = true
            pattern = "^\\\\d{{4}}$"
            [[steps]]
            id = "plan-it"
            {AGENT}
            [[steps]]
            id = "build"
            after = ["plan-it"]
            [steps.run]
            command = ["{noop}", "{{{{who}}}}"]
            [[steps]]
            id = "loop"
            after = ["build"]
            [steps.check]
            command = ["{chk}"]
            max_attempts = 2
            [[steps.loop]]
            id = "inner-write"
            {AGENT}
        """)
        p = self.cli("show", "g", "--var", "who=Ada", "--var", "slot=1234")
        self.assertEqual(p.returncode, 0, p.out)
        self.assertIn("Greets Ada at 1234", p.stdout)
        lines = p.stdout.splitlines()
        idx = {sid: next(i for i, l in enumerate(lines) if l.strip().startswith(sid)) for sid in
               ("plan-it", "build", "loop", "inner-write")}
        self.assertLess(idx["loop"], idx["inner-write"])
        ind = lambda l: len(l) - len(l.lstrip())
        self.assertGreater(ind(lines[idx["inner-write"]]), ind(lines[idx["loop"]]), "children are indented")
        self.assertIn("plan-it", lines[idx["build"]].split(":", 1)[1], "needs are shown on the step line")
        self.assertFalse((self.runs / "flowrun.db").exists(), "show must not create run state")
        self.assertFalse(any(self.runs.glob("*")) if self.runs.exists() else False)

    def test_var_validation(self):
        self.flow("v", f"""
            flow = "v"
            [vars.slot]
            required = true
            pattern = "^\\\\d{{4}}$"
            [[steps]]
            id = "a"
            title = "{{{{slot}}}}"
            {AGENT}
        """)
        self.assertEqual(self.cli("show", "v", "--var", "slot=2024").returncode, 0)
        p = self.cli("show", "v")
        self.assertEqual(p.returncode, 2, p.out)
        self.assertIn("slot", p.out)
        p = self.cli("show", "v", "--var", "slot=12345")
        self.assertEqual(p.returncode, 2, p.out)
        self.assertIn("slot", p.out)
        p = self.cli("show", "v", "--var", "slot=2024", "--var", "bogus=1")
        self.assertEqual(p.returncode, 2, p.out)
        self.assertIn("bogus", p.out)
        p = self.cli("show", "v", "--var", "noequals")
        self.assertNotEqual(p.returncode, 0, p.out)

    def test_strict_loader_errors(self):
        noop = self.pyscript("noop", "pass")
        chk = self.pyscript("ok", "import sys; sys.exit(0)")
        cases = {
            "unknown-key": ("need", f"""
                [[steps]]
                id = "a"
                {AGENT}
                [[steps]]
                id = "b"
                need = ["a"]
                {AGENT}
            """),
            "unknown-need": ("ghost", f"""
                [[steps]]
                id = "a"
                after = ["ghost"]
                {AGENT}
            """),
            "cycle": ("cycle", f"""
                [[steps]]
                id = "a"
                after = ["b"]
                {AGENT}
                [[steps]]
                id = "b"
                after = ["a"]
                {AGENT}
            """),
            "unknown-agent": ("nobody", """
                [[steps]]
                id = "a"
                agent = "nobody"
            """),
            "leftover-placeholder": ("nope", f"""
                [[steps]]
                id = "a"
                prompt = "uses {{{{nope}}}}"
                {AGENT}
            """),
            "removed-group-step": ("kind", """
                [[steps]]
                id = "g"
                kind = "group"
            """),
            "for-each-without-flow": ("flow", """
                [[steps]]
                id = "d"
                [steps.for_each]
                items = "x.json"
            """),
            "for-each-in-loop": ("for_each", f"""
                [[steps]]
                id = "loop"
                [steps.check]
                command = ["{chk}"]
            [[steps.loop]]
                id = "d"
                [steps.loop.for_each]
                flow = "x"
                items = "x.json"
            """),
            "loop-without-check": ("check", f"""
                [[steps]]
                id = "loop"
                [[steps.loop]]
                id = "c"
                {AGENT}
            """),
            "check-and-retry": ("retry", f"""
                [[steps]]
                id = "a"
                {AGENT}
                [steps.retry]
                max_attempts = 2
                [steps.check]
                command = ["{chk}"]            """),
            "agent-without-target": ("agent", """
                [[steps]]
                id = "a"
            """),
            "bad-step-id": ("Bad_Id", f"""
                [[steps]]
                id = "Bad_Id"
                {AGENT}
            """),
            "duplicate-id": ("a", f"""
                [[steps]]
                id = "a"
                {AGENT}
                [[steps]]
                id = "a"
                {AGENT}
            """),
            "no-steps": ("steps", 'flow = "x"\n'),
        }
        for name, (needle, body) in cases.items():
            with self.subTest(name):
                self.flow("bad", body)
                p = self.cli("show", "bad")
                self.assertEqual(p.returncode, 2, f"{name}: {p.out}")
                self.assertIn(needle.lower(), p.stderr.lower(), f"{name}: {p.out}")
                p = self.cli("start", "bad", "--run-id", f"bad-{name}")
                self.assertEqual(p.returncode, 2, f"{name}: {p.out}")
                self.assertFalse((self.runs / f"bad-{name}").exists(), "a rejected flow creates no run")
        p = self.cli("show", "does-not-exist")
        self.assertEqual(p.returncode, 2, p.out)

    def test_version_flag(self):
        # Must work even when flowrun.toml is invalid and create no run state.
        (self.home / "flowrun.toml").write_text("= broken\n", encoding="utf-8")
        p = self.cli("--version")
        self.assertEqual(p.returncode, 0, p.out)
        self.assertEqual(p.stderr, "")
        line = p.stdout.strip()
        self.assertRegex(line, r"^flowrun \d+\.\d+\.\d+", p.out)
        if not os.environ.get("FLOWRUN_CMD"):
            m = re.search(r'(?m)^version\s*=\s*"([^"]+)"', (ROOT / "Cargo.toml").read_text(encoding="utf-8"))
            self.assertIsNotNone(m)
            self.assertEqual(line, f"flowrun {m.group(1)}")
        pv = self.cli("-V")
        self.assertEqual(pv.returncode, 0, pv.out)
        self.assertEqual(pv.stderr, "")
        self.assertEqual(pv.stdout, p.stdout)
        self.assertFalse((self.runs / "flowrun.db").exists(), "--version must not create run state")


# ===================================================================== start
class Start(Base):
    def simple(self, name="s"):
        self.flow(name, f"""
            flow = "{name}"
            [[steps]]
            id = "a"
            {AGENT}
        """)

    def test_foreground_pass_snapshots_and_status(self):
        self.simple()
        p = self.start("s", "r1")
        self.assertRegex(p.stdout, r"run r1\b")
        d = self.final("r1")
        self.assertEqual((d["run"], d["status"]), ("r1", "passed"))
        self.assertEqual(d["by"]["a"]["status"], "passed")
        self.assertEqual(d["by"]["a"]["attempts"], 1)
        self.assertTrue((self.runs / "r1" / "flow.toml").exists())
        self.assertTrue((self.runs / "r1" / "vars.json").exists())
        self.assertEqual(self.status("r1"), ("passed", {"a": ("passed", 1)}))
        self.assertEqual(len(self.calls("a")), 1)

    def test_generated_run_id(self):
        self.simple()
        p = self.cli("start", "s")
        self.assertEqual(p.returncode, 0, p.out)
        rid = re.search(r"run (\S+)", p.stdout).group(1)
        self.assertTrue(rid.startswith("s"), rid)
        self.assertEqual(self.final(rid)["status"], "passed")

    def test_failed_run_exits_1(self):
        self.simple()
        self.plan({"a": {"outcome": "fail broken"}})
        self.start("s", "r1", expect=1)
        d = self.final("r1")
        self.assertEqual(d["status"], "failed")
        self.assertEqual(d["by"]["a"]["status"], "failed")

    def test_detach(self):
        self.simple()
        self.plan({"a": {"sleep": 1}})
        t0 = time.time()
        p = self.start("s", "det", "--detach")
        self.assertLess(time.time() - t0, 10)
        self.detached_pid(p)
        self.assertEqual(self.wait_run("det"), "passed")
        self.assertEqual(self.final("det")["status"], "passed")
        self.assertTrue((self.runs / "runner-logs" / "det.runner.log").exists())

    def test_duplicate_and_case_insensitive_run_id_refused(self):
        self.simple()
        self.start("s", "Demo")
        p = self.start("s", "Demo", expect=2)
        p = self.start("s", "demo", expect=2)
        self.assertEqual(len(self.calls()), 1, "a refused start runs nothing")
        self.assertEqual(self.status("Demo")[0], "passed")

    def test_invalid_run_id_refused(self):
        self.simple()
        for bad in ("a/b", "..", "../escape", "x\\y"):
            with self.subTest(bad):
                p = self.cli("start", "s", "--run-id", bad)
                self.assertEqual(p.returncode, 2, f"{bad!r}: {p.out}")
        self.assertFalse((self.home / "escape").exists(), "run dir escaped the runs root")
        self.assertEqual(self.calls(), [])

    def test_unknown_flow_exit_2(self):
        p = self.cli("start", "missing", "--run-id", "x")
        self.assertEqual(p.returncode, 2, p.out)


# ===================================================================== DAG
class Dag(Base):
    def test_needs_order_and_parallelism(self):
        self.flow("d", f"""
            flow = "d"
            [[steps]]
            id = "a"
            {AGENT}
            [[steps]]
            id = "b"
            after = ["a"]
            {AGENT}
            [[steps]]
            id = "c"
            after = ["a"]
            {AGENT}
            [[steps]]
            id = "d"
            after = ["b", "c"]
            {AGENT}
        """)
        # b and c must be running at the same time, else the barrier fails them (hard).
        self.plan({"b": {"barrier": "bc", "parties": 2, "barrier_timeout": 15},
                   "c": {"barrier": "bc", "parties": 2, "barrier_timeout": 15}})
        self.start("d", "r")
        order = [c["step"] for c in self.calls()]
        self.assertEqual(order[0], "a")
        self.assertEqual(order[-1], "d")
        self.assertEqual(sorted(order[1:3]), ["b", "c"])
        self.assertEqual({s: x["status"] for s, x in self.final("r")["by"].items()},
                         dict.fromkeys("abcd", "passed"))

    def test_failed_need_skips_dependents(self):
        self.flow("d", f"""
            flow = "d"
            [[steps]]
            id = "a"
            {AGENT}
            [[steps]]
            id = "b"
            after = ["a"]
            {AGENT}
            [[steps]]
            id = "free"
            {AGENT}
        """)
        self.plan({"a": {"outcome": "fail nope"}})
        self.start("d", "r", expect=1)
        by = self.final("r")["by"]
        self.assertEqual((by["a"]["status"], by["b"]["status"], by["free"]["status"]), ("failed", "skipped", "passed"))
        self.assertEqual(self.calls("b"), [])


# ===================================================================== agent steps
class AgentSteps(Base):
    def one(self, extra=""):
        self.flow("a", f"""
            flow = "a"
            [[steps]]
            id = "s"
            {AGENT}
            {extra}
        """)

    def test_transient_fail_is_retried(self):
        self.one("[steps.retry]\nmax_attempts = 3")
        self.plan({"s": [{"outcome": "retry flaky"}, {"outcome": "pass"}]})
        self.start("a", "r")
        self.assertEqual(self.final("r")["by"]["s"]["attempts"], 2)
        self.assertEqual(len(self.calls("s")), 2)

    def test_hard_fail_is_not_retried(self):
        self.one("[steps.retry]\nmax_attempts = 3")
        self.plan({"s": {"outcome": "fail bad-input-xyz"}})
        self.start("a", "r", expect=1)
        s = self.final("r")["by"]["s"]
        self.assertEqual((s["status"], s["attempts"], s["failure_class"]), ("failed", 1, "hard"))
        self.assertIn("bad-input-xyz", s["reason"])
        self.assertEqual(len(self.calls("s")), 1)

    def test_native_outcome_command(self):
        """`"$FLOWRUN" done ...` (no Python) records the step outcome like "$PY" "$FLOW_DONE"."""
        self.one("[steps.retry]\nmax_attempts = 3")
        self.plan({"s": {"outcome": "pass", "via": "flowrun"}})
        self.start("a", "r1")
        self.assertEqual(self.final("r1")["by"]["s"]["status"], "passed")
        e = self.calls("s")[0]["env"]
        self.assertTrue(Path(e["FLOWRUN"]).is_file(), e["FLOWRUN"])
        self.assertNotIn("\\", e["FLOWRUN"])
        self.plan({"s": {"outcome": "fail native-xyz", "via": "flowrun"}})
        self.start("a", "r2", expect=1)
        s = self.final("r2")["by"]["s"]
        self.assertEqual((s["status"], s["attempts"], s["failure_class"]), ("failed", 1, "hard"))
        self.assertIn("native-xyz", s["reason"])

    @unittest.skipUnless(BASH, "no git-bash / bash found")
    def test_native_outcome_command_through_bash(self):
        self.one("[steps.retry]\nmax_attempts = 3")
        self.plan({"s": [{"outcome": "retry blip", "via": "flowrun-bash"},
                         {"outcome": "pass", "via": "flowrun-bash"}]})
        self.start("a", "r", env={"FAKE_BASH": BASH})
        s = self.final("r")["by"]["s"]
        self.assertEqual((s["status"], s["attempts"]), ("passed", 2))
        self.plan({"s": {"outcome": "fail bash-xyz", "via": "flowrun-bash"}})
        self.start("a", "r2", expect=1, env={"FAKE_BASH": BASH})
        s = self.final("r2")["by"]["s"]
        self.assertEqual((s["status"], s["failure_class"]), ("failed", "hard"))
        self.assertIn("bash-xyz", s["reason"])

    def test_retries_exhausted_fail(self):
        self.one("[steps.retry]\nmax_attempts = 2")
        self.plan({"s": {"outcome": "retry again"}})
        self.start("a", "r", expect=1)
        s = self.final("r")["by"]["s"]
        self.assertEqual((s["status"], s["attempts"]), ("failed", 2))

    def test_no_outcome_recorded_is_a_failure(self):
        self.one()
        self.plan({"s": {"outcome": "none"}})
        self.start("a", "r", expect=1)
        self.assertEqual(self.final("r")["by"]["s"]["status"], "failed")

    def test_pass_with_nonzero_exit_is_not_a_pass(self):
        self.one()
        self.plan({"s": {"outcome": "pass", "exit": 5}})
        self.start("a", "r", expect=1)
        self.assertEqual(self.final("r")["by"]["s"]["status"], "failed")

    def test_timeout_kills_and_retries(self):
        self.one('timeout = "5s"\n[steps.retry]\nmax_attempts = 2')  # attempt 2 must fit, also on a busy machine
        self.plan({"s": [{"sleep": 20}, {"outcome": "pass"}]})
        t0 = time.time()
        self.start("a", "r")
        self.assertLess(time.time() - t0, 15, "the timed-out agent must be killed")
        self.assertEqual(self.final("r")["by"]["s"]["attempts"], 2)

    def test_timeout_without_retry_fails(self):
        self.one('timeout = "1s"')
        self.plan({"s": {"sleep": 20}})
        t0 = time.time()
        self.start("a", "r", expect=1)
        self.assertLess(time.time() - t0, 15)
        self.assertEqual(self.final("r")["by"]["s"]["status"], "failed")

    def test_prompt_contains_role_and_step_text(self):
        self.one('title = "Title-T1"\nprompt = "Do-the-thing-D1"')
        self.start("a", "r")
        pr = self.calls("s")[0]["prompt"]
        for s in ("ROLE-MARKER-worker", "Title-T1", "Do-the-thing-D1"):
            self.assertIn(s, pr)


# ===================================================================== exec steps
class ExecSteps(Base):
    def counter_script(self, codes: list[int]) -> str:
        return self.pyscript("codes", f"""
            import sys
            from pathlib import Path
            p = Path(sys.argv[1])
            n = int(p.read_text()) if p.exists() else 0
            p.write_text(str(n + 1))
            codes = {codes!r}
            print("exec-out-" + str(n + 1))
            sys.exit(codes[min(n, len(codes) - 1)])
        """)

    def exec_flow(self, script, extra=""):
        self.flow("e", f"""
            flow = "e"
            [[steps]]
            id = "x"
            [steps.run]
            command = ["{script}", "{{{{run_dir}}}}/count.txt"]
            {extra}
        """)

    def count(self, rid):
        return int((self.runs / rid / "count.txt").read_text())

    def test_exit_0_passes(self):
        self.exec_flow(self.counter_script([0]))
        self.start("e", "r")
        self.assertEqual(self.final("r")["by"]["x"]["status"], "passed")
        self.assertEqual(self.calls(), [], "exec steps use no agent")

    def test_exit_75_is_transient(self):
        self.exec_flow(self.counter_script([75, 0]), "[steps.retry]\nmax_attempts = 2")
        self.start("e", "r")
        self.assertEqual((self.final("r")["by"]["x"]["attempts"], self.count("r")), (2, 2))

    def test_other_exit_is_hard(self):
        self.exec_flow(self.counter_script([3, 0]), "[steps.retry]\nmax_attempts = 3")
        self.start("e", "r", expect=1)
        s = self.final("r")["by"]["x"]
        self.assertEqual((s["status"], s["failure_class"], self.count("r")), ("failed", "hard", 1))

    def test_custom_retry_codes(self):
        self.exec_flow(self.counter_script([9, 0]), "retry_codes = [9]\n[steps.retry]\nmax_attempts = 2")
        self.start("e", "r")
        self.assertEqual(self.count("r"), 2)

    def test_exec_timeout(self):
        slow = self.pyscript("slow", "import time; time.sleep(20)")
        self.flow("e", f"""
            flow = "e"
            [[steps]]
            id = "x"
            [steps.run]
            command = ["{slow}"]
            timeout = "1s"
        """)
        t0 = time.time()
        self.start("e", "r", expect=1)
        self.assertLess(time.time() - t0, 15)
        self.assertEqual(self.final("r")["by"]["x"]["status"], "failed")


# ===================================================================== checks / retry
class Checks(Base):
    def test_check_decides_and_feeds_back(self):
        chk = self.pyscript("chk", """
            import os, sys
            it = os.environ["FLOW_ITERATION"]
            run_dir = os.environ["FLOW_RUN_DIR"]
            open(os.path.join(run_dir, "check-iterations.txt"), "a").write(it + "\\n")
            if it == "1":
                print("FIX-THIS-123 please"); sys.exit(1)
            print("ok"); sys.exit(0)
        """)
        self.flow("c", f"""
            flow = "c"
            [[steps]]
            id = "s"
            {AGENT}
            [steps.check]
            command = ["{chk}"]
            max_attempts = 3
            timeout = "30s"        """)
        self.start("c", "r")
        s = self.final("r")["by"]["s"]
        self.assertEqual((s["status"], s["attempts"], s["check_attempts"]), ("passed", 2, 2))
        c = self.calls("s")
        self.assertEqual(len(c), 2)
        self.assertNotIn("FIX-THIS-123", c[0]["prompt"])
        self.assertIn("FIX-THIS-123", c[1]["prompt"], "check output is the next attempt's feedback")
        self.assertEqual((self.runs / "r" / "check-iterations.txt").read_text().split(), ["1", "2"])

    def test_check_exhausted_fails(self):
        chk = self.pyscript("no", "print('never-good'); raise SystemExit(1)")
        self.flow("c", f"""
            flow = "c"
            [[steps]]
            id = "s"
            {AGENT}
            [steps.check]
            command = ["{chk}"]
            max_attempts = 2        """)
        self.start("c", "r", expect=1)
        s = self.final("r")["by"]["s"]
        self.assertEqual((s["status"], s["attempts"], s["check_attempts"]), ("failed", 2, 2))
        self.assertIn("never-good", s["reason"])

    def test_relative_check_path_resolves_against_home(self):
        (self.home / "checks").mkdir()
        (self.home / "checks" / "ok.py").write_text("import sys; sys.exit(0)", encoding="utf-8")
        noop = self.pyscript("noop", "pass")
        self.flow("c", f"""
            flow = "c"
            [[steps]]
            id = "s"
            [steps.run]
            command = ["{noop}"]
            [steps.check]
            command = ["checks/ok.py"]        """)
        self.start("c", "r")
        self.assertEqual(self.final("r")["by"]["s"]["check_attempts"], 1)

    def test_soft_fail_counts_as_done(self):
        self.flow("sf", f"""
            flow = "sf"
            [[steps]]
            id = "a"
            {AGENT}
            [steps.retry]
            max_attempts = 2
            on_exhausted = "continue"
            [[steps]]
            id = "b"
            after = ["a"]
            {AGENT}
        """)
        self.plan({"a": {"outcome": "retry x"}})
        self.start("sf", "r")
        by = self.final("r")["by"]
        self.assertEqual((by["a"]["status"], by["a"]["attempts"], by["b"]["status"]), ("soft_failed", 2, "passed"))
        self.assertEqual(self.final("r")["status"], "passed")


# ===================================================================== loops
class Loops(Base):
    def loop_flow(self, chk, max_attempts=3):
        app = self.pyscript("app", """
            import os
            open(os.path.join(os.environ["RUN_DIR"], "passes.txt"), "a").write("x\\n")
        """)
        self.flow("l", f"""
            flow = "l"
            [[steps]]
            id = "loop"
            [steps.check]
            command = ["{chk}"]
            max_attempts = {max_attempts}
            [[steps.loop]]
            id = "write"
            {AGENT}
            [[steps.loop]]
            id = "count"
            after = ["write"]
            [steps.loop.run]
            command = ["{app}"]
        """)

    def test_children_rerun_each_pass_with_feedback(self):
        chk = self.pyscript("chk", """
            import os, sys
            if os.environ["FLOW_ITERATION"] == "1":
                print("LOOP-FEEDBACK-42"); sys.exit(1)
        """)
        self.loop_flow(chk)
        self.start("l", "r")
        by = self.final("r")["by"]
        self.assertEqual((by["loop"]["status"], by["loop"]["attempts"]), ("passed", 2))
        self.assertEqual(by["loop/write"]["status"], "passed")
        c = self.calls("loop/write")
        self.assertEqual(len(c), 2)
        self.assertIn("LOOP-FEEDBACK-42", c[1]["prompt"])
        self.assertEqual(len((self.runs / "r" / "passes.txt").read_text().split()), 2)

    def test_max_passes(self):
        chk = self.pyscript("chk", "print('still-wrong'); raise SystemExit(1)")
        self.loop_flow(chk, max_attempts=2)
        self.start("l", "r", expect=1)
        by = self.final("r")["by"]
        self.assertEqual((by["loop"]["status"], by["loop"]["attempts"]), ("failed", 2))
        self.assertEqual(len(self.calls("loop/write")), 2)

    def test_child_hard_failure_ends_loop(self):
        chk = self.pyscript("chk", "raise SystemExit(1)")
        self.loop_flow(chk, max_attempts=3)
        self.plan({"write": {"outcome": "fail broken"}})
        self.start("l", "r", expect=1)
        self.assertEqual(self.final("r")["by"]["loop"]["status"], "failed")
        self.assertEqual(len(self.calls("loop/write")), 1)


# ===================================================================== starter project
class SmallThings(Base):
    ONE = f"""
        flow = "one"
        [[steps]]
        id = "a"
        {AGENT}
    """

    def test_logs_short_follow_flag(self):
        self.flow("one", self.ONE)
        self.start("one", "r")
        p = self.cli("logs", "r", "-f")
        self.assertEqual(p.returncode, 0, p.out)

    def test_bare_command_names_every_command(self):
        p = self.cli()
        self.assertEqual(p.returncode, 2, p.out)
        self.assertIn("{init,show,start,resume,status,logs,abort,events,done}", p.stderr)

    def test_unknown_keys_in_agents_toml_exit_2(self):
        self.flow("one", self.ONE)
        for extra, needle in (("[agents.typo]\nmodle = 'x'", "'modle'"), ("[providers.codex]\nmodle = 'x'", "'modle'"),
                              ("[providers.codx]\nmodel = 'x'", "'codx'"), ("[agent.x]\nmodel = 'x'", "'agent'")):
            (self.agents / "typo.md").write_text("x", encoding="utf-8")
            (self.agents / "agents.toml").write_text(AGENTS_TOML + extra + "\n", encoding="utf-8")
            p = self.cli("show", "one")
            self.assertEqual(p.returncode, 2, extra + p.out)
            self.assertIn(needle, p.stderr)
            self.assertIn("allowed", p.stderr)

    def test_agent_command_may_be_a_script_in_the_project(self):
        self.pyscript("ag", """
            import os, subprocess, sys
            sys.stdin.read()
            subprocess.run([os.environ["FLOWRUN"], "done", "pass"], check=True)
        """)
        (self.agents / "agents.toml").write_text(AGENTS_TOML.replace("[default]", '[default]\ncommand = ["scripts/ag.py"]'), encoding="utf-8")
        self.flow("one", self.ONE)
        self.start("one", "r", env={"FLOW_AGENT_COMMAND": None})


class Starter(Base):
    def test_init_pins_no_model(self):
        """A pinned model breaks the quick start for accounts that cannot use it."""
        d = self.home / "starter"
        self.assertEqual(self.cli("init", str(d)).returncode, 0)
        for f in (d / "agents" / "agents.toml", Path(__file__).parents[1] / "agents" / "agents.toml"):
            live = [l for l in f.read_text(encoding="utf-8").splitlines() if l.strip().startswith(("model", "effort", "context"))]
            self.assertEqual(live, [], str(f))


def readme_blocks() -> dict[str, list[str]]:
    """The code blocks of the README by the title of their section."""
    out: dict[str, list[str]] = {}
    title, block = "", None
    for l in (ROOT / "README.md").read_text(encoding="utf-8").splitlines():
        if l.startswith("```"):
            if block is None:
                block = []
            else:
                out.setdefault(title, []).append("\n".join(block) + "\n")
                block = None
        elif block is not None:
            block.append(l)
        elif l.startswith("#"):
            title = l.lstrip("# ")
    return out


README = readme_blocks()
REVIEW_LOOP = "Flow format (`flows/<name>.toml`)"
CONFIG = "Per-home config: `flowrun.toml`"


class FreshProject(Base):
    """What `flowrun init` creates, and every example of the README, in a project fresh from `init`."""

    WROTE = {"write-greeting": [{"write": {"work/hello.md": "Hello Ada. Welcome!\n"}}],
             "write": [{"write": {"explainer.md": "DRAFT\n"}}], "summarize": [{"write": {"summary.md": "SUMMARY\n"}}]}

    def setUp(self):
        super().setUp()
        for k in ("FLOW_HOME", "FLOW_FLOWS_DIR", "FLOW_AGENTS_DIR", "FLOW_RUNS_ROOT"):
            del self.env[k]
        self.top = self.home
        self.plan(self.WROTE)
        p = self.cli("init", "my-project")
        self.assertEqual(p.returncode, 0, p.out)
        self.enter("my-project")

    def enter(self, d: str) -> None:
        """Later commands run in this directory, like after `cd`."""
        self.home = (self.home / d).resolve()
        self.runs = self.home / "flow-runs"

    def tearDown(self):
        self.home = self.top
        super().tearDown()

    def files(self, p) -> list[str]:
        """The files that `start` or `resume` names at its end."""
        self.assertIn("Files from this run:\n", p.stdout)
        return [l.strip() for l in p.stdout.split("Files from this run:\n")[1].splitlines()]

    def add(self, rel: str, text: str) -> None:
        with (self.home / rel).open("a", encoding="utf-8") as f:
            f.write("\n" + text)

    # ---------------------------------------------------------------- what init creates
    def test_hello(self):
        p = self.start("hello", "r")
        self.assertEqual(len(self.calls()), 1, "the quickest proof of a working setup is one agent call")
        self.assertIn("$RUN_DIR/work/hello.md", self.calls()[0]["prompt"])
        self.assertEqual(self.files(p), [str(self.runs / "r" / "work" / "hello.md")])

    def test_the_next_step_waits_for_the_reviewer(self):
        self.plan({**self.WROTE, "write.check": [{"outcome": "fail hard NAME-THE-MOON"}, {}]})
        p = self.start("review-loop", "r", "--var", "topic=tides")
        calls = self.calls()
        self.assertEqual([c["step"] for c in calls], ["write", "write.check", "write", "write.check", "summarize"])
        first, review, second, _, after = calls
        self.assertIn("explainer on tides to $RUN_DIR/explainer.md", first["prompt"])
        self.assertIn("# Reviewer", review["prompt"])
        self.assertIn("Is $RUN_DIR/explainer.md accurate", review["prompt"])
        self.assertNotEqual(review["session"], first["session"])
        self.assertIn("NAME-THE-MOON", second["prompt"])
        self.assertEqual((second["session"], second["resume"]), (first["session"], True))
        self.assertIn("Sum up $RUN_DIR/explainer.md", after["prompt"])
        self.assertIn("$RUN_DIR/summary.md", after["prompt"])
        self.assertEqual(self.files(p), [str(self.runs / "r" / f) for f in ("explainer.md", "summary.md")])

    def test_the_next_step_never_starts_without_approval(self):
        self.plan({**self.WROTE, "write.check": [{"outcome": "fail hard no"}]})
        p = self.start("review-loop", "r", "--var", "topic=tides", expect=1)
        self.assertEqual([c["step"] for c in self.calls()], ["write", "write.check"] * 3)
        self.assertEqual(self.final("r")["by"]["summarize"]["status"], "skipped")
        self.assertNotIn("Files from this run", p.stdout)

    def test_init_names_flows_that_work_and_keeps_existing_files(self):
        out = self.cli("init").stdout
        self.assertIn("(0 file(s) created)", out)
        self.assertNotIn("[agents.reviewer]", out)
        commands = [l.split("  ")[0].split() for l in out.replace("\n  flowrun ", "\n@").splitlines() if l.startswith("@")]
        self.assertEqual([c[1] for c in commands], ["hello", "review-loop"])
        for c in commands:
            p = self.cli(c[0].lstrip("@"), *c[1:])
            self.assertEqual(p.returncode, 0, p.out)
        agents = self.home / "agents" / "agents.toml"
        agents.write_text("[agents.writer]\n", encoding="utf-8")  # a project from before init had a reviewer
        (self.home / "flows" / "review-loop.toml").unlink()
        out = self.cli("init").stdout
        self.assertEqual(agents.read_text(encoding="utf-8"), "[agents.writer]\n")
        self.assertIn("review-loop needs this line in it: [agents.reviewer]", out)
        self.add("agents/agents.toml", "[agents.reviewer]\n")
        self.start("review-loop", "r", "--var", "topic=tides")

    def test_the_files_of_a_run(self):
        """Only what the steps left: not flowrun's own files, no hidden ones, and not too many."""
        self.plan({"*": {"write": {".hidden": "x", "work/.cache/x": "x", "notes/a.md": "x", "run.json": "{}"}}})
        for p in (self.start("hello", "a"), self.cli("resume", "a")):
            self.assertEqual(self.files(p), [str(self.runs / "a" / "notes") + os.sep, str(self.runs / "a" / "run.json")])
        self.plan({"*": {"write": {f"{i:02}.md": "x" for i in range(12)}}})
        files = self.files(self.start("hello", "b"))
        self.assertEqual((len(files), files[9:]), (11, [str(self.runs / "b" / "09.md"), "and 2 more: flowrun status b shows the directory and the items"]))
        self.plan({})
        self.assertNotIn("Files from this run", self.start("hello", "c").stdout)
        # $RUN_DIR/outputs also holds what flowrun stores for [steps.outputs]
        self.add("flows/hello.toml", '[steps.outputs]\nn = "number"\n')
        self.plan({"*": {"write": {"outputs/write-greeting.json": '{"n": 1}', "outputs/report.md": "x"}}})
        self.assertEqual(self.files(self.start("hello", "d")), [str(self.runs / "d" / "outputs" / "report.md")])

    def test_the_files_of_a_batch(self):
        """The results are in the runs of the items; an item that failed has none."""
        (self.home / "flows" / "each.toml").write_text(textwrap.dedent("""
            flow = "each"
            [[steps]]
            id = "all"
            [steps.for_each]
            flow = "review-loop"
            items = "{{home}}/topics.json"
            item_vars = { topic = "{item}" }
            parallel = 1
        """), encoding="utf-8")
        (self.home / "topics.json").write_text('["tides", "rain"]', encoding="utf-8")
        self.assertEqual(self.files(self.start("each", "e")),
                         [str(self.runs / f"e.{i}" / f) for i in (1, 2) for f in ("explainer.md", "summary.md")])
        self.plan({**self.WROTE, "summarize": [{"barrier": "both", "parties": 2, "barrier_timeout": 0, "write": {"summary.md": "S"}}]})
        self.assertEqual(self.files(self.start("each", "f")), [str(self.runs / "f.2" / f) for f in ("explainer.md", "summary.md")])

    # ---------------------------------------------------------------- the README
    def test_every_readme_block_is_tested(self):
        """A new example needs a test here. Install downloads a release, and CI runs the commands of Tests."""
        self.assertEqual({k: len(v) for k, v in README.items() if k not in ("Install", "Tests")},
                         {"Quick start": 1, "Examples": 1, REVIEW_LOOP: 1, "Limits for a whole run": 1, "Decision models": 1,
                          "CLI": 1, CONFIG: 1, 'The done command (`"$FLOWRUN" done pass`)': 1})

    def test_readme_quick_start(self):
        self.home = self.top
        shutil.rmtree(self.home / "my-project")
        seen = []
        for line in README["Quick start"][0].splitlines():
            cmd = shlex.split(line, comments=True)
            if cmd[0] == "cd":
                self.enter(cmd[1])
                continue
            self.assertEqual(cmd[0], "flowrun")
            p = self.cli(*cmd[1:])
            self.assertEqual(p.returncode, 0, f"{line}\n{p.out}")
            seen.append(cmd[1])
        self.assertEqual(seen, ["init", "show", "start", "status"])
        self.assertIn("greeting for Ada", self.calls("write-greeting")[0]["prompt"])
        self.assertIn(" passed ", p.stdout)

    def test_readme_example_flows(self):
        """These are the flows of the repository, not of a fresh project."""
        self.home = ROOT
        env = {"FLOW_RUNS_ROOT": str(self.top / "runs")}
        notes = {"{RUN_DIR}/../batch/notes/" + f"n{i}.md": "word " * 30 for i in range(3)}
        self.plan({**self.WROTE, "write-greeting": [{"write": {"work/hello.md": "one two three four five"}}],
                   "plan": [{"write": {"items.json": json.dumps({"items": [{"slug": f"n{i}", "topic": "t"} for i in range(3)]})}}],
                   "write": [{"write": {"explainer.md": "DRAFT", **notes}}]})
        names = []
        for line in README["Examples"][0].splitlines():
            exe, cmd, name, *rest = shlex.split(line, comments=True)
            self.assertEqual((exe, cmd), ("target/release/flowrun", "show"))
            for p in (self.cli("show", name, *rest, env=env), self.cli("start", name, *rest, "--run-id", name, env=env)):
                self.assertEqual(p.returncode, 0, f"{line}\n{p.out}")
            names.append(name)
        self.assertEqual(names, ["hello", "review-loop", "batch"])

    def test_readme_review_loop(self):
        """Saved as the README says, it runs; and it is the flow that init created."""
        f = self.home / "flows" / "review-loop.toml"
        created = f.read_text(encoding="utf-8") if f.exists() else None
        f.write_text(README[REVIEW_LOOP][0], encoding="utf-8")
        self.start("review-loop", "r", "--var", "topic=tides")
        command = re.search(r"Run it with `flowrun (start [^`]*)`", (ROOT / "README.md").read_text(encoding="utf-8")).group(1)
        p = self.cli(*command.split())
        self.assertEqual(p.returncode, 0, p.out)
        self.assertEqual(len(self.calls("write.check")), 2)
        self.assertEqual(created, README[REVIEW_LOOP][0])

    def test_readme_limits(self):
        self.add("flows/hello.toml", README["Limits for a whole run"][0])
        self.assertIn("limits: time 2h, cost $5.00", self.cli("show", "hello").stdout)
        self.start("hello", "r")

    def test_readme_decision_model(self):
        """The script is the reader's own; this one answers with the line that the README shows."""
        text = (ROOT / "README.md").read_text(encoding="utf-8")
        answer = re.search(r'`(\{"value".*?\})`', text).group(1)
        want = json.loads(re.search(r'`(\{"question".*?\})`', text).group(1))
        self.add("agents/agents.toml", README["Decision models"][0])
        (self.home / "scripts").mkdir()
        (self.home / "scripts" / "decide.py").write_text(
            f"import json, sys\nassert list(json.load(sys.stdin)) == {list(want)}\nprint({answer!r})\n", encoding="utf-8")
        self.add("flows/hello.toml", '[steps.check]\nquestion = "Is it a greeting?"\ninput = "work/hello.md"\n')
        self.start("hello", "r")
        self.assertIn(json.loads(answer)["probability"], [json.loads(l.split(None, 3)[3])["probability"] for l in
                      self.cli("events", "r").stdout.splitlines() if "probability" in l])

    def test_readme_cli(self):
        """Each line without its [options], then with them (the first one of a choice)."""
        names = []
        self.start("hello", "r")
        for line in README["CLI"][0].splitlines():
            line = re.sub(r"--provider [^\s\]]+", "--provider command", line.removeprefix("flowrun "))
            cmd = line.split()[0]
            names.append(cmd)
            if cmd == "done":  # only inside a step: see test_readme_done
                continue
            full = re.sub(r"\[((?:<[^>]*>|[^\]])*)\]", lambda m: m[1].split(" | ")[0], line)
            for form in (re.sub(r"\[[^\]]*\]", "", line), full):
                for a, b in (("<run id>", "r"), ("<dir>", "other"), ("<step>", "write-greeting"), ("ID", "by-id")):
                    form = form.replace(a, b)
                with self.subTest(form):
                    p = self.cli(*form.split())
                    self.assertEqual(p.returncode, 0, p.out)
                    if "--detach" in form:
                        self.detached_pid(p)
                        self.assertEqual(self.wait_run("by-id" if cmd == "start" else "r"), "passed")
        self.assertEqual(names, ["init", "show", "start", "resume", "status", "logs", "abort", "events", "done"])

    def test_readme_done(self):
        lines = [shlex.split(l, comments=True) for l in README['The done command (`"$FLOWRUN" done pass`)'][0].splitlines()]
        self.assertEqual([l[:3] for l in lines], [["$FLOWRUN", "done", x] for x in ("pass", "retry", "fail")])
        for i, (_, _, *args) in enumerate(lines):
            self.plan({"*": {"outcome": " ".join(args), "via": "flowrun"}})
            self.start("hello", f"r{i}", expect=0 if args == ["pass"] else 1)
            self.assertEqual(self.final(f"r{i}")["by"]["write-greeting"]["failure_class"], ["", "transient", "hard"][i])

    def test_readme_home_config(self):
        """Pasted as it is, and with the lines that the reader has to complete."""
        f = self.home / "flowrun.toml"
        fake = "".join(f"{k} = {json.dumps(self.env[k])}\n" for k in ("FAKE_SCRIPT", "FAKE_LOG"))
        self.assertTrue(README[CONFIG][0].rstrip().splitlines()[-1].startswith("PROJECT_HOME"), "[env] is the last table")
        f.write_text(README[CONFIG][0] + fake, encoding="utf-8")
        self.assertEqual(self.cli("show", "hello", env={"FLOW_PROVIDER": None}).returncode, 0)
        self.start("hello", "r")
        (self.home / "agents" / "PROTOCOL.md").write_text("MY-PROTOCOL", encoding="utf-8")
        f.write_text(re.sub(r"(?m)^# (?=\w+ = )", "", README[CONFIG][0]), encoding="utf-8")
        p = self.cli("show", "hello", env={"FLOW_PROVIDER": None})
        self.assertEqual(p.returncode, 0, p.out)


# ===================================================================== programs that are missing
class MissingPrograms(Base):
    """No agent CLI is on PATH here, so none can start."""

    def setUp(self):
        super().setUp()
        empty = self.home / "empty"
        empty.mkdir()
        self.env.update({"PATH": str(empty), "FLOW_PYTHON": PY})
        self.ok = self.pyscript("ok", "print('ok')")

    def no_run(self, p):
        self.assertEqual(p.returncode, 2, p.out)
        self.assertEqual(self.cli("status").stdout, "", "a refused start leaves no run")
        self.assertFalse((self.runs / "r").exists())

    def failed(self, rid, step) -> str:
        d = self.final(rid)
        self.assertEqual((d["status"], d["by"][step]["status"]), ("failed", "failed"))
        for word in ("engine error", "No such file", "program not found"):
            self.assertNotIn(word, d["reason"])
        self.assertIn(d["by"][step]["reason"], d["reason"])
        return d["by"][step]["reason"]

    def test_start_names_the_missing_agent_cli_before_it_creates_a_run(self):
        self.flow("s", f'flow = "s"\n[[steps]]\nid = "a"\n{AGENT}\n')
        install = {"claude": ("https://claude.ai/install.sh", "Anthropic.ClaudeCode"),
                   "codex": ("https://chatgpt.com/codex/install.sh", "https://chatgpt.com/codex/install.ps1"),
                   "copilot": ("https://gh.io/copilot-install", "GitHub.Copilot")}
        for tool, how in install.items():
            with self.subTest(tool):
                p = self.start("s", "r", "--provider", tool, expect=None)
                self.no_run(p)
                self.assertEqual(len(p.out.splitlines()), 1, p.out)
                self.assertIn(f"error: {tool} is not installed or not on PATH.", p.stderr)
                self.assertIn(how[os.name == "nt"], p.stderr)
                for other in install:
                    self.assertEqual(f"--provider {other}" in p.stderr, other != tool, p.stderr)
        self.no_run(self.start("s", "r", "--detach", "--provider", "claude", expect=None))
        self.start("s", "used")
        p = self.start("s", "used", "--provider", "claude", expect=2)
        self.assertIn("run used already exists", p.stderr)

    def test_start_names_the_missing_command_of_an_agent(self):
        self.flow("s", f'flow = "s"\n[[steps]]\nid = "l"\n[[steps.loop]]\nid = "a"\n{AGENT}\n[steps.check]\ncommand = ["{self.ok}"]\n')
        for program, problem in (("no-such-agent", "is not installed or not on PATH"), ((self.home / "gone" / "agent").as_posix(), "does not exist")):
            with self.subTest(program):
                p = self.start("s", "r", expect=None, env={"FLOW_AGENT_COMMAND": json.dumps([program])})
                self.no_run(p)
                self.assertIn(f"error: {program} {problem}. Install it, or correct the command of agent worker.", p.stderr)
                self.assertIn("--provider claude or --provider codex or --provider copilot", p.stderr)

    def test_a_file_that_is_no_program_is_not_called_missing(self):
        self.flow("s", f'flow = "s"\n[[steps]]\nid = "a"\n{AGENT}\n')
        (self.home / "notes").write_text("no program", encoding="utf-8")
        self.start("s", "r", expect=1, env={"FLOW_AGENT_COMMAND": json.dumps([(self.home / "notes").as_posix()])})
        why = self.final("r")["by"]["a"]["reason"]
        self.assertNotIn("does not exist", why)
        self.assertNotIn("not installed", why)

    def test_a_later_agent_fails_with_the_same_message(self):
        """A step before it may install the program, so start does not refuse the run."""
        self.flow("s", f"""
            flow = "s"
            [[steps]]
            id = "a"
            [steps.run]
            command = ["{self.ok}"]
            [[steps]]
            id = "b"
            after = ["a"]
            {AGENT}
        """)
        self.start("s", "r", "--provider", "codex", expect=1)
        self.assertEqual(self.final("r")["by"]["a"]["status"], "passed")
        why = self.failed("r", "b")
        self.assertTrue(why.startswith("codex is not installed or not on PATH. Have another tool? Add --provider claude or --provider copilot."), why)

    def test_an_agent_that_an_earlier_step_installs_or_that_is_not_needed(self):
        nt = os.name == "nt"
        tool = self.home / "bin" / ("late.cmd" if nt else "late")
        text = f'@"{PY}" -X utf8 -I "{FAKE}" %*\r\n' if nt else f'#!/bin/sh\nexec "{PY}" -X utf8 -I "{FAKE}" "$@"\n'
        put = self.pyscript("put", f"""
            from pathlib import Path
            p = Path({str(tool)!r})
            p.parent.mkdir()
            p.write_bytes({text.encode()!r})
            p.chmod(0o755)
        """)
        env = {"FLOW_AGENT_COMMAND": json.dumps([tool.as_posix()])}
        self.flow("s", f"""
            flow = "s"
            [[steps]]
            id = "never"
            when = "a == b"
            {AGENT}
            [[steps]]
            id = "put"
            [steps.run]
            command = ["{put}"]
            [[steps]]
            id = "b"
            after = ["put"]
            {AGENT}
        """)
        self.start("s", "r", env=env)
        d = self.final("r")
        self.assertEqual({k: v["status"] for k, v in d["by"].items()}, {"never": "not_needed", "put": "passed", "b": "passed"})

    def test_a_missing_reviewer_and_a_missing_decision_model(self):
        self.flow("s", f"""
            flow = "s"
            [[steps]]
            id = "a"
            [steps.run]
            command = ["{self.ok}"]
            [steps.check]
            agent = "checker"
            prompt = "ok?"
            provider = "claude"
        """)
        self.start("s", "r", expect=1, env={"FLOW_PROVIDER": None})
        self.assertTrue(self.failed("r", "a").startswith("claude is not installed or not on PATH. Have another tool? Add --provider codex"))
        self.flow("d", """
            flow = "d"
            [[steps]]
            id = "a"
            [steps.decide]
            question = "ok?"
            text = "yes"
        """)
        self.start("d", "r2", expect=1)
        why = self.failed("r2", "a")
        self.assertTrue(why.startswith("copilot is not installed or not on PATH."), why)
        self.assertIn("agents.toml [decisions]", why)
        self.assertNotIn("--provider", why, "--provider does not change who answers questions")

    def test_a_missing_program_of_a_command_step_or_check(self):
        gone = (self.home / "gone" / "tool").as_posix()
        for i, (run, check, bad) in enumerate((("no-such-tool", self.ok, "no-such-tool is not installed or not on PATH"),
                                               (gone, self.ok, f"{gone} does not exist"),
                                               (self.ok, "no-such-tool", "no-such-tool is not installed or not on PATH"))):
            with self.subTest(run=run, check=check):
                self.flow("s", f"""
                    flow = "s"
                    [[steps]]
                    id = "a"
                    [steps.run]
                    command = ["{run}"]
                    [steps.check]
                    command = ["{check}"]
                """)
                self.start("s", f"r{i}", expect=1)
                self.assertEqual(self.failed(f"r{i}", "a"), f"{bad}. Install it, or correct the command")


# ===================================================================== agent checks
class AgentChecks(Base):
    def test_author_sees_the_criteria_and_reviewer_sees_the_task(self):
        chk = self.pyscript("ok", "print('ok')")
        self.flow("rv", f"""
            flow = "rv"
            [[steps]]
            id = "a"
            agent = "worker"
            prompt = "TASK-TEXT"
            [steps.check]
            command = ["{chk}"]
            agent = "checker"
            prompt = "CRITERIA-TEXT"
            max_attempts = 2
        """)
        self.plan({"a.check": [{"outcome": "fail hard SECRET-VERDICT"}, {}]})
        p = self.start("rv", "r")
        a1, a2 = self.calls("a")
        r1, r2 = self.calls("a.check")
        self.assertIn("## How this step is accepted", a1["prompt"])
        self.assertIn(Path(chk).name, a1["prompt"])
        self.assertIn("CRITERIA-TEXT", a1["prompt"])
        self.assertIn("SECRET-VERDICT", a2["prompt"])
        for r in (r1, r2):
            self.assertIn("ROLE-MARKER-checker", r["prompt"])
            self.assertIn("TASK-TEXT", r["prompt"])
            self.assertIn("CRITERIA-TEXT", r["prompt"])
            self.assertNotIn("SECRET-VERDICT", r["prompt"], "a review never sees an earlier verdict")
        self.assertIn("check=ok.py + agent:checker (x2)", self.cli("show", "rv").stdout, p.out)


# ===================================================================== groups
class Groups(Base):
    def group_flow(self):
        mark = self.pyscript("mark", """
            import os, sys
            open(os.path.join(os.environ["RUN_DIR"], "cleanup.txt"), "a").write("ran\\n")
        """)
        self.flow("sc", f"""
            flow = "sc"
            [[steps]]
            id = "first"
            agent = "worker"
            group = "s"
            on_fail = "stop_group"
            [[steps]]
            id = "second"
            after = ["first"]
            agent = "worker"
            group = "s"
            [[steps]]
            id = "report"
            finally = "s"
            [steps.run]
            command = ["{mark}"]
        """)

    def test_group_passes_and_cleanup_runs(self):
        self.group_flow()
        self.start("sc", "r")
        by = self.final("r")["by"]
        self.assertEqual({k: v["status"] for k, v in by.items()}, dict.fromkeys(["first", "second", "report"], "passed"))
        self.assertEqual((self.runs / "r" / "cleanup.txt").read_text().split(), ["ran"])

    def test_stop_group_skips_members_and_cleanup_still_runs(self):
        self.group_flow()
        self.plan({"first": {"outcome": "fail bad"}})
        self.start("sc", "r", expect=1)
        by = self.final("r")["by"]
        self.assertEqual(by["first"]["status"], "failed")
        self.assertEqual(by["second"]["status"], "skipped")
        self.assertEqual(by["report"]["status"], "passed")
        self.assertEqual(self.calls("second"), [])
        self.assertEqual((self.runs / "r" / "cleanup.txt").read_text().split(), ["ran"])

    def test_stop_group_skips_unstarted_independent_member(self):
        # 'other' does not need 'first' but is only startable after 'gate', which is slower than
        # first's failure: it must be skipped, not run.
        self.flow("sc", """
            flow = "sc"
            [[steps]]
            id = "gate"
            agent = "worker"
            [[steps]]
            id = "first"
            agent = "worker"
            group = "s"
            on_fail = "stop_group"
            [[steps]]
            id = "other"
            after = ["gate"]
            agent = "worker"
            group = "s"
        """)
        self.plan({"first": {"outcome": "fail bad"}, "gate": {"sleep": 2}})
        self.start("sc", "r", expect=1)
        by = self.final("r")["by"]
        self.assertEqual((by["other"]["status"], by["gate"]["status"]), ("skipped", "passed"))
        self.assertEqual(self.calls("other"), [])


# ===================================================================== for_each_manifests
class ForEach(Base):
    def for_each_setup(self, items, *, on_item_fail="continue", parallel=2, max_items=10, verify=False,
                    items_key=True):
        ex = self.pyscript("item", """
            import sys
            slug = sys.argv[1]
            print("item " + slug)
            sys.exit(3 if slug.startswith("bad") else 0)
        """)
        self.flow("item", f"""
            flow = "item"
            [vars.slug]
            required = true
            [[steps]]
            id = "work"
            [steps.run]
            command = ["{ex}", "{{{{slug}}}}"]
        """)
        data = {"items": items} if items_key else items
        (self.home / "items.json").write_text(json.dumps(data), encoding="utf-8")
        self.flow("batch", f"""
            flow = "batch"
            [[steps]]
            id = "fan"
            [steps.for_each]
            flow = "item"
            items = "{{{{home}}}}/items.json"
            {'items_key = "items"' if items_key else ''}
            item_vars = {{ slug = "{{slug}}" }}
            max_items = {max_items}
            parallel = {parallel}
            on_item_fail = "{on_item_fail}"
            {'verify = "{{home}}/items.sha256"' if verify else ''}
        """)

    def test_for_each_runs_one_child_per_item(self):
        self.for_each_setup([{"slug": "one"}, {"slug": "two"}, {"slug": "three"}])
        self.start("batch", "b")
        self.assertEqual(self.final("b")["by"]["fan"]["status"], "passed")
        for i in (1, 2, 3):
            self.assertEqual(self.final(f"b.{i}")["status"], "passed")
        out = self.cli("status", "b").stdout
        for i in (1, 2, 3):
            self.assertRegex(out, rf"item {i}: b\.{i}\s+passed")
        snap = json.loads((self.runs / "b.2" / "vars.json").read_text(encoding="utf-8"))
        self.assertEqual(snap, {"slug": "two"})

    def test_plain_list_without_items_key(self):
        self.for_each_setup([{"slug": "one"}], items_key=False)
        self.start("batch", "b")
        self.assertEqual(self.final("b.1")["status"], "passed")

    def test_continue_on_item_fail_soft_fails(self):
        self.for_each_setup([{"slug": "ok-1"}, {"slug": "bad-2"}, {"slug": "ok-3"}])
        self.start("batch", "b")
        self.assertEqual(self.final("b")["by"]["fan"]["status"], "soft_failed")
        self.assertEqual([self.final(f"b.{i}")["status"] for i in (1, 2, 3)], ["passed", "failed", "passed"])

    def test_all_items_failing_fails_the_for_each(self):
        self.for_each_setup([{"slug": "bad-1"}, {"slug": "bad-2"}])
        self.start("batch", "b", expect=1)
        self.assertEqual(self.final("b")["by"]["fan"]["status"], "failed")

    def test_abort_on_item_fail_skips_the_rest(self):
        self.for_each_setup([{"slug": "bad-1"}, {"slug": "ok-2"}, {"slug": "ok-3"}], on_item_fail="stop", parallel=1)
        self.start("batch", "b", expect=1)
        self.assertEqual(self.final("b")["by"]["fan"]["status"], "failed")
        self.assertEqual(self.final("b.1")["status"], "failed")
        for i in (2, 3):
            self.assertEqual(self.status(f"b.{i}")[0], "skipped")
        self.assertIn("1/3 item(s) failed: ['b.1']; 2 not started", self.final("b")["reason"])
        for i in (2, 3):
            self.assertFalse((self.runs / f"b.{i}" / "flow_status.json").exists())

    def test_max_items_exceeded_starts_nothing(self):
        self.for_each_setup([{"slug": f"s{i}"} for i in range(3)], max_items=2)
        self.start("batch", "b", expect=1)
        self.assertEqual(self.final("b")["by"]["fan"]["status"], "failed")
        self.assertFalse((self.runs / "b.1").exists())

    def test_verify_stamp(self):
        import hashlib
        self.for_each_setup([{"slug": "one"}], verify=True)
        raw = (self.home / "items.json").read_bytes()
        (self.home / "items.sha256").write_text("0" * 64 + "\n", encoding="utf-8")
        self.start("batch", "bad", expect=1)
        self.assertEqual(self.final("bad")["by"]["fan"]["status"], "failed")
        self.assertFalse((self.runs / "bad.1").exists(), "nothing starts on a stamp mismatch")
        (self.home / "items.sha256").write_text(hashlib.sha256(raw).hexdigest() + "  items.json\n", encoding="utf-8")
        self.start("batch", "good")
        self.assertEqual(self.final("good.1")["status"], "passed")

    def test_missing_verify_stamp_fails(self):
        self.for_each_setup([{"slug": "one"}], verify=True)
        self.start("batch", "b", expect=1)
        self.assertFalse((self.runs / "b.1").exists())

    def test_resume_of_a_for_each_child_is_refused(self):
        self.for_each_setup([{"slug": "one"}])
        self.start("batch", "b")
        p = self.cli("resume", "b.1")
        self.assertEqual(p.returncode, 2, p.out)
        self.assertIn("b", p.stderr)

    def test_for_each_children_not_listed_as_top_level_runs(self):
        self.for_each_setup([{"slug": "one"}])
        self.start("batch", "b")
        ids = [l.split()[0] for l in self.cli("status").stdout.splitlines() if l.strip()]
        self.assertEqual(ids, ["b"])


# ===================================================================== status / events
class StatusEvents(Base):
    def test_status_list_and_events(self):
        self.flow("s", f"""
            flow = "s"
            [[steps]]
            id = "a"
            {AGENT}
        """)
        self.start("s", "r-one")
        self.plan({"a": {"outcome": "fail no"}})
        self.start("s", "r-two", expect=1)
        lines = self.cli("status").stdout.splitlines()
        rows = {l.split()[0]: l.split()[1] for l in lines if l.strip()}
        self.assertEqual(rows, {"r-one": "passed", "r-two": "failed"})
        self.assertEqual(lines[0].split()[0], "r-two", "most recent first")
        ev = self.cli("events", "r-one")
        self.assertEqual(ev.returncode, 0)
        kinds = [l.split()[2] for l in ev.stdout.splitlines() if len(l.split()) >= 3]
        for k in ("created", "attempt", "passed", "finished"):
            self.assertIn(k, kinds)
        self.assertLess(kinds.index("created"), kinds.index("finished"))
        self.assertTrue(any(l.split()[1] == "a" for l in ev.stdout.splitlines() if len(l.split()) > 2))
        n2 = self.cli("events", "r-one", "--n", "2").stdout.splitlines()
        self.assertEqual(len([l for l in n2 if l.strip()]), 2)
        self.assertIn("finished", n2[-1], "--n keeps the most recent events")

    def test_status_unknown_run(self):
        p = self.cli("status", "nope")
        self.assertNotEqual(p.returncode, 0)
        self.assertNotEqual(self.cli("abort", "nope").returncode, 0)
        self.assertNotEqual(self.cli("resume", "nope").returncode, 0)


# ===================================================================== abort / resume
class AbortResume(Base):
    @unittest.skipIf(os.name == "nt", "POSIX signals")
    def test_signal_aborts_runs_cleanup_and_force_resume(self):
        for sig in (signal.SIGINT, signal.SIGTERM):
            with self.subTest(sig=sig.name):
                rid = f"sig-{sig.name.lower()}"
                self.flow("sg", """
                    flow = "sg"
                    [[steps]]
                    id = "a"
                    [steps.run]
                    command = ["sh", "-c", "test -e $RUN_DIR/started && exit 0; sleep 300 & echo $! > $RUN_DIR/child; touch $RUN_DIR/started; wait"]
                    [[steps]]
                    id = "clean"
                    after = ["a"]
                    finally = true
                    [steps.run]
                    command = ["sh", "-c", "sleep 0.5; echo ran >> $RUN_DIR/clean.txt"]
                """)
                run = self.runs / rid
                p = subprocess.Popen(CMD + ["start", "sg", "--run-id", rid], env=self.env, stdout=subprocess.PIPE,
                                     stderr=subprocess.STDOUT, text=True)
                try:
                    end = time.time() + 20
                    while not (run / "started").exists() and time.time() < end:
                        time.sleep(0.05)
                    self.assertTrue((run / "started").exists(), "the step started")
                    p.send_signal(sig)
                    out, _ = p.communicate(timeout=20)
                finally:
                    p.kill()
                    p.wait()
                self.assertEqual(p.returncode, 1, out)
                self.assertIn(f"{rid}: aborted", out)
                child = int((run / "child").read_text())
                time.sleep(0.3)
                state = subprocess.run(["ps", "-o", "stat=", "-p", str(child)], capture_output=True, text=True).stdout.strip()
                self.assertTrue(state == "" or state.startswith("Z"), f"grandchild still alive: {state}")
                self.assertEqual((run / "clean.txt").read_text().split(), ["ran"], "cleanup finishes after the signal")
                self.assertEqual(self.cli("resume", rid).returncode, 3)
                r = self.cli("resume", rid, "--force")
                self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_abort_kills_agent_cleanup_runs_and_force_resume(self):
        mark = self.pyscript("mark", """
            import os
            open(os.path.join(os.environ["RUN_DIR"], "cleanup.txt"), "a").write("ran\\n")
        """)
        self.flow("ab", f"""
            flow = "ab"
            [[steps]]
            id = "slow"
            {AGENT}
            [[steps]]
            id = "after"
            after = ["slow"]
            {AGENT}
            [[steps]]
            id = "cleanup"
            after = ["after"]
            finally = true
            [steps.run]
            command = ["{mark}"]
        """)
        self.plan({"slow": [{"sleep": 60, "write": {"late.txt": "x"}}, {"outcome": "pass"}]})
        p = self.start("ab", "r", "--detach")
        self.detached_pid(p)
        self.wait_for(lambda: self.calls("slow"), 30, "slow agent started")
        busy = self.cli("resume", "r")
        self.assertEqual(busy.returncode, 4, busy.out)
        t0 = time.time()
        a = self.cli("abort", "r")
        self.assertEqual(a.returncode, 0, a.out)
        self.assertEqual(self.wait_run("r", timeout=30), "aborted")
        self.assertLess(time.time() - t0, 30)
        time.sleep(0.5)
        self.assertFalse((self.runs / "r" / "late.txt").exists(), "the aborted agent was killed")
        by = self.final("r")["by"]
        self.assertEqual((by["slow"]["status"], by["after"]["status"]), ("skipped", "skipped"))
        self.assertEqual((self.runs / "r" / "cleanup.txt").read_text().split(), ["ran"], "cleanup runs on abort")
        self.assertEqual(self.calls("after"), [])
        p = self.cli("resume", "r")
        self.assertEqual(p.returncode, 3, p.out)
        p = self.cli("resume", "r", "--force")
        self.assertEqual(p.returncode, 0, p.out)
        d = self.final("r")
        self.assertEqual(d["status"], "passed")
        self.assertEqual(len(self.calls("slow")), 2)
        self.assertEqual(len(self.calls("after")), 1)
        self.assertEqual((self.runs / "r" / "cleanup.txt").read_text().split(), ["ran", "ran"],
                         "a cleanup that ran during the abort runs again on forced resume")

    def test_abort_pending_run_then_resume_requires_force(self):
        self.flow("s", f"""
            flow = "s"
            [[steps]]
            id = "a"
            {AGENT}
        """)
        self.plan({"a": [{"sleep": 60}, {}]})
        p = self.start("s", "r", "--detach")
        self.detached_pid(p)
        self.wait_for(lambda: self.calls("a"), 30, "agent started")
        self.assertEqual(self.cli("abort", "r").returncode, 0)
        self.assertEqual(self.wait_run("r", timeout=30), "aborted")
        self.assertEqual(self.cli("resume", "r", "--detach").returncode, 3)

    def test_resume_after_killed_runner(self):
        self.flow("rs", f"""
            flow = "rs"
            [[steps]]
            id = "first"
            {AGENT}
            [[steps]]
            id = "second"
            after = ["first"]
            title = "ORIGINAL-TEXT"
            {AGENT}
        """)
        self.plan({"second": [{"sleep": 60}, {"outcome": "pass"}]})
        p = self.start("rs", "r", "--detach")
        pid = self.detached_pid(p)
        self.wait_for(lambda: self.calls("second"), 30, "second step started")
        crash(pid)
        time.sleep(1.0)
        st, steps = self.status("r")
        self.assertEqual(st, "running", "a killed runner leaves the run running")
        self.assertEqual(steps["first"][0], "passed")
        # the flow is snapshotted at start: editing it must not change the resumed step
        self.flow("rs", (self.flows / "rs.toml").read_text(encoding="utf-8").replace("ORIGINAL-TEXT", "EDITED-TEXT"))
        p = self.cli("resume", "r")
        self.assertEqual(p.returncode, 0, p.out)
        self.assertEqual(len(self.calls("first")), 1, "passed steps never re-run")
        c = self.calls("second")
        self.assertEqual(len(c), 2, "the interrupted step re-runs")
        self.assertIn("ORIGINAL-TEXT", c[1]["prompt"])
        self.assertNotIn("EDITED-TEXT", c[1]["prompt"])
        self.assertEqual(self.final("r")["status"], "passed")

    def test_resume_never_runs_beside_a_leftover(self):
        """The first try of each step would write "first" after 10 s. The second writes "second" and
        outlasts that moment, so a leftover that is still alive adds its "first"."""
        cmd = self.pyscript("cmd", """
            import os, time
            out = os.path.join(os.environ["RUN_DIR"], "cmd.txt")
            started = out + ".started"
            again = os.path.exists(started)
            open(started, "w").close()
            if again:
                open(out, "a").write("second\\n")
            time.sleep(12 if again else 10)
            if not again:
                open(out, "a").write("first\\n")
        """)
        self.flow("lo", f"""
            flow = "lo"
            [[steps]]
            id = "done"
            {AGENT}
            [[steps]]
            id = "agent"
            after = ["done"]
            {AGENT}
            [[steps]]
            id = "cmd"
            after = ["done"]
            [steps.run]
            command = ["{cmd}"]
            [[steps]]
            id = "batch"
            after = ["done"]
            [steps.for_each]
            flow = "item"
            items = "{self.home.as_posix()}/items.json"
        """)
        self.flow("item", f"""
            flow = "item"
            [[steps]]
            id = "item"
            {AGENT}
        """)
        (self.home / "items.json").write_text("[1]", encoding="utf-8")
        self.plan({step: [{"sleep": 10, "append": {f"{step}.txt": "first\n"}},
                          {"append": {f"{step}.txt": "second\n"}, "sleep_after": 12}] for step in ("agent", "item")})
        run = self.runs / "r"
        pid = self.detached_pid(self.start("lo", "r", "--detach"))
        self.wait_for(lambda: self.calls("agent") and self.calls("item") and (run / "cmd.txt.started").exists(), 30, "all steps started")
        crash(pid)
        p = self.cli("resume", "r")
        self.assertEqual(p.returncode, 0, p.out)
        self.assertEqual(len(self.calls("done")), 1, "finished steps are not repeated")
        for step, d in (("agent", run), ("cmd", run), ("item", self.runs / "r.1")):
            with self.subTest(step=step):
                self.assertEqual((d / f"{step}.txt").read_text(encoding="utf-8").split(), ["second"],
                                 "the leftover of the killed run was alive beside the resumed step")

    def test_resume_ends_what_a_dead_leftover_left_behind(self):
        """The command itself is gone when the run is resumed, but two processes it started are not:
        one in its process group, and one in a session of its own, like the tools of an agent."""
        cmd = self.pyscript("cmd", """
            import os, subprocess, sys, time
            out = os.path.join(os.environ["RUN_DIR"], "out.txt")
            if os.path.exists(out + ".started"):
                open(out, "a").write("second\\n")
                time.sleep(12)
                sys.exit(0)
            code = "import sys, time; time.sleep(10); open(sys.argv[1], 'a').write('first\\\\n')"
            subprocess.Popen([sys.executable, "-c", code, out])
            subprocess.Popen([sys.executable, "-c", code, out], start_new_session=True)
            open(out + ".started", "w").write(str(os.getpid()))
            while not os.path.exists(out + ".leave"):
                time.sleep(0.05)
        """)
        self.flow("gc", f"""
            flow = "gc"
            [[steps]]
            id = "a"
            [steps.run]
            command = ["{cmd}"]
        """)
        run = self.runs / "r"
        pid = self.detached_pid(self.start("gc", "r", "--detach"))
        self.wait_for(lambda: (run / "out.txt.started").exists() and (run / "out.txt.started").read_text(), 30, "the command started")
        crash(pid)
        (run / "out.txt.leave").touch()
        time.sleep(1.0)
        p = self.cli("resume", "r")
        self.assertEqual(p.returncode, 0, p.out)
        self.assertEqual((run / "out.txt").read_text(encoding="utf-8").split(), ["second"])

    def test_resume_ends_a_run_inside_the_step_but_not_a_detached_one(self):
        work = self.pyscript("work", """
            import os, signal, sys, time
            signal.signal(signal.SIGTERM, signal.SIG_IGN)
            out = os.path.join(os.environ["FLOW_HOME"], sys.argv[1])
            open(out + ".started", "w").close()
            time.sleep(10)
            open(out, "w").close()
        """)
        outer = self.pyscript("outer", """
            import os, subprocess, sys, time
            if os.path.exists(os.path.join(os.environ["FLOW_HOME"], "inner.started")):
                time.sleep(12)
                sys.exit(0)
            subprocess.run([os.environ["FLOWRUN"], "start", "work", "--var", "out=free", "--run-id", "free", "--detach"], check=True)
            subprocess.run([os.environ["FLOWRUN"], "start", "work", "--var", "out=inner", "--run-id", "inner"])
        """)
        self.flow("work", f"""
            flow = "work"
            [vars]
            out = ""
            [[steps]]
            id = "w"
            [steps.run]
            command = ["{work}", "{{{{out}}}}"]
        """)
        self.flow("outer", f"""
            flow = "outer"
            [[steps]]
            id = "a"
            [steps.run]
            command = ["{outer}"]
        """)
        pid = self.detached_pid(self.start("outer", "r", "--detach"))
        self.wait_for(lambda: all((self.home / f"{x}.started").exists() for x in ("free", "inner")), 30, "both inner runs started")
        crash(pid)
        p = self.cli("resume", "r")
        self.assertEqual(p.returncode, 0, p.out)
        self.assertFalse((self.home / "inner").exists(), "the run inside the step was alive beside the resumed step")
        if os.name != "nt":  # there, a detached run inside a step ends with the step's Job Object
            self.assertEqual(self.wait_run("free"), "passed")
            self.assertTrue((self.home / "free").exists())

    def test_resume_after_abort_ends_work_in_its_own_session(self):
        """An abort does not reach such work. The resumed step must not run beside it, but what a
        finished step left behind on purpose stays."""
        cmd = self.pyscript("cmd", """
            import os, subprocess, sys, time
            out = os.path.join(os.environ["RUN_DIR"], sys.argv[1])
            if os.path.exists(out + ".started"):
                open(out, "a").write("second\\n")
                time.sleep(12)
                sys.exit(0)
            code = "import sys, time; time.sleep(10); open(sys.argv[1], 'a').write('first\\\\n')"
            p = subprocess.Popen([sys.executable, "-c", code, out], start_new_session=True)
            open(out + ".started", "w").close()
            if sys.argv[1] == "work":
                p.wait()
        """)
        self.flow("ss", f"""
            flow = "ss"
            [[steps]]
            id = "serve"
            [steps.run]
            command = ["{cmd}", "serve"]
            [[steps]]
            id = "work"
            after = ["serve"]
            [steps.run]
            command = ["{cmd}", "work"]
        """)
        run = self.runs / "r"
        self.detached_pid(self.start("ss", "r", "--detach"))
        self.wait_for(lambda: (run / "work.started").exists(), 30, "the second step started")
        self.assertEqual(self.cli("abort", "r").returncode, 0)
        self.assertEqual(self.wait_run("r", timeout=30), "aborted")
        p = self.cli("resume", "r", "--force")
        self.assertEqual(p.returncode, 0, p.out)
        self.assertEqual((run / "work").read_text(encoding="utf-8").split(), ["second"])
        if os.name != "nt":  # there, everything ends with the step's Job Object
            self.assertEqual((run / "serve").read_text(encoding="utf-8").split(), ["first"])

    def test_resume_keeps_a_server_for_the_check_and_ends_it_before_the_step_repeats(self):
        """The command leaves a server in its own session, and flowrun dies during the check. The
        resumed check still needs that server; the second try of the command must not run beside it."""
        serve = self.pyscript("serve", """
            import os, subprocess, sys
            d = os.environ["RUN_DIR"]
            n = len([x for x in os.listdir(d) if x.startswith("beat")]) + 1
            if n == 2:
                size = os.path.getsize(d + "/beat1")
                import time; time.sleep(1)
                open(d + "/second.txt", "w").write("alive" if os.path.getsize(d + "/beat1") > size else "ended")
            code = "import sys, time\\nend = time.time() + 40\\nwhile time.time() < end:\\n  open(sys.argv[1], 'a').write('x'); time.sleep(0.1)"
            subprocess.Popen([sys.executable, "-c", code, d + f"/beat{n}"], start_new_session=True)
            while not os.path.exists(d + f"/beat{n}"):
                pass
        """)
        check = self.pyscript("check", """
            import os, sys, time
            d = os.environ["RUN_DIR"]
            tries = open(d + "/checks.txt", "a+")
            tries.write("x"); tries.flush(); tries.seek(0)
            n = len(tries.read())
            if n == 1:
                time.sleep(60)
            if n == 2:
                size = os.path.getsize(d + "/beat1")
                time.sleep(1)
                open(d + "/first.txt", "w").write("alive" if os.path.getsize(d + "/beat1") > size else "ended")
                sys.exit(1)
        """)
        self.flow("sv", f"""
            flow = "sv"
            [[steps]]
            id = "a"
            [steps.run]
            command = ["{serve}"]
            [steps.check]
            command = ["{check}"]
            max_attempts = 2
        """)
        run = self.runs / "r"
        pid = self.detached_pid(self.start("sv", "r", "--detach"))
        self.wait_for(lambda: (run / "checks.txt").exists() and (run / "checks.txt").stat().st_size, 30, "the check started")
        crash(pid)
        p = self.cli("resume", "r")
        self.assertEqual(p.returncode, 0, p.out)
        if os.name != "nt":  # there, the server ends with the command's Job Object
            self.assertEqual((run / "first.txt").read_text(), "alive", "the check still needs the server")
        self.assertEqual((run / "second.txt").read_text(), "ended", "the command ran beside what its first try left")

    @unittest.skipIf(os.name == "nt", "the step's Job Object ends everything it started")
    def test_resume_from_a_shell_of_the_step_is_refused_and_loses_nothing(self):
        cmd = self.pyscript("cmd", """
            import os, subprocess, sys, time
            d = os.environ["RUN_DIR"]
            if os.path.exists(d + "/started"):
                sys.exit(0)
            code = '''
            import os, subprocess, sys, time
            d = sys.argv[1]
            while not os.path.exists(d + "/go"):
                time.sleep(0.05)
            p = subprocess.run([os.environ["FLOWRUN"], "resume", "r", "--force"], capture_output=True, text=True)
            open(d + "/tmp", "w").write(f"{p.returncode} {p.stderr}")
            os.rename(d + "/tmp", d + "/inside")
            time.sleep(60)
            '''
            import textwrap
            subprocess.Popen([sys.executable, "-c", textwrap.dedent(code), d], start_new_session=True)
            open(d + "/started", "w").close()
            time.sleep(60)
        """)
        self.flow("in", f"""
            flow = "in"
            [[steps]]
            id = "a"
            [steps.run]
            command = ["{cmd}"]
        """)
        run = self.runs / "r"
        self.detached_pid(self.start("in", "r", "--detach"))
        self.wait_for(lambda: (run / "started").exists(), 30, "the step started")
        self.cli("abort", "r")
        self.assertEqual(self.wait_run("r", timeout=30), "aborted")
        (run / "go").touch()
        self.wait_for(lambda: (run / "inside").exists(), 30, "the resume inside the step's shell")
        self.assertRegex((run / "inside").read_text(encoding="utf-8"), "^4 run is busy: .* started by step a ")
        p = self.cli("resume", "r", "--force")
        self.assertEqual(p.returncode, 0, p.out)
        self.assertEqual(self.final("r")["by"]["a"]["status"], "passed")

    def test_a_question_is_not_asked_beside_its_earlier_try(self):
        ask = self.pyscript("ask", """
            import os, subprocess, sys
            out = os.path.join(os.environ["RUN_DIR"], "q.txt")
            if os.path.exists(out + ".started"):
                import time
                open(out, "a").write("second\\n")
                time.sleep(12)
                print('{"value": true, "probability": 1}')
                sys.exit(0)
            code = "import sys, time; time.sleep(10); open(sys.argv[1], 'a').write('first\\\\n')"
            p = subprocess.Popen([sys.executable, "-c", code, out], start_new_session=True)
            open(out + ".started", "w").close()
            p.wait()
        """)
        (self.agents / "agents.toml").write_text(AGENTS_TOML + f'[decisions]\nprovider = "command"\ncommand = ["{ask}"]\n', encoding="utf-8")
        self.flow("qu", f"""
            flow = "qu"
            [[steps]]
            id = "a"
            {AGENT}
            [steps.check]
            question = "Is it good?"
            text = "yes"
        """)
        run = self.runs / "r"
        self.detached_pid(self.start("qu", "r", "--detach"))
        self.wait_for(lambda: (run / "q.txt.started").exists(), 30, "the question was asked")
        self.cli("abort", "r")
        self.assertEqual(self.wait_run("r", timeout=30), "aborted")
        p = self.cli("resume", "r", "--force")
        self.assertEqual(p.returncode, 0, p.out)
        self.assertEqual(len(self.calls("a")), 1, "the finished work is not repeated")
        self.assertEqual((run / "q.txt").read_text(encoding="utf-8").split(), ["second"])

    def test_resumed_loop_ends_old_work_before_the_next_pass(self):
        """Step a passed and left work in its own session. flowrun dies in step b, and after the resume
        the loop's check asks for another pass, which starts a again."""
        once = self.pyscript("once", """
            import os, subprocess, sys, time
            f = os.path.join(os.environ["RUN_DIR"], sys.argv[1])
            again = os.path.exists(f + ".started")
            open(f + ".started", "w").close()
            if sys.argv[1] == "a" and again:
                open(f, "a").write("second\\n")
                time.sleep(12)
            elif sys.argv[1] == "a":
                code = "import sys, time; time.sleep(10); open(sys.argv[1], 'a').write('first\\\\n')"
                subprocess.Popen([sys.executable, "-c", code, f], start_new_session=True)
            elif sys.argv[1] == "b" and not again:
                time.sleep(60)
            elif sys.argv[1] == "check" and not again:
                sys.exit(1)
        """)
        self.flow("lp", f"""
            flow = "lp"
            [[steps]]
            id = "loop"
            [steps.check]
            command = ["{once}", "check"]
            max_attempts = 2
            [[steps.loop]]
            id = "a"
            [steps.loop.run]
            command = ["{once}", "a"]
            [[steps.loop]]
            id = "b"
            after = ["a"]
            [steps.loop.run]
            command = ["{once}", "b"]
        """)
        run = self.runs / "r"
        pid = self.detached_pid(self.start("lp", "r", "--detach"))
        self.wait_for(lambda: (run / "b.started").exists(), 30, "step b started")
        crash(pid)
        p = self.cli("resume", "r")
        self.assertEqual(p.returncode, 0, p.out)
        self.assertEqual((run / "a").read_text(encoding="utf-8").split(), ["second"])

    def test_resume_of_finished_run_reruns_nothing(self):
        self.flow("s", f"""
            flow = "s"
            [[steps]]
            id = "a"
            {AGENT}
        """)
        self.start("s", "r")
        self.assertEqual(self.cli("resume", "r").returncode, 0)
        self.assertEqual(len(self.calls("a")), 1)

    def test_detached_resume(self):
        self.flow("s", f"""
            flow = "s"
            [[steps]]
            id = "a"
            {AGENT}
            [steps.retry]
            max_attempts = 1
        """)
        self.plan({"a": [{"outcome": "retry x"}, {"outcome": "pass"}]})
        self.start("s", "r", expect=1)
        p = self.cli("resume", "r", "--detach")
        self.assertEqual(p.returncode, 0, p.out)
        self.detached_pid(p)
        self.assertEqual(self.wait_run("r", timeout=30), "failed", "a resume does not re-open a finished failure")


# ===================================================================== limits
class RunLimits(Base):
    def fake_claude(self) -> dict:
        """Env in which the `claude` CLI on PATH is the fake agent, so calls have a cost."""
        d = self.home / "bin"
        d.mkdir()
        if os.name == "nt":
            (d / "claude.cmd").write_text(f'@"{PY}" -X utf8 -I "{FAKE}" %*\r\n', encoding="utf-8")
        else:
            (d / "claude").write_text(f'#!/bin/sh\nexec "{PY}" -X utf8 -I "{FAKE}" "$@"\n', encoding="utf-8")
            (d / "claude").chmod(0o755)
        return {"FLOW_PROVIDER": "claude", "PATH": f"{d}{os.pathsep}{os.environ['PATH']}"}

    def limited(self, limits: str, tail: str = "") -> None:
        self.flow("lim", f"""
            flow = "lim"
            [limits]
            {limits}
            [[steps]]
            id = "a"
            {AGENT}
            [[steps]]
            id = "b"
            after = ["a"]
            {AGENT}
        """)
        with (self.flows / "lim.toml").open("a", encoding="utf-8") as f:
            f.write(textwrap.dedent(tail))

    def limits_json(self, rid: str) -> dict:
        return json.loads(self.cli("status", rid, "--json").stdout)["limits"]

    def test_bad_limits_exit_2(self):
        for bad, needle in (('time = "soon"', "bad duration"), ("time = 0", "time must be more than 0"),
                            ("cost_usd = -1", "cost_usd must be"), ("cost = 1", "unknown key(s) ['cost']")):
            self.limited(bad)
            for args in (("show", "lim"), ("start", "lim", "--run-id", "bad")):
                p = self.cli(*args)
                self.assertEqual(p.returncode, 2, p.out)
                self.assertIn(needle, p.stderr)
        self.assertFalse((self.runs / "bad").exists())

    def test_cost_limit_status_and_forced_resume(self):
        env = self.fake_claude()
        self.limited("cost_usd = 1.0")
        self.plan({"*": {"cost": 1.25}})
        p = self.cli("show", "lim", env=env)
        self.assertIn("limits: cost $1.00", p.stdout)
        self.assertNotIn("warning", p.out)
        p = self.start("lim", "r", expect=1, env=env)
        self.assertNotIn("warning", p.out)
        d = self.final("r")
        self.assertEqual((d["status"], d["reason"]), ("failed", "limits.cost_usd reached: used $1.25 of $1.00"))
        self.assertEqual(d["by"]["b"]["status"], "skipped")
        s = self.cli("status", "r").stdout
        self.assertIn("limits: cost $1.25 of $1.00", s)
        self.assertEqual(self.limits_json("r")["cost_used_usd"], 1.25)
        # a plain resume says what to do and starts nothing, every time
        for _ in range(2):
            p = self.cli("resume", "r", env=env)
            self.assertEqual(p.returncode, 3, p.out)
            self.assertIn("limits.cost_usd reached: used $1.25 of $1.00", p.stderr)
            self.assertIn("--force", p.stderr)
        self.assertEqual(len(self.calls()), 1)
        p = self.cli("resume", "r", "--force", env=env)
        self.assertEqual(p.returncode, 0, p.out)
        self.assertEqual([c["step"] for c in self.calls()], ["a", "b"])
        self.assertIn("limits: cost $2.50 of $2.25", self.cli("status", "r").stdout)

    def test_cost_limit_without_cost_data_is_not_silent(self):
        self.limited("cost_usd = 1.0")
        want = "limits.cost_usd counts only what Claude reports. No cost is known for: command"
        p = self.cli("show", "lim")
        self.assertEqual(p.returncode, 0, p.out)
        self.assertIn("warning: " + want, p.out)
        self.assertIn("warning: " + want, self.start("lim", "r").stderr)
        s = self.cli("status", "r").stdout
        self.assertIn("limits: cost $0.00 of $1.00 (2 calls without a known cost)", s)
        self.assertIn("warning: " + want, s)
        j = self.limits_json("r")
        self.assertEqual((j["calls_without_cost"], j["no_cost"]), (2, "command"))
        # a reviewer, a question and the flow of a batch count too
        self.limited("cost_usd = 1.0", """
            provider = "claude"
            [steps.check]
            question = "ok?"
            text = "x"
            agent = "checker"
            provider = "codex"
            prompt = "ok?"
            [[steps]]
            id = "batch"
            [steps.for_each]
            flow = "item"
            items = "x.json"
            item_vars = { k = "{k}" }
        """)
        self.flow("item", """
            flow = "item"
            [vars.k]
            required = true
            [[steps]]
            id = "w"
            agent = "worker"
            provider = "copilot"
        """)
        p = self.cli("show", "lim", env={"FLOW_PROVIDER": "", "FLOW_AGENT_COMMAND": None})
        self.assertIn("known for: codex, command, copilot, decision models", p.out)
        # an item flow with a limit of its own warns when it runs
        self.flow("item", """
            flow = "item"
            [limits]
            cost_usd = 1
            [[steps]]
            id = "w"
            agent = "worker"
        """)
        (self.home / "x.json").write_text("[1]", encoding="utf-8")
        self.flow("outer", """
            flow = "outer"
            [[steps]]
            id = "batch"
            [steps.for_each]
            flow = "item"
            items = "{{home}}/x.json"
        """)
        p = self.start("outer", "o")
        self.assertIn("o.1: warning: " + want, p.stdout)
        # without a cost limit there is nothing to warn about
        self.limited('time = "1h"')
        p = self.cli("show", "lim")
        self.assertIn("limits: time 1h", p.stdout)
        self.assertNotIn("warning", p.out)

    def test_time_survives_a_killed_runner(self):
        self.limited('time = "8s"')
        self.plan({"a": [{"sleep": 60}, {}], "b": {"sleep": 60}})
        pid = self.detached_pid(self.start("lim", "r", "--detach"))
        self.wait_for(lambda: self.limits_json("r")["time_used_s"] >= 2, 30, "saved time")
        crash(pid)
        time.sleep(1.0)
        used = self.limits_json("r")["time_used_s"]
        time.sleep(2.0)
        self.assertEqual(self.limits_json("r")["time_used_s"], used, "no runner, no time")
        t0 = time.time()
        p = self.cli("resume", "r")
        ran = time.time() - t0
        self.assertEqual(p.returncode, 1, p.out)
        self.assertLess(ran, 8 - used + 4, "only the rest of the time was left")
        d = self.final("r")
        self.assertEqual((d["by"]["a"]["status"], d["by"]["b"]["status"]), ("passed", "skipped"))
        self.assertRegex(d["reason"], r"^limits\.time reached: used 8(\.\d)?s of 8s$")
        self.assertRegex(self.cli("status", "r").stdout, r"limits: time 8(\.\d)?s of 8s\n")

    def test_status_without_limits_shows_none(self):
        self.flow("s", f"""
            flow = "s"
            [[steps]]
            id = "a"
            {AGENT}
        """)
        self.start("s", "r")
        self.assertNotIn("limits", self.cli("status", "r").stdout)
        self.assertIsNone(self.limits_json("r"))


# ===================================================================== sessions / env / providers / utf-8
class SessionsEnv(Base):
    def test_continuation_group_reuses_session(self):
        self.flow("g", """
            flow = "g"
            [[steps]]
            id = "a"
            agent = "worker"
            thread = "draft"
            [[steps]]
            id = "b"
            after = ["a"]
            agent = "worker"
            thread = "draft"
            [[steps]]
            id = "c"
            after = ["b"]
            agent = "worker"
            [[steps]]
            id = "d"
            after = ["c"]
            agent = "checker"
            thread = "draft"
        """)
        self.start("g", "r")
        a, b, c, d = (self.calls(s)[0] for s in "abcd")
        self.assertTrue(a["session"])
        self.assertEqual(b["session"], a["session"])
        self.assertEqual((a["resume"], b["resume"]), (False, True))
        self.assertIn("ROLE-MARKER-worker", a["prompt"])
        self.assertNotIn("ROLE-MARKER-worker", b["prompt"], "a resumed session gets no repeated role prompt")
        self.assertNotEqual(c["session"], a["session"])
        self.assertFalse(c["resume"])
        self.assertNotEqual(d["session"], a["session"], "a group is per agent")
        self.assertFalse(d["resume"])

    def test_sessions_are_per_run(self):
        self.flow("g", """
            flow = "g"
            [[steps]]
            id = "a"
            agent = "worker"
            thread = "x"
        """)
        self.start("g", "r1")
        self.start("g", "r2")
        s = self.calls("a")
        self.assertNotEqual(s[0]["session"], s[1]["session"])
        self.assertFalse(s[1]["resume"])

    def test_builtin_vars_and_step_env(self):
        dump = self.pyscript("dump", """
            import json, os, sys
            keys = ["FLOW_HOME", "RUN_DIR", "RUN_JSON", "PY", "FLOW_DONE", "FLOWRUN", "FLOW_RUN_ID", "FLOW_STEP"]
            json.dump({"argv": sys.argv[1:], "env": {k: os.environ.get(k) for k in keys}},
                      open(os.path.join(os.environ["RUN_DIR"], "dump.json"), "w"))
        """)
        self.flow("b", f"""
            flow = "b"
            description = "run {{{{run_id}}}}"
            [[steps]]
            id = "x"
            [steps.run]
            command = ["{dump}", "{{{{home}}}}", "{{{{run_dir}}}}", "{{{{py}}}}", "{{{{run_id}}}}"]
            [[steps]]
            id = "ag"
            after = ["x"]
            {AGENT}
        """)
        self.start("b", "bv-1")
        d = json.loads((self.runs / "bv-1" / "dump.json").read_text(encoding="utf-8"))
        home, run_dir, py, rid = d["argv"]
        self.assertEqual(norm(home), norm(self.home))
        self.assertEqual(norm(run_dir), norm(self.runs / "bv-1"))
        self.assertTrue(Path(py).is_file(), py)
        self.assertEqual(rid, "bv-1")
        e = d["env"]
        self.assertEqual(norm(e["FLOW_HOME"]), norm(self.home))
        self.assertEqual(norm(e["RUN_DIR"]), norm(self.runs / "bv-1"))
        self.assertEqual(norm(e["RUN_JSON"]), norm(self.runs / "bv-1" / "run.json"))
        self.assertTrue(Path(e["PY"]).is_file())
        self.assertTrue(Path(e["FLOW_DONE"]).is_file())
        self.assertTrue(Path(e["FLOWRUN"]).is_file(), "exec steps get $FLOWRUN")
        self.assertEqual((e["FLOW_RUN_ID"], e["FLOW_STEP"]), ("bv-1", "x"))
        ae = self.calls("ag")[0]["env"]
        self.assertEqual(norm(ae["RUN_DIR"]), norm(self.runs / "bv-1"))
        self.assertEqual((ae["FLOW_RUN_ID"], ae["FLOW_STEP"]), ("bv-1", "ag"))
        self.assertTrue(ae["FLOW_OUTCOME"], "agents get FLOW_OUTCOME")
        self.assertTrue(all(ae[k] for k in ("FLOW_HOME", "RUN_JSON", "PY", "FLOW_DONE")))
        self.assertTrue(Path(ae["FLOW_DONE"]).is_file())
        self.assertTrue(Path(ae["FLOWRUN"]).is_file(), "agents get $FLOWRUN")

    def test_inherited_flow_outcome_does_not_leak_into_exec(self):
        dump = self.pyscript("dump", """
            import json, os
            json.dump({"o": os.environ.get("FLOW_OUTCOME"), "g": os.environ.get("FLOW_ITERATION")},
                      open(os.path.join(os.environ["RUN_DIR"], "dump.json"), "w"))
        """)
        self.flow("b", f"""
            flow = "b"
            [[steps]]
            id = "x"
            [steps.run]
            command = ["{dump}"]
        """)
        self.start("b", "r", env={"FLOW_OUTCOME": str(self.home / "stolen.json"), "FLOW_ITERATION": "9"})
        d = json.loads((self.runs / "r" / "dump.json").read_text(encoding="utf-8"))
        self.assertEqual((d["o"], d["g"]), (None, None))

    def test_provider_switching_codex_and_copilot(self):
        self.flow("s", f"""
            flow = "s"
            [[steps]]
            id = "a"
            {AGENT}
        """)
        for prov in ("claude", "codex", "copilot", "command"):
            p = self.cli("show", "s", "--provider", prov)
            self.assertEqual(p.returncode, 0, f"{prov}: {p.out}")
            p = self.cli("show", "s", env={"FLOW_PROVIDER": prov})
            self.assertEqual(p.returncode, 0, f"env {prov}: {p.out}")
        # a thread stays on one CLI, whoever names it
        self.flow("th", """
            flow = "th"
            [[steps]]
            id = "a"
            agent = "worker"
            thread = "t"
            [[steps]]
            id = "b"
            after = ["a"]
            agent = "worker"
            thread = "t"
            provider = "codex"
        """)
        p = self.cli("show", "th", env={"FLOW_PROVIDER": ""})
        self.assertEqual(p.returncode, 2, p.out)
        self.assertIn("a conversation cannot move to another CLI", p.stderr)
        self.assertEqual(self.cli("show", "th", "--provider", "codex").returncode, 0)
        # flowrun.toml provider key works and invalid provider fails exit 2
        (self.home / "flowrun.toml").write_text('provider = "codex"\n', encoding="utf-8")
        p = self.cli("show", "s")
        self.assertEqual(p.returncode, 0, p.out)
        (self.home / "flowrun.toml").write_text('provider = "bogus"\n', encoding="utf-8")
        p = self.cli("show", "s")
        self.assertEqual(p.returncode, 2, p.out)
        self.assertIn("provider must be one of", p.stderr)
        (self.home / "flowrun.toml").unlink()

    def test_init_status_json_timings_logs_and_decoupled_status(self):
        # 1. flowrun init scaffolds a working workspace
        init_dir = self.home / "scaffolded"
        p = self.cli("init", str(init_dir))
        self.assertEqual(p.returncode, 0, p.out)
        self.assertTrue((init_dir / "flows" / "hello.toml").is_file())
        self.assertTrue((init_dir / "agents" / "agents.toml").is_file())
        p2 = self.cli("show", "hello", env={"FLOW_HOME": str(init_dir), "FLOW_FLOWS_DIR": None, "FLOW_AGENTS_DIR": None, "FLOW_RUNS_ROOT": None})
        self.assertEqual(p2.returncode, 0, p2.out)

        # 2. status --json, status --timings, and logs work (even if agents.toml is missing!)
        self.flow("s", f'flow = "s"\n[[steps]]\nid = "a"\n{AGENT}\n')
        self.start("s", "st-run")
        pj = self.cli("status", "st-run", "--json")
        self.assertEqual(pj.returncode, 0, pj.out)
        data = json.loads(pj.stdout)
        self.assertEqual((data["id"], data["status"]), ("st-run", "passed"))
        self.assertEqual(len(data["steps"]), 1)
        self.assertIsNotNone(data["steps"][0]["duration_s"])
        pt = self.cli("status", "st-run", "--timings")
        self.assertEqual(pt.returncode, 0, pt.out)
        self.assertIn("elapsed=", pt.stdout)
        pl = self.cli("logs", "st-run", "a")
        self.assertEqual(pl.returncode, 0, pl.out)
        self.assertIn("a.1.log", pl.stdout)

        # 3. status / events / abort work when agents.toml is missing
        ag = self.home / "agents" / "agents.toml"
        saved = ag.read_text(encoding="utf-8")
        try:
            ag.unlink()
            self.assertEqual(self.cli("status", "st-run").returncode, 0)
            self.assertEqual(self.cli("events", "st-run").returncode, 0)
        finally:
            ag.write_text(saved, encoding="utf-8")

    def test_utf8_in_prompts_and_output(self):
        echo = self.pyscript("echo", """
            import sys
            sys.stdout.reconfigure(encoding="utf-8")
            print("exec says " + sys.argv[1])
        """)
        self.flow("u", f"""
            flow = "u"
            description = "Unicode {{{{greet}}}}"
            [vars]
            greet = "x"
            [[steps]]
            id = "a"
            title = "Title {{{{greet}}}}"
            prompt = "Say {{{{greet}}}} ✓"
            {AGENT}
            [[steps]]
            id = "e"
            after = ["a"]
            [steps.run]
            command = ["{echo}", "{{{{greet}}}}"]
        """)
        sh = self.cli("show", "u", "--var", f"greet={UNI}")
        self.assertEqual(sh.returncode, 0, sh.out)
        self.assertIn(UNI, sh.stdout)
        self.plan({"a": {"write": {"out.md": UNI}}})
        self.start("u", "r", "--var", f"greet={UNI}")
        pr = self.calls("a")[0]["prompt"]
        self.assertIn(f"Say {UNI} ✓", pr)
        self.assertEqual((self.runs / "r" / "out.md").read_text(encoding="utf-8"), UNI)
        self.assertEqual(json.loads((self.runs / "r" / "vars.json").read_text(encoding="utf-8")), {"greet": UNI})
        ev = self.cli("events", "r", "--n", "200")
        self.assertEqual(ev.returncode, 0, ev.out)
        # event details may be JSON with \u escapes (Python) or raw UTF-8; either must decode to UNI
        esc = json.dumps(UNI)[1:-1]
        self.assertTrue(UNI in ev.stdout or esc in ev.stdout, "exec output with UTF-8 survives into the event log")
        self.assertEqual(self.cli("status", "r").returncode, 0)


# ===================================================================== flowrun.toml (per-home config)
class HomeConfig(Base):
    def cfg(self, text: str) -> None:
        (self.home / "flowrun.toml").write_text(textwrap.dedent(text), encoding="utf-8")

    def dump_flow(self) -> None:
        dump = self.pyscript("dump", """
            import json, os, sys
            json.dump({"argv": sys.argv[1:], "env": dict(os.environ)},
                      open(os.path.join(os.environ["RUN_DIR"], "dump.json"), "w", encoding="utf-8"))
        """)
        self.flow("d", f"""
            flow = "d"
            description = "notes={{{{notes}}}}"
            [[steps]]
            id = "x"
            [steps.run]
            command = ["{dump}", "{{{{notes}}}}", "{{{{tag}}}}"]
            [[steps]]
            id = "ag"
            after = ["x"]
            {AGENT}
        """)

    def test_vars_env_and_clear_env(self):
        self.cfg("""
            clear_env = ["JOB_RUN_JSON", "JOB_BATCH_JSON"]
            [vars]
            notes = "{{home}}/notes"
            tag = "{{run_id}}@{{run_dir}}"
            [env]
            NOTES = "{{home}}/notes"
            HN = "{{home_native}}"
            PYV = "{{py}}"
            ENABLE_CLAUDEAI_MCP_SERVERS = "false"
        """)
        self.dump_flow()
        sh = self.cli("show", "d")
        self.assertEqual(sh.returncode, 0, sh.out)
        self.assertIn("notes=" + self.home.as_posix() + "/notes", sh.stdout)
        self.start("d", "hc-1", env={"JOB_RUN_JSON": "stale.json", "JOB_BATCH_JSON": "stale2.json", "KEEP_ME": "1"})
        d = json.loads((self.runs / "hc-1" / "dump.json").read_text(encoding="utf-8"))
        self.assertEqual(d["argv"], [self.home.as_posix() + "/notes", "hc-1@" + (self.runs / "hc-1").as_posix()])
        e = d["env"]
        self.assertEqual(e["NOTES"], self.home.as_posix() + "/notes")
        self.assertEqual(e["HN"], str(self.home))
        self.assertEqual(e["PYV"], e["PY"])
        self.assertEqual(e["ENABLE_CLAUDEAI_MCP_SERVERS"], "false")
        self.assertNotIn("JOB_RUN_JSON", e)
        self.assertNotIn("JOB_BATCH_JSON", e)
        self.assertEqual(e.get("KEEP_ME"), "1")
        self.assertEqual(len(self.calls("ag")), 1)  # agents get the same env() (fake agent logs fixed keys only)

    def test_protocol_file_replaces_generic_protocol(self):
        (self.home / "PROTO.md").write_text("## House rules\nPROTO-MARKER only this.\n", encoding="utf-8")
        self.cfg('protocol_file = "PROTO.md"\n')
        self.flow("s", f"""
            flow = "s"
            [[steps]]
            id = "a"
            {AGENT}
        """)
        self.start("s", "pf")
        pr = self.calls("a")[0]["prompt"]
        self.assertIn("PROTO-MARKER only this.", pr)
        self.assertNotIn("How this step works", pr)
        self.assertTrue(pr.index("ROLE-MARKER-worker") < pr.index("PROTO-MARKER"))

    def test_python_from_config_and_flow_python_wins(self):
        self.dump_flow()
        self.cfg(f'python = "{PY}"\n[vars]\nnotes = "{{{{py}}}}"\ntag = "t"\n')
        sh = self.cli("show", "d", env={"FLOW_PYTHON": None})
        self.assertIn("notes=" + PY, sh.stdout)
        self.start("d", "py-1", env={"FLOW_PYTHON": None})
        d = json.loads((self.runs / "py-1" / "dump.json").read_text(encoding="utf-8"))
        self.assertEqual(d["env"]["PY"], PY)
        self.assertEqual(d["argv"][0], PY)
        missing = "C:/no/such/python.exe" if os.name == "nt" else "/no/such/python"
        self.cfg(f'python = "{missing}"\n[vars]\nnotes = "{{{{py}}}}"\ntag = "t"\n')
        sh = self.cli("show", "d", env={"FLOW_PYTHON": None})
        self.assertEqual(sh.returncode, 0, sh.out)
        self.assertIn("notes=" + missing, sh.stdout)
        sh = self.cli("show", "d", env={"FLOW_PYTHON": PY})
        self.assertIn("notes=" + PY, sh.stdout)

    def test_dirs_from_config_relative_to_home_and_env_wins(self):
        alt = self.home / "custom"
        (alt / "flows").mkdir(parents=True)
        shutil.copytree(self.agents, alt / "agents")
        (alt / "flows" / "only.toml").write_text(textwrap.dedent(f"""
            flow = "only"
            description = "from-alt"
            [[steps]]
            id = "a"
            {AGENT}
        """), encoding="utf-8")
        self.cfg('flows_dir = "custom/flows"\nagents_dir = "custom/agents"\nruns_root = "alt-runs"\n')
        no_env = {"FLOW_FLOWS_DIR": None, "FLOW_AGENTS_DIR": None, "FLOW_RUNS_ROOT": None}
        sh = self.cli("show", "only", env=no_env)
        self.assertEqual(sh.returncode, 0, sh.out)
        self.assertIn("from-alt", sh.stdout)
        self.start("only", "dr", env=no_env)
        self.assertTrue((self.home / "alt-runs" / "dr" / "flow_status.json").exists())
        self.assertFalse((self.runs / "dr").exists())
        # the env vars still win over the config
        sh = self.cli("show", "only")
        self.assertEqual(sh.returncode, 2, sh.out)
        self.assertIn("not found", sh.stderr)

    def test_flow_config_overrides_path(self):
        (self.home / "other.toml").write_text('[vars]\nwho = "from-other"\n', encoding="utf-8")
        self.cfg('[vars]\nwho = "from-default"\n')
        self.flow("w", f"""
            flow = "w"
            description = "who={{{{who}}}}"
            [[steps]]
            id = "a"
            {AGENT}
        """)
        self.assertIn("who=from-default", self.cli("show", "w").stdout)
        self.assertIn("who=from-other", self.cli("show", "w", env={"FLOW_CONFIG": str(self.home / "other.toml")}).stdout)
        p = self.cli("show", "w", env={"FLOW_CONFIG": str(self.home / "missing.toml")})
        self.assertEqual(p.returncode, 2, p.out)
        self.assertIn("config error", p.stderr)

    def test_strict_errors_exit_2(self):
        self.flow("s", f"""
            flow = "s"
            [[steps]]
            id = "a"
            {AGENT}
        """)
        cases = [
            ('flow_dir = "x"\n', "unknown key(s) flow_dir"),
            ("python = 3\n", "python must be a string"),
            ('clear_env = "X"\n', "clear_env must be a list"),
            ('[env]\nX = "{{nope}}"\n', "unknown placeholder {{nope}}"),
            ('protocol_file = "missing.md"\n', "protocol_file"),
            ("= broken\n", "invalid TOML"),
        ]
        for text, want in cases:
            self.cfg(text)
            for args in (("show", "s"), ("start", "s", "--run-id", "bad")):
                p = self.cli(*args)
                self.assertEqual(p.returncode, 2, (text, p.out))
                self.assertIn("config error:", p.stderr)
                self.assertIn(want, p.stderr)
        self.assertFalse((self.runs / "bad").exists())

    def test_vars_must_not_shadow_builtins(self):
        self.flow("s", f"""
            flow = "s"
            [[steps]]
            id = "a"
            {AGENT}
        """)
        for name in ("home", "run_dir", "py", "run_id"):
            self.cfg(f'[vars]\n{name} = "x"\n')
            p = self.cli("show", "s")
            self.assertEqual(p.returncode, 2, p.out)
            self.assertIn(f"[vars] {name} shadows a built-in", p.stderr)
        # a flow var that clashes with a config var is a flow error (like a builtin clash)
        self.cfg('[vars]\nnotes = "x"\n')
        self.flow("c", f"""
            flow = "c"
            [vars]
            notes = "y"
            [[steps]]
            id = "a"
            {AGENT}
        """)
        p = self.cli("show", "c")
        self.assertEqual(p.returncode, 2, p.out)
        self.assertIn("clash with builtin vars", p.stderr)


if __name__ == "__main__":
    unittest.main()
