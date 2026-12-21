use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::Path;

use anyhow::Result;
use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::System::Time::FileTimeToSystemTime;

use super::{CONTEXT, DATA_FILE, Detail, FILE_LIMIT, Mode, Phase, REPORT_FILE, Record, utc_ms};

const FALLBACK_MS: u64 = 5 * 60 * 1_000;
const ROW_LIMIT: usize = 72;

pub enum Selection {
    LatestMark,
    Range { from_ms: u64, to_ms: u64 },
}

fn iso(ms: u64) -> String {
    let Some(ticks) = ms
        .checked_add(11_644_473_600_000)
        .and_then(|ms| ms.checked_mul(10_000))
    else {
        return format!("Unix {ms} ms");
    };
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    if unsafe { FileTimeToSystemTime(&file, &mut utc) } == 0 {
        return format!("Unix {ms} ms");
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} UTC",
        utc.wYear, utc.wMonth, utc.wDay, utc.wHour, utc.wMinute, utc.wSecond, utc.wMilliseconds
    )
}

pub(crate) fn load(root: &Path) -> Result<(Vec<Record>, usize)> {
    let mut records = Vec::new();
    let mut malformed = 0;
    for name in ["dropout.jsonl.1", DATA_FILE] {
        let file = match File::open(root.join(name)) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(FILE_LIMIT).read_to_end(&mut bytes)?;
        for line in bytes
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            match serde_json::from_slice::<Record>(line) {
                Ok(record) if record.version == 1 => records.push(record),
                _ => malformed += 1,
            }
        }
    }
    records.sort_by_key(|record| record.at_ms);
    Ok((records, malformed))
}

