# SoundBridge

SoundBridge sends audio from the default Windows playback device to a single HomePod on the same local network. It supports Windows 10 version 2004 or newer on x64. Windows continues playing through its default audio device.

## Get started

1. Download and extract the Windows x64 ZIP from Releases. The accompanying SHA-256 file gives the expected hash of the ZIP. In PowerShell, run `Get-FileHash -Algorithm SHA256 .\SoundBridge-windows-x64.zip` to compare it.
2. Open `SoundBridge.exe`. In the notification area, open its tray menu and select a HomePod under “连接到 HomePod”. Choose “刷新设备” to refresh the list.
3. The main window shows the selected receiver, session state, and effective network buffer. Closing the window hides it in the notification area. Choose “打开主窗口” to show it, “断开” to stop streaming, or “退出” to close SoundBridge.

The `tray` argument starts the app with the window hidden. The tray menu can start streaming to the last selected receiver whenever SoundBridge starts (“启动此程序时自动连接”), and can retry a lost connection independently (“断线重连”). Automatic reconnect is enabled by default and waits 2 to 30 seconds between attempts. SoundBridge checks whether the receiver reports a session before opening audio.

Use automatic buffering (“自动调整”) or choose a manual value from 15 to 400 ms and select “保存缓冲”. The new mode applies on the next connection attempt, including an automatic reconnect. The active session continues using the mode selected for that attempt. Automatic mode starts at 60 ms and adapts to network timing and resend requests. Upgrading preserves the previous manual value. Existing configurations without a mode start in automatic mode.

## Control the tray from PowerShell

Run these commands from the extracted package. Pipe CLI output to `Out-String` to wait for and capture it. Successful `ctl` commands return a single JSON record with `protocol`, `ok`, and `data`. Errors appear on standard error with a nonzero exit code.

```powershell
$app = '.\SoundBridge.exe'
& $app ctl status | Out-String
& $app ctl refresh | Out-String
& $app ctl devices | Out-String
& $app ctl connect '<receiver ID>' | Out-String
& $app ctl buffer manual 90 | Out-String
& $app ctl disconnect | Out-String
```

| Command after `SoundBridge.exe` | Action |
| --- | --- |
| `ctl status` | Read phase, saved receiver and settings, effective buffer, window visibility and discovery state. |
| `ctl devices`, `ctl refresh` | Read the tray receiver list or start discovery. Wait for `scanning` to become false and check `last_result`. |
| `ctl connect <receiver>`, `ctl disconnect` | Start or stop the tray stream. Use the receiver ID or an exact unique name. |
| `ctl buffer auto`, `ctl buffer manual <ms>` | Save the next connection's buffer mode. Switching to automatic retains the manual value. |
| `ctl reconnect on`, `ctl reconnect off`, `ctl reconnect now` | Change automatic retry or request a new connection to the saved receiver currently visible in discovery. |
| `ctl auto-connect on`, `ctl auto-connect off` | Save whether the next tray launch automatically connects. |
| `ctl window show`, `ctl window hide` | Change main window visibility. |
| `ctl mark`, `ctl open-summary`, `ctl open-logs` | Save a dropout marker, open the current summary, or open the local diagnostics folder. |
| `ctl quit` | Request clean cleanup and wait for the process to exit. |
| `ctl --help`, `--help`, `--version` | Read command help or the installed version. |

The tray must be running in the same Windows account and desktop session. An optional leading `--data-dir <directory>` selects a separate local profile. Use the same profile on the tray and CLI. Connect and disconnect can return while the transition is in progress. Poll `ctl status` for `streaming` or `disconnected`. Streaming means Windows accepted an audio packet from the sender. Check playback at the receiver when audible output matters. On timeout, check status before retrying. A repeated mark can record a new event.

## Receiver checks and pairing

- `discover` performs a fresh discovery scan. `inspect <receiver>` reads reported AirPlay session information and volume without starting playback.
- `pair <receiver>` completes PIN pairing once the device asks for it. Exit the tray using that profile and run the command in an interactive terminal. Enter the receiver's PIN directly in the no-echo prompt. Windows protects the saved pairing information for the current account.
- `capture-check` opens WASAPI loopback for three seconds and reports frame counts. `stream <receiver>` runs a standalone stream until Ctrl+C. Both require the tray using the same profile to exit first.
- `quiet-test <receiver> --idle-confirmed` sends a short low-amplitude test tone. Use it only when someone onsite confirms the receiver is idle and agrees to the test. Exit the tray using that profile before starting.

SoundBridge supports one IPv4 HomePod using AirPlay 2 with NTP timing. Current controls cover the sender. Stereo groups, PTP-only receivers, AirPlay 1, receiver volume, system output switching, device shared passwords and Apple account access are outside its current scope.

## Dropout diagnostics

When you hear a dropout, choose “标记刚才的断音” in the tray or run `ctl mark`. Once saved, the summary can show the retained data immediately. Allow about 30 seconds to collect the subsequent window before opening “查看断音诊断摘要” or running `diagnose`. Combine `diagnose` with `--last <minutes>` or `--from-ms <start> --to-ms <end>` to select a time range in UTC Unix milliseconds.

SoundBridge keeps a rolling window in memory and retains short local segments around marks and detected anomalies. Summaries include captured frames, packet timing, retransmission counts, gaps and buffer changes. Diagnostics stay on the computer. Session logs may identify receivers and retain connection events. Audio samples and PINs are excluded from diagnostics.

## Build from source

Use Windows x64, Rust 1.98.1 with the MSVC target, Visual Studio 2022 C++ build tools and a Windows SDK. Run `./build-release.ps1 -Verify` from the repository root. The script builds the locked dependencies, checks formatting, runs Clippy and tests, then creates the same ZIP and SHA-256 files as Windows CI. Native window and capture integration tests need a Windows desktop session with an audio endpoint.

SoundBridge is released under the MIT license. The package includes upstream and dependency notices. HomePod and AirPlay are trademarks of Apple.
