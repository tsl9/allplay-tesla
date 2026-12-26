# cars-tesla — 纯 Rust 无线 CarPlay (Tesla INFOZ)

本仓库是 [ZZctines/carplay-qca-tesla](https://github.com/ZZctines/carplay-qca-tesla)
（`cars`，GPL-3.0，用 Rust 重写的 CarPlay 接收端）的一个适配分支，
目标设备为 **Tesla INFOZ（AMD MCU），固件 2026.26.200.11**，前排 QCA 蓝牙、无 TCU。

相对上游，本分支的改动：

- **MFi 认证双通道**：`carplay-d` 的 `reload_from_disk` **优先用离线证书**
  （`identity.pk8` / `certificate.p7b`，若已导入）；没有或无效时，自动回落到
  车机内置的 Apple MFi 协处理器（`/dev/i2c-2` @ `0x10`，Apple coprocessor 3.0），
  因此在本车**无需离线证书也能认证**。见 `cars/carplay-d/src/mfi_store.rs` 的
  `reload_from_disk()` 与 `try_hardware_mfi()`；芯片位置可用环境变量
  `CARPLAY_MFI_I2C_BUS` / `CARPLAY_MFI_I2C_ADDR` 覆盖。
- **U 盘备份/恢复**：`deploy/usb-sync.sh` 把配对身份与设置备份到
  `/mnt/usb/.app/carplay/`，重装/换车后由 `install.sh` 从 U 盘恢复；
  U 盘可选，拔掉不影响运行。
- **前排蓝牙 UART 默认值**：`uart_bt_tty` 默认 `/dev/ttyBT`
  （见 `cars/carplay-d/src/main.rs` 的 `def_uart_bt_tty`）。
- **一键部署**：`deploy/` 下的 `install.sh` / `rollback.sh`，以及去掉离线证书
  强制要求的 `start.sh`。

> 注意：这是从头移植到本车的工程，首次上车仍需实测验证（蓝牙 handover、
> WebApp 注入、MFi 芯片响应等）。上车前请知悉 `deploy/rollback.sh` 可回退。

## 目录

```
cars/        cars Rust 工作区（上游源码 + 本车适配）
  carplay-d/ Tesla INFOZ 专属守护进程
  crates/    跨平台 CarPlay 接收端内核
deploy/      上车部署脚本（install.sh / rollback.sh / start.sh）
docs/        技术分析与 cars 迁移适配笔记
```

## 编译

需要 Rust stable（见 `cars/rust-toolchain.toml`）+ `g++ nasm cmake libdbus-1-dev`
`libasound2-dev`（opus/openh264 随源码编译，视频默认用 vendored OpenH264）。

```bash
cd cars
cargo build --release -p carplay-d
# 产物：cars/target/release/carplay-d
```

车机 glibc 为 2.41，用 glibc ≥ 2.41 的发行版（如 Debian 13 / Ubuntu 24.04+）
编译即可动态链接直接上车运行。

## 部署到车机

详见 `deploy/`。打包并经 HTTP 托管后，在车机上：

```bash
curl -fsSL <你的托管地址>/cars/install.sh | sh
```

部署会停掉原车 Synergy 蓝牙（`btd`）以释放 `/dev/ttyBT`，并注入 WebApp 入口。
回退：`curl -fsSL <你的托管地址>/cars/rollback.sh | sh`。

## 许可

GPL-3.0-only。上游 `cars` 的许可与致谢见 `cars/LICENSE` 与 `cars/NOTICE`
（`cars` 是 ChairPlay、DiPlay、xcertplay、LIVI 的 Rust 移植）。
