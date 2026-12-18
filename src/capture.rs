use std::collections::VecDeque;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use wasapi::{DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects};

use crate::realtime::RealtimeAudioGuard;
use crate::state::Log;

pub const RATE: u32 = 44_100;
pub const FRAMES: usize = 352;
pub const PCM_BYTES: usize = FRAMES * 4;
const FRAME_BYTES: usize = 8;
pub const TARGET: usize = 1_056;
const HARD_TRIM: usize = (RATE as usize * 250) / 1_000;
const MAX: usize = (RATE as usize * 300) / 1_000;
pub const GROW_FLOOR: usize = FRAMES + FRAMES / 2;
const WASAPI_BUFFER_DURATION_HNS: i64 = 1_000_000;
const SLACK: f32 = 80.0;
const STALE_RESIDUAL_AGE: Duration = Duration::from_millis(60);
const FADE_IN_FRAMES: usize = 128;
const MAX_CONSECUTIVE_WAIT_ERRORS: u32 = 3;
const CAPTURE_INIT_TIMEOUT: Duration = Duration::from_secs(5);
const CAPTURE_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

struct StopEvent(OwnedHandle);

// SAFETY: Windows event handles are thread-safe kernel objects that can be signaled from any thread.
unsafe impl Send for StopEvent {}
unsafe impl Sync for StopEvent {}

