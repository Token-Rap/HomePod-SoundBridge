# HomePod SoundBridge

[English](README.md) · [官网](https://token-rap.github.io/HomePod-SoundBridge/)

Windows 10 2004 及更新版本上的单 HomePod 音频发送器。它在后台读取 Windows 默认播放设备的 WASAPI loopback，以 AirPlay 2 实时音频发送给局域网内选择的一台 HomePod。程序和音频路径使用 Rust。Windows 加载系统 DLL，MSVC C 运行库静态链接。

## 启动和连接

双击 `homepod-cast-rust.exe` 打开主窗口。窗口显示当前目标、连接状态和网络缓冲。关闭窗口会回到通知区域，托盘菜单的“打开主窗口”可以再次打开它。从托盘的“连接到 HomePod”选择设备，或用“退出”结束程序。Windows 本地音频仍从默认播放设备输出。

使用 `tray` 参数可在通知区域静默启动。如果勾选了“启动此程序时自动连接”，程序会连接上次选择的 HomePod。“断线重连”默认开启，失败时按 2 至 30 秒退避。每次建立音频会话前都会检查设备报告的 AirPlay 会话状态。若设备报告占用或缺少状态，发送器保持断开。

## 界面语言

在主窗口底部的“语言”下拉框选择“跟随系统”、“English”或“简体中文”。首次使用和缺少语言设置的旧配置默认跟随系统。应用读取当前 Windows 用户的首选显示语言，匹配简体中文时显示简中，英语、不支持的语言或检测失败时显示英文。

手动选择优先于 Windows 设置，并保存在 `config.json` 中，重新启动后继续生效。切回“跟随系统”时会立即重新检测。更改会即时应用到主窗口、托盘菜单和状态文案。设备名称按接收器提供的内容显示。语言设置仅用于图形界面。

## 终端命令

接收器若支持允许来宾的 HAP 临时认证，程序会按其访问权限请求认证。需要接收器 PIN 时，从终端运行 `pair` 并输入设备提供的四位码。Windows DPAPI 将配对凭据绑定到当前 Windows 用户。Apple 账户访问和独立扬声器共享密码暂不支持。 [Apple 的扬声器访问说明](https://support.apple.com/en-gb/guide/homepod/apdb68d3dec5/homepod)

```powershell
$app = '.\target\portable\homepod-cast-rust.exe'
& $app discover | Out-Host
& $app inspect '接收器名称' | Out-Host
& $app capture-check | Out-Host
Start-Process -FilePath $app -ArgumentList 'pair "接收器名称"' -NoNewWindow -Wait
```

`discover` 列出支持发现的接收器和 ID。名称重复时用 ID。`inspect` 以只读方式查询 AirPlay 会话状态和接收端提供的 `initialVolume`。`capture-check` 打开 Windows loopback 三秒并输出帧计数。终端运行 `stream <接收器>` 可用 Ctrl+C 结束单次发送。

有人在现场确认 HomePod 空闲并同意试播时，可运行 `quiet-test <接收器> --idle-confirmed`。测试模式使用 100 ms 网络余量，在回复至少一个 NTP 请求、发送至少两份 RTP 同步包及约一秒静音后，发送约 1.5 秒、峰值约 −30 dBFS 的 880 Hz 测试音。最后一个非静音包发出后，至少再发送一秒左右的静音才关闭会话。设备报告 AirPlay 静音或时钟准备超时时，测试会退出。测试音通过数字信号幅度控制，接收器和系统音量保持原设置。

## 延迟与诊断

主窗口默认勾选“自动调整”。要固定缓冲，取消勾选并输入 15 至 400 ms 的整数，再点“保存缓冲”。`config.json` 的 `buffer_mode` 记录模式，`buffer_ms` 保留手动值（默认为 60 ms）。升级时旧配置默认启用自动，并保留原手动值。已开始的会话会继续使用连接时所选的模式，保存的模式和值在下一次连接或自动重连时生效。窗口和托盘显示当前会话的网络余量。

发送器采用 44.1 kHz、16 位、双声道 PCM，每个加密 RTP 数据包 352 帧。协议宣告 250 ms，按 v1.2.3 模型使用 `max(0,250 + 250 − 接收器渲染开销 − 网络余量)` ms 的发送偏移。接收器未提供渲染开销时用 70 ms。自动模式从 60 ms 起步，根据近 120 秒的往返时间、发送晚到和补发请求调节余量，受 15 至 400 ms 及实际发送时刻限制。WASAPI 采集缓冲独立调节设备的时钟漂移。声音实际延迟还取决于网络与接收机。

数据保存在 `%LOCALAPPDATA%\HomePodCastRust`。`diagnostics.log` 保留时间、PID、设备和会话阶段，记录采集、NTP、UDP 与补发计数，超过约 4 MiB 后轮转并保留一个历史文件。若进程异常终止，下一次启动会记录上次留下的运行标记。日志不保存音频样本、PIN 和配对密钥。带前置参数 `--data-dir <目录>` 可隔离运行数据。

## 从源码构建

在项目根目录使用 Windows x64 Rust 1.92 或更新的 MSVC 工具链、Visual Studio 2022 C++ 构建工具和 Windows SDK。

```powershell
cargo build --release --locked --target x86_64-pc-windows-msvc
cargo test --locked --target x86_64-pc-windows-msvc
cargo clippy --locked --target x86_64-pc-windows-msvc --all-targets -- -D warnings
& .\build-release.ps1
```

Cargo 产物在 `target\x86_64-pc-windows-msvc\release\homepod-cast-rust.exe`。打包脚本将 EXE、两种语言的 README 和许可放进 `target\portable`。依赖许可见 [DEPENDENCY-LICENSES.txt](DEPENDENCY-LICENSES.txt)。

本版支持 IPv4、单台 HomePod 及 NTP 实时音频路径。需要 PTP 的接收机、多台或立体声组、AirPlay 1、接收端音量控制和系统输出切换均不在此版本范围内。HomePod 和 AirPlay 为 Apple 的商标。
