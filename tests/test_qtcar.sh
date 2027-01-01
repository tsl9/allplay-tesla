#!/bin/sh
# Only for test_allplay_native.sh --qtcar. Build an independent UI fixture in
# ephemeral storage. Nothing in this host or its mock model is shipped.
set -eu
[ -e /.dockerenv ] && [ "$(id -u)" -ne 0 ] && [ "$DISPLAY" = :98 ] &&
    [ -s /firmware/etc/customer-version ] || exit 2
export LC_ALL=C
run=$PWD
host=/tmp/qtcar-host
ui=/firmware/usr/tesla/UI
ld=/firmware/lib/ld-linux-x86-64.so.2
libs=/firmware/lib:/firmware/usr/lib:/firmware/usr/lib/engines-3:$ui/lib
mkdir "$host"
cd "$host"
mkdir -p UI/bin UI/apps mesa
ln -s "$ui/assets" UI/assets
ln -s "$ui"/apps/* UI/apps/
# Generate only the undefined model objects for this exact UI build. Any
# missing service call must abort the test instead of faking a response.
"$ld" --inhibit-cache --library-path "$libs" --list "$ui/lib/libQtCarGUI.so.1" > deps
awk '/=> \/firmware\// {print $3}' deps > files
# Use the native empty indicator objects for the driver alert enums. Do
# not construct a listener or replace these objects with boolean fixtures.
printf '%s\n' "$ui/lib/libQtCarGUI.so.1" "$ui/lib/libVehicleIndicatorsDataListener.so.1" \
    "$ld" /firmware/usr/lib/libjemalloc.so.2 >> files
xargs nm -D --format=posix < files > symbols
awk '{
    split($1,n,"@")
    if ($2=="U") uses[n[1]]=1
    else if ($2!="" && $2!="w" && $2!="v") defs[n[1]]=1
}
END { for (k in uses) if (!(k in defs) && k ~ /^[A-Z_][a-zA-Z0-9_]+$/) print k }' symbols | sort > missing
grep '^[A-Z].*_' missing > model
awk 'BEGIN {print "#include <stdlib.h>\n#include <stdio.h>"}
    /^_ZN/ {printf "void %s(void){fputs(\"unexpected service call %s\\n\",stderr);abort();}\n",$1,$1; next}
    {print "unsigned long " $1 "[256];"}' missing > empty.c
cc -fPIC -c empty.c -o empty.o
c++ -std=c++14 -fPIC -rdynamic -Wall -Wextra -isystem /headers -isystem /headers/QtCore \
    -isystem /headers/QtGui -I/src/src/plugin -I/src/src/common \
    /src/tests/test_qtcar.cpp /src/src/plugin/qtcar_values.cpp /src/src/plugin/qtcar_layers.cpp empty.o -o host \
    -Wl,--allow-shlib-undefined,--no-as-needed -L/firmware/usr/lib -L"$ui/lib" \
    -l:libjemalloc.so.2 -l:libQtCarGUI.so.1 -l:libQtCarAlerts.so.1 -l:libQtCarUIFramework.so.1 \
    -l:libVehicleIndicatorsDataListener.so.1 -l:libQtCarUtils.so.1 -l:libQtGui.so.4 -l:libQtCore.so.4 -lX11

# Use the project's CPU renderer only for the virtual center display.
for lib in libEGL.so.1 libGL.so.1 libGLESv2.so.2 libgbm.so.1; do
    ln -s /qemu/qemu-mesa/"$lib".* "mesa/$lib"
done
export host ld libs
cat > probe <<'WRAPPER'
#!/bin/sh
set -eu
export LIBGL_DRIVERS_PATH=/qemu LIBGL_ALWAYS_SOFTWARE=1
export __EGL_VENDOR_LIBRARY_FILENAMES=/qemu/qemu-mesa/50_mesa.json
log=/out/qtcar-$scenario.log
ulimit -c 0
timeout 15 "$ld" --library-path "$host/mesa:/qemu/qemu-mesa:$libs" "$host/host" "$1" "$scenario" >"$log" 2>&1 ||
    { tail -24 "$log" >&2; exit 1; }
grep -E 'discovery count=|center refresh|after stock scan|Loaded library .*AllPlay|registered=|bound AllPlay|launcher lookup|native view sent' "$log"
if [ "$1" != 0 ]; then
    root="$host/UI/apps"
    case "$scenario" in explicit-tmp|tmp-rescan) root=/tmp ;; esac
    grep -Fq "from $root/AllPlayView/libAllPlayView.so " "$log"
    grep -Fq "bound AllPlayView xid=$1" "$log"
    grep -Fq "AllPlay: layout controller ready, window signals=1" "$log"
    grep -Fq '[AllPlayRequest] source=poll count=2' "$log"
    expected=ES
    if [ "$scenario" = explicit-tmp ]; then expected=ESEEE; fi
    awk -v expected="$expected" '/\[AllPlayRequest\] command=expand / { order = order "E" }
         /\[AllPlayRequest\] command=shrink / { order = order "S" }
         END { exit (order != expected) }' "$log"
    grep -Fq "AllPlay: blind spot visibility signal=1" "$log"
    grep -F "PASS native layers: cluster < AllPlay 1920x1040 < climate and driver menu < camera" "$log"
    grep -Fq "AllPlay: park assist signal=1" "$log"
    grep -Fq "AllPlay: driver alert signals=9" "$log"
    grep -Fq "AllPlay: FCW signals visual=1 added=1 cleared=1" "$log"
    grep -F "PASS native forward collision notification shown and cleared" "$log"
    chime_checks=2
    if [ "$scenario" = explicit-tmp ]; then chime_checks=3; fi
    [ "$(grep -Fc 'PASS native FCW chime requests' "$log")" -eq "$chime_checks" ]
    grep -Fq "AllPlay: native touch slots=2" "$log"
    case "$scenario" in
        explicit-tmp)
            grep -F 'PASS fixed size during FCW and wheel warnings, adaptive sizing restored' "$log"
            grep -F 'PASS visual FCW without cluster text and short repeat after manual expand' "$log"
            grep -F 'PASS APP_w260 alone, delayed restore and unchanged chime requests' "$log"
            grep -F 'PASS FCW shrink and delayed restore without stopping chime' "$log"
            grep -F 'PASS manual expand held during wheel warning' "$log"
            grep -F 'PASS short FCW between layout refreshes' "$log"
            grep -F 'PASS wheel warning restore after foreground loss' "$log" ;;
        registered)
            grep -F 'PASS launcher restored, stable entry and view' "$log"
            [ "$(grep -Fc 'set app available app= AllPlay' "$log")" -eq 2 ]
            [ "$(grep -Fc "Hiding AllPlay from launcher because it's unavailable" "$log")" -eq 0 ]
            [ "$(grep -Fc 'AllPlay: restored missing launcher entry' "$log")" -eq 1 ] ;;
        tmp-rescan)
            grep -F 'PASS launcher unchanged, stable entry and view' "$log"
            [ "$(grep -Fc 'AllPlay: restored missing launcher entry' "$log")" -eq 0 ] ;;
    esac
fi
WRAPPER
chmod +x probe
# Every first scan has a fresh host. The path-free refresh comparison
# leaves its copy in the test tree. Move it out before other cases.
app=/out/build/apps/AllPlayView
scenario=empty ./probe 0
cp -R "$app" "$host/staged"
scenario=center-refresh ./probe 0
mv UI/apps/AllPlayView "$host/center-test-complete"
cp -R "$app" /tmp/AllPlayView
scenario=tmp-default ./probe 0
(cd "$run" && scenario=tmp-rescan sh /src/tests/test_allplay_preview.sh --qtcar-native "$host/probe")
(cd "$run" && scenario=explicit-tmp sh /src/tests/test_allplay_preview.sh --qtcar-native "$host/probe")
mv /tmp/AllPlayView "$host/explicit-test-complete"
for dir in "$HOME/.Tesla/apps" "$HOME/.Tesla/car/apps" "$HOME/.local/share/applications" "$HOME/apps"; do
    mkdir -p "$dir"
    cp -R "$app" "$dir/"
done
scenario=stock ./probe 0
cp -R "$app" UI/apps/
cd "$run"
scenario=registered sh /src/tests/test_allplay_preview.sh --qtcar-native "$host/probe"
echo 'PASS QtCar native discovery, app view registration, external window binding and multi-touch'
