use std::cell::{Cell, RefCell};
use std::io;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, CreateBitmap, CreateCompatibleBitmap, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH,
    DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE,
    DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, EndPaint, FF_SWISS, FW_BOLD, FW_NORMAL,
    FillRect, GetStockObject, GetTextExtentPoint32W, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN,
    InvalidateRect, LineTo, MoveToEx, NULL_PEN, OUT_TT_PRECIS, PAINTSTRUCT, PS_SOLID,
    RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow, RoundRect, SRCCOPY, SelectObject, SetBkColor,
    SetBkMode, SetDIBitsToDevice, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::SystemServices::{SS_ENDELLIPSIS, SS_NOPREFIX, SS_RIGHT};
use windows_sys::Win32::UI::Controls::{
    DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_DISABLED, ODS_SELECTED, ODT_BUTTON, ODT_LISTBOX,
    WM_MOUSELEAVE,
};
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::w;

use crate::locale::{Language, UiLocale};
use crate::state::{BUFFER_MS, BufferMode, Config, Log, StreamMode};

const CLASS: windows_sys::core::PCWSTR = w!("HomePodCastRust.MainWindow");
const STYLE: WINDOW_STYLE =
    WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
const ACTION: u32 = WM_APP + 1;

const SAVE: usize = 101;
const DISCONNECT: usize = 102;
const BUFFER: usize = 103;
const SAVE_FEEDBACK: usize = 104;
const AUTO_BUFFER: usize = 105;
const REFRESH_DEVICES: usize = 106;
const CONNECT_DEVICE: usize = 107;
const DEVICE_LIST: usize = 108;
const AUTO_CONNECT: usize = 109;
const RECONNECT: usize = 110;
const MARK_DROPOUT: usize = 111;
const OPEN_SUMMARY: usize = 112;
const OPEN_LOGS: usize = 113;
const UPDATE_PRIMARY: usize = 114;
const UPDATE_RELEASE: usize = 115;
const MODE_BUFFERED: usize = 116;
const MODE_REALTIME: usize = 117;
const LANGUAGE: usize = 118;

const TARGET_LABEL: usize = 201;
const STATUS_LABEL: usize = 202;
const DETAIL_LABEL: usize = 203;
const BUFFER_STATUS_LABEL: usize = 204;
const DEVICES_META_LABEL: usize = 205;
const DIAG_NOTE_LABEL: usize = 206;
const DEVICES_HEADING: usize = 207;
const MUTED_LABEL: usize = 208;
const UPDATE_TITLE_LABEL: usize = 209;
const UPDATE_DETAIL_LABEL: usize = 210;
const BUFFER_HINT_LABEL: usize = 211;
const STREAM_HEADING: usize = 212;
const DIAGNOSTICS_HEADING: usize = 213;
const MANUAL_LABEL: usize = 214;
const LANGUAGE_LABEL: usize = 215;

const LANGUAGES: [Language; 3] = [
    Language::System,
    Language::English,
    Language::SimplifiedChinese,
];

const WINDOW_W: i32 = 520;
const WINDOW_H: i32 = 742;
const WINDOW_H_BANNER: i32 = 820;
const DEVICE_ROW_H: i32 = 46;

// Light Fluent-inspired studio palette built around SoundBridge ocean teal.
const BG_CANVAS: u32 = rgb(243, 246, 249);
const BG_CARD: u32 = rgb(255, 255, 255);
const BG_SUBTLE: u32 = rgb(248, 250, 252);
const BG_DISABLED: u32 = rgb(241, 245, 249);
const BORDER_CARD: u32 = rgb(226, 232, 240);
const BORDER_INPUT: u32 = rgb(203, 213, 225);
const BORDER_HOVER: u32 = rgb(148, 163, 184);
const DIVIDER: u32 = rgb(241, 245, 249);

const TEXT_PRIMARY: u32 = rgb(15, 23, 42);
const TEXT_SECONDARY: u32 = rgb(51, 65, 85);
const TEXT_MUTED: u32 = rgb(100, 116, 139);
const TEXT_DISABLED: u32 = rgb(148, 163, 184);

const TEAL_PRIMARY: u32 = rgb(10, 99, 119);
const TEAL_HOVER: u32 = rgb(13, 122, 146);
const TEAL_PRESSED: u32 = rgb(8, 79, 95);
const TEAL_SOFT_BG: u32 = rgb(230, 244, 247);
const TEAL_SOFT_BORDER: u32 = rgb(153, 213, 226);

const EMERALD_ACCENT: u32 = rgb(16, 185, 129);
const EMERALD_TEXT: u32 = rgb(4, 120, 87);
const EMERALD_BG: u32 = rgb(236, 253, 245);
const EMERALD_BORDER: u32 = rgb(167, 243, 208);

const AMBER_ACCENT: u32 = rgb(245, 158, 11);
const AMBER_TEXT: u32 = rgb(180, 83, 9);
const AMBER_BG: u32 = rgb(255, 251, 235);
const AMBER_BORDER: u32 = rgb(253, 230, 138);

const ROSE_ACCENT: u32 = rgb(239, 68, 68);
const ROSE_TEXT: u32 = rgb(185, 28, 28);
const ROSE_BG: u32 = rgb(254, 242, 242);
const ROSE_HOVER_BG: u32 = rgb(254, 226, 226);
const ROSE_BORDER: u32 = rgb(252, 165, 165);

const SLATE_ACCENT: u32 = rgb(148, 163, 184);

static ORIG_BUTTON_PROC: AtomicUsize = AtomicUsize::new(0);

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

#[repr(usize)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ButtonKind {
    Primary = 1,
    Secondary = 2,
    Subtle = 3,
    DangerSoft = 4,
    TealSoft = 5,
}

impl ButtonKind {
    fn from_userdata(data: usize) -> Self {
        match data & 0xff {
            1 => Self::Primary,
            2 => Self::Secondary,
            4 => Self::DangerSoft,
            5 => Self::TealSoft,
            _ => Self::Subtle,
        }
    }
}

