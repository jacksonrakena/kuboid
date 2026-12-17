//! `kuboid-probe`: a headless benchmark and diagnostic CLI for the Kuboid engine.
//!
//! It drives exactly the path the UI uses — provider → `Session::connect` → `discover` →
//! `watch_table` → `TableModel` → `compute_view` — and prints how long each step took, how much
//! data moved and how much memory the process ended up holding.
//!
//! The session is always closed (which runs the provider's credential cleanup), whether the
//! run finishes, fails or is interrupted with Ctrl-C.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use futures::StreamExt as _;
use kuboid_core::kubeconfig::KubeconfigProvider;
use kuboid_core::mock::MockProvider;
use kuboid_core::model::{SortKey, TableModel, ViewSpec};
use kuboid_core::object::{ObjectEvent, YamlOptions, to_yaml};
use kuboid_core::provider::{ClusterEntry, ClusterProvider, ConnectRequest, ProviderRegistry, ProviderState};
use kuboid_core::session::Session;
use kuboid_core::types::{
    ApiError, ApiErrorKind, EngineStats, ObjectRef, ResourceType, Scope, StoreEvent, TableQuery, WatchStatus,
};
use kuboid_core::watch::TableWatch;
use serde_json::{Value, json};
use tokio::runtime::Handle;

mod logs;
mod metrics;

const USAGE: &str = "\
Usage: kuboid-probe [--provider demo|kubeconfig|kitt] [--cluster <entry id or title>]
                    [--option key=value ...] [--type <plural> ...] [--all-types]
                    [--object <namespace>/<name>|<name>|first] [--seconds N] [--json]
                    [--logs <namespace>/<pod> [--container <name> ...] [--tail N]]
                    [--metrics [--metrics-namespace <namespace>]]

Without --cluster the provider's entries are listed. With it, the probe connects, runs API
discovery, lists and watches each --type (default: pods, deployments, nodes, namespaces,
events, configmaps) and reports timings, sizes and memory. --all-types additionally lists
every listable type, eight at a time.

With --object (and exactly one --type) the probe instead exercises the detail path for one
object: GET, YAML rendering, its related Events, and a single-object watch for --seconds.
<name> alone addresses a cluster-scoped object; `first` takes the first row of the type's
list. Only sizes, counts and timings are printed, never the object's content or name.

With --logs the probe instead follows the logs of one pod for --seconds, the way the Logs tab
does: every container (or each --container), the last --tail lines of each (default 1000)
and then whatever is written. It reports lines per second per container, the time to the
first line, lines skipped and evicted, what the store holds, how long filters take over the
full store and the share of JSON lines. Only counts, rates, timings and sizes are printed,
never a line of the log.

With --metrics the probe instead polls the resource metrics API (metrics.k8s.io) for
--seconds, the way the pods and nodes tables do: every pod (or the pods of
--metrics-namespace) and every node, at the app's own intervals. It lists the pods table
once and reports whether the API is served, each poll's size, request and decode time, what
share of wall time polling takes, what is held, how long joining the samples to every table
row and sorting the table by CPU take, and memory. Only states, counts, sizes and timings
are printed, never a name or a usage value.";

const DEFAULT_TYPES: [&str; 6] = ["pods", "deployments", "nodes", "namespaces", "events", "configmaps"];
/// Concurrent lists during `--all-types`.
const WALK_CONCURRENCY: usize = 8;
/// A type that has not finished listing after this long is reported as a timeout.
const LIST_DEADLINE: Duration = Duration::from_secs(120);
/// How often the watch phase drains its tables — about one UI frame.
const FRAME: Duration = Duration::from_millis(16);

/// The only KITT access level this tool will ever request.
const KITT_LEVEL_KEY: &str = "access-level";
const KITT_READ: &str = "read";

// ---------------------------------------------------------------------------------------------
// Arguments
// ---------------------------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
struct Args {
    provider: String,
    cluster: Option<String>,
    options: Vec<(Arc<str>, Arc<str>)>,
    types: Vec<String>,
    all_types: bool,
    /// `--object`: probe one object of the single `--type` instead of the tables.
    object: Option<String>,
    /// `--logs`: follow the logs of this `<namespace>/<pod>` instead of the tables.
    logs: Option<String>,
    /// `--container`: the containers `--logs` reads (all when empty).
    containers: Vec<String>,
    /// `--tail`: lines of history `--logs` fetches per container.
    tail: Option<u32>,
    /// `--metrics`: poll resource metrics instead of the tables.
    metrics: bool,
    /// `--metrics-namespace`: poll the pods of this namespace instead of all of them.
    metrics_namespace: Option<String>,
    seconds: u64,
    json: bool,
}

