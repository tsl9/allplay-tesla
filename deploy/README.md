# deploy — 上车部署

目标：Tesla INFOZ 2026.26.200.11，前排 QCA 蓝牙（`BTQC6595:00` 平台设备）、无 TCU。
本车用**车载 MFi 芯片**认证，无需离线证书。

## 文件

| 文件 | 说明 |
|---|---|
| `install.sh` | 一键部署：下载包、停 allplay/原车蓝牙、落位二进制与 WebApp、挂载、iptables、启动、重启 QtCar |
| `start.sh` | 接收端启动脚本（已去掉离线 MFi 证书强制要求，改用 `/dev/i2c-2` 芯片；确保总线对 `bt` 可读写） |
| `rollback.sh` | 卸载 cars、恢复原车蓝牙 |

`stop.sh` / `check.sh` / `bt-type` / `web/*` / `firewall.d/*` 为上游未改文件，
打包时从上游拉取，一并进入部署包。

## 打包（在编译机上）

部署包 `cars-bundle.tar.gz` 内容：

```
carplay-d                    # cargo build --release -p carplay-d 的产物
start.sh stop.sh check.sh bt-type
web/{config,webapp.json,websocket.json,icon.png,http/index.html}
firewall.d/carplay.iptables
```

将 `cars-bundle.tar.gz`、`cars-bundle.sha256`、`install.sh`、`rollback.sh`
放到 HTTP 服务的 `/cars/` 路径下，`install.sh` 里的 `BASE` 指向该地址。

## 上车

```bash
curl -fsSL <托管地址>/cars/install.sh | sh
```

部署后在抽屉打开 CarPlay；若蓝牙未起，点界面里的「启用无线蓝牙引导」
（会 `btattach /dev/ttyBT` 并启隔离 BlueZ）。排查：

```bash
nsenter --net=/var/run/netns/chromium curl -s --noproxy '*' http://127.0.0.1:49530/api/status
bash /var/car-menu/carplay-v5/check.sh front
tail -n 30 /var/log/carplay/current
```

## 单进程占用

MFi 芯片（`/dev/i2c-2`）和蓝牙 UART（`/dev/ttyBT`）都是独占资源。
跑 cars 前必须停掉 allplay（`install.sh` 会处理）。回退用 `rollback.sh`。
