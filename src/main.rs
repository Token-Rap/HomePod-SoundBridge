#![cfg_attr(not(test), windows_subsystem = "windows")]

mod adaptive;
mod buffered_stream;
mod capture;
mod channel;
mod control;
mod diagnostics;
mod discovery;
mod locale;
mod pairing;
mod ptp;
mod realtime;
mod state;
mod stream;
mod tray;
mod update;
mod window;

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use windows_sys::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle,
    STD_INPUT_HANDLE, SetConsoleCtrlHandler, SetConsoleMode,
};
use zeroize::Zeroizing;

use crate::channel::Channel;
use crate::discovery::Device;
use crate::state::State;
use crate::stream::Source;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
const SCAN_TIME: Duration = Duration::from_secs(3);

const HELP: &str = "SoundBridge\n\
  (no arguments)                  Open the main window\n\
  tray                            Start in the notification area without a window\n\
  ctl --help                     Control an already-running SoundBridge tray instance\n\
  check-update                   Check GitHub Releases for a newer SoundBridge version\n\
  discover                       Print discovered AirPlay receivers\n\
  inspect <receiver>             Read receiver status without opening audio\n\
  capture-check                  Check WASAPI loopback for three seconds\n\
  pair <receiver>                Pair using a receiver-issued AirPlay PIN\n\
  stream <receiver>              Send system audio until Ctrl+C\n\
  diagnose                       Summarize the latest local dropout mark\n\
  diagnose --last <minutes>      Summarize retained data in the last N minutes\n\
  diagnose --from-ms <unix-ms> --to-ms <unix-ms>\n\
                                 Summarize a selected UTC interval\n\
  quiet-test <receiver> --idle-confirmed\n\
                                Send a short quiet tone after confirming receiver is idle\n\
  --data-dir <path>              Optional leading argument for isolated local state\n\
  --help                         Show this help\n\
Select receivers by exact display name or AirPlay device ID.";

