#!/bin/sh
# Inside the isolated build container. Use the target firmware libraries for the workers.
# Python, xdotool and Xvfb remain test infrastructure.
set -eu
[ -e /.dockerenv ] && [ -s /firmware/etc/customer-version ] ||
    { echo "Use test_allplay_native.sh" >&2; exit 1; }
build=$(cd "$1" && pwd -P)
test_bin="$build/tests/bin"
mode=${2:-}
case "$mode" in
    ''|--qtcar) ;;
    *) echo "Unknown runtime test mode $mode" >&2; exit 2 ;;
esac
export DISPLAY=:98
Xvfb "$DISPLAY" -screen 0 1920x1200x24 -nolisten tcp >xvfb.log 2>&1 &
server=$!
trap 'kill "$server" 2>/dev/null || true' EXIT
run=$(mktemp -d)
ld=/firmware/lib/ld-linux-x86-64.so.2
libs=/firmware/lib:/firmware/usr/lib
for exe in carplay-allplay test-receiver-touch allplay-loopback fake_phone carplay-supervisor carplay-view allplay-rootd carplay-demo test-allplay-x11; do
    if [ "$mode" = --qtcar ] && [ "$exe" = carplay-demo ]; then continue; fi
    case "$exe" in
        allplay-rootd|carplay-allplay|carplay-view) binary="$build/bin/$exe" ;;
        *) binary="$test_bin/$exe" ;;
    esac
    "$ld" --inhibit-cache --library-path "$libs" --list "$binary" > "$exe.libs"
    if grep ' => ' "$exe.libs" | grep -v ' => /firmware/'; then
        echo "Unexpected host dependency of $exe" >&2
        exit 1
    fi
    cat > "$run/$exe" <<WRAPPER
#!/bin/sh
exec "$ld" --inhibit-cache --library-path "$libs" "$binary" "\$@"
WRAPPER
    chmod +x "$run/$exe"
done
if [ "$mode" != --qtcar ]; then
    "$run/carplay-allplay" --check
    "$run/allplay-loopback" --check
fi
"$test_bin/test-allplay-layout"
timeout 25 python3 /src/tests/test_receiver_touch.py "$run" sample.h264
timeout 45 python3 -B /src/tests/test_video_pacing.py "$run" sample.h264
timeout 35 python3 -B /src/tests/test_keyframe_recovery.py "$run" sample.h264
for test in test-event-controls test-location test-adapter-address test-hotspot test-hotspot-receiver test-rootd-adapter test-rootd-input-peers test-rootd-iap2 test-rootd-state test-rootd-wifi test-rootd-firewall test-receiver-status test-rootd-control test-rootd-devices; do
    "$ld" --inhibit-cache --library-path "$libs" "$test_bin/$test"
done
for test in test-vehicle-inputs test-rootd-adapter-bus test-rootd-profile test-rootd-pairing test-rootd-bluetooth test-rootd-reconnect; do
    dbus-run-session -- "$ld" --inhibit-cache --library-path "$libs" "$test_bin/$test" --private-bus
done
for i in $(seq 1 100); do
    if xdotool getdisplaygeometry >/dev/null 2>&1; then break; fi
    sleep .05
done
if [ "$mode" != --qtcar ]; then
    timeout 20 dbus-run-session -- "$ld" --inhibit-cache --library-path "$libs" "$test_bin/test-vehicle-phone" \
        "$run/fake_phone" sample.h264 >vehicle.log 2>&1 || { tail -60 vehicle.log; exit 1; }
    grep 'vehicle phone OK' vehicle.log
    "$ld" --inhibit-cache --library-path "$libs" "$test_bin/test-audio-route"
    timeout 20 "$ld" --inhibit-cache --library-path "$libs" "$test_bin/test-microphone" \
        "$run/fake_phone" sample.h264 >microphone.log 2>&1 || { tail -40 microphone.log; exit 1; }
    grep 'microphone OK' microphone.log
    grep -q 'Microphone source=plug:speechrec' microphone.log
    grep -Eq 'Microphone closed packets=[1-9][0-9]* peak=[1-9][0-9]*' microphone.log
    python3 /src/tests/test_carplay_view.py "$run/carplay-view" "$run/carplay-demo"
    python3 -u /src/tests/test_allplay_audio.py "$run" sample.h264 tone.aac
    python3 -u /src/tests/test_allplay.py "$run" sample.h264 tone.aac --hold-ms "${HOLD_MS:-26000}"
fi
ln -s "$PWD/sample.h264" "$run/sample.h264"
ln -s "$PWD/tone.aac" "$run/tone.aac"
export TMPDIR="$PWD"
cd "$run"
if [ "$mode" = --qtcar ]; then
    sh /src/tests/test_qtcar.sh
else
    sh /src/tests/test_allplay_preview.sh --preview
fi
