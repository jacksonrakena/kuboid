// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! Throughput and memory of the log pipeline under a firehose, without a cluster: the same
//! code a `LogSession` runs behind its connections, driven through `LogBuffer`.
//!
//! Prints its measurements; run it optimised to get meaningful ones:
//!
//! ```text
//! cargo test -p kuboid-core --release --test logs_throughput -- --nocapture
//! ```

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use kuboid_core::logs::{Level, LogBuffer, LogFilter, LogLimits, RowKind, TextMode, TimestampStyle, write_timestamp};

const CONTAINERS: [&str; 6] =
    ["opensearch", "audit-forwarder", "security-proxy", "metrics-exporter", "log-shipper", "snapshot-agent"];
/// Share of the lines each container writes, in sixteenths: the audit forwarder is the firehose.
const SHARE: [u64; 6] = [3, 8, 2, 1, 1, 1];
const TOTAL_LINES: u64 = 1_200_000;
/// Lines fed between two commits: 40 ms of a pod writing 50,000 lines a second.
const LINES_PER_FLUSH: u64 = 2000;
const START: i64 = 1_800_000_000_000_000_000;

/// Line `k` of `container`, as the API server sends it with `timestamps=true`.
fn write_line(out: &mut String, container: usize, k: u64) {
    // Each container ticks at its own pace, so the merged view interleaves them.
    let ts = START + (k as i64) * 16_000_000 / SHARE[container] as i64 + container as i64 * 977;
    write_timestamp(out, ts, TimestampStyle::Rfc3339Nanos);
    out.push(' ');
    let h = k.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 20;
    let _ = match container {
        // log4j with a stack trace every 150 lines.
        0 => match k % 150 {
            140 => write!(
                out,
                "[2027-01-15T08:00:00,000][ERROR][o.o.a.b.TransportShardBulkAction] [node-0] [logs][{}] failed to execute bulk item (index) seq={k}",
                h % 6
            ),
            141 => write!(
                out,
                "org.opensearch.index.engine.VersionConflictEngineException: [{h:x}]: version conflict, required seqNo [{}]",
                h % 900
            ),
            142..=147 => write!(
                out,
                "\tat org.opensearch.index.engine.InternalEngine.index(InternalEngine.java:{}) ~[opensearch-2.19.1.jar:2.19.1]",
                800 + k % 150
            ),
            148 => write!(out, "Caused by: java.io.IOException: Connection reset by peer"),
            149 => write!(out, "\t... 23 more"),
            _ if h.is_multiple_of(40) => write!(
                out,
                "[2027-01-15T08:00:00,000][WARN ][o.o.m.j.JvmGcMonitorService] [node-0] [gc][{k}] overhead, spent [{}ms] collecting in the last [1s] seq={k}",
                300 + h % 600
            ),
            _ => write!(
                out,
                "[2027-01-15T08:00:00,000][INFO ][o.o.c.m.MetadataMappingService] [node-0] [logs-2027.01.15/{h:016x}] update_mapping [_doc] seq={k}"
            ),
        },
        // A wide JSON record per event.
        1 => write!(
            out,
            r#"{{"ts":"2027-01-15T08:00:00.000000Z","level":"{}","logger":"audit.forwarder","msg":"{}","seq":{k},"category":"INDEX_EVENT","user":"svc-ingest-{}","index":"logs-2027.01.15","shard":{},"bytes":{},"took_ms":{},"node":"logs-nodes-green-0","trace_id":"{h:016x}"}}"#,
            if h.is_multiple_of(50) { "warn" } else { "info" },
            if h.is_multiple_of(50) { "audit event delayed" } else { "audit event forwarded" },
            h % 12,
            h % 6,
            64 + h % 8000,
            h % 40
        ),
        2 => write!(
            out,
            r#"{{"@timestamp":"2027-01-15T08:00:00.000Z","log.level":"{}","message":"request proxied","ecs.version":"1.2.0","seq":{k},"http":{{"request":{{"method":"POST"}},"response":{{"status_code":{}}}}},"url.path":"/_bulk","event.duration":{}}}"#,
            if h.is_multiple_of(90) { "ERROR" } else { "INFO" },
            if h.is_multiple_of(90) { 503 } else { 200 },
            1000 * (1 + h % 90_000)
        ),
        3 => write!(
            out,
            "ts=2027-01-15T08:00:00.000Z caller=collector.go:{} level=info msg=\"Scrape complete\" duration_seconds=0.{:03} seq={k}",
            100 + h % 200,
            h % 1000
        ),
        4 => write!(
            out,
            "\x1b[1m[\x1b[0m2027/01/15 08:00:00\x1b[1m]\x1b[0m [\x1b[92m info\x1b[0m] [output:opensearch:opensearch.0] HTTP status=200 URI=/_bulk, flushed {} records seq={k}",
            1 + h % 2000
        ),
        _ => write!(
            out,
            r#"{{"level":30,"time":1800000000000,"pid":17,"hostname":"logs-nodes-green-0","name":"snapshot-agent","msg":"snapshot status checked","seq":{k},"state":"SUCCESS"}}"#
        ),
    };
    out.push('\n');
}

