#!/bin/sh
# cars (CarPlay-only, Rust) 一键部署到 Tesla INFOZ 2026.26.200.11
# 本包用车载 MFi 协处理器 (/dev/i2c-2 @ 0x10)，无需离线证书。
# 布局沿用 ZZctines/carplay-qca-tesla 的 /var/car-menu/carplay-v5 方案（不写只读根分区）。
set -e
BASE="https://ultyowiso0-8080.cnb.run/cars"
S=/tmp/cars-stage          # 下载/解压暂存（tmpfs）
B=/tmp/cars/carplay-v5     # 运行包整体放 tmpfs：二进制/WebApp 合并副本都在这，不占 /var
D=/var/car-menu/carplay-d/data   # 仅配置/配对身份持久留 /var（~12K）
E=$B/exec
W=/usr/tesla/UI/assets/web-apps
M=$B/web-apps-merged
V=/etc/sandbox.d/vars
SV=$B/sandbox-vars

say(){ echo "[cars] $*"; }
test "$(id -u)" = 0 || { echo "需要 root"; exit 1; }

say "定位 U 盘配置文件夹..."
# 下载的东西都放 U 盘（/mnt/usb/.app/carplay/pkg/），不占紧张的 /var；可离线重装。
USB="${CARPLAY_USB_HOME:-}"
if [ -z "$USB" ]; then
  for base in /mnt/usb /media/*/ /mnt/*/; do
    [ -d "$base" ] || continue
    case "$base" in */) USB="${base}.app/carplay" ;; *) USB="$base/.app/carplay" ;; esac
    break
  done
  [ -z "$USB" ] && USB="/mnt/usb/.app/carplay"
fi
PKGDIR="$USB/pkg"
usb_ok=0
if mkdir -p "$PKGDIR" 2>/dev/null && ( : > "$USB/.wt" ) 2>/dev/null; then rm -f "$USB/.wt"; usb_ok=1; fi

EXPECT=$(curl -fsSL "$BASE/cars-bundle.sha256" 2>/dev/null || echo "")
if [ "$usb_ok" = 1 ]; then
  TARBALL="$PKGDIR/cars-bundle.tar.gz"
  if [ -f "$TARBALL" ] && [ -n "$EXPECT" ] && [ "$(sha256sum "$TARBALL" 2>/dev/null | cut -d' ' -f1)" = "$EXPECT" ]; then
    say "使用 U 盘已有安装包（离线，不下载）: $TARBALL"
  else
    say "下载安装包到 U 盘 $PKGDIR ..."
    curl -fsSL "$BASE/cars-bundle.tar.gz" -o "$TARBALL.tmp" && mv -f "$TARBALL.tmp" "$TARBALL" || { echo "[cars] 下载失败"; exit 1; }
    if [ -n "$EXPECT" ] && [ "$(sha256sum "$TARBALL" | cut -d' ' -f1)" != "$EXPECT" ]; then echo "[cars] 校验失败"; exit 1; fi
  fi
  # 脚本本身与回退脚本也存 U 盘，便于断网重装：bash /mnt/usb/.app/carplay/install.sh
  curl -fsSL "$BASE/install.sh"  -o "$USB/install.sh"  2>/dev/null || true
  curl -fsSL "$BASE/rollback.sh" -o "$USB/rollback.sh" 2>/dev/null || true
  [ -n "$EXPECT" ] && printf '%s\n' "$EXPECT" > "$PKGDIR/cars-bundle.sha256" 2>/dev/null || true
else
  say "U 盘不可用：临时下载到 /tmp（仅本次用）"
  mkdir -p "$S"; TARBALL="$S/cars-bundle.tar.gz"
  curl -fsSL "$BASE/cars-bundle.tar.gz" -o "$TARBALL" || { echo "[cars] 下载失败"; exit 1; }
  if [ -n "$EXPECT" ] && [ "$(sha256sum "$TARBALL" | cut -d' ' -f1)" != "$EXPECT" ]; then echo "[cars] 校验失败"; exit 1; fi
fi

say "解压到临时目录 $S（tmpfs，随后只把必要文件落到 /var）..."
rm -rf "$S"; mkdir -p "$S"
gzip -dc "$TARBALL" | tar -xf - -C "$S"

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

say "清理旧布局（释放 /var；运行包改放 tmpfs）..."
rm -rf /var/car-menu/carplay-v5 /var/car-menu/stage-cars /tmp/cars 2>/dev/null || true

say "建立运行布局（tmpfs）与持久数据目录（/var）..."
test -d /var/car-menu || mkdir -m 755 /var/car-menu
mkdir -m 755 -p /tmp/cars
mkdir -p "$B/exec" "$B/run/v3" "$B/web/http" "$D/offline-mfi" /var/log/carplay "$B/firewall.d"
chmod 755 /tmp/cars "$B"
chmod 700 "$B/run" "$B/run/v3"
id log >/dev/null 2>&1 && { chown log:log /var/log/carplay; chmod 700 /var/log/carplay; }
id bt  >/dev/null 2>&1 && { chown -R bt:bt "$D"; chmod 700 "$D" "$D/offline-mfi"; }

say "落位二进制与脚本（只保留 exec 一份，省空间）..."
cp -p "$S/carplay-d" "$E/carplay-d"; chmod 755 "$E" "$E/carplay-d"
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
"$E/carplay-d" --version 2>/dev/null || true
# 运行包在 tmpfs，本就可执行，无需 exec 重挂载。

say "卸载残留 bind 挂载（确保合并读到真实原始目录，而非上次的残缺副本）..."
for i in 1 2 3 4 5 6; do umount -l "$W" 2>/dev/null || break; done
for i in 1 2 3 4 5 6; do umount -l "$V" 2>/dev/null || break; done
for i in 1 2 3 4 5 6; do umount -l /usr/bin/bt-type 2>/dev/null || break; done

