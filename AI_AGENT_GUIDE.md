# allplay-tesla AI agent 指南

本文件面向已经拿到目标车机 root shell、并要在该固件上生成/验证 allplay-tesla 发布包的 AI agent。  
这里只描述**提取指纹 → 编译 → 打包 → 部署 → 验收**。偏移量的定义和常规说明见 [OFFSETS.md](OFFSETS.md)。

**不要从版本号猜值，也不要把 200.11 的值套到别的固件上。** 先确认实际运行的文件，再提取、
写入对应的配置并重新构建验证。下面的 `readelf`、`nm`、`objdump` 在构建机/分析机执行。
200.11 的 rootfs 没有 `readelf`、`objdump`、`nm`、`file`、`python*`；有 `od`、`hexdump`、
`xxd`、`awk`。只拿到车机 shell 时，先用 `cat`/`dd`/`base64` 或现有传输通道把目标库原样
复制到分析机，不要在车机上用 `strings` 或哈希猜 Build ID。

## 1. 先锁定 QtCar 实际加载的文件

```sh
pid=$(cat /run/service/qtcar/qtcar.pid)
grep -E 'libQtCarGUI|libQtCarUIFramework|libQtCore|/QtCar' /proc/$pid/maps
```

200.11 的默认路径是：

```text
/usr/tesla/UI/lib/libQtCarGUI.so.1.0.0
/usr/tesla/UI/lib/libQtCarUIFramework.so.1.0.0
/usr/lib/libQtCore.so.4.8.7
/usr/tesla/UI/bin/QtCar
```

`/proc/$pid/maps` 的路径带 ` (deleted)` 时，说明进程用的是旧映射，先重启对应服务或整机，
再重新取；否则取到的文件和实际加载的 Build ID 会不一致。也记录一次
`sha256sum`，避免把 symlink 指到别的库。

## 2. 三个 GNU Build ID

在分析机执行：

```sh
for f in \
  /usr/tesla/UI/lib/libQtCarGUI.so.1.0.0 \
  /usr/tesla/UI/lib/libQtCarUIFramework.so.1.0.0 \
  /usr/lib/libQtCore.so.4.8.7; do
  printf '%s  ' "$f"
  readelf -n "$f" | sed -n 's/.*Build ID: //p'
done
```

每行是一个 40 位十六进制字符串，分别写入
[`cmake/qtcar.buildids`](cmake/qtcar.buildids) 的：

```text
ALLPLAY_QTCAR_GUI_BUILD_ID=...
ALLPLAY_QTCAR_FRAMEWORK_BUILD_ID=...
ALLPLAY_QTCAR_QTCORE_BUILD_ID=...
```

200.11 的期望值见 [OFFSETS.md](OFFSETS.md) 第 5 节。`file` 和 `sha256sum` 不能代替它：
Build ID 是 ELF `PT_NOTE` 中的 `NT_GNU_BUILD_ID` 20 字节值，不是整个文件的 SHA-256。
切换固件时保留原配置备份。构建插件时 CMake 固定读取 `cmake/qtcar.buildids`，无需按版本重命名。

## 3. 7 个 UI 对象布局偏移

这 7 个值分布在两个库：6 个 `SteeringWheelControlsManager` 偏移在
`libQtCarGUI.so.1.0.0`，`ExternalInteractiveView` 大小在
`libQtCarUIFramework.so.1.0.0`。它们都是私有 C++ 对象布局，没有公开头文件可读。
优先查目标库是否还带 DWARF／符号（`readelf -S` 看 `.debug_info`、`nm` 是否有符号）；
若带调试信息，用 `pahole -C SteeringWheelControlsManager` 一类工具直接读成员偏移。
200.11 的这两个库都是 stripped（没有 `.debug_info`），只能按下面的对象锚点反汇编，
或在目标车机上用 gdb 看内存：

```sh
nm -D -C libQtCarGUI.so.1.0.0 | grep SteeringWheelControlsManager
objdump -dC libQtCarGUI.so.1.0.0 > /tmp/qtgui.dis
nm -D -C libQtCarUIFramework.so.1.0.0 | grep ExternalInteractiveView
objdump -dC libQtCarUIFramework.so.1.0.0 > /tmp/qtframework.dis
```

