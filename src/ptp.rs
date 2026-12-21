// AirPlay 2 gPTP (IEEE 802.1AS unicast) grandmaster timing engine.
// Wire format based on IEEE 802.1AS / music-assistant/airplay-cli (Apache-2.0)
// and OwnTone libairptp conventions.
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use uuid::Uuid;

use crate::stream::Worker;

pub const PTP_EVENT_PORT: u16 = 319;
pub const PTP_GENERAL_PORT: u16 = 320;
const PTP_MCAST_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 1, 129);
pub const PTP_SEAT_EXCHANGES: u64 = 3;
pub const PTP_SETTLE_MS: u64 = 250;
const PTP_OFFSET_SNAP_NS: i64 = 1_000_000;
const PTP_OFFSET_EMA_DIV: i64 = 8;

const PTP_VERSION: u8 = 2;
const PTP_DOMAIN: u8 = 0;
const PTP_HDR_LEN: usize = 34;

// Message types (low nibble of byte 0; high nibble majorSdoId = 1 -> 0x10 | type).
const PTP_MSG_SYNC: u8 = 0x0;
const PTP_MSG_DELAY_REQ: u8 = 0x1;
const PTP_MSG_PDELAY_REQ: u8 = 0x2;
const PTP_MSG_PDELAY_RESP: u8 = 0x3;
const PTP_MSG_FOLLOW_UP: u8 = 0x8;
const PTP_MSG_DELAY_RESP: u8 = 0x9;
const PTP_MSG_PDELAY_RESP_FUP: u8 = 0xA;
const PTP_MSG_ANNOUNCE: u8 = 0xB;
const PTP_MSG_SIGNALING: u8 = 0xC;

// Unicast negotiation TLVs (IEEE 1588 section 16.1).
const PTP_TLV_REQUEST_UNICAST: u16 = 0x0004;
const PTP_TLV_GRANT_UNICAST: u16 = 0x0005;
const PTP_TLV_PATH_TRACE: u16 = 0x0008;

// flagField (octet6 << 8 | octet7).
const PTP_FLAG_TWO_STEP: u16 = 0x0200;
const PTP_FLAG_UNICAST: u16 = 0x0400;
const PTP_FLAG_PTP_TIMESCALE: u16 = 0x0008;

// iOS-compatible grandmaster dataset (outranks HomePod/Sonos default priority 248).
const PTP_PRIORITY1: u8 = 128;
const PTP_PRIORITY2: u8 = 128;
const PTP_CLOCK_CLASS: u8 = 6;
const PTP_CLOCK_ACCURACY: u8 = 0x21;
const PTP_LOG_VARIANCE: u16 = 0x436A;
const PTP_TIME_SOURCE: u8 = 0x20; // GPS

const PTP_LOG_ANNOUNCE_INTERVAL: i8 = 0; // 1 s
const PTP_LOG_SYNC_INTERVAL: i8 = -3; // 125 ms

const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(1);
const SYNC_INTERVAL: Duration = Duration::from_millis(125);
const SIGNALING_INTERVAL: Duration = Duration::from_secs(1);
const KICK_FOLLOWUP_ANNOUNCE: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug)]
pub struct PtpPorts {
    pub local_event: u16,
    pub local_general: u16,
    pub peer_event: u16,
    pub peer_general: u16,
}

impl PtpPorts {
    pub const STANDARD: Self = Self {
        local_event: PTP_EVENT_PORT,
        local_general: PTP_GENERAL_PORT,
        peer_event: PTP_EVENT_PORT,
        peer_general: PTP_GENERAL_PORT,
    };
}

/// Monotonic nanosecond clock anchored to Unix epoch for gPTP timestamps and
/// `SETRATEANCHORTIME` anchors.
#[derive(Clone, Copy, Debug)]
pub struct PtpClock {
    epoch: Instant,
    origin_ns: u64,
}

impl PtpClock {
    pub fn new() -> Result<Self> {
        let epoch = Instant::now();
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock precedes Unix epoch")?;
        let origin_ns = unix
            .as_secs()
            .saturating_mul(1_000_000_000)
            .saturating_add(u64::from(unix.subsec_nanos()));
        Ok(Self { epoch, origin_ns })
    }

    pub fn at_ns(self, at: Instant) -> u64 {
        let elapsed = at.saturating_duration_since(self.epoch).as_nanos();
        self.origin_ns
            .saturating_add(elapsed.min(u128::from(u64::MAX)) as u64)
    }

    pub fn now_ns(self) -> u64 {
        self.at_ns(Instant::now())
    }
}

/// Converts a nanosecond PTP timestamp into AirPlay 2 `SETRATEANCHORTIME`
/// `(networkTimeSecs, networkTimeFrac)` where `networkTimeFrac` is a 64-bit
/// fixed-point fraction of a second (`1 / 2^64` units).
pub fn ns_to_network_time(ns: u64) -> (u64, u64) {
    let secs = ns / 1_000_000_000;
    let rem_ns = ns % 1_000_000_000;
    let frac32 = (rem_ns << 32) / 1_000_000_000;
    (secs, frac32 << 32)
}

/// Derives a deterministic 63-bit locally-administered EUI-64 clock ID from
/// the sender UUID (bit 63 cleared so binary plist encoding stays unsigned/signed-safe).
pub fn clock_id_from_sender(sender_id: &Uuid) -> u64 {
    let b = sender_id.as_bytes();
    let b0 = (b[0] & 0x7c) | 0x02; // locally-administered, unicast, positive i64
    u64::from_be_bytes([b0, b[1], b[2], 0xFF, 0xFE, b[3], b[4], b[5]])
}

/// Formats the 8-byte PTP clock ID as colon-separated uppercase hex (`deviceID` in PTP SETUP).
pub fn ptp_device_id(clock_id: u64) -> String {
    let b = clock_id.to_be_bytes();
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]
    )
}

/// Formats the 6 MAC bytes underlying the EUI-64 PTP clock ID (`macAddress` in PTP SETUP).
pub fn ptp_mac_address(clock_id: u64) -> String {
    let b = clock_id.to_be_bytes();
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        b[0], b[1], b[2], b[5], b[6], b[7]
    )
}

