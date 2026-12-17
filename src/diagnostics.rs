use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
    mpsc::{self, Receiver, SyncSender},
};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[path = "diagnostic_report.rs"]
mod report;
#[cfg(test)]
pub(crate) use report::load as read_records;
pub use report::{Selection, summarize};
#[cfg(test)]
#[path = "diagnostics_tests.rs"]
mod tests;

pub const WINDOW: Duration = Duration::from_secs(5);
pub const CONTEXT: Duration = Duration::from_secs(30);
const AUTO_COOLDOWN: Duration = Duration::from_secs(120);
const MARK_COOLDOWN: Duration = Duration::from_secs(1);
const RING_LIMIT: usize = 128;
const QUEUE_LIMIT: usize = 64;
pub const FILE_LIMIT: u64 = 2 * 1024 * 1024;
pub const DATA_FILE: &str = "dropout.jsonl";
pub const REPORT_FILE: &str = "dropout-report.txt";

pub fn utc_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Auto,
    Manual,
    Tone,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Started,
    StartedAfterUncleanExit,
    CleanExit,
    ErrorExit,
    Connecting,
    DiscoveryFailed,
    CaptureStartFailed,
    SetupFailed,
    Streaming,
    CaptureDisconnected,
    TransportDisconnected,
    Stopped,
    Completed,
    RetryScheduled,
}

impl Phase {
    fn triggers(self) -> bool {
        matches!(
            self,
            Self::CaptureDisconnected | Self::TransportDisconnected
        )
    }

