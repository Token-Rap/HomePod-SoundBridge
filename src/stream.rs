// RTP timeline based on GeoAtom/HomePodCast v1.2.3 (MIT, Geo Gu), and
// AirPlay 2 control messages based on pyatv (MIT, Pierre Ståhl).
use std::io::{Cursor, ErrorKind};
use std::net::{IpAddr, SocketAddr, UdpSocket};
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

use crate::adaptive::{Adaptive, Ping};
use crate::capture::{
    Capture, FRAMES, FrameRead, Framer, GROW_FLOOR, PCM_BYTES, RATE, sample_bytes,
};
use crate::channel::{Channel, Message, derive, nonce, random, success};
use crate::diagnostics::{self, Mode, Phase, Trace, Window};
use crate::discovery::Device;
use crate::pairing::{self, Credentials};
use crate::realtime::{RealtimeAudioGuard, TimerResolution};
use crate::state::{BufferMode, Config, DEFAULT_BUFFER_MS, Log};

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
const QUIET_TONE_FRAMES: u64 = RATE as u64 * 3 / 2;
const QUIET_READY_TIMEOUT: Duration = Duration::from_millis(2_250);
const QUIET_DRAIN: Duration = Duration::from_secs(1);
const QUIET_PEAK: f32 = 0.031_622_78;
const PACKET_BYTES: usize = 12 + PCM_BYTES + 16 + 8;
const RETRANSMIT_BACKLOG: usize = 1_024;
const MAX_RESEND_DATAGRAMS_PER_POLL: usize = 64;
const MAX_RESEND_COUNT: u16 = 128;
const MAX_RESEND_PACKETS_PER_POLL: u64 = 128;
const FEEDBACK: Duration = Duration::from_secs(2);
const GROW_STEP_FRAMES: u64 = 4;
const PLIST: &[(&str, &str)] = &[("Content-Type", "application/x-apple-binary-plist")];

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

fn dict<const N: usize>(values: [(&str, Value); N]) -> Dictionary {
    values
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
}

fn plist_reply(message: Message) -> Result<Dictionary> {
    Value::from_reader(Cursor::new(message.body))
        .context("decode receiver plist")?
        .into_dictionary()
        .context("receiver plist is not a dictionary")
}

fn plist_body(dictionary: Dictionary) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    Value::Dictionary(dictionary).to_writer_binary(&mut bytes)?;
    Ok(bytes)
}

