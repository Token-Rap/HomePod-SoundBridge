# HomePod SoundBridge

English · [简体中文](README.zh-CN.md) · [Project website](https://token-rap.github.io/HomePod-SoundBridge/)

**Stream Windows system audio directly to a HomePod over AirPlay 2 — built in Rust as a lightweight native Windows desktop & tray app.**

<p align="center">
  <img src="docs/images/hero-showcase.png" alt="HomePod SoundBridge Windows Desktop App Showcase" width="100%" />
</p>

HomePod SoundBridge captures audio from the default Windows playback device via WASAPI loopback and streams it to a single HomePod on the same local network over AirPlay 2. Choose between **Stable Mode (AirPlay 2 Buffered Audio, Type 103 over TCP with ~2 s headroom)** for maximum dropout immunity on busy Wi-Fi, or **Low-Latency Mode (AirPlay 2 Realtime Audio, Type 96 over UDP with `15–400 ms` adaptive/manual buffering)** for tighter audio-video lip-sync. Windows continues playing through its default audio device, and the app runs cleanly in the notification area with a modern native desktop control window and a scriptable local control CLI.

> **Requirements:** Windows 10 version 2004 or newer (Windows 10 / Windows 11, x64) and an IPv4 HomePod on the same local network.

---

## Highlights

- **Native Desktop & Tray UI** — Clean Windows 10/11 interface showing live streaming state, active transport mode and buffer, discovered HomePods (`HomePod`, `HomePod mini`, `HomePod (2nd gen)`), one-click mode/refresh/connect/disconnect controls, and synced tray menus.
- **Dual-Mode AirPlay 2 Streaming (`Buffered` Type 103 + `Realtime` Type 96)** — Switch seamlessly between **Stable Mode (2s Buffer)** using AirPlay 2 Buffered Audio (stream type `103` over TCP, lossless 16-bit/44.1 kHz ALAC, gPTP clock sync, ~2 s receiver buffer headroom) and **Low-Latency Mode (Realtime)** using AirPlay 2 Realtime Audio (stream type `96` over UDP, NTP timing, adaptive `60 ms` start or manual `15–400 ms` buffer).
- **Resilient Connection Lifecycle** — Optional **Auto-connect on launch**, independent **Auto-reconnect on drop** with `2–30 s` backoff, and pre-playback idle checks so active HomePod playback is respected.
- **Privacy-First Local Dropout Diagnostics** — Mark an audio glitch directly from the main window, tray menu, or CLI and inspect a local timing/retransmission summary. All diagnostics stay on your PC; audio samples and PINs are never recorded.
- **Privacy-First Update Notifications** — Background checks against official GitHub Releases over HTTPS (no telemetry or identifiers), native Windows tray notification, an in-window update banner, tray menu triggers, and SHA-256 verified downloads without silent auto-install.
- **Agent-Ready Local CLI (`ctl`)** — Deterministic JSON IPC over user- and session-scoped Windows named pipes for PowerShell automation and AI agent skills.

## Desktop Interface

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/images/ui-streaming.png" alt="HomePod SoundBridge actively streaming to Living Room HomePod with adaptive 60 ms buffer" width="100%" />
      <br />
      <sub><strong>Active Streaming</strong> — Live status badge, discovered HomePod list, adaptive 60 ms session buffer, and quick diagnostics toolbar.</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/images/ui-ready-manual-buffer.png" alt="HomePod SoundBridge ready state with manual 80 ms buffer saved" width="100%" />
      <br />
      <sub><strong>Ready &amp; Manual Buffer</strong> — Switch between automatic and manual latency (15–400 ms) with instant validation and next-session preview.</sub>
    </td>
  </tr>
</table>

---

## Quick Start

1. **Download** the Windows x64 package (`HomePod-SoundBridge-windows-x64.zip`) and its `.sha256` checksum from [GitHub Releases](https://github.com/Token-Rap/HomePod-SoundBridge/releases).
   Verify integrity in PowerShell:
   ```powershell
   Get-FileHash -Algorithm SHA256 .\HomePod-SoundBridge-windows-x64.zip
   ```
2. **Extract and launch `HomePodSoundBridge.exe`**. The main window opens and scans the local network for HomePod receivers automatically.
3. **Connect to a HomePod**:
   - Select a HomePod in the **Discovered Devices** list and click **Connect** (or double-click a device row), or pick a receiver from the notification-area tray menu (**Connect to HomePod**).
   - Closing the main window hides HomePod SoundBridge to the system tray without interrupting audio. Use **Open Main Window** to reopen it, **Disconnect** to stop streaming, or **Quit** to exit cleanly.

### Startup, Streaming Mode & Buffer Behavior

- Pass the `tray` argument (`.\HomePodSoundBridge.exe tray`) to launch directly in the notification area with the window hidden.
- Use the **Language** menu at the bottom of the window to switch the window and tray immediately between **System**, **English**, and **简体中文**. The choice is saved in `config.json` and restored at launch. Existing profiles start with **System**, which uses Simplified Chinese when it is your primary Windows display language and English otherwise. The legacy `SOUNDBRIDGE_LANG=en` launch override still applies when **System** is selected. CLI output keeps its existing format and language.
- Toggle **Auto-connect on launch** and **Auto-reconnect on drop** (enabled by default with 2–30 s backoff) from either the main window or the tray menu. HomePod SoundBridge checks whether the receiver already reports an active session before opening audio.
- Choose between **Stable Mode (2s Buffer)** and **Low-Latency Mode (Realtime)** from the main window, the tray menu (**Streaming Mode**), or `ctl mode buffered` / `ctl mode realtime`:
  - **Stable Mode (2s Buffer):** Uses AirPlay 2 Buffered Audio (Type 103 over TCP with lossless 44.1 kHz / 16-bit ALAC and IEEE 802.1AS gPTP timing on UDP 319/320) to maintain ~2 seconds of receiver buffer headroom for smooth music playback over spiky Wi-Fi. Manual and automatic UDP buffer settings do not apply in this mode.
  - **Low-Latency Mode (Realtime):** Uses AirPlay 2 Realtime Audio (Type 96 over UDP with NTP timing). Choose **Auto buffer** (automatic buffering, starting at `60 ms`) or enter a manual value between `15` and `400 ms` and click **Save Buffer**.
- Streaming mode changes are persisted to `config.json` and automatically reconnect an active session so the new mode takes effect immediately (while idle changes apply on the next connection). Low-Latency UDP buffer changes are persisted and apply on the next connection attempt while keeping your current session active; switching back to automatic preserves your previous manual value.

### Update Notifications & Safe Downloads

- HomePod SoundBridge checks `https://api.github.com/repos/Token-Rap/HomePod-SoundBridge/releases/latest` over HTTPS shortly after launch and every 6 hours in the background, without blocking audio streaming or the UI. Only stable releases newer than the installed version (via SemVer comparison, ignoring drafts and prereleases) trigger a notification, and each version is pushed at most once across restarts.
- When a newer version is available, HomePod SoundBridge pushes a native Windows tray notification, updates the tray menu item (**Update Available vX.Y.Z**), and displays an update banner in the main window with **Download Update** and **Open Release** actions.
- Clicking **Download Update** fetches the Windows x64 ZIP and its `.sha256` manifest over HTTPS from trusted GitHub hosts, verifies the SHA-256 digest before finalizing the file under `%LOCALAPPDATA%\HomePodCastRust\updates\`, and opens the folder so you can quit and replace the binary manually. HomePod SoundBridge never silently replaces the running executable, and if checksum verification fails or release assets are unavailable, it falls back cleanly to the GitHub Release page.
- Toggle automatic checks anytime via **Auto-check for updates** in the tray menu or `ctl update-check on` / `ctl update-check off`, or run an on-demand check via **Check for Updates**, `ctl check-update`, or standalone `.\HomePodSoundBridge.exe check-update`.

---

## Agent Skills & CLI Control (`ctl`)

HomePod SoundBridge exposes a structured, local-only JSON control protocol via `HomePodSoundBridge.exe ctl ...` over a Windows named pipe restricted to the current Windows user and desktop session. This makes it straightforward to integrate with **PowerShell automation** or **local AI agent skills** (for example, letting an agent inspect connection health, switch rooms, tune buffer latency, or capture dropout markers without fragile GUI clicks).

Run commands from the extracted folder. Pipe output to `Out-String` in PowerShell to wait for and capture stdout cleanly. Successful commands return a single JSON object (`protocol`, `ok`, `data`); errors write to stderr with a nonzero exit code.

```powershell
$app = '.\HomePodSoundBridge.exe'
& $app ctl status | Out-String
& $app ctl refresh | Out-String
& $app ctl devices | Out-String
& $app ctl connect '<receiver ID>' | Out-String
& $app ctl mode buffered | Out-String
& $app ctl mode realtime | Out-String
& $app ctl buffer manual 90 | Out-String
& $app ctl disconnect | Out-String
```

| Command after `HomePodSoundBridge.exe` | Action |
| --- | --- |
| `ctl status` | Read connection phase, saved receiver and toggles, saved and active `stream_mode`, effective buffer, window visibility, discovery state, and latest update status. |
| `ctl devices`, `ctl refresh` | Read the discovered receiver list or start a fresh scan. Wait for `scanning` to become `false` and inspect `last_result`. |
| `ctl connect <receiver>`, `ctl disconnect` | Start or stop the tray stream using a receiver ID or an exact unique display name. |
| `ctl mode buffered`, `ctl mode realtime` | Switch between **Stable Mode (2s Buffer, Type 103 TCP)** and **Low-Latency Mode (Realtime, Type 96 UDP)**; automatically reconnects immediately when streaming. |
| `ctl buffer auto`, `ctl buffer manual <ms>` | Save the next Low-Latency connection's UDP buffer mode (`15..400` ms). Switching to automatic retains the manual value. |
| `ctl reconnect on`, `ctl reconnect off`, `ctl reconnect now` | Toggle automatic retry or request an immediate reconnect to the saved receiver currently visible in discovery. |
| `ctl auto-connect on`, `ctl auto-connect off` | Save whether the next tray launch automatically connects. |
| `ctl check-update`, `ctl update-check on`, `ctl update-check off` | Trigger an asynchronous GitHub Releases update check or toggle automatic background update checks. |
| `ctl window show`, `ctl window hide` | Show or hide the desktop control window. |
| `ctl mark`, `ctl open-summary`, `ctl open-logs` | Save a dropout marker, open the diagnostic summary, or open the local diagnostics directory. |
| `ctl quit` | Request clean teardown and wait for the tray process to exit. |
| `ctl --help`, `--help`, `--version` | Print CLI help or installed version. |

### Agent Integration Tips

- **Isolated profiles:** Pass a leading `--data-dir <directory>` on both the tray process and `ctl` commands to isolate config, pairing, and logs per profile.
- **Asynchronous transitions:** `ctl connect` and `ctl disconnect` return once accepted while the session transition runs. Poll `ctl status` until `connection.phase` reaches `streaming` or `disconnected`.
- **Audible confirmation:** `streaming` confirms Windows accepted audio packets from the sender; verify audible room playback separately when needed. On timeout, query `ctl status` before retrying.

---

## Receiver Checks & Pairing

- `discover` performs a standalone mDNS discovery scan and prints available AirPlay receivers.
- `inspect <receiver>` reads reported AirPlay session flags, software versions, and initial volume without starting playback.
- `pair <receiver>` completes PIN pairing when a receiver requires it. Exit the tray using that profile first, run `pair` in an interactive terminal, and enter the receiver's PIN in the no-echo prompt. Credentials are encrypted with Windows DPAPI for the current user account.
- `capture-check` opens WASAPI loopback for 3 seconds and reports captured frame counts. `stream <receiver>` runs a foreground stream until `Ctrl+C`. Exit the tray using that profile before running either command.
- `quiet-test <receiver> --idle-confirmed` sends a brief low-amplitude verification tone. Use only when someone onsite confirms the receiver is idle and agrees to the test.

### Current Scope

HomePod SoundBridge targets a single IPv4 HomePod over AirPlay 2 (Buffered Type 103 TCP with gPTP timing, or Realtime Type 96 UDP with NTP timing) and controls the Windows sender side. Stereo pairs, multi-room sync groups, AirPlay 1, remote receiver volume control, Windows default output switching, shared device passwords, and Apple account access are outside the current scope.

---

## Dropout Diagnostics

If you hear an audio glitch or dropout:

1. Click **Mark Dropout** in the main window, choose **Mark Recent Dropout** in the tray menu, or run `ctl mark`.
2. Wait roughly 30 seconds so the post-event window is captured, then click **Summary**, choose **View Dropout Summary**, or run `.\HomePodSoundBridge.exe diagnose`.
3. Filter by time window with `diagnose --last <minutes>` or `diagnose --from-ms <start> --to-ms <end>` (UTC Unix milliseconds).

HomePod SoundBridge maintains a lightweight rolling window in memory and retains short local segments around user marks and detected anomalies. Summaries break down captured frames, packet scheduling jitter, retransmission counts, gaps, and adaptive buffer changes. Diagnostics remain strictly local; audio samples and PINs are excluded.

---

## Build from Source

Requires Windows x64, Rust `1.98.1` (`x86_64-pc-windows-msvc`), Visual Studio 2022 C++ Build Tools, and a Windows SDK.

```powershell
./build-release.ps1 -Verify
```

The build script verifies `rustfmt`, strict `clippy`, and the test suite against locked dependencies (`Cargo.lock`), builds the statically linked Windows x64 binary, and outputs `target/homepod-soundbridge-dist/HomePod-SoundBridge-windows-x64.zip` together with its `.sha256` checksum matching Windows CI. Native window and audio loopback integration tests require an interactive Windows desktop session with an active playback endpoint.

---

## License

HomePod SoundBridge is released under the [MIT License](LICENSE). Release packages include [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) and generated Cargo dependency notices. HomePod and AirPlay are trademarks of Apple Inc.
