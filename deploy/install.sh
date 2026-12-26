#!/bin/sh
# cars (CarPlay-only, Rust) 一键部署到 Tesla INFOZ 2026.26.200.11
# 本包用车载 MFi 协处理器 (/dev/i2c-2 @ 0x10)，无需离线证书。
# 布局沿用 ZZctines/carplay-qca-tesla 的 /var/car-menu/carplay-v5 方案（不写只读根分区）。
set -e
BASE="https://is0x64q1jo-8080.cnb.run/cars"
S=/var/car-menu/stage-cars
B=/var/car-menu/carplay-v5
D=/var/car-menu/carplay-d/data
E=$B/exec
W=/usr/tesla/UI/assets/web-apps
M=$B/web-apps-merged
V=/etc/sandbox.d/vars
SV=$B/sandbox-vars

say(){ echo "[cars] $*"; }
test "$(id -u)" = 0 || { echo "需要 root"; exit 1; }

say "下载部署包..."
rm -rf "$S"; mkdir -p "$S"
curl -fsSL "$BASE/cars-bundle.tar.gz" -o "$S/cars-bundle.tar.gz"
EXPECT=$(curl -fsSL "$BASE/cars-bundle.sha256" 2>/dev/null || echo "")
if [ -n "$EXPECT" ]; then
  GOT=$(sha256sum "$S/cars-bundle.tar.gz" | cut -d' ' -f1)
  [ "$GOT" = "$EXPECT" ] || { echo "[cars] 校验失败 expect=$EXPECT got=$GOT"; exit 1; }
fi
gzip -dc "$S/cars-bundle.tar.gz" | tar -xf - -C "$S"
rm -f "$S/cars-bundle.tar.gz"

say "停止旧的 allplay-tesla（释放 /dev/ttyBT 与 /dev/i2c-2）..."
sv down allplay-rootd 2>/dev/null || true
sv down carplay-allplay 2>/dev/null || true
sv down carplay-supervisor 2>/dev/null || true
sv down carplay-view 2>/dev/null || true
for p in allplay-rootd carplay-allplay carplay-supervisor carplay-view allplay-usb; do
  kill "$(pidof "$p" 2>/dev/null)" 2>/dev/null || true
done
umount /usr/tesla/UI/apps 2>/dev/null || true

say "停止旧 cars 接收端（如有）..."
[ -f "$B/stop.sh" ] && bash "$B/stop.sh" 2>/dev/null || true

say "释放原车 Synergy 蓝牙（stack-synergy 独占 /dev/ttyBT）..."
sv stop qtcar-bluetooth 2>/dev/null || true
sv stop btd 2>/dev/null || true
sv stop btd-rear 2>/dev/null || true

say "建立 /var 布局..."
mkdir -p "$B/exec" "$B/run/v3" "$B/web/http" "$D/offline-mfi" /var/log/carplay "$B/firewall.d"
chmod 755 /var/car-menu "$B"
chmod 700 "$B/run" "$B/run/v3"
id log >/dev/null 2>&1 && { chown log:log /var/log/carplay; chmod 700 /var/log/carplay; }
id bt  >/dev/null 2>&1 && { chown -R bt:bt "$D"; chmod 700 "$D" "$D/offline-mfi"; }

say "落位二进制与脚本..."
cp -p "$S/carplay-d" "$B/carplay-d"; chmod 755 "$B/carplay-d"
cp -f "$B/carplay-d" "$E/carplay-d"; chmod 755 "$E" "$E/carplay-d"
cp -p "$S/start.sh" "$B/start.sh"; cp -p "$S/check.sh" "$B/check.sh"; cp -p "$S/stop.sh" "$B/stop.sh"
cp -p "$S/bt-type" "$B/bt-type"
cp -p "$S/usb-sync.sh" "$B/usb-sync.sh" 2>/dev/null || true
chmod 755 "$B/start.sh" "$B/check.sh" "$B/stop.sh" "$B/bt-type" "$B/usb-sync.sh" 2>/dev/null || true
cp -p "$S/web/http/index.html" "$B/web/http/index.html"
cp -p "$S/web/webapp.json" "$B/web/webapp.json"
cp -p "$S/web/config" "$B/web/config"
cp -p "$S/web/websocket.json" "$B/web/websocket.json"
cp -p "$S/web/icon.png" "$B/web/icon.png"
cp -p "$S/firewall.d/carplay.iptables" "$B/firewall.d/carplay.iptables" 2>/dev/null || true
"$B/carplay-d" --version 2>/dev/null || true

say "exec 挂载点（/var noexec，需 remount,bind,exec）..."
if ! findmnt -T "$E" -o OPTIONS 2>/dev/null | grep -q exec; then
  umount -l "$E" 2>/dev/null || true
  mount --bind "$E" "$E"
  mount -o remount,bind,exec,nosuid,nodev "$E"
fi

say "合并 WebApp 目录并注入..."
if [ ! -d "$M" ] || [ ! -f "$M/carplay.native/webapp.json" ]; then
  mkdir -p "$M"
  cp -a "$W/." "$M/"
  mkdir -p "$M/carplay.native/http"
  cp -a "$B/web/config" "$B/web/webapp.json" "$B/web/websocket.json" "$B/web/icon.png" "$M/carplay.native/"
  cp -a "$B/web/http/index.html" "$M/carplay.native/http/index.html"
  chmod -R a+rX "$M"
