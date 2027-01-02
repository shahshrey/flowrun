# flowrun

flowrun runs a multi-step job through the Claude Code, Codex or Copilot command line you already use.
It can check a step's work before moving on, and it continues where it stopped after a crash.

Try it if you already script those tools and want the steps in one file.

You write the steps in a TOML file. In [this example](#flow-format-flowsnametoml), one agent writes a
draft and a second agent reviews it. A rejected draft goes back to the writer with the reason, and the next
step starts only after the draft is approved. A check can also be a script of your own, such as your tests.
If a run is cut off, `flowrun resume <run id>` continues it without repeating finished steps.

<!-- DEMO: the recording goes here, under the description and above "What you need". -->

## What you need

- **One agent tool, installed and logged in:** [Claude Code](https://code.claude.com/docs/en/setup),
  [Codex CLI](https://learn.chatgpt.com/docs/codex/cli) or
  [Copilot CLI](https://docs.github.com/en/copilot/how-tos/copilot-cli/set-up-copilot-cli/install-copilot-cli).
  flowrun starts that tool for you and has no login of its own.
- **Linux (glibc 2.34 or newer), macOS or Windows (x86_64).**
- **On Linux, the SQLite library.** Windows and macOS include it. On Debian and Ubuntu, this installs it
  and `curl`, which the next step uses: `sudo apt-get update && sudo apt-get install curl libsqlite3-0`

## Install

**Linux and macOS** (installs to `~/.local/bin`):

```bash
os=$(uname -s | sed 's/Darwin/macos/; s/Linux/linux/')
arch=$(uname -m | sed 's/arm64/aarch64/')
mkdir -p ~/.local/bin
curl -fsSL "https://github.com/shahshrey/flowrun/releases/latest/download/flowrun-$os-$arch.tar.gz" |
  tar -xz -C ~/.local/bin --strip-components=1 "flowrun-$os-$arch/flowrun"
export PATH="$HOME/.local/bin:$PATH"
flowrun --version
```

The `export` line lets this terminal find `flowrun`. To keep it for new terminals, add the same line to
`~/.bashrc`, or to `~/.zshrc` if you use zsh (the default on macOS).

**Windows** (PowerShell; installs to `%LOCALAPPDATA%\Programs\flowrun`):

```powershell
$dir = "$env:LOCALAPPDATA\Programs\flowrun"
$zip = "$env:TEMP\flowrun.zip"
New-Item -ItemType Directory -Force $dir | Out-Null
Invoke-WebRequest -UseBasicParsing https://github.com/shahshrey/flowrun/releases/latest/download/flowrun-windows-x86_64.zip -OutFile $zip
& "$env:SystemRoot\System32\tar.exe" -xf $zip -C $dir --strip-components=1
$env:Path = "$dir;$env:Path"
flowrun --version
```

The `$env:Path` line lets this window find `flowrun`. To keep it for new windows, add the folder to your
user `Path` in the Windows settings for environment variables.

**From source** (needs [Rust](https://rustup.rs) 1.85 or newer and the linker it uses: `build-essential` on
Debian and Ubuntu, the Xcode command line tools on macOS, or the Visual Studio C++ build tools on Windows):

```bash
cargo install --locked --git https://github.com/shahshrey/flowrun
```

You can also download a file from the [latest release](https://github.com/shahshrey/flowrun/releases/latest),
which has the checksums in `SHA256SUMS.txt`. The binaries are not code-signed: if you download with a
browser, Windows SmartScreen or macOS Gatekeeper can show a warning.

This page describes the `main` branch. What the latest release does not have yet is under "Unreleased" in
the [changelog](CHANGELOG.md), if anything is; a build from source has it.

## Quick start

> [!WARNING]
> Agents run with their permission prompts turned off. They can change files and run commands without asking
> you, and flowrun is not a sandbox. Read a flow before you run it, and read [SECURITY.md](SECURITY.md) before
> you run one that you did not write.

Claude steps run without your MCP servers: flowrun starts Claude Code with an empty list of them.

```bash
flowrun init my-project
cd my-project
flowrun show hello                     # validate and print the step graph
flowrun start hello --var name=Ada     # needs the claude CLI, or pass --provider codex|copilot
flowrun status
```

`start` makes one short agent call. The agent is told to write the greeting to
`flow-runs/<run id>/work/hello.md`.

Next, try the example with the reviewer: `flowrun start review-loop --var topic=tides`. It makes three agent
calls if the first draft is approved. The 0.2.0 download does not create this example; a later release or a
build from source does.

## Other tools

These also run multi-step agent work from a file or a script. The notes come from each tool's own
documentation, read on January 2, 2027, not from trying them.

- [Archon](https://github.com/coleam00/Archon): YAML workflows for Claude Code, Codex and Pi. Has git
  worktrees, pauses for your approval, a web console and workflow packs to install.
- [TAKT](https://github.com/nrslib/takt): YAML workflows for Claude Code, Codex, Copilot CLI, Cursor and
  more. Has worktrees, review loops and a web page. Needs Node.js.
- [Conductor](https://github.com/microsoft/conductor) from Microsoft: YAML workflows for Copilot, Claude and
  OpenAI models. Has a web dashboard, pauses for a person's decision and checkpoints. Needs Python 3.12 or newer.
- [comanda](https://github.com/kris-hansen/comanda): writes the YAML from a description in English and runs
  Claude Code, Codex, Gemini CLI and others. Has worktrees, quality gates and resume.
- [Dagu](https://github.com/dagucloud/dagu): a general workflow engine, also a single binary, that can run
  coding agents as steps. Has schedules, a web page and run history.
- [Claude Code workflows](https://code.claude.com/docs/en/workflows): built into Claude Code, which writes the
  script for you and can run many agents at once. Claude Code only.

flowrun is smaller. It has no git worktrees, no pause for a person's approval and no web page. Choose it if
one binary, TOML files and checked steps are enough.

## What a flow can do

- Run steps in order, or in parallel where nothing makes them wait (`after`).
- Use an agent or a plain command for a step. Agent steps can share one conversation (`thread`).
- Check a step with a script, a second agent or a question to a decision model, and try again with the reason.
- Repeat a group of steps until a check passes (`loop`), or run a flow once for each item of a list (`for_each`).
- Pass checked values between steps (`outputs`), skip steps (`when`), and always run a last step (`finally`).
- Stop the whole run at a time or cost limit. Only Claude reports a cost.
- Run in the background, stop (`abort`) and `resume`.

## Examples

In a clone of this repository, `flows/` holds `hello`, `review-loop` and `batch` (+ `batch-item`), with
roles in `agents/` and helper scripts in `checks/` and `scripts/`. After `cargo build --release`:

```bash
target/release/flowrun show hello
target/release/flowrun show review-loop --var topic=tides
target/release/flowrun show batch
```

## Flow format (`flows/<name>.toml`)

`flowrun init` creates this flow. Run it with `flowrun start review-loop --var topic=tides`.

```toml
flow = "review-loop"
description = "Draft a short explainer on {{topic}}, revise it until approved, then sum it up"

[vars.topic]
description = "What the explainer is about"
required = true

[[steps]]
id = "write"
agent = "writer"
thread = "explainer"   # each attempt continues the writer's conversation
prompt = "Write a 150-250 word explainer on {{topic}} to $RUN_DIR/explainer.md."

[steps.check]
agent = "reviewer"     # a fresh session judges every attempt
prompt = "Is $RUN_DIR/explainer.md accurate and clear without prior knowledge?"
max_attempts = 3

[[steps]]
id = "summarize"
after = ["write"]      # starts only after the reviewer approved
agent = "writer"
prompt = "Sum up $RUN_DIR/explainer.md in one sentence. Write it to $RUN_DIR/summary.md."
```

Key step fields:
- Top-level: `flow`, `description`, `[limits]` (see below), `context_file = "prompts/context.md"` (optional shared context prepended to every agent step and snapshotted into `prompts.json`)
- `id`, `title`, `after = ["step-id"]`, `timeout = "10m"`
- Agent step: `agent = "writer"`, `thread = "name"` (optional shared serialized conversation), `prompt = "..."` or `prompt_file = "prompts/write.md"`
- CLI and model: `provider = "codex"`, `model = "<model id>"`, `effort = "high"` and `context = "long"` on an agent step, or in `[steps.check]` for its reviewer. Each is optional; what you leave out comes from `agents.toml`. Steps with the same agent and the same `thread` share one conversation and must use the same provider
  - `effort` goes to the CLI as you write it. Each CLI and model has its own levels, for example `low`, `medium`, `high`, `xhigh`, `max`
  - `context` is `"long"` or `"default"`. For Claude, `"long"` adds `[1m]` to the `model` you set; without a `model` it changes nothing
- Command step: `[steps.run]` with `command = [...]`, `timeout = "1m"` (default 15 minutes), `retry_codes = [75]`
  - It runs in the run directory without a shell: write `{{run_dir}}`, not `$RUN_DIR`. Also available: `{{home}}`, `{{py}}`, `{{run_id}}`. A relative script path starts at `FLOW_HOME`
  - Only a timeout, invalid outputs or an exit code in `retry_codes` is tried again, and only with `[steps.retry]` or a check with `max_attempts`
- Vars: `[vars.<name>]` with `description`, `required`, `default` and `pattern` (a regular expression for the whole value), or `<name> = "default"` under `[vars]`
- Check: `[steps.check]` decides if the step really passed. The agent sees the check before it starts
  - `command = [...]`: a script that must exit 0. Exit 75 means "could not check"
  - `agent = "reviewer"` + `prompt = "<what to judge>"`: an independent reviewer in a fresh session
  - `question = "Does the text name the Moon as the main cause?"` + `input = "explainer.md"` (a file in the run directory) or `text = "..."`: a decision model must answer yes, with a probability of at least `min_probability` (default 0.5). Use it for one small judgment about a text; it cannot use tools or explain itself
  - You can combine them. They run from cheap to expensive: script, question, reviewer. The first "no" stops the check
  - `max_attempts = 2`: a rejected attempt runs again with the check's output. A check that gives no verdict (exit 75, reviewer crash, no answer from the decision model) is tried 3 times and does not use up an attempt. After the third try the step fails, even if attempts are left. A script that times out counts as a "no"
  - `timeout = "30s"` limits the script and the question. The reviewer has the `timeout_s` of its agent; only a check without script and question applies `timeout` to the reviewer
- Decide: `[steps.decide]` with `question`, `input` or `text`, and optional `choices = ["bug", "idea"]` asks a decision model. Without `choices` the answer is `true` or `false`. Later steps use `{{steps.<id>.answer}}` and `{{steps.<id>.probability}}`
- Outputs: `[steps.outputs]` declares values that an agent or run step must report, for example `kind = ["bug", "idea"]` (one of these), `summary = "text"`, or `"number"`, `"boolean"`, `"list"`. The step writes them as one JSON object to `$FLOW_OUTPUTS`; flowrun checks them. A later step uses `{{steps.<id>.kind}}` in its prompt, command, check, `items` or `item_vars`, and must wait for that step. In a command, a value is always one argument, so quotes and `$` in it are harmless (unless the command itself is a shell, such as `bash -c`)
- When: `when = "{{steps.triage.kind}} == bug"` (or `!=`) runs the step only if it is true. Otherwise its status is `not_needed`, which does not fail the run. A step is also not needed when nothing it waits for was needed
- Retry: `[steps.retry]` with `max_attempts = 2`, `on_exhausted = "fail" | "continue"`, `backoff = "2s"` (optional exponential backoff). With `"continue"`, the step ends as `soft_failed` and the run can still pass. A step cannot have both `retry` and `check`; use `check.max_attempts`
- Loop: `[[steps.loop]]` + `[steps.check]`. When the check fails, its output goes to the loop's first steps (those without `after`); later steps, such as a reviewer, start without it
- Batch: `[steps.for_each]` with `flow`, `items`, `items_key`, `item_vars`, `max_items`, `parallel`, `on_item_fail = "continue" | "stop"`, `count`, `verify`, `allow_empty`
  - `items` is a JSON file, for example `{{run_dir}}/items.json`; `items_key` names the list in it
  - `item_vars` fills the vars of the item flow: `{slug}` is a field of the item, `{item}` an item that is a plain value
  - Defaults: `max_items = 10`, `parallel = 2`, `on_item_fail = "continue"`. An empty list fails unless `allow_empty = true`
  - `count` is the exact number of items expected. `verify` is a file with the SHA-256 of the items file
- Group: `group = "notes"` on each member; `after = ["notes"]` waits for all of them. `on_fail = "stop_group"` on a member skips the rest of the group when it fails
- Finally: `finally = true` runs the step at the end, even after a failure or an abort. To run it earlier, use `finally = "<group>"` (after that group) or add `after`; a plain `finally` step also waits for those. Loops and batches cannot be `finally` steps

### Limits for a whole run

```toml
[limits]
time = "2h"        # same format as a step's timeout
cost_usd = 5.0
```

Both are optional. They cover everything the run does: all steps, retries, loops, reviewers, reminders and
the runs of a `for_each`. A flow that runs as an item can have its own `[limits]` too: they stop only that
item, which then counts as failed.

When a limit is reached, nothing new starts and running agents and commands are stopped, as with an abort.
`finally` steps still run, and limits do not stop them. The run ends as `failed`, and the reason names the
limit and the used amount. A run that has nothing left to do can still pass.

- `time` is the time that flowrun works on the run. Time between a stop and a resume does not count.
  Parallel steps do not add up. After a crash, up to about a second can be missing.
- `cost_usd` is the sum of the costs that the agent calls report. **Only Claude reports a cost.** Codex,
  Copilot, your own commands and decision models do not, so this limit does not see them. `show`, `start`
  and `status` warn about it, and `status` counts the agent calls without a known cost. Set `time` for such flows.
- A cost is known only when a call ends, so running calls can pass the limit. A Claude call that is stopped,
  times out or is cut off by a crash reports nothing. It is not counted, unless a later call continues its
  conversation. For a limit on each Claude call, set `max_budget_usd` in `agents.toml`.
- When a call continues a conversation, Claude reports the total of the conversation, and flowrun counts
  only the increase. Claude Code before 2.1.277 reports each call alone; there, later calls of a `thread`
  can be counted too low.
- `flowrun resume` refuses a run that ended on its limit (exit code 3). `flowrun resume <run id> --force`
  goes on with the skipped steps and lets the run use its limits once more, on top of what it used.
  Items that failed on their own limit stay failed. Finished work is not repeated; a `finally` step runs again
  only when work before it goes on.

`flowrun status` shows the used time and cost next to the limits.

### Agents (`agents/agents.toml`)

Each `[agents.<name>]` needs a role prompt in `agents/<name>.md`. `[default]` applies to every agent.

- Keys: `provider`, `model`, `effort`, `context`, `max_parallel` (default 2), `timeout_s` (default 3600),
  `max_budget_usd` (Claude only, for each call) and `command`.
- `[providers.<provider>]` takes `model`, `effort`, `context` and `args` (extra arguments for that CLI).
- `provider = "command"` runs your own `command` with `--session <id>` (and `--resume` to continue) and the
  prompt on stdin. It must run `"$FLOWRUN" done ...`. A relative script path starts at `FLOW_HOME`.

### Decision models

`question` checks and `[steps.decide]` use the GitHub Copilot CLI (`copilot --decision`) with its default
model. To change that, add `[decisions]` to `agents/agents.toml`:

```toml
[decisions]
provider = "command"               # or "copilot", with an optional model = "<decision model id>"
command = ["scripts/decide.py"]    # a script that you write
```

The command reads `{"question": "...", "choices": [], "input": "..."}` from stdin and prints
`{"value": true, "probability": 0.97}`. With `choices`, `value` is one of them. For yes/no, `probability`
is the probability of yes.

## CLI

```bash
flowrun init [<dir>]
flowrun show hello [--var name=Ada] [--provider ...]
flowrun start hello --var name=Ada [--detach] [--run-id ID] [--provider claude|codex|copilot|command]
flowrun resume <run id> [--detach] [--force] [--provider ...]
flowrun status [<run id>] [--json] [--timings]
flowrun logs <run id> [<step>] [--follow | -f]
flowrun abort <run id>
flowrun events <run id> [--n 50]
flowrun done pass | retry <reason> | fail <reason>
```

Exit codes: 0 passed, 1 failed or another error, 2 wrong usage, flow or config, or `start` found no agent CLI, 3 the run was aborted or
reached a limit and needs `resume --force`, 4 the run is busy.

Run status: `creating`, `pending`, `running`, `passed`, `failed`, `aborted`, `skipped` (an item that was not started).
Step status: `pending`, `running`, `passed`, `soft_failed`, `failed`, `skipped`, `not_needed`.

`resume` continues an interrupted run where it stopped. It does not repeat failed steps.

If flowrun itself was killed (`kill -9`, out of memory), Windows ends its agents and commands with it (not
with `FLOW_ALLOW_UNCONTAINED=1`). On Linux and macOS they run on, so `resume` first ends them, and only then
starts a step. It ends only processes that it can prove to be its own. If one stays alive or is in doubt,
`resume` starts nothing, names it and exits with code 4 (with `--detach`, the runner log says so). What a
command left in the background on purpose, such as a server, goes on until a resumed run repeats its step (if
it then cannot be ended, the run is aborted), and a run that a step started with `--detach` goes on in any
case. A process is not found if it left its step's process group and its environment was cleared or cannot be
read, as for programs that are part of macOS and programs that protect themselves from being read.

When a run passes, `start` and `resume` end with the files that its steps left in the run directory (for a batch, also those of its items).

Environment variables:
- `FLOW_HOME`, `FLOW_CONFIG`, `FLOW_FLOWS_DIR`, `FLOW_AGENTS_DIR`, `FLOW_RUNS_ROOT`, `FLOW_PROVIDER`,
  `FLOW_AGENT_COMMAND` (a JSON list, for the `command` provider), `FLOW_ALLOW_UNCONTAINED`
- Provider precedence: `--provider` flag > `FLOW_PROVIDER` env > `provider` on the step or check >
  `provider` in `flowrun.toml` >
  `agents.toml` (`[agents.<name>]` / `[default]`) > `claude`. When switching providers, `model` and
  `effort` come from `[providers.<provider>]` so another provider's model name does not leak.
  `context` stays. On resume, a new `--provider` wins, then the `--provider` or `FLOW_PROVIDER` that the run started with.
- `FLOW_DB_SYNC=normal`: opt-in faster state commits (WAL; survives process crashes).
- `FLOW_PYTHON`: Python interpreter handed to steps as `$PY` and `{{py}}` (defaults to first
  `python` / `python3` / `py` on PATH, skipping the WindowsApps stub).

Every step receives `FLOW_HOME`, `RUN_DIR` (forward slashes), `FLOW_RUN_DIR` (native path),
`RUN_JSON` (`$RUN_DIR/run.json`, a file for your own steps; flowrun does not create it), `PY`, `FLOWRUN`, `FLOW_RUN_ID`, `FLOW_STEP`, and `FLOW_PROC_ID` (by which `resume` knows its own processes). Check scripts, and
a decision command in a check, also receive `FLOW_ITERATION` (attempt number).

### Per-home config: `flowrun.toml`

Optional `<FLOW_HOME>/flowrun.toml` (or `FLOW_CONFIG`):

```toml
flows_dir = "flows"              # relative to FLOW_HOME; FLOW_FLOWS_DIR still wins
agents_dir = "agents"            # FLOW_AGENTS_DIR still wins
runs_root = "flow-runs"          # FLOW_RUNS_ROOT still wins
max_parallel = 4                 # agents and decisions at the same time, over all steps
clear_env = ["GITHUB_TOKEN"]     # removed from every step's inherited env
# These depend on your system, or on a file that you write:
# provider = "codex"             # see the provider precedence above
# python = "/usr/bin/python3"    # $PY / {{py}}; FLOW_PYTHON still wins
# protocol_file = "agents/PROTOCOL.md"  # your own file instead of the "How this step works" text
# inherit_env = ["PATH", "HOME"] # pass only these inherited variables to steps
[vars]                           # extra placeholders for every flow
notes = "{{home}}/notes"
[env]                            # extra env vars for every step (agents, commands, checks)
NOTES = "{{home}}/notes"
PROJECT_HOME = "{{home_native}}"
```

`[vars]` / `[env]` values may use `{{home}}`, `{{run_dir}}`, `{{run_id}}`, `{{py}}`, and
`{{home_native}}`.

### The done command (`"$FLOWRUN" done pass`)

Every agent, command, and check step gets `FLOWRUN`: the path of the running `flowrun` executable
(forward slashes). Agents record their result as their last action:

```bash
"$FLOWRUN" done pass
"$FLOWRUN" done retry <short_reason>   # temporary failure (retried)
"$FLOWRUN" done fail <short_reason>    # permanent failure (not retried)
```

It writes `{"outcome": ...}` JSON to `$FLOW_OUTCOME` and needs no Python.

## Tests

- `cargo test --release`: unit tests, including engine tests that run `tests/fake_agent.py`.
- `cargo build --release`: needed before the next three commands.
- `python -X utf8 -I conformance/test_cli.py`: black-box tests that drive the release binary
  through its CLI only (set `FLOWRUN_CMD` to a JSON argv list to test another build).
- `sh conformance/first_run.sh ubuntu:24.04`: the first run in a clean container without SQLite and agent CLIs
  (Linux with Docker).
- `python -X utf8 -I conformance/bench.py --out bench.json`: CLI benchmark.

Python is only needed for the tests and for Python steps. Agents record their result with the
binary itself, `"$FLOWRUN" done pass` (see above).

## Design

flowrun is one binary of about 2 MB, written in Rust. Its only direct dependencies are `serde_json` and `toml`.

- SQLite holds the state of a run. It is loaded at runtime (`winsqlite3.dll` on Windows, `libsqlite3` on
  Linux and macOS), so a build needs no C compiler.
- Windows ends a step's whole process tree with a Job Object; if a process cannot be put in one, it does not
  run (unless `FLOW_ALLOW_UNCONTAINED=1`). Linux and macOS use process groups (`SIGTERM`, then `SIGKILL`) and
  handle `SIGINT` and `SIGTERM`.
- Flow files are loaded strictly: an unknown key is an error.

| Module | Notes |
|---|---|
| `main.rs` | CLI parsing (`init`, `show`, `start`, `resume`, `status`, `logs`, `abort`, `events`, `done`) |
| `flow.rs` | Strict TOML flow loader, validation, placeholder expansion, topological sort |
| `state.rs` | SQLite schema, step/run state, events, session store |
| `agents.rs` | Providers (`claude`, `codex`, `copilot`, `command`), prompt builder, process containment |
| `engine.rs` | Scheduler, attempts, checks, loops, groups, `for_each`, abort, limits, resume |
| `homecfg.rs` | Optional `flowrun.toml` per-home config |
| `lock.rs` | Exclusive run lock (`LockFileEx` / `flock`) |
| `leftover.rs` | Records of running processes; ends what a killed flowrun left running |
| `sqlite.rs` | The OS SQLite library, loaded at runtime via FFI |
| `sys.rs` | OS layer: Job Objects, process groups, signals, sessions, waits, file locks |
| `pyfmt.rs` | Stable JSON formatting, repr, path helpers |
| `regex.rs` | Built-in regex engine for var `pattern` validation |
| `sha256.rs` | `for_each` manifests and verify stamps |

## License

MIT. See [LICENSE](LICENSE).