/// Returns the main window header subtitle, always displaying the app version across all states.
pub fn header_subtitle(locale: UiLocale) -> String {
    format!(
        "{} · v{}",
        locale.pick(
            "Windows 系统音频 · AirPlay 2",
            "Windows System Audio · AirPlay 2",
        ),
        env!("CARGO_PKG_VERSION")
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    Idle,
    Connecting,
    Connected,
    Retry,
    Failed,
}

impl StatusTone {
    fn colors(self) -> (u32, u32, u32, u32) {
        // (accent, text, pill_bg, pill_border)
        match self {
            Self::Connected => (EMERALD_ACCENT, EMERALD_TEXT, EMERALD_BG, EMERALD_BORDER),
            Self::Connecting | Self::Retry => (AMBER_ACCENT, AMBER_TEXT, AMBER_BG, AMBER_BORDER),
            Self::Failed => (ROSE_ACCENT, ROSE_TEXT, ROSE_BG, ROSE_BORDER),
            Self::Idle => (SLATE_ACCENT, TEXT_SECONDARY, BG_DISABLED, BORDER_CARD),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct DeviceRow {
    pub id: String,
    pub name: String,
    pub model_label: String,
    pub is_target: bool,
    pub is_connected: bool,
}

pub struct UpdateBanner<'a> {
    pub title: &'a str,
    pub detail: &'a str,
    pub primary_label: Option<&'a str>,
    pub primary_enabled: bool,
    pub secondary_label: &'a str,
    pub is_error: bool,
}

pub struct ViewState<'a> {
    pub target: &'a str,
    pub status: &'a str,
    pub detail: &'a str,
    pub tone: StatusTone,
    pub header_pill: &'a str,
    pub can_disconnect: bool,
    pub scanning: bool,
    pub devices: &'a [DeviceRow],
    pub buffer_status: &'a str,
    pub auto_connect: bool,
    pub reconnect: bool,
    pub diagnostics_enabled: bool,
    pub mark_busy: bool,
    pub report_busy: bool,
    pub diag_note: &'a str,
    pub update_banner: Option<UpdateBanner<'a>>,
}

pub enum Action {
    SaveBuffer,
    SetLanguage(Language),
    SelectStreamMode(StreamMode),
    Disconnect,
    Show,
    RefreshDevices,
    ConnectSelected,
    ToggleAutoConnect(bool),
    ToggleReconnect(bool),
    MarkDropout,
    OpenSummary,
    OpenLogs,
    UpdatePrimary,
    UpdateSecondary,
}

pub fn show_existing(root: &Path) -> bool {
    let Ok(message) = activation_message(root) else {
        return false;
    };
    // The first process may hold the instance lock before it creates its window.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let mut previous = null_mut();
        loop {
            let window = unsafe { FindWindowExW(null_mut(), previous, CLASS, null()) };
            if window.is_null() {
                break;
            }
            // Other data directories ignore this message because their registered ID differs.
            let mut accepted = 0;
            if unsafe {
                SendMessageTimeoutW(window, message, 0, 0, SMTO_ABORTIFHUNG, 100, &mut accepted)
            } != 0
                && accepted == 1
            {
                let mut pid = 0;
                unsafe {
                    GetWindowThreadProcessId(window, &mut pid);
                    AllowSetForegroundWindow(pid);
                    PostMessageW(window, ACTION, 0, 0);
                }
                return true;
            }
            previous = window;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn activation_message(root: &Path) -> Result<u32> {
    let path = root.canonicalize().context("resolve app data directory")?;
    let hash = Sha256::digest(path.to_string_lossy().to_lowercase().as_bytes());
    let name = wide(&format!("HomePodCastRust.Show.{}", hex::encode(hash)));
    let message = unsafe { RegisterWindowMessageW(name.as_ptr()) };
    ensure!(message != 0, "register main window activation message");
    Ok(message)
}

/// Renders an anti-aliased 4x4 supersampled SoundBridge icon in RGBA8 format.
pub fn brand_icon_rgba(size: u32) -> Vec<u8> {
    let mut pixels = vec![0u8; (size * size * 4) as usize];
    let s = size as f32;
    let radius = s * 0.24;
    let half = s * 0.5;
    let inner_half = half - radius;

    // Five balanced rounded soundwave bars centered inside the squircle.
    let bar_heights = [0.22_f32, 0.42, 0.62, 0.42, 0.22];
    let bar_spacing = s * 0.145;
    let bar_half_w = s * 0.044;

    for py in 0..size {
        for px in 0..size {
            let mut acc_r = 0.0_f32;
            let mut acc_g = 0.0_f32;
            let mut acc_b = 0.0_f32;
            let mut acc_a = 0.0_f32;

            for sy in 0..4 {
                for sx in 0..4 {
                    let x = px as f32 + (sx as f32 + 0.5) * 0.25;
                    let y = py as f32 + (sy as f32 + 0.5) * 0.25;
                    let dx = (x - half).abs() - inner_half;
                    let dy = (y - half).abs() - inner_half;
                    let outside = (dx.max(0.0).hypot(dy.max(0.0))) + dx.max(dy).min(0.0) - radius;
                    if outside > 0.0 {
                        continue;
                    }

                    // Rich vertical ocean-teal gradient with subtle top luminance.
                    let t = (y / s).clamp(0.0, 1.0);
                    let mut r = 16.0 * (1.0 - t) + 8.0 * t;
                    let mut g = 132.0 * (1.0 - t) + 79.0 * t;
                    let mut b = 158.0 * (1.0 - t) + 97.0 * t;

                    if outside > -1.0 && y < half {
                        r = (r + 18.0).min(255.0);
                        g = (g + 22.0).min(255.0);
                        b = (b + 24.0).min(255.0);
                    }

                    // Check rounded capsule bars.
                    let mut in_wave = false;
                    for (i, &bh) in bar_heights.iter().enumerate() {
                        let cx = half + (i as f32 - 2.0) * bar_spacing;
                        let cy = half;
                        let half_h = (s * bh * 0.5).max(bar_half_w);
                        let cap_h = (half_h - bar_half_w).max(0.0);
                        let bx = (x - cx).abs();
                        let by = ((y - cy).abs() - cap_h).max(0.0);
                        if bx.hypot(by) <= bar_half_w {
                            in_wave = true;
                            break;
                        }
                    }

                    if in_wave {
                        r = 236.0;
                        g = 253.0;
                        b = 255.0;
                    }

                    acc_r += r;
                    acc_g += g;
                    acc_b += b;
                    acc_a += 1.0;
                }
            }

            let idx = ((py * size + px) * 4) as usize;
            if acc_a > 0.0 {
                pixels[idx] = (acc_r / acc_a).round().clamp(0.0, 255.0) as u8;
                pixels[idx + 1] = (acc_g / acc_a).round().clamp(0.0, 255.0) as u8;
                pixels[idx + 2] = (acc_b / acc_a).round().clamp(0.0, 255.0) as u8;
                pixels[idx + 3] = ((acc_a / 16.0) * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    pixels
}

fn create_hicon(size: u32) -> HICON {
    let rgba = brand_icon_rgba(size);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size as i32,
            biHeight: -(size as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut core::ffi::c_void = null_mut();
    let color =
        unsafe { CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
    if color.is_null() || bits.is_null() {
        return null_mut();
    }
    let out =
        unsafe { std::slice::from_raw_parts_mut(bits.cast::<u8>(), (size * size * 4) as usize) };
    for (src, dst) in rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(out.as_chunks_mut::<4>().0.iter_mut())
    {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = src[3];
    }
    let mask_bytes = vec![0u8; ((size as usize).div_ceil(8) * (size as usize)).max(4)];
    let mask = unsafe { CreateBitmap(size as i32, size as i32, 1, 1, mask_bytes.as_ptr().cast()) };
    let icon_info = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color,
    };
    let icon = unsafe { CreateIconIndirect(&icon_info) };
    unsafe {
        DeleteObject(color);
        if !mask.is_null() {
            DeleteObject(mask);
        }
    }
    icon
}

struct Fonts {
    title: HFONT,
    hero: HFONT,
    section: HFONT,
    body: HFONT,
    small: HFONT,
    badge: HFONT,
}

impl Fonts {
    fn new(dpi: u32, locale: UiLocale) -> Self {
        let scale = |px: i32| -(px * dpi as i32 / 96);
        let family = if locale.is_english() {
            w!("Segoe UI")
        } else {
            w!("Microsoft YaHei UI")
        };
        let make = |px: i32, weight: i32| unsafe {
            CreateFontW(
                scale(px),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET.into(),
                OUT_TT_PRECIS.into(),
                CLIP_DEFAULT_PRECIS.into(),
                CLEARTYPE_QUALITY.into(),
                (DEFAULT_PITCH | FF_SWISS) as u32,
                family,
            )
        };
        Self {
            title: make(18, FW_BOLD as i32),
            hero: make(17, FW_BOLD as i32),
            section: make(14, FW_BOLD as i32),
            body: make(13, FW_NORMAL as i32),
            small: make(12, FW_NORMAL as i32),
            badge: make(12, FW_NORMAL as i32),
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        unsafe {
            for font in [
                self.title,
                self.hero,
                self.section,
                self.body,
                self.small,
                self.badge,
            ] {
                if !font.is_null() {
                    DeleteObject(font);
                }
            }
        }
    }
}

struct Brushes {
    canvas: HBRUSH,
    card: HBRUSH,
    disabled: HBRUSH,
    teal_soft: HBRUSH,
    rose_soft: HBRUSH,
}

impl Brushes {
    fn new() -> Self {
        unsafe {
            Self {
                canvas: CreateSolidBrush(BG_CANVAS),
                card: CreateSolidBrush(BG_CARD),
                disabled: CreateSolidBrush(BG_DISABLED),
                teal_soft: CreateSolidBrush(TEAL_SOFT_BG),
                rose_soft: CreateSolidBrush(ROSE_BG),
            }
        }
    }
}

impl Drop for Brushes {
    fn drop(&mut self) {
        unsafe {
            for brush in [
                self.canvas,
                self.card,
                self.disabled,
                self.teal_soft,
                self.rose_soft,
            ] {
                if !brush.is_null() {
                    DeleteObject(brush);
                }
            }
        }
    }
}

struct WindowContext {
    activation: u32,
    dpi: u32,
    locale: Cell<UiLocale>,
    log: Log,
    session_ending: Cell<bool>,
    on_session_end: RefCell<Option<Box<dyn Fn()>>>,
    fonts: Fonts,
    brushes: Brushes,
    logo_size: u32,
    logo_bgrx: Vec<u8>,
    tone: Cell<StatusTone>,
    header_pill: RefCell<String>,
    stream_mode: Cell<StreamMode>,
    manual_enabled: Cell<bool>,
    save_feedback_error: Cell<bool>,
    devices: RefCell<Vec<DeviceRow>>,
    scanning: Cell<bool>,
    update_banner_visible: Cell<bool>,
    update_banner_error: Cell<bool>,
}

impl WindowContext {
    fn scale(&self, px: i32) -> i32 {
        px * self.dpi as i32 / 96
    }

    fn rect(&self, x: i32, y: i32, w: i32, h: i32) -> RECT {
        RECT {
            left: self.scale(x),
            top: self.scale(y),
            right: self.scale(x + w),
            bottom: self.scale(y + h),
        }
    }
}

pub struct MainWindow {
    hwnd: HWND,
    context: Box<WindowContext>,
    icon_big: HICON,
    icon_small: HICON,
    target: HWND,
    status: HWND,
    detail: HWND,
    disconnect: HWND,
    devices_meta: HWND,
    refresh_btn: HWND,
    connect_btn: HWND,
    device_list: HWND,
    mode_buffered_btn: HWND,
    mode_realtime_btn: HWND,
    buffer_hint: HWND,
    auto_buffer: HWND,
    buffer: HWND,
    save_btn: HWND,
    buffer_status: HWND,
    save_status: HWND,
    auto_connect: HWND,
    reconnect: HWND,
    diag_note: HWND,
    mark_btn: HWND,
    report_btn: HWND,
    language: HWND,
    update_title: HWND,
    update_detail: HWND,
    update_primary_btn: HWND,
    update_release_btn: HWND,
}

impl MainWindow {
    pub fn new(root: &Path, config: &Config, log: Log, locale: UiLocale) -> Result<Self> {
        let activation = activation_message(root)?;
        let dpi = unsafe { GetDpiForSystem() }.max(96);
        let scale = |px: i32| px * dpi as i32 / 96;
        let icon_big = create_hicon(32);
        let icon_small = create_hicon(16);
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(window_proc),
            hIcon: icon_big,
            hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
            hbrBackground: null_mut(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        // This class is process-local. Tests can create another window in the same process.
        if unsafe { RegisterClassW(&class) } == 0
            && io::Error::last_os_error().raw_os_error() != Some(1410)
        {
            unsafe {
                if !icon_big.is_null() {
                    DestroyIcon(icon_big);
                }
                if !icon_small.is_null() {
                    DestroyIcon(icon_small);
                }
            }
            return Err(io::Error::last_os_error()).context("register main window class");
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: scale(WINDOW_W),
            bottom: scale(WINDOW_H),
        };
        unsafe { AdjustWindowRectExForDpi(&mut rect, STYLE, 0, WS_EX_CONTROLPARENT, dpi) };
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_CONTROLPARENT,
                CLASS,
                w!("HomePod SoundBridge"),
                STYLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                rect.right - rect.left,
                rect.bottom - rect.top,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            )
        };
        if hwnd.is_null() {
            unsafe {
                if !icon_big.is_null() {
                    DestroyIcon(icon_big);
                }
                if !icon_small.is_null() {
                    DestroyIcon(icon_small);
                }
            }
            return Err(io::Error::last_os_error())
                .context("create HomePod SoundBridge main window");
        }

        // Apply Windows 11 rounded corners and seamless caption color (safely ignored on Win 10).
        unsafe {
            let corner = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                (&raw const corner).cast(),
                size_of_val(&corner) as u32,
            );
            let caption = BG_CANVAS;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_CAPTION_COLOR as u32,
                (&raw const caption).cast(),
                size_of_val(&caption) as u32,
            );
            let caption_text = TEXT_PRIMARY;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TEXT_COLOR as u32,
                (&raw const caption_text).cast(),
                size_of_val(&caption_text) as u32,
            );
            let border = BORDER_CARD;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR as u32,
                (&raw const border).cast(),
                size_of_val(&border) as u32,
            );
        }

        unsafe {
            if !icon_big.is_null() {
                SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, icon_big as isize);
            }
            if !icon_small.is_null() {
                SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, icon_small as isize);
            }
        }

        let logo_size = scale(38).max(24) as u32;
        let logo_rgba = brand_icon_rgba(logo_size);
        let logo_bgrx = premultiply_over_bgrx(&logo_rgba, BG_CANVAS);

        let context = Box::new(WindowContext {
            activation,
            dpi,
            locale: Cell::new(locale),
            log,
            session_ending: Cell::new(false),
            on_session_end: RefCell::new(None),
            fonts: Fonts::new(dpi, locale),
            brushes: Brushes::new(),
            logo_size,
            logo_bgrx,
            tone: Cell::new(StatusTone::Idle),
            header_pill: RefCell::new(locale.pick("待机", "Ready").to_owned()),
            stream_mode: Cell::new(config.stream_mode),
            manual_enabled: Cell::new(config.buffer_mode == BufferMode::Manual),
            save_feedback_error: Cell::new(false),
            devices: RefCell::new(Vec::new()),
            scanning: Cell::new(true),
            update_banner_visible: Cell::new(false),
            update_banner_error: Cell::new(false),
        });

        let mut window = Self {
            hwnd,
            context,
            icon_big,
            icon_small,
            target: null_mut(),
            status: null_mut(),
            detail: null_mut(),
            disconnect: null_mut(),
            devices_meta: null_mut(),
            refresh_btn: null_mut(),
            connect_btn: null_mut(),
            device_list: null_mut(),
            mode_buffered_btn: null_mut(),
            mode_realtime_btn: null_mut(),
            buffer_hint: null_mut(),
            auto_buffer: null_mut(),
            buffer: null_mut(),
            save_btn: null_mut(),
            buffer_status: null_mut(),
            save_status: null_mut(),
            auto_connect: null_mut(),
            reconnect: null_mut(),
            diag_note: null_mut(),
            mark_btn: null_mut(),
            report_btn: null_mut(),
            language: null_mut(),
            update_title: null_mut(),
            update_detail: null_mut(),
            update_primary_btn: null_mut(),
            update_release_btn: null_mut(),
        };

        // The HWND belongs to this thread. MainWindow keeps the context alive through DestroyWindow.
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&raw const *window.context) as isize) };

        let fonts = &window.context.fonts;
        let create = |class,
                      title: &str,
                      style: u32,
                      ex: u32,
                      id: usize,
                      font: HFONT,
                      [x, y, width, height]: [i32; 4]| {
            let title = wide(title);
            let child = unsafe {
                CreateWindowExW(
                    ex,
                    class,
                    title.as_ptr(),
                    WS_CHILD | WS_VISIBLE | style,
                    scale(x),
                    scale(y),
                    scale(width),
                    scale(height),
                    hwnd,
                    id as _,
                    null_mut(),
                    null(),
                )
            };
            if child.is_null() {
                return Err(io::Error::last_os_error()).context("create main window control");
            }
            unsafe { SendMessageW(child, WM_SETFONT, font as usize, 1) };
            Ok(child)
        };

        let make_button = |title: &str, id: usize, kind: ButtonKind, bounds: [i32; 4]| {
            let btn = create(
                w!("Button"),
                title,
                WS_TABSTOP | BS_OWNERDRAW as u32,
                0,
                id,
                fonts.section,
                bounds,
            )?;
            install_owner_button(btn, kind);
            Ok::<HWND, anyhow::Error>(btn)
        };

        let make_checkbox = |title: &str, id: usize, checked: bool, bounds: [i32; 4]| {
            let cb = create(
                w!("Button"),
                title,
                WS_TABSTOP | BS_AUTOCHECKBOX as u32,
                0,
                id,
                fonts.body,
                bounds,
            )?;
            unsafe { SendMessageW(cb, BM_SETCHECK, usize::from(checked), 0) };
            install_checkbox(cb);
            Ok::<HWND, anyhow::Error>(cb)
        };

        // Card 1: Active Connection Hero (y = 72..184)
        window.target = create(
            w!("Static"),
            "",
            SS_NOPREFIX | SS_ENDELLIPSIS,
            0,
            TARGET_LABEL,
            fonts.hero,
            [42, 86, 336, 24],
        )?;
        window.disconnect = make_button("", DISCONNECT, ButtonKind::DangerSoft, [392, 84, 92, 30])?;
        window.status = create(
            w!("Static"),
            "",
            SS_NOPREFIX | SS_ENDELLIPSIS,
            0,
            STATUS_LABEL,
            fonts.body,
            [56, 117, 322, 20],
        )?;
        window.detail = create(
            w!("Static"),
            "",
            SS_NOPREFIX,
            0,
            DETAIL_LABEL,
            fonts.small,
            [42, 141, 442, 34],
        )?;

        // Card 2: Discovered Receivers (y = 196..394)
        create(
            w!("Static"),
            "",
            SS_NOPREFIX,
            0,
            DEVICES_HEADING,
            fonts.section,
            [36, 210, 140, 20],
        )?;
        window.devices_meta = create(
            w!("Static"),
            locale.pick("正在扫描本地网络…", "Scanning network…"),
            SS_NOPREFIX | SS_ENDELLIPSIS,
            0,
            DEVICES_META_LABEL,
            fonts.small,
            [180, 212, 136, 18],
        )?;
        window.refresh_btn = make_button(
            locale.pick("刷新", "Refresh"),
            REFRESH_DEVICES,
            ButtonKind::Secondary,
            [322, 206, 74, 28],
        )?;
        window.connect_btn =
            make_button("", CONNECT_DEVICE, ButtonKind::Primary, [404, 206, 80, 28])?;
        window.device_list = create(
            w!("ListBox"),
            "",
            WS_TABSTOP
                | WS_VSCROLL
                | (LBS_OWNERDRAWFIXED | LBS_HASSTRINGS | LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32,
            0,
            DEVICE_LIST,
            fonts.body,
            [38, 244, 444, 138],
        )?;
        unsafe {
            SendMessageW(
                window.device_list,
                LB_SETITEMHEIGHT,
                0,
                scale(DEVICE_ROW_H) as isize,
            );
            EnableWindow(window.connect_btn, 0);
        }

        // Card 3: Streaming Mode, Network Buffer & Connection Options (y = 406..610)
        create(
            w!("Static"),
            "",
            SS_NOPREFIX,
            0,
            STREAM_HEADING,
            fonts.section,
            [36, 418, 224, 20],
        )?;
        let is_buffered = config.stream_mode == StreamMode::Buffered;
        window.buffer_hint = create(
            w!("Static"),
            if is_buffered {
                locale.pick("TCP 2s 缓冲模式", "TCP 2s buffered mode")
            } else {
                locale.pick("手动范围 15–400 ms", "Manual range 15–400 ms")
            },
            SS_NOPREFIX | SS_RIGHT,
            0,
            BUFFER_HINT_LABEL,
            fonts.small,
            [314, 420, 170, 18],
        )?;
        window.mode_buffered_btn = make_button(
            "",
            MODE_BUFFERED,
            if is_buffered {
                ButtonKind::Primary
            } else {
                ButtonKind::Secondary
            },
            [36, 442, 220, 30],
        )?;
        window.mode_realtime_btn = make_button(
            "",
            MODE_REALTIME,
            if is_buffered {
                ButtonKind::Secondary
            } else {
                ButtonKind::Primary
            },
            [264, 442, 220, 30],
        )?;
        let auto = config.buffer_mode == BufferMode::Auto;
        window.auto_buffer = make_checkbox("", AUTO_BUFFER, auto, [36, 488, 98, 24])?;
        create(
            w!("Static"),
            "",
            SS_NOPREFIX,
            0,
            MANUAL_LABEL,
            fonts.body,
            [138, 491, 46, 20],
        )?;
        window.buffer = create(
            w!("Edit"),
            &config.buffer_ms.to_string(),
            WS_TABSTOP | ES_NUMBER as u32 | ES_AUTOHSCROLL as u32 | ES_CENTER as u32,
            0,
            BUFFER,
            fonts.body,
            [194, 490, 62, 19],
        )?;
        create(
            w!("Static"),
            "ms",
            SS_NOPREFIX,
            0,
            MUTED_LABEL,
            fonts.body,
            [270, 491, 28, 20],
        )?;
        window.save_btn = make_button("", SAVE, ButtonKind::TealSoft, [384, 484, 100, 30])?;
        unsafe {
            EnableWindow(window.auto_buffer, i32::from(!is_buffered));
            EnableWindow(window.buffer, i32::from(!is_buffered && !auto));
            EnableWindow(window.save_btn, i32::from(!is_buffered));
        }
        window.buffer_status = create(
            w!("Static"),
            "",
            SS_NOPREFIX,
            0,
            BUFFER_STATUS_LABEL,
            fonts.small,
            [36, 522, 448, 34],
        )?;
        window.save_status = create(
            w!("Static"),
            "",
            SS_NOPREFIX | SS_ENDELLIPSIS,
            0,
            SAVE_FEEDBACK,
            fonts.small,
            [36, 554, 448, 18],
        )?;
        window.auto_connect =
            make_checkbox("", AUTO_CONNECT, config.auto_connect, [36, 580, 188, 24])?;
        window.reconnect = make_checkbox("", RECONNECT, config.reconnect, [234, 580, 190, 24])?;

        // Card 4: Dropout Diagnostics (y = 622..692)
        create(
            w!("Static"),
            "",
            SS_NOPREFIX,
            0,
            DIAGNOSTICS_HEADING,
            fonts.section,
            [36, 634, 176, 20],
        )?;
        window.diag_note = create(
            w!("Static"),
            locale.pick(
                "本地滚动记录 · 不采集音频",
                "Local rolling log · No audio saved",
            ),
            SS_NOPREFIX | SS_ENDELLIPSIS,
            0,
            DIAG_NOTE_LABEL,
            fonts.small,
            [36, 658, 190, 18],
        )?;
        window.mark_btn = make_button("", MARK_DROPOUT, ButtonKind::TealSoft, [232, 642, 94, 30])?;
        window.report_btn =
            make_button("", OPEN_SUMMARY, ButtonKind::Secondary, [332, 642, 74, 30])?;
        make_button("", OPEN_LOGS, ButtonKind::Secondary, [412, 642, 72, 30])?;

        create(
            w!("Static"),
            "",
            SS_NOPREFIX,
            0,
            LANGUAGE_LABEL,
            fonts.body,
            [36, 708, 72, 20],
        )?;
        window.language = create(
            w!("ComboBox"),
            "",
            WS_TABSTOP | CBS_DROPDOWNLIST as u32,
            0,
            LANGUAGE,
            fonts.body,
            [112, 704, 164, 108],
        )?;

        // Card 5: Update Notification Banner (y = 736..804, shown only when active)
        window.update_title = create(
            w!("Static"),
            "",
            SS_NOPREFIX | SS_ENDELLIPSIS,
            0,
            UPDATE_TITLE_LABEL,
            fonts.section,
            [42, 747, 224, 20],
        )?;
        window.update_detail = create(
            w!("Static"),
            "",
            SS_NOPREFIX | SS_ENDELLIPSIS,
            0,
            UPDATE_DETAIL_LABEL,
            fonts.small,
            [42, 769, 224, 24],
        )?;
        window.update_primary_btn =
            make_button("", UPDATE_PRIMARY, ButtonKind::Primary, [272, 755, 118, 30])?;
        window.update_release_btn = make_button(
            "",
            UPDATE_RELEASE,
            ButtonKind::Secondary,
            [396, 755, 88, 30],
        )?;
        unsafe {
            for control in [
                window.update_title,
                window.update_detail,
                window.update_primary_btn,
                window.update_release_btn,
            ] {
                ShowWindow(control, SW_HIDE);
            }
        }

        window.set_language(locale, config.language);
        Ok(window)
    }

    pub fn show(&self) {
        unsafe {
            ShowWindow(self.hwnd, SW_RESTORE);
            SetForegroundWindow(self.hwnd);
        }
    }

    pub fn hide(&self) {
        unsafe { ShowWindow(self.hwnd, SW_HIDE) };
    }

    pub fn set_on_session_end(&self, callback: impl Fn() + 'static) {
        *self.context.on_session_end.borrow_mut() = Some(Box::new(callback));
    }

    pub fn visible(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd) != 0 }
    }

    pub fn sync_stream_mode(&self, config: &Config) {
        let is_buffered = config.stream_mode == StreamMode::Buffered;
        let manual = config.buffer_mode == BufferMode::Manual;
        self.context.stream_mode.set(config.stream_mode);
        self.context.manual_enabled.set(manual);
        self.sync_buffer_hint();
        set_button_kind(
            self.mode_buffered_btn,
            if is_buffered {
                ButtonKind::Primary
            } else {
                ButtonKind::Secondary
            },
        );
        set_button_kind(
            self.mode_realtime_btn,
            if is_buffered {
                ButtonKind::Secondary
            } else {
                ButtonKind::Primary
            },
        );
        unsafe {
            EnableWindow(self.auto_buffer, i32::from(!is_buffered));
            EnableWindow(self.buffer, i32::from(!is_buffered && manual));
            EnableWindow(self.save_btn, i32::from(!is_buffered));
            InvalidateRect(self.mode_buffered_btn, null(), 0);
            InvalidateRect(self.mode_realtime_btn, null(), 0);
            InvalidateRect(self.auto_buffer, null(), 0);
            InvalidateRect(self.save_btn, null(), 0);
            let frame = self.context.rect(186, 484, 78, 30);
            InvalidateRect(self.hwnd, &frame, 0);
        }
    }

    fn sync_buffer_hint(&self) {
        let locale = self.context.locale.get();
        set_text(
            self.buffer_hint,
            if self.context.stream_mode.get() == StreamMode::Buffered {
                locale.pick("TCP 2s 缓冲模式", "TCP 2s buffered mode")
            } else {
                locale.pick("手动范围 15–400 ms", "Manual range 15–400 ms")
            },
        );
    }

    pub fn sync_language_choice(&self, language: Language) {
        if let Some(index) = LANGUAGES.iter().position(|&choice| choice == language) {
            unsafe { SendMessageW(self.language, CB_SETCURSEL, index, 0) };
        }
    }

    pub fn set_language(&self, locale: UiLocale, language: Language) {
        self.context.locale.set(locale);
        for (id, zh, en) in [
            (DISCONNECT, "断开", "Disconnect"),
            (DEVICES_HEADING, "发现的设备", "Discovered Devices"),
            (CONNECT_DEVICE, "连接", "Connect"),
            (
                STREAM_HEADING,
                "传输模式与网络缓冲",
                "Streaming Mode & Buffer",
            ),
            (
                MODE_BUFFERED,
                "稳连模式 (2s 缓冲)",
                "Stable Mode (2s Buffer)",
            ),
            (
                MODE_REALTIME,
                "低延迟模式 (实时)",
                "Low-Latency Mode (Realtime)",
            ),
            (AUTO_BUFFER, "自动调整", "Auto buffer"),
            (MANUAL_LABEL, "手动值", "Manual"),
            (SAVE, "保存缓冲", "Save Buffer"),
            (AUTO_CONNECT, "启动时自动连接", "Auto-connect on launch"),
            (RECONNECT, "断线自动重连", "Auto-reconnect on drop"),
            (DIAGNOSTICS_HEADING, "断音诊断", "Dropout Diagnostics"),
            (MARK_DROPOUT, "标记断音", "Mark Dropout"),
            (OPEN_SUMMARY, "诊断摘要", "Summary"),
            (OPEN_LOGS, "日志目录", "Open Logs"),
            (LANGUAGE_LABEL, "语言", "Language"),
        ] {
            let control = unsafe { GetDlgItem(self.hwnd, id as i32) };
            set_text(control, locale.pick(zh, en));
        }
        unsafe {
            SendMessageW(self.language, CB_RESETCONTENT, 0, 0);
            for label in [locale.pick("跟随系统", "System"), "English", "简体中文"] {
                let label = wide(label);
                SendMessageW(self.language, CB_ADDSTRING, 0, label.as_ptr() as isize);
            }
        }
        self.sync_language_choice(language);
        self.sync_buffer_hint();
        self.save_feedback("");
        if self.context.devices.borrow().is_empty() {
            self.sync_device_list(&[], self.context.scanning.get(), true);
        }
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }

    pub fn sync_buffer(&self, config: &Config) {
        let is_buffered = self.context.stream_mode.get() == StreamMode::Buffered;
        let manual = config.buffer_mode == BufferMode::Manual;
        self.context.manual_enabled.set(manual);
        unsafe {
            SendMessageW(self.auto_buffer, BM_SETCHECK, usize::from(!manual), 0);
            InvalidateRect(self.auto_buffer, null(), 0);
            EnableWindow(self.buffer, i32::from(!is_buffered && manual));
            let frame = self.context.rect(186, 484, 78, 30);
            InvalidateRect(self.hwnd, &frame, 0);
        }
        self.restore_manual_value(config.buffer_ms);
    }

    pub fn sync_options(&self, config: &Config) {
        unsafe {
            SendMessageW(
                self.auto_connect,
                BM_SETCHECK,
                usize::from(config.auto_connect),
                0,
            );
            InvalidateRect(self.auto_connect, null(), 0);
            SendMessageW(
                self.reconnect,
                BM_SETCHECK,
                usize::from(config.reconnect),
                0,
            );
            InvalidateRect(self.reconnect, null(), 0);
        }
    }

    pub fn action(&self, message: &MSG) -> Option<Action> {
        if message.hwnd != self.hwnd || message.message != ACTION {
            return None;
        }
        match message.wParam {
            0 => Some(Action::Show),
            SAVE => Some(Action::SaveBuffer),
            LANGUAGE => LANGUAGES
                .get(message.lParam as usize)
                .copied()
                .map(Action::SetLanguage),
            MODE_BUFFERED => Some(Action::SelectStreamMode(StreamMode::Buffered)),
            MODE_REALTIME => Some(Action::SelectStreamMode(StreamMode::Realtime)),
            DISCONNECT => Some(Action::Disconnect),
            REFRESH_DEVICES => Some(Action::RefreshDevices),
            CONNECT_DEVICE => Some(Action::ConnectSelected),
            AUTO_CONNECT => Some(Action::ToggleAutoConnect(message.lParam != 0)),
            RECONNECT => Some(Action::ToggleReconnect(message.lParam != 0)),
            MARK_DROPOUT => Some(Action::MarkDropout),
            OPEN_SUMMARY => Some(Action::OpenSummary),
            OPEN_LOGS => Some(Action::OpenLogs),
            UPDATE_PRIMARY => Some(Action::UpdatePrimary),
            UPDATE_RELEASE => Some(Action::UpdateSecondary),
            _ => None,
        }
    }

    pub fn handle_keyboard(&self, message: &MSG) -> bool {
        unsafe { IsWindowVisible(self.hwnd) != 0 && IsDialogMessageW(self.hwnd, message) != 0 }
    }

    pub fn render(&self, view: &ViewState<'_>) {
        let tone_changed = self.context.tone.replace(view.tone) != view.tone;
        let pill_changed = {
            let mut pill = self.context.header_pill.borrow_mut();
            if *pill != view.header_pill {
                pill.clear();
                pill.push_str(view.header_pill);
                true
            } else {
                false
            }
        };

        let locale = self.context.locale.get();
        set_text(
            self.target,
            &if locale.is_english() {
                format!("Target: {}", view.target)
            } else {
                format!("当前目标  {}", view.target)
            },
        );
        set_text(self.status, view.status);
        let detail = if !view.detail.is_empty() {
            view.detail
        } else {
            match view.tone {
                StatusTone::Connected => locale.pick(
                    "系统默认播放设备的音频正通过 AirPlay 2 实时传输。",
                    "Streaming Windows default playback audio over AirPlay 2.",
                ),
                StatusTone::Connecting => locale.pick(
                    "正在与接收端建立 AirPlay 2 加密会话并同步时钟…",
                    "Establishing an encrypted AirPlay 2 session and syncing clock…",
                ),
                StatusTone::Retry => locale.pick(
                    "正在等待自动重连至接收端…",
                    "Waiting to reconnect automatically to the receiver…",
                ),
                StatusTone::Failed => locale.pick(
                    "请检查网络或配对状态后重试。",
                    "Check your network or AirPlay pairing status and try again.",
                ),
                StatusTone::Idle => locale.pick(
                    "在下方列表选择 HomePod 即可连接，也可通过系统托盘或 CLI 控制。",
                    "Select a HomePod below to connect, or control via tray menu or CLI.",
                ),
            }
        };
        set_text(self.detail, detail);
        unsafe { EnableWindow(self.disconnect, view.can_disconnect.into()) };
        set_text(self.buffer_status, view.buffer_status);

        let meta = if view.scanning {
            locale
                .pick("正在扫描本地网络…", "Scanning network…")
                .to_string()
        } else if view.devices.is_empty() {
            locale
                .pick("暂未发现可用设备", "No devices found")
                .to_string()
        } else if locale.is_english() {
            if view.devices.len() == 1 {
                "1 HomePod available".to_string()
            } else {
                format!("{} HomePods available", view.devices.len())
            }
        } else {
            format!("{} 台可用 HomePod", view.devices.len())
        };
        set_text(self.devices_meta, &meta);
        set_text(
            self.refresh_btn,
            if view.scanning {
                locale.pick("扫描中…", "Scanning…")
            } else {
                locale.pick("刷新", "Refresh")
            },
        );
        unsafe { EnableWindow(self.refresh_btn, (!view.scanning).into()) };

        self.sync_device_list(view.devices, view.scanning, false);

        unsafe {
            SendMessageW(
                self.auto_connect,
                BM_SETCHECK,
                usize::from(view.auto_connect),
                0,
            );
            InvalidateRect(self.auto_connect, null(), 0);
            SendMessageW(self.reconnect, BM_SETCHECK, usize::from(view.reconnect), 0);
            InvalidateRect(self.reconnect, null(), 0);
            EnableWindow(
                self.mark_btn,
                i32::from(view.diagnostics_enabled && !view.mark_busy),
            );
            EnableWindow(self.report_btn, i32::from(!view.report_busy));
        }
        set_text(self.diag_note, view.diag_note);

        let banner_visible = view.update_banner.is_some();
        let banner_toggled =
            self.context.update_banner_visible.replace(banner_visible) != banner_visible;
        let banner_error = view
            .update_banner
            .as_ref()
            .is_some_and(|banner| banner.is_error);
        let banner_error_changed =
            self.context.update_banner_error.replace(banner_error) != banner_error;

        if banner_toggled {
            let target_h = if banner_visible {
                WINDOW_H_BANNER
            } else {
                WINDOW_H
            };
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: self.context.scale(WINDOW_W),
                bottom: self.context.scale(target_h),
            };
            unsafe {
                AdjustWindowRectExForDpi(
                    &mut rect,
                    STYLE,
                    0,
                    WS_EX_CONTROLPARENT,
                    self.context.dpi,
                );
                SetWindowPos(
                    self.hwnd,
                    null_mut(),
                    0,
                    0,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }

        if let Some(banner) = &view.update_banner {
            let text_w = if banner.primary_label.is_some() {
                224
            } else {
                348
            };
            unsafe {
                SetWindowPos(
                    self.update_title,
                    null_mut(),
                    self.context.scale(42),
                    self.context.scale(715),
                    self.context.scale(text_w),
                    self.context.scale(20),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                SetWindowPos(
                    self.update_detail,
                    null_mut(),
                    self.context.scale(42),
                    self.context.scale(737),
                    self.context.scale(text_w),
                    self.context.scale(24),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            set_text(self.update_title, banner.title);
            set_text(self.update_detail, banner.detail);
            set_text(self.update_release_btn, banner.secondary_label);
            unsafe {
                ShowWindow(self.update_title, SW_SHOWNOACTIVATE);
                ShowWindow(self.update_detail, SW_SHOWNOACTIVATE);
                ShowWindow(self.update_release_btn, SW_SHOWNOACTIVATE);
                if let Some(primary) = banner.primary_label {
                    set_text(self.update_primary_btn, primary);
                    EnableWindow(self.update_primary_btn, i32::from(banner.primary_enabled));
                    ShowWindow(self.update_primary_btn, SW_SHOWNOACTIVATE);
                    InvalidateRect(self.update_primary_btn, null(), 0);
                } else {
                    set_text(self.update_primary_btn, "");
                    ShowWindow(self.update_primary_btn, SW_HIDE);
                }
                InvalidateRect(self.update_title, null(), 0);
                InvalidateRect(self.update_detail, null(), 0);
                InvalidateRect(self.update_release_btn, null(), 0);
            }
        } else {
            set_text(self.update_title, "");
            set_text(self.update_detail, "");
            set_text(self.update_primary_btn, "");
            set_text(self.update_release_btn, "");
            unsafe {
                for control in [
                    self.update_title,
                    self.update_detail,
                    self.update_primary_btn,
                    self.update_release_btn,
                ] {
                    ShowWindow(control, SW_HIDE);
                }
            }
        }

        if tone_changed || pill_changed || banner_toggled || banner_error_changed {
            unsafe {
                InvalidateRect(self.hwnd, null(), 0);
                InvalidateRect(self.status, null(), 0);
            }
        }
    }

    fn sync_device_list(&self, devices: &[DeviceRow], scanning: bool, force: bool) {
        let scan_changed = self.context.scanning.replace(scanning) != scanning;
        let list_changed = *self.context.devices.borrow() != devices;
        if list_changed || scan_changed || force {
            let previous_selected = self.selected_device_id();
            *self.context.devices.borrow_mut() = devices.to_vec();
            unsafe {
                SendMessageW(self.device_list, LB_RESETCONTENT, 0, 0);
                if devices.is_empty() {
                    let locale = self.context.locale.get();
                    let placeholder = wide(if scanning {
                        locale.pick(
                            "正在搜索局域网中的 HomePod…",
                            "Scanning local network for HomePods…",
                        )
                    } else {
                        locale.pick("尚未发现可用的 HomePod", "No HomePods found")
                    });
                    SendMessageW(
                        self.device_list,
                        LB_ADDSTRING,
                        0,
                        placeholder.as_ptr() as isize,
                    );
                    SendMessageW(self.device_list, LB_SETCURSEL, usize::MAX, 0);
                    EnableWindow(self.connect_btn, 0);
                } else {
                    for row in devices {
                        let label = wide(&row.name);
                        SendMessageW(self.device_list, LB_ADDSTRING, 0, label.as_ptr() as isize);
                    }
                    let selected_index = previous_selected
                        .as_deref()
                        .and_then(|id| devices.iter().position(|d| d.id == id))
                        .or_else(|| devices.iter().position(|d| d.is_target))
                        .unwrap_or(0);
                    SendMessageW(self.device_list, LB_SETCURSEL, selected_index, 0);
                    EnableWindow(self.connect_btn, 1);
                }
                InvalidateRect(self.device_list, null(), 0);
            }
        }
    }

    pub fn selected_device_id(&self) -> Option<String> {
        let index = unsafe { SendMessageW(self.device_list, LB_GETCURSEL, 0, 0) };
        if index < 0 {
            return None;
        }
        self.context
            .devices
            .borrow()
            .get(index as usize)
            .map(|row| row.id.clone())
    }

    pub fn buffer_value(&self) -> Option<u32> {
        let mut text = [0; 16];
        let len =
            unsafe { GetWindowTextW(self.buffer, text.as_mut_ptr(), text.len() as i32) } as usize;
        // Reject a truncated value as well as empty or out-of-range input.
        if len == text.len() - 1 {
            return None;
        }
        let value = String::from_utf16(&text[..len]).ok()?.trim().parse().ok()?;
        BUFFER_MS.contains(&value).then_some(value)
    }

    pub fn buffer_mode(&self) -> BufferMode {
        if unsafe { SendMessageW(self.auto_buffer, BM_GETCHECK, 0, 0) } != 0 {
            BufferMode::Auto
        } else {
            BufferMode::Manual
        }
    }

    pub fn restore_manual_value(&self, value: u32) {
        set_text(self.buffer, &value.to_string());
    }

    pub fn save_feedback(&self, text: &str) {
        let is_error = text.contains("请输入")
            || text.contains("失败")
            || text.contains("Enter ")
            || text.contains("Failed");
        self.context.save_feedback_error.set(is_error);
        set_text(self.save_status, text);
        unsafe { InvalidateRect(self.save_status, null(), 0) };
    }

    pub fn session_ending(&self) -> bool {
        self.context.session_ending.get()
    }
}

impl Drop for MainWindow {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.hwnd);
            if !self.icon_big.is_null() {
                DestroyIcon(self.icon_big);
            }
            if !self.icon_small.is_null() {
                DestroyIcon(self.icon_small);
            }
        }
    }
}

