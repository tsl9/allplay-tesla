# allplay-tesla → cars 迁移适配笔记

> 目标：只保留无线 CarPlay 功能，迁移到纯 Rust 的 `cars`（ZZctines/carplay-qca-tesla）项目，
> 以便后续自己维护、修改、适配。本笔记记录两个项目的差异、本车的硬件拓扑，
> 以及迁移到 cars 需要做的具体适配点。

本车环境：Tesla INFOZ（AMD/Ryzen MCU），固件 `2026.26.200.11`，x86_64，前排 QCA 蓝牙，无 TCU。

---

## 1. 两个项目对比

| 维度 | allplay-tesla（当前） | cars（ZZctines） |
|---|---|---|
| 语言 / 构建 | C/C++ + CMake | **Rust + Cargo**（有 `Cargo.lock`，可复现） |
| 投屏协议 | CarPlay + AndroidAuto + CarLife + HiCar | **仅 CarPlay** |
| UI 注入 | 原生 Qt 插件 `libAllPlayView.so` 注入 QtCar 进程 | **网页 App**（HTML/JS，挂到 `/usr/tesla/UI/assets/web-apps`） |
| 蓝牙策略 | 守护进程**主动 handover** 抢占 QCA | 守护进程**绝不碰 btd**，靠部署脚本手动停 btd 释放串口 |
| 行车门禁 | `rootd_front_parked()` 查 VAPI 档位 → **CN 固件返回 `<invalid>` 导致死锁** | **无档位门禁** |
| 视频解码 | 系统 FFmpeg（编译踩坑多） | vendored OpenH264（FFmpeg 仅可选 feature） |
| MFi 认证 | 优先用车载 MFi 芯片（I2C） | 支持车载 I2C 芯片 或 离线身份文件 |
| 前后排 | 前 + 后 | 仅前排 |
| 血缘 | 原始上游 | Rust 重写，音频逻辑借鉴了 allplay |

**结论**：只要 CarPlay + 自己维护，cars 的代码质量、编译省心度更优，且结构上避开了 allplay 的 CN 固件档位死锁。代价是要搭 Rust 编译链 + 适配部署脚本。

---

## 2. 本车蓝牙拓扑（关键事实）

通过车机实测确认：

- `ls /sys/class/bluetooth/` → **空**（内核无 hci 适配器）
- `bt-type` → `qca`
- `btd stack-synergy` 进程在跑：Tesla 用 **Synergy（BSA/博通系）用户态栈**，直接在用户态独占 UART，**不走内核 BlueZ**，所以没有 hci。
- **QCA 蓝牙芯片挂在 `/dev/ttyBT`**（从 btd 的 minijail `-b/dev/ttyBT /dev/ttyBT` 看出）。
- `/usr/bin/btattach` 存在。
- 有前后两套服务：`btd` / `btd-rear`，`btattach` / `btattach-rear`。

### 两个项目启用 BlueZ 蓝牙都要做同一件事

```
释放 /dev/ttyBT（停 btd/synergy）→ btattach /dev/ttyBT 成 hci0 → 跑 bluetoothd(BlueZ)
```

- **allplay**：守护进程内 `rootd_front_patch.c` 自动 handover，但 gate 在 `rootd_front_parked()` 的 VAPI 档位检查上。CN 固件 `lv VAPI_shiftState` 返回 `"<invalid>"`，导致 handover 永远 deferred。
  - **已打补丁**：`src/rootd/rootd_front_guard.c` 的 `rootd_front_parked()` 改为：读不到有效档位（`<invalid>` 或读取失败）时直接返回 `true`。
- **cars**：`carplay-d/src/bt_tesla.rs` 的 `ensure_isolated_bluez(uart_tty)` 逻辑：
  1. 传入 UART tty 路径（本车 = `/dev/ttyBT`）
  2. 无 hci 且有 `/usr/bin/btattach` → `btattach -B /dev/ttyBT -P h4`
  3. 启隔离 `bluetoothd -n -E`（独立实例，不接 Tesla btd/dbus）
  - cars 守护进程**不停 btd**，释放串口靠部署脚本手动 `sv stop btd`。
  - **无档位门禁**，天然避开 CN 固件死锁。

---

## 3. MFi 认证（最关键的兼容点，已确认可行）

### allplay 怎么访问车载 MFi 芯片

`src/rootd/mfi_device.cpp`：

```cpp
std::getline(std::ifstream("/sys/bus/i2c/devices/i2c-2/name"), adapter);
if (vendor != "Tesla" || adapter != "AMD MP2 i2c bus 0") return {};
int fd = open("/dev/i2c-2", O_RDWR | O_CLOEXEC | O_NOFOLLOW);
...
ioctl(fd, I2C_SLAVE, 0x10);   // 地址 0x10
// 注释：Apple HomeKit ADK, HAPMFiHWAuth (authentication coprocessor 3.0)
```

本车 MFi 芯片 = **`/dev/i2c-2`（AMD MP2 i2c bus 0）+ 地址 0x10 + Apple 协处理器 3.0 协议**。
allplay 用 `flock(fd, LOCK_EX|LOCK_NB)` 抢独占锁。

### cars-mfi 怎么访问

```
crates/cars-mfi/src/
├── linux_i2c.rs    → /dev/i2c-N + I2C_RDWR ioctl
├── scanner.rs      → DEFAULT_CANDIDATE_ADDRESSES = [0x10, 0x11]  ← 命中 0x10
├── coprocessor.rs  → MfiAuthenticationClient（Apple 协处理器 3.0 协议）
├── local.rs        → 离线身份文件 identity.pk8 + certificate.p7b
└── ch341/          → USB-to-I2C（桌面用，车机不需要）
```

