#!/bin/sh
# Install or upgrade one foreground runit service, including its media workers.
set -eu
PATH=/sbin:/usr/sbin:/bin:/usr/bin${PATH:+:$PATH}
export PATH
base=/tmp/allplay-tesla
[ "$(id -u)" = 0 ] || exit 1

# Only the observer uses the SSH terminal. The restart owns a separate session
# and writes directly to a regular file, even after the observer disappears.
case ${1-} in
    --restart-log="$base"/.restart_media.??????)
        tmp=${1#--restart-log=}
        shift
        ;;
    *)
        tmp=$(mktemp "$base/.restart_media.XXXXXX")
        exec 3<"$tmp"
        # Serialize upgrades without holding the lock for the service lifetime.
        setsid -f -w flock -n -o -E 75 "$base" /bin/sh "$0" "--restart-log=$tmp" "$@" \
            </dev/null >>"$tmp" 2>&1 3<&- &
        observer=$!
        while command kill -0 "$observer" 2>/dev/null; do
            cat <&3 || break
            sleep 0.1
        done
        rc=0
        wait "$observer" || rc=$?
        cat <&3 || :
        rm -f "$tmp"
        if [ "$rc" = 75 ]; then echo "AllPlay restart already in progress" >&2; fi
        exit "$rc"
        ;;
esac

log=$base/restart_media.log
if [ -d "$log" ] || [ -L "$log" ] || ! mv -f "$tmp" "$log"; then
    rm -f "$tmp"
fi
trap 'status=$?; echo "restart_media exit=$status"; exit "$status"' EXIT
runtime=/run/allplay-tesla
service=$runtime/sv/allplay
state=/run/service/allplay
rsv=/run/runit/runsvdir
modes=/etc/sv/run-modes
helper=/sbin/runmode_helper
mountinfo=/proc/self/mountinfo
programs="allplay-usb allplay-rootd carplay-allplay carplay-view"
user=tesla:tesla:pipewire:audio

fail() { echo "$*" >&2; exit 1; }
[ "$#" = 0 ] || fail "Usage: restart_media.sh"
[ -d "$rsv/current" ] && [ -d "$modes" ] && command -v sv >/dev/null &&
    pgrep -x runsvdir >/dev/null || fail "System runit is unavailable"
case ${ALLPLAY_BT_ADAPTER:-auto} in auto|front|rear) ;; *) fail "Invalid ALLPLAY_BT_ADAPTER" ;; esac
case ${ALLPLAY_MIC-on} in on|off) ;; *) fail "Invalid ALLPLAY_MIC" ;; esac
case ${ALLPLAY_PACING-on} in on|off) ;; *) fail "Invalid ALLPLAY_PACING" ;; esac

allow_exec() {
    if [ -x /usr/bin/xpin ] && [ -e /sys/kernel/security/xpin/control ]; then
        /usr/bin/xpin exceptions add -i "$1" || :
    fi
}

# Keep the original mode contents (including services registered by others).
# Build the shadow first. Replace only runtime links, never the firmware tree.
link_mode() {
    [ -L "$rsv/$1" ] || fail "Expected a runit symlink: $1"
    ln -s "$runtime/run-modes/$2" "$rsv/.allplay.$$.link"
    mv -Tf "$rsv/.allplay.$$.link" "$rsv/$1"
}

# Match the system services: sv opens its control FIFOs under /run/service.
# Keep the live runsv lock and FIFOs if an earlier registration timed out.
prepare_supervise() {
    src=$service/supervise
    dest=$state/supervise
    [ ! -L "$state" ] && [ ! -L "$dest" ] || fail "Unexpected allplay state link"
    mkdir -p "$state"
    if [ -L "$src" ]; then
        [ "$(readlink "$src")" = "$dest" ] || fail "Unexpected allplay supervise link"
    elif [ -e "$src" ]; then
        [ -d "$src" ] && [ ! -e "$dest" ] || fail "Conflicting allplay supervise directories"
        mv -T "$src" "$dest"
    fi
    mkdir -p "$dest"
    if [ ! -L "$src" ]; then ln -s "$dest" "$src"; fi
}