    fn durable(self) -> bool {
        matches!(self, Self::CleanExit | Self::ErrorExit) || self.triggers()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Window {
    pub start_ms: u64,
    pub duration_ms: u64,
    pub buffer_actual_ms: u32,
    pub buffer_target_ms: u32,
    pub rtt_samples: u32,
    pub rtt_min_us: Option<u32>,
    pub rtt_max_us: Option<u32>,
    pub schedule_max_us: u32,
    pub submit_max_us: u32,
    pub late_packets: u64,
    pub first_late_ms: Option<u64>,
    pub skipped_packets: u64,
    pub sent_packets: u64,
    pub udp_unsent_packets: u64,
    pub resend_requests: u64,
    pub resend_requested_packets: u64,
    pub resend_sent: u64,
    pub resend_unavailable: u64,
    pub resend_udp_unsent: u64,
    pub first_resend_ms: Option<u64>,
    pub capture_frames: u64,
    pub capture_discontinuities: u64,
    pub queue_min_frames: Option<usize>,
    pub queue_max_frames: Option<usize>,
    pub queue_dropped_frames: u64,
    pub startup_padding_packets: u64,
    pub padding_packets: u64,
    pub first_padding_ms: Option<u64>,
    pub silent_capture_packets: u64,
    pub nonzero_capture_packets: u64,
}

impl Window {
    pub fn rtt(&mut self, ms: f64) {
        let us = (ms * 1_000.0) as u32;
        self.rtt_samples += 1;
        self.rtt_min_us = Some(self.rtt_min_us.map_or(us, |min| min.min(us)));
        self.rtt_max_us = Some(self.rtt_max_us.map_or(us, |max| max.max(us)));
    }

    fn anomaly(&self) -> bool {
        self.schedule_max_us >= 40_000
            || self.skipped_packets != 0
            || self.udp_unsent_packets != 0
            || self.resend_unavailable != 0
            || self.resend_udp_unsent != 0
            || (self.nonzero_capture_packets != 0 && self.padding_packets >= 12)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Detail {
    Event {
        phase: Phase,
        retry_ms: Option<u64>,
    },
    Window {
        #[serde(flatten)]
        window: Box<Window>,
    },
    Mark,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Record {
    pub version: u8,
    pub at_ms: u64,
    pub run: Uuid,
    pub attempt: u64,
    pub mode: Option<Mode>,
    pub lost_records: u64,
    pub automatic_trigger: bool,
    #[serde(flatten)]
    pub detail: Detail,
}

type Reply = SyncSender<Result<()>>;

enum Command {
    Record(Record),
    Mark(Record, Reply),
    Report(Reply),
    Flush(SyncSender<()>),
}

struct Sender {
    commands: SyncSender<Command>,
    attempts: AtomicU64,
    missed: AtomicU64,
}

#[derive(Clone, Default)]
pub struct Trace {
    sender: Option<Arc<Sender>>,
    run: Uuid,
    attempt: u64,
    mode: Option<Mode>,
}

impl Trace {
    pub fn start(root: PathBuf, run: Uuid) -> Result<Self> {
        let (commands, queue) = mpsc::sync_channel(QUEUE_LIMIT);
        let sender = Arc::new(Sender {
            commands,
            attempts: AtomicU64::new(0),
            missed: AtomicU64::new(0),
        });
        // A weak reference lets the queue close when the last producer goes away.
        let counters = Arc::downgrade(&sender);
        thread::Builder::new()
            .name("dropout-diagnostics".into())
            .spawn(move || {
                let mut collector = Collector::new(root, FILE_LIMIT);
                while let Ok(command) = queue.recv() {
                    let missed = counters
                        .upgrade()
                        .map_or(0, |state| state.missed.load(Ordering::Relaxed));
                    match command {
                        Command::Record(record) => {
                            let _ = collector.record(Instant::now(), record, missed);
                        }
                        Command::Mark(record, reply) => {
                            let _ = reply.send(collector.record(Instant::now(), record, missed));
                        }
                        Command::Report(reply) => {
                            let _ = reply.send(report::write_report(&collector.root));
                        }
                        Command::Flush(reply) => {
                            let _ = reply.send(());
                        }
                    }
                }
            })?;
        Ok(Self {
            sender: Some(sender),
            run,
            ..Self::default()
        })
    }

    pub fn attempt(&self, mode: Mode) -> Self {
        Self {
            attempt: self.sender.as_ref().map_or(0, |sender| {
                sender.attempts.fetch_add(1, Ordering::Relaxed) + 1
            }),
            mode: Some(mode),
            ..self.clone()
        }
    }

    pub fn enabled(&self) -> bool {
        self.sender.is_some()
    }

    pub fn event(&self, phase: Phase, retry: Option<Duration>) {
        self.record(Detail::Event {
            phase,
            retry_ms: retry.map(|delay| delay.as_millis() as u64),
        });
    }

    pub fn window(&self, window: Window) {
        self.record(Detail::Window {
            window: Box::new(window),
        });
    }

    fn record(&self, detail: Detail) {
        if let Some(sender) = &self.sender
            && sender
                .commands
                .try_send(Command::Record(self.at(utc_ms(), detail)))
                .is_err()
        {
            sender.missed.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn at(&self, at_ms: u64, detail: Detail) -> Record {
        Record {
            version: 1,
            at_ms,
            run: self.run,
            attempt: self.attempt,
            mode: self.mode,
            lost_records: 0,
            automatic_trigger: false,
            detail,
        }
    }

    fn request(&self, command: impl FnOnce(Reply) -> Command) -> Result<Receiver<Result<()>>> {
        let sender = self.sender.as_ref().context("断音诊断不可用")?;
        let (reply, result) = mpsc::sync_channel(1);
        sender
            .commands
            .try_send(command(reply))
            .map_err(|_| anyhow!("断音诊断队列已满或已退出"))?;
        Ok(result)
    }

    pub fn mark(&self, clicked_at_ms: u64) -> Result<Receiver<Result<()>>> {
        self.request(|reply| Command::Mark(self.at(clicked_at_ms, Detail::Mark), reply))
    }

    pub fn report(&self) -> Result<Receiver<Result<()>>> {
        self.request(Command::Report)
    }

    pub fn flush(&self) {
        if let Some(sender) = &self.sender {
            let (reply, received) = mpsc::sync_channel(1);
            if sender.commands.try_send(Command::Flush(reply)).is_ok() {
                let _ = received.recv_timeout(Duration::from_secs(2));
            }
        }
    }
}

struct Collector {
    root: PathBuf,
    limit: u64,
    ring: VecDeque<(Instant, Record, bool)>,
    until: Option<Instant>,
    last_auto: Option<Instant>,
    last_mark: Option<Instant>,
    lost: u64,
}

impl Collector {
    fn new(root: PathBuf, limit: u64) -> Self {
        Self {
            root,
            limit,
            ring: VecDeque::with_capacity(RING_LIMIT),
            until: None,
            last_auto: None,
            last_mark: None,
            lost: 0,
        }
    }

    fn record(&mut self, now: Instant, mut record: Record, missed: u64) -> Result<()> {
        let (auto, mark, durable) = match &record.detail {
            Detail::Window { window } => (window.anomaly(), false, false),
            Detail::Event { phase, .. } => (phase.triggers(), false, phase.durable()),
            Detail::Mark => (false, true, true),
        };
        let width = match &record.detail {
            Detail::Window { window } => Duration::from_millis(window.duration_ms).min(WINDOW),
            _ => Duration::ZERO,
        };
        let active = self.until.is_some_and(|until| now <= until + width);
        let automatic = auto
            && self
                .last_auto
                .is_none_or(|last| now - last >= AUTO_COOLDOWN);
        if mark
            && self
                .last_mark
                .is_some_and(|last| now - last < MARK_COOLDOWN)
        {
            anyhow::bail!("已在一秒内记录过标记");
        }
        while self.ring.front().is_some_and(|(received, oldest, _)| {
            let extra = match &oldest.detail {
                Detail::Window { window } => Duration::from_millis(window.duration_ms).min(WINDOW),
                _ => Duration::ZERO,
            };
            now - *received > CONTEXT + extra
        }) || self.ring.len() >= RING_LIMIT
        {
            self.ring.pop_front();
        }
        record.lost_records = self.lost + missed;
        record.automatic_trigger = automatic;
        self.ring.push_back((now, record, false));
        if !active && !automatic && !mark {
            return Ok(());
        }
        let result = append(
            &self.root,
            self.limit,
            self.ring
                .iter()
                .filter_map(|(_, record, written)| (!written).then_some(record)),
            durable || automatic,
        );
        if automatic {
            self.last_auto = Some(now);
        }
        if result.is_ok() && mark {
            self.last_mark = Some(now);
        }
        if mark || automatic {
            self.until = Some(now + CONTEXT);
        }
        if result.is_ok() {
            for (_, _, written) in &mut self.ring {
                *written = true;
            }
        } else {
            self.lost += 1;
        }
        result
    }
}

fn append<'a>(
    root: &Path,
    limit: u64,
    records: impl Iterator<Item = &'a Record>,
    durable: bool,
) -> Result<()> {
    let path = root.join(DATA_FILE);
    let mut bytes = Vec::new();
    for record in records {
        // A leading newline isolates any torn last record left by a killed writer.
        bytes.push(b'\n');
        serde_json::to_writer(&mut bytes, record)?;
        bytes.push(b'\n');
    }
    let length = match path.metadata() {
        Ok(entry) => entry.len(),
        Err(error) if error.kind() == ErrorKind::NotFound => 0,
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        bytes.len() as u64 <= limit,
        "diagnostic batch exceeds rotation limit"
    );
    if length + bytes.len() as u64 > limit {
        fs::rename(&path, path.with_extension("jsonl.1"))?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(&bytes)?;
    if durable {
        file.sync_data()?;
    }
    Ok(())
}
