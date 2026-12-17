use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::process;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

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
pub const BUFFER_MS: std::ops::RangeInclusive<u32> = 15..=400;
pub const DEFAULT_BUFFER_MS: u32 = 60;

#[derive(Clone)]
pub struct Log(Arc<LogFile>);

struct LogFile {
    path: PathBuf,
    lock: Mutex<()>,
}

impl Log {
    fn new(path: PathBuf) -> Self {
        Self(Arc::new(LogFile {
            path,
            lock: Mutex::new(()),
        }))
    }

    #[cfg(test)]
    pub fn for_path(path: PathBuf) -> Self {
        Self::new(path)
    }

    pub fn write(&self, message: impl AsRef<str>) {
        let _ = self.append(message.as_ref(), false);
    }

    pub fn lifecycle(&self, message: impl AsRef<str>) -> Result<()> {
        self.append(message.as_ref(), true)
    }

    fn append(&self, message: &str, durable: bool) -> Result<()> {
        let _guard = self
            .0
            .lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        append_log(&self.0.path, message, durable, true)
            .with_context(|| format!("write diagnostic log {}", self.0.path.display()))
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
        let guard = self.0.lock.try_lock();
        let rotate = !matches!(guard, Err(std::sync::TryLockError::WouldBlock));
        let _ = append_log(&self.0.path, &message, true, rotate);
        drop(guard);
        let trace = std::backtrace::Backtrace::force_capture();
        let _guard = self.0.lock.try_lock();
        let _ = append_log(
            &self.0.path,
            &format!("PANIC backtrace: {trace}"),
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

fn append_log(path: &Path, message: &str, durable: bool, rotate: bool) -> Result<()> {
    if rotate && path.metadata().is_ok_and(|entry| entry.len() >= LOG_LIMIT) {
        fs::rename(path, path.with_extension("log.1"))?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let safe: String = message
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let line = format!("{} pid={} {safe}\n", timestamp(), process::id());
    file.write_all(line.as_bytes())?;
    if durable {
        file.sync_all()?;
    }
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub target: Option<String>,
    pub auto_connect: bool,
    pub reconnect: bool,
    pub buffer_mode: BufferMode,
    pub buffer_ms: u32,
    pub sender_id: Uuid,
    pub update_check: bool,
    pub last_notified_version: Option<String>,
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
            target: None,
            auto_connect: false,
            reconnect: true,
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

    pub fn finish(&self, result: &Result<()>) -> Result<()> {
        self.trace.event(
            if result.is_ok() {
                Phase::CleanExit
            } else {
                Phase::ErrorExit
            },
            None,
        );
        self.trace.flush();
        let outcome = match result {
            Ok(()) => format!("EXIT clean run_id={}", self.run_id),
            Err(error) => format!("EXIT error run_id={}: {error:#}", self.run_id),
        };
        self.log.lifecycle(outcome)?;
        let cleanup = fs::remove_file(&self.marker).context("remove running marker");
        match &cleanup {
            Ok(()) => self.log.write(format!(
                "CLEANUP running marker removed run_id={}",
                self.run_id
            )),
            Err(error) => {
                let _ = self
                    .log
                    .lifecycle(format!("CLEANUP failed run_id={}: {error:#}", self.run_id));
            }
        }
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

        let mut updated = legacy;
        updated.update_check = false;
        updated.last_notified_version = Some("0.2.1".into());
        let roundtrip: Config = serde_json::from_slice(&serde_json::to_vec(&updated)?)?;
        assert!(!roundtrip.update_check);
        assert_eq!(roundtrip.last_notified_version.as_deref(), Some("0.2.1"));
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
                let _guard = log.0.lock.lock().unwrap();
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
}
