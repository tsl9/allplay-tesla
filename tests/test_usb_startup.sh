#!/bin/sh
# No host services, root privileges or live media devices required.
set -eu
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export sandbox=$tmp
mkdir -p "$tmp/bin" "$tmp/rsv" "$tmp/modes/infotainment" "$tmp/modes/sentry" "$tmp/apps/AllPlayView"
touch "$tmp/apps/AllPlayView/libAllPlayView.so" "$tmp/modes/infotainment/qtcar"
ln -s "$tmp/modes/infotainment" "$tmp/rsv/infotainment"
ln -s "$tmp/modes/sentry" "$tmp/rsv/sentry"
ln -s "$tmp/modes/infotainment" "$tmp/rsv/default"
ln -s "$tmp/modes/sentry" "$tmp/rsv/current"
ln -s /etc/sv/thirdparty "$tmp/modes/sentry/thirdparty"
for name in allplay-usb carplay-allplay carplay-view allplay-rootd; do
    touch "$tmp/bin/$name"
    chmod +x "$tmp/bin/$name"
done

# Intercept any command that would touch the host. Exercise the actual
# registration, detached deployment, preflight, logging and locking logic.
cat >"$tmp/restart" <<'STUB'
id() { echo 0; }
chown() { :; }
pgrep() { [ "$*" = "-x runsvdir" ] && [ "$failure" != norunit ]; }
sv() { echo "$*" >> "$sandbox/events"; }
umount() {
    [ "$#" = 1 ] && [ "$1" = "$sandbox/runmode_helper" ] || exit 99
    echo "umount $1" >> "$sandbox/events"
    [ "$failure" != busy ] || return 1
    awk -v path="$1" '$5 == path && !removed {removed=1; next} {print}' \
        "$sandbox/mountinfo" > "$sandbox/remaining"
    mv "$sandbox/remaining" "$sandbox/mountinfo"
}
timeout() {
    tool=${5##*/}
    echo "$tool" >>"$sandbox/events"
    [ "$tool" != "$failure" ] || return 1
    case "$tool" in
        pw-cli) echo 'node.name = "mediaserver"' ;;
        audioctl) echo ok ;;
        *) exit 99 ;;
    esac
}
STUB
sed -e 's|^base=.*|base="$sandbox"|' -e 's|^runtime=.*|runtime="$sandbox/runtime"|' \
    -e 's|^state=.*|state="$sandbox/service/allplay"|' \
    -e 's|^helper=.*|helper="$sandbox/runmode_helper"|' -e 's|^mountinfo=.*|mountinfo="$sandbox/mountinfo"|' \
    -e 's|^rsv=.*|rsv="$sandbox/rsv"|' -e 's|^modes=.*|modes="$sandbox/modes"|' \
    -e 's|^    if \[ -x /usr/bin/xpin .*|    if false; then|' \
    -e '/^# The service publishes/,$ { /^    restore_runmode_helper$/!d; }' "$1" >>"$tmp/restart"
cat >>"$tmp/restart" <<'STUB'
echo "preflight ready"
if [ "$failure" = disconnect ]; then
    n=0
    while [ ! -f "$sandbox/continue" ]; do
        n=$((n+1))
        [ "$n" -lt 100 ] || exit 98
        sleep 0.1
    done
fi
echo "restart complete"
STUB
! grep -Eq 'patch_runmode_helper|orphaned_pids|mount --bind|nohup|--background' "$1" || exit 1
python3 - "$tmp" <<'PY'
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

base = Path(sys.argv[1])
log = base / "restart_media.log"
events = base / "events"
rsv = base / "rsv"
service = base / "runtime/sv/allplay"
supervise = service / "supervise"
state = base / "service/allplay/supervise"
helper = base / "runmode_helper"
helper.write_text("#!/bin/sh\n")
helper.chmod(0o755)
mountinfo = base / "mountinfo"
unrelated = f"54 1 0:22 /other {helper}.other rw - tmpfs tmpfs rw\n"
overlay = f"55 1 0:22 /runmode_helper.ABC123//deleted {helper} rw - tmpfs tmpfs rw\n"
mountinfo.write_text(unrelated + overlay)
run = service / "run"
args = ["/bin/sh", "./restart"]

