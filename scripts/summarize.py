"""Cleanup step: list the notes that were written into one summary file."""
import sys
from pathlib import Path


def main() -> int:
    notes, out = Path(sys.argv[1]), Path(sys.argv[2])
    files = sorted(notes.glob("*.md")) if notes.is_dir() else []
    lines = [f"# Batch summary: {len(files)} note(s)", ""]
    for f in files:
        first = (f.read_text(encoding="utf-8").strip().splitlines() or [""])[0]
        lines.append(f"- {f.stem}: {first}")
    out.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"{len(files)} note(s) summarized -> {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
