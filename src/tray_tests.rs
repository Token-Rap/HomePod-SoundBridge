use super::*;
use std::fs;
use std::net::{Ipv4Addr, Shutdown, TcpListener, UdpSocket};
use std::path::Path;
use std::ptr::null;
use std::sync::atomic::AtomicU32;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::w;

use crate::buffered_stream::serve_mock_type103_session;
use crate::control;
use crate::ptp::PtpPorts;
use crate::stream::mock::{mock_device, serve_cast, serve_cast_on};

pub(super) struct MenuCommands {
    pub tray: usize,
    pub check_update: u32,
    pub mark: u32,
    pub report: u32,
    pub quit: u32,
    pub mode_buffered: u32,
    pub mode_realtime: u32,
}

impl MenuCommands {
    fn post(&self, id: u32) -> Result<()> {
        ensure!(unsafe { PostMessageW(self.tray as HWND, WM_COMMAND, id as usize, 0) } != 0);
        Ok(())
    }
}

fn wait_for(description: &str, mut ready: impl FnMut() -> bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        ensure!(Instant::now() < deadline, "timed out: {description}");
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn has_text(window: HWND, needle: &str) -> bool {
    let mut child = null_mut();
    loop {
        child = unsafe { FindWindowExW(window, child, null(), null()) };
        if child.is_null() {
            return false;
        }
        let mut text = [0; 512];
        let count = unsafe { GetWindowTextW(child, text.as_mut_ptr(), 512) };
        if String::from_utf16_lossy(&text[..count as usize]).contains(needle) {
            return true;
        }
    }
}

fn click(window: HWND, label: windows_sys::core::PCWSTR) -> Result<()> {
    let button = unsafe { FindWindowExW(window, null_mut(), w!("Button"), label) };
    ensure!(!button.is_null(), "find window button");
    unsafe { SendMessageW(button, BM_CLICK, 0, 0) };
    Ok(())
}

fn save_buffer(window: HWND, text: &str) -> Result<()> {
    save_buffer_with_button(window, text, w!("保存缓冲"))
}

fn save_buffer_with_button(
    window: HWND,
    text: &str,
    button: windows_sys::core::PCWSTR,
) -> Result<()> {
    let edit = unsafe { FindWindowExW(window, null_mut(), w!("Edit"), null()) };
    ensure!(!edit.is_null(), "find buffer input");
    let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
    ensure!(
        unsafe { SetWindowTextW(edit, text.as_ptr()) } != 0,
        "enter buffer value"
    );
    click(window, button)
}

fn contains_cjk(text: &str) -> bool {
    text.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c))
}

fn collect_child_texts(window: HWND) -> Vec<String> {
    let mut texts = Vec::new();
    let mut child = null_mut();
    loop {
        child = unsafe { FindWindowExW(window, child, null(), null()) };
        if child.is_null() {
            break;
        }
        let mut text = [0; 512];
        let count = unsafe { GetWindowTextW(child, text.as_mut_ptr(), 512) };
        if count > 0 {
            texts.push(String::from_utf16_lossy(&text[..count as usize]));
        }
    }
    texts
}

fn noop_update_hooks() -> UpdateHooks {
    UpdateHooks {
        check: Arc::new(|current| {
            Ok(CheckOutcome::UpToDate {
                current: current.clone(),
                latest: Some(current.clone()),
            })
        }),
        download: Arc::new(|_, _, _| anyhow::bail!("unexpected download in noop hooks")),
        notify: Arc::new(|_, _, _, _| {}),
        open_url: Arc::new(|_| Ok(())),
        open_folder: Arc::new(|_| Ok(())),
    }
}

fn run_case(
    root: &Path,
    show: bool,
    scan: Scan,
    exit: TestExit,
    verify: impl FnOnce(HWND, &MenuCommands) -> Result<()>,
) -> Result<()> {
    run_case_with_options(
        root,
        show,
        scan,
        noop_update_hooks(),
        UiLocale::Zh,
        exit,
        verify,
    )
}

fn run_case_with_locale(
    root: &Path,
    show: bool,
    scan: Scan,
    locale: UiLocale,
    exit: TestExit,
    verify: impl FnOnce(HWND, &MenuCommands) -> Result<()>,
) -> Result<()> {
    run_case_with_options(root, show, scan, noop_update_hooks(), locale, exit, verify)
}

fn run_case_with_options(
    root: &Path,
    show: bool,
    scan: Scan,
    update_hooks: UpdateHooks,
    locale: UiLocale,
    exit: TestExit,
    verify: impl FnOnce(HWND, &MenuCommands) -> Result<()>,
) -> Result<()> {
    run_case_with_options_and_ptp(root, show, scan, update_hooks, locale, None, exit, verify)
}

#[allow(clippy::too_many_arguments)]
fn run_case_with_options_and_ptp(
    root: &Path,
    show: bool,
    scan: Scan,
    update_hooks: UpdateHooks,
    locale: UiLocale,
    ptp_ports: Option<PtpPorts>,
    exit: TestExit,
    verify: impl FnOnce(HWND, &MenuCommands) -> Result<()>,
) -> Result<()> {
    let app_root = root.to_owned();
    let (command_tx, command_rx) = mpsc::channel();
    let app = thread::spawn(move || -> Result<()> {
        let state = State::start(app_root, "tray-ui-test")?;
        let config = state.load_config()?;
        let result = run_with_scan(
            &state,
            config,
            show,
            scan,
            update_hooks,
            locale,
            Some(command_tx),
            ptp_ports,
        );
        let cleanup = state.finish(&result);
        result.and(cleanup)
    });
    let target_needle = locale.pick("当前目标", "Target:");
    let mut window = null_mut();
    wait_for("native main window created", || {
        window = null_mut();
        loop {
            window = unsafe {
                FindWindowExW(null_mut(), window, w!("HomePodCastRust.MainWindow"), null())
            };
            if window.is_null() {
                return false;
            }
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(window, &mut pid) };
            if pid == std::process::id() && has_text(window, target_needle) {
                return true;
            }
        }
    })?;
    let commands = command_rx.recv_timeout(Duration::from_secs(2))?;
    let result = verify(window, &commands);
    let thread = unsafe { GetWindowThreadProcessId(window, null_mut()) };
    if result.is_err() {
        unsafe { PostThreadMessageW(thread, WM_QUIT, 0, 0) };
    } else {
        match exit {
            TestExit::TrayMenu => {
                commands.post(commands.quit)?;
            }
            TestExit::SessionEnd => {
                const LOGOFF: isize = ENDSESSION_LOGOFF as isize;
                ensure!(unsafe { SendMessageW(window, WM_QUERYENDSESSION, 0, LOGOFF) } == 1);
                unsafe { SendMessageW(window, WM_ENDSESSION, 1, LOGOFF) };
            }
            TestExit::QuitMessage => {
                ensure!(unsafe { PostThreadMessageW(thread, WM_QUIT, 37, 0) } != 0);
            }
        }
    }
    wait_for("tray exits after requested shutdown", || app.is_finished())?;
    app.join().expect("tray thread panicked")?;
    result?;
    let log = fs::read_to_string(root.join("diagnostics.log"))?;
    let current = log.rsplit("START ").next().unwrap_or_default();
    let reason = match exit {
        TestExit::TrayMenu => {
            ensure!(current.contains("TRAY exit requested reason=tray_menu"));
            "tray_menu"
        }
        TestExit::SessionEnd => {
            ensure!(current.contains("SESSION query reason=WM_QUERYENDSESSION flags=0x80000000"));
            ensure!(current.contains("SESSION ending reason=WM_ENDSESSION flags=0x80000000"));
            "windows_session_end"
        }
        TestExit::QuitMessage => {
            ensure!(current.contains("message=WM_QUIT code=37"));
            "WM_QUIT"
        }
    };
    let mut after = current;
    for expected in [
        format!("TRAY loop exit reason={reason}"),
        format!("TRAY cleanup started reason={reason}"),
        format!("TRAY cleanup complete reason={reason}"),
        "EXIT clean run_id=".into(),
        "CLEANUP running marker removed".into(),
    ] {
        after = after
            .split_once(&expected)
            .with_context(|| format!("missing ordered log entry: {expected}"))?
            .1;
    }
    ensure!(
        !root.join("running.txt").exists(),
        "marker still present after clean exit"
    );
    for line in current.lines().filter(|line| {
        line.contains("WINDOW ")
            || line.contains("TRAY ")
            || line.contains("SESSION ")
            || line.contains("EXIT clean")
            || line.contains("running marker removed")
    }) {
        println!("{line}");
    }
    Ok(())
}

