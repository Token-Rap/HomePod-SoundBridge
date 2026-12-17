// Network buffer controller based on GeoAtom/HomePodCast v1.2.3 (MIT, Geo Gu).
use std::collections::{HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::ptr::null;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    ICMP_ECHO_REPLY, IP_REQ_TIMED_OUT, IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho,
};

use crate::state::{BUFFER_MS, DEFAULT_BUFFER_MS};

const HISTORY: Duration = Duration::from_secs(120);
const SPIKE_HISTORY: Duration = Duration::from_secs(480);
const SPIKE_CALM_DECAY_START: Duration = Duration::from_secs(240);
const SPIKE_BUCKET: Duration = Duration::from_secs(5);
const RESEND_COOLDOWN: Duration = Duration::from_secs(180);
const RESEND_BURST_WINDOW: Duration = Duration::from_secs(2);
const TARGET_MEMORY_TTL: Duration = Duration::from_secs(15 * 60);
const MIN_REAL_PROBES_FOR_DECAY: usize = 5;
const GUARD_MS: f64 = 8.0;
const HEADROOM_MS: f64 = 5.0;
const PACKET_MS: f64 = 8.0;
const RTT_PERCENTILE: usize = 95;
const RTT_RESEND_PERCENTILE: usize = 98;
const RESEND_BASE_BOOST_MS: f64 = 24.0;
const RESEND_PER_PACKET_BOOST_MS: f64 = 4.0;
const RESEND_MAX_BOOST_MS: f64 = 80.0;
const RAISE_HYSTERESIS_MS: f64 = 4.0;
const LOWER_HYSTERESIS_MS: f64 = 16.0;
const MAX_RAISE_MS_PER_SEC: f64 = 25.0;
const MAX_DECAY_MS_PER_SEC: f64 = 4.0;
const DECAY_HOLD: Duration = Duration::from_secs(15);
const ICMP_TIMEOUT_MS: u32 = 400;

#[derive(Clone, Copy, Debug)]
pub enum ProbeSample {
    Real(f64),
    Timeout(f64),
}

#[derive(Clone, Copy, Debug)]
pub struct LinkHint {
    pub buffer_ms: u32,
    pub updated_at: Instant,
}

fn target_memory() -> &'static Mutex<HashMap<String, LinkHint>> {
    static MEMORY: OnceLock<Mutex<HashMap<String, LinkHint>>> = OnceLock::new();
    MEMORY.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn record_target_hint(target_id: &str, buffer_ms: u32, now: Instant) {
    let mut map = target_memory()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    map.insert(
        target_id.to_ascii_lowercase(),
        LinkHint {
            buffer_ms,
            updated_at: now,
        },
    );
}

pub fn recall_target_hint(target_id: &str, now: Instant) -> Option<u32> {
    let mut map = target_memory()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let key = target_id.to_ascii_lowercase();
    let hint = map.get(&key).copied()?;
    if now.saturating_duration_since(hint.updated_at) > TARGET_MEMORY_TTL {
        map.remove(&key);
        return None;
    }
    Some(hint.buffer_ms)
}

fn percentile(sorted: &[f64], p: usize, reject_single_outlier: bool) -> f64 {
    let len = sorted.len();
    let idx = if reject_single_outlier && (4..20).contains(&len) {
        // Ignore a single isolated ICMP outlier during initial warmup before 20 samples exist.
        len - 2
    } else {
        (len * p).div_ceil(100).saturating_sub(1).min(len - 1)
    };
    sorted[idx]
}

struct Recent(VecDeque<(Instant, f64)>);

impl Recent {
    fn add(&mut self, now: Instant, ms: f64) {
        self.0.push_back((now, ms));
    }

    fn values(&mut self, now: Instant) -> impl Iterator<Item = f64> + '_ {
        while self.0.front().is_some_and(|&(at, _)| now - at > HISTORY) {
            self.0.pop_front();
        }
        self.0.iter().map(|&(_, ms)| ms)
    }
}