struct Timed {
    best: Duration,
    rows: usize,
    hits: usize,
}

/// Applies `filter` three times and keeps the fastest rebuild.
fn time_filter(buffer: &mut LogBuffer, filter: &LogFilter) -> Timed {
    let mut best = Duration::MAX;
    for _ in 0..3 {
        buffer.set_filter(LogFilter::default()).expect("valid");
        let started = Instant::now();
        buffer.set_filter(filter.clone()).expect("valid");
        best = best.min(started.elapsed());
    }
    let view = buffer.view();
    let snapshot = view.snapshot();
    Timed { best, rows: snapshot.len(), hits: snapshot.hit_count() }
}

#[test]
fn a_million_lines_through_the_pipeline() {
    let limits = LogLimits::default();
    let mut buffer = LogBuffer::new(&CONTAINERS, limits);
    let view = buffer.view();
    let mut next = [0u64; 6];
    let mut chunk = String::with_capacity(1 << 20);
    let (mut fed_lines, mut fed_bytes) = (0u64, 0u64);
    let (mut busy, mut peak_bytes, mut peak_lines) = (Duration::ZERO, 0usize, 0usize);
    let (mut slowest_commit, mut commits) = (Duration::ZERO, 0u32);

    while fed_lines < TOTAL_LINES {
        for (container, next) in next.iter_mut().enumerate() {
            // Generating the input is not what is being measured.
            chunk.clear();
            for _ in 0..LINES_PER_FLUSH * SHARE[container] / 16 {
                write_line(&mut chunk, container, *next);
                *next += 1;
                fed_lines += 1;
            }
            fed_bytes += chunk.len() as u64;
            let started = Instant::now();
            // As from a socket: in pieces that end anywhere.
            for piece in chunk.as_bytes().chunks(16 * 1024 - 7) {
                buffer.feed(container, piece);
            }
            busy += started.elapsed();
        }
        let started = Instant::now();
        buffer.commit();
        let took = started.elapsed();
        busy += took;
        slowest_commit = slowest_commit.max(took);
        commits += 1;
        let snapshot = view.snapshot();
        peak_bytes = peak_bytes.max(snapshot.bytes_held());
        peak_lines = peak_lines.max(snapshot.total_lines());
    }

    let received: u64 = (0..6).map(|c| buffer.lines_received(c)).sum();
    let skipped: u64 = (0..6).map(|c| buffer.lines_skipped(c)).sum();
    assert_eq!(received, fed_lines);
    assert_eq!(skipped, 0, "committing every {LINES_PER_FLUSH} lines never overflows an inbox");
    let (held, json, continuations, quiet) = {
        let snapshot = view.snapshot();
        let rows = || snapshot.rows(0..snapshot.len());
        assert!(rows().zip(rows().skip(1)).all(|(a, b)| a.timestamp <= b.timestamp), "rows are in time order");
        assert!(rows().all(|row| !row.text.contains('\u{1b}')));
        (
            snapshot.len(),
            rows().filter(|row| row.json).count(),
            rows().filter(|row| row.kind == RowKind::Continuation).count(),
            rows().filter(|row| row.container >= 3).count(),
        )
    };
    assert_eq!(buffer.lines_evicted() + held as u64, fed_lines, "every line is either held or was evicted");
    assert!(peak_lines <= limits.max_lines + 2 * LINES_PER_FLUSH as usize, "{peak_lines} lines held at the peak");
    assert!(peak_bytes <= limits.max_bytes + (4 << 20), "{peak_bytes} bytes held at the peak");
    assert!(held >= limits.max_lines * 3 / 4, "{held} lines held at the end");
    // The firehose does not push the quiet containers out: they keep a fair share.
    assert!(quiet >= held / 8, "{quiet} of {held} lines are from the three quiet containers");

    let seconds = busy.as_secs_f64();
    println!(
        "--- log pipeline: {fed_lines} lines ({} MiB) from 6 containers, committed every {LINES_PER_FLUSH} lines",
        fed_bytes >> 20
    );
    println!(
        "ingest: {:.2} s busy = {:.0} lines/s, {:.0} MiB/s; slowest of {commits} commits {:.2} ms",
        seconds,
        fed_lines as f64 / seconds,
        fed_bytes as f64 / seconds / (1 << 20) as f64,
        slowest_commit.as_secs_f64() * 1e3
    );
    println!(
        "store: peak {:.1} MiB for {peak_lines} lines; at the end {held} lines ({:.0}% JSON, {continuations} stack-trace lines), {} evicted",
        peak_bytes as f64 / (1 << 20) as f64,
        100.0 * json as f64 / held as f64,
        buffer.lines_evicted()
    );

    let text = |text: &str| LogFilter { text: text.to_owned(), ..LogFilter::default() };
    let cases = [
        ("substring, frequent (\"forwarded\")", text("forwarded")),
        ("substring, rare (\"audit event delayed\")", text("audit event delayed")),
        ("substring, no match", text("no line says this")),
        (
            "substring, case-sensitive (\"Connection reset\")",
            LogFilter { case_sensitive: true, ..text("Connection reset") },
        ),
        ("regex (took_ms\":3\\d\\b)", LogFilter { regex: true, ..text(r#"took_ms":3\d\b"#) }),
        ("highlight (\"timeout\")", LogFilter { mode: TextMode::Highlight, ..text("timeout") }),
        ("level >= warn", LogFilter { min_level: Some(Level::Warn), ..LogFilter::default() }),
    ];
    for (name, filter) in &cases {
        let timed = time_filter(&mut buffer, filter);
        println!(
            "filter rebuild over {held} lines, {name}: {:.2} ms -> {} rows, {} hits",
            timed.best.as_secs_f64() * 1e3,
            timed.rows,
            timed.hits
        );
        if cfg!(not(debug_assertions)) {
            assert!(timed.best < Duration::from_millis(250), "{name} took {:?}", timed.best);
        }
    }
    let rare = time_filter(&mut buffer, &cases[1].1);
    assert!(rare.hits > 500 && rare.rows == rare.hits, "{} rows, {} hits", rare.rows, rare.hits);
    let trace = time_filter(&mut buffer, &cases[3].1);
    // A match inside a stack trace shows the whole record: ten lines for each hit.
    assert_eq!(trace.rows, trace.hits * 10, "{} rows, {} hits", trace.rows, trace.hits);

    // With a filter in place, new lines cost no more than without: the index is extended.
    buffer.set_filter(cases[1].1.clone()).expect("valid");
    let started = Instant::now();
    let mut more = 0u64;
    for _ in 0..50 {
        for (container, next) in next.iter_mut().enumerate() {
            chunk.clear();
            for _ in 0..LINES_PER_FLUSH * SHARE[container] / 16 {
                write_line(&mut chunk, container, *next);
                *next += 1;
                more += 1;
            }
            buffer.feed(container, chunk.as_bytes());
        }
        buffer.commit();
    }
    let filtered = started.elapsed().as_secs_f64();
    println!("ingest with a text filter active (generation included): {:.0} lines/s", more as f64 / filtered);
    let snapshot = view.snapshot();
    assert!(snapshot.rows(0..snapshot.len()).all(|row| row.hit && row.text.contains("audit event delayed")));

    if cfg!(not(debug_assertions)) {
        assert!(fed_lines as f64 / seconds > 500_000.0, "{:.0} lines/s", fed_lines as f64 / seconds);
        assert!(slowest_commit < Duration::from_millis(100), "{slowest_commit:?}");
    }
}
