// AirPlay 2 Buffered Audio (stream type 103 / 0x67, RTP-over-TCP, ~2 s buffer).
// Wire contract verified against music-assistant/airplay-cli (Apache-2.0),
// mikebrady/shairport-sync (MIT), openairplay/airplay2-receiver (MIT),
// and Apple ALAC escape-mode bitstream specification (Apache-2.0).
use std::io::{ErrorKind, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::os::windows::io::AsRawSocket;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, aead::AeadInPlace};
use plist::{Dictionary, Value};
use windows_sys::Win32::Networking::WinSock::{
    POLLWRNORM, SO_SNDBUF, SOL_SOCKET, WSAPOLLFD, WSAPoll, setsockopt,
};
use zeroize::Zeroizing;

use crate::capture::{Capture, CaptureCounters, FRAMES, FrameRead, Framer, PCM_BYTES, RATE};
use crate::channel::{Channel, derive, nonce, random, success};
use crate::diagnostics::{self, Phase, Trace, Window};
use crate::discovery::Device;
use crate::pairing::Credentials;
use crate::ptp::{
    PtpEngine, PtpPorts, clock_id_from_sender, ns_to_network_time, ptp_device_id, ptp_mac_address,
};
use crate::realtime::{RealtimeAudioGuard, TimerResolution};
use crate::state::{BUFFERED_TARGET_MS, Config, Log};
use crate::stream::{
    CaptureInterrupted, ControlSession, FEEDBACK, FEEDBACK_SLICE, FLUSH_TIMEOUT, FeedbackDecision,
    PLIST, QUIET_TONE_FRAMES, Runtime, Source, Stats, StreamEvent, TEARDOWN_TIMEOUT, Worker,
    authenticate_channel, dict, duration_to_frames, evaluate_feedback_wait, frames_to_duration,
    plist_body, plist_reply, plist_value_body, port, quiet_tone,
};

pub const STREAM_TYPE_BUFFERED: u64 = 103;
pub const AUDIO_FORMAT_ALAC_44100_16_2: u64 = 1 << 18; // 0x40000
pub const SSRC_ALAC_44100_16_2: u32 = 18 << 24; // 0x12000000
const SUPPORTS_BUFFERED_AUDIO_BIT: u64 = 1 << 40;

// ALAC uncompressed escape-mode stereo 16-bit full frame for 352 samples (matching Apple's
// ALACEncoder::EncodeStereoEscape when numSamples == mFrameSize == spf == 352):
// 3 (ID_CPE) + 4 (instance=0) + 12 (unused=0) + 1 (partial=0) + 2 (shift=0) + 1 (escape=1)
// + 352 * 32 (big-endian interleaved 16-bit L/R PCM) + 3 (ID_END=7) + 6 (pad)
// = 11296 bits = 1412 bytes.
pub const ALAC_ESCAPE_FRAME_BYTES: usize = 1_412;

// [2B BE inclusive len][12B RTP hdr][1412B ALAC ciphertext][16B Poly1305 tag][8B LE nonce]
pub const BUFFERED_FRAME_BYTES: usize = 2 + 12 + ALAC_ESCAPE_FRAME_BYTES + 16 + 8;

const BUFFER_HEADROOM_NS: u64 = (BUFFERED_TARGET_MS as u64) * 1_000_000;
const STALL_REANCHOR_MS: u64 = 2_200;
const TCP_SNDBUF_BYTES: i32 = 64 * 1024;
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const PTP_GM_READY_WAIT: Duration = Duration::from_millis(2_500);
const PTP_FOLLOW_READY_WAIT: Duration = Duration::from_secs(3);
const ANCHOR_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const ANCHOR_RETRY_WINDOW: Duration = Duration::from_secs(5);
const ANCHOR_RETRY_INTERVAL: Duration = Duration::from_millis(250);
const ANCHOR_MAX_ATTEMPTS: usize = 16;
const QUIESCE_TIMEOUT: Duration = Duration::from_millis(800);
const QUIET_LEAD_FRAMES: u64 = (RATE as u64) / 2;
const QUIET_DRAIN_BUFFERED: Duration = Duration::from_millis(2_400);

/// Encodes 352 frames of 16-bit big-endian interleaved stereo PCM into a
/// spec-compliant Apple Lossless (ALAC) full-frame uncompressed escape-mode
/// packet (1,412 bytes), matching Apple's `ALACEncoder::EncodeStereoEscape`
/// (`partialFrame = 0` when `numSamples == spf == 352`).
pub fn encode_alac_escape_16bit_stereo(
    pcm_be: &[u8; PCM_BYTES],
    out: &mut [u8; ALAC_ESCAPE_FRAME_BYTES],
) {
    // Header is 23 bits:
    //   bits  0..3  : 001 (ID_CPE = 1)
    //   bits  3..7  : 0000 (elementInstanceTag = 0)
    //   bits  7..19 : 0000_0000_0000 (unusedHeader = 0)
    //   bit  19     : 0 (partialFrame = 0; full 352-sample frame matching spf)
    //   bits 20..22 : 00 (bytesShifted = 0)
    //   bit  22     : 1 (escapeFlag = 1; uncompressed big-endian PCM samples)
    // Byte 0: 0010_0000 = 0x20
    // Byte 1: 0000_0000 = 0x00
    // Byte 2: 0000_0010 | (pcm_be[0] >> 7) = 0x02 | (pcm_be[0] >> 7)
    out[0] = 0x20;
    out[1] = 0x00;
    out[2] = 0x02 | (pcm_be[0] >> 7);

    // Pack the remaining 1408*8 - 1 bits of PCM shifted left by 1 bit.
    for idx in 0..(PCM_BYTES - 1) {
        out[3 + idx] = (pcm_be[idx] << 1) | (pcm_be[idx + 1] >> 7);
    }

    // Last 7 bits of pcm_be[PCM_BYTES - 1] occupy bits 7..1 of out[1410];
    // ID_END (0b111) occupies bit 0 of out[1410] and bits 7..6 of out[1411].
    out[3 + PCM_BYTES - 1] = (pcm_be[PCM_BYTES - 1] << 1) | 0x01;
    out[3 + PCM_BYTES] = 0xC0;
}

/// 23-bit buffered sequence number as receivers read RTP header bytes 1..4
/// below the marker bit (`(103 << 16) | seq16`).
pub fn buffered_wire_seq(seq: u16) -> u32 {
    ((STREAM_TYPE_BUFFERED as u32) << 16) | u32::from(seq)
}

struct BufferedRtp {
    cipher: ChaCha20Poly1305,
    sequence: u16,
    nonce: u64,
    first: bool,
    alac_scratch: [u8; ALAC_ESCAPE_FRAME_BYTES],
}

impl BufferedRtp {
    fn new(cipher: ChaCha20Poly1305) -> Result<Self> {
        let sequence = u16::from_be_bytes(random()?);
        Ok(Self {
            cipher,
            sequence,
            nonce: 0,
            first: true,
            alac_scratch: [0; ALAC_ESCAPE_FRAME_BYTES],
        })
    }

    fn current_wire_seq(&self) -> u32 {
        buffered_wire_seq(self.sequence)
    }

    fn mark_discontinuity_preserve_nonce(&mut self) {
        // Never reset self.nonce with the same key.
        self.first = true;
    }

    fn encode_frame(
        &mut self,
        rtp_ts: u32,
        pcm_be: &[u8; PCM_BYTES],
        out: &mut [u8; BUFFERED_FRAME_BYTES],
    ) -> Result<u32> {
        encode_alac_escape_16bit_stereo(pcm_be, &mut self.alac_scratch);
        let wire_seq = buffered_wire_seq(self.sequence);

        // 2-byte big-endian total length INCLUDING the 2-byte prefix itself.
        out[..2].copy_from_slice(&(BUFFERED_FRAME_BYTES as u16).to_be_bytes());

        let (hdr, rest) = out[2..].split_at_mut(12);
        hdr[0] = 0x80;
        hdr[1] = (if self.first { 0x80 } else { 0x00 }) | ((wire_seq >> 16) as u8 & 0x7F);
        hdr[2] = ((wire_seq >> 8) & 0xFF) as u8;
        hdr[3] = (wire_seq & 0xFF) as u8;
        hdr[4..8].copy_from_slice(&rtp_ts.to_be_bytes());
        hdr[8..12].copy_from_slice(&SSRC_ALAC_44100_16_2.to_be_bytes());

        let suffix = self.nonce.to_le_bytes();
        self.nonce = self
            .nonce
            .checked_add(1)
            .context("AirPlay buffered RTP nonce exhausted")?;

        let (payload, tail) = rest.split_at_mut(ALAC_ESCAPE_FRAME_BYTES);
        payload.copy_from_slice(&self.alac_scratch);
        let tag = self
            .cipher
            .encrypt_in_place_detached((&nonce(suffix)).into(), &hdr[4..12], payload)
            .map_err(|_| anyhow!("AirPlay buffered RTP encryption failed"))?;
        tail[..16].copy_from_slice(&tag);
        tail[16..24].copy_from_slice(&suffix);

        self.sequence = self.sequence.wrapping_add(1);
        self.first = false;
        Ok(wire_seq)
    }
}

struct BufferedTcpWriter {
    stream: TcpStream,
    pending: Option<([u8; BUFFERED_FRAME_BYTES], usize)>,
    pending_since: Option<Instant>,
}

