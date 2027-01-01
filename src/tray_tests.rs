use super::*;
use std::fs;
use std::net::{Ipv4Addr, Shutdown, TcpListener};
use std::path::Path;
use std::ptr::null;
use std::sync::atomic::AtomicU32;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::w;

use crate::stream::mock::{mock_device, serve_cast};

static NATIVE_UI: Mutex<()> = Mutex::new(());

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
    let edit = unsafe { FindWindowExW(window, null_mut(), w!("Edit"), null()) };
    ensure!(!edit.is_null(), "find buffer input");
    let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
    ensure!(
        unsafe { SetWindowTextW(edit, text.as_ptr()) } != 0,
        "enter buffer value"
    );
    click(window, w!("保存缓冲"))
}

fn run_case_with_locale(
    root: &Path,
    show: bool,
    scan: Scan,
    detect: impl Fn() -> Locale + Send + 'static,
    verify: impl FnOnce(HWND) -> Result<()>,
) -> Result<()> {
    let _ui = NATIVE_UI.lock().unwrap_or_else(|error| error.into_inner());
    let root = root.to_owned();
    let app = thread::spawn(move || -> Result<()> {
        let state = State::start(root, "tray-ui-test")?;
        let config = state.load_config()?;
        let result = run_with_scan(&state, config, show, scan, &mut Locale::default(), detect);
        state.finish(&result);
        result
    });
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
            if pid == std::process::id()
                && (has_text(window, "当前目标") || has_text(window, "Current target"))
            {
                return true;
            }
        }
    })?;
    let result = verify(window);
    let thread = unsafe { GetWindowThreadProcessId(window, null_mut()) };
    unsafe { PostThreadMessageW(thread, WM_QUIT, 0, 0) };
    app.join().expect("tray thread panicked")?;
    result
}

fn run_case(
    root: &Path,
    show: bool,
    scan: Scan,
    verify: impl FnOnce(HWND) -> Result<()>,
) -> Result<()> {
    run_case_with_locale(root, show, scan, || Locale::Chinese, verify)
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
    run_case(&root, false, scan, |window| {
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
        start_first.send(())?;
        let event = first_event.recv_timeout(Duration::from_secs(5))?;
        wait_for("legacy settings start in automatic mode", || {
            has_text(window, "已连接")
                && has_text(window, "Loopback receiver")
                && has_text(window, "当前会话 · 自动缓冲")
        })?;
        choose_language(window, 1)?;
        wait_for("active session status updates in English", || {
            has_text(window, "Connected · Sending audio")
                && has_text(window, "Loopback receiver")
                && has_text(window, "Current session · automatic buffer")
        })?;
        choose_language(window, 0)?;
        wait_for("active session status returns to Chinese", || {
            has_text(window, "已连接") && has_text(window, "当前会话 · 自动缓冲")
        })?;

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
        unsafe { PostMessageW(window, WM_CLOSE, 0, 0) };
        wait_for("close hides window", || unsafe {
            IsWindowVisible(window) == 0
        })?;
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
        let _event = second_event.recv_timeout(Duration::from_secs(6))?;
        wait_for("reconnected with saved buffer", || {
            has_text(window, "已连接") && has_text(window, "当前会话 · 手动缓冲 195 ms")
        })?;
        click(window, w!("自动调整"))?;
        click(window, w!("保存缓冲"))?;
        wait_for("saving auto leaves manual session running", || {
            has_text(window, "当前会话 · 手动缓冲 195 ms")
                && has_text(window, "下次连接使用自动缓冲")
        })?;
        thread::sleep(Duration::from_millis(1_200));
        ensure!(has_text(window, "当前会话 · 手动缓冲 195 ms"));
        click(window, w!("断开"))?;
        wait_for("disconnect returns to idle", || has_text(window, "已断开"))?;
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
    })?;
    first_server.join().expect("first mock panicked")?;
    second_server.join().expect("second mock panicked")?;

    let mut config: Config = serde_json::from_slice(&fs::read(&config_path)?)?;
    config.reconnect = false;
    fs::write(&config_path, serde_json::to_vec(&config)?)?;
    run_case(&root, true, Arc::new(|| Ok(Vec::new())), |window| {
        ensure!(
            unsafe { IsWindowVisible(window) } != 0,
            "manual launch opens window"
        );
        wait_for("unavailable target and reloaded buffer shown", || {
            has_text(window, "连接失败")
                && has_text(window, "未发现已选择的 HomePod")
                && has_text(window, "195 ms")
        })
    })?;
    fs::remove_dir_all(root)?;
    Ok(())
}

