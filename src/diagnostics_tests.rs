use super::*;
use crate::state::State;

fn event(trace: &Trace, at: u64, phase: Phase) -> Record {
    trace.at(
        at,
        Detail::Event {
            phase,
            retry_ms: None,
        },
    )
}

#[test]
fn quiet_day_stays_in_memory_and_triggers_keep_bounded_context() -> Result<()> {
    let root = std::env::temp_dir().join(format!("homepod-diag-ring-{}", Uuid::new_v4()));
    fs::create_dir_all(&root)?;
    let start = Instant::now();
    let trace = Trace::default();
    let mut collector = Collector::new(root.clone(), FILE_LIMIT);
    let started_ms = 1_700_000_000_000_u64;
    let day = 24 * 60 * 60;
    for second in (0..day).step_by(5) {
        let at = started_ms + second * 1_000;
        let window = Window {
            start_ms: at.saturating_sub(5_000),
            silent_capture_packets: 600,
            capture_frames: 220_500,
            ..Window::default()
        };
        let record = trace.at(
            at,
            Detail::Window {
                window: Box::new(window),
            },
        );
        collector.record(start + Duration::from_secs(second), record, 0)?;
    }
    assert!(collector.ring.len() <= 7);
    assert!(!root.join(DATA_FILE).exists());

    let trigger = start + Duration::from_secs(day);
    let mark_ms = started_ms + day * 1_000;
    collector.record(trigger, trace.at(mark_ms, Detail::Mark), 0)?;
    let (before, _) = read_records(&root)?;
    assert_eq!(before.len(), 7);
    assert_eq!(before.first().unwrap().at_ms, mark_ms - 30_000);
    assert_eq!(before.last().unwrap().at_ms, mark_ms);
    assert!(
        collector
            .record(trigger, trace.at(mark_ms, Detail::Mark), 0)
            .is_err(),
        "duplicate clicks must be throttled"
    );
    collector.record(
        trigger + CONTEXT,
        event(&trace, mark_ms + 30_000, Phase::Completed),
        0,
    )?;
    collector.record(
        trigger + CONTEXT + Duration::from_secs(1),
        event(&trace, mark_ms + 31_000, Phase::Started),
        0,
    )?;
    assert_eq!(read_records(&root)?.0.len(), 8);
    let summary = summarize(&root, Selection::LatestMark)?;
    assert!(summary.contains(&format!("Unix {mark_ms} ms")));
    assert!(summary.contains("用户断音标记") && summary.contains("发送完成"));

    collector.record(
        trigger + Duration::from_secs(32),
        event(&trace, mark_ms + 32_000, Phase::TransportDisconnected),
        0,
    )?;
    let once = read_records(&root)?.0;
    assert_eq!(
        once.iter()
            .filter(|record| record.automatic_trigger)
            .count(),
        1
    );
    assert_eq!(
        once.iter()
            .filter(|record| record.at_ms == mark_ms + 30_000)
            .count(),
        1
    );
    collector.record(
        trigger + Duration::from_secs(100),
        event(&trace, mark_ms + 100_000, Phase::TransportDisconnected),
        0,
    )?;
    assert_eq!(read_records(&root)?.0.len(), once.len());
    collector.record(
        trigger + Duration::from_secs(152),
        event(&trace, mark_ms + 152_000, Phase::TransportDisconnected),
        0,
    )?;
    assert_eq!(
        read_records(&root)?
            .0
            .iter()
            .filter(|record| record.automatic_trigger)
            .count(),
        2
    );
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn rotation_keeps_two_files_and_reads_after_a_torn_record() -> Result<()> {
    let root = std::env::temp_dir().join(format!("homepod-diag-rotate-{}", Uuid::new_v4()));
    fs::create_dir_all(&root)?;
    let trace = Trace::default();
    for index in 0..40 {
        let record = trace.at(index, Detail::Mark);
        append(&root, 1_024, std::iter::once(&record), false)?;
    }
    let paths = fs::read_dir(&root)?.collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(paths.len(), 2);
    for file in paths {
        assert!(file.metadata()?.len() <= 1_024);
    }
    let records = read_records(&root)?.0;
    assert!(records.first().unwrap().at_ms > 0);
    assert_eq!(records.last().unwrap().at_ms, 39);
    OpenOptions::new()
        .append(true)
        .open(root.join(DATA_FILE))?
        .write_all(b"{\"version\":")?;
    append(
        &root,
        FILE_LIMIT,
        std::iter::once(&trace.at(40, Detail::Mark)),
        false,
    )?;
    let (records, malformed) = read_records(&root)?;
    assert_eq!(malformed, 1);
    assert_eq!(records.last().unwrap().at_ms, 40);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn marked_fragment_survives_forced_process_exit() -> Result<()> {
    const CHILD_ROOT: &str = "SOUNDBRIDGE_DIAG_CRASH_TEST_ROOT";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let state = State::start(root.into(), "diagnostic-crash-test")?;
        let time = utc_ms();
        state
            .trace
            .mark(time)?
            .recv_timeout(Duration::from_secs(2))??;
        fs::write(state.root.join("child-ready"), time.to_string())?;
        thread::park_timeout(Duration::from_secs(30));
        anyhow::bail!("parent did not stop the fixture");
    }
    let root = std::env::temp_dir().join(format!("homepod-diag-crash-{}", Uuid::new_v4()));
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "diagnostics::tests::marked_fragment_survives_forced_process_exit",
        ])
        .env(CHILD_ROOT, &root)
        .stdout(std::process::Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(8);
    while !root.join("child-ready").exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    assert!(!child.wait()?.success());
    anyhow::ensure!(
        root.join("child-ready").is_file(),
        "child did not confirm durable write"
    );
    let old = read_records(&root)?.0;
    assert!(
        old.iter()
            .any(|record| matches!(record.detail, Detail::Mark))
    );
    assert!(root.join("running.txt").is_file());
    let state = State::start(root.clone(), "diagnostic-crash-test-recovery")?;
    state
        .trace
        .mark(utc_ms())?
        .recv_timeout(Duration::from_secs(2))??;
    state.finish(&Ok(()))?;
    let summary = summarize(&root, Selection::LatestMark)?;
    assert!(summary.contains("检测到上次运行未确认清理"));
    assert!(summary.contains("正常退出"));
    assert!(!root.join("running.txt").exists());
    drop(state);
    fs::remove_dir_all(root)?;
    Ok(())
}
