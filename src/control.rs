use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::*;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use crate::state::{BUFFER_MS, StreamMode};

const VERSION: u32 = 1;
const MAX_REQUEST: usize = 4096;
const MAX_REPLY: usize = 65536;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const UI_TIMEOUT: Duration = Duration::from_secs(5);
const EXIT_TIMEOUT: u32 = 20_000;

pub const HELP: &str =
    "ctl status | devices | refresh | disconnect | mark | open-summary | open-logs | check-update | quit
ctl connect <receiver>
ctl mode buffered | realtime
ctl buffer auto | manual <15..400>
ctl reconnect on | off | now
ctl auto-connect on | off
ctl update-check on | off
ctl window show | hide";

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Status,
    Devices,
    Refresh,
    Connect { target: String },
    Disconnect,
    StreamMode { mode: StreamMode },
    BufferAuto,
    BufferManual { ms: u32 },
    Reconnect { enabled: bool },
    ReconnectNow,
    AutoConnect { enabled: bool },
    CheckUpdate,
    UpdateCheck { enabled: bool },
    Show,
    Hide,
    Mark,
    OpenSummary,
    OpenLogs,
    Quit,
}

impl Request {
    pub fn parse(args: &[&str]) -> Result<Self> {
        let request = match args {
            ["status"] => Self::Status,
            ["devices"] => Self::Devices,
            ["refresh"] => Self::Refresh,
            ["connect", target] => Self::Connect {
                target: (*target).into(),
            },
            ["disconnect"] => Self::Disconnect,
            ["mode", "buffered"] => Self::StreamMode {
                mode: StreamMode::Buffered,
            },
            ["mode", "realtime"] => Self::StreamMode {
                mode: StreamMode::Realtime,
            },
            ["buffer", "auto"] => Self::BufferAuto,
            ["buffer", "manual", value] => Self::BufferManual {
                ms: value
                    .parse()
                    .context("invalid manual buffer in milliseconds")?,
            },
            ["reconnect", "now"] => Self::ReconnectNow,
            ["reconnect", setting] => Self::Reconnect {
                enabled: parse_switch(setting)?,
            },
            ["auto-connect", setting] => Self::AutoConnect {
                enabled: parse_switch(setting)?,
            },
            ["check-update"] => Self::CheckUpdate,
            ["update-check", setting] => Self::UpdateCheck {
                enabled: parse_switch(setting)?,
            },
            ["window", "show"] => Self::Show,
            ["window", "hide"] => Self::Hide,
            ["mark"] => Self::Mark,
            ["open-summary"] => Self::OpenSummary,
            ["open-logs"] => Self::OpenLogs,
            ["quit"] => Self::Quit,
            _ => bail!("Invalid ctl arguments. Use ctl --help."),
        };
        request.validate()?;
        Ok(request)
    }

    fn validate(&self) -> Result<()> {
        match self {
            Self::BufferManual { ms } => ensure!(
                BUFFER_MS.contains(ms),
                "manual buffer must be between 15 and 400 ms"
            ),
            Self::Connect { target } => ensure!(
                !target.trim().is_empty()
                    && target.len() <= 1024
                    && !target.contains(char::is_control),
                "invalid receiver name or ID"
            ),
            _ => {}
        }
        Ok(())
    }
}

fn parse_switch(setting: &str) -> Result<bool> {
    match setting {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => bail!("setting must be on or off"),
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    protocol: u32,
    request: Request,
}

#[derive(Serialize, Deserialize)]
struct Reply {
    protocol: u32,
    #[serde(flatten)]
    result: Response,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "ok", rename_all = "snake_case")]
enum Response {
    Success { data: Value },
    Error { error: String },
}

impl Reply {
    fn new(result: Result<Value>) -> Self {
        Self {
            protocol: VERSION,
            result: match result {
                Ok(data) => Response::Success { data },
                Err(error) => Response::Error {
                    error: format!("{error:#}"),
                },
            },
        }
    }
}

