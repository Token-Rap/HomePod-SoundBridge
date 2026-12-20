use super::*;
use chacha20poly1305::aead::{Aead, Payload};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use windows_sys::Win32::Networking::WinSock::{SO_RCVBUF, SOL_SOCKET, setsockopt};

fn accept(listener: &TcpListener) -> Result<TcpStream> {
    accept_within(listener, Duration::from_secs(4))
}

fn accept_within(listener: &TcpListener, timeout: Duration) -> Result<TcpStream> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => return Ok(stream),
            Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error).context("mock AirPlay socket accept"),
        }
    }
}

fn request_body(message: &Message) -> Result<Dictionary> {
    Value::from_reader(Cursor::new(&message.body))?
        .into_dictionary()
        .context("missing mock request plist")
}

#[derive(Debug)]
struct Playback {
    first_tone: Option<(u32, usize)>,
    last_tone: Option<(u32, Instant)>,
    peak: u16,
    resent: bool,
}

fn observe_audio(
    audio: UdpSocket,
    control: UdpSocket,
    sender_control: u16,
    cipher: ChaCha20Poly1305,
    stop: &AtomicBool,
) -> Result<Playback> {
    control.set_nonblocking(true)?;
    audio.set_read_timeout(Some(Duration::from_millis(25)))?;
    let mut packet = [0; PACKET_BYTES];
    let mut feedback = [0; PACKET_BYTES + 4];
    let mut previous_sync = None;
    let mut sync_packets = 0;
    let mut expected = None;
    let mut observed = Playback {
        first_tone: None,
        last_tone: None,
        peak: 0,
        resent: false,
    };
    while !stop.load(Ordering::Relaxed) {
        while let Ok((length, _)) = control.recv_from(&mut feedback) {
            match (length, feedback[1]) {
                (20, 0xd4) => {
                    assert_eq!(
                        &feedback[..4],
                        &[if sync_packets == 0 { 0x90 } else { 0x80 }, 0xd4, 0, 7]
                    );
                    let due = u32::from_be_bytes(feedback[4..8].try_into()?);
                    let ntp = u64::from_be_bytes(feedback[8..16].try_into()?);
                    let after = u32::from_be_bytes(feedback[16..20].try_into()?);
                    assert_eq!(after.wrapping_sub(due), 11_025);
                    if let Some((last_due, last_ntp)) = previous_sync {
                        let clock_frames = ((u128::from(ntp - last_ntp) * 44_100) >> 32) as u32;
                        assert!(due.wrapping_sub(last_due).abs_diff(clock_frames) <= 1);
                    }
                    previous_sync = Some((due, ntp));
                    sync_packets += 1;
                }
                (size, 0xd6) if size == PACKET_BYTES + 4 => {
                    assert_eq!(&feedback[2..4], &feedback[6..8]);
                    observed.resent = true;
                }
                _ => bail!("unexpected control datagram in simulated receiver"),
            }
        }
        let size = match audio.recv_from(&mut packet) {
            Ok((size, _)) => size,
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        assert_eq!(size, PACKET_BYTES);
        let arrival = Instant::now();
        let seq = u16::from_be_bytes(packet[2..4].try_into()?);
        let timestamp = u32::from_be_bytes(packet[4..8].try_into()?);
        assert_eq!(packet[0], 0x80);
        if let Some((next_seq, next_timestamp)) = expected {
            assert_eq!(packet[1], 0x60);
            assert_eq!((seq, timestamp), (next_seq, next_timestamp));
        } else {
            assert_eq!(packet[1], 0xe0);
            assert_eq!(timestamp, 11_025);
            let sequence = seq.to_be_bytes();
            control.send_to(
                &[0x80, 0xd5, 0, 1, sequence[0], sequence[1], 0, 1],
                (Ipv4Addr::LOCALHOST, sender_control),
            )?;
        }
        expected = Some((seq.wrapping_add(1), timestamp.wrapping_add(352)));
        let nonce = nonce(packet[PACKET_BYTES - 8..].try_into()?);
        let decrypted = cipher
            .decrypt(
                (&nonce).into(),
                Payload {
                    msg: &packet[12..PACKET_BYTES - 8],
                    aad: &packet[4..12],
                },
            )
            .map_err(|_| anyhow!("mock receiver RTP authentication failed"))?;
        assert_eq!(decrypted.len(), PCM_BYTES);
        let peak = decrypted
            .as_chunks::<2>()
            .0
            .iter()
            .map(|sample| i16::from_be_bytes(*sample).unsigned_abs())
            .max()
            .unwrap_or(0);
        if peak > 0 {
            observed.first_tone.get_or_insert((timestamp, sync_packets));
            observed.last_tone = Some((timestamp, arrival));
            observed.peak = observed.peak.max(peak);
        }
    }
    Ok(observed)
}

fn authenticate(listener: &TcpListener, volume: Option<f64>) -> Result<Channel> {
    authenticate_within(listener, volume, Duration::from_secs(4))
}

fn authenticate_within(
    listener: &TcpListener,
    volume: Option<f64>,
    timeout: Duration,
) -> Result<Channel> {
    let mut channel = Channel::from_stream(accept_within(listener, timeout)?)?;
    let mut idle = dict([
        ("statusFlags", 4_u64.into()),
        (
            "features",
            ((1_u64 << 43) | (1_u64 << 48) | (1_u64 << 40)).into(),
        ),
    ]);
    if let Some(volume) = volume {
        idle.insert("initialVolume".into(), Value::Real(volume));
    }
    let idle = plist_body(idle)?;
    let message = channel.mock_request("GET", Some("/info"))?;
    channel.mock_reply(&message, &idle)?;
    let secret = pairing::mock_transient(&mut channel)?;
    let write = derive(&secret, "Control-Salt", "Control-Read-Encryption-Key");
    let read = derive(&secret, "Control-Salt", "Control-Write-Encryption-Key");
    channel.secure(&write, &read);
    let message = channel.mock_request("GET", Some("/info"))?;
    channel.mock_reply(&message, &idle)?;
    Ok(channel)
}

struct MockSession {
    channel: Channel,
    events: TcpStream,
    audio: UdpSocket,
    control: UdpSocket,
    sender_control: u16,
    cipher: ChaCha20Poly1305,
}

fn setup_mock(listener: TcpListener) -> Result<MockSession> {
    setup_mock_on(&listener, Duration::from_secs(4))
}

fn setup_mock_on(listener: &TcpListener, timeout: Duration) -> Result<MockSession> {
    let mut channel = authenticate_within(listener, None, timeout)?;
    let message = channel.mock_request("SETUP", None)?;
    let body = request_body(&message)?;
    assert_eq!(
        body.get("timingProtocol").and_then(Value::as_string),
        Some("NTP")
    );
    let timing_port = port(&body, "timingPort")?;
    let events = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    channel.mock_reply(
        &message,
        &plist_body(dict([(
            "eventPort",
            u64::from(events.local_addr()?.port()).into(),
        )]))?,
    )?;
    let events = accept(&events)?;
    let message = channel.mock_request("SETUP", None)?;
    let body = request_body(&message)?;
    let stream = body
        .get("streams")
        .and_then(Value::as_array)
        .and_then(|values| values.first())
        .and_then(Value::as_dictionary)
        .context("missing audio stream")?;
    assert_eq!(
        stream.get("ct").and_then(Value::as_unsigned_integer),
        Some(1)
    );
    let audio_key: &[u8; 32] = stream
        .get("shk")
        .and_then(Value::as_data)
        .context("missing audio key")?
        .try_into()?;
    let cipher = ChaCha20Poly1305::new(audio_key.into());
    let sender_control = port(stream, "controlPort")?;
    let audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    // Keep receiver-thread descheduling from silently discarding an RTP burst.
    let receive_bytes = 512 * 1024_i32;
    ensure!(
        unsafe {
            setsockopt(
                audio.as_raw_socket() as usize,
                SOL_SOCKET,
                SO_RCVBUF,
                (&raw const receive_bytes).cast(),
                size_of_val(&receive_bytes) as i32,
            )
        } == 0,
        "set mock receiver UDP buffer"
    );
    let control = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    let ports = dict([
        (
            "controlPort",
            u64::from(control.local_addr()?.port()).into(),
        ),
        ("dataPort", u64::from(audio.local_addr()?.port()).into()),
    ]);
    channel.mock_reply(
        &message,
        &plist_body(dict([(
            "streams",
            Value::Array(vec![Value::Dictionary(ports)]),
        )]))?,
    )?;
    let message = channel.mock_request("RECORD", None)?;
    channel.mock_reply(&message, &[])?;
    let message = channel.mock_request("FLUSH", None)?;
    channel.mock_reply(&message, &[])?;
    let message = channel.mock_request("POST", Some("/feedback"))?;
    channel.mock_reply(&message, &[])?;

    let timing = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    timing.set_read_timeout(Some(Duration::from_secs(3)))?;
    let mut timing_request = [0; 32];
    timing_request[..2].copy_from_slice(&[0x80, 0xd2]);
    timing_request[24] = 43;
    timing.send_to(&timing_request, (Ipv4Addr::LOCALHOST, timing_port))?;
    let mut reply = [0; 32];
    let (size, _) = timing.recv_from(&mut reply)?;
    assert_eq!(size, 32);
    assert_eq!((reply[1], reply[8]), (0xd3, 43));
    Ok(MockSession {
        channel,
        events,
        audio,
        control,
        sender_control,
        cipher,
    })
}

fn await_teardown(channel: &mut Channel) -> Result<Instant> {
    let mut message = channel.mock_receive()?;
    while matches!(message.mock_method(), "POST" | "FLUSH") {
        channel.mock_reply(&message, &[])?;
        message = channel.mock_receive()?;
    }
    ensure!(
        message.mock_method() == "TEARDOWN",
        "expected TEARDOWN from sender"
    );
    let at = Instant::now();
    channel.mock_reply(&message, &[])?;
    Ok(at)
}

fn receiver(listener: TcpListener) -> Result<(Playback, Instant)> {
    let MockSession {
        mut channel,
        events: _events,
        audio,
        control,
        sender_control,
        cipher,
    } = setup_mock(listener)?;
    let stop = AtomicBool::new(false);
    thread::scope(|scope| -> Result<_> {
        let capture = scope.spawn(|| observe_audio(audio, control, sender_control, cipher, &stop));
        let teardown = await_teardown(&mut channel);
        stop.store(true, Ordering::Relaxed);
        let playback = capture
            .join()
            .map_err(|_| anyhow!("mock RTP validation panicked"))??;
        Ok((playback, teardown?))
    })
}

pub(crate) fn mock_device(listener: &TcpListener) -> Result<Device> {
    Ok(Device {
        name: "Loopback receiver".into(),
        id: "test".into(),
        address: listener.local_addr()?,
        model: "AudioAccessoryTest".into(),
        flags: 4,
        features: 1 << 43,
        access: None,
        password: false,
    })
}

pub(crate) fn serve_cast(
    listener: TcpListener,
    sockets: mpsc::Sender<(TcpStream, UdpSocket)>,
) -> Result<()> {
    serve_cast_on(&listener, sockets)
}

pub(crate) fn serve_cast_on(
    listener: &TcpListener,
    sockets: mpsc::Sender<(TcpStream, UdpSocket)>,
) -> Result<()> {
    let mut session = setup_mock_on(listener, Duration::from_secs(12))?;
    sockets.send((session.events.try_clone()?, session.audio.try_clone()?))?;
    await_teardown(&mut session.channel).map(|_| ())
}

#[test]
fn dropout_metrics_separate_capture_schedule_resends_and_disconnect() -> Result<()> {
    use crate::diagnostics::{Detail, Selection, read_records, summarize, utc_ms};

    let root =
        std::env::temp_dir().join(format!("homepod-dropout-loopback-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root)?;
    let trace = Trace::start(root.clone(), uuid::Uuid::new_v4())?;
    let session_trace = trace.attempt(Mode::Manual);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let device = mock_device(&listener)?;
    let server = thread::spawn(move || -> Result<()> {
        let mut session = setup_mock(listener)?;
        session
            .audio
            .set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut packet = [0; PACKET_BYTES];
        session.audio.recv(&mut packet)?;
        let sequence = u16::from_be_bytes([packet[2], packet[3]]);
        for request in [sequence, sequence.wrapping_sub(2_000)] {
            let [high, low] = request.to_be_bytes();
            session.control.send_to(
                &[0x80, 0xd5, 0, 1, high, low, 0, 1],
                (Ipv4Addr::LOCALHOST, session.sender_control),
            )?;
        }
        session
            .control
            .set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut reply = [0; PACKET_BYTES + 4];
        loop {
            let size = session.control.recv(&mut reply)?;
            if size == PACKET_BYTES + 4 {
                assert_eq!(&reply[..4], &[0x80, 0xd6, packet[2], packet[3]]);
                break;
            }
        }
        let events = session.events.try_clone()?;
        thread::scope(|scope| -> Result<()> {
            scope.spawn(move || {
                thread::sleep(Duration::from_secs(6));
                events.shutdown(std::net::Shutdown::Both)
            });
            await_teardown(&mut session.channel)?;
            Ok(())
        })
    });

    let log = Log::for_path(root.join("transport.log"));
    let config = Config {
        buffer_mode: BufferMode::Manual,
        ..Config::default()
    };
    let stop = AtomicBool::new(false);
    let (capture, feed) = Capture::synthetic_silence();
    let (ready, started) = mpsc::sync_channel(1);
    let (outcome, marked_at) = thread::scope(|scope| -> Result<_> {
        let (watch_stop, watch_trace) = (&stop, &trace);
        let worker = scope.spawn(move || -> Result<u64> {
            started.recv_timeout(Duration::from_secs(5))?;
            let start = Instant::now();
            let mut last_frames = 0;
            let mut marked_at = None;
            while !watch_stop.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(12) {
                let elapsed = start.elapsed();
                let frames = (elapsed.as_micros() * u128::from(RATE) / 1_000_000) as usize;
                if elapsed < Duration::from_millis(4_900) || elapsed >= Duration::from_secs(6) {
                    feed(frames - last_frames);
                }
                last_frames = frames;
                if elapsed >= Duration::from_millis(5_500) && marked_at.is_none() {
                    let time = utc_ms();
                    watch_trace
                        .mark(time)?
                        .recv_timeout(Duration::from_secs(2))??;
                    marked_at = Some(time);
                }
                thread::sleep(Duration::from_millis(4));
            }
            watch_stop.store(true, Ordering::Relaxed);
            marked_at.context("test mark was not recorded")
        });
        let outcome = run_session(
            &device,
            &config,
            None,
            Source::Loopback,
            Runtime {
                stop: &stop,
                log: &log,
                trace: &session_trace,
            },
            Some(&capture),
            |event| {
                if matches!(event, StreamEvent::Ready(_)) {
                    ready.send(()).unwrap();
                    // The manual sender skips unserviceable deadlines after a long local stall.
                    thread::sleep(Duration::from_millis(640));
                }
            },
        );
        stop.store(true, Ordering::Relaxed);
        Ok((outcome, worker.join().unwrap()?))
    })?;
    assert!(outcome.is_err());
    server.join().unwrap()?;
    let _ = trace.flush();
    let (records, malformed) = read_records(&root)?;
    assert_eq!(malformed, 0);
    assert!(records.iter().any(|record| matches!(
        record.detail,
        Detail::Event {
            phase: Phase::TransportDisconnected,
            ..
        }
    )));
    assert!(
        records
            .iter()
            .any(|record| matches!(record.detail, Detail::Mark) && record.at_ms == marked_at)
    );
    let windows: Vec<_> = records
        .iter()
        .filter_map(|record| match &record.detail {
            Detail::Window { window } => Some(window),
            _ => None,
        })
        .collect();
    let scheduler = windows
        .iter()
        .find(|window| window.skipped_packets != 0)
        .context("scheduler stall missing")?;
    assert!(scheduler.schedule_max_us > 100_000);
    assert!(scheduler.silent_capture_packets > 50);
    assert_eq!(scheduler.resend_requested_packets, 2);
    assert_eq!(scheduler.resend_sent, 1);
    assert_eq!(scheduler.resend_unavailable, 1);
    assert!(scheduler.rtt_min_us.is_none());
    let capture_gap = windows
        .iter()
        .find(|window| window.padding_packets > 30)
        .context("capture gap missing")?;
    assert_eq!(capture_gap.skipped_packets, 0);
    assert!(
        capture_gap
            .first_padding_ms
            .is_some_and(|at| at.abs_diff(marked_at) < 1_200)
    );
    assert_eq!(capture_gap.resend_requested_packets, 0);
    let report = summarize(&root, Selection::LatestMark)?;
    assert!(report.contains("传输中断") && report.contains(&format!("Unix {marked_at} ms")));
    println!(
        "schedule_max_us={}, skipped={}, silent={}, resend_requests={}, resend_sent={}, resend_unavailable={}, capture_gap_padding={}, missing_RTT={}, artifacts={}",
        scheduler.schedule_max_us,
        scheduler.skipped_packets,
        scheduler.silent_capture_packets,
        scheduler.resend_requested_packets,
        scheduler.resend_sent,
        scheduler.resend_unavailable,
        capture_gap.padding_packets,
        scheduler.rtt_min_us.is_none(),
        root.display()
    );
    Ok(())
}

#[test]
#[ignore = "measures two 65-second isolated Windows loopback runs"]
fn dropout_diagnostics_continuous_overhead() -> Result<()> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    fn cpu_time() -> Result<Duration> {
        let mut create = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        ensure!(
            unsafe {
                GetProcessTimes(
                    GetCurrentProcess(),
                    &mut create,
                    &mut exit,
                    &mut kernel,
                    &mut user,
                )
            } != 0,
            "read process CPU time"
        );
        let ticks =
            |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
        Ok(Duration::from_nanos((ticks(kernel) + ticks(user)) * 100))
    }

    for enabled in [false, true] {
        let root =
            std::env::temp_dir().join(format!("homepod-dropout-overhead-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root)?;
        let trace = if enabled {
            Trace::start(root.clone(), uuid::Uuid::new_v4())?
        } else {
            Trace::default()
        };
        let trace = trace.attempt(Mode::Manual);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let device = mock_device(&listener)?;
        let receiver = thread::spawn(move || receiver(listener));
        let config = Config {
            buffer_mode: BufferMode::Manual,
            ..Config::default()
        };
        let (capture, feed) = Capture::synthetic_silence();
        let stop = AtomicBool::new(false);
        let log = Log::for_path(root.join("transport.log"));
        let wall = Instant::now();
        let cpu = cpu_time()?;
        let outcome = thread::scope(|scope| -> Result<_> {
            let stopped = &stop;
            let (ready, started) = mpsc::sync_channel(1);
            scope.spawn(move || {
                if started.recv_timeout(Duration::from_secs(10)).is_ok() {
                    let start = Instant::now();
                    let mut previous = 0;
                    while start.elapsed() < Duration::from_secs(65)
                        && !stopped.load(Ordering::Relaxed)
                    {
                        let frames =
                            (start.elapsed().as_micros() * u128::from(RATE) / 1_000_000) as usize;
                        feed(frames - previous);
                        previous = frames;
                        thread::sleep(Duration::from_millis(8));
                    }
                }
                stopped.store(true, Ordering::Relaxed);
            });
            let result = run_session(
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
                |event| {
                    if matches!(event, StreamEvent::Ready(_)) {
                        ready.send(()).unwrap();
                    }
                },
            );
            stop.store(true, Ordering::Relaxed);
            result
        });
        let _ = trace.flush();
        receiver.join().unwrap()?;
        let outcome = outcome?;
        let cpu = cpu_time()? - cpu;
        let wall = wall.elapsed();
        let bytes =
            std::fs::metadata(root.join(diagnostics::DATA_FILE)).map_or(0, |file| file.len());
        assert!(outcome.sent > 7_900 && outcome.missed == 0);
        println!(
            "diagnostics={enabled} wall_s={:.3} process_cpu_s={:.3} one_core_percent={:.3} sent={} missed={} fragment_bytes={bytes} artifacts={}",
            wall.as_secs_f64(),
            cpu.as_secs_f64(),
            cpu.as_secs_f64() / wall.as_secs_f64() * 100.0,
            outcome.sent,
            outcome.missed,
            root.display()
        );
    }
    Ok(())
}

#[test]
#[ignore = "exercises the full 120-second automatic buffer history on Windows"]
fn automatic_buffer_grows_on_stall_and_recovers_in_live_session() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let device = mock_device(&listener)?;
    let receiver = thread::spawn(move || receiver(listener));
    let log_path = std::env::temp_dir().join(format!("homepod-auto-{}.log", uuid::Uuid::new_v4()));
    let log = Log::for_path(log_path.clone());
    let stop = AtomicBool::new(false);
    let mut initial_calm = None;
    let mut peak = 0;
    let mut recovered = None;
    let run = thread::scope(|scope| {
        let watchdog = scope.spawn(|| {
            // Allow the full history to expire followed by the real-time shrink glide.
            thread::park_timeout(Duration::from_secs(185));
            stop.store(true, Ordering::Relaxed);
        });
        let run = run(
            &device,
            &Config::default(),
            None,
            Source::Loopback,
            Runtime {
                stop: &stop,
                log: &log,
                trace: &Trace::default(),
            },
            |event| {
                match event {
                    StreamEvent::Ready(_) => (),
                    StreamEvent::Buffer(ms) if ms < 60 && initial_calm.is_none() => {
                        initial_calm = Some(ms);
                        // Inject sender scheduling jitter once, after the initial glide has started.
                        thread::sleep(Duration::from_millis(115));
                    }
                    StreamEvent::Buffer(ms) if initial_calm.is_some() && ms >= 85 => {
                        peak = peak.max(ms);
                    }
                    StreamEvent::Buffer(ms) if peak != 0 && ms <= 45 => {
                        recovered = Some(ms);
                        stop.store(true, Ordering::Relaxed);
                    }
                    _ => (),
                }
            },
        );
        watchdog.thread().unpark();
        run
    });
    let (playback, _) = receiver.join().expect("mock receiver panicked")?;
    let stats = run?;
    ensure!(
        playback.resent && stats.resent > 0,
        "receiver got no retransmission"
    );
    ensure!(stats.missed == 0, "growth caused an RTP timestamp skip");
    println!(
        "initial={initial_calm:?}, peak={peak}, recovered={recovered:?}, {stats:?}; log={}",
        log_path.display()
    );
    ensure!(
        recovered.is_some(),
        "automatic buffer did not grow and recover"
    );
    Ok(())
}

#[test]
fn encrypted_single_receiver_session_streams_and_tears_down() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let device = mock_device(&listener)?;
    let server = thread::spawn(move || receiver(listener));
    let log_path = std::env::temp_dir().join(format!(
        "homepod-cast-rust-test-{}.log",
        uuid::Uuid::new_v4()
    ));
    let log = Log::for_path(log_path.clone());
    let run = run(
        &device,
        &Config::default(),
        None,
        Source::QuietTone,
        Runtime {
            stop: &AtomicBool::new(false),
            log: &log,
            trace: &Trace::default(),
        },
        |_| {},
    );
    let received = server
        .join()
        .map_err(|_| anyhow!("mock AirPlay receiver panicked"))?;
    if run.is_ok() && received.is_ok() {
        let _ = std::fs::remove_file(&log_path);
    }
    let run = run.with_context(|| format!("mock receiver result: {received:?}"))?;
    let (playback, teardown) = received?;
    let (first, syncs) = playback
        .first_tone
        .context("mock receiver received no nonzero packets")?;
    let (last, last_arrival) = playback
        .last_tone
        .context("mock receiver received no end of tone")?;
    let drain = teardown.duration_since(last_arrival);
    eprintln!(
        "loopback trace: first RTP={first}, last RTP={last}, earlier syncs={syncs}, peak={}, drain={} ms, sent={}, nonzero={}",
        playback.peak,
        drain.as_millis(),
        run.sent,
        run.nonzero
    );
    assert!(
        first >= 11_025 + 44_100 && syncs >= 2,
        "tone started at RTP {first} after {syncs} sync packet(s)"
    );
    assert!((64_000..=67_000).contains(&(last - first)));
    assert!((1_000..=1_040).contains(&playback.peak));
    assert!(drain >= Duration::from_millis(950));
    assert!(playback.resent);
    assert!(run.nonzero > 100 && run.resent >= 1 && run.timing >= 1);
    Ok(())
}

#[test]
fn muted_receiver_closes_before_setup() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let device = mock_device(&listener)?;
    let server = thread::spawn(move || -> Result<()> {
        let mut channel = authenticate(&listener, Some(-144.0))?;
        let error = match channel.mock_receive() {
            Ok(message) => bail!(
                "muted receiver unexpectedly received {}",
                message.mock_method()
            ),
            Err(error) => error,
        };
        ensure!(
            error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == ErrorKind::UnexpectedEof),
            "unexpected mute test receiver error: {error:#}"
        );
        Ok(())
    });
    let log_path = std::env::temp_dir().join(format!(
        "homepod-cast-rust-test-{}.log",
        uuid::Uuid::new_v4()
    ));
    let result = run(
        &device,
        &Config::default(),
        None,
        Source::QuietTone,
        Runtime {
            stop: &AtomicBool::new(false),
            log: &Log::for_path(log_path.clone()),
            trace: &Trace::default(),
        },
        |_| panic!("muted receiver should not accept a stream"),
    );
    server
        .join()
        .map_err(|_| anyhow!("mock AirPlay receiver panicked"))??;
    let error = result.expect_err("muted receiver should be skipped");
    assert!(error.to_string().contains("reports AirPlay mute"));
    std::fs::remove_file(log_path)?;
    Ok(())
}
