#!/bin/sh
# The first run on a clean system, which has neither SQLite nor an agent CLI. Needs Docker and a release build.
#   sh conformance/first_run.sh ubuntu:24.04
# The image must be based on Debian and its glibc as new as the one the binary was built with.
set -eu
bin=$(cd "$(dirname "$0")/../target/release" && pwd)
docker run --rm -i -v "$bin/flowrun:/usr/local/bin/flowrun:ro" "$1" sh -eu <<'EOF'
want() { # <part of the output> <exit code> <command...>
    part=$1 code=$2 rc=0
    shift 2
    out=$("$@" 2>&1 </dev/null) || rc=$?
    printf '$ %s\n%s\n(exit %s)\n\n' "$*" "$out" "$rc"
    case $out in *"$part"*) ;; *) echo "FAILED: expected: $part"; exit 1 ;; esac
    [ "$rc" = "$code" ] || { echo "FAILED: expected exit code $code"; exit 1; }
}
install='apt-get update && apt-get install libsqlite3-0'
cd "$(mktemp -d)"
want 'Initialized' 0 flowrun init .
want 'write-greeting' 0 flowrun show hello
want "error: cannot load the SQLite library libsqlite3.so.0. To install it: $install" 1 flowrun start hello
sh -c "$install" </dev/null >/tmp/install.log 2>&1 || { cat /tmp/install.log; echo "FAILED: $install"; exit 1; }
want 'error: claude is not installed or not on PATH. Have another tool? Add --provider codex or --provider copilot. To install claude: ' 2 flowrun start hello
runs=$(flowrun status)
[ -z "$runs" ] || { echo "FAILED: a refused start left a run: $runs"; exit 1; }
echo OK
EOF
