# HomePod SoundBridge

[简体中文](README.zh-CN.md) · [Official website](https://token-rap.github.io/HomePod-SoundBridge/)

HomePod SoundBridge sends audio from Windows 10 version 2004 or later to one HomePod on the local network. It captures the default Windows playback device in the background using WASAPI loopback and sends the audio over AirPlay 2 in real time. The application and audio pipeline are written in Rust. The executable loads Windows system DLLs and statically links the MSVC C runtime.

## Start and connect

Double-click `homepod-cast-rust.exe` to open the main window. It shows the current target, connection status, and network buffer. Closing the window hides it in the notification area. Use **Open main window** in the tray menu to bring it back, **Connect to HomePod** to select a receiver, or **Quit** to exit. Windows continues to play audio through its default playback device.

Pass `tray` to start in the notification area. With **Connect automatically at app launch** enabled, the app connects to the last selected HomePod. **Reconnect after interruption** is on by default and backs off from 2 to 30 seconds after a failure. Before each audio session, the sender checks the receiver’s reported AirPlay session state. It stays disconnected if the receiver reports an active session or omits its state.

## Interface language

Use the **Language** dropdown at the bottom of the main window to choose **Follow Windows**, **English**, or **简体中文**. New installations and older configurations without a language setting default to **Follow Windows**. The app reads the current Windows user’s primary display language. Simplified Chinese uses the Chinese interface. English, unsupported languages, and detection failures use the English interface.

A manual choice takes precedence over Windows and is saved in `config.json` across restarts. Selecting **Follow Windows** again detects the display language immediately. Changes apply to the main window, tray menu, and status messages as soon as you select a language. Receiver names appear as reported by the devices. The language setting applies to the graphical interface.

## Terminal commands

If the receiver allows guests and supports transient HAP authentication, the app requests authentication according to the receiver’s access settings. If a PIN is required, run `pair` in a terminal and enter the four-digit code shown by the receiver. Windows DPAPI binds pairing credentials to the current Windows user. Apple Account access and a separate speaker sharing password are outside the supported access modes. [Apple’s speaker access guide](https://support.apple.com/en-gb/guide/homepod/apdb68d3dec5/homepod)

```powershell
$app = '.\target\portable\homepod-cast-rust.exe'
& $app discover | Out-Host
& $app inspect 'Receiver name' | Out-Host
& $app capture-check | Out-Host
Start-Process -FilePath $app -ArgumentList 'pair "Receiver name"' -NoNewWindow -Wait
```

`discover` lists discoverable receivers and their IDs. Use an ID when receivers share a name. `inspect` reads the AirPlay session state and the receiver’s reported `initialVolume`. `capture-check` opens Windows loopback for three seconds and reports frame counts. Run `stream <receiver>` in a terminal to start a single stream and stop it with Ctrl+C.

If someone in the room confirms that the HomePod is idle and agrees to playback, run `quiet-test <receiver> --idle-confirmed`. The test uses 100 ms of network headroom. After replying to at least one NTP request and sending at least two RTP sync packets and about one second of silence, it sends an 880 Hz test tone for about 1.5 seconds at a peak of about −30 dBFS. The session closes after at least another second or so of silence following the last non-silent packet. The test exits if the receiver reports AirPlay mute or its clock fails to become ready in time. The test sets the digital signal amplitude and leaves the receiver and system volume settings as they are.

## Latency and diagnostics

The main window enables **Adjust automatically** by default. For a fixed buffer, clear the checkbox, enter a whole number from 15 to 400 ms, and select **Save buffer**. In `config.json`, `buffer_mode` records the mode and `buffer_ms` retains the manual value (60 ms by default). Older configurations default to automatic mode and retain their manual value. An active session uses the mode selected when it connected. Saved settings apply on the next connection or automatic reconnect. The window and tray show the current session’s network headroom.

The sender uses 44.1 kHz, 16-bit stereo PCM with 352 frames per encrypted RTP packet. It advertises 250 ms and follows the v1.2.3 model with a send offset of `max(0, 250 + 250 − receiver render overhead − network headroom)` ms. It assumes 70 ms of render overhead if the receiver omits it. Automatic buffering starts at 60 ms and adjusts headroom using round-trip times, late sends, and resend requests over the latest 120 seconds. It stays within 15 to 400 ms and follows the limits imposed by send timing. WASAPI capture buffering separately compensates for device clock drift. Audible latency also depends on the network and receiver.

The app saves data in `%LOCALAPPDATA%\HomePodCastRust`. The `diagnostics.log` file records timestamps, PIDs, devices, session stages, and counts for capture, NTP, UDP, and resends. It rotates at about 4 MiB and retains one previous file. After an unexpected termination, the next launch records the previous run marker. The log excludes audio samples, PINs, and pairing keys. Use the leading argument `--data-dir <path>` to isolate local data.

## Build from source

From the repository root, use the Windows x64 MSVC toolchain for Rust 1.92 or later, Visual Studio 2022 C++ Build Tools, and the Windows SDK.

```powershell
cargo build --release --locked --target x86_64-pc-windows-msvc
cargo test --locked --target x86_64-pc-windows-msvc
cargo clippy --locked --target x86_64-pc-windows-msvc --all-targets -- -D warnings
& .\build-release.ps1
```

Cargo writes `target\x86_64-pc-windows-msvc\release\homepod-cast-rust.exe`. The packaging script copies the executable, both README files, and licenses into `target\portable`. See [DEPENDENCY-LICENSES.txt](DEPENDENCY-LICENSES.txt) for dependency licenses.

This version supports IPv4, one HomePod, and the NTP-based real-time audio path. Receivers that require PTP, multiple speakers or stereo pairs, AirPlay 1, receiver volume control, and switching the Windows output device are outside this version’s scope. HomePod and AirPlay are trademarks of Apple.
