#!/bin/bash
# Read-only. Run while the foreground app is fully open. /var layout view:
# same checks as v5 but paths come from /var/car-menu/carplay-v5.
export PATH=/usr/local/bin:/usr/local/sbin:/bin:/sbin:/usr/bin:/usr/sbin
unset LD_PRELOAD LD_LIBRARY_PATH
fail=0
check(){ local label="$1";shift; if "$@" >/dev/null 2>&1; then echo "OK   $label";else echo "MISS $label";fail=1;fi; }
run=/opt/games/run
name=WebApp.carplay.native
web=/usr/tesla/UI/assets/web-apps/carplay.native
ns=/var/run/netns/chromium
geo="$run/i2v/chromium.touch-$name-cid.geometry"
vars="$run/tidk/chromium/tidk.vars"
fetch(){ nsenter --net="$ns" curl -q --noproxy '*' --max-time 3 -fs "http://127.0.0.1:$1"; }
kind=$(/usr/bin/bt-type 2>/dev/null) || kind=unknown
hci=$(cat /var/run/btd/bt-front 2>/dev/null)
front(){
    case "$kind" in
        bluez-qca) test -c /dev/ttyBT && test -d /sys/bus/platform/devices/BTQC6595:00 &&
            test ! -d /sys/bus/platform/devices/TCU0001:00 || return 1 ;;
        bluez-tcu) ;;
        *) return 1 ;;
    esac
    [[ "$hci" =~ ^hci[0-9]+$ ]] && test -d "/sys/class/bluetooth/$hci"
}
adapter(){
    /sbin/chpst -u bt /usr/bin/gdbus call --system --timeout 3 --dest org.bluez \
        --object-path "/org/bluez/$hci" --method org.freedesktop.DBus.Properties.Get \
        org.bluez.Adapter1 Powered | grep -qw true
}
radio(){
    echo "INFO bt-type=$kind"
    if front; then
        echo "OK   front $hci"
        check "BlueZ front powered (bt)" adapter
    else
        case "$kind" in
            qca|qca-*) echo "MISS Synergy selected, no front BlueZ profile" ;;
            *) echo "MISS unsupported profile, missing UART or stale front controller" ;;
        esac
        fail=1
    fi
    if [ -d /sys/devices/platform/QCA6595:00 ]; then echo "INFO Wi-Fi QCA6595 present";fi
    if [ "$kind" = bluez-qca ] || [ "$kind" = qca ]; then
        echo "INFO QCA independent AP; stock wpa_supplicant, no bridge"
        local info
        if info=$(/usr/sbin/iw dev 2>/dev/null); then
            printf '%s\n' "$info" | awk '$1=="Interface"{n=$2} $1=="type"{print "INFO radio",n,$2} $1=="channel"{print "INFO channel",$2} END{if(!n)print "WAIT no Wi-Fi interface reported"}'
        else
            echo "MISS iw dev not readable";fail=1
        fi
        /usr/sbin/iw list 2>/dev/null | awk '$1=="*" && $2=="AP"{seen=1} END{print seen ? "INFO AP mode advertised" : "INFO AP capability not confirmed"}'
        check "supplicant AP mode" /bin/bash -c 'gdbus call --system --timeout 3 --dest fi.w1.wpa_supplicant1 --object-path /fi/w1/wpa_supplicant1 --method org.freedesktop.DBus.Properties.Get fi.w1.wpa_supplicant1 Capabilities | grep -qw ap'
        echo "INFO driver concurrency verified only by starting AP"
    fi
}
receiver(){ fetch 49530/api/status | jq -e '.ok and .mfi.ready'; }
policy(){ iptables -S "$1" | grep -F -- "$2" | grep -F '7000,7011,7012' | grep -F '192.168.22.3-192.168.22.254' | grep -F -- '-j ACCEPT'; }
if [ "${1:-}" = front ]; then
    front && adapter || exit 1
    exit 0
fi
radio
if [ "${1:-}" = radio ]; then exit "$fail"; fi
if [ "$kind" = bluez-tcu ]; then
check "wlan1 inbound policy" policy WLAN1_INPUT '-i wlan1'
check "wlan1 response policy" policy WLAN1_OUTPUT '-o wlan1'
fi
check "WebApp files" test -r "$web/http/index.html"
check "Chromium namespace" test -f "$ns"
check "receiver and identity" receiver
check "active application" grep -Fxq "$web" "$run/chromium/config.active"
check "WebApp local HTTP" fetch 29941/
check "TIDK window" grep -Fxq "TIDK_WINDOW_NAME=$name" "$vars"
check "TIDK input" grep -Fxq "TIDK_TOUCH_DEVICE_NAME=touch-$name" "$vars"
check "virtual touchscreen" test -c "/dev/input/by-name/touch-$name"
check "visible CID area" awk '$4=="cid" && $8>0 && $9>0 {seen=1} END{exit !seen}' "$geo"
if test -r "$geo";then awk '$4=="cid" || $4=="window"{print $4,$6,$7,$8,$9}' "$geo";fi
if [ "$kind" = bluez-tcu ];then
if test -d /sys/class/net/wlan1;then echo "INFO wlan1 exists";else echo "INFO wlan1 absent (normal before hotspot startup)";fi
fi
fetch 49530/api/status 2>/dev/null | jq -c '{phase,frames:.video.frames_total}' 2>/dev/null || :
exit "$fail"
