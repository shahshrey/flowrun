"""Exec step: count the words of a text file and write {"words": N} to a JSON file."""
import json
import sys
from pathlib import Path


def main() -> int:
    src, dst = Path(sys.argv[1]), Path(sys.argv[2])
    if not src.is_file():
        print(f"{src} missing", file=sys.stderr)
        return 2  # hard fail: retrying cannot help
    n = len(src.read_text(encoding="utf-8").split())
    dst.write_text(json.dumps({"words": n}), encoding="utf-8")
    print(f"{n} words -> {dst}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
