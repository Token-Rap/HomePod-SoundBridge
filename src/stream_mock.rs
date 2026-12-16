use super::*;
use chacha20poly1305::aead::{Aead, Payload};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use windows_sys::Win32::Networking::WinSock::{SO_RCVBUF, SOL_SOCKET, setsockopt};

fn accept(listener: &TcpListener) -> Result<TcpStream> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + Duration::from_secs(4);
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
    let mut channel = Channel::from_stream(accept(listener)?)?;
    let mut idle = dict([("statusFlags", 4_u64.into())]);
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
    _events: TcpStream,
    audio: UdpSocket,
    control: UdpSocket,
    sender_control: u16,
    cipher: ChaCha20Poly1305,
}

fn setup_mock(
    listener: TcpListener,
    event_handle: Option<mpsc::Sender<TcpStream>>,
) -> Result<MockSession> {
    let mut channel = authenticate(&listener, None)?;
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
    let _events = accept(&events)?;
    if let Some(sender) = event_handle {
        sender.send(_events.try_clone()?)?;
    }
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
        _events,
        audio,
        control,
        sender_control,
        cipher,
    })
}

fn await_teardown(channel: &mut Channel) -> Result<Instant> {
    let mut message = channel.mock_receive()?;
    while message.mock_method() == "POST" {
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
        _events,
        audio,
        control,
        sender_control,
        cipher,
    } = setup_mock(listener, None)?;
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

pub(crate) fn serve_cast(listener: TcpListener, events: mpsc::Sender<TcpStream>) -> Result<()> {
    let mut session = setup_mock(listener, Some(events))?;
    await_teardown(&mut session.channel).map(|_| ())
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
            &stop,
            &log,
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
        &AtomicBool::new(false),
        &log,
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
        &AtomicBool::new(false),
        &Log::for_path(log_path.clone()),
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
