"""Check: a file exists and holds at least --min words. Exit 0 = pass; the output is the feedback."""
import argparse
import sys
from pathlib import Path


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("path")
    ap.add_argument("--min", type=int, default=1)
    a = ap.parse_args()
    p = Path(a.path)
    if not p.is_file():
        print(f"{p} does not exist: write it")
        return 1
    n = len(p.read_text(encoding="utf-8").split())
    if n < a.min:
        print(f"{p} has {n} word(s); it needs at least {a.min}")
        return 1
    print(f"ok: {n} words")
    return 0


if __name__ == "__main__":
    sys.exit(main())