def invoke(failure, status=1, check_log=True):
    events.write_text("")
    result = subprocess.run(args, cwd=base, env=dict(os.environ, failure=failure),
                            timeout=6, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    assert result.returncode == status, (failure, result.stdout)
    if check_log:
        assert result.stdout == log.read_bytes(), result.stdout
    return result.stdout

assert b"runit is unavailable" in invoke("norunit")
assert not service.exists()
missing = base / "bin/carplay-allplay"
missing.chmod(0o644)
assert b"Only AllPlay USB diagnostics started" in invoke("missing")
assert supervise.is_symlink() and supervise.samefile(state)
assert "exec ./allplay-usb " in run.read_text()
assert not (service / "down").exists()
missing.chmod(0o755)
assert b"mediaserver sink" in invoke("pw-cli")
assert events.read_text() == "pw-cli\n"
assert b"audiod stream" in invoke("audioctl")
assert events.read_text() == "pw-cli\naudioctl\n"
assert "exec ./allplay-usb " in run.read_text()
assert mountinfo.read_text() == unrelated + overlay

def verify_modes():
    assert (rsv / "current").resolve() == (rsv / "sentry").resolve()
    assert (rsv / "default").resolve() == (rsv / "infotainment").resolve()
    assert os.readlink(rsv / "sentry/thirdparty") == "/etc/sv/thirdparty"
    assert (rsv / "infotainment/qtcar").exists()
    for mode in ["sentry", "infotainment"]:
        assert (rsv / mode / "allplay").resolve() == service
        assert not (base / "modes" / mode / "allplay").exists()
    assert list(service.parent.iterdir()) == [service]

verify_modes()
# Simulate runsv having attached to the old layout before sv could query it.
supervise.unlink()
state.rename(supervise)
os.mkfifo(supervise / "ok")
fifo = (supervise / "ok").stat().st_ino
state.mkdir()
assert b"Conflicting allplay supervise" in invoke("normal")
assert (supervise / "ok").stat().st_ino == fifo
state.rmdir()
assert b"Cannot unmount" in invoke("busy")
assert mountinfo.read_text() == unrelated + overlay
mountinfo.write_text(unrelated + overlay + f"56 1 0:22 /other {helper} rw - tmpfs tmpfs rw\n")
assert b"Restored factory" in invoke("normal", 0)
assert events.read_text().splitlines()[-2:] == [f"umount {helper}"] * 2
assert mountinfo.read_text() == unrelated
invoke("normal", 0)
assert supervise.is_symlink() and supervise.samefile(state)
assert (state / "ok").stat().st_ino == fifo
assert "exec ./allplay-rootd --service " in run.read_text()
assert "carplay-supervisor" not in run.read_text()
subprocess.run(["sh", "-n", run], check=True)
assert events.read_text().splitlines()[-3:] == [
    f"status {service}", f"-w 35 stop {service}", f"-w 10 start {service}"]
before = run.read_bytes()
assert b"mediaserver sink" in invoke("pw-cli")
assert run.read_bytes() == before and events.read_text() == "pw-cli\n"

# A conflicting log path must not cause writes through a symbolic link.
previous = log.rename(base / "previous")
log.symlink_to(previous)
saved = previous.read_bytes()
invoke("audioctl", check_log=False)
assert previous.read_bytes() == saved
log.unlink()

def logged(text):
    for _ in range(120):
        if log.is_file() and text in log.read_text():
            return
        time.sleep(0.04)
    raise AssertionError(text)

with subprocess.Popen(args, cwd=base, env=dict(os.environ, failure="disconnect"),
                      start_new_session=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as caller:
    logged("preflight ready")
    assert log.stat().st_mode & 0o777 == 0o600
    os.killpg(caller.pid, signal.SIGHUP)
    caller.communicate(timeout=3)
    assert caller.returncode == -signal.SIGHUP
    assert b"already in progress" in invoke("normal", 75, False)
    (base / "continue").touch()
    logged("restart complete\nrestart_media exit=0\n")

invoke("normal", 0)
verify_modes()
assert (supervise / "ok").stat().st_ino == fifo
assert not list(base.glob(".restart_media.*"))
print("PASS one runit service, USB fallback, idempotence, preflight, SSH disconnect, locking")
PY
