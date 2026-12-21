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
const RECENT_ACTIVE_SOUND: Duration = Duration::from_secs(30);
const LOW_SLACK_MS: i32 = 80;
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
    Buffered,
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
    #[serde(default)]
    pub buffer_saturated: bool,
    #[serde(default)]
    pub buffer_converge_eta_ms: u32,
    pub rtt_samples: u32,
    pub rtt_min_us: Option<u32>,
    pub rtt_max_us: Option<u32>,
    #[serde(default)]
    pub rtt_timeouts: u32,
    #[serde(default)]
    pub rtt_probes_missing: bool,
    pub schedule_max_us: u32,
    pub submit_max_us: u32,
    #[serde(default)]
    pub post_send_max_us: u32,
    #[serde(default)]
    pub lock_max_us: u32,
    #[serde(default)]
    pub send_max_us: u32,
    #[serde(default)]
    pub log_max_us: u32,
    pub late_packets: u64,
    pub first_late_ms: Option<u64>,
    pub skipped_packets: u64,
    #[serde(default)]
    pub reanchor_count: u64,
    pub sent_packets: u64,
    #[serde(default)]
    pub primary_attempted: u64,
    #[serde(default)]
    pub primary_delayed: u64,
    pub udp_unsent_packets: u64,
    #[serde(default)]
    pub primary_unsent_would_block: u64,
    #[serde(default)]
    pub primary_unsent_interrupted: u64,
    #[serde(default)]
    pub primary_unsent_other: u64,
    #[serde(default)]
    pub primary_expired: u64,
    pub resend_requests: u64,
    pub resend_requested_packets: u64,
    pub resend_sent: u64,
    pub resend_unavailable: u64,
    pub resend_udp_unsent: u64,
    #[serde(default)]
    pub resend_duplicates: u64,
    #[serde(default)]
    pub resend_stale: u64,
    #[serde(default)]
    pub resend_stale_unique: u64,
    #[serde(default)]
    pub resend_stale_retries: u64,
    #[serde(default)]
    pub resend_evicted: u64,
    #[serde(default)]
    pub resend_future: u64,
    #[serde(default)]
    pub resend_deferred: u64,
    #[serde(default)]
    pub resend_clipped: u64,
    #[serde(default)]
    pub resend_max_age_us: u32,
    #[serde(default)]
    pub resend_min_slack_ms: Option<i32>,
    pub first_resend_ms: Option<u64>,
    pub capture_frames: u64,
    pub capture_discontinuities: u64,
    #[serde(default)]
    pub capture_trims: u64,
    pub queue_min_frames: Option<usize>,
    pub queue_max_frames: Option<usize>,
    pub queue_dropped_frames: u64,
    pub startup_padding_packets: u64,
    pub padding_packets: u64,
    #[serde(default)]
    pub idle_padding_packets: u64,
    #[serde(default)]
    pub capture_silent_packets: u64,
    #[serde(default)]
    pub capture_wait_errors: u64,
    #[serde(default)]
    pub capture_stale_clears: u64,
    #[serde(default)]
    pub capture_fades: u64,
    pub first_padding_ms: Option<u64>,
    pub silent_capture_packets: u64,
    pub nonzero_capture_packets: u64,
}

impl Window {
    pub fn rtt(&mut self, ms: f64) {
        let us = (ms * 1_000.0).clamp(0.0, f64::from(u32::MAX)) as u32;
        self.rtt_samples += 1;
        self.rtt_min_us = Some(self.rtt_min_us.map_or(us, |min| min.min(us)));
        self.rtt_max_us = Some(self.rtt_max_us.map_or(us, |max| max.max(us)));
    }

    pub fn rtt_timeout(&mut self) {
        self.rtt_timeouts += 1;
    }

    pub fn record_resend_slack(&mut self, slack_ms: i32) {
        self.resend_min_slack_ms = Some(
            self.resend_min_slack_ms
                .map_or(slack_ms, |min| min.min(slack_ms)),
        );
    }

    pub fn bypasses_cooldown(&self) -> bool {
        self.udp_unsent_packets != 0
    }

