#!/bin/sh
# Run in a binary directory with sample.h264 and tone.aac. The default test
# stays offscreen, does not register a QtCar app and uses no system input.
# --qtcar-native [/absolute/path/to/probe] checks the full 1180x1020 content
# surface before streaming, then tests pixels and input without cropping.
# An optional QtCar host receives the XID and sends input after pixel verification.
set -eu
mode=${1:---preview-offscreen}
name=AllPlayLab
probe=
case "$mode" in
    --preview-offscreen|--preview) set -- "$mode" ;;
    --qtcar-native)
        [ "$#" -le 2 ] || exit 2
        if [ "$#" -eq 2 ]; then
            case "$2" in /*) probe=$2 ;; *) exit 2 ;; esac
            [ -f "$probe" ] && [ -x "$probe" ] || exit 2
        fi
        name=AllPlayView
        set -- --loopback --qtcar-native ;;
    *) exit 2 ;;
esac
: "${DISPLAY:?Set the test X display}"
[ "$(id -u)" -ne 0 ] || exit 2
logs=$(mktemp -d)
echo "Preview logs $logs"
./carplay-supervisor "$@" >"$logs/workers" 2>"$logs/receiver.log" </dev/null &
manager=$!
phone=
cleanup() {
    if [ -n "$phone" ]; then kill "$phone" 2>/dev/null || :; wait "$phone" || :; fi
    kill "$manager" 2>/dev/null || :
    wait "$manager" || :
    grep -E "$name|generation|video decoded=|audio packets=|ERR|failed|Cannot" "$logs/receiver.log" || :
    if [ -f "$logs/phone.log" ]; then
        grep -E 'PV-M4 OK|streaming finished|slot0 |press events|failed' "$logs/phone.log" || :
    fi
}
trap cleanup EXIT
trap 'exit 1' HUP TERM INT
i=0
until grep -q 'Receiver ready:' "$logs/receiver.log" && grep -q "^$name xid=" "$logs/receiver.log"; do
    i=$((i + 1))
    [ "$i" -lt 50 ] || exit 1
    sleep .1
done
port=$(sed -n 's/.*Receiver ready: .*port=\([0-9]*\).*/\1/p' "$logs/receiver.log")
xid=$(sed -n "s/^$name xid=\([0-9]*\).*/\1/p" "$logs/receiver.log")
set -- "$xid" "$logs/frame.png"
if [ "$mode" = --qtcar-native ]; then
    i=0
    until ./test-allplay-x11 --qtcar-native "$xid" >"$logs/window.log" 2>&1; do
        i=$((i + 1))
        if [ "$i" -ge 20 ]; then cat "$logs/window.log" >&2; exit 1; fi
        sleep .1
    done
    grep -q '^AllPlayView mapped 1180x1020 at ' "$logs/window.log" || {
        cat "$logs/window.log" >&2
        exit 1
    }
    if [ -n "$probe" ]; then set -- --sample-only "$@"; fi
    set -- --qtcar-native "$@"
fi
hold=3000
if [ -n "$probe" ]; then hold=8000; fi
if [ "${scenario:-}" = explicit-tmp ]; then hold=12000; fi
./fake_phone --port "$port" --h264 sample.h264 --fps 30 --aac tone.aac --hold-ms "$hold" \
    >"$logs/phone.log" 2>&1 &
phone=$!
./test-allplay-x11 "$@" > "$logs/view.log" || {
    cat "$logs/view.log"
    exit 1
}
cat "$logs/view.log"
if [ -n "$probe" ]; then "$probe" "$xid"; fi
wait "$phone"
phone=
i=0
until grep -q 'Control connection dropped' "$logs/receiver.log"; do
    i=$((i + 1))
    [ "$i" -lt 30 ] || exit 1
    sleep .1
done
actual=$(sed -n 's/^.*slot0 \([^ ]*\) slot1 \([^ ]*\).*/\1 \2/p' "$logs/phone.log")
expected=$(
    for xy in 160,90 1120,90 640,360 160,630 1120,630; do
        printf 'down(%s) up(0,0)\nup(%s) up(0,0)\n' "$xy" "$xy"
    done
    if [ -n "$probe" ]; then
        # Each HID report contains both slots. The second finger must
        # remain in slot 1 when slot 0 lifts, including its last move.
        cat <<'CONTACTS'
down(320,360) up(0,0)
down(320,360) down(960,360)
down(160,270) down(960,360)
down(160,270) down(1120,450)
up(160,270) down(1120,450)
up(160,270) down(1120,540)
up(160,270) up(1120,540)
CONTACTS
    fi
)
if [ "$actual" != "$expected" ]; then
    printf 'Expected phone contacts\n%s\nReceived phone contacts\n%s\n' "$expected" "$actual" >&2
    exit 1
fi
if [ -n "$probe" ]; then
    echo 'PASS QtCar two-finger gesture, independent motion and stable slot 1 after slot 0 release'
fi
if [ "$mode" = --qtcar-native ]; then
    grep -Fqx 'AllPlayView video_rect=1024x576+136+222' "$logs/view.log"
    echo 'PASS native content 1180x1020, video center (648,510) -> phone (640,360)'
fi
[ "$(grep -c '^generation ' "$logs/receiver.log")" = 1 ]
packets=$(sed -n 's/^.*audio streaming finished: \([0-9]*\) AAC.*/\1/p' "$logs/phone.log")
[ "$packets" -gt 0 ]
grep -q "^audio packets=$packets pcm_frames=$packets " "$logs/receiver.log"
grep -q '^video decoded=60 written=[1-9]' "$logs/receiver.log"
echo 'PASS AllPlay X11 video, five decrypted touch pairs, border exclusion, AAC decode'
if [ "$mode" = --preview ] && ! grep -q '^AllPlayLab root_position=740,80$' "$logs/view.log"; then
    echo 'Requested preview position not granted by the window manager' >&2
    exit 3
fi