pub struct Call {
    pub request: Request,
    pub reply: mpsc::Sender<Result<Value>>,
    deadline: Instant,
}

impl Call {
    pub fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }
}

struct StopEvent(OwnedHandle);

// SAFETY: Windows event handles are thread-safe kernel objects that can be signaled from any thread.
unsafe impl Send for StopEvent {}
unsafe impl Sync for StopEvent {}

impl StopEvent {
    fn new() -> Result<Self> {
        let handle = owned(unsafe { CreateEventW(null(), 1, 0, null()) })
            .context("create SoundBridge control stop event")?;
        Ok(Self(handle))
    }

    fn signal(&self) {
        unsafe {
            SetEvent(self.0.as_raw_handle());
        }
    }

    fn raw(&self) -> HANDLE {
        self.0.as_raw_handle()
    }
}

pub struct Server {
    pub calls: mpsc::Receiver<Call>,
    stopping: Arc<AtomicBool>,
    stop_event: Arc<StopEvent>,
    worker: Option<JoinHandle<()>>,
}

impl Server {
    pub fn start(root: &Path) -> Result<Self> {
        let endpoint = Endpoint::for_root(root)?;
        let pipe = endpoint.listen()?;
        let (send, calls) = mpsc::sync_channel(1);
        let stopping = Arc::new(AtomicBool::new(false));
        let stop_event = Arc::new(StopEvent::new()?);
        let stop = stopping.clone();
        let worker_stop_event = stop_event.clone();
        let worker = thread::Builder::new()
            .name("soundbridge-control".into())
            .spawn(move || {
                let handle = pipe.as_raw_handle();
                let cancel_handle = Some(worker_stop_event.raw());
                while !stop.load(Ordering::Relaxed) {
                    // Wait on both the pipe accept event and the shutdown event so exit wakes immediately.
                    let accepted = overlapped(
                        handle,
                        Duration::from_millis(200),
                        cancel_handle,
                        |operation| {
                            if unsafe { ConnectNamedPipe(handle, operation) } != 0 {
                                Ok(true)
                            } else {
                                let error = io::Error::last_os_error();
                                if error.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) {
                                    Ok(false)
                                } else {
                                    Err(error)
                                }
                            }
                        },
                    );
                    match accepted {
                        Ok(_) => {
                            if stop.load(Ordering::Relaxed) {
                                unsafe { DisconnectNamedPipe(handle) };
                                break;
                            }
                            let served =
                                serve(handle, endpoint.session, &send, &stop, cancel_handle);
                            #[cfg(test)]
                            if let Err(error) = &served {
                                eprintln!("control pipe test transaction: {error:#}");
                            }
                            let _ = served;
                            unsafe { DisconnectNamedPipe(handle) };
                        }
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                            ) => {}
                        Err(_) => {
                            unsafe { DisconnectNamedPipe(handle) };
                            if !stop.load(Ordering::Relaxed) {
                                thread::sleep(Duration::from_millis(20));
                            }
                        }
                    }
                }
            })?;
        Ok(Self {
            calls,
            stopping,
            stop_event,
            worker: Some(worker),
        })
    }

    pub fn request_stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        self.stop_event.signal();
    }

    pub fn stop_bounded(&mut self, timeout: Duration) -> bool {
        self.request_stop();
        // Release queued calls before joining a listener that may be waiting for the UI.
        drop(std::mem::replace(&mut self.calls, mpsc::channel().1));
        let Some(worker) = self.worker.take() else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        while !worker.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        if worker.is_finished() {
            let _ = worker.join();
            true
        } else {
            false
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop_bounded(Duration::from_millis(1_500));
    }
}