**两边访问同一颗芯片、同一条总线、同一地址、同一协议**，只是 C++ vs Rust。
→ **cars 可以直接用车载 MFi 芯片，无需 `identity.pk8`/`certificate.p7b`。**

### 迁移时 MFi 需要做的

1. 让 cars-mfi 的 `LinuxI2cTransport` 打开 `/dev/i2c-2`（可照 allplay 先校验 `/sys/bus/i2c/devices/i2c-2/name == "AMD MP2 i2c bus 0"`）。
2. 地址：scanner 默认 `[0x10, 0x11]` 已覆盖，无需改。
3. 协议：`coprocessor.rs` 已是 Apple 3.0，寄存器布局 Apple 定死，无兼容问题。
4. **独占冲突**：同一时刻只有一个进程能用芯片。跑 cars 前必须先停 allplay，否则 `flock` 抢锁失败。

---

## 4. cars 项目源码结构

`source/cars-build.tar.gz` 解开后是完整 Rust workspace（~118K 行）：

```
cars/
├── Cargo.toml          # workspace，13 个成员
├── Cargo.lock          # 锁定依赖 → 可复现编译
├── rust-toolchain.toml # stable + rustfmt + clippy
├── crates/             # 通用跨平台 CarPlay 内核
│   ├── cars-airplay    (18.8K) AirPlay/CarPlay 会话、配对、流、HID、媒体
│   ├── cars-usb        (18.8K) 有线 USBMUX/Lockdown/NCM
│   ├── cars-session    (17.5K) 有线/无线启动、手机侧 API
│   ├── cars-iap2       (14K)   iAP2 协议
│   ├── cars-media      (10.5K) 视频解码、音频混音、麦克风
│   ├── cars-platform   (7.7K)  OS 胶水：蓝牙 RFCOMM、USB、mDNS、WiFi
│   ├── cars-mfi        MFi 认证（I2C 协处理器 / CH341 / 离线文件）
│   ├── cars-crypto / cars-plist / cars-core / cars-app / cars-testkit
├── carplay-d/          # ★ Tesla 专属守护进程(6.5K 行)
│   └── src/
│       ├── main.rs         (61KB) 主流程
│       ├── bt_tesla.rs     (28KB) Tesla 蓝牙拓扑管理 / btattach / 隔离 BlueZ
│       ├── mfi_store.rs    MFi 身份
│       ├── vehicle_sap.rs  车辆信号
│       ├── cabin.rs        座舱音频路由（借鉴 allplay media_route）
│       ├── netns.rs        网络命名空间隔离
│       └── position.rs     GPS 下发手机
└── vendor/             # openh264-sys2（打了补丁）、socket-pktinfo
```

依赖：tokio、zbus、rustls、p256、openh264、axum、hyper 等主流 crate。

---

## 5. 迁移到 cars 的适配清单（待办）

### A. 编译链（CNB 云容器）
- [ ] 安装 Rust stable 工具链（`rust-toolchain.toml` 指定 stable + rustfmt + clippy）
- [ ] 目标 x86_64-unknown-linux-gnu（车机架构）
- [ ] `cargo build --release -p carplay-d`
- [ ] 注意 glibc 版本：车机 glibc 可能较老，必要时用 musl 静态链接或在匹配的旧 Ubuntu 镜像里编

### B. MFi（见第 3 节）
- [ ] cars-mfi 指定 `/dev/i2c-2`，地址 0x10 已默认覆盖
- [ ] 加 flock 独占（避免与残留进程冲突）

### C. 蓝牙（见第 2 节）
- [ ] 部署脚本 `sv stop btd` + `bt-power cycle` 释放 `/dev/ttyBT`
- [ ] carplay-d 配置 `uart_tty = /dev/ttyBT`
- [ ] 确认 btattach 后 `/sys/class/bluetooth/hci0` 出现

### D. 部署
- [ ] 网页 App 注入 `/usr/tesla/UI/assets/web-apps`（bind-mount）
- [ ] 二进制放 `/var/car-menu/...`，`remount,bind,exec`（/var 是 noexec）
- [ ] runit 服务 + svlogd 日志
- [ ] iptables 规则（WLAN hotspot 192.168.22.0/24）

### E. 冲突处理
- [ ] 跑 cars 前先彻底停掉 allplay 的 rootd/carplay-allplay（MFi 芯片 + ttyBT 都是独占资源）

---

## 6. 参考：关键文件对照

| 功能 | allplay-tesla | cars |
|---|---|---|
| MFi 芯片访问 | `src/rootd/mfi_device.cpp` | `crates/cars-mfi/src/{linux_i2c,coprocessor,scanner}.rs` |
| 蓝牙 handover / 启 BlueZ | `src/rootd/rootd_front_patch.c`、`rootd_front_guard.c` | `carplay-d/src/bt_tesla.rs` |
| 档位检测 | `rootd_front_guard.c: rootd_front_parked()` | （无，用 webapp.json `allowInDrive`） |
| 音频路由 | `src/receiver/media_route.cpp` | `carplay-d/src/cabin.rs`、`cabin/media_route.rs` |
| 主流程 | `src/rootd/allplay_rootd.c` | `carplay-d/src/main.rs` |

---

_本笔记基于 CNB 云容器上的 allplay-tesla `b6e1c6c` 源码，以及 ZZctines/carplay-qca-tesla 的 cars-build 源码快照整理。_