| 要取的值                               | 200.11 锚点                                                                                                                                                                                           |
| -------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ALLPLAY_VOLUME_TARGET_OFFSET`（0x68） | `SteeringWheelControlsManager::updateVolumeSource()` 里对 `VolumeTarget` 起始字段的访问；结构内 `source` 字段相对对象基址为 `0x90`                                                                    |
| `ALLPLAY_VOLUME_SOURCE_OFFSET`（0x90） | 同一函数里 `source` 字段的访问；必须满足 `targetOffset + offsetof(VolumeTarget, source) == volumeSourceOffset`                                                                                        |
| 四个 `ALLPLAY_BUTTON_*_OFFSET`         | `SteeringWheelControlsManager` 内 `SteeringWheelButtonListener` 子对象的偏移；200.11 的 vtable 扫描会得到 **8 个候选**，不能只凭 vtable 选四个（见 3.1） |
| `ALLPLAY_VIEW_SIZE`（0x968）           | `libQtCarUIFramework.so.1.0.0` 中 `ExternalInteractiveView` 的 sized deleting destructor，`operator delete(void*, size_t)` 的 size 参数；该类的 `static_assert` 在 `src/plugin/carplay_qtcar.cpp`     |

值是**从对象基址开始的字节偏移**，不是绝对地址，也不是 vtable。反汇编时注意 x86-64
Release 会把多次访问合并/展开，不能只看一个 `mov` 指令；要在 `SteeringWheelButtonListener`
和 `SteeringWheelControlsManager` 的构造/方法调用点交叉确认。取到的 4 个按钮偏移要分别
用当前代码中的 vtable 检查和 `QtCar` 运行时实际行为验证。

### 3.1 独立推导步骤（不要先用旧数值 grep）

以下步骤不把 0x68、0x90、0x98… 当作输入，先从目标库的符号和对象结构找出候选。
200.11 的库是 stripped 的，只有动态符号可用。

1. 用 `readelf -Ws --wide` 或 `nm -D -C` 找函数地址和大小，确定反汇编范围。
   例如 `SteeringWheelControlsManager::updateVolumeSource()`、
   `SteeringWheelControlsManager::SteeringWheelControlsManager()`；
   `ExternalInteractiveView` 的 `D0/D1` 析构函数在
   `libQtCarUIFramework.so.1.0.0`。

2. **音量偏移**：反汇编 `updateVolumeSource()`。200.11 的 `SteeringWheelControlsManager`
   先有一个 `IntDataValue` 基类子对象，占用到 manager+`0x68`；**不要误把基类末尾的
   `0x58` 当作 VolumeTarget 起点**。基类之后第一个自有成员才是 target：

   ```text
   manager+0x68 / 0x70 : volume / mute DataValue 指针
   manager+0x78/0x80/0x88 : step / min / max
   manager+0x90 : int source
   ```

   source 相对 target 是 `+0x28`，相对 manager 才是 `0x90`
   （`ALLPLAY_VOLUME_SOURCE_OFFSET` 用的就是 manager 绝对偏移）。
   `updateVolumeSource()`（约 0x34ddf44/0x34ddf70 `cmp/mov ...,0x90(%rbx)`）和
   `adjustVolume()`、`volumeIsConsideredMuted()` 的访问可以互相校验这个结构。

3. **View 大小**：在 `libQtCarUIFramework.so.1.0.0` 里找到
   `ExternalInteractiveView` 的 **sized deleting destructor**（`D0`，不是只释放成员的
   `D1`），看尾部 `operator delete(void*, size_t)` 的 size 参数。200.11 的反汇编是：

   ```text
   62df2a: be 68 09 00 00  mov $0x968,%esi
   ```

4. **按钮候选**：先找 `vtable for SteeringWheelButtonListener` 的符号地址。
   Itanium C++ ABI 下对象里的 vptr 指向 vtable address point（该符号地址 +16）。
   200.11 中 vtable 符号是 `0x5157718`，检查对象内存时用 `0x5157728`。

   然后在目标进程中取 `SteeringWheelControlsManager` 实例：可以先看
   `SteeringWheelControlsManager::instance()` 的反汇编，跟随它用的全局指针，
   或者用 root 权限读取 `/proc/<pid>/mem` 找到 vptr 等于该 manager vtable address point
   的对象。扫描该对象的可读区域，找所有满足

   ```text
   *(uint64_t *)(manager + offset) == vtable_for_SteeringWheelButtonListener + 16
   ```

   的 word。**200.11 实测这个扫描会得到 8 个候选**：

   ```text
   0x98 0x100 0x168 0x1d0 0x238 0x2a0 0x308 0x3f8
   ```

   所以 vtable 扫描只是找出“哪些位置是 ButtonListener”，**不能单独确定**
   哪四个是 Top/Bottom/Middle/Voice。还要看构造函数把每个 listener 指针保存到
   栈槽之后，紧接着把哪个 DataValue 全局符号传给绑定函数。200.11 的反汇编能直接
   读出这层映射：

   | listener 对象偏移 | 绑定到的 DataValue 符号 | 连接/用途 |
   | ---: | --- | --- |
   | `0x98` | `STW_leftTop` | `released()` → `mediaTrackPrev()`；`held()` → `mediaFavoritePrev()` |
   | `0x100` | `STW_leftBottom` | `released()` → `mediaTrackNext()`；`held()` → `mediaFavoriteNext()` |
   | `0x168` | `STW_leftMiddle` | `released()` → `mediaPlayPause()` |
   | `0x308` | `STW_voiceRec`（`isStalkless()` 分支） | `pressed/released/held/releasedAfterHold` → voice 处理；`updateVoiceRecButtonListener()` 直接取 `manager+0x308` |
   | `0x1d0` | `STW_rightBottom` | decreaseFollowDistance |
   | `0x238` | `STW_rightTop` | increaseFollowDistance |
   | `0x2a0` | `STW_leftTop` 另一分支 | `releasedAfterHold()` → `screenshot()` |
   | `0x3f8` | `STW_leftMiddle` 另一分支 | `held()` → `executeMultifunction()` |

   例如 `0x98` 对应的 listener 被存进 `-0xa0(%rbp)`，之后
   `mov -0xa0(%rbp),%r13` 后紧接着加载 `STW_leftTop@Base`（地址见
   `nm -D -C libQtCarGUI.so.1.0.0`）并在 `0x34df8d1` 调用绑定函数。
   因此当前插件使用的 Top/Bottom/Middle/Voice 可独立确定为
   `0x98`、`0x100`、`0x168`、`0x308`。右方向盘和另外两个分支的 listener 仍然存在，
   不要因为扫描返回 8 个就把它们混进来。

   listener 的 `sizeof` 是 `0x68`（`SteeringWheelButtonListener::~...` D0 的
   `operator delete` 参数），这也验证了相邻候选之间的间距。

   200.11 的实际走法示例：取 libQtCarGUI 从 0 偏移映射开始的 base；读
   `base+0x5387658`（`instance()` 反汇编里 `mov 0x...(%rip),%rbx` 的目标）得到指针 P，
   再读 `*(P+8)` 得到 manager 对象（本例为 `/proc/<pid>/mem` 可读地址）；
   `*(manager)` 应等于 `base+0x5157788+16`（manager vtable 的 address point）。
   从 manager 开始读 1024 字节、按 8 字节比较
   `base+0x5157718+16`，就是上面那 8 个候选。地址随 ASLR 和进程变化，不能写死。

5. 任何候选值都要回归 `src/plugin/steering_controls.cpp` 的 vtable/类型检查，
   并通过实际按键和音量验证；只凭“某个数字在反汇编里出现过”不算完成。

改完后跑 `scripts/build.sh`，然后至少验证：插件能加载（Build ID 三组都通过）、
方向盘的四个按键/音量事件能到 phone，且 AppArmor、输入链路恢复 `enforce`。
不要为了“能编译”跳过运行时验证。

## 4. 3 个 AppBox 注入偏移

**libc 两个**（`dlopen`、`dlerror`），从 QtCar 实际映射的 libc 取：

```sh
libc=$(awk '/\/libc\.so\.6/ {print $6; exit}' /proc/$pid/maps)
readelf -Ws --wide "$libc" | awk '$8 ~ /^(dlopen|dlerror)@/ {print $2, $8}'
```

只取该输出中 **`st_value`**（第一列），不要取 PLT stub 或 `objdump -d` 里的 PLT 地址。
200.11 的 `dlopen=0x8f720`、`dlerror=0x8efc0`。把十六进制值写入
[`cmake/qtcar.appbox`](cmake/qtcar.appbox) 的
`ALLPLAY_LIBC_DLOPEN_OFFSET`、`ALLPLAY_LIBC_DLERROR_OFFSET`。新固件的 libc 路径还要
跟 `special/appbox-inject/ptrace_call.c` 里 `find_lib_base(tid, "/libc.so.6")` 匹配。

**allplay_schedule 偏移**不是固件里取出的，而是我们这次构建的 `allplay_sched4.so` 的
导出符号地址。必须在构建机上先编译，再取：

```sh
nm -D --defined-only build/release/inject/allplay_sched4.so | grep ' allplay_schedule$'
```

第一列就是 `ALLPLAY_SCHEDULE_OFFSET`。200.11 当前是 `0x2770`；旧预编译包的
`0x2810` 不能混用。它随编译器、优化选项、源码和 moc 输出变化；`scripts/build.sh`
已经会在链接后自动核对，数值不一致时构建失败。

## 5. 写回与验收

1. 将目标固件的配置写入 `cmake/qtcar.buildids`、`cmake/qtcar.layout` 和 `cmake/qtcar.appbox`，保留原配置供回退。
2. 运行 `./scripts/build.sh`。任一项配置与 CMake 校验不符或 `nm` 后校验失败时，构建会停止。

一次完整运行还应保留原始库的 `sha256sum` 和 Build ID 输出，报告里不要只写“应该匹配”。

## 6. 在构建机编译

指纹配置准备好后，在 `allplay-tesla` 项目根目录执行下面的流程。

### 6.1 一次性依赖

- **Qt 头文件**：需要目标固件的 Qt 4 头文件，目录中应包含 `QtCore/QObject`。200.11 使用 Qt 4.8.7；
  其他版本用 `-DALLPLAY_QT_VERSION=4.x.y` 传入实际版本。如果编译 `allplay_sched4.so`
  时 moc 不兼容，需要用该版本的 moc 重新生成 `special/appbox-inject/moc_allplay_sched4.cpp`。
- **libavformat.a**：首次运行
  `./scripts/build-ffmpeg.sh`，下载并校验 FFmpeg 6.1.5，生成
  `third_party/ffmpeg/libavformat.a`。已有该文件时不会重复下载。
- **MFi 身份文件（可选）**。车机优先使用可用的 MFi 芯片。仅在设置页提示缺少 MFi 身份时，
  将获授权的 `identity.pk8` 和 `certificate.p7b` 放到项目根目录的 `identity/`，重新打包部署。请勿提交这些文件。
- **libcurl**：当前默认使用 `src/receiver/curl_stub.c` 生成同名 SONAME 桩库，
  不需要复制固件 libcurl，也不要把桩库放进发布包。若要链接目标固件库，传
  `-DALLPLAY_TARGET_CURL=/path/to/libcurl.so.4`，并把这个 libcurl 需要的
  `libcares.so.2` 等依赖放在同一目录。

### 6.2 编译

```sh
cd /path/to/allplay-tesla

