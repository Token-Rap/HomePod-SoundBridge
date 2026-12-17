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
    let now = utc_ms();
    let context_ms = CONTEXT.as_millis() as u64;
    let (from, to, label) = match (selection, latest) {
        (Selection::LatestMark, Some(mark)) => (
            mark.at_ms.saturating_sub(context_ms),
            mark.at_ms.saturating_add(context_ms),
            format!("最近标记 {}（Unix {} ms）", iso(mark.at_ms), mark.at_ms),
        ),
        (Selection::LatestMark, None) => (
            now.saturating_sub(FALLBACK_MS),
            now,
            "尚无标记，查看最近五分钟的已保存片段".into(),
        ),
        (Selection::Range { from_ms, to_ms }, _) => (from_ms, to_ms, "指定时间窗".into()),
    };
    let mut output = format!(
        "SoundBridge 断音诊断\n{label}\n范围 {}  至  {}\n\n",
        iso(from),
        iso(to)
    );
    let mut events = VecDeque::with_capacity(ROW_LIMIT);
    let mut windows = VecDeque::with_capacity(ROW_LIMIT);
    let mut event_count = 0;
    let mut window_count = 0;
    let mut skipped = 0;
    let mut late = 0;
    let mut udp_unsent = 0;
    let mut padding = 0;
    let mut silent = 0;
    let mut resend = 0;
    let mut unavailable = 0;
    let mut reply_unsent = 0;
    let mut max_lost = 0;
    let mut coverage = Vec::new();
    for record in &records {
        let at = record.at_ms;
        let trigger = if record.automatic_trigger {
            " · 自动保留"
        } else {
            ""
        };
        let line = match &record.detail {
            Detail::Window { window } if window.start_ms <= to && at >= from => {
                coverage.push((window.start_ms.max(from), at.min(to)));
                skipped += window.skipped_packets;
                late += window.late_packets;
                udp_unsent += window.udp_unsent_packets;
                padding += window.padding_packets;
                silent += window.silent_capture_packets;
                resend += window.resend_requested_packets;
                unavailable += window.resend_unavailable;
                reply_unsent += window.resend_udp_unsent;
                window_count += 1;
                max_lost = max_lost.max(record.lost_records);
                let rtt = match (window.rtt_min_us, window.rtt_max_us) {
                    (Some(min), Some(max)) => format!(
                        "{:.2}–{:.2} ms，极差 {:.2} ms，{} 样本",
                        ms(min),
                        ms(max),
                        ms(max.saturating_sub(min)),
                        window.rtt_samples
                    ),
                    _ => "缺样（手动、试音、IPv6 或当前窗口未收到 ICMP 样本）".into(),
                };
                let queue = window
                    .queue_min_frames
                    .zip(window.queue_max_frames)
                    .map_or_else(|| "无采样".into(), |(min, max)| format!("{min}–{max} 帧"));
                let first = |at: Option<u64>| at.map_or_else(|| "—".into(), iso);
                let line = format!(
                    concat!(
                        "{} +{:.2}s · 会话 {} / {}{}\n",
                        "  缓冲实际/目标 {}/{} ms · ICMP RTT {}\n",
                        "  调度/UDP 提交最大迟到 {:.2}/{:.2} ms · ≥8 ms {} 包（首 {}）· 跳过 {} · UDP 本机接受/未提交 {}/{}\n",
                        "  采集 {} 帧 · 队列 {} · 丢弃 {} 帧 · WASAPI 不连续 {} 次\n",
                        "  启动补零 {} · 后续补零 {}（首 {}）· 采集量化全零/非零 {}/{} 包\n",
                        "  补发 {} 次、请求 {} 包（首 {}）· 已提交 {} · 缓存无包 {} · 本机未提交 {}\n"
                    ),
                    iso(window.start_ms),
                    window.duration_ms as f64 / 1_000.0,
                    attempt(record),
                    mode_label(record.mode),
                    trigger,
                    window.buffer_actual_ms,
                    window.buffer_target_ms,
                    rtt,
                    ms(window.schedule_max_us),
                    ms(window.submit_max_us),
                    window.late_packets,
                    first(window.first_late_ms),
                    window.skipped_packets,
                    window.sent_packets,
                    window.udp_unsent_packets,
                    window.capture_frames,
                    queue,
                    window.queue_dropped_frames,
                    window.capture_discontinuities,
                    window.startup_padding_packets,
                    window.padding_packets,
                    first(window.first_padding_ms),
                    window.silent_capture_packets,
                    window.nonzero_capture_packets,
                    window.resend_requests,
                    window.resend_requested_packets,
                    first(window.first_resend_ms),
                    window.resend_sent,
                    window.resend_unavailable,
                    window.resend_udp_unsent
                );
                push_row(&mut windows, line);
                continue;
            }
            Detail::Event { phase, retry_ms } if (from..=to).contains(&at) => {
                let retry = retry_ms.map_or_else(String::new, |ms| format!("（{ms} ms 后）"));
                format!(
                    "{} · {} · 会话 {}{retry}{trigger}",
                    iso(at),
                    phase_label(*phase),
                    attempt(record)
                )
            }
            Detail::Mark if (from..=to).contains(&at) => format!("{} · 用户断音标记", iso(at)),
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
    let _ = writeln!(
        output,
        "保存了 {window_count} 个有交集的窗口，覆盖 {:.1}/{:.1} 秒。\n\
         调度迟到 ≥8 ms {late} 包，跳过 {skipped} 包，UDP 本机未提交 {udp_unsent} 包。\n\
         采集后续补零 {padding} 包，实际采集量化全零 {silent} 包。\n\
         补发请求 {resend} 包，缓存无包 {unavailable}，本机未提交 {reply_unsent}。\n\
         计数来自完整窗口，可能包含边界外最多一个窗口的数据。",
        covered as f64 / 1_000.0,
        to.saturating_sub(from) as f64 / 1_000.0,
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
