#!/usr/bin/env bash
# Fails when a daemon binary still contains a fault hook trigger name.
# make-app.sh runs it on release builds, which must compile fault_hook out
# (CHR-198). Exit 1 means a name was found; exit 2 means the check could not run.
set -euo pipefail

if [ $# -ne 1 ] || [ -z "$1" ]; then
    echo "usage: check-no-fault-hook.sh <daemon binary>" >&2
    exit 2
fi
bin="$1"
if [ ! -f "$bin" ] || [ ! -r "$bin" ]; then
    echo "check-no-fault-hook.sh: cannot read $bin" >&2
    exit 2
fi
status=0
for name in hang-stop-join hang-arm hang-ocr hang-checker exclusion-unlisted exclusion-downloads-fail stick-filter-update stick-filter-updates; do
    rc=0
    count="$(LC_ALL=C grep -c -a -F -- "$name" "$bin")" || rc=$?
    if [ "$rc" -gt 1 ]; then
        echo "check-no-fault-hook.sh: grep failed on $bin" >&2
        exit 2
    fi
    if [ "$count" -ne 0 ]; then
        echo "$bin contains the fault hook trigger \"$name\"; a release build must compile fault_hook out" >&2
        status=1
    fi
done
exit "$status"
