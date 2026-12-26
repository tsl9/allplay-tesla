#!/bin/bash
# INFOZ packaged service. /var layout build: binaries/assets bind-mounted from
# /var/car-menu/carplay-v5 (see README.txt). Do not install into /usr or /etc.
set -eu
umask 077
export PATH=/usr/local/bin:/usr/local/sbin:/bin:/usr/sbin:/usr/bin
unset LD_PRELOAD LD_LIBRARY_PATH DBUS_SESSION_BUS_ADDRESS DBUS_SYSTEM_BUS_ADDRESS
BASE=/var/car-menu/carplay-d
# /var 空间紧张（且常满），运行包放 tmpfs（可执行、充裕）；仅 BASE/data 持久留 /var。
PKG=/tmp/cars/carplay-v5
BIN=/usr/libexec/carplay/carplay-d
CHECK=/usr/libexec/carplay/check.sh
# Accept the existing /var package layout when launched from that directory.
if [ "$(cd -- "$(dirname -- "$0")" && pwd -P)" = "$PKG" ];then
    BIN=$PKG/exec/carplay-d
    CHECK=$PKG/check.sh
    for f in /var/car-menu "$PKG" "$PKG/exec" "$BIN" "$CHECK";do
        test ! -L "$f" && test "$(stat -c %u "$f")" = 0 &&
            test -z "$(find "$f" -maxdepth 0 -perm /022 -print)" || { echo "Untrusted package path" >&2;exit 1; }
    done
fi
WEB=/usr/tesla/UI/assets/web-apps/carplay.native
DATA=$BASE/data
RUN=$PKG/run/v3
LOG=/var/log/carplay
NS=/var/run/netns/chromium
die(){ echo "CarPlay: $*" >&2;exit 1; }
test "$(id -u)" = 0 || die "requires root"
# Preserve service traversal when the first invocation creates the shared parent.
test -d /var/car-menu || mkdir -m 755 /var/car-menu
test -d "$PKG" || mkdir -m 755 "$PKG"
mkdir -p "$RUN"
test ! -L "$RUN" && test "$(stat -c '%u:%a' "$RUN")" = 0:700 || die "unsafe runtime directory"
cd /
exec 9>"$RUN/lock"
flock -n 9 || die "busy"

# Check both the original process start time and the executable. Never kill by name.
own(){
    test -s "$RUN/pid" || return 1
    read -r pid birth <"$RUN/pid" || return 1
    [[ "$pid" =~ ^[1-9][0-9]*$ ]] && test -r "/proc/$pid/stat" &&
    test "$(awk '{print $22}' "/proc/$pid/stat" 2>/dev/null)" = "$birth" &&
    test "$(readlink "/proc/$pid/exe" 2>/dev/null)" = "$BIN"
}
stop(){
    if own; then
        kill -TERM "$pid" || return 1
        for n in {1..50};do own || break; sleep .2;done
        if own;then die "receiver still running";fi
    fi
    rm -f "$RUN/pid" "$RUN/log.pipe"
    echo "CarPlay stopped. Data retained."
}
case "${1:-start}" in
    stop) stop;exit 0;;
    start) ;;
    *) die "expected start or stop";;
esac
powered(){
    /bin/bash "$CHECK" front
}
state(){
    set -o pipefail
    nsenter --net="$NS" curl -q --noproxy '*' -fs --max-time 2 http://127.0.0.1:49530/api/status |
        jq -er 'select(.ok == true and .mfi.ready == true and
                     (.netns.attached_netns | index("/var/run/netns/chromium") != null)) |
                "phase=\(.phase // "unknown") transport=\(.connected_transport // "none") frames=\(.video.frames_total // 0)"'
}
if own;then
    powered || die "receiver exists but front Bluetooth is unavailable"
    status=$(state) && test -n "$status" || die "receiver exists but status is unavailable"
    echo "CarPlay receiver already running pid=$pid $status"
    exit 0