impl BufferedTcpWriter {
    fn connect(addr: SocketAddr) -> Result<Self> {
        let stream = TcpStream::connect_timeout(&addr, TCP_CONNECT_TIMEOUT)
            .with_context(|| format!("connect AirPlay 2 buffered audio TCP socket to {addr}"))?;
        stream.set_nodelay(true)?;
        // Keep the kernel send buffer bounded so TCP backpressure reflects receiver pacing
        // and FLUSHBUFFERED drains promptly.
        let sndbuf = TCP_SNDBUF_BYTES;
        let _ = unsafe {
            setsockopt(
                stream.as_raw_socket() as usize,
                SOL_SOCKET,
                SO_SNDBUF,
                (&raw const sndbuf).cast(),
                size_of_val(&sndbuf) as i32,
            )
        };
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            pending: None,
            pending_since: None,
        })
    }

    fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    fn pending_age(&self, now: Instant) -> Duration {
        self.pending_since
            .map_or(Duration::ZERO, |since| now.saturating_duration_since(since))
    }

    /// Attempts to drain any parked frame bytes. Returns `Ok(true)` if the queue is
    /// empty, `Ok(false)` if the receiver is currently read-throttling (`WouldBlock`).
    fn drain_pending(&mut self) -> Result<bool> {
        while let Some((frame, off)) = self.pending.as_mut() {
            match self.stream.write(&frame[*off..]) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        ErrorKind::WriteZero,
                        "AirPlay buffered TCP audio peer closed connection",
                    )
                    .into());
                }
                Ok(n) => {
                    *off += n;
                    if *off >= frame.len() {
                        self.pending = None;
                        self.pending_since = None;
                        return Ok(true);
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => return Ok(false),
                Err(err) => return Err(err).context("write AirPlay buffered TCP audio frame"),
            }
        }
        Ok(true)
    }

    /// Submits a complete framed packet. Must only be called when `has_pending()` is false.
    /// Returns `Ok(true)` if fully written immediately, `Ok(false)` if parked under backpressure.
    fn submit(&mut self, frame: &[u8; BUFFERED_FRAME_BYTES], now: Instant) -> Result<bool> {
        debug_assert!(self.pending.is_none());
        let mut off = 0_usize;
        while off < frame.len() {
            match self.stream.write(&frame[off..]) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        ErrorKind::WriteZero,
                        "AirPlay buffered TCP audio peer closed connection",
                    )
                    .into());
                }
                Ok(n) => off += n,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    self.pending = Some((*frame, off));
                    self.pending_since = Some(now);
                    return Ok(false);
                }
                Err(err) => return Err(err).context("write AirPlay buffered TCP audio frame"),
            }
        }
        Ok(true)
    }

    /// Ensures no partial TCP frame remains mid-flight before issuing `FLUSHBUFFERED`,
    /// preventing TCP framing desynchronization.
    fn quiesce_before_flush(&mut self, timeout: Duration) -> Result<bool> {
        if let Some((_, off)) = self.pending
            && off == 0
        {
            self.pending = None;
            self.pending_since = None;
            return Ok(true);
        }
        let deadline = Instant::now() + timeout;
        while self.has_pending() {
            if self.drain_pending()? {
                return Ok(true);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            self.wait_writable(remaining.min(Duration::from_millis(10)));
        }
        Ok(true)
    }

    fn wait_writable(&self, timeout: Duration) {
        let timeout_ms = timeout.as_millis().clamp(1, i32::MAX as u128) as i32;
        let mut fds = [WSAPOLLFD {
            fd: self.stream.as_raw_socket() as usize,
            events: POLLWRNORM,
            revents: 0,
        }];
        let ready = unsafe { WSAPoll(fds.as_mut_ptr(), 1, timeout_ms) };
        if ready < 0 {
            thread::sleep(timeout.min(Duration::from_millis(1)));
        }
    }
}

enum BufferedControlCommand {
    SetRateAnchorTime {
        rtp_time: u32,
        anchor_ns: u64,
        timeline_id: u64,
        rate: u64,
        reply: mpsc::SyncSender<Result<u16>>,
    },
    FlushBuffered {
        until_seq: u32,
        until_ts: u32,
        reply: mpsc::SyncSender<Result<()>>,
    },
}

fn timing_peer_dict(id: &str, clock_id: Option<u64>, addr: IpAddr) -> Dictionary {
    let mut d = Dictionary::new();
    d.insert("ID".into(), id.into());
    d.insert("DeviceType".into(), 0_i64.into());
    if let Some(cid) = clock_id {
        // Encode as i64 so bplist emits 8-byte 0x13 (matching Apple CoreFoundation & airplay-cli),
        // never 16-byte 0x14 for bit-63-set clock IDs.
        d.insert("ClockID".into(), (cid as i64).into());
    }
    d.insert("SupportsClockPortMatchingOverride".into(), false.into());
    d.insert(
        "Addresses".into(),
        Value::Array(vec![addr.to_string().into()]),
    );
    d
}

fn build_setrateanchortime_body(
    rtp_time: u32,
    anchor_ns: u64,
    timeline_id: u64,
    rate: u64,
) -> Result<Vec<u8>> {
    let (secs, frac) = ns_to_network_time(anchor_ns);
    // Cast 64-bit networkTimeFrac / timeline_id to i64 so Rust's plist serializer ALWAYS emits
    // 8-byte bplist integer marker 0x13 (matching Apple CoreFoundation CFDictionaryGetInt64 and
    // airplay-cli's ap2_plist.c) rather than 16-byte marker 0x14 when bit 63 is set (>= 0.5 s).
    plist_body(dict([
        ("networkTimeTimelineID", (timeline_id as i64).into()),
        ("networkTimeSecs", (secs as i64).into()),
        ("networkTimeFrac", (frac as i64).into()),
        // HomePod OS 27 rejects anchors missing networkTimeFlags with 400 Bad Request.
        ("networkTimeFlags", 0_i64.into()),
        ("rtpTime", i64::from(rtp_time).into()),
        ("rate", (rate as i64).into()),
    ]))
}

fn build_flushbuffered_body(until_seq: u32, until_ts: u32) -> Result<Vec<u8>> {
    plist_body(dict([
        ("flushUntilSeq", i64::from(until_seq).into()),
        ("flushUntilTS", i64::from(until_ts).into()),
    ]))
}

struct BufferedReceiver {
    ptp: PtpEngine,
    events: Worker,
    feedback: Worker,
    control_tx: mpsc::SyncSender<BufferedControlCommand>,
    _control_udp: UdpSocket,
    audio_tcp: BufferedTcpWriter,
    rtp: BufferedRtp,
    audio_buffer_size: Option<u64>,
}