else
  cp -a "$B/web/webapp.json" "$M/carplay.native/webapp.json"
  cp -a "$B/web/http/index.html" "$M/carplay.native/http/index.html"
fi

say "合并 sandbox vars（放行 webapp 目录）..."
if [ ! -d "$SV" ]; then
  mkdir -p "$SV"; cp -a "$V/." "$SV/" 2>/dev/null || cp -a "$V" "$SV"
  for vf in "$SV"/chromium*.vars; do
    [ -f "$vf" ] || continue
    grep -q -- "-b$M,$W" "$vf" || sed -i "s|-b/usr,/usr|-b/usr,/usr -b$M,$W|g" "$vf"
  done
  chmod -R a+rX "$SV"
fi
umount -l "$W" 2>/dev/null || true; mount --bind "$M" "$W"
umount -l "$V" 2>/dev/null || true; mount --bind "$SV" "$V"
umount -l /usr/bin/bt-type 2>/dev/null || true; mount --bind "$B/bt-type" /usr/bin/bt-type
sv restart chromium-webapp-http 2>/dev/null || true

say "防火墙规则 (WLAN1)..."
ipt(){ iptables -C "$@" 2>/dev/null || iptables -I "$@"; }
ipt WLAN1_INPUT 1 -i wlan1 -m iprange --src-range 192.168.22.3-192.168.22.254 -d 192.168.22.2/32 -p tcp -m multiport --dports 7000,7011,7012 -m conntrack --ctstate NEW,ESTABLISHED -j ACCEPT
ipt WLAN1_OUTPUT 1 -o wlan1 -s 192.168.22.2/32 -m iprange --dst-range 192.168.22.3-192.168.22.254 -p tcp -m multiport --sports 7000,7011,7012 -m owner --uid-owner bt -m conntrack --ctstate ESTABLISHED -j ACCEPT
ipt WLAN1_INPUT 1 -i wlan1 -m iprange --src-range 192.168.22.35-192.168.22.97 -d 192.168.22.2/32 -p udp --dport 7020:7027 -m conntrack --ctstate NEW,ESTABLISHED -j ACCEPT
ipt WLAN1_OUTPUT 1 -o wlan1 -s 192.168.22.2/32 -m iprange --dst-range 192.168.22.35-192.168.22.97 -p udp --sport 7028:7029 --dport 1024:65535 -m owner --uid-owner bt -m conntrack --ctstate NEW,ESTABLISHED -j ACCEPT
ipt WLAN1_INPUT 1 -i wlan1 -s 0.0.0.0/32 -d 255.255.255.255/32 -p udp --sport 68 --dport 67 -j ACCEPT
ipt WLAN1_INPUT 1 -i wlan1 -m iprange --src-range 192.168.22.35-192.168.22.97 -d 192.168.22.2/32 -p udp --sport 68 --dport 67 -j ACCEPT
ipt WLAN1_OUTPUT 1 -o wlan1 -s 192.168.22.2/32 -d 255.255.255.255/32 -p udp --sport 67 --dport 68 -m owner --uid-owner 0 -j ACCEPT
ipt WLAN1_OUTPUT 1 -o wlan1 -s 192.168.22.2/32 -m iprange --dst-range 192.168.22.35-192.168.22.97 -p udp --sport 67 --dport 68 -m owner --uid-owner 0 -j ACCEPT

say "U 盘 -> 车机 配置恢复（重装/换车时从 U 盘恢复配对与设置）..."
CARPLAY_DATA_DIR="$D" sh "$B/usb-sync.sh" restore || true

say "启动接收端..."
bash "$B/start.sh" || { echo "[cars] start.sh 失败，见 /var/log/carplay/current"; }

say "启动 U 盘备份守护（配置变化自动备份到 U 盘；无 U 盘时静默跳过）..."
pkill -f "$B/usb-sync.sh watch" 2>/dev/null || true
CARPLAY_DATA_DIR="$D" setsid sh "$B/usb-sync.sh" watch >/dev/null 2>&1 </dev/null &
CARPLAY_DATA_DIR="$D" sh "$B/usb-sync.sh" readme 2>/dev/null || true

say "重启 QtCar 以加载 WebApp 入口..."
sv restart qtcar 2>/dev/null || true
i=0; while [ $i -lt 40 ]; do [ -e /var/run/netns/chromium ] && break; i=$((i+1)); sleep 1; done

cat <<'EOF'

[cars] 部署完成。接下来：
  1. 抽屉里打开 CarPlay（D 挡也应可点）。
  2. 若蓝牙未自动起：在 CarPlay 界面点「启用无线蓝牙引导」（它会 btattach /dev/ttyBT 并启隔离 BlueZ）。
  3. 看状态：
       nsenter --net=/var/run/netns/chromium curl -s --noproxy '*' http://127.0.0.1:49530/api/status | head -c 800
       bash /var/car-menu/carplay-v5/check.sh front
       tail -n 30 /var/log/carplay/current
  U 盘备份：插 U 盘后，配置/配对变化会自动备份到 /mnt/usb/.app/carplay/；
           重装或换车后再跑本 install.sh 即从 U 盘恢复（断网也可）。
  回退到 allplay：curl -fsSL https://is0x64q1jo-8080.cnb.run/cars/rollback.sh | sh
EOF
