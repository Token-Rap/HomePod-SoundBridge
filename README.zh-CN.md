# HomePod SoundBridge

[English](README.md) · 简体中文 · [官网](https://token-rap.github.io/HomePod-SoundBridge/)

HomePod SoundBridge 是一款 Windows 原生桌面和托盘应用。它通过 WASAPI 回环采集默认播放设备的音频，经 AirPlay 2 发送到同一局域网内的一台 HomePod。Windows 仍通过默认设备播放本地音频。

**系统要求**　Windows 10 2004 或更新版本（x64），以及局域网内可通过 IPv4 访问的 HomePod。

## 快速开始

1. 在 [GitHub Releases](https://github.com/Token-Rap/HomePod-SoundBridge/releases) 下载 `HomePod-SoundBridge-windows-x64.zip` 和对应的 `.sha256` 文件。在 PowerShell 中计算 ZIP 的 SHA-256，并与校验文件核对。

   ```powershell
   Get-FileHash -Algorithm SHA256 .\HomePod-SoundBridge-windows-x64.zip
   ```

2. 解压后运行 `HomePodSoundBridge.exe`。主窗口会自动扫描局域网。
3. 在主窗口选择 HomePod 并点击「连接」，也可双击设备，或从托盘菜单选择「连接到 HomePod」。关闭窗口会将应用隐藏到托盘，音频会继续播放。使用托盘菜单重新打开主窗口、断开连接或退出。

传入 `tray` 可启动到托盘。在主窗口或托盘启用启动时自动连接，应用会尝试连接上次使用的接收器。断线自动重连默认开启，退避时间为 2 至 30 秒。建立会话前，应用会检查接收器是否正在播放。

## 界面语言

在主窗口底部的「语言」下拉框选择「跟随系统」、「English」或「简体中文」。切换立即应用于主窗口和托盘，并写入 `config.json`，重启后继续生效。首次启动和旧配置默认跟随系统。Windows 首选显示语言为简体中文时使用简体中文，其他语言使用英文。选择「跟随系统」时，原有的 `SOUNDBRIDGE_LANG=en` 环境变量仍可指定英文界面。命令行输出沿用原有语言和格式。

## 传输模式与网络缓冲

- **稳连模式（2 秒缓冲）** 使用 AirPlay 2 缓冲音频（Type 103、TCP、无损 16 位／44.1 kHz ALAC 和 gPTP 时钟同步），适合 Wi-Fi 波动时播放音乐。它使用约 2 秒接收端缓冲。
- **低延迟模式（实时）** 使用 AirPlay 2 实时音频（Type 96、UDP 和 NTP 时钟同步），适合需要音画同步的场景。自动缓冲从 60 ms 开始。也可以保存 15 至 400 ms 的手动值。

在主窗口、托盘的「传输模式」子菜单或用 `ctl mode buffered` 和 `ctl mode realtime` 切换模式。正在播放时，切换传输模式会重新连接。更新低延迟的缓冲选项会在下一次连接时生效。切回自动模式后，已保存的手动值仍会保留。

## 更新

应用启动后和每隔 6 小时通过 HTTPS 检查 GitHub Releases。发现更高的稳定版本时，会在托盘和主窗口提示。应用下载更新包后核对 SHA-256，并打开 `%LOCALAPPDATA%\HomePodCastRust\updates`，可在退出应用后手动替换文件。可在托盘关闭自动检查，或手动选择「检查更新」。

## 命令行控制

`ctl` 通过当前 Windows 用户和桌面会话专用的命名管道控制应用，成功时返回 JSON。以下命令从解压目录运行。

```powershell
$app = '.\HomePodSoundBridge.exe'
& $app ctl status | Out-String
& $app ctl devices | Out-String
& $app ctl connect '<接收器 ID>' | Out-String
& $app ctl mode buffered | Out-String
& $app ctl mode realtime | Out-String
& $app ctl buffer manual 90 | Out-String
& $app ctl disconnect | Out-String
```

用 `ctl --help` 查看全部命令。添加前置参数 `--data-dir <目录>` 可以隔离运行配置、配对和日志，启动应用和调用 `ctl` 时应使用相同目录。

`discover` 可单独扫描接收器，`inspect <接收器>` 可读取接收器状态。接收器需要 PIN 时，先退出该配置下运行的应用，再在交互式终端运行 `pair <接收器>`。配对凭据由 Windows DPAPI 保护。

## 断音诊断

在主窗口点击「标记断音」、在托盘选择「标记刚才的断音」，或运行 `ctl mark`。约 30 秒后查看「诊断摘要」，或运行 `HomePodSoundBridge.exe diagnose`。诊断记录保存在本机，不采集音频样本或 PIN。用 `diagnose --last <分钟>` 可查看指定时间范围。

## 从源码构建

使用 Windows x64、Rust 1.98.1（`x86_64-pc-windows-msvc`）、Visual Studio 2022 C++ 构建工具和 Windows SDK。

```powershell
./build-release.ps1 -Verify
```

脚本运行格式检查、Clippy 和测试，再用锁定依赖构建。ZIP 和 SHA-256 文件输出到 `target/homepod-soundbridge-dist`。涉及原生窗口与音频回环的集成测试需要交互式 Windows 桌面和可用的播放设备。

## 许可

项目使用 [MIT 许可证](LICENSE)。发布包包含 [第三方声明](THIRD-PARTY-NOTICES.md) 和 Cargo 依赖许可证。HomePod 和 AirPlay 是 Apple 的商标。
