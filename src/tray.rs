use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, Ordering},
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
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::SystemInformation::{GetSystemDirectoryW, GetWindowsDirectoryW};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use windows_sys::Win32::UI::Shell::{
    NIF_INFO, NIIF_INFO, NIIF_RESPECT_QUIET_TIME, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
    ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MB_ICONERROR, MB_OK, MSG, MessageBoxW, PM_REMOVE, PeekMessageW,
    SW_SHOWNORMAL, SetProcessDPIAware, TranslateMessage, WM_QUIT,
};
use windows_sys::w;

use crate::control::{Request, Server};
use crate::diagnostics::{self, Phase, Trace};
use crate::discovery::{self, Device};
use crate::locale::UiLocale;
use crate::state::{self, BufferMode, Config, Log, State, StreamMode};
use crate::stream::{self, Authorization, Busy, Source, StreamEvent};
use crate::update::{
    self, CheckOutcome, ReleaseInfo, SemVer, UpdatePhase, UpdateTracker, VerifiedDownload,
};
use crate::window::{
    Action, DeviceRow, MainWindow, StatusTone, UpdateBanner, ViewState, brand_icon_rgba,
};

#[cfg(test)]
#[path = "tray_tests.rs"]
mod tests;

type Scan = Arc<dyn Fn() -> Result<Vec<Device>> + Send + Sync>;
type UpdateChecker = Arc<dyn Fn(&SemVer) -> Result<CheckOutcome> + Send + Sync>;
type UpdateDownloader =
    Arc<dyn Fn(&Path, &ReleaseInfo, &AtomicBool) -> Result<VerifiedDownload> + Send + Sync>;
type UpdateNotifier = Arc<dyn Fn(HWND, u32, &str, &str) + Send + Sync>;
type UrlOpener = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;
type FolderOpener = Arc<dyn Fn(&Path) -> Result<()> + Send + Sync>;

static TRAY_ICON_SEQ: AtomicU32 = AtomicU32::new(1);
const CONTROL_STOP_TIMEOUT: Duration = Duration::from_millis(1_500);
const JOB_STOP_TIMEOUT: Duration = Duration::from_secs(5);
const UPDATE_STOP_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub struct TeardownIncomplete(pub String);

impl std::fmt::Display for TeardownIncomplete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "tray teardown did not finish within budget: {}", self.0)
    }
}

impl std::error::Error for TeardownIncomplete {}

#[derive(Clone, Debug)]
enum PendingConnect {
    Device(Device),
    RescanTarget,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TargetTransition {
    AlreadyActive,
    Switch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StreamModeTransition {
    Unchanged,
    SavedOnly,
    Reconnect,
    UpdatePending,
}

fn reduce_select_target(
    config: &mut Config,
    auto_pending: &mut bool,
    pending: &mut Option<PendingConnect>,
    job_active: bool,
    device: &Device,
    force_reconnect: bool,
    mut persist: impl FnMut(&Config) -> Result<()>,
) -> Result<TargetTransition> {
    let already_active =
        config.target.as_deref() == Some(device.id.as_str()) && (pending.is_some() || job_active);
    if !force_reconnect && already_active {
        *auto_pending = false;
        return Ok(TargetTransition::AlreadyActive);
    }
    if config.target.as_deref() != Some(device.id.as_str()) {
        let mut updated = config.clone();
        updated.target = Some(device.id.clone());
        // Persist BEFORE stopping active job or mutating live state.
        persist(&updated)?;
        *config = updated;
    }
    *auto_pending = false;
    *pending = Some(PendingConnect::Device(device.clone()));
    Ok(TargetTransition::Switch)
}

fn reduce_toggle_auto_connect(
    config: &mut Config,
    auto_pending: &mut bool,
    enabled: bool,
    mut persist: impl FnMut(&Config) -> Result<()>,
) -> Result<bool> {
    if config.auto_connect == enabled {
        *auto_pending &= enabled;
        return Ok(false);
    }
    let mut updated = config.clone();
    updated.auto_connect = enabled;
    persist(&updated)?;
    *config = updated;
    *auto_pending &= enabled;
    Ok(true)
}

fn reduce_toggle_reconnect(
    config: &mut Config,
    enabled: bool,
    mut persist: impl FnMut(&Config) -> Result<()>,
) -> Result<bool> {
    if config.reconnect == enabled {
        return Ok(false);
    }
    let mut updated = config.clone();
    updated.reconnect = enabled;
    persist(&updated)?;
    *config = updated;
    Ok(true)
}

fn reduce_toggle_update_check(
    config: &mut Config,
    enabled: bool,
    mut persist: impl FnMut(&Config) -> Result<()>,
) -> Result<bool> {
    if config.update_check == enabled {
        return Ok(false);
    }
    let mut updated = config.clone();
    updated.update_check = enabled;
    persist(&updated)?;
    *config = updated;
    Ok(true)
}

fn reduce_set_stream_mode(
    config: &mut Config,
    mode: StreamMode,
    mut persist: impl FnMut(&Config) -> Result<()>,
) -> Result<bool> {
    if config.stream_mode == mode {
        return Ok(false);
    }
    let mut updated = config.clone();
    updated.stream_mode = mode;
    persist(&updated)?;
    *config = updated;
    Ok(true)
}

fn reduce_switch_stream_mode(
    config: &mut Config,
    pending: &mut Option<PendingConnect>,
    job_active: bool,
    disconnect_requested: bool,
    active_device: Option<&Device>,
    mode: StreamMode,
    persist: impl FnMut(&Config) -> Result<()>,
) -> Result<StreamModeTransition> {
    if !reduce_set_stream_mode(config, mode, persist)? {
        return Ok(StreamModeTransition::Unchanged);
    }
    if disconnect_requested {
        return Ok(StreamModeTransition::SavedOnly);
    }
    if pending.is_some() {
        return Ok(StreamModeTransition::UpdatePending);
    }
    if job_active && config.target.is_some() {
        let target = match active_device {
            Some(device) => PendingConnect::Device(device.clone()),
            None => PendingConnect::RescanTarget,
        };
        *pending = Some(target);
        return Ok(StreamModeTransition::Reconnect);
    }
    Ok(StreamModeTransition::SavedOnly)
}

fn target_device<'a>(rooms: &'a RoomMenu, config: &Config) -> Option<&'a Device> {
    let target = config.target.as_deref()?;
    rooms
        .items
        .iter()
        .find(|(_, device)| device.id.eq_ignore_ascii_case(target))
        .map(|(_, device)| device)
}

#[allow(clippy::too_many_arguments)]
fn apply_stream_mode_transition(
    transition: StreamModeTransition,
    config: &Config,
    next_buffer: &Mutex<(StreamMode, BufferMode, u32)>,
    mode_buffered: &CheckMenuItem,
    mode_realtime: &CheckMenuItem,
    window: &MainWindow,
    job: &Option<Job>,
    connection: &mut Connection,
    log: &Log,
    dirty: &mut bool,
    locale: UiLocale,
) -> bool {
    *next_buffer
        .lock()
        .unwrap_or_else(|error| error.into_inner()) =
        (config.stream_mode, config.buffer_mode, config.buffer_ms);
    mode_buffered.set_checked(config.stream_mode == StreamMode::Buffered);
    mode_realtime.set_checked(config.stream_mode == StreamMode::Realtime);
    window.sync_stream_mode(config);
    match transition {
        StreamModeTransition::Unchanged => false,
        StreamModeTransition::SavedOnly => {
            window.save_feedback(locale.pick(
                "已保存，下次连接生效。",
                "Saved. Takes effect on next connection.",
            ));
            *dirty = true;
            false
        }
        StreamModeTransition::UpdatePending => {
            log.write(format!(
                "stream_mode updated to {:?} for pending reconnect",
                config.stream_mode
            ));
            window.save_feedback(
                locale.pick("已切换模式，正在重新连接…", "Mode changed. Reconnecting…"),
            );
            *dirty = true;
            true
        }
        StreamModeTransition::Reconnect => {
            log.write(format!(
                "stream_mode switched to {:?}; reconnecting active session",
                config.stream_mode
            ));
            if let Some(active) = job {
                active.request_stop();
                *connection = Connection::Disconnecting;
            }
            window.save_feedback(
                locale.pick("已切换模式，正在重新连接…", "Mode changed. Reconnecting…"),
            );
            *dirty = true;
            true
        }
    }
}

#[derive(Clone)]
struct UpdateHooks {
    check: UpdateChecker,
    download: UpdateDownloader,
    notify: UpdateNotifier,
    open_url: UrlOpener,
    open_folder: FolderOpener,
}

