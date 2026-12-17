use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use wasapi::{DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

use crate::realtime::RealtimeAudioGuard;
use crate::state::Log;

pub const RATE: u32 = 44_100;
pub const FRAMES: usize = 352;
pub const PCM_BYTES: usize = FRAMES * 4;
const FRAME_BYTES: usize = 8;
const TARGET: usize = 1_056;
const HARD_TRIM: usize = (RATE as usize * 250) / 1_000;
const MAX: usize = (RATE as usize * 300) / 1_000;
pub const GROW_FLOOR: usize = FRAMES + FRAMES / 2;
const WASAPI_BUFFER_DURATION_HNS: i64 = 1_000_000;
const SLACK: f32 = 80.0;

#[derive(Default)]
struct Buffer {
    samples: VecDeque<[f32; 2]>,
    captured: u64,
    nonzero: u64,
    dropped: u64,
    discontinuities: u64,
}

#[derive(Default)]
pub struct Framer {
    primed: bool,
    average: f32,
    packets: usize,
}

impl Framer {
    fn read(
        &mut self,
        buffer: &mut Buffer,
        output: &mut [u8; PCM_BYTES],
        lag_delta: i32,
    ) -> FrameRead {
        output.fill(0);
        let available = buffer.samples.len();
        let min_needed = (FRAMES as isize + lag_delta as isize + 1).max(2) as usize;
        if available < min_needed {
            self.primed = false;
        }
        if !self.primed {
            if available < TARGET {
                return FrameRead {
                    available,
                    padded: true,
                };
            }
            let excess = available - TARGET;
            if excess > 0 {
                buffer.samples.drain(..excess);
                buffer.dropped += excess as u64;
            }
            self.average = TARGET as f32;
            self.primed = true;
        } else if available > HARD_TRIM {
            // Only hard-trim on extreme sustained overflow (>250 ms);
            // shorter scheduling bursts are absorbed and drained gently.
            let excess = available - TARGET;
            buffer.samples.drain(..excess);
            buffer.dropped += excess as u64;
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
        let scale = (take - 1) as f32 / (FRAMES - 1) as f32;
        for (index, bytes) in output.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let offset = index as f32 * scale;
            let start = (offset as usize).min(take - 1);
            let end = (start + 1).min(take - 1);
            let weight = offset.fract();
            for (channel, sample) in bytes.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let left = buffer.samples[start][channel];
                let right = buffer.samples[end][channel];
                sample.copy_from_slice(&sample_bytes(left + (right - left) * weight));
            }
        }
        buffer.samples.drain(..take);
        FrameRead {
            available,
            padded: false,
        }
    }
}