./scripts/build-ffmpeg.sh
export QT4_INCLUDE=/absolute/path/to/qt4   # 含 QtCore/QObject
./scripts/build.sh --docker --jobs 4
```

Linux x86-64 默认使用本机工具链，macOS 默认使用 Docker。发布版使用 `build/release/`，测试使用 `build/tests/`。自定义构建用 `--build-dir 名称`，输出到 `build/名称/`。

```sh
./scripts/build.sh --docker --test --jobs 4
```

不要用 `--no-plugin` 做发布包：它不会构建 `AllPlayView`、`inject/` helper 或安装项。
编译成功后确认：

```text
build/release/bin/allplay-rootd
build/release/bin/allplay-usb
build/release/bin/carplay-allplay
build/release/bin/carplay-view
build/release/apps/AllPlayView/libAllPlayView.so
build/release/inject/ptrace_call
build/release/inject/allplay_sched4.so
```

`scripts/build.sh` 会校验 layout、AppBox 偏移和 Build ID；`allplay_sched4.so` 链接后
还会自动用 `nm -D` 校验 `allplay_schedule` 地址。任何一项失败都不要继续打包。

## 7. 生成发布包

`scripts/build.sh` 只编译。打包时，两份 MFi 身份文件齐全才会一起安装。在 Linux 上运行

```sh
rm -rf dist/allplay-tesla
cmake --install build/release --prefix dist/allplay-tesla
```

Docker 构建时，将宿主机上的发布目录挂载到容器的 `/build`。

```sh
mkdir -p dist
rm -rf dist/allplay-tesla
docker run --rm --platform linux/amd64 --network none \
    -v "$PWD:/src:ro" -v "$PWD/build/release:/build" -v "$PWD/dist:/dist" \
    --user "$(id -u):$(id -g)" local/allplay-tesla:native \
    cmake --install /build --prefix /dist/allplay-tesla
