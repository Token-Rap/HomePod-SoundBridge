// RTP timeline based on GeoAtom/HomePodCast v1.2.3 (MIT, Geo Gu), and
// AirPlay 2 control messages based on pyatv (MIT, Pierre Ståhl).
use std::collections::VecDeque;
use std::io::{Cursor, ErrorKind};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::os::windows::io::AsRawSocket;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, aead::AeadInPlace};
use plist::{Dictionary, Value};
use zeroize::Zeroizing;

use crate::adaptive::{Adaptive, Ping, ProbeSample};
use crate::capture::{
    Capture, CaptureCounters, FRAMES, FrameRead, Framer, GROW_FLOOR, PCM_BYTES, RATE, sample_bytes,
};
use crate::channel::{Channel, Message, derive, nonce, random, success};
use crate::diagnostics::{self, Mode, Phase, Trace, Window};
use crate::discovery::Device;
use crate::pairing::{self, Credentials};
use crate::realtime::{RealtimeAudioGuard, TimerResolution};
use crate::state::{BUFFER_MS, BufferMode, Config, DEFAULT_BUFFER_MS, Log, StreamMode};

#[cfg(test)]
#[path = "stream_mock.rs"]
pub(crate) mod mock;

const ACTIVE: u64 = 0x20000;
const PIN_REQUIRED: u64 = 0x208;
const PASSWORD_REQUIRED: u64 = 0x80;
const HAP_FEATURES: u64 = (1 << 43) | (1 << 48);
const DECLARED_MS: u32 = 250;
const RENDER_OFFSET_MS: u32 = 250;
const DEFAULT_RENDER_MS: u32 = 70;
const DECLARED_FRAMES: u32 = RATE * DECLARED_MS / 1000;
const QUIET_BUFFER_MS: u32 = 100;
const QUIET_LEAD_FRAMES: u64 = RATE as u64;
pub(crate) const QUIET_TONE_FRAMES: u64 = RATE as u64 * 3 / 2;
const QUIET_READY_TIMEOUT: Duration = Duration::from_millis(2_250);
const QUIET_DRAIN: Duration = Duration::from_secs(1);
const QUIET_PEAK: f32 = 0.031_622_78;
const PACKET_BYTES: usize = 12 + PCM_BYTES + 16 + 8;
const RETRANSMIT_BACKLOG: usize = 1_024;
const MAX_RESEND_DATAGRAMS_PER_POLL: usize = 64;
const MAX_RESEND_RANGE: u16 = RETRANSMIT_BACKLOG as u16;
const MAX_PENDING_RESENDS: usize = 512;
const MAX_RESEND_PACKETS_PER_POLL: u64 = 128;
const MAX_RESEND_TIME_PER_POLL: Duration = Duration::from_millis(2);
const RESEND_COALESCE_WINDOW: Duration = Duration::from_millis(25);
const PRIMARY_INTERRUPTED_MAX_RETRIES: usize = 4;
const PRIMARY_INTERRUPTED_BUDGET: Duration = Duration::from_micros(250);
const MAX_PENDING_PRIMARY: usize = 256;
const MAX_PRIMARY_RETRIES_PER_POLL: usize = 64;
const MAX_PRIMARY_RETRY_TIME_PER_POLL: Duration = Duration::from_millis(2);
const REANCHOR_MIN_INTERVAL: Duration = Duration::from_secs(2);
const REANCHOR_STABLE_PACKETS: u64 = 16;
const REANCHOR_ESCALATION_WINDOW: Duration = Duration::from_secs(15);
const REANCHOR_MAX_IN_WINDOW: usize = 3;
const REANCHOR_BASE_LEAD: Duration = Duration::from_millis(80);
const REANCHOR_MAX_LEAD: Duration = Duration::from_millis(350);
const MAX_CATCHUP_PACKETS_PER_TICK: usize = 4;
const MIN_RENDER_SLACK_MARGIN_FRAMES: u64 = FRAMES as u64;
pub(crate) const FEEDBACK: Duration = Duration::from_secs(2);
const FEEDBACK_WARN_TIMEOUT: Duration = Duration::from_secs(3);
const FEEDBACK_ABORT_TIMEOUT: Duration = Duration::from_secs(9);
pub(crate) const FEEDBACK_SLICE: Duration = Duration::from_millis(200);
const TIMING_STALE_WARN: Duration = Duration::from_secs(30);
const TIMING_CORROBORATE_STALE: Duration = Duration::from_secs(15);
pub(crate) const TEARDOWN_TIMEOUT: Duration = Duration::from_millis(1_500);
pub(crate) const FLUSH_TIMEOUT: Duration = Duration::from_millis(1_500);
const WORKER_JOIN_TIMEOUT: Duration = Duration::from_millis(1_000);
const GROW_STEP_FRAMES: u64 = 4;
const GROW_STEP_FAST_FRAMES: u64 = 6;
const GROW_FAST_THRESHOLD_FRAMES: u64 = (RATE as u64 * 20) / 1_000;
pub(crate) const PLIST: &[(&str, &str)] = &[("Content-Type", "application/x-apple-binary-plist")];

#[derive(Debug)]
pub struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "receiver reports an active AirPlay session")
    }
}

impl std::error::Error for Busy {}

#[derive(Debug)]
pub struct Authorization;

impl std::fmt::Display for Authorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "receiver requires an allowed AirPlay pairing; use pair for a receiver-issued PIN"
        )
    }
}

impl std::error::Error for Authorization {}

pub fn receiver_info(channel: &mut Channel) -> Result<Dictionary> {
    plist_reply(success(
        channel.request("GET", Some("/info"), &[], &[])?,
        "/info",
    )?)
}

pub fn require_idle(info: &Dictionary) -> Result<()> {
    let flags = info
        .get("statusFlags")
        .and_then(Value::as_unsigned_integer)
        .context(
            "receiver did not provide a usable statusFlags value; playback state unavailable",
        )?;
    if flags & ACTIVE != 0 {
        return Err(Busy.into());
    }
    Ok(())
}

pub fn receiver_volume_db(info: &Dictionary) -> Option<f64> {
    let value = info.get("initialVolume")?;
    value
        .as_real()
        .or_else(|| value.as_signed_integer().map(|db| db as f64))
        .filter(|db| db.is_finite())
}

pub(crate) fn dict<const N: usize>(values: [(&str, Value); N]) -> Dictionary {
    values
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
}

pub(crate) fn plist_reply(message: Message) -> Result<Dictionary> {
    Value::from_reader(Cursor::new(message.body))
        .context("decode receiver plist")?
        .into_dictionary()
        .context("receiver plist is not a dictionary")
}

pub(crate) fn plist_body(dictionary: Dictionary) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    Value::Dictionary(dictionary).to_writer_binary(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn plist_value_body(value: Value) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    value.to_writer_binary(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn port(dictionary: &Dictionary, name: &str) -> Result<u16> {
    dictionary
        .get(name)
        .and_then(Value::as_unsigned_integer)
        .and_then(|v| u16::try_from(v).ok())
        .filter(|v| *v != 0)
        .with_context(|| format!("invalid receiver {name}"))
}

pub(crate) fn sender_mac(config: &Config) -> String {
    config.sender_id.as_bytes()[..6]
        .iter()
        .enumerate()
        .map(|(index, byte)| {
            let byte = if index == 0 { (byte & 0xfc) | 2 } else { *byte };
            format!("{byte:02X}")
        })
        .collect::<Vec<_>>()
        .join(":")
}

#[derive(Clone, Copy)]
struct Clock {
    epoch: Instant,
    ntp_epoch: u64,
}

impl Clock {
    fn new() -> Result<Self> {
        let epoch = Instant::now();
        let unix = SystemTime::now().duration_since(UNIX_EPOCH)?;
        let seconds = unix.as_secs() + 2_208_988_800;
        let fractional = ((u64::from(unix.subsec_nanos())) << 32) / 1_000_000_000;
        Ok(Self {
            epoch,
            ntp_epoch: (seconds << 32) | fractional,
        })
    }

    fn ntp(self, at: Instant) -> u64 {
        let ticks = (at.duration_since(self.epoch).as_nanos() << 32) / 1_000_000_000;
        self.ntp_epoch.wrapping_add(ticks as u64)
    }
}

pub(crate) struct Worker {
    stop: Arc<AtomicBool>,
    errors: mpsc::Receiver<String>,
    handle: Option<JoinHandle<()>>,
}

impl Worker {
    pub(crate) fn start(
        name: &str,
        run: impl FnOnce(&AtomicBool) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let signal = stop.clone();
        let (errors_tx, errors) = mpsc::channel();
        let handle = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                if let Err(error) = run(&signal) {
                    let _ = errors_tx.send(format!("{error:#}"));
                }
            })?;
        Ok(Self {
            stop,
            errors,
            handle: Some(handle),
        })
    }

    pub(crate) fn check(&self, name: &str) -> Result<()> {
        match self.errors.try_recv() {
            Ok(message) => bail!("{name}: {message}"),
            Err(mpsc::TryRecvError::Disconnected) => bail!("{name} thread exited"),
            Err(mpsc::TryRecvError::Empty) => Ok(()),
        }
    }

    pub(crate) fn unpark(&self) {
        if let Some(handle) = &self.handle {
            handle.thread().unpark();
        }
    }

    pub(crate) fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.unpark();
    }

    pub(crate) fn join_bounded(&mut self, timeout: Duration) -> bool {
        self.request_stop();
        let Some(handle) = self.handle.take() else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        if handle.is_finished() {
            let _ = handle.join();
            true
        } else {
            false
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.join_bounded(WORKER_JOIN_TIMEOUT);
    }
}

struct TimingHealth {
    requests: AtomicU64,
    // Monotonic ms since clock.epoch + 1 (0 means no valid probe yet).
    last_probe_ms_plus_one: AtomicU64,
}

impl TimingHealth {
    fn new() -> Self {
        Self {
            requests: AtomicU64::new(0),
            last_probe_ms_plus_one: AtomicU64::new(0),
        }
    }

    fn record_probe(&self, at: Instant, clock: Clock) {
        let ms = at.saturating_duration_since(clock.epoch).as_millis() as u64;
        self.last_probe_ms_plus_one
            .store(ms.saturating_add(1), Ordering::Relaxed);
        self.requests.fetch_add(1, Ordering::Relaxed);
    }

