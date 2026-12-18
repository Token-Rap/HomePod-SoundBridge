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

#[test]
fn triggers_cover_one_packet_holes_discontinuity_trim_and_low_slack_timeouts() -> Result<()> {
    let root = std::env::temp_dir().join(format!("homepod-diag-triggers-{}", Uuid::new_v4()));
    fs::create_dir_all(&root)?;
    let start = Instant::now();
    let run = Uuid::new_v4();
    let trace = Trace {
        sender: None,
        run,
        attempt: 1,
        mode: Some(Mode::Auto),
    };
    let t0 = 1_700_000_000_000_u64;

    // 1. Isolated one-packet non-idle pad during active sound triggers auto-save.
    let one_pad_active = Window {
        start_ms: t0,
        duration_ms: 5_000,
        nonzero_capture_packets: 624,
        padding_packets: 1,
        ..Window::default()
    };
    assert!(one_pad_active.anomaly());

    // 2. Same single pad during pure silence with NO recent active sound does NOT trigger.
    let one_pad_silent = Window {
        start_ms: t0,
        duration_ms: 5_000,
        silent_capture_packets: 624,
        padding_packets: 1,
        ..Window::default()
    };
    assert!(!one_pad_silent.anomaly());

    // 3. Discontinuity or trim in the window immediately AFTER recent active sound triggers via Collector.
    let mut collector = Collector::new(root.clone(), FILE_LIMIT);
    collector.record(
        start,
        trace.at(
            t0 + 5_000,
            Detail::Window {
                window: Box::new(Window {
                    start_ms: t0,
                    duration_ms: 5_000,
                    nonzero_capture_packets: 625,
                    sent_packets: 625,
                    primary_attempted: 625,
                    ..Window::default()
                }),
            },
        ),
        0,
    )?;
    assert!(!root.join(DATA_FILE).exists());

    // 10 s later (within 30 s recent active sound): 1 pad with 0 nonzero in this window triggers!
    collector.record(
        start + Duration::from_secs(10),
        trace.at(
            t0 + 15_000,
            Detail::Window {
                window: Box::new(Window {
                    start_ms: t0 + 10_000,
                    duration_ms: 5_000,
                    padding_packets: 1,
                    ..Window::default()
                }),
            },
        ),
        0,
    )?;
    let (saved, _) = read_records(&root)?;
    assert!(saved.iter().any(|r| r.automatic_trigger));

    // 4. Discontinuity and trim during active sound trigger.
    assert!(
        Window {
            nonzero_capture_packets: 100,
            capture_discontinuities: 1,
            ..Window::default()
        }
        .anomaly()
    );
    assert!(
        Window {
            nonzero_capture_packets: 100,
            capture_trims: 1,
            ..Window::default()
        }
        .anomaly()
    );

    // 5. Repeated ICMP timeouts with low slack (<= 80 ms) trigger, while single timeout or high slack does not.
    assert!(
        !Window {
            rtt_timeouts: 1,
            resend_min_slack_ms: Some(40),
            ..Window::default()
        }
        .anomaly()
    );
    assert!(
        !Window {
            rtt_timeouts: 2,
            resend_min_slack_ms: Some(150),
            ..Window::default()
        }
        .anomaly()
    );
    assert!(
        Window {
            rtt_timeouts: 2,
            resend_min_slack_ms: Some(65),
            ..Window::default()
        }
        .anomaly()
    );
    assert!(
        Window {
            nonzero_capture_packets: 500,
            buffer_saturated: true,
            rtt_timeouts: 3,
            ..Window::default()
        }
        .anomaly()
    );

    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn cooldown_retains_worst_window_primary_unsent_bypasses_cooldown_and_counters_reconcile()
-> Result<()> {
    let root = std::env::temp_dir().join(format!("homepod-diag-cooldown-{}", Uuid::new_v4()));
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
    let t0 = 1_700_000_000_000_u64;

    // Initial trigger at t=0 starts the 30 s post-context and 120 s cooldown.
    let w0 = Window {
        start_ms: t0,
        duration_ms: 5_000,
        primary_attempted: 625,
        sent_packets: 625,
        resend_requested_packets: 10,
        resend_sent: 10,
        ..Window::default()
    };
    collector.record(
        start,
        trace.at(
            t0 + 5_000,
            Detail::Window {
                window: Box::new(w0),
            },
        ),
        0,
    )?;

    // Mild anomaly during cooldown at t=45 s (past 30 s post-context, inside 120 s cooldown).
    let w_mild = Window {
        start_ms: t0 + 45_000,
        duration_ms: 5_000,
        primary_attempted: 625,
        sent_packets: 625,
        submit_max_us: 52_000,
        padding_packets: 2,
        idle_padding_packets: 3,
        capture_trims: 1,
        capture_discontinuities: 1,
        capture_stale_clears: 1,
        capture_fades: 1,
        ..Window::default()
    };
    collector.record(
        start + Duration::from_secs(45),
        trace.at(
            t0 + 50_000,
            Detail::Window {
                window: Box::new(w_mild),
            },
        ),
        0,
    )?;

    // Much worse anomaly during cooldown at t=60 s (e.g., 170 resend burst with stale unique vs retries + delayed primary).
    let w_worst = Window {
        start_ms: t0 + 60_000,
        duration_ms: 5_000,
        primary_attempted: 625,
        sent_packets: 625,
        primary_delayed: 15,
        resend_requested_packets: 170,
        resend_sent: 165,
        resend_udp_unsent: 5,
        resend_stale: 20,
        resend_stale_unique: 14,
        resend_stale_retries: 6,
        resend_min_slack_ms: Some(-420),
        schedule_max_us: 12_000,
        submit_max_us: 14_000,
        post_send_max_us: 15_000,
        ..Window::default()
    };
    collector.record(
        start + Duration::from_secs(60),
        trace.at(
            t0 + 65_000,
            Detail::Window {
                window: Box::new(w_worst),
            },
        ),
        0,
    )?;

    // At t=75 s (STILL inside 120 s cooldown!), a primary UDP unsent failure MUST bypass cooldown and save immediately!
    let w_unsent = Window {
        start_ms: t0 + 75_000,
        duration_ms: 5_000,
        primary_attempted: 625,
        sent_packets: 444,
        primary_delayed: 10,
        udp_unsent_packets: 181,
        primary_unsent_would_block: 180,
        primary_unsent_interrupted: 1,
        primary_unsent_other: 0,
        primary_expired: 181,
        ..Window::default()
    };
    assert!(w_unsent.bypasses_cooldown());
    collector.record(
        start + Duration::from_secs(75),
        trace.at(
            t0 + 80_000,
            Detail::Window {
                window: Box::new(w_unsent),
            },
        ),
        0,
    )?;

    let (records_now, _) = read_records(&root)?;
    // Verify primary UDP unsent saved immediately during cooldown with automatic_trigger == true.
    assert!(records_now.iter().any(|r| matches!(
        &r.detail,
        Detail::Window { window } if window.start_ms == t0 + 75_000 && window.udp_unsent_packets == 181 && r.automatic_trigger
    )));

    // Verify cooldown_anomalies summary was flushed with original time bounds, worst window, and exact counters!
    let cooldown = records_now
        .iter()
        .find_map(|r| match &r.detail {
            Detail::Summary { summary } if summary.reason == "cooldown_anomalies" => Some(summary),
            _ => None,
        })
        .context("cooldown_anomalies summary missing")?;
    assert_eq!(cooldown.windows, 2);
    assert_eq!(cooldown.suppressed_anomalies, 2);
    assert_eq!(cooldown.first_start_ms, Some(t0 + 45_000));
    assert_eq!(cooldown.last_end_ms, Some(t0 + 65_000));
    assert_eq!(cooldown.primary_attempted, 1_250);
    assert_eq!(cooldown.sent_packets, 1_250);
    assert_eq!(cooldown.primary_delayed, 15);
    assert_eq!(cooldown.resend_requested_packets, 170);
    assert_eq!(cooldown.resend_sent, 165);
    assert_eq!(cooldown.resend_udp_unsent, 5);
    assert_eq!(cooldown.resend_stale, 20);
    assert_eq!(cooldown.resend_stale_unique, 14);
    assert_eq!(cooldown.resend_stale_retries, 6);
    assert_eq!(
        cooldown.resend_stale,
        cooldown.resend_stale_unique + cooldown.resend_stale_retries
    );
    assert_eq!(cooldown.padding_packets, 2);
    assert_eq!(cooldown.idle_padding_packets, 3);
    assert_eq!(cooldown.capture_trims, 1);
    assert_eq!(cooldown.capture_discontinuities, 1);
    assert_eq!(cooldown.capture_stale_clears, 1);
    assert_eq!(cooldown.capture_fades, 1);
    let worst = cooldown
        .worst_window
        .as_ref()
        .context("cooldown summary must retain worst anomaly window")?;
    assert_eq!(
        worst.start_ms,
        t0 + 60_000,
        "worst window must be the 170-resend/delayed window, not the mild 52ms submit window"
    );
    assert_eq!(worst.resend_stale_unique, 14);
    assert_eq!(worst.primary_delayed, 15);

    // Flush session summary and verify exact end-to-end counter reconciliation across all 4 windows.
    collector.flush(run, 0)?;
    let (all_records, _) = read_records(&root)?;
    let session = all_records
        .iter()
        .find_map(|r| match &r.detail {
            Detail::Summary { summary } if summary.reason == "session_summary" => Some(summary),
            _ => None,
        })
        .context("session_summary missing")?;
    assert_eq!(session.windows, 4);
    assert_eq!(session.first_start_ms, Some(t0));
    assert_eq!(session.last_end_ms, Some(t0 + 80_000));
    assert_eq!(session.primary_attempted, 2_500);
    assert_eq!(session.sent_packets, 2_319);
    assert_eq!(session.udp_unsent_packets, 181);
    assert_eq!(
        session.primary_attempted,
        session.sent_packets + session.udp_unsent_packets
    );
    assert_eq!(
        session.udp_unsent_packets,
        session.primary_unsent_would_block
            + session.primary_unsent_interrupted
            + session.primary_unsent_other
    );
    assert_eq!(session.primary_expired, 181);
    assert_eq!(session.primary_delayed, 25);

    // Verify human-readable report surfaces original time bounds, worst window, and error breakdown.
    let report = summarize(
        &root,
        Selection::Range {
            from_ms: t0,
            to_ms: t0 + 100_000,
        },
    )?;
    assert!(report.contains("最差窗口"));
    assert!(report.contains("WouldBlock 180"));
    assert!(report.contains("Interrupted 1"));
    assert!(report.contains("裁剪 1"));
    assert!(report.contains("淡入 1"));

    fs::remove_dir_all(root)?;
    Ok(())
}