pub struct Adaptive {
    rtt: Recent,
    timeouts: Recent,
    late: Recent,
    spike_origin: Option<Instant>,
    spike_buckets: VecDeque<(u64, Instant, f64)>,
    last_significant_spike: Option<Instant>,
    last_resend: Option<Instant>,
    resend_burst_packets: u64,
    resend_floor: f64,
    decay_inhibit_until: Option<Instant>,
    initial_floor: f64,
    upper_ms: f64,
    target: f64,
    saturated: bool,
    probes_missing: bool,
    last_update: Option<Instant>,
    below_since: Option<Instant>,
    raised: bool,
    raising: bool,
    decaying: bool,
}

impl Default for Adaptive {
    fn default() -> Self {
        Self::with_bounds(DEFAULT_BUFFER_MS, *BUFFER_MS.end())
    }
}

impl Adaptive {
    pub fn with_bounds(initial_ms: u32, max_ms: u32) -> Self {
        let lower = *BUFFER_MS.start();
        let upper = max_ms.clamp(lower, *BUFFER_MS.end());
        let initial = initial_ms.clamp(lower, upper);
        Self {
            rtt: Recent(VecDeque::new()),
            timeouts: Recent(VecDeque::new()),
            late: Recent(VecDeque::new()),
            spike_origin: None,
            spike_buckets: VecDeque::new(),
            last_significant_spike: None,
            last_resend: None,
            resend_burst_packets: 0,
            resend_floor: 0.0,
            decay_inhibit_until: None,
            initial_floor: f64::from(initial.max(DEFAULT_BUFFER_MS).min(upper)),
            upper_ms: f64::from(upper),
            target: f64::from(initial),
            saturated: false,
            probes_missing: true,
            last_update: None,
            below_since: None,
            raised: false,
            raising: false,
            decaying: false,
        }
    }

    pub fn is_saturated(&self) -> bool {
        self.saturated
    }

    pub fn probes_missing(&self) -> bool {
        self.probes_missing
    }

    pub fn resend(&mut self, now: Instant, packets: u64) {
        if packets == 0 {
            return;
        }
        let burst = if self
            .last_resend
            .is_some_and(|at| now.saturating_duration_since(at) <= RESEND_BURST_WINDOW)
        {
            self.resend_burst_packets.saturating_add(packets)
        } else {
            packets
        };
        self.resend_burst_packets = burst;
        self.last_resend = Some(now);
        let boost = (RESEND_BASE_BOOST_MS
            + (burst.saturating_sub(1) as f64) * RESEND_PER_PACKET_BOOST_MS)
            .min(RESEND_MAX_BOOST_MS);
        let upper = self.upper_ms;
        if self.raised || burst >= 2 || self.target < f64::from(DEFAULT_BUFFER_MS) {
            self.resend_floor = self.resend_floor.max((self.target + boost).min(upper));
            self.decay_inhibit_until = Some(now + RESEND_COOLDOWN);
        }
    }

    pub fn probe(&mut self, at: Instant, sample: ProbeSample) {
        match sample {
            ProbeSample::Real(ms) => self.rtt(at, ms),
            ProbeSample::Timeout(ms) => self.rtt_timeout(at, ms),
        }
    }

    pub fn rtt(&mut self, at: Instant, ms: f64) {
        if !ms.is_finite() || ms < 0.0 {
            return;
        }
        self.rtt.add(at, ms);
        self.record_spike(at, ms);
    }

    pub fn rtt_timeout(&mut self, at: Instant, ms: f64) {
        if !ms.is_finite() || ms < 0.0 {
            return;
        }
        self.timeouts.add(at, ms);
        self.record_spike(at, ms);
    }

    fn record_spike(&mut self, at: Instant, ms: f64) {
        if ms >= 120.0 {
            self.last_significant_spike =
                Some(self.last_significant_spike.map_or(at, |prev| prev.max(at)));
        }
        let origin = *self.spike_origin.get_or_insert(at);
        let bucket = at.saturating_duration_since(origin).as_secs() / SPIKE_BUCKET.as_secs();
        if let Some((last_bucket, last_at, peak)) = self.spike_buckets.back_mut()
            && *last_bucket == bucket
        {
            *last_at = (*last_at).max(at);
            *peak = peak.max(ms);
        } else {
            self.spike_buckets.push_back((bucket, at, ms));
        }
    }

