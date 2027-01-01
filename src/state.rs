use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::process;
use std::ptr::{null, null_mut};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
    mpsc::{self, SyncSender, TrySendError},
};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows_sys::Win32::System::JobObjects::IsProcessInJob;
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use zeroize::{Zeroize, Zeroizing};

use crate::diagnostics::{Phase, Trace};
use crate::pairing::Credentials;

const LOG_LIMIT: u64 = 4 * 1024 * 1024;
const LOG_QUEUE_LIMIT: usize = 256;
pub const BUFFER_MS: std::ops::RangeInclusive<u32> = 15..=400;
pub const DEFAULT_BUFFER_MS: u32 = 60;
pub const BUFFERED_TARGET_MS: u32 = 2_000;

#[derive(Clone)]
pub struct Log(Arc<LogFile>);

struct LogInner {
    path: PathBuf,
    lock: Mutex<()>,
    dropped: AtomicU64,
    #[cfg(test)]
    write_delay: Duration,
}

enum LogCommand {
    Write(String),
    Lifecycle(String, SyncSender<Result<()>>),
    Flush(SyncSender<Result<()>>),
}

struct LogFile {
    inner: Arc<LogInner>,
    sender: Option<SyncSender<LogCommand>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for LogFile {
    fn drop(&mut self) {
        drop(self.sender.take());
        if let Some(worker) = self.worker.take() {
            let deadline = Instant::now() + Duration::from_millis(500);
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }
}

impl Log {
    fn new(path: PathBuf) -> Self {
        Self::with_delay_internal(
            path,
            #[cfg(test)]
            Duration::ZERO,
        )
    }

    fn with_delay_internal(path: PathBuf, #[cfg(test)] write_delay: Duration) -> Self {
        let inner = Arc::new(LogInner {
            path,
            lock: Mutex::new(()),
            dropped: AtomicU64::new(0),
            #[cfg(test)]
            write_delay,
        });
        let (sender, receiver) = mpsc::sync_channel::<LogCommand>(LOG_QUEUE_LIMIT);
        let worker_inner = inner.clone();
        let worker = thread::Builder::new()
            .name("soundbridge-log".into())
            .spawn(move || {
                while let Ok(command) = receiver.recv() {
                    let dropped = worker_inner.dropped.swap(0, Ordering::Relaxed);
                    if dropped != 0 {
                        let notice = format_log_line(&format!(
                            "LOG dropped {dropped} normal log line(s) because disk writer queue was full"
                        ));
                        let _ = write_formatted_line(&worker_inner, &notice, false, true);
                    }
                    match command {
                        LogCommand::Write(line) => {
                            let _ = write_formatted_line(&worker_inner, &line, false, true);
                        }
                        LogCommand::Lifecycle(line, ack) => {
                            let res = write_formatted_line(&worker_inner, &line, true, true);
                            let _ = ack.send(res);
                        }
                        LogCommand::Flush(ack) => {
                            let _ = ack.send(Ok(()));
                        }
                    }
                }
            })
            .ok();
        Self(Arc::new(LogFile {
            inner,
            sender: Some(sender),
            worker,
        }))
    }

    #[cfg(test)]
    pub fn for_path(path: PathBuf) -> Self {
        Self::new(path)
    }

    #[cfg(test)]
    pub fn for_path_with_delay(path: PathBuf, delay: Duration) -> Self {
        Self::with_delay_internal(path, delay)
    }

    #[cfg(test)]
    pub fn dropped_lines(&self) -> u64 {
        self.0.inner.dropped.load(Ordering::Relaxed)
    }

    pub fn write(&self, message: impl AsRef<str>) {
        let line = format_log_line(message.as_ref());
        let Some(sender) = self.0.sender.as_ref() else {
            return;
        };
        if sender.try_send(LogCommand::Write(line)).is_err() {
            self.0.inner.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn lifecycle(&self, message: impl AsRef<str>) -> Result<()> {
        let line = format_log_line(message.as_ref());
        let Some(sender) = self.0.sender.as_ref() else {
            return write_formatted_line(&self.0.inner, &line, true, true);
        };
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut command = LogCommand::Lifecycle(line.clone(), ack_tx);
        loop {
            match sender.try_send(command) {
                Ok(()) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if let Ok(result) =
                        ack_rx.recv_timeout(remaining.max(Duration::from_millis(50)))
                    {
                        return result;
                    }
                    return write_formatted_line(&self.0.inner, &line, true, true);
                }
                Err(TrySendError::Full(returned)) => {
                    if Instant::now() >= deadline {
                        return write_formatted_line(&self.0.inner, &line, true, true);
                    }
                    command = returned;
                    thread::sleep(Duration::from_millis(5));
                }
                Err(TrySendError::Disconnected(_)) => {
                    return write_formatted_line(&self.0.inner, &line, true, true);
                }
            }
        }
    }

    pub fn flush(&self) -> Result<()> {
        let Some(sender) = self.0.sender.as_ref() else {
            return Ok(());
        };
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut command = LogCommand::Flush(ack_tx);
        loop {
            match sender.try_send(command) {
                Ok(()) => break,
                Err(TrySendError::Full(returned)) => {
                    if Instant::now() >= deadline {
                        anyhow::bail!("log writer queue remained full during flush");
                    }
                    command = returned;
                    thread::sleep(Duration::from_millis(5));
                }
                Err(TrySendError::Disconnected(_)) => return Ok(()),
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        ack_rx
            .recv_timeout(remaining.max(Duration::from_millis(50)))
            .map_err(|_| anyhow::anyhow!("log writer flush timed out"))?
    }

    pub fn install_panic_hook(&self) {
        let log = self.clone();
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            log.record_panic(panic);
            previous_hook(panic);
        }));
    }

    fn record_panic(&self, panic: &PanicHookInfo<'_>) {
        let thread = std::thread::current();
        let location = panic
            .location()
            .map(ToString::to_string)
            .unwrap_or_default();
        let message = format!(
            "PANIC thread={:?} at {location}: {}",
            thread.name().unwrap_or("unnamed"),
            panic.payload_as_str().unwrap_or("non-string payload")
        );
        // The panic can originate on a thread that already holds the log lock.
        let guard = self.0.inner.lock.try_lock();
        let rotate = !matches!(guard, Err(std::sync::TryLockError::WouldBlock));
        let _ = append_log_line(&self.0.inner.path, &format_log_line(&message), true, rotate);
        drop(guard);
        let trace = std::backtrace::Backtrace::force_capture();
        let _guard = self.0.inner.lock.try_lock();
        let _ = append_log_line(
            &self.0.inner.path,
            &format_log_line(&format!("PANIC backtrace: {trace}")),
            false,
            false,
        );
    }
}

fn timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:03}", now.as_secs(), now.subsec_millis())
}