```

确认安装结果里有：

```text
dist/allplay-tesla/restart_media.sh
dist/allplay-tesla/bin/{allplay-rootd,allplay-usb,carplay-allplay,carplay-view}
dist/allplay-tesla/apps/AllPlayView/{libAllPlayView.so,app.conf,allplay.png}
dist/allplay-tesla/inject/{ptrace_call,allplay_sched4.so}
dist/allplay-tesla/identity/{identity.pk8,certificate.p7b}  # 可选
```

需要传压缩包时：

```sh
tar -C dist -czf allplay-tesla-deploy.tar.gz allplay-tesla
```

如果打包了 MFi 私钥，请勿分享发布目录和压缩包。`phone-state/`、`wired-pair/` 不在包内，
它们是运行时创建的配对状态。

## 8. 在车机 root shell 部署

**部署目标路径固定为 `/tmp/allplay-tesla`，不要改名。**
发布包内的 `restart_media.sh` 和 `allplay-rootd` 都以这个路径为基准。

### 8.1 干净部署（刚重启，没有旧 AllPlay 实例）

传输 `allplay-tesla-deploy.tar.gz` 到 `/tmp` 后，在 root shell 执行：

```sh
tar -xzf /tmp/allplay-tesla-deploy.tar.gz -C /tmp
ls -l /tmp/allplay-tesla/restart_media.sh \
      /tmp/allplay-tesla/bin/allplay-rootd \
      /tmp/allplay-tesla/inject/allplay_sched4.so

