//! `--metrics`: polls the cluster's resource metrics API (`metrics.k8s.io`) the way the pods
//! table and the nodes table do, and reports what that costs. Only states, counts, sizes
//! and timings are printed: never a name or a value of anyone's workload.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use kuboid_core::metrics::{MetricsDemand, MetricsState, Support};
use kuboid_core::model::ViewSpec;
use kuboid_core::session::Session;
use kuboid_core::types::ResourceType;
use serde_json::{Value, json};

use crate::{current_rss, find_type, list_table, ms, num, peak_rss};

/// How long the first answer of every demand is waited for, whatever `--seconds` says.
const FIRST_ANSWER_DEADLINE: Duration = Duration::from_secs(90);

fn support(support: Support) -> &'static str {
    match support {
        Support::Unknown => "unknown",
        Support::Served => "served",
        Support::NotServed => "not served",
    }
}

/// A content-free description of a demand's state: no server message, which may name things.
fn state_label(state: &MetricsState) -> String {
    match state {
        MetricsState::Error(error) | MetricsState::Stale { error: Some(error), .. } => match error.status {
            Some(status) => format!("{} ({:?}, HTTP {status})", state.name(), error.kind),
            None => format!("{} ({:?})", state.name(), error.kind),
        },
        other => other.name().to_owned(),
    }
}

fn settled(state: &MetricsState) -> bool {
    !matches!(state, MetricsState::Loading | MetricsState::Unknown)
}

pub async fn probe_metrics(
    session: &Session,
    types: &[ResourceType],
    namespace: Option<&str>,
    seconds: u64,
) -> Result<Value> {
    // The table the numbers are joined to: every pod, listed once.
    let pods_type = find_type(types, "pods").ok_or_else(|| anyhow!("the cluster does not serve pods"))?;
    let (list, _watch, model) = list_table(session, pods_type).await;
    let in_scope = |row_namespace: Option<&str>| namespace.is_none_or(|wanted| row_namespace == Some(wanted));
    let rows_in_scope = model.rows().iter().filter(|row| in_scope(row.namespace.as_deref())).count();

    let store = session.metrics();
    let availability = store.availability();
    let pods_demand = match namespace {
        Some(namespace) => MetricsDemand::NamespacePods(namespace.into()),
        None => MetricsDemand::AllPods,
    };
    let demands = vec![pods_demand.clone(), MetricsDemand::AllNodes];
    let rss_before = current_rss();
    let started = Instant::now();
    let mut sub = store.subscribe(demands.clone());

    // Until every demand has an answer (or a refusal), then for the rest of --seconds.
    let mut notifications = 0u64;
    let mut first_answer = None;
    let run_for = Duration::from_secs(seconds);
    loop {
        let all_settled = demands.iter().all(|demand| settled(&store.state(demand)));
        if all_settled && first_answer.is_none() {
            first_answer = Some(started.elapsed());
        }
        let elapsed = started.elapsed();
        let deadline = if all_settled { run_for } else { run_for.max(FIRST_ANSWER_DEADLINE) };
        let Some(left) = deadline.checked_sub(elapsed).filter(|left| !left.is_zero()) else { break };
        match tokio::time::timeout(left, sub.changed()).await {
            Ok(true) => notifications += 1,
            Ok(false) => break,
            Err(_) => {}
        }
    }
    let watched = started.elapsed();
    let stats = store.stats();

    // What a table does when it paints: one lookup per row.
    let samples = store.pods(&pods_demand);
    let lookup_started = Instant::now();
    let mut hits = 0usize;
    if let Some(samples) = &samples {
        for row in model.rows() {
            if let Some(row_namespace) = &row.namespace
                && samples.get(row_namespace, &row.name).is_some()
            {
                hits += 1;
            }
        }
    }
    let lookups = lookup_started.elapsed();

    // And when the user sorts by CPU: a key from outside the model.
    let plain_started = Instant::now();
    let plain_rows = model.compute_view(&ViewSpec::default()).len();
    let plain = plain_started.elapsed();
    let sort_started = Instant::now();
    let sorted = model.compute_view_by(
        &ViewSpec::default(),
        &|row| {
            let samples = samples.as_ref()?;
            Some(samples.get(row.namespace.as_deref()?, &row.name)?.usage.cpu_nanos)
        },
        true,
    );
    let sort = sort_started.elapsed();

    let demand_reports: Vec<Value> = stats
        .demands
        .iter()
        .map(|demand| {
            let cost = demand.last_request + demand.last_decode;
            json!({
                // The demand's kind only: a namespace's name stays out of the report.
                "demand": match demand.demand {
                    MetricsDemand::AllPods => "all pods",
                    MetricsDemand::NamespacePods(_) => "pods of one namespace",
                    MetricsDemand::AllNodes => "all nodes",
                    _ => "other",
                },
                "state": state_label(&demand.state),
                "requests": demand.requests,
                "last_bytes": demand.last_bytes,
                "last_request_ms": ms(demand.last_request),
                "last_decode_ms": ms(demand.last_decode),
                "interval_s": demand.interval.as_secs_f64(),
                // Share of wall time one poll per interval takes.
                "duty_percent": if demand.interval.is_zero() { 0.0 } else {
                    (cost.as_secs_f64() / demand.interval.as_secs_f64() * 10_000.0).round() / 100.0
                },
                "bytes_per_second": if demand.interval.is_zero() { 0.0 } else {
                    (demand.last_bytes as f64 / demand.interval.as_secs_f64()).round()
                },
                "samples": demand.samples,
            })
        })
        .collect();

    Ok(json!({
        "availability": {"pods": support(availability.pods), "nodes": support(availability.nodes)},
        "scope": if namespace.is_some() { "one namespace" } else { "cluster" },
        "pods_list": list.json(),
        "table_rows": model.len(),
        "table_rows_in_scope": rows_in_scope,
        "seconds": (watched.as_secs_f64() * 100.0).round() / 100.0,
        "first_answer_ms": first_answer.map(ms),
        "notifications": notifications,
        "demands": demand_reports,
        "requests": stats.requests,
        "bytes": stats.bytes,
        "errors": stats.errors,
        "held": {"pods": stats.pods_held, "containers": stats.containers_held, "nodes": stats.nodes_held},
        "join": {"rows": model.len(), "with_sample": hits, "ms": ms(lookups)},
        "sort_by_cpu": {"rows": sorted.len(), "ms": ms(sort), "default_order_rows": plain_rows, "default_order_ms": ms(plain)},
        "memory": {
            "rss_before_bytes": rss_before,
            "rss_bytes": current_rss(),
            "peak_rss_bytes": peak_rss(),
        },
    }))
}