impl Args {
    fn parse(args: impl IntoIterator<Item = String>) -> Result<Option<Args>> {
        let mut parsed = Args {
            provider: "demo".to_owned(),
            cluster: None,
            options: Vec::new(),
            types: Vec::new(),
            all_types: false,
            object: None,
            logs: None,
            containers: Vec::new(),
            tail: None,
            metrics: false,
            metrics_namespace: None,
            seconds: 5,
            json: false,
        };
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            let mut value = || args.next().ok_or_else(|| anyhow!("{flag} needs a value"));
            match flag.as_str() {
                "-h" | "--help" => return Ok(None),
                "--provider" => parsed.provider = value()?,
                "--cluster" => parsed.cluster = Some(value()?),
                "--option" => {
                    let option = value()?;
                    let (key, choice) =
                        option.split_once('=').ok_or_else(|| anyhow!("--option expects key=value, got {option:?}"))?;
                    parsed.options.push((key.into(), choice.into()));
                }
                "--type" => parsed.types.push(value()?),
                "--all-types" => parsed.all_types = true,
                "--object" => parsed.object = Some(value()?),
                "--logs" => parsed.logs = Some(value()?),
                "--container" => parsed.containers.push(value()?),
                "--tail" => {
                    let tail = value()?;
                    parsed.tail = Some(tail.parse().map_err(|_| anyhow!("--tail expects a number, got {tail:?}"))?);
                }
                "--seconds" => {
                    let seconds = value()?;
                    parsed.seconds =
                        seconds.parse().map_err(|_| anyhow!("--seconds expects a number, got {seconds:?}"))?;
                }
                "--metrics" => parsed.metrics = true,
                "--metrics-namespace" => parsed.metrics_namespace = Some(value()?),
                "--json" => parsed.json = true,
                other => bail!("unknown argument {other:?}"),
            }
        }
        parsed.enforce_kitt_read_only()?;
        if let Some(object) = &parsed.object {
            if object.is_empty() {
                bail!("--object expects <namespace>/<name>, <name> or `first`");
            }
            if parsed.types.len() != 1 || parsed.all_types {
                bail!("--object needs exactly one --type and cannot be combined with --all-types");
            }
        }
        match &parsed.logs {
            Some(target) => {
                logs::parse_target(target)?;
                if parsed.object.is_some() || parsed.all_types || !parsed.types.is_empty() {
                    bail!("--logs cannot be combined with --type, --all-types or --object");
                }
            }
            None if !parsed.containers.is_empty() || parsed.tail.is_some() => {
                bail!("--container and --tail only apply to --logs");
            }
            None => {}
        }
        if parsed.metrics {
            if parsed.logs.is_some() || parsed.object.is_some() || parsed.all_types || !parsed.types.is_empty() {
                bail!("--metrics cannot be combined with --type, --all-types, --object or --logs");
            }
            if parsed.metrics_namespace.as_deref() == Some("") {
                bail!("--metrics-namespace expects a namespace");
            }
        } else if parsed.metrics_namespace.is_some() {
            bail!("--metrics-namespace only applies to --metrics");
        }
        Ok(Some(parsed))
    }

    /// KITT sessions opened by this tool are read-only, full stop: any other access level is
    /// refused here, before a provider exists and long before the KITT CLI could be called,
    /// and `read` is pinned explicitly so no default can ever pick something else.
    fn enforce_kitt_read_only(&mut self) -> Result<()> {
        if self.provider != "kitt" {
            return Ok(());
        }
        if let Some((_, level)) =
            self.options.iter().find(|(key, level)| &**key == KITT_LEVEL_KEY && &**level != KITT_READ)
        {
            bail!("refusing KITT access level {level:?}: kuboid-probe only ever connects with \"{KITT_READ}\"");
        }
        if !self.options.iter().any(|(key, _)| &**key == KITT_LEVEL_KEY) {
            self.options.push((KITT_LEVEL_KEY.into(), KITT_READ.into()));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------------------------

struct Providers {
    registry: ProviderRegistry,
    #[cfg(feature = "kitt")]
    kitt: Arc<kuboid_kitt::KittProvider>,
}

impl Providers {
    fn new(rt: &Handle) -> Providers {
        let mut registry = ProviderRegistry::new();
        registry.register(Arc::new(MockProvider::new(rt.clone())));
        registry.register(Arc::new(KubeconfigProvider::new(rt.clone())));
        #[cfg(feature = "kitt")]
        let kitt = {
            // The default policy offers `read` only; KUBOID_KITT_ALLOW_LEVELS is deliberately
            // not consulted by this tool.
            let provider =
                kuboid_kitt::KittProvider::new(rt.clone()).with_policy(kuboid_kitt::AccessPolicy::parse(None));
            let provider = Arc::new(provider);
            registry.register(provider.clone());
            provider
        };
        Providers {
            registry,
            #[cfg(feature = "kitt")]
            kitt,
        }
    }

    fn get(&self, id: &str) -> Result<&Arc<dyn ClusterProvider>> {
        self.registry.get(id).ok_or_else(|| {
            let known: Vec<&str> = self.registry.providers().iter().map(|p| p.id()).collect();
            let hint = if id == "kitt" { " (build with `--features kitt`)" } else { "" };
            anyhow!("unknown provider {id:?}{hint}; available: {}", known.join(", "))
        })
    }

    /// Removes every credential a provider may still hold. Idempotent.
    async fn cleanup(&self) {
        #[cfg(feature = "kitt")]
        self.kitt.cleanup_all().await;
    }
}

// ---------------------------------------------------------------------------------------------
// Measurements
// ---------------------------------------------------------------------------------------------

fn ms(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 100_000.0).round() / 100.0
}

/// The outcome of bringing one table to its first complete list.
struct ListReport {
    ty: ResourceType,
    first_page: Option<Duration>,
    list_done: Option<Duration>,
    rows: usize,
    columns: usize,
    /// Bytes the session received while this list ran; `None` when other lists ran alongside
    /// and the session-wide counter cannot be attributed.
    bytes: Option<u64>,
    pages: usize,
    peak_batch: usize,
    error: Option<ApiError>,
}

impl ListReport {
    fn json(&self) -> Value {
        json!({
            "type": self.ty.key.to_string(),
            "first_page_ms": self.first_page.map(ms),
            "list_done_ms": self.list_done.map(ms),
            "rows": self.rows,
            "columns": self.columns,
            "bytes": self.bytes,
            "pages": self.pages,
            "peak_batch_rows": self.peak_batch,
            "error": self.error.as_ref().map(|e| json!({"kind": format!("{:?}", e.kind), "status": e.status, "message": e.message})),
        })
    }
}

/// Lists `ty` into a fresh model and leaves the watch running.
async fn list_table(session: &Session, ty: &ResourceType) -> (ListReport, TableWatch, TableModel) {
    let bytes_before = session.stats().bytes_received;
    let started = Instant::now();
    let mut watch = session.watch_table(ty, Scope::All, TableQuery::default());
    let mut model = TableModel::new();
    let mut report = ListReport {
        ty: ty.clone(),
        first_page: None,
        list_done: None,
        rows: 0,
        columns: 0,
        bytes: None,
        pages: 0,
        peak_batch: 0,
        error: None,
    };
    let listed = async {
        while report.list_done.is_none() && report.error.is_none() {
            let Some(batch) = watch.next_batch().await else {
                report.error.get_or_insert_with(|| ApiError::new(ApiErrorKind::Other, None, "the watch ended"));
                break;
            };
            for event in &batch {
                match event {
                    StoreEvent::Upsert(rows) => {
                        report.first_page.get_or_insert_with(|| started.elapsed());
                        report.pages += 1;
                        report.peak_batch = report.peak_batch.max(rows.len());
                    }
                    StoreEvent::ListDone => report.list_done = Some(started.elapsed()),
                    StoreEvent::Status(WatchStatus::Failed(error)) => report.error = Some(error.clone()),
                    _ => {}
                }
            }
            model.apply(batch);
        }
    };
    if tokio::time::timeout(LIST_DEADLINE, listed).await.is_err() {
        let message = format!("no complete list within {}s", LIST_DEADLINE.as_secs());
        report.error = Some(ApiError::new(ApiErrorKind::Timeout, None, message));
    }
    report.rows = model.len();
    report.columns = model.columns().len();
    report.bytes = Some(session.stats().bytes_received.saturating_sub(bytes_before));
    (report, watch, model)
}

struct WatchReport {
    seconds: f64,
    /// Events the server sent, across all tables.
    server_events: u64,
    /// Coalesced batches handed to the consumer, and the row changes in them.
    batches: u64,
    row_changes: u64,
    peak_batch: usize,
    /// Longest time one frame spent applying batches to the models.
    worst_apply: Duration,
}

impl WatchReport {
    fn json(&self) -> Value {
        json!({
            "seconds": self.seconds,
            "server_events": self.server_events,
            "server_events_per_second": self.server_events as f64 / self.seconds,
            "batches": self.batches,
            "row_changes": self.row_changes,
            "row_changes_per_second": self.row_changes as f64 / self.seconds,
            "peak_batch_rows": self.peak_batch,
            "worst_apply_ms": ms(self.worst_apply),
        })
    }
}

/// Keeps every table live for `seconds`, draining once per frame like the UI does.
async fn watch_phase(session: &Session, tables: &mut [(TableWatch, TableModel)], seconds: u64) -> WatchReport {
    let events_before = session.stats().watch_events;
    let started = Instant::now();
    let mut report = WatchReport {
        seconds: 0.0,
        server_events: 0,
        batches: 0,
        row_changes: 0,
        peak_batch: 0,
        worst_apply: Duration::ZERO,
    };
    while started.elapsed() < Duration::from_secs(seconds) {
        tokio::time::sleep(FRAME).await;
        let frame = Instant::now();
        for (watch, model) in tables.iter_mut() {
            while let Some(batch) = watch.try_next_batch() {
                let changes: usize = batch
                    .iter()
                    .map(|event| match event {
                        StoreEvent::Upsert(rows) => rows.len(),
                        StoreEvent::Remove(uids) => uids.len(),
                        _ => 0,
                    })
                    .sum();
                report.batches += 1;
                report.row_changes += changes as u64;
                report.peak_batch = report.peak_batch.max(changes);
                model.apply(batch);
            }
        }
        report.worst_apply = report.worst_apply.max(frame.elapsed());
    }
    report.seconds = started.elapsed().as_secs_f64();
    report.server_events = session.stats().watch_events.saturating_sub(events_before);
    report
}

/// Times `compute_view` for the filters and every sort the UI offers on this table.
fn view_timings(model: &TableModel) -> Vec<(String, usize, Duration)> {
    let mut timings = Vec::new();
    let mut time = |label: String, spec: ViewSpec| {
        let started = Instant::now();
        let rows = model.compute_view(&spec).len();
        timings.push((label, rows, started.elapsed()));
    };
    time("default order".to_owned(), ViewSpec::default());
    // A needle that matches some rows but not all: the start of some row's name.
    let needle: String =
        model.rows().get(model.len() / 2).map(|row| row.name.chars().take(4).collect()).unwrap_or_default();
    time(format!("filter {needle:?}"), ViewSpec { text: needle.clone(), ..ViewSpec::default() });
    time(format!("filter {needle:?} + cells"), ViewSpec { text: needle, search_cells: true, ..ViewSpec::default() });
    let namespaces = model.namespaces();
    if namespaces.len() > 1 {
        let chosen = namespaces.iter().step_by(10).map(|(ns, _)| ns.clone()).collect();
        time(
            "namespace filter (every 10th)".to_owned(),
            ViewSpec { namespaces: Some(Arc::new(chosen)), ..ViewSpec::default() },
        );
    }
    let mut keys = vec![
        ("Name".to_owned(), SortKey::Name),
        ("Namespace".to_owned(), SortKey::Namespace),
        ("Age".to_owned(), SortKey::Age),
    ];
    keys.extend(
        model
            .columns()
            .iter()
            .enumerate()
            .map(|(index, column)| (format!("column {}", column.name), SortKey::Column(index))),
    );
    for (label, sort_key) in keys {
        for (direction, descending) in [("asc", false), ("desc", true)] {
            time(
                format!("sort {label} {direction}"),
                ViewSpec { sort: Some((sort_key, descending)), ..ViewSpec::default() },
            );
        }
    }
    timings
}

fn views_json(timings: &[(String, usize, Duration)]) -> Value {
    timings.iter().map(|(label, rows, took)| json!({"view": label, "rows": rows, "ms": ms(*took)})).collect()
}

/// Lists every listable type, [`WALK_CONCURRENCY`] at a time, dropping each watch once listed.
async fn walk_all_types(session: &Session, types: &[ResourceType]) -> (Vec<ListReport>, Duration) {
    let started = Instant::now();
    let reports = futures::stream::iter(types.iter().filter(|ty| ty.listable()))
        .map(|ty| async move {
            let mut report = list_table(session, ty).await.0;
            report.bytes = None;
            report
        })
        .buffer_unordered(WALK_CONCURRENCY)
        .collect()
        .await;
    (reports, started.elapsed())
}

fn walk_json(reports: &[ListReport], took: Duration) -> Value {
    let ok: Vec<&ListReport> = reports.iter().filter(|r| r.error.is_none()).collect();
    let top = |key: fn(&ListReport) -> u128| {
        let mut sorted = ok.clone();
        sorted.sort_by_key(|r| std::cmp::Reverse(key(r)));
        sorted.iter().take(5).map(|r| r.json()).collect::<Vec<_>>()
    };
    let mut failures: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for report in reports {
        if let Some(error) = &report.error {
            failures.entry(format!("{:?}", error.kind)).or_default().push(report.ty.key.to_string());
        }
    }
    json!({
        "types": reports.len(),
        "listed": ok.len(),
        "rows": ok.iter().map(|r| r.rows).sum::<usize>(),
        "total_ms": ms(took),
        "slowest": top(|r| r.list_done.map_or(0, |d| d.as_micros())),
        "largest": top(|r| r.rows as u128),
        "failures": failures,
    })
}

/// Peak resident set size of this process, in bytes.
fn peak_rss() -> Option<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: `getrusage` fills the struct we pass and reports failure through its return value;
    // the struct is only read after a successful call.
    let usage = unsafe {
        if libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) != 0 {
            return None;
        }
        usage.assume_init()
    };
    let max = u64::try_from(usage.ru_maxrss).ok()?;
    // macOS reports bytes, Linux kilobytes.
    Some(if cfg!(target_os = "macos") { max } else { max * 1024 })
}

