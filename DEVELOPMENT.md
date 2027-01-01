# 开发文档

面向需要编译、调试或修改 allplay-tesla 的开发者。安装和使用见 [README](README.md)，版本相关的偏移量和 Build ID 见 [OFFSETS.md](OFFSETS.md)。

编译和单元测试都可以在本地完成，不需要连接车辆或手机。排查运行问题时可先看[启动进程与职责](#启动进程与职责)。

## 2026.2.11 已注册界面

用于已经注册 AllPlayView 且已有 BlueZ 和接收器身份的宿主。该配置只打包运行程序、界面模块、资源及匹配文件，不包含身份文件、系统启动器或注册工具。使用独立的构建目录和空的安装目录，避免混入其他固件的产物。以下命令在 Linux x86-64 构建环境中执行。

```sh
QT4_INCLUDE=/path/to/qt4 ./scripts/build.sh --native --test --build-dir hosted-2026.2.11 \
    -DALLPLAY_QTCAR_PROFILE=2026.2.11
cmake --install build/hosted-2026.2.11 --prefix "$PWD/build/hosted-2026.2.11/package/allplay-tesla"
```

需要包含 AppBox 启动器注入的完整包时，改用 `-DALLPLAY_QTCAR_PROFILE=2026.2.11-full`。它使用同一组
2026.2.11 Build ID、布局和 [AppBox 偏移](cmake/2026.2.11/qtcar.appbox)，启用 2026.2.11 的条件编译，
并同时安装 `inject/` 与 `restart_media.sh`。宿主已负责应用注册时仍用 `2026.2.11`，该配置不构建注入。

- [布局](cmake/2026.2.11/qtcar.layout)中的 `0x900` 是视图对象字节数。保留外部图层、XDamage 刷新和宿主分屏布局，`1180×1020` 是该设备的实测分屏尺寸。先核对 [三个 Build ID](cmake/2026.2.11/qtcar.buildids)，不匹配时停止加载。反射无法验证对象大小或字段偏移。
- Qt 4 在对象所属线程查找公开的无参布尔槽或可调用方法，然后尝试已声明的可读布尔属性。控制面板使用 `isControlsPanelOpen()` / `controlsPanelOpen`，语音卡片使用 `voiceCardsVisible()` / `voiceCardsVisible`。缺少前者时按图标状态恢复按钮。后者缺失或返回假时继续检查可见子卡片，覆盖退场动画。图标来自 `app.conf`，可选 ADDW 数据缺失时保持未知，更新提示开关取自查看器。
- `hosted-ui` 检查模块入口、Build ID、缺失符号和后端依赖。构建时追加 `-DALLPLAY_TEST_QTCORE=/path/to/libQtCore.so.4` 可用 Linux Qt 4.8.7 运行 `qtcar-optional`，覆盖方法、属性、假值、错误类型、信号和跨线程访问。该库只用于测试。
- 更新前备份原程序和模块，保留身份及配对数据。独立验证接收器 `--check`、热点实际信道、客户端关联、7000 端口会话和连续出帧。只有宿主正常加载新模块后才能验收分屏、语音卡片和控制面板回退。出现不兼容时保留原已注册界面，恢复上次可用的服务版本。

### 全屏按钮置灰诊断

在 QtCar 的界面日志中筛选 `[AllPlayExpand]`。先核对诊断插件确实已加载，再观察应用进入前台、窗口展开完成后的记录。启动时的 `active=0` 只表示当时未获得前台。界面状态或拦截原因变化时会单独记录，即使宽高和布局位未变。前台持续置灰时每 15 秒重报一次。诊断复用布局策略已有的一次采样，不额外查询车辆数据，不打印原始挡位值、速度或原始告警值。

- `firstBlock` 是 `canExpand()` 遇到的第一个拦截条件。`inactive` 表示前台对象不匹配，结合 `otherApp` 区分没有前台对象和另一个应用。`overlay`、`covered`、`appNotAllowed` 分别对应弹层占用、窗口被遮挡和宿主不允许显示。`fullWidthGear` 表示当前挡位不支持全屏。驾驶警示和泊车辅助仍触发收窄，按钮保持可用。`settled` 影响执行展开请求的时间，不参与按钮可用性判断。
- `candidate` 是此次计算的布局位，`previous` 是上次发布值，`effective` 是本次发布或保留的值。若 `canExpand=1` 但 `button=disabled`，检查 `delivery` 是否在等尺寸变化或尺寸无效。对照显示进程 `[AllPlayLayer] viewer=layout` 确认实际收到了哪次发布。开启双指触控时常见值为 9（置灰）、11（可以展开）、15（可以收窄）。保留宽屏视频的标志独立于按钮，27 表示保留视频且可点击展开。
- D 挡从全屏自动收窄时，`firstBlock=covered` 或 `inactive` 可能与 `button=expand` 同时出现。此时可以接收点击，实际呈现仍需等 AllPlay 回到前台、遮挡解除且窗口就绪。

#### 2026.2.11 的 currentGear() 兼容性

原先合并为 `firstBlock=canShowRight` 的三条路径现在分别记录。仅当这三项之一拦截时，才追加三个判断结果、`currentGear` 解析路径和 Qt 类型信息。

- `reversing` 表示布局策略内部保留的标志。`update()` 通常先设置它，再计算布局位，所以它可能与 `gearReverse=1` 同时出现。
- `gearUnknown` 表示本次解析无法识别。若同时看到 `reversing=1 gearUnknown=1`，策略会保留已有标志。应先查本次解析失败的原因，不能只凭 `firstBlock=reversing` 认定标志异常。
- `gearReverse` 表示本次解析命中对应分支。结合下表区分宿主函数直接返回与枚举映射。

| `currentGear` | 解释 |
|---|---|
| `isGearValidFalse` | 宿主对待提交数据的有效性检查未通过，插件在调用 `VAPI_shiftState.variant()` 前返回 `Unknown` |
| `isGearReverseTrue` | 宿主辅助函数提前返回，未进入枚举转换 |
| `invalidVariant` | `VAPI_shiftState.variant()` 返回无效的 QVariant |
| `toIntFailed` | QVariant 有效，但 `toInt(&ok)` 未成功，优先核对 Qt 类型和空值标志 |
| `unmappedCode` | 已转成整数，但未匹配已有的 1–4 映射。先排除空值和未就绪的占位值 |
| `mapped` | 按已有枚举表解析成功，仍需独立依据确认该固件的枚举含义 |

`qtTypeId`、`qtType` 和 `qtNull` 分别表示 Qt 元类型编号、类型名和空值标志。提前返回时分别为 `-1`、`notRead` 和 `-1`。解析路径、类型或空值标志变化会立即重记，即使 `firstBlock` 和 `flags` 均未改变。用 `ctest -R '^allplay-layout$' --output-on-failure` 验证模拟输入下的原因切换、标志保留、日志节流和按钮恢复。

**2026.2.11 静态核对结果**

对照 [QtCarGUI 的 Build ID](cmake/2026.2.11/qtcar.buildids)、QtCarVAPI（`88ce43a869be5959ccacdcb2ffaf435c6f428855`）和 QtCarUtils（`9d73c1c7cbec1f6133598cd61f950f82f9dc6561`）。QtCarGUI 和 QtCarVAPI 均导出无参的 `VehicleUtils::isGearValid()`，两份实现引用同一符号 `VAPI_shiftState`。与参考固件 2026.26.200.11 相比，以下判断和提交语义一致。

- `isGearValid()` 检查 `pendingVariant()` 对应的待提交数据。有效标记未置位，或该标记已置位但枚举值为 `0`（Invalid）或 `5`（SNA），都会返回假。仅凭 `isGearValidFalse` 无法区分这三种情况。
- 用 QtCarVAPI 的 `ShiftStateDataValue::toStringNoLock()` 核对其引用的 `ShiftStateNameMap`，其中 1–4 依次对应 P、R、N、D，与插件现有映射一致。同库的 `PM_shiftState_map` 将 SNA 编为 7，不能用它解释这个函数的比较值。
- `isGearReverse()` 和 `variant()` 读取已提交数据。提交时宿主将待提交的值和有效标记分别更新到当前数据。两者在提交前可能不同。`qtType=notRead` 只描述插件跳过了 QVariant 转换。
- 2026.2.11 和参考版的 `commitPendingValidNoLock()` 都会复制有效标记。正常提交清除的是变更标记，待提交有效标记仍保留。没有证据表明更改定时器间隔能解决持续拒绝。
- 兼容时保留宿主有效性检查。检查失败就沿用 `Unknown`，在下次正常布局刷新时重新判断。不要用可能过期的已提交值或上次成功结果放行全屏。仅在出现 `toIntFailed` 或 `unmappedCode` 时排查转换和枚举映射。

**2026.2.11 的原厂界面和布局通知**

- `TypedDataValue<ShiftStateDataValueDataHolder>::doSetValueNoLock()` 接收 QVariant。无效输入或整数转换失败可进入 `setInvalidNoLock()`。正常变更经 `DataValueManager` 立即处理或排队处理。需要通知时先提交，再由 `ShiftStateDataValue::broadcastChange()` 依次发出通用和类型专用信号。仅凭本地库无法确定上游是否发来了有效数据。
- `GearLabelsView` 初始化时通过 `dvConnect()` 订阅 `VAPI_shiftState`，首次刷新及后续 `shiftStateChanged()` 读取已提交的有效标记和值，用于绘制标签。`VehicleUtils::gearConnect()` 也通过 `dvConnect()` 连接同一对象。标签能显示不能证明全屏条件已满足。
- 原厂 `CorianderAppView::fullScreenRequested()` 检查全屏配置，必要时调用 `isCarParked(false, false)`。这个调用在有效标记缺失时也可能返回真，不能代替有效性检查。`updateAvailability()` 设置最大化许可，`shouldBeFullScreen()` 还检查窗口能力。`appIsAllowed()` 只代表应用许可。

**运行时选择布局通知**

- 所有构建配置都在绑定窗口时调用 Qt 4 的 `indexOfSignal()`，逐个尝试连接。窗口、应用许可和挡位通知各自独立，均无需 `ALLPLAY_QTCAR_2026_2_11`。宿主的 Build ID 校验和对象布局仍使用对应构建配置。
- 窗口优先保留 `appStateChanged(State)`，缺失或连接失败再试 `appVisibleStateChanged(AppVisibleState)`。本地 2026.26.200.11 同时声明这两个信号，2026.2.11 只声明后者。两版都提供 `appIsAllowedChanged(CorianderAppView*)`。启动日志中的 `visibility` 记录选中的签名，`permissionSignal` 表示许可通知是否接通。原来的 `window signals=0` 能解释缺少窗口通知，无法解释持续的 `isGearValidFalse`。
- 仅当类型及对象地址均与布局读取源相符时，优先订阅 `valueChanged(DataValue*)`，连接失败再试 `ShiftStateDataValueChanged(ShiftStateDataValue*)`。启动日志的 `shiftSignal` 记录选中的签名，`poll` 表示仅靠轮询。通知只触发下一轮 Qt 事件中的合并刷新。首次绑定当轮照常判定，100 毫秒轮询仍保留。

**定位 `shiftSignal=poll`**

绑定时在 `layout controller ready` 后输出一条 `[AllPlayShift]`。从左到右查找第一个失败项。`skipped` 表示未执行，常见于前置检查失败或首选信号已连接。

| 字段 | 含义 |
|---|---|
| `shiftLookup` | `registry` 表示管理器查到对象，`symbol` 表示用导出符号找到，`missing` 表示两者都未找到 |
| `shiftAddress` | `match` / `mismatch` 表示对象是否与插件引用的 `VAPI_shiftState` 相同。地址不同时停止检查，不打印指针 |
| `shiftType` | 用 `inherits("ShiftStateDataValue")` 判断，结果为 `match` 或 `mismatch`。实际 Qt 类名见 `qtClass` |
| `shiftConnect` | `connected` 表示已连接，`missing` 表示两种签名均不存在，`rejected` 表示至少一种签名存在但没有连接成功。`generic` 和 `typed` 分别记录两次尝试 |

`shiftProvider` 和 `validityProvider` 通过 `dladdr` 记录插件引用的数据对象与有效性函数所在模块的文件名。2.11 数据对象由 QtCarVAPI 定义，函数可能来自 QtCarGUI 或 QtCarVAPI，两者分属不同库也符合预期。诊断不读取数据值，不额外调用有效性函数。

本地旧插件样本（SHA-256 前缀 `c243b0ea7a7b`）查找对象后丢弃了返回值，订阅路径被优化掉，日志固定为 `poll`。原声明把宿主全局对象描述成仅声明方法的空类，可能导致编译器排除其地址与 QObject 指针相同的分支。现在对宿主对象使用 `ShiftStateDataValue` 前向声明，只在既有 `variant()` 调用处使用方法声明。样本仍直接调用 `isGearValid()` 并测试返回值，订阅失败无法解释持续的 `isGearValidFalse`。

提供测试用 QtCore 库后，各配置均可用 `qtcar-optional` 检查对象缺失、地址和类型不符、签名缺失、连接失败及独立回退。2.11 的 `hosted-ui` 检查优化后的插件仍保留类型专用信号签名。用 `allplay-layout` 检查未知值保持置灰、有效输入恢复及其他限制。签名保留不能证明运行时已连接，连接成功也不能证明有效性检查通过。

### X11 全屏请求和窗口就绪时序

- 插件首次绑定和每次 100 毫秒布局定时器触发时，主动读取根窗口的 `_ALLPLAY_REQUEST_V1`。收到属性通知时仍立即调度处理。其他界面信号触发的刷新在没有请求通知时跳过读取。所有配置共用这条路径，无需判断固件版本。
- 使用一次 `XGetWindowProperty` 读取并删除有效队列，按写入顺序处理展开和收窄，迟到的通知不会重放同一批请求。首次绑定也按此处理，避免直接删除加载期间已到达的请求。协议没有发送时间，无法从属性区分上个实例遗留的请求。每条命令都要通过当前布局检查。
- P 挡全屏直接切到 D 挡时，保留原有的自动收窄和延时恢复。点击全屏会跳过本次倒计时。窗口动画未完成时用 `legacyFullRequested` 暂存点击。D 挡自动收窄后，短暂没有前台应用或普通弹窗遮挡期间也可暂存。弹窗期间仅处理 QtCar 分给 AllPlay 视图的全屏按钮触摸，`ALLPLAY_EXPAND_ONLY` 约束整次手势，避免误触手机或打开设置。
- 窗口就绪后重新检查 `canExpand()`。暂存请求最多等待 10 秒，不写入上次布局。手动收窄、切换应用、失去显示许可、相机、倒车和新预警都会取消等待。其他场景下失焦或遮挡也会取消等待。仅当 AllPlay 位于前台且允许显示时，布局策略才把无法识别的挡位临时按 P 计算。临时值不更新换挡历史，避免恢复 D 挡读数时重复触发起步收窄。

查看 `[AllPlayRequest]`，`source=notify` 表示收到了属性通知，`source=poll` 表示主动读取发现队列。`legacyFullRequested=1` 表示等窗口就绪，`present=1` 表示策略发出呈现动作。实际结果需对照 `[AllPlayLayer]`。`allplay-layout` 覆盖提前点击、取消、超时及阻止条件。隔离的 QtCar 测试在绑定前写入展开和收窄，核对无通知时也只按顺序处理一次。

### 固定窗口大小

- 原生设置页在「上车自动恢复窗口」之前显示开关。显示进程和插件共用 X11 根窗口属性 `_ALLPLAY_FIXED_SIZE_V1`，仅单个 CARDINAL 值 1 表示开启。缺失或非法值按关闭处理。同一 X 会话中重启显示进程或插件后保留设置，`_ALLPLAY_RESTORE_V1` 的上车开关和延时保持独立。
- 开启后，`LayoutPolicy` 忽略驾驶警示、泊车辅助和 P → D 起步引起的尺寸切换，清掉已缓存的预警脉冲，保留手动展开与收窄。原车预警、蜂鸣及诊断记录仍按原路径工作。若开启时正在临时收窄，允许显示时直接恢复手选大小。倒车、相机、挡位和前台权限仍优先。关闭后重新按实时信号判断，沿用原延时。
- `test_carplay_view.py` 覆盖半屏与全屏点击、滚动、独立保存、重启和非法值。用 `allplay-layout` 检查换挡、重叠警示、手动调整和相机返回。隔离 QtCar 测试在前撞期间切换开关，叠加方向盘提醒，核对宽度和原厂蜂鸣请求。

### AP 方向盘提醒与前撞预警

- `driver_alerts.h` 独立判断 `DAS_autopilotHandsOnState` 和 `DAS_longCollisionWarning`，不要求启用 FSD。2026.2.11 和 2026.26.200.11 的前撞枚举中，1 至 12 触发收窄，0、保留值、SNA 和缺失值不触发。收到有效前撞信号后保留到下一次布局处理，避免同一轮事件中预警已解除而漏掉收窄。
- 可视化前撞直接监听 `VizClient::drivableSpaceFcwActiveChanged()`。在 GUI 线程读取当前 `VizMessageData`，只使用两个固件中原厂 `ClusterNotificationsController::drivableSpaceFCWChanged()` 读取的 FlatBuffer 布尔字段（虚表位置 `0x36`）。不保存帧指针，不依赖仪表提示已显示，也不根据画面颜色判断。适配新固件时需复核字段和信号。
- 从 QtCar 的活动 `AlertList` 精确查找 `APP_w260_collisionWarningEvent`。保留普通 `ClusterNotifications` 的原厂前撞提示匹配，按本地化标题、空副标题、图标、样式和标识区分共用图标的其他提示。信号缺失时由 100 毫秒布局轮询补查。只在来源变化时输出 `[AllPlayFCW]`，其中 `das`、`visual`、`app_w260` 和 `notice` 分别表示车辆枚举、可视化前撞、活动事件和仪表提示。CarServer 的事件记录不能单独证明 QtCar 收到了哪些信号。
- 全屏时出现预警，AllPlay 退回右侧。若 QtCar 先移走全屏内容，策略可沿用最近 700 毫秒内确认的全屏状态。预警期间短暂失去前台不会丢掉恢复请求。没有手动操作时，等最后一项警示或泊车辅助解除、右窗回到前台且允许显示、无遮挡并稳定后，再按设置的秒数计时。期间再次预警会重置计时。原本为右窗、手动收窄或切换应用时不自动展开。
- 手动点「全屏」会跳过本次等待。`LayoutPolicy` 按来源记录点击时正在显示的警示和泊车辅助，每项解除后独立恢复检测。同一提示持续上报或降级时保持全屏。新来源、已解除的提示再次出现，或方向盘提醒从图标升级到蜂鸣或更高等级，都会再次收窄。新警示解除后，之前手动展开的提示不会阻止延时恢复。原厂前撞提示即使仍在显示，新的前撞信号也能再次收窄。
- Qt 信号回调记录警示出现和解除，窗口操作留到布局刷新时执行。用 `allplay-layout` 检查预警重叠、延时、提前点击和相机优先级。隔离 QtCar 测试检查方向盘提醒期间的 `ALLPLAY_CAN_EXPAND`，发送手动展开请求，确认连续多次刷新后仍为全屏，再触发短前撞预警，并模拟方向盘提醒在两次布局刷新之间解除后重来。
- 预警恢复只等待前台返回，不主动选中应用。预警结束后一直不在前台时，等待上限为 10 秒加设置的延时。倒车与相机沿用各自的恢复策略。
- DAS 和可视化前撞共用同一个激活状态。手动全屏同时覆盖本次预警的活动事件和仪表提示。两路激活都解除后，下一次前撞可以在旧提示仍显示时再次收窄。插件只读前撞信号与通知，不确认或清除原厂提示，也不调用蜂鸣播放、停止或静音接口。由 QtCar 根据预警类型决定是否发声，收窄与蜂鸣条件彼此独立。

隔离测试在宿主里单独送入无蜂鸣字段的 APVZ 可视化前撞帧，检查没有 DAS 和文字提示时也能收窄、手动展开，以及下一次短预警能否重新收窄。再单独添加和解除 `APP_w260`，检查预警持续超过设置延时仍保持右窗、解除后才开始计时，并确认以上操作没有新增音频请求。

运行 `ctest --test-dir build -R '^(allplay-layout|audio-route)$' --output-on-failure` 检查布局与音频路由。用 `tests/test_allplay_native.sh --qtcar` 在 200.11 隔离宿主检查方向盘提醒、前撞通知增删和 1920 → 1180 → 1920 的窗口变化。测试进程在插件绑定前后调用原厂 `ForwardCollisionChime` 和 `QtCarSceneAudio`，在音频服务入口记录请求，核对前车预警、连续播放、单次播放和显式停止的顺序，确保窗口切换未额外停止蜂鸣。该测试不连接扬声器，无法验证最终出声和音量。

## 2026.26.300.12 完整包

使用 CN 版 2026.26.300.12 的 [布局](cmake/2026.26.300.12/qtcar.layout)、[Build ID](cmake/2026.26.300.12/qtcar.buildids) 和 [AppBox 偏移](cmake/2026.26.300.12/qtcar.appbox)，构建方式与完整包相同，Qt 头文件仍为 4.8.7。

```sh
QT4_INCLUDE=/path/to/qt4 ./scripts/build.sh --native --test --build-dir 300-2026.26.300.12 \
    -DALLPLAY_QTCAR_PROFILE=2026.26.300.12
```

- 三个宿主库的 Build ID 与 200.11 不同。`libc.so.6` 与 200.11 字节相同，`dlopen` 和 `dlerror` 仍为 `0x8f720` 和 `0x8efc0`。
- `allplay_schedule` 是本次构建的 `allplay_sched4.so` 导出地址（当前为 `0x2770`），编译后由 [VerifyAppBoxSchedule.cmake](cmake/VerifyAppBoxSchedule.cmake) 核对。更换工具链、源码或 moc 输出后须重新构建确认。
- 安装树在 `compatibility/2026.26.300.12/` 保留三份配置，并像默认完整包一样安装 `inject/`、`restart_media.sh` 和身份文件。

## 构建环境

目标平台为 Linux x86-64，参考固件为 QtCar 2026.26.200.11。

- **macOS** 默认使用 Docker。首次运行时会按 [Dockerfile](Dockerfile) 构建 Ubuntu 24.04 工具链镜像 `local/allplay-tesla:native`，需要联网。之后以只读方式挂载源码和 Qt 头文件，在断网容器内编译。
- **Linux x86-64** 默认使用本机工具链，依赖包见 [Dockerfile](Dockerfile)。

所有构建目录都在项目的 `build/` 下。切换 `--docker` 和 `--native` 时请分开使用缓存，例如 `--build-dir host` 对应 `build/host/`。

### Qt 头文件

完整构建需要 Qt 的 Linux 头文件，版本必须与车机固件中的 Qt 一致。2026.26.200.11 使用 Qt 4.8.7，这也是默认值。其他固件用 `-DALLPLAY_QT_VERSION=4.x.y` 传入实际版本，只支持 Qt 4。头文件与该版本不符时会在配置阶段报错。每次运行 `build.sh` 都要传入，不传就恢复为默认值。如果编译 `allplay_sched4.so` 时提示 moc 不兼容，需要用该版本的 moc 重新生成 [moc_allplay_sched4.cpp](special/appbox-inject/moc_allplay_sched4.cpp)。将 `QT4_INCLUDE` 设为包含 `QtCore/QObject` 的目录。插件加载时使用宿主提供的 Qt 符号，不需要 Qt 库文件。

### libavformat

车机自带的 libavformat 缺少 HLS 和 MPEG-TS，因此接收器静态链接自己的一份。

[scripts/build-ffmpeg.sh](scripts/build-ffmpeg.sh) 下载 FFmpeg 6.1.5 官方源码（约 15 MB），校验 SHA-256，编译 MOV、HLS、MPEG-TS、AAC、FLV 解封装及 HTTP、HTTPS 支持，生成 `third_party/ffmpeg/libavformat.a`。从不含 FLV 的旧版升级时请先移走旧静态库并重新运行脚本。源码包和生成的库都由 Git 忽略。

- 下载中断时重新运行会续传。也可以自行下载 [ffmpeg-6.1.5.tar.gz](https://ffmpeg.org/releases/ffmpeg-6.1.5.tar.gz) 放到 `third_party/ffmpeg/`。
- 要重新编译，先删除 `libavformat.a`。

### Expat

DLNA 控制服务用 Expat 解析 SOAP XML。构建镜像安装 `libexpat1-dev`，目标系统提供 `libexpat.so.1`。

### libcurl

`libcurl.so.4` 运行时由车机提供。构建时链接由 [curl_stub.c](src/receiver/curl_stub.c) 生成的同名桩库，它只提供符号名，不进入发布包。

- 接收器用到新的 curl 函数时，需要在该文件中补上函数名，否则链接失败。
- 如需链接实际库文件，可传入 `-DALLPLAY_TARGET_CURL=/path/to/libcurl.so.4`，并把它依赖的 `libcares.so.2` 放在同一目录。传入空值则恢复使用桩库。

## 常用命令

```sh
# 完整构建，输出到 build/release/
./scripts/build.sh

# 只编译四个可执行程序，无需 Qt，输出到 build/no-plugin/
./scripts/build.sh --no-plugin

# 在 build/tests/ 编译并运行 CTest
./scripts/build.sh --test --jobs 4

# 在 build/tests-no-plugin/ 运行非插件测试
./scripts/build.sh --no-plugin --test

# 改用本机的 libavformat 和 curl，仅供本机测试
./scripts/build.sh --no-plugin --test --build-dir host -DALLPLAY_USE_SYSTEM_MEDIA=ON
```

测试程序在所选目录的 `tests/bin/` 下。[固件集成测试](tests/test_allplay_native.sh)单独使用 `build/integration/`，需要匹配版本的运行库和测试资源。

原生 QtCar 模式由 `allplay-rootd --service` 向 `carplay-view` 传递 `--qtcar-native`。插件使用编译宏 `ALLPLAY_QTCAR_NATIVE`。

## 构建产物

| 产物 | 源码 | 用途 |
| --- | --- | --- |
| `build/release/bin/allplay-rootd` | [src/rootd](src/rootd/) | runit 服务主进程、蓝牙、热点和设备管理 |
| `build/release/bin/allplay-usb` | [src/usb](src/usb/) | 独立的静态程序，导出固件信息和日志 |
| `build/release/bin/carplay-allplay` | [src/receiver](src/receiver/) | 接收投屏、解码和音频处理 |
| `build/release/bin/carplay-view` | [src/view](src/view/) | X11 显示、触摸和设置界面 |
| `build/release/apps/AllPlayView/libAllPlayView.so` | [src/plugin](src/plugin/) | 通过宿主的 `LoadPlugin` 接口创建界面 |
| `build/release/inject/ptrace_call` | [special/appbox-inject](special/appbox-inject/) | 远程调用 QtCar 的 `dlopen` |
| `build/release/inject/allplay_sched4.so` | [special/appbox-inject](special/appbox-inject/) | 向应用栏注册 AllPlay |

完整包由 `allplay-rootd` 跟踪 QtCar 的 PID，按需注册应用栏入口。已注册界面版由宿主负责注册。

重启 `rootd` 时，QtCar 可能仍在运行。为避免重复加载启动器导致 QtCar 崩溃，`qtcar_tick` 首次识别进程时检查 `/proc/<pid>/maps`。如果已有 `allplay_sched4.so`，日志会显示 `already has the AllPlay launcher; skipping reinjection`。新启动的 QtCar 仍按原流程等待 8 秒后加载。

AllPlayView 绑定窗口后，在 Qt 主线程上每 5 秒检查一次启动器条目。只有条目缺失且原窗口和视图仍在时，才用当前视图补回图标。编辑底栏期间会暂缓恢复。已有条目不会重新添加，也不会改动驾驶员的收藏或强制显示被隐藏的应用。恢复成功时，QtCar 日志会出现 `AllPlay: restored missing launcher entry`。添加后仍查不到条目时，等待 30 秒再试。

### 图标

- [assets/allplay.png](assets/allplay.png)：应用栏图标，180×180，随插件安装。
- [assets/allplay-1254.png](assets/allplay-1254.png)：高清原图。构建时缩小后编进接收器，用于等待、连接和出错页面。
- [assets/logo.png](assets/logo.png)：README 使用的小图。

### 发布包

`cmake --install` 生成的默认完整包目录结构如下，打包命令见 [README](README.md#2-打包)。

```text
allplay-tesla/
├── restart_media.sh                来自 special/legacy/
├── PROC_ICE_X_REBOOT.py            Odin 任务定义
├── bin/                            四个可执行程序
├── apps/AllPlayView/               插件、app.conf 和图标
├── inject/                         ptrace_call 和 allplay_sched4.so
└── identity/                       可选，包含 identity.pk8 和 certificate.p7b
```

[InstallIdentity.cmake](cmake/InstallIdentity.cmake) 在安装时检查项目根目录的 `identity/`。默认仅在两个文件齐全时成对安装，权限为 `0600`。缺少任意一份时，安装仍可完成，并清理目标包里旧的这两个文件。源文件不受影响。编译过程无需身份文件。`phone-state/` 和 `wired-pair/` 是运行时创建的配对状态，不进入发布包。

即使源码目录里有身份文件，也可在安装时明确排除。Linux 下运行 `ALLPLAY_SKIP_IDENTITY=1 cmake --install build/release --prefix dist/allplay-tesla`。使用 README 中的 Docker 命令时，给 `docker run` 加上 `-e ALLPLAY_SKIP_IDENTITY=1`。升级时直接覆盖车机目录可能保留旧文件，发布包的清理只作用于本次安装目标。

## 运行机制

### 启动进程与职责

`default` 和 `2026.2.11-full` 完整包只注册 **一个 runit 服务 `allplay`**。它包含四个项目常驻进程，由系统的 `runsv` 直接管理前台主进程 `allplay-rootd`。

```text
runsvdir -P /service                 系统
└── runsv allplay                    系统
    └── allplay-rootd --service      root
        ├── allplay-usb              root
        ├── carplay-allplay --service  tesla
        └── carplay-view             tesla
```

| 常驻进程 | 职责 | 日志 |
| --- | --- | --- |
| [allplay-rootd](src/rootd/allplay_rootd.c) | 启停并回收三个子进程，管理蓝牙配对与重连、iAP2、MFi、热点、防火墙、SIM 共享、QtCar 注册及系统级设置。 | `rootd.log` |
| [allplay-usb](src/usb/allplay_usb.c) | 每 5 秒扫描已挂载的可写 U 盘，导出固件资料和日志。 | `/run/allplay-usb.log` |
| [carplay-allplay](src/receiver/receiver.cpp) | 监听 TCP 7000，处理 CarPlay／AirPlay 会话、音视频、麦克风、触摸与按键回传、驻车播放和 DLNA。 | `media.log` |
| [carplay-view](src/view/carplay_view.c) | 创建 X11 离屏窗口，合成画面和设置页，处理触摸、布局和显示心跳。 | `media.log` |

相对路径均在 `/tmp/allplay-tesla/` 下。部署过程看 `restart_media.log`。查看服务时先确认 runit 主进程 PID 和首帧就绪记录的第一列相同，后三列依次为 USB、接收器和视图 PID。

```sh
sv status /run/allplay-tesla/sv/allplay
cat /run/allplay-tesla/sv/allplay/supervise/pid
cat /run/allplay-tesla/ready
```

**注册和升级**

[启动脚本](special/legacy/restart_media.sh)参考 [PlaidBox 的 runit 注册方法](https://github.com/jiahao2333/PlaidBox/blob/9f377e18915b51ab6e1a5579d69006dcccc736b2/realcar-appstore/bin/appstore-ctl.sh#L2193-L2257)，在 `/run/allplay-tesla/run-modes/` 保留各运行模式原有服务，向每个模式加入指向同一个 `sv/allplay` 目录的链接。只更新 `/run/runit/runsvdir/` 的运行时链接，保留当前和默认模式的选择。`/sbin/runmode_helper` 和原厂模式目录保持原样。系统 runit 不可用时脚本报错退出。

服务目录中的 `supervise` 按系统惯例链接到 `/run/service/allplay/supervise`。在 2026.26.200.11 仿真环境中，直接在服务目录下创建 `supervise` 会使 `sv` 打开 `supervise/ok` 时报 `access denied`，即使 `runsv allplay` 已经运行。升级脚本迁移旧目录时保留原有锁和管道。若新旧两处都有独立的状态目录，脚本会停止并报告冲突。

升级统一上传完整包后运行 `restart_media.sh`。脚本先检查文件和音频，再用 `sv` 整组停启。首次迁移会核对旧版由 PID 1 接管的进程路径并整体退出旧实例。脚本核对服务 PID、首帧、子进程归属、控制套接字、插件文件和 TCP 7000 后，才请求系统重启 QtCar。

新服务就绪且 QtCar 重启成功后，脚本从 `/proc/self/mountinfo` 读取挂载点，逐层卸载目标为 `/sbin/runmode_helper` 的临时挂载，露出原厂文件。没有挂载时跳过，卸载失败时报告错误。原有白名单不再保留。可用 `awk '$5 == "/sbin/runmode_helper"' /proc/self/mountinfo` 验证，预期无输出。

**故障恢复与通信**

- [服务管理线程](src/rootd/rootd_service.c)先启动 USB，等 rootd 的控制和认证通道初始化完成后再启动媒体。媒体子进程降权到 tesla，保留 pipewire 和 audio 组。主进程异常退出时三个子进程随之退出，runit 重新拉起整个服务。正常停止服务时 rootd 负责回收子进程。
- USB 退出后独立重试。视图退出时保留接收器和手机会话。接收器退出或连续 20 秒没有显示心跳时，重建两个媒体进程。连续失败的重试间隔从 1 秒倍增至最多 16 秒。子进程更换期间就绪记录暂时撤下。
- 每次启动视图，rootd 用 `SCM_RIGHTS` 把新 Unix 流套接字的一端交给接收器。两端直接收发原始帧、触摸和布局事件。[硬解直显](src/receiver/native_video.cpp)仍使用 X11 Pixmap。换视图时接收器释放旧触点、图面和未写完的帧。单独的心跳管道只向 rootd 报告出帧。
- rootd 通过 `/run/allplay-rootd.sock` 接收视图的控制请求和接收器的会话状态。接收器通过 `/run/allplay-rootd.mfi` 请求认证，视图通过 `/run/allplay-rootd.sim-info` 读取热点信息。
- 系统进程 QtCar 加载 `allplay_sched4.so` 注册图标，加载 [libAllPlayView.so](src/plugin/carplay_qtcar.cpp) 嵌入离屏窗口并协调分屏、全屏和输入。插件与接收器通过[会话 D-Bus](src/common/vehicle_bus.cpp) 交换方向盘按键和车辆数据。两个模块都使用 QtCar 的 PID，日志见 `/var/log/qtcar/current`。

**按需进程和系统服务**

| 发起方 | 进程或命令 | 触发条件和职责 |
| --- | --- | --- |
| `allplay-rootd` | [ptrace_call](special/appbox-inject/ptrace_call.c) | 发现新 QtCar PID 且启动器尚未加载时，等待至少 8 秒再尝试注册，调用结束即退出。日志见 `rootd-inject.log`。 |
| `allplay-rootd` | `bt-type`、`bt-power`、`lv`、`apparmor_parser`、`sv` | 蓝牙识别与恢复、系统策略加载、服务控制。按需操作原厂 `btd`、`qtcar-bluetooth`，切换重启任务时可能重启 `odin-engine`。 |
| `allplay-rootd` | [ip、iptables、iw、wl、tcuctl](src/rootd/rootd_net.c) | 按硬件和开关查询或配置热点、路由、防火墙和流量共享。 |
| `restart_media.sh` | `setsid`、`flock`、`sh`、`xpin`、`chpst` | 隔离启动会话、避免重复执行、准备权限和运行环境、切换用户。 |
| `restart_media.sh` | `timeout`、`pw-cli`、`audioctl`、`pgrep`、`cmp`、`ss`、`sv` | 预检音频、核对进程与插件、检查监听端口、请求系统重启 QtCar。 |

板载热点的 DHCP、MFi 服务和蓝牙 iAP2 在 rootd 内运行。DLNA、驻车播放器、媒体代理、FFmpeg 解码和音频处理在接收器内运行。BlueZ、ConnMan、wpa_supplicant、PipeWire、audiod、X11 和 D-Bus 由系统提供。包中的 `PROC_ICE_X_REBOOT.py` 由 Odin 使用，启动脚本不会单独运行它。

`2026.2.11` 已注册界面版保留四个运行程序，启动与应用注册由宿主安排，不含 `restart_media.sh` 和 `inject/`。`carplay-supervisor` 仅供 QEMU 和预览测试使用，发布包不安装它。

本地用 `ctest --test-dir build/tests -R "^(usb-startup|media-service|usb-worker)$" --output-on-failure` 检查单服务注册、重复升级、预检失败、SSH 断线、半帧断开后重连和 USB 导出。

### MFi 配件认证

`allplay-rootd` 每次启动时先检查车载芯片，蓝牙和热点关闭时也会检查。当前验证的平台是 Tesla Poppyseed、AMD、CN 2026.26.200.11。[硬件实现](src/rootd/mfi_device.cpp) 核对 Tesla 厂商和 AMD MP2 适配器名称，只访问原厂 `/opt/functional-tests/test-apple_mfi_detect.sh` 指定的 `/dev/i2c-2`、地址 `0x10`。没有扫描其他总线，也不强制抢占已绑定的地址。寄存器定义参考 Apple [HomeKit ADK](https://github.com/apple/HomeKitADK/blob/master/HAP/HAPMFiHWAuth%2BTypes.h)。该适配器上选寄存器与读取要分开，芯片忙时只重试失败的步骤。

1. 检查 MFi 3.0 版本、自检标志和证书长度，分块读取 PKCS#7 证书。让芯片对本地随机生成的 32 字节摘要签名，用证书中的 P-256 公钥验签。芯片私钥留在芯片内。
2. 芯片不可用时才加载文件。文件身份也须通过本地签名和验签。两者都不可用时阻止 CarPlay 认证，保留设置页和 DLNA。状态快照 v5 在 v4 末尾追加 `mfi_missing`。只有值为 1 时「无线连接」旁才提示补齐文件，旧版或未知状态不提示。
3. 蓝牙 iAP2 和接收器共用同一身份。接收器通过 [本机通道](src/common/mfi_channel.cpp) 获取证书并完成 AirPlay 和会话内 iAP 认证。`/run/allplay-rootd.mfi` 是独立的 Unix 套接字。服务端检查接收器 UID、可执行文件及请求进程，接收器检查服务端 UID 和证书。只有 `rootd` 打开 I²C 设备或身份文件。芯片操作串行，认证途中失败不会切换证书。切换身份需一起重启守护进程和接收器，升级时也要同步更新设置页。

**验证方法**

- 在 Linux 测试构建目录执行 `ctest -R '^(install-identity|mfi-device|mfi-channel|rootd-iap2|rootd-state)$' --output-on-failure`。这些测试只用临时身份或模拟设备。设置页的显示、隐藏和旧版快照兼容性由 [test_carplay_view.py](tests/test_carplay_view.py) 覆盖。
- 单独检查硬件时，运行 `cmake --build build/tests --target mfi-probe`，在目标车机上单独运行 `build/tests/tests/bin/mfi-probe`。该程序不使用文件回退，不接受外部待签数据，也不随发布包安装。正在使用芯片的新版守护进程持有设备锁，此时直接查看它的启动日志。
- 配对时查看 `rootd.log`。启动行 `MFi source=chip` 或 `MFi source=files` 表示本地验签成功，`unavailable` 表示两种来源都不可用。看到 `MFi accepted by phone` 表示 iPhone 已返回 iAP2 认证成功消息。还需确认能建立 AirPlay 会话并投屏。本地验签无法确认 iPhone 对 CarPlay 的授权判断。

### U 盘诊断导出

`allplay-usb` 在服务中始终以前台方式运行。首次部署若媒体预检失败，同一 `allplay` 服务可只运行 USB 诊断，升级脚本会返回失败。已有服务的升级预检失败时保留原服务。`/run/allplay-usb.lock` 防止重复运行，`/run/allplay-usb.log` 记录导出结果。单独启动导出程序不需要 Qt、音频或蓝牙服务。

每 5 秒检查系统已挂载的可写 USB 卷，包括 TeslaCam 盘，跳过临时、格式化和更新挂载。每个卷根目录的 `allplay-debug/` 约需 106 MiB，日志另占空间。QtCar 日志可能含个人信息，请只接入可信的 U 盘。

| 文件 | 来源及更新方式 |
| --- | --- |
| `manifest.json` | CPU 型号和架构、内核、固件版本、地区、平台、变体、构建时间、发布范围、Qt 版本，以及 `/etc/customer-version`、`customerVersion.txt` 和 `version.txt` 的原文 |
| 二进制文件和 `SHA256SUMS` | `QtCar`、`libQtCarGUI`、`libQtCarUIFramework`、`libQtCore` 和 `libc.so.6` 的实际文件。清单中有源路径、大小和 SHA-256 |
| `logs/*.log` | `/tmp/allplay-tesla/` 顶层当前日志，包括 `restart_media.log`、`rootd.log`、`rootd-inject.log`、`media.log`，以及 `/run/allplay-usb.log` |
| `logs/bluetooth.log` | 前后排 HCI、驱动、USB 厂商号、产品号和设备修订号，原厂服务报告的硬件和软件版本，AllPlay 当前选卡、广播状态及前排补丁和回退信息 |
| `logs/qtcar.log` | 整份 `/var/log/qtcar/current`，不收集轮转归档 |

在 `allplay-debug/` 下运行 `sha256sum -c SHA256SUMS` 可校验已导出的二进制文件。固件资料缺失时仍会保存可用项，`complete` 为 `false`，约 60 秒后重试。日志由独立线程每 5 秒同步，源文件新增内容时只追加差异，轮转或截断后替换。日志独立于 `complete` 状态。

`bluetooth.log` 保存最新快照，内容不变时不重写。静态导出程序按前后排标记从 sysfs 提取驱动和 USB 型号，非 USB 控制器的 USB 字段通常为 `unknown`。rootd 约每 30 秒读取两侧原厂服务的 `adapterHardwareVersion` 和 `adapterSoftwareVersion`，选卡或补丁状态变化时提前刷新。服务状态和版本变化也会写入 `rootd.log`，可按 `allplay-rootd: Bluetooth` 筛选。

前排 `running`、`lmp` 和芯片信息来自守护程序对当前控制器的最近一次有效检测，`expected` 来自车机自带的补丁。诊断不唤醒蓝牙、不额外发起 HCI 查询或搜索，也不导出设备名称、地址和配对密钥。rootd 通过带写锁的 `/run/allplay-rootd.bluetooth` 发布快照，进程退出或旧版缺少快照时显示 `allplay runtime=unavailable`。单个字段缺失显示 `unknown`。

本地用 `ctest --test-dir <构建目录> -R 'usb-worker|rootd-adapter-bus'` 检查前后排版本、服务延迟启动、快照失效、控制器替换和 USB 日志更新。

### 蓝牙

`allplay-rootd` 将原厂服务的 `adapterAddress`、udev 标记和 BlueZ 的 `Adapter1.Address` 对应起来，并向内核确认经典蓝牙（BR/EDR）已启用。HCI 编号可能变化。当前地址写入 `/run/allplay-rootd.adapter`，接收器在每次响应 AirPlay `/info` 时读取，快照无效时省略蓝牙标识。

#### 前后排支持范围

在 CN 2026.26.200.11 的 rootfs 中，`/usr/bin/is-tcu-available` 检查 `TCU0001:00`。有 TCU 时，`/usr/bin/bt-type` 选择 `qca-tcu` 或 `qca-elektra`，`/etc/sv/btd/run` 启动前排 `stack-synergy`。直连 QCA7605（`BTQC6595:00`、`/dev/ttyBT`）由 `bt-type` 选择 `qca`。固件保留了 `bluez-tcu`、`bluez-qca` 和 `btattach` 分支，这版选择脚本不会自动进入前两条 BlueZ 分支。带后屏和相应 USB 蓝牙硬件的车型由 `/etc/sv/btd-rear/run` 启动 `stack-bluez-rear`。

原厂前排可用 `com.tesla.BluetoothStack` 搜索和配对手机，但在其公开 D-Bus 接口中未找到注册自定义蓝牙服务或交付 RFCOMM 连接的接口。AllPlay 还需要 BlueZ 的 `ProfileManager1.RegisterProfile` 和 `Profile1.NewConnection` 来建立 iAP2 通道。只有原厂前排服务、没有对应 BlueZ 控制器时，前排无法用于当前的 CarPlay 流程，因此需要切换到固件的 `bluez-tcu` 或 `bluez-qca` 分支。

#### 前排 BlueZ 切换

`allplay-rootd` 在所有车型上默认优先使用前排蓝牙。`restart_media.sh` 保留外部传入的 `ALLPLAY_BT_ADAPTER`，可显式设为 `front` 或 `rear`。

开启 CarPlay 蓝牙时，找不到可用控制器会尝试将前排切换到固件自带的 `bluez-tcu` 或 `bluez-qca`。自动模式下，即使后排可用，只要 BlueZ 清单完整、没有前排标记且原厂前排地址在清单中没有匹配项，rootd 也会先检查能否切换前排。切换成功后重新选卡。硬件不支持、未满足驻车或空闲条件、切换失败时，仍可使用后排。关闭蓝牙时刷新设备列表和执行只读检查均不会触发切换。

1. 写 `/run/allplay/bt-type`，把 `/usr/bin/bt-type` bind mount 到它。先给替换文件添加 XPin exception；若 exception 导入失败或仍被 XPin 拒绝，再临时写 `/sys/kernel/security/xpin/enforce=0`。随后确认 `/usr/bin/bt-type` 确实返回目标分支（`bluez-tcu` 或 `bluez-qca`），不会在脚本仍不可执行时重启 `btd`；旧脚本曾由此误入 `stack-lgit`。再次导入已存在的例外会返回 `EINPROGRESS`，按已放行处理。
2. TCU 只把 `/usr/bin/btattach`、`/usr/bin/bt-power-tcu`、`/usr/bin/bttcuctl`、`/usr/bin/bt-reset` 的 AppArmor profile 加载为 complain。直连 QCA 使用原厂 `bluez-qca` 对应的 AppArmor profile，实测无需改 complain。不要替换 `btd`、`bluetoothd`、`btd-helper` 或 `obexd` 的 profile：实车确认清空 `btd` profile 后它无法连接系统 D-Bus，日志会出现 `Not connected to DBus`。
3. 仅在原厂栈为 `qca-tcu` 或 `qca`、对应串口和服务齐全、车载固件目标明确时切换。先确认 P 挡、零车速和原厂前排空闲，停止前排 `btd` 并保护 Synergy 配对库，再启动 BlueZ。直连 QCA 在启动 `btd` 前还要调用 `bt-power cycle`，因为 `bluez-qca` 的 `btattach -P qca2` 会自行重新下载补丁和 NVM，不能复用已加载 Synergy 补丁的控制器。初次切换等待 5 秒后检查 `/var/run/btd/bt-front`，再等最多 10 秒。控制器就绪后，TCU 用 `sv start qtcar-bluetooth` 保留已经运行的客户端，直连 QCA 仍重启客户端。若控制器未出现，尝试恢复 Synergy。TCU 补丁自动恢复期间使用下文的慢启动处理。

TCU 实车上前排为 `hci1`，在 `/sys` 中属于虚拟控制器；直连 QCA 切换后是 UART 控制器，本车为 `hci0`。地址与原厂前排 `adapterAddress` 相同。切换过程中后排 `hci0` 和 `btd-rear` 持续运行。控制器编号可能改变，实际归属以标记文件和地址为准。切换不会写回 rootfs，重启车机后默认恢复 Synergy，rootd 会按需再次切换。仅关闭 CarPlay 蓝牙不会切回 Synergy。前排 BlueZ 使用独立配对库，首次使用可能需要重新配对。

#### 前排补丁检测与恢复

rootd 按硬件能力和实际运行的 RAM 补丁判断，不按整车版本、平台代号、BlueZ 版本或固定的 LMP 子版本放行。

- 检查 TCU 设备、`/dev/ttyBtTcu` 字符设备链接和原厂服务。读取 `/lib/firmware` 及其 `qca` 子目录中同代 `gnnvNN_tcu.bin` 和 `gnbtfwNN.tlv` 的文件头，从 TLV 获取产品号、ROM 和目标补丁号。缺失、格式异常、目标冲突或链接指向固件目录之外时不切栈。直连 QCA 用 `BTQC6595:00`、`/dev/ttyBT` 和同代 `gnnvNN.bin` 做同样的目标检查，两个传输的 NVM 分开匹配。
- 用前后排标记、原厂地址、BlueZ 服务进程和 HCI UART 地址核对前排身份。先读取 HCI 本地版本，确认厂商为 Qualcomm 且 LMP 子版本与原厂报告一致，再查询 QCA 的产品号、ROM、SoC 和 RAM 补丁号。报文格式参考 Linux [btqca.c](https://github.com/torvalds/linux/blob/master/drivers/bluetooth/btqca.c) 和 [btqca.h](https://github.com/torvalds/linux/blob/master/drivers/bluetooth/btqca.h)。TCU 的补丁和 NVM 由原厂 Synergy 初始化；直连 QCA 切到 `bluez-qca` 后由内核 `qca2` 驱动下载，rootd 只读版本，不主动下发补丁。
- 只有产品号和 ROM 与目标一致且响应有效，才比较补丁号。即使运行版本从未见过或高于目标，同样按不匹配处理。无法读取、版本字段无效、硬件不符或控制器归属有疑问时等待下次采样，不重启、不计失败。

运行 `allplay-rootd --check-front-firmware` 可独立检查前排。下列脚本默认使用运行中的 rootd，也可传入待测二进制的绝对路径。检查不启动服务、不搜索、不访问配对库。输出中的 `allplay_selected` 表示 AllPlay 当前是否选择了这个前排控制器。

```sh
ssh car 'bash -s' < tools/lab/front-bt-status.sh
```

| 退出码 | 输出 | 含义 |
| --- | --- | --- |
| 0 | `warm` | 运行补丁与车机自带目标一致，不能据此确认射频或配对正常 |
| 1 | `mismatch` | 硬件匹配，运行补丁与目标不同 |
| 2 | `unknown` | 无法确认硬件、固件或运行状态，或当前 rootd 不支持该检查 |

**守护和回退**

以下 TCU 二次恢复和回退预算仅用于 `bluez-tcu`。直连 `bluez-qca` 上报补丁状态，掉电恢复由独立的守护逻辑处理，见下文「前排直连 QCA」。

1. 切栈时只识别配对文件的 XML 根标签。Synergy 库在原目录原子改名为 `.allplay-synergy-bt_devices.xml`，保留原 inode 和权限。BlueZ 和 QtCarBluetooth 就绪、前排连续稳定约 4 秒后恢复原名。切换失败时回退，rootd 异常退出后下次启动检查遗留暂存。遇到 LGIT、备份、格式异常或文件冲突时暂停切换，不覆盖目标文件。
2. TCU 重启可能丢失 RAM 补丁，重新挂接 H4 后需要再读版本。自动选卡临时使用后排时，继续检查 AllPlay 接管的前排 TCU，每 3 秒复查缺失的前排。手动指定后排或已耗尽预算回退后排时跳过。前排补丁正常时保留当前选卡。
3. 补丁匹配时每 10 秒采样，读数未知时每 5 秒采样。首次发现不匹配后约 2 秒复查，暂停该前排的新搜索。只有连续两次读到同一控制器、同一目标和同一组不匹配的版本才考虑恢复。更换控制器、读数无效或两次间隔超过 20 秒都会中断连续采样。
4. 仅在 P 挡、车速为零、接收器空闲、没有搜索、配对、手机操作、通话、媒体或前排设备连接时操作。后排临时广播时还要确认后排空闲。条件不满足时保留次数，约 3 秒后复查。搜索和接收器活动期间暂停探测，空闲后在主循环继续。停止 AllPlay 广播后再次确认补丁和空闲条件。调用原厂蓝牙 sleep 退出 H4。符合直载条件时先尝试下文的 TCU 直接加载，其余情况通过 wake 恢复 Synergy 初始化。回到前排 BlueZ 后再读实际补丁。等待前排重新注册时不提前选后排。期间原车蓝牙可能短暂不可用。
5. 每轮最多尝试两次，间隔至少 120 秒。连续匹配 60 秒后清零。第二次操作后仍须重新连续确认不匹配，满足同样的停车和空闲条件才将前排交还 Synergy，不再切回前排 BlueZ。切栈本身连续失败两次或第二次恢复时切栈失败，也结束前排重试。原厂恢复无法确认时记录日志并停止操作前排。
6. 回退后 AllPlay 仅尝试可核实的后排，即使启动时指定了前排。没有可用后排就暂停 CarPlay 蓝牙，热点不受影响。显式重新开启蓝牙或重启 rootd 才解除本轮限制。

**Ultra 的 TCU 直接加载**

仅在两次检测和停播后的复核均确认前排 TCU 为 QCA7605 V2、产品 `0x12`、SoC `0x400B0200`、ROM `0x0200`、冷版本 `0x0FB9` 时尝试。目标限定为车机自带的 `gnbtfw20.tlv` 和 `gnnv20_tcu.bin`，检查长度、文件归属和 SHA-256。直连 UART、BCM、后排和其它固件不走这条路径。

已注册的前排 HCI 被移除时，QtCarBluetooth 会触发重置。不要在运行中的前排上切换 HCI 用户通道。复用原厂 sleep 后的空闲窗口，确认原始选择器为 `qca-tcu`，QtCarBluetooth、btd 和 btattach 均已停止，调用 `bt-power on` 启动隧道。验证 `/dev/ttyBtTcu` 指向的伪终端、行规程及服务状态，独占打开并按 H4 字节流收发。核对地址、厂商和芯片版本。参照 [Linux 的 QCA 串口初始化](https://github.com/torvalds/linux/blob/master/drivers/bluetooth/hci_qca.c) 发送速率切换请求，设置本地伪终端至 3 Mbaud，收取应答并再次读取冷版本。按 [Linux btqca](https://github.com/torvalds/linux/blob/master/drivers/bluetooth/btqca.c) 的 TLV 分段格式发送补丁及 TCU NVM。仅在内存副本填入该控制器的原地址。检查补丁末段和各 NVM 分段应答，复位后回读 RAM 版本和地址。释放通道后沿用已有 BlueZ 启动和配对库保护流程。

原厂重启会在第一次能读版本之前启动 `bt-migrate`。AllPlay 已接管 `bluez-tcu` 时，检测到前排标记消失就先暂存 Synergy 文件。仅允许本次主动暂存的文件随下一次恢复继续，交接成功或即将唤醒 Synergy 时还原。未发生交接时，前排标记连续出现 10 秒再还原。预先存在的暂存、冲突文件和 LGIT 不接管。测试时对照重启前后的文件 inode 和 SHA-256，同时检查是否有新的迁移记录。

每轮仅首次恢复尝试直接加载。日志依次检查 `direct start`、`direct verified`、`handover ready`、`result=warm` 和前排广播。`nvm=ack` 只说明设备接受了传输。加载失败时输出 `direct failed` 的阶段和耗时，分段失败另记偏移与返回码。仍独占生命周期时先关闭隧道清理部分下载，随后本次直接转原厂 wake，避免为同一次失败等待两分钟。出现 `requesting OEM QCA initialization` 的轮次单独记录为兜底。

运行 `ctest -R 'rootd-front-(guard|load)' --output-on-failure` 检查服务状态、伪终端分包、异常应答、断线和回读失败。整包升级后分别测试前排蓝牙冷启动与 TCU 重启。用同一个单调时钟记录重启、首次冷读、直载验证、前排广播及恢复预算清零时间。每轮核对 `--check-front-firmware` 的 RAM 版本、原地址、配对库摘要及是否有回退。确认稳定后再开始下一轮。

**Ultra 的 TCU 慢启动处理**

- 原厂唤醒后约每秒检查一次前排服务。要求同一个 D-Bus 服务连续健康 10 秒，服务变更、健康状态异常或采样间隔超过 3.5 秒都重新计时。切换前仍需通过原有的空闲和配对库检查。
- 从请求启动 `btd` 起，控制器出现、客户端启动和服务稳定共用 105 秒。若 `sv -w 10 start btd` 等到超时退出，仍检查后续注册。主循环按时复查，期间不重复切栈。前排标记出现后启动客户端，确认同一服务连续健康 4 秒且 BlueZ 中能选到与标记一致的前排，再恢复配对库并继续广播注册。提前就绪就继续，标记抖动不会延长截止时间。
- 到期仍未就绪或服务启动明确失败时恢复原厂栈，沿用原有两次限制。用户关蓝牙或守护进程正常退出也会撤销未完成的切换，不扣切栈失败次数。105 秒仅覆盖切回 BlueZ 的阶段，原厂初始化、命令返回和失败清理还需要时间。

在 `logs/rootd.log` 中筛选 `front Bluetooth:`。每次判定暂缓时，`recovery deferred` 记录检查阶段、首个阻塞原因、当前选卡、已用次数、下次复查间隔和剩余冷却时间。持续忙碌、没有执行新探测时，重复提示最多每 10 秒一次。原厂命令失败记录返回值，切栈失败记录失败步骤，`handover timeout` 记录阶段、原因和耗时，重新读到有效补丁后查看 `recovery verification`。日志不输出设备地址或原始车辆信号。

```text
front Bluetooth: recovery deferred stage=rear reason=device-connected selected=rear attempts=0/2 retry_ms=3000 cooldown_ms=0
front Bluetooth: recovery verification attempt=1/2 result=warm
```

本地可运行 `ctest --test-dir <构建目录> -R 'rootd-(front-|adapter|control|reconnect)' --output-on-failure`。测试使用模拟固件头、HCI 响应和隔离 D-Bus，覆盖 TCU 重启后从 `0x0FB9` 恢复至 `0x4D41` 的状态变化、后排临时接管和持续占用、搜索或连接状态不明、手动指定、直连 QCA 和 BCM、陌生补丁、硬件不符、控制器重新注册、重试间隔、第二次成功、耗尽重试和配对库保护。

慢启动测试在 `rootd-front-guard` 和 `rootd-adapter-bus` 中模拟原厂服务暂时不可用、服务重启、正常快速就绪、60 秒后控制器才出现、标记丢失、105 秒超时和取消切换。模拟测试不涉及实际 TCU 断电。

#### 前排 TCU 恢复已配对手机

在 200.11 上，原厂客户端可以在前排 `btd` 切到 BlueZ 后自行重连。此时重启 `qtcar-bluetooth` 会触发 `currently connected to a device, disconnecting first`，随后 BlueZ 将手机标为 `Blocked=true`。普通 iAP2 重连会跳过这部手机。设置页的蓝牙开关独立于单台手机的阻止状态。已开启的开关在后台重新注册期间保持开启，用户点关仍立即生效，切换结束后跟随实际结果。首次打开界面时若后台正在恢复，仍以当时的快照和启动提示为准。

在 200.11 的前排 TCU 上，ACL 超时后，原厂 `com.tesla.BluetoothStack`（`btd`）会通过 `Properties.Set` 写入 `Device1.Blocked=true`。直接调用 `connectDevice` 会拉起原厂音频连接。复现时，`QtCarBluetooth` 在连接后进入 `moveToIdle`，主动调用 `disconnectDevice`，随后 `btd` 又阻止了同一台手机。通过系统总线按单个设备路径观察 `Blocked` 的写入，核对发送方的唯一名称与原厂服务当前所有者，可区分本地断开和手机拒绝。

前排 TCU 在以下场景向原厂请求一次手机接入模式。

- 控制器修复前，保留列表里唯一一部当时未被阻止的 iAP 手机，最长 60 秒。
- 已知是历史故障时，明确开启「CarPlay 蓝牙」或执行 `allplay-rootd --request bluetooth on`。前排服务尚未就绪时，最多等 60 秒取得首份设备列表。单独重启 rootd 不解除来源不明的阻止。
- 当前 BlueZ 所有者报告 `Device1.Disconnected(org.bluez.Reason.Timeout, ...)`，且同一路径在 2 秒内变为阻止。空闲时最多保留 30 秒，冷却 60 秒。原厂有主动断开记录时还需通过下述核对。
- 200.11 的 QtCar 界面在 `BluetoothManager::displayStateChanged()` 中发出 `asyncGoIdle` 和 `asyncDisconnectAllHidDevices`。QtCarBluetooth 收到 `BluetoothImpl::goIdle` 后调用 `smGoIdle`，随后原厂 `btd` 对该手机发出断开。此时手机可以先结束 ACL，BlueZ 因而报告 `Reason.Remote`。仅凭 `Local`、`Remote` 或状态机的 `user disconnected from device` 无法判断谁发起断开。

处理显示关闭引起的断开时，要求同一控制器、同一设备先断开且在 2 秒内被阻止。允许投屏自然结束，最多保留事件 60 秒。主线程仅在处理新事件时读取 `/var/log/{qtcar,qtcar-bluetooth,btd}/current` 的末尾，每份上限 256 KiB，按外层带时区的时间戳匹配。要求 `Going to Idle for DisplayOff`、`goIdle`、`smGoIdle`、`disconnectDevice`、批量断开 HID 及原厂同一手机的断开指令吻合。显示关闭和服务请求相差不超过 250 毫秒，批量指令在 1 秒内，原厂断开到蓝牙事件至多 5 秒。只请求一次，冷却 60 秒。日志缺失、轮转导致证据不全、时钟跳变、重复指令、手机不符、`disconnect`、`disconnectByAddr`、切换手机或忘记设备时保留阻止。只记录判断结果，不复制原厂日志和手机地址。

仅在前排 `bluez-tcu` 补丁匹配、广播正常且空闲时执行。原厂和 BlueZ 必须确认相同控制器、同一部唯一的已配对且已信任手机，BlueZ 还须确认绑定、手机类别、iAP 服务和阻止状态。若有其他前排设备则跳过，避免影响同类设备。向原厂唯一总线名请求 `setIncomingConnectionMode("phone", true)`，由原厂决定是否放行。rootd 不写 `Blocked`、`Trusted` 或配对库。关闭时仅在原控制器、原服务和原手机仍可核实并空闲时释放接入模式。

运行 `ctest -R 'rootd-(adapter-bus|front-guard|front-idle|reconnect|front-store|pairing|wifi)' --output-on-failure`。`rootd-front-idle` 回放脱敏后的三个原厂组件的日志，`rootd-reconnect` 用私有总线验证同一对象和信号归属。远端在 `rootd.log` 核对 `incoming phone mode trigger=display-off`、受理结果和后续 `blocked=no`。手动断开时检查 `keeping phone blocked`，确认没有发起接入请求。热点和接收器就绪后核对 `requesting paired phone iAP2 service`。分别确认 `Connected=true`、`ServicesResolved=true`、端口 7000 已连接及 `media.log` 有可见视频帧。

2026-12-25 在 CN 2026.26.200.11、前排 `hci0`、补丁 `0x4D41` 下，旧配对从已阻止恢复到原厂电话、媒体连接及 CarPlay 显示。配对设备标识和 Synergy 配对文件校验一致。本次未强制触发固件冷启动。部署期间原 QtCar 进程在启动器再次加载时发生一次 SIGSEGV，系统自动重启界面后恢复，原厂蓝牙进程未重启。

#### 前排能打开但搜不到手机的实车记录（CN 2026.26.200.11）

以下结果来自此前的 Poppyseed TCU 实车测试。新的动态识别和两次失败回退流程只做了本地测试。该车上 LMP 子版本 `0x4D40` 对应 RAM 补丁 `0x4D41`，两者不能直接比较。

原厂 Synergy 加载 `gnbtfw20.tlv` 和 `gnnv20_tcu.bin` 后报告 RAM patch `0x4D41`、NVM `0x0009`。切到 `bluez-tcu` 后，`btattach` 只用 H4 挂接。QtCarBluetooth 初始化时发现 `bt_devices.xml` 会运行 `bt-migrate lgit-front`。实车上 Synergy 文件的根节点是 `bt_devices`，迁移脚本查找的是 `X_CYPRESS_COM_BluetoothAdapter/bt_devices/device`。**迁移报告 0 台不代表原文件为空**。原厂迁移脚本退出时会清理旧文件，迁移成功后 QtCarBluetooth 还会调用 `bt-reset`。

实车上，执行 `bt-power cycle` 后控制器退回 `0x0FB9`。另一次原厂电源操作重叠，日志出现 `bt-power already running. Exit.`，未发生断电，补丁保留。此时同一条 TCU 隧道能回传搜索结果。第一次前排发现了作为可见对照的后排和 iPhone，恢复后排不可见后，第二次前排仍发现 iPhone。两轮 HCI 结果事件分别为 4 和 2，硬件错误均为 0。事件数不等于设备数。此验证只覆盖发现阶段。

**实车冷启动验证（一次）。** 停车且无活动连接时重启前排蓝牙，rootd 识别到 `0x0FB9`，首次恢复即加载原厂 `0x4D41` 和 NVM `0x0009`。从发起冷启动到重新广播约 43 秒。切栈期间观察到 Synergy 文件暂存和恢复，BlueZ 接管后没有再次触发 LGIT 迁移。广播设置出现一次 D-Bus 失败，约 5 秒后自行重试成功，前排 BlueZ 可见 CarPlay 和 iAP2 两项服务。原厂前排搜索开始时列表为空，4 秒后发现一台 iPhone，HCI 上报 2 个结果事件、0 个硬件错误。未发起配对，尚未验证既有配对重连、投屏及整车休眠唤醒。

回归时在 P 挡、零车速且无活动连接下，从冷启动和已有配对两种状态分别验证。等 QtCarBluetooth 稳定后再读版本，保持 iPhone 蓝牙设置页打开，用前排连续搜索两次，核对 HCI 结果、原厂设备列表和 AllPlay 列表。另行验证配对记录保留、iAP2 和投屏，最后复核通话和后排蓝牙。

#### 选择和配对

自动选卡先避开刚初始化失败的控制器，再优先选择已识别且支持经典蓝牙的前排。虚拟 TCU 和尚未上电的前排也适用，后排已有 iAP 配对或连接不改变优先级。前排不可用时，其余候选仍依次按 iAP 连接、实体控制器、iAP 配对、后排标识、上电状态排序。广播正常时不主动换卡。

启动守护进程时可用 `ALLPLAY_BT_ADAPTER=front` 或 `rear` 固定到指定一侧，地址无法核实时不切换到另一侧。已确认前排恢复失败后的回退规则见上文。取消该变量或设为 `auto` 后重启守护进程即可恢复自动选择。

设置页仅在已识别且空闲的控制器上提供「配对新手机」。前排调用 `/BluetoothStack`，后排调用 `com.tesla.BluetoothStackRear` 的 `/BluetoothStackRear`。搜索和配对绑定到同一控制器和 D-Bus 服务进程，用户选中后再核对手机身份。原厂 `deviceIds` 支持 12 位十六进制和带分隔符的 17 字符地址。匹配 BlueZ 设备时统一格式，调用原厂方法时保留原始 ID。多个不同 ID 对应同一地址时拒绝配对。后排和原厂 `bluez-bcm`、`bluez-qca` 前排通过各自的原厂栈请求 `setIncomingConnectionMode("phone", true)`。两侧的配对记录独立，切换后可能要在目标控制器上重新配对，原有记录无需清除。

#### 前排直连 QCA

同为 Spinach，前排也可能使用 QCA 串口。以车机的 `bt-type`、控制器归属和串口设备为准。直连使用 `/dev/ttyBT`、`gnnvNN.bin` 和同代 `gnbtfwNN.tlv`。TCU 使用 `/dev/ttyBtTcu` 和 `gnnvNN_tcu.bin`。两类 NVM 分开匹配。

- `qca` 对应原厂 Synergy。满足上文切换条件时，rootd 会尝试切换到固件 `bluez-qca`，并先断电重启控制器。BlueZ 无服务且前后排均无控制器标记时，`--check-bluetooth` 返回 1。查询被拒、超时或服务缺失但标记仍在时返回 3。未找到可用的前排时，`--check-front-firmware` 返回 2。诊断区分固件文件的 `expected` 和实时控制器的 `running`，无法直接读取时保留 `unknown`。
- `bluez-qca` 保留原厂确认代理，日志中的 `pairing=native` 指该代理。仅在前排标记、服务、硬件、固件和控制器匹配时读 QCA 版本。连续不匹配也只记录状态，不触发 TCU 的重启、回退或暂停搜索。
- 用户选择本轮新发现的手机后，停止原厂搜索，由 BlueZ 调用 `Device1.Pair`。等调用成功、`Paired` 和 `Bonded` 均为真，且原厂 `devicePaired` 确认后，仅对从发现起一直处于阻止状态的这台手机写一次 `Blocked=false`。读回已放行且未连接时调用一次 `Device1.Connect`。`Connected` 和 `ServicesResolved` 同时为真后再稳定复查 1.5 秒。服务更换、设备身份变化、请求被拒或再次阻止时结束本轮。此流程不处理旧设备，不设置 `Trusted`，也不在守护循环中反复解除阻止。
- `rootd-discovery` 用隔离 D-Bus 测试延迟确认、连接中断、再次阻止、拒绝和取消。实车手动调用 BlueZ 配对后曾观察到绑定成功但 `Blocked=true`。解除一次并连接后，连续观察 66 秒，原厂电话和媒体均已连接，期间未再次阻止。新版设置页的完整配对流程仍待实车验证。
- 一台 Spinach 实车的直连 QCA7605 V2 使用 Synergy，启动日志报告 RAM `0x4D41`、NVM `0x0009`。临时选择脚本被 XPin 拒绝，原厂服务进入 `stack-lgit`，未出现前排 HCI。自动恢复后核实原始配对库、串口参数和服务状态。在 P 挡、零车速、无通话和媒体连接时，手机停在蓝牙设置页，原厂前排搜索 12 秒，约第 6 秒发现一台 iPhone。未发起配对。该结果只验证 Synergy 搜索，尚未验证 AllPlay 的 iAP2 和投屏。
- 2026-12-24 在这台直连 QCA7605 V2 上验证：`--check-front-firmware` 在切换前读出目标 `expected=0x4D41`。构建的 rootd 在 P 挡、零车速下请求打开蓝牙后，导入 `/run/allplay/bt-type` 的 XPin exception，覆盖脚本返回 `bluez-qca`；停止 Synergy、暂存配对库后先 `bt-power cycle` 再启动 `btd`，内核 `qca2` 重新下载 `gnbtfw20.tlv` 和 `gnnv20.bin`，日志出现 `QCA setup on UART is completed` 和前排 `hci0`，rootd 随后记录 `selected hci0 (front, BR/EDR) stack=bluez-qca pairing=native` 并开启广播。若跳过断电，内核会在 Synergy 已加载补丁的控制器上再次下发 TLV，报 `QCA Failed to send TLV segment (-110)` 并触发硬件错误 `0x40`。验证后恢复了 `qca`/Synergy；iAP2 和投屏仍需验证。

##### 维修模式退出后的掉电恢复

直连 QCA7605 实车退出维修模式后，`bt-type` 仍为 `bluez-qca`，但前排 HCI 和标记消失，`btd` 与 `btattach` 均停止，`bt-power state` 返回 `BT power=off`。此时原厂蓝牙服务无法响应切栈前的空闲检查。手动执行一次 `bt-power btdon` 后约 6 秒恢复广播，手机随后回连。恢复后 `BLUETOOTH_serviceState` 仍可能显示 `Shutdown`，守护不使用该值。

- AllPlay 仍请求开启蓝牙，允许选择前排，且 BlueZ 明确未找到可用控制器时，rootd 检查直连硬件、固件、`bluez-qca` 选择器和前排标记。维修模式必须明确关闭，车辆须挂 P 挡且车速为零，接收器空闲，无搜索、待处理开关或唤醒冻结。还须确认电源关闭、两个服务均为 `down`，且 `com.tesla.BluetoothStack` 没有所有者。关键状态未知时不操作。
- 连续两次检查均满足条件，间隔 5 至 10 秒，才请求原厂 `bt-power btdon`。不重复切栈、不主动断电、不改配对库。交由常规控制器选择和广播流程确认恢复。首次请求后至少等 120 秒再重新采样，最多请求两次。前排直连恢复广播或用户关闭蓝牙后重置计数。
- 本地运行 `ctest -R '^rootd-front-guard$' --output-on-failure`，覆盖维修模式、服务启动中、状态读取失败、采样过期和重试上限。实车复测时在 P 挡、零车速下保持 AllPlay 蓝牙开启，确认维修模式内不补电。退出后若原厂未自行上电，检查 `requesting btdon`、前排控制器重新选中、恢复广播和手机回连日志。另在关闭 AllPlay 蓝牙后确认不会触发。实车已验证手动上电，自动恢复待验证。

#### 原厂前排 BlueZ BCM

Spinach 导出记录中的 BCM4349B1 由原厂 `btattach` 和 `btd stack-bluez` 管理。手机主动配对的四次记录均在 BlueZ 建立绑定后出现同一设备被阻止、Wireless iAP 授权失败和断开。日志还显示默认代理曾从原厂切到 AllPlay。记录不足以证明具体是哪条原厂规则触发清理，也未覆盖新版原厂主动配对。

- 依据 `bt-type` 返回的 `bluez-bcm` 和前排控制器归属启用，沿用原有自动选卡。无需固定车机版本、车型、硬件版本字符串或 HCI 编号。原厂前排直接提供 BlueZ，不切栈，不执行 QCA 版本查询或补丁恢复。`--check-bluetooth` 显示 `stack=bluez-bcm pairing=native`，`--check-front-firmware` 返回 2 并标明 `not_applicable`。
- AllPlay 仅注册 CarPlay 和 iAP 服务，保留原厂默认配对代理。请求手机接入模式前核对原厂前排和 BlueZ 的控制器地址。原厂明确拒绝时尊重该决定，只在成功请求且身份仍匹配时撤销模式。不会解除设备阻止状态、删除配对或暂停原厂服务。
- 在 AllPlay 设置里选择「配对新手机」，由原厂 `/BluetoothStack` 搜索并对用户选中的原始 ID 调用一次 `pairDevice`。等待原厂 `devicePaired` 和 BlueZ 的 `Paired`、`Bonded`、未阻止状态一致。首次确认后至少等待 1.5 秒，在停止搜索后复查。绑定撤销、设备消失或服务更换时结束本轮，不重复发起配对。
- 本地用隔离 D-Bus 模拟控制器重编号、原厂服务重启、延迟确认和短暂绑定后被清理。实车共存仍需在停车时验证。手机停在蓝牙设置页，由车机发起配对并按原厂提示确认。检查 `logs/bluetooth.log`、`logs/rootd.log`、原厂配对记录、iAP2、投屏、通话和媒体重连。已有配对可先直接验证重连，无需预先清空配对库。

#### 实车验证

在 P 挡、车速为零时，用本次构建的 `allplay-rootd` 只读检查控制器。该命令可以与正在运行的守护进程并存，不启动服务、不发布状态、不发起搜索。退出码 0 表示有匹配的控制器，1 表示没有，2 表示参数错误，3 表示无法可靠核实。找到控制器后仍需验证 iAP2。

```sh
ALLPLAY_BT_ADAPTER=auto  ./allplay-rootd --check-bluetooth
ALLPLAY_BT_ADAPTER=front ./allplay-rootd --check-bluetooth
ALLPLAY_BT_ADAPTER=rear  ./allplay-rootd --check-bluetooth
```

CN 2026.26.200.11 的 TCU 实车上，前排运行 `stack-synergy tcu`，原厂搜索可用，且保留了与后排同一台 iPhone 的配对记录。切换前 BlueZ 只列出后排 `hci0`，上述三次检查依次返回 0、1、0。旧脚本临时替换 `bt-type` 时被 XPin 拒绝，会误入 `stack-lgit`；直接运行 `btattach` 时访问 TCU 串口被 AppArmor 拒绝。现在由上面的 rootd 步骤完成同样的切换，不再使用旧的 `bluez-on` 流程。

2026-12-24 在 200.11 TCU 实车按等价的手动步骤验证了切换：XPin exception 导入成功，只把上述四个 helper profile 设为 complain 后，`bt-type` 返回 `bluez-tcu`，`sv restart btd` 出现 `hci1`，地址与原厂前排 `adapterAddress` 一致，`ALLPLAY_BT_ADAPTER=front --check-bluetooth` 返回 `hci1 (front, BR/EDR)`；当时旧版 `auto` 选择了正在连接的后排 `hci0`。设置页重新配对、iAP2 和无线投屏仍需在启动新 rootd 后验证。

1. 先只读核对两个 `btd` 进程的启动参数、`/var/run/btd/bt-front` 和 `/var/run/btd-rear/bt-rear`。比较两侧原厂地址与 BlueZ 控制器地址。仅有后排匹配时，检查日志中是否出现 `native front Bluetooth address has no matching BlueZ Adapter1`。
2. 在 P 挡、零车速、前排空闲时，用 `ALLPLAY_BT_ADAPTER=auto` 启动守护进程并打开 CarPlay 蓝牙。前排已在 BlueZ 时应直接记录 `selected hciN (front, BR/EDR)`。前排需要切换且满足条件时，应先看到切换日志。两侧都可用时，即使后排已有 iAP 连接，`auto` 和 `front` 的只读检查也应返回同一前排 HCI，`rear` 仍返回后排。随后核对设置页的前排标识、实际搜索结果、手机确认、iAP2 连接和无线投屏。原厂电话配对成功只能证明普通蓝牙配对可用。切换后的前排 BlueZ 配对库独立，第一次需要重新配对。
3. 验证原车通话、后排耳机和原有手机重连。BlueZ 默认配对代理是全局的，需检查另一侧的原厂设备配对是否受到影响。验证结束后重启车机恢复 Synergy；关闭 CarPlay 蓝牙本身不会恢复前排原厂协议栈。

### 热点

TCU 单独重启后，原厂可能仍报告 `SapEnabled=true`，此时 iAP2 会等待热点恢复。CarPlay 蓝牙已开、接收器空闲、无搜索或待处理操作，且连续 15 秒无可用热点接口时，额外查询 `tcuctl hostapd is-beaconing`。只有明确返回 `no` 且复核开关仍开启，才通过 ConnMan 关开一次。查询失败、开关关闭或已有会话均跳过。验收时检查 `TCU hotspot: one-time restart request`、接口重新选中、实际广播以及 iAP2 重连。

热点开关由 `rootd` 按硬件选择。检测到 `TCU0001:00` 时优先使用原厂 ConnMan 的 `ToggleSap`、`SapEnabled` 和原有重试流程，200.11 上按 `eth0` 的 VLAN 22 识别热点。平台信息不可读时暂停操作。确认没有 TCU 后才探测板载 Wi-Fi，不依赖车型或固件版本号。

**唤醒后保留 Wi-Fi 选择。** 200.11 上，TCU 热点先于 Wi-Fi 回连时，原厂 `WifiManager::wifiDependencyChanged()` 会因 SAP 已开且 STA 尚未连接而关闭 Wi-Fi。休眠前需要恢复热点时，`rootd` 在检测到实际唤醒后发布 `/usr/tesla/UI/apps/AllPlayView/wifi.resume`，沿用原有的 5 秒热点恢复时序。这个临时文件只包含启动时钟时间戳和版本，使用与热点快照相同的写锁。原厂 QtCar 配置允许读取应用目录，200.11 会拒绝直接读取 `/run` 下的新文件。恢复重试会刷新时间戳，单次标记最多有效 30 秒。手动操作热点、恢复观察结束或进程退出时撤销标记。

[界面插件](src/plugin/qtcar_wifi_resume.cpp) 每 100 毫秒检查标记。仅当原厂保存的 `LINK_wifiUserSelectedEnabled` 是有效的真值时，临时让驻车 SAP 分支走原厂保持 Wi-Fi 不变的路径。插件核对宿主 Build ID、函数归属、大小和指令后，只改该分支的一字节测试掩码。手动开关与其他策略共用的 `setWifiEnabled` 保持原样。用户选择关、值失效或标记到期后还原。无法核对时保留原厂行为。插件不发出 Wi-Fi 开关请求。

离线测试指定 `-DALLPLAY_TEST_QTCAR_GUI=<匹配的 libQtCarGUI.so.1.0.0>`，运行 `ctest -R '^qtcar-wifi-resume$' --output-on-failure`。覆盖用户选择开、关、未知，恢复期中手动关闭，快照过期、写锁丢失、指令不匹配及还原。200.11 仿真环境保持联网回放恢复标记时，核对 QtCar 日志依次出现 `[AllPlayWifi] SAP auto-off guarded` 与 `restored`。为避免测试时 SSH 随 Wi-Fi 断开，可在有独立调试连接时测试实际休眠，分别核对唤醒前后的用户选择、热点恢复、STA 回连与手动开关。

板载分支见 [rootd_ap.c](src/rootd/rootd_ap.c)。保持车机 Wi-Fi 开启，通过 `iw dev` 找到唯一的 managed 接口，在同一块无线网卡上检查 STA 与 AP 并发能力。已连接时只用当前 Wi-Fi 信道，缺少信道时用 `iw dev wlan0 link` 核实实际频率。跳过禁用、禁止主动发射和雷达检测信道。若无线驱动未加载、已有 AP、接口名冲突或条件不满足，放弃启动，不关闭原连接，也不调用需要网桥的 `ToggleSap`。

在 2026.2.11 上实测，BCM4359 的 bcmdhd 1.363.71 直接创建 `__ap` 接口后，广播启动等待约 10 秒超时，删除时又出现 `timeout in waiting IF_DEL event`。即使没有活动 P2P 组，后续创建仍可能报 `Multi p2p not supported`。只有加载了 bcmdhd 且 `/var/lib/wifi-bt-module-name` 为 `BCM4359` 时，才先将独立接口建成 managed，由 wpa_supplicant 切到 AP。关闭时先撤销临时网络，再将自有接口置为 down、切回 `__ap` 后删除。每次切换都重新核对接口归属。驱动已有残留时，系统的 Wi-Fi 重置会断开原连接，程序不会自动重置。

独立接口 `allplayap0` 必须与原接口同属一个 phy 且 MAC 不同。仅在此接口上停用 IPv6，使用系统 wpa_supplicant 的 D-Bus 接口创建临时 WPA2-PSK 网络。热点名和密码取自 ConnMan 的 `SapSsid` 和 `SapPwd`，参数无效时不开热点。iAP2 和设置页使用这次启动时的值。只有 wpa_supplicant 确认当前网络已就绪、DHCP 正在运行，且内核报告的 AP 接口、索引、IPv4 和前缀均吻合，才发布 `/run/allplay-rootd.hotspot`。接收器按该快照核对新连接，快照不含热点名和密码。

从 `192.168.247.0/29` 到 `192.168.240.0/29` 依次排除与现有路由重叠的网段。车机使用 .1，内置 DHCP 只在新接口上分配 .2 至 .6。要求 FORWARD 默认策略为 DROP。专用输入和输出链先允许 DHCP，CarPlay 复用现有的按接口放行规则。热点发布并完成首轮共享状态检查后，DHCP 才响应客户端。

Spinach 实车的 INPUT 链末尾依次拒绝 UDP、TCP 和其余协议。在这些规则之后追加入口会导致手机已关联却一直拿不到 IP，专用链的 DHCP 计数保持为零。[rootd_ap_filter.c](src/rootd/rootd_ap_filter.c) 仅在完整匹配这三条尾部规则时将 `allplayap0` 的入口插在它们之前，保留前面的接口限制与 INVALID 丢弃规则。其他布局仍按原方式追加。关热点时按接口与目标链精确删除入口。

板载热点向 iAP2 交接时，用 `iw dev allplayap0 info` 读取实际主信道，核对接口名、索引、AP 类型和频率。仅在 BCM4359 的 managed 创建路径下，若接口信息有效但缺少信道行，再读取 `wl -i allplayap0 channel`，要求当前信道和目标信道一致且有效。不能用中心频率、原 Wi-Fi 的信道或启动时的候选值代替。读不到有效主信道时暂缓交接并重试。TCU 继续沿用原值 0。Wi-Fi 配置（`0x5703`）与会话启动请求（`0x4301`）取自同一份配置，后者携带当前热点 IPv4 和接收器端口。日志只记录信道、安全类型和本地端点，不记录热点名、密码或原始报文。

BCM4359 验收时，`iw dev allplayap0 station dump` 可能为空。用 `wl -i allplayap0 assoclist` 和 wpa_supplicant 的 `AP-STA-CONNECTED` 交叉检查。2026.2.11 先验证无线后台，再切换到 `7269a1f` 的已注册界面运行包。原热点接口已释放，重建后信道 149 上原 Wi-Fi 和独立热点同时在线，手机自动回连、获得租约并建立 TCP 7000 会话。接收器协商到 `1188×1028`，本地裁去右侧和下方各 8 像素，保留 `1180×1020` 的显示和触摸区域。两分钟内显示日志多次出现 `visible=1 state=video` 和非零帧，工作进程未重启。

该次验证沿用原已加载的 AllPlayView。新插件通过包内符号检查，`qtcar-optional` 在目标机 QtCore 上独立通过。两个目标方法及属性在界面库的字符串检查中均未命中，仍需在正常加载新模块后验证真实对象的查找结果、面板恢复和卡片退场。运行包与备份位于车机临时目录，未验证重启后的持久性。

排查时对比热点快照、`iw` 主信道和两条 iAP2 日志。stage 5 只表示已尝试发送启动请求。要另外核对手机是否接入、是否发起到端口 7000 的 TCP 连接，以及接收器是否进入投屏并显示非零帧。浏览器收到 HTTP 200 只能验证端口可达。测试 `rootd-iap2` 会从模拟手机端解码两类消息，`rootd-ap` 覆盖主信道变化、接口被替换及错误频率。

关闭、退出或启动失败时撤销本次创建的资源，休眠恢复和接口丢失沿用热点重试逻辑。`/run/allplay-rootd.board-ap` 仅记录接口索引，异常重启后核对接口名、索引和别名，再清理遗留接口和专用规则。标记冲突时保留现场，避免删除其他服务的接口。

本地运行 `ctest -R '^(rootd-(ap.*|wifi|firewall|sim-share)|hotspot.*)$' --output-on-failure`。实车验收时，先用第一部手机向车机提供 Wi-Fi，再通过设置页开启热点，第二部手机连接并核对 DHCP、CarPlay 和原连接。关闭热点后确认原 Wi-Fi 仍在线，独立接口和专用链已经移除。TCU 车应继续使用原厂热点且不出现 `allplayap0`。

两个快照文件均由 root 持锁，并以 `0640` 权限发布。设置页在开关下显示蓝牙控制器和热点的接口、IP，未找到设备或热点持续未就绪时显示红字。

### 热点共享 SIM 流量

在「高级功能」开启共享，或由 root 运行 `allplay-rootd --request sim-share on`。关闭用 `sim-share off`。共享独立于蓝牙，不会主动打开 Wi-Fi 热点。热点关闭或蜂窝链路中断时撤销转发，当前进程保留开关意愿，链路就绪后重新配置。重启 `rootd` 后默认关闭。

[rootd_sim_share.c](src/rootd/rootd_sim_share.c) 先确认热点可用，以及 200.11 的 `cellular` 表默认路由经过 `eth0.2`（VLAN 20，地址 `192.168.20.2`，网关 `192.168.20.1`）。[rootd_wifi.c](src/rootd/rootd_wifi.c) 在 TCU 平台核对热点属于 `eth0` 的 VLAN 22。平台信息不明确时不启用共享。

**TCU 热点。** 200.11 仿真环境中，TCU 的 DHCP 下发网关和 DNS `192.168.22.1`，车机的 `192.168.22.2` 用于 CarPlay。共享时保留原厂 DHCP，不在车机添加策略路由和 NAT。先从 `tcuctl hostapd help` 确认固件提供共享命令，再依次调用 `tcuctl hostapd start-tether`、`tcuctl hostapd internet 1`。每条控制命令限时执行，退出成功且单独回复 `ok` 才确认。缺少能力或命令失败时显示配置异常。同一热点持续在线时不重复启动。

关闭共享、切换热点、蜂窝链路丢失或正常退出时，依次调用 `tcuctl hostapd internet 0`、`tcuctl hostapd stop-tether`，前一步失败仍尝试停止转发。每次开启操作前在 `/run/allplay-rootd.sim-share.rules` 记录待清理项。v2 只记录 TCU 操作，v1 保留给车机转发规则。失败或超时后按记录回滚，未确认清理的操作留待重试，异常退出后下次启动先恢复。没有记录时不会主动关闭其他服务开启的共享。

**板载热点。** 车机检查两端的 IPv4 转发已启用。优先级 18220 的策略规则同时匹配当前热点入口和源子网。只追加受限的 `FORWARD` 和 `POSTROUTING` 规则，排除车内网等私有目的地址，仅放行已建立和相关连接的回包。不修改主路由表、全局转发开关或现有规则。

板载热点可以与车机 Wi-Fi 默认路由并存。添加策略路由后，先用 `ip -4 route get` 模拟首个租约地址从 `allplayap0` 进入时到公网 DNS 的路由，不发送数据包。确认经蜂窝网关和 `eth0.2` 转发后才安装 NAT 和转发规则，运行中每 15 秒复核。若查到 Wi-Fi 出口、链路失效或安装失败，撤销共享，继续提供本地连接。TCU 不执行这项额外查询。

板载 DHCP 仅在共享生效时下发热点网关和公网 DNS（1.1.1.1、8.8.8.8）。租期 180 秒，建议首次续租时间为 30 秒。关闭共享后立即撤销转发，客户端的路由和 DNS 在重新获取租约后更新。验收时先保持车机连接另一部手机的 Wi-Fi，关闭测试手机自身的蜂窝数据，检查共享开关、断网恢复以及原 Wi-Fi 默认路由是否保持不变。

状态快照 v4 在 v3 末尾增加共享状态。新版设置页读取 v1–v3 时将此项显示为不可用。热点名和密码通过独立的本机套接字按需传递，`rootd` 校验设置页的 UID 和可执行文件后才返回当前热点的凭据。两项均不写入状态快照、规则记录或日志。关闭共享、热点失效或退出设置页会清除显示缓存。

「共享中」表示 TCU 已确认两条开启命令或板载热点已配置转发。2026-12-27 在 200.11 仿真环境手动执行两条 TCU 开启命令后，手机和电脑均可上网。电脑通过 DHCP 获得网关 `192.168.22.1`，绑定热点地址访问 HTTPS 返回 200，车机原有的转发和 NAT 计数仍为零。此验证只覆盖原厂开启命令。

整包升级后，先确认共享默认关闭。打开共享并保持自动获取 IP 和 DNS。无线 CarPlay 的 iPhone 可在无线局域网详情中点「检查互联网访问」。临时关闭手机自身蜂窝数据，用新网页核对联网。关闭共享后再访问新网页，确认外网断开且本地 CarPlay 仍可用。再次开启并验证热点重建、蜂窝链路恢复和进程正常退出后的清理。测试后恢复手机蜂窝数据。

在测试构建目录执行 `ctest -R 'rootd-(sim-share|control|state|firewall)' --output-on-failure` 可验证规则范围、故障回滚和状态协议。设置页测试见 [test_carplay_view.py](tests/test_carplay_view.py)，使用模拟热点信息。

### 屏蔽 OTA 更新和安装预约弹窗

[rootd](src/rootd/allplay_rootd.c) 启动时先清理异常退出遗留的挂载。控制服务就绪并读取上次的蓝牙、热点状态后，尝试开启一次 `va-block`，临时覆盖 `va.tesla.cn` 的本机解析，立即发布实际挂载状态。失败时记录日志并继续启动。手动关闭后，重新打开界面或唤醒车辆不会再次开启。后台服务退出时撤销挂载，下次启动时恢复默认开启。

更新包已下载时，车机仍可自行弹出安装预约窗口。[AllPlayView](src/plugin/layout_controller.cpp) 绑定中控屏后通过 X11 的 `_ALLPLAY_OTA_V1` 读取 [carplay-view](src/view/carplay_view.c) 转发到 [rootd 状态快照](src/rootd/rootd_state.c) 的开关状态，无需连接手机或保持 AllPlay 在前台。固件的 QtCar AppArmor profile 不允许插件读取 `/run/allplay-rootd.state`，所以插件只使用这条回退通道，不再直接读取快照，避免定时探测触发 AppArmor DENIED 审计。显示进程每 400 毫秒重新读取快照，只在确认 `va_block` 为 1 时提供带时间戳的开启状态。插件核对窗口是否仍持有触摸选择权，并忽略超过 2 秒的时间戳；未收到状态或状态过期时按未知处理，不屏蔽弹窗。只有该转发确认开启，且 QtCar 确认未预约、允许关闭时才屏蔽弹窗。这个通道只影响界面，不向后台发送开关命令。

在 CN 2026.26.200.11 和 2026.2.11 上，`SoftwareUpdateManager::checkForStagedIndicatorFile()` 返回 `void`。[普通更新过滤](src/plugin/staged_update.cpp) 作用于它两次调用的 `checkSentinelFileName(std::string)`。保留原厂解析，只把返回值 `1` 转为 `0`。这样 `zen-updater` 的普通更新被隐藏后，QtCar 仍会继续检查 `gadget-updater`。地图更新 `2` 和其他返回值保持原样。插件不修改安装包、标志文件、安装计划或自动更新偏好。

过滤仅在开关有效、允许关闭、未预约、软件和网关均未处于安装过程中时启用。两个版本都要求 `GUI_softwareUpdateScheduled` 明确为假。插件在运行时查找独立的自动预约标志 `GUI_softwareUpdateAutoScheduled`。找不到时只依据前者判断预约状态。找到时还要求自动预约标志明确为假，值无效或为真时保留原厂行为。

插件绑定前已有更新时，开启过滤会触发一次原厂重扫。过滤过普通更新后，关闭开关、转发过期、保护条件变化或正常卸载视图时先撤销过滤，再按当前文件重扫。QtCar 据此更新 `GUI_softwareUpdateAvailable` 和 `GUI_mapUpdateAvailable`。软件设置页和 `CenterDisplayServiceDataPublisher` 发布的更新状态也会受影响。

打开「控制 → 软件」时，`VersionInfoAndReleaseNotes::onAboutControlsPanelShown()` 会自动判断是否请求 `check_for_firmware_update`。过滤开启时，`shouldRequestCurrentServiceFirmare()`（固件原拼写）返回 `false`，跳过请求和检查动画，照常刷新本机版本号。关闭后再次打开页面时走原厂判断。插件不改上次检查时间，也不伪造服务器响应。200.11 在收到 200 或 304 响应后记录时间。已有有效时间时，需要超过 24 小时并满足其他条件才会在打开页面时再请求。

中控上电及定时回调触发的 `startupChecks()` 和目录变化触发的 `stagedFolderChanged()` 都通过上述扫描读取本地更新。200.11 另有 `automaticallyScheduleOTA()` 处理自动预约。独立运行的 `zen-updater`、`gadget-updater` 及服务器投放不经过软件页判断，不能据此保证后台停止下载。

三个构建配置（`default`、`2026.2.11`、`2026.2.11-full`）共用[符号查找逻辑](src/plugin/qtcar_update_checks.cpp)，仍按各自配置核验宿主 Build ID。首次开启时，插件只在已核验的 `libQtCarGUI` 中按完整 C++ 符号名查找两个函数的 `DT_JMPREL` 项，并缓存结果。函数地址来自动态符号表，绑定位置来自重定位表。插件要求立即绑定、原函数位于代码段、绑定槽位于 RELRO 区且当前指向原函数。符号缺失、匹配不唯一、地址不符或写入失败时，仅对应检查保留原厂行为，不回退到固定偏移。开关状态未知时两者都恢复。

`SoftwareUpdateManager::checkNeedToConfirmNewUpdate()` 在驻车自动提醒前检查 `GUI_suppressSoftwareUpdatePopup`。原厂扫描可能清除此标记，插件在重扫后同步它，并在现有 Qt 定时器中约每 250 毫秒复核开关。关闭或卸载时只还原本视图设置的提醒标记。

切入 P 挡时，`SoftwareUpdateManager::gearChanged()` 还可能直接打开预约窗。`popupWillShow` 在基类构造期间发出，此时只订阅名称和可见性变化。原厂模板 `SoftwareUpdateSchedulerPopup` 创建子控件后、首次布局前会将实例命名为 `SoftwareUpdateScheduler`。插件在 `viewNameChanged` 中同步检查活动弹窗的类型是否恰为 `SoftwareUpdatePopup`，并确认存在 `InstallNowButton`、`ScheduleButton` 和 `dismiss()` 槽。符合屏蔽条件就立即调用 `show(false)`，重复显示时也会复查。安装倒计时、失败提示和自动预约提醒使用其他类型。

原厂在模板构造返回后才连接关闭回调。插件用高优先级 Qt 事件在下一轮复核开关、强制状态和预约状态，再调用原生 `dismiss()` 释放弹窗和触摸焦点。条件改变或原厂拒绝关闭时恢复可见性。插件绑定时按实例名和模板名补查已有窗口。其他固件若缺少信号或延后创建按钮，仍会在事件循环中复查，但可能赶不上首帧。

顶栏的 `ScheduleStatusBarItem` 用同一个 `ButtonView` 显示闹钟和下载箭头。插件优先在当前顶栏的 `StatusBarNearLayout` 按名称定位直属按钮，也能按 `StatusIcon` 绑定的 `SCHEDULE_statusIcon` 数据源查找。图标 1、2 分别为未预约和已预约的闹钟。若强制状态暂时未知，只有 `GUI_softwareUpdateAvailable` 明确为真才隐藏闹钟，仍保留弹窗。图标 3、4 为下载和等待 Wi-Fi，仅在更新可关闭且地图和游戏更新标志均为假时隐藏。强制更新、预约管理界面和安装倒计时保持原样。

升级时一起替换 `carplay-view` 和 `libAllPlayView.so`，确认车机界面已加载新插件。查看 `/tmp/allplay-tesla/media.log` 中的 `[AllPlayOTA]`。显示进程启动时记录 `viewer ready`，插件回报变化时记录开关来源、图标编号、强制状态、按钮可见性和弹窗屏蔽决策。插件现在只接受显示进程转发的 `source=viewer`，`button=missing` 表示未找到目标按钮。隔离验证时保留顶栏的两层容器，让显示进程读取模拟状态，确认转发可用时能隐藏和恢复按钮，并确认插件进程没有读取 `/run/allplay-rootd.state`。

监听图标索引和按钮本身的可见性变化，使用 `QPointer` 跟踪按钮重建。解除屏蔽或卸载插件时，仅对自己隐藏的按钮按原厂规则恢复显示，要求当前图标索引大于零且控制面板未打开。隔离验证时在原厂 `StatusBarView` 注册 `ScheduleStatusBarItem`，切换更新状态和屏蔽开关，用 `DisplayDevice::viewAtPoint` 检查按钮中心的触摸命中。还需验证更新结束后解除屏蔽不会留下空白按钮。

运行 `ctest --test-dir build/tests -R '^(update-prompt|rootd-(state|domain|rebootguard|control)|allplay-layout|plugin-entry)$' --output-on-failure` 检查开关和识别条件。离线验证时为各构建配置指定 `-DALLPLAY_TEST_QTCAR_GUI=/path/to/libQtCarGUI.so.1.0.0`，编译 `test-qtcar-update-checks` 后运行 `ctest --test-dir build/tests -R '^qtcar-update-checks$' -V`。该测试在内存副本中核对 Build ID 和两处绑定，分别模拟缺少一个符号和缺少 RELRO，不执行固件代码。

`tests/test_allplay_native.sh --qtcar` 在容器独立的 `/var/spool` 内存盘创建两份测试标志，用 200.11 原厂启动检查和目录变化回调验证两个目录中的普通更新、地图回退、关闭开关及转发过期后的重扫。软件页测试调用原厂页面显示回调，用计数器代替网络请求，检查反复打开页面、关闭开关和转发过期时的行为。测试还加载原厂预约窗模板，跳过读取车辆更新信息的完成回调，在处理任何 Qt 事件前检查首次布局和再次显示时窗口均不可见，再检查原厂弹窗已退出且触摸命中恢复。

### 屏蔽云端 Rboot 任务

「屏蔽 OTA 更新」开启时，[rootd_rebootguard.c](src/rootd/rootd_rebootguard.c) 还会拦截 Odin 的云端 Rboot
任务 `PROC_ICE_X_REBOOT`。它把 `/tmp/PROC_ICE_X_REBOOT.py`（包内
[special/legacy/PROC_ICE_X_REBOOT.py](special/legacy/PROC_ICE_X_REBOOT.py)）bind mount 到
`/opt/odin/odin_bundle/odin_bundle/networks/Common/tasks/PROC_ICE_X_REBOOT.py`，并要求替换文件可执行
（0755）。替换任务的 `enter.start.connection` 从 `RebootCid.reboot` 改为 `exit.exit`，
`metadata.remote_principals` 清空（移除 `odin-software-update-management-system` 和
`odin-research-and-development-level1`），`local_principals` 保持
`['odin-service-repair-and-maintenance']`。因此任务一进入就走到 exit 节点并以退出码 0 结束，
不执行 `cid.RebootCid`，也不会调用 `/sbin/reboot`。

首次启用时先把原任务备份到 `/tmp/PROC_ICE_X_REBOOT.py.orig`。XPin 例外列表内容为
`## XPin Exceptions List` 加 `inherit /tmp/PROC_ICE_X_REBOOT.py`，写入
`<root_base>/rebootguard.xpin` 后通过 `XPIN_IOC_ADD_EXCEPTIONS` 导入；重复导入的
`EINPROGRESS`/`EALREADY` 视为成功，无 XPin 内核时跳过；导入成功后
`/sys/kernel/security/xpin/exceptions` 中按 tmpfs 根显示为
`inherit /PROC_ICE_X_REBOOT.py`。安装成功后执行
`sv -w 10 restart /etc/sv/odin-engine` 让 Odin 重新加载任务图。关闭时对目标路径做
`umount2(MNT_DETACH | UMOUNT_NOFOLLOW)` 并重启 odin-engine，原任务重新可见；`/tmp` 替换文件、
`.orig` 与 XPin 例外保留。这里不需要重启车机。关闭后再次开启会重新挂载并再次重启 odin-engine。

每次 `set_va_block()` 调用都先核对现有挂载、替换内容和备份：已是当前替换时幂等跳过，不重复
重启 odin-engine；内容变化、mount 或 umount 已完成但重启失败时保留待重启标记，下次调用重试。
rootd 退出时沿用原有 `va.tesla.cn` hosts 清理，但不撤销 `PROC_ICE_X_REBOOT` 的 bind mount；
下次启动默认开启屏蔽时会校验并直接复用该挂载。日志前缀 `allplay-rootd: rebootguard:`，启用
成功为 `enabled: intercepting Odin PROC_ICE_X_REBOOT`，关闭为
`disabled: restored the original Odin PROC_ICE_X_REBOOT task`。

`test_rootd_rebootguard` 用硬链接模拟 bind mount，覆盖幂等启用、EALREADY 例外、挂载或卸载
失败、替换内容变化、重启失败重试、备份缺失时不覆盖唯一原件，以及关闭后恢复原任务。

### 解除服务模式地理围栏

2026.26.200.11 的 `VehicleUtils::isServiceModeAllowedOutsideGeofence()` 在 CN 区域返回 `false`，会拦住服务模式入口。它由两个共享库导出：`libQtCarGUI.so.1.0.0` 的符号 VA 是 `0x3cf00d0`，`libQtCarVAPI.so.1.0.0` 是 `0x73e8d0`；2026.2.11 对应为 `0x38aef40` 和 `0x629fc0`。GUI 的两条调用指令都通过同一项 `DT_JMPREL` 的 `R_X86_64_JUMP_SLOT` 绑定该符号，不能按共享库名或函数入口地址去改函数体。动态符号解析后，这个槽可能指向 GUI 或 VAPI 的实现；无论解析选中哪一份，替换槽都会拦截所有调用。VAPI 自身没有调用这个函数的重定位项。

这里沿用 OTA 的符号绑定方法：[qtcar_geofence.cpp](src/plugin/qtcar_geofence.cpp) 在已核验的 QtCarGUI 进程中遍历已加载对象的 `DT_JMPREL`，要求立即绑定、`DT_PLTREL` 为 `DT_RELA`、符号是完整 C++ 名 `_ZN12VehicleUtils35isServiceModeAllowedOutsideGeofenceEv` 且为代码段函数，绑定槽位于 RELRO 区。200.11 的槽 VA 是 `0x533d3e8`，2026.2.11 是 `0x48efd28`，均只用于核对；实现不读函数入口字节、不比较函数大小，也不写死这些地址。运行时再用 `dladdr()` 确认槽当前指向的导出符号名，兼容上述两种实现来源；符号、绑定槽或当前目标不符时不启用 hook。

开启时 [geofence_filter.cpp](src/plugin/geofence_filter.cpp) 用 `mprotect` 临时打开 RELRO 写权限，再用原子比较交换把槽改为插件内始终返回 `true` 的 wrapper；关闭开关或销毁控制器时写回原目标，多个视图共用引用计数。若恢复时无法取得写权限，用 `dlopen(..., RTLD_NOLOAD)` 保留仍被槽引用的插件。该实现不修改可执行代码页，也不依赖 200.11/2026.2.11 的函数布局。启用中途某个槽替换失败时，会把前面已改的槽写回原目标；回滚失败会在日志中标出并在后续轮询重试。关闭时若无法恢复，则保持槽指向已用 `dlopen(..., RTLD_NOLOAD)` 保留的插件 wrapper 并重试，避免留下悬空指针。失败时记录到 stderr，未成功安装期间继续使用原厂检查。

设置页在「高级功能」最后新增「解除服务模式地理围栏」一行，由 `_ALLPLAY_GEOFENCE_V1` 根属性（一个 CARDINAL）保存。读取时只有值为 `1` 才开启，缺失、`0` 或其他值都按关闭处理；属性随查看器关闭保持到本次 X 会话结束，车机重启后恢复关闭。插件在已有的 250 毫秒更新提示轮询里通过 `allplay_read_geofence()` 读取并同步，不读取 rootd 快照，也不新增设置进程命令。打开时日志为 `[AllPlayGeofence] hook enabled, bindings=N`，关闭为 `[AllPlayGeofence] hook disabled`。

离线验证时给各构建配置额外指定 `-DALLPLAY_TEST_QTCAR_VAPI=/path/to/libQtCarVAPI.so.1.0.0`，编译并运行 `test-qtcar-geofence`；它在内存副本上检查 GUI 的 `DT_JMPREL` 绑定、VAPI 没有调用绑定以及绑定槽的开关切换。`test_carplay_view.py` 的自动恢复测试覆盖新开关的 X 属性、重启查看器后的状态恢复、非法属性和延迟控件重叠区域不误触。实车验收时先记录未开启时 CN 服务模式入口被拦截，再打开开关确认能进入，关闭或卸载视图后确认入口恢复受限，并核对 `[AllPlayGeofence]` 相关日志。

### 防火墙

CarPlay 和 DLNA 的本地通信规则仅添加到当前热点接口对应的专用链中，按实际子网和本机地址限定范围，出站还限定接收器 UID。接口变化、关闭开关或正常退出时，守护进程撤销本进程添加的规则。

SSDP 组播仅开放目的地址 `239.255.255.250` 的 UDP 1900，出站源端口也限定为 1900。单播响应、HTTP 控制和事件通知复用原有热点单播规则。首次升级 DLNA 时需要一起更新 `allplay-rootd` 和 `carplay-allplay`。

### CarPlay 画面解码

[NativeVideo](src/receiver/native_video.cpp) 核对 `renderD128` 的内核驱动和 X11 返回的 VA-API 驱动。支持 AMD 的 `amdgpu` 搭配 `radeonsi`，以及 Intel Atom 的 `i915` 搭配 `iHD` 或 `i965`。这项兼容只涉及视频处理，仓库中的 QtCar 配置仍仅适用于 AMD 车型的 2026.26.200.11 CN 固件。

当驱动提供 HEVC Main 的解码入口，且系统 FFmpeg 支持 HEVC VA-API 时，接收器在 `/info` 顶层提供 `hevcInfo`。手机在 SETUP 中也提出 `hevc` 时，接收器将它加入 `enabledFeatures`。后续 `/info` 与本次协商一致。这两个字段的用法参考了 [Redline 的实测记录](https://dashboard-docs.redline-labs.com/design/carplay-port.html#hevc-2026-08-02)和 [xcertplay 的能力声明](https://github.com/shilapi/xcertplay/blob/master/shared/src/main/java/com/shilapi/xcertplay/airplay/AirPlayInfoPlist.kt)。

排查时先看 `media.log` 中的 `Screen HEVC offered`，再确认手机实际发来的配置。收到 `hvcC` 表示 H.265，收到 `avcC` 表示 H.264。首帧日志出现 `VAAPI HEVC active` 或 `VAAPI H.264 active` 即可确认硬解已经出帧。

直显失败时先回读硬解帧。H.264 硬解失败后可用原有参数和关键帧恢复软解。HEVC 硬解失败后，接收器在下一次 `/feedback` 回应后关闭一次控制连接，让手机重新协商 H.264。重连会中断当前音视频，是否自动重连取决于手机。收到新的 `avcC` 前不会把 HEVC 数据送入 H.264 解码器。普通投屏的软解状态持续到接收器进程重启。驻车播放器保留独立的 VA-API 引用，仍要求硬解。

在 Linux 测试构建中可单独运行以下三项 CTest 检查，无需 GPU。生成样片需要带 libx265 的 FFmpeg 命令行工具。

```sh
ctest --test-dir build/tests -R '^(vaapi-device|screen-negotiation|screen-decoder)$' --output-on-failure
cmake --build build/tests --target test-native-video
python3 tests/test_allplay_gpu.py --wide --hevc build/tests/hevc.bin
```

在具备匹配驱动和 X11 显示的目标系统上，使用生成的测试程序和样片验证 180 帧直显或回读。测试 H.264 时，在生成和播放命令中都去掉 `--hevc`。

```sh
./test-native-video --wide --hevc hevc.bin
ALLPLAY_RENDER=download ./test-native-video --wide --hevc hevc.bin
```

### 全屏、设置按钮和调试框同步闪烁

QtCar 通过 XDamage 监听 AllPlay 窗口。旧版逐次把视频、按钮和调试框画到窗口，宿主在第一次更新后取图就会看到三者同时消失。只检查绘制结束后的截图容易漏掉这个中间状态。

[carplay-view](src/view/carplay_view.c) 在 X 服务器上复用一张与窗口同尺寸的 RGB Pixmap，尺寸变化时重建。直显和管道视频都先在这里合成画面、留白、按钮和调试框，再用一次 `PictOpSrc` 写入窗口。代价是每帧多一次服务器端复制。静止画面下，调试框每次刷新都从缓存的干净底图合成，只提交右上角区域。直显模式下单独更新视频下方的按钮时，只提交新旧按钮覆盖的区域。这两种局部刷新都不读取接收器可能正在改写的共享视频。

在装有 `libxdamage1` 的 Linux 测试环境运行以下命令。[显示测试](tests/test_carplay_view.py) 使用 `XDamageReportRawRectangles` 检查模拟直显帧和静止时的调试框刷新各触发一次窗口更新，并确认提前改写共享视频不会改变调试框底图。缺少该库时会跳过这项检查。

```sh
xvfb-run -a -s '-screen 0 1920x1200x24' python3 tests/test_carplay_view.py build/tests/bin/carplay-view
```

### 版本配套

升级时使用同一构建的完整包并运行 `restart_media.sh`。rootd、接收器和视图需要匹配的套接字协议和原始帧标记。`allplay-rootd` 与 `allplay_sched4.so` 也必须来自同一次构建，原因见 [OFFSETS.md](OFFSETS.md)。

## 代码结构

| 目录 | 内容 |
| --- | --- |
| [core](core/) | CarPlay、AirPlay 和 iAP2 协议实现 |
| [src](src/) | 四个可执行程序、插件，以及 [src/common](src/common/) 中的共享接口和车辆数据处理 |
| [platform/posix](platform/posix/)、[host](host/) | 网络和媒体后端 |
| [special](special/) | 应用栏注入和车机启动脚本 |
| [cmake](cmake/) | QtCar 配置文件 `qtcar.layout`、`qtcar.appbox` 和 `qtcar.buildids` |
| [tests](tests/)、[tools](tools/) | 测试和实验工具 |
| [third_party/AllPlay](third_party/AllPlay/) | 上游版本、许可和第三方声明 |

## 驻车视频的协议与测试

首次参数 `SETUP` 前，`/info` 返回接收器的本地能力。协商后，只有本次 `enabledFeatures` 包含 `videoPlayback` 才继续声明驻车视频。其他会话使用基础投屏配置，同时省略视频附加特性位、`videoPlaybackInfo`、`playbackCapabilities` 和视频专用显示字段。HEVC、分屏和驻车许可分别判断。后续流的建立和单流关闭不改变协商结果，整场会话结束后重新判断。

在 Spinach 实车上，未协商驻车视频的 iPhone 收到完整视频声明后，在 `RECORD` 后立即发送会话级 `TEARDOWN`。验证时对照 `setup=feature negotiated=0` 与 `/info` 的基础特性位，再确认后续 `SETUP` 建立 iAP2 通道和屏幕流、显示帧数持续增长。对支持驻车视频的手机，检查 `negotiated=1` 和 `info=offered`，播放仍受驻车许可限制。本地运行 `ctest -R '^(park_session|screen-negotiation|park_classic|park_routes)$' --output-on-failure`。

[DlnaService](src/receiver/dlna_service.cpp) 从已验证的 CarPlay 会话读取手机 IPv4，核对热点接口和驻车许可后启动 MediaRenderer。HTTP 优先使用热点地址的 TCP 8192，冲突时由系统分配，SSDP 公告包含实际端口。连接、热点或许可变化后销毁订阅和播放队列。AirPlay 与 DLNA 共享解码器，只有当前媒体的来源能通过网络控制该条目。

[DlnaRenderer](src/receiver/dlna_renderer.cpp) 提供 AVTransport、RenderingControl 和 ConnectionManager。收到 `SetAVTransportURI` 后暂存媒体，收到 `Play` 后加载。支持公网 HTTP(S) 标准端口、`bilivideo.cn` 和 `bilivideo.com` 子域的 4483、8082、9305 端口，以及当前配对手机在热点上提供的临时 HTTP(S) 媒体源。手机本地请求仅允许初始地址指定的协议、手机 IP 和非特权端口，逐次核对实际连接地址。DLNA 不复用 AirPlay 代理认证信息。

收到 `bilibili://projection` 时，只有 DIDL-Lite 同时提供可用的标准 HTTP 视频资源才能播放。接收器不会把私有协议发给网络加载器。失败日志包括 UPnP 错误码、固定的原因分类和是否检测到公网媒体资源，不输出请求正文。

排查 TV 投屏时，按顺序查看 `media.log` 中的 `[DLNA] ready=1`、`ssdp_searches`、`http=description`、`http=SetAVTransportURI` 和 `http=Play`。设备缓存可能省略前几项。控制返回 200 表示命令已接受，播放成功还要检查 `[ParkVideo]` 的媒体加载、解码和显示帧数。

[ParkProtocol](src/common/park_protocol.cpp) 处理协商、队列、播放器控制和状态通知。启用驻车播放器时，在设备已有位图上增加视频、HLS 和 Video V2，编入代理传输的接收器还增加 bit 35。连接后第一次读取 `/info` 时车辆许可可能仍为假。只有实时车况与界面状态能授权播放，事件回执和媒体请求均无权改变许可。退出驻车、会话重建或更换条目会取消旧的资源请求。

[ParkClassic](src/common/park_classic.cpp) 在同一条已验证且协商了视频功能的 CarPlay 控制连接上处理 `/play`、`/rate`、`/scrub`、`/playback-info`、`/stop`、`/reverse` 和 `/action`。反向请求复用这条连接，未新增独立的普通 AirPlay 监听端口。

[ParkHttp](src/receiver/park_http.cpp) 处理 HTTP(S)、HLS 清单和分片。手机提供有效代理时，[ParkProxy](src/receiver/park_proxy.cpp) 将请求送往已验证的手机。手机回环媒体地址只能通过该代理访问。自定义协议通过 [ParkResourceChannel](src/common/park_resources.cpp) 向当前条目的发送端请求，单个回包内的媒体数据最多 7 MiB，清单最多 1 MiB。未实现受保护内容解密或离线缓存播放。诊断只记录地址类型、来源分类、时间与错误码，不记录原始媒体地址或代理认证值。

运行完整测试后，可在 Linux 构建环境单独执行以下回归检查。最后一行可选，用自备的明文 H.264 MPEG-TS 文件验证多级 HLS 解析和软件解码。正式接收器的视频显示仍使用 VA-API。

```sh
ctest --test-dir build/tests -R '^(dlna_|park_|iap_event|vehicle-inputs|rootd-firewall)' --output-on-failure
build/tests/tests/bin/test-park_http sample.ts
```

复测时保持 P 挡和零车速。检查 `profile=info` 的顶层和扩展位，再按顺序看 `route=player` 或 `route=classic`、`queue_source`、`source=opened`、`prepared`、`display` 和帧数。只有新建的 `stream_type=102` 表示观察到音频，不能据此认定播放器已经收到视频。
