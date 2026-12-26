#!/bin/sh
# 卸载 cars，恢复原车蓝牙。之后可重新部署 allplay。
set -e
B=/tmp/cars/carplay-v5
say(){ echo "[cars-rollback] $*"; }
test "$(id -u)" = 0 || { echo "需要 root"; exit 1; }

say "停 U 盘备份守护与接收端..."
pkill -f "usb-sync.sh watch" 2>/dev/null || true
[ -f "$B/stop.sh" ] && bash "$B/stop.sh" 2>/dev/null || true

say "卸载 bind 挂载..."
umount -l "$B/exec" 2>/dev/null || true
umount -l /usr/tesla/UI/assets/web-apps 2>/dev/null || true
umount -l /etc/sandbox.d/vars 2>/dev/null || true
umount -l /usr/bin/bt-type 2>/dev/null || true

say "删运行包(tmpfs)与 /var 布局..."
rm -rf /tmp/cars /var/car-menu/carplay-v5 /var/car-menu/carplay-d /var/log/carplay /var/car-menu/stage-cars

say "删防火墙规则（顶部插入的，逐条删）..."
for c in \
  "WLAN1_INPUT -i wlan1 -m iprange --src-range 192.168.22.3-192.168.22.254 -d 192.168.22.2/32 -p tcp -m multiport --dports 7000,7011,7012 -m conntrack --ctstate NEW,ESTABLISHED -j ACCEPT" \
  "WLAN1_OUTPUT -o wlan1 -s 192.168.22.2/32 -m iprange --dst-range 192.168.22.3-192.168.22.254 -p tcp -m multiport --sports 7000,7011,7012 -m owner --uid-owner bt -m conntrack --ctstate ESTABLISHED -j ACCEPT" \
  "WLAN1_INPUT -i wlan1 -m iprange --src-range 192.168.22.35-192.168.22.97 -d 192.168.22.2/32 -p udp --dport 7020:7027 -m conntrack --ctstate NEW,ESTABLISHED -j ACCEPT" \
  "WLAN1_OUTPUT -o wlan1 -s 192.168.22.2/32 -m iprange --dst-range 192.168.22.35-192.168.22.97 -p udp --sport 7028:7029 --dport 1024:65535 -m owner --uid-owner bt -m conntrack --ctstate NEW,ESTABLISHED -j ACCEPT" \
; do iptables -D $c 2>/dev/null || true; done

say "恢复原车蓝牙..."
sv restart chromium-webapp-http 2>/dev/null || true
sv stop qtcar-bluetooth 2>/dev/null || true
sv start btd 2>/dev/null || true
sv start btd-rear 2>/dev/null || true
/usr/bin/bt-power cycle 2>/dev/null || true
/usr/bin/bt-power on 2>/dev/null || true
sv start qtcar-bluetooth 2>/dev/null || true
sv restart qtcar 2>/dev/null || true
say "完成。重启车机可完全恢复原厂状态。要装回 allplay 请用其 install.sh。"
