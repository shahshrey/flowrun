"""Check: a reviewer verdict file says {"ok": true}. Otherwise print its issues as feedback."""
import json
import sys
from pathlib import Path


def main() -> int:
    p = Path(sys.argv[1])
    try:
        v = json.loads(p.read_text(encoding="utf-8"))
    except (OSError, ValueError) as e:
        print(f"no readable verdict at {p}: {e}")
        return 1
    if v.get("ok") is True:
        print("approved")
        return 0
    print("The reviewer rejected the draft. Fix these issues:")
    for issue in v.get("issues") or ["(no issues listed)"]:
        print(f"- {issue}")
    return 1


if __name__ == "__main__":
    sys.exit(main())
