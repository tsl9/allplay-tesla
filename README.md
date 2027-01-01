<p align="center">
  <img src="assets/logo.png" width="128" alt="AllPlay 图标">
</p>

<h1 align="center">allplay-tesla</h1>

<p align="center">在特斯拉中控屏上使用无线 CarPlay</p>

<p align="center">
  <a href="#功能">功能</a> ·
  <a href="#使用前准备">准备</a> ·
  <a href="#安装">安装</a> ·
  <a href="#使用">使用</a> ·
  <a href="#常见问题">常见问题</a> ·
  <a href="DEVELOPMENT.md">开发文档</a>
</p>

---

allplay-tesla 直接运行在车机上，不需要额外的盒子或转接设备。安装后，车机应用栏会出现 AllPlay 图标，iPhone 靠近时自动连接。

<p align="center">
  <img src="assets/demo.gif" width="800" alt="AllPlay 实车演示：分屏切换到全屏导航、切歌、显示转向影像，倒车结束后恢复分屏">
</p>

> [!IMPORTANT]
>
> - **车型适配**：目前已适配绝大多数 AMD 车型，**ATOM 车型暂未适配**。
> - **适用固件**：默认配置适用于 **AMD 车型、CN 版 2026.26.200.11**。CN 版 2026.26.300.12 使用 `-DALLPLAY_QTCAR_PROFILE=2026.26.300.12`，配置见 [cmake/2026.26.300.12](cmake/2026.26.300.12/)。其他版本见[适配其他固件](#适配其他固件)。
> - **root 权限**：运行本项目需要车机的 root 权限。**本项目不提供任何获取 root 的方法**。

## 功能

- **无线连接**：配对一次后，iPhone 靠近车辆时自动重连。
- **全屏或分屏**：可以占满中控屏，也可以收窄到右侧，与原车画面并排显示，支持双指手势。
- **自动让出画面**：倒车时让出屏幕，泊车辅助或驾驶员警示出现时自动收窄，结束后恢复原来的布局。
- **方向盘按键**：切歌、播放和暂停、接听和挂断电话。长按语音键唤起 Siri，短按仍是原车语音。
- **车内麦克风**：用于 Siri 和通话。
- **车辆信息**：向 iPhone 提供车辆定位、车速、电量和昼夜模式，供地图等应用使用。
- **驻车视频**：支持 AirPlay 和 DLNA。在 P 挡且车辆静止时，可以通过兼容 App 的投屏菜单选择 AllPlay。

## AI 辅助开发与适配

作者鼓励你用 AI 把 AllPlay 改成自己喜欢的样子，比如调整分屏布局、定制按键操作，或开发你想要的新功能。

即使是同一款车，硬件配置也可能不同。遇到兼容性问题时，可以参考 [AI 适配指南](AI_AGENT_GUIDE.md)，让 AI 结合运行日志定位问题、完成适配。

```text
我给你提供车机 Root Shell 的获取方法：……，严格按照 [AI_AGENT_GUIDE.md](https://github.com/XiaoMiku01/allplay-tesla/blob/main/AI_AGENT_GUIDE.md) 中的步骤，自主完成授权范围内的项目适配、编译、打包、部署与验收。
```

## 使用前准备

| 需要         | 说明                                                  |
| ------------ | ----------------------------------------------------- |
| 车机         | AMD 车型，CN 构建版固件 2026.26.200.11                |
| root 权限    | 需要自行具备，本项目不提供任何获取方法                |
| iPhone       | 支持无线 CarPlay                                      |
| 电脑         | macOS（安装 Docker）或 Linux x86-64，用来编译         |
| Qt 头文件    | Qt 4.8.7 的 Linux 头文件，须与固件的 Qt 版本一致      |
| MFi 身份文件 | 可选，车机有可用的 MFi 芯片时自动使用芯片 |

Qt 头文件**必须与车机固件中的 Qt 版本一致**，2026.26.200.11 使用的是 Qt 4.8.7。本项目不提供 Qt 头文件，需要自行准备。

如果 AllPlay 设置页提示缺少 MFi 身份，请自行准备合法授权的 `identity.pk8` 和 `certificate.p7b`，放入项目根目录的 `identity/` 后重新打包部署。

## 安装

### 1. 编译

```sh
./scripts/build-ffmpeg.sh          # 只需运行一次，会下载约 15 MB 源码
export QT4_INCLUDE=/path/to/qt4    # 与固件版本一致的 Qt 头文件目录，包含 QtCore/QObject
./scripts/build.sh                # 默认输出到 build/release/
```

CN 版 2026.26.300.12 在命令后追加 `-DALLPLAY_QTCAR_PROFILE=2026.26.300.12`。

macOS 会自动使用 Docker，首次运行需要联网下载工具链。更多选项见[开发文档](DEVELOPMENT.md)。

### 2. 打包

macOS：

```sh
mkdir -p dist
docker run --rm --platform linux/amd64 --network none \
    -v "$PWD:/src:ro" -v "$PWD/build/release:/build" -v "$PWD/dist:/dist" \
    --user "$(id -u):$(id -g)" local/allplay-tesla:native \
    cmake --install /build --prefix /dist/allplay-tesla
```

Linux：

```sh
cmake --install build/release --prefix dist/allplay-tesla
```

> [!WARNING]
> 请勿分享包含 MFi 私钥的发布包。

### 3. 部署到车机

把整个 `dist/allplay-tesla` 目录复制到车机的 `/tmp/allplay-tesla`，路径不能改。然后在车机上以 root 运行：

```sh
/tmp/allplay-tesla/restart_media.sh
```

看到以 `AllPlay service=allplay` 开头的一行，就表示启动成功，应用栏里会出现 AllPlay 图标。

程序放在 `/tmp` 里，对系统目录的改动也是临时的。车机重启后会恢复原状，需要重新部署。配对状态也保存在这个目录里，重新部署后可能要重新配对。

## 使用

### 首次配对

1. 在车机上打开 AllPlay，点齿轮图标进入「AllPlay 设置」。
2. 打开「CarPlay 蓝牙」和「Wi-Fi 热点」，等待两项都就绪。
3. 让 iPhone 停留在「设置 → 蓝牙」页面，**不要在手机上点车机**。
4. 在车机上点「配对新手机」，核对设备名称和地址尾号后点「配对」。
5. 在 iPhone 上确认配对，并允许使用 CarPlay。

以后只要这两个开关开着，已配对的 iPhone 靠近时会自动连接。

如需共享车载流量，在「高级功能」中打开「热点共享 SIM 流量」（默认关闭），开关下方会显示热点名称和密码。

### 在 B 站等 App 中使用 TV 投屏

1. 保持 P 挡、车速为零、无线 CarPlay 已连接，并让车机的 AllPlay 界面保持可见。
2. 在 iPhone 上允许视频 App 访问本地网络。打开普通视频，点播放器的 **TV 投屏**。
3. 在设备列表中直接点 **AllPlay**。进入“隔空播放”后看到的“CarPlay 车载”可能只传音频。找不到设备时，确认本地网络权限和连接状态，再刷新投屏列表。

离开 P 挡、车速变化、车况数据过期或 CarPlay 断开时，接收器停止播放并撤销广播。重新驻车后需重新投送。播放效果取决于 App 提供的视频地址、车机网络和支持的编码。

### 方向盘按键

| 按键        | CarPlay 连接时的作用                 |
| ----------- | ------------------------------------ |
| 左滚轮左 / 左滚轮右 | 上一首 / 下一首，来电时为接听 / 挂断 |
| 中键        | 播放或暂停                           |
| 语音键      | 长按唤起 Siri，短按使用原车语音      |

### 调整画面

半屏时点「全屏」，全屏时点「收窄」。按钮和「设置」在一起，位于画面左下方或底部中央。警示期间仍可手动全屏，这会遮住当前提示。默认在下一次警示出现时再次收窄。

在「AllPlay 设置 → 高级功能」开启「固定窗口大小」后，D 挡起步和警示不再改变手选大小。全屏可能遮住原车提示。

打开设置页右上角的「调试信息」，可查看帧率、延迟、视频编码和解码方式。

上车连接 CarPlay 后，默认恢复上次的全屏或半屏。在「AllPlay 设置 → 高级功能」中可关闭自动恢复，或调整倒车、警示结束后恢复全屏的延时（1–10 秒，默认 5 秒）。

### 屏蔽 OTA 更新

AllPlay 后台服务每次启动时默认开启，可在「AllPlay 设置 → 高级功能」中关闭。开启后隐藏顶栏的 OTA 下载箭头和闹钟，并屏蔽「立即安装／预约」弹窗。200.11 和 2026.2.11 还会跳过软件页的自动查询，隐藏已下载、未预约的普通更新。同时会拦截云端的 `PROC_ICE_X_REBOOT` 重启任务，任务直接以退出码 0 结束，不会调用 `RebootCid`。关闭后恢复原任务并重启 odin-engine。后台仍可能收到更新，已有预约不取消。屏蔽 OTA 可能影响车辆安全更新。

### 解除服务模式地理围栏

在「AllPlay 设置 → 高级功能」中打开「解除服务模式地理围栏」后，CN 区域也可以进入服务模式（已适配 200.11 和 2026.2.11）。关闭开关或卸载视图时恢复原厂限制。开关随当前 X 显示会话保留，车机重启后恢复关闭。解除限制可能影响车辆安全，请自行判断。

## 常见问题

**应用栏里没有 AllPlay 图标**

先确认车机是 AMD 车型，固件是 CN 构建版 2026.26.200.11 或 2026.26.300.12，再查看 `/tmp/allplay-tesla/rootd.log`。

**启动脚本报错或没有画面**

查看 `/tmp/allplay-tesla/` 下的 `restart_media.log`、`rootd.log` 和 `media.log`。

**搜索不到 iPhone**

确认 iPhone 停留在「设置 → 蓝牙」页面。一次搜索最长约 90 秒，超时后重新点「配对新手机」。

**已配对但连不上**

确认设置页里蓝牙和热点都已就绪，没有红字提示，并且 iPhone 的蓝牙和 Wi-Fi 都已打开。仍然不行时，在两边都取消配对，再重新配对。

**怎样更新**

把新版的整个目录覆盖到车机上，再运行一次 `restart_media.sh`。各个程序需要配套，不要只替换其中一个。

## 适配其他固件

可在 [Issue #1](https://github.com/XiaoMiku01/allplay-tesla/issues/1) 中查找或分享各版本固件的偏移量和 Build ID。

本项目依赖固件内部的对象布局和函数地址，这些数值随固件变化。插件加载时会核对宿主库的 Build ID，不匹配就拒绝创建界面。

要用于其他固件，需要自行寻找并修改 [cmake](cmake/) 目录中的三个文件：

| 文件                                   | 内容                       |
| -------------------------------------- | -------------------------- |
| [qtcar.layout](cmake/qtcar.layout)     | 界面对象的布局偏移量       |
| [qtcar.appbox](cmake/qtcar.appbox)     | 应用栏注入使用的函数偏移量 |
| [qtcar.buildids](cmake/qtcar.buildids) | 宿主库的 Build ID          |

Qt 头文件也要换成与该固件一致的版本。如果不是 4.8.7，编译时用 `ALLPLAY_QT_VERSION` 传入实际版本，例如：

```sh
./scripts/build.sh -DALLPLAY_QT_VERSION=4.8.6
```

每个数值的含义和来源见 [OFFSETS.md](OFFSETS.md)。拿到车机 root shell 的 AI agent
如何提取指纹、编译、打包和部署，见 [AI_AGENT_GUIDE.md](AI_AGENT_GUIDE.md)。
不要只改 Build ID 来绕过检查，偏移量不正确可能导致车机界面崩溃。除偏移量外，
其他固件的接口也可能不同，不保证改完就能使用。

## 隐私

- 本项目没有云端中转服务。驻车视频可由车机直接读取公网媒体地址，或通过当前连接的 iPhone 加载资源。车机仅在本次会话内使用手机提供的代理配置。
- DLNA 在车机热点上广播设备名和服务地址。控制、订阅和手机提供的媒体流仅限当前 CarPlay 手机的 IPv4 地址。DLNA 控制消息采用明文 HTTP，请只在可信热点上使用。
- CarPlay 配对状态和日志保存在车机的 `/tmp/allplay-tesla` 里。分享日志前请先检查内容。
- 防火墙规则只对车机热点生效，关闭热点或正常退出时会撤销。

## 免责声明

本项目是个人研究项目，与 Tesla、Apple 没有任何关联，也未获得它们的认可。Tesla、CarPlay、iPhone 等名称和标志归各自所有者所有。

修改车机软件可能影响车辆功能和保修，风险由使用者自行承担。请在停车时完成安装和设置，驾驶时专心开车。

## 致谢与许可

本项目的原创代码已改用更宽松的 [MIT 协议](LICENSE)。只要保留版权和许可声明，你就可以自由使用、修改并以任何形式分发这些代码，包括直接销售或将其集成到商业产品中。

本项目基于 [AllPlay](https://github.com/UnmetDecade/AllPlay)。包含上游代码的完整程序也可以商用，分发时须遵守 [GPL-3.0](third_party/AllPlay/LICENSE)，按要求提供对应的源代码。

AllPlay 的协议实现参照了 [DiPlay](https://github.com/shihabal3amri/DiPlay) 和 xcertplay。详见[第三方声明](third_party/AllPlay/THIRD_PARTY_NOTICES.zh-CN.md)。