    fn count(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    fn silence_duration(&self, now: Instant, clock: Clock) -> Option<Duration> {
        let recorded = self.last_probe_ms_plus_one.load(Ordering::Relaxed);
        if recorded == 0 {
            return None;
        }
        let last_ms = recorded - 1;
        let now_ms = now.saturating_duration_since(clock.epoch).as_millis() as u64;
        Some(Duration::from_millis(now_ms.saturating_sub(last_ms)))
    }

    fn is_stale(&self, now: Instant, clock: Clock, threshold: Duration) -> bool {
        match self.silence_duration(now, clock) {
            Some(silence) => silence >= threshold,
            None => now.saturating_duration_since(clock.epoch) >= Duration::from_secs(8),
        }
    }
}

fn timing_response(input: &[u8], receive: u64, send: u64) -> Option<[u8; 32]> {
    if input.len() != 32 || input[0] >> 6 != 2 || input[1] & 0x7f != 0x52 {
        return None;
    }
    let mut response = [0; 32];
    response[..4].copy_from_slice(&[input[0], 0xd3, 0, 7]);
    response[8..16].copy_from_slice(&input[24..32]);
    response[16..24].copy_from_slice(&receive.to_be_bytes());
    response[24..32].copy_from_slice(&send.to_be_bytes());
    Some(response)
}

fn start_timing(
    local: IpAddr,
    peer: IpAddr,
    clock: Clock,
    health: Arc<TimingHealth>,
) -> Result<(u16, Worker)> {
    let socket =
        UdpSocket::bind(SocketAddr::new(local, 0)).context("bind AirPlay timing socket")?;
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    let port = socket.local_addr()?.port();
    let worker = Worker::start("airplay-timing", move |stop| {
        let mut input = [0; 256];
        while !stop.load(Ordering::Relaxed) {
            match socket.recv_from(&mut input) {
                Ok((count, sender)) if sender.ip() == peer => {
                    let received_at = Instant::now();
                    let received = clock.ntp(received_at);
                    if let Some(reply) =
                        timing_response(&input[..count], received, clock.ntp(Instant::now()))
                    {
                        socket
                            .send_to(&reply, sender)
                            .context("send timing reply")?;
                        health.record_probe(received_at, clock);
                    }
                }
                Ok(_) => (),
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::TimedOut
                            | ErrorKind::WouldBlock
                            | ErrorKind::Interrupted
                            | ErrorKind::ConnectionReset
                    ) => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    })?;
    Ok((port, worker))
}

pub(crate) struct ControlSession {
    pub(crate) channel: Channel,
    pub(crate) session: Option<String>,
    pub(crate) log: Log,
    pub(crate) desynced: bool,
}

impl ControlSession {
    pub(crate) fn mark_desynced(&mut self) {
        self.desynced = true;
    }
}

impl Drop for ControlSession {
    fn drop(&mut self) {
        if self.desynced {
            self.log
                .write("AirPlay TEARDOWN skipped: RTSP channel CSeq desynced");
            return;
        }
        if let Some(session) = &self.session {
            let result = self
                .channel
                .request_with_timeout(
                    "TEARDOWN",
                    None,
                    &[("Session", session)],
                    &[],
                    TEARDOWN_TIMEOUT,
                )
                .and_then(|response| success(response, "TEARDOWN"));
            match result {
                Ok(_) => self.log.write("AirPlay TEARDOWN accepted"),
                Err(error) => self.log.write(format!("AirPlay TEARDOWN: {error:#}")),
            }
        }
    }
}

enum ControlCommand {
    Flush {
        seq: u16,
        rtptime: u32,
        reply: mpsc::SyncSender<Result<()>>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FeedbackDecision {
    KeepWaiting,
    WarnAndWait,
    AbortCorroborated,
    AbortTimedOut,
}

pub(crate) fn evaluate_feedback_wait(
    waited: Duration,
    already_warned: bool,
    timing_stale: bool,
) -> FeedbackDecision {
    if waited >= FEEDBACK_ABORT_TIMEOUT {
        FeedbackDecision::AbortTimedOut
    } else if waited >= FEEDBACK_WARN_TIMEOUT && timing_stale {
        FeedbackDecision::AbortCorroborated
    } else if waited >= FEEDBACK_WARN_TIMEOUT && !already_warned {
        FeedbackDecision::WarnAndWait
    } else {
        FeedbackDecision::KeepWaiting
    }
}

pub(crate) fn authenticate_channel(
    device: &Device,
    credentials: Option<&Credentials>,
    source: Source,
    log: &Log,
    stop: &AtomicBool,
) -> Result<(Channel, Zeroizing<Vec<u8>>, Dictionary)> {
    let mut channel = Channel::connect(device.address)?;
    let info = receiver_info(&mut channel)?;
    require_idle(&info)?;
    ensure!(!stop.load(Ordering::Relaxed), "connection cancelled");
    let secret = if let Some(credentials) = credentials {
        pairing::verify(&mut channel, credentials)
    } else {
        let status = info
            .get("statusFlags")
            .and_then(Value::as_unsigned_integer)
            .unwrap_or(0);
        if device.password
            || (device.flags | status) & (PIN_REQUIRED | PASSWORD_REQUIRED) != 0
            || device.access.as_deref() == Some("2")
            || device.features & HAP_FEATURES == 0
        {
            return Err(Authorization.into());
        }
        pairing::transient(&mut channel)
    }
    .map_err(|error| {
        if error.chain().any(|cause| cause.is::<std::io::Error>()) {
            error
        } else {
            error.context(Authorization)
        }
    })?;
    let write = derive(
        secret.as_ref(),
        "Control-Salt",
        "Control-Write-Encryption-Key",
    );
    let read = derive(
        secret.as_ref(),
        "Control-Salt",
        "Control-Read-Encryption-Key",
    );
    channel.secure(&write, &read);
    // Recheck immediately before the first request that can reserve playback.
    let secure_info = receiver_info(&mut channel)?;
    require_idle(&secure_info)?;
    ensure!(!stop.load(Ordering::Relaxed), "connection cancelled");
    log.write("AirPlay authentication and encrypted idle status accepted");
    if matches!(source, Source::QuietTone) {
        if let Some(volume) = receiver_volume_db(&secure_info).or_else(|| receiver_volume_db(&info))
        {
            log.write(format!(
                "AirPlay receiver initialVolume: {volume:.1} dB (read only)"
            ));
            ensure!(
                volume > -144.0,
                "receiver reports AirPlay mute; quiet tone was not sent"
            );
        } else {
            log.write("AirPlay receiver did not report a usable initialVolume");
        }
    }
    Ok((channel, secret, secure_info))
}

struct Receiver {
    timing: Worker,
    events: Worker,
    feedback: Worker,
    control_tx: mpsc::SyncSender<ControlCommand>,
    timing_health: Arc<TimingHealth>,
    control: UdpSocket,
    audio: UdpSocket,
    clock: Clock,
    render_ms: u32,
    rtp: Rtp,
}

impl Receiver {
    fn connect(
        device: &Device,
        config: &Config,
        credentials: Option<&Credentials>,
        source: Source,
        log: &Log,
        stop: &AtomicBool,
    ) -> Result<Self> {
        let (channel, secret, _secure_info) =
            authenticate_channel(device, credentials, source, log, stop)?;

        let local = channel.local_ip()?;
        let peer = device.address.ip();
        let session_id = channel.session_id;
        let mut rtsp = ControlSession {
            channel,
            session: None,
            log: log.clone(),
            desynced: false,
        };
        let timing_health = Arc::new(TimingHealth::new());
        let clock = Clock::new()?;
        let (timing_port, timing) = start_timing(local, peer, clock, timing_health.clone())?;
        let control = UdpSocket::bind(SocketAddr::new(local, 0))?;
        control.set_nonblocking(true)?;
        let mac = sender_mac(config);
        let base = plist_body(dict([
            ("deviceID", mac.clone().into()),
            ("macAddress", mac.into()),
            (
                "sessionUUID",
                uuid::Uuid::new_v4().to_string().to_uppercase().into(),
            ),
            ("timingPort", u64::from(timing_port).into()),
            ("timingProtocol", "NTP".into()),
            ("name", "HomePod Cast Rust".into()),
            ("osName", "Windows".into()),
            ("sourceVersion", "690.7.1".into()),
            ("isMultiSelectAirPlay", true.into()),
            ("groupContainsGroupLeader", false.into()),
            ("senderSupportsRelay", false.into()),
            ("statsCollectionEnabled", false.into()),
        ]))?;
        let response = success(
            rtsp.channel.request("SETUP", None, PLIST, &base)?,
            "AirPlay session SETUP",
        )?;
        rtsp.session = Some(response.header("session").unwrap_or("0").to_owned());
        let response = plist_reply(response)?;
        let mut events = Channel::connect(SocketAddr::new(peer, port(&response, "eventPort")?))
            .context("connect AirPlay event channel")?;
        let event_read = derive(
            secret.as_ref(),
            "Events-Salt",
            "Events-Write-Encryption-Key",
        );
        let event_write = derive(secret.as_ref(), "Events-Salt", "Events-Read-Encryption-Key");
        // Audio and event channels have independent nonce counters and must use separate keys.
        let audio_secret = Zeroizing::new(random::<32>()?);
        let audio_key = ChaCha20Poly1305::new((&*audio_secret).into());
        events.secure(&event_write, &event_read);
        let events = Worker::start("airplay-events", move |stop| {
            while !stop.load(Ordering::Relaxed) {
                events.respond_to_event(Duration::from_millis(150))?;
            }
            Ok(())
        })?;
        ensure!(!stop.load(Ordering::Relaxed), "connection cancelled");
        let setup = dict([
            ("audioFormat", 0x800_u64.into()),
            ("audioMode", "default".into()),
            (
                "controlPort",
                u64::from(control.local_addr()?.port()).into(),
            ),
            ("ct", 1_u64.into()),
            ("isMedia", true.into()),
            ("latencyMax", (u64::from(RATE) * 2).into()),
            ("latencyMin", u64::from(DECLARED_FRAMES).into()),
            ("shk", Value::Data(audio_secret.to_vec())),
            ("spf", (FRAMES as u64).into()),
            ("sr", u64::from(RATE).into()),
            ("type", 96_u64.into()),
            ("supportsDynamicStreamID", false.into()),
            ("streamConnectionID", u64::from(session_id).into()),
        ]);
        let body = plist_body(dict([(
            "streams",
            Value::Array(vec![Value::Dictionary(setup)]),
        )]))?;
        let response = success(
            rtsp.channel.request("SETUP", None, PLIST, &body)?,
            "AirPlay audio SETUP",
        )?;
        if let Some(session) = response.header("session") {
            rtsp.session = Some(session.to_owned());
        }
        let response = plist_reply(response)?;
        let stream = response
            .get("streams")
            .and_then(Value::as_array)
            .and_then(|streams| streams.first())
            .and_then(Value::as_dictionary)
            .context("receiver returned no realtime audio stream")?;
        let render_hint = stream
            .get("arrivalToRenderLatencyMs")
            .and_then(|value| {
                value
                    .as_unsigned_integer()
                    .and_then(|delay| u32::try_from(delay).ok())
                    .or_else(|| {
                        value
                            .as_real()
                            .filter(|delay| (0.0..=500.0).contains(delay))
                            .map(|delay| delay.round() as u32)
                    })
            })
            .filter(|delay| *delay <= 500);
        let render_ms = render_hint.unwrap_or(DEFAULT_RENDER_MS);
        control.connect(SocketAddr::new(peer, port(stream, "controlPort")?))?;
        let audio = UdpSocket::bind(SocketAddr::new(local, 0))?;
        audio.connect(SocketAddr::new(peer, port(stream, "dataPort")?))?;
        audio.set_nonblocking(true)?;

        let mut rtp = Rtp::new(audio_key, session_id)?;
        ensure!(!stop.load(Ordering::Relaxed), "connection cancelled");
        success(
            rtsp.channel.request("RECORD", None, &[], &[])?,
            "AirPlay RECORD",
        )?;
        let session = rtsp.session.as_deref().unwrap_or("0");
        let info = format!("seq={};rtptime={DECLARED_FRAMES}", rtp.sequence);
        success(
            rtsp.channel.request(
                "FLUSH",
                None,
                &[
                    ("Range", "npt=0-"),
                    ("Session", session),
                    ("RTP-Info", &info),
                ],
                &[],
            )?,
            "AirPlay FLUSH",
        )?;
        rtp.first = true;
        let (control_tx, control_rx) = mpsc::sync_channel::<ControlCommand>(4);
        let feedback_timing = timing_health.clone();
        let feedback = Worker::start("airplay-feedback", move |stop| {
            let mut next_feedback = Instant::now();
            let mut pending: Option<(String, Instant, bool)> = None;
            while !stop.load(Ordering::Relaxed) {
                while let Ok(command) = control_rx.try_recv() {
                    match command {
                        ControlCommand::Flush {
                            seq,
                            rtptime,
                            reply,
                        } => {
                            if let Some((pending_cseq, _, _)) = pending.as_ref() {
                                // Never issue FLUSH while an earlier CSeq reply is still unread.
                                match rtsp
                                    .channel
                                    .receive_rtsp_reply(pending_cseq, Duration::from_millis(500))
                                {
                                    Ok(Some(response)) => {
                                        let status = response.status()?;
                                        ensure!(
                                            status < 400 || matches!(status, 404 | 405 | 501),
                                            "AirPlay feedback status {status}"
                                        );
                                        pending = None;
                                    }
                                    Ok(None) => {
                                        rtsp.mark_desynced();
                                        let _ = reply.send(Err(anyhow!(
                                            "RTSP feedback pending during FLUSH; fresh session required"
                                        )));
                                        bail!(
                                            "RTSP feedback pending during FLUSH; fresh session required"
                                        );
                                    }
                                    Err(error) => {
                                        rtsp.mark_desynced();
                                        let _ = reply.send(Err(anyhow!("{error:#}")));
                                        return Err(error);
                                    }
                                }
                            }
                            let session = rtsp.session.as_deref().unwrap_or("0").to_owned();
                            let info = format!("seq={seq};rtptime={rtptime}");
                            let outcome = rtsp
                                .channel
                                .request_with_timeout(
                                    "FLUSH",
                                    None,
                                    &[
                                        ("Range", "npt=0-"),
                                        ("Session", &session),
                                        ("RTP-Info", &info),
                                    ],
                                    &[],
                                    FLUSH_TIMEOUT,
                                )
                                .and_then(|response| success(response, "AirPlay FLUSH"))
                                .map(|_| ());
                            if outcome.is_err() {
                                rtsp.mark_desynced();
                            }
                            let _ = reply.send(outcome);
                        }
                    }
                }
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if let Some((pending_cseq, sent_at, warned)) = pending.as_mut() {
                    match rtsp
                        .channel
                        .receive_rtsp_reply(pending_cseq, FEEDBACK_SLICE)?
                    {
                        Some(response) => {
                            let status = response.status()?;
                            ensure!(
                                status < 400 || matches!(status, 404 | 405 | 501),
                                "AirPlay feedback status {status}"
                            );
                            if *warned {
                                rtsp.log.write(format!(
                                    "AirPlay delayed feedback CSeq={pending_cseq} recovered after {} ms",
                                    sent_at.elapsed().as_millis()
                                ));
                            }
                            pending = None;
                            next_feedback = Instant::now() + FEEDBACK;
                        }
                        None => {
                            let now = Instant::now();
                            let waited = now.saturating_duration_since(*sent_at);
                            let timing_stale =
                                feedback_timing.is_stale(now, clock, TIMING_CORROBORATE_STALE);
                            match evaluate_feedback_wait(waited, *warned, timing_stale) {
                                FeedbackDecision::KeepWaiting => {}
                                FeedbackDecision::WarnAndWait => {
                                    *warned = true;
                                    rtsp.log.write(format!(
                                        "AirPlay feedback CSeq={pending_cseq} delayed ({} ms); awaiting reply while NTP timing is healthy",
                                        waited.as_millis()
                                    ));
                                }
                                FeedbackDecision::AbortCorroborated => {
                                    rtsp.mark_desynced();
                                    bail!(
                                        "AirPlay feedback timeout ({} ms) corroborated by stale NTP timing",
                                        waited.as_millis()
                                    );
                                }
                                FeedbackDecision::AbortTimedOut => {
                                    rtsp.mark_desynced();
                                    bail!(
                                        "AirPlay feedback timed out after {} ms without reply",
                                        waited.as_millis()
                                    );
                                }
                            }
                        }
                    }
                } else if Instant::now() >= next_feedback {
                    let cseq =
                        rtsp.channel
                            .send_rtsp_request("POST", Some("/feedback"), &[], &[])?;
                    pending = Some((cseq, Instant::now(), false));
                } else {
                    thread::park_timeout(Duration::from_millis(50));
                }
            }
            Ok(())
        })?;
        let render_source = if render_hint.is_some() {
            "receiver-reported"
        } else {
            "sender default"
        };
        log.write(format!("AirPlay SETUP, RECORD and FLUSH accepted, NTP, render delay {render_ms} ms ({render_source})"));
        Ok(Self {
            timing,
            events,
            feedback,
            control_tx,
            timing_health,
            control,
            audio,
            clock,
            render_ms,
            rtp,
        })
    }

    fn flush_receiver(&self, seq: u16, rtptime: u32) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.control_tx
            .try_send(ControlCommand::Flush {
                seq,
                rtptime,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("AirPlay control channel busy during FLUSH"))?;
        if let Some(handle) = &self.feedback.handle {
            handle.thread().unpark();
        }
        reply_rx
            .recv_timeout(FLUSH_TIMEOUT + Duration::from_millis(750))
            .context("timed out waiting for AirPlay FLUSH confirmation")?
    }

    fn check(&self) -> Result<()> {
        self.timing.check("AirPlay NTP timing")?;
        self.events.check("AirPlay event channel")?;
        self.feedback.check("AirPlay control channel")
    }
}

#[derive(Clone)]
struct CachedPacket {
    ext_seq: u64,
    sequence: u16,
    encoded_at: Instant,
    first_submitted_at: Option<Instant>,
    last_attempt_at: Instant,
    render_deadline: Instant,
    last_resent: Option<Instant>,
    stale_observed: bool,
    packet: [u8; PACKET_BYTES],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CacheLookup {
    Hit(usize),
    Future,
    Evicted,
}

struct RetransmitCache {
    slots: Box<[Option<CachedPacket>]>,
    next_ext_seq: u64,
    inserted: u64,
}

impl RetransmitCache {
    fn new(initial_sequence: u16) -> Self {
        const { assert!(RETRANSMIT_BACKLOG.is_power_of_two()) };
        Self {
            slots: vec![None; RETRANSMIT_BACKLOG].into_boxed_slice(),
            next_ext_seq: 0x1_0000 + u64::from(initial_sequence),
            inserted: 0,
        }
    }

    fn sync_sequence_anchor(&mut self, sequence: u16) {
        let current_u16 = (self.next_ext_seq & 0xffff) as u16;
        if current_u16 != sequence {
            self.next_ext_seq = (self.next_ext_seq & !0xffff) + u64::from(sequence);
        }
    }

    fn clear_entries(&mut self) {
        for slot in &mut self.slots {
            *slot = None;
        }
    }

    fn insert(
        &mut self,
        sequence: u16,
        encoded_at: Instant,
        render_deadline: Instant,
        packet: [u8; PACKET_BYTES],
    ) -> u64 {
        self.sync_sequence_anchor(sequence);
        let ext_seq = self.next_ext_seq;
        self.next_ext_seq = self.next_ext_seq.wrapping_add(1);
        self.inserted = self.inserted.saturating_add(1);
        let index = usize::from(sequence) & (RETRANSMIT_BACKLOG - 1);
        self.slots[index] = Some(CachedPacket {
            ext_seq,
            sequence,
            encoded_at,
            first_submitted_at: None,
            last_attempt_at: encoded_at,
            render_deadline,
            last_resent: None,
            stale_observed: false,
            packet,
        });
        ext_seq
    }

    fn record_attempt(
        &mut self,
        sequence: u16,
        ext_seq: u64,
        attempt_at: Instant,
        submitted: bool,
    ) {
        let index = usize::from(sequence) & (RETRANSMIT_BACKLOG - 1);
        if let Some(entry) = self.slots[index].as_mut()
            && entry.ext_seq == ext_seq
        {
            entry.last_attempt_at = attempt_at;
            if submitted {
                entry.first_submitted_at.get_or_insert(attempt_at);
            }
        }
    }

    fn lookup(&self, sequence: u16) -> CacheLookup {
        if self.inserted == 0 {
            return CacheLookup::Future;
        }
        let latest_ext = self.next_ext_seq - 1;
        let latest_seq = (latest_ext & 0xffff) as u16;
        let diff = sequence.wrapping_sub(latest_seq) as i16;
        if diff > 0 {
            return CacheLookup::Future;
        }
        let age_packets = (-i32::from(diff)) as u64;
        if age_packets >= self.inserted || age_packets >= RETRANSMIT_BACKLOG as u64 {
            return CacheLookup::Evicted;
        }
        let target_ext = latest_ext - age_packets;
        let index = usize::from(sequence) & (RETRANSMIT_BACKLOG - 1);
        match &self.slots[index] {
            Some(entry) if entry.ext_seq == target_ext && entry.sequence == sequence => {
                CacheLookup::Hit(index)
            }
            _ => CacheLookup::Evicted,
        }
    }

    #[cfg(test)]
    fn get(&self, sequence: u16) -> Option<&[u8; PACKET_BYTES]> {
        match self.lookup(sequence) {
            CacheLookup::Hit(index) => self.slots[index].as_ref().map(|entry| &entry.packet),
            CacheLookup::Future | CacheLookup::Evicted => None,
        }
    }

    #[cfg(test)]
    fn get_meta(&self, sequence: u16) -> Option<&CachedPacket> {
        match self.lookup(sequence) {
            CacheLookup::Hit(index) => self.slots[index].as_ref(),
            CacheLookup::Future | CacheLookup::Evicted => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SendOutcome {
    Sent,
    WouldBlock,
    Interrupted,
}

trait DatagramSink {
    fn send_datagram(&mut self, bytes: &[u8]) -> Result<SendOutcome>;
}

impl DatagramSink for UdpSocket {
    fn send_datagram(&mut self, bytes: &[u8]) -> Result<SendOutcome> {
        send_udp_datagram(self, bytes)
    }
}

impl DatagramSink for &UdpSocket {
    fn send_datagram(&mut self, bytes: &[u8]) -> Result<SendOutcome> {
        send_udp_datagram(self, bytes)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PrimaryErrorKind {
    WouldBlock,
    Interrupted,
}

#[derive(Clone)]
struct PendingPrimary {
    ext_seq: u64,
    sequence: u16,
    render_deadline: Instant,
    last_attempt_at: Instant,
    attempts: u32,
    nonzero: bool,
    last_error: PrimaryErrorKind,
    packet: [u8; PACKET_BYTES],
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PrimarySendOutcome {
    sent_now: u64,
    delayed_sent: u64,
    nonzero_sent: u64,
    expired: u64,
    evicted: u64,
    unsent_would_block: u64,
    unsent_interrupted: u64,
    unsent_other: u64,
}

impl PrimarySendOutcome {
    fn merge(&mut self, other: Self) {
        self.sent_now += other.sent_now;
        self.delayed_sent += other.delayed_sent;
        self.nonzero_sent += other.nonzero_sent;
        self.expired += other.expired;
        self.evicted += other.evicted;
        self.unsent_would_block += other.unsent_would_block;
        self.unsent_interrupted += other.unsent_interrupted;
        self.unsent_other += other.unsent_other;
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingResend {
    sequence: u16,
    ext_seq: u64,
    render_deadline: Instant,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ResendOutcome {
    requested_raw: u64,
    sent: u64,
    live_demand: u64,
    stale_unique: u64,
    stale_retries: u64,
    udp_unsent: u64,
}

struct Rtp {
    cipher: ChaCha20Poly1305,
    sequence: u16,
    nonce: u64,
    ssrc: u32,
    first: bool,
    backlog: RetransmitCache,
    pending_primary: VecDeque<PendingPrimary>,
    pending_resends: Vec<PendingResend>,
    reply_buf: [u8; PACKET_BYTES + 4],
}

impl Rtp {
    fn new(cipher: ChaCha20Poly1305, ssrc: u32) -> Result<Self> {
        let sequence = u16::from_be_bytes(random()?);
        Ok(Self {
            cipher,
            sequence,
            nonce: 0,
            ssrc,
            first: true,
            backlog: RetransmitCache::new(sequence),
            pending_primary: VecDeque::new(),
            pending_resends: Vec::with_capacity(MAX_PENDING_RESENDS),
            reply_buf: [0; PACKET_BYTES + 4],
        })
    }

    fn encode_into(
        &mut self,
        time: u32,
        pcm: &[u8; PCM_BYTES],
        encoded_at: Instant,
        render_deadline: Instant,
        packet: &mut [u8; PACKET_BYTES],
    ) -> Result<(u16, u64)> {
        let sequence = self.sequence;
        packet[..2].copy_from_slice(&[0x80, if self.first { 0xe0 } else { 0x60 }]);
        packet[2..4].copy_from_slice(&sequence.to_be_bytes());
        packet[4..8].copy_from_slice(&time.to_be_bytes());
        packet[8..12].copy_from_slice(&self.ssrc.to_be_bytes());
        let suffix = self.nonce.to_le_bytes();
        self.nonce = self
            .nonce
            .checked_add(1)
            .context("AirPlay RTP nonce exhausted")?;
        let (header, encrypted) = packet.split_at_mut(12);
        let (payload, tail) = encrypted.split_at_mut(PCM_BYTES);
        payload.copy_from_slice(pcm);
        let tag = self
            .cipher
            .encrypt_in_place_detached((&nonce(suffix)).into(), &header[4..], payload)
            .map_err(|_| anyhow!("AirPlay RTP encryption failed"))?;
        tail[..16].copy_from_slice(&tag);
        tail[16..].copy_from_slice(&suffix);
        let ext_seq = self
            .backlog
            .insert(sequence, encoded_at, render_deadline, *packet);
        self.sequence = sequence.wrapping_add(1);
        self.first = false;
        Ok((sequence, ext_seq))
    }

    #[cfg(test)]
    fn packet(&mut self, time: u32, pcm: &[u8; PCM_BYTES]) -> Result<[u8; PACKET_BYTES]> {
        let now = Instant::now();
        self.packet_at(time, pcm, now, now + Duration::from_millis(430))
    }

    #[cfg(test)]
    fn packet_at(
        &mut self,
        time: u32,
        pcm: &[u8; PCM_BYTES],
        encoded_at: Instant,
        render_deadline: Instant,
    ) -> Result<[u8; PACKET_BYTES]> {
        let mut packet = [0; PACKET_BYTES];
        self.encode_into(time, pcm, encoded_at, render_deadline, &mut packet)?;
        Ok(packet)
    }

    fn account_primary_unsent(
        error_kind: PrimaryErrorKind,
        expired: bool,
        stats: &mut Stats,
        window: &mut Window,
        outcome: &mut PrimarySendOutcome,
    ) {
        window.udp_unsent_packets += 1;
        if expired {
            window.primary_expired += 1;
            stats.primary_expired += 1;
            outcome.expired += 1;
        }
        match error_kind {
            PrimaryErrorKind::WouldBlock => {
                window.primary_unsent_would_block += 1;
                stats.primary_unsent_would_block += 1;
                outcome.unsent_would_block += 1;
            }
            PrimaryErrorKind::Interrupted => {
                window.primary_unsent_interrupted += 1;
                stats.primary_unsent_interrupted += 1;
                outcome.unsent_interrupted += 1;
            }
        }
    }

    fn expire_pending_primary(
        &mut self,
        now: Instant,
        stats: &mut Stats,
        window: &mut Window,
    ) -> PrimarySendOutcome {
        let mut outcome = PrimarySendOutcome::default();
        let mut idx = 0;
        while idx < self.pending_primary.len() {
            if now > self.pending_primary[idx].render_deadline {
                if let Some(entry) = self.pending_primary.remove(idx) {
                    Self::account_primary_unsent(
                        entry.last_error,
                        true,
                        stats,
                        window,
                        &mut outcome,
                    );
                }
            } else {
                idx += 1;
            }
        }
        outcome
    }

    fn enqueue_pending_primary(
        &mut self,
        entry: PendingPrimary,
        now: Instant,
        stats: &mut Stats,
        window: &mut Window,
    ) -> PrimarySendOutcome {
        let mut outcome = self.expire_pending_primary(now, stats, window);
        if now > entry.render_deadline {
            Self::account_primary_unsent(entry.last_error, true, stats, window, &mut outcome);
            return outcome;
        }
        if self.pending_primary.len() >= MAX_PENDING_PRIMARY
            && let Some(evicted) = self.pending_primary.pop_front()
        {
            Self::account_primary_unsent(evicted.last_error, false, stats, window, &mut outcome);
            outcome.evicted += 1;
        }
        self.pending_primary.push_back(entry);
        outcome
    }

    fn drain_pending_primary(
        &mut self,
        sink: &mut impl DatagramSink,
        now: Instant,
        stats: &mut Stats,
        window: &mut Window,
        max_packets: usize,
        time_budget: Duration,
    ) -> Result<PrimarySendOutcome> {
        let wall_start = Instant::now();
        let mut outcome = self.expire_pending_primary(now, stats, window);
        let mut sent_this_poll = 0_usize;
        while sent_this_poll < max_packets && !self.pending_primary.is_empty() {
            if !time_budget.is_zero() && wall_start.elapsed() >= time_budget {
                break;
            }
            if let Some(front) = self.pending_primary.front()
                && now > front.render_deadline
            {
                let expired = self.pending_primary.pop_front().unwrap();
                Self::account_primary_unsent(expired.last_error, true, stats, window, &mut outcome);
                continue;
            }
            let packet = self.pending_primary.front().unwrap().packet;
            match send_with_interrupted_retry(
                sink,
                &packet,
                PRIMARY_INTERRUPTED_MAX_RETRIES,
                PRIMARY_INTERRUPTED_BUDGET,
            ) {
                Ok((SendOutcome::Sent, _attempts)) => {
                    let entry = self.pending_primary.pop_front().unwrap();
                    self.backlog
                        .record_attempt(entry.sequence, entry.ext_seq, now, true);
                    stats.sent += 1;
                    stats.primary_delayed += 1;
                    window.sent_packets += 1;
                    window.primary_delayed += 1;
                    outcome.sent_now += 1;
                    outcome.delayed_sent += 1;
                    if entry.nonzero {
                        stats.nonzero += 1;
                        outcome.nonzero_sent += 1;
                    }
                    sent_this_poll += 1;
                }
                Ok((SendOutcome::WouldBlock, attempts)) => {
                    if let Some(entry) = self.pending_primary.front_mut() {
                        entry.last_attempt_at = now;
                        entry.attempts = entry.attempts.saturating_add(attempts);
                        entry.last_error = PrimaryErrorKind::WouldBlock;
                        self.backlog
                            .record_attempt(entry.sequence, entry.ext_seq, now, false);
                    }
                    break;
                }
                Ok((SendOutcome::Interrupted, attempts)) => {
                    if let Some(entry) = self.pending_primary.front_mut() {
                        entry.last_attempt_at = now;
                        entry.attempts = entry.attempts.saturating_add(attempts);
                        entry.last_error = PrimaryErrorKind::Interrupted;
                        self.backlog
                            .record_attempt(entry.sequence, entry.ext_seq, now, false);
                    }
                    break;
                }
                Err(error) => {
                    if let Some(entry) = self.pending_primary.pop_front() {
                        self.backlog
                            .record_attempt(entry.sequence, entry.ext_seq, now, false);
                        window.udp_unsent_packets += 1;
                        window.primary_unsent_other += 1;
                        stats.primary_unsent_other += 1;
                    }
                    return Err(error);
                }
            }
        }
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_primary(
        &mut self,
        sink: &mut impl DatagramSink,
        sequence: u16,
        ext_seq: u64,
        attempt_at: Instant,
        render_deadline: Instant,
        nonzero: bool,
        packet: &[u8; PACKET_BYTES],
        stats: &mut Stats,
        window: &mut Window,
    ) -> Result<PrimarySendOutcome> {
        stats.primary_attempted += 1;
        window.primary_attempted += 1;
        let mut outcome = PrimarySendOutcome::default();
        if !self.pending_primary.is_empty() {
            let drained = self.drain_pending_primary(
                sink,
                attempt_at,
                stats,
                window,
                MAX_PRIMARY_RETRIES_PER_POLL,
                MAX_PRIMARY_RETRY_TIME_PER_POLL,
            )?;
            outcome.merge(drained);
        }
        if !self.pending_primary.is_empty() {
            // Preserve sequence order while socket remains backpressured.
            let queued = self.enqueue_pending_primary(
                PendingPrimary {
                    ext_seq,
                    sequence,
                    render_deadline,
                    last_attempt_at: attempt_at,
                    attempts: 0,
                    nonzero,
                    last_error: PrimaryErrorKind::WouldBlock,
                    packet: *packet,
                },
                attempt_at,
                stats,
                window,
            );
            outcome.merge(queued);
            return Ok(outcome);
        }
        match send_with_interrupted_retry(
            sink,
            packet,
            PRIMARY_INTERRUPTED_MAX_RETRIES,
            PRIMARY_INTERRUPTED_BUDGET,
        ) {
            Ok((SendOutcome::Sent, attempts)) => {
                self.backlog
                    .record_attempt(sequence, ext_seq, attempt_at, true);
                stats.sent += 1;
                window.sent_packets += 1;
                outcome.sent_now += 1;
                if attempts > 1 {
                    stats.primary_delayed += 1;
                    window.primary_delayed += 1;
                    outcome.delayed_sent += 1;
                }
                if nonzero {
                    stats.nonzero += 1;
                    outcome.nonzero_sent += 1;
                }
                Ok(outcome)
            }
            Ok((SendOutcome::WouldBlock, attempts)) => {
                self.backlog
                    .record_attempt(sequence, ext_seq, attempt_at, false);
                let queued = self.enqueue_pending_primary(
                    PendingPrimary {
                        ext_seq,
                        sequence,
                        render_deadline,
                        last_attempt_at: attempt_at,
                        attempts,
                        nonzero,
                        last_error: PrimaryErrorKind::WouldBlock,
                        packet: *packet,
                    },
                    attempt_at,
                    stats,
                    window,
                );
                outcome.merge(queued);
                Ok(outcome)
            }
            Ok((SendOutcome::Interrupted, attempts)) => {
                self.backlog
                    .record_attempt(sequence, ext_seq, attempt_at, false);
                let queued = self.enqueue_pending_primary(
                    PendingPrimary {
                        ext_seq,
                        sequence,
                        render_deadline,
                        last_attempt_at: attempt_at,
                        attempts,
                        nonzero,
                        last_error: PrimaryErrorKind::Interrupted,
                        packet: *packet,
                    },
                    attempt_at,
                    stats,
                    window,
                );
                outcome.merge(queued);
                Ok(outcome)
            }
            Err(error) => {
                self.backlog
                    .record_attempt(sequence, ext_seq, attempt_at, false);
                window.udp_unsent_packets += 1;
                window.primary_unsent_other += 1;
                stats.primary_unsent_other += 1;
                Err(error)
            }
        }
    }

    fn clear_pending_primary(&mut self, stats: &mut Stats, window: &mut Window) -> u64 {
        let mut cleared = 0_u64;
        let mut ignored = PrimarySendOutcome::default();
        while let Some(entry) = self.pending_primary.pop_front() {
            Self::account_primary_unsent(entry.last_error, false, stats, window, &mut ignored);
            cleared += 1;
        }
        cleared
    }

    fn reset_epoch_preserve_nonce(&mut self) {
        // NEVER reset self.nonce with the same key! Only clear pre-FLUSH retransmit slots and mark next packet.
        self.backlog.clear_entries();
        self.pending_resends.clear();
        self.first = true;
    }

    fn resend(
        &mut self,
        control: &UdpSocket,
        window: &mut Window,
        now_utc_ms: u64,
        now: Instant,
    ) -> Result<ResendOutcome> {
        self.resend_bounded(
            control,
            window,
            now_utc_ms,
            now,
            MAX_RESEND_PACKETS_PER_POLL,
            MAX_RESEND_TIME_PER_POLL,
        )
    }

    fn resend_bounded(
        &mut self,
        control: &UdpSocket,
        window: &mut Window,
        now_utc_ms: u64,
        now: Instant,
        packet_budget: u64,
        time_budget: Duration,
    ) -> Result<ResendOutcome> {
        let mut sink = control;
        self.resend_bounded_with_sink(
            control,
            &mut sink,
            window,
            now_utc_ms,
            now,
            packet_budget,
            time_budget,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn resend_bounded_with_sink(
        &mut self,
        control: &UdpSocket,
        control_sink: &mut impl DatagramSink,
        window: &mut Window,
        now_utc_ms: u64,
        now: Instant,
        packet_budget: u64,
        time_budget: Duration,
    ) -> Result<ResendOutcome> {
        let wall_start = Instant::now();
        let mut request = [0; 256];
        let mut requested_raw = 0_u64;
        for _ in 0..MAX_RESEND_DATAGRAMS_PER_POLL {
            if !time_budget.is_zero() && wall_start.elapsed() >= time_budget {
                break;
            }
            match control.recv(&mut request) {
                Ok(8) if request[0] >> 6 == 2 && request[1] & 0x7f == 0x55 => {
                    let start = u16::from_be_bytes([request[4], request[5]]);
                    let raw_count = u16::from_be_bytes([request[6], request[7]]);
                    if raw_count == 0 {
                        continue;
                    }
                    let count = raw_count.min(MAX_RESEND_RANGE);
                    if raw_count > count {
                        window.resend_clipped += u64::from(raw_count - count);
                    }
                    requested_raw += u64::from(raw_count);
                    window.resend_requests += 1;
                    window.resend_requested_packets += u64::from(raw_count);
                    window.first_resend_ms.get_or_insert(now_utc_ms);
                    for offset in 0..count {
                        if offset != 0
                            && offset.is_multiple_of(32)
                            && !time_budget.is_zero()
                            && wall_start.elapsed() >= time_budget
                        {
                            window.resend_clipped += u64::from(count - offset);
                            break;
                        }
                        let seq = start.wrapping_add(offset);
                        match self.backlog.lookup(seq) {
                            CacheLookup::Future => {
                                window.resend_future += 1;
                                window.resend_unavailable += 1;
                            }
                            CacheLookup::Evicted => {
                                window.resend_evicted += 1;
                                window.resend_unavailable += 1;
                            }
                            CacheLookup::Hit(slot_idx) => {
                                let Some(entry) = self.backlog.slots[slot_idx].as_ref() else {
                                    window.resend_evicted += 1;
                                    window.resend_unavailable += 1;
                                    continue;
                                };
                                let recently_sent = entry.last_resent.is_some_and(|at| {
                                    now.saturating_duration_since(at) < RESEND_COALESCE_WINDOW
                                });
                                let already_queued = self
                                    .pending_resends
                                    .iter()
                                    .any(|item| item.ext_seq == entry.ext_seq);
                                if recently_sent || already_queued {
                                    window.resend_duplicates += 1;
                                    continue;
                                }
                                if self.pending_resends.len() >= MAX_PENDING_RESENDS {
                                    // Evict stale before live; among stale evict oldest, among live evict furthest deadline.
                                    if let Some((drop_idx, _)) =
                                        self.pending_resends.iter().enumerate().min_by(
                                            |(_, a), (_, b)| {
                                                let a_live = a.render_deadline >= now;
                                                let b_live = b.render_deadline >= now;
                                                match (a_live, b_live) {
                                                    (false, true) => std::cmp::Ordering::Less,
                                                    (true, false) => std::cmp::Ordering::Greater,
                                                    (false, false) => {
                                                        a.render_deadline.cmp(&b.render_deadline)
                                                    }
                                                    (true, true) => {
                                                        b.render_deadline.cmp(&a.render_deadline)
                                                    }
                                                }
                                            },
                                        )
                                    {
                                        self.pending_resends.swap_remove(drop_idx);
                                        window.resend_clipped += 1;
                                    }
                                }
                                self.pending_resends.push(PendingResend {
                                    sequence: seq,
                                    ext_seq: entry.ext_seq,
                                    render_deadline: entry.render_deadline,
                                });
                            }
                        }
                    }
                }
                Ok(_) => (),
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::WouldBlock | ErrorKind::ConnectionReset
                    ) =>
                {
                    break;
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(err).context("receive AirPlay retransmission requests"),
            }
        }

        if self.pending_resends.is_empty() {
            return Ok(ResendOutcome {
                requested_raw,
                ..ResendOutcome::default()
            });
        }

        // Prioritize live deadlines (earliest positive deadline first) ahead of already-stale packets.
        // We sort so pop() yields the highest-priority item in O(1).
        self.pending_resends.sort_by(|a, b| {
            let a_live = a.render_deadline >= now;
            let b_live = b.render_deadline >= now;
            match (a_live, b_live) {
                (true, false) => std::cmp::Ordering::Greater, // live pops first
                (false, true) => std::cmp::Ordering::Less,
                (true, true) => b.render_deadline.cmp(&a.render_deadline), // earliest live pops first
                (false, false) => a.render_deadline.cmp(&b.render_deadline), // least stale pops first
            }
        });

        let defer_stale = !self.pending_primary.is_empty();
        let mut sent = 0_u64;
        let mut live_demand = 0_u64;
        let mut stale_unique = 0_u64;
        let mut stale_retries = 0_u64;
        let mut udp_unsent = 0_u64;
        while sent < packet_budget {
            if !time_budget.is_zero() && wall_start.elapsed() >= time_budget {
                break;
            }
            let Some(item) = self.pending_resends.pop() else {
                break;
            };
            let slot_idx = usize::from(item.sequence) & (RETRANSMIT_BACKLOG - 1);
            let Some(entry) = self.backlog.slots[slot_idx].as_mut() else {
                window.resend_evicted += 1;
                window.resend_unavailable += 1;
                continue;
            };
            if entry.ext_seq != item.ext_seq {
                window.resend_evicted += 1;
                window.resend_unavailable += 1;
                continue;
            }
            let is_live = entry.render_deadline >= now;
            if !is_live && defer_stale {
                // Viable primary packets are waiting for socket capacity: yield stale replies.
                self.pending_resends.push(item);
                break;
            }
            let age_us = now
                .saturating_duration_since(entry.encoded_at)
                .as_micros()
                .min(u128::from(u32::MAX)) as u32;
            window.resend_max_age_us = window.resend_max_age_us.max(age_us);
            let slack_ms = if is_live {
                entry
                    .render_deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .min(i32::MAX as u128) as i32
            } else {
                let late_ms = now
                    .saturating_duration_since(entry.render_deadline)
                    .as_millis()
                    .min(i32::MAX as u128) as i32;
                -late_ms
            };
            window.record_resend_slack(slack_ms);
            if is_live {
                live_demand += 1;
            } else {
                if !entry.stale_observed {
                    entry.stale_observed = true;
                    window.resend_stale_unique += 1;
                    stale_unique += 1;
                } else {
                    window.resend_stale_retries += 1;
                    stale_retries += 1;
                }
                window.resend_stale += 1;
            }
            // Measure before suppressing late replies: preserve original D6 + ciphertext verbatim.
            self.reply_buf[..2].copy_from_slice(&[0x80, 0xd6]);
            self.reply_buf[2..4].copy_from_slice(&item.sequence.to_be_bytes());
            self.reply_buf[4..].copy_from_slice(&entry.packet);
            match send_with_interrupted_retry(
                control_sink,
                &self.reply_buf,
                PRIMARY_INTERRUPTED_MAX_RETRIES,
                PRIMARY_INTERRUPTED_BUDGET,
            ) {
                Ok((SendOutcome::Sent, _)) => {
                    sent += 1;
                    window.resend_sent += 1;
                    entry.last_resent = Some(now);
                }
                Ok((SendOutcome::WouldBlock | SendOutcome::Interrupted, _)) => {
                    window.resend_udp_unsent += 1;
                    udp_unsent += 1;
                    // Re-queue if UDP buffer was transiently full and stop this poll.
                    self.pending_resends.push(item);
                    break;
                }
                Err(error) => {
                    window.resend_udp_unsent += 1;
                    return Err(error);
                }
            }
        }
        window.resend_deferred += self.pending_resends.len() as u64;
        Ok(ResendOutcome {
            requested_raw,
            sent,
            live_demand,
            stale_unique,
            stale_retries,
            udp_unsent,
        })
    }
}

fn send_udp_datagram(socket: &UdpSocket, bytes: &[u8]) -> Result<SendOutcome> {
    match socket.send(bytes) {
        Ok(sent) => {
            ensure!(sent == bytes.len(), "partial AirPlay UDP datagram");
            Ok(SendOutcome::Sent)
        }
        Err(err) if err.kind() == ErrorKind::WouldBlock => Ok(SendOutcome::WouldBlock),
        Err(err) if err.kind() == ErrorKind::Interrupted => Ok(SendOutcome::Interrupted),
        Err(err) => Err(err).context("send AirPlay UDP datagram"),
    }
}

fn send_with_interrupted_retry(
    sink: &mut impl DatagramSink,
    bytes: &[u8],
    max_retries: usize,
    budget: Duration,
) -> Result<(SendOutcome, u32)> {
    let start = Instant::now();
    let mut attempts = 0_u32;
    loop {
        attempts = attempts.saturating_add(1);
        match sink.send_datagram(bytes)? {
            SendOutcome::Sent => return Ok((SendOutcome::Sent, attempts)),
            SendOutcome::WouldBlock => return Ok((SendOutcome::WouldBlock, attempts)),
            SendOutcome::Interrupted => {
                if (attempts as usize) <= max_retries && start.elapsed() < budget {
                    continue;
                }
                return Ok((SendOutcome::Interrupted, attempts));
            }
        }
    }
}

fn send_datagram(socket: &UdpSocket, bytes: &[u8]) -> Result<bool> {
    let mut sink = socket;
    Ok(matches!(
        send_with_interrupted_retry(
            &mut sink,
            bytes,
            PRIMARY_INTERRUPTED_MAX_RETRIES,
            PRIMARY_INTERRUPTED_BUDGET,
        )?,
        (SendOutcome::Sent, _)
    ))
}

fn wait_udp_writable(socket: &UdpSocket, timeout: Duration) {
    use windows_sys::Win32::Networking::WinSock::{POLLWRNORM, WSAPOLLFD, WSAPoll};
    let timeout_ms = timeout.as_millis().clamp(1, i32::MAX as u128) as i32;
    let mut fds = [WSAPOLLFD {
        fd: socket.as_raw_socket() as usize,
        events: POLLWRNORM,
        revents: 0,
    }];
    let ready = unsafe { WSAPoll(fds.as_mut_ptr(), 1, timeout_ms) };
    if ready < 0 {
        thread::sleep(timeout.min(Duration::from_millis(1)));
    }
}

fn sync_packet(first: bool, due: u32, ntp: u64) -> [u8; 20] {
    let mut packet = [0; 20];
    packet[..4].copy_from_slice(&[if first { 0x90 } else { 0x80 }, 0xd4, 0, 7]);
    packet[4..8].copy_from_slice(&due.to_be_bytes());
    packet[8..16].copy_from_slice(&ntp.to_be_bytes());
    packet[16..].copy_from_slice(&due.wrapping_add(DECLARED_FRAMES).to_be_bytes());
    packet
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StallAction {
    OnTime,
    CatchUpBounded,
    Reanchor,
}

fn classify_stall(
    behind_frames: u64,
    usable_render_slack_frames: u64,
    _retained_pcm_frames: Option<u64>,
) -> StallAction {
    // Up to one packet (352 frames / ~7.98 ms) is normal scheduled wake latency, not a stall.
    if behind_frames <= FRAMES as u64 {
        return StallAction::OnTime;
    }
    // Separate capture starvation from transport timeline loss:
    // an empty capture queue is padded by the framer without destroying the RTP epoch via FLUSH.
    // Re-anchor only when the sender's transport timeline has exceeded usable render slack.
    if behind_frames <= usable_render_slack_frames {
        StallAction::CatchUpBounded
    } else {
        StallAction::Reanchor
    }
}

pub(crate) fn duration_to_frames(duration: Duration) -> u64 {
    (duration.as_nanos() * u128::from(RATE) / 1_000_000_000) as u64
}

fn compute_reanchor_frame(
    elapsed: Duration,
    current_frame: u64,
    lag_frames: u64,
    capture_available_frames: Option<usize>,
    expected_flush_duration: Duration,
) -> u64 {
    let due_frames = duration_to_frames(elapsed).saturating_sub(lag_frames);
    let flush_lead = expected_flush_duration.clamp(REANCHOR_BASE_LEAD, REANCHOR_MAX_LEAD);
    let prefill_frames = capture_available_frames.map_or(0, |avail| {
        crate::capture::TARGET.saturating_sub(avail) as u64
    });
    let lead_frames = duration_to_frames(flush_lead).saturating_add(prefill_frames);
    let raw_target = due_frames.saturating_add(lead_frames);
    let step = FRAMES as u64;
    let aligned = raw_target.div_ceil(step) * step;
    aligned.max(current_frame)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReanchorDecision {
    Allow,
    SuppressStabilizing,
    EscalateReconnect,
}

struct ReanchorGuard {
    recent: VecDeque<Instant>,
    last_reanchor_at: Option<Instant>,
    packets_since_reanchor: u64,
    last_flush_duration: Duration,
}

impl Default for ReanchorGuard {
    fn default() -> Self {
        Self {
            recent: VecDeque::new(),
            last_reanchor_at: None,
            packets_since_reanchor: 0,
            last_flush_duration: REANCHOR_BASE_LEAD,
        }
    }
}

impl ReanchorGuard {
    fn on_packet_sent(&mut self) {
        if self.last_reanchor_at.is_some() {
            self.packets_since_reanchor = self.packets_since_reanchor.saturating_add(1);
        }
    }

    fn expected_flush_duration(&self) -> Duration {
        self.last_flush_duration
            .saturating_add(Duration::from_millis(25))
            .clamp(REANCHOR_BASE_LEAD, REANCHOR_MAX_LEAD)
    }

    fn evaluate(&mut self, now: Instant) -> ReanchorDecision {
        while self
            .recent
            .front()
            .is_some_and(|&at| now.saturating_duration_since(at) > REANCHOR_ESCALATION_WINDOW)
        {
            self.recent.pop_front();
        }
        if let Some(last) = self.last_reanchor_at {
            let since = now.saturating_duration_since(last);
            if since < REANCHOR_MIN_INTERVAL
                || (self.packets_since_reanchor < REANCHOR_STABLE_PACKETS
                    && since < REANCHOR_MIN_INTERVAL * 2)
            {
                return ReanchorDecision::SuppressStabilizing;
            }
        }
        if self.recent.len() >= REANCHOR_MAX_IN_WINDOW {
            return ReanchorDecision::EscalateReconnect;
        }
        ReanchorDecision::Allow
    }

    fn record_reanchor(&mut self, completed_at: Instant, flush_duration: Duration) {
        self.recent.push_back(completed_at);
        self.last_reanchor_at = Some(completed_at);
        self.packets_since_reanchor = 0;
        self.last_flush_duration = flush_duration;
    }
}

pub(crate) fn frames_to_duration(frames: u64) -> Duration {
    Duration::from_nanos((u128::from(frames) * 1_000_000_000 / u128::from(RATE)) as u64)
}

struct SendBuffer {
    deadline_ms: u32,
    lag_frames: u64,
    target_lag: u64,
    automatic: Option<Adaptive>,
    ping: Option<Ping>,
}

impl SendBuffer {
    fn new(render_ms: u32, ms: u32, automatic: Option<Adaptive>, ping: Option<Ping>) -> Self {
        let deadline_ms = (DECLARED_MS + RENDER_OFFSET_MS).saturating_sub(render_ms);
        let lag_frames = Self::lag_for(deadline_ms, ms);
        Self {
            deadline_ms,
            lag_frames,
            target_lag: lag_frames,
            automatic,
            ping,
        }
    }

    fn max_buffer_ms(render_ms: u32) -> u32 {
        let deadline_ms = (DECLARED_MS + RENDER_OFFSET_MS).saturating_sub(render_ms);
        (*BUFFER_MS.end()).min(deadline_ms)
    }

    fn lag_for(deadline_ms: u32, ms: u32) -> u64 {
        u64::from(deadline_ms.saturating_sub(ms)) * u64::from(RATE) / 1_000
    }

    fn buffer_ms(&self, lag_frames: u64) -> u32 {
        self.deadline_ms - ((lag_frames * 1_000 + u64::from(RATE) / 2) / u64::from(RATE)) as u32
    }

    fn actual_ms(&self) -> u32 {
        self.buffer_ms(self.lag_frames)
    }

    fn usable_render_slack_frames(&self) -> u64 {
        let deadline_frames = u64::from(self.deadline_ms) * u64::from(RATE) / 1_000;
        deadline_frames
            .saturating_sub(self.lag_frames)
            .saturating_sub(MIN_RENDER_SLACK_MARGIN_FRAMES)
    }

    fn render_deadline(&self, origin: Instant, frame: u64) -> Instant {
        origin + frames_to_duration(frame) + Duration::from_millis(u64::from(self.deadline_ms))
    }

    fn is_saturated(&self) -> bool {
        self.automatic.as_ref().is_some_and(Adaptive::is_saturated)
    }

    fn probes_missing(&self) -> bool {
        self.automatic
            .as_ref()
            .is_some_and(Adaptive::probes_missing)
    }

    fn converge_eta_ms(&self) -> u32 {
        if self.lag_frames == self.target_lag {
            return 0;
        }
        let diff_frames = self.lag_frames.abs_diff(self.target_lag);
        let packets = if self.lag_frames > self.target_lag {
            let step = if diff_frames > GROW_FAST_THRESHOLD_FRAMES {
                GROW_STEP_FAST_FRAMES
            } else {
                GROW_STEP_FRAMES
            };
            diff_frames.div_ceil(step)
        } else {
            diff_frames
        };
        let ms = (u128::from(packets) * u128::from(FRAMES as u64) * 1_000) / u128::from(RATE);
        ms.min(u128::from(u32::MAX)) as u32
    }

    fn update(&mut self, now: Instant, late: Duration, window: &mut Window) -> Option<u32> {
        let automatic = self.automatic.as_mut()?;
        if let Some(ping) = &self.ping {
            for (at, sample) in ping.samples.try_iter() {
                automatic.probe(at, sample);
                match sample {
                    ProbeSample::Real(ms) => window.rtt(ms),
                    ProbeSample::Timeout(_) => window.rtt_timeout(),
                }
            }
        }
        let ms = automatic.update(now, late);
        let target_lag = Self::lag_for(self.deadline_ms, ms);
        let changed = target_lag != self.target_lag;
        self.target_lag = target_lag;
        window.buffer_saturated = automatic.is_saturated();
        window.rtt_probes_missing = automatic.probes_missing();
        window.buffer_converge_eta_ms = self.converge_eta_ms();
        changed.then_some(self.deadline_ms.min(ms))
    }

    fn sample_at(&self, frame: u64) -> Duration {
        self.sample_at_with_delta(frame, 0)
    }

    fn next_lag_delta(&self, available_frames: Option<usize>) -> i32 {
        if self.lag_frames < self.target_lag {
            1
        } else if self.lag_frames > self.target_lag {
            if available_frames.is_some_and(|available| available < GROW_FLOOR) {
                return 0;
            }
            let diff = self.lag_frames - self.target_lag;
            let max_step = if diff > GROW_FAST_THRESHOLD_FRAMES
                && available_frames.is_none_or(|available| available >= GROW_FLOOR + 2)
            {
                GROW_STEP_FAST_FRAMES
            } else {
                GROW_STEP_FRAMES
            };
            let step = diff.min(max_step);
            -(step as i32)
        } else {
            0
        }
    }

    fn sample_at_with_delta(&self, frame: u64, lag_delta: i32) -> Duration {
        let lag = self.lag_frames.saturating_add_signed(i64::from(lag_delta));
        Duration::from_nanos(
            ((u128::from(frame) + u128::from(lag)) * 1_000_000_000 / u128::from(RATE)) as u64,
        )
    }

    fn apply_lag_delta(&mut self, lag_delta: i32) {
        self.lag_frames = self.lag_frames.saturating_add_signed(i64::from(lag_delta));
    }
}

#[derive(Clone, Copy)]
pub enum Source {
    Loopback,
    QuietTone,
}

impl Source {
    pub fn diagnostic_mode(self, config: &Config) -> Mode {
        match (self, config.stream_mode, config.buffer_mode) {
            (Self::QuietTone, _, _) => Mode::Tone,
            (Self::Loopback, StreamMode::Buffered, _) => Mode::Buffered,
            (Self::Loopback, StreamMode::Realtime, BufferMode::Auto) => Mode::Auto,
            (Self::Loopback, StreamMode::Realtime, BufferMode::Manual) => Mode::Manual,
        }
    }
}

pub enum StreamEvent {
    Ready(u32),
    Buffer(u32),
}

#[derive(Debug, Default)]
pub struct Stats {
    pub primary_attempted: u64,
    pub sent: u64,
    pub primary_delayed: u64,
    pub primary_unsent_would_block: u64,
    pub primary_unsent_interrupted: u64,
    pub primary_unsent_other: u64,
    pub primary_expired: u64,
    pub nonzero: u64,
    pub timing: u64,
    pub sync: u64,
    pub(crate) missed: u64,
    pub(crate) reanchors: u64,
    requested: u64,
    resent: u64,
    resend_stale_unique: u64,
    resend_stale_retries: u64,
    resend_udp_unsent: u64,
    pub(crate) padding: u64,
    pub(crate) idle_padding: u64,
    pub(crate) startup_padding: u64,
    pub(crate) fades: u64,
}

impl Stats {
    fn record_resend(&mut self, outcome: ResendOutcome) {
        self.requested += outcome.requested_raw;
        self.resent += outcome.sent;
        self.resend_stale_unique += outcome.stale_unique;
        self.resend_stale_retries += outcome.stale_retries;
        self.resend_udp_unsent += outcome.udp_unsent;
    }

    #[cfg(test)]
    fn primary_unsent_total(&self) -> u64 {
        self.primary_unsent_would_block
            + self.primary_unsent_interrupted
            + self.primary_unsent_other
    }
}

#[derive(Clone, Copy)]
pub struct Runtime<'a> {
    pub stop: &'a AtomicBool,
    pub log: &'a Log,
    pub trace: &'a Trace,
}

#[derive(Debug)]
pub(crate) struct CaptureInterrupted;

impl std::fmt::Display for CaptureInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("loopback capture interrupted")
    }
}

pub fn run(
    device: &Device,
    config: &Config,
    credentials: Option<&Credentials>,
    source: Source,
    runtime: Runtime<'_>,
    status: impl FnMut(StreamEvent),
) -> Result<Stats> {
    run_inner(device, config, credentials, source, runtime, None, status)
}

#[cfg(test)]
pub(crate) fn run_with_ptp_ports(
    device: &Device,
    config: &Config,
    credentials: Option<&Credentials>,
    source: Source,
    runtime: Runtime<'_>,
    ptp_ports: crate::ptp::PtpPorts,
    status: impl FnMut(StreamEvent),
) -> Result<Stats> {
    run_inner(
        device,
        config,
        credentials,
        source,
        runtime,
        Some(ptp_ports),
        status,
    )
}

fn run_inner(
    device: &Device,
    config: &Config,
    credentials: Option<&Credentials>,
    source: Source,
    runtime: Runtime<'_>,
    ptp_ports: Option<crate::ptp::PtpPorts>,
    status: impl FnMut(StreamEvent),
) -> Result<Stats> {
    let capture = if matches!(source, Source::Loopback) {
        Some(
            Capture::start_with_stop(runtime.log, runtime.stop).inspect_err(|_| {
                runtime.trace.event(Phase::CaptureStartFailed, None);
            })?,
        )
    } else {
        None
    };
    match config.stream_mode {
        StreamMode::Realtime => run_session(
            device,
            config,
            credentials,
            source,
            runtime,
            capture.as_ref(),
            status,
        ),
        StreamMode::Buffered => match ptp_ports {
            Some(ports) => crate::buffered_stream::run_buffered_with_ports(
                device,
                config,
                credentials,
                source,
                runtime,
                capture.as_ref(),
                ports,
                status,
            ),
            None => crate::buffered_stream::run_buffered(
                device,
                config,
                credentials,
                source,
                runtime,
                capture.as_ref(),
                status,
            ),
        },
    }
}

fn run_session(
    device: &Device,
    config: &Config,
    credentials: Option<&Credentials>,
    source: Source,
    runtime: Runtime<'_>,
    capture: Option<&Capture>,
    status: impl FnMut(StreamEvent),
) -> Result<Stats> {
    let Runtime { stop, log, trace } = runtime;
    let mut receiver = Receiver::connect(device, config, credentials, source, log, stop)
        .inspect_err(|_| trace.event(Phase::SetupFailed, None))?;
    let auto = matches!(source, Source::Loopback) && config.buffer_mode == BufferMode::Auto;
    let max_auto_ms = SendBuffer::max_buffer_ms(receiver.render_ms);
    let ms = match source {
        Source::Loopback if auto => {
            let remembered = crate::adaptive::recall_target_hint(&device.id, Instant::now());
            remembered
                .map_or(DEFAULT_BUFFER_MS, |hint| hint.max(DEFAULT_BUFFER_MS))
                .min(max_auto_ms)
        }
        Source::Loopback => config.buffer_ms,
        Source::QuietTone => QUIET_BUFFER_MS,
    };
    let ping = match device.address.ip() {
        IpAddr::V4(ip) if auto => match Ping::start(ip) {
            Ok(ping) => Some(ping),
            Err(error) => {
                log.write(format!("ICMP sampling unavailable: {error}"));
                None
            }
        },
        _ => None,
    };
    let adaptive = auto.then(|| Adaptive::with_bounds(ms, max_auto_ms));
    let mut buffer = SendBuffer::new(receiver.render_ms, ms, adaptive, ping);
    if let Some(capture) = capture {
        capture.prepare_for_stream();
    }
    let mut statistics = Stats::default();
    let mut metrics = Metrics::new(capture, &buffer);
    trace.event(Phase::Streaming, None);
    let result = receiver.pump(
        &mut buffer,
        capture,
        runtime,
        &mut statistics,
        &mut metrics,
        status,
    );
    if auto {
        let learned = buffer
            .actual_ms()
            .max(buffer.buffer_ms(buffer.target_lag))
            .clamp(DEFAULT_BUFFER_MS, max_auto_ms);
        crate::adaptive::record_target_hint(&device.id, learned, Instant::now());
    }
    metrics.flush(Instant::now(), capture, trace);
    let phase = match &result {
        _ if stop.load(Ordering::Relaxed) => Phase::Stopped,
        Ok(()) => Phase::Completed,
        Err(error) if error.is::<CaptureInterrupted>() => Phase::CaptureDisconnected,
        Err(_) => Phase::TransportDisconnected,
    };
    trace.event(phase, None);
    statistics.timing = receiver.timing_health.count();
    log.write(format!(
        "AirPlay transport: {statistics:?}, capture={:?}",
        capture.map(Capture::detailed_counters)
    ));
    // Stop feedback and tear down this RTSP session while its event and timing channels still exist.
    receiver.feedback.request_stop();
    let _ = receiver
        .feedback
        .join_bounded(TEARDOWN_TIMEOUT + Duration::from_millis(500));
    receiver.events.request_stop();
    receiver.timing.request_stop();
    result.map(|()| statistics)
}

struct Metrics {
    start: Instant,
    last_capture: CaptureCounters,
    window: Window,
}

impl Metrics {
    fn new(capture: Option<&Capture>, buffer: &SendBuffer) -> Self {
        Self {
            start: Instant::now(),
            last_capture: capture.map(Capture::detailed_counters).unwrap_or_default(),
            window: Window {
                start_ms: diagnostics::utc_ms(),
                buffer_actual_ms: buffer.actual_ms(),
                buffer_target_ms: buffer.buffer_ms(buffer.target_lag),
                buffer_saturated: buffer.is_saturated(),
                buffer_converge_eta_ms: buffer.converge_eta_ms(),
                rtt_probes_missing: buffer.probes_missing(),
                ..Window::default()
            },
        }
    }

    fn at(&self, now: Instant) -> u64 {
        self.window.start_ms + (now - self.start).as_millis() as u64
    }

    fn flush(&mut self, now: Instant, capture: Option<&Capture>, trace: &Trace) {
        if !trace.enabled() {
            return;
        }
        let current = capture.map(Capture::detailed_counters).unwrap_or_default();
        self.window.duration_ms = (now - self.start).as_millis() as u64;
        self.window.capture_frames = current.captured.saturating_sub(self.last_capture.captured);
        self.window.queue_dropped_frames =
            current.dropped.saturating_sub(self.last_capture.dropped);
        self.window.capture_discontinuities = current
            .discontinuities
            .saturating_sub(self.last_capture.discontinuities);
        self.window.capture_trims = current.trims.saturating_sub(self.last_capture.trims);
        self.window.capture_silent_packets = current
            .silent_packets
            .saturating_sub(self.last_capture.silent_packets);
        self.window.capture_wait_errors = current
            .wait_errors
            .saturating_sub(self.last_capture.wait_errors);
        self.window.capture_stale_clears = current
            .stale_clears
            .saturating_sub(self.last_capture.stale_clears);
        self.window.capture_fades = current.fades.saturating_sub(self.last_capture.fades);
        let next = Window {
            start_ms: diagnostics::utc_ms(),
            buffer_actual_ms: self.window.buffer_actual_ms,
            buffer_target_ms: self.window.buffer_target_ms,
            buffer_saturated: self.window.buffer_saturated,
            buffer_converge_eta_ms: self.window.buffer_converge_eta_ms,
            rtt_probes_missing: self.window.rtt_probes_missing,
            ..Window::default()
        };
        trace.window(std::mem::replace(&mut self.window, next));
        self.start = now;
        self.last_capture = current;
    }

    fn capture_packet(
        &mut self,
        read: FrameRead,
        nonzero: bool,
        startup: bool,
        at: u64,
        stats: &mut Stats,
    ) {
        self.window.lock_max_us = self.window.lock_max_us.max(read.lock_us);
        if read.fade_started {
            stats.fades += 1;
        }
        let Window {
            queue_min_frames,
            queue_max_frames,
            ..
        } = &mut self.window;
        *queue_min_frames =
            Some(queue_min_frames.map_or(read.available, |min| min.min(read.available)));
        *queue_max_frames =
            Some(queue_max_frames.map_or(read.available, |max| max.max(read.available)));
        match (read.padded, read.idle, startup, nonzero) {
            (true, _, true, _) => {
                self.window.startup_padding_packets += 1;
                stats.startup_padding += 1;
            }
            (true, true, false, _) => {
                self.window.idle_padding_packets += 1;
                stats.idle_padding += 1;
            }
            (true, false, false, _) => {
                self.window.padding_packets += 1;
                self.window.first_padding_ms.get_or_insert(at);
                stats.padding += 1;
            }
            (false, _, _, false) => self.window.silent_capture_packets += 1,
            (false, _, _, true) => self.window.nonzero_capture_packets += 1,
        }
    }
}

impl Receiver {
    fn pump(
        &mut self,
        buffer: &mut SendBuffer,
        capture: Option<&Capture>,
        runtime: Runtime<'_>,
        stats: &mut Stats,
        metrics: &mut Metrics,
        mut status: impl FnMut(StreamEvent),
    ) -> Result<()> {
        let Runtime { stop, log, trace } = runtime;
        let _timer = TimerResolution::start();
        let _realtime = RealtimeAudioGuard::pro_audio();
        let mut framer = Framer::default();
        let origin = Instant::now();
        let mut frame = 0_u64;
        let mut next_sync = origin;
        let mut sync_first = true;
        let mut timing_stale_warned = false;
        let mut tone_start = None;
        let mut last_tone_sent: Option<Instant> = None;
        let mut pcm = [0; PCM_BYTES];
        let mut packet_buf = [0; PACKET_BYTES];
        let mut next_report = origin + Duration::from_secs(30);
        let mut next_adjust = origin + Duration::from_secs(1);
        let mut late = Duration::ZERO;
        let mut catchup_burst = 0_usize;
        let mut reanchor_guard = ReanchorGuard::default();
        let automatic = buffer.automatic.is_some();
        let mut shown = buffer.actual_ms();
        let log_started = Instant::now();
        log.write(format!(
            "AirPlay scheduler: declared={DECLARED_MS} ms, network buffer={shown} ms, send lag={:.2} ms, automatic={automatic}, timer_1ms={}, realtime={}",
            buffer.sample_at(0).as_secs_f64() * 1_000.0,
            _timer.active(),
            _realtime.mode_label(),
        ));
        metrics.window.log_max_us = metrics
            .window
            .log_max_us
            .max(log_started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32);
        while !stop.load(Ordering::Relaxed) {
            self.check()?;
            let now = Instant::now();
            if trace.enabled() && now - metrics.start >= diagnostics::WINDOW {
                metrics.flush(now, capture, trace);
            }
            let elapsed = now.duration_since(origin);
            if elapsed > Duration::from_secs(8) && self.timing_health.count() == 0 {
                bail!("receiver accepted RTSP but did not request NTP timing");
            }
            if let Some(silence) = self.timing_health.silence_duration(now, self.clock) {
                if silence >= TIMING_STALE_WARN && !timing_stale_warned {
                    timing_stale_warned = true;
                    let t = Instant::now();
                    log.write(format!(
                        "AirPlay NTP timing stale: no valid probe for {} s",
                        silence.as_secs()
                    ));
                    metrics.window.log_max_us = metrics
                        .window
                        .log_max_us
                        .max(t.elapsed().as_micros().min(u128::from(u32::MAX)) as u32);
                } else if silence < TIMING_STALE_WARN / 2 && timing_stale_warned {
                    timing_stale_warned = false;
                    log.write("AirPlay NTP timing probes resumed");
                }
            }
            if now >= next_sync {
                let due = (elapsed.as_nanos() * u128::from(RATE) / 1_000_000_000) as u32;
                if send_datagram(
                    &self.control,
                    &sync_packet(sync_first, due, self.clock.ntp(now)),
                )? {
                    stats.sync += 1;
                    sync_first = false;
                    next_sync = now + Duration::from_secs(1);
                } else {
                    next_sync = now + Duration::from_millis(5);
                }
            }
            let now = Instant::now();
            let elapsed = now - origin;
            let at = metrics.at(now);
            let pre_adjust_sample_at = buffer.sample_at(frame);
            if automatic {
                late = late.max(elapsed.saturating_sub(pre_adjust_sample_at));
                if now >= next_adjust {
                    if let Some(target) = buffer.update(now, late, &mut metrics.window) {
                        let t = Instant::now();
                        log.write(format!(
                            "AirPlay automatic network buffer target={target} ms (actual={} ms, saturated={}, eta={} ms)",
                            buffer.actual_ms(),
                            buffer.is_saturated(),
                            buffer.converge_eta_ms(),
                        ));
                        metrics.window.log_max_us = metrics
                            .window
                            .log_max_us
                            .max(t.elapsed().as_micros().min(u128::from(u32::MAX)) as u32);
                    }
                    late = Duration::ZERO;
                    next_adjust = now + Duration::from_secs(1);
                    let actual = buffer.actual_ms();
                    if actual != shown {
                        shown = actual;
                        if stats.sent > 0 {
                            status(StreamEvent::Buffer(actual));
                        }
                    }
                    metrics.window.buffer_actual_ms = actual;
                    metrics.window.buffer_target_ms = buffer.buffer_ms(buffer.target_lag);
                    metrics.window.buffer_saturated = buffer.is_saturated();
                    metrics.window.buffer_converge_eta_ms = buffer.converge_eta_ms();
                    metrics.window.rtt_probes_missing = buffer.probes_missing();
                }
            }
            let due_frames = (elapsed.as_nanos() * u128::from(RATE) / 1_000_000_000)
                .saturating_sub(u128::from(buffer.lag_frames));
            let behind_frames = due_frames
                .saturating_sub(u128::from(frame))
                .min(u128::from(u64::MAX)) as u64;
            let retained_pcm = capture.map(|cap| cap.available_frames() as u64);
            let mut stall_action = classify_stall(
                behind_frames,
                buffer.usable_render_slack_frames(),
                retained_pcm,
            );
            if stall_action == StallAction::Reanchor {
                match reanchor_guard.evaluate(now) {
                    ReanchorDecision::Allow => {
                        // Service any pre-stall control NACKs before clearing the old epoch and sending FLUSH.
                        let pre_resend =
                            self.rtp
                                .resend(&self.control, &mut metrics.window, at, now)?;
                        stats.record_resend(pre_resend);
                        let schedule_us = elapsed
                            .saturating_sub(pre_adjust_sample_at)
                            .as_micros()
                            .min(u128::from(u32::MAX))
                            as u32;
                        metrics.window.schedule_max_us =
                            metrics.window.schedule_max_us.max(schedule_us);
                        if schedule_us >= 8_000 {
                            metrics.window.late_packets += 1;
                            metrics.window.first_late_ms.get_or_insert(at);
                        }
                        self.rtp.clear_pending_primary(stats, &mut metrics.window);
                        let post_reprime_avail =
                            capture.map(|cap| cap.reprime_after_gap(&mut framer));
                        self.rtp.reset_epoch_preserve_nonce();
                        // Re-evaluate monotonic time immediately before choosing the post-FLUSH anchor.
                        let pre_flush_now = Instant::now();
                        let expected_flush = reanchor_guard.expected_flush_duration();
                        let next = compute_reanchor_frame(
                            pre_flush_now.duration_since(origin),
                            frame,
                            buffer.lag_frames,
                            post_reprime_avail,
                            expected_flush,
                        );
                        let missed = next.saturating_sub(frame) / FRAMES as u64;
                        if missed > 0 {
                            stats.missed += missed;
                            metrics.window.skipped_packets += missed;
                            frame = next;
                        }
                        stats.reanchors += 1;
                        metrics.window.reanchor_count += 1;
                        let new_rtptime = rtp_timestamp(frame);
                        let flush_start = Instant::now();
                        self.flush_receiver(self.rtp.sequence, new_rtptime)?;
                        let reanchor_now = Instant::now();
                        let flush_duration = reanchor_now.saturating_duration_since(flush_start);
                        let reanchor_elapsed = reanchor_now.duration_since(origin);
                        let due =
                            (reanchor_elapsed.as_nanos() * u128::from(RATE) / 1_000_000_000) as u32;
                        if send_datagram(
                            &self.control,
                            &sync_packet(true, due, self.clock.ntp(reanchor_now)),
                        )? {
                            stats.sync += 1;
                            sync_first = false;
                            next_sync = reanchor_now + Duration::from_secs(1);
                        } else {
                            sync_first = true;
                            next_sync = reanchor_now + Duration::from_millis(5);
                        }
                        let t = Instant::now();
                        log.write(format!(
                            "AirPlay stall re-anchor: skipped={missed} packets, behind={} ms, flush={} ms, lead={} ms, rtptime={new_rtptime}, seq={}",
                            behind_frames * 1_000 / u64::from(RATE),
                            flush_duration.as_millis(),
                            expected_flush.as_millis(),
                            self.rtp.sequence
                        ));
                        let after_log = Instant::now();
                        metrics.window.log_max_us = metrics.window.log_max_us.max(
                            after_log
                                .saturating_duration_since(t)
                                .as_micros()
                                .min(u128::from(u32::MAX)) as u32,
                        );
                        // Record completion AFTER all blocking FLUSH/sync/log work finishes.
                        reanchor_guard.record_reanchor(after_log, flush_duration);
                        catchup_burst = 0;
                        continue;
                    }
                    ReanchorDecision::SuppressStabilizing => {
                        // Hold off back-to-back FLUSH while the prior re-anchor stabilizes.
                        stall_action = StallAction::CatchUpBounded;
                    }
                    ReanchorDecision::EscalateReconnect => {
                        self.rtp.clear_pending_primary(stats, &mut metrics.window);
                        bail!(
                            "AirPlay transport repeatedly lost timeline ({REANCHOR_MAX_IN_WINDOW} re-anchors in {} s); escalating to reconnect",
                            REANCHOR_ESCALATION_WINDOW.as_secs()
                        );
                    }
                }
            }
            let lag_delta = buffer.next_lag_delta(capture.map(Capture::available_frames));
            let sample_at = buffer.sample_at_with_delta(frame, lag_delta);
            if elapsed < sample_at {
                catchup_burst = 0;
                // Prioritize draining viable pending primary datagrams before retransmissions or sleeping.
                if !self.rtp.pending_primary.is_empty() {
                    let retry_now = Instant::now();
                    let was_empty = stats.sent == 0;
                    let mut audio_sink = &self.audio;
                    let drained = self.rtp.drain_pending_primary(
                        &mut audio_sink,
                        retry_now,
                        stats,
                        &mut metrics.window,
                        MAX_PRIMARY_RETRIES_PER_POLL,
                        MAX_PRIMARY_RETRY_TIME_PER_POLL,
                    )?;
                    if was_empty && drained.sent_now > 0 {
                        shown = buffer.actual_ms();
                        status(StreamEvent::Ready(shown));
                    }
                    if drained.sent_now > 0 {
                        reanchor_guard.on_packet_sent();
                    }
                    if capture.is_none() && drained.nonzero_sent > 0 {
                        last_tone_sent = Some(Instant::now());
                    }
                }
                // Service retransmissions during idle wait before sleeping so audio sends keep top priority.
                let resend_now = Instant::now();
                let resend_at = metrics.at(resend_now);
                let resend =
                    self.rtp
                        .resend(&self.control, &mut metrics.window, resend_at, resend_now)?;
                stats.record_resend(resend);
                if let Some(adaptive) = &mut buffer.automatic
                    && resend.live_demand != 0
                {
                    adaptive.resend(resend_now, resend.live_demand);
                }
                let after_resend = Instant::now();
                let remaining = sample_at.saturating_sub(after_resend.duration_since(origin));
                if !remaining.is_zero() {
                    if !self.rtp.pending_primary.is_empty() {
                        wait_udp_writable(&self.audio, remaining.min(Duration::from_millis(2)));
                    } else {
                        thread::sleep(remaining.min(Duration::from_millis(5)));
                    }
                }
                continue;
            }
            buffer.apply_lag_delta(lag_delta);
            if lag_delta != 0 {
                metrics.window.buffer_actual_ms = buffer.actual_ms();
                metrics.window.buffer_converge_eta_ms = buffer.converge_eta_ms();
            }
            let read = match capture {
                Some(capture) => Some(
                    capture
                        .read(&mut framer, &mut pcm, lag_delta)
                        .context(CaptureInterrupted)?,
                ),
                None => {
                    pcm.fill(0);
                    if tone_start.is_none() {
                        ensure!(
                            elapsed < QUIET_READY_TIMEOUT,
                            "quiet tone was not sent: clock/audio warm-up timed out ({} timing replies, {} sync packets, {} silent packets)",
                            self.timing_health.count(),
                            stats.sync,
                            stats.sent
                        );
                        if stats.sync >= 2
                            && stats.sent * FRAMES as u64 >= QUIET_LEAD_FRAMES
                            && self.timing_health.count() != 0
                        {
                            tone_start = Some(frame);
                            log.write(format!("AirPlay quiet tone started after {} silent packets and {} sync packets; 880 Hz, 1500 ms, peak -30 dBFS", stats.sent, stats.sync));
                        }
                    }
                    if let Some(start) = tone_start {
                        let since = frame - start;
                        if since < QUIET_TONE_FRAMES {
                            quiet_tone(since, &mut pcm);
                        } else {
                            let tail = now.duration_since(
                                last_tone_sent
                                    .context("quiet tone produced no transmitted nonzero audio")?,
                            );
                            if tail >= QUIET_DRAIN {
                                self.rtp.clear_pending_primary(stats, &mut metrics.window);
                                log.write(format!("AirPlay quiet tone drained for {} ms after the last nonzero packet", tail.as_millis()));
                                return Ok(());
                            }
                        }
                    }
                    None
                }
            };
            let timestamp = rtp_timestamp(frame);
            let encode_now = Instant::now();
            let render_deadline = buffer.render_deadline(origin, frame);
            let (seq, ext_seq) = self.rtp.encode_into(
                timestamp,
                &pcm,
                encode_now,
                render_deadline,
                &mut packet_buf,
            )?;
            let nonzero = pcm.iter().any(|byte| *byte != 0);
            if let Some(read) = read {
                metrics.capture_packet(read, nonzero, elapsed < Duration::from_secs(1), at, stats);
            }
            let before_send = Instant::now();
            let was_empty = stats.sent == 0;
            let mut audio_sink = &self.audio;
            let send_outcome = self.rtp.submit_primary(
                &mut audio_sink,
                seq,
                ext_seq,
                before_send,
                render_deadline,
                nonzero,
                &packet_buf,
                stats,
                &mut metrics.window,
            );
            let after_send = Instant::now();
            let window = &mut metrics.window;
            if trace.enabled() {
                let deadline = pre_adjust_sample_at
                    + Duration::from_nanos(
                        u64::from(lag_delta.max(0) as u32) * 1_000_000_000 / u64::from(RATE),
                    );
                let schedule_us = elapsed
                    .saturating_sub(deadline)
                    .as_micros()
                    .min(u128::from(u32::MAX)) as u32;
                let submit_us = (before_send - origin)
                    .saturating_sub(deadline)
                    .as_micros()
                    .min(u128::from(u32::MAX)) as u32;
                let post_send_us = (after_send - origin)
                    .saturating_sub(deadline)
                    .as_micros()
                    .min(u128::from(u32::MAX)) as u32;
                let send_us = (after_send - before_send)
                    .as_micros()
                    .min(u128::from(u32::MAX)) as u32;
                window.schedule_max_us = window.schedule_max_us.max(schedule_us);
                window.submit_max_us = window.submit_max_us.max(submit_us);
                window.post_send_max_us = window.post_send_max_us.max(post_send_us);
                window.send_max_us = window.send_max_us.max(send_us);
                if schedule_us >= 8_000 {
                    window.late_packets += 1;
                    window.first_late_ms.get_or_insert(at);
                }
            }
            let send_outcome = match send_outcome {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.rtp.clear_pending_primary(stats, &mut metrics.window);
                    return Err(error);
                }
            };
            if was_empty && send_outcome.sent_now > 0 {
                shown = buffer.actual_ms();
                status(StreamEvent::Ready(shown));
            }
            if send_outcome.sent_now > 0 {
                reanchor_guard.on_packet_sent();
            }
            if capture.is_none() && send_outcome.nonzero_sent > 0 {
                last_tone_sent = Some(after_send);
            }
            frame += FRAMES as u64;
            if stall_action == StallAction::CatchUpBounded {
                catchup_burst += 1;
                if catchup_burst >= MAX_CATCHUP_PACKETS_PER_TICK
                    || !self.rtp.pending_primary.is_empty()
                {
                    // Cap catch-up burst per tick so retries/retransmits/sync/stop get serviced promptly.
                    catchup_burst = 0;
                    if !self.rtp.pending_primary.is_empty() {
                        let retry_now = Instant::now();
                        let mut audio_sink = &self.audio;
                        let drained = self.rtp.drain_pending_primary(
                            &mut audio_sink,
                            retry_now,
                            stats,
                            &mut metrics.window,
                            MAX_PRIMARY_RETRIES_PER_POLL,
                            MAX_PRIMARY_RETRY_TIME_PER_POLL,
                        )?;
                        if drained.sent_now > 0 {
                            reanchor_guard.on_packet_sent();
                        }
                    }
                    let resend_now = Instant::now();
                    let resend_at = metrics.at(resend_now);
                    let resend = self.rtp.resend(
                        &self.control,
                        &mut metrics.window,
                        resend_at,
                        resend_now,
                    )?;
                    stats.record_resend(resend);
                    if let Some(adaptive) = &mut buffer.automatic
                        && resend.live_demand != 0
                    {
                        adaptive.resend(resend_now, resend.live_demand);
                    }
                    if !self.rtp.pending_primary.is_empty() {
                        wait_udp_writable(&self.audio, Duration::from_millis(1));
                    }
                }
            } else {
                catchup_burst = 0;
                // Service bounded retransmissions after sending the due audio packet.
                let resend_now = Instant::now();
                let resend_at = metrics.at(resend_now);
                let resend =
                    self.rtp
                        .resend(&self.control, &mut metrics.window, resend_at, resend_now)?;
                stats.record_resend(resend);
                if let Some(adaptive) = &mut buffer.automatic
                    && resend.live_demand != 0
                {
                    adaptive.resend(resend_now, resend.live_demand);
                }
            }
            // Refresh clock after packet/resend work before heartbeat checks.
            let post_work = Instant::now();
            if post_work >= next_report {
                stats.timing = self.timing_health.count();
                let t = Instant::now();
                log.write(format!(
                    "AirPlay transport heartbeat: {stats:?}, capture={:?}",
                    capture.map(Capture::detailed_counters)
                ));
                metrics.window.log_max_us = metrics
                    .window
                    .log_max_us
                    .max(t.elapsed().as_micros().min(u128::from(u32::MAX)) as u32);
                next_report = post_work + Duration::from_secs(30);
            }
        }
        // Account any unsent pending primary datagrams cleanly on graceful stop.
        self.rtp.clear_pending_primary(stats, &mut metrics.window);
        Ok(())
    }
}

fn rtp_timestamp(frame: u64) -> u32 {
    (frame as u32).wrapping_add(DECLARED_FRAMES)
}

pub(crate) fn quiet_tone(start: u64, pcm: &mut [u8; PCM_BYTES]) {
    for (index, stereo) in pcm.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let time = (start + index as u64) as f32 / RATE as f32;
        let end = QUIET_TONE_FRAMES as f32 / RATE as f32;
        let envelope = (time / 0.06).min((end - time) / 0.06).clamp(0.0, 1.0);
        let sample =
            sample_bytes((std::f32::consts::TAU * 880.0 * time).sin() * envelope * QUIET_PEAK);
        stereo[..2].copy_from_slice(&sample);
        stereo[2..].copy_from_slice(&sample);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_gate_requires_known_idle_status() {
        assert!(require_idle(&Dictionary::new()).is_err());
        assert!(
            require_idle(&dict([("statusFlags", (ACTIVE | 4).into())]))
                .unwrap_err()
                .is::<Busy>()
        );
        assert!(require_idle(&dict([("statusFlags", 4_u64.into())])).is_ok());
    }

    #[test]
    fn upstream_latency_and_sync_math() {
        let buffer = SendBuffer::new(70, 60, None, None);
        assert_eq!(buffer.sample_at(0).as_millis(), 370);
        assert_eq!(buffer.actual_ms(), 60);
        let capped = SendBuffer::new(300, 400, None, None);
        assert_eq!(capped.sample_at(0), Duration::ZERO);
        assert_eq!(capped.actual_ms(), 200);
        let last = u64::from(u32::MAX - DECLARED_FRAMES);
        assert_eq!(rtp_timestamp(last), u32::MAX);
        assert_eq!(rtp_timestamp(last + FRAMES as u64), FRAMES as u32 - 1);
        let packet = sync_packet(true, u32::MAX, 0x1122334455667788);
        assert_eq!(&packet[..8], &[0x90, 0xd4, 0, 7, 0xff, 0xff, 0xff, 0xff]);
        assert_eq!(&packet[8..16], &0x1122334455667788_u64.to_be_bytes());
        assert_eq!(&packet[16..], &(DECLARED_FRAMES - 1).to_be_bytes());
    }

    #[test]
    fn timing_echo_copies_origin_timestamp() {
        let mut request = [0; 32];
        request[..2].copy_from_slice(&[0x80, 0xd2]);
        request[24..32].copy_from_slice(&11_u64.to_be_bytes());
        let response = timing_response(&request, 22, 33).unwrap();
        assert_eq!(&response[..4], &[0x80, 0xd3, 0, 7]);
        assert_eq!(
            &response[8..],
            &[11_u64, 22, 33].map(u64::to_be_bytes).concat()
        );
        assert!(timing_response(&request[..31], 22, 33).is_none());
    }

    #[test]
    fn rtp_uses_unique_nonces_and_wraps_sequence() -> Result<()> {
        let key = ChaCha20Poly1305::new((&[3; 32]).into());
        let mut rtp = Rtp::new(key, 9)?;
        rtp.sequence = u16::MAX;
        let first = rtp.packet(99, &[7; PCM_BYTES])?;
        let second = rtp.packet(99 + FRAMES as u32, &[7; PCM_BYTES])?;
        assert_eq!(&first[..4], &[0x80, 0xe0, 255, 255]);
        assert_eq!(&second[..4], &[0x80, 0x60, 0, 0]);
        assert_eq!(&first[PACKET_BYTES - 8..], &[0; 8]);
        assert_eq!(&second[PACKET_BYTES - 8..], &1_u64.to_le_bytes());
        assert_ne!(&first[12..12 + PCM_BYTES], &second[12..12 + PCM_BYTES]);
        Ok(())
    }

    #[test]
    fn retransmit_cache_retains_multi_second_history_and_handles_wraparound() -> Result<()> {
        let key = ChaCha20Poly1305::new((&[5; 32]).into());
        let mut rtp = Rtp::new(key, 42)?;
        let start_seq = u16::MAX.wrapping_sub(250);
        rtp.sequence = start_seq;

        // Generate 1,100 packets (~8.78 seconds at 352 frames / 44.1 kHz) spanning u16 wrap-around.
        let mut generated = Vec::with_capacity(1_100);
        for index in 0..1_100_u32 {
            let seq = start_seq.wrapping_add(index as u16);
            let fill = (index % 251) as u8;
            let packet = rtp.packet(index * FRAMES as u32, &[fill; PCM_BYTES])?;
            generated.push((seq, packet));
        }

        // The most recent RETRANSMIT_BACKLOG (1,024 packets = ~8.17 seconds) must all be cache hits.
        let evicted = generated.len() - RETRANSMIT_BACKLOG;
        for (seq, expected) in &generated[evicted..] {
            assert_eq!(
                rtp.backlog.get(*seq),
                Some(expected),
                "expected cache hit for sequence {seq}"
            );
        }
        // Packets older than RETRANSMIT_BACKLOG must cleanly miss without aliasing to newer slots.
        for (seq, _) in &generated[..evicted] {
            assert_eq!(
                rtp.backlog.get(*seq),
                None,
                "expected evicted sequence {seq} to miss cache"
            );
        }
        assert_eq!(
            rtp.backlog.get(rtp.sequence.wrapping_sub(2_000)),
            None,
            "far-past sequence must miss cache"
        );
        Ok(())
    }

    #[test]
    fn resend_serves_30_packet_bursts_from_four_seconds_ago_with_100_percent_hit() -> Result<()> {
        use std::net::Ipv4Addr;

        let key = ChaCha20Poly1305::new((&[9; 32]).into());
        let mut rtp = Rtp::new(key, 77)?;
        let start_seq = u16::MAX.wrapping_sub(15);
        rtp.sequence = start_seq;

        let base = Instant::now();
        // Send 560 packets (~4.47 seconds) so the earliest packets sit >4 seconds in the past
        // (well past the legacy 256-packet / 2.04-second eviction cliff) and wrap u16::MAX -> 0.
        let mut generated = Vec::with_capacity(560);
        for index in 0..560_u32 {
            let seq = start_seq.wrapping_add(index as u16);
            let sent_at = base + Duration::from_millis(u64::from(index) * 8);
            let deadline = sent_at + Duration::from_secs(10);
            let packet = rtp.packet_at(
                index * FRAMES as u32,
                &[(index & 0xff) as u8; PCM_BYTES],
                sent_at,
                deadline,
            )?;
            generated.push((seq, packet));
        }

        let sender_control = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let receiver_control = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        {
            use std::os::windows::io::AsRawSocket;
            use windows_sys::Win32::Networking::WinSock::{SO_RCVBUF, SOL_SOCKET, setsockopt};
            let receive_bytes = 512 * 1024_i32;
            unsafe {
                setsockopt(
                    receiver_control.as_raw_socket() as usize,
                    SOL_SOCKET,
                    SO_RCVBUF,
                    (&raw const receive_bytes).cast(),
                    size_of_val(&receive_bytes) as i32,
                );
            }
        }
        sender_control.connect(receiver_control.local_addr()?)?;
        sender_control.set_nonblocking(true)?;
        receiver_control.set_read_timeout(Some(Duration::from_secs(2)))?;

        // Case 1: 30 individual 1-packet RTCP retransmit requests from ~4.4 seconds ago across wrap-around.
        for (seq, _) in &generated[..30] {
            let [hi, lo] = seq.to_be_bytes();
            receiver_control.send_to(
                &[0x80, 0xd5, 0, 1, hi, lo, 0, 1],
                sender_control.local_addr()?,
            )?;
        }
        let mut window = Window::default();
        let t1 = base + Duration::from_secs(5);
        let outcome = rtp.resend(&sender_control, &mut window, 1_000, t1)?;
        assert_eq!(outcome.requested_raw, 30);
        assert_eq!(outcome.sent, 30);
        assert_eq!(window.resend_requests, 30);
        assert_eq!(window.resend_requested_packets, 30);
        assert_eq!(window.resend_sent, 30);
        assert_eq!(window.resend_unavailable, 0);

        let mut reply = [0; PACKET_BYTES + 4];
        for (seq, expected) in &generated[..30] {
            let size = receiver_control.recv(&mut reply)?;
            assert_eq!(size, PACKET_BYTES + 4);
            assert_eq!(&reply[..2], &[0x80, 0xd6]);
            assert_eq!(&reply[2..4], &seq.to_be_bytes());
            assert_eq!(&reply[4..], expected);
        }

        // Case 2: Single multi-packet RTCP request asking for 30 consecutive packets across wrap-around.
        let [hi, lo] = start_seq.to_be_bytes();
        receiver_control.send_to(
            &[0x80, 0xd5, 0, 1, hi, lo, 0, 30],
            sender_control.local_addr()?,
        )?;
        let mut burst_window = Window::default();
        let t2 = base + Duration::from_secs(6);
        let outcome = rtp.resend(&sender_control, &mut burst_window, 2_000, t2)?;
        assert_eq!(outcome.requested_raw, 30);
        assert_eq!(outcome.sent, 30);
        assert_eq!(burst_window.resend_requests, 1);
        assert_eq!(burst_window.resend_requested_packets, 30);
        assert_eq!(burst_window.resend_sent, 30);
        assert_eq!(burst_window.resend_unavailable, 0);

        for (seq, expected) in &generated[..30] {
            let size = receiver_control.recv(&mut reply)?;
            assert_eq!(size, PACKET_BYTES + 4);
            assert_eq!(&reply[..2], &[0x80, 0xd6]);
            assert_eq!(&reply[2..4], &seq.to_be_bytes());
            assert_eq!(&reply[4..], expected);
        }
        Ok(())
    }

    #[test]
    fn automatic_buffer_ramp_up_never_drains_capture_into_padding() -> Result<()> {
        let mut buffer = SendBuffer::new(70, 60, Some(Adaptive::default()), None);
        let (capture, feed) = Capture::synthetic_silence();
        let mut framer = Framer::default();
        let mut pcm = [0; PCM_BYTES];

        // Prime capture queue at steady-state depth (~1,056 frames).
        feed(1_056);
        // Simulate a sharp automatic buffer target increase (60 ms -> 400 ms).
        buffer.target_lag = SendBuffer::lag_for(buffer.deadline_ms, 400);
        assert!(buffer.lag_frames > buffer.target_lag);

        // Verify low-queue safety floor blocks lag step-down before draining capture.
        assert_eq!(buffer.next_lag_delta(Some(GROW_FLOOR - 1)), 0);
        assert!(buffer.next_lag_delta(Some(GROW_FLOOR)) < 0);

        let mut frame = 0_u64;
        let mut prev_time = buffer.sample_at(0);
        let mut produced_frames_acc = 0.0_f64;
        let mut min_available = usize::MAX;
        let mut packets = 0_u64;

        while buffer.lag_frames > buffer.target_lag {
            let lag_delta = buffer.next_lag_delta(Some(capture.available_frames()));
            assert!(
                lag_delta <= 0,
                "expected smooth non-positive lag_delta while growing (available={})",
                capture.available_frames()
            );
            let sample_at = buffer.sample_at_with_delta(frame, lag_delta);
            let dt = sample_at.saturating_sub(prev_time);
            prev_time = prev_time.max(sample_at);
            produced_frames_acc += dt.as_secs_f64() * f64::from(RATE);
            let newly_captured = produced_frames_acc.floor() as usize;
            produced_frames_acc -= newly_captured as f64;
            if newly_captured > 0 {
                feed(newly_captured);
            }
            buffer.apply_lag_delta(lag_delta);
            let read = capture.read(&mut framer, &mut pcm, lag_delta)?;
            assert!(
                !read.padded,
                "buffer ramp-up caused zero-padding at packet {packets} (available={})",
                read.available
            );
            min_available = min_available.min(read.available);
            frame += FRAMES as u64;
            packets += 1;
            assert!(packets < 10_000, "ramp-up did not converge");
        }

        assert_eq!(buffer.actual_ms(), 400);
        let (_, _, dropped, _) = capture.counters();
        assert_eq!(dropped, 0, "ramp-up must not drop captured frames");
        assert!(
            min_available >= GROW_FLOOR,
            "capture queue dipped below safe floor during ramp-up (min_available={min_available}, floor={GROW_FLOOR})"
        );
        Ok(())
    }

    #[test]
    fn retransmit_enforces_strict_127_plus_128_packet_budget_and_carries_over() -> Result<()> {
        use std::net::Ipv4Addr;

        let key = ChaCha20Poly1305::new((&[11; 32]).into());
        let mut rtp = Rtp::new(key, 101)?;
        let start_seq = u16::MAX.wrapping_sub(100);
        rtp.sequence = start_seq;
        let base = Instant::now();
        let mut generated = Vec::with_capacity(300);
        for index in 0..300_u32 {
            let seq = start_seq.wrapping_add(index as u16);
            let sent_at = base + Duration::from_millis(u64::from(index) * 8);
            let deadline = sent_at + Duration::from_secs(10);
            let packet = rtp.packet_at(
                index * FRAMES as u32,
                &[(index & 0xff) as u8; PCM_BYTES],
                sent_at,
                deadline,
            )?;
            generated.push((seq, packet));
        }

        let sender_control = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let receiver_control = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        {
            use std::os::windows::io::AsRawSocket;
            use windows_sys::Win32::Networking::WinSock::{SO_RCVBUF, SOL_SOCKET, setsockopt};
            let receive_bytes = 512 * 1024_i32;
            unsafe {
                setsockopt(
                    receiver_control.as_raw_socket() as usize,
                    SOL_SOCKET,
                    SO_RCVBUF,
                    (&raw const receive_bytes).cast(),
                    size_of_val(&receive_bytes) as i32,
                );
            }
        }
        sender_control.connect(receiver_control.local_addr()?)?;
        sender_control.set_nonblocking(true)?;
        receiver_control.set_nonblocking(true)?;

        // Enqueue 127 + 128 = 255 packets in a single poll: strict budget 128 must NEVER send 255.
        let s1 = start_seq.to_be_bytes();
        let s2 = start_seq.wrapping_add(127).to_be_bytes();
        receiver_control.send_to(
            &[0x80, 0xd5, 0, 1, s1[0], s1[1], 0, 127],
            sender_control.local_addr()?,
        )?;
        receiver_control.send_to(
            &[0x80, 0xd5, 0, 1, s2[0], s2[1], 0, 128],
            sender_control.local_addr()?,
        )?;

        let mut window = Window::default();
        let poll1_now = base + Duration::from_secs(3);
        let first = rtp.resend_bounded(
            &sender_control,
            &mut window,
            1_000,
            poll1_now,
            128,
            Duration::from_secs(1),
        )?;
        assert_eq!(first.requested_raw, 255);
        assert_eq!(
            first.sent, 128,
            "single poll must strictly honor 128-packet budget"
        );
        assert_eq!(
            window.resend_deferred, 127,
            "remaining 127 packets must carry over"
        );

        // Drain poll 1 datagrams.
        let mut received_seqs = std::collections::HashSet::new();
        let mut buf = [0; PACKET_BYTES + 4];
        while let Ok(size) = receiver_control.recv(&mut buf) {
            assert_eq!(size, PACKET_BYTES + 4);
            assert_eq!(&buf[..2], &[0x80, 0xd6]);
            let seq = u16::from_be_bytes([buf[2], buf[3]]);
            let expected = generated.iter().find(|(s, _)| *s == seq).unwrap();
            assert_eq!(&buf[4..], &expected.1);
            received_seqs.insert(seq);
        }
        assert_eq!(received_seqs.len(), 128);

        // Poll 2 carries over and completes the remaining 127 packets cleanly.
        let second = rtp.resend_bounded(
            &sender_control,
            &mut window,
            1_010,
            poll1_now + Duration::from_millis(8),
            128,
            Duration::from_secs(1),
        )?;
        assert_eq!(second.requested_raw, 0);
        assert_eq!(second.sent, 127);
        while let Ok(size) = receiver_control.recv(&mut buf) {
            assert_eq!(size, PACKET_BYTES + 4);
            let seq = u16::from_be_bytes([buf[2], buf[3]]);
            received_seqs.insert(seq);
        }
        assert_eq!(received_seqs.len(), 255);
        Ok(())
    }

    #[test]
    fn retransmit_coalesces_duplicates_prioritizes_live_and_classifies_stale_future_evicted()
    -> Result<()> {
        use std::net::Ipv4Addr;

        let key = ChaCha20Poly1305::new((&[17; 32]).into());
        let mut rtp = Rtp::new(key, 202)?;
        let start_seq = 1_000_u16;
        rtp.sequence = start_seq;
        let base = Instant::now();

        // Packet 0 is stale by poll_now (deadline = base + 100 ms); packet 1 is live (deadline = base + 500 ms).
        let stale_seq = start_seq;
        let live_seq = start_seq.wrapping_add(1);
        let _p0 = rtp.packet_at(0, &[1; PCM_BYTES], base, base + Duration::from_millis(100))?;
        let _p1 = rtp.packet_at(
            FRAMES as u32,
            &[2; PCM_BYTES],
            base + Duration::from_millis(8),
            base + Duration::from_millis(500),
        )?;

        let sender_control = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let receiver_control = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        {
            use std::os::windows::io::AsRawSocket;
            use windows_sys::Win32::Networking::WinSock::{SO_RCVBUF, SOL_SOCKET, setsockopt};
            let receive_bytes = 512 * 1024_i32;
            unsafe {
                setsockopt(
                    receiver_control.as_raw_socket() as usize,
                    SOL_SOCKET,
                    SO_RCVBUF,
                    (&raw const receive_bytes).cast(),
                    size_of_val(&receive_bytes) as i32,
                );
            }
        }
        sender_control.connect(receiver_control.local_addr()?)?;
        sender_control.set_nonblocking(true)?;
        receiver_control.set_read_timeout(Some(Duration::from_secs(1)))?;

        // Request stale packet first, then 4 duplicate singleton NACKs for live packet, plus 1 future and 1 evicted.
        let send_nack = |seq: u16| -> Result<()> {
            let [hi, lo] = seq.to_be_bytes();
            receiver_control.send_to(
                &[0x80, 0xd5, 0, 1, hi, lo, 0, 1],
                sender_control.local_addr()?,
            )?;
            Ok(())
        };
        send_nack(stale_seq)?;
        for _ in 0..4 {
            send_nack(live_seq)?;
        }
        send_nack(live_seq.wrapping_add(5))?; // future
        send_nack(stale_seq.wrapping_sub(2_000))?; // evicted

        let mut window = Window::default();
        let poll_now = base + Duration::from_millis(250);
        let outcome = rtp.resend_bounded(
            &sender_control,
            &mut window,
            5_000,
            poll_now,
            64,
            Duration::from_secs(1),
        )?;
        assert_eq!(outcome.requested_raw, 7);
        assert_eq!(
            outcome.sent, 2,
            "only 1 live + 1 stale unique hit should be sent"
        );
        assert_eq!(
            outcome.live_demand, 1,
            "duplicates, stale, future and evicted must NOT feed adaptive demand"
        );
        assert_eq!(window.resend_duplicates, 3);
        assert_eq!(window.resend_stale, 1);
        assert_eq!(window.resend_future, 1);
        assert_eq!(window.resend_evicted, 1);
        assert_eq!(window.resend_unavailable, 2);
        assert!(window.resend_min_slack_ms.is_some_and(|s| s < 0));

        // Verify live deadline was transmitted BEFORE stale packet!
        let mut reply = [0; PACKET_BYTES + 4];
        receiver_control.recv(&mut reply)?;
        assert_eq!(u16::from_be_bytes([reply[2], reply[3]]), live_seq);
        receiver_control.recv(&mut reply)?;
        assert_eq!(u16::from_be_bytes([reply[2], reply[3]]), stale_seq);

        // Immediate repeat singleton NACK within coalesce window (10 ms later) must be coalesced.
        send_nack(live_seq)?;
        let repeat = rtp.resend_bounded(
            &sender_control,
            &mut window,
            5_010,
            poll_now + Duration::from_millis(10),
            64,
            Duration::from_secs(1),
        )?;
        assert_eq!(repeat.sent, 0);
        assert_eq!(window.resend_duplicates, 4);
        Ok(())
    }

    #[test]
    fn stall_recovery_matrix_120_300_500_1900_2100_ms_in_auto_and_manual() {
        let frames_for_ms = |ms: u64| ms * u64::from(RATE) / 1_000;

        // Auto with 200 ms actual buffer (~192 ms usable render slack) & 150 ms retained PCM:
        let auto_200 = SendBuffer::new(70, 200, Some(Adaptive::default()), None);
        let slack_200 = auto_200.usable_render_slack_frames();
        let pcm_150 = Some(frames_for_ms(150));
        assert_eq!(
            classify_stall(frames_for_ms(120), slack_200, pcm_150),
            StallAction::CatchUpBounded
        );
        for ms in [300_u64, 500, 1_900, 2_100] {
            assert_eq!(
                classify_stall(frames_for_ms(ms), slack_200, pcm_150),
                StallAction::Reanchor,
                "auto 200 ms buffer must re-anchor on {ms} ms stall rather than replaying expired media"
            );
        }

        // Auto at initial 60 ms buffer (~52 ms usable slack): even 120 ms stall must re-anchor.
        let auto_60 = SendBuffer::new(70, 60, Some(Adaptive::default()), None);
        for ms in [120_u64, 300, 500, 1_900, 2_100] {
            assert_eq!(
                classify_stall(
                    frames_for_ms(ms),
                    auto_60.usable_render_slack_frames(),
                    pcm_150
                ),
                StallAction::Reanchor
            );
        }

        // Manual at 100 ms buffer (~92 ms usable slack): 120/300/500/1900/2100 ms all re-anchor.
        let manual_100 = SendBuffer::new(70, 100, None, None);
        for ms in [120_u64, 300, 500, 1_900, 2_100] {
            assert_eq!(
                classify_stall(
                    frames_for_ms(ms),
                    manual_100.usable_render_slack_frames(),
                    pcm_150
                ),
                StallAction::Reanchor
            );
        }

        // Normal <= 1 packet jitter is always OnTime even when capture has 0 frames.
        assert_eq!(
            classify_stall(FRAMES as u64, auto_60.usable_render_slack_frames(), Some(0)),
            StallAction::OnTime
        );
    }

    #[test]
    fn reanchor_preserves_monotonic_nonce_sets_marker_and_clears_preflush_cache() -> Result<()> {
        let key_bytes = [23_u8; 32];
        let mut rtp = Rtp::new(ChaCha20Poly1305::new((&key_bytes).into()), 0x11223344)?;
        rtp.sequence = 500;
        let p0 = rtp.packet(rtp_timestamp(0), &[0x11; PCM_BYTES])?;
        let p1 = rtp.packet(rtp_timestamp(FRAMES as u64), &[0x22; PCM_BYTES])?;
        assert_eq!(u64::from_le_bytes(p0[PACKET_BYTES - 8..].try_into()?), 0);
        assert_eq!(u64::from_le_bytes(p1[PACKET_BYTES - 8..].try_into()?), 1);
        assert!(rtp.backlog.get(500).is_some());

        // Re-anchor epoch (simulating FLUSH after irrecoverable stall).
        rtp.reset_epoch_preserve_nonce();
        assert!(
            rtp.backlog.get(500).is_none(),
            "pre-FLUSH packets must be cleared from backlog"
        );
        let new_frame = 22_050_u64;
        let p2 = rtp.packet(rtp_timestamp(new_frame), &[0x33; PCM_BYTES])?;
        let p3 = rtp.packet(rtp_timestamp(new_frame + FRAMES as u64), &[0x44; PCM_BYTES])?;
        // Marker bit restored on first post-FLUSH packet, then cleared on second.
        assert_eq!(p2[1], 0xe0);
        assert_eq!(p3[1], 0x60);
        // Sequence and nonce remain strictly monotonic — NEVER reset nonce with the same key!
        assert_eq!(u16::from_be_bytes([p2[2], p2[3]]), 502);
        assert_eq!(u16::from_be_bytes([p3[2], p3[3]]), 503);
        assert_eq!(u64::from_le_bytes(p2[PACKET_BYTES - 8..].try_into()?), 2);
        assert_eq!(u64::from_le_bytes(p3[PACKET_BYTES - 8..].try_into()?), 3);
        Ok(())
    }

    #[test]
    fn timing_health_detects_one_probe_then_silence_and_corroborates_feedback_timeout() -> Result<()>
    {
        let clock = Clock::new()?;
        let health = TimingHealth::new();
        let t0 = clock.epoch;
        // One NTP probe arrives at t=1s, then complete NTP silence.
        health.record_probe(t0 + Duration::from_secs(1), clock);
        assert_eq!(health.count(), 1);
        assert!(!health.is_stale(
            t0 + Duration::from_secs(10),
            clock,
            TIMING_CORROBORATE_STALE
        ));
        assert!(health.is_stale(
            t0 + Duration::from_secs(20),
            clock,
            TIMING_CORROBORATE_STALE
        ));
        assert!(health.is_stale(t0 + Duration::from_secs(35), clock, TIMING_STALE_WARN));

        // Feedback timeout while NTP is healthy warns & waits instead of tearing down immediately.
        assert_eq!(
            evaluate_feedback_wait(Duration::from_secs(1), false, false),
            FeedbackDecision::KeepWaiting
        );
        assert_eq!(
            evaluate_feedback_wait(Duration::from_secs(4), false, false),
            FeedbackDecision::WarnAndWait
        );
        assert_eq!(
            evaluate_feedback_wait(Duration::from_secs(5), true, false),
            FeedbackDecision::KeepWaiting
        );
        // Corroborated by stale NTP -> aborts immediately.
        assert_eq!(
            evaluate_feedback_wait(Duration::from_secs(4), true, true),
            FeedbackDecision::AbortCorroborated
        );
        // Sustained feedback silence past abort window -> aborts cleanly.
        assert_eq!(
            evaluate_feedback_wait(Duration::from_secs(10), true, false),
            FeedbackDecision::AbortTimedOut
        );
        Ok(())
    }

    #[test]
    fn protocol_wire_fixtures_replay_decryption_rollover_and_ntp_clock() -> Result<()> {
        use chacha20poly1305::aead::{Aead, Payload};

        let key_bytes = [0x5a_u8; 32];
        let ssrc = 0xdeadbeef_u32;
        let cipher = ChaCha20Poly1305::new((&key_bytes).into());
        let mut rtp = Rtp::new(ChaCha20Poly1305::new((&key_bytes).into()), ssrc)?;
        rtp.sequence = u16::MAX;

        // Verify rollover across u16 seq and u32 timestamp + ChaCha20-Poly1305 AAD/tag/LE-nonce replay decryption.
        let near_max_frame = u64::from(u32::MAX - DECLARED_FRAMES);
        let pcm0 = [0x42_u8; PCM_BYTES];
        let pcm1 = [0x99_u8; PCM_BYTES];
        let p0 = rtp.packet(rtp_timestamp(near_max_frame), &pcm0)?;
        let p1 = rtp.packet(rtp_timestamp(near_max_frame + FRAMES as u64), &pcm1)?;

        assert_eq!(&p0[..4], &[0x80, 0xe0, 0xff, 0xff]);
        assert_eq!(&p1[..4], &[0x80, 0x60, 0x00, 0x00]);
        assert_eq!(u32::from_be_bytes(p0[4..8].try_into()?), u32::MAX);
        assert_eq!(
            u32::from_be_bytes(p1[4..8].try_into()?),
            (FRAMES as u32) - 1
        );
        for (pkt, expected_pcm, expected_nonce) in [(&p0, &pcm0, 0_u64), (&p1, &pcm1, 1_u64)] {
            assert_eq!(&pkt[8..12], &ssrc.to_be_bytes());
            assert_eq!(&pkt[PACKET_BYTES - 8..], &expected_nonce.to_le_bytes());
            let mut d6 = [0u8; PACKET_BYTES + 4];
            d6[..2].copy_from_slice(&[0x80, 0xd6]);
            d6[2..4].copy_from_slice(&pkt[2..4]);
            d6[4..].copy_from_slice(pkt);
            let inner = &d6[4..];
            let n = nonce(inner[PACKET_BYTES - 8..].try_into()?);
            let plain = cipher
                .decrypt(
                    (&n).into(),
                    Payload {
                        msg: &inner[12..PACKET_BYTES - 8],
                        aad: &inner[4..12],
                    },
                )
                .map_err(|_| anyhow!("replay D6 decryption failed"))?;
            assert_eq!(plain.as_slice(), expected_pcm);
        }

        // Verify NTP 32.32 clock monotonicity and sync packet 90 d4 -> 80 d4 framing.
        let clock = Clock::new()?;
        let n0 = clock.ntp(clock.epoch);
        let n1 = clock.ntp(clock.epoch + Duration::from_millis(500));
        assert!(n1 > n0);
        let delta_ticks = n1 - n0;
        let expected_half_sec = 1_u64 << 31;
        assert!(delta_ticks.abs_diff(expected_half_sec) <= 8);

        let sync0 = sync_packet(true, 1000, n0);
        let sync1 = sync_packet(false, 45_100, n1);
        assert_eq!(&sync0[..4], &[0x90, 0xd4, 0, 7]);
        assert_eq!(&sync1[..4], &[0x80, 0xd4, 0, 7]);
        assert_eq!(
            u32::from_be_bytes(sync0[16..20].try_into()?),
            1000 + DECLARED_FRAMES
        );
        Ok(())
    }

    struct ScriptedSink {
        script: VecDeque<std::result::Result<SendOutcome, ErrorKind>>,
        default_outcome: SendOutcome,
        sent_packets: Vec<Vec<u8>>,
        attempts: usize,
    }

    impl ScriptedSink {
        fn new(default_outcome: SendOutcome) -> Self {
            Self {
                script: VecDeque::new(),
                default_outcome,
                sent_packets: Vec::new(),
                attempts: 0,
            }
        }

        fn push_many(&mut self, outcome: SendOutcome, count: usize) {
            for _ in 0..count {
                self.script.push_back(Ok(outcome));
            }
        }
    }

    impl DatagramSink for ScriptedSink {
        fn send_datagram(&mut self, bytes: &[u8]) -> Result<SendOutcome> {
            self.attempts += 1;
            match self.script.pop_front().unwrap_or(Ok(self.default_outcome)) {
                Ok(SendOutcome::Sent) => {
                    self.sent_packets.push(bytes.to_vec());
                    Ok(SendOutcome::Sent)
                }
                Ok(other) => Ok(other),
                Err(kind) => Err(std::io::Error::from(kind).into()),
            }
        }
    }

    #[test]
    fn primary_interrupted_retries_promptly_and_would_block_15_packets_recover_verbatim()
    -> Result<()> {
        let key = ChaCha20Poly1305::new((&[0x33; 32]).into());
        let mut rtp = Rtp::new(key, 0x55667788)?;
        rtp.sequence = u16::MAX.wrapping_sub(3);
        let base = Instant::now();
        let mut stats = Stats::default();
        let mut window = Window::default();

        // Part 1: Interrupted retries promptly within hard micro-budget and preserves first marker 0xe0.
        let mut sink = ScriptedSink::new(SendOutcome::Sent);
        sink.push_many(SendOutcome::Interrupted, 2);
        let mut pkt0 = [0; PACKET_BYTES];
        let encode0 = base;
        let attempt0 = base + Duration::from_micros(100);
        let deadline0 = base + Duration::from_millis(400);
        let (seq0, ext0) = rtp.encode_into(
            rtp_timestamp(0),
            &[0xaa; PCM_BYTES],
            encode0,
            deadline0,
            &mut pkt0,
        )?;
        assert_eq!(pkt0[1], 0xe0, "first packet must carry marker bit");
        let out0 = rtp.submit_primary(
            &mut sink,
            seq0,
            ext0,
            attempt0,
            deadline0,
            true,
            &pkt0,
            &mut stats,
            &mut window,
        )?;
        assert_eq!(out0.sent_now, 1);
        assert_eq!(out0.delayed_sent, 1);
        assert_eq!(sink.attempts, 3);
        assert_eq!(sink.sent_packets.len(), 1);
        assert_eq!(sink.sent_packets[0].as_slice(), &pkt0);
        assert_eq!(stats.primary_attempted, 1);
        assert_eq!(stats.sent, 1);
        assert_eq!(stats.primary_delayed, 1);
        assert_eq!(stats.primary_unsent_total(), 0);
        let meta0 = rtp.backlog.get_meta(seq0).unwrap();
        assert_eq!(meta0.encoded_at, encode0);
        assert_eq!(meta0.first_submitted_at, Some(attempt0));
        assert_eq!(meta0.last_attempt_at, attempt0);

        // Part 2: Injected 15-packet WouldBlock backpressure across u16 sequence wraparound.
        sink.sent_packets.clear();
        sink.default_outcome = SendOutcome::WouldBlock;
        let mut expected_15 = Vec::with_capacity(15);
        for i in 1..=15_u64 {
            let t_enc = base + Duration::from_millis(i * 8);
            let t_att = t_enc + Duration::from_micros(50);
            let deadline = t_enc + Duration::from_millis(400);
            let mut buf = [0; PACKET_BYTES];
            let (seq, ext) = rtp.encode_into(
                rtp_timestamp(i * FRAMES as u64),
                &[(i as u8); PCM_BYTES],
                t_enc,
                deadline,
                &mut buf,
            )?;
            expected_15.push((seq, t_enc, buf));
            let res = rtp.submit_primary(
                &mut sink,
                seq,
                ext,
                t_att,
                deadline,
                true,
                &buf,
                &mut stats,
                &mut window,
            )?;
            assert_eq!(res.sent_now, 0);
        }
        assert_eq!(rtp.pending_primary.len(), 15);
        assert_eq!(stats.primary_attempted, 16);
        assert_eq!(stats.sent, 1);
        assert_eq!(window.udp_unsent_packets, 0);

        // Socket becomes writable before any packet expires -> all 15 drain in order with exact ciphertext/nonce.
        sink.default_outcome = SendOutcome::Sent;
        let drain_now = base + Duration::from_millis(200);
        let drained = rtp.drain_pending_primary(
            &mut sink,
            drain_now,
            &mut stats,
            &mut window,
            MAX_PRIMARY_RETRIES_PER_POLL,
            Duration::from_secs(1),
        )?;
        assert_eq!(drained.sent_now, 15);
        assert_eq!(drained.delayed_sent, 15);
        assert_eq!(drained.expired, 0);
        assert!(rtp.pending_primary.is_empty());
        assert_eq!(sink.sent_packets.len(), 15);
        for (idx, (seq, enc_at, expected_pkt)) in expected_15.iter().enumerate() {
            assert_eq!(sink.sent_packets[idx].as_slice(), expected_pkt);
            let meta = rtp.backlog.get_meta(*seq).unwrap();
            assert_eq!(meta.encoded_at, *enc_at);
            assert_eq!(meta.first_submitted_at, Some(drain_now));
            assert_eq!(meta.last_attempt_at, drain_now);
            assert!(meta.first_submitted_at.unwrap() > meta.encoded_at);
        }
        // Exact reconciliation: zero double-counting and zero silent accounting loss.
        assert_eq!(stats.primary_attempted, 16);
        assert_eq!(stats.sent, 16);
        assert_eq!(stats.primary_delayed, 16);
        assert_eq!(stats.primary_unsent_total(), 0);
        assert_eq!(
            stats.primary_attempted,
            stats.sent + stats.primary_unsent_total()
        );
        assert_eq!(
            window.primary_attempted,
            window.sent_packets + window.udp_unsent_packets
        );
        Ok(())
    }

    #[test]
    fn primary_181_packet_backpressure_170_resends_priority_expiry_and_flush_zero_loss()
    -> Result<()> {
        use std::net::Ipv4Addr;

        let key = ChaCha20Poly1305::new((&[0x44; 32]).into());
        let mut rtp = Rtp::new(key, 0x99887766)?;
        let start_seq = u16::MAX.wrapping_sub(90);
        rtp.sequence = start_seq;
        let base = Instant::now();
        let mut stats = Stats::default();
        let mut window = Window::default();

        // Inject 181-packet WouldBlock backpressure across u16 sequence wraparound.
        let mut audio_sink = ScriptedSink::new(SendOutcome::WouldBlock);
        let mut expected_packets = Vec::with_capacity(181);
        for i in 0..181_u64 {
            let t_enc = base + Duration::from_millis(i * 8);
            // Packets 0..50 expire earlier (t_enc + 400 ms), packets 50..181 remain viable longer.
            let deadline = t_enc + Duration::from_millis(400);
            let mut buf = [0; PACKET_BYTES];
            let (seq, ext) = rtp.encode_into(
                rtp_timestamp(i * FRAMES as u64),
                &[((i % 251) as u8 + 1); PCM_BYTES],
                t_enc,
                deadline,
                &mut buf,
            )?;
            expected_packets.push((seq, buf));
            rtp.submit_primary(
                &mut audio_sink,
                seq,
                ext,
                t_enc,
                deadline,
                true,
                &buf,
                &mut stats,
                &mut window,
            )?;
        }
        assert_eq!(stats.primary_attempted, 181);
        assert_eq!(stats.sent, 0);
        // By packet 180 (t = 1440 ms), earlier packets whose deadline (i*8 + 400 ms) < 1440 ms have expired!
        // Specifically i*8 + 400 < 1440 => i < 130 (0..=129 = 130 packets expired), 51 packets still viable in queue!
        assert_eq!(stats.primary_expired, 130);
        assert_eq!(stats.primary_unsent_would_block, 130);
        assert_eq!(rtp.pending_primary.len(), 51);
        assert_eq!(
            stats.primary_attempted,
            stats.sent + stats.primary_unsent_total() + rtp.pending_primary.len() as u64
        );

        // Now inject 170 resend requests while pending_primary is STILL non-empty:
        // live resends must be served ahead of stale replies, and stale replies must yield while primary is pending!
        let sender_control = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let receiver_control = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        sender_control.connect(receiver_control.local_addr()?)?;
        sender_control.set_nonblocking(true)?;
        let [hi, lo] = start_seq.to_be_bytes();
        receiver_control.send_to(
            &[0x80, 0xd5, 0, 1, hi, lo, 0, 170],
            sender_control.local_addr()?,
        )?;

        let mut control_sink = ScriptedSink::new(SendOutcome::Sent);
        let poll_now = base + Duration::from_millis(180 * 8);
        let resend_while_backpressured = rtp.resend_bounded_with_sink(
            &sender_control,
            &mut control_sink,
            &mut window,
            10_000,
            poll_now,
            256,
            Duration::from_secs(1),
        )?;
        stats.record_resend(resend_while_backpressured);
        assert_eq!(resend_while_backpressured.requested_raw, 170);
        // Only the live packets among 0..170 (indices 130..170 = 40 live packets) should be sent while primary is pending;
        // stale packets (0..130) must be deferred so they never compete with viable primary packets!
        assert_eq!(resend_while_backpressured.live_demand, 40);
        assert_eq!(resend_while_backpressured.sent, 40);
        assert_eq!(resend_while_backpressured.stale_unique, 0);
        assert_eq!(rtp.pending_resends.len(), 130);

        // Now drain the remaining 51 viable primary packets when audio socket becomes writable.
        audio_sink.default_outcome = SendOutcome::Sent;
        let drained = rtp.drain_pending_primary(
            &mut audio_sink,
            poll_now,
            &mut stats,
            &mut window,
            64,
            Duration::from_secs(1),
        )?;
        assert_eq!(drained.sent_now, 51);
        assert_eq!(drained.delayed_sent, 51);
        assert!(rtp.pending_primary.is_empty());
        assert_eq!(audio_sink.sent_packets.len(), 51);
        // Verify exact ciphertext/nonce of the 51 viable drained packets.
        for (idx, (_, expected_pkt)) in expected_packets[130..181].iter().enumerate() {
            assert_eq!(audio_sink.sent_packets[idx].as_slice(), expected_pkt);
        }
        assert_eq!(stats.sent, 51);
        assert_eq!(stats.primary_unsent_total(), 130);
        assert_eq!(
            stats.primary_attempted,
            stats.sent + stats.primary_unsent_total()
        );

        // Now test repeated retry failure on stale resends: inject 3 WouldBlock failures on control socket
        // and verify stale_unique counts each packet once while stale_retries counts the retry attempts!
        control_sink.sent_packets.clear();
        control_sink.default_outcome = SendOutcome::WouldBlock;
        for _ in 0..3 {
            let r = rtp.resend_bounded_with_sink(
                &sender_control,
                &mut control_sink,
                &mut window,
                10_010,
                poll_now + Duration::from_millis(10),
                64,
                Duration::from_secs(1),
            )?;
            stats.record_resend(r);
        }
        assert_eq!(window.resend_stale_unique, 1);
        assert_eq!(window.resend_stale_retries, 2);
        assert_eq!(
            window.resend_stale,
            window.resend_stale_unique + window.resend_stale_retries
        );
        assert_eq!(window.resend_udp_unsent, 3);

        // Finally verify FLUSH cleanly clears remaining pending_primary with zero accounting loss and preserves nonce!
        audio_sink.default_outcome = SendOutcome::WouldBlock;
        let nonce_before_flush = rtp.nonce;
        for j in 0..5_u64 {
            let t = poll_now + Duration::from_millis(50 + j * 8);
            let mut buf = [0; PACKET_BYTES];
            let (seq, ext) = rtp.encode_into(
                rtp_timestamp((200 + j) * FRAMES as u64),
                &[0x77; PCM_BYTES],
                t,
                t + Duration::from_millis(400),
                &mut buf,
            )?;
            rtp.submit_primary(
                &mut audio_sink,
                seq,
                ext,
                t,
                t + Duration::from_millis(400),
                true,
                &buf,
                &mut stats,
                &mut window,
            )?;
        }
        assert_eq!(rtp.pending_primary.len(), 5);
        let cleared = rtp.clear_pending_primary(&mut stats, &mut window);
        assert_eq!(cleared, 5);
        rtp.reset_epoch_preserve_nonce();
        assert!(rtp.pending_primary.is_empty());
        assert!(rtp.pending_resends.is_empty());
        assert_eq!(rtp.nonce, nonce_before_flush + 5);
        assert!(rtp.first);
        assert_eq!(
            stats.primary_attempted,
            stats.sent + stats.primary_unsent_total()
        );
        assert_eq!(
            window.primary_attempted,
            window.sent_packets + window.udp_unsent_packets
        );
        assert_eq!(
            window.udp_unsent_packets,
            window.primary_unsent_would_block
                + window.primary_unsent_interrupted
                + window.primary_unsent_other
        );
        Ok(())
    }

    #[test]
    fn primary_queue_enforces_bounded_capacity_and_interrupted_expiry_error_kind() -> Result<()> {
        let key = ChaCha20Poly1305::new((&[0x77; 32]).into());
        let mut rtp = Rtp::new(key, 0x11112222)?;
        rtp.sequence = 100;
        let base = Instant::now();
        let mut stats = Stats::default();
        let mut window = Window::default();

        // 1. Exhaust Interrupted micro-budget -> queued with Interrupted kind -> expires -> counted under primary_unsent_interrupted.
        let mut intr_sink = ScriptedSink::new(SendOutcome::Interrupted);
        let mut buf = [0; PACKET_BYTES];
        let deadline0 = base + Duration::from_millis(20);
        let (seq0, ext0) = rtp.encode_into(
            rtp_timestamp(0),
            &[0x12; PCM_BYTES],
            base,
            deadline0,
            &mut buf,
        )?;
        rtp.submit_primary(
            &mut intr_sink,
            seq0,
            ext0,
            base,
            deadline0,
            true,
            &buf,
            &mut stats,
            &mut window,
        )?;
        assert_eq!(intr_sink.attempts, PRIMARY_INTERRUPTED_MAX_RETRIES + 1);
        assert_eq!(rtp.pending_primary.len(), 1);
        let exp = rtp.expire_pending_primary(
            deadline0 + Duration::from_millis(1),
            &mut stats,
            &mut window,
        );
        assert_eq!(exp.expired, 1);
        assert_eq!(exp.unsent_interrupted, 1);
        assert_eq!(stats.primary_unsent_interrupted, 1);
        assert_eq!(stats.primary_expired, 1);
        assert!(rtp.pending_primary.is_empty());

        // 2. Push MAX_PENDING_PRIMARY + 10 non-expired WouldBlock packets: queue stays strictly bounded at MAX_PENDING_PRIMARY.
        let mut wb_sink = ScriptedSink::new(SendOutcome::WouldBlock);
        let far_deadline = base + Duration::from_secs(30);
        let total = MAX_PENDING_PRIMARY + 10;
        for i in 1..=total as u64 {
            let mut pkt = [0; PACKET_BYTES];
            let (seq, ext) = rtp.encode_into(
                rtp_timestamp(i * FRAMES as u64),
                &[0x34; PCM_BYTES],
                base,
                far_deadline,
                &mut pkt,
            )?;
            rtp.submit_primary(
                &mut wb_sink,
                seq,
                ext,
                base,
                far_deadline,
                false,
                &pkt,
                &mut stats,
                &mut window,
            )?;
        }
        assert_eq!(rtp.pending_primary.len(), MAX_PENDING_PRIMARY);
        assert_eq!(stats.primary_unsent_would_block, 10);
        assert_eq!(
            stats.primary_attempted,
            stats.sent + stats.primary_unsent_total() + rtp.pending_primary.len() as u64
        );
        rtp.clear_pending_primary(&mut stats, &mut window);
        assert_eq!(
            stats.primary_attempted,
            stats.sent + stats.primary_unsent_total()
        );
        Ok(())
    }

    #[test]
    fn stall_and_delayed_flush_matrix_prevents_flush_storms_across_empty_and_full_queues()
    -> Result<()> {
        let frames_for_ms = |ms: u64| ms * u64::from(RATE) / 1_000;

        // 1. Separate capture starvation from transport timeline loss across 35/120/242/500/1790/2100 ms
        //    with BOTH empty (Some(0)) and full (Some(13_230)) capture queues.
        let buf_400 = SendBuffer::new(70, 400, Some(Adaptive::default()), None);
        let slack_400 = buf_400.usable_render_slack_frames(); // ~392 ms
        for queue in [Some(0_u64), Some(13_230_u64)] {
            for recoverable_ms in [35_u64, 120, 242] {
                assert_eq!(
                    classify_stall(frames_for_ms(recoverable_ms), slack_400, queue),
                    StallAction::CatchUpBounded,
                    "empty or full queue must NOT force FLUSH for {recoverable_ms} ms stall at 400 ms buffer"
                );
            }
            for sustained_ms in [500_u64, 1_790, 2_100] {
                assert_eq!(
                    classify_stall(frames_for_ms(sustained_ms), slack_400, queue),
                    StallAction::Reanchor,
                    "sustained {sustained_ms} ms stall exceeding render slack must trigger coordinated re-anchor"
                );
            }
        }

        // At 60 ms buffer (~52 ms slack), 35 ms with EMPTY queue still recovers without FLUSH!
        let buf_60 = SendBuffer::new(70, 60, Some(Adaptive::default()), None);
        assert_eq!(
            classify_stall(
                frames_for_ms(35),
                buf_60.usable_render_slack_frames(),
                Some(0)
            ),
            StallAction::CatchUpBounded
        );

        // 2. Coordinated re-anchor with delayed FLUSH (60 ms, 180 ms, 350 ms, 600 ms) across
        //    empty and full queues must produce ZERO back-to-back FLUSH storms!
        let origin = Instant::now();
        for (stall_ms, flush_delay_ms, cap_avail) in [
            (500_u64, 60_u64, Some(0_usize)),
            (1_790, 180, Some(0)),
            (2_100, 350, Some(crate::capture::TARGET)),
            (1_790, 600, Some(0)),
        ] {
            let mut guard = ReanchorGuard::default();
            let mut rtp = Rtp::new(ChaCha20Poly1305::new((&[0x66; 32]).into()), 0x12345678)?;
            rtp.sequence = u16::MAX;
            let _pre = rtp.packet(rtp_timestamp(0), &[0x11; PCM_BYTES])?;
            let nonce_before = rtp.nonce;

            let mut frame = FRAMES as u64;
            let stall_elapsed = Duration::from_millis(stall_ms);
            let stall_now = origin + stall_elapsed;
            assert_eq!(guard.evaluate(stall_now), ReanchorDecision::Allow);

            // Compute coordinated future anchor accounting for FLUSH lead + capture prefill.
            let target_frame = compute_reanchor_frame(
                stall_elapsed,
                frame,
                buf_400.lag_frames,
                cap_avail,
                guard.expected_flush_duration(),
            );
            assert_eq!(target_frame % FRAMES as u64, 0);
            assert!(target_frame > frame);
            let due_at_stall = duration_to_frames(stall_elapsed).saturating_sub(buf_400.lag_frames);
            assert!(
                target_frame > due_at_stall,
                "coordinated anchor must target a viable future timestamp ahead of current due frame"
            );
            if cap_avail == Some(0) {
                let full_target = compute_reanchor_frame(
                    stall_elapsed,
                    frame,
                    buf_400.lag_frames,
                    Some(crate::capture::TARGET),
                    guard.expected_flush_duration(),
                );
                assert!(
                    target_frame >= full_target,
                    "empty queue anchor must include capture prefill lead"
                );
            }

            // Perform ONE FLUSH and preserve monotonic nonce across sequence wraparound (u16::MAX -> 0).
            rtp.reset_epoch_preserve_nonce();
            frame = target_frame;
            let post_flush_now = stall_now + Duration::from_millis(flush_delay_ms);
            guard.record_reanchor(post_flush_now, Duration::from_millis(flush_delay_ms));

            // Re-evaluate monotonic time immediately after delayed FLUSH: MUST NOT storm!
            let post_elapsed = post_flush_now.duration_since(origin);
            let post_due = duration_to_frames(post_elapsed).saturating_sub(buf_400.lag_frames);
            let post_behind = post_due.saturating_sub(frame);
            let post_action = classify_stall(post_behind, slack_400, Some(0));
            if post_action == StallAction::Reanchor {
                assert_eq!(
                    guard.evaluate(post_flush_now),
                    ReanchorDecision::SuppressStabilizing,
                    "extreme delayed FLUSH ({flush_delay_ms} ms) must suppress back-to-back FLUSH storm"
                );
            } else {
                // For 60/180/350 ms delayed FLUSH, future anchor + slack keeps post_action OnTime or CatchUpBounded!
                assert_ne!(post_action, StallAction::Reanchor);
            }

            // First post-FLUSH packet wraps sequence cleanly, restores marker 0xe0, and keeps nonce monotonic.
            let p_after = rtp.packet(rtp_timestamp(frame), &[0x22; PCM_BYTES])?;
            assert_eq!(p_after[1], 0xe0);
            assert_eq!(u16::from_be_bytes([p_after[2], p_after[3]]), 0);
            assert_eq!(
                u64::from_le_bytes(p_after[PACKET_BYTES - 8..].try_into()?),
                nonce_before
            );
        }

        // 3. Genuine repeated transport failures escalate to bounded reconnect after 3 re-anchors in 15 s.
        let mut guard = ReanchorGuard::default();
        let mut t = origin;
        for attempt in 0..REANCHOR_MAX_IN_WINDOW {
            assert_eq!(
                guard.evaluate(t),
                ReanchorDecision::Allow,
                "re-anchor #{attempt} after stabilization should be allowed"
            );
            guard.record_reanchor(t, Duration::from_millis(120));
            // Immediate retry during stabilization must be suppressed (zero FLUSH storm).
            assert_eq!(
                guard.evaluate(t + Duration::from_millis(50)),
                ReanchorDecision::SuppressStabilizing
            );
            for _ in 0..REANCHOR_STABLE_PACKETS {
                guard.on_packet_sent();
            }
            t += REANCHOR_MIN_INTERVAL + Duration::from_millis(100);
        }
        assert_eq!(
            guard.evaluate(t),
            ReanchorDecision::EscalateReconnect,
            "repeated sustained failures within escalation window must escalate to bounded reconnect"
        );
        Ok(())
    }
}