pub fn sample_bytes(sample: f32) -> [u8; 2] {
    ((sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16).to_be_bytes()
}

pub struct Capture {
    buffer: Arc<Mutex<Buffer>>,
    stop: Arc<AtomicBool>,
    errors: mpsc::Receiver<String>,
    handle: Option<JoinHandle<()>>,
}

pub struct FrameRead {
    pub available: usize,
    pub padded: bool,
}

impl Capture {
    #[cfg(test)]
    pub fn synthetic_silence() -> (Self, impl Fn(usize) + Send) {
        let buffer = Arc::new(Mutex::new(Buffer::default()));
        let (alive, errors) = mpsc::channel();
        let input = buffer.clone();
        let feed = move |frames: usize| {
            let _ = &alive;
            let mut input = input.lock().unwrap();
            input.captured += frames as u64;
            let combined = input.samples.len() + frames;
            let discarded = combined.saturating_sub(MAX);
            let available = input.samples.len();
            input.samples.drain(..discarded.min(available));
            input.samples.resize(combined.min(MAX), [0.0; 2]);
            input.dropped += discarded as u64;
        };
        (
            Self {
                buffer,
                stop: Arc::new(AtomicBool::new(false)),
                errors,
                handle: None,
            },
            feed,
        )
    }

    pub fn start(log: &Log) -> Result<Self> {
        let buffer = Arc::new(Mutex::new(Buffer {
            samples: VecDeque::with_capacity(MAX),
            ..Buffer::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (error_tx, errors) = mpsc::channel();
        let worker_buffer = buffer.clone();
        let worker_stop = stop.clone();
        let worker_log = log.clone();
        let handle = thread::Builder::new()
            .name("wasapi-loopback".into())
            .spawn(move || {
                if let Err(error) =
                    capture_loop(&worker_buffer, &worker_stop, ready_tx, &worker_log)
                {
                    let _ = error_tx.send(format!("{error:#}"));
                }
            })?;
        let capture = Self {
            buffer,
            stop,
            errors,
            handle: Some(handle),
        };
        if ready_rx.recv().is_err() {
            capture.check()?;
            bail!("WASAPI loopback stopped during initialization");
        }
        Ok(capture)
    }

    pub fn check(&self) -> Result<()> {
        match self.errors.try_recv() {
            Ok(error) => bail!("{error}"),
            Err(mpsc::TryRecvError::Disconnected) => bail!("WASAPI capture thread exited"),
            Err(mpsc::TryRecvError::Empty) => Ok(()),
        }
    }

    pub fn available_frames(&self) -> usize {
        self.buffer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .samples
            .len()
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
    }

    pub fn read(
        &self,
        framer: &mut Framer,
        output: &mut [u8; PCM_BYTES],
        lag_delta: i32,
    ) -> Result<FrameRead> {
        self.check()?;
        let mut buffer = self
            .buffer
            .lock()
            .map_err(|_| anyhow::anyhow!("WASAPI queue failed"))?;
        Ok(framer.read(&mut buffer, output, lag_delta))
    }

    pub fn counters(&self) -> (u64, u64, u64, u64) {
        let buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        (
            buffer.captured,
            buffer.nonzero,
            buffer.dropped,
            buffer.discontinuities,
        )
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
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
    stop: &AtomicBool,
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
    client.start_stream().context("start WASAPI loopback")?;
    log.write(format!(
        "WASAPI started at {RATE} Hz stereo, endpoint={}, realtime={}",
        endpoint.get_friendlyname().unwrap_or_default(),
        _realtime.mode_label()
    ));
    ready.send(())?;
    drop(ready);
    let mut next_endpoint_check = Instant::now() + Duration::from_secs(2);
    while !stop.load(Ordering::Relaxed) {
        while capture.get_next_packet_size()?.unwrap_or_default() != 0
            && !stop.load(Ordering::Relaxed)
        {
            let (frames, info) = capture.read_from_device(&mut bytes)?;
            if frames == 0 {
                break;
            }
            let mut queue = buffer
                .lock()
                .map_err(|_| anyhow::anyhow!("WASAPI queue failed"))?;
            queue.captured += u64::from(frames);
            queue.discontinuities += u64::from(info.flags.data_discontinuity);
            for frame in bytes[..frames as usize * FRAME_BYTES]
                .as_chunks::<FRAME_BYTES>()
                .0
            {
                let left = f32::from_le_bytes(frame[..4].try_into()?);
                let right = f32::from_le_bytes(frame[4..].try_into()?);
                let pair =
                    [left, right].map(|sample| if sample.is_finite() { sample } else { 0.0 });
                queue.nonzero += u64::from(pair.iter().any(|sample| sample.abs() > 0.00001));
                if queue.samples.len() == MAX {
                    queue.samples.pop_front();
                    queue.dropped += 1;
                }
                queue.samples.push_back(pair);
            }
        }
        if Instant::now() >= next_endpoint_check {
            let current = enumerator.get_default_device(Direction::Render)?.get_id()?;
            ensure!(
                current == endpoint_id,
                "default Windows playback device changed"
            );
            next_endpoint_check = Instant::now() + Duration::from_secs(2);
        }
        // An idle endpoint can time out without producing packets.
        let _ = event.wait_for_event(100);
    }
    client.stop_stream()?;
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
}
