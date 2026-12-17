// Network buffer controller based on GeoAtom/HomePodCast v1.2.3 (MIT, Geo Gu).
use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::ptr::null;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    ICMP_ECHO_REPLY, IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho,
};

use crate::state::{BUFFER_MS, DEFAULT_BUFFER_MS};

const HISTORY: Duration = Duration::from_secs(120);
const GUARD_MS: f64 = 8.0;
const HEADROOM_MS: f64 = 5.0;
const PACKET_MS: f64 = 8.0;
const RTT_PERCENTILE: usize = 95;
const RTT_RESEND_PERCENTILE: usize = 98;
const RAISE_HYSTERESIS_MS: f64 = 4.0;
const LOWER_HYSTERESIS_MS: f64 = 16.0;
const MAX_RAISE_MS_PER_SEC: f64 = 25.0;
const MAX_DECAY_MS_PER_SEC: f64 = 4.0;
const DECAY_HOLD: Duration = Duration::from_secs(15);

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
    late: Recent,
    last_resend: Option<Instant>,
    target: f64,
    last_update: Option<Instant>,
    below_since: Option<Instant>,
    raised: bool,
    decaying: bool,
}

impl Default for Adaptive {
    fn default() -> Self {
        Self {
            rtt: Recent(VecDeque::new()),
            late: Recent(VecDeque::new()),
            last_resend: None,
            target: f64::from(DEFAULT_BUFFER_MS),
            last_update: None,
            below_since: None,
            raised: false,
            decaying: false,
        }
    }
}

impl Adaptive {
    pub fn resend(&mut self, now: Instant) {
        self.last_resend = Some(now);
    }

    pub fn rtt(&mut self, at: Instant, ms: f64) {
        self.rtt.add(at, ms);
    }

    pub fn update(&mut self, now: Instant, late: Duration) -> u32 {
        self.late.add(now, late.as_secs_f64() * 1_000.0);
        let late_ms = self.late.values(now).fold(0.0_f64, f64::max);
        let mut rtt_samples: Vec<f64> = self
            .rtt
            .values(now)
            .filter(|ms| ms.is_finite() && *ms >= 0.0)
            .collect();
        let recent_resend = self
            .last_resend
            .is_some_and(|at| now.saturating_duration_since(at) < HISTORY);
        let (min_rtt, effective_rtt) = if rtt_samples.is_empty() {
            (5.0, 15.0)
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
        let mut need = GUARD_MS + late_ms + effective_rtt;
        if recent_resend {
            need = need.max(GUARD_MS + late_ms + PACKET_MS + 2.0 * min_rtt);
        }
        let lower = f64::from(*BUFFER_MS.start());
        let upper = f64::from(*BUFFER_MS.end());
        let desired = (need.clamp(lower, upper) + HEADROOM_MS).min(upper);

        let dt = self.last_update.map_or(1.0, |prev| {
            now.saturating_duration_since(prev).as_secs_f64()
        });
        self.last_update = Some(now);

        if desired > self.target + RAISE_HYSTERESIS_MS || (desired >= upper && self.target < upper)
        {
            self.below_since = None;
            self.decaying = false;
            if dt > 0.0 {
                let max_step = MAX_RAISE_MS_PER_SEC * dt;
                self.target = (self.target + (desired - self.target).min(max_step)).min(upper);
                self.raised = true;
            }
        } else if desired >= self.target {
            self.below_since = None;
            self.decaying = false;
        } else if self.decaying || desired < self.target - LOWER_HYSTERESIS_MS {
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
        }

        self.target.ceil() as u32
    }
}

pub struct Ping {
    pub samples: mpsc::Receiver<(Instant, f64)>,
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
                            300,
                        )
                    };
                    let now = Instant::now();
                    // The aligned buffer holds the header, echoed payload and ICMP error space.
                    if count != 0
                        && unsafe { (*reply.as_ptr().cast::<ICMP_ECHO_REPLY>()).Status } == 0
                    {
                        let _ = send.try_send((now, (now - started).as_secs_f64() * 1_000.0));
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
        buffer.resend(now);
        let after_resend = buffer.update(now, Duration::ZERO);
        assert!(after_resend >= 25);

        // Sustained high RTT + scheduling stall raises target smoothly without a single-step cliff.
        now += Duration::from_secs(1);
        for _ in 0..5 {
            buffer.rtt(now, 100.0);
            current = buffer.update(now, Duration::from_millis(10));
            now += Duration::from_secs(1);
        }
        assert_eq!(current, 123);

        // Immediately after HISTORY expires, DECAY_HOLD keeps target steady before decaying.
        let calmer = now + HISTORY + Duration::from_secs(1);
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
    fn isolated_wifi_rtt_spikes_do_not_thrash_target() {
        let start = Instant::now();
        let mut buffer = Adaptive::default();
        let mut now = start;
        // Feed realistic 5 Hz ICMP pings: steady 18 ms Wi-Fi with occasional 250-409 ms outliers (~3%).
        let mut targets = Vec::new();
        for sec in 0..180 {
            for ping in 0..5 {
                let sample_at = now + Duration::from_millis(ping * 200);
                let sample_ms = if sec % 7 == 0 && ping == 0 {
                    // ~2.8% severe Wi-Fi ICMP spike (250-409 ms)
                    260.0 + ((sec * 29) % 150) as f64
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
            max_target <= 60,
            "isolated 260-409 ms ICMP outliers should be filtered by p95 (saw {min_target}..={max_target} ms)"
        );
        assert!(
            max_target - min_target <= 10,
            "target must not thrash under isolated Wi-Fi spikes (saw {min_target}..={max_target} ms)"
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
}