/// Current resident set size of this process, in bytes.
#[cfg(target_os = "macos")]
fn current_rss() -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v0>::uninit();
    // SAFETY: with flavor `RUSAGE_INFO_V0` the kernel writes exactly one `rusage_info_v0` into
    // the buffer, which is only read after a successful call.
    let info = unsafe {
        if libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V0, info.as_mut_ptr().cast()) != 0 {
            return None;
        }
        info.assume_init()
    };
    Some(info.ri_resident_size)
}

#[cfg(not(target_os = "macos"))]
fn current_rss() -> Option<u64> {
    // Linux: the second field of statm is the resident set in pages.
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_ascii_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: `sysconf` has no preconditions.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    Some(pages * u64::try_from(page_size).ok()?)
}

fn stats_json(stats: &EngineStats) -> Value {
    json!({
        "requests": stats.requests,
        "bytes_received": stats.bytes_received,
        "watch_events": stats.watch_events,
        "relists": stats.relists,
        "errors": stats.errors,
        "active_table_watches": stats.active_table_watches,
        "active_object_watches": stats.active_object_watches,
    })
}

// ---------------------------------------------------------------------------------------------
// One object (the detail path)
// ---------------------------------------------------------------------------------------------

/// What `--object` asks for.
#[derive(Debug, PartialEq)]
enum ObjectSpec {
    /// The first row of the type's list.
    First,
    Named {
        namespace: Option<String>,
        name: String,
    },
}

impl ObjectSpec {
    fn parse(ty: &ResourceType, spec: &str) -> Result<ObjectSpec> {
        if spec == "first" {
            return Ok(ObjectSpec::First);
        }
        match (spec.split_once('/'), ty.namespaced) {
            (Some((namespace, name)), true) if !namespace.is_empty() && !name.is_empty() => {
                Ok(ObjectSpec::Named { namespace: Some(namespace.to_owned()), name: name.to_owned() })
            }
            (None, false) if !spec.is_empty() => Ok(ObjectSpec::Named { namespace: None, name: spec.to_owned() }),
            (_, true) => bail!("{} is namespaced: --object expects <namespace>/<name> (or `first`)", ty.key),
            (_, false) => bail!("{} is cluster-scoped: --object expects <name> (or `first`)", ty.key),
        }
    }
}

/// An API failure as this mode reports it: its class and HTTP status. Server messages name
/// objects, and nothing about the object itself is ever printed here.
fn error_class(error: &ApiError) -> String {
    match error.status {
        Some(status) => format!("{:?} (HTTP {status})", error.kind),
        None => format!("{:?}", error.kind),
    }
}

/// Exercises the detail path for one object of `ty` and reports sizes, counts and timings only:
/// GET, YAML rendering (managed fields hidden; the text itself is dropped), the related Events,
/// and a single-object watch kept open for `seconds`.
async fn probe_object(session: &Session, ty: &ResourceType, spec: &ObjectSpec, seconds: u64) -> Result<Value> {
    let (list, reference) = match spec {
        ObjectSpec::Named { namespace, name } => (
            Value::Null,
            ObjectRef {
                ty: ty.key.clone(),
                namespace: namespace.as_deref().map(Arc::from),
                name: name.as_str().into(),
            },
        ),
        ObjectSpec::First => {
            // The table watch is dropped at the end of this arm; only the reference survives.
            let (report, _watch, model) = list_table(session, ty).await;
            if let Some(error) = &report.error {
                bail!("listing {} to pick the first object: {}", ty.key, error_class(error));
            }
            let row = model.rows().first().ok_or_else(|| anyhow!("{} has no objects to pick the first of", ty.key))?;
            let reference = ObjectRef { ty: ty.key.clone(), namespace: row.namespace.clone(), name: row.name.clone() };
            (json!({"ms": report.list_done.map(ms), "rows": report.rows}), reference)
        }
    };

    let bytes_before = session.stats().bytes_received;
    let started = Instant::now();
    let object = session
        .get_object(&reference)
        .await
        .map_err(|e| anyhow!("GET of the {} object: {}", ty.key, error_class(&e)))?;
    let get = started.elapsed();
    let json_bytes = session.stats().bytes_received.saturating_sub(bytes_before);

    let started = Instant::now();
    let yaml = to_yaml(&object, YamlOptions { hide_managed_fields: true, decode_secrets: false });
    let yaml_took = started.elapsed();
    let (yaml_bytes, yaml_lines) = (yaml.len(), yaml.lines().count());
    drop(yaml);

    let started = Instant::now();
    let events = match session.object_events(&object).await {
        Ok((columns, rows)) => {
            json!({"ms": ms(started.elapsed()), "count": rows.len(), "columns": columns.len(), "error": null})
        }
        Err(error) => {
            json!({"ms": ms(started.elapsed()), "count": null, "columns": null, "error": error_class(&error)})
        }
    };
    drop(object);

    let server_events_before = session.stats().watch_events;
    let started = Instant::now();
    let deadline = Duration::from_secs(seconds);
    let mut watch = session.watch_object(ty, &reference);
    let (mut updates, mut deletes, mut retries) = (0u64, 0u64, 0u64);
    let (mut first_state, mut live, mut error, mut ended) = (None, None, None, false);
    while let Some(remaining) = deadline.checked_sub(started.elapsed()).filter(|left| !left.is_zero()) {
        match tokio::time::timeout(remaining, watch.next()).await {
            Err(_) => break,
            Ok(None) => {
                ended = true;
                break;
            }
            Ok(Some(ObjectEvent::Updated(_))) => {
                updates += 1;
                first_state.get_or_insert_with(|| started.elapsed());
            }
            Ok(Some(ObjectEvent::Deleted)) => {
                deletes += 1;
                first_state.get_or_insert_with(|| started.elapsed());
            }
            Ok(Some(ObjectEvent::Status(WatchStatus::Live))) => {
                live.get_or_insert_with(|| started.elapsed());
            }
            Ok(Some(ObjectEvent::Status(WatchStatus::Retrying { .. }))) => retries += 1,
            Ok(Some(ObjectEvent::Status(WatchStatus::Failed(failure)))) => error = Some(error_class(&failure)),
            Ok(Some(ObjectEvent::Status(_))) => {}
        }
    }
    let watched = started.elapsed();
    drop(watch);

    Ok(json!({
        "type": ty.key.to_string(),
        "namespaced": ty.namespaced,
        "selected": if *spec == ObjectSpec::First { "first" } else { "named" },
        "list": list,
        "get_ms": ms(get),
        "json_bytes": json_bytes,
        "yaml_bytes": yaml_bytes,
        "yaml_lines": yaml_lines,
        "yaml_ms": ms(yaml_took),
        "events": events,
        "watch": {
            "seconds": watched.as_secs_f64(),
            "first_state_ms": first_state.map(ms),
            "live_ms": live.map(ms),
            // States delivered to the consumer: the initial one plus every change.
            "updates": updates,
            "deletes": deletes,
            "retries": retries,
            "server_events": session.stats().watch_events.saturating_sub(server_events_before),
            "ended": ended,
            "error": error,
        },
    }))
}