enum TestExit {
    TrayMenu,
    SessionEnd,
    QuitMessage,
}

fn verify_hidden_stream(audio: &UdpSocket) -> Result<()> {
    let mut packet = [0; 2048];
    audio.set_nonblocking(true)?;
    // Remove datagrams that may have arrived before the window hid.
    while audio.recv(&mut packet).is_ok() {}
    audio.set_nonblocking(false)?;
    audio.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut previous: Option<u16> = None;
    for _ in 0..48 {
        let size = audio
            .recv(&mut packet)
            .context("receive RTP after hiding window")?;
        ensure!(
            size > 12 && packet[0] == 0x80 && packet[1] & 0x7f == 96,
            "expected audio RTP"
        );
        let sequence = u16::from_be_bytes([packet[2], packet[3]]);
        if let Some(previous) = previous {
            ensure!(
                sequence == previous.wrapping_add(1),
                "RTP sequence discontinuity"
            );
        }
        previous = Some(sequence);
    }
    println!("48 consecutive audio RTP packets received after main window hid");
    Ok(())
}

#[test]
fn native_window_and_tray_follow_mock_receiver_and_persist_buffer() -> Result<()> {
    let root = std::env::temp_dir().join(format!("homepod-window-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root)?;
    let config_path = root.join("config.json");
    fs::write(
        &config_path,
        r#"{"target":"test","auto_connect":true,"reconnect":true,"buffer_ms":73}"#,
    )?;

    let first_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let second_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let first = mock_device(&first_listener)?;
    let second = mock_device(&second_listener)?;
    let (first_tx, first_event) = mpsc::channel();
    let (second_tx, second_event) = mpsc::channel();
    let (start_first, first_gate) = mpsc::channel();
    let (start_second, second_gate) = mpsc::channel();
    let first_server = thread::spawn(move || -> Result<()> {
        first_gate.recv_timeout(Duration::from_secs(12))?;
        serve_cast(first_listener, first_tx)
    });
    let second_server = thread::spawn(move || -> Result<()> {
        second_gate.recv_timeout(Duration::from_secs(20))?;
        serve_cast(second_listener, second_tx)
    });
    let attempts = AtomicU32::new(0);
    let scan = Arc::new(move || {
        Ok(vec![if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
            first.clone()
        } else {
            second.clone()
        }])
    });
    run_case(
        &root,
        false,
        scan,
        TestExit::QuitMessage,
        |window, commands| {
            ensure!(
                unsafe { IsWindowVisible(window) } == 0,
                "tray starts hidden"
            );
            ensure!(
                crate::window::show_existing(&root),
                "activate existing instance"
            );
            wait_for("window opens while auto-connect is in progress", || {
                (unsafe { IsWindowVisible(window) != 0 }) && has_text(window, "正在连接")
            })?;
            commands.post(commands.mark)?;
            wait_for("native tray records mark", || {
                diagnostics::read_records(&root).is_ok_and(|(records, _)| {
                    records
                        .iter()
                        .any(|record| matches!(record.detail, diagnostics::Detail::Mark))
                })
            })?;
            start_first.send(())?;
            let (event, audio) = first_event.recv_timeout(Duration::from_secs(5))?;
            wait_for("legacy settings start in automatic mode", || {
                has_text(window, "已连接")
                    && has_text(window, "Loopback receiver")
                    && has_text(window, "当前会话 · 自动缓冲")
            })?;

            let ctl = |args: &[&str]| -> Result<Value> {
                let reply = control::invoke(&root, Request::parse(args)?)
                    .with_context(|| format!("ctl {}", args.join(" ")))?;
                ensure!(reply["protocol"] == 1 && reply["ok"] == true);
                Ok(reply["data"].clone())
            };
            ensure!(ctl(&["devices"])?["devices"][0]["id"] == "test");
            ensure!(ctl(&["connect", "test"])?["accepted"] == true);
            ensure!(ctl(&["status"])?["connection"]["phase"] == "streaming");
            ensure!(ctl(&["status"])?["stream_mode"] == "realtime");
            ensure!(ctl(&["status"])?["connection"]["stream_mode"] == "realtime");
            ensure!(ctl(&["status"])?["connection"]["buffer_mode"] == "auto");
            ensure!(ctl(&["auto-connect", "off"])?["auto_connect"] == false);
            ensure!(ctl(&["auto-connect", "on"])?["auto_connect"] == true);
            ensure!(ctl(&["reconnect", "off"])?["reconnect"] == false);
            ensure!(ctl(&["reconnect", "on"])?["reconnect"] == true);
            ensure!(ctl(&["window", "hide"])?["window_visible"] == false);
            ensure!(unsafe { IsWindowVisible(window) } == 0);
            verify_hidden_stream(&audio)?;
            ensure!(ctl(&["window", "show"])?["window_visible"] == true);
            ensure!(unsafe { IsWindowVisible(window) } != 0);
            click(window, w!("启动时自动连接"))?;
            wait_for("window checkbox toggles auto_connect off", || {
                ctl(&["status"]).is_ok_and(|data| data["auto_connect"] == false)
            })?;
            click(window, w!("启动时自动连接"))?;
            wait_for("window checkbox toggles auto_connect on", || {
                ctl(&["status"]).is_ok_and(|data| data["auto_connect"] == true)
            })?;
            click(window, w!("断线自动重连"))?;
            wait_for("window checkbox toggles reconnect off", || {
                ctl(&["status"]).is_ok_and(|data| data["reconnect"] == false)
            })?;
            click(window, w!("断线自动重连"))?;
            wait_for("window checkbox toggles reconnect on", || {
                ctl(&["status"]).is_ok_and(|data| data["reconnect"] == true)
            })?;
            click(window, w!("标记断音"))?;
            wait_for("window mark button saves dropout marker", || {
                has_text(window, "已保存断音标记")
            })?;
            ensure!(ctl(&["buffer", "manual", "81"])?["manual_ms"] == 81);
            wait_for("CLI changes option shown by native window", || {
                has_text(window, "当前会话 · 自动缓冲")
                    && has_text(window, "下次连接使用手动缓冲 81 ms")
            })?;
            ensure!(ctl(&["status"])?["connection"]["buffer_mode"] == "auto");
            ensure!(ctl(&["buffer", "auto"])?["manual_ms"] == 81);
            // Restore the legacy value before testing the original native save paths.
            ctl(&["buffer", "manual", "73"])?;
            ctl(&["buffer", "auto"])?;
            click(window, w!("自动调整"))?;
            click(window, w!("保存缓冲"))?;
            wait_for("old manual value retained", || {
                has_text(window, "下次连接使用手动缓冲 73 ms")
            })?;
            click(window, w!("自动调整"))?;
            click(window, w!("保存缓冲"))?;
            wait_for("auto setting retains manual value", || {
                has_text(window, "下次连接使用自动缓冲")
            })?;
            let saved: Config = serde_json::from_slice(&fs::read(&config_path)?)?;
            ensure!(saved.buffer_mode == BufferMode::Auto && saved.buffer_ms == 73);
            ensure!(saved.language == crate::locale::Language::System);
            let before_invalid = fs::read(&config_path)?;
            click(window, w!("自动调整"))?;
            for invalid in ["", "14", "401"] {
                save_buffer(window, invalid)?;
                wait_for("invalid buffer is rejected", || {
                    has_text(window, "请输入 15–400 ms")
                })?;
                ensure!(
                    fs::read(&config_path)? == before_invalid,
                    "invalid buffer wrote config"
                );
            }
            for value in [400, 15, 195] {
                save_buffer(window, &value.to_string())?;
                wait_for("buffer saved for next connection", || {
                    has_text(window, "当前会话 · 自动缓冲")
                        && has_text(window, &format!("下次连接使用手动缓冲 {value} ms"))
                })?;
                let saved: Config = serde_json::from_slice(&fs::read(&config_path)?)?;
                ensure!(
                    saved.buffer_mode == BufferMode::Manual
                        && saved.buffer_ms == value
                        && saved.auto_connect
                        && saved.reconnect
                        && saved.target.as_deref() == Some("test"),
                    "buffer save changed other settings"
                );
            }
            ensure!(unsafe { PostMessageW(window, WM_SYSCOMMAND, SC_CLOSE as usize, 0) } != 0);
            wait_for("close hides window", || unsafe {
                IsWindowVisible(window) == 0
            })?;
            verify_hidden_stream(&audio)?;
            let log = fs::read_to_string(root.join("diagnostics.log"))?;
            ensure!(
                log.contains("WINDOW hidden reason=WM_CLOSE") && !log.contains("TRAY loop exit")
            );
            ensure!(
                root.join("running.txt").is_file(),
                "running marker disappeared while hidden"
            );
            ensure!(
                crate::window::show_existing(&root),
                "reopen existing window"
            );
            wait_for("reopened window remains connected in auto mode", || {
                (unsafe { IsWindowVisible(window) != 0 })
                    && has_text(window, "已连接")
                    && has_text(window, "当前会话 · 自动缓冲")
            })?;

            start_second.send(())?;
            event.shutdown(Shutdown::Both)?;
            wait_for("automatic reconnect delay is visible", || {
                has_text(window, "等待重连")
            })?;
            // Keep the second receiver's event channel open until the user disconnects.
            let (_event, _audio) = second_event.recv_timeout(Duration::from_secs(6))?;
            wait_for("reconnected with saved buffer", || {
                has_text(window, "已连接") && has_text(window, "当前会话 · 手动缓冲 195 ms")
            })?;
            ensure!(ctl(&["status"])?["connection"]["effective_buffer_ms"] == 195);
            ensure!(ctl(&["mark"])?["marked_at_ms"].as_u64().is_some());
            ensure!(ctl(&["open-summary"])?["opened"] == true);
            commands.post(commands.report)?;
            wait_for("native tray generates readable summary", || {
                fs::read_to_string(root.join(diagnostics::REPORT_FILE)).is_ok_and(|report| {
                    report.contains("用户断音标记")
                        && report.contains("计划重连")
                        && report.contains("传输中断")
                })
            })?;
            click(window, w!("自动调整"))?;
            click(window, w!("保存缓冲"))?;
            wait_for("saving auto leaves manual session running", || {
                has_text(window, "当前会话 · 手动缓冲 195 ms")
                    && has_text(window, "下次连接使用自动缓冲")
            })?;
            thread::sleep(Duration::from_millis(1_200));
            ensure!(has_text(window, "当前会话 · 手动缓冲 195 ms"));
            let language = unsafe { FindWindowExW(window, null_mut(), w!("ComboBox"), null()) };
            ensure!(!language.is_null(), "find language selector");
            let select_language = |index| -> Result<()> {
                let id = unsafe { GetDlgCtrlID(language) } as usize;
                let command = id | ((CBN_SELCHANGE as usize) << 16);
                unsafe {
                    ensure!(SendMessageW(language, CB_SETCURSEL, index, 0) == index as isize);
                    ensure!(PostMessageW(window, WM_COMMAND, command, language as isize) != 0);
                }
                Ok(())
            };
            select_language(1)?;
            wait_for("English takes effect during playback", || {
                has_text(window, "Connected · Streaming audio") && has_text(window, "Language")
            })?;
            let saved: Config = serde_json::from_slice(&fs::read(&config_path)?)?;
            ensure!(saved.language == crate::locale::Language::English);
            ensure!(saved.target.as_deref() == Some("test") && saved.buffer_ms == 195);
            ensure!(ctl(&["status"])?["connection"]["effective_buffer_ms"] == 195);
            select_language(2)?;
            wait_for("Simplified Chinese takes effect during playback", || {
                has_text(window, "已连接") && has_text(window, "语言")
            })?;
            let saved: Config = serde_json::from_slice(&fs::read(&config_path)?)?;
            ensure!(saved.language == crate::locale::Language::SimplifiedChinese);
            let disconnect =
                unsafe { FindWindowExW(window, null_mut(), w!("Button"), w!("断开")) };
            ensure!(!disconnect.is_null());
            ensure!(unsafe { GetWindowLongW(disconnect, GWL_STYLE) } as u32 & WS_DISABLED == 0);
            // Deliver the native button notification without depending on desktop focus.
            let id = unsafe { GetDlgCtrlID(disconnect) } as usize;
            ensure!(unsafe { PostMessageW(window, WM_COMMAND, id, disconnect as isize) } != 0);
            wait_for("disconnect returns to idle", || has_text(window, "已断开"))?;
            ensure!(ctl(&["status"])?["connection"]["phase"] == "disconnected");
            ensure!(ctl(&["disconnect"])?["phase"] == "disconnected");
            let mode_reply = ctl(&["mode", "buffered"])?;
            ensure!(mode_reply["stream_mode"] == "buffered" && mode_reply["reconnecting"] == false);
            wait_for("CLI mode buffered reflected while idle", || {
                has_text(window, "TCP 2s 缓冲模式")
                    && has_text(window, "下次连接使用稳连模式 (2s 缓冲 · TCP)")
            })?;
            ensure!(ctl(&["status"])?["connection"]["phase"] == "disconnected");
            click(window, w!("低延迟模式 (实时)"))?;
            wait_for(
                "window button switches stream mode back to realtime while idle",
                || {
                    ctl(&["status"]).is_ok_and(|data| {
                        data["stream_mode"] == "realtime"
                            && data["connection"]["phase"] == "disconnected"
                    }) && has_text(window, "手动范围 15–400 ms")
                },
            )?;
            click(window, w!("自动调整"))?;
            click(window, w!("保存缓冲"))?;
            wait_for("manual value retained across both directions", || {
                has_text(window, "下次连接使用手动缓冲 195 ms")
            })?;
            let log = fs::read_to_string(root.join("diagnostics.log"))?;
            ensure!(
                log.matches("network buffer=60 ms").count() == 1
                    && log.matches("network buffer=195 ms").count() == 1,
                "expected two scheduler starts at 60 and 195 ms"
            );
            Ok(())
        },
    )?;
    first_server.join().expect("first mock panicked")?;
    second_server.join().expect("second mock panicked")?;

    let mut config: Config = serde_json::from_slice(&fs::read(&config_path)?)?;
    config.reconnect = false;
    fs::write(&config_path, serde_json::to_vec(&config)?)?;
    run_case(
        &root,
        true,
        Arc::new(|| Ok(Vec::new())),
        TestExit::SessionEnd,
        |window, _| {
            ensure!(
                unsafe { IsWindowVisible(window) } != 0,
                "manual launch opens window"
            );
            wait_for("unavailable target and reloaded buffer shown", || {
                has_text(window, "连接失败")
                    && has_text(window, "未发现已选择的 HomePod")
                    && has_text(window, "195 ms")
            })?;
            unsafe { SendMessageW(window, WM_ENDSESSION, 0, 0) };
            let log = fs::read_to_string(root.join("diagnostics.log"))?;
            ensure!(log.contains("SESSION cancelled reason=WM_ENDSESSION flags=0x00000000"));
            ensure!(
                unsafe { IsWindowVisible(window) } != 0,
                "cancelled session hid the window"
            );
            Ok(())
        },
    )?;
    config.auto_connect = false;
    fs::write(&config_path, serde_json::to_vec(&config)?)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let next_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let device = mock_device(&listener)?;
    let next_device = mock_device(&next_listener)?;
    let (sockets_tx, sockets_rx) = mpsc::channel();
    let (next_tx, next_rx) = mpsc::channel();
    let server = thread::spawn(move || serve_cast(listener, sockets_tx));
    let next_server = thread::spawn(move || serve_cast(next_listener, next_tx));
    let before = fs::read_to_string(root.join("diagnostics.log"))?.len();
    let scans = AtomicU32::new(0);
    run_case(
        &root,
        false,
        Arc::new(move || {
            let receiver = if scans.fetch_add(1, Ordering::Relaxed) == 0 {
                &device
            } else {
                &next_device
            };
            Ok(vec![receiver.clone()])
        }),
        TestExit::TrayMenu,
        |window, _| {
            let ctl = |args: &[&str]| {
                control::invoke(&root, Request::parse(args)?)
                    .with_context(|| format!("ctl {}", args.join(" ")))
            };
            wait_for("CLI sees initial scan complete", || {
                ctl(&["devices"]).is_ok_and(|reply| reply["data"]["scanning"] == false)
            })?;
            ensure!(ctl(&["connect", "test"])?["data"]["accepted"] == true);
            let (_event, audio) = sockets_rx.recv_timeout(Duration::from_secs(6))?;
            wait_for("CLI connection reaches native window", || {
                has_text(window, "已连接")
            })?;
            verify_hidden_stream(&audio)?;
            ensure!(ctl(&["refresh"])?["data"]["scanning"] == true);
            wait_for("CLI refresh completes", || {
                ctl(&["devices"]).is_ok_and(|reply| {
                    reply["data"]["scanning"] == false && reply["data"]["last_result"] == "complete"
                })
            })?;
            ensure!(ctl(&["reconnect", "now"])?["data"]["accepted"] == true);
            let (_next_event, next_audio) = next_rx.recv_timeout(Duration::from_secs(6))?;
            wait_for("CLI reconnect returns to streaming", || {
                ctl(&["status"])
                    .is_ok_and(|reply| reply["data"]["connection"]["phase"] == "streaming")
            })?;
            verify_hidden_stream(&next_audio)?;
            Ok(())
        },
    )?;
    server.join().expect("first control mock panicked")?;
    next_server.join().expect("second control mock panicked")?;
    let log = fs::read_to_string(root.join("diagnostics.log"))?;
    let quit_log = &log[before..];
    let (_, cleanup) = quit_log
        .split_once("TRAY cleanup started reason=tray_menu stream_worker=true")
        .context("expected active stream at tray exit")?;
    let (_, teardown) = cleanup
        .split_once("AirPlay TEARDOWN accepted")
        .context("expected receiver to accept teardown during tray cleanup")?;
    ensure!(teardown.contains("TRAY cleanup complete reason=tray_menu"));
    println!("Active loopback receiver acknowledged TEARDOWN during tray cleanup");

    // Verify end-to-end update notification push, deduplication, banner UI, verified download, and ctl commands.
    let notified = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let opened_urls = Arc::new(Mutex::new(Vec::<String>::new()));
    let opened_folders = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let mock_release = ReleaseInfo {
        version: SemVer::parse("9.9.9")?,
        tag: "v9.9.9".into(),
        title: "HomePod SoundBridge v9.9.9".into(),
        html_url: "https://github.com/Token-Rap/HomePod-SoundBridge/releases/tag/v9.9.9".into(),
        published_at: Some("2026-12-17T08:00:00Z".into()),
        assets: Some(update::ReleaseAssets {
            zip_name: update::EXPECTED_ZIP_ASSET.into(),
            zip_url: "https://github.com/Token-Rap/HomePod-SoundBridge/releases/download/v9.9.9/HomePod-SoundBridge-windows-x64.zip".into(),
            zip_size: 4096,
            sha256_url: "https://github.com/Token-Rap/HomePod-SoundBridge/releases/download/v9.9.9/HomePod-SoundBridge-windows-x64.zip.sha256".into(),
        }),
    };
    let check_release = mock_release.clone();
    let notified_hook = notified.clone();
    let url_hook = opened_urls.clone();
    let folder_hook = opened_folders.clone();
    let mock_hooks = UpdateHooks {
        check: Arc::new(move |_| Ok(CheckOutcome::UpdateAvailable(check_release.clone()))),
        download: Arc::new(|data_root, release, _cancel| {
            let dir = data_root.join("updates").join(&release.tag);
            fs::create_dir_all(&dir)?;
            let zip = dir.join(update::EXPECTED_ZIP_ASSET);
            fs::write(&zip, b"mock verified zip archive")?;
            let hash = update::verify_sha256_bytes(
                b"mock verified zip archive",
                &hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
                    b"mock verified zip archive",
                )),
            )?;
            Ok(VerifiedDownload {
                version: release.version.clone(),
                zip_path: zip,
                sha256: hash,
            })
        }),
        notify: Arc::new(move |_, _, title, body| {
            notified_hook
                .lock()
                .unwrap()
                .push((title.to_string(), body.to_string()));
        }),
        open_url: Arc::new(move |url| {
            url_hook.lock().unwrap().push(url.to_string());
            Ok(())
        }),
        open_folder: Arc::new(move |path| {
            folder_hook.lock().unwrap().push(path.to_path_buf());
            Ok(())
        }),
    };
    run_case_with_options(
        &root,
        true,
        Arc::new(|| Ok(Vec::new())),
        mock_hooks,
        UiLocale::Zh,
        TestExit::TrayMenu,
        |window, commands| {
            let ctl = |args: &[&str]| -> Result<Value> {
                let reply = control::invoke(&root, Request::parse(args)?)
                    .with_context(|| format!("ctl {}", args.join(" ")))?;
                ensure!(reply["protocol"] == 1 && reply["ok"] == true);
                Ok(reply["data"].clone())
            };
            ensure!(ctl(&["status"])?["update"]["enabled"] == true);
            ensure!(ctl(&["update-check", "off"])?["update_check"] == false);
            ensure!(ctl(&["update-check", "on"])?["update_check"] == true);

            // Trigger check via tray menu command.
            commands.post(commands.check_update)?;
            wait_for("update banner shows v9.9.9", || {
                has_text(window, "发现新版本 · v9.9.9")
                    && ctl(&["status"]).is_ok_and(|s| {
                        s["update"]["status"] == "available"
                            && s["update"]["latest_version"] == "9.9.9"
                    })
            })?;
            ensure!(
                notified.lock().unwrap().len() == 1,
                "expected exactly one tray balloon notification for v9.9.9"
            );
            let persisted: Config = serde_json::from_slice(&fs::read(&config_path)?)?;
            ensure!(persisted.last_notified_version.as_deref() == Some("9.9.9"));

            // Re-checking via ctl must NOT spam a duplicate balloon notification.
            let _ = ctl(&["check-update"])?;
            wait_for("second update check settles", || {
                ctl(&["status"]).is_ok_and(|s| s["update"]["checking"] == false)
            })?;
            ensure!(
                notified.lock().unwrap().len() == 1,
                "duplicate balloon notification was sent for already-notified version"
            );

            // Click Open Release button on banner.
            click(window, w!("查看发布页"))?;
            wait_for("open release URL invoked", || {
                opened_urls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|u| u.ends_with("/releases/tag/v9.9.9"))
            })?;

            // Click Download Update button on banner.
            click(window, w!("下载并更新"))?;
            wait_for("verified update downloaded and folder opened", || {
                has_text(window, "v9.9.9 已校验就绪")
                    && ctl(&["status"]).is_ok_and(|s| s["update"]["status"] == "downloaded")
                    && !opened_folders.lock().unwrap().is_empty()
            })?;
            Ok(())
        },
    )?;
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
#[ignore = "captures privacy-safe UI screenshots when SOUNDBRIDGE_CAPTURE_DIR is set"]
fn capture_privacy_safe_readme_screenshots() -> Result<()> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, GetDC, HDC, ReleaseDC, SelectObject,
    };

    #[link(name = "user32")]
    unsafe extern "system" {
        fn PrintWindow(hwnd: HWND, hdc: HDC, flags: u32) -> i32;
    }

    fn save_window_bmp(hwnd: HWND, path: &Path) -> Result<()> {
        let mut rect = RECT::default();
        ensure!(
            unsafe { GetWindowRect(hwnd, &mut rect) } != 0,
            "query window rect"
        );
        let mut frame = rect;
        let _ = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS as u32,
                (&raw mut frame).cast(),
                size_of::<RECT>() as u32,
            )
        };
        let full_w = (rect.right - rect.left).max(1);
        let full_h = (rect.bottom - rect.top).max(1);
        let screen_dc = unsafe { GetDC(null_mut()) };
        ensure!(!screen_dc.is_null(), "acquire screen DC");
        let mem_dc = unsafe { CreateCompatibleDC(screen_dc) };
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: full_w,
                biHeight: -full_h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = null_mut();
        let dib =
            unsafe { CreateDIBSection(mem_dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
        ensure!(!dib.is_null() && !bits.is_null(), "allocate capture DIB");
        let old = unsafe { SelectObject(mem_dc, dib) };
        let ok = unsafe { PrintWindow(hwnd, mem_dc, 2) } != 0;
        let pixel_bytes = (full_w as usize) * (full_h as usize) * 4;
        let full_pixels =
            unsafe { std::slice::from_raw_parts(bits.cast::<u8>(), pixel_bytes) }.to_vec();
        unsafe {
            SelectObject(mem_dc, old);
            DeleteObject(dib);
            DeleteDC(mem_dc);
            ReleaseDC(null_mut(), screen_dc);
        }
        ensure!(ok, "PrintWindow failed");

        // Crop to the crisp visible DWM frame bounds (strips invisible Win11 resize gutters).
        let crop_x = (frame.left - rect.left).clamp(0, full_w - 1);
        let crop_y = (frame.top - rect.top).clamp(0, full_h - 1);
        let width = (frame.right - frame.left).clamp(1, full_w - crop_x);
        let height = (frame.bottom - frame.top).clamp(1, full_h - crop_y);
        let mut pixels = Vec::with_capacity((width as usize) * (height as usize) * 4);
        for row in crop_y..(crop_y + height) {
            let start = ((row * full_w + crop_x) as usize) * 4;
            let end = start + (width as usize) * 4;
            pixels.extend_from_slice(&full_pixels[start..end]);
        }

        // Write standard 32-bit top-down BMP (negative height in BITMAPINFOHEADER).
        let file_size = (14 + 40 + pixels.len()) as u32;
        let mut bmp = Vec::with_capacity(file_size as usize);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&file_size.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&width.to_le_bytes());
        bmp.extend_from_slice(&(-height).to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&32u16.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&(pixels.len() as u32).to_le_bytes());
        bmp.extend_from_slice(&0i32.to_le_bytes());
        bmp.extend_from_slice(&0i32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&pixels);
        fs::write(path, bmp)?;
        Ok(())
    }

    let out_dir = PathBuf::from(
        std::env::var("SOUNDBRIDGE_CAPTURE_DIR")
            .context("set SOUNDBRIDGE_CAPTURE_DIR to capture UI screenshots")?,
    );
    fs::create_dir_all(&out_dir)?;

    let root = std::env::temp_dir().join(format!("soundbridge-capture-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root)?;
    fs::write(
        root.join("config.json"),
        r#"{"target":"demo-living-room","auto_connect":true,"reconnect":true,"buffer_mode":"auto","buffer_ms":80}"#,
    )?;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let addr = listener.local_addr()?;
    let (sock_tx, sock_rx) = mpsc::channel();
    let server = thread::spawn(move || serve_cast(listener, sock_tx));

    let demo_devices = vec![
        Device {
            name: "Living Room HomePod".into(),
            id: "demo-living-room".into(),
            address: addr,
            model: "AudioAccessory6,1".into(),
            flags: 4,
            features: 1 << 43,
            access: None,
            password: false,
        },
        Device {
            name: "Studio HomePod mini".into(),
            id: "demo-studio-mini".into(),
            address: addr,
            model: "AudioAccessory5,1".into(),
            flags: 4,
            features: 1 << 43,
            access: None,
            password: false,
        },
        Device {
            name: "Bedroom HomePod".into(),
            id: "demo-bedroom".into(),
            address: addr,
            model: "AudioAccessory1,1".into(),
            flags: 4,
            features: 1 << 43,
            access: None,
            password: false,
        },
    ];

    run_case_with_locale(
        &root,
        true,
        Arc::new(move || Ok(demo_devices.clone())),
        UiLocale::En,
        TestExit::TrayMenu,
        |window, _| {
            let (_event, _audio) = sock_rx.recv_timeout(Duration::from_secs(6))?;
            wait_for("demo streaming window ready", || {
                (unsafe { IsWindowVisible(window) != 0 })
                    && has_text(window, "Connected · Streaming audio")
                    && has_text(window, "Living Room HomePod")
                    && has_text(window, "Current session · Auto buffer")
            })?;
            for text in collect_child_texts(window) {
                ensure!(
                    !contains_cjk(&text),
                    "unexpected CJK text in English UI: {text}"
                );
            }
            thread::sleep(Duration::from_millis(350));
            save_window_bmp(window, &out_dir.join("raw-streaming.bmp"))?;

            // Disconnect and show Ready / Manual buffer configuration state.
            let disconnect =
                unsafe { FindWindowExW(window, null_mut(), w!("Button"), w!("Disconnect")) };
            ensure!(!disconnect.is_null());
            let id = unsafe { GetDlgCtrlID(disconnect) } as usize;
            ensure!(unsafe { PostMessageW(window, WM_COMMAND, id, disconnect as isize) } != 0);
            wait_for("demo window disconnected", || {
                has_text(window, "Disconnected")
            })?;
            click(window, w!("Auto buffer"))?;
            save_buffer_with_button(window, "80", w!("Save Buffer"))?;
            wait_for("demo manual buffer saved", || {
                has_text(window, "Saved. Takes effect on next connection.")
            })?;
            for text in collect_child_texts(window) {
                ensure!(
                    !contains_cjk(&text),
                    "unexpected CJK text in English UI: {text}"
                );
            }
            thread::sleep(Duration::from_millis(300));
            save_window_bmp(window, &out_dir.join("raw-ready.bmp"))?;
            Ok(())
        },
    )?;
    server.join().expect("demo mock receiver panicked")?;
    let _ = fs::remove_dir_all(root);
    Ok(())
}

#[test]
fn english_locale_labels_have_no_cjk_characters() {
    assert_eq!(UiLocale::parse("en"), UiLocale::En);
    assert_eq!(UiLocale::parse("en-US"), UiLocale::En);
    assert_eq!(UiLocale::parse("EN_GB"), UiLocale::En);
    assert_eq!(UiLocale::parse("english"), UiLocale::En);
    assert_eq!(UiLocale::parse("zh"), UiLocale::Zh);
    assert_eq!(UiLocale::parse("zh-CN"), UiLocale::Zh);
    assert_eq!(UiLocale::parse(""), UiLocale::Zh);

    let auto_cfg = Config {
        stream_mode: StreamMode::Realtime,
        buffer_mode: BufferMode::Auto,
        buffer_ms: 80,
        ..Config::default()
    };
    let manual_cfg = Config {
        stream_mode: StreamMode::Realtime,
        buffer_mode: BufferMode::Manual,
        buffer_ms: 80,
        ..Config::default()
    };
    let buffered_cfg = Config {
        stream_mode: StreamMode::Buffered,
        buffer_mode: BufferMode::Auto,
        buffer_ms: 80,
        ..Config::default()
    };
    let states = [
        Connection::Disconnected,
        Connection::Connecting(StreamMode::Realtime, BufferMode::Auto, 60),
        Connection::Connecting(StreamMode::Realtime, BufferMode::Manual, 80),
        Connection::Connecting(StreamMode::Buffered, BufferMode::Auto, 60),
        Connection::Connected {
            stream_mode: StreamMode::Realtime,
            mode: BufferMode::Auto,
            buffer_ms: 60,
            name: "Living Room HomePod".into(),
        },
        Connection::Connected {
            stream_mode: StreamMode::Realtime,
            mode: BufferMode::Manual,
            buffer_ms: 90,
            name: "Living Room HomePod".into(),
        },
        Connection::Connected {
            stream_mode: StreamMode::Buffered,
            mode: BufferMode::Auto,
            buffer_ms: state::BUFFERED_TARGET_MS,
            name: "Living Room HomePod".into(),
        },
        Connection::Retry("Connection lost, retrying in 2 s".into()),
        Connection::Disconnecting,
        Connection::Failed("Saved HomePod was not found.".into()),
    ];
    assert!(!contains_cjk(&crate::window::header_subtitle(UiLocale::En)));
    assert_eq!(
        crate::window::header_subtitle(UiLocale::En),
        format!(
            "Windows System Audio · AirPlay 2 · v{}",
            env!("CARGO_PKG_VERSION")
        )
    );
    assert_eq!(
        crate::window::header_subtitle(UiLocale::Zh),
        format!(
            "Windows 系统音频 · AirPlay 2 · v{}",
            env!("CARGO_PKG_VERSION")
        )
    );
    assert_eq!(Connection::Disconnected.header_pill(UiLocale::En), "Ready");
    assert_eq!(Connection::Disconnected.header_pill(UiLocale::Zh), "待机");

    for state in &states {
        assert!(!contains_cjk(state.label(UiLocale::En)));
        assert!(!contains_cjk(&state.header_pill(UiLocale::En)));
        assert!(!contains_cjk(
            &state.buffer_summary(&auto_cfg, UiLocale::En)
        ));
        assert!(!contains_cjk(
            &state.buffer_summary(&manual_cfg, UiLocale::En)
        ));
        assert!(!contains_cjk(
            &state.buffer_summary(&buffered_cfg, UiLocale::En)
        ));
    }
    for model in [
        "AudioAccessory1,1",
        "AudioAccessory1,2",
        "AudioAccessory5,1",
        "AudioAccessory6,1",
        "AudioAccessory9,1",
        "OtherModel",
    ] {
        assert!(!contains_cjk(&friendly_model(model, UiLocale::En)));
    }

    let now = Instant::now();
    let current = SemVer::parse("0.2.0").unwrap();
    let release = ReleaseInfo {
        version: SemVer::parse("0.2.1").unwrap(),
        tag: "v0.2.1".into(),
        title: "HomePod SoundBridge v0.2.1".into(),
        html_url: "https://github.com/Token-Rap/HomePod-SoundBridge/releases/tag/v0.2.1".into(),
        published_at: None,
        assets: Some(update::ReleaseAssets {
            zip_name: update::EXPECTED_ZIP_ASSET.into(),
            zip_url: "https://github.com/Token-Rap/HomePod-SoundBridge/releases/download/v0.2.1/HomePod-SoundBridge-windows-x64.zip".into(),
            zip_size: 1024,
            sha256_url: "https://github.com/Token-Rap/HomePod-SoundBridge/releases/download/v0.2.1/HomePod-SoundBridge-windows-x64.zip.sha256".into(),
        }),
    };
    let (balloon_title, balloon_body) = update_balloon_copy(&release, &current, UiLocale::En);
    assert!(!contains_cjk(&balloon_title));
    assert!(!contains_cjk(&balloon_body));

    let mut tracker = UpdateTracker::new(current.clone(), true, None, now);
    let check_english_ui = |tracker: &UpdateTracker| {
        let (menu_label, _) = update_menu_state(tracker, UiLocale::En);
        assert!(!contains_cjk(&menu_label));
        if let Some(banner) = update_banner_copy(tracker, UiLocale::En) {
            assert!(!contains_cjk(&banner.title));
            assert!(!contains_cjk(&banner.detail));
            assert!(!contains_cjk(&banner.secondary_label));
            if let Some(primary) = &banner.primary_label {
                assert!(!contains_cjk(primary));
            }
        }
    };
    check_english_ui(&tracker);
    tracker.begin_check(true, now);
    check_english_ui(&tracker);
    tracker.apply_check_result(
        Ok(CheckOutcome::UpToDate {
            current: current.clone(),
            latest: Some(current.clone()),
        }),
        100,
        now,
    );
    check_english_ui(&tracker);
    tracker.begin_check(true, now);
    tracker.apply_check_result(Ok(CheckOutcome::UpdateAvailable(release.clone())), 200, now);
    check_english_ui(&tracker);
    let _ = tracker.begin_download();
    check_english_ui(&tracker);
    tracker.apply_download_result(Err(anyhow::anyhow!("checksum mismatch")));
    check_english_ui(&tracker);
    let _ = tracker.begin_download();
    tracker.apply_download_result(Ok(VerifiedDownload {
        version: release.version,
        zip_path: PathBuf::from(r"C:\Temp\HomePod-SoundBridge-windows-x64.zip"),
        sha256: "a".repeat(64),
    }));
    check_english_ui(&tracker);
}

#[test]
fn persist_then_apply_reducer_rolls_back_readonly_config_and_handles_rapid_switches() -> Result<()>
{
    let dev_a = Device {
        name: "Living Room".into(),
        id: "AA:BB:CC:DD:EE:01".into(),
        address: std::net::SocketAddr::from(([127, 0, 0, 1], 7000)),
        model: "AudioAccessory5,1".into(),
        flags: 4,
        features: 1 << 43,
        access: None,
        password: false,
    };
    let dev_b = Device {
        name: "Bedroom".into(),
        id: "AA:BB:CC:DD:EE:02".into(),
        address: std::net::SocketAddr::from(([127, 0, 0, 1], 7001)),
        model: "AudioAccessory5,1".into(),
        flags: 4,
        features: 1 << 43,
        access: None,
        password: false,
    };

    let mut config = Config {
        target: Some(dev_a.id.clone()),
        auto_connect: true,
        reconnect: true,
        ..Config::default()
    };
    let mut auto_pending = true;
    let mut pending: Option<PendingConnect> = None;

    // 1. Read-only / failing save must NOT mutate target, auto_pending, or pending (and never stop active job).
    let err = reduce_select_target(
        &mut config,
        &mut auto_pending,
        &mut pending,
        true,
        &dev_b,
        false,
        |_| anyhow::bail!("config.json is read-only"),
    );
    assert!(err.is_err());
    assert_eq!(config.target.as_deref(), Some(dev_a.id.as_str()));
    assert!(auto_pending);
    assert!(pending.is_none());

    // 2. Failing toggle rolls back without mutating config or auto_pending.
    assert!(
        reduce_toggle_auto_connect(&mut config, &mut auto_pending, false, |_| {
            anyhow::bail!("read-only")
        })
        .is_err()
    );
    assert!(config.auto_connect);
    assert!(auto_pending);

    // 3. Disabling auto_connect persists first and cancels auto_pending consistently.
    assert!(reduce_toggle_auto_connect(
        &mut config,
        &mut auto_pending,
        false,
        |_| Ok(())
    )?);
    assert!(!config.auto_connect);
    assert!(!auto_pending);

    // 4. Same-target double click while active is idempotent (AlreadyActive).
    assert_eq!(
        reduce_select_target(
            &mut config,
            &mut auto_pending,
            &mut pending,
            true,
            &dev_a,
            false,
            |_| Ok(()),
        )?,
        TargetTransition::AlreadyActive
    );

    // 5. Rapid A -> B switch persists target B and schedules pending switch.
    assert_eq!(
        reduce_select_target(
            &mut config,
            &mut auto_pending,
            &mut pending,
            true,
            &dev_b,
            false,
            |_| Ok(()),
        )?,
        TargetTransition::Switch
    );
    assert_eq!(config.target.as_deref(), Some(dev_b.id.as_str()));
    assert!(matches!(
        pending.as_ref(),
        Some(PendingConnect::Device(d)) if d.id == dev_b.id
    ));
    Ok(())
}

#[test]
fn update_check_error_never_leaves_tracker_stuck_in_checking() -> Result<()> {
    let now = Instant::now();
    let mut tracker = UpdateTracker::new(SemVer::parse("0.2.3")?, true, None, now);
    assert!(tracker.begin_check(true, now));
    assert!(tracker.is_checking());
    // Simulating spawn failure immediately applies Error so tracker never stays stuck in Checking.
    tracker.apply_check_result(
        Err(anyhow::anyhow!("failed to spawn update check thread")),
        diagnostics::utc_ms(),
        now,
    );
    assert!(!tracker.is_checking());
    assert_eq!(tracker.snapshot()["status"], "error");
    assert!(tracker.begin_check(true, now + Duration::from_secs(1)));
    Ok(())
}

#[test]
fn stream_mode_reducer_and_snapshot_cover_buffered_and_realtime() -> Result<()> {
    let mut config = Config::default();
    assert_eq!(config.stream_mode, StreamMode::Realtime);

    // Failed persist must not mutate config.
    assert!(
        reduce_set_stream_mode(&mut config, StreamMode::Buffered, |_| {
            anyhow::bail!("read-only")
        })
        .is_err()
    );
    assert_eq!(config.stream_mode, StreamMode::Realtime);

    // Switching to Buffered persists and returns true; repeating is idempotent (false).
    assert!(reduce_set_stream_mode(
        &mut config,
        StreamMode::Buffered,
        |_| Ok(())
    )?);
    assert_eq!(config.stream_mode, StreamMode::Buffered);
    assert!(!reduce_set_stream_mode(
        &mut config,
        StreamMode::Buffered,
        |_| Ok(())
    )?);

    let buffered_conn = Connection::Connected {
        stream_mode: StreamMode::Buffered,
        mode: BufferMode::Auto,
        buffer_ms: state::BUFFERED_TARGET_MS,
        name: "Living Room HomePod".into(),
    };
    let snap = buffered_conn.snapshot();
    assert_eq!(snap["phase"], "streaming");
    assert_eq!(snap["stream_mode"], "buffered");
    assert!(snap["buffer_mode"].is_null());
    assert_eq!(snap["effective_buffer_ms"], state::BUFFERED_TARGET_MS);
    assert_eq!(buffered_conn.header_pill(UiLocale::En), "Buffered · 2s");
    assert_eq!(buffered_conn.header_pill(UiLocale::Zh), "稳连缓冲 · 2s");

    let realtime_conn = Connection::Connected {
        stream_mode: StreamMode::Realtime,
        mode: BufferMode::Manual,
        buffer_ms: 80,
        name: "Living Room HomePod".into(),
    };
    let rt_snap = realtime_conn.snapshot();
    assert_eq!(rt_snap["phase"], "streaming");
    assert_eq!(rt_snap["stream_mode"], "realtime");
    assert_eq!(rt_snap["buffer_mode"], "manual");
    assert_eq!(rt_snap["effective_buffer_ms"], 80);

    // Verify mode-switch reducer triggers reconnect ONLY when active and never when idle or disconnecting.
    let dev = Device {
        name: "Living Room".into(),
        id: "AA:BB:CC:DD:EE:01".into(),
        address: std::net::SocketAddr::from(([127, 0, 0, 1], 7000)),
        model: "AudioAccessory5,1".into(),
        flags: 4,
        features: (1 << 43) | (1 << 48) | (1 << 40),
        access: None,
        password: false,
    };
    let mut cfg = Config {
        target: Some(dev.id.clone()),
        stream_mode: StreamMode::Realtime,
        ..Config::default()
    };
    let mut pending: Option<PendingConnect> = None;

    // 1. Failing persist must leave config & pending untouched.
    assert!(
        reduce_switch_stream_mode(
            &mut cfg,
            &mut pending,
            true,
            false,
            Some(&dev),
            StreamMode::Buffered,
            |_| anyhow::bail!("read-only"),
        )
        .is_err()
    );
    assert_eq!(cfg.stream_mode, StreamMode::Realtime);
    assert!(pending.is_none());

    // 2. Switching while idle saves only without starting a connection.
    assert_eq!(
        reduce_switch_stream_mode(
            &mut cfg,
            &mut pending,
            false,
            false,
            Some(&dev),
            StreamMode::Buffered,
            |_| Ok(()),
        )?,
        StreamModeTransition::SavedOnly
    );
    assert_eq!(cfg.stream_mode, StreamMode::Buffered);
    assert!(pending.is_none());

    // 3. Re-selecting the same mode is a no-op.
    assert_eq!(
        reduce_switch_stream_mode(
            &mut cfg,
            &mut pending,
            true,
            false,
            Some(&dev),
            StreamMode::Buffered,
            |_| Ok(()),
        )?,
        StreamModeTransition::Unchanged
    );
    assert!(pending.is_none());

    // 4. Switching while actively streaming queues an immediate reconnect to the active device.
    assert_eq!(
        reduce_switch_stream_mode(
            &mut cfg,
            &mut pending,
            true,
            false,
            Some(&dev),
            StreamMode::Realtime,
            |_| Ok(()),
        )?,
        StreamModeTransition::Reconnect
    );
    assert_eq!(cfg.stream_mode, StreamMode::Realtime);
    assert!(matches!(
        pending.as_ref(),
        Some(PendingConnect::Device(d)) if d.id == dev.id
    ));

    // 5. Rapid toggle while a reconnect is already pending updates config and keeps pending intact.
    assert_eq!(
        reduce_switch_stream_mode(
            &mut cfg,
            &mut pending,
            false,
            false,
            Some(&dev),
            StreamMode::Buffered,
            |_| Ok(()),
        )?,
        StreamModeTransition::UpdatePending
    );
    assert_eq!(cfg.stream_mode, StreamMode::Buffered);
    assert!(matches!(
        pending.as_ref(),
        Some(PendingConnect::Device(d)) if d.id == dev.id
    ));

    // 6. Active job whose target is temporarily absent from rooms falls back to RescanTarget.
    pending = None;
    assert_eq!(
        reduce_switch_stream_mode(
            &mut cfg,
            &mut pending,
            true,
            false,
            None,
            StreamMode::Realtime,
            |_| Ok(()),
        )?,
        StreamModeTransition::Reconnect
    );
    assert!(matches!(pending, Some(PendingConnect::RescanTarget)));

    // 7. Switching after a Disconnect request in the same tick saves only and does not override disconnect.
    pending = None;
    assert_eq!(
        reduce_switch_stream_mode(
            &mut cfg,
            &mut pending,
            true,
            true,
            Some(&dev),
            StreamMode::Buffered,
            |_| Ok(()),
        )?,
        StreamModeTransition::SavedOnly
    );
    assert_eq!(cfg.stream_mode, StreamMode::Buffered);
    assert!(pending.is_none());
    Ok(())
}

#[test]
fn switching_stream_mode_while_connected_reconnects_immediately() -> Result<()> {
    let root = std::env::temp_dir().join(format!("homepod-mode-switch-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root)?;
    let config_path = root.join("config.json");
    fs::write(
        &config_path,
        r#"{"target":"test","auto_connect":true,"reconnect":true,"stream_mode":"realtime"}"#,
    )?;

    let rtsp_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let mut device = mock_device(&rtsp_listener)?;
    device.features = (1_u64 << 43) | (1_u64 << 48) | (1_u64 << 40);

    // Ephemeral loopback gPTP sockets so the test never collides with UDP 319/320.
    let receiver_ptp_event = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    let receiver_ptp_general = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    let ptp_ports = PtpPorts {
        local_event: 0,
        local_general: 0,
        peer_event: receiver_ptp_event.local_addr()?.port(),
        peer_general: receiver_ptp_general.local_addr()?.port(),
    };

    let (rt1_tx, rt1_rx) = mpsc::channel();
    let (buf1_tx, buf1_rx) = mpsc::channel();
    let (rt2_tx, rt2_rx) = mpsc::channel();
    let (buf2_tx, buf2_rx) = mpsc::channel();

    let server = thread::spawn(move || -> Result<()> {
        // Session 1: initial Realtime (Type 96 UDP)
        serve_cast_on(&rtsp_listener, rt1_tx)?;
        // Session 2: window button switched to Buffered (Type 103 TCP)
        let frames_1 =
            serve_mock_type103_session(&rtsp_listener, &receiver_ptp_event, &receiver_ptp_general)?;
        buf1_tx.send(frames_1)?;
        // Session 3: tray menu switched back to Realtime (Type 96 UDP)
        serve_cast_on(&rtsp_listener, rt2_tx)?;
        // Session 4: CLI `ctl mode buffered` switched to Buffered (Type 103 TCP)
        let frames_2 =
            serve_mock_type103_session(&rtsp_listener, &receiver_ptp_event, &receiver_ptp_general)?;
        buf2_tx.send(frames_2)?;
        Ok(())
    });

    let scan_device = device.clone();
    run_case_with_options_and_ptp(
        &root,
        true,
        Arc::new(move || Ok(vec![scan_device.clone()])),
        noop_update_hooks(),
        UiLocale::Zh,
        Some(ptp_ports),
        TestExit::TrayMenu,
        |window, commands| {
            let ctl = |args: &[&str]| -> Result<Value> {
                let reply = control::invoke(&root, Request::parse(args)?)
                    .with_context(|| format!("ctl {}", args.join(" ")))?;
                ensure!(reply["protocol"] == 1 && reply["ok"] == true);
                Ok(reply["data"].clone())
            };

            // 1. Wait for initial Realtime (Type 96) session.
            let (_ev1, _aud1) = rt1_rx.recv_timeout(Duration::from_secs(6))?;
            wait_for("initial realtime session active", || {
                ctl(&["status"]).is_ok_and(|s| {
                    s["connection"]["phase"] == "streaming"
                        && s["connection"]["stream_mode"] == "realtime"
                }) && has_text(window, "当前会话 · 自动缓冲")
            })?;

            // 2. Click Stable Mode (2s Buffer) in the main window -> must reconnect immediately into Type 103.
            click(window, w!("稳连模式 (2s 缓冲)"))?;
            wait_for(
                "window switch immediately reconnects in buffered mode",
                || {
                    ctl(&["status"]).is_ok_and(|s| {
                        s["stream_mode"] == "buffered"
                            && s["connection"]["phase"] == "streaming"
                            && s["connection"]["stream_mode"] == "buffered"
                            && s["connection"]["effective_buffer_ms"] == state::BUFFERED_TARGET_MS
                    }) && has_text(window, "当前会话 · 稳连模式 (2s 缓冲 · TCP)")
                },
            )?;
            thread::sleep(Duration::from_millis(120));

            // 3. Switch back to Low-Latency Mode (Realtime) from the tray menu -> must tear down Type 103 and reconnect Type 96.
            commands.post(commands.mode_realtime)?;
            let frames_1 = buf1_rx.recv_timeout(Duration::from_secs(6))?;
            ensure!(
                frames_1 > 0,
                "expected encrypted Type 103 frames before tray mode switch"
            );
            let (_ev2, aud2) = rt2_rx.recv_timeout(Duration::from_secs(6))?;
            wait_for(
                "tray switch immediately reconnects in realtime mode",
                || {
                    ctl(&["status"]).is_ok_and(|s| {
                        s["stream_mode"] == "realtime"
                            && s["connection"]["phase"] == "streaming"
                            && s["connection"]["stream_mode"] == "realtime"
                    }) && has_text(window, "当前会话 · 自动缓冲")
                },
            )?;
            verify_hidden_stream(&aud2)?;

            // 4. Switch via `ctl mode buffered` while active -> must report reconnecting=true and enter Type 103.
            let cli_reply = ctl(&["mode", "buffered"])?;
            ensure!(
                cli_reply["stream_mode"] == "buffered" && cli_reply["reconnecting"] == true,
                "expected ctl mode buffered while active to trigger reconnect: {cli_reply}"
            );
            wait_for(
                "ctl mode buffered immediately reconnects in buffered mode",
                || {
                    ctl(&["status"]).is_ok_and(|s| {
                        s["stream_mode"] == "buffered"
                            && s["connection"]["phase"] == "streaming"
                            && s["connection"]["stream_mode"] == "buffered"
                    })
                },
            )?;
            thread::sleep(Duration::from_millis(120));

            // 5. Disconnect and verify mode switches while idle persist WITHOUT auto-connecting.
            let _ = ctl(&["disconnect"])?;
            let frames_2 = buf2_rx.recv_timeout(Duration::from_secs(6))?;
            ensure!(
                frames_2 > 0,
                "expected encrypted Type 103 frames before disconnect"
            );
            wait_for("disconnected before idle mode switches", || {
                ctl(&["status"]).is_ok_and(|s| s["connection"]["phase"] == "disconnected")
            })?;
            click(window, w!("低延迟模式 (实时)"))?;
            wait_for(
                "idle window switch persists realtime without connecting",
                || {
                    ctl(&["status"]).is_ok_and(|s| {
                        s["stream_mode"] == "realtime" && s["connection"]["phase"] == "disconnected"
                    })
                },
            )?;
            commands.post(commands.mode_buffered)?;
            wait_for(
                "idle tray switch persists buffered without connecting",
                || {
                    ctl(&["status"]).is_ok_and(|s| {
                        s["stream_mode"] == "buffered" && s["connection"]["phase"] == "disconnected"
                    })
                },
            )?;
            let persisted: Config = serde_json::from_slice(&fs::read(&config_path)?)?;
            ensure!(persisted.stream_mode == StreamMode::Buffered);
            Ok(())
        },
    )?;

    server.join().expect("dual-mode mock receiver panicked")?;
    let _ = fs::remove_dir_all(root);
    Ok(())
}
