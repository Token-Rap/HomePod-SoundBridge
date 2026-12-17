use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::ptr::null_mut;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tray_icon::{
    Icon, TrayIconBuilder,
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu},
};
use windows_sys::Win32::System::SystemInformation::{GetSystemDirectoryW, GetWindowsDirectoryW};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MB_ICONERROR, MB_OK, MSG, MessageBoxW, PM_REMOVE, PeekMessageW,
    SetProcessDPIAware, TranslateMessage, WM_QUIT,
};

use crate::control::{Request, Server};
use crate::diagnostics::{self, Phase, Trace};
use crate::discovery::{self, Device};
use crate::state::{self, BufferMode, Config, Log, State};
use crate::stream::{self, Authorization, Busy, Source, StreamEvent};
use crate::window::{Action, DeviceRow, MainWindow, StatusTone, ViewState, brand_icon_rgba};

#[cfg(test)]
#[path = "tray_tests.rs"]
mod tests;

type Scan = Arc<dyn Fn() -> Result<Vec<Device>> + Send + Sync>;

enum Connection {
    Disconnected,
    Connecting(BufferMode, u32),
    Connected {
        mode: BufferMode,
        buffer_ms: u32,
        name: String,
    },
    Retry(String),
    Disconnecting,
    Failed(String),
}

impl Connection {
    fn label(&self) -> &str {
        match self {
            Self::Disconnected => "已断开",
            Self::Connecting(..) => "正在连接…",
            Self::Connected { .. } => "已连接 · 正在发送音频",
            Self::Retry(_) => "等待重连",
            Self::Disconnecting => "正在断开…",
            Self::Failed(_) => "连接失败",
        }
    }

    fn snapshot(&self) -> Value {
        let (phase, mode, effective_ms) = match self {
            Self::Disconnected => ("disconnected", None, None),
            Self::Connecting(mode, _) => ("connecting", Some(*mode), None),
            Self::Connected {
                mode, buffer_ms, ..
            } => ("streaming", Some(*mode), Some(*buffer_ms)),
            Self::Retry(_) => ("retry_wait", None, None),
            Self::Disconnecting => ("disconnecting", None, None),
            Self::Failed(_) => ("failed", None, None),
        };
        json!({ "phase": phase, "buffer_mode": mode, "effective_buffer_ms": effective_ms })
    }

    fn detail(&self) -> &str {
        match self {
            Self::Retry(error) | Self::Failed(error) => error,
            _ => "",
        }
    }

    fn tone(&self) -> StatusTone {
        match self {
            Self::Disconnected | Self::Disconnecting => StatusTone::Idle,
            Self::Connecting(..) => StatusTone::Connecting,
            Self::Connected { .. } => StatusTone::Connected,
            Self::Retry(_) => StatusTone::Retry,
            Self::Failed(_) => StatusTone::Failed,
        }
    }

    fn header_pill(&self) -> String {
        match self {
            Self::Connected { buffer_ms, .. } => format!("实时传输 · {buffer_ms} ms"),
            Self::Connecting(..) => "正在连接".into(),
            Self::Retry(_) => "等待重连".into(),
            Self::Disconnecting => "正在断开".into(),
            Self::Failed(_) => "连接异常".into(),
            Self::Disconnected => format!("待机 · v{}", env!("CARGO_PKG_VERSION")),
        }
    }

    fn buffer_summary(&self, config: &Config) -> String {
        let saved = match config.buffer_mode {
            BufferMode::Auto => "自动缓冲".into(),
            BufferMode::Manual => describe_buffer(config.buffer_mode, config.buffer_ms),
        };
        match self {
            Self::Connecting(BufferMode::Auto, _) => {
                format!("本次连接使用自动缓冲。\n下次连接使用{saved}。")
            }
            Self::Connecting(mode, ms) => format!(
                "本次连接使用{}。\n下次连接使用{saved}。",
                describe_buffer(*mode, *ms)
            ),
            Self::Connected {
                mode, buffer_ms, ..
            } => format!(
                "当前会话 · {}\n下次连接使用{saved}。",
                describe_buffer(*mode, *buffer_ms),
            ),
            _ => format!("下次连接使用{saved}。"),
        }
    }
}

fn describe_buffer(mode: BufferMode, ms: u32) -> String {
    match mode {
        BufferMode::Auto => format!("自动缓冲 {ms} ms"),
        BufferMode::Manual => format!("手动缓冲 {ms} ms"),
    }
}

struct Job {
    stop: Arc<AtomicBool>,
    reconnect: Arc<AtomicBool>,
    worker: JoinHandle<()>,
    updates: mpsc::Receiver<Connection>,
}

