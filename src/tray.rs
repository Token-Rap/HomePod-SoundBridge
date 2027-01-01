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
use crate::locale::Locale;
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
    Retry {
        busy: bool,
        seconds: u64,
    },
    Disconnecting,
    Failed(ConnectionFailure),
}

enum ConnectionFailure {
    Credentials,
    PairingRequired,
    Stream,
    MissingReceiver,
    Worker,
}

enum DiscoveryStatus {
    Searching,
    Empty,
    Ready,
    Failed,
}

impl DiscoveryStatus {
    fn text(&self, locale: Locale) -> &'static str {
        match self {
            Self::Searching => locale.text("Searching for HomePods…", "正在搜索 HomePod…"),
            Self::Empty => locale.text(
                "No HomePods found. Use the tray menu to refresh devices.",
                "尚未发现 HomePod。可从托盘菜单刷新设备。",
            ),
            Self::Ready => locale.text(
                "Select a HomePod from the tray menu.",
                "可从托盘菜单选择 HomePod。",
            ),
            Self::Failed => locale.text(
                "Search failed. See the diagnostic log.",
                "搜索失败 · 请查看日志。",
            ),
        }
    }
}

impl Connection {
    fn label(&self, locale: Locale) -> &'static str {
        match self {
            Self::Disconnected => locale.text("Disconnected", "已断开"),
            Self::Connecting(..) => locale.text("Connecting…", "正在连接…"),
            Self::Connected { .. } => {
                locale.text("Connected · Sending audio", "已连接 · 正在发送音频")
            }
            Self::Retry { .. } => locale.text("Waiting to reconnect", "等待重连"),
            Self::Disconnecting => locale.text("Disconnecting…", "正在断开…"),
            Self::Failed(_) => locale.text("Connection failed", "连接失败"),
        }
    }

    fn detail(&self, locale: Locale) -> String {
        match self {
            Self::Retry { busy, seconds } => {
                let reason = if *busy {
                    locale.text("The receiver is busy", "设备正在播放，等待空闲")
                } else {
                    locale.text("Connection interrupted", "连接中断")
                };
                match locale {
                    Locale::English => format!("{reason}. Retrying in {seconds} s."),
                    Locale::Chinese => format!("{reason}，{seconds} 秒后重试"),
                }
            }
            Self::Failed(failure) => match failure {
                ConnectionFailure::Credentials => locale.text(
                    "Could not read pairing credentials. See the diagnostic log.",
                    "读取配对凭据失败。请查看诊断日志。",
                ),
                ConnectionFailure::PairingRequired => locale.text(
                    "AirPlay pairing is required. See the diagnostic log and the pair command.",
                    "需要接收端允许的 AirPlay 配对 · 见日志与 pair 命令",
                ),
                ConnectionFailure::Stream => locale.text(
                    "Could not start or continue streaming. See the diagnostic log.",
                    "无法开始或继续发送音频。请查看诊断日志。",
                ),
                ConnectionFailure::MissingReceiver => locale.text(
                    "The selected HomePod was not found.",
                    "未发现已选择的 HomePod。",
                ),
                ConnectionFailure::Worker => locale.text(
                    "The connection task ended unexpectedly. See the diagnostic log.",
                    "连接任务异常退出 · 请查看日志。",
                ),
            }
            .into(),
            _ => String::new(),
        }
    }

    fn buffer_summary(&self, config: &Config, locale: Locale) -> String {
        let saved = match config.buffer_mode {
            BufferMode::Auto => locale.text("automatic buffer", "自动缓冲").into(),
            BufferMode::Manual => describe_buffer(config.buffer_mode, config.buffer_ms, locale),
        };
        let next = match locale {
            Locale::English => format!("Next connection: {saved}."),
            Locale::Chinese => format!("下次连接使用{saved}。"),
        };
        let current = match self {
            Self::Connecting(mode, ms) => {
                let buffer = match mode {
                    BufferMode::Auto => locale.text("automatic buffer", "自动缓冲").into(),
                    BufferMode::Manual => describe_buffer(*mode, *ms, locale),
                };
                match locale {
                    Locale::English => format!("Connecting with {buffer}."),
                    Locale::Chinese => format!("本次连接使用{buffer}。"),
                }
            }
            Self::Connected {
                mode, buffer_ms, ..
            } => {
                let session = locale.text("Current session", "当前会话");
                format!("{session} · {}", describe_buffer(*mode, *buffer_ms, locale))
            }
            _ => return next,
        };
        format!("{current}\n{next}")
    }
}

