#!/bin/sh
# Local Docker only. Nothing is uploaded to a guest or vehicle.
set -eu
mode=${1:-}
case "$#:$mode" in
    0:|1:--qtcar) ;;
    *) echo "Usage: $0 [--qtcar]" >&2; exit 2 ;;
esac
cd "$(dirname "$0")"
project=$(cd .. && pwd -P)
[ "$(id -u)" -ne 0 ] || { echo 'Run as a regular user' >&2; exit 1; }
archive=${ROOTFS_TAR:-../rootfs_dump/rootfs.extracted.tar}
[ -r "$archive" ] || { echo "Cannot read $archive" >&2; exit 1; }
out="$project/build/integration"
mkdir -p "$out"
# Keep the ordinary loopback build independent of Qt headers and Mesa.
set --
icon=/src/assets/allplay.png
if [ "$mode" = --qtcar ]; then
    : "${QT4_INCLUDE:?Set QT4_INCLUDE to the Qt 4.8 include directory}"
    headers=$(cd "$QT4_INCLUDE" && pwd -P)
    [ -r "$headers/QtCore/QString" ] && [ -r "$headers/QtGui/QApplication" ] ||
        { echo "Expected QtCore/QString and QtGui/QApplication in $headers" >&2; exit 1; }
    mesa=$(cd "${QEMU_MESA_DIR:-../qemu-port/initrd/initramfs/patch/qemu-mesa}" && pwd -P)
    set -- -v "$headers:/headers:ro" -v "$mesa:/qemu/qemu-mesa:ro" --tmpfs /var/spool:mode=1777
    launcher_icon="$project/assets/allplay.png"
    if [ -n "${CARPLAY_ICON_PNG:-}" ]; then
        [ "$CARPLAY_ICON_PNG" -ef "$out/allplay.png" ] || cp "$CARPLAY_ICON_PNG" "$out/allplay.png"
        icon=/out/allplay.png
        launcher_icon="$out/allplay.png"
    fi
    set -- "$@" -v "$launcher_icon:/usr/tesla/UI/apps/AllPlayView/allplay.png:ro"
fi
tmp=$(mktemp -d "$out/test.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' HUP INT TERM
mkdir "$tmp/fw"
# Avoid case-colliding subdirectories in the firmware. Only the QtCar host
# needs the UI libraries, app tree, styles, markup and launcher artwork.
tar -tf "$archive" > "$tmp/files"
grep -E '^\./(etc/customer-version|((usr/)?lib(64)?/[^/]+\.so(\.[^/]+)?)|usr/share/fonts/noto/NotoSansCJKsc-(Regular|Medium)\.otf)$' "$tmp/files" > "$tmp/list"
if [ "$mode" = --qtcar ]; then
    printf '%s\n' ./usr/lib/engines-3/libtpm2tss.so ./usr/tesla/UI/lib/ ./usr/tesla/UI/apps/ \
        ./usr/tesla/UI/assets/uiml/ ./usr/tesla/UI/assets/games.json \
        ./usr/tesla/UI/assets/day/app/ ./usr/tesla/UI/assets/day/window/ \
        ./usr/tesla/UI/assets/night/app/ ./usr/tesla/UI/assets/night/window/ >> "$tmp/list"
    grep -E '^\./usr/tesla/UI/assets/(styles-[^/]+\.conf|skin(-common)?\.conf|((day|night)/)?cursor\.png)$' \
        "$tmp/files" >> "$tmp/list"
fi
tar -xf "$archive" -C "$tmp/fw" -T "$tmp/list"
[ -s "$tmp/fw/etc/customer-version" ] ||
    { echo 'Missing or empty rootfs customer-version' >&2; exit 1; }
ffmpeg -nostdin -loglevel error -f lavfi -i testsrc2=size=1280x720:rate=30 -t 2 \
    -c:v libx264 -preset veryfast -pix_fmt yuv420p -g 30 -bf 0 -f h264 "$out/sample.h264" -y
ffmpeg -nostdin -loglevel error -f lavfi -i sine=frequency=440:sample_rate=48000:duration=2 \
    -ac 2 -c:a aac -b:a 128k -f adts "$out/tone.aac" -y
image=local/allplay-tesla:native
docker build --platform linux/amd64 -t "$image" - < "$project/Dockerfile"
# The private test bus requires a passwd entry for the unprivileged caller.
# The host uid may not be present in the container's default account list.
docker run --rm --platform linux/amd64 --network none "$image" cat /etc/passwd > "$tmp/passwd"
if ! grep -q "^[^:]*:[^:]*:$(id -u):" "$tmp/passwd"; then
    printf 'allplaytest:x:%s:%s:AllPlay:/tmp:/bin/sh\n' "$(id -u)" "$(id -g)" >> "$tmp/passwd"
fi
docker run --rm --platform linux/amd64 --network none --user "$(id -u):$(id -g)" \
    -v "$tmp/passwd:/etc/passwd:ro" \
    -v "$project:/src:ro" -v "$out:/out" \
    -v "$tmp/fw:/firmware:ro" -v "$tmp/fw/usr/share/fonts/noto:/usr/local/share/fonts/noto:ro" \
    "$@" -w /out -e HOME=/tmp -e HOLD_MS="${HOLD_MS:-26000}" -e ALLPLAY_TEST_MODE="$mode" \
    -e ALLPLAY_ICON_PNG="$icon" "$image" sh -eu -c '
        set -- -DALLPLAY_BUILD_PLUGIN=OFF
        if [ "$ALLPLAY_TEST_MODE" = --qtcar ]; then
            set -- -DALLPLAY_BUILD_PLUGIN=ON -DQT4_INCLUDE=/headers -DALLPLAY_ICON_PNG="$ALLPLAY_ICON_PNG"
        fi
        cmake -S /src -B build -DCMAKE_BUILD_TYPE=Release -DBUILD_TESTING=ON "$@"
        cmake --build build --parallel 4
        exec sh /src/tests/test_runtime.sh /out/build "$ALLPLAY_TEST_MODE"
    '