register_service() {
    mkdir -p "$runtime/run-modes"
    current=$(readlink -f "$rsv/current")
    default=$(readlink -f "$rsv/default")
    current_mode=
    default_mode=
    for dir in "$modes"/*; do
        [ -d "$dir" ] || continue
        mode=${dir##*/}
        [ -L "$rsv/$mode" ] || fail "Missing runit mode link: $mode"
        src=$(readlink -f "$rsv/$mode")
        [ -d "$src" ] || fail "Missing runit mode: $mode"
        [ "$src" != "$current" ] || current_mode=$mode
        [ "$src" != "$default" ] || default_mode=$mode
        dest=$runtime/run-modes/$mode
        if [ -e "$src/allplay" ] || [ -L "$src/allplay" ]; then
            [ "$(readlink "$src/allplay")" = "$service" ] ||
                fail "Conflicting allplay service in $mode"
        fi
        if [ "$src" != "$dest" ]; then
            stage=$(mktemp -d "$runtime/run-modes/.stage.XXXXXX")
            cp -a "$src/." "$stage/"
            ln -sfn "$service" "$stage/allplay"
            if [ -d "$dest" ]; then
                mv -T "$dest" "$stage.old"
            fi
            mv -T "$stage" "$dest"
        elif [ ! -L "$dest/allplay" ]; then
            ln -s "$service" "$dest/allplay"
        fi
    done
    [ -n "$current_mode" ] && [ -n "$default_mode" ] || fail "Unknown runit mode"
    [ "$(readlink -f "$rsv/current")" = "$current" ] || fail "Run mode changed during setup"
    for dir in "$modes"/*; do
        [ -d "$dir" ] || continue
        mode=${dir##*/}
        if [ "$(readlink -f "$rsv/$mode")" != "$runtime/run-modes/$mode" ]; then
            link_mode "$mode" "$mode"
        fi
    done
    link_mode default "$default_mode"
    link_mode current "$current_mode"
}

exe_matches() {
    case "$(readlink "/proc/$1/exe" 2>/dev/null)" in
        "$base/bin/$2"|"$base/bin/$2 (deleted)") return 0 ;;
    esac
    return 1
}

# One-time migration from packages predating runit. Only the three verified
# former top-level processes are eligible; the old parent owns both workers.
retire_legacy() {
    legacy=
    for name in carplay-supervisor allplay-rootd allplay-usb; do
        comm=$name
        [ "$name" != carplay-supervisor ] || comm=carplay-supervi
        for pid in $(pgrep -P 1 -x "$comm" || :); do
            exe_matches "$pid" "$name" || fail "Unrecognized legacy $name pid=$pid"
            legacy="$legacy $pid"
        done
    done
    [ -n "$legacy" ] || return 0
    echo "Migrating previous AllPlay deployment to runit"
    kill -TERM $legacy || :
    for pid in $legacy; do
        n=0
        while kill -0 "$pid" 2>/dev/null; do
            n=$((n + 1))
            [ "$n" -lt 300 ] || fail "Previous AllPlay deployment did not stop"
            sleep 0.1
        done
    done
}

# Drop all bind layers on the helper once runit has taken over. The factory
# file stays on the read-only root filesystem and needs no replacement.
restore_runmode_helper() {
    layers=$(awk -v path="$helper" '$5 == path {n++} END {print n+0}' "$mountinfo")
    [ "$layers" -gt 0 ] || return 0
    while [ "$layers" -gt 0 ]; do
        umount "$helper" || fail "Cannot unmount $helper"
        layers=$((layers - 1))
    done
    [ -x "$helper" ] || fail "Missing factory $helper"
    echo "Restored factory $helper"
}

