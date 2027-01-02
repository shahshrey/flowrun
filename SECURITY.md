# Security Model

`flowrun` runs local commands, check scripts, and autonomous agent CLIs (`claude`, `codex`, `copilot`, `command`).

## Trust Boundary
- **Flows are executable code.** Treat every `flows/*.toml` file, prompt file, check script, and `flowrun.toml` as trusted code. Do not run untrusted flows without reviewing them first.
- **Process containment is lifecycle control, not a sandbox.** Windows Job Objects (`KILL_ON_JOB_CLOSE`) and Unix process groups (`SIGTERM` -> `SIGKILL`) stop runaway child process trees on timeout, abort, or exit. They do not isolate the filesystem, network, or credentials.
- **A killed flowrun.** When flowrun itself is killed (`kill -9`, out of memory), Windows ends its agents and commands with it (not with `FLOW_ALLOW_UNCONTAINED=1`). On Linux and macOS they run on, without their time limit, until `flowrun resume` ends them or they finish.
- **Autonomous CLI defaults.** Built-in providers launch headless with autonomous flags (`--dangerously-skip-permissions`, `--dangerously-bypass-approvals-and-sandbox`, `--yolo`). Use provider-level `args` in `agents/agents.toml`, OS containers, or VMs when you need hard isolation.

## Environment Variables and Artifacts
- By default, steps inherit the parent process environment minus `clear_env` (from `flowrun.toml`).
- To restrict inherited variables to an explicit allowlist, set `inherit_env = ["PATH", "HOME", ...]` in `flowrun.toml`.
- Run directories (`flow-runs/<run_id>/`) store prompts, logs, `vars.json`, and `prompts.json` on disk. `flow-runs/flowrun.db` also stores variables, step outputs and parts of the output. Do not pass secrets as flow variables or print them in step output.
