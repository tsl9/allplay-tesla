#!/usr/bin/env bash
# One configure/build path for a native amd64 host and Docker Desktop.
set -eo pipefail
root=$(cd "$(dirname "$0")/.." && pwd -P)
usage() {
    cat <<'USAGE'
Usage: scripts/build.sh [--docker|--native] [--no-plugin] [--test]
                        [--build-dir DIR] [--jobs N] [-DNAME=VALUE ...]
       scripts/build.sh --list-layout

Set QT4_INCLUDE to the directory containing QtCore/QObject. The headers must
match the Qt in the vehicle firmware: 4.8.7, or -DALLPLAY_QT_VERSION=4.x.y.
Run scripts/build-ffmpeg.sh once before a target build.
Use -DALLPLAY_USE_SYSTEM_MEDIA=ON only for a host test build.
Linux x86_64 uses the native toolchain by default. Other hosts use Docker.
--no-plugin builds the five executables only, without Qt.
--test also builds test helpers and runs CTest.
Output defaults to build/release, build/tests, build/no-plugin or
build/tests-no-plugin. --build-dir NAME selects build/NAME.
--list-layout prints the QtCar UI type layout without compiling.
USAGE
}
die() { printf '%s\n' "$*" >&2; exit 2; }

mode=docker
if [[ $(uname -s) == Linux && $(uname -m) == x86_64 ]]; then mode=native; fi
plugin=ON
testing=OFF
jobs=${CMAKE_BUILD_PARALLEL_LEVEL:-4}
out=
headers=${QT4_INCLUDE:-}
options=()
while (( $# )); do
    case "$1" in
        --docker) mode=docker ;;
        --native) mode=native ;;
        --no-plugin) plugin=OFF ;;
        --test) testing=ON ;;
        --jobs) [[ -n $2 ]] || die 'Missing --jobs value'; jobs=$2; shift ;;
        --build-dir) [[ -n $2 ]] || die 'Missing --build-dir value'; out=$2; shift ;;
        --list-layout)
            sed 's/^/-D/' "$root/cmake/qtcar.layout"
            exit 0 ;;
        -DQT4_INCLUDE=*) headers=${1#*=} ;;
        -DALLPLAY_BUILD_PLUGIN=*|-DBUILD_TESTING=*) die 'Use --no-plugin or --test' ;;
        -D?*=*) options+=("$1") ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; die "Unexpected argument: $1" ;;
    esac
    shift
done
[[ $jobs =~ ^[1-9][0-9]*$ ]] || die '--jobs requires a positive integer'
# Keep each configuration in its own cache. Docker passes the absolute
# mount point /build to the inner invocation.
out=${out#"$root/"}
if [[ $out != /* ]]; then
    out=${out#./}
    case "$out" in
        build) out= ;;
        build/*) out=${out#build/} ;;
        build-*) out=${out#build-} ;; # Legacy --build-dir build-<name>
    esac
    if [[ -z $out ]]; then
        case "$plugin:$testing" in
            ON:OFF)  out=release ;;
            ON:ON)   out=tests ;;
            OFF:OFF) out=no-plugin ;;
            OFF:ON)  out=tests-no-plugin ;;
        esac
    fi
    [[ /$out/ != */../* ]] || die 'Use a subdirectory of build/ or an absolute path'
    out=$root/build/$out
fi
if [[ $plugin == ON && -n $headers ]]; then
    [[ -f $headers/QtCore/QObject ]] || die 'QT4_INCLUDE must contain QtCore/QObject'
    headers=$(cd "$headers" && pwd -P)
fi
mkdir -p "$out"
out=$(cd "$out" && pwd -P)
[[ $root/ != "$out/"* && $out != "$root/build" ]] || die 'Choose a separate build subdirectory'

if [[ $mode == docker ]]; then
    image=${ALLPLAY_BUILD_IMAGE:-local/allplay-tesla:native}
    command -v docker >/dev/null || die 'Docker is required for --docker'
    if ! docker image inspect "$image" >/dev/null 2>&1; then
        docker build --platform linux/amd64 -t "$image" - < "$root/Dockerfile"
    fi
    run=(docker run --rm --platform linux/amd64 --network none)
    mounts=(-v "$root:/src:ro" -v "$out:/build" -e HOME=/tmp --user "$(id -u):$(id -g)")
    args=(--native --build-dir /build --jobs "$jobs")
    if [[ $plugin == OFF ]]; then
        args+=(--no-plugin)
    elif [[ -n $headers ]]; then
        mounts+=(-v "$headers:/headers:ro" -e QT4_INCLUDE=/headers)
    fi
    if [[ $testing == ON ]]; then
        # dbus-run-session looks up the calling uid inside the container.
        accounts=$(mktemp "$out/.build-passwd.XXXXXX")
        trap 'rm -- "$accounts"' EXIT
        "${run[@]}" "$image" cat /etc/passwd > "$accounts"
        if ! grep -q "^[^:]*:[^:]*:$(id -u):" "$accounts"; then
            printf 'allplaytest:x:%s:%s:AllPlay:/tmp:/bin/sh\n' "$(id -u)" "$(id -g)" >> "$accounts"
        fi
        mounts+=(-v "$accounts:/etc/passwd:ro")
        args+=(--test)
    fi
    "${run[@]}" "${mounts[@]}" "$image" bash /src/scripts/build.sh "${args[@]}" "${options[@]}"
    exit 0
fi

[[ $(uname -s) == Linux && $(uname -m) == x86_64 ]] || die 'Use --docker on this host'
if [[ $plugin == ON && -n $headers ]]; then options+=("-DQT4_INCLUDE=$headers"); fi
cmake -S "$root" -B "$out" -DCMAKE_BUILD_TYPE=Release \
    -DALLPLAY_BUILD_PLUGIN="$plugin" -DBUILD_TESTING="$testing" \
    -U'ALLPLAY_*_OFFSET' -UALLPLAY_VIEW_SIZE -UALLPLAY_USE_SYSTEM_MEDIA -UALLPLAY_QT_VERSION -UALLPLAY_QTCAR_PROFILE \
    -U'ALLPLAY_QTCAR_*_BUILD_ID' "${options[@]}"
cmake --build "$out" --parallel "$jobs"
if [[ $testing == ON ]]; then
    (cd "$out" && ctest --output-on-failure)
fi