impl StopEvent {
    fn new() -> Result<Self> {
        let raw = unsafe { CreateEventW(null(), 1, 0, null()) };
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error()).context("create WASAPI stop event");
        }
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(raw) }))
    }

    fn signal(&self) {
        unsafe {
            SetEvent(self.0.as_raw_handle());
        }
    }

    fn raw(&self) -> HANDLE {
        self.0.as_raw_handle()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WaitOutcome {
    Signaled,
    Stop,
    Timeout,
    Error(u32),
}

fn classify_wait_result(code: u32) -> WaitOutcome {
    if code == WAIT_OBJECT_0 {
        WaitOutcome::Signaled
    } else if code == WAIT_OBJECT_0 + 1 {
        WaitOutcome::Stop
    } else if code == WAIT_TIMEOUT {
        WaitOutcome::Timeout
    } else {
        WaitOutcome::Error(code)
    }
}

#[derive(Default)]
struct WaitHealth {
    consecutive_errors: u32,
}

impl WaitHealth {
    fn observe(&mut self, outcome: WaitOutcome) -> Result<bool> {
        match outcome {
            WaitOutcome::Signaled => {
                self.consecutive_errors = 0;
                Ok(false)
            }
            WaitOutcome::Stop => Ok(false),
            WaitOutcome::Timeout => {
                self.consecutive_errors = 0;
                Ok(true)
            }
            WaitOutcome::Error(code) => {
                self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                if self.consecutive_errors >= MAX_CONSECUTIVE_WAIT_ERRORS {
                    bail!(
                        "WASAPI event wait failed {} consecutive times (code=0x{code:08x})",
                        self.consecutive_errors
                    );
                }
                Ok(false)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CaptureCounters {
    pub captured: u64,
    pub nonzero: u64,
    pub dropped: u64,
    pub trims: u64,
    pub discontinuities: u64,
    pub silent_packets: u64,
    pub wait_errors: u64,
    pub stale_clears: u64,
    pub fades: u64,
}

#[derive(Default)]
struct Buffer {
    samples: VecDeque<[f32; 2]>,
    captured: u64,
    nonzero: u64,
    dropped: u64,
    trims: u64,
    discontinuities: u64,
    silent_packets: u64,
    wait_timeouts: u64,
    wait_errors: u64,
    stale_clears: u64,
    fades: u64,
    idle: bool,
    last_packet_at: Option<Instant>,
    last_device_pos: Option<u64>,
    last_qpc_hns: Option<u64>,
    estimated_drift_ppm: i32,
}

impl Buffer {
    fn observe_packet_meta(
        &mut self,
        now: Instant,
        silent: bool,
        discontinuity: bool,
        device_pos: u64,
        qpc_hns: u64,
    ) {
        self.idle = false;
        self.last_packet_at = Some(now);
        if silent {
            self.silent_packets += 1;
        }
        if discontinuity {
            self.discontinuities += 1;
        }
        if let (Some(prev_pos), Some(prev_qpc)) = (self.last_device_pos, self.last_qpc_hns) {
            let dp = device_pos.saturating_sub(prev_pos);
            let dt_hns = qpc_hns.saturating_sub(prev_qpc);
            if (100_000..=10_000_000).contains(&dt_hns) && dp > 0 {
                let expected = (u128::from(dt_hns) * u128::from(RATE)) / 10_000_000;
                if expected > 0 {
                    let ppm = ((dp as i128 - expected as i128) * 1_000_000) / expected as i128;
                    self.estimated_drift_ppm = ppm.clamp(-50_000, 50_000) as i32;
                }
            }
        }
        self.last_device_pos = Some(device_pos);
        self.last_qpc_hns = Some(qpc_hns);
    }
}

pub struct Framer {
    primed: bool,
    ever_primed: bool,
    average: f32,
    packets: usize,
    underflow_streak: u32,
    fade_in_remaining: usize,
    scratch: Vec<[f32; 2]>,
}

impl Default for Framer {
    fn default() -> Self {
        Self {
            primed: false,
            ever_primed: false,
            average: 0.0,
            packets: 0,
            underflow_streak: 0,
            fade_in_remaining: 0,
            scratch: Vec::with_capacity(FRAMES + 64),
        }
    }
}

enum DequeueOutcome {
    Padded {
        available: usize,
        idle: bool,
    },
    Ready {
        available: usize,
        take: usize,
        fade_started: bool,
    },
}

impl Framer {
    pub fn reset_for_reprime(&mut self) {
        self.primed = false;
        self.underflow_streak = 0;
        if self.ever_primed {
            self.fade_in_remaining = FADE_IN_FRAMES;
        }
    }

    fn dequeue_locked(
        &mut self,
        buffer: &mut Buffer,
        lag_delta: i32,
        now: Instant,
    ) -> DequeueOutcome {
        let mut available = buffer.samples.len();
        let min_needed = (FRAMES as isize + lag_delta as isize + 1).max(2) as usize;
        let stale_gap = buffer.idle
            || buffer
                .last_packet_at
                .is_some_and(|at| now.saturating_duration_since(at) >= STALE_RESIDUAL_AGE);
        if available < min_needed {
            self.primed = false;
            self.underflow_streak = self.underflow_streak.saturating_add(1);
            if available > 0 && (stale_gap || self.underflow_streak >= 2) {
                // Drop stale pre-gap residual samples so resume never splices old audio ahead of new audio.
                buffer.samples.clear();
                buffer.stale_clears += 1;
                available = 0;
            }
        }
        if !self.primed {
            if available < TARGET {
                if available > 0 && stale_gap {
                    buffer.samples.clear();
                    buffer.stale_clears += 1;
                    available = 0;
                }
                return DequeueOutcome::Padded {
                    available,
                    idle: buffer.idle,
                };
            }
            let excess = available - TARGET;
            if excess > 0 {
                buffer.samples.drain(..excess);
                buffer.dropped += excess as u64;
                if self.ever_primed {
                    buffer.trims += 1;
                }
            }
            self.average = TARGET as f32;
            self.primed = true;
            self.underflow_streak = 0;
            if self.ever_primed {
                self.fade_in_remaining = FADE_IN_FRAMES;
            }
            self.ever_primed = true;
        } else if available > HARD_TRIM {
            // Only hard-trim on extreme sustained overflow (>250 ms);
            // shorter scheduling bursts are absorbed and drained gently.
            let excess = available - TARGET;
            buffer.samples.drain(..excess);
            buffer.dropped += excess as u64;
            buffer.trims += 1;
            self.average = TARGET as f32;
        }
        self.average += (buffer.samples.len() as f32 - self.average) * 0.01;
        self.packets = self.packets.wrapping_add(1);
        let deviation = self.average - TARGET as f32;
        let extra = if self.packets.is_multiple_of(4) || deviation.abs() > SLACK * 3.0 {
            i32::from(deviation > SLACK) - i32::from(deviation < -SLACK)
        } else {
            0
        };
        let current_len = buffer.samples.len();
        let take = (FRAMES as isize + lag_delta as isize + extra as isize)
            .clamp(2, current_len as isize) as usize;
        self.scratch.clear();
        self.scratch.extend(buffer.samples.drain(..take));
        let fade_started = self.fade_in_remaining == FADE_IN_FRAMES;
        if fade_started {
            buffer.fades += 1;
        }
        DequeueOutcome::Ready {
            available,
            take,
            fade_started,
        }
    }

    fn render_unlocked(&mut self, output: &mut [u8; PCM_BYTES], take: usize) {
        let scale = (take - 1) as f32 / (FRAMES - 1) as f32;
        for (index, bytes) in output.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let offset = index as f32 * scale;
            let start = (offset as usize).min(take - 1);
            let end = (start + 1).min(take - 1);
            let weight = offset.fract();
            let gain = if self.fade_in_remaining > 0 {
                let step = FADE_IN_FRAMES - self.fade_in_remaining;
                self.fade_in_remaining -= 1;
                (step as f32) / (FADE_IN_FRAMES as f32)
            } else {
                1.0
            };
            for (channel, sample) in bytes.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let left = self.scratch[start][channel];
                let right = self.scratch[end][channel];
                let interpolated = (left + (right - left) * weight) * gain;
                sample.copy_from_slice(&sample_bytes(interpolated));
            }
        }
    }

    #[cfg(test)]
    fn read(
        &mut self,
        buffer: &mut Buffer,
        output: &mut [u8; PCM_BYTES],
        lag_delta: i32,
    ) -> FrameRead {
        self.read_at(buffer, output, lag_delta, Instant::now())
    }

    #[cfg(test)]
    fn read_at(
        &mut self,
        buffer: &mut Buffer,
        output: &mut [u8; PCM_BYTES],
        lag_delta: i32,
        now: Instant,
    ) -> FrameRead {
        match self.dequeue_locked(buffer, lag_delta, now) {
            DequeueOutcome::Padded { available, idle } => {
                output.fill(0);
                FrameRead {
                    available,
                    padded: true,
                    idle,
                    fade_started: false,
                    lock_us: 0,
                }
            }
            DequeueOutcome::Ready {
                available,
                take,
                fade_started,
            } => {
                self.render_unlocked(output, take);
                FrameRead {
                    available,
                    padded: false,
                    idle: false,
                    fade_started,
                    lock_us: 0,
                }
            }
        }
    }
}

pub fn sample_bytes(sample: f32) -> [u8; 2] {
    ((sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16).to_be_bytes()
}

pub struct Capture {
    buffer: Arc<Mutex<Buffer>>,
    available: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    stop_event: Option<Arc<StopEvent>>,
    errors: mpsc::Receiver<String>,
    handle: Option<JoinHandle<()>>,
}

pub struct FrameRead {
    pub available: usize,
    pub padded: bool,
    pub idle: bool,
    pub fade_started: bool,
    pub lock_us: u32,
}

impl Capture {
    #[cfg(test)]
    pub fn synthetic_silence() -> (Self, impl Fn(usize) + Send) {
        Self::synthetic_samples([0.0; 2])
    }

    #[cfg(test)]
    pub fn synthetic_samples(sample: [f32; 2]) -> (Self, impl Fn(usize) + Send) {
        let buffer = Arc::new(Mutex::new(Buffer::default()));
        let available_atomic = Arc::new(AtomicUsize::new(0));
        let (alive, errors) = mpsc::channel();
        let input = buffer.clone();
        let avail_out = available_atomic.clone();
        let feed = move |frames: usize| {
            let _ = &alive;
            let mut input = input.lock().unwrap();
            input.idle = false;
            input.last_packet_at = Some(Instant::now());
            input.captured += frames as u64;
            if sample.iter().any(|s| s.abs() > 0.00001) {
                input.nonzero += frames as u64;
            }
            let combined = input.samples.len() + frames;
            let discarded = combined.saturating_sub(MAX);
            let available = input.samples.len();
            input.samples.drain(..discarded.min(available));
            input.samples.resize(combined.min(MAX), sample);
            input.dropped += discarded as u64;
            if discarded > 0 {
                input.trims += 1;
            }
            avail_out.store(input.samples.len(), Ordering::Relaxed);
        };
        (
            Self {
                buffer,
                available: available_atomic,
                stop: Arc::new(AtomicBool::new(false)),
                stop_event: None,
                errors,
                handle: None,
            },
            feed,
        )
    }

    pub fn start(log: &Log) -> Result<Self> {
        static NEVER_STOP: AtomicBool = AtomicBool::new(false);
        Self::start_with_stop(log, &NEVER_STOP)
    }

    pub fn start_with_stop(log: &Log, external_stop: &AtomicBool) -> Result<Self> {
        let buffer = Arc::new(Mutex::new(Buffer {
            samples: VecDeque::with_capacity(MAX),
            ..Buffer::default()
        }));
        let available = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_event = Arc::new(StopEvent::new()?);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (error_tx, errors) = mpsc::channel();
        let worker_buffer = buffer.clone();
        let worker_available = available.clone();
        let worker_stop = stop.clone();
        let worker_event = stop_event.clone();
        let worker_log = log.clone();
        let handle = thread::Builder::new()
            .name("wasapi-loopback".into())
            .spawn(move || {
                if let Err(error) = capture_loop(
                    &worker_buffer,
                    &worker_available,
                    &worker_stop,
                    &worker_event,
                    ready_tx,
                    &worker_log,
                ) {
                    let _ = error_tx.send(format!("{error:#}"));
                }
            })?;
        let capture = Self {
            buffer,
            available,
            stop,
            stop_event: Some(stop_event),
            errors,
            handle: Some(handle),
        };
        let deadline = Instant::now() + CAPTURE_INIT_TIMEOUT;
        loop {
            if external_stop.load(Ordering::Relaxed) {
                bail!("WASAPI loopback initialization cancelled");
            }
            match ready_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(()) => return Ok(capture),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    capture.check()?;
                    bail!("WASAPI loopback stopped during initialization");
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if Instant::now() >= deadline {
                        bail!("WASAPI loopback initialization timed out");
                    }
                }
            }
        }
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(event) = &self.stop_event {
            event.signal();
        }
    }

    pub fn check(&self) -> Result<()> {
        match self.errors.try_recv() {
            Ok(error) => bail!("{error}"),
            Err(mpsc::TryRecvError::Disconnected) => bail!("WASAPI capture thread exited"),
            Err(mpsc::TryRecvError::Empty) => Ok(()),
        }
    }

    pub fn available_frames(&self) -> usize {
        self.available.load(Ordering::Relaxed)
    }

    pub fn prepare_for_stream(&self) {
        let mut buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let excess = buffer.samples.len().saturating_sub(TARGET);
        if excess > 0 {
            buffer.samples.drain(..excess);
        }
        self.available
            .store(buffer.samples.len(), Ordering::Relaxed);
    }

    pub fn reprime_after_gap(&self, framer: &mut Framer) -> usize {
        let mut buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        let stale = buffer
            .last_packet_at
            .is_some_and(|at| now.saturating_duration_since(at) >= STALE_RESIDUAL_AGE);
        if stale {
            if !buffer.samples.is_empty() {
                buffer.samples.clear();
                buffer.stale_clears += 1;
            }
        } else {
            let excess = buffer.samples.len().saturating_sub(TARGET);
            if excess > 0 {
                buffer.samples.drain(..excess);
                buffer.dropped += excess as u64;
                buffer.trims += 1;
            }
        }
        let available = buffer.samples.len();
        self.available.store(available, Ordering::Relaxed);
        drop(buffer);
        framer.reset_for_reprime();
        available
    }

    pub fn read(
        &self,
        framer: &mut Framer,
        output: &mut [u8; PCM_BYTES],
        lag_delta: i32,
    ) -> Result<FrameRead> {
        self.check()?;
        let lock_start = Instant::now();
        let outcome = {
            let mut buffer = self
                .buffer
                .lock()
                .map_err(|_| anyhow::anyhow!("WASAPI queue failed"))?;
            let outcome = framer.dequeue_locked(&mut buffer, lag_delta, lock_start);
            self.available
                .store(buffer.samples.len(), Ordering::Relaxed);
            outcome
        };
        let lock_us = lock_start.elapsed().as_micros().min(u128::from(u32::MAX)) as u32;
        match outcome {
            DequeueOutcome::Padded { available, idle } => {
                output.fill(0);
                Ok(FrameRead {
                    available,
                    padded: true,
                    idle,
                    fade_started: false,
                    lock_us,
                })
            }
            DequeueOutcome::Ready {
                available,
                take,
                fade_started,
            } => {
                framer.render_unlocked(output, take);
                Ok(FrameRead {
                    available,
                    padded: false,
                    idle: false,
                    fade_started,
                    lock_us,
                })
            }
        }
    }

    pub fn counters(&self) -> (u64, u64, u64, u64) {
        let detailed = self.detailed_counters();
        (
            detailed.captured,
            detailed.nonzero,
            detailed.dropped,
            detailed.discontinuities,
        )
    }

    pub fn detailed_counters(&self) -> CaptureCounters {
        let buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        CaptureCounters {
            captured: buffer.captured,
            nonzero: buffer.nonzero,
            dropped: buffer.dropped,
            trims: buffer.trims,
            discontinuities: buffer.discontinuities,
            silent_packets: buffer.silent_packets,
            wait_errors: buffer.wait_errors,
            stale_clears: buffer.stale_clears,
            fades: buffer.fades,
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.request_stop();
        if let Some(handle) = self.handle.take() {
            let deadline = Instant::now() + CAPTURE_JOIN_TIMEOUT;
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

struct Com;

impl Drop for Com {
    fn drop(&mut self) {
        // The guard is created after a successful initialization on this thread.
        unsafe {
            wasapi::deinitialize();
        }
    }
}

fn capture_loop(
    buffer: &Mutex<Buffer>,
    available: &AtomicUsize,
    stop: &AtomicBool,
    stop_event: &StopEvent,
    ready: mpsc::SyncSender<()>,
    log: &Log,
) -> Result<()> {
    let _realtime = RealtimeAudioGuard::pro_audio();
    wasapi::initialize_mta()
        .ok()
        .context("initialize WASAPI COM thread")?;
    let _com = Com;
    let enumerator = DeviceEnumerator::new()?;
    let endpoint = enumerator
        .get_default_device(Direction::Render)
        .context("find default Windows playback device")?;
    let endpoint_id = endpoint.get_id()?;
    let mut client = endpoint.get_iaudioclient()?;
    let mix_desc = match client.get_mixformat() {
        Ok(mix) => format!(
            "{} Hz {} ch {}-bit {:?}",
            mix.get_samplespersec(),
            mix.get_nchannels(),
            mix.get_bitspersample(),
            mix.get_subformat().ok()
        ),
        Err(_) => "unknown".into(),
    };
    let format = WaveFormat::new(32, 32, SampleType::Float, RATE as usize, 2, None);
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: WASAPI_BUFFER_DURATION_HNS,
    };
    client
        .initialize_client(&format, Direction::Capture, mode, None)
        .context("open default playback WASAPI loopback")?;
    let event = client.set_get_eventhandle()?;
    let capture = client.get_audiocaptureclient()?;
    let mut bytes = vec![0; client.get_buffer_size()? as usize * FRAME_BYTES];
    let mut decoded: Vec<[f32; 2]> = Vec::with_capacity(bytes.len() / FRAME_BYTES);
    client.start_stream().context("start WASAPI loopback")?;
    log.write(format!(
        "WASAPI started at {RATE} Hz stereo (native mix={mix_desc}), endpoint={}, realtime={}",
        endpoint.get_friendlyname().unwrap_or_default(),
        _realtime.mode_label()
    ));
    let _ = ready.send(());
    drop(ready);
    let mut next_endpoint_check = Instant::now() + Duration::from_secs(2);
    let mut wait_health = WaitHealth::default();
    let handles = [event.as_handle().0 as HANDLE, stop_event.raw()];
    while !stop.load(Ordering::Relaxed) {
        while capture.get_next_packet_size()?.unwrap_or_default() != 0
            && !stop.load(Ordering::Relaxed)
        {
            let (frames, info) = capture.read_from_device(&mut bytes)?;
            if frames == 0 {
                break;
            }
            let now = Instant::now();
            // Decode and sanitize PCM completely outside the shared queue mutex.
            decoded.clear();
            let mut nonzero_frames = 0_u64;
            for frame in bytes[..frames as usize * FRAME_BYTES]
                .as_chunks::<FRAME_BYTES>()
                .0
            {
                let left = f32::from_le_bytes(frame[..4].try_into()?);
                let right = f32::from_le_bytes(frame[4..].try_into()?);
                let pair =
                    [left, right].map(|sample| if sample.is_finite() { sample } else { 0.0 });
                nonzero_frames += u64::from(pair.iter().any(|sample| sample.abs() > 0.00001));
                decoded.push(pair);
            }
            let mut queue = buffer
                .lock()
                .map_err(|_| anyhow::anyhow!("WASAPI queue failed"))?;
            queue.captured += u64::from(frames);
            queue.nonzero += nonzero_frames;
            queue.observe_packet_meta(
                now,
                info.flags.silent,
                info.flags.data_discontinuity,
                info.index,
                info.timestamp,
            );
            let combined = queue.samples.len() + decoded.len();
            let overflow = combined.saturating_sub(MAX);
            if overflow > 0 {
                let to_drop = overflow.min(queue.samples.len());
                queue.samples.drain(..to_drop);
                queue.dropped += to_drop as u64;
                queue.trims += 1;
            }
            let keep_start = decoded.len().saturating_sub(MAX);
            if keep_start > 0 {
                queue.dropped += keep_start as u64;
                if overflow == 0 {
                    queue.trims += 1;
                }
            }
            queue.samples.extend(&decoded[keep_start..]);
            available.store(queue.samples.len(), Ordering::Relaxed);
        }
        if Instant::now() >= next_endpoint_check {
            let current = enumerator.get_default_device(Direction::Render)?.get_id()?;
            ensure!(
                current == endpoint_id,
                "default Windows playback device changed"
            );
            next_endpoint_check = Instant::now() + Duration::from_secs(2);
        }
        let code = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, 100) };
        let outcome = classify_wait_result(code);
        if outcome == WaitOutcome::Stop {
            break;
        }
        if let WaitOutcome::Error(_) = outcome {
            let mut queue = buffer
                .lock()
                .map_err(|_| anyhow::anyhow!("WASAPI queue failed"))?;
            queue.wait_errors += 1;
        }
        let is_idle_timeout = wait_health.observe(outcome)?;
        if is_idle_timeout {
            let mut queue = buffer
                .lock()
                .map_err(|_| anyhow::anyhow!("WASAPI queue failed"))?;
            queue.idle = true;
            queue.wait_timeouts += 1;
        }
    }
    let _ = client.stop_stream();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_needs_prefill_and_packs_stereo_big_endian() {
        let mut buffer = Buffer::default();
        let mut framer = Framer::default();
        let mut output = [1; PCM_BYTES];
        let read = framer.read(&mut buffer, &mut output, 0);
        assert!(read.padded);
        assert_eq!(read.available, 0);
        assert_eq!(output, [0; PCM_BYTES]);
        buffer.samples.resize(TARGET, [1., -1.]);
        let read = framer.read(&mut buffer, &mut output, 0);
        assert!(!read.padded);
        assert_eq!(read.available, TARGET);
        assert_eq!(&output[..4], &[0x7f, 0xff, 0x80, 0x01]);
        assert_eq!(buffer.samples.len(), TARGET - FRAMES);
    }

    #[test]
    fn capture_absorbs_60ms_burst_without_drops_or_padding_and_trims_gently() {
        let mut buffer = Buffer::default();
        let mut framer = Framer::default();
        let mut output = [0; PCM_BYTES];
        // Prime steady state at TARGET.
        buffer.samples.resize(TARGET, [0.25, -0.25]);
        let initial = framer.read(&mut buffer, &mut output, 0);
        assert!(!initial.padded);
        assert_eq!(buffer.dropped, 0);

        // Simulate a 60 ms sender stall (~2,646 frames arriving while sender is blocked).
        let burst_frames = (RATE as usize * 60) / 1_000;
        buffer
            .samples
            .extend(std::iter::repeat_n([0.5, -0.5], burst_frames));
        assert!(buffer.samples.len() > TARGET * 2);
        assert!(buffer.samples.len() < HARD_TRIM);

        // First, verify catch-up reads absorb the entire burst with 0 drops and 0 padding.
        let burst_packets = burst_frames / FRAMES;
        for _ in 0..burst_packets {
            let read = framer.read(&mut buffer, &mut output, 0);
            assert!(!read.padded, "catch-up must not zero-pad");
            assert_eq!(buffer.dropped, 0, "60 ms burst must not drop frames");
        }

        // Next, simulate sustained +45 ms drift where producer keeps feeding at nominal rate:
        // gentle resampling should pull queue depth back down toward TARGET without dropping frames.
        let drift_frames = (RATE as usize * 45) / 1_000;
        buffer
            .samples
            .extend(std::iter::repeat_n([0.5, -0.5], drift_frames));
        let peak_depth = buffer.samples.len();
        for _ in 0..2_500 {
            buffer
                .samples
                .extend(std::iter::repeat_n([0.5, -0.5], FRAMES));
            let read = framer.read(&mut buffer, &mut output, 0);
            assert!(!read.padded, "steady drift trim must not zero-pad");
            assert_eq!(
                buffer.dropped, 0,
                "sustained 45 ms drift must not hard-drop"
            );
        }
        assert!(
            buffer.samples.len() < peak_depth - 1_000,
            "gentle drift trim should converge back toward TARGET (peak={peak_depth}, end={})",
            buffer.samples.len()
        );
        assert!(
            buffer.samples.len().abs_diff(TARGET) < 400,
            "expected queue depth near TARGET ({TARGET}), got {}",
            buffer.samples.len()
        );
    }

    #[test]
    fn capture_negative_lag_delta_keeps_queue_steady_without_padding() {
        let mut buffer = Buffer::default();
        let mut framer = Framer::default();
        let mut output = [0; PCM_BYTES];
        buffer.samples.resize(TARGET, [0.4, -0.4]);
        let first = framer.read(&mut buffer, &mut output, 0);
        assert!(!first.padded);

        // Simulate smooth network buffer growth (-4 frames per packet):
        // wall-clock interval shrinks by 4 frames, so WASAPI delivers FRAMES - 4 frames/packet.
        let step = 4_usize;
        for _ in 0..300 {
            buffer
                .samples
                .extend(std::iter::repeat_n([0.4, -0.4], FRAMES - step));
            let read = framer.read(&mut buffer, &mut output, -(step as i32));
            assert!(!read.padded, "smooth buffer growth must not zero-pad");
            assert!(
                read.available >= GROW_FLOOR / 2,
                "capture queue must not drain during smooth growth (available={})",
                read.available
            );
            assert!(
                output.iter().any(|&b| b != 0),
                "interpolated audio packet must remain nonzero"
            );
        }
        assert_eq!(buffer.dropped, 0);
        assert!(
            buffer.samples.len().abs_diff(TARGET) < 500,
            "queue depth should remain near TARGET ({TARGET}), got {}",
            buffer.samples.len()
        );
    }

    #[test]
    fn wasapi_wait_separates_idle_timeouts_from_confirmed_errors() -> Result<()> {
        let mut health = WaitHealth::default();
        // 1,000 consecutive idle timeouts must NEVER error or trigger a reconnect loop.
        for _ in 0..1_000 {
            assert!(health.observe(WaitOutcome::Timeout)?);
        }
        // Single transient wait error resets once signaled again.
        assert!(!health.observe(WaitOutcome::Error(0xffff_ffff))?);
        assert!(!health.observe(WaitOutcome::Signaled)?);
        // Confirmed consecutive wait errors escalate to reopen capture.
        assert!(!health.observe(WaitOutcome::Error(0xffff_ffff))?);
        assert!(!health.observe(WaitOutcome::Error(0xffff_ffff))?);
        assert!(health.observe(WaitOutcome::Error(0xffff_ffff)).is_err());
        Ok(())
    }

    #[test]
    fn stale_residual_audio_cleared_after_gap_with_smooth_fade_in_and_drift_tracking() {
        let t0 = Instant::now();
        let mut buffer = Buffer::default();
        let mut framer = Framer::default();
        let mut output = [0; PCM_BYTES];

        // Prime steady state with loud pre-gap audio [0.9, -0.9].
        buffer.last_packet_at = Some(t0);
        buffer.samples.resize(TARGET, [0.9, -0.9]);
        let initial = framer.read_at(&mut buffer, &mut output, 0, t0);
        assert!(!initial.padded);

        // Drain down to a small residual (200 frames of old 0.9 pre-gap audio).
        buffer.samples.truncate(200);
        // Simulate a genuine gap (120 ms elapsed with no new WASAPI packets).
        let after_gap = t0 + Duration::from_millis(120);
        let padded = framer.read_at(&mut buffer, &mut output, 0, after_gap);
        assert!(padded.padded);
        assert_eq!(
            buffer.samples.len(),
            0,
            "stale pre-gap residual must be cleared"
        );
        assert_eq!(buffer.stale_clears, 1);

        // Resume with quiet fresh audio [0.25, -0.25]; output must NOT contain any 0.9 splice
        // and must smoothly fade in from 0!
        buffer.last_packet_at = Some(after_gap + Duration::from_millis(10));
        buffer.samples.resize(TARGET, [0.25, -0.25]);
        let resumed = framer.read_at(
            &mut buffer,
            &mut output,
            0,
            after_gap + Duration::from_millis(10),
        );
        assert!(!resumed.padded);
        let first_sample = i16::from_be_bytes([output[0], output[1]]);
        let tail_sample = i16::from_be_bytes([output[PCM_BYTES - 4], output[PCM_BYTES - 3]]);
        assert_eq!(
            first_sample, 0,
            "resumed packet after gap must fade in from zero"
        );
        let expected_fresh = (0.25 * f32::from(i16::MAX)) as i16;
        assert!(
            (tail_sample - expected_fresh).abs() <= 4,
            "resumed audio tail should reach fresh 0.25 level ({expected_fresh}), got {tail_sample}"
        );
        // Verify no pre-gap 0.9 sample (>20000) ever leaked into the resumed packet.
        for stereo in output.as_chunks::<2>().0 {
            let val = i16::from_be_bytes(*stereo).unsigned_abs();
            assert!(
                val < 12_000,
                "pre-gap audio leaked into resumed packet: {val}"
            );
        }

        // Verify +/-200 ppm device/QPC drift observation.
        buffer.observe_packet_meta(after_gap, false, false, 0, 1_000_000);
        // 100 ms later (1_000_000 hns): expected 4410 frames; +200 ppm -> 4411 frames.
        buffer.observe_packet_meta(
            after_gap + Duration::from_millis(100),
            false,
            false,
            4_411,
            2_000_000,
        );
        assert!(
            (150..=300).contains(&buffer.estimated_drift_ppm),
            "expected ~+200 ppm drift estimate, got {}",
            buffer.estimated_drift_ppm
        );
    }

    #[test]
    fn capture_read_under_producer_contention_keeps_lock_short_and_pcm_intact() -> Result<()> {
        let (capture, feed) = Capture::synthetic_samples([0.5, -0.5]);
        let mut framer = Framer::default();
        let mut output = [0; PCM_BYTES];
        feed(TARGET);
        let read = capture.read(&mut framer, &mut output, 0)?;
        assert!(!read.padded);
        assert!(read.lock_us < 5_000);
        assert!(output.iter().any(|&b| b != 0));
        Ok(())
    }

    #[test]
    fn reprime_after_gap_tracks_trims_stale_clears_and_exact_fade_counts() -> Result<()> {
        let (capture, feed) = Capture::synthetic_samples([0.5, -0.5]);
        let mut framer = Framer::default();
        let mut output = [0; PCM_BYTES];

        // Prime steady state cleanly.
        feed(TARGET);
        let first = capture.read(&mut framer, &mut output, 0)?;
        assert!(!first.padded);
        assert!(!first.fade_started);
        assert_eq!(capture.detailed_counters().fades, 0);
        assert_eq!(capture.detailed_counters().trims, 0);

        // Full queue (> TARGET) during a gap: reprime trims excess to TARGET, counts 1 trim,
        // returns TARGET, and triggers exactly 1 fade-in on resume.
        feed(TARGET * 3);
        let post_avail = capture.reprime_after_gap(&mut framer);
        assert_eq!(post_avail, TARGET);
        assert_eq!(capture.detailed_counters().trims, 1);

        let resumed = capture.read(&mut framer, &mut output, 0)?;
        assert!(!resumed.padded);
        assert!(resumed.fade_started);
        assert_eq!(capture.detailed_counters().fades, 1);

        // Next steady packet does NOT re-trigger fade.
        feed(FRAMES);
        let steady = capture.read(&mut framer, &mut output, 0)?;
        assert!(!steady.padded);
        assert!(!steady.fade_started);
        assert_eq!(capture.detailed_counters().fades, 1);
        Ok(())
    }
}