fn choose_language(window: HWND, index: usize) -> Result<()> {
    let combo = unsafe { FindWindowExW(window, null_mut(), w!("ComboBox"), null()) };
    ensure!(!combo.is_null(), "find language selector");
    ensure!(
        unsafe { SendMessageW(combo, CB_SETCURSEL, index, 0) } == index as isize,
        "select language"
    );
    let id = unsafe { GetDlgCtrlID(combo) } as usize;
    let command = ((CBN_SELENDOK as usize) << 16) | id;
    unsafe { SendMessageW(window, WM_COMMAND, command, combo as isize) };
    Ok(())
}

#[test]
fn native_language_selector_updates_and_persists_the_preference() -> Result<()> {
    use crate::locale::Language;

    let root = std::env::temp_dir().join(format!("homepod-language-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root)?;
    let path = root.join("config.json");
    let legacy = r#"{"target":"saved-device","reconnect":false,"buffer_mode":"manual","buffer_ms":75,"sender_id":"78c4575c-e4e3-4e67-a784-1029301e1648"}"#;
    fs::write(&path, legacy)?;
    let scan: Scan = Arc::new(|| Ok(Vec::new()));
    let expect_preference = |expected| -> Result<()> {
        let saved: Config = serde_json::from_slice(&fs::read(&path)?)?;
        ensure!(saved.language == expected);
        ensure!(
            saved.target.as_deref() == Some("saved-device")
                && !saved.auto_connect
                && !saved.reconnect
                && saved.buffer_mode == BufferMode::Manual
                && saved.buffer_ms == 75
                && saved.sender_id.to_string() == "78c4575c-e4e3-4e67-a784-1029301e1648",
            "language save changed existing settings"
        );
        Ok(())
    };
    run_case_with_locale(
        &root,
        true,
        scan.clone(),
        || Locale::Chinese,
        |window| {
            ensure!(fs::read_to_string(&path)? == legacy);
            expect_preference(Language::System)?;
            ensure!(has_text(window, "当前目标  saved-device"));
            choose_language(window, 1)?;
            wait_for("English preference refreshed immediately", || {
                has_text(window, "Current target  saved-device")
                    && has_text(window, "Network buffer")
                    && has_text(window, "No HomePods found")
                    && has_text(window, "Next connection: manual buffer 75 ms")
            })?;
            expect_preference(Language::English)
        },
    )?;
    let detected = Arc::new(AtomicBool::new(true));
    let system = detected.clone();
    run_case_with_locale(
        &root,
        true,
        scan.clone(),
        move || {
            if system.load(Ordering::Relaxed) {
                Locale::Chinese
            } else {
                Locale::English
            }
        },
        |window| {
            ensure!(has_text(window, "Current target"));
            choose_language(window, 0)?;
            wait_for("follow Windows detects Chinese again", || {
                has_text(window, "当前目标") && has_text(window, "下次连接使用手动缓冲 75 ms")
            })?;
            expect_preference(Language::System)?;
            detected.store(false, Ordering::Relaxed);
            choose_language(window, 1)?;
            wait_for("explicit English is active", || {
                has_text(window, "Current target")
            })?;
            choose_language(window, 0)?;
            wait_for(
                "reselecting follow Windows detects the changed language",
                || expect_preference(Language::System).is_ok(),
            )?;
            ensure!(has_text(window, "Current target"));
            choose_language(window, 2)?;
            wait_for("explicit Chinese overrides English", || {
                has_text(window, "当前目标")
            })?;
            expect_preference(Language::SimplifiedChinese)
        },
    )?;
    run_case_with_locale(
        &root,
        true,
        scan,
        || Locale::English,
        |window| {
            ensure!(has_text(window, "当前目标  saved-device"));
            expect_preference(Language::SimplifiedChinese)
        },
    )?;
    fs::remove_dir_all(root)?;
    Ok(())
}