fn serve(
    pipe: HANDLE,
    session: u32,
    send: &mpsc::SyncSender<Call>,
    stop: &AtomicBool,
    cancel_event: Option<HANDLE>,
) -> Result<()> {
    let mut peer_session = 0;
    check(unsafe { GetNamedPipeClientSessionId(pipe, &mut peer_session) })
        .context("query client session")?;
    ensure!(
        session == peer_session,
        "client belongs to a different Windows session"
    );
    let reply = Reply::new((|| {
        let bytes = read_cancellable(pipe, MAX_REQUEST, IO_TIMEOUT, cancel_event)?;
        let message: Message = serde_json::from_slice(&bytes).context("invalid control message")?;
        ensure!(
            message.protocol == VERSION,
            "unsupported SoundBridge control protocol"
        );
        message.request.validate()?;
        let (reply, response) = mpsc::channel();
        let deadline = Instant::now() + UI_TIMEOUT;
        send.try_send(Call {
            request: message.request,
            reply,
            deadline,
        })
        .map_err(|_| anyhow::anyhow!("tray is busy or exiting"))?;
        loop {
            if stop.load(Ordering::Relaxed) {
                bail!("tray is exiting");
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("tray did not confirm the request; check status before retrying");
            }
            match response.recv_timeout(remaining.min(Duration::from_millis(50))) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("tray did not confirm the request; check status before retrying");
                }
            }
        }
    })());
    if stop.load(Ordering::Relaxed) {
        // Still attempt a quick reply for Quit requests if the client is listening, bounded tightly.
        let mut bytes = serde_json::to_vec(&reply)?;
        if bytes.len() > MAX_REPLY {
            bytes = serde_json::to_vec(&Reply::new(Err(anyhow::anyhow!(
                "control reply exceeds size limit"
            ))))?;
        }
        let _ = write_cancellable(pipe, &bytes, Duration::from_millis(250), None);
        let _ = read_cancellable(pipe, 1, Duration::from_millis(250), None);
        return Ok(());
    }
    let mut bytes = serde_json::to_vec(&reply)?;
    if bytes.len() > MAX_REPLY {
        bytes = serde_json::to_vec(&Reply::new(Err(anyhow::anyhow!(
            "control reply exceeds size limit"
        ))))?;
    }
    write_cancellable(pipe, &bytes, IO_TIMEOUT, cancel_event)?;
    // DisconnectNamedPipe discards unread data. Wait briefly for the client to read the reply.
    ensure!(
        read_cancellable(pipe, 1, IO_TIMEOUT, cancel_event)? == [1],
        "invalid control acknowledgement"
    );
    Ok(())
}

pub fn invoke(root: &Path, request: Request) -> Result<Value> {
    let quit = matches!(request, Request::Quit);
    let show = matches!(request, Request::Show);
    let request = serde_json::to_vec(&Message {
        protocol: VERSION,
        request,
    })?;
    let endpoint = Endpoint::for_root(root)?;
    let pipe = endpoint.connect()?;
    let handle = pipe.as_raw_handle();
    let mut session = 0;
    check(unsafe { GetNamedPipeServerSessionId(handle, &mut session) })?;
    ensure!(
        session == endpoint.session,
        "tray belongs to a different Windows session"
    );
    endpoint.verify_owner(handle)?;
    let mut pid = 0;
    check(unsafe { GetNamedPipeServerProcessId(handle, &mut pid) })?;
    if show {
        unsafe { AllowSetForegroundWindow(pid) };
    }
    let process = if quit {
        Some(owned(unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            )
        })?)
    } else {
        None
    };
    write(handle, &request, IO_TIMEOUT)?;
    let reply = read(handle, MAX_REPLY, IO_TIMEOUT + UI_TIMEOUT)
        .context("no control reply; check status before retrying")?;
    write(handle, &[1], IO_TIMEOUT)?;
    drop(pipe);
    let reply: Reply =
        serde_json::from_slice(&reply).context("invalid SoundBridge control reply")?;
    ensure!(
        reply.protocol == VERSION,
        "unsupported SoundBridge control protocol"
    );
    let Response::Success { data } = reply.result else {
        let Response::Error { error } = reply.result else {
            unreachable!()
        };
        bail!("{error}");
    };
    if let Some(process) = process {
        let handle = process.as_raw_handle();
        match unsafe { WaitForSingleObject(handle, EXIT_TIMEOUT) } {
            WAIT_OBJECT_0 => (),
            WAIT_TIMEOUT => bail!("tray accepted quit but has not exited; check process state"),
            _ => return Err(io::Error::last_os_error()).context("wait for SoundBridge exit"),
        }
        let mut code = 0;
        check(unsafe { GetExitCodeProcess(handle, &mut code) })?;
        ensure!(code == 0, "SoundBridge exited with status {code}");
        return Ok(json!({ "protocol": VERSION, "ok": true, "data": { "state": "exited" } }));
    }
    Ok(json!({ "protocol": VERSION, "ok": true, "data": data }))
}

