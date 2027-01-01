# allplay-tesla 编译期偏移说明（2026.26.200.11）

本文的数值适用于 AMD 车型、CN 构建版、版本号 2026.26.200.11 的固件。CN 版 2026.26.300.12 的布局和 AppBox 偏移与此相同，Build ID 不同，配置在 [cmake/2026.26.300.12](cmake/2026.26.300.12/)，构建时使用 `-DALLPLAY_QTCAR_PROFILE=2026.26.300.12`。其他固件需要自行寻找并修改。构建方法见 [DEVELOPMENT.md](DEVELOPMENT.md)。

当前完整构建会通过 CMake `target_compile_definitions` 传入 **10 个数字偏移宏**，分为两组：
7 个 UI 对象布局偏移，3 个 AppBox 注入偏移。它们都不是 C/C++ 源码里的字面量。

## 1. UI 对象布局（7 个）

默认值来源：[`cmake/qtcar.layout`](cmake/qtcar.layout)  
CMake 实现：[`cmake/QtCarLayout.cmake`](cmake/QtCarLayout.cmake)

这些宏通过 `qtcar_layout` INTERFACE target 只传给 `AllPlayView`（`libAllPlayView.so`）。

| 宏                             | 200.11 值 | 使用文件                           | 含义                                                     |
| ------------------------------ | --------: | ---------------------------------- | -------------------------------------------------------- |
| `ALLPLAY_VOLUME_TARGET_OFFSET` |    `0x68` | `src/plugin/steering_controls.cpp` | `SteeringWheelControlsManager` 内的音量目标结构偏移      |
| `ALLPLAY_VOLUME_SOURCE_OFFSET` |    `0x90` | `src/plugin/steering_controls.cpp` | 音量来源字段偏移                                         |
| `ALLPLAY_BUTTON_TOP_OFFSET`    |    `0x98` | `src/plugin/steering_controls.cpp` | 上键监听器偏移                                           |
| `ALLPLAY_BUTTON_BOTTOM_OFFSET` |   `0x100` | `src/plugin/steering_controls.cpp` | 下键监听器偏移                                           |
| `ALLPLAY_BUTTON_MIDDLE_OFFSET` |   `0x168` | `src/plugin/steering_controls.cpp` | 中键监听器偏移                                           |
| `ALLPLAY_BUTTON_VOICE_OFFSET`  |   `0x308` | `src/plugin/steering_controls.cpp` | 语音键监听器偏移                                         |
| `ALLPLAY_VIEW_SIZE`            |   `0x968` | `src/plugin/carplay_qtcar.cpp`     | `ExternalInteractiveView` 对象大小；`static_assert` 校验 |

前六个偏移都从 `SteeringWheelControlsManager` 对象起始位置计算；`ALLPLAY_VIEW_SIZE` 是完整对象大小。
加载插件时还会校验宿主库 Build ID（`src/plugin/carplay_build.h`）：三个 200.11
GNU Build ID 来自 [`cmake/qtcar.buildids`](cmake/qtcar.buildids)，
由 `QtCarBuildIds.cmake` 在编译期传入，不再写在 C++ 源码里。

**数值来源：** 这些是 200.11 私有 Qt/C++ ABI 的布局常量，不是公开头文件或
QtCar 配置里的字段。前六个 `SteeringWheelControlsManager` 偏移来自
`libQtCarGUI.so.1.0.0`；`ALLPLAY_VIEW_SIZE` 来自
`libQtCarUIFramework.so.1.0.0`：

- 四个按钮位置来自 `SteeringWheelControlsManager` 内嵌的
  `SteeringWheelButtonListener` 成员；源码用 vtable 和新旧对象类型检查来验证取址。
- `0x68` 是 `SteeringWheelControlsManager` 中音量目标结构的偏移；其内部的
  `source` 字段位于 `0x90`，由 `static_assert` 约束。
- `0x968` 的 `ExternalInteractiveView` 大小由 `libQtCarUIFramework.so.1.0.0`
  的 sized deleting destructor 核对（见 `src/plugin/carplay_qtcar.cpp` 的注释）。

## 2. AppBox 注入偏移（3 个）

默认值来源：[`cmake/qtcar.appbox`](cmake/qtcar.appbox)  
CMake 实现：[`cmake/AppBoxOffsets.cmake`](cmake/AppBoxOffsets.cmake)

这 3 个宏通过 `allplay_appbox_offsets` INTERFACE target 传给 `allplay-rootd`。
rootd 在 `src/rootd/allplay_rootd.c` 的 `run_ptrace_call()` 中把它们转成命令行参数传给 `inject/ptrace_call`：

| 宏                            | 200.11 值 | 来源/含义                                                     | ptrace_call 参数 |
| ----------------------------- | --------: | ------------------------------------------------------------- | ---------------- |
| `ALLPLAY_LIBC_DLOPEN_OFFSET`  | `0x8f720` | 车机 `libc.so.6` 的 `dlopen` 符号地址                         | `argv[2]`        |
| `ALLPLAY_SCHEDULE_OFFSET`     |  `0x2770` | `inject/allplay_sched4.so` 导出的 `allplay_schedule` 符号地址 | `argv[4]`        |
| `ALLPLAY_LIBC_DLERROR_OFFSET` | `0x8efc0` | 车机 `libc.so.6` 的 `dlerror` 符号地址                        | `argv[5]`        |

