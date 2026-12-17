// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! `--logs <namespace>/<pod>`: reads a pod's logs the way the Logs tab does and reports how
//! that went. Only counts, rates, timings and sizes are printed (and the names of the pod's
//! containers, which are part of its spec): never a line of anyone's log.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use kuboid_core::logs::{
    ContainerSelection, ContainerState, Level, LogFilter, LogOptions, LogProblem, LogSession, LogView, PodStatus,
    RowKind, StreamState,
};
use kuboid_core::session::Session;
use kuboid_core::types::{ObjectRef, TypeKey};
use serde_json::{Value, json};

use crate::{current_rss, ms, num, peak_rss};

/// Rows a log pane shows at once; the probe renders that many each frame.
const WINDOW: usize = 60;
/// How often the probe repaints, at most: the pace of the view's own updates.
const FRAME: Duration = Duration::from_millis(40);
/// A filter that has not finished after this long is reported as such.
const FILTER_DEADLINE: Duration = Duration::from_secs(30);
/// The substring searched for across the whole store.
const NEEDLE: &str = "error";

/// `<namespace>/<pod>`.
pub fn parse_target(spec: &str) -> Result<(String, String)> {
    match spec.split_once('/') {
        Some((namespace, pod)) if !namespace.is_empty() && !pod.is_empty() && !pod.contains('/') => {
            Ok((namespace.to_owned(), pod.to_owned()))
        }
        _ => bail!("--logs expects <namespace>/<pod>, got {spec:?}"),
    }
}

/// A short, content-free name for what a stream is doing.
fn state_label(state: &StreamState) -> String {
    match state {
        StreamState::Idle => "idle".to_owned(),
        StreamState::Waiting { .. } => "waiting".to_owned(),
        StreamState::Connecting => "connecting".to_owned(),
        StreamState::Streaming => "streaming".to_owned(),
        StreamState::Reconnecting { attempt, .. } => format!("reconnecting (attempt {attempt})"),
        StreamState::Ended(_) => "ended".to_owned(),
        StreamState::Unavailable { problem, error } => {
            let problem = match problem {
                LogProblem::Forbidden => "forbidden",
                LogProblem::Unauthorized => "unauthorized",
                LogProblem::NoPreviousInstance => "no previous instance",
                LogProblem::PodNotFound => "pod not found",
                LogProblem::ContainerNotFound => "container not found",
                LogProblem::Other => "refused",
            };
            match error.status {
                Some(status) => format!("unavailable: {problem} (HTTP {status})"),
                None => format!("unavailable: {problem}"),
            }
        }
    }
}

fn container_state_label(state: &ContainerState) -> &'static str {
    match state {
        ContainerState::NotStarted => "not started",
        ContainerState::Waiting { .. } => "waiting",
        ContainerState::Running => "running",
        ContainerState::Terminated { .. } => "terminated",
    }
}

/// Paints the bottom of the log the way a pane following it would: the rows of the window,
/// the structured form of the JSON ones, the search highlights.
fn paint(view: &LogView, scratch: &mut String) -> usize {
    let snapshot = view.snapshot();
    let window = snapshot.len().saturating_sub(WINDOW)..snapshot.len();
    let mut painted = 0;
    for row in snapshot.rows(window) {
        scratch.clear();
        scratch.push_str(snapshot.container_name(row.container));
        if row.json {
            row.parsed().write_compact(scratch);
        } else {
            scratch.push_str(row.text);
        }
        painted += scratch.len() + snapshot.match_ranges(row.text).len();
    }
    painted
}

/// Applies `change` and waits for the view to show its result. `None` when it did not finish
/// in time.
async fn timed_rebuild(logs: &LogSession, change: impl FnOnce(&LogSession)) -> Option<Duration> {
    let view = logs.view();
    let mut updates = logs.updates();
    let started = Instant::now();
    change(logs);
    while view.filter_pending() {
        if started.elapsed() > FILTER_DEADLINE {
            return None;
        }
        let _ = tokio::time::timeout(Duration::from_millis(2), updates.changed()).await;
    }
    Some(started.elapsed())
}