# A first install with broken media dependencies can still export diagnostics.
# An existing service stays completely untouched on a failed preflight.
preflight() {
    for program in $programs; do
        [ -x "$base/bin/$program" ] || { echo "Missing or non-executable $program" >&2; return 1; }
    done
    [ -r "$base/apps/AllPlayView/libAllPlayView.so" ] ||
        { echo "Missing AllPlayView plugin" >&2; return 1; }
    export PIPEWIRE_RUNTIME_DIR=/var/run/pipewire PIPEWIRE_CONFIG_NAME=client.conf
    timeout 4 /sbin/chpst -u "$user" /usr/bin/pw-cli ls Node | grep -F 'node.name = "mediaserver"' >/dev/null ||
        { echo "No accessible PipeWire mediaserver sink" >&2; return 1; }
    timeout 4 /sbin/chpst -u "$user" /usr/bin/audioctl stream-dump | grep -qx 'ok' ||
        { echo "Cannot read native audiod stream state" >&2; return 1; }
}

diagnostics=0
if ! preflight; then
    [ ! -e "$service/run" ] && [ -x "$base/bin/allplay-usb" ] || exit 1
    if pgrep -x allplay-usb >/dev/null; then exit 1; fi
    diagnostics=1
fi

mkdir -p "$service"
chmod 755 "$runtime" "$runtime/sv" "$service"
if [ ! -e "$service/run" ]; then : > "$service/down"; fi
{
    echo '#!/bin/sh'
    echo 'set -eu'
    echo 'PATH=/sbin:/usr/sbin:/bin:/usr/bin; export PATH'
    echo "cd $base/bin"
    if [ "$diagnostics" = 1 ]; then
        echo 'exec ./allplay-usb </dev/null >>/run/allplay-usb.log 2>&1'
    else
        echo "export ALLPLAY_BT_ADAPTER=${ALLPLAY_BT_ADAPTER:-auto} ALLPLAY_MIC=${ALLPLAY_MIC-on} ALLPLAY_PACING=${ALLPLAY_PACING-on}"
        echo 'exec ./allplay-rootd --service </dev/null >>../rootd.log 2>&1'
    fi
} > "$service/run.new"
chmod 755 "$service/run.new"
allow_exec "$service/run.new"
for program in $programs; do
    if [ -x "$base/bin/$program" ]; then allow_exec "$base/bin/$program"; fi
done
prepare_supervise
register_service
# runsvdir scans /service asynchronously. A stale supervise/ directory
# alone does not prove that a live runsv owns this service.
n=0
until status=$(sv status "$service" 2>&1); do
    n=$((n+1))
    [ "$n" -lt 120 ] || fail "Cannot query allplay with sv: $status"
    sleep 0.1
done
if [ "$diagnostics" = 0 ]; then retire_legacy; fi
sv -w 35 stop "$service"
if [ "$diagnostics" = 0 ]; then
    mkdir -p "$base/phone-state"
    chown -R 0:0 "$base"
    chown -R tesla:tesla "$base/phone-state"
    chmod 700 "$base/phone-state"
fi
mv -f "$service/run.new" "$service/run"
rm -f "$service/down"
sv -w 10 start "$service"
[ "$diagnostics" = 0 ] || fail "Only AllPlay USB diagnostics started"

# The service publishes its own PIDs after the first complete frame. Verify
# the runsv generation and child relationships without reading across UIDs.
n=0
while [ "$n" -lt 150 ]; do
    sleep 0.1
    n=$((n+1))
    [ -s "$runtime/ready" ] && read -r rootd usb rx view <"$runtime/ready" || continue
    [ "$rootd" = "$(cat "$service/supervise/pid")" ] || continue
    [ "$(cat "/proc/$rootd/comm" 2>/dev/null)" = allplay-rootd ] || continue
    [ -S /run/allplay-rootd.sock ] || continue
    [ "$usb" = "$(pgrep -P "$rootd" -x allplay-usb)" ] || continue
    [ "$rx" = "$(pgrep -P "$rootd" -x carplay-allplay)" ] || continue
    [ "$view" = "$(pgrep -P "$rootd" -x carplay-view)" ] || continue
    cmp -s "$base/apps/AllPlayView/libAllPlayView.so" /usr/tesla/UI/apps/AllPlayView/libAllPlayView.so || continue
    ss -ltn | grep -q ':7000 ' || continue
    sv restart qtcar
    restore_runmode_helper
    echo "AllPlay service=allplay rootd=$rootd usb=$usb source=$rx view=$view"
    exit 0
done
fail "AllPlay startup failed. See $base/rootd.log and $base/media.log"