对应文件：

- `special/appbox-inject/ptrace_call.c` 接收并使用 `dlopen_off`、`symoff`、`dlerror_off` 参数，本身不含这些数字字面量。
- `special/appbox-inject/allplay_sched4.cpp` 导出 `allplay_schedule()`。
- `src/rootd/allplay_rootd.c` 定义 `ALLPLAY_SCHED_SO` 路径并发起 `ptrace_call`。
- `cmake/VerifyAppBoxSchedule.cmake` 在 `allplay_sched4.so` 链接后运行 `nm -D --defined-only`，要求符号地址等于 `ALLPLAY_SCHEDULE_OFFSET`，不一致时构建失败。

**当前构建实测 `allplay_schedule` 偏移是 `0x2770`**。旧包/旧预编译 helper 的 `0x2810` 不兼容，
必须和同一次构建出来的 `allplay_rootd`、`allplay_sched4.so` 配套使用。

## 3. 构建与打包位置

`scripts/build.sh` 每次配置都会清除 `ALLPLAY_*_OFFSET`、`ALLPLAY_VIEW_SIZE` 和 `ALLPLAY_QTCAR_*_BUILD_ID` 缓存。
完整构建会从 `cmake/qtcar.layout`、`cmake/qtcar.appbox` 和 `cmake/qtcar.buildids` 重新读取配置。

```sh
export QT4_INCLUDE=/path/to/qt4
./scripts/build.sh
```

完整构建产物：

```text
build/release/apps/AllPlayView/libAllPlayView.so
build/release/inject/ptrace_call
build/release/inject/allplay_sched4.so
build/release/bin/allplay-rootd
```

查看当前布局，或显式传入布局值（十进制、十六进制均可）：

```sh
./scripts/build.sh --list-layout
./scripts/build.sh -DALLPLAY_BUTTON_TOP_OFFSET=152 -DALLPLAY_VIEW_SIZE=0x968
```

仓库当前提供 200.11 的布局。命令行数值与配置文件不一致时会在配置阶段报错。

`cmake --install` 会生成：

```text
apps/AllPlayView/
inject/ptrace_call
inject/allplay_sched4.so
```

## 4. 修改偏移时

1. 修改 `cmake/qtcar.layout`（7 个 UI 布局）或 `cmake/qtcar.appbox`（3 个 AppBox 偏移）。
2. 重新运行 `scripts/build.sh`。
3. 若 `allplay_schedule` 变化，构建后校验会直接给出实际值并失败，按提示更新
   `cmake/qtcar.appbox` 后重建 `allplay-rootd` 和 `allplay_sched4.so`。
4. `-D` 参数仍可用于传入与配置文件一致的值；更改配置值应改上述配置文件。

`ALLPLAY_QTCAR_NATIVE`、`ALLPLAY_BUILD_PLUGIN`、`ALLPLAY_USE_SYSTEM_MEDIA` 是编译开关，不是数字偏移。
音视频缓冲区下标、协议字段位置和媒体文件的动态读取位置由运行时计算，也不属于上述偏移。

## 5. Build ID（非偏移）

完整构建还传入 3 个 40 位十六进制的 GNU Build ID，来自 [`cmake/qtcar.buildids`](cmake/qtcar.buildids)：

| 宏                                 | 200.11 值                                  | 对应库                         |
| ---------------------------------- | ------------------------------------------ | ------------------------------ |
| `ALLPLAY_QTCAR_GUI_BUILD_ID`       | `c21fcac2164ca9884cc31bef9b8083fc172442c0` | `libQtCarGUI.so.1.0.0`         |
| `ALLPLAY_QTCAR_FRAMEWORK_BUILD_ID` | `53113154a44b964212a9d756792645ac682ded0b` | `libQtCarUIFramework.so.1.0.0` |
| `ALLPLAY_QTCAR_QTCORE_BUILD_ID`    | `118ff227547a3546149b26cb24839423503523a1` | `libQtCore.so.4.8.7`           |

加载插件时 `check_build()` 从 ELF `PT_NOTE` / `NT_GNU_BUILD_ID` 读取实际值并与这三个字符串比较；
三个都匹配才允许创建视图。

### 服务模式地理围栏符号（仅用于核对）

`VehicleUtils::isServiceModeAllowedOutsideGeofence()` 在 200.11 的两个共享库中都有导出：
`libQtCarGUI.so.1.0.0` 的 symbol VA 为 `0x3cf00d0`，`libQtCarVAPI.so.1.0.0` 的 symbol VA 为
`0x73e8d0`。这两项只用于核对；插件按完整 C++ 符号名在 `DT_JMPREL` 中查找绑定槽，不把
地址或函数入口字节写成编译偏移。200.11 GUI 的 JUMP_SLOT 槽 VA 为 `0x533d3e8`，2026.2.11 的
symbol VA 为 `0x38aef40` / `0x629fc0`、槽 VA 为 `0x48efd28`。VAPI 没有调用该符号的重定位项。
另有若干可执行文件静态带同名副本，但当前没有调用点。实现和开关说明见
[DEVELOPMENT.md](DEVELOPMENT.md)。

## 6. AI agent 指南

拿到车机 root shell 后如何独立提取指纹、编译、打包和部署，见
[AI_AGENT_GUIDE.md](AI_AGENT_GUIDE.md)。