// ---------------------------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------------------------

async fn list_entries(provider: &dyn ClusterProvider) -> Result<Value> {
    let status = provider.status().await;
    let (state, detail) = match &status.state {
        ProviderState::Ready { detail } => ("ready", detail.clone()),
        ProviderState::ActionRequired { message } => ("action required", message.clone()),
        ProviderState::Unavailable { reason } => ("unavailable", reason.clone()),
    };
    let entries = provider.list().await.map_err(|e| anyhow!("listing {} clusters: {e}", provider.name()))?;
    Ok(json!({
        "provider": provider.id(),
        "state": state,
        "detail": &*detail,
        "actions": status.actions.iter().map(|a| &*a.id).collect::<Vec<_>>(),
        "entries": entries.iter().map(|e| json!({
            "id": &*e.id, "title": &*e.title, "subtitle": &*e.subtitle, "group": &*e.group,
            "tags": e.tags.iter().map(|t| &**t).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    }))
}

fn find_entry<'a>(entries: &'a [ClusterEntry], wanted: &str) -> Result<&'a ClusterEntry> {
    entries.iter().find(|e| &*e.id == wanted).or_else(|| entries.iter().find(|e| &*e.title == wanted)).ok_or_else(
        || {
            anyhow!(
                "no cluster with id or title {wanted:?} ({} available; run without --cluster to list)",
                entries.len()
            )
        },
    )
}

/// Resolves `--type` values (plural, kind or short name; optionally `group/plural`).
fn find_type<'a>(types: &'a [ResourceType], wanted: &str) -> Option<&'a ResourceType> {
    let (group, name) = match wanted.rsplit_once('/') {
        Some((group, name)) => (Some(group), name),
        None => (None, wanted),
    };
    types.iter().filter(|ty| group.is_none_or(|g| &*ty.key.group == g)).find(|ty| {
        &*ty.key.plural == name || ty.kind.eq_ignore_ascii_case(name) || ty.short_names.iter().any(|s| &**s == name)
    })
}

/// Everything after argument parsing. The session, once it exists, is parked in `slot` so the
/// caller can close it however this future ends (including being dropped on Ctrl-C).
async fn run(args: &Args, providers: &Providers, rt: &Handle, slot: &Mutex<Option<Session>>) -> Result<Value> {
    let provider = providers.get(&args.provider)?;
    let Some(cluster) = &args.cluster else { return list_entries(provider.as_ref()).await };

    let entries = provider.list().await.map_err(|e| anyhow!("listing {} clusters: {e}", provider.name()))?;
    let entry = find_entry(&entries, cluster)?;
    let offered = provider.options(entry).await.map_err(|e| anyhow!("connect options for {}: {e}", entry.title))?;
    for (key, value) in &args.options {
        let option = offered.iter().find(|o| o.key == *key).ok_or_else(|| {
            let keys: Vec<&str> = offered.iter().map(|o| &*o.key).collect();
            anyhow!("{} has no option {key:?} (offered: {})", entry.title, keys.join(", "))
        })?;
        if !option.values.iter().any(|v| v.value == *value) {
            let values: Vec<&str> = option.values.iter().map(|v| &*v.value).collect();
            bail!("option {key} does not offer {value:?} (offered: {})", values.join(", "));
        }
    }

    let started = Instant::now();
    let request = ConnectRequest { choices: args.options.clone() };
    let connection =
        provider.connect(entry, &request).await.map_err(|e| anyhow!("connecting to {}: {e}", entry.title))?;
    let credentials = started.elapsed();
    let session =
        Session::connect(connection, rt.clone()).await.with_context(|| format!("connecting to {}", entry.title))?;
    let connected = started.elapsed();
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(session.clone());

    let started = Instant::now();
    let types = session.discover().await.context("API discovery")?;
    let discovery = started.elapsed();

    if let Some(spec) = &args.object {
        let wanted = args.types.first().ok_or_else(|| anyhow!("--object needs a --type"))?;
        let ty = find_type(&types, wanted).ok_or_else(|| anyhow!("no such type: {wanted}"))?;
        let spec = ObjectSpec::parse(ty, spec)?;
        let object = probe_object(&session, ty, &spec, args.seconds).await?;
        return Ok(json!({
            "provider": provider.id(),
            "cluster": {"id": &*entry.id, "title": &*entry.title},
            "session": {
                "name": &**session.display_name(),
                "detail": &**session.detail(),
                "server_version": &*session.server_version().git_version,
            },
            "connect": {"credentials_ms": ms(credentials), "total_ms": ms(connected)},
            "discovery": {
                "ms": ms(discovery),
                "types": types.len(),
                "listable": types.iter().filter(|t| t.listable()).count(),
            },
            "object": object,
            "stats": stats_json(&session.stats()),
        }));
    }

    if let Some(target) = &args.logs {
        let logs = logs::probe_logs(&session, target, &args.containers, args.tail, args.seconds).await?;
        return Ok(json!({
            "provider": provider.id(),
            "cluster": {"id": &*entry.id, "title": &*entry.title},
            "session": {
                "name": &**session.display_name(),
                "detail": &**session.detail(),
                "server_version": &*session.server_version().git_version,
            },
            "connect": {"credentials_ms": ms(credentials), "total_ms": ms(connected)},
            "discovery": {
                "ms": ms(discovery),
                "types": types.len(),
                "listable": types.iter().filter(|t| t.listable()).count(),
            },
            "logs": logs,
            // The demo provider's API server (and its log generators) live in this process.
            "includes_in_process_server": provider.id() == "demo",
            "stats": stats_json(&session.stats()),
        }));
    }

    if args.metrics {
        let metrics = metrics::probe_metrics(&session, &types, args.metrics_namespace.as_deref(), args.seconds).await?;
        return Ok(json!({
            "provider": provider.id(),
            "cluster": {"id": &*entry.id, "title": &*entry.title},
            "session": {
                "name": &**session.display_name(),
                "detail": &**session.detail(),
                "server_version": &*session.server_version().git_version,
            },
            "connect": {"credentials_ms": ms(credentials), "total_ms": ms(connected)},
            "discovery": {
                "ms": ms(discovery),
                "types": types.len(),
                "listable": types.iter().filter(|t| t.listable()).count(),
            },
            "metrics": metrics,
            // The demo provider's API server (which computes the usage) lives in this process.
            "includes_in_process_server": provider.id() == "demo",
            "stats": stats_json(&session.stats()),
        }));
    }

    let wanted: Vec<&str> =
        if args.types.is_empty() { DEFAULT_TYPES.to_vec() } else { args.types.iter().map(String::as_str).collect() };
    let mut lists = Vec::new();
    let mut tables = Vec::new();
    let mut missing = Vec::new();
    for name in wanted {
        match find_type(&types, name) {
            Some(ty) => {
                let (report, watch, model) = list_table(&session, ty).await;
                lists.push(report);
                tables.push((watch, model));
            }
            None => missing.push(name),
        }
    }

    let watching = watch_phase(&session, &mut tables, args.seconds).await;
    let views: Vec<Value> = lists
        .iter()
        .zip(&tables)
        .filter(|(report, _)| report.error.is_none())
        .map(|(report, (_, model))| json!({"type": report.ty.key.to_string(), "rows": model.len(), "views": views_json(&view_timings(model))}))
        .collect();
    let rows_held: usize = tables.iter().map(|(_, model)| model.len()).sum();
    // Memory is read while the models are still alive: that is what the app would be holding.
    let (rss, peak) = (current_rss(), peak_rss());
    let watch_stats = session.stats();
    drop(tables);

    let walk = if args.all_types { Some(walk_all_types(&session, &types).await) } else { None };

    Ok(json!({
        "provider": provider.id(),
        "cluster": {"id": &*entry.id, "title": &*entry.title},
        "session": {
            "name": &**session.display_name(),
            "detail": &**session.detail(),
            "server_version": &*session.server_version().git_version,
        },
        "connect": {"credentials_ms": ms(credentials), "total_ms": ms(connected)},
        "discovery": {
            "ms": ms(discovery),
            "types": types.len(),
            "listable": types.iter().filter(|t| t.listable()).count(),
        },
        "unknown_types": missing,
        "lists": lists.iter().map(ListReport::json).collect::<Vec<_>>(),
        "watch": watching.json(),
        "views": views,
        "memory": {
            "rows_held": rows_held,
            "rss_bytes": rss,
            "peak_rss_bytes": peak,
            // The demo provider's API server lives in this process and dominates these numbers.
            "includes_in_process_server": provider.id() == "demo",
        },
        "stats_after_watch": stats_json(&watch_stats),
        "all_types": walk.as_ref().map(|(reports, took)| walk_json(reports, *took)),
        "stats": stats_json(&session.stats()),
    }))
}