fn describe_buffer(mode: BufferMode, ms: u32, locale: Locale) -> String {
    let buffer = match mode {
        BufferMode::Auto => locale.text("automatic buffer", "自动缓冲"),
        BufferMode::Manual => locale.text("manual buffer", "手动缓冲"),
    };
    format!("{buffer} {ms} ms")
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
                        connection.label(Locale::Chinese),
                        target,
                        connection.detail(Locale::Chinese)
                    ));
                    let _ = send.send(connection);
                };
                let credentials = match state::load_credentials(&root, &target) {
                    Ok(credentials) => credentials,
                    Err(error) => {
                        log.write(format!("read pairing credentials · {target} · {error:#}"));
                        status(Connection::Failed(ConnectionFailure::Credentials));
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
                        status(Connection::Failed(ConnectionFailure::PairingRequired));
                        return;
                    }
                    log.write(format!("stream attempt failed · {target} · {error:#}"));
                    if !retry_enabled.load(Ordering::Relaxed) {
                        status(Connection::Failed(ConnectionFailure::Stream));
                        return;
                    }
                    if connected_at
                        .get()
                        .is_some_and(|at| at.elapsed() >= Duration::from_secs(30))
                    {
                        retry = Duration::from_secs(2);
                    }
                    status(Connection::Retry {
                        busy: error.is::<Busy>(),
                        seconds: retry.as_secs(),
                    });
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

pub fn run(state: &State, config: Config, show_window: bool, locale: &mut Locale) -> Result<()> {
    run_with_scan(
        state,
        config,
        show_window,
        Arc::new(|| discovery::scan(crate::SCAN_TIME)),
        locale,
        Locale::system,
    )
}

fn run_with_scan(
    state: &State,
    mut config: Config,
    show_window: bool,
    scan: Scan,
    locale: &mut Locale,
    detect: impl Fn() -> Locale,
) -> Result<()> {
    *locale = config.language.resolve(&detect);
    unsafe { SetProcessDPIAware() };
    let window = MainWindow::new(&state.root, &config, *locale)?;
    let menu = Menu::new();
    let status = MenuItem::new(Connection::Disconnected.label(*locale), false, None);
    let open = MenuItem::new("", true, None);
    let refresh_item = MenuItem::new("", true, None);
    let disconnect = MenuItem::new("", false, None);
    let auto = CheckMenuItem::new("", true, config.auto_connect, None);
    let retry = CheckMenuItem::new("", true, config.reconnect, None);
    let logs = MenuItem::new("", true, None);
    let quit = MenuItem::new("", true, None);
    let mut rooms = RoomMenu {
        submenu: Submenu::new("", true),
        items: Vec::new(),
        empty: MenuItem::new("", false, None),
    };
    let update_menu = |locale: Locale, room_submenu: &Submenu, empty_room: &MenuItem| {
        open.set_text(locale.text("Open main window", "打开主窗口"));
        refresh_item.set_text(locale.text("Refresh devices", "刷新设备"));
        disconnect.set_text(locale.text("Disconnect", "断开"));
        auto.set_text(locale.text(
            "Connect automatically at app launch",
            "启动此程序时自动连接",
        ));
        retry.set_text(locale.text("Reconnect after interruption", "断线重连"));
        logs.set_text(locale.text("Open log folder", "打开日志目录"));
        quit.set_text(locale.text("Quit", "退出"));
        room_submenu.set_text(locale.text("Connect to HomePod", "连接到 HomePod"));
        empty_room.set_text(locale.text("No HomePods found", "尚未发现 HomePod"));
    };
    update_menu(*locale, &rooms.submenu, &rooms.empty);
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
    let mut discovery_status = DiscoveryStatus::Searching;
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
                        Action::SetLanguage(language) => {
                            if language != config.language {
                                let mut updated = config.clone();
                                updated.language = language;
                                if let Err(error) = state.save_config(&updated) {
                                    state.log.write(format!("save language: {error:#}"));
                                    window.set_language(*locale, config.language);
                                    window.language_save_failed(*locale);
                                    continue;
                                }
                                config = updated;
                            }
                            let selected = language.resolve(&detect);
                            if selected != *locale {
                                *locale = selected;
                                window.set_language(*locale, language);
                                update_menu(*locale, &rooms.submenu, &rooms.empty);
                                dirty = true;
                            }
                        }
                        Action::SaveBuffer => {
                            let mut updated = config.clone();
                            updated.buffer_mode = window.buffer_mode();
                            if updated.buffer_mode == BufferMode::Manual {
                                let Some(value) = window.buffer_value() else {
                                    window.save_feedback(locale.text(
                                        "Enter an integer from 15 to 400 ms.",
                                        "请输入 15–400 ms 之间的整数。",
                                    ));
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
                                    window.save_feedback(locale.text(
                                        "Saved. Applies to the next connection.",
                                        "已保存，下次连接生效。",
                                    ));
                                    dirty = true;
                                }
                                Err(error) => {
                                    window.save_feedback(locale.text(
                                        "Could not save. See the diagnostic log and try again.",
                                        "保存失败，请查看日志后重试。",
                                    ));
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
                            DiscoveryStatus::Empty
                        } else {
                            DiscoveryStatus::Ready
                        };
                        device
                    }
                    Err(error) => {
                        state.log.write(format!("mDNS discovery failed: {error:#}"));
                        discovery_status = DiscoveryStatus::Failed;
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
                        connection = Connection::Failed(ConnectionFailure::MissingReceiver);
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
                        connection = Connection::Failed(ConnectionFailure::Worker);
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
                    discovery_status = DiscoveryStatus::Searching;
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
                    .unwrap_or(locale.text("None selected", "未选择"));
                let label = connection.label(*locale);
                let detail = if matches!(connection, Connection::Disconnected) {
                    discovery_status.text(*locale).into()
                } else {
                    connection.detail(*locale)
                };
                let can_disconnect = job
                    .as_ref()
                    .is_some_and(|job| !job.stop.load(Ordering::Relaxed))
                    || pending.is_some();
                window.render(
                    *locale,
                    target,
                    label,
                    &detail,
                    can_disconnect,
                    &connection.buffer_summary(&config, *locale),
                );
                disconnect.set_enabled(can_disconnect);
                let summary = match &connection {
                    Connection::Connected {
                        mode, buffer_ms, ..
                    } => {
                        format!(
                            "{label} · {} · {target}",
                            describe_buffer(*mode, *buffer_ms, *locale)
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

pub fn show_error(locale: Locale, detail: &str) {
    let title: Vec<u16> = "HomePod Cast Rust\0".encode_utf16().collect();
    let summary = locale.text(
        "HomePod Cast Rust encountered an error.",
        "HomePod Cast Rust 发生错误。",
    );
    let message: Vec<u16> = format!("{summary}\n\n{detail}")
        .encode_utf16()
        .chain([0])
        .collect();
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
