# Contributing to flowrun

Found a bug? Open a [bug report](https://github.com/shahshrey/flowrun/issues/new?template=bug.yml). To change the code or the docs, read on. The [README](README.md) explains what flowrun does and how flows work.

## Build

You need [Rust](https://rustup.rs) 1.85 or newer and the linker it uses: `build-essential` on Debian and Ubuntu, the Xcode command line tools on macOS, or the Visual Studio C++ build tools on Windows.

```bash
git clone https://github.com/shahshrey/flowrun
cd flowrun
cargo build --release
target/release/flowrun --version
```

On Windows, the program is `target\release\flowrun.exe`.

## Test

The tests also need Python 3 and the SQLite runtime library (`libsqlite3-0` on Debian and Ubuntu; Windows and macOS include it).

```bash
cargo test --release
cargo build --release
python3 -X utf8 -I conformance/test_cli.py
```

On Windows, write `python` instead of `python3`. Build before the last command, because it tests the program in `target/release`. Add `-k FreshProject` to it to run only the tests whose name contains that word.

On Linux with Docker, you can also test the first run on a clean system:

```bash
sh conformance/first_run.sh ubuntu:24.04
```

The tests use a fake agent, a small Python script. They never start a real agent tool, so you need no login or API key and pay nothing. Keep it that way in tests you add.

## A good change

- It does one thing, and the pull request says what was wrong or missing.
- It comes with a test that fails without the change. If users can see the change, put the test in `conformance/test_cli.py`.
- It works on Linux, macOS and Windows. CI runs the tests on all three.
- If users will notice it, it adds a line under "Unreleased" in [CHANGELOG.md](CHANGELOG.md). A new or changed flow key, setting or command also goes into the README.

[AGENTS.md](AGENTS.md) has the code layout and the rules for every change, for people as well as for agents. Two that are easy to miss: do not run `cargo fmt`, and do not add dependencies.

## Security problems

[SECURITY.md](SECURITY.md) explains what flowrun does and does not protect you from. Issues are public, so do not describe a security problem in one. There is no private report form yet: open an issue that only asks for a private contact.