pub fn render_metrics(out: &mut String, metrics: &Value) {
    let mib = |value: &Value| {
        value.as_u64().map_or_else(|| "n/a".to_owned(), |b| format!("{:.1} MiB", b as f64 / 1_048_576.0))
    };
    let _ = writeln!(
        out,
        "metrics     pods {}, nodes {} ({}); polled for {} s, first answers after {} ms, {} notifications",
        num(&metrics["availability"]["pods"]),
        num(&metrics["availability"]["nodes"]),
        num(&metrics["scope"]),
        num(&metrics["seconds"]),
        num(&metrics["first_answer_ms"]),
        num(&metrics["notifications"]),
    );
    for demand in metrics["demands"].as_array().into_iter().flatten() {
        let _ = writeln!(
            out,
            "  {:<22} {:<12} {:>3} requests  last {:>10} B  request {:>9} ms  decode {:>8} ms  every {:>6} s  {:>5} % of wall time  {:>9} B/s  {:>6} samples",
            num(&demand["demand"]),
            num(&demand["state"]),
            num(&demand["requests"]),
            num(&demand["last_bytes"]),
            num(&demand["last_request_ms"]),
            num(&demand["last_decode_ms"]),
            num(&demand["interval_s"]),
            num(&demand["duty_percent"]),
            num(&demand["bytes_per_second"]),
            num(&demand["samples"]),
        );
    }
    let _ = writeln!(
        out,
        "  total       {} requests, {} B, {} errors; held: {} pods ({} containers), {} nodes",
        num(&metrics["requests"]),
        num(&metrics["bytes"]),
        num(&metrics["errors"]),
        num(&metrics["held"]["pods"]),
        num(&metrics["held"]["containers"]),
        num(&metrics["held"]["nodes"]),
    );
    let _ = writeln!(
        out,
        "  join        {} table rows looked up in {} ms, {} with a sample",
        num(&metrics["join"]["rows"]),
        num(&metrics["join"]["ms"]),
        num(&metrics["join"]["with_sample"]),
    );
    let _ = writeln!(
        out,
        "  sort by CPU {} rows in {} ms (default order: {} ms)",
        num(&metrics["sort_by_cpu"]["rows"]),
        num(&metrics["sort_by_cpu"]["ms"]),
        num(&metrics["sort_by_cpu"]["default_order_ms"]),
    );
    let _ = writeln!(
        out,
        "  memory      RSS {} before polling, {} after, peak {}",
        mib(&metrics["memory"]["rss_before_bytes"]),
        mib(&metrics["memory"]["rss_bytes"]),
        mib(&metrics["memory"]["peak_rss_bytes"]),
    );
}
