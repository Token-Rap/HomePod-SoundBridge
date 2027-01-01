use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::windows::fs::OpenOptionsExt;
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
use zeroize::{Zeroize, Zeroizing};

use crate::pairing::Credentials;

const LOG_LIMIT: u64 = 4 * 1024 * 1024;
pub const BUFFER_MS: std::ops::RangeInclusive<u32> = 15..=400;
pub const DEFAULT_BUFFER_MS: u32 = 60;

#[derive(Clone)]
pub struct Log(Arc<Mutex<PathBuf>>);

impl Log {
    #[cfg(test)]
    pub fn for_path(path: PathBuf) -> Self {
        Self(Arc::new(Mutex::new(path)))
    }

    pub fn write(&self, message: impl AsRef<str>) {
        if let Ok(path) = self.0.lock() {
            let _ = append_log(&path, message.as_ref());
        }
    }
}

fn append_log(path: &Path, message: &str) -> Result<()> {
    if path.metadata().is_ok_and(|entry| entry.len() >= LOG_LIMIT) {
        fs::rename(path, path.with_extension("log.1"))?;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let safe: String = message
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    writeln!(
        file,
        "{}.{:03} pid={} {safe}",
        now.as_secs(),
        now.subsec_millis(),
        process::id()
    )?;
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub language: crate::locale::Language,
    pub target: Option<String>,
    pub auto_connect: bool,
    pub reconnect: bool,
    pub buffer_mode: BufferMode,
    pub buffer_ms: u32,
    pub sender_id: Uuid,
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
            buffer_mode: BufferMode::Auto,
            buffer_ms: DEFAULT_BUFFER_MS,
            sender_id: Uuid::new_v4(),
        }
    }
}

pub struct State {
    pub root: PathBuf,
    pub log: Log,
    marker: PathBuf,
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
        let log_path = root.join("diagnostics.log");
        append_log(
            &log_path,
            &format!("START {} mode={mode}", env!("CARGO_PKG_VERSION")),
        )
        .context("open persistent diagnostic log")?;
        let log = Log(Arc::new(Mutex::new(log_path)));
        let marker = root.join("running.txt");
        if let Ok(previous) = fs::read_to_string(&marker) {
            log.write(format!(
                "previous run has no clean exit record: {}",
                previous.chars().take(256).collect::<String>()
            ));
        }
        atomic_write(
            &marker,
            format!(
                "pid={} mode={mode} version={}",
                process::id(),
                env!("CARGO_PKG_VERSION")
            )
            .as_bytes(),
        )?;
        let panic_log = log.clone();
        let old_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            let location = panic
                .location()
                .map(ToString::to_string)
                .unwrap_or_default();
            panic_log.write(format!(
                "PANIC at {location}; {}",
                std::backtrace::Backtrace::force_capture()
            ));
            old_hook(panic);
        }));
        Ok(Self {
            root,
            log,
            marker,
            _lock: lock,
        })
    }

    pub fn finish(&self, result: &Result<()>) {
        match result {
            Ok(()) => self.log.write("EXIT clean"),
            Err(error) => self.log.write(format!("EXIT error: {error:#}")),
        }
        if let Err(error) = fs::remove_file(&self.marker) {
            self.log
                .write(format!("could not remove exit marker: {error}"));
        }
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
}