fn format_log_line(message: &str) -> String {
    let safe: String = message
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    format!("{} pid={} {safe}\n", timestamp(), process::id())
}

fn write_formatted_line(inner: &LogInner, line: &str, durable: bool, rotate: bool) -> Result<()> {
    #[cfg(test)]
    if !inner.write_delay.is_zero() {
        thread::sleep(inner.write_delay);
    }
    let _guard = inner.lock.lock().unwrap_or_else(|error| error.into_inner());
    append_log_line(&inner.path, line, durable, rotate)
        .with_context(|| format!("write diagnostic log {}", inner.path.display()))
}

fn append_log_line(path: &Path, line: &str, durable: bool, rotate: bool) -> Result<()> {
    if rotate && path.metadata().is_ok_and(|entry| entry.len() >= LOG_LIMIT) {
        fs::rename(path, path.with_extension("log.1"))?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    if durable {
        file.sync_all()?;
    }
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub language: crate::locale::Language,
    pub target: Option<String>,
    pub auto_connect: bool,
    pub reconnect: bool,
    pub stream_mode: StreamMode,
    pub buffer_mode: BufferMode,
    pub buffer_ms: u32,
    pub sender_id: Uuid,
    pub update_check: bool,
    pub last_notified_version: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamMode {
    #[default]
    Realtime,
    Buffered,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BufferMode {
    #[default]
    Auto,
    Manual,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            language: crate::locale::Language::default(),
            target: None,
            auto_connect: false,
            reconnect: true,
            stream_mode: StreamMode::Realtime,
            buffer_mode: BufferMode::Auto,
            buffer_ms: DEFAULT_BUFFER_MS,
            sender_id: Uuid::new_v4(),
            update_check: true,
            last_notified_version: None,
        }
    }
}

pub struct State {
    pub root: PathBuf,
    pub log: Log,
    pub trace: Trace,
    marker: PathBuf,
    run_id: Uuid,
    _lock: File,
}

impl State {
    pub fn default_root() -> Result<PathBuf> {
        Ok(
            PathBuf::from(std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is unavailable")?)
                .join("HomePodCastRust"),
        )
    }

    pub fn start(root: PathBuf, mode: &str) -> Result<Self> {
        fs::create_dir_all(&root).context("create HomePod Cast Rust data directory")?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .share_mode(0)
            .open(root.join("instance.lock"))
            .context("open app instance lock (another copy may be running)")?;
        let log = Log::new(root.join("diagnostics.log"));
        let marker = root.join("running.txt");
        let mut previous_unclean = false;
        match fs::read_to_string(&marker) {
            Ok(previous) => {
                previous_unclean = true;
                log.lifecycle(format!(
                    "previous run left a running marker; cleanup unconfirmed: {}",
                    previous.chars().take(256).collect::<String>()
                ))?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            Err(error) => {
                log.lifecycle(format!("could not read previous running marker: {error}"))?
            }
        }
        let run_id = Uuid::new_v4();
        let started = timestamp();
        let mut in_job = 0;
        let job = if unsafe { IsProcessInJob(GetCurrentProcess(), null_mut(), &mut in_job) } == 0 {
            format!("unknown ({})", std::io::Error::last_os_error())
        } else if in_job != 0 {
            "yes".into()
        } else {
            "no".into()
        };
        let version = env!("CARGO_PKG_VERSION");
        let marker_contents = format!(
            "pid={} mode={mode} version={version} run_id={run_id} started={started} windows_job={job}\n",
            process::id()
        );
        atomic_write(&marker, marker_contents.as_bytes()).context("write running marker")?;
        log.lifecycle(format!(
            "START {version} mode={mode} run_id={run_id} started={started} windows_job={job}"
        ))?;
        let trace = Trace::start(root.clone(), run_id).unwrap_or_else(|error| {
            log.write(format!("dropout diagnostics unavailable: {error:#}"));
            Trace::default()
        });
        trace.event(
            if previous_unclean {
                Phase::StartedAfterUncleanExit
            } else {
                Phase::Started
            },
            None,
        );
        Ok(Self {
            root,
            log,
            trace,
            marker,
            run_id,
            _lock: lock,
        })
    }

    #[cfg(test)]
    pub fn finish(&self, result: &Result<()>) -> Result<()> {
        self.finish_with_cleanup(result, true)
    }

    pub fn finish_with_cleanup(&self, result: &Result<()>, cleanup_complete: bool) -> Result<()> {
        self.trace.event(
            if result.is_ok() && cleanup_complete {
                Phase::CleanExit
            } else {
                Phase::ErrorExit
            },
            None,
        );
        if let Err(error) = self.trace.flush() {
            let _ = self.log.lifecycle(format!(
                "DIAGNOSTICS flush failed run_id={}: {error:#}",
                self.run_id
            ));
        }
        let outcome = match result {
            Ok(()) if cleanup_complete => format!("EXIT clean run_id={}", self.run_id),
            Ok(()) => format!("EXIT incomplete_cleanup run_id={}", self.run_id),
            Err(error) => format!("EXIT error run_id={}: {error:#}", self.run_id),
        };
        self.log.lifecycle(outcome)?;
        if !cleanup_complete {
            let marker_note = format!(
                "pid={} run_id={} cleanup=incomplete\n",
                process::id(),
                self.run_id
            );
            let _ = atomic_write(&self.marker, marker_note.as_bytes());
            let _ = self.log.lifecycle(format!(
                "CLEANUP running marker retained (incomplete teardown) run_id={}",
                self.run_id
            ));
            let _ = self.log.flush();
            return Ok(());
        }
        let cleanup = fs::remove_file(&self.marker).context("remove running marker");
        match &cleanup {
            Ok(()) => {
                let _ = self.log.lifecycle(format!(
                    "CLEANUP running marker removed run_id={}",
                    self.run_id
                ));
            }
            Err(error) => {
                let _ = self
                    .log
                    .lifecycle(format!("CLEANUP failed run_id={}: {error:#}", self.run_id));
            }
        }
        let _ = self.log.flush();
        cleanup
    }

    pub fn load_config(&self) -> Result<Config> {
        let config = match fs::read(self.root.join("config.json")) {
            Ok(bytes) => serde_json::from_slice::<Config>(&bytes).context("read config.json")?,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let config = Config::default();
                self.save_config(&config)?;
                config
            }
            Err(error) => return Err(error.into()),
        };
        ensure!(
            BUFFER_MS.contains(&config.buffer_ms),
            "buffer_ms must be between 15 and 400"
        );
        Ok(config)
    }

    pub fn save_config(&self, config: &Config) -> Result<()> {
        atomic_write(
            &self.root.join("config.json"),
            &serde_json::to_vec_pretty(config)?,
        )
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

fn credential_path(root: &Path, id: &str) -> PathBuf {
    root.join(format!(
        "pairing-{}.bin",
        hex::encode(Sha256::digest(id.as_bytes()))
    ))
}

pub fn load_credentials(root: &Path, id: &str) -> Result<Option<Credentials>> {
    let bytes = match fs::read(credential_path(root, id)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let plain = dpapi(&bytes, false)?;
    Ok(Some(
        serde_json::from_slice(plain.as_ref()).context("decode stored AirPlay pairing")?,
    ))
}

pub fn save_credentials(root: &Path, id: &str, credentials: &Credentials) -> Result<()> {
    let plain = Zeroizing::new(serde_json::to_vec(credentials)?);
    let encrypted = dpapi(plain.as_ref(), true)?;
    atomic_write(&credential_path(root, id), encrypted.as_ref())
}

fn dpapi(bytes: &[u8], protect: bool) -> Result<Zeroizing<Vec<u8>>> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= 64 * 1024,
        "invalid AirPlay credential file size"
    );
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len().try_into()?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // DPAPI reads the input blob and allocates the returned blob with LocalAlloc.
    let result = unsafe {
        if protect {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if result == 0 {
        return Err(std::io::Error::last_os_error()).context("Windows DPAPI for AirPlay pairing");
    }
    // DPAPI guarantees the returned length and pointer on success. Release the allocation once.
    let data = unsafe {
        let slice = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let data = Zeroizing::new(slice.to_vec());
        slice.zeroize();
        LocalFree(output.pbData.cast());
        data
    };
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_roundtrip_uses_windows_account() -> Result<()> {
        let data = b"test pairing bytes";
        let encrypted = dpapi(data, true)?;
        assert_ne!(encrypted.as_slice(), data);
        assert_eq!(dpapi(&encrypted, false)?.as_slice(), data);
        Ok(())
    }

    #[test]
    fn legacy_config_defaults_enable_update_check_and_roundtrip() -> Result<()> {
        let legacy: Config = serde_json::from_str(
            r#"{"target":"room-1","auto_connect":true,"reconnect":true,"buffer_ms":80}"#,
        )?;
        assert!(legacy.update_check);
        assert_eq!(legacy.last_notified_version, None);
        assert_eq!(legacy.stream_mode, StreamMode::Realtime);

        let mut updated = legacy;
        updated.update_check = false;
        updated.last_notified_version = Some("0.2.1".into());
        updated.stream_mode = StreamMode::Buffered;
        let roundtrip: Config = serde_json::from_slice(&serde_json::to_vec(&updated)?)?;
        assert!(!roundtrip.update_check);
        assert_eq!(roundtrip.last_notified_version.as_deref(), Some("0.2.1"));
        assert_eq!(roundtrip.stream_mode, StreamMode::Buffered);
        Ok(())
    }

    #[test]
    #[ignore = "installs a process-wide panic hook; run this test in isolation"]
    fn panic_diagnostic_records_context_even_with_log_locked() -> Result<()> {
        let root = std::env::temp_dir().join(format!("homepod-panic-{}", Uuid::new_v4()));
        let state = State::start(root.clone(), "panic-test")?;
        state.log.install_panic_hook();
        let log = state.log.clone();
        let result = std::thread::Builder::new()
            .name("isolated-panic".into())
            .spawn(move || {
                let _guard = log.0.inner.lock.lock().unwrap();
                panic!("intentional diagnostic test");
            })?
            .join();
        let _ = std::panic::take_hook();
        ensure!(result.is_err(), "expected a worker panic");
        let outcome = Err(anyhow::anyhow!("isolated worker failed"));
        state.finish(&outcome)?;
        drop(state);
        let log = fs::read_to_string(root.join("diagnostics.log"))?;
        for message in [
            "PANIC thread=\"isolated-panic\" at ",
            "intentional diagnostic test",
            "PANIC backtrace:",
            "EXIT error run_id=",
            "isolated worker failed",
            "CLEANUP running marker removed",
        ] {
            ensure!(log.contains(message), "missing panic test log: {message}");
        }
        println!("{log}");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn nonblocking_log_unaffected_by_150ms_disk_delay_and_tracks_drops() -> Result<()> {
        let root = std::env::temp_dir().join(format!("homepod-slow-log-{}", Uuid::new_v4()));
        fs::create_dir_all(&root)?;
        let path = root.join("slow.log");
        let log = Log::for_path_with_delay(path.clone(), Duration::from_millis(150));

        // 32 writes from a real-time loop must complete immediately without blocking on 150 ms disk I/O.
        let started = Instant::now();
        for idx in 0..32 {
            let call_start = Instant::now();
            log.write(format!("realtime tick {idx}"));
            assert!(
                call_start.elapsed() < Duration::from_millis(20),
                "Log::write blocked for {:?}",
                call_start.elapsed()
            );
        }
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "32 Log::write calls should not stall on 150 ms disk delay (took {:?})",
            started.elapsed()
        );

        // Overflowing the bounded queue drops excess lines non-blockingly and counts them.
        for idx in 0..(LOG_QUEUE_LIMIT + 64) {
            log.write(format!("flood {idx}"));
        }
        assert!(
            log.dropped_lines() > 0,
            "expected bounded queue saturation to drop non-blockingly"
        );
        drop(log);
        let _ = fs::remove_dir_all(root);
        Ok(())
    }
}