pub struct PtpHealth {
    delay_reqs: AtomicU64,
    pdelay_reqs: AtomicU64,
    signaling_grants: AtomicU64,
    announces_sent: AtomicU64,
    syncs_sent: AtomicU64,
    peer_announces: AtomicU64,
    peer_gm_clock_id: AtomicU64,
    peer_prio1: AtomicU64,
    last_exchange_ms_plus_one: AtomicU64,
    third_exchange_ms_plus_one: AtomicU64,
    follow_mode: AtomicBool,
    follow_locked: AtomicBool,
    follow_clock_id: AtomicU64,
    follow_offset_ns: AtomicI64,
    follow_syncs: AtomicU64,
}

impl PtpHealth {
    pub fn new() -> Self {
        Self {
            delay_reqs: AtomicU64::new(0),
            pdelay_reqs: AtomicU64::new(0),
            signaling_grants: AtomicU64::new(0),
            announces_sent: AtomicU64::new(0),
            syncs_sent: AtomicU64::new(0),
            peer_announces: AtomicU64::new(0),
            peer_gm_clock_id: AtomicU64::new(0),
            peer_prio1: AtomicU64::new(0),
            last_exchange_ms_plus_one: AtomicU64::new(0),
            third_exchange_ms_plus_one: AtomicU64::new(0),
            follow_mode: AtomicBool::new(false),
            follow_locked: AtomicBool::new(false),
            follow_clock_id: AtomicU64::new(0),
            follow_offset_ns: AtomicI64::new(0),
            follow_syncs: AtomicU64::new(0),
        }
    }