fn install_owner_button(hwnd: HWND, kind: ButtonKind) {
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, kind as isize);
        let prev = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, owner_button_proc as *const () as isize);
        let _ = ORIG_BUTTON_PROC.compare_exchange(
            0,
            prev as usize,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
}

fn set_button_kind(hwnd: HWND, kind: ButtonKind) {
    unsafe {
        let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as usize;
        let hover = data & 0x100;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ((kind as usize) | hover) as isize);
    }
}

fn install_checkbox(hwnd: HWND) {
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let prev = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, checkbox_proc as *const () as isize);
        let _ = ORIG_BUTTON_PROC.compare_exchange(
            0,
            prev as usize,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
}

unsafe fn call_orig_button(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let proc_addr = ORIG_BUTTON_PROC.load(Ordering::Relaxed);
    if proc_addr != 0 {
        let proc: WNDPROC = Some(unsafe {
            core::mem::transmute::<
                usize,
                unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
            >(proc_addr)
        });
        unsafe { CallWindowProcW(proc, hwnd, msg, wparam, lparam) }
    } else {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

unsafe extern "system" fn owner_button_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_MOUSEMOVE => {
            let data = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as usize;
            if data & 0x100 == 0 {
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, (data | 0x100) as isize);
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    TrackMouseEvent(&mut track);
                    InvalidateRect(hwnd, null(), 0);
                }
            }
            unsafe { call_orig_button(hwnd, message, wparam, lparam) }
        }
        WM_MOUSELEAVE => {
            let data = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as usize;
            if data & 0x100 != 0 {
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, (data & !0x100) as isize);
                    InvalidateRect(hwnd, null(), 0);
                }
            }
            unsafe { call_orig_button(hwnd, message, wparam, lparam) }
        }
        WM_ERASEBKGND => 1,
        _ => unsafe { call_orig_button(hwnd, message, wparam, lparam) },
    }
}

