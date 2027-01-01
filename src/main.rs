#![cfg_attr(not(test), windows_subsystem = "windows")]

mod adaptive;
mod capture;
mod channel;
mod discovery;
mod locale;
mod pairing;
mod state;
mod stream;
mod tray;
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
use crate::locale::Locale;
use crate::state::{Config, State};
use crate::stream::Source;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
const SCAN_TIME: Duration = Duration::from_secs(3);

const HELP: &str = "HomePod Cast Rust\n\
  (no arguments)                  Open the main window\n\
  tray                            Start in the notification area without a window\n\
  discover                       Print discovered AirPlay receivers\n\
  inspect <receiver>             Read receiver status without opening audio\n\
  capture-check                  Check WASAPI loopback for three seconds\n\
  pair <receiver>                Pair using a receiver-issued AirPlay PIN\n\
  stream <receiver>              Send system audio until Ctrl+C\n\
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
    let mut locale = None;
    if let Err(error) = entry(&mut arguments, &mut locale) {
        let message = format!("{error:#}");
        if gui {
            tray::show_error(locale.unwrap_or_else(Locale::system), &message);
        } else {
            eprintln!("{message}");
        }
        std::process::exit(1);
    }
}

fn entry(arguments: &mut Vec<std::ffi::OsString>, locale: &mut Option<Locale>) -> Result<()> {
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
    match args.as_slice() {
        ["--help" | "-h" | "help"] => {
            println!("{HELP}");
            return Ok(());
        }
        ["--version"] => {
            println!("HomePod Cast Rust {}", env!("CARGO_PKG_VERSION"));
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
    let result = state
        .load_config()
        .and_then(|config| match args.as_slice() {
            [] | ["tray"] => tray::run(
                &state,
                config,
                args.is_empty(),
                locale.insert(Locale::default()),
            ),
            _ => run_command(&state, &args, config),
        });
    state.finish(&result);
    result
}

fn run_command(state: &State, args: &[&str], config: Config) -> Result<()> {
    match args {
        ["capture-check"] => {
            let capture = capture::Capture::start(&state.log)?;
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
            state.log.write(message);
            Ok(())
        }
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
            let counters = stream::run(
                &device,
                &config,
                credentials.as_ref(),
                source,
                &INTERRUPTED,
                &state.log,
                |event| {
                    if let stream::StreamEvent::Ready(_) = event {
                        println!("AirPlay control session accepted by {}", device.name);
                    }
                },
            )?;
            println!(
                "Transport: {} UDP packets sent, {} with nonzero audio, {} timing replies",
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

fn select_device(devices: Vec<Device>, target: &str) -> Result<Device> {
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