    fn note_exchange(&self, at: Instant, clock: PtpClock) {
        let ms = at.saturating_duration_since(clock.epoch).as_millis() as u64;
        self.last_exchange_ms_plus_one
            .store(ms.saturating_add(1), Ordering::Relaxed);
        if self.clock_probes() >= PTP_SEAT_EXCHANGES {
            let _ = self.third_exchange_ms_plus_one.compare_exchange(
                0,
                ms.saturating_add(1),
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
        }
    }

    /// Number of Delay_Req / Pdelay_Req exchanges where the receiver actively measured our clock.
    pub fn clock_probes(&self) -> u64 {
        self.delay_reqs.load(Ordering::Relaxed) + self.pdelay_reqs.load(Ordering::Relaxed)
    }

    pub fn exchange_count(&self) -> u64 {
        self.clock_probes()
            + self.signaling_grants.load(Ordering::Relaxed)
            + self.follow_syncs.load(Ordering::Relaxed)
    }

    pub fn peer_gm_clock_id(&self) -> Option<u64> {
        let id = self.peer_gm_clock_id.load(Ordering::Acquire);
        (id != 0).then_some(id)
    }

    pub fn is_follow_locked(&self) -> bool {
        self.follow_mode.load(Ordering::Acquire)
            && self.follow_locked.load(Ordering::Acquire)
            && self.follow_clock_id.load(Ordering::Acquire) != 0
    }

    /// True once the receiver has completed at least 3 timing probes and had 250 ms
    /// for its servo to settle (or once follow-clock mode has locked onto the peer's Sync stream).
    pub fn is_settled(&self, now: Instant, clock: PtpClock) -> bool {
        if self.follow_mode.load(Ordering::Acquire) {
            return self.is_follow_locked()
                && self.follow_syncs.load(Ordering::Acquire) >= PTP_SEAT_EXCHANGES;
        }
        let third_plus_one = self.third_exchange_ms_plus_one.load(Ordering::Acquire);
        if third_plus_one == 0 {
            return false;
        }
        let now_ms = now.saturating_duration_since(clock.epoch).as_millis() as u64;
        now_ms.saturating_sub(third_plus_one - 1) >= PTP_SETTLE_MS
    }

    pub fn snapshot_summary(&self) -> String {
        let mode = if self.follow_mode.load(Ordering::Relaxed) {
            "follow"
        } else {
            "gm"
        };
        let peer_gm = self.peer_gm_clock_id.load(Ordering::Relaxed);
        let follow_syncs = self.follow_syncs.load(Ordering::Relaxed);
        let mut s = format!(
            "mode={mode}, announces={}, syncs={}, delay_reqs={}, pdelay_reqs={}, grants={}, peer_announces={}",
            self.announces_sent.load(Ordering::Relaxed),
            self.syncs_sent.load(Ordering::Relaxed),
            self.delay_reqs.load(Ordering::Relaxed),
            self.pdelay_reqs.load(Ordering::Relaxed),
            self.signaling_grants.load(Ordering::Relaxed),
            self.peer_announces.load(Ordering::Relaxed),
        );
        if peer_gm != 0 {
            let prio1 = self.peer_prio1.load(Ordering::Relaxed);
            s.push_str(&format!(", peer_gm=0x{peer_gm:016x}(p1={prio1})"));
        }
        if follow_syncs > 0 {
            let off_ms = self.follow_offset_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0;
            s.push_str(&format!(
                ", follow_syncs={follow_syncs}(off={off_ms:+.2}ms)"
            ));
        }
        s
    }
}

struct PendingPeerSync {
    seq: u16,
    rx_ns: u64,
    corr_ns: i64,
}

fn fold_follow_offset(health: &PtpHealth, raw_offset: i64) {
    if !health.follow_locked.load(Ordering::Relaxed) {
        health.follow_offset_ns.store(raw_offset, Ordering::Release);
        health.follow_locked.store(true, Ordering::Release);
        return;
    }
    let current = health.follow_offset_ns.load(Ordering::Relaxed);
    let delta = raw_offset.saturating_sub(current);
    let next = if delta.abs() > PTP_OFFSET_SNAP_NS {
        raw_offset
    } else {
        current.saturating_add(delta / PTP_OFFSET_EMA_DIV)
    };
    health.follow_offset_ns.store(next, Ordering::Release);
}

fn try_join_ptp_multicast(sock: &UdpSocket, local: IpAddr) {
    if let IpAddr::V4(v4) = local
        && !v4.is_loopback()
    {
        let _ = sock.join_multicast_v4(&PTP_MCAST_ADDR, &v4);
    }
}

pub struct PtpEngine {
    clock: PtpClock,
    clock_id: u64,
    health: Arc<PtpHealth>,
    kick: Arc<AtomicBool>,
    worker: Worker,
    #[cfg(test)]
    local_event_port: u16,
    #[cfg(test)]
    local_general_port: u16,
}

impl PtpEngine {
    pub fn start(local: IpAddr, peer: IpAddr, clock_id: u64, ports: PtpPorts) -> Result<Self> {
        let clock = PtpClock::new()?;
        let event_sock = UdpSocket::bind(SocketAddr::new(local, ports.local_event)).with_context(
            || {
                format!(
                    "bind AirPlay 2 PTP event socket (UDP {}); another PTP service may be using port 319 — close it or switch to Low-Latency Mode",
                    ports.local_event
                )
            },
        )?;
        let general_sock = UdpSocket::bind(SocketAddr::new(local, ports.local_general))
            .with_context(|| {
                format!(
                    "bind AirPlay 2 PTP general socket (UDP {}); another PTP service may be using port 320 — close it or switch to Low-Latency Mode",
                    ports.local_general
                )
            })?;
        try_join_ptp_multicast(&event_sock, local);
        try_join_ptp_multicast(&general_sock, local);
        event_sock.set_nonblocking(true)?;
        general_sock.set_nonblocking(true)?;
        #[cfg(test)]
        let local_event_port = event_sock.local_addr()?.port();
        #[cfg(test)]
        let local_general_port = general_sock.local_addr()?.port();

        let peer_event_addr = SocketAddr::new(peer, ports.peer_event);
        let peer_general_addr = SocketAddr::new(peer, ports.peer_general);
        let health = Arc::new(PtpHealth::new());
        let kick = Arc::new(AtomicBool::new(false));
        let worker_health = health.clone();
        let worker_kick = kick.clone();

        let worker = Worker::start("airplay-ptp", move |stop| {
            let mut announce_seq = 0_u16;
            let mut sync_seq = 0_u16;
            let mut signaling_seq = 0_u16;
            let mut next_announce = Instant::now();
            let mut next_sync = Instant::now();
            let mut next_signaling = Instant::now();
            let mut second_kick_announce: Option<Instant> = None;
            let mut pending_peer_sync: Option<PendingPeerSync> = None;
            let mut buf = [0_u8; 512];

            while !stop.load(Ordering::Relaxed) {
                let now = Instant::now();
                let following = worker_health.follow_mode.load(Ordering::Acquire);
                if following {
                    let _ = worker_kick.swap(false, Ordering::AcqRel);
                    second_kick_announce = None;
                } else {
                    if worker_kick.swap(false, Ordering::AcqRel) {
                        let _ = send_announce(
                            &general_sock,
                            peer_general_addr,
                            clock_id,
                            announce_seq,
                            &worker_health,
                        );
                        announce_seq = announce_seq.wrapping_add(1);
                        let _ = send_apple_signaling(
                            &general_sock,
                            peer_general_addr,
                            clock_id,
                            signaling_seq,
                        );
                        signaling_seq = signaling_seq.wrapping_add(1);
                        let _ = send_sync_and_followup(
                            &event_sock,
                            &general_sock,
                            peer_event_addr,
                            peer_general_addr,
                            clock_id,
                            sync_seq,
                            clock,
                            &worker_health,
                        );
                        sync_seq = sync_seq.wrapping_add(1);
                        second_kick_announce = Some(now + KICK_FOLLOWUP_ANNOUNCE);
                        next_announce = now + ANNOUNCE_INTERVAL;
                        next_signaling = now + SIGNALING_INTERVAL;
                        next_sync = now + SYNC_INTERVAL;
                    }

                    if second_kick_announce.is_some_and(|at| now >= at) {
                        second_kick_announce = None;
                        let _ = send_announce(
                            &general_sock,
                            peer_general_addr,
                            clock_id,
                            announce_seq,
                            &worker_health,
                        );
                        announce_seq = announce_seq.wrapping_add(1);
                        let _ = send_apple_signaling(
                            &general_sock,
                            peer_general_addr,
                            clock_id,
                            signaling_seq,
                        );
                        signaling_seq = signaling_seq.wrapping_add(1);
                    }

                    if now >= next_announce {
                        let _ = send_announce(
                            &general_sock,
                            peer_general_addr,
                            clock_id,
                            announce_seq,
                            &worker_health,
                        );
                        announce_seq = announce_seq.wrapping_add(1);
                        next_announce = now + ANNOUNCE_INTERVAL;
                    }

                    if now >= next_signaling {
                        let _ = send_apple_signaling(
                            &general_sock,
                            peer_general_addr,
                            clock_id,
                            signaling_seq,
                        );
                        signaling_seq = signaling_seq.wrapping_add(1);
                        next_signaling = now + SIGNALING_INTERVAL;
                    }

                    if now >= next_sync {
                        let _ = send_sync_and_followup(
                            &event_sock,
                            &general_sock,
                            peer_event_addr,
                            peer_general_addr,
                            clock_id,
                            sync_seq,
                            clock,
                            &worker_health,
                        );
                        sync_seq = sync_seq.wrapping_add(1);
                        next_sync = now + SYNC_INTERVAL;
                    }
                }

                // Drain event port (Delay_Req, Pdelay_Req, and peer Sync in follow mode).
                loop {
                    match event_sock.recv_from(&mut buf) {
                        Ok((len, src)) if src.ip() == peer && len >= PTP_HDR_LEN => {
                            let rx_at = Instant::now();
                            let rx_ns = clock.at_ns(rx_at);
                            let msg_type = buf[0] & 0x0F;
                            match msg_type {
                                PTP_MSG_DELAY_REQ => {
                                    if !following {
                                        worker_health.delay_reqs.fetch_add(1, Ordering::AcqRel);
                                        worker_health.note_exchange(rx_at, clock);
                                        let reply = build_delay_resp(&buf[..len], rx_ns, clock_id);
                                        let _ = general_sock.send_to(
                                            &reply,
                                            SocketAddr::new(src.ip(), ports.peer_general),
                                        );
                                    }
                                }
                                PTP_MSG_PDELAY_REQ => {
                                    worker_health.pdelay_reqs.fetch_add(1, Ordering::AcqRel);
                                    worker_health.note_exchange(rx_at, clock);
                                    let resp = build_pdelay_resp(&buf[..len], rx_ns, clock_id);
                                    let _ = event_sock.send_to(
                                        &resp,
                                        SocketAddr::new(src.ip(), ports.peer_event),
                                    );
                                    let fup = build_pdelay_resp_followup(
                                        &buf[..len],
                                        clock.now_ns(),
                                        clock_id,
                                    );
                                    let _ = general_sock.send_to(
                                        &fup,
                                        SocketAddr::new(src.ip(), ports.peer_general),
                                    );
                                }
                                PTP_MSG_SYNC if following && len >= PTP_HDR_LEN + 10 => {
                                    let flags = u16::from_be_bytes([buf[6], buf[7]]);
                                    let seq = u16::from_be_bytes([buf[30], buf[31]]);
                                    let corr_ns = read_ptp_correction_ns(&buf[..len]);
                                    if (flags & PTP_FLAG_TWO_STEP) != 0 {
                                        pending_peer_sync = Some(PendingPeerSync {
                                            seq,
                                            rx_ns,
                                            corr_ns,
                                        });
                                    } else {
                                        let t1 = read_ptp_ts(&buf[PTP_HDR_LEN..PTP_HDR_LEN + 10]);
                                        let raw_off = (i128::from(t1) + i128::from(corr_ns)
                                            - i128::from(rx_ns))
                                        .clamp(i128::from(i64::MIN), i128::from(i64::MAX))
                                            as i64;
                                        fold_follow_offset(&worker_health, raw_off);
                                        worker_health.follow_syncs.fetch_add(1, Ordering::AcqRel);
                                    }
                                }
                                _ => {}
                            }
                        }
                        Ok(_) => {}
                        Err(err)
                            if matches!(
                                err.kind(),
                                ErrorKind::WouldBlock
                                    | ErrorKind::TimedOut
                                    | ErrorKind::Interrupted
                                    | ErrorKind::ConnectionReset
                            ) =>
                        {
                            break;
                        }
                        Err(err) => return Err(err.into()),
                    }
                }

                // Drain general port (Signaling unicast requests, peer Announce, peer Follow_Up).
                loop {
                    match general_sock.recv_from(&mut buf) {
                        Ok((len, src)) if src.ip() == peer && len >= PTP_HDR_LEN => {
                            let rx_at = Instant::now();
                            let msg_type = buf[0] & 0x0F;
                            match msg_type {
                                PTP_MSG_SIGNALING => {
                                    if !following
                                        && let Some(reply) =
                                            build_signaling_grant(&buf[..len], clock_id)
                                    {
                                        worker_health
                                            .signaling_grants
                                            .fetch_add(1, Ordering::AcqRel);
                                        worker_health.note_exchange(rx_at, clock);
                                        let _ = general_sock.send_to(
                                            &reply,
                                            SocketAddr::new(src.ip(), ports.peer_general),
                                        );
                                    }
                                }
                                PTP_MSG_ANNOUNCE => {
                                    worker_health.peer_announces.fetch_add(1, Ordering::Relaxed);
                                    if len >= PTP_HDR_LEN + 27 {
                                        let prio1 = u64::from(buf[PTP_HDR_LEN + 13]);
                                        let gm = u64::from_be_bytes([
                                            buf[PTP_HDR_LEN + 19],
                                            buf[PTP_HDR_LEN + 20],
                                            buf[PTP_HDR_LEN + 21],
                                            buf[PTP_HDR_LEN + 22],
                                            buf[PTP_HDR_LEN + 23],
                                            buf[PTP_HDR_LEN + 24],
                                            buf[PTP_HDR_LEN + 25],
                                            buf[PTP_HDR_LEN + 26],
                                        ]);
                                        worker_health.peer_prio1.store(prio1, Ordering::Relaxed);
                                        if gm != 0 && gm != clock_id {
                                            worker_health
                                                .peer_gm_clock_id
                                                .store(gm, Ordering::Release);
                                            if following {
                                                let prev = worker_health
                                                    .follow_clock_id
                                                    .swap(gm, Ordering::AcqRel);
                                                if prev != 0 && prev != gm {
                                                    worker_health
                                                        .follow_locked
                                                        .store(false, Ordering::Release);
                                                    pending_peer_sync = None;
                                                }
                                            }
                                        }
                                    }
                                }
                                PTP_MSG_FOLLOW_UP if following && len >= PTP_HDR_LEN + 10 => {
                                    let seq = u16::from_be_bytes([buf[30], buf[31]]);
                                    if let Some(pending) = pending_peer_sync.as_ref()
                                        && pending.seq == seq
                                    {
                                        let t1 = read_ptp_ts(&buf[PTP_HDR_LEN..PTP_HDR_LEN + 10]);
                                        let corr_fup = read_ptp_correction_ns(&buf[..len]);
                                        let raw_off = (i128::from(t1)
                                            + i128::from(pending.corr_ns)
                                            + i128::from(corr_fup)
                                            - i128::from(pending.rx_ns))
                                        .clamp(i128::from(i64::MIN), i128::from(i64::MAX))
                                            as i64;
                                        pending_peer_sync = None;
                                        fold_follow_offset(&worker_health, raw_off);
                                        worker_health.follow_syncs.fetch_add(1, Ordering::AcqRel);
                                    }
                                }
                                _ => {}
                            }
                        }
                        Ok(_) => {}
                        Err(err)
                            if matches!(
                                err.kind(),
                                ErrorKind::WouldBlock
                                    | ErrorKind::TimedOut
                                    | ErrorKind::Interrupted
                                    | ErrorKind::ConnectionReset
                            ) =>
                        {
                            break;
                        }
                        Err(err) => return Err(err.into()),
                    }
                }

                thread::park_timeout(Duration::from_millis(10));
            }
            Ok(())
        })?;

        Ok(Self {
            clock,
            clock_id,
            health,
            kick,
            worker,
            #[cfg(test)]
            local_event_port,
            #[cfg(test)]
            local_general_port,
        })
    }