pub fn summarize(root: &Path, selection: Selection) -> Result<String> {
    let (records, malformed) = load(root)?;
    let latest = records
        .iter()
        .rfind(|record| matches!(record.detail, Detail::Mark));
    let newest_run = records
        .last()
        .map(|record| (record.run, record.product_version.clone()));
    let now = utc_ms();
    let context_ms = CONTEXT.as_millis() as u64;
    let (from, to, label, stale_mark_note) = match (selection, latest) {
        (Selection::LatestMark, Some(mark)) => {
            let note = newest_run.as_ref().and_then(|(latest_run, latest_ver)| {
                (*latest_run != mark.run).then(|| {
                    let mark_run_short = &mark.run.simple().to_string()[..8];
                    let latest_run_short = &latest_run.simple().to_string()[..8];
                    format!(
                        "注意：最近标记来自较早运行 {mark_run_short} (v{})，最新已保存运行为 {latest_run_short} (v{})。\n",
                        mark.product_version.as_deref().unwrap_or("unknown"),
                        latest_ver.as_deref().unwrap_or("unknown"),
                    )
                })
            });
            (
                mark.at_ms.saturating_sub(context_ms),
                mark.at_ms.saturating_add(context_ms),
                format!(
                    "最近标记 {}（Unix {} ms，运行 {} v{}）",
                    iso(mark.at_ms),
                    mark.at_ms,
                    &mark.run.simple().to_string()[..8],
                    mark.product_version.as_deref().unwrap_or("unknown"),
                ),
                note,
            )
        }
        (Selection::LatestMark, None) => (
            now.saturating_sub(FALLBACK_MS),
            now,
            "尚无标记，查看最近五分钟的已保存片段".into(),
            None,
        ),
        (Selection::Range { from_ms, to_ms }, _) => (from_ms, to_ms, "指定时间窗".into(), None),
    };
    let mut output = format!(
        "SoundBridge 断音诊断（工具版本 v{}）\n{label}\n范围 {}  至  {}\n",
        env!("CARGO_PKG_VERSION"),
        iso(from),
        iso(to)
    );
    if let Some(note) = stale_mark_note {
        output.push_str(&note);
    }
    output.push('\n');
    let mut runs_seen: Vec<(String, String)> = Vec::new();
    let mut events = VecDeque::with_capacity(ROW_LIMIT);
    let mut windows = VecDeque::with_capacity(ROW_LIMIT);
    let mut event_count = 0;
    let mut window_count = 0;
    let mut skipped = 0;
    let mut late = 0;
    let mut primary_attempted = 0;
    let mut primary_delayed = 0;
    let mut udp_unsent = 0;
    let mut unsent_would_block = 0;
    let mut unsent_interrupted = 0;
    let mut unsent_other = 0;
    let mut primary_expired = 0;
    let mut padding = 0;
    let mut idle_padding = 0;
    let mut silent = 0;
    let mut trims = 0;
    let mut discontinuities = 0;
    let mut stale_clears = 0;
    let mut fades = 0;
    let mut resend = 0;
    let mut unavailable = 0;
    let mut reply_unsent = 0;
    let mut resend_stale = 0;
    let mut resend_stale_unique = 0;
    let mut resend_stale_retries = 0;
    let mut resend_duplicates = 0;
    let mut reanchors = 0;
    let mut max_lost = 0;
    let mut coverage = Vec::new();
    for record in &records {
        let at = record.at_ms;
        let trigger = if record.automatic_trigger {
            " · 自动保留"
        } else {
            ""
        };
        let in_window_range = match &record.detail {
            Detail::Window { window } => window.start_ms <= to && at >= from,
            Detail::Summary { summary } => {
                let start = summary.first_start_ms.unwrap_or(at);
                let end = summary.last_end_ms.unwrap_or(at).max(at);
                start <= to && end >= from
            }
            _ => (from..=to).contains(&at),
        };
        if in_window_range {
            let run_entry = (
                record.run.simple().to_string()[..8].to_string(),
                record
                    .product_version
                    .clone()
                    .unwrap_or_else(|| "unknown".into()),
            );
            if !runs_seen.contains(&run_entry) {
                runs_seen.push(run_entry);
            }
        }
        let line = match &record.detail {
            Detail::Window { window } if window.start_ms <= to && at >= from => {
                coverage.push((window.start_ms.max(from), at.min(to)));
                skipped += window.skipped_packets;
                late += window.late_packets;
                primary_attempted += window.primary_attempted;
                primary_delayed += window.primary_delayed;
                udp_unsent += window.udp_unsent_packets;
                unsent_would_block += window.primary_unsent_would_block;
                unsent_interrupted += window.primary_unsent_interrupted;
                unsent_other += window.primary_unsent_other;
                primary_expired += window.primary_expired;
                padding += window.padding_packets;
                idle_padding += window.idle_padding_packets;
                silent += window.silent_capture_packets;
                trims += window.capture_trims;
                discontinuities += window.capture_discontinuities;
                stale_clears += window.capture_stale_clears;
                fades += window.capture_fades;
                resend += window.resend_requested_packets;
                unavailable += window.resend_unavailable;
                reply_unsent += window.resend_udp_unsent;
                resend_stale += window.resend_stale;
                resend_stale_unique += window.resend_stale_unique;
                resend_stale_retries += window.resend_stale_retries;
                resend_duplicates += window.resend_duplicates;
                reanchors += window.reanchor_count;
                window_count += 1;
                max_lost = max_lost.max(record.lost_records);
                let rtt = match (window.rtt_min_us, window.rtt_max_us) {
                    (Some(min), Some(max)) => format!(
                        "{:.2}–{:.2} ms，极差 {:.2} ms，{} 样本（超时 {}）",
                        ms(min),
                        ms(max),
                        ms(max.saturating_sub(min)),
                        window.rtt_samples,
                        window.rtt_timeouts
                    ),
                    _ if window.rtt_probes_missing => {
                        format!("缺样（探测缺失/超时 {}）", window.rtt_timeouts)
                    }
                    _ => "缺样（手动、试音、IPv6 或当前窗口未收到 ICMP 样本）".into(),
                };
                let queue = window
                    .queue_min_frames
                    .zip(window.queue_max_frames)
                    .map_or_else(|| "无采样".into(), |(min, max)| format!("{min}–{max} 帧"));
                let first = |at: Option<u64>| at.map_or_else(|| "—".into(), iso);
                let slack = window
                    .resend_min_slack_ms
                    .map_or_else(|| "—".into(), |s| format!("{s} ms"));
                let sat = if window.buffer_saturated {
                    " · 已饱和"
                } else {
                    ""
                };
                let line = format!(
                    concat!(
                        "{} +{:.2}s · 会话 {} / {} (v{}){}\n",
                        "  缓冲实际/目标 {}/{} ms{}（收敛约 {} ms）· ICMP RTT {}\n",
                        "  调度/提交/发送后最大迟到 {:.2}/{:.2}/{:.2} ms（锁 {:.2} / UDP {:.2} / 日志 {:.2} ms）· ≥8 ms {} 包（首 {}）· 跳过 {} · 重锚 {} · 主包尝试/成功/延迟/未提交 {}/{}/{}/{}（wb {} / intr {} / err {} / exp {}）\n",
                        "  采集 {} 帧 · 队列 {} · 丢弃 {} 帧 · 裁剪 {} · WASAPI 不连续 {} 次 · 等待错误 {} · 清残余 {} · 淡入 {}\n",
                        "  启动补零 {} · 后续补零 {}（首 {}）· 空闲补零 {} · 采集量化全零/非零 {}/{} 包\n",
                        "  补发 {} 次、请求 {} 包（首 {}）· 已提交 {} · 缓存无包 {}（淘汰 {} / 未来 {}）· 重复 {} · 过期 {}（唯一 {} / 重试 {}）· 延迟 {} · 截断 {} · 最大包龄 {:.1} ms · 最小余量 {} · 本机未提交 {}\n"
                    ),
                    iso(window.start_ms),
                    window.duration_ms as f64 / 1_000.0,
                    attempt(record),
                    mode_label(record.mode),
                    record.product_version.as_deref().unwrap_or("unknown"),
                    trigger,
                    window.buffer_actual_ms,
                    window.buffer_target_ms,
                    sat,
                    window.buffer_converge_eta_ms,
                    rtt,
                    ms(window.schedule_max_us),
                    ms(window.submit_max_us),
                    ms(window.post_send_max_us),
                    ms(window.lock_max_us),
                    ms(window.send_max_us),
                    ms(window.log_max_us),
                    window.late_packets,
                    first(window.first_late_ms),
                    window.skipped_packets,
                    window.reanchor_count,
                    window.primary_attempted,
                    window.sent_packets,
                    window.primary_delayed,
                    window.udp_unsent_packets,
                    window.primary_unsent_would_block,
                    window.primary_unsent_interrupted,
                    window.primary_unsent_other,
                    window.primary_expired,
                    window.capture_frames,
                    queue,
                    window.queue_dropped_frames,
                    window.capture_trims,
                    window.capture_discontinuities,
                    window.capture_wait_errors,
                    window.capture_stale_clears,
                    window.capture_fades,
                    window.startup_padding_packets,
                    window.padding_packets,
                    first(window.first_padding_ms),
                    window.idle_padding_packets,
                    window.silent_capture_packets,
                    window.nonzero_capture_packets,
                    window.resend_requests,
                    window.resend_requested_packets,
                    first(window.first_resend_ms),
                    window.resend_sent,
                    window.resend_unavailable,
                    window.resend_evicted,
                    window.resend_future,
                    window.resend_duplicates,
                    window.resend_stale,
                    window.resend_stale_unique,
                    window.resend_stale_retries,
                    window.resend_deferred,
                    window.resend_clipped,
                    ms(window.resend_max_age_us),
                    slack,
                    window.resend_udp_unsent
                );
                push_row(&mut windows, line);
                continue;
            }
            Detail::Event { phase, retry_ms } if (from..=to).contains(&at) => {
                let retry = retry_ms.map_or_else(String::new, |ms| format!("（{ms} ms 后）"));
                format!(
                    "{} · {} · 会话 {} (v{}){retry}{trigger}",
                    iso(at),
                    phase_label(*phase),
                    attempt(record),
                    record.product_version.as_deref().unwrap_or("unknown"),
                )
            }
            Detail::Summary { summary } if in_window_range => {
                let bounds = match (summary.first_start_ms, summary.last_end_ms) {
                    (Some(s), Some(e)) => format!(" [{}..{}]", iso(s), iso(e)),
                    _ => String::new(),
                };
                let worst = summary.worst_window.as_ref().map_or_else(String::new, |w| {
                    format!(
                        " · 最差窗口 {} (unsent={}, delayed={}, skips={}, reanchor={}, stale_u/r={}/{}, pad={}, disc={}, trims={})",
                        iso(w.start_ms),
                        w.udp_unsent_packets,
                        w.primary_delayed,
                        w.skipped_packets,
                        w.reanchor_count,
                        w.resend_stale_unique,
                        w.resend_stale_retries,
                        w.padding_packets,
                        w.capture_discontinuities,
                        w.capture_trims,
                    )
                });
                format!(
                    "{} · 摘要({}){} · 会话 {} (v{}) · 窗口 {} · 冷却期抑制异常 {} · 主包尝试/成功/延迟/未提交 {}/{}/{}/{}（wb {} / intr {} / err {} / exp {}）· 迟到 {} · 跳过 {} · 重锚 {} · 补发请求 {}（已发 {} / 无包 {} / 过期 {}[唯 {}/重 {}] / 发送失败 {}）· 补零/空闲 {}/{} · 裁剪 {} · 不连续 {} · 清残余 {} · 淡入 {} · 最大调度/提交/发送后 {:.2}/{:.2}/{:.2} ms{}",
                    iso(at),
                    summary.reason,
                    bounds,
                    attempt(record),
                    record.product_version.as_deref().unwrap_or("unknown"),
                    summary.windows,
                    summary.suppressed_anomalies,
                    summary.primary_attempted,
                    summary.sent_packets,
                    summary.primary_delayed,
                    summary.udp_unsent_packets,
                    summary.primary_unsent_would_block,
                    summary.primary_unsent_interrupted,
                    summary.primary_unsent_other,
                    summary.primary_expired,
                    summary.late_packets,
                    summary.skipped_packets,
                    summary.reanchor_count,
                    summary.resend_requested_packets,
                    summary.resend_sent,
                    summary.resend_unavailable,
                    summary.resend_stale,
                    summary.resend_stale_unique,
                    summary.resend_stale_retries,
                    summary.resend_udp_unsent,
                    summary.padding_packets,
                    summary.idle_padding_packets,
                    summary.capture_trims,
                    summary.capture_discontinuities,
                    summary.capture_stale_clears,
                    summary.capture_fades,
                    ms(summary.schedule_max_us),
                    ms(summary.submit_max_us),
                    ms(summary.post_send_max_us),
                    worst,
                )
            }
            Detail::Mark if (from..=to).contains(&at) => format!(
                "{} · 用户断音标记 · 运行 {} (v{})",
                iso(at),
                &record.run.simple().to_string()[..8],
                record.product_version.as_deref().unwrap_or("unknown"),
            ),
            _ => continue,
        };
        max_lost = max_lost.max(record.lost_records);
        push_row(&mut events, line);
        event_count += 1;
    }
    coverage.sort_unstable();
    let mut until = from;
    let mut covered = 0;
    for (start, end) in coverage {
        covered += end.saturating_sub(start.max(until));
        until = until.max(end);
    }
    let span_ms = to.saturating_sub(from);
    let coverage_pct = if span_ms > 0 {
        (covered as f64 / span_ms as f64) * 100.0
    } else {
        0.0
    };
    let runs_label = if runs_seen.is_empty() {
        "无".to_string()
    } else {
        runs_seen
            .iter()
            .map(|(run, ver)| format!("{run} (v{ver})"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let _ = writeln!(
        output,
        "涉及运行/版本：{runs_label}\n\
         保存了 {window_count} 个有交集的窗口，覆盖 {:.1}/{:.1} 秒（{coverage_pct:.1}%）。\n\
         调度迟到 ≥8 ms {late} 包，跳过 {skipped} 包，重锚 {reanchors} 次，主包尝试 {primary_attempted}，延迟重试成功 {primary_delayed}，UDP 本机未提交 {udp_unsent} 包（WouldBlock {unsent_would_block} / Interrupted {unsent_interrupted} / 其他 {unsent_other} / 过期 {primary_expired}）。\n\
         采集后续补零 {padding} 包，空闲补零 {idle_padding} 包，实际采集量化全零 {silent} 包，裁剪 {trims}，不连续 {discontinuities}，清残余 {stale_clears}，淡入 {fades}。\n\
         补发请求 {resend} 包，重复 {resend_duplicates}，过期 {resend_stale}（唯一 {resend_stale_unique} / 重试 {resend_stale_retries}），缓存无包 {unavailable}，本机未提交 {reply_unsent}。\n\
         计数来自完整窗口，可能包含边界外最多一个窗口的数据。",
        covered as f64 / 1_000.0,
        span_ms as f64 / 1_000.0,
    );
    if max_lost != 0 || malformed != 0 {
        let _ = writeln!(
            output,
            "记录有缺口。相关运行最多报告 {max_lost} 次写入/排队失败，文件有 {malformed} 条无法读取。"
        );
    }
    if to > now {
        let _ = writeln!(output, "标记后的时间窗尚未结束，约 30 秒后可重新生成。");
    }
    let _ = writeln!(
        output,
        "\n证据边界\n\
         未覆盖时间可能处于连接外、未触发保存、写入尚未完成、异常退出或已轮转。\n\
         补零表示应用缺少足够输入，系统空闲时 WASAPI 也可能暂停交付。队列是在读包时抽样。\n\
         量化全零来自已有采集帧。补发请求来自接收端，UDP 提交仅代表本机系统接受。\n\
         ICMP 极差只反映已有探测样本。缺样、无补发或持续发包均无法确定网络或声学状态。\n\
         标记是程序处理托盘点击的时间，包含反应时间。窗口持续时间使用单调时钟，UTC 会随系统校时变化。"
    );
    if event_count != 0 {
        let _ = writeln!(
            output,
            "\n事件（显示最近 {} / {event_count} 条）",
            events.len()
        );
        for line in events {
            let _ = writeln!(output, "{line}");
        }
    }
    if window_count != 0 {
        let _ = writeln!(
            output,
            "\n窗口（显示最近 {} / {window_count} 个）",
            windows.len()
        );
        for line in windows {
            let _ = writeln!(output, "{line}");
        }
    }
    Ok(output)
}

fn push_row(rows: &mut VecDeque<String>, line: String) {
    if rows.len() == ROW_LIMIT {
        rows.pop_front();
    }
    rows.push_back(line);
}

fn attempt(record: &Record) -> String {
    let run = record.run.simple().to_string();
    format!("{}-{}", &run[..8], record.attempt)
}

fn ms(us: u32) -> f64 {
    f64::from(us) / 1_000.0
}

fn mode_label(mode: Option<Mode>) -> &'static str {
    match mode {
        Some(Mode::Auto) => "自动缓冲",
        Some(Mode::Manual) => "手动缓冲",
        Some(Mode::Buffered) => "稳连缓冲 (2s)",
        Some(Mode::Tone) => "试音",
        None => "未知模式",
    }
}

fn phase_label(phase: Phase) -> &'static str {
    match phase {
        Phase::Started => "程序启动",
        Phase::StartedAfterUncleanExit => "检测到上次运行未确认清理",
        Phase::CleanExit => "正常退出",
        Phase::ErrorExit => "错误退出",
        Phase::Connecting => "开始连接",
        Phase::DiscoveryFailed => "未解析到接收端",
        Phase::CaptureStartFailed => "采集启动失败",
        Phase::SetupFailed => "传输协商失败",
        Phase::Streaming => "开始发送阶段",
        Phase::CaptureDisconnected => "采集中断",
        Phase::TransportDisconnected => "传输中断",
        Phase::Stopped => "请求停止",
        Phase::Completed => "发送完成",
        Phase::RetryScheduled => "计划重连",
    }
}

pub(super) fn write_report(root: &Path) -> Result<()> {
    let text = summarize(root, Selection::LatestMark)?;
    let tmp = root.join("dropout-report.tmp");
    fs::write(&tmp, text)?;
    fs::rename(tmp, root.join(REPORT_FILE))?;
    Ok(())
}
