# AGENTS.md

flowrun is a Rust command-line tool that runs multi-step AI-agent workflows written in TOML. It builds to one binary and keeps run state in SQLite, so a stopped run can resume. [README.md](README.md) documents the flow format, the CLI and every setting.

## Layout

- `src/`: the program. The Design table in the README says what most modules do. `src/engine_tests.rs` holds the engine tests.
- `conformance/test_cli.py`: black-box tests of the release binary. `conformance/bench.py` is a benchmark.
- `flows/`, `agents/`, `checks/`, `scripts/`: the example flows and the files they use. `flowrun init` writes `flows/review-loop.toml` and `agents/reviewer.md`, which are compiled into the binary, and the README shows the same flow.
- `outcome.py`: compiled into the binary by `src/engine.rs`.

## Build and test

You need Rust 1.85 or newer, Python 3, and the SQLite runtime library (`libsqlite3-0` on Debian and Ubuntu).

```bash
cargo test --release
cargo build --release
python3 -X utf8 -I conformance/test_cli.py
```

Build before you run the conformance tests: they use `target/release/flowrun`, and an old binary gives wrong results. No test starts a real agent CLI or needs an API key. CI runs these three steps on Linux, macOS and Windows, and `sh conformance/first_run.sh <image>` (the first run in a clean container, needs Docker) on Linux.

## Rules

- The code is not formatted with `cargo fmt`. Do not reformat files you are not changing.
- Keep the dependencies to `serde_json` and `toml`. SQLite is loaded at runtime, so no C compiler is needed.
- Code must work on Windows, Linux and macOS. `src/sys.rs` is the operating system layer.
- Conformance tests use only the CLI and the files a run writes. They must never open `flowrun.db`.
- Keep `panic = "unwind"` in `Cargo.toml`: a worker panic is caught and recorded as an engine error.
- When you change a flow key, a setting or a command, update `README.md` and `CHANGELOG.md` too.
- Flows run commands, and agents run with permission prompts off. Read [SECURITY.md](SECURITY.md) before you run a flow you did not write.
- Pushing a `v*` tag publishes a release. The tag must match the version in `Cargo.toml`, and `CHANGELOG.md` needs a section for that version.