fi
test -x "$BIN" && test -f "$WEB/http/index.html" && test -r "$WEB/webapp.json" || die "incomplete application image"
# The selected stack and the controller published by udev must both be ready.
case "$(/usr/bin/bt-type)" in
    bluez-qca)
        test -c /dev/ttyBT && test -d /sys/bus/platform/devices/BTQC6595:00 &&
            test ! -d /sys/bus/platform/devices/TCU0001:00 || die "local QCA UART or board mismatch"
        export CARPLAY_SAP_BACKEND=standalone ;;
    bluez-tcu) export CARPLAY_SAP_BACKEND=tcu ;;
    qca|qca-*) die "Synergy selected, front BlueZ is unavailable" ;;
    *) die "unsupported front Bluetooth profile" ;;
esac
powered || die "front Bluetooth not powered or unavailable"
/sbin/chpst -u bt /bin/sh -c 'test -x "$1"' _ "$BIN" || die "receiver executable not accessible to bt"
test -f "$NS" || die "Chromium is not initialized yet"
for u in bt tesla log;do id "$u" >/dev/null || die "missing service account";done
for dir in /var/car-menu "$BASE";do
    test ! -L "$dir" || die "unexpected symlink"
    test -d "$dir" || mkdir -m 755 "$dir"
    test "$(stat -c %u "$dir")" = 0 || die "unexpected directory owner"
    test -z "$(find "$dir" -maxdepth 0 -perm /022 -print)" || die "untrusted parent directory"
done
for dir in "$DATA" "$DATA/offline-mfi" "$LOG";do
    test ! -L "$dir" || die "unexpected symlink"
    test -d "$dir" || mkdir -m 700 "$dir"
done
test -z "$(find "$DATA" \( -type l -o -type f -links +1 \) -print -quit)" || die "linked data file"
# Car-native MFi: this build authenticates via the vehicle's built-in MFi
# coprocessor (/dev/i2c-2 @ 0x10), so offline identity files are NOT required.
# Make the coprocessor bus reachable by the receiver and leave it for the daemon.
if test -c /dev/i2c-2;then chgrp bt /dev/i2c-2 2>/dev/null||true; chmod 0660 /dev/i2c-2 2>/dev/null||true; fi
if test ! -e "$DATA/prefs.json";then
    printf '%s\n' '{"mode":"wireless","width":1180,"height":1040,"width_mm":240,"fps":60,"hevc":false,"tesla_bt_audio_bypass":true,"statusbar_visible":false}' >"$DATA/prefs.json"
fi
chown -R bt:bt "$DATA"
chmod 700 "$DATA" "$DATA/offline-mfi"
chmod 600 "$DATA/prefs.json" 2>/dev/null||true
chmod 600 "$DATA/offline-mfi/"identity.pk8 "$DATA/offline-mfi/"certificate.p7b 2>/dev/null||true
/sbin/chpst -u bt /bin/sh -c 'test -w "$1"' _ "$DATA" || die "receiver data inaccessible"
# svlogd opens its current directory. Start there, as log, and cap rotation.
test ! -L "$LOG/config" || die "unexpected log config"
chown log:log "$LOG"
chmod 700 "$LOG"
/sbin/chpst -u log /bin/sh -c 'printf "s262144\nn2\n" >"$1/config"' _ "$LOG"
rm -f "$RUN/log.pipe"
mkfifo -m 600 "$RUN/log.pipe"
(cd "$LOG" && exec nohup /sbin/chpst -u log /sbin/svlogd -tt "$LOG") <"$RUN/log.pipe" >/dev/null 2>"$RUN/logger.err" 9>&- &
logger_pid=$!
export CARPLAY_DATA_DIR="$DATA" HOME="$DATA"
nohup "$BIN" --vehicle </dev/null >"$RUN/log.pipe" 2>&1 9>&- &
pid=$!
birth=$(awk '{print $22}' "/proc/$pid/stat") || die "launch failed"
echo "$pid $birth" >"$RUN/pid"
for n in {1..35};do
    kill -0 "$pid" 2>/dev/null && kill -0 "$logger_pid" 2>/dev/null || break
    if own && test -e "$LOG/current" && status=$(state) && test -n "$status";then
        if ! powered;then stop;die "front Bluetooth lost during startup";fi
        echo "CarPlay receiver started pid=$pid $status"
        exit 0
    fi
    sleep .4
done
if ! kill -0 "$logger_pid" 2>/dev/null && test -s "$RUN/logger.err";then
    head -c 512 "$RUN/logger.err" >&2
    echo "CarPlay: logging process exited" >&2
fi
stop
die "receiver not ready; see $LOG/current"