impl UpdateHooks {
    fn live() -> Self {
        Self {
            check: Arc::new(update::fetch_latest_release),
            download: Arc::new(update::download_verified_release_cancellable),
            notify: Arc::new(|hwnd, icon_id, title, body| {
                let _ = show_tray_balloon(hwnd, icon_id, title, body);
            }),
            open_url: Arc::new(open_release_url),
            open_folder: Arc::new(open_downloaded_update),
        }
    }
}

enum Connection {
    Disconnected,
    Connecting(StreamMode, BufferMode, u32),
    Connected {
        stream_mode: StreamMode,
        mode: BufferMode,
        buffer_ms: u32,
        name: String,
    },
    Retry(String),
    Disconnecting,
    Failed(String),
}

impl Connection {
    fn label(&self, locale: UiLocale) -> &str {
        match self {
            Self::Disconnected => locale.pick("已断开", "Disconnected"),
            Self::Connecting(..) => locale.pick("正在连接…", "Connecting…"),
            Self::Connected { .. } => {
                locale.pick("已连接 · 正在发送音频", "Connected · Streaming audio")
            }
            Self::Retry(_) => locale.pick("等待重连", "Waiting to reconnect"),
            Self::Disconnecting => locale.pick("正在断开…", "Disconnecting…"),
            Self::Failed(_) => locale.pick("连接失败", "Connection failed"),
        }
    }