/tmp/allplay-tesla/restart_media.sh

/tmp/allplay-tesla/bin/allplay-rootd --request hotspot on
/tmp/allplay-tesla/bin/allplay-rootd --request bluetooth on
```

`restart_media.sh` 注册并启动一个 runit 服务 `allplay`。下面的日志表示四个进程已就绪。

```text
AllPlay service=allplay rootd=<pid> usb=<pid> source=<pid> view=<pid>
```

随后等待 rootd 完成应用注册和输入链路验收。可用以下命令查看状态。

```sh
sv status /run/allplay-tesla/sv/allplay
cat /run/allplay-tesla/ready
tail -n 50 /tmp/allplay-tesla/rootd.log
tail -n 30 /tmp/allplay-tesla/media.log
```

预期能看到 `input peers registered ...`、`vehicle inputs two-way link ready`、
`launcher injected into QtCar pid=...`、`QtCar factory AppArmor restored and verified`。
确认 QtCar 运行的是新插件；如果仍有旧插件状态，重新 `sv restart qtcar` 一次。

### 8.2 已有旧部署或旧路径

上传完整包并运行 `/tmp/allplay-tesla/restart_media.sh`。脚本会核对旧版进程归属，并通过单个服务统一管理新实例。若遇到旧路径冲突，先确认原部署来源。重启车机可清空旧临时挂载，然后按 8.1 重新部署完整包。

### 8.3 部署后的最小验收

- `sv status /run/allplay-tesla/sv/allplay` 显示运行中，主进程为 `allplay-rootd --service`，就绪记录中的三个子进程均属于它。
- `/tmp/allplay-tesla/rootd.log` 出现 `vehicle inputs two-way link ready` 和
  `QtCar factory AppArmor restored and verified`。
- 设置页中的蓝牙和热点没有红字；首次使用需要在设置页打开两项，必要时上面两条
  `--request ... on` 命令已足够触发。
- 应用栏出现 AllPlay，点击后 `AppView_AllPlay` 展开；插入/投射能看到视频。
- 需要回退时，重启车机即可清掉 `/tmp/allplay-tesla` 和临时 bind mount。
