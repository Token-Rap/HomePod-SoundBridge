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

#[test]
fn burst_and_submit_anomalies_persist_on_hits_with_cooldown_summary() -> Result<()> {
    let root = std::env::temp_dir().join(format!("homepod-diag-burst-{}", Uuid::new_v4()));
    fs::create_dir_all(&root)?;
    let start = Instant::now();
    let run = Uuid::new_v4();
    let trace = Trace {
        sender: None,
        run,
        attempt: 1,
        mode: Some(Mode::Auto),
    };
    let mut collector = Collector::new(root.clone(), FILE_LIMIT);
    let t0_ms = 1_700_000_000_000_u64;

    // 1. Resend burst with 100% cache hit (unavailable == 0) MUST still persist as an anomaly!
    let burst_window = Window {
        start_ms: t0_ms,
        duration_ms: 5_000,
        resend_requests: 10,
        resend_requested_packets: 12,
        resend_sent: 12,
        resend_unavailable: 0,
        ..Window::default()
    };
    assert!(burst_window.anomaly());
    collector.record(
        start,
        trace.at(
            t0_ms + 5_000,
            Detail::Window {
                window: Box::new(burst_window),
            },
        ),
        0,
    )?;
    let (after_burst, _) = read_records(&root)?;
    assert_eq!(after_burst.len(), 1);
    assert!(after_burst[0].automatic_trigger);

    // 2. Submit latency anomaly (>40 ms) during cooldown is compacted into cooldown_summary.
    let submit_window = Window {
        start_ms: t0_ms + 50_000,
        duration_ms: 5_000,
        submit_max_us: 55_000,
        ..Window::default()
    };
    assert!(submit_window.anomaly());
    collector.record(
        start + Duration::from_secs(50),
        trace.at(
            t0_ms + 55_000,
            Detail::Window {
                window: Box::new(submit_window),
            },
        ),
        0,
    )?;

    // Flush persists compact cooldown anomaly summary + session summary!
    collector.flush(run, 0)?;
    let (records, _) = read_records(&root)?;
    assert!(records.iter().any(|r| matches!(
        &r.detail,
        Detail::Summary { summary } if summary.reason == "cooldown_anomalies" && summary.suppressed_anomalies == 1
    )));
    assert!(records.iter().any(|r| matches!(
        &r.detail,
        Detail::Summary { summary } if summary.reason == "session_summary" && summary.windows == 2
    )));

    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn report_surfaces_run_version_coverage_stale_mark_across_runs_and_flush_status() -> Result<()> {
    let root = std::env::temp_dir().join(format!("homepod-diag-runs-{}", Uuid::new_v4()));
    fs::create_dir_all(&root)?;
    let old_run = Uuid::new_v4();
    let new_run = Uuid::new_v4();
    let mark_ms = 1_700_000_100_000_u64;

    let old_mark = Record {
        version: 1,
        product_version: Some("0.2.3".into()),
        at_ms: mark_ms,
        run: old_run,
        attempt: 1,
        mode: Some(Mode::Auto),
        lost_records: 0,
        automatic_trigger: false,
        detail: Detail::Mark,
    };
    let newer_event = Record {
        version: 1,
        product_version: Some("0.2.4".into()),
        at_ms: mark_ms + 120_000,
        run: new_run,
        attempt: 1,
        mode: Some(Mode::Auto),
        lost_records: 0,
        automatic_trigger: false,
        detail: Detail::Event {
            phase: Phase::Started,
            retry_ms: None,
        },
    };
    append(
        &root,
        FILE_LIMIT,
        [&old_mark, &newer_event].into_iter(),
        true,
    )?;

    let report = summarize(&root, Selection::LatestMark)?;
    assert!(
        report.contains("注意：最近标记来自较早运行"),
        "report must warn when LatestMark belongs to an older run:\n{report}"
    );
    assert!(report.contains("v0.2.3"));
    assert!(report.contains("v0.2.4"));
    assert!(report.contains("涉及运行/版本"));

    // Verify Trace::flush succeeds on live worker and persists session summary on immediate exit.
    let trace = Trace::start(root.clone(), new_run)?;
    let attempt = trace.attempt(Mode::Auto);
    attempt.window(Window {
        start_ms: utc_ms().saturating_sub(5_000),
        duration_ms: 5_000,
        sent_packets: 625,
        ..Window::default()
    });
    trace.flush()?;
    let (records, _) = read_records(&root)?;
    assert!(records.iter().any(|r| matches!(
        &r.detail,
        Detail::Summary { summary } if summary.reason == "session_summary"
    )));

    drop(attempt);
    drop(trace);
    fs::remove_dir_all(root)?;
    Ok(())
}