struct Endpoint {
    sid: String,
    session: u32,
    name: Vec<u16>,
}

impl Endpoint {
    fn for_root(root: &Path) -> Result<Self> {
        let path = root
            .canonicalize()
            .context("resolve SoundBridge data directory; start the tray first")?;
        let mut token = null_mut();
        check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
        let token = owned(token)?;
        let mut size = 0;
        unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut size) };
        ensure!(
            size >= size_of::<TOKEN_USER>() as u32 && size <= 4096,
            "invalid Windows token user length"
        );
        let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        check(unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                size,
                &mut size,
            )
        })?;
        let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        let sid = sid_string(user.User.Sid)?;
        let mut session = 0u32;
        check(unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenSessionId,
                (&mut session as *mut u32).cast(),
                4,
                &mut size,
            )
        })?;
        let mut hash = Sha256::new();
        hash.update(sid.as_bytes());
        hash.update(session.to_le_bytes());
        for unit in path.as_os_str().encode_wide() {
            hash.update(unit.to_le_bytes());
        }
        let name = wide(&format!(
            r"\\.\pipe\SoundBridge.v{VERSION}.{}",
            hex::encode(hash.finalize())
        ));
        Ok(Self { sid, session, name })
    }

    fn listen(&self) -> Result<OwnedHandle> {
        let sddl = wide(&format!("O:{0}D:P(A;;GA;;;{0})", self.sid));
        let mut descriptor = Local(null_mut());
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor.0,
                null_mut(),
            )
        })?;
        let security = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        };
        owned(unsafe {
            CreateNamedPipeW(
                self.name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                MAX_REPLY as u32,
                MAX_REQUEST as u32,
                0,
                &security,
            )
        })
        .context("create SoundBridge local control pipe")
    }

    fn connect(&self) -> Result<OwnedHandle> {
        let deadline = Instant::now() + IO_TIMEOUT + UI_TIMEOUT;
        loop {
            let handle = owned(unsafe {
                CreateFileW(
                    self.name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    null_mut(),
                )
            });
            match handle {
                Ok(handle) => {
                    check(unsafe {
                        SetNamedPipeHandleState(
                            handle.as_raw_handle(),
                            &PIPE_READMODE_MESSAGE,
                            null(),
                            null(),
                        )
                    })?;
                    return Ok(handle);
                }
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    ensure!(
                        Instant::now() < deadline,
                        "SoundBridge control pipe is busy"
                    );
                    thread::sleep(Duration::from_millis(25));
                }
                Err(error) => {
                    return Err(error).context(
                        "SoundBridge tray control is unavailable for this data directory",
                    );
                }
            }
        }
    }

    fn verify_owner(&self, handle: HANDLE) -> Result<()> {
        let mut owner = null_mut();
        let mut descriptor = Local(null_mut());
        let code = unsafe {
            GetSecurityInfo(
                handle,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor.0,
            )
        };
        if code != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(code as i32))
                .context("verify SoundBridge control pipe owner");
        }
        ensure!(
            sid_string(owner)? == self.sid,
            "SoundBridge control pipe belongs to a different Windows user"
        );
        Ok(())
    }
}

struct Local(HLOCAL);

impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { LocalFree(self.0) };
        }
    }
}

