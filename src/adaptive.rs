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
}

impl Default for Adaptive {
    fn default() -> Self {
        Self {
            rtt: Recent(VecDeque::new()),
            late: Recent(VecDeque::new()),
            last_resend: None,
            target: f64::from(DEFAULT_BUFFER_MS),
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
        let late = self.late.values(now).fold(0.0, f64::max);
        let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
        for ms in self.rtt.values(now) {
            min = min.min(ms);
            max = max.max(ms);
        }
        if !max.is_finite() {
            (min, max) = (5.0, 15.0);
        }
        let mut need = GUARD_MS + late + max;
        if self.last_resend.is_some_and(|at| now - at < HISTORY) {
            need = need.max(GUARD_MS + late + PACKET_MS + 2.0 * min);
        }
        let upper = f64::from(*BUFFER_MS.end());
        need = need.clamp(f64::from(*BUFFER_MS.start()), upper);
        if need > self.target || need < self.target - HEADROOM_MS - 3.0 {
            self.target = (need + HEADROOM_MS).min(upper);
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
    fn jitter_and_resends_grow_then_expire() {
        let now = Instant::now();
        let mut buffer = Adaptive::default();
        assert_eq!(buffer.update(now, Duration::ZERO), 28);
        buffer.rtt(now, 2.0);
        assert_eq!(buffer.update(now, Duration::from_millis(3)), 20);
        buffer.resend(now);
        assert_eq!(buffer.update(now, Duration::ZERO), 28);
        buffer.rtt(now, 100.0);
        assert_eq!(buffer.update(now, Duration::from_millis(10)), 123);
        assert_eq!(buffer.update(now + HISTORY, Duration::ZERO), 123);
        let calmer = now + HISTORY + Duration::from_millis(1);
        buffer.rtt(calmer, 2.0);
        assert_eq!(buffer.update(calmer, Duration::ZERO), 20);
    }

    #[test]
    fn hysteresis_and_upper_bound() {
        let now = Instant::now();
        let mut buffer = Adaptive::default();
        buffer.rtt(now, 54.0);
        assert_eq!(buffer.update(now, Duration::ZERO), 67);
        buffer.rtt(now, 58.0);
        assert_eq!(buffer.update(now, Duration::ZERO), 67);
        buffer.rtt(now, 78.0);
        assert_eq!(buffer.update(now, Duration::ZERO), 91);
        assert_eq!(buffer.update(now, Duration::from_secs(2)), 400);
    }
}