unsafe extern "system" fn checkbox_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_MOUSEMOVE => {
            if unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } == 0 {
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 1);
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    TrackMouseEvent(&mut track);
                    InvalidateRect(hwnd, null(), 0);
                }
            }
            unsafe { call_orig_button(hwnd, message, wparam, lparam) }
        }
        WM_MOUSELEAVE => unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            InvalidateRect(hwnd, null(), 0);
            call_orig_button(hwnd, message, wparam, lparam)
        },
        WM_ERASEBKGND => 1,
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_LBUTTONDBLCLK | BM_SETCHECK | BM_SETSTATE
        | WM_ENABLE | WM_SETFOCUS | WM_KILLFOCUS | WM_KEYDOWN | WM_KEYUP => {
            let result = unsafe { call_orig_button(hwnd, message, wparam, lparam) };
            unsafe { RedrawWindow(hwnd, null(), null_mut(), RDW_INVALIDATE | RDW_UPDATENOW) };
            result
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            if !hdc.is_null() {
                unsafe { paint_checkbox(hwnd, hdc) };
                unsafe { EndPaint(hwnd, &ps) };
            }
            0
        }
        _ => unsafe { call_orig_button(hwnd, message, wparam, lparam) },
    }
}

unsafe fn paint_checkbox(hwnd: HWND, hdc: HDC) {
    let mut rc = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rc) };
    let parent = unsafe { GetParent(hwnd) };
    let (dpi, font) = match unsafe { window_context(parent) } {
        Some(ctx) => (ctx.dpi, ctx.fonts.body),
        None => (96, null_mut()),
    };
    let scale = |px: i32| px * dpi as i32 / 96;

    let bg = unsafe { CreateSolidBrush(BG_CARD) };
    unsafe { FillRect(hdc, &rc, bg) };
    unsafe { DeleteObject(bg) };

    let checked = unsafe { call_orig_button(hwnd, BM_GETCHECK, 0, 0) } != 0;
    let hovered = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } != 0;
    let enabled = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32 & WS_DISABLED == 0;

    let box_size = scale(16).max(14);
    let box_y = (rc.bottom - box_size) / 2;
    let box_rc = RECT {
        left: 1,
        top: box_y,
        right: 1 + box_size,
        bottom: box_y + box_size,
    };

    let (fill, border) = if !enabled {
        (BG_DISABLED, BORDER_CARD)
    } else if checked {
        let teal = if hovered { TEAL_HOVER } else { TEAL_PRIMARY };
        (teal, teal)
    } else if hovered {
        (TEAL_SOFT_BG, TEAL_PRIMARY)
    } else {
        (BG_CARD, BORDER_HOVER)
    };
    unsafe { fill_round_rect(hdc, box_rc, scale(4), fill, Some(border)) };

    if checked {
        let pen = unsafe { CreatePen(PS_SOLID, scale(2).max(2), BG_CARD) };
        let old_pen = unsafe { SelectObject(hdc, pen) };
        let x1 = box_rc.left + box_size * 24 / 100;
        let y1 = box_rc.top + box_size * 52 / 100;
        let x2 = box_rc.left + box_size * 44 / 100;
        let y2 = box_rc.top + box_size * 72 / 100;
        let x3 = box_rc.left + box_size * 78 / 100;
        let y3 = box_rc.top + box_size * 30 / 100;
        unsafe {
            MoveToEx(hdc, x1, y1, null_mut());
            LineTo(hdc, x2, y2);
            LineTo(hdc, x3, y3);
            SelectObject(hdc, old_pen);
            DeleteObject(pen);
        }
    }

    let mut text = [0u16; 128];
    let len = unsafe { GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32) };
    if len > 0 {
        let mut text_rc = RECT {
            left: box_rc.right + scale(8),
            top: rc.top,
            right: rc.right,
            bottom: rc.bottom,
        };
        let old_font = if !font.is_null() {
            unsafe { SelectObject(hdc, font) }
        } else {
            null_mut()
        };
        unsafe {
            SetBkMode(hdc, TRANSPARENT as i32);
            SetTextColor(hdc, if enabled { TEXT_PRIMARY } else { TEXT_DISABLED });
            DrawTextW(
                hdc,
                text.as_ptr(),
                len,
                &mut text_rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            if !old_font.is_null() {
                SelectObject(hdc, old_font);
            }
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            if let Some(context) = unsafe { window_context(hwnd) } {
                let mut ps = PAINTSTRUCT::default();
                let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
                if !hdc.is_null() {
                    unsafe { paint_main(hwnd, hdc, context) };
                    unsafe { EndPaint(hwnd, &ps) };
                }
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        WM_MEASUREITEM => {
            if let Some(context) = unsafe { window_context(hwnd) } {
                let item = unsafe { &mut *(lparam as *mut MEASUREITEMSTRUCT) };
                if item.CtlID as usize == DEVICE_LIST {
                    item.itemHeight = context.scale(DEVICE_ROW_H) as u32;
                    return 1;
                }
            }
            0
        }
        WM_DRAWITEM => {
            if let Some(context) = unsafe { window_context(hwnd) } {
                let item = unsafe { &*(lparam as *const DRAWITEMSTRUCT) };
                if item.CtlType == ODT_BUTTON {
                    unsafe { draw_owner_button(item, context) };
                    return 1;
                }
                if item.CtlType == ODT_LISTBOX && item.CtlID as usize == DEVICE_LIST {
                    unsafe { draw_device_item(item, context) };
                    return 1;
                }
            }
            0
        }
        WM_CTLCOLORSTATIC => {
            if let Some(context) = unsafe { window_context(hwnd) } {
                let hdc = wparam as HDC;
                let child = lparam as HWND;
                let id = unsafe { GetDlgCtrlID(child) } as usize;
                unsafe { SetBkMode(hdc, OPAQUE_MODE) };
                if id == BUFFER {
                    unsafe {
                        SetBkColor(hdc, BG_DISABLED);
                        SetTextColor(hdc, TEXT_DISABLED);
                    }
                    return context.brushes.disabled as LRESULT;
                }
                if matches!(id, UPDATE_TITLE_LABEL | UPDATE_DETAIL_LABEL) {
                    let is_error = context.update_banner_error.get();
                    let (bg, brush, fg) = if is_error {
                        (
                            ROSE_BG,
                            context.brushes.rose_soft,
                            if id == UPDATE_TITLE_LABEL {
                                ROSE_TEXT
                            } else {
                                TEXT_SECONDARY
                            },
                        )
                    } else {
                        (
                            TEAL_SOFT_BG,
                            context.brushes.teal_soft,
                            if id == UPDATE_TITLE_LABEL {
                                TEAL_PRIMARY
                            } else {
                                TEXT_SECONDARY
                            },
                        )
                    };
                    unsafe {
                        SetBkColor(hdc, bg);
                        SetTextColor(hdc, fg);
                    }
                    return brush as LRESULT;
                }
                let color = match id {
                    TARGET_LABEL => TEXT_PRIMARY,
                    STATUS_LABEL => context.tone.get().colors().1,
                    DEVICES_HEADING | STREAM_HEADING | DIAGNOSTICS_HEADING => TEXT_SECONDARY,
                    SAVE_FEEDBACK => {
                        if context.save_feedback_error.get() {
                            ROSE_TEXT
                        } else {
                            EMERALD_TEXT
                        }
                    }
                    BUFFER_STATUS_LABEL => TEXT_SECONDARY,
                    _ => TEXT_MUTED,
                };
                unsafe {
                    SetBkColor(hdc, BG_CARD);
                    SetTextColor(hdc, color);
                }
                return context.brushes.card as LRESULT;
            }
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        WM_CTLCOLOREDIT => {
            if let Some(context) = unsafe { window_context(hwnd) } {
                let hdc = wparam as HDC;
                unsafe {
                    SetBkColor(hdc, BG_CARD);
                    SetTextColor(hdc, TEXT_PRIMARY);
                }
                return context.brushes.card as LRESULT;
            }
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        WM_CTLCOLORLISTBOX => {
            if let Some(context) = unsafe { window_context(hwnd) } {
                let hdc = wparam as HDC;
                unsafe {
                    SetBkColor(hdc, BG_CARD);
                    SetTextColor(hdc, TEXT_PRIMARY);
                }
                return context.brushes.card as LRESULT;
            }
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        WM_CLOSE => {
            unsafe { ShowWindow(hwnd, SW_HIDE) };
            if let Some(context) = unsafe { window_context(hwnd) } {
                let _ = context.log.lifecycle("WINDOW hidden reason=WM_CLOSE");
            }
            0
        }
        WM_QUERYENDSESSION => {
            if let Some(context) = unsafe { window_context(hwnd) } {
                let _ = context.log.lifecycle(format!(
                    "SESSION query reason=WM_QUERYENDSESSION flags=0x{:08x}",
                    lparam as u32
                ));
            }
            1
        }
        WM_ENDSESSION => {
            if let Some(context) = unsafe { window_context(hwnd) } {
                let ending = wparam != 0;
                if ending {
                    // Signal all workers and post WM_QUIT immediately before any blocking disk sync.
                    context.session_ending.set(true);
                    if let Some(callback) = context.on_session_end.borrow().as_ref() {
                        callback();
                    }
                    unsafe { PostQuitMessage(0) };
                }
                let _ = context.log.lifecycle(format!(
                    "SESSION {} reason=WM_ENDSESSION flags=0x{:08x}",
                    if ending { "ending" } else { "cancelled" },
                    lparam as u32
                ));
            }
            0
        }
        WM_COMMAND if (wparam >> 16) == CBN_SELCHANGE as usize && wparam & 0xffff == LANGUAGE => {
            let selection = unsafe { SendMessageW(lparam as HWND, CB_GETCURSEL, 0, 0) };
            if selection >= 0 {
                unsafe { PostMessageW(hwnd, ACTION, LANGUAGE, selection) };
            }
            0
        }
        WM_COMMAND
            if (wparam >> 16) == BN_CLICKED as usize
                && matches!(
                    wparam & 0xffff,
                    SAVE | MODE_BUFFERED
                        | MODE_REALTIME
                        | DISCONNECT
                        | REFRESH_DEVICES
                        | CONNECT_DEVICE
                        | MARK_DROPOUT
                        | OPEN_SUMMARY
                        | OPEN_LOGS
                        | UPDATE_PRIMARY
                        | UPDATE_RELEASE
                ) =>
        {
            // Queue the action so the tray loop owns all config and connection changes.
            unsafe { PostMessageW(hwnd, ACTION, wparam & 0xffff, 0) };
            0
        }
        WM_COMMAND
            if (wparam >> 16) == BN_CLICKED as usize
                && matches!(wparam & 0xffff, AUTO_CONNECT | RECONNECT) =>
        {
            let checked = unsafe { SendMessageW(lparam as HWND, BM_GETCHECK, 0, 0) } != 0;
            unsafe { PostMessageW(hwnd, ACTION, wparam & 0xffff, isize::from(checked)) };
            0
        }
        WM_COMMAND if (wparam >> 16) == BN_CLICKED as usize && wparam & 0xffff == AUTO_BUFFER => {
            unsafe {
                let automatic = SendMessageW(lparam as HWND, BM_GETCHECK, 0, 0) != 0;
                let is_buffered = window_context(hwnd)
                    .is_some_and(|context| context.stream_mode.get() == StreamMode::Buffered);
                EnableWindow(
                    GetDlgItem(hwnd, BUFFER as i32),
                    (!is_buffered && !automatic).into(),
                );
                SetWindowTextW(GetDlgItem(hwnd, SAVE_FEEDBACK as i32), w!(""));
                if let Some(context) = window_context(hwnd) {
                    context.manual_enabled.set(!automatic);
                    let frame = context.rect(186, 484, 78, 30);
                    InvalidateRect(hwnd, &frame, 0);
                }
            }
            0
        }
        WM_COMMAND if (wparam >> 16) == EN_CHANGE as usize && wparam & 0xffff == BUFFER => {
            let feedback = unsafe { GetDlgItem(hwnd, SAVE_FEEDBACK as i32) };
            if !feedback.is_null() {
                unsafe { SetWindowTextW(feedback, w!("")) };
            }
            0
        }
        WM_COMMAND if (wparam >> 16) == LBN_DBLCLK as usize && (wparam & 0xffff) == DEVICE_LIST => {
            unsafe { PostMessageW(hwnd, ACTION, CONNECT_DEVICE, 0) };
            0
        }
        0xc000..=0xffff
            if unsafe { window_context(hwnd) }
                .is_some_and(|context| context.activation == message) =>
        {
            1
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

const OPAQUE_MODE: i32 = 2;

unsafe fn paint_main(hwnd: HWND, hdc: HDC, ctx: &WindowContext) {
    let mut client = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client) };
    let w = (client.right - client.left).max(1);
    let h = (client.bottom - client.top).max(1);

    let mem_dc = unsafe { CreateCompatibleDC(hdc) };
    let bmp = unsafe { CreateCompatibleBitmap(hdc, w, h) };
    let old_bmp = unsafe { SelectObject(mem_dc, bmp) };

    // 1. Canvas fill.
    unsafe { FillRect(mem_dc, &client, ctx.brushes.canvas) };

    // 2. Top Brand Header (y = 14..60).
    let logo_x = ctx.scale(20);
    let logo_y = ctx.scale(16);
    unsafe { blit_bgrx(mem_dc, logo_x, logo_y, ctx.logo_size, &ctx.logo_bgrx) };

    unsafe {
        SetBkMode(mem_dc, TRANSPARENT as i32);
        let old_font = SelectObject(mem_dc, ctx.fonts.badge);

        // Measure and draw top-right live status pill first so the brand header
        // never collides with it at any DPI or locale.
        let (accent, pill_text_color, pill_bg, pill_border) = ctx.tone.get().colors();
        let pill_text = ctx.header_pill.borrow();
        let pill_wide = wide(&pill_text);
        let mut text_size = SIZE::default();
        let text_len = pill_wide.len().saturating_sub(1) as i32;
        GetTextExtentPoint32W(mem_dc, pill_wide.as_ptr(), text_len, &mut text_size);
        let pill_w_px = (text_size.cx + ctx.scale(38)).clamp(ctx.scale(84), ctx.scale(196));
        let pill_right = ctx.scale(WINDOW_W - 20);
        let pill_rc = RECT {
            left: pill_right - pill_w_px,
            top: ctx.scale(21),
            right: pill_right,
            bottom: ctx.scale(21 + 28),
        };
        fill_round_rect(mem_dc, pill_rc, ctx.scale(14), pill_bg, Some(pill_border));

        let dot_d = ctx.scale(8);
        let dot_x = pill_rc.left + ctx.scale(12);
        let dot_y = (pill_rc.top + pill_rc.bottom - dot_d) / 2;
        fill_aa_circle(mem_dc, dot_x, dot_y, dot_d as u32, accent, pill_bg);

        SetTextColor(mem_dc, pill_text_color);
        let mut label_rc = RECT {
            left: dot_x + dot_d + ctx.scale(7),
            top: pill_rc.top,
            right: pill_rc.right - ctx.scale(10),
            bottom: pill_rc.bottom,
        };
        DrawTextW(
            mem_dc,
            pill_wide.as_ptr(),
            -1,
            &mut label_rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );

        let header_left = ctx.scale(68);
        let header_right = (pill_rc.left - ctx.scale(10)).max(header_left);

        SelectObject(mem_dc, ctx.fonts.title);
        SetTextColor(mem_dc, TEXT_PRIMARY);
        let mut title_rc = RECT {
            left: header_left,
            top: ctx.scale(15),
            right: header_right,
            bottom: ctx.scale(15 + 23),
        };
        let title = wide("HomePod SoundBridge");
        DrawTextW(
            mem_dc,
            title.as_ptr(),
            -1,
            &mut title_rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );

        SelectObject(mem_dc, ctx.fonts.small);
        SetTextColor(mem_dc, TEXT_MUTED);
        let mut sub_rc = RECT {
            left: header_left,
            top: ctx.scale(39),
            right: header_right,
            bottom: ctx.scale(39 + 18),
        };
        let sub = wide(&header_subtitle(ctx.locale.get()));
        DrawTextW(
            mem_dc,
            sub.as_ptr(),
            -1,
            &mut sub_rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(mem_dc, old_font);
    }

    // 3. Cards.
    let card_radius = ctx.scale(12);
    let card1 = ctx.rect(20, 72, 480, 112);
    let card2 = ctx.rect(20, 196, 480, 198);
    let card3 = ctx.rect(20, 406, 480, 204);
    let card4 = ctx.rect(20, 622, 480, 70);
    for card in [card1, card2, card3, card4] {
        unsafe { fill_round_rect(mem_dc, card, card_radius, BG_CARD, Some(BORDER_CARD)) };
    }
    if ctx.update_banner_visible.get() {
        let banner = ctx.rect(20, 736, 480, 68);
        let (bg, border, stripe_color) = if ctx.update_banner_error.get() {
            (ROSE_BG, ROSE_BORDER, ROSE_ACCENT)
        } else {
            (TEAL_SOFT_BG, TEAL_SOFT_BORDER, TEAL_PRIMARY)
        };
        unsafe {
            fill_round_rect(mem_dc, banner, card_radius, bg, Some(border));
            let stripe = ctx.rect(28, 748, 4, 44);
            fill_round_rect(mem_dc, stripe, ctx.scale(2), stripe_color, None);
        }
    }

    // Card 1 vertical accent stripe & anti-aliased status dot.
    let (accent, _, _, _) = ctx.tone.get().colors();
    let stripe = ctx.rect(28, 86, 4, 84);
    unsafe { fill_round_rect(mem_dc, stripe, ctx.scale(2), accent, None) };
    let status_dot_d = ctx.scale(8);
    unsafe {
        fill_aa_circle(
            mem_dc,
            ctx.scale(42),
            ctx.scale(123),
            status_dot_d as u32,
            accent,
            BG_CARD,
        )
    };

    // Card 2 device list subtle border container.
    let list_frame = ctx.rect(36, 242, 448, 142);
    unsafe { fill_round_rect(mem_dc, list_frame, ctx.scale(8), BG_CARD, Some(BORDER_CARD)) };

    // Card 3 rounded manual buffer input box & subtle horizontal divider.
    let manual = ctx.context_manual();
    let input_frame = ctx.rect(186, 484, 78, 30);
    unsafe {
        fill_round_rect(
            mem_dc,
            input_frame,
            ctx.scale(6),
            if manual { BG_CARD } else { BG_DISABLED },
            Some(if manual { BORDER_INPUT } else { BORDER_CARD }),
        );
    }
    let divider_rc = ctx.rect(36, 574, 448, 1);
    let div_brush = unsafe { CreateSolidBrush(DIVIDER) };
    unsafe {
        FillRect(mem_dc, &divider_rc, div_brush);
        DeleteObject(div_brush);
    }

    unsafe {
        BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        DeleteObject(bmp);
        DeleteDC(mem_dc);
    }
}

impl WindowContext {
    fn context_manual(&self) -> bool {
        self.stream_mode.get() == StreamMode::Realtime && self.manual_enabled.get()
    }
}

unsafe fn draw_owner_button(item: &DRAWITEMSTRUCT, ctx: &WindowContext) {
    let hdc = item.hDC;
    let rc = item.rcItem;
    let disabled = item.itemState & ODS_DISABLED != 0;
    let pressed = item.itemState & ODS_SELECTED != 0;
    let data = unsafe { GetWindowLongPtrW(item.hwndItem, GWLP_USERDATA) } as usize;
    let kind = ButtonKind::from_userdata(data);
    let hovered = !disabled && (data & 0x100 != 0);

    // Paint clean card surface behind rounded corners.
    let ctrl_id = unsafe { GetDlgCtrlID(item.hwndItem) } as usize;
    let surface = if matches!(ctrl_id, UPDATE_PRIMARY | UPDATE_RELEASE) {
        if ctx.update_banner_error.get() {
            ctx.brushes.rose_soft
        } else {
            ctx.brushes.teal_soft
        }
    } else {
        ctx.brushes.card
    };
    unsafe { FillRect(hdc, &rc, surface) };

    let (fill, border, text_color) = if disabled {
        (BG_DISABLED, Some(BORDER_CARD), TEXT_DISABLED)
    } else {
        match kind {
            ButtonKind::Primary => {
                let bg = if pressed {
                    TEAL_PRESSED
                } else if hovered {
                    TEAL_HOVER
                } else {
                    TEAL_PRIMARY
                };
                (bg, None, BG_CARD)
            }
            ButtonKind::TealSoft => {
                let bg = if pressed {
                    rgb(207, 234, 240)
                } else if hovered {
                    rgb(218, 239, 244)
                } else {
                    TEAL_SOFT_BG
                };
                (bg, Some(TEAL_SOFT_BORDER), TEAL_PRIMARY)
            }
            ButtonKind::DangerSoft => {
                let bg = if pressed {
                    rgb(254, 202, 202)
                } else if hovered {
                    ROSE_HOVER_BG
                } else {
                    ROSE_BG
                };
                (bg, Some(ROSE_BORDER), ROSE_TEXT)
            }
            ButtonKind::Secondary => {
                let bg = if pressed {
                    BG_DISABLED
                } else if hovered {
                    BG_SUBTLE
                } else {
                    BG_CARD
                };
                let brd = if hovered { BORDER_HOVER } else { BORDER_INPUT };
                (bg, Some(brd), TEXT_PRIMARY)
            }
            ButtonKind::Subtle => {
                let bg = if pressed {
                    BORDER_CARD
                } else if hovered {
                    BG_DISABLED
                } else {
                    BG_SUBTLE
                };
                (bg, Some(BORDER_CARD), TEXT_SECONDARY)
            }
        }
    };

    unsafe { fill_round_rect(hdc, rc, ctx.scale(7), fill, border) };

    let mut text = [0u16; 64];
    let len = unsafe { GetWindowTextW(item.hwndItem, text.as_mut_ptr(), text.len() as i32) };
    if len > 0 {
        let mut text_rc = rc;
        if pressed {
            text_rc.top += 1;
            text_rc.bottom += 1;
        }
        unsafe {
            let old_font = SelectObject(hdc, ctx.fonts.badge);
            SetBkMode(hdc, TRANSPARENT as i32);
            SetTextColor(hdc, text_color);
            DrawTextW(
                hdc,
                text.as_ptr(),
                len,
                &mut text_rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            SelectObject(hdc, old_font);
        }
    }
}

unsafe fn draw_device_item(item: &DRAWITEMSTRUCT, ctx: &WindowContext) {
    let hdc = item.hDC;
    let rc = item.rcItem;
    unsafe { FillRect(hdc, &rc, ctx.brushes.card) };

    let devices = ctx.devices.borrow();
    if devices.is_empty() {
        let msg = wide(if ctx.scanning.get() {
            ctx.locale.get().pick(
                "正在搜索局域网中的 HomePod…",
                "Scanning local network for HomePods…",
            )
        } else {
            ctx.locale.get().pick(
                "尚未发现可用的 HomePod · 请点击右上角“刷新”",
                "No HomePods found · Click Refresh above",
            )
        });
        let mut text_rc = rc;
        unsafe {
            let old_font = SelectObject(hdc, ctx.fonts.small);
            SetBkMode(hdc, TRANSPARENT as i32);
            SetTextColor(hdc, TEXT_MUTED);
            DrawTextW(
                hdc,
                msg.as_ptr(),
                -1,
                &mut text_rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            SelectObject(hdc, old_font);
        }
        return;
    }

    let Some(row) = devices.get(item.itemID as usize) else {
        return;
    };

    let selected = item.itemState & ODS_SELECTED != 0;
    let pad_x = ctx.scale(4);
    let pad_y = ctx.scale(2);
    let inner = RECT {
        left: rc.left + pad_x,
        top: rc.top + pad_y,
        right: rc.right - pad_x,
        bottom: rc.bottom - pad_y,
    };

    if selected {
        unsafe {
            fill_round_rect(
                hdc,
                inner,
                ctx.scale(8),
                TEAL_SOFT_BG,
                Some(TEAL_SOFT_BORDER),
            );
        }
    } else if row.is_connected {
        unsafe {
            fill_round_rect(hdc, inner, ctx.scale(8), EMERALD_BG, Some(EMERALD_BORDER));
        }
    }

    // Minimalist HomePod speaker badge on the left.
    let badge_d = ctx.scale(28);
    let badge_x = inner.left + ctx.scale(10);
    let badge_y = (inner.top + inner.bottom - badge_d) / 2;
    let badge_bg = if row.is_connected {
        rgb(209, 250, 229)
    } else if selected || row.is_target {
        rgb(207, 236, 243)
    } else {
        BG_DISABLED
    };
    let glyph_color = if row.is_connected {
        EMERALD_TEXT
    } else if selected || row.is_target {
        TEAL_PRIMARY
    } else {
        TEXT_MUTED
    };
    let row_bg = if selected {
        TEAL_SOFT_BG
    } else if row.is_connected {
        EMERALD_BG
    } else {
        BG_CARD
    };
    unsafe {
        fill_aa_circle(hdc, badge_x, badge_y, badge_d as u32, badge_bg, row_bg);
        // Speaker mini-capsule inside circle.
        let body = RECT {
            left: badge_x + badge_d * 29 / 100,
            top: badge_y + badge_d * 26 / 100,
            right: badge_x + badge_d * 71 / 100,
            bottom: badge_y + badge_d * 76 / 100,
        };
        fill_round_rect(hdc, body, ctx.scale(4), glyph_color, None);
        // Subtle top touch-ring highlight.
        let ring = RECT {
            left: badge_x + badge_d * 38 / 100,
            top: badge_y + badge_d * 33 / 100,
            right: badge_x + badge_d * 62 / 100,
            bottom: badge_y + badge_d * 39 / 100,
        };
        fill_round_rect(hdc, ring, ctx.scale(2), badge_bg, None);
    }

    // Right status pill inside the row.
    let right_margin = inner.right - ctx.scale(10);
    let badge_w = ctx.scale(if ctx.locale.get().is_english() {
        80
    } else {
        72
    });
    let text_right = right_margin - badge_w - ctx.scale(8);

    if row.is_connected {
        let pill_h = ctx.scale(22);
        let pill_y = (inner.top + inner.bottom - pill_h) / 2;
        let pill_rc = RECT {
            left: right_margin - badge_w,
            top: pill_y,
            right: right_margin,
            bottom: pill_y + pill_h,
        };
        unsafe {
            fill_round_rect(
                hdc,
                pill_rc,
                ctx.scale(11),
                EMERALD_BG,
                Some(EMERALD_BORDER),
            );
            draw_single_line(
                hdc,
                ctx.fonts.badge,
                EMERALD_TEXT,
                ctx.locale.get().pick("正在播放", "Playing"),
                pill_rc,
                DT_CENTER,
            );
        }
    } else if row.is_target {
        let pill_h = ctx.scale(22);
        let pill_y = (inner.top + inner.bottom - pill_h) / 2;
        let pill_rc = RECT {
            left: right_margin - badge_w,
            top: pill_y,
            right: right_margin,
            bottom: pill_y + pill_h,
        };
        unsafe {
            fill_round_rect(
                hdc,
                pill_rc,
                ctx.scale(11),
                TEAL_SOFT_BG,
                Some(TEAL_SOFT_BORDER),
            );
            draw_single_line(
                hdc,
                ctx.fonts.badge,
                TEAL_PRIMARY,
                ctx.locale.get().pick("上次选择", "Last Used"),
                pill_rc,
                DT_CENTER,
            );
        }
    } else if selected {
        let hint_rc = RECT {
            left: right_margin - badge_w,
            top: inner.top,
            right: right_margin,
            bottom: inner.bottom,
        };
        unsafe {
            draw_single_line(
                hdc,
                ctx.fonts.small,
                TEAL_PRIMARY,
                ctx.locale.get().pick("双击连接", "Double-click"),
                hint_rc,
                DT_RIGHT,
            );
        }
    }

    // Device display name + model subtitle.
    let text_left = badge_x + badge_d + ctx.scale(10);
    let name_rc = RECT {
        left: text_left,
        top: inner.top + ctx.scale(3),
        right: text_right,
        bottom: inner.top + ctx.scale(23),
    };
    let model_rc = RECT {
        left: text_left,
        top: inner.top + ctx.scale(22),
        right: text_right,
        bottom: inner.bottom - ctx.scale(2),
    };
    unsafe {
        draw_single_line(
            hdc,
            ctx.fonts.body,
            TEXT_PRIMARY,
            &row.name,
            name_rc,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        draw_single_line(
            hdc,
            ctx.fonts.small,
            TEXT_MUTED,
            &row.model_label,
            model_rc,
            DT_LEFT | DT_END_ELLIPSIS,
        );
    }
}

unsafe fn draw_single_line(
    hdc: HDC,
    font: HFONT,
    color: u32,
    text: &str,
    mut rc: RECT,
    align: u32,
) {
    let old_font = unsafe { SelectObject(hdc, font) };
    let wide_text = wide(text);
    unsafe {
        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, color);
        DrawTextW(
            hdc,
            wide_text.as_ptr(),
            -1,
            &mut rc,
            align | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        SelectObject(hdc, old_font);
    }
}

unsafe fn fill_round_rect(hdc: HDC, rc: RECT, radius: i32, fill: u32, border: Option<u32>) {
    let brush = unsafe { CreateSolidBrush(fill) };
    let (pen, owned_pen): (HPEN, bool) = match border {
        Some(color) => (unsafe { CreatePen(PS_SOLID, 1, color) }, true),
        None => (unsafe { GetStockObject(NULL_PEN) as HPEN }, false),
    };
    let old_brush = unsafe { SelectObject(hdc, brush as HGDIOBJ) };
    let old_pen = unsafe { SelectObject(hdc, pen as HGDIOBJ) };
    let diam = (radius * 2).max(2);
    let adjust = i32::from(border.is_none());
    unsafe {
        RoundRect(
            hdc,
            rc.left,
            rc.top,
            rc.right + adjust,
            rc.bottom + adjust,
            diam,
            diam,
        );
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        DeleteObject(brush);
        if owned_pen {
            DeleteObject(pen);
        }
    }
}

unsafe fn fill_aa_circle(hdc: HDC, x: i32, y: i32, diameter: u32, color: u32, bg: u32) {
    let size = diameter.max(2);
    let mut bgrx = vec![0u8; (size * size * 4) as usize];
    let fg_r = (color & 0xff) as f32;
    let fg_g = ((color >> 8) & 0xff) as f32;
    let fg_b = ((color >> 16) & 0xff) as f32;
    let bg_r = (bg & 0xff) as f32;
    let bg_g = ((bg >> 8) & 0xff) as f32;
    let bg_b = ((bg >> 16) & 0xff) as f32;
    let center = size as f32 * 0.5;
    let radius = center - 0.35;

    for py in 0..size {
        for px in 0..size {
            let mut hits = 0.0_f32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let dx = (px as f32 + (sx as f32 + 0.5) * 0.25) - center;
                    let dy = (py as f32 + (sy as f32 + 0.5) * 0.25) - center;
                    if dx.hypot(dy) <= radius {
                        hits += 1.0;
                    }
                }
            }
            let a = hits / 16.0;
            let inv = 1.0 - a;
            let idx = ((py * size + px) * 4) as usize;
            bgrx[idx] = (fg_b * a + bg_b * inv).round().clamp(0.0, 255.0) as u8;
            bgrx[idx + 1] = (fg_g * a + bg_g * inv).round().clamp(0.0, 255.0) as u8;
            bgrx[idx + 2] = (fg_r * a + bg_r * inv).round().clamp(0.0, 255.0) as u8;
            bgrx[idx + 3] = 255;
        }
    }
    unsafe { blit_bgrx(hdc, x, y, size, &bgrx) };
}

fn premultiply_over_bgrx(rgba: &[u8], bg_colorref: u32) -> Vec<u8> {
    let bg_r = (bg_colorref & 0xff) as f32;
    let bg_g = ((bg_colorref >> 8) & 0xff) as f32;
    let bg_b = ((bg_colorref >> 16) & 0xff) as f32;
    let mut out = vec![0u8; rgba.len()];
    for (src, dst) in rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(out.as_chunks_mut::<4>().0.iter_mut())
    {
        let a = src[3] as f32 / 255.0;
        let inv = 1.0 - a;
        let r = (src[0] as f32 * a + bg_r * inv).round().clamp(0.0, 255.0) as u8;
        let g = (src[1] as f32 * a + bg_g * inv).round().clamp(0.0, 255.0) as u8;
        let b = (src[2] as f32 * a + bg_b * inv).round().clamp(0.0, 255.0) as u8;
        dst[0] = b;
        dst[1] = g;
        dst[2] = r;
        dst[3] = 255;
    }
    out
}

unsafe fn blit_bgrx(hdc: HDC, x: i32, y: i32, size: u32, bgrx: &[u8]) {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size as i32,
            biHeight: -(size as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    let _ = POINT::default();
    unsafe {
        SetDIBitsToDevice(
            hdc,
            x,
            y,
            size,
            size,
            0,
            0,
            0,
            size,
            bgrx.as_ptr().cast(),
            &info,
            DIB_RGB_COLORS,
        );
    }
}

// Only call on the window's owning thread while handling a message for this HWND.
unsafe fn window_context<'a>(hwnd: HWND) -> Option<&'a WindowContext> {
    if hwnd.is_null() {
        return None;
    }
    unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WindowContext).as_ref() }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn set_text(hwnd: HWND, text: &str) {
    unsafe { SetWindowTextW(hwnd, wide(text).as_ptr()) };
}
