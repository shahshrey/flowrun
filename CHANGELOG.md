# Changelog

## Unreleased

- Fixed: in a loop, a failed check's output was also sent to later steps, so an independent reviewer was told to "fix" the previous verdict. Only the loop's first steps get it now.

## 0.1.0

First public release.

- TOML flows: parallel steps with `after`, check scripts, retries with backoff, review loops, groups, cleanup steps and `for_each` batches.
- Agent providers: `claude`, `codex`, `copilot`, or any command.
- Run state in SQLite. Resume a run after a crash or an abort.
- Commands: `init`, `show`, `start`, `resume`, `status`, `logs`, `abort`, `events`, `done`.
- Binaries for Windows (x86_64), Linux (x86_64, aarch64) and macOS (Intel, Apple silicon).

Agents run with their permission prompts turned off. Read [SECURITY.md](https://github.com/shahshrey/flowrun/blob/main/SECURITY.md) before you run a flow that you did not write.