    fn snapshot(&self) -> Value {
        let (phase, stream_mode, mode, effective_ms) = match self {
            Self::Disconnected => ("disconnected", None, None, None),
            Self::Connecting(stream_mode, mode, _) => (
                "connecting",
                Some(*stream_mode),
                (*stream_mode == StreamMode::Realtime).then_some(*mode),
                None,
            ),
            Self::Connected {
                stream_mode,
                mode,
                buffer_ms,
                ..
            } => (
                "streaming",
                Some(*stream_mode),
                (*stream_mode == StreamMode::Realtime).then_some(*mode),
                Some(*buffer_ms),
            ),
            Self::Retry(_) => ("retry_wait", None, None, None),
            Self::Disconnecting => ("disconnecting", None, None, None),
            Self::Failed(_) => ("failed", None, None, None),
        };
        json!({
            "phase": phase,
            "stream_mode": stream_mode,
            "buffer_mode": mode,
            "effective_buffer_ms": effective_ms
        })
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

    fn header_pill(&self, locale: UiLocale) -> String {
        match self {
            Self::Connected {
                stream_mode: StreamMode::Buffered,
                ..
            } => locale.pick("稳连缓冲 · 2s", "Buffered · 2s").into(),
            Self::Connected {
                stream_mode: StreamMode::Realtime,
                buffer_ms,
                ..
            } => {
                if locale.is_english() {
                    format!("Streaming · {buffer_ms} ms")
                } else {
                    format!("实时传输 · {buffer_ms} ms")
                }
            }
            Self::Connecting(..) => locale.pick("正在连接", "Connecting").into(),
            Self::Retry(_) => locale.pick("等待重连", "Reconnecting").into(),
            Self::Disconnecting => locale.pick("正在断开", "Disconnecting").into(),
            Self::Failed(_) => locale.pick("连接异常", "Connection Error").into(),
            Self::Disconnected => locale.pick("待机", "Ready").into(),
        }
    }

    fn buffer_summary(&self, config: &Config, locale: UiLocale) -> String {
        if locale.is_english() {
            let saved = match config.stream_mode {
                StreamMode::Buffered => "Stable Mode (2s Buffer · TCP)".into(),
                StreamMode::Realtime => match config.buffer_mode {
                    BufferMode::Auto => "Auto buffer".into(),
                    BufferMode::Manual => {
                        describe_buffer(config.buffer_mode, config.buffer_ms, locale)
                    }
                },
            };
            return match self {
                Self::Connecting(StreamMode::Buffered, _, _) => {
                    format!(
                        "This connection: Stable Mode (2s Buffer · TCP).\nNext connection: {saved}."
                    )
                }
                Self::Connecting(StreamMode::Realtime, BufferMode::Auto, _) => {
                    format!("This connection: Auto buffer.\nNext connection: {saved}.")
                }
                Self::Connecting(StreamMode::Realtime, mode, ms) => format!(
                    "This connection: {}.\nNext connection: {saved}.",
                    describe_buffer(*mode, *ms, locale)
                ),
                Self::Connected {
                    stream_mode: StreamMode::Buffered,
                    ..
                } => format!(
                    "Current session · Stable Mode (2s Buffer · TCP)\nNext connection: {saved}."
                ),
                Self::Connected {
                    stream_mode: StreamMode::Realtime,
                    mode,
                    buffer_ms,
                    ..
                } => format!(
                    "Current session · {}\nNext connection: {saved}.",
                    describe_buffer(*mode, *buffer_ms, locale),
                ),
                _ if config.stream_mode == StreamMode::Buffered => format!(
                    "TCP 2s buffered streaming (UDP buffer applies to Low-Latency Mode).\nNext connection: {saved}."
                ),
                _ => format!("Next connection: {saved}."),
            };
        }
        let saved = match config.stream_mode {
            StreamMode::Buffered => "稳连模式 (2s 缓冲 · TCP)".into(),
            StreamMode::Realtime => match config.buffer_mode {
                BufferMode::Auto => "自动缓冲".into(),
                BufferMode::Manual => describe_buffer(config.buffer_mode, config.buffer_ms, locale),
            },
        };
        match self {
            Self::Connecting(StreamMode::Buffered, _, _) => {
                format!("本次连接使用稳连模式 (2s 缓冲 · TCP)。\n下次连接使用{saved}。")
            }
            Self::Connecting(StreamMode::Realtime, BufferMode::Auto, _) => {
                format!("本次连接使用自动缓冲。\n下次连接使用{saved}。")
            }
            Self::Connecting(StreamMode::Realtime, mode, ms) => format!(
                "本次连接使用{}。\n下次连接使用{saved}。",
                describe_buffer(*mode, *ms, locale)
            ),
            Self::Connected {
                stream_mode: StreamMode::Buffered,
                ..
            } => format!("当前会话 · 稳连模式 (2s 缓冲 · TCP)\n下次连接使用{saved}。"),
            Self::Connected {
                stream_mode: StreamMode::Realtime,
                mode,
                buffer_ms,
                ..
            } => format!(
                "当前会话 · {}\n下次连接使用{saved}。",
                describe_buffer(*mode, *buffer_ms, locale),
            ),
            _ if config.stream_mode == StreamMode::Buffered => {
                format!(
                    "稳连模式使用 TCP 2s 缓冲（手动/自动 UDP 缓冲仅用于低延迟模式）。\n下次连接使用{saved}。"
                )
            }
            _ => format!("下次连接使用{saved}。"),
        }
    }
}

fn describe_buffer(mode: BufferMode, ms: u32, locale: UiLocale) -> String {
    if locale.is_english() {
        return match mode {
            BufferMode::Auto => format!("Auto buffer {ms} ms"),
            BufferMode::Manual => format!("Manual buffer {ms} ms"),
        };
    }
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

    fn stop_bounded(self, timeout: Duration) -> Result<bool> {
        self.request_stop();
        let deadline = Instant::now() + timeout;
        while !self.worker.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if self.worker.is_finished() {
            self.worker
                .join()
                .map_err(|_| anyhow::anyhow!("stream worker panicked during tray cleanup"))?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start(
        root: PathBuf,
        log: Log,
        trace: Trace,
        config: Config,
        first_device: Option<Device>,
        next_buffer: Arc<Mutex<(StreamMode, BufferMode, u32)>>,
        scan: Scan,
        global_stop: Arc<AtomicBool>,
        locale: UiLocale,
        #[cfg(test)] ptp_ports: Option<crate::ptp::PtpPorts>,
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
                let is_stopping =
                    || stop_signal.load(Ordering::Relaxed) || global_stop.load(Ordering::Relaxed);
                let status = |connection: Connection| {
                    log.write(format!(
                        "{} · {} {}",
                        connection.label(locale),
                        target,
                        connection.detail()
                    ));
                    let _ = send.send(connection);
                };
                let credentials = match state::load_credentials(&root, &target) {
                    Ok(credentials) => credentials,
                    Err(error) => {
                        status(Connection::Failed(format!(
                            "{} · {error:#}",
                            locale.pick("读取配对失败", "Failed to load pairing")
                        )));
                        return;
                    }
                };
                let mut config = config;
                let mut receiver = first_device;
                let mut retry = Duration::from_secs(2);
                while !is_stopping() {
                    (config.stream_mode, config.buffer_mode, config.buffer_ms) = *next_buffer
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    let trace = trace.attempt(Source::Loopback.diagnostic_mode(&config));
                    trace.event(Phase::Connecting, None);
                    status(Connection::Connecting(
                        config.stream_mode,
                        config.buffer_mode,
                        config.buffer_ms,
                    ));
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
                    if is_stopping() {
                        break;
                    }
                    let connected_at = std::cell::Cell::new(None);
                    let attempt = candidate
                        .inspect_err(|_| trace.event(Phase::DiscoveryFailed, None))
                        .and_then(|candidate| {
                            let runtime = stream::Runtime {
                                stop: &stop_signal,
                                log: &log,
                                trace: &trace,
                            };
                            let on_event = |event| {
                                let buffer_ms = match event {
                                    StreamEvent::Ready(ms) => {
                                        connected_at.set(Some(Instant::now()));
                                        log.write(format!(
                                            "{} · {target}",
                                            locale.pick(
                                                "已连接 · 正在发送音频",
                                                "Connected · Streaming audio"
                                            )
                                        ));
                                        ms
                                    }
                                    StreamEvent::Buffer(ms) => ms,
                                };
                                let _ = send.send(Connection::Connected {
                                    stream_mode: config.stream_mode,
                                    mode: config.buffer_mode,
                                    buffer_ms,
                                    name: candidate.name.clone(),
                                });
                            };
                            #[cfg(test)]
                            if let Some(ports) = ptp_ports {
                                return stream::run_with_ptp_ports(
                                    &candidate,
                                    &config,
                                    credentials.as_ref(),
                                    Source::Loopback,
                                    runtime,
                                    ports,
                                    on_event,
                                );
                            }
                            stream::run(
                                &candidate,
                                &config,
                                credentials.as_ref(),
                                Source::Loopback,
                                runtime,
                                on_event,
                            )
                        });
                    if is_stopping() {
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
                            locale
                                .pick(
                                    "需要接收端允许的 AirPlay 配对 · 见日志与 pair 命令",
                                    "AirPlay pairing required · See log and pair command",
                                )
                                .into(),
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
                        locale
                            .pick(
                                "设备正在播放，等待空闲",
                                "Receiver is busy, waiting for idle",
                            )
                            .to_string()
                    } else {
                        format!("{} · {error:#}", locale.pick("连接中断", "Connection lost"))
                    };
                    status(Connection::Retry(if locale.is_english() {
                        format!("{message}, retrying in {} s", retry.as_secs())
                    } else {
                        format!("{message}，{} 秒后重试", retry.as_secs())
                    }));
                    trace.event(Phase::RetryScheduled, Some(retry));
                    let until = Instant::now() + retry;
                    while Instant::now() < until
                        && !is_stopping()
                        && retry_enabled.load(Ordering::Relaxed)
                    {
                        thread::park_timeout(Duration::from_millis(100));
                    }
                    if !retry_enabled.load(Ordering::Relaxed) || is_stopping() {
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

fn default_diagnostics_note(enabled: bool, locale: UiLocale) -> String {
    if enabled {
        locale
            .pick(
                "本地滚动记录 · 不采集音频",
                "Local rolling log · No audio saved",
            )
            .to_string()
    } else {
        locale
            .pick("断音诊断暂不可用", "Dropout diagnostics unavailable")
            .to_string()
    }
}

pub fn run(state: &State, config: Config, show_window: bool) -> Result<()> {
    let locale = config.language.current();
    run_with_scan(
        state,
        config,
        show_window,
        Arc::new(|| discovery::scan(crate::SCAN_TIME)),
        UpdateHooks::live(),
        locale,
        #[cfg(test)]
        None,
        #[cfg(test)]
        None,
    )
    .context(locale.pick(
        "HomePod SoundBridge 无法运行。",
        "HomePod SoundBridge could not run.",
    ))
}

#[allow(clippy::too_many_arguments)]
fn run_with_scan(
    state: &State,
    mut config: Config,
    show_window: bool,
    scan: Scan,
    update_hooks: UpdateHooks,
    mut locale: UiLocale,
    #[cfg(test)] menu_commands: Option<mpsc::Sender<tests::MenuCommands>>,
    #[cfg(test)] ptp_ports: Option<crate::ptp::PtpPorts>,
) -> Result<()> {
    unsafe { SetProcessDPIAware() };
    let window = MainWindow::new(&state.root, &config, state.log.clone(), locale)?;
    let menu = Menu::new();
    let status = MenuItem::new(locale.pick("已断开", "Disconnected"), false, None);
    let open = MenuItem::new(locale.pick("打开主窗口", "Open Main Window"), true, None);
    let refresh_item = MenuItem::new(locale.pick("刷新设备", "Refresh Devices"), true, None);
    let disconnect = MenuItem::new(locale.pick("断开", "Disconnect"), false, None);
    let mode_submenu = Submenu::new(locale.pick("传输模式", "Streaming Mode"), true);
    let mode_buffered = CheckMenuItem::new(
        locale.pick("稳连模式 (2s 缓冲)", "Stable Mode (2s Buffer)"),
        true,
        config.stream_mode == StreamMode::Buffered,
        None,
    );
    let mode_realtime = CheckMenuItem::new(
        locale.pick("低延迟模式 (实时)", "Low-Latency Mode (Realtime)"),
        true,
        config.stream_mode == StreamMode::Realtime,
        None,
    );
    mode_submenu.append_items(&[&mode_buffered, &mode_realtime])?;
    let auto = CheckMenuItem::new(
        locale.pick("启动此程序时自动连接", "Auto-connect on launch"),
        true,
        config.auto_connect,
        None,
    );
    let retry = CheckMenuItem::new(
        locale.pick("断线重连", "Auto-reconnect on drop"),
        true,
        config.reconnect,
        None,
    );
    let auto_update = CheckMenuItem::new(
        locale.pick("自动检查更新", "Auto-check for updates"),
        true,
        config.update_check,
        None,
    );
    let check_update = MenuItem::new(locale.pick("检查更新", "Check for Updates"), true, None);
    let logs = MenuItem::new(locale.pick("打开日志目录", "Open Logs Folder"), true, None);
    let mark = MenuItem::new(
        locale.pick("标记刚才的断音", "Mark Recent Dropout"),
        state.trace.enabled(),
        None,
    );
    let report = MenuItem::new(
        locale.pick("查看断音诊断摘要", "View Dropout Summary"),
        true,
        None,
    );
    let quit = MenuItem::new(locale.pick("退出", "Quit"), true, None);
    let mut rooms = RoomMenu {
        submenu: Submenu::new(locale.pick("连接到 HomePod", "Connect to HomePod"), true),
        items: Vec::new(),
        empty: MenuItem::new(
            locale.pick("尚未发现 HomePod", "No HomePods Found"),
            false,
            None,
        ),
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
        &mode_submenu,
        &auto,
        &retry,
        &auto_update,
        &PredefinedMenuItem::separator(),
        &check_update,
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
        let mode_popup = mode_submenu.hpopupmenu() as _;
        // check_update, separator, mark, report, logs and quit are appended at the end.
        let count = unsafe { GetMenuItemCount(popup) };
        unsafe {
            [
                GetMenuItemID(popup, count - 6),
                GetMenuItemID(popup, count - 4),
                GetMenuItemID(popup, count - 3),
                GetMenuItemID(popup, count - 1),
                GetMenuItemID(mode_popup, 0),
                GetMenuItemID(mode_popup, 1),
            ]
        }
    };
    let tray_icon_id = TRAY_ICON_SEQ.fetch_add(1, Ordering::Relaxed);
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
            check_update: menu_ids[0],
            mark: menu_ids[1],
            report: menu_ids[2],
            quit: menu_ids[3],
            mode_buffered: menu_ids[4],
            mode_realtime: menu_ids[5],
        })?;
    }
    let mut control = Server::start(&state.root)?;
    let (updates, events) = mpsc::channel();
    let next_buffer = Arc::new(Mutex::new((
        config.stream_mode,
        config.buffer_mode,
        config.buffer_ms,
    )));
    let global_stop = Arc::new(AtomicBool::new(false));
    let update_download_cancel = Arc::new(AtomicBool::new(false));
    {
        let session_stop = global_stop.clone();
        let download_stop = update_download_cancel.clone();
        window.set_on_session_end(move || {
            session_stop.store(true, Ordering::Release);
            download_stop.store(true, Ordering::Release);
        });
    }
    let mut auto_pending = config.auto_connect;
    let mut scanning = true;
    let mut job: Option<Job> = None;
    let mut pending = None;
    let mut connection = Connection::Disconnected;
    let mut target_name = None;
    let mut diag_note = default_diagnostics_note(state.trace.enabled(), locale);
    let mut dirty = true;
    let mut mark_result = None;
    let mut report_result = None;
    let mut control_mark: Option<(mpsc::Sender<Result<Value>>, u64)> = None;
    let mut control_report: Option<mpsc::Sender<Result<Value>>> = None;
    let mut discovery_result = "pending";
    let mut update_tracker = UpdateTracker::new(
        SemVer::current(),
        config.update_check,
        config.last_notified_version.clone(),
        Instant::now(),
    );
    let mut update_check_task: Option<(mpsc::Receiver<Result<CheckOutcome>>, JoinHandle<()>)> =
        None;
    let mut update_download_task: Option<(
        mpsc::Receiver<Result<VerifiedDownload>>,
        JoinHandle<()>,
    )> = None;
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
                        Action::SetLanguage(language) => {
                            if config.language != language {
                                let mut updated = config.clone();
                                updated.language = language;
                                if let Err(error) = state.save_config(&updated) {
                                    state.log.write(format!("save language failed: {error:#}"));
                                    window.sync_language_choice(config.language);
                                    diag_note = locale.pick(
                                        "无法保存语言设置。请查看诊断日志后重试。",
                                        "Could not save the language setting. Check the diagnostic log and try again.",
                                    ).into();
                                    dirty = true;
                                    continue;
                                }
                                config = updated;
                            }
                            locale = language.current();
                            window.set_language(locale, language);
                            open.set_text(locale.pick("打开主窗口", "Open Main Window"));
                            refresh_item.set_text(locale.pick("刷新设备", "Refresh Devices"));
                            disconnect.set_text(locale.pick("断开", "Disconnect"));
                            mode_submenu.set_text(locale.pick("传输模式", "Streaming Mode"));
                            mode_buffered.set_text(
                                locale.pick("稳连模式 (2s 缓冲)", "Stable Mode (2s Buffer)"),
                            );
                            mode_realtime.set_text(
                                locale.pick("低延迟模式 (实时)", "Low-Latency Mode (Realtime)"),
                            );
                            auto.set_text(
                                locale.pick("启动此程序时自动连接", "Auto-connect on launch"),
                            );
                            retry.set_text(locale.pick("断线重连", "Auto-reconnect on drop"));
                            auto_update
                                .set_text(locale.pick("自动检查更新", "Auto-check for updates"));
                            logs.set_text(locale.pick("打开日志目录", "Open Logs Folder"));
                            quit.set_text(locale.pick("退出", "Quit"));
                            rooms
                                .submenu
                                .set_text(locale.pick("连接到 HomePod", "Connect to HomePod"));
                            rooms
                                .empty
                                .set_text(locale.pick("尚未发现 HomePod", "No HomePods Found"));
                            let marking =
                                locale.pick("正在保存断音标记…", "Saving dropout marker…");
                            let reporting =
                                locale.pick("正在生成断音诊断摘要…", "Generating dropout summary…");
                            mark.set_text(if mark_result.is_some() {
                                marking
                            } else {
                                locale.pick("标记刚才的断音", "Mark Recent Dropout")
                            });
                            report.set_text(if report_result.is_some() {
                                reporting
                            } else {
                                locale.pick("查看断音诊断摘要", "View Dropout Summary")
                            });
                            diag_note = if report_result.is_some() {
                                reporting.into()
                            } else if mark_result.is_some() {
                                marking.into()
                            } else {
                                default_diagnostics_note(state.trace.enabled(), locale)
                            };
                            dirty = true;
                        }
                        Action::Disconnect => disconnect_requested = true,
                        Action::RefreshDevices => {
                            if !scanning {
                                refresh(scan.clone(), updates.clone())?;
                                scanning = true;
                                refresh_item.set_enabled(false);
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
                                let device = device.clone();
                                let job_active = job
                                    .as_ref()
                                    .is_some_and(|j| !j.stop.load(Ordering::Relaxed));
                                match reduce_select_target(
                                    &mut config,
                                    &mut auto_pending,
                                    &mut pending,
                                    job_active,
                                    &device,
                                    false,
                                    |updated| state.save_config(updated),
                                ) {
                                    Ok(TargetTransition::Switch) => {
                                        disconnect_requested = false;
                                        target_name = Some(device.name.clone());
                                        rooms.mark(&device.id);
                                        if let Some(active) = &job {
                                            active.request_stop();
                                            connection = Connection::Disconnecting;
                                        }
                                        dirty = true;
                                    }
                                    Ok(TargetTransition::AlreadyActive) => {}
                                    Err(error) => {
                                        state.log.write(format!(
                                            "save selected target failed: {error:#}"
                                        ));
                                        diag_note = format!(
                                            "{} · {error}",
                                            locale.pick("保存配置失败", "Failed to save config")
                                        );
                                        dirty = true;
                                    }
                                }
                            }
                        }
                        Action::ToggleAutoConnect(enabled) => {
                            match reduce_toggle_auto_connect(
                                &mut config,
                                &mut auto_pending,
                                enabled,
                                |updated| state.save_config(updated),
                            ) {
                                Ok(true) => {
                                    auto.set_checked(config.auto_connect);
                                    dirty = true;
                                }
                                Ok(false) => {}
                                Err(error) => {
                                    state
                                        .log
                                        .write(format!("save auto_connect failed: {error:#}"));
                                    auto.set_checked(config.auto_connect);
                                    window.sync_options(&config);
                                    diag_note = format!(
                                        "{} · {error}",
                                        locale.pick("保存配置失败", "Failed to save config")
                                    );
                                    dirty = true;
                                }
                            }
                        }
                        Action::ToggleReconnect(enabled) => {
                            match reduce_toggle_reconnect(&mut config, enabled, |updated| {
                                state.save_config(updated)
                            }) {
                                Ok(true) => {
                                    retry.set_checked(config.reconnect);
                                    if let Some(job) = &job {
                                        job.reconnect.store(config.reconnect, Ordering::Relaxed);
                                        job.worker.thread().unpark();
                                    }
                                    dirty = true;
                                }
                                Ok(false) => {}
                                Err(error) => {
                                    state.log.write(format!("save reconnect failed: {error:#}"));
                                    retry.set_checked(config.reconnect);
                                    window.sync_options(&config);
                                    diag_note = format!(
                                        "{} · {error}",
                                        locale.pick("保存配置失败", "Failed to save config")
                                    );
                                    dirty = true;
                                }
                            }
                        }
                        Action::MarkDropout => {
                            if mark_result.is_none() && state.trace.enabled() {
                                match state.trace.mark(diagnostics::utc_ms()) {
                                    Ok(result) => {
                                        mark_result = Some(result);
                                        let msg = locale
                                            .pick("正在保存断音标记…", "Saving dropout marker…");
                                        mark.set_text(msg);
                                        diag_note = msg.into();
                                    }
                                    Err(error) => {
                                        let msg = format!(
                                            "{} · {error}",
                                            locale.pick("保存失败", "Save failed")
                                        );
                                        mark.set_text(&msg);
                                        diag_note = msg;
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
                                        let msg = locale.pick(
                                            "正在生成断音诊断摘要…",
                                            "Generating dropout summary…",
                                        );
                                        report.set_text(msg);
                                        diag_note = msg.into();
                                    }
                                    Err(error) => {
                                        let msg = format!(
                                            "{} · {error}",
                                            locale.pick("生成失败", "Generation failed")
                                        );
                                        report.set_text(&msg);
                                        diag_note = msg;
                                    }
                                }
                                dirty = true;
                            }
                        }
                        Action::OpenLogs => {
                            if let Err(error) = open_logs(state) {
                                state.log.write(format!("open diagnostic folder: {error}"));
                                diag_note = format!(
                                    "{} · {error}",
                                    locale.pick("打开日志失败", "Could not open logs")
                                );
                                dirty = true;
                            }
                        }
                        Action::SelectStreamMode(mode) => {
                            let job_active = job
                                .as_ref()
                                .is_some_and(|active| !active.stop.load(Ordering::Relaxed));
                            let active_device = target_device(&rooms, &config).cloned();
                            match reduce_switch_stream_mode(
                                &mut config,
                                &mut pending,
                                job_active,
                                disconnect_requested,
                                active_device.as_ref(),
                                mode,
                                |updated| state.save_config(updated),
                            ) {
                                Ok(transition) => {
                                    let _ = apply_stream_mode_transition(
                                        transition,
                                        &config,
                                        &next_buffer,
                                        &mode_buffered,
                                        &mode_realtime,
                                        &window,
                                        &job,
                                        &mut connection,
                                        &state.log,
                                        &mut dirty,
                                        locale,
                                    );
                                }
                                Err(error) => {
                                    state
                                        .log
                                        .write(format!("save stream_mode failed: {error:#}"));
                                    window.sync_stream_mode(&config);
                                    window.save_feedback(locale.pick(
                                        "保存失败，请查看日志后重试。",
                                        "Failed to save. Check the log and try again.",
                                    ));
                                    dirty = true;
                                }
                            }
                        }
                        Action::SaveBuffer => {
                            let mut updated = config.clone();
                            updated.buffer_mode = window.buffer_mode();
                            if updated.buffer_mode == BufferMode::Manual {
                                let Some(value) = window.buffer_value() else {
                                    window.save_feedback(locale.pick(
                                        "请输入 15–400 ms 之间的整数。",
                                        "Enter a whole number between 15 and 400 ms.",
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
                                        (config.stream_mode, config.buffer_mode, config.buffer_ms);
                                    window.restore_manual_value(config.buffer_ms);
                                    window.save_feedback(locale.pick(
                                        "已保存，下次连接生效。",
                                        "Saved. Takes effect on next connection.",
                                    ));
                                    dirty = true;
                                }
                                Err(error) => {
                                    window.save_feedback(locale.pick(
                                        "保存失败，请查看日志后重试。",
                                        "Failed to save. Check the log and try again.",
                                    ));
                                    state.log.write(format!("save network buffer: {error:#}"));
                                }
                            }
                        }
                        Action::UpdatePrimary => {
                            if update_tracker.downloaded_path().is_some() {
                                match update_tracker.verify_before_reveal() {
                                    Ok(zip_path) => {
                                        if let Err(error) = (update_hooks.open_folder)(&zip_path) {
                                            state.log.write(format!(
                                                "open downloaded update folder: {error:#}"
                                            ));
                                        }
                                    }
                                    Err(error) => {
                                        state.log.write(format!(
                                            "verified update recheck failed before reveal: {error:#}"
                                        ));
                                        dirty = true;
                                    }
                                }
                            } else if update_download_task.is_none()
                                && let Some(release) = update_tracker.begin_download()
                            {
                                update_download_cancel.store(false, Ordering::Relaxed);
                                match start_update_download(
                                    update_hooks.download.clone(),
                                    state.root.clone(),
                                    release,
                                    update_download_cancel.clone(),
                                ) {
                                    Ok(task) => update_download_task = Some(task),
                                    Err(error) => {
                                        update_tracker.apply_download_result(Err(error));
                                    }
                                }
                                dirty = true;
                            }
                        }
                        Action::UpdateSecondary => {
                            if let Some(release) = update_tracker.available_release() {
                                if let Err(error) = (update_hooks.open_url)(&release.html_url) {
                                    state.log.write(format!("open release page: {error:#}"));
                                }
                            } else {
                                update_tracker.dismiss_notice();
                                dirty = true;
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
                        device
                    }
                    Err(error) => {
                        discovery_result = "failed";
                        state.log.write(format!("mDNS discovery failed: {error:#}"));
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
                            global_stop.clone(),
                            locale,
                            #[cfg(test)]
                            ptp_ports,
                        )?);
                        connection = Connection::Connecting(
                            config.stream_mode,
                            config.buffer_mode,
                            config.buffer_ms,
                        );
                    } else {
                        connection = Connection::Failed(
                            locale
                                .pick("未发现已选择的 HomePod。", "Saved HomePod was not found.")
                                .into(),
                        );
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
                        connection = Connection::Failed(
                            locale
                                .pick(
                                    "连接任务异常退出 · 请查看日志。",
                                    "Streaming worker exited unexpectedly · Check diagnostics log.",
                                )
                                .into(),
                        );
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
                    dirty = true;
                } else if event.id == *disconnect.id() {
                    disconnect_requested = true;
                } else if event.id == *mode_buffered.id() || event.id == *mode_realtime.id() {
                    let selected = if event.id == *mode_buffered.id() {
                        StreamMode::Buffered
                    } else {
                        StreamMode::Realtime
                    };
                    let job_active = job
                        .as_ref()
                        .is_some_and(|active| !active.stop.load(Ordering::Relaxed));
                    let active_device = target_device(&rooms, &config).cloned();
                    match reduce_switch_stream_mode(
                        &mut config,
                        &mut pending,
                        job_active,
                        disconnect_requested,
                        active_device.as_ref(),
                        selected,
                        |updated| state.save_config(updated),
                    ) {
                        Ok(transition) => {
                            let _ = apply_stream_mode_transition(
                                transition,
                                &config,
                                &next_buffer,
                                &mode_buffered,
                                &mode_realtime,
                                &window,
                                &job,
                                &mut connection,
                                &state.log,
                                &mut dirty,
                                locale,
                            );
                        }
                        Err(error) => {
                            state
                                .log
                                .write(format!("save stream_mode from menu failed: {error:#}"));
                            mode_buffered.set_checked(config.stream_mode == StreamMode::Buffered);
                            mode_realtime.set_checked(config.stream_mode == StreamMode::Realtime);
                            window.sync_stream_mode(&config);
                            diag_note = format!(
                                "{} · {error}",
                                locale.pick("保存配置失败", "Failed to save config")
                            );
                            dirty = true;
                        }
                    }
                } else if event.id == *auto.id() {
                    let enabled = auto.is_checked();
                    match reduce_toggle_auto_connect(
                        &mut config,
                        &mut auto_pending,
                        enabled,
                        |updated| state.save_config(updated),
                    ) {
                        Ok(_) => {
                            auto.set_checked(config.auto_connect);
                            window.sync_options(&config);
                            dirty = true;
                        }
                        Err(error) => {
                            state
                                .log
                                .write(format!("save auto_connect from menu failed: {error:#}"));
                            auto.set_checked(config.auto_connect);
                            window.sync_options(&config);
                            diag_note = format!(
                                "{} · {error}",
                                locale.pick("保存配置失败", "Failed to save config")
                            );
                            dirty = true;
                        }
                    }
                } else if event.id == *retry.id() {
                    let enabled = retry.is_checked();
                    match reduce_toggle_reconnect(&mut config, enabled, |updated| {
                        state.save_config(updated)
                    }) {
                        Ok(_) => {
                            retry.set_checked(config.reconnect);
                            window.sync_options(&config);
                            if let Some(job) = &job {
                                job.reconnect.store(config.reconnect, Ordering::Relaxed);
                                job.worker.thread().unpark();
                            }
                            dirty = true;
                        }
                        Err(error) => {
                            state
                                .log
                                .write(format!("save reconnect from menu failed: {error:#}"));
                            retry.set_checked(config.reconnect);
                            window.sync_options(&config);
                            diag_note = format!(
                                "{} · {error}",
                                locale.pick("保存配置失败", "Failed to save config")
                            );
                            dirty = true;
                        }
                    }
                } else if event.id == *auto_update.id() {
                    let enabled = auto_update.is_checked();
                    match reduce_toggle_update_check(&mut config, enabled, |updated| {
                        state.save_config(updated)
                    }) {
                        Ok(_) => {
                            auto_update.set_checked(config.update_check);
                            update_tracker.set_enabled(config.update_check, Instant::now());
                            dirty = true;
                        }
                        Err(error) => {
                            state
                                .log
                                .write(format!("save update_check from menu failed: {error:#}"));
                            auto_update.set_checked(config.update_check);
                            diag_note = format!(
                                "{} · {error}",
                                locale.pick("保存配置失败", "Failed to save config")
                            );
                            dirty = true;
                        }
                    }
                } else if event.id == *check_update.id() {
                    if update_tracker.available_release().is_some() {
                        let _ = update_tracker.reverify_downloaded_state();
                        window.show();
                        dirty = true;
                    } else if trigger_update_check(
                        true,
                        &mut update_tracker,
                        &mut update_check_task,
                        &update_download_task,
                        &update_hooks,
                        &state.log,
                    ) {
                        dirty = true;
                    }
                } else if event.id == *mark.id() && mark_result.is_none() {
                    match state.trace.mark(diagnostics::utc_ms()) {
                        Ok(result) => {
                            mark_result = Some(result);
                            let msg = locale.pick("正在保存断音标记…", "Saving dropout marker…");
                            mark.set_text(msg);
                            diag_note = msg.into();
                        }
                        Err(error) => {
                            let msg =
                                format!("{} · {error}", locale.pick("保存失败", "Save failed"));
                            mark.set_text(&msg);
                            diag_note = msg;
                        }
                    }
                    dirty = true;
                } else if event.id == *report.id() && report_result.is_none() {
                    match state.trace.report() {
                        Ok(result) => {
                            report_result = Some(result);
                            let msg =
                                locale.pick("正在生成断音诊断摘要…", "Generating dropout summary…");
                            report.set_text(msg);
                            diag_note = msg.into();
                        }
                        Err(error) => {
                            let msg = format!(
                                "{} · {error}",
                                locale.pick("生成失败", "Generation failed")
                            );
                            report.set_text(&msg);
                            diag_note = msg;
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
                    let device = device.clone();
                    let job_active = job
                        .as_ref()
                        .is_some_and(|j| !j.stop.load(Ordering::Relaxed));
                    match reduce_select_target(
                        &mut config,
                        &mut auto_pending,
                        &mut pending,
                        job_active,
                        &device,
                        false,
                        |updated| state.save_config(updated),
                    ) {
                        Ok(TargetTransition::Switch) => {
                            disconnect_requested = false;
                            target_name = Some(device.name.clone());
                            rooms.mark(&device.id);
                            if let Some(active) = &job {
                                active.request_stop();
                                connection = Connection::Disconnecting;
                            }
                            dirty = true;
                        }
                        Ok(TargetTransition::AlreadyActive) => {}
                        Err(error) => {
                            state
                                .log
                                .write(format!("save target from menu failed: {error:#}"));
                            diag_note = format!(
                                "{} · {error}",
                                locale.pick("保存配置失败", "Failed to save config")
                            );
                            dirty = true;
                        }
                    }
                }
            }
            if let Some(result) = diagnostic_result(&mut mark_result, locale) {
                match &result {
                    Ok(()) => {
                        mark.set_text(
                            locale.pick("已保存 · 再次标记断音", "Saved · Mark Another Dropout"),
                        );
                        diag_note = locale
                            .pick(
                                "已保存断音标记 · 约 30 秒后可看完整摘要",
                                "Marker saved · Full summary ready in ~30 s",
                            )
                            .into();
                    }
                    Err(error) => {
                        let msg = format!(
                            "{} · {error}",
                            locale.pick("标记未确认", "Marker unconfirmed")
                        );
                        mark.set_text(&msg);
                        diag_note = msg;
                    }
                }
                if let Some((reply, marked_at_ms)) = control_mark.take() {
                    let _ = reply.send(result.map(|()| json!({ "marked_at_ms": marked_at_ms })));
                }
                dirty = true;
            }
            if let Some(result) = diagnostic_result(&mut report_result, locale) {
                report.set_text(locale.pick("查看断音诊断摘要", "View Dropout Summary"));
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
                    Ok(()) => {
                        diag_note = locale
                            .pick("已打开断音诊断摘要", "Diagnostic summary opened")
                            .into();
                    }
                    Err(error) => {
                        let msg = format!(
                            "{} · {error}",
                            locale.pick("摘要未打开", "Could not open summary")
                        );
                        report.set_text(&msg);
                        diag_note = msg;
                    }
                }
                if let Some(reply) = control_report.take() {
                    let _ = reply.send(opened.map(|()| json!({ "opened": true })));
                }
                dirty = true;
            }
            if update_check_task.is_none()
                && update_download_task.is_none()
                && update_tracker.should_auto_check(Instant::now())
                && trigger_update_check(
                    false,
                    &mut update_tracker,
                    &mut update_check_task,
                    &update_download_task,
                    &update_hooks,
                    &state.log,
                )
            {
                dirty = true;
            }
            if let Some(result) = poll_task(&mut update_check_task, "update check worker exited") {
                match &result {
                    Ok(CheckOutcome::UpdateAvailable(release)) => {
                        state.log.write(format!(
                            "update check found {} (current v{}, verified_assets={})",
                            release.tag,
                            update_tracker.current(),
                            release.assets.is_some()
                        ));
                    }
                    Ok(CheckOutcome::UpToDate { latest, .. }) => {
                        state.log.write(format!(
                            "update check up to date (current v{}, latest={})",
                            update_tracker.current(),
                            latest
                                .as_ref()
                                .map(ToString::to_string)
                                .unwrap_or_else(|| "none".into())
                        ));
                    }
                    Err(error) => {
                        state.log.write(format!("update check failed: {error:#}"));
                    }
                }
                let reaction = update_tracker.apply_check_result(
                    result,
                    diagnostics::utc_ms(),
                    Instant::now(),
                );
                if let Some(version) = reaction.persist_notified_version {
                    config.last_notified_version = Some(version);
                    if let Err(error) = state.save_config(&config) {
                        state
                            .log
                            .write(format!("persist last_notified_version: {error:#}"));
                    }
                }
                if let Some(release) = reaction.notify_balloon {
                    let (title, body) =
                        update_balloon_copy(&release, update_tracker.current(), locale);
                    (update_hooks.notify)(
                        tray.window_handle() as HWND,
                        tray_icon_id,
                        &title,
                        &body,
                    );
                }
                dirty = true;
            }
            if let Some(result) =
                poll_task(&mut update_download_task, "update download worker exited")
            {
                let verified_path = match &result {
                    Ok(download) => {
                        state.log.write(format!(
                            "update v{} downloaded and SHA-256 verified ({}) at {}",
                            download.version,
                            download.sha256,
                            download.zip_path.display()
                        ));
                        Some(download.zip_path.clone())
                    }
                    Err(error) => {
                        state
                            .log
                            .write(format!("update download/verification failed: {error:#}"));
                        None
                    }
                };
                update_tracker.apply_download_result(result);
                if let Some(path) = verified_path
                    && let Err(error) = (update_hooks.open_folder)(&path)
                {
                    state
                        .log
                        .write(format!("open verified update folder: {error:#}"));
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
                && let Some(next_target) = pending.take()
            {
                let first_device = match next_target {
                    PendingConnect::Device(device) => Some(device),
                    PendingConnect::RescanTarget => None,
                };
                job = Some(Job::start(
                    state.root.clone(),
                    state.log.clone(),
                    state.trace.clone(),
                    config.clone(),
                    first_device,
                    next_buffer.clone(),
                    scan.clone(),
                    global_stop.clone(),
                    locale,
                    #[cfg(test)]
                    ptp_ports,
                )?);
                connection = Connection::Connecting(
                    config.stream_mode,
                    config.buffer_mode,
                    config.buffer_ms,
                );
                dirty = true;
            }
            if let Ok(call) = control.calls.try_recv()
                && !call.expired()
            {
                let reply = call.reply;
                let result = (|| -> Result<Option<Value>> {
                    let response = match &call.request {
                        Request::Status => {
                            let _ = update_tracker.reverify_downloaded_state();
                            json!({
                                "product_version": env!("CARGO_PKG_VERSION"),
                                "pid": std::process::id(),
                                "target": { "id": config.target, "name": target_name },
                                "connection": connection.snapshot(),
                                "stream_mode": config.stream_mode,
                                "buffer": { "mode": config.buffer_mode, "manual_ms": config.buffer_ms },
                                "auto_connect": config.auto_connect,
                                "reconnect": config.reconnect,
                                "update_check": config.update_check,
                                "window_visible": window.visible(),
                                "discovery": { "scanning": scanning, "last_result": discovery_result },
                                "diagnostics_enabled": state.trace.enabled(),
                                "update": update_tracker.snapshot(),
                            })
                        }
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
                            let job_active = job
                                .as_ref()
                                .is_some_and(|active| !active.stop.load(Ordering::Relaxed));
                            if reduce_select_target(
                                &mut config,
                                &mut auto_pending,
                                &mut pending,
                                job_active,
                                &device,
                                matches!(call.request, Request::ReconnectNow),
                                |updated| state.save_config(updated),
                            )? == TargetTransition::Switch
                            {
                                target_name = Some(device.name.clone());
                                rooms.mark(&device.id);
                                if let Some(active) = &job {
                                    active.request_stop();
                                    connection = Connection::Disconnecting;
                                } else {
                                    connection = Connection::Connecting(
                                        config.stream_mode,
                                        config.buffer_mode,
                                        config.buffer_ms,
                                    );
                                }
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
                        Request::StreamMode { mode } => {
                            let job_active = job
                                .as_ref()
                                .is_some_and(|active| !active.stop.load(Ordering::Relaxed));
                            let active_device = target_device(&rooms, &config).cloned();
                            let transition = reduce_switch_stream_mode(
                                &mut config,
                                &mut pending,
                                job_active,
                                false,
                                active_device.as_ref(),
                                *mode,
                                |updated| state.save_config(updated),
                            )?;
                            let reconnecting = apply_stream_mode_transition(
                                transition,
                                &config,
                                &next_buffer,
                                &mode_buffered,
                                &mode_realtime,
                                &window,
                                &job,
                                &mut connection,
                                &state.log,
                                &mut dirty,
                                locale,
                            );
                            json!({
                                "stream_mode": config.stream_mode,
                                "reconnecting": reconnecting,
                            })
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
                                    (config.stream_mode, config.buffer_mode, config.buffer_ms);
                                window.sync_buffer(&config);
                                window.save_feedback(locale.pick(
                                    "已保存，下次连接生效。",
                                    "Saved. Takes effect on next connection.",
                                ));
                                dirty = true;
                            }
                            json!({ "mode": config.buffer_mode, "manual_ms": config.buffer_ms })
                        }
                        Request::Reconnect { enabled } => {
                            if reduce_toggle_reconnect(&mut config, *enabled, |updated| {
                                state.save_config(updated)
                            })? {
                                retry.set_checked(config.reconnect);
                                window.sync_options(&config);
                                if let Some(active) = &job {
                                    active.reconnect.store(config.reconnect, Ordering::Relaxed);
                                    active.worker.thread().unpark();
                                }
                                dirty = true;
                            }
                            json!({ "reconnect": config.reconnect })
                        }
                        Request::AutoConnect { enabled } => {
                            if reduce_toggle_auto_connect(
                                &mut config,
                                &mut auto_pending,
                                *enabled,
                                |updated| state.save_config(updated),
                            )? {
                                auto.set_checked(config.auto_connect);
                                window.sync_options(&config);
                                dirty = true;
                            }
                            json!({ "auto_connect": config.auto_connect })
                        }
                        Request::CheckUpdate => {
                            if trigger_update_check(
                                true,
                                &mut update_tracker,
                                &mut update_check_task,
                                &update_download_task,
                                &update_hooks,
                                &state.log,
                            ) {
                                dirty = true;
                            }
                            update_tracker.snapshot()
                        }
                        Request::UpdateCheck { enabled } => {
                            if reduce_toggle_update_check(&mut config, *enabled, |updated| {
                                state.save_config(updated)
                            })? {
                                auto_update.set_checked(config.update_check);
                                update_tracker.set_enabled(config.update_check, Instant::now());
                                dirty = true;
                            }
                            json!({ "update_check": config.update_check })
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
                            let msg = locale.pick("正在保存断音标记…", "Saving dropout marker…");
                            mark.set_text(msg);
                            diag_note = msg.into();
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
                            let msg =
                                locale.pick("正在生成断音诊断摘要…", "Generating dropout summary…");
                            report.set_text(msg);
                            diag_note = msg.into();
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
                    .unwrap_or(locale.pick("未选择", "None selected"));
                let label = connection.label(locale);
                let detail = if matches!(connection, Connection::Disconnected) {
                    if scanning {
                        locale.pick("正在搜索 HomePod…", "Scanning for HomePods…")
                    } else if discovery_result == "failed" {
                        locale.pick(
                            "搜索失败 · 请查看日志。",
                            "Discovery failed · Check diagnostics log.",
                        )
                    } else if rooms.items.is_empty() {
                        locale.pick(
                            "尚未发现 HomePod。可点击刷新或从托盘菜单重新扫描。",
                            "No HomePods found. Click Refresh or rescan from the tray menu.",
                        )
                    } else {
                        locale.pick(
                            "可在下方列表或托盘菜单选择 HomePod。",
                            "Select a HomePod below or from the system tray menu.",
                        )
                    }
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
                            model_label: friendly_model(&device.model, locale),
                            is_target,
                            is_connected: is_target && is_connected,
                        }
                    })
                    .collect();
                let buffer_summary = connection.buffer_summary(&config, locale);
                let header_pill = connection.header_pill(locale);
                let banner_copy = update_banner_copy(&update_tracker, locale);
                let update_banner = banner_copy.as_ref().map(|copy| UpdateBanner {
                    title: &copy.title,
                    detail: &copy.detail,
                    primary_label: copy.primary_label.as_deref(),
                    primary_enabled: copy.primary_enabled,
                    secondary_label: &copy.secondary_label,
                    is_error: copy.is_error,
                });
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
                    update_banner,
                });
                let (menu_update_label, menu_update_enabled) =
                    update_menu_state(&update_tracker, locale);
                check_update.set_text(menu_update_label.replace('&', "&&"));
                check_update.set_enabled(menu_update_enabled);
                disconnect.set_enabled(can_disconnect);
                let summary = match &connection {
                    Connection::Connected {
                        stream_mode: StreamMode::Buffered,
                        ..
                    } => {
                        format!(
                            "{label} · {} · {target}",
                            locale.pick("稳连模式 (2s 缓冲)", "Stable Mode (2s Buffer)")
                        )
                    }
                    Connection::Connected {
                        stream_mode: StreamMode::Realtime,
                        mode,
                        buffer_ms,
                        ..
                    } => {
                        format!(
                            "{label} · {} · {target}",
                            describe_buffer(*mode, *buffer_ms, locale)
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
    // Signal EVERY worker in parallel immediately BEFORE joining any single worker.
    global_stop.store(true, Ordering::Release);
    update_download_cancel.store(true, Ordering::Release);
    if let Some(active) = &job {
        active.request_stop();
    }
    control.request_stop();
    drop(control_mark);
    drop(control_report);
    let mut incomplete_workers = Vec::new();
    if !control.stop_bounded(CONTROL_STOP_TIMEOUT) {
        incomplete_workers.push("control_pipe");
    }
    let cleanup = match job {
        Some(active) => match active.stop_bounded(JOB_STOP_TIMEOUT) {
            Ok(true) => Ok(()),
            Ok(false) => {
                incomplete_workers.push("stream_worker");
                Ok(())
            }
            Err(error) => Err(error),
        },
        None => Ok(()),
    };
    if let Some((_, handle)) = update_download_task.take()
        && !join_handle_bounded(handle, UPDATE_STOP_TIMEOUT)
    {
        incomplete_workers.push("update_download");
    }
    if let Some((_, handle)) = update_check_task.take()
        && !join_handle_bounded(handle, UPDATE_STOP_TIMEOUT)
    {
        incomplete_workers.push("update_check");
    }
    drop(tray);
    drop(window);
    let cleanup = if !incomplete_workers.is_empty() && cleanup.is_ok() {
        Err(TeardownIncomplete(incomplete_workers.join(",")).into())
    } else {
        cleanup
    };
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

fn open_release_url(url: &str) -> Result<()> {
    ensure!(
        update::is_trusted_release_page_url(url),
        "refusing to open untrusted release URL"
    );
    let wide_url: Vec<u16> = url.encode_utf16().chain([0]).collect();
    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            w!("open"),
            wide_url.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    ensure!(
        (result as usize) > 32,
        "Windows could not open the release URL"
    );
    Ok(())
}

fn open_downloaded_update(zip_path: &Path) -> Result<()> {
    ensure!(
        zip_path.is_file(),
        "verified update package was not found on disk"
    );
    let abs = std::path::absolute(zip_path)?;
    Command::new(windows_program(GetWindowsDirectoryW, "explorer.exe")?)
        .arg(format!("/select,{}", abs.display()))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    Ok(())
}

fn show_tray_balloon(hwnd: HWND, icon_id: u32, title: &str, body: &str) -> bool {
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: icon_id,
        uFlags: NIF_INFO,
        dwInfoFlags: NIIF_INFO | NIIF_RESPECT_QUIET_TIME,
        ..Default::default()
    };
    update::copy_wide_truncated(&mut nid.szInfoTitle, title);
    update::copy_wide_truncated(&mut nid.szInfo, body);
    if unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) } != 0 {
        return true;
    }
    for candidate in 1..=icon_id.saturating_add(8) {
        if candidate == icon_id {
            continue;
        }
        nid.uID = candidate;
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) } != 0 {
            return true;
        }
    }
    false
}

fn join_handle_bounded(handle: JoinHandle<()>, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    if handle.is_finished() {
        let _ = handle.join();
        true
    } else {
        false
    }
}

fn trigger_update_check(
    manual: bool,
    update_tracker: &mut UpdateTracker,
    update_check_task: &mut Option<(mpsc::Receiver<Result<CheckOutcome>>, JoinHandle<()>)>,
    update_download_task: &Option<(mpsc::Receiver<Result<VerifiedDownload>>, JoinHandle<()>)>,
    update_hooks: &UpdateHooks,
    log: &Log,
) -> bool {
    if update_check_task.is_some() || update_download_task.is_some() {
        return false;
    }
    if !update_tracker.begin_check(manual, Instant::now()) {
        return false;
    }
    match start_update_check(update_hooks.check.clone(), update_tracker.current().clone()) {
        Ok(task) => {
            *update_check_task = Some(task);
        }
        Err(error) => {
            log.write(format!("start update check worker failed: {error:#}"));
            update_tracker.apply_check_result(Err(error), diagnostics::utc_ms(), Instant::now());
        }
    }
    true
}

fn start_update_check(
    checker: UpdateChecker,
    current: SemVer,
) -> Result<(mpsc::Receiver<Result<CheckOutcome>>, JoinHandle<()>)> {
    let (tx, rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("soundbridge-update-check".into())
        .spawn(move || {
            let _ = tx.send(checker(&current));
        })?;
    Ok((rx, handle))
}

fn start_update_download(
    downloader: UpdateDownloader,
    root: PathBuf,
    release: ReleaseInfo,
    cancel: Arc<AtomicBool>,
) -> Result<(mpsc::Receiver<Result<VerifiedDownload>>, JoinHandle<()>)> {
    let (tx, rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("soundbridge-update-download".into())
        .spawn(move || {
            let _ = tx.send(downloader(&root, &release, &cancel));
        })?;
    Ok((rx, handle))
}

fn poll_task<T>(
    pending: &mut Option<(mpsc::Receiver<Result<T>>, JoinHandle<()>)>,
    disconnected_message: &str,
) -> Option<Result<T>> {
    let result = match pending.as_ref()?.0.try_recv() {
        Ok(result) => result,
        Err(mpsc::TryRecvError::Empty) => return None,
        Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!("{disconnected_message}")),
    };
    if let Some((_, handle)) = pending.take() {
        let _ = join_handle_bounded(handle, Duration::from_millis(250));
    }
    Some(result)
}

struct BannerCopy {
    title: String,
    detail: String,
    primary_label: Option<String>,
    primary_enabled: bool,
    secondary_label: String,
    is_error: bool,
}

fn update_banner_copy(tracker: &UpdateTracker, locale: UiLocale) -> Option<BannerCopy> {
    let current = tracker.current();
    match tracker.phase() {
        UpdatePhase::Idle => None,
        UpdatePhase::Checking { previous: None } => None,
        UpdatePhase::Checking {
            previous: Some(release),
        }
        | UpdatePhase::Available(release) => Some(BannerCopy {
            title: if locale.is_english() {
                format!("Update Available · {}", release.tag)
            } else {
                format!("发现新版本 · {}", release.tag)
            },
            detail: if release.assets.is_some() {
                if locale.is_english() {
                    format!("Current v{current} · SHA-256 verified download ready")
                } else {
                    format!("当前 v{current} · 支持 SHA-256 校验安全下载")
                }
            } else if locale.is_english() {
                format!("Current v{current} · Download from GitHub Releases")
            } else {
                format!("当前 v{current} · 请前往 GitHub 发布页下载")
            },
            primary_label: release
                .assets
                .as_ref()
                .map(|_| locale.pick("下载并更新", "Download Update").to_string()),
            primary_enabled: !tracker.is_checking(),
            secondary_label: locale.pick("查看发布页", "Open Release").to_string(),
            is_error: false,
        }),
        UpdatePhase::Downloading(release) => Some(BannerCopy {
            title: if locale.is_english() {
                format!("Downloading {}…", release.tag)
            } else {
                format!("正在下载 {}…", release.tag)
            },
            detail: locale
                .pick(
                    "正在校验 SHA-256 摘要，不会中断音频…",
                    "Verifying SHA-256 checksum without interrupting audio…",
                )
                .to_string(),
            primary_label: Some(locale.pick("正在下载…", "Downloading…").to_string()),
            primary_enabled: false,
            secondary_label: locale.pick("查看发布页", "Open Release").to_string(),
            is_error: false,
        }),
        UpdatePhase::Downloaded { release, .. } => Some(BannerCopy {
            title: if locale.is_english() {
                format!("{} Verified & Ready", release.tag)
            } else {
                format!("{} 已校验就绪", release.tag)
            },
            detail: locale
                .pick(
                    "SHA-256 校验通过 · 退出后解压覆盖即可更新",
                    "SHA-256 verified · Quit app and extract ZIP to update",
                )
                .to_string(),
            primary_label: Some(locale.pick("打开目录", "Open Folder").to_string()),
            primary_enabled: true,
            secondary_label: locale.pick("查看发布页", "Open Release").to_string(),
            is_error: false,
        }),
        UpdatePhase::UpToDate {
            show_notice: true, ..
        } => Some(BannerCopy {
            title: locale
                .pick("当前已是最新版本", "HomePod SoundBridge is up to date")
                .to_string(),
            detail: if locale.is_english() {
                format!("Running v{current} · No newer GitHub release found")
            } else {
                format!("当前版本 v{current} · 暂无更新的 GitHub 发布版本")
            },
            primary_label: None,
            primary_enabled: false,
            secondary_label: locale.pick("关闭", "Dismiss").to_string(),
            is_error: false,
        }),
        UpdatePhase::UpToDate {
            show_notice: false, ..
        } => None,
        UpdatePhase::Error {
            release: Some(release),
            ..
        } => Some(BannerCopy {
            title: if locale.is_english() {
                format!("Update Download Failed · {}", release.tag)
            } else {
                format!("更新下载或校验失败 · {}", release.tag)
            },
            detail: locale
                .pick(
                    "SHA-256 校验或下载未完成，可重试或打开 GitHub 发布页",
                    "Download or SHA-256 check failed · Retry or open GitHub Release",
                )
                .to_string(),
            primary_label: release
                .assets
                .as_ref()
                .map(|_| locale.pick("重试下载", "Retry Download").to_string()),
            primary_enabled: true,
            secondary_label: locale.pick("查看发布页", "Open Release").to_string(),
            is_error: true,
        }),
        UpdatePhase::Error {
            release: None,
            show_notice: true,
            ..
        } => Some(BannerCopy {
            title: locale
                .pick("检查更新失败", "Update Check Failed")
                .to_string(),
            detail: locale
                .pick(
                    "无法连接 GitHub Releases，请检查网络或查看日志",
                    "Could not reach GitHub Releases · Check network or logs",
                )
                .to_string(),
            primary_label: None,
            primary_enabled: false,
            secondary_label: locale.pick("关闭", "Dismiss").to_string(),
            is_error: true,
        }),
        UpdatePhase::Error {
            release: None,
            show_notice: false,
            ..
        } => None,
    }
}

fn update_menu_state(tracker: &UpdateTracker, locale: UiLocale) -> (String, bool) {
    match tracker.phase() {
        UpdatePhase::Checking { .. } => (
            locale
                .pick("正在检查更新…", "Checking for Updates…")
                .to_string(),
            false,
        ),
        UpdatePhase::Downloading(release) => (
            if locale.is_english() {
                format!("Downloading {}…", release.tag)
            } else {
                format!("正在下载 {}…", release.tag)
            },
            false,
        ),
        UpdatePhase::Available(release) => (
            if locale.is_english() {
                format!("Update Available {}", release.tag)
            } else {
                format!("发现新版本 {}", release.tag)
            },
            true,
        ),
        UpdatePhase::Downloaded { release, .. } => (
            if locale.is_english() {
                format!("Update Ready {}", release.tag)
            } else {
                format!("更新已就绪 {}", release.tag)
            },
            true,
        ),
        UpdatePhase::Error {
            release: Some(release),
            ..
        } => (
            if locale.is_english() {
                format!("Update Available {}", release.tag)
            } else {
                format!("发现新版本 {}", release.tag)
            },
            true,
        ),
        UpdatePhase::Idle
        | UpdatePhase::UpToDate { .. }
        | UpdatePhase::Error { release: None, .. } => (
            locale.pick("检查更新", "Check for Updates").to_string(),
            true,
        ),
    }
}

fn update_balloon_copy(
    release: &ReleaseInfo,
    current: &SemVer,
    locale: UiLocale,
) -> (String, String) {
    if locale.is_english() {
        (
            format!("HomePod SoundBridge {} Available", release.tag),
            format!(
                "New release {} is available (current v{}). Open HomePod SoundBridge to download or view release notes.",
                release.tag, current
            ),
        )
    } else {
        (
            format!("HomePod SoundBridge 发现新版本 {}", release.tag),
            format!(
                "新版本 {} 现已发布（当前 v{}）。打开主窗口或托盘菜单可安全下载更新或查看发布页。",
                release.tag, current
            ),
        )
    }
}

fn diagnostic_result(
    pending: &mut Option<mpsc::Receiver<Result<()>>>,
    locale: UiLocale,
) -> Option<Result<()>> {
    let result = match pending.as_ref()?.try_recv() {
        Ok(result) => result,
        Err(mpsc::TryRecvError::Empty) => return None,
        Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!(
            "{}",
            locale.pick("诊断任务已退出", "Diagnostics worker exited")
        )),
    };
    pending.take();
    Some(result)
}

fn friendly_model(model: &str, locale: UiLocale) -> String {
    match model {
        "AudioAccessory1,1" | "AudioAccessory1,2" => locale
            .pick(
                "HomePod (第 1 代) · AirPlay 2",
                "HomePod (1st gen) · AirPlay 2",
            )
            .into(),
        "AudioAccessory5,1" => "HomePod mini · AirPlay 2".into(),
        "AudioAccessory6,1" => locale
            .pick(
                "HomePod (第 2 代) · AirPlay 2",
                "HomePod (2nd gen) · AirPlay 2",
            )
            .into(),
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