fn sid_string(sid: PSID) -> Result<String> {
    ensure!(
        !sid.is_null(),
        "Windows did not return a security identifier"
    );
    let mut out = null_mut();
    check(unsafe { ConvertSidToStringSidW(sid, &mut out) })?;
    let allocation = Local(out.cast());
    let length = (0..)
        .find(|&index| unsafe { *out.add(index) } == 0)
        .unwrap();
    let result = String::from_utf16(unsafe { std::slice::from_raw_parts(out, length) })?;
    drop(allocation);
    Ok(result)
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

fn check(result: i32) -> io::Result<bool> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(true)
    }
}

fn overlapped(
    pipe: HANDLE,
    timeout: Duration,
    cancel_event: Option<HANDLE>,
    start: impl FnOnce(*mut OVERLAPPED) -> io::Result<bool>,
) -> io::Result<u32> {
    let event = owned(unsafe { CreateEventW(null(), 1, 0, null()) })?;
    let mut operation = OVERLAPPED {
        hEvent: event.as_raw_handle(),
        ..Default::default()
    };
    let mut bytes = 0;
    match start(&mut operation) {
        Ok(false) => return Ok(0),
        Ok(true) => {}
        Err(error) if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) => return Err(error),
        Err(_) => {
            let wait = if let Some(cancel) = cancel_event {
                let handles = [event.as_raw_handle(), cancel];
                unsafe {
                    WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout.as_millis() as u32)
                }
            } else {
                unsafe { WaitForSingleObject(event.as_raw_handle(), timeout.as_millis() as u32) }
            };
            if wait != WAIT_OBJECT_0 {
                let error = if wait == WAIT_OBJECT_0 + 1 {
                    io::Error::new(
                        io::ErrorKind::Interrupted,
                        "SoundBridge pipe I/O cancelled for shutdown",
                    )
                } else if wait == WAIT_TIMEOUT {
                    io::Error::new(io::ErrorKind::TimedOut, "SoundBridge pipe I/O timed out")
                } else {
                    io::Error::last_os_error()
                };
                // Drain the canceled request before dropping OVERLAPPED and its borrowed buffer.
                unsafe {
                    CancelIoEx(pipe, &operation);
                    if GetOverlappedResult(pipe, &operation, &mut bytes, 1) != 0 {
                        return Ok(bytes);
                    }
                }
                return Err(error);
            }
        }
    }
    check(unsafe { GetOverlappedResult(pipe, &operation, &mut bytes, 0) })?;
    Ok(bytes)
}

fn read(pipe: HANDLE, limit: usize, timeout: Duration) -> Result<Vec<u8>> {
    read_cancellable(pipe, limit, timeout, None)
}

fn read_cancellable(
    pipe: HANDLE,
    limit: usize,
    timeout: Duration,
    cancel_event: Option<HANDLE>,
) -> Result<Vec<u8>> {
    let mut bytes = vec![0; limit];
    let count = overlapped(pipe, timeout, cancel_event, |operation| {
        check(unsafe {
            ReadFile(
                pipe,
                bytes.as_mut_ptr(),
                limit as u32,
                null_mut(),
                operation,
            )
        })
    })? as usize;
    bytes.truncate(count);
    Ok(bytes)
}

fn write(pipe: HANDLE, bytes: &[u8], timeout: Duration) -> Result<()> {
    write_cancellable(pipe, bytes, timeout, None)
}

