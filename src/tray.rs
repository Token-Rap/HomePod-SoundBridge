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
use tray_icon::{
    Icon, TrayIconBuilder,
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu},
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MB_ICONERROR, MB_OK, MSG, MessageBoxW, PM_REMOVE, PeekMessageW,
    SetProcessDPIAware, TranslateMessage, WM_QUIT,
};

use crate::discovery::{self, Device};
use crate::state::{self, BufferMode, Config, Log, State};
use crate::stream::{self, Authorization, Busy, Source, StreamEvent};
use crate::window::{Action, MainWindow};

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

    fn detail(&self) -> &str {
        match self {
            Self::Retry(error) | Self::Failed(error) => error,
            _ => "",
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

    fn stop(self) {
        self.request_stop();
        let _ = self.worker.join();
    }

    fn start(
        root: PathBuf,
        log: Log,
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
                    let attempt = candidate.and_then(|candidate| {
                        stream::run(
                            &candidate,
                            &config,
                            credentials.as_ref(),
                            Source::Loopback,
                            &stop_signal,
                            &log,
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
    )
}

fn run_with_scan(state: &State, mut config: Config, show_window: bool, scan: Scan) -> Result<()> {
    unsafe { SetProcessDPIAware() };
    let window = MainWindow::new(&state.root, &config)?;
    let menu = Menu::new();
    let status = MenuItem::new("已断开", false, None);
    let open = MenuItem::new("打开主窗口", true, None);
    let refresh_item = MenuItem::new("刷新设备", true, None);
    let disconnect = MenuItem::new("断开", false, None);
    let auto = CheckMenuItem::new("启动此程序时自动连接", true, config.auto_connect, None);
    let retry = CheckMenuItem::new("断线重连", true, config.reconnect, None);
    let logs = MenuItem::new("打开日志目录", true, None);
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
        &logs,
        &quit,
    ])?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_icon(icon()?)
        .with_menu_on_left_click(true)
        .with_tooltip("HomePod Cast Rust")
        .build()?;
    let (updates, events) = mpsc::channel();
    let next_buffer = Arc::new(Mutex::new((config.buffer_mode, config.buffer_ms)));
    let mut auto_pending = config.auto_connect;
    let mut scanning = true;
    let mut job: Option<Job> = None;
    let mut pending = None;
    let mut connection = Connection::Disconnected;
    let mut target_name = None;
    let mut discovery_status = "正在搜索 HomePod…";
    let mut dirty = true;
    refresh(scan.clone(), updates.clone())?;
    if show_window {
        window.show();
    }

    let result = (|| -> Result<()> {
        'tray: loop {
            let mut disconnect_requested = false;
            let mut message = MSG::default();
            // Tray icons on Windows dispatch notifications on the thread that creates the icon.
            while unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                if message.message == WM_QUIT {
                    break 'tray;
                }
                if let Some(action) = window.action(&message) {
                    match action {
                        Action::Show => window.show(),
                        Action::Disconnect => disconnect_requested = true,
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
                            "尚未发现 HomePod。可从托盘菜单刷新设备。"
                        } else {
                            "可从托盘菜单选择 HomePod。"
                        };
                        device
                    }
                    Err(error) => {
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
                        connection = Connection::Failed("连接任务异常退出 · 请查看日志。".into());
                    } else if stopped {
                        connection = Connection::Disconnected;
                    }
                    dirty = true;
                }
            }

            while let Ok(event) = MenuEvent::receiver().try_recv() {
                if event.id == *quit.id() {
                    break 'tray;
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
                } else if event.id == *retry.id() {
                    config.reconnect = retry.is_checked();
                    state.save_config(&config)?;
                    if let Some(job) = &job {
                        job.reconnect.store(config.reconnect, Ordering::Relaxed);
                        job.worker.thread().unpark();
                    }
                } else if event.id == *logs.id() {
                    if let Err(error) = Command::new("explorer.exe")
                        .arg(&state.root)
                        .creation_flags(CREATE_NO_WINDOW)
                        .spawn()
                    {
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
                    config.clone(),
                    Some(device),
                    next_buffer.clone(),
                    scan.clone(),
                )?);
                connection = Connection::Connecting(config.buffer_mode, config.buffer_ms);
                dirty = true;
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
                window.render(
                    target,
                    label,
                    detail,
                    can_disconnect,
                    &connection.buffer_summary(&config),
                );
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
        Ok(())
    })();
    if let Some(job) = job {
        job.stop();
    }
    result
}

fn icon() -> Result<Icon> {
    let mut pixels = vec![0; 32 * 32 * 4];
    for y in 0_i32..32 {
        for x in 0_i32..32 {
            let center = (2 * x - 31).pow(2) + (2 * y - 31).pow(2);
            if center > 30_i32.pow(2) {
                continue;
            }
            let amplitude = [3, 6, 9, 6, 3];
            let bar = (x - 6).div_euclid(4);
            let wave = (0..5).contains(&bar)
                && (x - 6).rem_euclid(4) < 2
                && (y - 15).abs() <= amplitude[bar as usize];
            let index = (y as usize * 32 + x as usize) * 4;
            pixels[index..index + 4].copy_from_slice(if wave {
                &[235, 251, 255, 255]
            } else {
                &[10, 99, 119, 255]
            });
        }
    }
    Icon::from_rgba(pixels, 32, 32).context("build Windows tray icon")
}

pub fn show_error(message: &str) {
    let title: Vec<u16> = "HomePod Cast Rust\0".encode_utf16().collect();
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