    pub fn anomaly_with_context(&self, recent_active_sound: bool) -> bool {
        self.schedule_max_us >= 40_000
            || self.submit_max_us >= 40_000
            || self.post_send_max_us >= 40_000
            || self.skipped_packets != 0
            || self.reanchor_count != 0
            || self.udp_unsent_packets != 0
            || self.primary_delayed != 0
            || self.resend_unavailable != 0
            || self.resend_udp_unsent != 0
            || self.resend_requested_packets >= 8
            || self.resend_stale != 0
            || self.resend_stale_unique != 0
            || self.capture_wait_errors != 0
            || (recent_active_sound
                && (self.capture_discontinuities != 0
                    || self.capture_trims != 0
                    || self.padding_packets != 0))
            || (self.rtt_timeouts >= 2
                && (self
                    .resend_min_slack_ms
                    .is_some_and(|slack| slack <= LOW_SLACK_MS)
                    || (recent_active_sound && self.buffer_saturated && self.rtt_timeouts >= 3)))
    }

    pub fn anomaly(&self) -> bool {
        self.anomaly_with_context(self.nonzero_capture_packets != 0)
    }

    pub fn severity_score(&self) -> u64 {
        let mut score = 0_u64;
        score = score.saturating_add(self.udp_unsent_packets.saturating_mul(100_000));
        score = score.saturating_add(self.reanchor_count.saturating_mul(50_000));
        score = score.saturating_add(self.capture_wait_errors.saturating_mul(20_000));
        score = score.saturating_add(self.skipped_packets.saturating_mul(10_000));
        score = score.saturating_add(self.capture_discontinuities.saturating_mul(10_000));
        score = score.saturating_add(self.resend_unavailable.saturating_mul(5_000));
        score = score.saturating_add(self.resend_udp_unsent.saturating_mul(5_000));
        score = score.saturating_add(self.capture_trims.saturating_mul(5_000));
        score = score.saturating_add(self.resend_stale_unique.saturating_mul(2_000));
        score = score.saturating_add(self.padding_packets.saturating_mul(2_000));
        score = score.saturating_add(self.primary_delayed.saturating_mul(1_000));
        score = score.saturating_add(self.resend_stale.saturating_mul(500));
        score = score.saturating_add(u64::from(self.rtt_timeouts).saturating_mul(500));
        score = score.saturating_add(self.resend_requested_packets.saturating_mul(100));
        let max_latency_ms = u64::from(
            self.schedule_max_us
                .max(self.submit_max_us)
                .max(self.post_send_max_us)
                / 1_000,
        );
        score = score.saturating_add(max_latency_ms);
        if let Some(slack) = self.resend_min_slack_ms
            && slack < 0
        {
            score = score.saturating_add(slack.unsigned_abs() as u64 * 10);
        }
        score
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CompactSummary {
    pub reason: String,
    #[serde(default)]
    pub first_start_ms: Option<u64>,
    #[serde(default)]
    pub last_end_ms: Option<u64>,
    pub windows: u64,
    pub suppressed_anomalies: u64,
    #[serde(default)]
    pub primary_attempted: u64,
    #[serde(default)]
    pub sent_packets: u64,
    #[serde(default)]
    pub primary_delayed: u64,
    #[serde(default)]
    pub udp_unsent_packets: u64,
    #[serde(default)]
    pub primary_unsent_would_block: u64,
    #[serde(default)]
    pub primary_unsent_interrupted: u64,
    #[serde(default)]
    pub primary_unsent_other: u64,
    #[serde(default)]
    pub primary_expired: u64,
    pub late_packets: u64,
    pub skipped_packets: u64,
    pub reanchor_count: u64,
    pub resend_requested_packets: u64,
    #[serde(default)]
    pub resend_sent: u64,
    pub resend_unavailable: u64,
    pub resend_stale: u64,
    #[serde(default)]
    pub resend_stale_unique: u64,
    #[serde(default)]
    pub resend_stale_retries: u64,
    #[serde(default)]
    pub resend_udp_unsent: u64,
    #[serde(default)]
    pub padding_packets: u64,
    #[serde(default)]
    pub idle_padding_packets: u64,
    #[serde(default)]
    pub startup_padding_packets: u64,
    #[serde(default)]
    pub capture_trims: u64,
    #[serde(default)]
    pub capture_discontinuities: u64,
    #[serde(default)]
    pub capture_stale_clears: u64,
    #[serde(default)]
    pub capture_fades: u64,
    #[serde(default)]
    pub rtt_timeouts: u32,
    pub schedule_max_us: u32,
    pub submit_max_us: u32,
    #[serde(default)]
    pub post_send_max_us: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worst_window: Option<Box<Window>>,
}

impl CompactSummary {
    fn absorb_time_bounds(&mut self, start_ms: u64, end_ms: u64) {
        self.first_start_ms = Some(
            self.first_start_ms
                .map_or(start_ms, |min| min.min(start_ms)),
        );
        self.last_end_ms = Some(self.last_end_ms.map_or(end_ms, |max| max.max(end_ms)));
    }

    fn absorb_event(&mut self, at_ms: u64) {
        self.suppressed_anomalies += 1;
        self.absorb_time_bounds(at_ms, at_ms);
    }

    fn absorb_window(&mut self, window: &Window, suppressed: bool) {
        self.windows += 1;
        if suppressed {
            self.suppressed_anomalies += 1;
        }
        let end_ms = window.start_ms.saturating_add(window.duration_ms);
        self.absorb_time_bounds(window.start_ms, end_ms);
        self.primary_attempted += window.primary_attempted;
        self.sent_packets += window.sent_packets;
        self.primary_delayed += window.primary_delayed;
        self.udp_unsent_packets += window.udp_unsent_packets;
        self.primary_unsent_would_block += window.primary_unsent_would_block;
        self.primary_unsent_interrupted += window.primary_unsent_interrupted;
        self.primary_unsent_other += window.primary_unsent_other;
        self.primary_expired += window.primary_expired;
        self.late_packets += window.late_packets;
        self.skipped_packets += window.skipped_packets;
        self.reanchor_count += window.reanchor_count;
        self.resend_requested_packets += window.resend_requested_packets;
        self.resend_sent += window.resend_sent;
        self.resend_unavailable += window.resend_unavailable;
        self.resend_stale += window.resend_stale;
        self.resend_stale_unique += window.resend_stale_unique;
        self.resend_stale_retries += window.resend_stale_retries;
        self.resend_udp_unsent += window.resend_udp_unsent;
        self.padding_packets += window.padding_packets;
        self.idle_padding_packets += window.idle_padding_packets;
        self.startup_padding_packets += window.startup_padding_packets;
        self.capture_trims += window.capture_trims;
        self.capture_discontinuities += window.capture_discontinuities;
        self.capture_stale_clears += window.capture_stale_clears;
        self.capture_fades += window.capture_fades;
        self.rtt_timeouts = self.rtt_timeouts.saturating_add(window.rtt_timeouts);
        self.schedule_max_us = self.schedule_max_us.max(window.schedule_max_us);
        self.submit_max_us = self.submit_max_us.max(window.submit_max_us);
        self.post_send_max_us = self.post_send_max_us.max(window.post_send_max_us);
        if suppressed || window.anomaly() {
            let candidate = window.severity_score();
            let replace = self
                .worst_window
                .as_ref()
                .is_none_or(|existing| candidate > existing.severity_score());
            if replace {
                self.worst_window = Some(Box::new(window.clone()));
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.windows == 0 && self.suppressed_anomalies == 0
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
    Summary {
        #[serde(flatten)]
        summary: Box<CompactSummary>,
    },
    Mark,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Record {
    pub version: u8,
    #[serde(default)]
    pub product_version: Option<String>,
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
    Flush(Reply),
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
                            let _ = reply.send(collector.flush(run, missed));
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
            product_version: Some(env!("CARGO_PKG_VERSION").to_string()),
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

    pub fn flush(&self) -> Result<()> {
        let Some(sender) = &self.sender else {
            return Ok(());
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        let (reply, received) = mpsc::sync_channel(1);
        let mut command = Command::Flush(reply);
        loop {
            match sender.commands.try_send(command) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(returned)) => {
                    if Instant::now() >= deadline {
                        anyhow::bail!("diagnostic queue remained full during flush");
                    }
                    command = returned;
                    thread::sleep(Duration::from_millis(5));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    anyhow::bail!("diagnostic worker exited before flush");
                }
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        received
            .recv_timeout(remaining.max(Duration::from_millis(50)))
            .map_err(|_| anyhow!("diagnostic flush timed out"))?
    }
}

struct Collector {
    root: PathBuf,
    limit: u64,
    ring: VecDeque<(Instant, Record, bool)>,
    until: Option<Instant>,
    last_auto: Option<Instant>,
    last_mark: Option<Instant>,
    last_active_sound: Option<Instant>,
    lost: u64,
    cooldown_summary: CompactSummary,
    session_summary: CompactSummary,
    last_attempt: u64,
    last_mode: Option<Mode>,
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
            last_active_sound: None,
            lost: 0,
            cooldown_summary: CompactSummary {
                reason: "cooldown_anomalies".into(),
                ..CompactSummary::default()
            },
            session_summary: CompactSummary {
                reason: "session_summary".into(),
                ..CompactSummary::default()
            },
            last_attempt: 0,
            last_mode: None,
        }
    }

    fn flush(&mut self, run: Uuid, missed: u64) -> Result<()> {
        let mut summaries = Vec::new();
        if !self.cooldown_summary.is_empty() {
            let summary = std::mem::replace(
                &mut self.cooldown_summary,
                CompactSummary {
                    reason: "cooldown_anomalies".into(),
                    ..CompactSummary::default()
                },
            );
            summaries.push(Record {
                version: 1,
                product_version: Some(env!("CARGO_PKG_VERSION").to_string()),
                at_ms: utc_ms(),
                run,
                attempt: self.last_attempt,
                mode: self.last_mode,
                lost_records: self.lost + missed,
                automatic_trigger: false,
                detail: Detail::Summary {
                    summary: Box::new(summary),
                },
            });
        }
        if !self.session_summary.is_empty() {
            let summary = std::mem::replace(
                &mut self.session_summary,
                CompactSummary {
                    reason: "session_summary".into(),
                    ..CompactSummary::default()
                },
            );
            summaries.push(Record {
                version: 1,
                product_version: Some(env!("CARGO_PKG_VERSION").to_string()),
                at_ms: utc_ms(),
                run,
                attempt: self.last_attempt,
                mode: self.last_mode,
                lost_records: self.lost + missed,
                automatic_trigger: false,
                detail: Detail::Summary {
                    summary: Box::new(summary),
                },
            });
        }
        if summaries.is_empty() {
            return Ok(());
        }
        let result = append(&self.root, self.limit, summaries.iter(), true);
        if result.is_err() {
            self.lost += 1;
        }
        result
    }

    fn record(&mut self, now: Instant, mut record: Record, missed: u64) -> Result<()> {
        self.last_attempt = record.attempt;
        if record.mode.is_some() {
            self.last_mode = record.mode;
        }
        let (auto, bypass_cooldown, mark, durable) = match &record.detail {
            Detail::Window { window } => {
                let recent_active = window.nonzero_capture_packets != 0
                    || self
                        .last_active_sound
                        .is_some_and(|at| now.saturating_duration_since(at) <= RECENT_ACTIVE_SOUND);
                if window.nonzero_capture_packets != 0 {
                    self.last_active_sound = Some(now);
                }
                let anomaly = window.anomaly_with_context(recent_active);
                let bypass = window.bypasses_cooldown();
                self.session_summary.absorb_window(window, false);
                (anomaly, bypass, false, false)
            }
            Detail::Event { phase, .. } => (phase.triggers(), false, false, phase.durable()),
            Detail::Summary { .. } => (false, false, false, false),
            Detail::Mark => (false, false, true, true),
        };
        let width = match &record.detail {
            Detail::Window { window } => Duration::from_millis(window.duration_ms).min(WINDOW),
            _ => Duration::ZERO,
        };
        let active = self.until.is_some_and(|until| now <= until + width);
        let automatic = auto
            && (bypass_cooldown
                || self
                    .last_auto
                    .is_none_or(|last| now - last >= AUTO_COOLDOWN));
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
        if auto && !active && !automatic && !mark {
            match &record.detail {
                Detail::Window { window } => self.cooldown_summary.absorb_window(window, true),
                Detail::Event { .. } => self.cooldown_summary.absorb_event(record.at_ms),
                _ => {}
            }
        }
        let run = record.run;
        let at_ms = record.at_ms;
        self.ring.push_back((now, record, false));
        if !active && !automatic && !mark {
            return Ok(());
        }
        let cooldown_record = (!self.cooldown_summary.is_empty()).then(|| {
            let summary = std::mem::replace(
                &mut self.cooldown_summary,
                CompactSummary {
                    reason: "cooldown_anomalies".into(),
                    ..CompactSummary::default()
                },
            );
            Record {
                version: 1,
                product_version: Some(env!("CARGO_PKG_VERSION").to_string()),
                at_ms,
                run,
                attempt: self.last_attempt,
                mode: self.last_mode,
                lost_records: self.lost + missed,
                automatic_trigger: false,
                detail: Detail::Summary {
                    summary: Box::new(summary),
                },
            }
        });
        let result = append(
            &self.root,
            self.limit,
            self.ring
                .iter()
                .filter_map(|(_, record, written)| (!written).then_some(record))
                .chain(cooldown_record.iter()),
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