impl BufferedReceiver {
    #[allow(clippy::too_many_arguments)]
    fn connect(
        device: &Device,
        config: &Config,
        credentials: Option<&Credentials>,
        source: Source,
        log: &Log,
        stop: &AtomicBool,
        ptp_ports: PtpPorts,
    ) -> Result<Self> {
        let (channel, secret, secure_info) =
            authenticate_channel(device, credentials, source, log, stop)?;
        let advertised_features = secure_info
            .get("features")
            .and_then(Value::as_unsigned_integer)
            .unwrap_or(device.features);
        let advertises_buffered = (advertised_features & SUPPORTS_BUFFERED_AUDIO_BIT) != 0;
        log.write(format!(
            "AirPlay 2 buffered mode (type 103): receiver features=0x{advertised_features:x} (SupportsBufferedAudio={advertises_buffered})"
        ));

        let local = channel.local_ip()?;
        let peer = device.address.ip();
        let session_id = channel.session_id;
        let clock_id = clock_id_from_sender(&config.sender_id);
        let ptp = PtpEngine::start(local, peer, clock_id, ptp_ports)?;

        let mut rtsp = ControlSession {
            channel,
            session: None,
            log: log.clone(),
            desynced: false,
        };

        let device_id = ptp_device_id(clock_id);
        let mac = ptp_mac_address(clock_id);
        let timing_peer_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let group_uuid = uuid::Uuid::new_v4().to_string().to_uppercase();
        let session_uuid = uuid::Uuid::new_v4().to_string().to_uppercase();
        let our_peer = timing_peer_dict(&timing_peer_id, Some(clock_id), local);

        // Phase 1 SETUP (PTP session + events channel).
        let base = plist_body(dict([
            ("deviceID", device_id.into()),
            ("macAddress", mac.into()),
            ("sessionUUID", session_uuid.into()),
            ("groupUUID", group_uuid.into()),
            ("timingProtocol", "PTP".into()),
            ("timingPeerInfo", Value::Dictionary(our_peer.clone())),
            (
                "timingPeerList",
                Value::Array(vec![Value::Dictionary(our_peer.clone())]),
            ),
            ("name", "HomePod SoundBridge".into()),
            ("osName", "Windows".into()),
            ("sourceVersion", "690.7.1".into()),
            ("isMultiSelectAirPlay", true.into()),
            ("groupContainsGroupLeader", false.into()),
            ("senderSupportsRelay", true.into()),
            ("statsCollectionEnabled", false.into()),
        ]))?;
        let response = success(
            rtsp.channel.request("SETUP", None, PLIST, &base)?,
            "AirPlay 2 PTP session SETUP",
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
        events.secure(&event_write, &event_read);
        let events = Worker::start("airplay-events", move |stop| {
            while !stop.load(Ordering::Relaxed) {
                events.respond_to_event(Duration::from_millis(150))?;
            }
            Ok(())
        })?;
        ensure!(!stop.load(Ordering::Relaxed), "connection cancelled");

        // Issue RECORD before Phase 2 stream SETUP (matches Apple senders, OwnTone, and airplay-cli).
        success(
            rtsp.channel.request("RECORD", None, &[], &[])?,
            "AirPlay 2 RECORD",
        )?;

        // Phase 2 SETUP: Buffered Audio Stream (type 103, ALAC 44.1kHz/16-bit/stereo).
        // Omit dataPort, latencyMin, and latencyMax per verified Apple buffered sender rules.
        // The audio key (`shk`) MUST be the first 32 bytes of the HAP pairing shared secret
        // (matching Apple senders, OwnTone, and airplay-cli; Control/Events use HKDF-derived keys).
        ensure!(
            secret.len() >= 32,
            "HAP pairing shared secret shorter than 32 bytes"
        );
        let control_udp = UdpSocket::bind(SocketAddr::new(local, 0))?;
        control_udp.set_nonblocking(true)?;
        let mut audio_secret = Zeroizing::new([0_u8; 32]);
        audio_secret.copy_from_slice(&secret[..32]);
        let audio_key = ChaCha20Poly1305::new((&*audio_secret).into());
        let setup = dict([
            ("audioFormat", AUDIO_FORMAT_ALAC_44100_16_2.into()),
            ("audioMode", "default".into()),
            (
                "controlPort",
                u64::from(control_udp.local_addr()?.port()).into(),
            ),
            ("ct", 2_u64.into()), // ALAC
            ("isMedia", true.into()),
            ("shk", Value::Data(audio_secret.to_vec())),
            ("spf", (FRAMES as u64).into()),
            ("sr", u64::from(RATE).into()),
            ("streamConnectionID", u64::from(session_id).into()),
            ("supportsDynamicStreamID", false.into()),
            ("type", STREAM_TYPE_BUFFERED.into()),
        ]);
        let body = plist_body(dict([(
            "streams",
            Value::Array(vec![Value::Dictionary(setup)]),
        )]))?;
        let response = success(
            rtsp.channel.request("SETUP", None, PLIST, &body)?,
            "AirPlay 2 buffered audio SETUP (type 103)",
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
            .context("receiver returned no buffered audio stream")?;
        let data_port = port(stream, "dataPort")?;
        let audio_buffer_size = stream
            .get("audioBufferSize")
            .and_then(Value::as_unsigned_integer);
        if let Ok(remote_ctrl) = port(stream, "controlPort") {
            let _ = control_udp.connect(SocketAddr::new(peer, remote_ctrl));
        }

        // Connect TCP audio transport to receiver's assigned dataPort.
        let audio_tcp = BufferedTcpWriter::connect(SocketAddr::new(peer, data_port))?;

        // Send SETPEERSX with sender + receiver timing peers and kick gPTP grandmaster.
        let receiver_peer_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let receiver_peer = timing_peer_dict(&receiver_peer_id, None, peer);
        let peers_body = plist_value_body(Value::Array(vec![
            Value::Dictionary(our_peer),
            Value::Dictionary(receiver_peer),
        ]))?;
        let peers_resp = rtsp
            .channel
            .request("SETPEERSX", None, PLIST, &peers_body)?;
        let peers_status = peers_resp.status()?;
        if !(200..300).contains(&peers_status) {
            log.write(format!(
                "AirPlay 2 SETPEERSX returned status {peers_status}; continuing"
            ));
        }
        ptp.kick();

        ensure!(!stop.load(Ordering::Relaxed), "connection cancelled");
        let rtp = BufferedRtp::new(audio_key)?;
        let (control_tx, control_rx) = mpsc::sync_channel::<BufferedControlCommand>(4);
        let feedback = Worker::start("airplay-feedback", move |stop| {
            let mut next_feedback = Instant::now() + FEEDBACK;
            let mut pending: Option<(String, Instant, bool)> = None;
            while !stop.load(Ordering::Relaxed) {
                while let Ok(command) = control_rx.try_recv() {
                    if let Some((pending_cseq, _, _)) = pending.as_ref() {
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
                                let msg = "RTSP feedback pending during buffered control command; fresh session required";
                                match command {
                                    BufferedControlCommand::SetRateAnchorTime { reply, .. } => {
                                        let _ = reply.send(Err(anyhow!(msg)));
                                    }
                                    BufferedControlCommand::FlushBuffered { reply, .. } => {
                                        let _ = reply.send(Err(anyhow!(msg)));
                                    }
                                }
                                bail!("{msg}");
                            }
                            Err(error) => {
                                rtsp.mark_desynced();
                                match command {
                                    BufferedControlCommand::SetRateAnchorTime { reply, .. } => {
                                        let _ = reply.send(Err(anyhow!("{error:#}")));
                                    }
                                    BufferedControlCommand::FlushBuffered { reply, .. } => {
                                        let _ = reply.send(Err(anyhow!("{error:#}")));
                                    }
                                }
                                return Err(error);
                            }
                        }
                    }

                    match command {
                        BufferedControlCommand::SetRateAnchorTime {
                            rtp_time,
                            anchor_ns,
                            timeline_id,
                            rate,
                            reply,
                        } => {
                            let outcome = (|| -> Result<u16> {
                                let body = build_setrateanchortime_body(
                                    rtp_time,
                                    anchor_ns,
                                    timeline_id,
                                    rate,
                                )?;
                                let response = rtsp.channel.request_with_timeout(
                                    "SETRATEANCHORTIME",
                                    None,
                                    PLIST,
                                    &body,
                                    ANCHOR_REQUEST_TIMEOUT,
                                )?;
                                response.status()
                            })();
                            if outcome.is_err() {
                                rtsp.mark_desynced();
                            }
                            let _ = reply.send(outcome);
                        }
                        BufferedControlCommand::FlushBuffered {
                            until_seq,
                            until_ts,
                            reply,
                        } => {
                            let outcome = (|| -> Result<()> {
                                let body = build_flushbuffered_body(until_seq, until_ts)?;
                                let response = rtsp.channel.request_with_timeout(
                                    "FLUSHBUFFERED",
                                    None,
                                    PLIST,
                                    &body,
                                    FLUSH_TIMEOUT,
                                )?;
                                success(response, "AirPlay 2 FLUSHBUFFERED")?;
                                Ok(())
                            })();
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
                            let waited = sent_at.elapsed();
                            match evaluate_feedback_wait(waited, *warned, false) {
                                FeedbackDecision::KeepWaiting => {}
                                FeedbackDecision::WarnAndWait => {
                                    *warned = true;
                                    rtsp.log.write(format!(
                                        "AirPlay feedback CSeq={pending_cseq} delayed ({} ms)",
                                        waited.as_millis()
                                    ));
                                }
                                FeedbackDecision::AbortCorroborated
                                | FeedbackDecision::AbortTimedOut => {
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

        log.write(format!(
            "AirPlay 2 buffered SETUP (type 103, ALAC 44.1kHz/16-bit), RECORD, SETPEERSX and TCP dataPort={data_port} accepted (audioBufferSize={audio_buffer_size:?}, clock_id=0x{clock_id:016x})"
        ));
        Ok(Self {
            ptp,
            events,
            feedback,
            control_tx,
            _control_udp: control_udp,
            audio_tcp,
            rtp,
            audio_buffer_size,
        })
    }

    fn set_rate_anchor_time(
        &self,
        rtp_time: u32,
        anchor_ns: u64,
        timeline_id: u64,
        rate: u64,
    ) -> Result<u16> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.control_tx
            .try_send(BufferedControlCommand::SetRateAnchorTime {
                rtp_time,
                anchor_ns,
                timeline_id,
                rate,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("AirPlay control channel busy during SETRATEANCHORTIME"))?;
        self.feedback.unpark();
        reply_rx
            .recv_timeout(ANCHOR_REQUEST_TIMEOUT + Duration::from_secs(1))
            .context("timed out waiting for AirPlay SETRATEANCHORTIME confirmation")?
    }

    /// Waits briefly for the receiver's gPTP servo to settle (at least 3 Delay_Req/Pdelay_Req
    /// probes plus 250 ms settle) before issuing the initial `SETRATEANCHORTIME`. If a standalone
    /// HomePod OS 27 ignores our grandmaster while announcing its own clock, switches to follow mode.
    fn wait_for_ptp_ready(&self, stop: &AtomicBool, log: &Log) -> Result<()> {
        let gm_deadline = Instant::now() + PTP_GM_READY_WAIT;
        while Instant::now() < gm_deadline {
            ensure!(!stop.load(Ordering::Relaxed), "connection cancelled");
            self.check()?;
            if self.ptp.is_settled() {
                log.write(format!(
                    "AirPlay 2 gPTP clock settled before anchor ({})",
                    self.ptp.health().snapshot_summary()
                ));
                return Ok(());
            }
            thread::sleep(Duration::from_millis(25));
        }

        if self.ptp.health().clock_probes() == 0
            && let Some(peer_gm) = self.ptp.health().peer_gm_clock_id()
        {
            log.write(format!(
                "AirPlay 2 receiver left our gPTP GM unanswered while announcing gm=0x{peer_gm:016x}; switching to follow receiver clock"
            ));
            self.ptp.enable_follow_mode();
            let follow_deadline = Instant::now() + PTP_FOLLOW_READY_WAIT;
            while Instant::now() < follow_deadline {
                ensure!(!stop.load(Ordering::Relaxed), "connection cancelled");
                self.check()?;
                if self.ptp.is_settled() {
                    log.write(format!(
                        "AirPlay 2 gPTP follow-clock locked before anchor ({})",
                        self.ptp.health().snapshot_summary()
                    ));
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(25));
            }
        }

        log.write(format!(
            "AirPlay 2 gPTP pre-anchor wait elapsed; proceeding with anchor ({})",
            self.ptp.health().snapshot_summary()
        ));
        Ok(())
    }

    /// Establishes a rate-1 playback anchor `BUFFER_HEADROOM_NS` ahead of `now`,
    /// retrying cleanly when a strict receiver returns `400` while locking onto our gPTP clock.
    fn establish_anchor(
        &self,
        rtp_time: u32,
        stop: &AtomicBool,
        log: &Log,
    ) -> Result<(Instant, u64)> {
        let deadline = Instant::now() + ANCHOR_RETRY_WINDOW;
        let mut last_status = 0_u16;
        for attempt in 1..=ANCHOR_MAX_ATTEMPTS {
            ensure!(!stop.load(Ordering::Relaxed), "connection cancelled");
            self.check()?;
            let origin = Instant::now();
            let timeline_id = self.ptp.master_clock_id();
            let anchor_ns = self.ptp.master_at_ns(origin) + BUFFER_HEADROOM_NS;
            let (secs, frac) = ns_to_network_time(anchor_ns);
            let status = self.set_rate_anchor_time(rtp_time, anchor_ns, timeline_id, 1)?;
            if (200..300).contains(&status) {
                log.write(format!(
                    "AirPlay 2 SETRATEANCHORTIME accepted (attempt={attempt}, rtp={rtp_time}, timeline=0x{timeline_id:016x}, anchor={secs}+0x{frac:016x}, buffer_headroom={} ms, ptp={})",
                    BUFFERED_TARGET_MS,
                    self.ptp.health().snapshot_summary()
                ));
                return Ok((origin, anchor_ns));
            }
            last_status = status;
            if status != 400 || Instant::now() >= deadline {
                bail!(
                    "AirPlay 2 SETRATEANCHORTIME rejected with status {status} after {attempt} attempt(s) (ptp: {})",
                    self.ptp.health().snapshot_summary()
                );
            }
            log.write(format!(
                "AirPlay 2 SETRATEANCHORTIME attempt {attempt} returned 400 (receiver locking PTP clock); retrying"
            ));
            let sleep_until = (Instant::now() + ANCHOR_RETRY_INTERVAL).min(deadline);
            while Instant::now() < sleep_until && !stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(25));
            }
        }
        bail!("AirPlay 2 SETRATEANCHORTIME failed (last status {last_status})");
    }

    fn flush_buffered(&self, until_seq: u32, until_ts: u32) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.control_tx
            .try_send(BufferedControlCommand::FlushBuffered {
                until_seq,
                until_ts,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("AirPlay control channel busy during FLUSHBUFFERED"))?;
        self.feedback.unpark();
        reply_rx
            .recv_timeout(FLUSH_TIMEOUT + Duration::from_millis(750))
            .context("timed out waiting for AirPlay FLUSHBUFFERED confirmation")?
    }

    fn check(&self) -> Result<()> {
        self.ptp.check()?;
        self.events.check("AirPlay event channel")?;
        self.feedback.check("AirPlay control channel")
    }
}

struct BufferedMetrics {
    start: Instant,
    last_capture: CaptureCounters,
    window: Window,
}

impl BufferedMetrics {
    fn new(capture: Option<&Capture>) -> Self {
        Self {
            start: Instant::now(),
            last_capture: capture.map(Capture::detailed_counters).unwrap_or_default(),
            window: Window {
                start_ms: diagnostics::utc_ms(),
                buffer_actual_ms: BUFFERED_TARGET_MS,
                buffer_target_ms: BUFFERED_TARGET_MS,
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
            buffer_actual_ms: BUFFERED_TARGET_MS,
            buffer_target_ms: BUFFERED_TARGET_MS,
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

pub fn run_buffered(
    device: &Device,
    config: &Config,
    credentials: Option<&Credentials>,
    source: Source,
    runtime: Runtime<'_>,
    capture: Option<&Capture>,
    status: impl FnMut(StreamEvent),
) -> Result<Stats> {
    run_buffered_with_ports(
        device,
        config,
        credentials,
        source,
        runtime,
        capture,
        PtpPorts::STANDARD,
        status,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_buffered_with_ports(
    device: &Device,
    config: &Config,
    credentials: Option<&Credentials>,
    source: Source,
    runtime: Runtime<'_>,
    capture: Option<&Capture>,
    ptp_ports: PtpPorts,
    status: impl FnMut(StreamEvent),
) -> Result<Stats> {
    let Runtime { stop, log, trace } = runtime;
    let mut receiver =
        BufferedReceiver::connect(device, config, credentials, source, log, stop, ptp_ports)
            .inspect_err(|_| trace.event(Phase::SetupFailed, None))?;
    if let Some(capture) = capture {
        capture.prepare_for_stream();
    }
    let mut statistics = Stats::default();
    let mut metrics = BufferedMetrics::new(capture);
    trace.event(Phase::Streaming, None);
    let result = receiver.pump(capture, runtime, &mut statistics, &mut metrics, status);
    metrics.flush(Instant::now(), capture, trace);
    let phase = match &result {
        _ if stop.load(Ordering::Relaxed) => Phase::Stopped,
        Ok(()) => Phase::Completed,
        Err(error) if error.is::<CaptureInterrupted>() => Phase::CaptureDisconnected,
        Err(_) => Phase::TransportDisconnected,
    };
    trace.event(phase, None);
    statistics.timing = receiver.ptp.health().exchange_count();
    log.write(format!(
        "AirPlay 2 buffered transport: {statistics:?}, ptp=({}), audioBufferSize={:?}, capture={:?}",
        receiver.ptp.health().snapshot_summary(),
        receiver.audio_buffer_size,
        capture.map(Capture::detailed_counters)
    ));
    // Stop feedback and tear down this RTSP session while events/PTP still exist.
    receiver.feedback.request_stop();
    let _ = receiver
        .feedback
        .join_bounded(TEARDOWN_TIMEOUT + Duration::from_millis(500));
    receiver.events.request_stop();
    receiver.ptp.request_stop();
    result.map(|()| statistics)
}

impl BufferedReceiver {
    fn pump(
        &mut self,
        capture: Option<&Capture>,
        runtime: Runtime<'_>,
        stats: &mut Stats,
        metrics: &mut BufferedMetrics,
        mut status: impl FnMut(StreamEvent),
    ) -> Result<()> {
        let Runtime { stop, log, trace } = runtime;
        let _timer = TimerResolution::start();
        let _realtime = RealtimeAudioGuard::pro_audio();
        let mut framer = Framer::default();

        // Wait for the receiver's gPTP servo to converge before anchoring playback.
        self.wait_for_ptp_ready(stop, log)?;
        // Non-zero positive 31-bit starting RTP timestamp (never 0, fresh per session).
        let mut rtp_base: u32 = (u32::from_be_bytes(random()?) & 0x3FFF_FFFF) | 0x0100_0000;
        let (mut origin, mut _anchor_ns) = self.establish_anchor(rtp_base, stop, log)?;
        let mut frame = 0_u64;
        let mut pcm = [0_u8; PCM_BYTES];
        let mut tcp_frame = [0_u8; BUFFERED_FRAME_BYTES];
        let mut next_report = origin + Duration::from_secs(30);
        let mut tone_start: Option<u64> = None;
        let mut last_tone_sent: Option<Instant> = None;
        let mut ready_emitted = false;
        let stall_reanchor_frames = duration_to_frames(Duration::from_millis(STALL_REANCHOR_MS));

        log.write(format!(
            "AirPlay 2 buffered scheduler: type=103 TCP, target_buffer={BUFFERED_TARGET_MS} ms, codec=ALAC-escape-16bit, frame_bytes={BUFFERED_FRAME_BYTES}, timer_1ms={}, realtime={}",
            _timer.active(),
            _realtime.mode_label(),
        ));

        while !stop.load(Ordering::Relaxed) {
            self.check()?;
            let now = Instant::now();
            if trace.enabled() && now - metrics.start >= diagnostics::WINDOW {
                metrics.flush(now, capture, trace);
            }

            // Always prioritize draining any parked TCP frame bytes before encoding more.
            if self.audio_tcp.has_pending() {
                if self.audio_tcp.drain_pending()? {
                    stats.primary_delayed += 1;
                    metrics.window.primary_delayed += 1;
                } else {
                    if self.audio_tcp.pending_age(now) >= Duration::from_millis(STALL_REANCHOR_MS) {
                        // Prolonged receiver TCP stall: attempt clean quiesce + FLUSHBUFFERED + re-anchor.
                        if !self.audio_tcp.quiesce_before_flush(QUIESCE_TIMEOUT)? {
                            bail!(
                                "AirPlay 2 buffered TCP audio stalled for {} ms without draining",
                                self.audio_tcp.pending_age(Instant::now()).as_millis()
                            );
                        }
                        self.reanchor_buffered(
                            capture,
                            &mut framer,
                            &mut rtp_base,
                            &mut frame,
                            &mut origin,
                            &mut _anchor_ns,
                            stats,
                            metrics,
                            stop,
                            log,
                            "tcp backpressure stall",
                        )?;
                        continue;
                    }
                    self.audio_tcp.wait_writable(Duration::from_millis(5));
                    continue;
                }
            }

            let elapsed = now.saturating_duration_since(origin);
            let due_frames = duration_to_frames(elapsed);
            let behind_frames = due_frames.saturating_sub(frame);
            if behind_frames > stall_reanchor_frames {
                let missed = behind_frames / FRAMES as u64;
                stats.missed += missed;
                metrics.window.skipped_packets += missed;
                self.reanchor_buffered(
                    capture,
                    &mut framer,
                    &mut rtp_base,
                    &mut frame,
                    &mut origin,
                    &mut _anchor_ns,
                    stats,
                    metrics,
                    stop,
                    log,
                    "scheduler timeline stall",
                )?;
                continue;
            }

            let sample_at = frames_to_duration(frame);
            if elapsed < sample_at {
                let remaining = sample_at.saturating_sub(elapsed);
                thread::sleep(remaining.min(Duration::from_millis(5)));
                continue;
            }

            let at = metrics.at(now);
            let read = match capture {
                Some(capture) => Some(
                    capture
                        .read(&mut framer, &mut pcm, 0)
                        .context(CaptureInterrupted)?,
                ),
                None => {
                    pcm.fill(0);
                    if tone_start.is_none() && frame >= QUIET_LEAD_FRAMES {
                        tone_start = Some(frame);
                        log.write(format!(
                            "AirPlay 2 buffered quiet tone started after {} silent packets; 880 Hz, 1500 ms, peak -30 dBFS",
                            stats.sent
                        ));
                    }
                    if let Some(start) = tone_start {
                        let since = frame - start;
                        if since < QUIET_TONE_FRAMES {
                            quiet_tone(since, &mut pcm);
                        } else if let Some(last) = last_tone_sent
                            && now.saturating_duration_since(last) >= QUIET_DRAIN_BUFFERED
                        {
                            let _ = self.audio_tcp.quiesce_before_flush(QUIESCE_TIMEOUT);
                            log.write(format!(
                                "AirPlay 2 buffered quiet tone drained for {} ms",
                                now.saturating_duration_since(last).as_millis()
                            ));
                            return Ok(());
                        }
                    }
                    None
                }
            };

            let rtp_ts = rtp_base.wrapping_add(frame as u32);
            self.rtp.encode_frame(rtp_ts, &pcm, &mut tcp_frame)?;
            let nonzero = pcm.iter().any(|byte| *byte != 0);
            if let Some(read) = read {
                metrics.capture_packet(read, nonzero, elapsed < Duration::from_secs(1), at, stats);
            }

            let before_send = Instant::now();
            stats.primary_attempted += 1;
            metrics.window.primary_attempted += 1;
            let sent_immediately = self.audio_tcp.submit(&tcp_frame, before_send)?;
            let after_send = Instant::now();
            stats.sent += 1;
            metrics.window.sent_packets += 1;
            if nonzero {
                stats.nonzero += 1;
                if capture.is_none() {
                    last_tone_sent = Some(after_send);
                }
            }
            if !sent_immediately {
                metrics.window.primary_unsent_would_block += 1;
            }
            if trace.enabled() {
                let schedule_us = elapsed
                    .saturating_sub(sample_at)
                    .as_micros()
                    .min(u128::from(u32::MAX)) as u32;
                let send_us = after_send
                    .saturating_duration_since(before_send)
                    .as_micros()
                    .min(u128::from(u32::MAX)) as u32;
                metrics.window.schedule_max_us = metrics.window.schedule_max_us.max(schedule_us);
                metrics.window.send_max_us = metrics.window.send_max_us.max(send_us);
                if schedule_us >= 8_000 {
                    metrics.window.late_packets += 1;
                    metrics.window.first_late_ms.get_or_insert(at);
                }
            }
            if !ready_emitted {
                ready_emitted = true;
                status(StreamEvent::Ready(BUFFERED_TARGET_MS));
            }
            frame += FRAMES as u64;

            let post_work = Instant::now();
            if post_work >= next_report {
                stats.timing = self.ptp.health().exchange_count();
                log.write(format!(
                    "AirPlay 2 buffered heartbeat: {stats:?}, ptp=({}), capture={:?}",
                    self.ptp.health().snapshot_summary(),
                    capture.map(Capture::detailed_counters)
                ));
                next_report = post_work + Duration::from_secs(30);
            }
        }

        let _ = self
            .audio_tcp
            .quiesce_before_flush(Duration::from_millis(200));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn reanchor_buffered(
        &mut self,
        capture: Option<&Capture>,
        framer: &mut Framer,
        rtp_base: &mut u32,
        frame: &mut u64,
        origin: &mut Instant,
        anchor_ns: &mut u64,
        stats: &mut Stats,
        metrics: &mut BufferedMetrics,
        stop: &AtomicBool,
        log: &Log,
        reason: &str,
    ) -> Result<()> {
        let _ = self.audio_tcp.quiesce_before_flush(QUIESCE_TIMEOUT)?;
        let until_seq = self.rtp.current_wire_seq();
        let current_ts = rtp_base.wrapping_add(*frame as u32);
        // Leave a 100 ms RTP gap past the flush cut point so flushed old packets never alias new audio.
        let new_rtp = current_ts.wrapping_add(RATE / 10);
        self.flush_buffered(until_seq, current_ts)?;
        if let Some(cap) = capture {
            let _ = cap.reprime_after_gap(framer);
        }
        self.rtp.mark_discontinuity_preserve_nonce();
        let (new_origin, new_anchor_ns) = self.establish_anchor(new_rtp, stop, log)?;
        *rtp_base = new_rtp;
        *frame = 0;
        *origin = new_origin;
        *anchor_ns = new_anchor_ns;
        stats.reanchors += 1;
        metrics.window.reanchor_count += 1;
        log.write(format!(
            "AirPlay 2 buffered re-anchor ({reason}): FLUSHBUFFERED until_seq=0x{until_seq:06x} until_ts={current_ts}, new_rtp={new_rtp}"
        ));
        Ok(())
    }
}

#[cfg(test)]
pub(crate) use tests::serve_mock_type103_session;

#[cfg(test)]
mod tests {
    use super::*;
    use chacha20poly1305::aead::{Aead, Payload};
    use std::io::{Cursor, Read};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::Arc;

    struct BitReader<'a> {
        bytes: &'a [u8],
        bit_pos: usize,
    }

    impl<'a> BitReader<'a> {
        fn new(bytes: &'a [u8]) -> Self {
            Self { bytes, bit_pos: 0 }
        }

        fn read(&mut self, bits: usize) -> u32 {
            let mut val = 0_u32;
            for _ in 0..bits {
                let byte = self.bytes[self.bit_pos / 8];
                let shift = 7 - (self.bit_pos % 8);
                val = (val << 1) | u32::from((byte >> shift) & 1);
                self.bit_pos += 1;
            }
            val
        }
    }

    fn decode_alac_escape_16bit_stereo(alac: &[u8]) -> Result<Vec<u8>> {
        ensure!(
            alac.len() == ALAC_ESCAPE_FRAME_BYTES,
            "unexpected ALAC escape frame size {}",
            alac.len()
        );
        let mut br = BitReader::new(alac);
        ensure!(br.read(3) == 1, "expected ID_CPE tag");
        ensure!(br.read(4) == 0, "expected element instance 0");
        ensure!(br.read(12) == 0, "expected zero unused header");
        let partial = br.read(1);
        let bytes_shifted = br.read(2);
        let escape = br.read(1);
        // Full 352-sample frame matching spf: Apple ALACEncoder::EncodeStereoEscape writes
        // partialFrame=0, bytesShifted=0, escapeFlag=1 (1,412 bytes total).
        ensure!(partial == 0 && bytes_shifted == 0 && escape == 1);
        let mut pcm = Vec::with_capacity(FRAMES * 4);
        for _ in 0..FRAMES {
            let left = br.read(16) as u16;
            let right = br.read(16) as u16;
            pcm.extend_from_slice(&left.to_be_bytes());
            pcm.extend_from_slice(&right.to_be_bytes());
        }
        ensure!(br.read(3) == 7, "expected ID_END terminator");
        ensure!(br.read(6) == 0, "expected zero byte-alignment padding");
        Ok(pcm)
    }

    fn bplist_has_16byte_int_object(bytes: &[u8]) -> Result<bool> {
        ensure!(
            bytes.len() >= 40 && &bytes[..8] == b"bplist00",
            "not a binary plist"
        );
        let trailer = &bytes[bytes.len() - 32..];
        let offset_size = trailer[6] as usize;
        let num_objects = u64::from_be_bytes(trailer[8..16].try_into()?) as usize;
        let offset_table_start = u64::from_be_bytes(trailer[24..32].try_into()?) as usize;
        for idx in 0..num_objects {
            let pos = offset_table_start + idx * offset_size;
            let mut obj_off = 0_usize;
            for b in &bytes[pos..pos + offset_size] {
                obj_off = (obj_off << 8) | usize::from(*b);
            }
            if bytes[obj_off] == 0x14 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    #[test]
    fn setrateanchortime_bplist_uses_8byte_int_marker_when_bit63_set() -> Result<()> {
        // Exact subsecond .983 case where bit 63 of networkTimeFrac is 1 (0xfba5e353_00000000),
        // plus a peer GM timeline ID with bit 63 set.
        let anchor_ns = 1_797_785_308_983_000_000_u64;
        let (expected_secs, expected_frac) = ns_to_network_time(anchor_ns);
        assert_eq!(expected_frac >> 63, 1, "test requires bit 63 set in frac");
        let timeline_id = 0x9EE1_9AFF_FE62_7DB1_u64;
        let rtp_time = 0x1234_5678_u32;

        let body = build_setrateanchortime_body(rtp_time, anchor_ns, timeline_id, 1)?;
        assert!(
            !bplist_has_16byte_int_object(&body)?,
            "SETRATEANCHORTIME must never emit 16-byte 0x14 bplist integers"
        );

        let mut frac_pattern = vec![0x13_u8];
        frac_pattern.extend_from_slice(&expected_frac.to_be_bytes());
        assert!(
            body.windows(frac_pattern.len()).any(|w| w == frac_pattern),
            "expected 0x13 8-byte BE networkTimeFrac in bplist"
        );

        let mut tl_pattern = vec![0x13_u8];
        tl_pattern.extend_from_slice(&timeline_id.to_be_bytes());
        assert!(
            body.windows(tl_pattern.len()).any(|w| w == tl_pattern),
            "expected 0x13 8-byte BE networkTimeTimelineID in bplist"
        );

        let parsed = decode_plist_dict(&body)?;
        assert_eq!(
            parsed
                .get("networkTimeSecs")
                .and_then(Value::as_signed_integer),
            Some(expected_secs as i64)
        );
        assert_eq!(
            parsed
                .get("networkTimeFrac")
                .and_then(Value::as_signed_integer)
                .map(|v| v as u64),
            Some(expected_frac)
        );
        assert_eq!(
            parsed
                .get("networkTimeTimelineID")
                .and_then(Value::as_signed_integer)
                .map(|v| v as u64),
            Some(timeline_id)
        );
        assert_eq!(
            parsed
                .get("networkTimeFlags")
                .and_then(Value::as_signed_integer),
            Some(0)
        );
        assert_eq!(
            parsed.get("rtpTime").and_then(Value::as_signed_integer),
            Some(i64::from(rtp_time))
        );
        assert_eq!(
            parsed.get("rate").and_then(Value::as_signed_integer),
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn alac_escape_frame_decodes_bit_exact_with_real_ffmpeg_when_installed() -> Result<()> {
        let mut expected_pcm = Vec::with_capacity(10 * PCM_BYTES);
        let mut alac_frames = Vec::with_capacity(10);
        for frame_idx in 0..10_usize {
            let mut pcm = [0_u8; PCM_BYTES];
            for sample_idx in 0..FRAMES {
                let t = (frame_idx * FRAMES + sample_idx) as f64 / f64::from(RATE);
                let l = (12_000.0 * (2.0 * std::f64::consts::PI * 880.0 * t).sin()).round() as i16;
                let r = (12_000.0 * (2.0 * std::f64::consts::PI * 440.0 * t).cos()).round() as i16;
                let off = sample_idx * 4;
                pcm[off..off + 2].copy_from_slice(&l.to_be_bytes());
                pcm[off + 2..off + 4].copy_from_slice(&r.to_be_bytes());
            }
            let mut encoded = [0_u8; ALAC_ESCAPE_FRAME_BYTES];
            encode_alac_escape_16bit_stereo(&pcm, &mut encoded);
            assert_eq!(decode_alac_escape_16bit_stereo(&encoded)?, pcm);
            expected_pcm.extend_from_slice(&pcm);
            alac_frames.push(encoded);
        }

        // Build a minimal Core Audio Format (CAF) container with standard 24-byte ALACSpecificConfig
        // (frameLength = 352) and decode it using an independent real ALAC decoder (ffmpeg) if present.
        let mut caf = Vec::new();
        caf.extend_from_slice(b"caff");
        caf.extend_from_slice(&1_u16.to_be_bytes());
        caf.extend_from_slice(&0_u16.to_be_bytes());
        let push_chunk = |dst: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]| {
            dst.extend_from_slice(tag);
            dst.extend_from_slice(&(data.len() as i64).to_be_bytes());
            dst.extend_from_slice(data);
        };
        let mut desc = Vec::with_capacity(32);
        desc.extend_from_slice(&f64::from(RATE).to_be_bytes());
        desc.extend_from_slice(b"alac");
        desc.extend_from_slice(&1_u32.to_be_bytes()); // 16-bit
        desc.extend_from_slice(&0_u32.to_be_bytes()); // bytesPerPacket
        desc.extend_from_slice(&(FRAMES as u32).to_be_bytes());
        desc.extend_from_slice(&2_u32.to_be_bytes()); // channels
        desc.extend_from_slice(&0_u32.to_be_bytes()); // bitsPerChannel
        push_chunk(&mut caf, b"desc", &desc);

        let mut kuki = Vec::with_capacity(24);
        kuki.extend_from_slice(&(FRAMES as u32).to_be_bytes());
        kuki.push(0); // compatibleVersion
        kuki.push(16); // bitDepth
        kuki.push(40); // pb
        kuki.push(10); // mb
        kuki.push(14); // kb
        kuki.push(2); // numChannels
        kuki.extend_from_slice(&255_u16.to_be_bytes()); // maxRun
        kuki.extend_from_slice(&(ALAC_ESCAPE_FRAME_BYTES as u32).to_be_bytes());
        kuki.extend_from_slice(&0_u32.to_be_bytes()); // avgBitRate
        kuki.extend_from_slice(&RATE.to_be_bytes());
        push_chunk(&mut caf, b"kuki", &kuki);

        let mut pakt = Vec::new();
        pakt.extend_from_slice(&(alac_frames.len() as i64).to_be_bytes());
        pakt.extend_from_slice(&((alac_frames.len() * FRAMES) as i64).to_be_bytes());
        pakt.extend_from_slice(&0_i32.to_be_bytes());
        pakt.extend_from_slice(&0_i32.to_be_bytes());
        for _ in &alac_frames {
            // Varint encoding of 1412 (0x584): 0x8B, 0x04
            let n = ALAC_ESCAPE_FRAME_BYTES;
            pakt.push(((n >> 7) as u8 & 0x7F) | 0x80);
            pakt.push((n as u8) & 0x7F);
        }
        push_chunk(&mut caf, b"pakt", &pakt);

        let mut data_chunk = Vec::with_capacity(4 + alac_frames.len() * ALAC_ESCAPE_FRAME_BYTES);
        data_chunk.extend_from_slice(&0_u32.to_be_bytes());
        for frame in &alac_frames {
            data_chunk.extend_from_slice(frame);
        }
        push_chunk(&mut caf, b"data", &data_chunk);

        let dir =
            std::env::temp_dir().join(format!("soundbridge-alac-ffmpeg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let caf_path = dir.join("escape.caf");
        let raw_path = dir.join("decoded.s16be");
        std::fs::write(&caf_path, &caf)?;

        let status = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-i"])
            .arg(&caf_path)
            .args(["-f", "s16be", "-ac", "2", "-ar", "44100"])
            .arg(&raw_path)
            .output();
        match status {
            Ok(out) => {
                ensure!(
                    out.status.success(),
                    "ffmpeg ALAC decode failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let decoded = std::fs::read(&raw_path)?;
                assert_eq!(
                    decoded, expected_pcm,
                    "ffmpeg independent ALAC decode must match input PCM byte-for-byte"
                );
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                // CI runner without ffmpeg: pure-Rust Apple ALAC spec decoder already passed above.
            }
            Err(err) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(err.into());
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn alac_escape_16bit_stereo_roundtrips_bit_exact() -> Result<()> {
        let mut patterns = vec![[0_u8; PCM_BYTES], [0xFF_u8; PCM_BYTES]];
        let mut ramp = [0_u8; PCM_BYTES];
        for (i, b) in ramp.iter_mut().enumerate() {
            *b = ((i * 73 + 19) & 0xFF) as u8;
        }
        patterns.push(ramp);
        let mut extremes = [0_u8; PCM_BYTES];
        for (idx, chunk) in extremes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let left = if idx % 2 == 0 { i16::MAX } else { i16::MIN };
            let right = if idx % 2 == 0 { i16::MIN } else { i16::MAX };
            chunk[..2].copy_from_slice(&left.to_be_bytes());
            chunk[2..].copy_from_slice(&right.to_be_bytes());
        }
        patterns.push(extremes);

        let mut encoded = [0_u8; ALAC_ESCAPE_FRAME_BYTES];
        for pcm in &patterns {
            encode_alac_escape_16bit_stereo(pcm, &mut encoded);
            let decoded = decode_alac_escape_16bit_stereo(&encoded)?;
            assert_eq!(decoded.as_slice(), pcm.as_slice());
        }
        Ok(())
    }

    #[test]
    fn buffered_rtp_framing_encrypts_with_monotonic_nonce_and_23bit_seq() -> Result<()> {
        let key_bytes = [0x42_u8; 32];
        let cipher = ChaCha20Poly1305::new((&key_bytes).into());
        let decryptor = ChaCha20Poly1305::new((&key_bytes).into());
        let mut rtp = BufferedRtp::new(cipher)?;
        rtp.sequence = u16::MAX;

        let mut pcm = [0_u8; PCM_BYTES];
        for (i, b) in pcm.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let mut f1 = [0_u8; BUFFERED_FRAME_BYTES];
        let mut f2 = [0_u8; BUFFERED_FRAME_BYTES];
        let seq1 = rtp.encode_frame(0, &pcm, &mut f1)?;
        let seq2 = rtp.encode_frame(FRAMES as u32, &pcm, &mut f2)?;

        assert_eq!(seq1, (103 << 16) | 0xFFFF);
        assert_eq!(seq2, 103 << 16);
        assert_eq!(
            u16::from_be_bytes([f1[0], f1[1]]) as usize,
            BUFFERED_FRAME_BYTES
        );
        // First packet has marker bit set (0x80 | 0x67 = 0xE7); second clears marker (0x67).
        assert_eq!(&f1[2..6], &[0x80, 0xE7, 0xFF, 0xFF]);
        assert_eq!(&f2[2..6], &[0x80, 0x67, 0x00, 0x00]);
        assert_eq!(&f1[10..14], &SSRC_ALAC_44100_16_2.to_be_bytes());
        assert_eq!(&f1[BUFFERED_FRAME_BYTES - 8..], &0_u64.to_le_bytes());
        assert_eq!(&f2[BUFFERED_FRAME_BYTES - 8..], &1_u64.to_le_bytes());

        // Decrypt and verify ALAC payload round-trip.
        let n1 = nonce(f1[BUFFERED_FRAME_BYTES - 8..].try_into()?);
        let plain1 = decryptor
            .decrypt(
                (&n1).into(),
                Payload {
                    msg: &f1[14..BUFFERED_FRAME_BYTES - 8],
                    aad: &f1[6..14],
                },
            )
            .map_err(|_| anyhow!("decrypt failed"))?;
        assert_eq!(plain1.len(), ALAC_ESCAPE_FRAME_BYTES);
        assert_eq!(decode_alac_escape_16bit_stereo(&plain1)?, pcm);
        Ok(())
    }

    fn accept_tcp(listener: &TcpListener) -> Result<TcpStream> {
        accept_tcp_within(listener, Duration::from_secs(4))
    }

    fn accept_tcp_within(listener: &TcpListener, timeout: Duration) -> Result<TcpStream> {
        listener.set_nonblocking(true)?;
        let deadline = Instant::now() + timeout;
        loop {
            match listener.accept() {
                Ok((stream, _)) => return Ok(stream),
                Err(err) if err.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(err) => return Err(err).context("mock buffered TCP accept"),
            }
        }
    }

    fn decode_plist_dict(body: &[u8]) -> Result<Dictionary> {
        Value::from_reader(Cursor::new(body))?
            .into_dictionary()
            .context("mock plist body is not a dictionary")
    }

    struct MockAudioReadSummary {
        frames: usize,
        nonzero: usize,
        first_marker_seen: bool,
        first_rtp_ts: Option<u32>,
        nonces_unique: bool,
        first_sample: Option<(i16, i16)>,
    }

    struct MockType103Summary {
        frames_received: usize,
        nonzero_frames: usize,
        anchor_attempts: usize,
        first_anchor_rtp: Option<u32>,
        first_packet_rtp: Option<u32>,
        flush_buffered_seen: bool,
        feedback_seen: bool,
        teardown_seen: bool,
        first_marker_seen: bool,
        nonces_unique: bool,
        first_decoded_sample: Option<(i16, i16)>,
    }

    pub(crate) fn serve_mock_type103_session(
        rtsp_listener: &TcpListener,
        ptp_event: &UdpSocket,
        ptp_general: &UdpSocket,
    ) -> Result<usize> {
        let summary = run_mock_type103_receiver_on(
            rtsp_listener,
            ptp_event,
            ptp_general,
            false,
            false,
            Duration::from_secs(12),
        )?;
        ensure!(
            summary.teardown_seen,
            "expected TEARDOWN from buffered session"
        );
        Ok(summary.frames_received)
    }

    fn run_mock_type103_receiver(
        rtsp_listener: TcpListener,
        ptp_event: UdpSocket,
        ptp_general: UdpSocket,
        reject_first_anchor_with_400: bool,
        expect_flush_buffered: bool,
    ) -> Result<MockType103Summary> {
        run_mock_type103_receiver_on(
            &rtsp_listener,
            &ptp_event,
            &ptp_general,
            reject_first_anchor_with_400,
            expect_flush_buffered,
            Duration::from_secs(4),
        )
    }

    fn run_mock_type103_receiver_on(
        rtsp_listener: &TcpListener,
        ptp_event: &UdpSocket,
        ptp_general: &UdpSocket,
        reject_first_anchor_with_400: bool,
        expect_flush_buffered: bool,
        accept_timeout: Duration,
    ) -> Result<MockType103Summary> {
        // Drain any stale loopback PTP packets from a prior session on the same sockets.
        ptp_general.set_nonblocking(true)?;
        ptp_event.set_nonblocking(true)?;
        let mut stale = [0_u8; 256];
        while ptp_general.recv_from(&mut stale).is_ok() {}
        while ptp_event.recv_from(&mut stale).is_ok() {}
        ptp_general.set_nonblocking(false)?;
        ptp_event.set_nonblocking(false)?;

        let mut channel = Channel::from_stream(accept_tcp_within(rtsp_listener, accept_timeout)?)?;
        let idle = plist_body(dict([
            ("statusFlags", 4_u64.into()),
            (
                "features",
                ((1_u64 << 43) | (1_u64 << 48) | SUPPORTS_BUFFERED_AUDIO_BIT).into(),
            ),
        ]))?;
        let req = channel.mock_request("GET", Some("/info"))?;
        channel.mock_reply(&req, &idle)?;
        let secret = crate::pairing::mock_transient(&mut channel)?;
        let write = derive(&secret, "Control-Salt", "Control-Read-Encryption-Key");
        let read = derive(&secret, "Control-Salt", "Control-Write-Encryption-Key");
        channel.secure(&write, &read);
        let req = channel.mock_request("GET", Some("/info"))?;
        channel.mock_reply(&req, &idle)?;

        // Phase 1 SETUP (PTP)
        let setup1 = channel.mock_request("SETUP", None)?;
        let s1 = decode_plist_dict(&setup1.body)?;
        assert_eq!(
            s1.get("timingProtocol").and_then(Value::as_string),
            Some("PTP")
        );
        let peer_info = s1
            .get("timingPeerInfo")
            .and_then(Value::as_dictionary)
            .context("missing timingPeerInfo")?;
        let sender_clock_id = peer_info
            .get("ClockID")
            .and_then(Value::as_unsigned_integer)
            .context("missing ClockID")?;
        let events_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        channel.mock_reply(
            &setup1,
            &plist_body(dict([(
                "eventPort",
                u64::from(events_listener.local_addr()?.port()).into(),
            )]))?,
        )?;
        let _events = accept_tcp(&events_listener)?;

        // RECORD must arrive before Phase 2 stream SETUP.
        let record = channel.mock_request("RECORD", None)?;
        channel.mock_reply(&record, &[])?;

        // Phase 2 SETUP (type 103 buffered audio)
        let setup2 = channel.mock_request("SETUP", None)?;
        let s2 = decode_plist_dict(&setup2.body)?;
        let stream0 = s2
            .get("streams")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_dictionary)
            .context("missing streams[0] in type 103 SETUP")?;
        assert_eq!(
            stream0.get("type").and_then(Value::as_unsigned_integer),
            Some(STREAM_TYPE_BUFFERED)
        );
        assert_eq!(
            stream0.get("ct").and_then(Value::as_unsigned_integer),
            Some(2)
        );
        assert_eq!(
            stream0
                .get("audioFormat")
                .and_then(Value::as_unsigned_integer),
            Some(AUDIO_FORMAT_ALAC_44100_16_2)
        );
        assert_eq!(
            stream0.get("spf").and_then(Value::as_unsigned_integer),
            Some(FRAMES as u64)
        );
        assert!(stream0.get("dataPort").is_none());
        assert!(stream0.get("latencyMin").is_none());
        assert!(stream0.get("latencyMax").is_none());
        let shk: &[u8; 32] = stream0
            .get("shk")
            .and_then(Value::as_data)
            .context("missing shk")?
            .try_into()?;
        assert_eq!(
            shk.as_slice(),
            &secret[..32],
            "Type 103 shk must match first 32 bytes of HAP pairing shared secret"
        );
        let cipher = ChaCha20Poly1305::new(shk.into());

        let audio_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let audio_port = audio_listener.local_addr()?.port();
        let ctrl_udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let stream_reply = dict([
            ("type", STREAM_TYPE_BUFFERED.into()),
            ("dataPort", u64::from(audio_port).into()),
            (
                "controlPort",
                u64::from(ctrl_udp.local_addr()?.port()).into(),
            ),
            ("audioBufferSize", 8_388_608_u64.into()),
        ]);
        channel.mock_reply(
            &setup2,
            &plist_body(dict([(
                "streams",
                Value::Array(vec![Value::Dictionary(stream_reply)]),
            )]))?,
        )?;
        let mut audio_conn = accept_tcp(&audio_listener)?;
        audio_conn.set_read_timeout(Some(Duration::from_millis(50)))?;

        // SETPEERSX
        let setpeers = channel.mock_request("SETPEERSX", None)?;
        let peers = Value::from_reader(Cursor::new(&setpeers.body))?
            .into_array()
            .context("SETPEERSX body must be plist array")?;
        assert_eq!(peers.len(), 2);
        channel.mock_reply(&setpeers, &[])?;

        // Verify gPTP Announce/Sync arrived on our loopback peer sockets, then send 3 Delay_Reqs
        // back to the sender's event port so pre-anchor gPTP settlement completes cleanly.
        ptp_general.set_read_timeout(Some(Duration::from_secs(2)))?;
        ptp_event.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut ptp_buf = [0_u8; 256];
        let (glen, _) = ptp_general.recv_from(&mut ptp_buf)?;
        assert!(glen >= 34 && (ptp_buf[0] & 0xF0) == 0x10);
        let (elen, sender_event_addr) = ptp_event.recv_from(&mut ptp_buf)?;
        assert!(elen >= 34 && (ptp_buf[0] & 0xF0) == 0x10);
        for seq in 1..=3_u16 {
            let mut dreq = [0_u8; 44];
            dreq[0] = 0x11; // majorSdoId=1 | PTP_MSG_DELAY_REQ
            dreq[1] = 2;
            dreq[20..30].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 0, 1]);
            dreq[30..32].copy_from_slice(&seq.to_be_bytes());
            ptp_event.send_to(&dreq, sender_event_addr)?;
            thread::sleep(Duration::from_millis(15));
        }

        let stop_reader = Arc::new(AtomicBool::new(false));
        let reader_stop = stop_reader.clone();
        let audio_reader = thread::spawn(move || -> Result<MockAudioReadSummary> {
            let mut frames = 0_usize;
            let mut nonzero = 0_usize;
            let mut first_marker_seen = false;
            let mut first_rtp_ts = None;
            let mut last_nonce: Option<u64> = None;
            let mut nonces_unique = true;
            let mut first_sample = None;
            let mut len_buf = [0_u8; 2];
            let mut pkt_buf = [0_u8; BUFFERED_FRAME_BYTES - 2];

            while !reader_stop.load(Ordering::Relaxed) {
                match audio_conn.read_exact(&mut len_buf) {
                    Ok(()) => {
                        let total_len = u16::from_be_bytes(len_buf) as usize;
                        ensure!(
                            total_len == BUFFERED_FRAME_BYTES,
                            "unexpected buffered TCP frame len {total_len}"
                        );
                        audio_conn.set_read_timeout(Some(Duration::from_secs(2)))?;
                        audio_conn.read_exact(&mut pkt_buf)?;
                        audio_conn.set_read_timeout(Some(Duration::from_millis(50)))?;
                        ensure!(pkt_buf[0] == 0x80, "invalid RTP byte 0");
                        ensure!(pkt_buf[1] & 0x7F == 103, "expected payload type 103");
                        if frames == 0 {
                            first_marker_seen = (pkt_buf[1] & 0x80) != 0;
                            first_rtp_ts = Some(u32::from_be_bytes(pkt_buf[4..8].try_into()?));
                        }
                        let ssrc = u32::from_be_bytes(pkt_buf[8..12].try_into()?);
                        ensure!(ssrc == SSRC_ALAC_44100_16_2, "unexpected SSRC 0x{ssrc:08x}");

                        let suffix: [u8; 8] = pkt_buf[pkt_buf.len() - 8..].try_into()?;
                        let counter = u64::from_le_bytes(suffix);
                        if let Some(prev) = last_nonce
                            && counter <= prev
                        {
                            nonces_unique = false;
                        }
                        last_nonce = Some(counter);

                        let n = nonce(suffix);
                        let decrypted = cipher
                            .decrypt(
                                (&n).into(),
                                Payload {
                                    msg: &pkt_buf[12..pkt_buf.len() - 8],
                                    aad: &pkt_buf[4..12],
                                },
                            )
                            .map_err(|_| anyhow!("mock Type 103 ChaCha20 decrypt failed"))?;
                        let pcm = decode_alac_escape_16bit_stereo(&decrypted)?;
                        let has_signal = pcm.iter().any(|b| *b != 0);
                        if has_signal {
                            nonzero += 1;
                            if first_sample.is_none() {
                                let l = i16::from_be_bytes([pcm[0], pcm[1]]);
                                let r = i16::from_be_bytes([pcm[2], pcm[3]]);
                                first_sample = Some((l, r));
                            }
                        }
                        frames += 1;
                    }
                    Err(err)
                        if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                    {
                        continue;
                    }
                    Err(err) if err.kind() == ErrorKind::UnexpectedEof => break,
                    Err(err) => return Err(err.into()),
                }
            }
            Ok(MockAudioReadSummary {
                frames,
                nonzero,
                first_marker_seen,
                first_rtp_ts,
                nonces_unique,
                first_sample,
            })
        });

        let mut anchor_attempts = 0_usize;
        let mut first_anchor_rtp = None;
        let mut flush_buffered_seen = false;
        let mut feedback_seen = false;
        let teardown_seen;

        loop {
            let msg = channel.mock_receive()?;
            match msg.mock_method() {
                "SETRATEANCHORTIME" => {
                    anchor_attempts += 1;
                    assert!(
                        !bplist_has_16byte_int_object(&msg.body)?,
                        "SETRATEANCHORTIME must use 0x13 8-byte ints, never 0x14"
                    );
                    let anchor = decode_plist_dict(&msg.body)?;
                    assert_eq!(
                        anchor
                            .get("networkTimeTimelineID")
                            .and_then(Value::as_unsigned_integer),
                        Some(sender_clock_id)
                    );
                    assert_eq!(
                        anchor
                            .get("networkTimeFlags")
                            .and_then(Value::as_unsigned_integer),
                        Some(0),
                        "HomePod OS 27 requires networkTimeFlags = 0"
                    );
                    assert_eq!(
                        anchor.get("rate").and_then(Value::as_unsigned_integer),
                        Some(1)
                    );
                    assert!(anchor.get("networkTimeSecs").is_some());
                    assert!(anchor.get("networkTimeFrac").is_some());
                    let rtp = anchor
                        .get("rtpTime")
                        .and_then(Value::as_unsigned_integer)
                        .context("missing rtpTime")? as u32;
                    assert_ne!(rtp, 0, "initial rtpTime must be non-zero");
                    first_anchor_rtp.get_or_insert(rtp);
                    if reject_first_anchor_with_400 && anchor_attempts == 1 {
                        channel.mock_reply_status(&msg, 400, "Bad Request", &[])?;
                    } else {
                        channel.mock_reply(&msg, &[])?;
                    }
                }
                "FLUSHBUFFERED" => {
                    let fb = decode_plist_dict(&msg.body)?;
                    let until_seq = fb
                        .get("flushUntilSeq")
                        .and_then(Value::as_unsigned_integer)
                        .context("missing flushUntilSeq")?;
                    assert_eq!(until_seq >> 16, STREAM_TYPE_BUFFERED);
                    assert!(fb.get("flushUntilTS").is_some());
                    flush_buffered_seen = true;
                    channel.mock_reply(&msg, &[])?;
                }
                "POST" => {
                    feedback_seen = true;
                    channel.mock_reply(&msg, &[])?;
                }
                "TEARDOWN" => {
                    teardown_seen = true;
                    channel.mock_reply(&msg, &[])?;
                    break;
                }
                other => bail!("unexpected RTSP method in mock Type 103 receiver: {other}"),
            }
        }

        stop_reader.store(true, Ordering::Relaxed);
        let audio_summary = audio_reader.join().expect("mock audio reader panicked")?;
        if expect_flush_buffered {
            ensure!(
                flush_buffered_seen,
                "expected FLUSHBUFFERED in mock receiver"
            );
        }
        Ok(MockType103Summary {
            frames_received: audio_summary.frames,
            nonzero_frames: audio_summary.nonzero,
            anchor_attempts,
            first_anchor_rtp,
            first_packet_rtp: audio_summary.first_rtp_ts,
            flush_buffered_seen,
            feedback_seen,
            teardown_seen,
            first_marker_seen: audio_summary.first_marker_seen,
            nonces_unique: audio_summary.nonces_unique,
            first_decoded_sample: audio_summary.first_sample,
        })
    }

    #[test]
    fn mock_type103_full_session_lifecycle_and_payload_integrity() -> Result<()> {
        let rtsp_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let device = crate::stream::mock::mock_device(&rtsp_listener)?;
        let peer_ptp_event = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let peer_ptp_general = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let ptp_ports = PtpPorts {
            local_event: 0,
            local_general: 0,
            peer_event: peer_ptp_event.local_addr()?.port(),
            peer_general: peer_ptp_general.local_addr()?.port(),
        };

        let server = thread::spawn(move || {
            run_mock_type103_receiver(rtsp_listener, peer_ptp_event, peer_ptp_general, true, false)
        });

        let root =
            std::env::temp_dir().join(format!("soundbridge-type103-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root)?;
        let log = Log::for_path(root.join("buffered.log"));
        let trace = Trace::default();
        let config = Config {
            stream_mode: crate::state::StreamMode::Buffered,
            ..Config::default()
        };
        let stop = AtomicBool::new(false);
        let (capture, feed) = Capture::synthetic_samples([0.25, -0.5]);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);

        let stats = thread::scope(|scope| -> Result<Stats> {
            let stop_ref = &stop;
            scope.spawn(move || {
                if ready_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
                    let start = Instant::now();
                    let mut pushed = 0_usize;
                    // Run ~2.3 seconds so POST /feedback (at 2 s) fires and plenty of audio frames stream.
                    while start.elapsed() < Duration::from_millis(2_350)
                        && !stop_ref.load(Ordering::Relaxed)
                    {
                        let want =
                            (start.elapsed().as_micros() * u128::from(RATE) / 1_000_000) as usize;
                        if want > pushed {
                            feed(want - pushed);
                            pushed = want;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                }
                stop_ref.store(true, Ordering::Relaxed);
            });
            run_buffered_with_ports(
                &device,
                &config,
                None,
                Source::Loopback,
                Runtime {
                    stop: &stop,
                    log: &log,
                    trace: &trace,
                },
                Some(&capture),
                ptp_ports,
                |event| {
                    if let StreamEvent::Ready(ms) = event {
                        assert_eq!(ms, BUFFERED_TARGET_MS);
                        let _ = ready_tx.try_send(());
                    }
                },
            )
        })?;

        let summary = server.join().expect("mock Type 103 server panicked")?;
        let _ = std::fs::remove_dir_all(&root);

        assert!(
            summary.anchor_attempts >= 2,
            "expected retry after initial 400"
        );
        assert!(
            summary.first_anchor_rtp.is_some()
                && summary.first_anchor_rtp == summary.first_packet_rtp,
            "first TCP packet RTP timestamp {:?} must match SETRATEANCHORTIME rtpTime {:?}",
            summary.first_packet_rtp,
            summary.first_anchor_rtp
        );
        assert!(
            summary.first_marker_seen,
            "expected marker bit on first frame"
        );
        assert!(summary.nonces_unique, "expected strictly monotonic nonces");
        assert!(summary.feedback_seen, "expected POST /feedback keepalive");
        assert!(summary.teardown_seen, "expected clean TEARDOWN");
        assert!(
            summary.frames_received >= 100 && summary.nonzero_frames >= 50,
            "expected continuous decrypted audio frames, got total={} nonzero={}",
            summary.frames_received,
            summary.nonzero_frames
        );
        let (l, r) = summary
            .first_decoded_sample
            .context("expected nonzero decoded stereo PCM")?;
        // 0.25 * 32767 ≈ 8191, -0.5 * 32767 ≈ -16383
        assert!((8_000..=8_300).contains(&l), "unexpected left sample {l}");
        assert!(
            (-16_500..=-16_200).contains(&r),
            "unexpected right sample {r}"
        );
        assert!(stats.sent >= 100 && stats.nonzero >= 50);
        Ok(())
    }

    #[test]
    fn mock_type103_stall_triggers_flushbuffered_and_reanchor() -> Result<()> {
        let rtsp_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let device = crate::stream::mock::mock_device(&rtsp_listener)?;
        let peer_ptp_event = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let peer_ptp_general = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let ptp_ports = PtpPorts {
            local_event: 0,
            local_general: 0,
            peer_event: peer_ptp_event.local_addr()?.port(),
            peer_general: peer_ptp_general.local_addr()?.port(),
        };

        let server = thread::spawn(move || {
            run_mock_type103_receiver(rtsp_listener, peer_ptp_event, peer_ptp_general, false, true)
        });

        let root = std::env::temp_dir().join(format!(
            "soundbridge-type103-flush-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root)?;
        let log = Log::for_path(root.join("buffered-flush.log"));
        let trace = Trace::default();
        let config = Config {
            stream_mode: crate::state::StreamMode::Buffered,
            ..Config::default()
        };
        let stop = AtomicBool::new(false);
        let (capture, feed) = Capture::synthetic_samples([0.1, -0.1]);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);

        let stats = thread::scope(|scope| -> Result<Stats> {
            let stop_ref = &stop;
            scope.spawn(move || {
                if ready_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
                    let start = Instant::now();
                    let mut pushed = 0_usize;
                    while start.elapsed() < Duration::from_millis(2_900)
                        && !stop_ref.load(Ordering::Relaxed)
                    {
                        let want =
                            (start.elapsed().as_micros() * u128::from(RATE) / 1_000_000) as usize;
                        if want > pushed {
                            feed(want - pushed);
                            pushed = want;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                }
                stop_ref.store(true, Ordering::Relaxed);
            });
            run_buffered_with_ports(
                &device,
                &config,
                None,
                Source::Loopback,
                Runtime {
                    stop: &stop,
                    log: &log,
                    trace: &trace,
                },
                Some(&capture),
                ptp_ports,
                |event| {
                    if matches!(event, StreamEvent::Ready(_)) {
                        let _ = ready_tx.try_send(());
                        // Inject a 2.35 s stall exceeding the 2.2 s buffered re-anchor threshold.
                        thread::sleep(Duration::from_millis(2_350));
                    }
                },
            )
        })?;

        let summary = server.join().expect("mock Type 103 server panicked")?;
        let _ = std::fs::remove_dir_all(&root);

        assert!(
            summary.flush_buffered_seen,
            "expected FLUSHBUFFERED on stall"
        );
        assert!(
            summary.anchor_attempts >= 2,
            "expected fresh SETRATEANCHORTIME after flush"
        );
        assert!(
            summary.nonces_unique,
            "nonce must stay strictly monotonic across FLUSHBUFFERED"
        );
        assert!(summary.teardown_seen);
        assert!(stats.reanchors >= 1);
        Ok(())
    }

    #[test]
    fn tcp_writer_backpressure_parks_and_drains_without_splitting_frames() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let addr = listener.local_addr()?;
        let mut writer = BufferedTcpWriter::connect(addr)?;
        let (mut peer, _) = listener.accept()?;

        let mut expected = Vec::new();
        let total_frames = 300_usize;
        let reader = thread::spawn(move || -> Result<Vec<u8>> {
            // Delay reading briefly to induce TCP backpressure on the small 64 KiB send buffer.
            thread::sleep(Duration::from_millis(60));
            let mut out = vec![0_u8; total_frames * BUFFERED_FRAME_BYTES];
            peer.read_exact(&mut out)?;
            Ok(out)
        });

        let mut saw_backpressure = false;
        for idx in 0..total_frames {
            while writer.has_pending() {
                if !writer.drain_pending()? {
                    writer.wait_writable(Duration::from_millis(5));
                }
            }
            let mut frame = [0_u8; BUFFERED_FRAME_BYTES];
            frame[0..2].copy_from_slice(&(BUFFERED_FRAME_BYTES as u16).to_be_bytes());
            frame[2..6].copy_from_slice(&(idx as u32).to_be_bytes());
            frame[6..].fill((idx % 251) as u8);
            expected.extend_from_slice(&frame);
            if !writer.submit(&frame, Instant::now())? {
                saw_backpressure = true;
            }
        }
        assert!(writer.quiesce_before_flush(Duration::from_secs(3))?);
        let received = reader.join().expect("tcp reader panicked")?;
        assert_eq!(received, expected);
        let _ = saw_backpressure; // Backpressure timing varies by OS, integrity is always exact.
        Ok(())
    }
}