fn write_cancellable(
    pipe: HANDLE,
    bytes: &[u8],
    timeout: Duration,
    cancel_event: Option<HANDLE>,
) -> Result<()> {
    let count = overlapped(pipe, timeout, cancel_event, |operation| {
        check(unsafe {
            WriteFile(
                pipe,
                bytes.as_ptr(),
                bytes.len() as u32,
                null_mut(),
                operation,
            )
        })
    })? as usize;
    ensure!(count == bytes.len(), "partial SoundBridge control message");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_protocol_scope_validation_and_concurrent_requests() -> Result<()> {
        let root = std::env::temp_dir().join(format!("soundbridge-ipc-{}", uuid::Uuid::new_v4()));
        let other = root.join("other");
        std::fs::create_dir_all(&other)?;
        let server = Server::start(&root)?;
        ensure!(
            Server::start(&root).is_err(),
            "duplicate control endpoint was accepted"
        );
        ensure!(
            invoke(&other, Request::Status).is_err(),
            "control crossed data directories"
        );
        let invalid = Message {
            protocol: VERSION + 1,
            request: Request::Status,
        };
        let request = serde_json::to_vec(&invalid)?;
        let pipe = Endpoint::for_root(&root)?
            .connect()
            .context("connect raw version test client")?;
        write(pipe.as_raw_handle(), &request, IO_TIMEOUT).context("send invalid version")?;
        let response: Reply = serde_json::from_slice(
            &read(pipe.as_raw_handle(), MAX_REPLY, IO_TIMEOUT)
                .context("read unsupported protocol response")?,
        )?;
        ensure!(matches!(response.result, Response::Error { .. }));
        write(pipe.as_raw_handle(), &[1], IO_TIMEOUT)
            .context("acknowledge unsupported protocol response")?;
        drop(pipe);
        ensure!(
            server.calls.try_recv().is_err(),
            "unsupported protocol reached tray"
        );

        let first = root.clone();
        let second = root.clone();
        let one = thread::spawn(move || invoke(&first, Request::BufferManual { ms: 73 }));
        let two = thread::spawn(move || invoke(&second, Request::BufferManual { ms: 199 }));
        for _ in 0..2 {
            let call = server.calls.recv_timeout(UI_TIMEOUT)?;
            ensure!(!call.expired());
            let Request::BufferManual { ms } = call.request else {
                bail!("wrong request reached the tray")
            };
            call.reply.send(Ok(json!({ "ms": ms })))?;
        }
        assert_eq!(
            one.join().expect("first client panicked")?["data"]["ms"],
            73
        );
        assert_eq!(
            two.join().expect("second client panicked")?["data"]["ms"],
            199
        );
        drop(server);
        ensure!(
            invoke(&root, Request::Status).is_err(),
            "control listener survived shutdown"
        );
        std::fs::remove_dir(&other)?;
        std::fs::remove_dir(&root)?;
        Ok(())
    }

    #[test]
    fn update_control_commands_parse_and_validate() -> Result<()> {
        assert!(matches!(
            Request::parse(&["check-update"])?,
            Request::CheckUpdate
        ));
        assert!(matches!(
            Request::parse(&["update-check", "on"])?,
            Request::UpdateCheck { enabled: true }
        ));
        assert!(matches!(
            Request::parse(&["update-check", "off"])?,
            Request::UpdateCheck { enabled: false }
        ));
        assert!(Request::parse(&["update-check", "maybe"]).is_err());
        assert!(Request::parse(&["check-update", "extra"]).is_err());
        assert!(matches!(
            Request::parse(&["mode", "buffered"])?,
            Request::StreamMode {
                mode: StreamMode::Buffered
            }
        ));
        assert!(matches!(
            Request::parse(&["mode", "realtime"])?,
            Request::StreamMode {
                mode: StreamMode::Realtime
            }
        ));
        assert!(Request::parse(&["mode"]).is_err());
        assert!(Request::parse(&["mode", "invalid"]).is_err());
        Ok(())
    }

    #[test]
    fn silent_pipe_client_cancels_immediately_on_bounded_shutdown() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("soundbridge-silent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root)?;
        let mut server = Server::start(&root)?;
        // Connect a silent client that holds the pipe open and never writes a single byte.
        let silent_client = Endpoint::for_root(&root)?.connect()?;
        thread::sleep(Duration::from_millis(40));

        let started = Instant::now();
        let stopped_cleanly = server.stop_bounded(Duration::from_secs(2));
        let elapsed = started.elapsed();
        assert!(
            stopped_cleanly,
            "control pipe server failed to cancel silent client cleanly"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "bounded shutdown with silent pipe client took too long: {elapsed:?}"
        );
        drop(silent_client);
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }
}