impl Job {
    fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.worker.thread().unpark();
    }

    fn stop(self) -> Result<()> {
        self.request_stop();
        self.worker
            .join()
            .map_err(|_| anyhow::anyhow!("stream worker panicked during tray cleanup"))
    }

    fn start(
        root: PathBuf,
        log: Log,
        trace: Trace,
        config: Config,
        first_device: Option<Device>,
        next_buffer: Arc<Mutex<(BufferMode, u32)>>,
        scan: Scan,
    ) -> Result<Self> {
        let target = config.target.clone().context("no HomePod selected")?;
        let stop = Arc::new(AtomicBool::new(false));
        let reconnect = Arc::new(AtomicBool::new(config.reconnect));
        let stop_signal = stop.clone();
        let retry_enabled = reconnect.clone();
        let (send, updates) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("homepod-stream".into())
            .spawn(move || {
                let status = |connection: Connection| {
                    log.write(format!(
                        "{} · {} {}",
                        connection.label(),
                        target,
                        connection.detail()
                    ));
                    let _ = send.send(connection);
                };
                let credentials = match state::load_credentials(&root, &target) {
                    Ok(credentials) => credentials,
                    Err(error) => {
                        status(Connection::Failed(format!("读取配对失败 · {error:#}")));
                        return;
                    }
                };
                let mut config = config;
                let mut receiver = first_device;
                let mut retry = Duration::from_secs(2);
                while !stop_signal.load(Ordering::Relaxed) {
                    (config.buffer_mode, config.buffer_ms) = *next_buffer
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    let trace = trace.attempt(Source::Loopback.diagnostic_mode(&config));
                    trace.event(Phase::Connecting, None);
                    status(Connection::Connecting(config.buffer_mode, config.buffer_ms));
                    let candidate = match receiver.take() {
                        Some(receiver) => Ok(receiver),
                        None => scan()
                            .and_then(|devices| crate::select_device(devices, &target))
                            .and_then(|device| {
                                ensure!(
                                    device.model.starts_with("AudioAccessory"),
                                    "target is not a HomePod"
                                );
                                Ok(device)
                            }),
                    };
                    if stop_signal.load(Ordering::Relaxed) {
                        break;
                    }
                    let connected_at = std::cell::Cell::new(None);
                    let attempt = candidate
                        .inspect_err(|_| trace.event(Phase::DiscoveryFailed, None))
                        .and_then(|candidate| {
                            stream::run(
                                &candidate,
                                &config,
                                credentials.as_ref(),
                                Source::Loopback,
                                stream::Runtime {
                                    stop: &stop_signal,
                                    log: &log,
                                    trace: &trace,
                                },
                                |event| {
                                    let buffer_ms = match event {
                                        StreamEvent::Ready(ms) => {
                                            connected_at.set(Some(Instant::now()));
                                            log.write(format!("已连接 · 正在发送音频 · {target}"));
                                            ms
                                        }
                                        StreamEvent::Buffer(ms) => ms,
                                    };
                                    let _ = send.send(Connection::Connected {
                                        mode: config.buffer_mode,
                                        buffer_ms,
                                        name: candidate.name.clone(),
                                    });
                                },
                            )
                        });
                    if stop_signal.load(Ordering::Relaxed) {
                        if let Err(error) = attempt {
                            log.write(format!("stream ended while stopping: {error:#}"));
                        }
                        break;
                    }
                    let Err(error) = attempt else {
                        break;
                    };
                    if error.is::<Authorization>() {
                        log.write(format!("AirPlay pairing stopped: {error:#}"));
                        status(Connection::Failed(
                            "需要接收端允许的 AirPlay 配对 · 见日志与 pair 命令".into(),
                        ));
                        return;
                    }
                    if !retry_enabled.load(Ordering::Relaxed) {
                        status(Connection::Failed(format!("{error:#}")));
                        return;
                    }
                    if connected_at
                        .get()
                        .is_some_and(|at| at.elapsed() >= Duration::from_secs(30))
                    {
                        retry = Duration::from_secs(2);
                    }
                    let message = if error.is::<Busy>() {
                        "设备正在播放，等待空闲".to_string()
                    } else {
                        format!("连接中断 · {error:#}")
                    };
                    status(Connection::Retry(format!(
                        "{message}，{} 秒后重试",
                        retry.as_secs()
                    )));
                    trace.event(Phase::RetryScheduled, Some(retry));
                    let until = Instant::now() + retry;
                    while Instant::now() < until
                        && !stop_signal.load(Ordering::Relaxed)
                        && retry_enabled.load(Ordering::Relaxed)
                    {
                        thread::park_timeout(Duration::from_millis(100));
                    }
                    if !retry_enabled.load(Ordering::Relaxed) {
                        break;
                    }
                    retry = (retry * 2).min(Duration::from_secs(30));
                }
                status(Connection::Disconnected);
            })?;
        Ok(Self {
            stop,
            reconnect,
            worker,
            updates,
        })
    }
}

fn refresh(scan: Scan, updates: mpsc::Sender<Result<Vec<Device>>>) -> Result<()> {
    thread::Builder::new()
        .name("mdns-discovery".into())
        .spawn(move || {
            let _ = updates.send(scan());
        })?;
    Ok(())
}

struct RoomMenu {
    submenu: Submenu,
    items: Vec<(MenuItem, Device)>,
    empty: MenuItem,
}

