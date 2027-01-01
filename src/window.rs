use std::io;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    COLOR_WINDOW, CreateFontIndirectW, DEFAULT_GUI_FONT, DeleteObject, GetStockObject, GetSysColor,
    GetSysColorBrush, HFONT, SetBkColor,
};
use windows_sys::Win32::System::SystemServices::{SS_ENDELLIPSIS, SS_NOPREFIX};
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::w;

use crate::locale::{Language, Locale};
use crate::state::{BUFFER_MS, BufferMode, Config};

const CLASS: windows_sys::core::PCWSTR = w!("HomePodCastRust.MainWindow");
const STYLE: WINDOW_STYLE = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
const ACTION: u32 = WM_APP + 1;
const SAVE: usize = 101;
const DISCONNECT: usize = 102;
const BUFFER: usize = 103;
const SAVE_FEEDBACK: usize = 104;
const AUTO_BUFFER: usize = 105;
const LANGUAGE: usize = 106;
const LANGUAGE_LABEL: usize = 107;
const BUFFER_LABEL: usize = 108;
const MANUAL_LABEL: usize = 109;
const LANGUAGES: [Language; 3] = [
    Language::System,
    Language::English,
    Language::SimplifiedChinese,
];

pub enum Action {
    SaveBuffer,
    Disconnect,
    Show,
    SetLanguage(Language),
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

pub struct MainWindow {
    hwnd: HWND,
    font: HFONT,
    target: HWND,
    status: HWND,
    detail: HWND,
    auto_buffer: HWND,
    buffer: HWND,
    buffer_status: HWND,
    save_status: HWND,
    disconnect: HWND,
}

impl MainWindow {
    pub fn new(root: &Path, config: &Config, locale: Locale) -> Result<Self> {
        let activation = activation_message(root)?;
        let dpi = unsafe { GetDpiForSystem() };
        let scale = |px: i32| px * dpi as i32 / 96;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
            hbrBackground: (COLOR_WINDOW + 1) as _,
            lpszClassName: CLASS,
            ..Default::default()
        };
        // This class is process-local. Tests can create another window in the same process.
        if unsafe { RegisterClassW(&class) } == 0
            && io::Error::last_os_error().raw_os_error() != Some(1410)
        {
            return Err(io::Error::last_os_error()).context("register main window class");
        }
        let mut rect = windows_sys::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: scale(440),
            bottom: scale(411),
        };
        unsafe { AdjustWindowRectExForDpi(&mut rect, STYLE, 0, WS_EX_CONTROLPARENT, dpi) };
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_CONTROLPARENT,
                CLASS,
                w!("HomePod Cast Rust"),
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
            return Err(io::Error::last_os_error()).context("create HomePod Cast main window");
        }
        let mut window = Self {
            hwnd,
            font: null_mut(),
            target: null_mut(),
            status: null_mut(),
            detail: null_mut(),
            auto_buffer: null_mut(),
            buffer: null_mut(),
            buffer_status: null_mut(),
            save_status: null_mut(),
            disconnect: null_mut(),
        };
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, activation as isize) };
        let mut metrics = NONCLIENTMETRICSW {
            cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        if unsafe {
            SystemParametersInfoW(
                SPI_GETNONCLIENTMETRICS,
                metrics.cbSize,
                (&mut metrics as *mut NONCLIENTMETRICSW).cast(),
                0,
            )
        } != 0
        {
            window.font = unsafe { CreateFontIndirectW(&metrics.lfMessageFont) };
        }
        let font = if window.font.is_null() {
            unsafe { GetStockObject(DEFAULT_GUI_FONT) }
        } else {
            window.font
        };
        let control = |class, title: &str, style, ex, id, [x, y, width, height]: [i32; 4]| {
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
        let label = |title, style, bounds| {
            control(w!("Static"), title, style | SS_NOPREFIX, 0, 0_usize, bounds)
        };
        window.target = label("", SS_ENDELLIPSIS, [24, 22, 392, 22])?;
        window.status = label("", 0, [24, 53, 292, 22])?;
        window.detail = label("", 0, [24, 83, 392, 56])?;
        control(
            w!("Static"),
            "",
            SS_NOPREFIX,
            0,
            BUFFER_LABEL,
            [24, 154, 392, 22],
        )?;
        window.auto_buffer = control(
            w!("Button"),
            "",
            WS_TABSTOP | BS_AUTOCHECKBOX as u32,
            0,
            AUTO_BUFFER,
            [24, 181, 392, 24],
        )?;
        let auto = config.buffer_mode == BufferMode::Auto;
        unsafe { SendMessageW(window.auto_buffer, BM_SETCHECK, usize::from(auto), 0) };
        control(
            w!("Static"),
            "",
            SS_NOPREFIX,
            0,
            MANUAL_LABEL,
            [24, 222, 92, 22],
        )?;
        window.buffer = control(
            w!("Edit"),
            &config.buffer_ms.to_string(),
            WS_TABSTOP | ES_NUMBER as u32 | ES_AUTOHSCROLL as u32,
            WS_EX_CLIENTEDGE,
            BUFFER,
            [118, 217, 80, 27],
        )?;
        unsafe { EnableWindow(window.buffer, (!auto).into()) };
        label("ms", 0, [206, 222, 32, 22])?;
        control(w!("Button"), "", WS_TABSTOP, 0, SAVE, [252, 217, 126, 28])?;
        window.disconnect = control(
            w!("Button"),
            "",
            WS_TABSTOP,
            0,
            DISCONNECT,
            [316, 48, 100, 28],
        )?;
        window.buffer_status = label("", 0, [24, 258, 392, 48])?;
        window.save_status = control(
            w!("Static"),
            "",
            SS_NOPREFIX,
            0,
            SAVE_FEEDBACK,
            [24, 313, 392, 28],
        )?;
        control(
            w!("Static"),
            "",
            SS_NOPREFIX,
            0,
            LANGUAGE_LABEL,
            [24, 360, 92, 22],
        )?;
        control(
            w!("ComboBox"),
            "",
            WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32 | CBS_HASSTRINGS as u32,
            0,
            LANGUAGE,
            [118, 355, 260, 140],
        )?;
        window.set_language(locale, config.language);
        Ok(window)
    }

    pub fn set_language(&self, locale: Locale, language: Language) {
        for (id, text) in [
            (BUFFER_LABEL, locale.text("Network buffer", "网络缓冲")),
            (AUTO_BUFFER, locale.text("Adjust automatically", "自动调整")),
            (MANUAL_LABEL, locale.text("Manual value", "手动值")),
            (SAVE, locale.text("Save buffer", "保存缓冲")),
            (DISCONNECT, locale.text("Disconnect", "断开")),
            (LANGUAGE_LABEL, locale.text("Language", "语言")),
        ] {
            set_text(unsafe { GetDlgItem(self.hwnd, id as i32) }, text);
        }
        let combo = unsafe { GetDlgItem(self.hwnd, LANGUAGE as i32) };
        unsafe { SendMessageW(combo, CB_RESETCONTENT, 0, 0) };
        for label in [
            locale.text("Follow Windows", "跟随系统"),
            "English",
            "简体中文",
        ] {
            unsafe { SendMessageW(combo, CB_ADDSTRING, 0, wide(label).as_ptr() as isize) };
        }
        let index = LANGUAGES.iter().position(|&item| item == language).unwrap();
        unsafe { SendMessageW(combo, CB_SETCURSEL, index, 0) };
        self.save_feedback("");
    }

    pub fn show(&self) {
        unsafe {
            ShowWindow(self.hwnd, SW_RESTORE);
            SetForegroundWindow(self.hwnd);
        }
    }

    pub fn action(&self, message: &MSG) -> Option<Action> {
        if message.hwnd != self.hwnd || message.message != ACTION {
            return None;
        }
        match message.wParam {
            0 => Some(Action::Show),
            SAVE => Some(Action::SaveBuffer),
            DISCONNECT => Some(Action::Disconnect),
            LANGUAGE => {
                let combo = unsafe { GetDlgItem(self.hwnd, LANGUAGE as i32) };
                let index = unsafe { SendMessageW(combo, CB_GETCURSEL, 0, 0) };
                LANGUAGES
                    .get(index as usize)
                    .copied()
                    .map(Action::SetLanguage)
            }
            _ => None,
        }
    }

    pub fn handle_keyboard(&self, message: &MSG) -> bool {
        unsafe { IsWindowVisible(self.hwnd) != 0 && IsDialogMessageW(self.hwnd, message) != 0 }
    }

    pub fn render(
        &self,
        locale: Locale,
        target: &str,
        status: &str,
        detail: &str,
        can_disconnect: bool,
        buffer_status: &str,
    ) {
        let target_label = locale.text("Current target", "当前目标");
        set_text(self.target, &format!("{target_label}  {target}"));
        set_text(self.status, status);
        set_text(self.detail, detail);
        unsafe { EnableWindow(self.disconnect, can_disconnect.into()) };
        set_text(self.buffer_status, buffer_status);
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
        set_text(self.save_status, text);
    }

    pub fn language_save_failed(&self, locale: Locale) {
        let message = wide(locale.text(
            "Could not save the language setting. See the diagnostic log and try again.",
            "无法保存语言设置。请查看诊断日志后重试。",
        ));
        unsafe {
            MessageBoxW(
                self.hwnd,
                message.as_ptr(),
                w!("HomePod Cast Rust"),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

impl Drop for MainWindow {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.hwnd);
            if !self.font.is_null() {
                DeleteObject(self.font);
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
        WM_CTLCOLORSTATIC => unsafe {
            SetBkColor(wparam as _, GetSysColor(COLOR_WINDOW));
            GetSysColorBrush(COLOR_WINDOW) as LRESULT
        },
        WM_CLOSE => {
            unsafe { ShowWindow(hwnd, SW_HIDE) };
            0
        }
        WM_COMMAND
            if (wparam >> 16) == BN_CLICKED as usize
                && matches!(wparam & 0xffff, SAVE | DISCONNECT) =>
        {
            // Queue the action so the tray loop owns all config and connection changes.
            unsafe { PostMessageW(hwnd, ACTION, wparam & 0xffff, 0) };
            0
        }
        WM_COMMAND if wparam & 0xffff == LANGUAGE => {
            let notification = (wparam >> 16) as u32;
            let dropped = unsafe { SendMessageW(lparam as HWND, CB_GETDROPPEDSTATE, 0, 0) } != 0;
            // Commit the open list only when accepted, and allow arrow keys in the closed control.
            if notification == CBN_SELENDOK || (notification == CBN_SELCHANGE && !dropped) {
                unsafe { PostMessageW(hwnd, ACTION, LANGUAGE, 0) };
            }
            0
        }
        WM_COMMAND if (wparam >> 16) == BN_CLICKED as usize && wparam & 0xffff == AUTO_BUFFER => {
            unsafe {
                let automatic = SendMessageW(lparam as HWND, BM_GETCHECK, 0, 0) != 0;
                EnableWindow(GetDlgItem(hwnd, BUFFER as i32), (!automatic).into());
                SetWindowTextW(GetDlgItem(hwnd, SAVE_FEEDBACK as i32), w!(""));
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
        0xc000..=0xffff
            if message as isize == unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } =>
        {
            1
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn set_text(hwnd: HWND, text: &str) {
    unsafe { SetWindowTextW(hwnd, wide(text).as_ptr()) };
}