fn port(dictionary: &Dictionary, name: &str) -> Result<u16> {
    dictionary
        .get(name)
        .and_then(Value::as_unsigned_integer)
        .and_then(|v| u16::try_from(v).ok())
        .filter(|v| *v != 0)
        .with_context(|| format!("invalid receiver {name}"))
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

struct Worker {
    stop: Arc<AtomicBool>,
    errors: mpsc::Receiver<String>,
    handle: Option<JoinHandle<()>>,
}

impl Worker {
    fn start(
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

    fn check(&self, name: &str) -> Result<()> {
        match self.errors.try_recv() {
            Ok(message) => bail!("{name}: {message}"),
            Err(mpsc::TryRecvError::Disconnected) => bail!("{name} thread exited"),
            Err(mpsc::TryRecvError::Empty) => Ok(()),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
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
    requests: Arc<AtomicU64>,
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
                    let received = clock.ntp(Instant::now());
                    if let Some(reply) =
                        timing_response(&input[..count], received, clock.ntp(Instant::now()))
                    {
                        socket
                            .send_to(&reply, sender)
                            .context("send timing reply")?;
                        requests.fetch_add(1, Ordering::Relaxed);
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

struct ControlSession {
    channel: Channel,
    session: Option<String>,
    log: Log,
}

impl Drop for ControlSession {
    fn drop(&mut self) {
        if let Some(session) = &self.session {
            let result = self
                .channel
                .request("TEARDOWN", None, &[("Session", session)], &[])
                .and_then(|response| success(response, "TEARDOWN"));
            match result {
                Ok(_) => self.log.write("AirPlay TEARDOWN accepted"),
                Err(error) => self.log.write(format!("AirPlay TEARDOWN: {error:#}")),
            }
        }
    }
}

struct Receiver {
    timing: Worker,
    events: Worker,
    feedback: Worker,
    timing_count: Arc<AtomicU64>,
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
            if let Some(volume) =
                receiver_volume_db(&secure_info).or_else(|| receiver_volume_db(&info))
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

        let local = channel.local_ip()?;
        let peer = device.address.ip();
        let session_id = channel.session_id;
        let mut rtsp = ControlSession {
            channel,
            session: None,
            log: log.clone(),
        };
        let timing_count = Arc::new(AtomicU64::new(0));
        let clock = Clock::new()?;
        let (timing_port, timing) = start_timing(local, peer, clock, timing_count.clone())?;
        let control = UdpSocket::bind(SocketAddr::new(local, 0))?;
        control.set_nonblocking(true)?;
        let mac = config.sender_id.as_bytes()[..6]
            .iter()
            .enumerate()
            .map(|(index, byte)| {
                let byte = if index == 0 { (byte & 0xfc) | 2 } else { *byte };
                format!("{byte:02X}")
            })
            .collect::<Vec<_>>()
            .join(":");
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
        let feedback = Worker::start("airplay-feedback", move |stop| {
            while !stop.load(Ordering::Relaxed) {
                let response = rtsp.channel.request("POST", Some("/feedback"), &[], &[])?;
                let status = response.status()?;
                ensure!(
                    status < 400 || matches!(status, 404 | 405 | 501),
                    "AirPlay feedback status {status}"
                );
                thread::park_timeout(FEEDBACK);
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
            timing_count,
            control,
            audio,
            clock,
            render_ms,
            rtp,
        })
    }

    fn check(&self) -> Result<()> {
        self.timing.check("AirPlay NTP timing")?;
        self.events.check("AirPlay event channel")?;
        self.feedback.check("AirPlay control channel")
    }
}

#[derive(Clone)]
struct CachedPacket {
    sequence: u16,
    packet: [u8; PACKET_BYTES],
}

struct RetransmitCache {
    slots: Box<[Option<CachedPacket>]>,
}

impl RetransmitCache {
    fn new() -> Self {
        const { assert!(RETRANSMIT_BACKLOG.is_power_of_two()) };
        Self {
            slots: vec![None; RETRANSMIT_BACKLOG].into_boxed_slice(),
        }
    }

    fn insert(&mut self, sequence: u16, packet: [u8; PACKET_BYTES]) {
        self.slots[usize::from(sequence) & (RETRANSMIT_BACKLOG - 1)] =
            Some(CachedPacket { sequence, packet });
    }

    fn get(&self, sequence: u16) -> Option<&[u8; PACKET_BYTES]> {
        self.slots[usize::from(sequence) & (RETRANSMIT_BACKLOG - 1)]
            .as_ref()
            .filter(|entry| entry.sequence == sequence)
            .map(|entry| &entry.packet)
    }
}

struct Rtp {
    cipher: ChaCha20Poly1305,
    sequence: u16,
    nonce: u64,
    ssrc: u32,
    first: bool,
    backlog: RetransmitCache,
}

impl Rtp {
    fn new(cipher: ChaCha20Poly1305, ssrc: u32) -> Result<Self> {
        Ok(Self {
            cipher,
            sequence: u16::from_be_bytes(random()?),
            nonce: 0,
            ssrc,
            first: true,
            backlog: RetransmitCache::new(),
        })
    }

    fn packet(&mut self, time: u32, pcm: &[u8; PCM_BYTES]) -> Result<[u8; PACKET_BYTES]> {
        let mut packet = [0; PACKET_BYTES];
        packet[..2].copy_from_slice(&[0x80, if self.first { 0xe0 } else { 0x60 }]);
        packet[2..4].copy_from_slice(&self.sequence.to_be_bytes());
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
        self.backlog.insert(self.sequence, packet);
        self.sequence = self.sequence.wrapping_add(1);
        self.first = false;
        Ok(packet)
    }

    fn resend(&self, control: &UdpSocket, window: &mut Window, now: u64) -> Result<(u64, u64)> {
        let mut request = [0; 256];
        let mut requested = 0;
        let mut sent = 0;
        for _ in 0..MAX_RESEND_DATAGRAMS_PER_POLL {
            if requested >= MAX_RESEND_PACKETS_PER_POLL {
                break;
            }
            match control.recv(&mut request) {
                Ok(8) if request[0] >> 6 == 2 && request[1] & 0x7f == 0x55 => {
                    let start = u16::from_be_bytes([request[4], request[5]]);
                    let count = u16::from_be_bytes([request[6], request[7]]).min(MAX_RESEND_COUNT);
                    if count == 0 {
                        continue;
                    }
                    requested += u64::from(count);
                    window.resend_requests += 1;
                    window.resend_requested_packets += u64::from(count);
                    window.first_resend_ms.get_or_insert(now);
                    for offset in 0..count {
                        let seq = start.wrapping_add(offset);
                        if let Some(old) = self.backlog.get(seq) {
                            let mut reply = [0; PACKET_BYTES + 4];
                            reply[..2].copy_from_slice(&[0x80, 0xd6]);
                            reply[2..4].copy_from_slice(&seq.to_be_bytes());
                            reply[4..].copy_from_slice(old);
                            match send_datagram(control, &reply) {
                                Ok(true) => {
                                    sent += 1;
                                    window.resend_sent += 1;
                                }
                                Ok(false) => window.resend_udp_unsent += 1,
                                Err(error) => {
                                    window.resend_udp_unsent += 1;
                                    return Err(error);
                                }
                            }
                        } else {
                            window.resend_unavailable += 1;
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
        Ok((requested, sent))
    }
}

fn send_datagram(socket: &UdpSocket, bytes: &[u8]) -> Result<bool> {
    match socket.send(bytes) {
        Ok(sent) => {
            ensure!(sent == bytes.len(), "partial AirPlay UDP datagram");
            Ok(true)
        }
        Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
            Ok(false)
        }
        Err(err) => Err(err).context("send AirPlay UDP datagram"),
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

    fn lag_for(deadline_ms: u32, ms: u32) -> u64 {
        u64::from(deadline_ms.saturating_sub(ms)) * u64::from(RATE) / 1_000
    }

    fn buffer_ms(&self, lag_frames: u64) -> u32 {
        self.deadline_ms - ((lag_frames * 1_000 + u64::from(RATE) / 2) / u64::from(RATE)) as u32
    }

    fn actual_ms(&self) -> u32 {
        self.buffer_ms(self.lag_frames)
    }

    fn update(&mut self, now: Instant, late: Duration, window: &mut Window) -> Option<u32> {
        let automatic = self.automatic.as_mut()?;
        if let Some(ping) = &self.ping {
            for (at, ms) in ping.samples.try_iter() {
                automatic.rtt(at, ms);
                window.rtt(ms);
            }
        }
        let ms = automatic.update(now, late);
        let target_lag = Self::lag_for(self.deadline_ms, ms);
        let changed = target_lag != self.target_lag;
        self.target_lag = target_lag;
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
            let step = (self.lag_frames - self.target_lag).min(GROW_STEP_FRAMES);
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
        match (self, config.buffer_mode) {
            (Self::QuietTone, _) => Mode::Tone,
            (Self::Loopback, BufferMode::Auto) => Mode::Auto,
            (Self::Loopback, BufferMode::Manual) => Mode::Manual,
        }
    }
}

pub enum StreamEvent {
    Ready(u32),
    Buffer(u32),
}

#[derive(Debug, Default)]
pub struct Stats {
    pub sent: u64,
    pub nonzero: u64,
    pub timing: u64,
    pub sync: u64,
    missed: u64,
    requested: u64,
    resent: u64,
}

#[derive(Clone, Copy)]
pub struct Runtime<'a> {
    pub stop: &'a AtomicBool,
    pub log: &'a Log,
    pub trace: &'a Trace,
}

#[derive(Debug)]
struct CaptureInterrupted;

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
    let capture = if matches!(source, Source::Loopback) {
        Some(Capture::start(runtime.log).inspect_err(|_| {
            runtime.trace.event(Phase::CaptureStartFailed, None);
        })?)
    } else {
        None
    };
    run_session(
        device,
        config,
        credentials,
        source,
        runtime,
        capture.as_ref(),
        status,
    )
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
    let ms = match source {
        Source::Loopback if auto => DEFAULT_BUFFER_MS,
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
    let buffer = SendBuffer::new(receiver.render_ms, ms, auto.then(Adaptive::default), ping);
    if let Some(capture) = capture {
        capture.prepare_for_stream();
    }
    let mut statistics = Stats::default();
    let mut metrics = Metrics::new(capture, &buffer);
    trace.event(Phase::Streaming, None);
    let result = receiver.pump(
        buffer,
        capture,
        runtime,
        &mut statistics,
        &mut metrics,
        status,
    );
    metrics.flush(Instant::now(), capture, trace);
    let phase = match &result {
        _ if stop.load(Ordering::Relaxed) => Phase::Stopped,
        Ok(()) => Phase::Completed,
        Err(error) if error.is::<CaptureInterrupted>() => Phase::CaptureDisconnected,
        Err(_) => Phase::TransportDisconnected,
    };
    trace.event(phase, None);
    statistics.timing = receiver.timing_count.load(Ordering::Relaxed);
    log.write(format!(
        "AirPlay transport: {statistics:?}, capture={:?}",
        capture.map(Capture::counters)
    ));
    // Stop feedback and tear down this RTSP session while its event and timing channels still exist.
    drop(receiver.feedback);
    result.map(|()| statistics)
}

struct Metrics {
    start: Instant,
    last_capture: (u64, u64, u64, u64),
    window: Window,
}

impl Metrics {
    fn new(capture: Option<&Capture>, buffer: &SendBuffer) -> Self {
        Self {
            start: Instant::now(),
            last_capture: capture.map(Capture::counters).unwrap_or_default(),
            window: Window {
                start_ms: diagnostics::utc_ms(),
                buffer_actual_ms: buffer.actual_ms(),
                buffer_target_ms: buffer.buffer_ms(buffer.target_lag),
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
        let current = capture.map(Capture::counters).unwrap_or_default();
        self.window.duration_ms = (now - self.start).as_millis() as u64;
        self.window.capture_frames = current.0 - self.last_capture.0;
        self.window.queue_dropped_frames = current.2 - self.last_capture.2;
        self.window.capture_discontinuities = current.3 - self.last_capture.3;
        let next = Window {
            start_ms: diagnostics::utc_ms(),
            buffer_actual_ms: self.window.buffer_actual_ms,
            buffer_target_ms: self.window.buffer_target_ms,
            ..Window::default()
        };
        trace.window(std::mem::replace(&mut self.window, next));
        self.start = now;
        self.last_capture = current;
    }

    fn capture_packet(&mut self, read: FrameRead, nonzero: bool, startup: bool, at: u64) {
        let Window {
            queue_min_frames,
            queue_max_frames,
            ..
        } = &mut self.window;
        *queue_min_frames =
            Some(queue_min_frames.map_or(read.available, |min| min.min(read.available)));
        *queue_max_frames =
            Some(queue_max_frames.map_or(read.available, |max| max.max(read.available)));
        match (read.padded, startup, nonzero) {
            (true, true, _) => self.window.startup_padding_packets += 1,
            (true, false, _) => {
                self.window.padding_packets += 1;
                self.window.first_padding_ms.get_or_insert(at);
            }
            (false, _, false) => self.window.silent_capture_packets += 1,
            (false, _, true) => self.window.nonzero_capture_packets += 1,
        }
    }
}

impl Receiver {
    fn pump(
        &mut self,
        mut buffer: SendBuffer,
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
        let mut tone_start = None;
        let mut last_tone_sent: Option<Instant> = None;
        let mut pcm = [0; PCM_BYTES];
        let mut next_report = origin + Duration::from_secs(30);
        let mut next_adjust = origin + Duration::from_secs(1);
        let mut late = Duration::ZERO;
        let automatic = buffer.automatic.is_some();
        let mut shown = buffer.actual_ms();
        log.write(format!(
            "AirPlay scheduler: declared={DECLARED_MS} ms, network buffer={shown} ms, send lag={:.2} ms, automatic={automatic}, timer_1ms={}, realtime={}",
            buffer.sample_at(0).as_secs_f64() * 1_000.0,
            _timer.active(),
            _realtime.mode_label(),
        ));
        while !stop.load(Ordering::Relaxed) {
            self.check()?;
            let now = Instant::now();
            if trace.enabled() && now - metrics.start >= diagnostics::WINDOW {
                metrics.flush(now, capture, trace);
            }
            let elapsed = now.duration_since(origin);
            if elapsed > Duration::from_secs(8) && self.timing_count.load(Ordering::Relaxed) == 0 {
                bail!("receiver accepted RTSP but did not request NTP timing");
            }
            if now >= next_sync {
                let due = (elapsed.as_nanos() * u128::from(RATE) / 1_000_000_000) as u32;
                if send_datagram(
                    &self.control,
                    &sync_packet(stats.sync == 0, due, self.clock.ntp(now)),
                )? {
                    stats.sync += 1;
                    next_sync = now + Duration::from_secs(1);
                } else {
                    next_sync = now + Duration::from_millis(5);
                }
            }
            let at = metrics.at(now);
            let (requested, resent) = self.rtp.resend(&self.control, &mut metrics.window, at)?;
            stats.requested += requested;
            stats.resent += resent;
            if let Some(adaptive) = &mut buffer.automatic
                && requested != 0
            {
                adaptive.resend(Instant::now(), requested);
            }
            let now = Instant::now();
            let elapsed = now - origin;
            let at = metrics.at(now);
            let pre_adjust_sample_at = buffer.sample_at(frame);
            if automatic {
                late = late.max(elapsed.saturating_sub(pre_adjust_sample_at));
                if now >= next_adjust {
                    if let Some(target) = buffer.update(now, late, &mut metrics.window) {
                        log.write(format!(
                            "AirPlay automatic network buffer target={target} ms"
                        ));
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
                }
            }
            let due_frames = (elapsed.as_nanos() * u128::from(RATE) / 1_000_000_000)
                .saturating_sub(u128::from(buffer.lag_frames));
            // Allow smooth automatic recovery, skipping only for prolonged stalls.
            let skip_threshold = if automatic { 2 * RATE } else { RATE / 10 };
            if due_frames.saturating_sub(u128::from(frame)) > u128::from(skip_threshold) {
                let next = due_frames as u64 / FRAMES as u64 * FRAMES as u64;
                let missed = (next - frame) / FRAMES as u64;
                stats.missed += missed;
                metrics.window.skipped_packets += missed;
                frame = next;
            }
            let lag_delta = buffer.next_lag_delta(capture.map(Capture::available_frames));
            let sample_at = buffer.sample_at_with_delta(frame, lag_delta);
            if elapsed < sample_at {
                thread::sleep((sample_at - elapsed).min(Duration::from_millis(5)));
                continue;
            }
            buffer.apply_lag_delta(lag_delta);
            if lag_delta != 0 {
                metrics.window.buffer_actual_ms = buffer.actual_ms();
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
                            self.timing_count.load(Ordering::Relaxed),
                            stats.sync,
                            stats.sent
                        );
                        if stats.sync >= 2
                            && stats.sent * FRAMES as u64 >= QUIET_LEAD_FRAMES
                            && self.timing_count.load(Ordering::Relaxed) != 0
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
                                log.write(format!("AirPlay quiet tone drained for {} ms after the last nonzero packet", tail.as_millis()));
                                return Ok(());
                            }
                        }
                    }
                    None
                }
            };
            let timestamp = rtp_timestamp(frame);
            let packet = self.rtp.packet(timestamp, &pcm)?;
            let submit = trace.enabled().then(Instant::now);
            let sent = send_datagram(&self.audio, &packet);
            let nonzero = pcm.iter().any(|byte| *byte != 0);
            if let Some(read) = read {
                metrics.capture_packet(read, nonzero, elapsed < Duration::from_secs(1), at);
            }
            let window = &mut metrics.window;
            if let Some(submit) = submit {
                let deadline = pre_adjust_sample_at
                    + Duration::from_nanos(
                        u64::from(lag_delta.max(0) as u32) * 1_000_000_000 / u64::from(RATE),
                    );
                let schedule_us = elapsed
                    .saturating_sub(deadline)
                    .as_micros()
                    .min(u128::from(u32::MAX)) as u32;
                let submit_us = (submit - origin)
                    .saturating_sub(deadline)
                    .as_micros()
                    .min(u128::from(u32::MAX)) as u32;
                window.schedule_max_us = window.schedule_max_us.max(schedule_us);
                window.submit_max_us = window.submit_max_us.max(submit_us);
                if schedule_us >= 8_000 {
                    window.late_packets += 1;
                    window.first_late_ms.get_or_insert(at);
                }
            }
            match sent {
                Ok(true) => {
                    if stats.sent == 0 {
                        shown = buffer.actual_ms();
                        status(StreamEvent::Ready(shown));
                    }
                    stats.sent += 1;
                    window.sent_packets += 1;
                    if nonzero {
                        stats.nonzero += 1;
                        if capture.is_none() {
                            last_tone_sent = Some(Instant::now());
                        }
                    }
                }
                Ok(false) => window.udp_unsent_packets += 1,
                Err(error) => {
                    window.udp_unsent_packets += 1;
                    return Err(error);
                }
            }
            frame += FRAMES as u64;
            if now >= next_report {
                stats.timing = self.timing_count.load(Ordering::Relaxed);
                log.write(format!(
                    "AirPlay transport heartbeat: {stats:?}, capture={:?}",
                    capture.map(Capture::counters)
                ));
                next_report = now + Duration::from_secs(30);
            }
        }
        Ok(())
    }
}

fn rtp_timestamp(frame: u64) -> u32 {
    (frame as u32).wrapping_add(DECLARED_FRAMES)
}

fn quiet_tone(start: u64, pcm: &mut [u8; PCM_BYTES]) {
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

        // Send 560 packets (~4.47 seconds) so the earliest packets sit >4 seconds in the past
        // (well past the legacy 256-packet / 2.04-second eviction cliff) and wrap u16::MAX -> 0.
        let mut generated = Vec::with_capacity(560);
        for index in 0..560_u32 {
            let seq = start_seq.wrapping_add(index as u16);
            let packet = rtp.packet(index * FRAMES as u32, &[(index & 0xff) as u8; PCM_BYTES])?;
            generated.push((seq, packet));
        }

        let sender_control = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let receiver_control = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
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
        let (requested, sent) = rtp.resend(&sender_control, &mut window, 1_000)?;
        assert_eq!(requested, 30);
        assert_eq!(sent, 30);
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
        let (requested, sent) = rtp.resend(&sender_control, &mut burst_window, 2_000)?;
        assert_eq!(requested, 30);
        assert_eq!(sent, 30);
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
}