impl RoomMenu {
    fn replace(&mut self, rooms: Vec<Device>, target: Option<&str>) -> Result<()> {
        if self.items.is_empty() {
            self.submenu.remove(&self.empty)?;
        }
        for (item, _) in self.items.drain(..) {
            self.submenu.remove(&item)?;
        }
        for device in rooms {
            let label = format!(
                "{}{}",
                if Some(device.id.as_str()) == target {
                    "✓ "
                } else {
                    ""
                },
                device.name.replace('&', "&&")
            );
            let item = MenuItem::new(label, true, None);
            self.submenu.append(&item)?;
            self.items.push((item, device));
        }
        if self.items.is_empty() {
            self.submenu.append(&self.empty)?;
        }
        Ok(())
    }

    fn mark(&self, target: &str) {
        for (item, device) in &self.items {
            let mark = if device.id == target { "✓ " } else { "" };
            item.set_text(format!("{mark}{}", device.name.replace('&', "&&")));
        }
    }
}

pub fn run(state: &State, config: Config, show_window: bool) -> Result<()> {
    run_with_scan(
        state,
        config,
        show_window,
        Arc::new(|| discovery::scan(crate::SCAN_TIME)),
        #[cfg(test)]
        None,
    )
}

fn run_with_scan(
    state: &State,
    mut config: Config,
    show_window: bool,
    scan: Scan,
    #[cfg(test)] menu_commands: Option<mpsc::Sender<tests::MenuCommands>>,
) -> Result<()> {
    unsafe { SetProcessDPIAware() };
    let window = MainWindow::new(&state.root, &config, state.log.clone())?;
    let menu = Menu::new();
    let status = MenuItem::new("已断开", false, None);
    let open = MenuItem::new("打开主窗口", true, None);
    let refresh_item = MenuItem::new("刷新设备", true, None);
    let disconnect = MenuItem::new("断开", false, None);
    let auto = CheckMenuItem::new("启动此程序时自动连接", true, config.auto_connect, None);
    let retry = CheckMenuItem::new("断线重连", true, config.reconnect, None);
    let logs = MenuItem::new("打开日志目录", true, None);
    let mark = MenuItem::new("标记刚才的断音", state.trace.enabled(), None);
    let report = MenuItem::new("查看断音诊断摘要", true, None);
    let quit = MenuItem::new("退出", true, None);
    let mut rooms = RoomMenu {
        submenu: Submenu::new("连接到 HomePod", true),
        items: Vec::new(),
        empty: MenuItem::new("尚未发现 HomePod", false, None),
    };
    rooms.submenu.append(&rooms.empty)?;
    menu.append_items(&[
        &status,
        &open,
        &PredefinedMenuItem::separator(),
        &rooms.submenu,
        &refresh_item,
        &disconnect,
        &PredefinedMenuItem::separator(),
        &auto,
        &retry,
        &PredefinedMenuItem::separator(),
        &mark,
        &report,
        &logs,
        &quit,
    ])?;
    #[cfg(test)]
    let menu_ids = {
        use tray_icon::menu::ContextMenu;
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetMenuItemCount, GetMenuItemID};

        let popup = menu.hpopupmenu() as _;
        // Mark, report, logs and quit are appended in that order.
        let count = unsafe { GetMenuItemCount(popup) };
        unsafe {
            [
                GetMenuItemID(popup, count - 4),
                GetMenuItemID(popup, count - 3),
                GetMenuItemID(popup, count - 1),
            ]
        }
    };
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_icon(icon()?)
        .with_menu_on_left_click(true)
        .with_tooltip("HomePod SoundBridge")
        .build()?;
    #[cfg(test)]
    if let Some(command) = menu_commands {
        ensure!(!menu_ids.contains(&u32::MAX), "lookup test tray commands");
        command.send(tests::MenuCommands {
            tray: tray.window_handle() as usize,
            mark: menu_ids[0],
            report: menu_ids[1],
            quit: menu_ids[2],
        })?;
    }
    let control = Server::start(&state.root)?;
    let (updates, events) = mpsc::channel();
    let next_buffer = Arc::new(Mutex::new((config.buffer_mode, config.buffer_ms)));
    let mut auto_pending = config.auto_connect;
    let mut scanning = true;
    let mut job: Option<Job> = None;
    let mut pending = None;
    let mut connection = Connection::Disconnected;
    let mut target_name = None;
    let mut discovery_status = "正在搜索 HomePod…";
    let mut diag_note = if state.trace.enabled() {
        "本地滚动记录 · 不采集音频".to_string()
    } else {
        "断音诊断暂不可用".to_string()
    };
    let mut dirty = true;
    let mut mark_result = None;
    let mut report_result = None;
    let mut control_mark: Option<(mpsc::Sender<Result<Value>>, u64)> = None;
    let mut control_report: Option<mpsc::Sender<Result<Value>>> = None;
    let mut discovery_result = "pending";
    refresh(scan.clone(), updates.clone())?;
    if show_window {
        window.show();
    }

    let result = (|| -> Result<&str> {
        'tray: loop {
            let mut disconnect_requested = false;
            let mut message = MSG::default();
            // Tray icons on Windows dispatch notifications on the thread that creates the icon.
            while unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                if message.message == WM_QUIT {
                    let reason = if window.session_ending() {
                        "windows_session_end"
                    } else {
                        "WM_QUIT"
                    };
                    let _ = state.log.lifecycle(format!(
                        "TRAY loop exit reason={reason} message=WM_QUIT code={}",
                        message.wParam as i32
                    ));
                    break 'tray Ok(reason);
                }
                if let Some(action) = window.action(&message) {
                    match action {
                        Action::Show => window.show(),
                        Action::Disconnect => disconnect_requested = true,
                        Action::RefreshDevices => {
                            if !scanning {
                                refresh(scan.clone(), updates.clone())?;
                                scanning = true;
                                refresh_item.set_enabled(false);
                                discovery_status = "正在搜索 HomePod…";
                                dirty = true;
                            }
                        }
                        Action::ConnectSelected => {
                            if let Some(selected_id) = window.selected_device_id()
                                && let Some((_, device)) = rooms
                                    .items
                                    .iter()
                                    .find(|(_, device)| device.id == selected_id)
                            {
                                if let Some(job) = &job {
                                    job.request_stop();
                                    connection = Connection::Disconnecting;
                                }
                                auto_pending = false;
                                disconnect_requested = false;
                                config.target = Some(device.id.clone());
                                state.save_config(&config)?;
                                target_name = Some(device.name.clone());
                                rooms.mark(&device.id);
                                pending = Some(device.clone());
                                dirty = true;
                            }
                        }
                        Action::ToggleAutoConnect(enabled) => {
                            if config.auto_connect != enabled {
                                config.auto_connect = enabled;
                                state.save_config(&config)?;
                                auto.set_checked(enabled);
                                auto_pending &= enabled;
                                dirty = true;
                            }
                        }
                        Action::ToggleReconnect(enabled) => {
                            if config.reconnect != enabled {
                                config.reconnect = enabled;
                                state.save_config(&config)?;
                                retry.set_checked(enabled);
                                if let Some(job) = &job {
                                    job.reconnect.store(config.reconnect, Ordering::Relaxed);
                                    job.worker.thread().unpark();
                                }
                                dirty = true;
                            }
                        }
                        Action::MarkDropout => {
                            if mark_result.is_none() && state.trace.enabled() {
                                match state.trace.mark(diagnostics::utc_ms()) {
                                    Ok(result) => {
                                        mark_result = Some(result);
                                        mark.set_text("正在保存断音标记…");
                                        diag_note = "正在保存断音标记…".into();
                                    }
                                    Err(error) => {
                                        mark.set_text(format!("保存失败 · {error}"));
                                        diag_note = format!("保存失败 · {error}");
                                    }
                                }
                                dirty = true;
                            }
                        }
                        Action::OpenSummary => {
                            if report_result.is_none() {
                                match state.trace.report() {
                                    Ok(result) => {
                                        report_result = Some(result);
                                        report.set_text("正在生成断音诊断摘要…");
                                        diag_note = "正在生成断音诊断摘要…".into();
                                    }
                                    Err(error) => {
                                        report.set_text(format!("生成失败 · {error}"));
                                        diag_note = format!("生成失败 · {error}");
                                    }
                                }
                                dirty = true;
                            }
                        }
                        Action::OpenLogs => {
                            if let Err(error) = open_logs(state) {
                                state.log.write(format!("open diagnostic folder: {error}"));
                                diag_note = format!("打开日志失败 · {error}");
                                dirty = true;
                            }
                        }
                        Action::SaveBuffer => {
                            let mut updated = config.clone();
                            updated.buffer_mode = window.buffer_mode();
                            if updated.buffer_mode == BufferMode::Manual {
                                let Some(value) = window.buffer_value() else {
                                    window.save_feedback("请输入 15–400 ms 之间的整数。");
                                    continue;
                                };
                                updated.buffer_ms = value;
                            }
                            match state.save_config(&updated) {
                                Ok(()) => {
                                    config = updated;
                                    *next_buffer
                                        .lock()
                                        .unwrap_or_else(|error| error.into_inner()) =
                                        (config.buffer_mode, config.buffer_ms);
                                    window.restore_manual_value(config.buffer_ms);
                                    window.save_feedback("已保存，下次连接生效。");
                                    dirty = true;
                                }
                                Err(error) => {
                                    window.save_feedback("保存失败，请查看日志后重试。");
                                    state.log.write(format!("save network buffer: {error:#}"));
                                }
                            }
                        }
                    }
                } else if !window.handle_keyboard(&message) {
                    unsafe {
                        TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
            }
            if let Ok(result) = events.try_recv() {
                scanning = false;
                refresh_item.set_enabled(true);
                let device = match result {
                    Ok(devices) => {
                        discovery_result = "complete";
                        let devices: Vec<_> = devices
                            .into_iter()
                            .filter(|device| device.model.starts_with("AudioAccessory"))
                            .collect();
                        let device = devices
                            .iter()
                            .find(|device| {
                                config
                                    .target
                                    .as_deref()
                                    .is_some_and(|target| device.id.eq_ignore_ascii_case(target))
                            })
                            .cloned();
                        if let Some(device) = &device {
                            target_name = Some(device.name.clone());
                        }
                        rooms.replace(devices, config.target.as_deref())?;
                        discovery_status = if rooms.items.is_empty() {
                            "尚未发现 HomePod。可点击刷新或从托盘菜单重新扫描。"
                        } else {
                            "可在下方列表或托盘菜单选择 HomePod。"
                        };
                        device
                    }
                    Err(error) => {
                        discovery_result = "failed";
                        state.log.write(format!("mDNS discovery failed: {error:#}"));
                        discovery_status = "搜索失败 · 请查看日志。";
                        None
                    }
                };
                if auto_pending && !disconnect_requested && job.is_none() && config.target.is_some()
                {
                    if device.is_some() || config.reconnect {
                        job = Some(Job::start(
                            state.root.clone(),
                            state.log.clone(),
                            state.trace.clone(),
                            config.clone(),
                            device,
                            next_buffer.clone(),
                            scan.clone(),
                        )?);
                        connection = Connection::Connecting(config.buffer_mode, config.buffer_ms);
                    } else {
                        connection = Connection::Failed("未发现已选择的 HomePod。".into());
                    }
                }
                auto_pending = false;
                dirty = true;
            }
            if let Some(active) = &job {
                let finished = active.worker.is_finished();
                // Observe completion before draining so a final status cannot be lost during reaping.
                if let Some(update) = active.updates.try_iter().last()
                    && !active.stop.load(Ordering::Relaxed)
                {
                    if let Connection::Connected { name, .. } = &update {
                        target_name = Some(name.clone());
                    }
                    connection = update;
                    dirty = true;
                }
                if finished {
                    let completed = job.take().expect("checked active job");
                    let stopped = completed.stop.load(Ordering::Relaxed);
                    let joined = completed.worker.join();
                    if joined.is_err() {
                        let _ = state.log.lifecycle("STREAM worker exit reason=panic");
                        connection = Connection::Failed("连接任务异常退出 · 请查看日志。".into());
                    } else if stopped {
                        connection = Connection::Disconnected;
                    }
                    dirty = true;
                }
            }

            while let Ok(event) = MenuEvent::receiver().try_recv() {
                if event.id == *quit.id() {
                    let _ = state.log.lifecycle("TRAY exit requested reason=tray_menu");
                    let _ = state.log.lifecycle("TRAY loop exit reason=tray_menu");
                    break 'tray Ok("tray_menu");
                }
                if event.id == *open.id() {
                    window.show();
                } else if event.id == *refresh_item.id() && !scanning {
                    refresh(scan.clone(), updates.clone())?;
                    scanning = true;
                    refresh_item.set_enabled(false);
                    discovery_status = "正在搜索 HomePod…";
                    dirty = true;
                } else if event.id == *disconnect.id() {
                    disconnect_requested = true;
                } else if event.id == *auto.id() {
                    config.auto_connect = auto.is_checked();
                    state.save_config(&config)?;
                    window.sync_options(&config);
                    dirty = true;
                } else if event.id == *retry.id() {
                    config.reconnect = retry.is_checked();
                    state.save_config(&config)?;
                    window.sync_options(&config);
                    if let Some(job) = &job {
                        job.reconnect.store(config.reconnect, Ordering::Relaxed);
                        job.worker.thread().unpark();
                    }
                    dirty = true;
                } else if event.id == *mark.id() && mark_result.is_none() {
                    match state.trace.mark(diagnostics::utc_ms()) {
                        Ok(result) => {
                            mark_result = Some(result);
                            mark.set_text("正在保存断音标记…");
                            diag_note = "正在保存断音标记…".into();
                        }
                        Err(error) => {
                            mark.set_text(format!("保存失败 · {error}"));
                            diag_note = format!("保存失败 · {error}");
                        }
                    }
                    dirty = true;
                } else if event.id == *report.id() && report_result.is_none() {
                    match state.trace.report() {
                        Ok(result) => {
                            report_result = Some(result);
                            report.set_text("正在生成断音诊断摘要…");
                            diag_note = "正在生成断音诊断摘要…".into();
                        }
                        Err(error) => {
                            report.set_text(format!("生成失败 · {error}"));
                            diag_note = format!("生成失败 · {error}");
                        }
                    }
                    dirty = true;
                } else if event.id == *logs.id() {
                    if let Err(error) = open_logs(state) {
                        state.log.write(format!("open diagnostic folder: {error}"));
                    }
                } else if let Some((_, device)) =
                    rooms.items.iter().find(|(item, _)| event.id == *item.id())
                {
                    if let Some(job) = &job {
                        job.request_stop();
                        connection = Connection::Disconnecting;
                    }
                    auto_pending = false;
                    disconnect_requested = false;
                    config.target = Some(device.id.clone());
                    state.save_config(&config)?;
                    target_name = Some(device.name.clone());
                    rooms.mark(&device.id);
                    pending = Some(device.clone());
                    dirty = true;
                }
            }
            if let Some(result) = diagnostic_result(&mut mark_result) {
                match &result {
                    Ok(()) => {
                        mark.set_text("已保存 · 再次标记断音");
                        diag_note = "已保存断音标记 · 约 30 秒后可看完整摘要".into();
                    }
                    Err(error) => {
                        mark.set_text(format!("标记未确认 · {error}"));
                        diag_note = format!("标记未确认 · {error}");
                    }
                }
                if let Some((reply, marked_at_ms)) = control_mark.take() {
                    let _ = reply.send(result.map(|()| json!({ "marked_at_ms": marked_at_ms })));
                }
                dirty = true;
            }
            if let Some(result) = diagnostic_result(&mut report_result) {
                report.set_text("查看断音诊断摘要");
                let opened = result.and_then(|()| {
                    if !cfg!(test) {
                        Command::new(windows_program(GetSystemDirectoryW, "notepad.exe")?)
                            .arg(std::path::absolute(
                                state.root.join(diagnostics::REPORT_FILE),
                            )?)
                            .creation_flags(CREATE_NO_WINDOW)
                            .spawn()?;
                    }
                    Ok(())
                });
                match &opened {
                    Ok(()) => diag_note = "已打开断音诊断摘要".into(),
                    Err(error) => {
                        report.set_text(format!("摘要未打开 · {error}"));
                        diag_note = format!("摘要未打开 · {error}");
                    }
                }
                if let Some(reply) = control_report.take() {
                    let _ = reply.send(opened.map(|()| json!({ "opened": true })));
                }
                dirty = true;
            }
            if disconnect_requested {
                auto_pending = false;
                pending = None;
                if let Some(job) = &job {
                    job.request_stop();
                    connection = Connection::Disconnecting;
                } else {
                    connection = Connection::Disconnected;
                }
                dirty = true;
            }
            if job.is_none()
                && let Some(device) = pending.take()
            {
                job = Some(Job::start(
                    state.root.clone(),
                    state.log.clone(),
                    state.trace.clone(),
                    config.clone(),
                    Some(device),
                    next_buffer.clone(),
                    scan.clone(),
                )?);
                connection = Connection::Connecting(config.buffer_mode, config.buffer_ms);
                dirty = true;
            }
            if let Ok(call) = control.calls.try_recv()
                && !call.expired()
            {
                let reply = call.reply;
                let result = (|| -> Result<Option<Value>> {
                    let response = match &call.request {
                        Request::Status => json!({
                            "product_version": env!("CARGO_PKG_VERSION"),
                            "pid": std::process::id(),
                            "target": { "id": config.target, "name": target_name },
                            "connection": connection.snapshot(),
                            "buffer": { "mode": config.buffer_mode, "manual_ms": config.buffer_ms },
                            "auto_connect": config.auto_connect,
                            "reconnect": config.reconnect,
                            "window_visible": window.visible(),
                            "discovery": { "scanning": scanning, "last_result": discovery_result },
                            "diagnostics_enabled": state.trace.enabled(),
                        }),
                        Request::Devices => json!({
                            "scanning": scanning,
                            "last_result": discovery_result,
                            "devices": rooms.items.iter().map(|(_, device)| json!({
                                "id": device.id,
                                "name": device.name,
                                "model": device.model,
                            })).collect::<Vec<_>>(),
                        }),
                        Request::Refresh => {
                            if !scanning {
                                refresh(scan.clone(), updates.clone())?;
                                scanning = true;
                                refresh_item.set_enabled(false);
                                discovery_status = "正在搜索 HomePod…";
                                dirty = true;
                            }
                            json!({ "scanning": scanning })
                        }
                        Request::Connect { .. } | Request::ReconnectNow => {
                            let target = match &call.request {
                                Request::Connect { target } => target,
                                _ => config.target.as_ref().context("no saved receiver")?,
                            };
                            let device = crate::select_device(
                                rooms.items.iter().map(|(_, device)| device.clone()),
                                target,
                            ).map_err(|_| anyhow::anyhow!("receiver is unavailable or ambiguous; use a discovered receiver ID"))?;
                            let already_active = config.target.as_ref() == Some(&device.id)
                                && (pending.is_some()
                                    || job
                                        .as_ref()
                                        .is_some_and(|job| !job.stop.load(Ordering::Relaxed)));
                            if matches!(call.request, Request::ReconnectNow) || !already_active {
                                if config.target.as_ref() != Some(&device.id) {
                                    let mut updated = config.clone();
                                    updated.target = Some(device.id.clone());
                                    state.save_config(&updated)?;
                                    config = updated;
                                }
                                auto_pending = false;
                                target_name = Some(device.name.clone());
                                rooms.mark(&device.id);
                                if let Some(active) = &job {
                                    active.request_stop();
                                    connection = Connection::Disconnecting;
                                } else {
                                    connection = Connection::Connecting(
                                        config.buffer_mode,
                                        config.buffer_ms,
                                    );
                                }
                                pending = Some(device.clone());
                                dirty = true;
                            }
                            json!({ "accepted": true, "target_id": device.id })
                        }
                        Request::Disconnect => {
                            auto_pending = false;
                            pending = None;
                            if let Some(active) = &job {
                                active.request_stop();
                                connection = Connection::Disconnecting;
                            } else {
                                connection = Connection::Disconnected;
                            }
                            dirty = true;
                            connection.snapshot()
                        }
                        Request::BufferAuto | Request::BufferManual { .. } => {
                            let mut updated = config.clone();
                            match call.request {
                                Request::BufferManual { ms } => {
                                    updated.buffer_mode = BufferMode::Manual;
                                    updated.buffer_ms = ms;
                                }
                                _ => updated.buffer_mode = BufferMode::Auto,
                            }
                            if (config.buffer_mode, config.buffer_ms)
                                != (updated.buffer_mode, updated.buffer_ms)
                            {
                                state.save_config(&updated)?;
                                config = updated;
                                *next_buffer
                                    .lock()
                                    .unwrap_or_else(|error| error.into_inner()) =
                                    (config.buffer_mode, config.buffer_ms);
                                window.sync_buffer(&config);
                                window.save_feedback("已保存，下次连接生效。");
                                dirty = true;
                            }
                            json!({ "mode": config.buffer_mode, "manual_ms": config.buffer_ms })
                        }
                        Request::Reconnect { enabled } => {
                            if config.reconnect != *enabled {
                                let mut updated = config.clone();
                                updated.reconnect = *enabled;
                                state.save_config(&updated)?;
                                config = updated;
                                retry.set_checked(*enabled);
                                window.sync_options(&config);
                                if let Some(active) = &job {
                                    active.reconnect.store(*enabled, Ordering::Relaxed);
                                    active.worker.thread().unpark();
                                }
                                dirty = true;
                            }
                            json!({ "reconnect": config.reconnect })
                        }
                        Request::AutoConnect { enabled } => {
                            if config.auto_connect != *enabled {
                                let mut updated = config.clone();
                                updated.auto_connect = *enabled;
                                state.save_config(&updated)?;
                                config = updated;
                                auto.set_checked(*enabled);
                                window.sync_options(&config);
                                auto_pending &= *enabled;
                                dirty = true;
                            }
                            json!({ "auto_connect": config.auto_connect })
                        }
                        Request::Show | Request::Hide => {
                            if matches!(call.request, Request::Show) {
                                window.show();
                            } else {
                                window.hide();
                            }
                            json!({ "window_visible": window.visible() })
                        }
                        Request::Mark => {
                            ensure!(
                                mark_result.is_none(),
                                "a dropout mark is already being saved"
                            );
                            let at = diagnostics::utc_ms();
                            mark_result = Some(state.trace.mark(at)?);
                            control_mark = Some((reply.clone(), at));
                            mark.set_text("正在保存断音标记…");
                            diag_note = "正在保存断音标记…".into();
                            dirty = true;
                            return Ok(None);
                        }
                        Request::OpenSummary => {
                            ensure!(
                                report_result.is_none(),
                                "a dropout report is already being generated"
                            );
                            report_result = Some(state.trace.report()?);
                            control_report = Some(reply.clone());
                            report.set_text("正在生成断音诊断摘要…");
                            diag_note = "正在生成断音诊断摘要…".into();
                            dirty = true;
                            return Ok(None);
                        }
                        Request::OpenLogs => {
                            open_logs(state)?;
                            json!({ "opened": true })
                        }
                        Request::Quit => {
                            let _ = state.log.lifecycle("TRAY exit requested reason=control");
                            let _ = state.log.lifecycle("TRAY loop exit reason=control");
                            json!({ "accepted": true })
                        }
                    };
                    Ok(Some(response))
                })();
                let requested_quit = matches!(call.request, Request::Quit) && result.is_ok();
                match result {
                    Ok(Some(response)) => {
                        let _ = reply.send(Ok(response));
                    }
                    Err(error) => {
                        state
                            .log
                            .write(format!("control request failed: {error:#}"));
                        let _ = reply.send(Err(error));
                    }
                    Ok(None) => {}
                }
                if requested_quit {
                    break 'tray Ok("control");
                }
            }
            if dirty {
                let target = target_name
                    .as_deref()
                    .or(config.target.as_deref())
                    .unwrap_or("未选择");
                let label = connection.label();
                let detail = if matches!(connection, Connection::Disconnected) {
                    discovery_status
                } else {
                    connection.detail()
                };
                let can_disconnect = job
                    .as_ref()
                    .is_some_and(|job| !job.stop.load(Ordering::Relaxed))
                    || pending.is_some();
                let is_connected = matches!(connection, Connection::Connected { .. });
                let device_rows: Vec<DeviceRow> = rooms
                    .items
                    .iter()
                    .map(|(_, device)| {
                        let is_target = config
                            .target
                            .as_deref()
                            .is_some_and(|id| device.id.eq_ignore_ascii_case(id));
                        DeviceRow {
                            id: device.id.clone(),
                            name: device.name.clone(),
                            model_label: friendly_model(&device.model),
                            is_target,
                            is_connected: is_target && is_connected,
                        }
                    })
                    .collect();
                let buffer_summary = connection.buffer_summary(&config);
                let header_pill = connection.header_pill();
                window.render(&ViewState {
                    target,
                    status: label,
                    detail,
                    tone: connection.tone(),
                    header_pill: &header_pill,
                    can_disconnect,
                    scanning,
                    devices: &device_rows,
                    buffer_status: &buffer_summary,
                    auto_connect: config.auto_connect,
                    reconnect: config.reconnect,
                    diagnostics_enabled: state.trace.enabled(),
                    mark_busy: mark_result.is_some(),
                    report_busy: report_result.is_some(),
                    diag_note: &diag_note,
                });
                disconnect.set_enabled(can_disconnect);
                let summary = match &connection {
                    Connection::Connected {
                        mode, buffer_ms, ..
                    } => {
                        format!(
                            "{label} · {} · {target}",
                            describe_buffer(*mode, *buffer_ms)
                        )
                    }
                    _ => format!("{label} · {target}"),
                };
                let menu_status = if detail.is_empty() {
                    summary.clone()
                } else {
                    format!("{summary} · {detail}")
                };
                status.set_text(
                    menu_status
                        .chars()
                        .take(100)
                        .collect::<String>()
                        .replace('&', "&&"),
                );
                let tip = summary
                    .chars()
                    .scan(0, |units, ch| {
                        *units += ch.len_utf16();
                        (*units <= 60).then_some(ch)
                    })
                    .collect::<String>();
                let _ = tray.set_tooltip(Some(tip));
                dirty = false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    })();
    let reason = match &result {
        Ok(reason) => *reason,
        Err(error) => {
            let _ = state
                .log
                .lifecycle(format!("TRAY loop exit reason=error: {error:#}"));
            "error"
        }
    };
    let _ = state.log.lifecycle(format!(
        "TRAY cleanup started reason={reason} stream_worker={}",
        job.is_some()
    ));
    drop(control_mark);
    drop(control_report);
    drop(control);
    let cleanup = job.map_or(Ok(()), Job::stop);
    drop(tray);
    drop(window);
    match &cleanup {
        Ok(()) => {
            let _ = state
                .log
                .lifecycle(format!("TRAY cleanup complete reason={reason}"));
        }
        Err(error) => {
            let _ = state
                .log
                .lifecycle(format!("TRAY cleanup failed reason={reason}: {error:#}"));
        }
    }
    result.map(|_| ()).and(cleanup)
}

fn windows_program(
    directory: unsafe extern "system" fn(*mut u16, u32) -> u32,
    program: &str,
) -> Result<PathBuf> {
    let mut buffer = [0u16; 260];
    let length = unsafe { directory(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    ensure!(
        length > 0 && length < buffer.len(),
        "resolve Windows program directory"
    );
    Ok(PathBuf::from(OsString::from_wide(&buffer[..length])).join(program))
}

fn open_logs(state: &State) -> Result<()> {
    Command::new(windows_program(GetWindowsDirectoryW, "explorer.exe")?)
        .arg(std::path::absolute(&state.root)?)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    Ok(())
}

fn diagnostic_result(pending: &mut Option<mpsc::Receiver<Result<()>>>) -> Option<Result<()>> {
    let result = match pending.as_ref()?.try_recv() {
        Ok(result) => result,
        Err(mpsc::TryRecvError::Empty) => return None,
        Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!("诊断任务已退出")),
    };
    pending.take();
    Some(result)
}

fn friendly_model(model: &str) -> String {
    match model {
        "AudioAccessory1,1" | "AudioAccessory1,2" => "HomePod (第 1 代) · AirPlay 2".into(),
        "AudioAccessory5,1" => "HomePod mini · AirPlay 2".into(),
        "AudioAccessory6,1" => "HomePod (第 2 代) · AirPlay 2".into(),
        m if m.starts_with("AudioAccessory") => "HomePod · AirPlay 2".into(),
        other => format!("{other} · AirPlay 2"),
    }
}

fn icon() -> Result<Icon> {
    Icon::from_rgba(brand_icon_rgba(32), 32, 32).context("build Windows tray icon")
}

pub fn show_error(message: &str) {
    let title: Vec<u16> = "HomePod SoundBridge\0".encode_utf16().collect();
    let message: Vec<u16> = message.encode_utf16().chain([0]).collect();
    // Both strings are NUL-terminated and remain alive throughout the dialog call.
    unsafe {
        MessageBoxW(
            null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}
