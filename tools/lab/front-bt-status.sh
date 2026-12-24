#!/bin/bash
# Use rootd's single read-only probe, never a second table of guessed versions.
# Supply an absolute path to check a candidate build alongside a running daemon.
set -eu

unknown() { printf 'front=unknown reason=%s\n' "$1" >&2; exit 2; }

if (( $# == 1 )); then
    binary=$1
    [[ $binary == /* ]] || unknown absolute-path-required
elif (( $# == 0 )); then
    pid=$(pidof allplay-rootd 2>/dev/null) || unknown daemon-not-running
    [[ $pid =~ ^[1-9][0-9]*$ && $(stat -c %u "/proc/$pid") == 0 ]] || unknown ambiguous-daemon
    binary=/proc/$pid/exe
    [[ $(readlink "$binary") == */bin/allplay-rootd ]] || unknown unexpected-daemon
else
    unknown expected-at-most-one-path
fi

[[ -f $binary && -x $binary ]] || unknown binary-unavailable
[[ $("$binary" --help 2>&1) == *--check-front-firmware* ]] || unknown probe-not-supported
exec "$binary" --check-front-firmware