pub async fn probe_logs(
    session: &Session,
    target: &str,
    containers: &[String],
    tail: Option<u32>,
    seconds: u64,
) -> Result<Value> {
    let (namespace, pod) = parse_target(target)?;
    let pod = ObjectRef { ty: TypeKey::new("", "v1", "pods"), namespace: Some(namespace.into()), name: pod.into() };
    let defaults = LogOptions::default();
    let options = LogOptions {
        tail_lines: tail.or(defaults.tail_lines),
        containers: if containers.is_empty() {
            ContainerSelection::All
        } else {
            ContainerSelection::Only(containers.iter().map(|name| name.as_str().into()).collect())
        },
        ..defaults
    };
    let tail_lines = options.tail_lines;
    let rss_before = current_rss();
    let started = Instant::now();
    let logs = session.pod_logs(&pod, options);
    let view = logs.view();
    let mut updates = logs.updates();

    // The pod first: without it there are no containers to read.
    let pod_deadline = started + Duration::from_secs(30);
    let pod_ms = loop {
        match logs.pod_status() {
            PodStatus::Loading if Instant::now() < pod_deadline => {
                let _ = tokio::time::timeout(Duration::from_millis(50), updates.changed()).await;
            }
            PodStatus::Loading => bail!("the pod did not load within 30 s"),
            PodStatus::Present => break ms(started.elapsed()),
            PodStatus::Deleted => bail!("no such pod"),
            PodStatus::Failed(error) => {
                return Err(anyhow!("reading the pod failed: {:?} (HTTP {:?})", error.kind, error.status));
            }
        }
    };
    let known: Vec<String> = logs.containers().iter().map(|c| c.info.name.to_string()).collect();
    if let Some(missing) = containers.iter().find(|name| !known.contains(name)) {
        bail!("the pod has no container {missing:?} (it has: {})", known.join(", "));
    }

    // Follow for the requested time, repainting whenever the view changes.
    let deadline = started + Duration::from_secs(seconds);
    let mut scratch = String::new();
    let (mut frames, mut paint_total, mut paint_worst) = (0u64, Duration::ZERO, Duration::ZERO);
    let (mut peak_store, mut peak_lines, mut painted_bytes) = (0usize, 0usize, 0usize);
    while Instant::now() < deadline {
        let frame = Instant::now();
        let left = deadline.saturating_duration_since(frame);
        if tokio::time::timeout(left, updates.changed()).await.is_err() {
            break;
        }
        let painting = Instant::now();
        painted_bytes += paint(&view, &mut scratch);
        let took = painting.elapsed();
        frames += 1;
        paint_total += took;
        paint_worst = paint_worst.max(took);
        let stats = logs.stats();
        peak_store = peak_store.max(stats.bytes_held);
        peak_lines = peak_lines.max(stats.lines_held);
        // No faster than the view updates.
        tokio::time::sleep_until((frame + FRAME).min(deadline).into()).await;
    }
    let elapsed = started.elapsed();
    let stats = logs.stats();
    let statuses = logs.containers();
    let (rss, peak_rss) = (current_rss(), peak_rss());

    // What is held: structure and levels, counted without looking at any text.
    let (mut json_lines, mut continuations, mut markers) = (0usize, 0usize, 0usize);
    let mut levels = [0usize; 7];
    let held = {
        let snapshot = view.snapshot();
        for row in snapshot.rows(0..snapshot.len()) {
            match row.kind {
                RowKind::Marker => markers += 1,
                RowKind::Continuation => continuations += 1,
                RowKind::Line => {
                    json_lines += usize::from(row.json);
                    levels[row.level as usize] += 1;
                }
            }
        }
        snapshot.len()
    };
    let lines = held - markers - continuations;

    // The filters, over the full store, while the streams keep delivering.
    let search = timed_rebuild(&logs, |logs| {
        let _ = logs.set_filter(LogFilter { text: NEEDLE.to_owned(), ..LogFilter::default() });
    })
    .await;
    let (search_rows, search_hits, searched) = {
        let snapshot = view.snapshot();
        (snapshot.len(), snapshot.hit_count(), snapshot.total_lines())
    };
    let level = timed_rebuild(&logs, |logs| {
        let _ = logs.set_filter(LogFilter { min_level: Some(Level::Warn), ..LogFilter::default() });
    })
    .await;
    let level_rows = view.snapshot().len();
    let clear = timed_rebuild(&logs, |logs| {
        let _ = logs.set_filter(LogFilter::default());
    })
    .await;
    // Hiding all but the busiest container, and showing everything again.
    let busiest = statuses.iter().max_by_key(|c| c.lines_held).map(|c| c.info.name.clone());
    let (hide, show) = match busiest {
        Some(name) => {
            let before = logs.selection();
            let hide = timed_rebuild(&logs, |logs| logs.set_containers(ContainerSelection::Only(vec![name]))).await;
            let show = timed_rebuild(&logs, |logs| logs.set_containers(before)).await;
            (hide, show)
        }
        None => (None, None),
    };

    let seconds_run = elapsed.as_secs_f64().max(0.001);
    let containers: Vec<Value> = statuses
        .iter()
        .map(|c| {
            // The rate over the time the container was actually delivering.
            let delivering = c.first_line_after.map(|after| (elapsed.saturating_sub(after)).as_secs_f64().max(0.001));
            json!({
                "name": &*c.info.name,
                "kind": format!("{:?}", c.info.kind).to_lowercase(),
                "container_state": container_state_label(&c.info.state),
                "restarts": c.info.restart_count,
                "selected": c.selected,
                "stream": state_label(&c.stream),
                "first_line_ms": c.first_line_after.map(ms),
                "lines_received": c.lines_received,
                "bytes_received": c.bytes_received,
                "lines_per_second": delivering.map(|secs| c.lines_received as f64 / secs),
                "lines_per_second_now": f64::from(c.lines_per_second),
                "lines_skipped": c.lines_skipped,
                "lines_truncated": c.lines_truncated,
                "lines_held": c.lines_held,
                "bytes_held": c.bytes_held,
                "reconnects": c.reconnects,
            })
        })
        .collect();
    let level_counts: serde_json::Map<String, Value> = Level::ALL
        .iter()
        .map(|level| {
            let name = if *level == Level::Unknown { "unknown".to_owned() } else { level.label().to_lowercase() };
            (name, levels[*level as usize].into())
        })
        .collect();
    Ok(json!({
        "seconds": seconds,
        "tail_lines": tail_lines,
        "pod_ms": pod_ms,
        "containers": containers,
        "totals": {
            "lines_received": stats.lines_received,
            "bytes_received": stats.bytes_received,
            "lines_per_second": stats.lines_received as f64 / seconds_run,
            "bytes_per_second": stats.bytes_received as f64 / seconds_run,
            "lines_skipped": stats.lines_skipped,
            "lines_evicted": stats.lines_evicted,
            "lines_pending": stats.lines_pending,
        },
        "store": {
            "lines_held": stats.lines_held,
            "bytes_held": stats.bytes_held,
            "peak_lines_held": peak_lines.max(stats.lines_held),
            "peak_bytes_held": peak_store.max(stats.bytes_held),
            "json_share": if lines == 0 { Value::Null } else { (json_lines as f64 / lines as f64).into() },
            "continuation_lines": continuations,
            "markers": markers,
            "levels": level_counts,
        },
        "frames": {
            "count": frames,
            "window_rows": WINDOW,
            "mean_ms": if frames == 0 { Value::Null } else { (ms(paint_total) / frames as f64).into() },
            "worst_ms": ms(paint_worst),
            "bytes_painted": painted_bytes,
        },
        "filters": {
            "lines_searched": searched,
            "substring_ms": search.map(ms),
            "substring_rows": search_rows,
            "substring_hits": search_hits,
            "min_level_ms": level.map(ms),
            "min_level_rows": level_rows,
            "clear_ms": clear.map(ms),
            "hide_containers_ms": hide.map(ms),
            "show_containers_ms": show.map(ms),
        },
        "memory": {
            "rss_before_bytes": rss_before,
            "rss_bytes": rss,
            "peak_rss_bytes": peak_rss,
        },
    }))
}