    pub fn update(&mut self, now: Instant, late: Duration) -> u32 {
        self.late.add(now, late.as_secs_f64() * 1_000.0);
        let late_ms = self.late.values(now).fold(0.0_f64, f64::max);
        let mut rtt_samples: Vec<f64> = self
            .rtt
            .values(now)
            .filter(|ms| ms.is_finite() && *ms >= 0.0)
            .collect();
        let timeout_samples: Vec<f64> = self
            .timeouts
            .values(now)
            .filter(|ms| ms.is_finite() && *ms >= 0.0)
            .collect();
        while self
            .spike_buckets
            .front()
            .is_some_and(|&(_, at, _)| now.saturating_duration_since(at) > SPIKE_HISTORY)
        {
            self.spike_buckets.pop_front();
        }
        let recent_resend = self
            .last_resend
            .is_some_and(|at| now.saturating_duration_since(at) < RESEND_COOLDOWN);
        let decay_inhibited = self.decay_inhibit_until.is_some_and(|until| now < until);
        if !decay_inhibited {
            self.decay_inhibit_until = None;
            self.resend_floor = 0.0;
        }
        let real_count = rtt_samples.len();
        self.probes_missing = real_count == 0;
        let has_enough_real_probes =
            real_count >= MIN_REAL_PROBES_FOR_DECAY && timeout_samples.is_empty();
        let (min_rtt, short_rtt) = if rtt_samples.is_empty() {
            // Unknown or ICMP-blocked link: NEVER invent a low 15 ms RTT that causes decay to 28 ms.
            let conservative_rtt = (self.initial_floor - GUARD_MS - HEADROOM_MS).max(15.0);
            (conservative_rtt.min(20.0), conservative_rtt)
        } else {
            rtt_samples.sort_by(f64::total_cmp);
            let pct = if recent_resend {
                RTT_RESEND_PERCENTILE
            } else {
                RTT_PERCENTILE
            };
            (
                rtt_samples[0],
                percentile(&rtt_samples, pct, !recent_resend),
            )
        };
        let timeout_rtt = if timeout_samples.len() >= 2 {
            timeout_samples.iter().copied().fold(0.0_f64, f64::max)
        } else if !timeout_samples.is_empty() && recent_resend {
            timeout_samples[0]
        } else {
            0.0
        };
        let raw_spike_rtt = if self.spike_buckets.len() >= 2 {
            let mut peaks: Vec<f64> = self
                .spike_buckets
                .iter()
                .map(|&(_, _, peak)| peak)
                .collect();
            peaks.sort_by(f64::total_cmp);
            // Keep a multi-minute floor from recurring spikes while rejecting a single outlier.
            peaks[peaks.len() - 2]
        } else {
            0.0
        };
        // Avoid pinning a high floor for 10 full minutes after spikes genuinely stop:
        // once calm for > SPIKE_CALM_DECAY_START, smoothly relax spike_rtt toward short_rtt.
        let spike_rtt = if raw_spike_rtt > short_rtt
            && let Some(last_spike) = self.last_significant_spike
            && let calm = now.saturating_duration_since(last_spike)
            && calm > SPIKE_CALM_DECAY_START
        {
            let decay_span = SPIKE_HISTORY
                .saturating_sub(SPIKE_CALM_DECAY_START)
                .as_secs_f64()
                .max(1.0);
            let progress =
                ((calm - SPIKE_CALM_DECAY_START).as_secs_f64() / decay_span).clamp(0.0, 1.0);
            raw_spike_rtt - (raw_spike_rtt - short_rtt) * progress
        } else {
            raw_spike_rtt
        };
        let effective_rtt = short_rtt.max(spike_rtt).max(timeout_rtt);
        let mut need = GUARD_MS + late_ms + effective_rtt;
        if recent_resend {
            need = need.max(GUARD_MS + late_ms + PACKET_MS + 2.0 * min_rtt);
        }
        let lower = f64::from(*BUFFER_MS.start());
        let upper = self.upper_ms;
        let unclamped_desired = (need.max(lower) + HEADROOM_MS).max(self.resend_floor);
        self.saturated = unclamped_desired >= upper;
        let mut desired = unclamped_desired.min(upper);
        if !has_enough_real_probes {
            // Without confirmed real ICMP probes (or while timeouts are active), never decay below
            // the conservative floor (still allowing raises on stalls/resends).
            desired = desired.max(self.initial_floor.min(upper));
        }

        let dt = self.last_update.map_or(1.0, |prev| {
            now.saturating_duration_since(prev).as_secs_f64()
        });
        self.last_update = Some(now);

        if (self.raising && desired > self.target)
            || desired > self.target + RAISE_HYSTERESIS_MS
            || (desired >= upper && self.target < upper)
        {
            self.below_since = None;
            self.decaying = false;
            self.raising = true;
            if dt > 0.0 {
                let max_step = MAX_RAISE_MS_PER_SEC * dt;
                self.target = (self.target + (desired - self.target).min(max_step)).min(upper);
                self.raised = true;
                if self.target >= desired {
                    self.raising = false;
                }
            }
        } else if desired >= self.target {
            self.below_since = None;
            self.raising = false;
            self.decaying = false;
        } else if !decay_inhibited && (self.decaying || desired < self.target - LOWER_HYSTERESIS_MS)
        {
            self.raising = false;
            let since = *self.below_since.get_or_insert(now);
            if !self.raised || now.saturating_duration_since(since) >= DECAY_HOLD {
                self.decaying = true;
                if dt > 0.0 {
                    let max_step = MAX_DECAY_MS_PER_SEC * dt;
                    self.target = (self.target - (self.target - desired).min(max_step)).max(lower);
                    if self.target <= desired {
                        self.decaying = false;
                        self.below_since = None;
                    }
                }
            }
        } else {
            self.below_since = None;
            self.raising = false;
            self.decaying = false;
        }

        self.target.ceil() as u32
    }
}