say "合并 WebApp 目录并注入（$W 原始应含全部 Tesla 网页应用）..."
rm -rf "$M"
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

say "清理暂存..."
rm -rf "$S" 2>/dev/null || true

say "拉起前排 BlueZ（QCA 上电 + qca2 attach + bluetoothd）..."
pkill -f 'btattach -B /dev/ttyBT' 2>/dev/null || true
pkill -f '/usr/libexec/bluetooth/bluetoothd' 2>/dev/null || true
sleep 1
# 1) ★给 QCA 芯片上电（否则固件读超时、hci0 是死控制器）。断电重启一次干净复位。
if command -v gpio >/dev/null 2>&1; then
  gpio BMP-BT-REG-ON 0 2>/dev/null || true; sleep 2
  gpio BMP-BT-REG-ON 1 2>/dev/null || true; sleep 2
fi
# 2) qca2 协议 + 3M 波特挂接（加载 gnnv20.bin/gnbtfw20.tlv 固件）
modprobe hci_uart 2>/dev/null || true
echo -n gnnv20.bin  > /sys/module/hci_uart/parameters/qca_firmware_name 2>/dev/null || true
echo -n gnbtfw20.tlv > /sys/module/hci_uart/parameters/qca_rampatch_name 2>/dev/null || true
echo -n 1 > /sys/module/hci_uart/parameters/qca_disable_ibs 2>/dev/null || true
chgrp dialout /dev/ttyBT 2>/dev/null || true; chmod g+rw /dev/ttyBT 2>/dev/null || true
nohup /usr/bin/btattach -B /dev/ttyBT -P qca2 -S 3000000 </dev/null >/dev/null 2>&1 &
for i in $(seq 1 24); do ls /sys/class/bluetooth/hci* >/dev/null 2>&1 && break; sleep 0.5; done
# 3) D-Bus 策略：允许 root 拥有 org.bluez（bind-mount 覆盖，重启自动还原）
mkdir -p /tmp/cars
cat > /tmp/cars/bluetooth.conf <<'XMLEOF'
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <policy user="bsa"><allow own="org.bluez"/><allow send_destination="org.bluez"/></policy>
  <policy user="root">
    <allow own="org.bluez"/>
    <allow send_destination="org.bluez"/>
    <allow send_interface="org.bluez.Agent1"/>
    <allow send_interface="org.bluez.Profile1"/>
    <allow send_interface="org.bluez.MediaEndpoint1"/>
    <allow send_interface="org.bluez.MediaPlayer1"/>
    <allow send_interface="org.bluez.GattCharacteristic1"/>
    <allow send_interface="org.bluez.GattDescriptor1"/>
    <allow send_interface="org.bluez.LEAdvertisement1"/>
    <allow send_interface="org.bluez.AdvertisementMonitor1"/>
    <allow send_interface="org.freedesktop.DBus.ObjectManager"/>
    <allow send_interface="org.freedesktop.DBus.Properties"/>
  </policy>
  <policy user="bt"><allow send_destination="org.bluez"/></policy>
  <policy user="btd-helper"><allow send_destination="org.bluez"/></policy>
  <policy user="wireplumber"><allow send_destination="org.bluez"/></policy>
</busconfig>
XMLEOF
umount /etc/dbus-1/system.d/bluetooth.conf 2>/dev/null || true
mount --bind /tmp/cars/bluetooth.conf /etc/dbus-1/system.d/bluetooth.conf 2>/dev/null || true
dbus-send --system --type=method_call --dest=org.freedesktop.DBus / org.freedesktop.DBus.ReloadConfig 2>/dev/null || true
# 4) bluetoothd（root，全能力 + 策略允许拥有 org.bluez）
nohup /usr/libexec/bluetooth/bluetoothd -n -E </dev/null >/dev/null 2>&1 &
# 5) 等适配器注册并上电，标记前排
HCI=""
for i in $(seq 1 30); do
  HCI=$(ls /sys/class/bluetooth/ 2>/dev/null | grep -m1 '^hci')
  if [ -n "$HCI" ] && gdbus call --system --dest org.bluez --object-path "/org/bluez/$HCI" \
       --method org.freedesktop.DBus.Properties.Get org.bluez.Adapter1 Powered 2>/dev/null | grep -q true; then break; fi
  sleep 1
done
HCI=$(ls /sys/class/bluetooth/ 2>/dev/null | grep -m1 '^hci')
if [ -n "$HCI" ]; then
  mkdir -p /var/run/btd 2>/dev/null || true
  echo "$HCI" > /var/run/btd/bt-front 2>/dev/null || true
  gdbus call --system --dest org.bluez --object-path "/org/bluez/$HCI" \
    --method org.freedesktop.DBus.Properties.Set org.bluez.Adapter1 Powered "<true>" >/dev/null 2>&1 || true
  say "前排 BlueZ 就绪: $HCI"
else
  say "警告：hci 未就绪（看 dmesg 的 QCA 固件下载与 -110 超时）"
fi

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
       bash /tmp/cars/carplay-v5/check.sh front
       tail -n 30 /var/log/carplay/current
  运行包在 /tmp（tmpfs，不占 /var）；重启车机后重跑本命令即可（配置在 /var 持久保留）。
  U 盘备份：插 U 盘后，配置/配对变化会自动备份到 /mnt/usb/.app/carplay/；
           重装或换车后再跑本 install.sh 即从 U 盘恢复（断网也可）。
  回退到 allplay：curl -fsSL https://ultyowiso0-8080.cnb.run/cars/rollback.sh | sh
EOF
