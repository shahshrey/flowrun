# Changelog

## Unreleased

- Fixed: on Linux and macOS, an agent or command kept running when flowrun itself was killed (`kill -9`, out of memory), and `resume` started the same step again beside it. `resume` now first ends what was still running. Work that a step left in a process group or session of its own, also after Ctrl-C, `abort` or a time limit, ends before a resumed run starts that step again. If `resume` cannot end what was still running, or cannot be sure that flowrun started it, it starts nothing, names the processes and exits with code 4. If it cannot end work left in the background when that step starts again, it aborts the run and exits with code 1.
- Fixed: when `claude`, `codex` or `copilot` was not installed, the first run ended with `engine error: [Errno 2] No such file or directory`. The error now names the missing tool, how to install it and `--provider` for another one. `start` finds this out before it creates a run if an agent step that starts first needs the tool. A missing program of a command step, a check or your own agent command is named too.
- Fixed: without the SQLite library, `start` named the files of every system. It now names only the one for your system and, on Debian, Ubuntu and systems based on them, the command that installs it.
- `flowrun init` also creates a reviewer and `review-loop`, a small flow whose next step starts only after the reviewer approved the work. Before, the README's own review example failed after `init` with `unknown agent 'reviewer'`.
- When a run passes, `start` and `resume` end with the files that its steps left in the run directory (for a batch, also those of its items).
- Fixed: the README's `flowrun.toml` example did not work in a new project. It named a file that `init` does not create, and it switched to Codex.

## 0.2.0

Breaking changes to flow files. A run started with 0.1.0 cannot be resumed if its flow uses a key that was renamed or removed.

- `[[steps.substeps]]` is now `[[steps.loop]]`.
- `cleanup` is now `finally`.
- `retry.on_fail` is now `retry.on_exhausted`.
- The `kind = "group"` step is gone. A group is the set of steps with the same `group` name, and `after` can name it.

New:

- `[steps.outputs]`: steps report checked values that later steps use as `{{steps.<id>.<name>}}`.
- `when`: run a step only if a comparison is true. Otherwise it is `not_needed`, and the run can still pass.
- Agent checks: `[steps.check]` with `agent` and `prompt` lets an independent reviewer accept or reject a step.
- `provider`, `model`, `effort` and `context` on a step or its reviewer choose the CLI, model, reasoning level and context size for that step.
- Decision models: a `question` in `[steps.check]` accepts or rejects a step, and `[steps.decide]` answers yes/no or picks one of `choices` for later steps. They run through the GitHub Copilot CLI or your own command.
- `[limits]` with `time` and `cost_usd` stops a whole run, with its loops, reviewers and `for_each` runs, when it used too much. `finally` steps still run, `status` shows the use, and `resume --force` lets the run go on. Only Claude reports a cost; flowrun warns when a flow with `cost_usd` uses something else.
- Agents see how their step is checked before they start, and may choose which files to change.
- A check that cannot judge (exit 75, reviewer crash) no longer uses up an attempt.
- `done fail` and `done retry` keep up to 4000 characters of the reason.

Fixes:

- Fixed: a crash during a check repeated the finished work on resume. The run now continues at the check.
- Fixed: a plain `finally = true` step ran first. It now waits for all other steps.
- Fixed: on Windows, Codex and Copilot use PowerShell, but got instructions for bash. Small models then failed to record their result or wrote files to the wrong place. They get PowerShell instructions now.
- When an agent ends normally but forgets to record a result, flowrun reminds it once in the same conversation. If that does not help, the step's check decides; without a check the attempt fails.
- Fixed: `resume` forgot the provider from `--provider`.
- Fixed: when a CLI wrote its error only to stderr, the failed step had no reason.
- `timeout` and `finally` on a loop or batch step had no (or only a partial) effect. They are errors now.
- Fixed: `flowrun init` pinned a Claude model that is not available to every account, so the quick start could fail. No model is pinned now.
- Fixed: in a loop, a failed check's output was also sent to later steps, so an independent reviewer was told to "fix" the previous verdict. Only the loop's first steps get it now.
- A misspelled section or key in `agents.toml` is an error now. Before, it was ignored.
- Fixed: a relative script in an agent's `command` was not found, `logs -f` was refused, and with `on_item_fail = "stop"` the items that never started were counted as failed.
- An agent that waits for a free slot now stops waiting as soon as the run is aborted.

## 0.1.0

First public release.

- TOML flows: parallel steps with `after`, check scripts, retries with backoff, review loops, groups, cleanup steps and `for_each` batches.
- Agent providers: `claude`, `codex`, `copilot`, or any command.
- Run state in SQLite. Resume a run after a crash or an abort.
- Commands: `init`, `show`, `start`, `resume`, `status`, `logs`, `abort`, `events`, `done`.
- Binaries for Windows (x86_64), Linux (x86_64, aarch64) and macOS (Intel, Apple silicon).

Agents run with their permission prompts turned off. Read [SECURITY.md](https://github.com/shahshrey/flowrun/blob/main/SECURITY.md) before you run a flow that you did not write.