// ---------------------------------------------------------------------------------------------
// Text output
// ---------------------------------------------------------------------------------------------

fn num(value: &Value) -> String {
    match value {
        Value::Null => "-".to_owned(),
        Value::Number(n) if n.is_f64() => format!("{:.2}", n.as_f64().unwrap_or(0.0)),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn mib(value: &Value) -> String {
    value.as_u64().map_or_else(|| "n/a".to_owned(), |bytes| format!("{:.1} MiB", bytes as f64 / 1_048_576.0))
}

fn list_line(out: &mut String, list: &Value) {
    let _ = write!(
        out,
        "  {:<46} first page {:>9} ms  done {:>9} ms  {:>7} rows  {:>2} cols  {:>10} B  {:>3} pages  peak batch {:>4}",
        num(&list["type"]),
        num(&list["first_page_ms"]),
        num(&list["list_done_ms"]),
        num(&list["rows"]),
        num(&list["columns"]),
        num(&list["bytes"]),
        num(&list["pages"]),
        num(&list["peak_batch_rows"]),
    );
    if let Some(kind) = list["error"]["kind"].as_str() {
        let _ = write!(out, "  FAILED {kind}: {}", num(&list["error"]["message"]));
    }
    out.push('\n');
}

fn render(report: &Value) -> String {
    let mut out = String::new();
    let array = |value: &Value| value.as_array().cloned().unwrap_or_default();
    if report.get("entries").is_some() {
        let _ = writeln!(out, "{}: {} — {}", num(&report["provider"]), num(&report["state"]), num(&report["detail"]));
        for entry in array(&report["entries"]) {
            let _ =
                writeln!(out, "  {:<40} {:<40} {}", num(&entry["id"]), num(&entry["title"]), num(&entry["subtitle"]));
        }
        return out;
    }
    let _ = writeln!(
        out,
        "cluster     {} via {} ({}, server {})",
        num(&report["cluster"]["title"]),
        num(&report["provider"]),
        num(&report["session"]["detail"]),
        num(&report["session"]["server_version"])
    );
    let _ = writeln!(
        out,
        "connect     {} ms (credentials {} ms)",
        num(&report["connect"]["total_ms"]),
        num(&report["connect"]["credentials_ms"])
    );
    let _ = writeln!(
        out,
        "discovery   {} ms, {} types ({} listable)",
        num(&report["discovery"]["ms"]),
        num(&report["discovery"]["types"]),
        num(&report["discovery"]["listable"])
    );
    if let Some(object) = report.get("object") {
        render_object(&mut out, object);
        render_session(&mut out, &report["stats"]);
        return out;
    }
    if let Some(logs) = report.get("logs") {
        logs::render_logs(&mut out, logs);
        render_session(&mut out, &report["stats"]);
        return out;
    }
    if let Some(metrics) = report.get("metrics") {
        metrics::render_metrics(&mut out, metrics);
        if report["includes_in_process_server"] == true {
            out.push_str(
                "            (memory and timings include the demo API server, which runs inside this process)\n",
            );
        }
        render_session(&mut out, &report["stats"]);
        return out;
    }
    for name in array(&report["unknown_types"]) {
        let _ = writeln!(out, "  no such type: {}", num(&name));
    }
    out.push_str("lists\n");
    for list in array(&report["lists"]) {
        list_line(&mut out, &list);
    }
    let watch = &report["watch"];
    let _ = writeln!(
        out,
        "watch       {} s: {} server events ({}/s) -> {} batches, {} row changes ({}/s), peak batch {}, worst frame apply {} ms",
        num(&watch["seconds"]),
        num(&watch["server_events"]),
        num(&watch["server_events_per_second"]),
        num(&watch["batches"]),
        num(&watch["row_changes"]),
        num(&watch["row_changes_per_second"]),
        num(&watch["peak_batch_rows"]),
        num(&watch["worst_apply_ms"]),
    );
    out.push_str("compute_view\n");
    for table in array(&report["views"]) {
        let _ = writeln!(out, "  {} ({} rows)", num(&table["type"]), num(&table["rows"]));
        for view in array(&table["views"]) {
            let _ = writeln!(
                out,
                "    {:<44} {:>9} ms  {:>7} rows",
                num(&view["view"]),
                num(&view["ms"]),
                num(&view["rows"])
            );
        }
    }
    let memory = &report["memory"];
    let _ = writeln!(
        out,
        "memory      {} rows held: RSS {}, peak RSS {}",
        num(&memory["rows_held"]),
        mib(&memory["rss_bytes"]),
        mib(&memory["peak_rss_bytes"])
    );
    if memory["includes_in_process_server"] == true {
        out.push_str("            (includes the demo API server, which runs inside this process)\n");
    }
    if let Some(walk) = report.get("all_types").filter(|walk| !walk.is_null()) {
        let _ = writeln!(
            out,
            "all types   {} of {} listed in {} ms, {} rows",
            num(&walk["listed"]),
            num(&walk["types"]),
            num(&walk["total_ms"]),
            num(&walk["rows"])
        );
        for (label, key) in [("slowest", "slowest"), ("largest", "largest")] {
            let _ = writeln!(out, " {label}");
            for list in array(&walk[key]) {
                list_line(&mut out, &list);
            }
        }
        for (kind, names) in walk["failures"].as_object().into_iter().flatten() {
            let names: Vec<String> = array(names).iter().map(num).collect();
            let _ = writeln!(out, " failed with {kind}: {}", names.join(", "));
        }
    }
    render_session(&mut out, &report["stats"]);
    out
}

fn render_session(out: &mut String, stats: &Value) {
    let _ = writeln!(
        out,
        "session     {} requests, {} bytes, {} watch events, {} re-lists, {} errors",
        num(&stats["requests"]),
        num(&stats["bytes_received"]),
        num(&stats["watch_events"]),
        num(&stats["relists"]),
        num(&stats["errors"])
    );
}

fn render_object(out: &mut String, object: &Value) {
    let scope = if object["namespaced"] == true { "namespaced" } else { "cluster-scoped" };
    let _ = writeln!(out, "object      {} ({scope}, {})", num(&object["type"]), num(&object["selected"]));
    if !object["list"].is_null() {
        let _ = writeln!(
            out,
            "  list      {} ms, {} rows (first row taken)",
            num(&object["list"]["ms"]),
            num(&object["list"]["rows"])
        );
    }
    let _ = writeln!(out, "  get       {} ms, {} B of JSON", num(&object["get_ms"]), num(&object["json_bytes"]));
    let _ = writeln!(
        out,
        "  yaml      {} B, {} lines, rendered in {} ms (managed fields hidden)",
        num(&object["yaml_bytes"]),
        num(&object["yaml_lines"]),
        num(&object["yaml_ms"])
    );
    let events = &object["events"];
    match events["error"].as_str() {
        Some(error) => {
            let _ = writeln!(out, "  events    FAILED {error} after {} ms", num(&events["ms"]));
        }
        None => {
            let _ = writeln!(out, "  events    {} in {} ms", num(&events["count"]), num(&events["ms"]));
        }
    }
    let watch = &object["watch"];
    let _ = write!(
        out,
        "  watch     {} s: first state {} ms, live {} ms, {} updates, {} deletes, {} retries, {} server events",
        num(&watch["seconds"]),
        num(&watch["first_state_ms"]),
        num(&watch["live_ms"]),
        num(&watch["updates"]),
        num(&watch["deletes"]),
        num(&watch["retries"]),
        num(&watch["server_events"]),
    );
    if let Some(error) = watch["error"].as_str() {
        let _ = write!(out, "  FAILED {error}");
    } else if watch["ended"] == true {
        out.push_str("  (ended early)");
    }
    out.push('\n');
}

// ---------------------------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------------------------

async fn interrupted() {
    // If the handler cannot be installed, Ctrl-C keeps its default behaviour; never resolve.
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn main() -> ExitCode {
    let args = match Args::parse(std::env::args().skip(1)) {
        Ok(Some(args)) => args,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("kuboid-probe: {error}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("kuboid-probe: cannot start the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let handle = runtime.handle().clone();
    runtime.block_on(async {
        let providers = Providers::new(&handle);
        let slot = Mutex::new(None);
        let outcome = tokio::select! {
            outcome = run(&args, &providers, &handle, &slot) => Some(outcome),
            () = interrupted() => None,
        };
        // Always: close the session (stops every task, runs the provider's cleanup) and sweep
        // any credential a provider still holds, e.g. from a connect cut short by Ctrl-C.
        let session = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(session) = session {
            session.close().await;
        }
        providers.cleanup().await;
        match outcome {
            Some(Ok(report)) if args.json => {
                println!("{report:#}");
                ExitCode::SUCCESS
            }
            Some(Ok(report)) => {
                print!("{}", render(&report));
                ExitCode::SUCCESS
            }
            Some(Err(error)) => {
                eprintln!("kuboid-probe: {error:#}");
                ExitCode::FAILURE
            }
            None => {
                eprintln!("kuboid-probe: interrupted; session closed");
                ExitCode::from(130)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Option<Args>> {
        Args::parse(args.iter().map(|arg| (*arg).to_owned()))
    }

    #[test]
    fn arguments_parse() {
        let args = parse(&[
            "--provider",
            "kubeconfig",
            "--cluster",
            "dev",
            "--option",
            "a=b=c",
            "--type",
            "pods",
            "--type",
            "svc",
            "--all-types",
            "--seconds",
            "2",
            "--json",
        ])
        .expect("valid")
        .expect("not help");
        assert_eq!(
            args,
            Args {
                provider: "kubeconfig".into(),
                cluster: Some("dev".into()),
                options: vec![("a".into(), "b=c".into())],
                types: vec!["pods".into(), "svc".into()],
                all_types: true,
                object: None,
                logs: None,
                containers: Vec::new(),
                tail: None,
                metrics: false,
                metrics_namespace: None,
                seconds: 2,
                json: true,
            }
        );
        let defaults = parse(&[]).expect("valid").expect("not help");
        assert_eq!((defaults.provider.as_str(), defaults.seconds, defaults.cluster), ("demo", 5, None));
        assert!(parse(&["--help"]).expect("valid").is_none());
        for bad in [&["--seconds", "soon"][..], &["--option", "novalue"], &["--cluster"], &["--frobnicate"]] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn kitt_is_read_only_before_anything_runs() {
        for level in ["admin", "local", "write", "READ", "", "read "] {
            let option = format!("access-level={level}");
            let error = parse(&["--provider", "kitt", "--cluster", "x", "--option", &option]).expect_err("refused");
            assert!(error.to_string().contains("refusing KITT access level"), "{level:?}: {error}");
        }
        // A later, harmless-looking duplicate does not launder an earlier one.
        let sneaky =
            ["--provider", "kitt", "--option", "access-level=read", "--option", "access-level=admin", "--cluster", "x"];
        assert!(parse(&sneaky).is_err());
        // `read` is pinned even when nothing was asked for, and other options pass through.
        let args =
            parse(&["--provider", "kitt", "--cluster", "x", "--option", "namespace=team"]).expect("ok").expect("args");
        assert_eq!(args.options, [("namespace".into(), "team".into()), ("access-level".into(), "read".into())]);
        // The provider flag may come after the option.
        assert!(parse(&["--option", "access-level=admin", "--provider", "kitt"]).is_err());
        // Other providers are not affected by a key that happens to share the name.
        assert!(parse(&["--provider", "demo", "--option", "access-level=admin"]).is_ok());
    }

    #[test]
    fn logs_flag_takes_a_pod_and_optional_containers() {
        let args = parse(&[
            "--cluster",
            "demo-large",
            "--logs",
            "kube-system/logs-nodes-green-0",
            "--container",
            "opensearch",
            "--container",
            "audit-forwarder",
            "--tail",
            "250",
            "--seconds",
            "3",
        ])
        .expect("valid")
        .expect("not help");
        assert_eq!(args.logs.as_deref(), Some("kube-system/logs-nodes-green-0"));
        assert_eq!(
            (args.containers, args.tail, args.seconds),
            (vec!["opensearch".to_owned(), "audit-forwarder".to_owned()], Some(250), 3)
        );
        let plain = parse(&["--cluster", "demo-small", "--logs", "default/web"]).expect("valid").expect("not help");
        assert_eq!((plain.containers.len(), plain.tail), (0, None));
        for bad in [
            &["--logs", "no-namespace"][..],
            &["--logs", "a/b/c"],
            &["--logs"],
            &["--logs", "default/web", "--type", "pods"],
            &["--logs", "default/web", "--all-types"],
            &["--logs", "default/web", "--tail", "many"],
            &["--container", "app"],
            &["--tail", "10"],
            &["--type", "pods", "--object", "first", "--logs", "default/web"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn metrics_flag_stands_alone() {
        let args =
            parse(&["--cluster", "demo-small", "--metrics", "--seconds", "2"]).expect("valid").expect("not help");
        assert!(args.metrics && args.metrics_namespace.is_none() && args.seconds == 2);
        let scoped = parse(&["--cluster", "demo-small", "--metrics", "--metrics-namespace", "default", "--json"])
            .expect("valid")
            .expect("not help");
        assert_eq!((scoped.metrics, scoped.metrics_namespace.as_deref(), scoped.json), (true, Some("default"), true));
        for bad in [
            &["--metrics", "--logs", "default/web"][..],
            &["--metrics", "--type", "pods", "--object", "first"],
            &["--metrics", "--type", "pods"],
            &["--metrics", "--all-types"],
            &["--metrics-namespace", "default"],
            &["--metrics", "--metrics-namespace"],
            &["--metrics", "--metrics-namespace", ""],
        ] {
            assert!(parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn object_flag_needs_exactly_one_type() {
        let args = parse(&["--cluster", "demo-small", "--type", "pods", "--object", "default/web"])
            .expect("valid")
            .expect("not help");
        assert_eq!((args.object.as_deref(), args.types.len()), (Some("default/web"), 1));
        for bad in [
            &["--object", "default/web"][..],
            &["--object", "first", "--type", "pods", "--type", "nodes"],
            &["--object", "first", "--type", "pods", "--all-types"],
            &["--object", "", "--type", "pods"],
            &["--type", "pods", "--object"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    fn resource(plural: &str, namespaced: bool) -> ResourceType {
        ResourceType {
            key: kuboid_core::types::TypeKey::new("", "v1", plural),
            kind: "Kind".into(),
            namespaced,
            verbs: vec!["get".into(), "list".into(), "watch".into()],
            short_names: Vec::new(),
            categories: Vec::new(),
        }
    }

    #[test]
    fn object_specs_follow_the_scope_of_the_type() {
        let (pods, nodes) = (resource("pods", true), resource("nodes", false));
        let named = |namespace: Option<&str>, name: &str| ObjectSpec::Named {
            namespace: namespace.map(str::to_owned),
            name: name.to_owned(),
        };
        assert_eq!(ObjectSpec::parse(&pods, "team-a/web-1").expect("valid"), named(Some("team-a"), "web-1"));
        assert_eq!(ObjectSpec::parse(&nodes, "node-1").expect("valid"), named(None, "node-1"));
        assert_eq!(ObjectSpec::parse(&pods, "first").expect("valid"), ObjectSpec::First);
        assert_eq!(ObjectSpec::parse(&nodes, "first").expect("valid"), ObjectSpec::First);
        for (ty, bad) in [(&pods, "web-1"), (&pods, "/web-1"), (&pods, "team-a/"), (&nodes, "team-a/node-1")] {
            let error = ObjectSpec::parse(ty, bad).expect_err("wrong scope").to_string();
            assert!(error.contains("--object expects"), "{bad:?}: {error}");
        }
    }

    mod against_the_mock {
        use kuboid_core::mock::{Fault, MockCluster, MockConfig};
        use kuboid_core::provider::Connection;
        use kuboid_core::types::TypeKey;

        use super::super::*;

        const SECRET_MARK: &str = "do-not-print-this-value";

        async fn start() -> (MockCluster, Session, Vec<ResourceType>) {
            let cluster = MockCluster::start(MockConfig::small(), &Handle::current()).expect("start mock cluster");
            let connection = Connection {
                config: cluster.kube_config(),
                display_name: "mock".into(),
                detail: "test".into(),
                default_namespace: None,
                cleanup: None,
            };
            let session = Session::connect(connection, Handle::current()).await.expect("connect to the mock");
            let types = session.discover().await.expect("discovery");
            (cluster, session, types)
        }

        fn yaml_len(object: &kuboid_core::object::KubeObject) -> u64 {
            to_yaml(object, YamlOptions { hide_managed_fields: true, decode_secrets: false }).len() as u64
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_named_object_is_fetched_watched_and_its_events_counted() {
            let (cluster, session, types) = start().await;
            let pods_key = TypeKey::new("", "v1", "pods");
            let pods = find_type(&types, "pods").expect("pods").clone();
            let pod = json!({
                "metadata": {"name": "probe-pod", "namespace": "default", "annotations": {"note": SECRET_MARK},
                             "managedFields": [{"manager": "kubelet", "operation": "Update", "fieldsV1": {"f:status": {}}}]},
                "spec": {"containers": [{"name": "app", "image": "nginx:1.27"}]},
                "status": {"phase": "Pending"}
            });
            cluster.add_object(&pods_key, pod).expect("add pod");
            let reference =
                ObjectRef { ty: pods_key.clone(), namespace: Some("default".into()), name: "probe-pod".into() };
            let object = session.get_object(&reference).await.expect("get");
            let uid = object.uid().expect("uid").to_owned();
            for n in 0..3 {
                let event = json!({
                    "metadata": {"name": format!("probe-pod.{n}"), "namespace": "default"},
                    "involvedObject": {"kind": "Pod", "namespace": "default", "name": "probe-pod", "uid": uid},
                    "reason": "Tested", "message": SECRET_MARK, "type": "Normal", "count": 1,
                    "firstTimestamp": "2024-01-01T00:00:00Z", "lastTimestamp": "2024-01-01T00:00:00Z"
                });
                cluster.add_object(&TypeKey::new("", "v1", "events"), event).expect("add event");
            }
            let expected_yaml = yaml_len(&object);
            let with_managed_fields = to_yaml(&object, YamlOptions::default()).len() as u64;
            assert!(expected_yaml < with_managed_fields, "the fixture has managed fields to hide");

            // Two changes while the probe is watching.
            let changer = tokio::spawn({
                let pods_key = pods_key.clone();
                async move {
                    for phase in ["Running", "Succeeded"] {
                        tokio::time::sleep(Duration::from_millis(700)).await;
                        cluster
                            .modify_object(&pods_key, Some("default"), "probe-pod", |object| {
                                object["status"]["phase"] = json!(phase);
                            })
                            .expect("modify");
                    }
                    cluster
                }
            });
            let spec = ObjectSpec::parse(&pods, "default/probe-pod").expect("valid");
            let report = probe_object(&session, &pods, &spec, 3).await.expect("probe");
            let cluster = changer.await.expect("changer");

            assert_eq!(report["selected"], "named");
            assert!(report["list"].is_null());
            assert_eq!(report["yaml_bytes"], expected_yaml, "managed fields are hidden");
            assert!(report["yaml_lines"].as_u64().expect("lines") > 5);
            assert!(report["json_bytes"].as_u64().expect("bytes") > 0);
            assert!(report["get_ms"].as_f64().expect("timing") > 0.0);
            assert_eq!((&report["events"]["count"], &report["events"]["error"]), (&json!(3), &Value::Null));
            let watch = &report["watch"];
            assert_eq!(watch["updates"], 3, "the initial state and two changes: {watch}");
            assert_eq!((&watch["deletes"], &watch["retries"], &watch["error"]), (&json!(0), &json!(0), &Value::Null));
            assert_eq!(watch["ended"], false);
            assert!(watch["seconds"].as_f64().expect("seconds") >= 3.0);
            assert!(watch["first_state_ms"].as_f64().is_some() && watch["live_ms"].as_f64().is_some());
            assert!(watch["server_events"].as_u64().expect("events") >= 2);

            // Sizes, counts and timings only: neither the name nor any content gets out.
            let rendered = {
                let mut out = String::new();
                render_object(&mut out, &report);
                out
            };
            for output in [report.to_string(), rendered] {
                for secret in ["probe-pod", SECRET_MARK, "nginx", "apiVersion:", "default"] {
                    assert!(!output.contains(secret), "{secret:?} leaked into {output}");
                }
            }

            // A deletion during the watch is counted; the object watch is closed afterwards.
            let deleter = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(500)).await;
                cluster.delete_object(&pods_key, Some("default"), "probe-pod").expect("delete");
                cluster
            });
            let report = probe_object(&session, &pods, &spec, 2).await.expect("probe");
            let cluster = deleter.await.expect("deleter");
            assert_eq!((&report["watch"]["updates"], &report["watch"]["deletes"]), (&json!(1), &json!(1)));
            tokio::time::timeout(Duration::from_secs(10), async {
                while session.stats().active_object_watches != 0 || cluster.active_watches() != 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the probe leaves no watch behind");

            // Gone now: reported by class, without the server's message.
            let error = probe_object(&session, &pods, &spec, 1).await.expect_err("404").to_string();
            assert!(error.contains("NotFound (HTTP 404)") && !error.contains("probe-pod"), "{error}");
            session.close().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn first_picks_the_first_listed_row_of_either_scope() {
            let (cluster, session, types) = start().await;
            for (name, namespaced) in [("nodes", false), ("deployments", true)] {
                let ty = find_type(&types, name).expect("type").clone();
                let (_, watch, model) = list_table(&session, &ty).await;
                drop(watch);
                let row = model.rows().first().expect("rows");
                assert_eq!(row.namespace.is_some(), namespaced);
                let reference =
                    ObjectRef { ty: ty.key.clone(), namespace: row.namespace.clone(), name: row.name.clone() };
                let expected = yaml_len(&session.get_object(&reference).await.expect("get"));

                let report = probe_object(&session, &ty, &ObjectSpec::First, 1).await.expect("probe");
                assert_eq!((&report["selected"], &report["namespaced"]), (&json!("first"), &json!(namespaced)));
                assert_eq!(report["list"]["rows"], model.len());
                assert!(report["list"]["ms"].as_f64().is_some());
                assert_eq!(report["yaml_bytes"], expected, "{name}");
                assert_eq!(
                    (&report["watch"]["updates"], &report["watch"]["deletes"]),
                    (&json!(1), &json!(0)),
                    "{name}"
                );
                assert!(report["events"]["count"].as_u64().is_some(), "{name}: {}", report["events"]);
                assert!(!report.to_string().contains(&*row.name), "the picked name stays out of the report");

                // The same object by name gives the same sizes.
                let spec = match &row.namespace {
                    Some(namespace) => format!("{namespace}/{}", row.name),
                    None => row.name.to_string(),
                };
                let named = ObjectSpec::parse(&ty, &spec).expect("valid");
                let report = probe_object(&session, &ty, &named, 0).await.expect("probe");
                assert_eq!(report["yaml_bytes"], expected, "{name}");
                assert_eq!(report["watch"]["updates"], 0, "--seconds 0 does not watch");
            }

            // Failures are reported by class: a forbidden list, and forbidden events.
            let nodes = find_type(&types, "nodes").expect("nodes").clone();
            cluster.fail_next_list(&nodes.key, Fault::Forbidden).expect("fault");
            let error = probe_object(&session, &nodes, &ObjectSpec::First, 1).await.expect_err("forbidden").to_string();
            assert!(error.contains("Forbidden (HTTP 403)"), "{error}");
            session.close().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn the_demo_provider_runs_the_metrics_mode_end_to_end() {
            let args = Args::parse(["--cluster", "demo-small", "--metrics", "--seconds", "1"].map(str::to_owned))
                .expect("valid")
                .expect("not help");
            let handle = Handle::current();
            let providers = Providers::new(&handle);
            let slot = Mutex::new(None);
            let report = run(&args, &providers, &handle, &slot).await.expect("run");
            let session =
                slot.lock().unwrap_or_else(PoisonError::into_inner).take().expect("session parked for closing");

            assert!(report.get("lists").is_none(), "the table phases are skipped");
            let metrics = &report["metrics"];
            assert_eq!(metrics["availability"], json!({"pods": "served", "nodes": "served"}));
            let demands = metrics["demands"].as_array().expect("demands");
            assert_eq!(demands.len(), 2, "{demands:?}");
            for demand in demands {
                assert_eq!(demand["state"], "ready", "{demand}");
                assert!(demand["requests"].as_u64().expect("requests") >= 1 && demand["last_bytes"].as_u64() > Some(0));
            }
            let (rows, hits) =
                (metrics["join"]["rows"].as_u64().expect("rows"), metrics["join"]["with_sample"].as_u64());
            assert!(rows > 0 && hits > Some(0) && hits <= Some(rows), "{metrics}");
            assert_eq!(metrics["sort_by_cpu"]["rows"], metrics["table_rows"]);
            assert_eq!((&metrics["errors"], &metrics["held"]["pods"]), (&json!(0), &json!(hits)));
            let text = render(&report);
            for line in [
                "metrics     pods served, nodes served (cluster)",
                "  all pods ",
                "  all nodes ",
                "  join ",
                "  sort by CPU ",
                "session ",
            ] {
                assert!(text.contains(line), "{line:?} missing from\n{text}");
            }
            assert!(!text.contains("compute_view") && !text.contains("lists\n"), "{text}");
            session.close().await;

            // One namespace, on a cluster without the API: said so, and nothing fails.
            let args = Args::parse(
                ["--cluster", "demo-churn", "--metrics", "--metrics-namespace", "default", "--seconds", "0"]
                    .map(str::to_owned),
            )
            .expect("valid")
            .expect("not help");
            let report = run(&args, &providers, &handle, &slot).await.expect("run");
            let session =
                slot.lock().unwrap_or_else(PoisonError::into_inner).take().expect("session parked for closing");
            let metrics = &report["metrics"];
            assert_eq!(metrics["availability"], json!({"pods": "not served", "nodes": "not served"}));
            assert_eq!((&metrics["requests"], &metrics["scope"]), (&json!(0), &json!("one namespace")));
            assert!(render(&report).contains("metrics     pods not served, nodes not served (one namespace)"));
            session.close().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn the_demo_provider_runs_the_object_mode_end_to_end() {
            let args = Args::parse(
                ["--cluster", "demo-small", "--type", "po", "--object", "first", "--seconds", "1"].map(str::to_owned),
            )
            .expect("valid")
            .expect("not help");
            let handle = Handle::current();
            let providers = Providers::new(&handle);
            let slot = Mutex::new(None);
            let report = run(&args, &providers, &handle, &slot).await.expect("run");
            let session =
                slot.lock().unwrap_or_else(PoisonError::into_inner).take().expect("session parked for closing");

            assert!(report.get("lists").is_none(), "the table phases are skipped");
            let object = &report["object"];
            assert_eq!((&object["type"], &object["selected"]), (&json!("v1/pods"), &json!("first")));
            assert!(object["yaml_bytes"].as_u64().expect("bytes") > 100);
            assert!(object["watch"]["updates"].as_u64().expect("updates") >= 1);
            // The watch is closed when the probe returns; its task lets go a moment later.
            let deadline = Instant::now() + Duration::from_secs(10);
            while session.stats().active_object_watches != 0 {
                assert!(Instant::now() < deadline, "the object watch stayed open");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let text = render(&report);
            for line in
                ["object      v1/pods (namespaced, first)", "  get ", "  yaml ", "  events ", "  watch ", "session "]
            {
                assert!(text.contains(line), "{line:?} missing from\n{text}");
            }
            assert!(!text.contains("compute_view") && !text.contains("lists\n"), "{text}");

            // A type or spec that does not fit is an error before anything is fetched.
            let bad = Args { object: Some("just-a-name".into()), ..args };
            let error = run(&bad, &providers, &handle, &slot).await.expect_err("namespaced").to_string();
            assert!(error.contains("--object expects <namespace>/<name>"), "{error}");
            let extra = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(extra) = extra {
                extra.close().await;
            }
            session.close().await;
        }
    }

    #[test]
    fn types_resolve_by_plural_kind_and_short_name() {
        let ty = |group: &str, plural: &str, kind: &str, short: &str| ResourceType {
            key: kuboid_core::types::TypeKey::new(group, "v1", plural),
            kind: kind.into(),
            namespaced: true,
            verbs: vec!["list".into()],
            short_names: vec![short.into()],
            categories: Vec::new(),
        };
        let types = [
            ty("", "events", "Event", "ev"),
            ty("events.k8s.io", "events", "Event", "ev"),
            ty("apps", "deployments", "Deployment", "deploy"),
        ];
        let group = |name: &str| find_type(&types, name).map(|t| t.key.group.to_string());
        assert_eq!(group("events").as_deref(), Some(""));
        assert_eq!(group("events.k8s.io/events").as_deref(), Some("events.k8s.io"));
        assert_eq!(group("deploy").as_deref(), Some("apps"));
        assert_eq!(group("deployment").as_deref(), Some("apps"));
        assert_eq!(group("nope"), None);
    }
}