fn main() {
    let mut arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let command = if arguments.first().is_some_and(|arg| arg == "--data-dir") {
        arguments.get(2)
    } else {
        arguments.first()
    };
    let gui = command.is_none_or(|arg| arg == "tray");
    if !gui {
        // A GUI-subsystem EXE inherits redirected standard handles or joins the parent's console.
        unsafe {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
    if let Err(error) = entry(&mut arguments) {
        let message = format!("{error:#}");
        if gui {
            tray::show_error(&message);
        } else {
            eprintln!("{message}");
        }
        std::process::exit(1);
    }
}

fn entry(arguments: &mut Vec<std::ffi::OsString>) -> Result<()> {
    let mut data_dir = None;
    if arguments.first().is_some_and(|arg| arg == "--data-dir") {
        ensure!(arguments.len() >= 2, "--data-dir requires a path");
        data_dir = Some(PathBuf::from(arguments.remove(1)));
        arguments.remove(0);
    }
    let args = arguments
        .iter()
        .map(|arg| arg.to_str().context("command arguments must be Unicode"))
        .collect::<Result<Vec<_>>>()?;
    if args.first() == Some(&"ctl") {
        if matches!(&args[1..], ["--help" | "-h" | "help"]) {
            println!("{}", control::HELP);
            return Ok(());
        }
        let request = control::Request::parse(&args[1..])?;
        let root = data_dir.map_or_else(State::default_root, Ok)?;
        println!("{}", control::invoke(&root, request)?);
        return Ok(());
    }
    if args.first() == Some(&"diagnose") {
        use diagnostics::Selection;
        let selection = match args.as_slice() {
            ["diagnose"] => Selection::LatestMark,
            ["diagnose", "--last", minutes] => {
                let minutes: u64 = minutes.parse().context("invalid duration in minutes")?;
                ensure!(minutes > 0, "duration must be positive");
                let to_ms = diagnostics::utc_ms();
                let from_ms = to_ms.saturating_sub(minutes.saturating_mul(60_000));
                Selection::Range { from_ms, to_ms }
            }
            ["diagnose", "--from-ms", from, "--to-ms", to] => {
                let from_ms = from
                    .parse()
                    .context("invalid start time in Unix milliseconds")?;
                let to_ms = to
                    .parse()
                    .context("invalid end time in Unix milliseconds")?;
                ensure!(from_ms < to_ms, "the end must follow the start");
                Selection::Range { from_ms, to_ms }
            }
            _ => bail!("Invalid diagnose arguments. Use --help."),
        };
        let root = data_dir.map_or_else(State::default_root, Ok)?;
        print!("{}", diagnostics::summarize(&root, selection)?);
        return Ok(());
    }
    match args.as_slice() {
        ["--help" | "-h" | "help"] => {
            println!("{HELP}");
            return Ok(());
        }
        ["--version"] => {
            println!("SoundBridge {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        ["check-update"] => {
            let current = update::SemVer::current();
            match update::fetch_latest_release(&current)? {
                update::CheckOutcome::UpdateAvailable(release) => {
                    println!("Update available: {} (current v{})", release.tag, current);
                    println!("Release page: {}", release.html_url);
                    if release.assets.is_some() {
                        println!("Verified Windows x64 ZIP and SHA-256 checksum assets available.");
                    }
                }
                update::CheckOutcome::UpToDate { latest, .. } => match latest {
                    Some(version) => {
                        println!("SoundBridge v{current} is up to date (latest v{version}).");
                    }
                    None => {
                        println!("SoundBridge v{current} is up to date.");
                    }
                },
            }
            return Ok(());
        }
        ["discover"] => {
            let devices = discovery::scan(SCAN_TIME)?;
            for device in &devices {
                println!(
                    "{} | {} | {} | {}",
                    device.name, device.id, device.model, device.address
                );
            }
            println!("{} AirPlay receiver(s)", devices.len());
            return Ok(());
        }
        ["inspect", target] => {
            let device = find_device(target)?;
            let mut channel = Channel::connect(device.address)?;
            let info = stream::receiver_info(&mut channel)?;
            println!("{} | {}", device.name, device.model);
            for label in ["statusFlags", "sourceVersion", "osVersion"] {
                if let Some(value) = info.get(label) {
                    println!("{label} {value:?}");
                }
            }
            match stream::receiver_volume_db(&info) {
                Some(db) => println!(
                    "initialVolume {db:.1} dB{}",
                    if db <= -144.0 { " (AirPlay mute)" } else { "" }
                ),
                None => println!("initialVolume unavailable"),
            }
            match stream::require_idle(&info) {
                Ok(()) => println!("Receiver does not report an active AirPlay session"),
                Err(error) => println!("Playback gate: {error}"),
            }
            return Ok(());
        }
        []
        | ["tray" | "capture-check"]
        | ["pair" | "stream", _]
        | ["quiet-test", _, "--idle-confirmed"] => (),
        ["quiet-test", _] => {
            bail!("Confirm that the receiver is idle before adding --idle-confirmed")
        }
        _ => bail!("Unknown command or arguments. Use --help."),
    }

    let mode = args.first().copied().unwrap_or("tray");
    if mode != "tray" {
        // The console handler communicates cancellation using a single atomic flag.
        if unsafe { SetConsoleCtrlHandler(Some(console_event), 1) } == 0 {
            return Err(io::Error::last_os_error()).context("set Ctrl+C handler");
        }
    }
    let root = data_dir.map_or_else(State::default_root, Ok)?;
    let state = match State::start(root.clone(), mode) {
        Ok(state) => state,
        Err(error)
            if args.is_empty()
                && error.downcast_ref::<io::Error>().is_some_and(|error| {
                    error.raw_os_error() == Some(32) // ERROR_SHARING_VIOLATION
                })
                && window::show_existing(&root) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    state.log.install_panic_hook();
    let result = run_command(&state, &args);
    let cleanup_complete = !result
        .as_ref()
        .is_err_and(|error| error.is::<tray::TeardownIncomplete>());
    let cleanup = state.finish_with_cleanup(&result, cleanup_complete);
    match (result, cleanup) {
        (Err(error), Err(cleanup)) => Err(error.context(format!(
            "exit diagnostics or marker cleanup failed: {cleanup:#}"
        ))),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), cleanup) => {
            if let Err(error) = cleanup {
                let _ = writeln!(
                    io::stderr(),
                    "exit diagnostics or marker cleanup failed: {error:#}"
                );
                std::process::exit(1);
            }
            Ok(())
        }
    }
}

fn capture_check(log: &state::Log) -> Result<()> {
    let capture = capture::Capture::start(log)?;
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until && !INTERRUPTED.load(Ordering::Relaxed) {
        capture.check()?;
        std::thread::sleep(Duration::from_millis(50));
    }
    let (frames, nonzero, dropped, discontinuities) = capture.counters();
    let message = format!(
        "WASAPI loopback opened: frames={frames}, nonzero={nonzero}, debug queue drops={dropped}, discontinuities={discontinuities}"
    );
    println!("{message}");
    log.write(message);
    Ok(())
}

fn run_command(state: &State, args: &[&str]) -> Result<()> {
    let config = state.load_config()?;
    match args {
        ["capture-check"] => capture_check(&state.log),
        [] | ["tray"] => tray::run(state, config, args.is_empty()),
        ["pair", target] => {
            ensure!(
                io::stdin().is_terminal(),
                "AirPlay PIN entry requires an interactive terminal"
            );
            let device = find_device(target)?;
            let mut channel = Channel::connect(device.address)?;
            stream::require_idle(&stream::receiver_info(&mut channel)?)?;
            let credentials = pairing::pair_pin(&mut channel, read_pin)?;
            state::save_credentials(&state.root, &device.id, &credentials)?;
            state
                .log
                .write(format!("AirPlay PIN pairing saved for {}", device.name));
            println!("AirPlay pairing saved for {}", device.name);
            Ok(())
        }
        ["stream", target] | ["quiet-test", target, "--idle-confirmed"] => {
            let device = find_device(target)?;
            let source = if args[0] == "stream" {
                Source::Loopback
            } else {
                Source::QuietTone
            };
            if matches!(source, Source::QuietTone) {
                ensure!(
                    device.model.starts_with("AudioAccessory"),
                    "quiet-test requires a single HomePod"
                );
            }
            let credentials = state::load_credentials(&state.root, &device.id)?;
            let trace = state.trace.attempt(source.diagnostic_mode(&config));
            trace.event(diagnostics::Phase::Connecting, None);
            let counters = stream::run(
                &device,
                &config,
                credentials.as_ref(),
                source,
                stream::Runtime {
                    stop: &INTERRUPTED,
                    log: &state.log,
                    trace: &trace,
                },
                |event| {
                    if let stream::StreamEvent::Ready(_) = event {
                        println!("AirPlay control session accepted by {}", device.name);
                    }
                },
            )?;
            let unit = match config.stream_mode {
                state::StreamMode::Buffered => "TCP buffered frames",
                state::StreamMode::Realtime => "UDP packets",
            };
            println!(
                "Transport: {} {unit} sent, {} with nonzero audio, {} timing exchanges",
                counters.sent, counters.nonzero, counters.timing
            );
            if matches!(source, Source::QuietTone) {
                ensure!(
                    counters.nonzero != 0,
                    "quiet-test did not send tone packets"
                );
                println!("Confirm audible playback in the room separately.");
            }
            Ok(())
        }
        _ => unreachable!("arguments validated before starting state"),
    }
}

pub fn find_device(target: &str) -> Result<Device> {
    select_device(discovery::scan(SCAN_TIME)?, target)
}

fn select_device(devices: impl IntoIterator<Item = Device>, target: &str) -> Result<Device> {
    let mut matches = devices
        .into_iter()
        .filter(|device| device.id.eq_ignore_ascii_case(target) || device.name == target);
    let receiver = matches
        .next()
        .with_context(|| format!("AirPlay receiver {target:?} not found"))?;
    ensure!(
        matches.next().is_none(),
        "multiple receivers match {target:?}; use the device ID"
    );
    Ok(receiver)
}

unsafe extern "system" fn console_event(event: u32) -> i32 {
    // Windows sends CTRL_C_EVENT and CTRL_BREAK_EVENT as 0 and 1 respectively.
    if matches!(event, 0 | 1) {
        INTERRUPTED.store(true, Ordering::Relaxed);
        1
    } else {
        0
    }
}

fn read_pin() -> Result<Zeroizing<String>> {
    struct Echo(windows_sys::Win32::Foundation::HANDLE, u32);
    impl Drop for Echo {
        fn drop(&mut self) {
            unsafe {
                SetConsoleMode(self.0, self.1);
            }
        }
    }

    let mut mode = 0;
    // The interactive console mode is restored even if reading the PIN fails.
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if unsafe { GetConsoleMode(handle, &mut mode) } == 0
        || unsafe { SetConsoleMode(handle, mode & !ENABLE_ECHO_INPUT) } == 0
    {
        return Err(io::Error::last_os_error()).context("disable PIN echo");
    }
    let _echo = Echo(handle, mode);
    print!("AirPlay PIN from receiver: ");
    io::stdout().flush()?;
    let mut pin = Zeroizing::new(String::new());
    io::stdin().read_line(&mut pin)?;
    println!();
    let length = pin.trim_end().len();
    pin.truncate(length);
    Ok(pin)
}