    #[cfg(test)]
    pub fn clock(&self) -> PtpClock {
        self.clock
    }

    /// Active timeline clock ID: our own GM clock ID normally, or the receiver's
    /// grandmaster clock ID once receiver-clock follow mode has locked.
    pub fn master_clock_id(&self) -> u64 {
        if self.health.is_follow_locked() {
            self.health.follow_clock_id.load(Ordering::Acquire)
        } else {
            self.clock_id
        }
    }

    /// Timestamp on the active timeline at local instant `at`.
    pub fn master_at_ns(&self, at: Instant) -> u64 {
        let local = self.clock.at_ns(at);
        if self.health.is_follow_locked() {
            let offset = self.health.follow_offset_ns.load(Ordering::Acquire);
            (i128::from(local) + i128::from(offset)).clamp(0, i128::from(u64::MAX)) as u64
        } else {
            local
        }
    }

    /// Switches from serving our GM clock to following the receiver's own PTP clock
    /// (for standalone HomePod OS 27 devices that refuse to slave to a third-party GM).
    pub fn enable_follow_mode(&self) {
        if let Some(peer_gm) = self.health.peer_gm_clock_id() {
            self.health
                .follow_clock_id
                .store(peer_gm, Ordering::Release);
        }
        self.health.follow_mode.store(true, Ordering::Release);
        self.worker.unpark();
    }

