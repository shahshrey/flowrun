"""Check: items.json holds exactly --count items with unique, well-formed slugs and a topic."""
import argparse
import json
import re
import sys
from pathlib import Path


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("path")
    ap.add_argument("--count", type=int, required=True)
    a = ap.parse_args()
    try:
        items = json.loads(Path(a.path).read_text(encoding="utf-8"))["items"]
    except (OSError, ValueError, KeyError, TypeError) as e:
        print(f"{a.path}: not a JSON object with an items list ({e})")
        return 1
    problems = []
    if not isinstance(items, list) or len(items) != a.count:
        problems.append(f"need exactly {a.count} items")
        items = items if isinstance(items, list) else []
    slugs = [i.get("slug") if isinstance(i, dict) else None for i in items]
    for i, item in enumerate(items):
        if not isinstance(item, dict) or not re.fullmatch(r"[a-z0-9]+(-[a-z0-9]+)*", str(item.get("slug", ""))):
            problems.append(f"item {i + 1}: slug missing or not lowercase-hyphen")
        elif not str(item.get("topic", "")).strip():
            problems.append(f"item {i + 1}: topic missing")
    if len(set(slugs)) != len(slugs):
        problems.append("slugs are not unique")
    if problems:
        print("\n".join(problems))
        return 1
    print(f"ok: {len(items)} items")
    return 0


if __name__ == "__main__":
    sys.exit(main())
