"""Black-box CLI benchmark for any flowrun implementation (FLOWRUN_CMD, a JSON argv list).

  python -X utf8 -I conformance/bench.py [--n 5] [--out bench.json]

Every operation runs through the CLI against a fresh temp FLOW_HOME, FLOW_PROVIDER=command with the
conformance fake agent. Reports the median (and min/max) wall time of N repetitions:

  show_200_steps       `show` of a generated 200-step flow (load + validate + print)
  status_500_runs      `status` (run list) with 500 runs in the DB (runs created via the CLI)
  status_one_run       `status <id>` of a 200-step run
  start_200_exec_chain `start` of 200 exec steps in a needs-chain (sequential); exec = a tiny native
                       command (Windows: cmd.exe /c rem, POSIX: true). Process spawn dominates.
  start_200_exec_par   the same 200 exec steps with no needs (as parallel as the engine allows)
  start_50_agent_steps `start` of 50 agent steps (chain) driven by the fake agent (a Python process
                       per step, so interpreter start-up dominates)
  engine_overhead      per-step engine overhead = (chain wall time - the same command spawned 200
                       times directly by this script) / 200. The flow format has no builtin
                       no-op exec, so this is the closest black-box measure.
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
PY = Path(sys.executable).as_posix()
FAKE = (HERE / "fake_agent.py").as_posix()
NOOP = ["cmd.exe", "/c", "rem"] if os.name == "nt" else ["true"]


def flowrun_cmd() -> list[str]:
    raw = os.environ.get("FLOWRUN_CMD")
    return json.loads(raw) if raw else [(ROOT / "target" / "release" / ("flowrun.exe" if os.name == "nt" else "flowrun")).as_posix()]


CMD = flowrun_cmd()


class Home:
    def __init__(self):
        self.dir = Path(tempfile.mkdtemp(prefix="flowbench-", dir=os.environ.get("TMPDIR"))).resolve()
        (self.dir / "flows").mkdir()
        (self.dir / "agents").mkdir()
        (self.dir / "agents" / "agents.toml").write_text(
            '[default]\nprovider = "command"\nmax_parallel = 4\ntimeout_s = 120\n[agents.worker]\n', encoding="utf-8")
        (self.dir / "agents" / "worker.md").write_text("# worker\n", encoding="utf-8")
        (self.dir / "script.json").write_text("{}", encoding="utf-8")
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("FLOW_", "FAKE_"))}
        self.env.update({"FLOW_HOME": str(self.dir), "FLOW_PROVIDER": "command",
                         "FLOW_AGENT_COMMAND": json.dumps([PY, "-X", "utf8", "-I", FAKE]),
                         "FAKE_SCRIPT": str(self.dir / "script.json"), "FAKE_LOG": str(self.dir / "calls.jsonl"),
                         "PYTHONUTF8": "1"})
        self.n = 0

    def flow(self, name, text):
        (self.dir / "flows" / f"{name}.toml").write_text(text, encoding="utf-8")

    def cli(self, *args, check=True) -> float:
        t0 = time.perf_counter()
        p = subprocess.run([*CMD, *args], cwd=self.dir, env=self.env, capture_output=True, stdin=subprocess.DEVNULL)
        dt = time.perf_counter() - t0
        if check and p.returncode != 0:
            raise RuntimeError(f"{args}: rc={p.returncode}\n{p.stdout.decode(errors='replace')[-2000:]}"
                               f"\n{p.stderr.decode(errors='replace')[-2000:]}")
        return dt

    def rid(self, base):
        self.n += 1
        return f"{base}-{self.n}"

    def close(self):
        shutil.rmtree(self.dir, ignore_errors=True)


def exec_flow(name, n, chain):
    cmd = json.dumps(NOOP)
    out = [f'flow = "{name}"']
    for i in range(n):
        out.append(f'[[steps]]\nid = "s{i}"' + (f'\nafter = ["s{i - 1}"]' if chain and i else "")
                   + f"\n[steps.run]\ncommand = {cmd}\n")
    return "\n".join(out)


def agent_flow(name, n):
    out = [f'flow = "{name}"']
    for i in range(n):
        out.append(f'[[steps]]\nid = "a{i}"' + (f'\nafter = ["a{i - 1}"]' if i else "")
                   + '\nagent = "worker"\nprompt = "step"\n')
    return "\n".join(out)


def stats(xs):
    return {"median_s": round(statistics.median(xs), 4), "min_s": round(min(xs), 4), "max_s": round(max(xs), 4),
            "n": len(xs)}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--n", type=int, default=5, help="repetitions of the quick operations")
    ap.add_argument("--n-slow", type=int, default=3, help="repetitions of the 200-exec / 50-agent starts")
    ap.add_argument("--out")
    a = ap.parse_args()
    res: dict = {"impl": CMD, "platform": sys.platform, "noop_exec": NOOP, "results": {}}
    r = res["results"]
    h = Home()
    try:
        h.flow("big", exec_flow("big", 200, chain=True))
        h.flow("par", exec_flow("par", 200, chain=False))
        h.flow("ag", agent_flow("ag", 50))
        h.flow("tiny", f'flow = "tiny"\n[[steps]]\nid = "x"\n[steps.run]\ncommand = {json.dumps(NOOP)}\n')
        h.cli("show", "big")  # warm-up
        r["cli_startup_show_1_step"] = stats([h.cli("show", "tiny") for _ in range(a.n)])
        r["show_200_steps"] = stats([h.cli("show", "big") for _ in range(a.n)])

        chain = []
        last = None
        for _ in range(a.n_slow):
            last = h.rid("chain")
            chain.append(h.cli("start", "big", "--run-id", last))
        r["start_200_exec_chain"] = stats(chain)
        r["status_one_run_200_steps"] = stats([h.cli("status", last) for _ in range(a.n)])
        r["start_200_exec_par"] = stats([h.cli("start", "par", "--run-id", h.rid("par")) for _ in range(a.n_slow)])
        r["start_50_agent_steps"] = stats([h.cli("start", "ag", "--run-id", h.rid("ag")) for _ in range(a.n_slow)])

        # engine overhead: chain wall time minus spawning the same no-op 200 times directly
        direct = []
        for _ in range(a.n_slow):
            t0 = time.perf_counter()
            for _ in range(200):
                subprocess.run(NOOP, capture_output=True, stdin=subprocess.DEVNULL)
            direct.append(time.perf_counter() - t0)
        d = statistics.median(direct)
        c = statistics.median(chain)
        startup = r["cli_startup_show_1_step"]["median_s"]
        r["engine_overhead"] = {"direct_200_spawns_s": round(d, 4),
                                "per_step_overhead_ms": round((c - d - startup) / 200 * 1000, 3),
                                "note": "(chain median - 200 direct spawns - CLI startup) / 200"}

        # 500 runs in the DB (created through the CLI, 8 at a time), then `status`
        have = h.n
        todo = max(0, 500 - have)
        with ThreadPoolExecutor(8) as pool:
            list(pool.map(lambda i: h.cli("start", "tiny", "--run-id", f"fill-{i}"), range(todo)))
        lines = subprocess.run([*CMD, "status"], cwd=h.dir, env=h.env, capture_output=True).stdout.splitlines()
        r["status_500_runs"] = stats([h.cli("status") for _ in range(a.n)])
        r["status_500_runs"]["runs_in_db"] = have + todo
        r["status_500_runs"]["lines_listed"] = len(lines)
    finally:
        h.close()
    text = json.dumps(res, indent=1)
    print(text)
    if a.out:
        Path(a.out).write_text(text + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