    pub fn is_settled(&self) -> bool {
        self.health.is_settled(Instant::now(), self.clock)
    }

    pub fn health(&self) -> &Arc<PtpHealth> {
        &self.health
    }

    /// Triggers an immediate Announce + Signaling + Sync/Follow_Up burst plus a
    /// follow-up Announce 150 ms later (call right after `SETPEERSX`).
    pub fn kick(&self) {
        self.kick.store(true, Ordering::Release);
        self.worker.unpark();
    }

    pub fn check(&self) -> Result<()> {
        self.worker.check("AirPlay 2 PTP timing")
    }

    pub fn request_stop(&self) {
        self.worker.request_stop();
    }

    #[cfg(test)]
    pub fn local_ports(&self) -> (u16, u16) {
        (self.local_event_port, self.local_general_port)
    }
}

fn read_ptp_ts(src: &[u8]) -> u64 {
    let sec = (u64::from(src[0]) << 40)
        | (u64::from(src[1]) << 32)
        | (u64::from(src[2]) << 24)
        | (u64::from(src[3]) << 16)
        | (u64::from(src[4]) << 8)
        | u64::from(src[5]);
    let nsec = u32::from_be_bytes([src[6], src[7], src[8], src[9]]);
    sec.saturating_mul(1_000_000_000)
        .saturating_add(u64::from(nsec))
}

fn read_ptp_correction_ns(hdr: &[u8]) -> i64 {
    // IEEE 1588 correctionField is signed 64-bit scaled nanoseconds (units of 2^-16 ns).
    let raw = i64::from_be_bytes([
        hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
    ]);
    raw >> 16
}

fn write_ptp_ts(dst: &mut [u8], ns: u64) {
    let sec = ns / 1_000_000_000;
    let nsec = (ns % 1_000_000_000) as u32;
    dst[0] = ((sec >> 40) & 0xFF) as u8;
    dst[1] = ((sec >> 32) & 0xFF) as u8;
    dst[2] = ((sec >> 24) & 0xFF) as u8;
    dst[3] = ((sec >> 16) & 0xFF) as u8;
    dst[4] = ((sec >> 8) & 0xFF) as u8;
    dst[5] = (sec & 0xFF) as u8;
    dst[6..10].copy_from_slice(&nsec.to_be_bytes());
}

#[allow(clippy::too_many_arguments)]
fn write_ptp_hdr(
    dst: &mut [u8],
    msg_type: u8,
    msg_len: u16,
    flags: u16,
    clock_id: u64,
    seq: u16,
    control: u8,
    log_interval: i8,
) {
    dst[..PTP_HDR_LEN].fill(0);
    // majorSdoId = 1 (IEEE 802.1AS gPTP); plain 1588 (0x00) is discarded by AirPlay 2 receivers.
    dst[0] = 0x10 | (msg_type & 0x0F);
    dst[1] = PTP_VERSION & 0x0F;
    dst[2..4].copy_from_slice(&msg_len.to_be_bytes());
    dst[4] = PTP_DOMAIN;
    dst[6..8].copy_from_slice(&flags.to_be_bytes());
    dst[20..28].copy_from_slice(&clock_id.to_be_bytes());
    dst[28] = 0x80;
    dst[29] = 0x05; // sourcePortIdentity.portNumber matching iOS senders
    dst[30..32].copy_from_slice(&seq.to_be_bytes());
    dst[32] = control;
    dst[33] = log_interval as u8;
}

fn build_announce(clock_id: u64, seq: u16) -> [u8; 76] {
    let mut b = [0_u8; 76];
    write_ptp_hdr(
        &mut b,
        PTP_MSG_ANNOUNCE,
        76,
        PTP_FLAG_UNICAST | PTP_FLAG_PTP_TIMESCALE,
        clock_id,
        seq,
        0x00,
        PTP_LOG_ANNOUNCE_INTERVAL,
    );
    let body = &mut b[PTP_HDR_LEN..];
    // originTimestamp (0..10) = 0, currentUtcOffset (10..12) = 0, reserved (12) = 0
    body[13] = PTP_PRIORITY1;
    body[14] = PTP_CLOCK_CLASS;
    body[15] = PTP_CLOCK_ACCURACY;
    body[16..18].copy_from_slice(&PTP_LOG_VARIANCE.to_be_bytes());
    body[18] = PTP_PRIORITY2;
    body[19..27].copy_from_slice(&clock_id.to_be_bytes());
    // stepsRemoved (27..29) = 0
    body[29] = PTP_TIME_SOURCE;
    // PATH_TRACE TLV (type 0x0008, length 8, grandmaster clock_id)
    body[30..32].copy_from_slice(&PTP_TLV_PATH_TRACE.to_be_bytes());
    body[32..34].copy_from_slice(&8_u16.to_be_bytes());
    body[34..42].copy_from_slice(&clock_id.to_be_bytes());
    b
}

fn build_sync(clock_id: u64, seq: u16) -> [u8; 44] {
    let mut s = [0_u8; 44];
    write_ptp_hdr(
        &mut s,
        PTP_MSG_SYNC,
        44,
        PTP_FLAG_UNICAST | PTP_FLAG_PTP_TIMESCALE | PTP_FLAG_TWO_STEP,
        clock_id,
        seq,
        0x00,
        PTP_LOG_SYNC_INTERVAL,
    );
    s
}

fn build_follow_up(clock_id: u64, seq: u16, egress_ns: u64) -> [u8; 96] {
    let mut f = [0_u8; 96];
    write_ptp_hdr(
        &mut f,
        PTP_MSG_FOLLOW_UP,
        96,
        PTP_FLAG_UNICAST | PTP_FLAG_PTP_TIMESCALE,
        clock_id,
        seq,
        0x00,
        PTP_LOG_SYNC_INTERVAL,
    );
    write_ptp_ts(&mut f[PTP_HDR_LEN..PTP_HDR_LEN + 10], egress_ns);
    // 802.1AS Follow_Up information TLV (ORG_EXT, len 28, OUI 00:80:C2 subtype 1)
    let tlv1 = &mut f[PTP_HDR_LEN + 10..PTP_HDR_LEN + 42];
    tlv1[0..4].copy_from_slice(&[0x00, 0x03, 0x00, 0x1C]);
    tlv1[4..10].copy_from_slice(&[0x00, 0x80, 0xC2, 0x00, 0x00, 0x01]);
    // Apple clock-id TLV (ORG_EXT, len 16, OUI 00:0D:93 subtype 4 + clock_id)
    let tlv2 = &mut f[PTP_HDR_LEN + 42..96];
    tlv2[0..4].copy_from_slice(&[0x00, 0x03, 0x00, 0x10]);
    tlv2[4..10].copy_from_slice(&[0x00, 0x0D, 0x93, 0x00, 0x00, 0x04]);
    tlv2[10..18].copy_from_slice(&clock_id.to_be_bytes());
    f
}

fn build_apple_signaling(clock_id: u64, seq: u16) -> [u8; 106] {
    let mut b = [0_u8; 106];
    write_ptp_hdr(
        &mut b,
        PTP_MSG_SIGNALING,
        106,
        PTP_FLAG_UNICAST | PTP_FLAG_PTP_TIMESCALE,
        clock_id,
        seq,
        0x05,
        -128,
    );
    // targetPortIdentity (34..44) = 0 (wildcard)
    let tlv1 = &mut b[PTP_HDR_LEN + 10..PTP_HDR_LEN + 36];
    tlv1[0..4].copy_from_slice(&[0x00, 0x03, 0x00, 0x16]); // len 22
    tlv1[4..14].copy_from_slice(&[0x00, 0x0D, 0x93, 0x00, 0x00, 0x01, 0x00, 0x00, 0x03, 0x01]);
    let tlv2 = &mut b[PTP_HDR_LEN + 36..106];
    tlv2[0..4].copy_from_slice(&[0x00, 0x03, 0x00, 0x20]); // len 32
    tlv2[4..14].copy_from_slice(&[0x00, 0x0D, 0x93, 0x00, 0x00, 0x05, 0x00, 0x00, 0x03, 0x01]);
    b
}

fn build_delay_resp(req: &[u8], rx_ns: u64, clock_id: u64) -> [u8; 54] {
    let seq = u16::from_be_bytes([req[30], req[31]]);
    let mut b = [0_u8; 54];
    write_ptp_hdr(
        &mut b,
        PTP_MSG_DELAY_RESP,
        54,
        PTP_FLAG_UNICAST | PTP_FLAG_PTP_TIMESCALE | PTP_FLAG_TWO_STEP,
        clock_id,
        seq,
        0x00,
        PTP_LOG_SYNC_INTERVAL,
    );
    write_ptp_ts(&mut b[PTP_HDR_LEN..PTP_HDR_LEN + 10], rx_ns);
    b[PTP_HDR_LEN + 10..54].copy_from_slice(&req[20..30]);
    b
}

fn build_pdelay_resp(req: &[u8], rx_ns: u64, clock_id: u64) -> [u8; 54] {
    let seq = u16::from_be_bytes([req[30], req[31]]);
    let mut b = [0_u8; 54];
    write_ptp_hdr(
        &mut b,
        PTP_MSG_PDELAY_RESP,
        54,
        PTP_FLAG_UNICAST | PTP_FLAG_PTP_TIMESCALE | PTP_FLAG_TWO_STEP,
        clock_id,
        seq,
        0x00,
        PTP_LOG_SYNC_INTERVAL,
    );
    write_ptp_ts(&mut b[PTP_HDR_LEN..PTP_HDR_LEN + 10], rx_ns);
    b[PTP_HDR_LEN + 10..54].copy_from_slice(&req[20..30]);
    b
}

fn build_pdelay_resp_followup(req: &[u8], egress_ns: u64, clock_id: u64) -> [u8; 54] {
    let seq = u16::from_be_bytes([req[30], req[31]]);
    let mut b = [0_u8; 54];
    write_ptp_hdr(
        &mut b,
        PTP_MSG_PDELAY_RESP_FUP,
        54,
        PTP_FLAG_UNICAST | PTP_FLAG_PTP_TIMESCALE,
        clock_id,
        seq,
        0x00,
        PTP_LOG_SYNC_INTERVAL,
    );
    write_ptp_ts(&mut b[PTP_HDR_LEN..PTP_HDR_LEN + 10], egress_ns);
    b[PTP_HDR_LEN + 10..54].copy_from_slice(&req[20..30]);
    b
}

fn build_signaling_grant(req: &[u8], clock_id: u64) -> Option<Vec<u8>> {
    let mut off = PTP_HDR_LEN + 10;
    if req.len() < off + 4 {
        return None;
    }
    let mut grants = Vec::new();
    while off + 4 <= req.len() && grants.len() < 8 {
        let tlv_type = u16::from_be_bytes([req[off], req[off + 1]]);
        let tlv_len = u16::from_be_bytes([req[off + 2], req[off + 3]]) as usize;
        let val_start = off + 4;
        let val_end = val_start.checked_add(tlv_len)?;
        if val_end > req.len() {
            break;
        }
        if tlv_type == PTP_TLV_REQUEST_UNICAST && tlv_len >= 6 {
            let val = &req[val_start..val_end];
            let req_msg_type = val[0] >> 4;
            let log_period = val[1];
            let duration = u32::from_be_bytes([val[2], val[3], val[4], val[5]]);
            let duration = if duration == 0 { 300 } else { duration };
            let mut tlv = [0_u8; 12];
            tlv[0..2].copy_from_slice(&PTP_TLV_GRANT_UNICAST.to_be_bytes());
            tlv[2..4].copy_from_slice(&8_u16.to_be_bytes());
            tlv[4] = req_msg_type << 4;
            tlv[5] = log_period;
            tlv[6..10].copy_from_slice(&duration.to_be_bytes());
            tlv[10] = 0;
            tlv[11] = 1; // renewal invited
            grants.push(tlv);
        }
        off = val_end;
    }
    if grants.is_empty() {
        return None;
    }
    let seq = u16::from_be_bytes([req[30], req[31]]);
    let total_len = PTP_HDR_LEN + 10 + grants.len() * 12;
    let mut reply = vec![0_u8; total_len];
    write_ptp_hdr(
        &mut reply,
        PTP_MSG_SIGNALING,
        total_len as u16,
        PTP_FLAG_UNICAST,
        clock_id,
        seq,
        0x05,
        0x7F,
    );
    reply[PTP_HDR_LEN..PTP_HDR_LEN + 10].copy_from_slice(&req[20..30]);
    let mut cursor = PTP_HDR_LEN + 10;
    for grant in grants {
        reply[cursor..cursor + 12].copy_from_slice(&grant);
        cursor += 12;
    }
    Some(reply)
}

fn send_announce(
    general_sock: &UdpSocket,
    peer_general: SocketAddr,
    clock_id: u64,
    seq: u16,
    health: &PtpHealth,
) -> std::io::Result<()> {
    let packet = build_announce(clock_id, seq);
    general_sock.send_to(&packet, peer_general)?;
    health.announces_sent.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

fn send_apple_signaling(
    general_sock: &UdpSocket,
    peer_general: SocketAddr,
    clock_id: u64,
    seq: u16,
) -> std::io::Result<()> {
    let packet = build_apple_signaling(clock_id, seq);
    general_sock.send_to(&packet, peer_general)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn send_sync_and_followup(
    event_sock: &UdpSocket,
    general_sock: &UdpSocket,
    peer_event: SocketAddr,
    peer_general: SocketAddr,
    clock_id: u64,
    seq: u16,
    clock: PtpClock,
    health: &PtpHealth,
) -> std::io::Result<()> {
    let sync = build_sync(clock_id, seq);
    event_sock.send_to(&sync, peer_event)?;
    let egress_ns = clock.now_ns();
    let followup = build_follow_up(clock_id, seq, egress_ns);
    general_sock.send_to(&followup, peer_general)?;
    health.syncs_sent.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn network_time_conversion_preserves_seconds_and_subsecond_precision() {
        assert_eq!(ns_to_network_time(0), (0, 0));
        assert_eq!(ns_to_network_time(1_500_000_000), (1, 1_u64 << 63));
        let (secs, frac) = ns_to_network_time(1_700_000_000_250_000_000);
        assert_eq!(secs, 1_700_000_000);
        assert_eq!(frac, 1_u64 << 62);
    }

    #[test]
    fn clock_id_is_positive_locally_administered_eui64() {
        let id = clock_id_from_sender(&Uuid::from_bytes([0xFF; 16]));
        assert_eq!(
            id >> 63,
            0,
            "bit 63 cleared for signed/unsigned plist safety"
        );
        assert_eq!((id >> 56) & 0x03, 0x02, "locally-administered unicast MAC");
        assert_eq!((id >> 24) & 0xFFFF, 0xFFFE, "EUI-64 middle bytes");
    }

    #[test]
    fn gptp_packets_carry_major_sdo_id_and_ios_dataset() {
        let clock_id = 0x0211_22FF_FE33_4455_u64;
        let ann = build_announce(clock_id, 7);
        assert_eq!(ann[0], 0x10 | PTP_MSG_ANNOUNCE);
        assert_eq!(ann[1], 2);
        assert_eq!(u16::from_be_bytes([ann[2], ann[3]]), 76);
        assert_eq!(ann[PTP_HDR_LEN + 13], 128); // priority1
        assert_eq!(ann[PTP_HDR_LEN + 14], 6); // clockClass GPS
        assert_eq!(ann[PTP_HDR_LEN + 15], 0x21); // accuracy
        assert_eq!(
            u16::from_be_bytes([ann[PTP_HDR_LEN + 30], ann[PTP_HDR_LEN + 31]]),
            PTP_TLV_PATH_TRACE
        );
        assert_eq!(
            &ann[PTP_HDR_LEN + 34..PTP_HDR_LEN + 42],
            &clock_id.to_be_bytes()
        );

        let sync = build_sync(clock_id, 9);
        assert_eq!(sync[0], 0x10 | PTP_MSG_SYNC);
        assert_eq!(u16::from_be_bytes([sync[30], sync[31]]), 9);

        let fup = build_follow_up(clock_id, 9, 12_345_678_901);
        assert_eq!(fup[0], 0x10 | PTP_MSG_FOLLOW_UP);
        assert_eq!(u16::from_be_bytes([fup[2], fup[3]]), 96);
        assert_eq!(
            &fup[PTP_HDR_LEN + 52..PTP_HDR_LEN + 60],
            &clock_id.to_be_bytes()
        );
    }

    #[test]
    fn gptp_loopback_answers_delay_req_pdelay_req_and_unicast_signaling() -> Result<()> {
        let peer_event = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let peer_general = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        peer_event.set_read_timeout(Some(Duration::from_secs(2)))?;
        peer_general.set_read_timeout(Some(Duration::from_secs(2)))?;

        let clock_id = 0x02AA_BBFF_FECC_DDEE_u64;
        let engine = PtpEngine::start(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            clock_id,
            PtpPorts {
                local_event: 0,
                local_general: 0,
                peer_event: peer_event.local_addr()?.port(),
                peer_general: peer_general.local_addr()?.port(),
            },
        )?;
        let (eng_event, eng_general) = engine.local_ports();
        engine.kick();

        // 1. Send Delay_Req to engine event port -> expect Delay_Resp on peer_general.
        let mut dreq = [0_u8; 44];
        dreq[0] = 0x10 | PTP_MSG_DELAY_REQ;
        dreq[1] = 2;
        dreq[20..30].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 0, 1]);
        dreq[30..32].copy_from_slice(&42_u16.to_be_bytes());
        peer_event.send_to(&dreq, (Ipv4Addr::LOCALHOST, eng_event))?;

        // 2. Send Signaling REQUEST_UNICAST_TRANSMISSION -> expect GRANT TLV on peer_general.
        let mut sig = vec![0_u8; PTP_HDR_LEN + 10 + 10];
        sig[0] = 0x10 | PTP_MSG_SIGNALING;
        sig[1] = 2;
        sig[20..30].copy_from_slice(&[9, 8, 7, 6, 5, 4, 3, 2, 0, 1]);
        sig[30..32].copy_from_slice(&77_u16.to_be_bytes());
        let tlv = &mut sig[PTP_HDR_LEN + 10..];
        tlv[0..2].copy_from_slice(&PTP_TLV_REQUEST_UNICAST.to_be_bytes());
        tlv[2..4].copy_from_slice(&6_u16.to_be_bytes());
        tlv[4] = PTP_MSG_SYNC << 4;
        tlv[5] = (-3_i8) as u8;
        tlv[6..10].copy_from_slice(&60_u32.to_be_bytes());
        peer_general.send_to(&sig, (Ipv4Addr::LOCALHOST, eng_general))?;

        let mut saw_announce = false;
        let mut saw_delay_resp = false;
        let mut saw_grant = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut buf = [0_u8; 256];
        while Instant::now() < deadline && !(saw_announce && saw_delay_resp && saw_grant) {
            if let Ok((len, _)) = peer_general.recv_from(&mut buf)
                && len >= PTP_HDR_LEN
            {
                match buf[0] & 0x0F {
                    PTP_MSG_ANNOUNCE => saw_announce = true,
                    PTP_MSG_DELAY_RESP
                        if u16::from_be_bytes([buf[30], buf[31]]) == 42
                            && buf[44..54] == [1, 2, 3, 4, 5, 6, 7, 8, 0, 1] =>
                    {
                        saw_delay_resp = true;
                    }
                    PTP_MSG_SIGNALING
                        if len >= PTP_HDR_LEN + 22
                            && u16::from_be_bytes([buf[30], buf[31]]) == 77
                            && u16::from_be_bytes([
                                buf[PTP_HDR_LEN + 10],
                                buf[PTP_HDR_LEN + 11],
                            ]) == PTP_TLV_GRANT_UNICAST =>
                    {
                        saw_grant = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_announce, "expected unicast gPTP Announce");
        assert!(saw_delay_resp, "expected unicast Delay_Resp");
        assert!(saw_grant, "expected unicast GRANT_UNICAST_TRANSMISSION");
        assert!(engine.health().exchange_count() >= 2);
        engine.check()?;
        Ok(())
    }

    #[test]
    fn ptp_identity_strings_match_eui64_clock_id() {
        let clock_id = 0x02AA_BBFF_FECC_DDEE_u64;
        assert_eq!(ptp_device_id(clock_id), "02:AA:BB:FF:FE:CC:DD:EE");
        assert_eq!(ptp_mac_address(clock_id), "02:AA:BB:CC:DD:EE");
    }

    #[test]
    fn gptp_settles_after_three_delay_reqs_and_follow_mode_locks_to_peer_clock() -> Result<()> {
        let peer_event = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let peer_general = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;

        let clock_id = 0x0211_22FF_FE33_4455_u64;
        let peer_gm = 0x9988_7766_5544_3322_u64; // bit 63 set to test unsigned peer GM IDs
        let engine = PtpEngine::start(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            clock_id,
            PtpPorts {
                local_event: 0,
                local_general: 0,
                peer_event: peer_event.local_addr()?.port(),
                peer_general: peer_general.local_addr()?.port(),
            },
        )?;
        let (eng_event, eng_general) = engine.local_ports();
        assert!(!engine.is_settled());

        // Send 3 Delay_Req probes -> should settle ~250 ms after the 3rd exchange.
        for seq in 1..=3_u16 {
            let mut dreq = [0_u8; 44];
            dreq[0] = 0x10 | PTP_MSG_DELAY_REQ;
            dreq[1] = 2;
            dreq[20..30].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 0, 1]);
            dreq[30..32].copy_from_slice(&seq.to_be_bytes());
            peer_event.send_to(&dreq, (Ipv4Addr::LOCALHOST, eng_event))?;
            thread::sleep(Duration::from_millis(15));
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !engine.is_settled() {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(engine.is_settled(), "expected GM settle after 3 Delay_Reqs");
        assert_eq!(engine.master_clock_id(), clock_id);

        // Now switch to follow mode and simulate a standalone HomePod OS 27 announcing its own GM
        // and sending two-step Sync + Follow_Up with a +500 ms clock offset.
        let ann = build_announce(peer_gm, 1);
        peer_general.send_to(&ann, (Ipv4Addr::LOCALHOST, eng_general))?;
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline && engine.health().peer_gm_clock_id() != Some(peer_gm) {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(engine.health().peer_gm_clock_id(), Some(peer_gm));

        engine.enable_follow_mode();
        let peer_offset_ns = 500_000_000_u64;
        for seq in 10..13_u16 {
            let sync = build_sync(peer_gm, seq);
            peer_event.send_to(&sync, (Ipv4Addr::LOCALHOST, eng_event))?;
            let peer_now = engine.clock().now_ns() + peer_offset_ns;
            let fup = build_follow_up(peer_gm, seq, peer_now);
            peer_general.send_to(&fup, (Ipv4Addr::LOCALHOST, eng_general))?;
            thread::sleep(Duration::from_millis(25));
        }

        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline && !engine.is_settled() {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(engine.health().is_follow_locked());
        assert!(engine.is_settled());
        assert_eq!(engine.master_clock_id(), peer_gm);
        let now = Instant::now();
        let diff_ns = engine
            .master_at_ns(now)
            .abs_diff(engine.clock().at_ns(now) + peer_offset_ns);
        assert!(
            diff_ns < 50_000_000,
            "followed clock offset error too large: {diff_ns} ns"
        );
        engine.check()?;
        Ok(())
    }
}
