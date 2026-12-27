"""Fake agent CLI for the flowrun conformance suite (provider = "command").

Contract it relies on (the `command` provider protocol, see README):
  argv = FLOW_AGENT_COMMAND + ["--session", <session id>] (+ ["--resume"] when resuming a
  thread's session); the prompt arrives on stdin; the agent records its outcome with
  "$PY" "$FLOW_DONE" pass | fail transient <r> | fail hard <r>  (or, with "via", the native
  "$FLOWRUN" done ... form).

Behaviour per step comes from the JSON file in $FAKE_SCRIPT:
  {"<step path or last path segment>": [<action call 1>, <action call 2>, ...], "*": <default>}
An action is a dict (the last one repeats when calls run out):
  write / append: {"<path relative to $RUN_DIR, or absolute>": "<content>"}   ({RUN_DIR} {RUN} expanded)
  outcome: "pass" | "fail transient <r>" | "fail hard <r>" | "none"   (default "pass")
  exit: exit code (default 0)          sleep: seconds before acting
  sleep_after: seconds after recording the outcome
  via: "py" (default: "$PY" "$FLOW_DONE" ...) | "flowrun" ("$FLOWRUN" done ..., run directly)
       | "flowrun-bash" (bash -c '"$FLOWRUN" done "$@"', exactly as an agent types it)
  cost: print a Claude result line with this total_cost_usd (for a fake `claude` on PATH)
  barrier + parties (+ barrier_timeout, default 20): wait until N calls reached the barrier;
      not reached -> fail hard "barrier <name> not reached"
Every call is appended to $FAKE_LOG as one JSON line:
  {run, step, n, session, resume, argv, prompt, env: {FLOW_HOME, RUN_DIR, RUN_JSON, PY, FLOW_DONE,
   FLOWRUN, FLOW_RUN_ID, FLOW_STEP, FLOW_OUTCOME}, cwd, ts}
"""
import json
import os
import subprocess
import sys
import time
from pathlib import Path

ENV_KEYS = ("FLOW_HOME", "RUN_DIR", "RUN_JSON", "PY", "FLOW_DONE", "FLOWRUN", "FLOW_RUN_ID", "FLOW_STEP", "FLOW_OUTCOME")


def _lock(p: Path) -> None:
    deadline = time.time() + 30
    while True:
        try:
            os.close(os.open(p, os.O_CREAT | os.O_EXCL | os.O_WRONLY))
            return
        except (FileExistsError, PermissionError):
            if time.time() > deadline:
                raise
            time.sleep(0.02)


def _unlock(p: Path) -> None:
    deadline = time.time() + 5
    while True:
        try:
            p.unlink()
            return
        except FileNotFoundError:
            return
        except PermissionError:
            if time.time() > deadline:
                return
            time.sleep(0.02)
        except OSError:
            return


def _done(*args: str, via: str = "py") -> None:
    if via == "flowrun":
        cmd = [os.environ["FLOWRUN"], "done", *args]
    elif via == "flowrun-bash":
        cmd = [os.environ.get("FAKE_BASH") or "bash", "-c", '"$FLOWRUN" done "$@"', "bash", *args]
    else:
        cmd = [os.environ["PY"], os.environ["FLOW_DONE"], *args]
    subprocess.run(cmd, check=True, capture_output=True)


def main() -> int:
    for s in (sys.stdin, sys.stdout, sys.stderr):
        try:
            s.reconfigure(encoding="utf-8", errors="replace")
        except (AttributeError, ValueError):
            pass
    args = sys.argv[1:]
    session = args[args.index("--session") + 1] if "--session" in args else ""
    resume = "--resume" in args
    prompt = sys.stdin.read()
    step = os.environ.get("FLOW_STEP", "?")
    run = os.environ.get("FLOW_RUN_ID", "")
    run_dir = os.environ["RUN_DIR"]
    script = json.loads(Path(os.environ["FAKE_SCRIPT"]).read_text(encoding="utf-8"))
    log = Path(os.environ["FAKE_LOG"])
    lock = log.with_suffix(".lock")
    _lock(lock)
    try:
        prior = [json.loads(l) for l in log.read_text(encoding="utf-8").splitlines() if l.strip()] if log.exists() else []
        n = sum(1 for p in prior if p["step"] == step and p["run"] == run) + 1
        rec = {"run": run, "step": step, "n": n, "session": session, "resume": resume, "argv": args,
               "prompt": prompt, "env": {k: os.environ.get(k) for k in ENV_KEYS}, "cwd": os.getcwd(),
               "ts": time.time()}
        with log.open("a", encoding="utf-8") as f:
            f.write(json.dumps(rec, ensure_ascii=False) + "\n")
    finally:
        _unlock(lock)
    actions = script.get(step) or script.get(step.split("/")[-1]) or script.get("*") or {}
    if isinstance(actions, dict):
        actions = [actions]
    act = actions[min(n, len(actions)) - 1] if actions else {}
    if act.get("sleep"):
        time.sleep(float(act["sleep"]))
    if act.get("barrier"):
        bdir = log.parent / f"barrier-{act['barrier']}"
        bdir.mkdir(exist_ok=True)
        (bdir / f"{run}-{step}-{n}".replace("/", "_").replace("\\", "_")).write_text("x", encoding="utf-8")
        deadline = time.time() + float(act.get("barrier_timeout", 20))
        while len(list(bdir.iterdir())) < int(act.get("parties", 2)):
            if time.time() > deadline:
                _done("fail", f"barrier {act['barrier']} not reached")
                return 0
            time.sleep(0.05)
    for mode in ("write", "append"):
        for rel, content in (act.get(mode) or {}).items():
            p = Path(rel.replace("{RUN_DIR}", run_dir))
            if not p.is_absolute():
                p = Path(run_dir) / p
            p.parent.mkdir(parents=True, exist_ok=True)
            with p.open("a" if mode == "append" else "w", encoding="utf-8") as fh:
                fh.write(content.replace("{RUN_DIR}", run_dir).replace("{RUN}", run))
    out = act.get("outcome", "pass")
    if out != "none":
        _done(*out.split(), via=act.get("via", "py"))
    if "cost" in act:  # what the claude CLI prints; an empty session_id keeps the one flowrun gave
        print(json.dumps({"type": "result", "session_id": "", "total_cost_usd": act["cost"], "result": "ok"}))
    if act.get("sleep_after"):
        time.sleep(float(act["sleep_after"]))
    return int(act.get("exit", 0))


if __name__ == "__main__":
    sys.exit(main())