pub struct Ping {
    pub samples: mpsc::Receiver<(Instant, ProbeSample)>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Ping {
    pub fn start(address: Ipv4Addr) -> std::io::Result<Self> {
        let (send, samples) = mpsc::sync_channel(32);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let worker = thread::Builder::new()
            .name("airplay-buffer-icmp".into())
            .spawn(move || {
                let handle = unsafe { IcmpCreateFile() };
                if handle == INVALID_HANDLE_VALUE {
                    return;
                }
                let payload = b"homepod-cast";
                let destination = u32::from_ne_bytes(address.octets());
                let mut reply = [0_u64; 16];
                let mut seen_reply = false;
                loop {
                    thread::park_timeout(Duration::from_millis(200));
                    if stopping.load(Ordering::Relaxed) {
                        break;
                    }
                    let started = Instant::now();
                    let count = unsafe {
                        IcmpSendEcho(
                            handle,
                            destination,
                            payload.as_ptr().cast(),
                            payload.len() as u16,
                            null(),
                            reply.as_mut_ptr().cast(),
                            size_of_val(&reply) as u32,
                            ICMP_TIMEOUT_MS,
                        )
                    };
                    let now = Instant::now();
                    let elapsed_ms = (now - started).as_secs_f64() * 1_000.0;
                    // The aligned buffer holds the header, echoed payload and ICMP error space.
                    let status = (count != 0)
                        .then(|| unsafe { (*reply.as_ptr().cast::<ICMP_ECHO_REPLY>()).Status });
                    if status == Some(0) {
                        seen_reply = true;
                        let _ = send.try_send((now, ProbeSample::Real(elapsed_ms)));
                    } else if seen_reply
                        && !stopping.load(Ordering::Relaxed)
                        && (status == Some(IP_REQ_TIMED_OUT)
                            || (count == 0 && elapsed_ms >= f64::from(ICMP_TIMEOUT_MS) * 0.75))
                    {
                        // Once ICMP replies work on this link, a timeout represents a real
                        // >=ICMP_TIMEOUT_MS Wi-Fi stall rather than an ICMP firewall block.
                        let _ = send.try_send((
                            now,
                            ProbeSample::Timeout(elapsed_ms.max(f64::from(ICMP_TIMEOUT_MS))),
                        ));
                    }
                }
                unsafe { IcmpCloseHandle(handle) };
            })?;
        Ok(Self {
            samples,
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for Ping {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            // The synchronous poll is bounded by the ICMP timeout.
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_and_resends_grow_smoothly_then_decay_after_hold() {
        let start = Instant::now();
        let mut buffer = Adaptive::default();
        // Clean network starts gliding smoothly from DEFAULT_BUFFER_MS (60) down toward ~20 ms.
        let mut now = start;
        let mut current = 60;
        for _ in 0..15 {
            buffer.rtt(now, 2.0);
            current = buffer.update(now, Duration::ZERO);
            now += Duration::from_secs(1);
        }
        assert_eq!(current, 20);

        // A resend increases target smoothly.
        buffer.resend(now, 1);
        let after_resend = buffer.update(now, Duration::ZERO);
        assert!(
            after_resend >= 40,
            "expected resend boost, got {after_resend}"
        );

        // Sustained high RTT + scheduling stall raises target smoothly without a single-step cliff.
        now += Duration::from_secs(1);
        for _ in 0..5 {
            buffer.rtt(now, 100.0);
            current = buffer.update(now, Duration::from_millis(10));
            now += Duration::from_secs(1);
        }
        assert_eq!(current, 123);

        // Immediately after SPIKE_HISTORY expires, DECAY_HOLD keeps target steady before decaying.
        let calmer = now + SPIKE_HISTORY + Duration::from_secs(1);
        buffer.rtt(calmer, 2.0);
        assert_eq!(buffer.update(calmer, Duration::ZERO), 123);

        // After DECAY_HOLD passes with calm RTT, target decays smoothly back to 20 ms.
        let mut t = calmer;
        for _ in 0..45 {
            t += Duration::from_secs(1);
            buffer.rtt(t, 2.0);
            current = buffer.update(t, Duration::ZERO);
        }
        assert_eq!(current, 20);
    }

    #[test]
    fn single_isolated_wifi_rtt_outlier_does_not_thrash_target() {
        let start = Instant::now();
        let mut buffer = Adaptive::default();
        let mut now = start;
        // Feed realistic 5 Hz ICMP pings: steady 18 ms Wi-Fi with one isolated 380 ms fluke ping.
        let mut targets = Vec::new();
        for sec in 0..180 {
            for ping in 0..5 {
                let sample_at = now + Duration::from_millis(ping * 200);
                let sample_ms = if sec == 45 && ping == 0 {
                    380.0
                } else {
                    18.0 + (ping as f64)
                };
                buffer.rtt(sample_at, sample_ms);
            }
            let target = buffer.update(now, Duration::ZERO);
            if sec >= 20 {
                targets.push(target);
            }
            now += Duration::from_secs(1);
        }
        let min_target = *targets.iter().min().unwrap();
        let max_target = *targets.iter().max().unwrap();
        assert!(
            max_target <= 45,
            "a single isolated 380 ms ICMP outlier must be ignored (saw {min_target}..={max_target} ms)"
        );
        assert!(
            max_target - min_target <= 5,
            "target must not thrash under a single isolated spike (saw {min_target}..={max_target} ms)"
        );
    }

    #[test]
    fn recurring_wifi_rtt_spikes_keep_safe_floor_and_avoid_low_decay() {
        let start = Instant::now();
        let mut buffer = Adaptive::default();
        let mut now = start;
        let mut targets_after_warmup = Vec::new();

        // Simulate 15 minutes of a spiky bedroom Wi-Fi link:
        // quiet baseline 12..80 ms with recurring 280..370 ms spikes every ~75 seconds
        // and multi-minute quiet stretches between spikes.
        for sec in 0..900 {
            for ping in 0..5 {
                let sample_at = now + Duration::from_millis(ping * 200);
                let is_spike = (sec == 30
                    || sec == 105
                    || sec == 240
                    || sec == 420
                    || sec == 630
                    || sec == 810)
                    && ping < 2;
                let sample_ms = if is_spike {
                    290.0 + ((sec * 13) % 85) as f64
                } else {
                    14.0 + ((sec + ping as usize * 7) % 55) as f64
                };
                buffer.rtt(sample_at, sample_ms);
            }
            let target = buffer.update(now, Duration::ZERO);
            // After the second recurring spike has ramped up (~125 s), buffer must hold a safe floor.
            if sec >= 130 {
                targets_after_warmup.push(target);
            }
            now += Duration::from_secs(1);
        }

        let min_target = *targets_after_warmup.iter().min().unwrap();
        let max_target = *targets_after_warmup.iter().max().unwrap();
        assert!(
            min_target >= 280,
            "recurring 290..375 ms Wi-Fi spikes must not decay down to 120-130 ms (saw {min_target}..={max_target} ms)"
        );
        let max_step = targets_after_warmup
            .windows(2)
            .map(|pair| pair[0].abs_diff(pair[1]))
            .max()
            .unwrap_or(0);
        assert!(
            max_step <= MAX_RAISE_MS_PER_SEC as u32,
            "single-second target jump too large: {max_step} ms"
        );

        // Once the link stays genuinely calm past SPIKE_HISTORY + DECAY_HOLD, target decays smoothly.
        let mut final_target = *targets_after_warmup.last().unwrap();
        for _ in 0..720 {
            for ping in 0..5 {
                buffer.rtt(now + Duration::from_millis(ping * 200), 14.0);
            }
            final_target = buffer.update(now, Duration::ZERO);
            now += Duration::from_secs(1);
        }
        assert!(
            final_target <= 35,
            "buffer should recover smoothly after >10 calm minutes (still at {final_target} ms)"
        );
    }

    #[test]
    fn resend_feedback_raises_buffer_and_inhibits_decay_during_cooldown() {
        let start = Instant::now();
        let mut buffer = Adaptive::default();
        let mut now = start;

        // Establish a 123 ms steady buffer via 110 ms RTT.
        for _ in 0..10 {
            buffer.rtt(now, 110.0);
            buffer.update(now, Duration::ZERO);
            now += Duration::from_secs(1);
        }
        let before_resend = buffer.update(now, Duration::ZERO);
        assert!(
            (120..=130).contains(&before_resend),
            "expected ~123 ms baseline, got {before_resend}"
        );

        // Simulate 30 individual 1-packet RTCP resend requests arriving in a 150 ms burst.
        for i in 0..30 {
            buffer.resend(now + Duration::from_millis(i * 5), 1);
        }
        // Target should climb smoothly by +80 ms (capped burst boost), not runaway stack to 400 ms.
        let mut after_burst = before_resend;
        for _ in 0..6 {
            now += Duration::from_secs(1);
            buffer.rtt(now, 15.0);
            after_burst = buffer.update(now, Duration::ZERO);
        }
        assert!(
            after_burst >= before_resend + 75 && after_burst <= before_resend + 85,
            "expected bounded +80 ms resend burst boost from {before_resend} ms, got {after_burst} ms"
        );

        // Even with calm 15 ms RTT throughout RESEND_COOLDOWN, target must NOT decay below after_burst.
        for _ in 0..165 {
            now += Duration::from_secs(1);
            buffer.rtt(now, 15.0);
            let target = buffer.update(now, Duration::ZERO);
            assert!(
                target >= after_burst,
                "target decayed during resend cooldown: {target} < {after_burst}"
            );
        }

        // After RESEND_COOLDOWN and SPIKE_HISTORY expire on a calm link, target smoothly decays.
        now += SPIKE_HISTORY + Duration::from_secs(1);
        let mut decayed = after_burst;
        for _ in 0..80 {
            now += Duration::from_secs(1);
            buffer.rtt(now, 15.0);
            decayed = buffer.update(now, Duration::ZERO);
        }
        assert!(
            decayed <= 35,
            "target should decay once cooldown and spike history expire (got {decayed} ms)"
        );
    }

    #[test]
    fn frequent_wifi_rtt_spikes_stabilize_without_wild_oscillation() {
        let start = Instant::now();
        let mut buffer = Adaptive::default();
        let mut now = start;
        // Even when ~10% of pings hit 220-400 ms, target should settle smoothly without wild 200<->400 thrashing.
        let mut targets = Vec::new();
        for sec in 0..240 {
            for ping in 0..5 {
                let sample_at = now + Duration::from_millis(ping * 200);
                let sample_ms = if sec % 2 == 0 && ping == 0 {
                    if sec % 6 == 0 { 390.0 } else { 240.0 }
                } else {
                    15.0
                };
                buffer.rtt(sample_at, sample_ms);
            }
            let target = buffer.update(now, Duration::ZERO);
            if sec >= 30 {
                targets.push(target);
            }
            now += Duration::from_secs(1);
        }
        let max_step = targets
            .windows(2)
            .map(|pair| pair[0].abs_diff(pair[1]))
            .max()
            .unwrap_or(0);
        let direction_changes = targets
            .windows(3)
            .filter(|w| (w[1] > w[0] && w[2] < w[1]) || (w[1] < w[0] && w[2] > w[1]))
            .count();
        assert!(
            max_step <= MAX_RAISE_MS_PER_SEC as u32,
            "single-second target jump too large: {max_step} ms"
        );
        assert_eq!(
            direction_changes, 0,
            "buffer target should not oscillate under repeated Wi-Fi spikes: {targets:?}"
        );
    }

    #[test]
    fn hysteresis_and_upper_bound() {
        let start = Instant::now();
        let mut buffer = Adaptive::default();
        let mut now = start;
        // Raise smoothly to 400 ms on sustained severe stalls.
        for _ in 0..20 {
            let target = buffer.update(now, Duration::from_secs(2));
            now += Duration::from_secs(1);
            if target == 400 {
                break;
            }
        }
        assert_eq!(buffer.update(now, Duration::from_secs(2)), 400);
    }

    #[test]
    fn blocked_or_missing_icmp_probes_never_decay_below_conservative_floor() {
        let start = Instant::now();
        let mut buffer = Adaptive::default();
        let mut now = start;
        // Run 120 seconds with zero ICMP samples (firewall-blocked or IPv6 link).
        for _ in 0..120 {
            let target = buffer.update(now, Duration::ZERO);
            assert!(
                target >= DEFAULT_BUFFER_MS,
                "missing ICMP probes must NEVER decay below conservative floor (got {target} ms)"
            );
            assert!(buffer.probes_missing());
            now += Duration::from_secs(1);
        }
        // A real resend still raises buffer safely even without ICMP, and later holds >= 60 ms.
        buffer.resend(now, 4);
        now += Duration::from_secs(1);
        let boosted = buffer.update(now, Duration::ZERO);
        assert!(boosted > DEFAULT_BUFFER_MS);
        now += RESEND_COOLDOWN + Duration::from_secs(60);
        let mut settled = boosted;
        for _ in 0..40 {
            settled = buffer.update(now, Duration::ZERO);
            now += Duration::from_secs(1);
        }
        assert!(
            settled >= DEFAULT_BUFFER_MS,
            "must not decay below conservative floor when ICMP remains missing (got {settled} ms)"
        );
    }

    #[test]
    fn render_hint_bounds_saturation_synthetic_timeouts_and_target_memory() {
        let now = Instant::now();
        // 300 ms render hint caps available slack at 200 ms -> Adaptive must bound and report saturation.
        let mut capped = Adaptive::with_bounds(DEFAULT_BUFFER_MS, 200);
        let mut t = now;
        for _ in 0..10 {
            capped.probe(t, ProbeSample::Timeout(400.0));
            capped.update(t, Duration::ZERO);
            t += Duration::from_secs(1);
        }
        let target = capped.update(t, Duration::ZERO);
        assert_eq!(target, 200);
        assert!(capped.is_saturated());

        // Per-target reconnect evidence is remembered within TTL.
        let target_id = "test-homepod-memory-id";
        record_target_hint(target_id, 185, now);
        assert_eq!(
            recall_target_hint(target_id, now + Duration::from_secs(60)),
            Some(185)
        );
        assert_eq!(
            recall_target_hint(target_id, now + TARGET_MEMORY_TTL + Duration::from_secs(1)),
            None
        );
    }
}
