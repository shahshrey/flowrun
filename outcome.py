"""Record this step's result. Agents call it as the last thing they do:

  "$FLOWRUN" done pass
  "$FLOWRUN" done retry <short_reason>
  "$FLOWRUN" done fail <short_reason>

(Or via Python: "$PY" "$FLOW_DONE" pass | retry <reason> | fail <reason>)

It writes JSON to $FLOW_OUTCOME (set by the runner for each attempt). The runner reads it after
the agent exits. pass on a checked step still has to pass the step's check script.
"""
import json
import os
import sys
from pathlib import Path

USAGE = __doc__


def main(argv: list[str]) -> int:
    target = os.environ.get("FLOW_OUTCOME")
    if not target:
        print("FLOW_OUTCOME is not set: run this only inside a flowrun step", file=sys.stderr)
        return 2
    if not argv or argv[0] not in ("pass", "retry", "fail"):
        print(USAGE, file=sys.stderr)
        return 2
    if argv[0] == "pass":
        data: dict = {"outcome": "pass"}
    else:
        data = {
            "outcome": "fail",
            "failure_class": "transient" if argv[0] == "retry" else "hard",
            "reason": " ".join(argv[1:]).strip()[:4000] or "unspecified",
        }
    p = Path(target)
    p.parent.mkdir(parents=True, exist_ok=True)
    tmp = p.with_name(p.name + ".tmp")
    tmp.write_text(json.dumps(data), encoding="utf-8")
    os.replace(tmp, p)
    print(f"done recorded: {data}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