pub fn render_logs(out: &mut String, logs: &Value) {
    let mib = |value: &Value| {
        value.as_u64().map_or_else(|| "n/a".to_owned(), |b| format!("{:.1} MiB", b as f64 / 1_048_576.0))
    };
    let rate = |value: &Value| value.as_f64().map_or_else(|| "-".to_owned(), |rate| format!("{rate:.0}"));
    let containers = logs["containers"].as_array().cloned().unwrap_or_default();
    let _ = writeln!(
        out,
        "logs        {} containers, followed for {} s (tail {}); pod read in {} ms",
        containers.len(),
        num(&logs["seconds"]),
        num(&logs["tail_lines"]),
        num(&logs["pod_ms"])
    );
    for c in &containers {
        let _ = writeln!(
            out,
            "  {:<22} {:<9} {:<28} first line {:>8} ms  {:>9} lines  {:>8} lines/s (now {:>6})  {:>11} B  held {:>7}  skipped {:>6}  truncated {}  reconnects {}",
            num(&c["name"]),
            num(&c["kind"]),
            if c["selected"] == true { num(&c["stream"]) } else { format!("{} (not selected)", num(&c["stream"])) },
            num(&c["first_line_ms"]),
            num(&c["lines_received"]),
            rate(&c["lines_per_second"]),
            rate(&c["lines_per_second_now"]),
            num(&c["bytes_received"]),
            num(&c["lines_held"]),
            num(&c["lines_skipped"]),
            num(&c["lines_truncated"]),
            num(&c["reconnects"]),
        );
    }
    let totals = &logs["totals"];
    let _ = writeln!(
        out,
        "  total     {} lines, {} lines/s, {}/s; {} skipped (arrived faster than shown), {} evicted (over budget), {} pending",
        num(&totals["lines_received"]),
        rate(&totals["lines_per_second"]),
        mib(&json!(totals["bytes_per_second"].as_f64().unwrap_or(0.0) as u64)),
        num(&totals["lines_skipped"]),
        num(&totals["lines_evicted"]),
        num(&totals["lines_pending"]),
    );
    let store = &logs["store"];
    let _ = writeln!(
        out,
        "  store     {} lines in {} (peak {} lines, {}); {}% JSON, {} stack-trace lines, {} markers",
        num(&store["lines_held"]),
        mib(&store["bytes_held"]),
        num(&store["peak_lines_held"]),
        mib(&store["peak_bytes_held"]),
        store["json_share"].as_f64().map_or_else(|| "-".to_owned(), |share| format!("{:.0}", share * 100.0)),
        num(&store["continuation_lines"]),
        num(&store["markers"]),
    );
    let levels: Vec<String> = store["levels"]
        .as_object()
        .map(|levels| {
            levels.iter().filter(|(_, n)| n.as_u64() != Some(0)).map(|(level, n)| format!("{level} {n}")).collect()
        })
        .unwrap_or_default();
    let _ = writeln!(out, "  levels    {}", if levels.is_empty() { "-".to_owned() } else { levels.join(", ") });
    let frames = &logs["frames"];
    let _ = writeln!(
        out,
        "  frames    {} repaints of the last {} rows: mean {} ms, worst {} ms",
        num(&frames["count"]),
        num(&frames["window_rows"]),
        num(&frames["mean_ms"]),
        num(&frames["worst_ms"]),
    );
    let filters = &logs["filters"];
    let _ = writeln!(
        out,
        "  filters   over {} lines, live: substring {} ms ({} rows, {} hits); level >= warn {} ms ({} rows); clear {} ms; one container {} ms, all again {} ms",
        num(&filters["lines_searched"]),
        num(&filters["substring_ms"]),
        num(&filters["substring_rows"]),
        num(&filters["substring_hits"]),
        num(&filters["min_level_ms"]),
        num(&filters["min_level_rows"]),
        num(&filters["clear_ms"]),
        num(&filters["hide_containers_ms"]),
        num(&filters["show_containers_ms"]),
    );
    let memory = &logs["memory"];
    let _ = writeln!(
        out,
        "  memory    rss {} (before {}, peak {})",
        mib(&memory["rss_bytes"]),
        mib(&memory["rss_before_bytes"]),
        mib(&memory["peak_rss_bytes"]),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_are_namespace_and_pod() {
        assert_eq!(
            parse_target("kube-system/logs-nodes-green-0").expect("valid"),
            ("kube-system".into(), "logs-nodes-green-0".into())
        );
        for bad in ["", "pod", "/pod", "ns/", "ns/pod/log"] {
            assert!(parse_target(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_report_renders_without_any_log_text() {
        let report = json!({
            "seconds": 5, "tail_lines": 1000, "pod_ms": 12.5,
            "containers": [{
                "name": "opensearch", "kind": "regular", "selected": true, "stream": "streaming", "first_line_ms": 20.25,
                "lines_received": 1100, "bytes_received": 220_000, "lines_per_second": 20.4, "lines_per_second_now": 20.0,
                "lines_skipped": 0, "lines_truncated": 0, "lines_held": 1100, "bytes_held": 200_000, "reconnects": 0,
            }],
            "totals": {"lines_received": 1100, "bytes_received": 220_000, "lines_per_second": 220.0, "bytes_per_second": 44_000.0,
                "lines_skipped": 0, "lines_evicted": 0, "lines_pending": 0},
            "store": {"lines_held": 1100, "bytes_held": 2_097_152, "peak_lines_held": 1100, "peak_bytes_held": 2_097_152,
                "json_share": 0.5, "continuation_lines": 12, "markers": 0, "levels": {"info": 1000, "warn": 88, "error": 0}},
            "frames": {"count": 100, "window_rows": 60, "mean_ms": 0.05, "worst_ms": 0.4, "bytes_painted": 1},
            "filters": {"lines_searched": 1100, "substring_ms": 1.5, "substring_rows": 20, "substring_hits": 8,
                "min_level_ms": 0.5, "min_level_rows": 88, "clear_ms": 0.25, "hide_containers_ms": 0.25, "show_containers_ms": 0.25},
            "memory": {"rss_before_bytes": 104_857_600, "rss_bytes": 115_343_360, "peak_rss_bytes": 120_586_240},
        });
        let mut out = String::new();
        render_logs(&mut out, &report);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 8, "{out}");
        assert!(
            lines[0].starts_with("logs        1 containers, followed for 5 s (tail 1000); pod read in 12.50 ms"),
            "{out}"
        );
        assert!(
            lines[1].contains("opensearch") && lines[1].contains("streaming") && lines[1].contains("20 lines/s"),
            "{out}"
        );
        assert!(
            lines[3].contains("1100 lines in 2.0 MiB") && lines[3].contains("50% JSON, 12 stack-trace lines"),
            "{out}"
        );
        assert_eq!(lines[4], "  levels    info 1000, warn 88");
        assert!(lines[6].contains("substring 1.50 ms (20 rows, 8 hits)"), "{out}");
        assert!(lines[7].contains("rss 110.0 MiB (before 100.0 MiB, peak 115.0 MiB)"), "{out}");
    }
}
