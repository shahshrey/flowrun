"""Fake agent CLI for flowrun tests (provider = "command").

Reads the prompt on stdin. Behaviour per step comes from the JSON file in $FAKE_SCRIPT:
  {"<step path>": [<action for call 1>, <action for call 2>, ...], "*": <default action>}
"<step path>@2" is only for that step in item 2 of a for_each. An action is a dict:
  write:    {"<path relative to $RUN_DIR or absolute>": "<content>"}   ({RUN_DIR} is expanded)
  append:   same, appended
  outcome:  "pass" | "fail transient <r>" | "fail hard <r>" | "none"   (default "pass")
  exit:     process exit code (default 0)
  sleep:    seconds to sleep before acting
  sleep_after: seconds to sleep after recording the outcome (a pass that then times out)
  cost:     print a Claude result line with this total_cost_usd (for a fake `claude` on PATH)
  barrier:  name; with parties = N, wait until N calls reached the same barrier (files next to
            $FAKE_LOG). Not reached within barrier_timeout (default 20s) -> fail hard
            "barrier <name> not reached" (proves steps ran concurrently, deterministically)
  require_feedback: substring that must be in the prompt (else exit 3)
The last action repeats when calls run out. Every call is appended to $FAKE_LOG as JSON:
  {step, session, resume, n, prompt_has_role, prompt_len, feedback}
"""
import json
import os
import subprocess
import sys
import time
from pathlib import Path


def _lock(p: Path) -> Path:
    # Windows: while another agent's unlink of the lock is still pending (its name lingers until
    # the last handle closes, e.g. a virus scanner's), O_EXCL create fails with PermissionError,
    # not FileExistsError. That is "lock busy" too: retry it. Letting it escape crashed the agent
    # before it recorded an outcome, so a parallel for_each item failed at random under load.
    deadline = time.time() + 30
    while True:
        try:
            os.close(os.open(p, os.O_CREAT | os.O_EXCL | os.O_WRONLY))
            return p
        except (FileExistsError, PermissionError):
            if time.time() > deadline:
                raise
            time.sleep(0.02)


def _unlock(p: Path) -> None:
    # A transient sharing violation (scanner holding the file) must not leave a stale lock that
    # blocks every later agent for 30s: retry briefly.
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


def _append(log: Path, step, session, resume, n, run, prompt) -> None:
    fb = ""
    if "## the check failed" in prompt.lower() or "previous attempt failed" in prompt.lower():
        fb = (prompt.split("Fix exactly this:", 1)[-1] if "Fix exactly this:" in prompt
              else prompt.split("previous attempt failed", 1)[-1]).strip()[:300]
    with log.open("a", encoding="utf-8") as f:
        f.write(json.dumps({"run": run, "step": step, "session": session, "resume": resume, "n": n,
                            "prompt_has_role": "## How this step works" in prompt, "prompt_len": len(prompt),
                            "feedback": fb, "env_ok": all(os.environ.get(k) for k in
                                                          ("FLOW_HOME", "RUN_DIR", "RUN_JSON", "PY", "FLOW_DONE"))}) + "\n")


def main() -> int:
    args = sys.argv[1:]
    session = args[args.index("--session") + 1] if "--session" in args else ""
    resume = "--resume" in args
    prompt = sys.stdin.read()
    step = os.environ.get("FLOW_STEP", "?")
    run_dir = os.environ["RUN_DIR"]
    script = json.loads(Path(os.environ["FAKE_SCRIPT"]).read_text(encoding="utf-8"))
    log = Path(os.environ["FAKE_LOG"])
    run = os.environ.get("FLOW_RUN_ID", "")
    lock = _lock(log.with_suffix(".lock"))  # parallel fake agents share the log: serialize read+append
    try:
        prior = [json.loads(l) for l in log.read_text(encoding="utf-8").splitlines() if l.strip()] if log.exists() else []
        n = sum(1 for p in prior if p["step"] == step and p["run"] == run) + 1
        _append(log, step, session, resume, n, run, prompt)
    finally:
        _unlock(lock)
    item = run.rpartition(".")[2]
    actions = script.get(f"{step}@{item}") or script.get(step) or script.get(step.split("/")[-1]) or [script.get("*", {})]
    if isinstance(actions, dict):
        actions = [actions]
    act = actions[min(n, len(actions)) - 1]
    if act.get("sleep"):
        time.sleep(float(act["sleep"]))
    if act.get("barrier"):
        bdir = log.parent / f"barrier-{act['barrier']}"
        bdir.mkdir(exist_ok=True)
        (bdir / f"{run}-{step}-{n}".replace("/", "_").replace("\\", "_")).write_text("x", encoding="utf-8")
        deadline = time.time() + float(act.get("barrier_timeout", 20))
        while len(list(bdir.iterdir())) < int(act.get("parties", 2)):
            if time.time() > deadline:
                subprocess.run([os.environ["PY"], os.environ["FLOW_DONE"], "fail",
                                f"barrier {act['barrier']} not reached"], check=True, capture_output=True)
                return 0
            time.sleep(0.05)
    need = act.get("require_feedback")
    if need and need not in prompt:
        return 3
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
        subprocess.run([os.environ["PY"], os.environ["FLOW_DONE"], *out.split()], check=True,
                       capture_output=True)
    if "cost" in act:  # what the claude CLI prints; an empty session_id keeps the one flowrun gave
        print(json.dumps({"type": "result", "session_id": "", "total_cost_usd": act["cost"], "result": "ok"}))
    if act.get("sleep_after"):
        time.sleep(float(act["sleep_after"]))
    return int(act.get("exit", 0))


if __name__ == "__main__":
    sys.exit(main())
