// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! End-to-end tests of pod logs (`kuboid_core::logs`) against the mock API server's log
//! endpoint. Hermetic: everything runs on 127.0.0.1.
#![cfg(feature = "mock")]

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kuboid_core::logs::{
    ContainerKind, ContainerSelection, ContainerStatus, EndReason, Level, LineFormat, LogFilter, LogLimits, LogOptions,
    LogProblem, LogSession, PodStatus, RowKind, StreamState, TimestampStyle, format_timestamp,
};
use kuboid_core::mock::{Fault, LOGS_ANNOTATION, LOGS_FORBIDDEN_NAMESPACE, MockCluster, MockConfig};
use kuboid_core::provider::Connection;
use kuboid_core::session::Session;
use kuboid_core::types::{ApiErrorKind, ObjectRef, TypeKey};
use serde_json::{Value, json};
use tokio::runtime::Handle;

const WAIT: Duration = Duration::from_secs(20);

fn pods_key() -> TypeKey {
    TypeKey::new("", "v1", "pods")
}

async fn start(config: MockConfig) -> (MockCluster, Session) {
    let cluster = MockCluster::start(config, &Handle::current()).expect("start mock cluster");
    let connection = Connection {
        config: cluster.kube_config(),
        display_name: "mock".into(),
        detail: "test".into(),
        default_namespace: None,
        cleanup: None,
    };
    let session = Session::connect(connection, Handle::current()).await.expect("connect to mock cluster");
    (cluster, session)
}

fn pod_ref(namespace: &str, name: &str) -> ObjectRef {
    ObjectRef { ty: pods_key(), namespace: Some(namespace.into()), name: name.into() }
}

/// Polls `check` until it yields something.
async fn until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

fn status_of(logs: &LogSession, container: &str) -> Option<ContainerStatus> {
    logs.containers().into_iter().find(|status| &*status.info.name == container)
}

async fn stream_state(
    logs: &LogSession,
    container: &str,
    what: &str,
    wanted: impl Fn(&StreamState) -> bool,
) -> StreamState {
    until(&format!("{container}: {what}"), || status_of(logs, container).map(|status| status.stream).filter(&wanted))
        .await
}

fn seconds_ago(seconds: i64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_secs() as i64;
    format_timestamp((now - seconds) * 1_000_000_000, TimestampStyle::Rfc3339Millis)
}

fn running(started_seconds_ago: i64) -> Value {
    json!({"running": {"startedAt": seconds_ago(started_seconds_ago)}})
}

fn died(started_seconds_ago: i64, finished_seconds_ago: i64) -> Value {
    json!({"terminated": {
        "exitCode": 1, "reason": "Error",
        "startedAt": seconds_ago(started_seconds_ago), "finishedAt": seconds_ago(finished_seconds_ago),
    }})
}

fn container_status(name: &str, restarts: u32, state: Value, last_state: Value) -> Value {
    json!({
        "name": name, "image": "registry.example.com/app:1", "ready": state.get("running").is_some(),
        "restartCount": restarts, "containerID": format!("containerd://{name}-{restarts}"),
        "state": state, "lastState": last_state,
    })
}

/// A pod in `default` whose containers log what `logs` says (see [`LOGS_ANNOTATION`]).
fn pod(name: &str, logs: &str, statuses: Vec<Value>) -> Value {
    let containers: Vec<Value> =
        statuses.iter().map(|status| json!({"name": status["name"], "image": "registry.example.com/app:1"})).collect();
    json!({
        "metadata": {"name": name, "namespace": "default", "annotations": {LOGS_ANNOTATION: logs}},
        "spec": {"containers": containers, "nodeName": "node-0"},
        "status": {"phase": "Running", "containerStatuses": statuses},
    })
}

/// The sequence number every mock log line carries.
fn seq_of(text: &str) -> Option<u64> {
    let at = text.rfind("\"seq\":").map(|at| at + 6).or_else(|| text.rfind("seq=").map(|at| at + 4))?;
    let digits: String = text[at..].chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// The sequence numbers of the lines held per container name, in view order, and the marker
/// rows.
fn held(logs: &LogSession) -> (BTreeMap<String, Vec<u64>>, Vec<String>) {
    let view = logs.view();
    let snapshot = view.snapshot();
    let mut sequences: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut markers = Vec::new();
    let mut previous = i64::MIN;
    for row in snapshot.rows(0..snapshot.len()) {
        assert!(row.timestamp >= previous, "rows are in time order");
        previous = row.timestamp;
        if row.kind == RowKind::Marker {
            markers.push(row.text.to_owned());
        } else if let Some(seq) = seq_of(row.text) {
            sequences.entry(snapshot.container_name(row.container).to_owned()).or_default().push(seq);
        }
    }
    (sequences, markers)
}

fn assert_contiguous(sequences: &[u64], what: &str) {
    for pair in sequences.windows(2) {
        assert_eq!(pair[1], pair[0] + 1, "{what}: a gap or a duplicate between lines {} and {}", pair[0], pair[1]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn streams_every_container_of_an_opensearch_pod() {
    let config = MockConfig { opensearch_clusters: 1, log_firehose_lines_per_second: 400, ..MockConfig::small() };
    let (namespace, cluster_name) = config.opensearch_cluster(0).expect("an OpenSearch cluster");
    let (cluster, session) = start(config).await;
    let pod_name = format!("{cluster_name}-nodes-green-0");
    let logs = session.pod_logs(&pod_ref(&namespace, &pod_name), LogOptions::default());
    let mut updates = logs.updates();

    // Seven containers and the init container, found from the pod.
    let containers = until("the containers", || Some(logs.containers()).filter(|all| all.len() == 8)).await;
    assert_eq!(logs.pod_status(), PodStatus::Present);
    let names: Vec<&str> = containers.iter().map(|c| &*c.info.name).collect();
    assert_eq!(
        names,
        [
            "opensearch",
            "metrics-exporter",
            "log-shipper",
            "audit-forwarder",
            "security-proxy",
            "config-reloader",
            "snapshot-agent",
            "init-sysctl"
        ]
    );
    assert_eq!(containers[7].info.kind, ContainerKind::Init);
    assert!(containers.iter().all(|c| c.selected));

    // The running ones stream; the init container's log is read to its end.
    for name in &names[..7] {
        stream_state(&logs, name, "streaming", |state| *state == StreamState::Streaming).await;
    }
    let ended = stream_state(&logs, "init-sysctl", "ended", |state| matches!(state, StreamState::Ended(_))).await;
    assert_eq!(ended, StreamState::Ended(EndReason::Terminated { exit_code: 0, reason: "Completed".into() }));
    assert_eq!(cluster.active_log_streams(), 7);
    until("lines from every container", || {
        logs.containers().iter().all(|c| c.lines_held > 0 && c.first_line_after.is_some()).then_some(())
    })
    .await;
    assert!(updates.changed().await);
    // Let the firehose run for a moment.
    until("a few thousand lines", || (logs.stats().lines_held > 3000).then_some(())).await;

    // Every request asked for timestamps, a tail and to follow, one container each.
    let requests = cluster.log_requests();
    assert_eq!(requests.len(), 8);
    assert!(requests.iter().all(|r| r.timestamps
        && r.follow
        && r.tail_lines == Some(1000)
        && !r.previous
        && r.status == 200));
    assert_eq!(requests.iter().map(|r| r.container.as_str()).collect::<BTreeSet<_>>(), names.iter().copied().collect());

    let view = logs.view();
    let snapshot = view.snapshot();
    let mut levels: BTreeMap<&str, BTreeSet<Level>> = BTreeMap::new();
    let mut formats: BTreeMap<&str, Vec<LineFormat>> = BTreeMap::new();
    let (mut continuations, mut previous) = (0, i64::MIN);
    for row in snapshot.rows(0..snapshot.len()) {
        let name = snapshot.container_name(row.container);
        assert!(row.timestamp >= previous, "rows are in time order");
        previous = row.timestamp;
        assert!(!row.text.contains('\u{1b}'), "terminal escapes are stripped: {:?}", row.text);
        assert!(!row.timestamp_inferred && !row.truncated);
        assert!(row.kind != RowKind::Marker, "no markers in an undisturbed stream: {}", row.text);
        if row.kind == RowKind::Continuation {
            assert_eq!(name, "opensearch", "only the log4j container writes stack traces: {}", row.text);
            assert_eq!(row.level, Level::Error, "a stack trace has its record's level");
            continuations += 1;
            continue;
        }
        if name != "init-sysctl" {
            assert_ne!(row.level, Level::Unknown, "{name}: no level found in {:?}", row.text);
        }
        let parsed = row.parsed();
        assert_eq!(row.json, parsed.format == LineFormat::Json, "{name}: {:?}", row.text);
        if name != "init-sysctl" {
            assert_eq!(parsed.level, row.level, "{name}: the quick look and the full parse agree on {:?}", row.text);
        }
        levels.entry(name).or_default().insert(row.level);
        let seen = formats.entry(name).or_default();
        if !seen.contains(&parsed.format) {
            seen.push(parsed.format);
        }
    }
    assert!(continuations >= 12, "{continuations} stack trace lines");
    let format_of = |name: &str| formats[name].clone();
    assert_eq!(format_of("opensearch"), [LineFormat::Log4j]);
    assert_eq!(format_of("metrics-exporter"), [LineFormat::Logfmt]);
    assert_eq!(format_of("audit-forwarder"), [LineFormat::Json]);
    assert_eq!(format_of("security-proxy"), [LineFormat::Json]);
    assert_eq!(format_of("snapshot-agent"), [LineFormat::Json]);
    assert_eq!(format_of("config-reloader"), [LineFormat::Klog]);
    for name in ["opensearch", "audit-forwarder", "security-proxy", "log-shipper"] {
        assert!(levels[name].contains(&Level::Info) && levels[name].len() >= 2, "{name}: {:?}", levels[name]);
    }
    // The firehose is the bulk of it, and the quiet containers are all still there.
    let by_name: BTreeMap<String, ContainerStatus> =
        logs.containers().into_iter().map(|c| (c.info.name.to_string(), c)).collect();
    assert!(by_name["audit-forwarder"].lines_held > by_name["opensearch"].lines_held);
    assert!(by_name.values().all(|c| c.lines_held > 0 && c.lines_skipped == 0 && c.reconnects == 0));
    assert_eq!(by_name["init-sysctl"].lines_held, 5);
    drop(snapshot);

    // Dropping the session closes every stream.
    drop(logs);
    until("the streams to close", || (cluster.active_log_streams() == 0).then_some(())).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumes_without_gaps_or_duplicates_after_dropped_connections() {
    let (cluster, session) = start(MockConfig::small()).await;
    let statuses = vec![
        container_status("busy", 0, running(600), json!({})),
        container_status("calm", 0, running(600), json!({})),
    ];
    cluster.add_object(&pods_key(), pod("resume", "busy=audit@700;calm=logfmt@40", statuses)).expect("add pod");
    let logs =
        session.pod_logs(&pod_ref("default", "resume"), LogOptions { tail_lines: Some(50), ..LogOptions::default() });
    for name in ["busy", "calm"] {
        stream_state(&logs, name, "streaming", |state| *state == StreamState::Streaming).await;
    }
    for round in 1..=3u64 {
        let before = status_of(&logs, "busy").expect("busy").lines_received;
        until("more lines", || (status_of(&logs, "busy")?.lines_received > before + 300).then_some(())).await;
        cluster.drop_log_streams();
        until("both streams to reconnect", || {
            let all = logs.containers();
            (all.iter().all(|c| c.reconnects >= round && c.stream == StreamState::Streaming)).then_some(())
        })
        .await;
    }
    let before = status_of(&logs, "busy").expect("busy").lines_received;
    until("lines after the last reconnect", || (status_of(&logs, "busy")?.lines_received > before + 300).then_some(()))
        .await;

    let (sequences, markers) = held(&logs);
    assert_eq!(markers, Vec::<String>::new(), "a clean resume leaves no marker");
    assert!(
        sequences["busy"].len() > 1200 && sequences["calm"].len() > 60,
        "{} / {}",
        sequences["busy"].len(),
        sequences["calm"].len()
    );
    assert_contiguous(&sequences["busy"], "busy");
    assert_contiguous(&sequences["calm"], "calm");

    // The first requests asked for the tail; every later one resumed from a time.
    let requests = cluster.log_requests();
    assert_eq!(requests.len(), 8);
    assert!(requests[..2].iter().all(|r| r.tail_lines == Some(50) && r.since_time.is_none()));
    assert!(requests[2..].iter().all(|r| r.since_time.is_some() && r.follow && r.timestamps));
    assert_eq!(logs.stats().lines_skipped, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn selecting_containers_starts_and_stops_their_streams() {
    let (cluster, session) = start(MockConfig::small()).await;
    let statuses = vec![
        container_status("one", 0, running(600), json!({})),
        container_status("two", 0, running(600), json!({})),
        container_status("three", 0, running(600), json!({})),
    ];
    cluster
        .add_object(&pods_key(), pod("pick", "one=json@200;two=plain@100;three=klog@50", statuses))
        .expect("add pod");
    let options = LogOptions {
        tail_lines: Some(20),
        containers: ContainerSelection::Only(vec!["one".into()]),
        deselect_grace: Duration::from_millis(1200),
        ..LogOptions::default()
    };
    let logs = session.pod_logs(&pod_ref("default", "pick"), options);
    stream_state(&logs, "one", "streaming", |state| *state == StreamState::Streaming).await;
    until("lines of one", || (status_of(&logs, "one")?.lines_held > 40).then_some(())).await;
    // Only the selected container is read at all.
    assert_eq!(cluster.active_log_streams(), 1);
    assert_eq!(cluster.log_request_count(), 1);
    assert_eq!(status_of(&logs, "two").expect("two").stream, StreamState::Idle);
    assert_eq!(held(&logs).0.keys().collect::<Vec<_>>(), ["one"]);

    // Adding a container starts its stream; the other keeps going.
    logs.set_containers(ContainerSelection::Only(vec!["one".into(), "two".into()]));
    stream_state(&logs, "two", "streaming", |state| *state == StreamState::Streaming).await;
    until("lines of two", || (status_of(&logs, "two")?.lines_held > 30).then_some(())).await;
    assert_eq!(cluster.active_log_streams(), 2);
    assert_eq!(held(&logs).0.keys().collect::<Vec<_>>(), ["one", "two"]);

    // Hiding a container takes effect on the view at once, while its stream stays open for
    // the grace period: bringing it back within it costs no request and loses nothing.
    logs.set_containers(ContainerSelection::Only(vec!["two".into()]));
    until("one to be hidden", || (held(&logs).0.keys().collect::<Vec<_>>() == ["two"]).then_some(())).await;
    assert_eq!(cluster.active_log_streams(), 2);
    logs.set_containers(ContainerSelection::Only(vec!["one".into(), "two".into()]));
    until("one to be back", || (held(&logs).0.len() == 2).then_some(())).await;
    assert_eq!(cluster.log_request_count(), 2);

    // Past the grace period the stream is closed...
    logs.set_containers(ContainerSelection::Only(vec!["two".into()]));
    until("the stream of one to close", || (cluster.active_log_streams() == 1).then_some(())).await;
    stream_state(&logs, "one", "idle", |state| *state == StreamState::Idle).await;
    let parked_at = status_of(&logs, "one").expect("one").lines_received;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(status_of(&logs, "one").expect("one").lines_received, parked_at, "a closed stream reads nothing");

    // ...and selecting it again picks up where it stopped, with nothing missing.
    logs.set_containers(ContainerSelection::All);
    for name in ["one", "three"] {
        stream_state(&logs, name, "streaming", |state| *state == StreamState::Streaming).await;
    }
    until("new lines of one and three", || {
        (status_of(&logs, "one")?.lines_received > parked_at + 100 && status_of(&logs, "three")?.lines_held > 25)
            .then_some(())
    })
    .await;
    let (sequences, markers) = held(&logs);
    assert_eq!(markers, Vec::<String>::new());
    for name in ["one", "two", "three"] {
        assert_contiguous(&sequences[name], name);
    }
    assert_eq!(cluster.active_log_streams(), 3);
    let resumed = cluster.log_requests().into_iter().filter(|r| r.container == "one").collect::<Vec<_>>();
    assert_eq!(resumed.len(), 2);
    assert!(resumed[1].since_time.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refusals_are_told_apart() {
    let (cluster, session) = start(MockConfig::small()).await;
    let unavailable = |state: &StreamState| matches!(state, StreamState::Unavailable { .. });

    // A namespace whose logs may not be read.
    let mut locked = pod("locked", "app=plain@5", vec![container_status("app", 0, running(60), json!({}))]);
    locked["metadata"]["namespace"] = LOGS_FORBIDDEN_NAMESPACE.into();
    cluster.add_object(&pods_key(), locked).expect("add pod");
    let logs = session.pod_logs(&pod_ref(LOGS_FORBIDDEN_NAMESPACE, "locked"), LogOptions::default());
    let name = until("the container", || logs.containers().first().map(|c| c.info.name.clone())).await;
    let state = stream_state(&logs, &name, "refused", unavailable).await;
    let StreamState::Unavailable { problem, error } = &state else { unreachable!() };
    assert_eq!((*problem, error.kind, error.status), (LogProblem::Forbidden, ApiErrorKind::Forbidden, Some(403)));
    assert!(error.message.contains("cannot get resource \"pods/log\""), "{}", error.message);
    assert!(state.describe().contains("not allowed"), "{}", state.describe());
    // A refusal is not retried.
    let requests = cluster.log_request_count();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(cluster.log_request_count(), requests);
    drop(logs);

    // One container waiting for its image, one running without a previous instance, one
    // that has restarted.
    let pulling = json!({"waiting": {"reason": "ImagePullBackOff", "message": "Back-off pulling image"}});
    let statuses = vec![
        container_status("pulling", 0, pulling, json!({})),
        container_status("fresh", 0, running(120), json!({})),
        container_status("restarted", 3, running(50), died(100, 60)),
    ];
    cluster
        .add_object(&pods_key(), pod("mixed", "pulling=json@20;fresh=json@20;restarted=plain@10", statuses))
        .expect("add pod");
    let logs = session.pod_logs(&pod_ref("default", "mixed"), LogOptions::default());
    let waiting = stream_state(&logs, "pulling", "waiting", |state| matches!(state, StreamState::Waiting { .. })).await;
    assert_eq!(waiting, StreamState::Waiting { reason: "ImagePullBackOff".into() });
    stream_state(&logs, "fresh", "streaming", |state| *state == StreamState::Streaming).await;
    stream_state(&logs, "restarted", "streaming", |state| *state == StreamState::Streaming).await;
    // Nothing was asked of the server for the container that has not started.
    assert!(cluster.log_requests().iter().all(|r| r.container != "pulling"));
    // The current instance of the restarted container has been running for
    // 50 seconds at 10 lines a second.
    until("the history of restarted", || (status_of(&logs, "restarted")?.lines_held >= 495).then_some(())).await;
    assert!(held(&logs).0["restarted"][0] == 0, "the whole current instance fits in the tail");

    // The image arrives: the container starts and its log is read without being asked for.
    cluster
        .modify_object(&pods_key(), Some("default"), "mixed", |pod| {
            pod["status"]["containerStatuses"][0] = container_status("pulling", 0, running(1), json!({}));
        })
        .expect("modify pod");
    stream_state(&logs, "pulling", "streaming", |state| *state == StreamState::Streaming).await;
    until("lines of the started container", || (status_of(&logs, "pulling")?.lines_held > 0).then_some(())).await;
    drop(logs);

    // The previous instance: there for the restarted container, not for the others.
    let logs = session.pod_logs(&pod_ref("default", "mixed"), LogOptions { previous: true, ..LogOptions::default() });
    let state = stream_state(&logs, "fresh", "refused", unavailable).await;
    let StreamState::Unavailable { problem, error } = &state else { unreachable!() };
    assert_eq!((*problem, error.status), (LogProblem::NoPreviousInstance, Some(400)));
    assert!(
        error.message.contains("previous terminated container \"fresh\" in pod \"mixed\" not found"),
        "{}",
        error.message
    );
    let ended = stream_state(&logs, "restarted", "ended", |state| matches!(state, StreamState::Ended(_))).await;
    assert_eq!(ended, StreamState::Ended(EndReason::Complete));
    until("the last lines to show", || (status_of(&logs, "restarted")?.lines_held >= 400).then_some(())).await;
    let (sequences, _) = held(&logs);
    // 40 seconds at 10 lines a second, ending on the line it died with.
    assert_eq!(sequences["restarted"], (0..400).collect::<Vec<u64>>());
    let view = logs.view();
    let snapshot = view.snapshot();
    let last = snapshot.row(snapshot.len() - 1).expect("a last row");
    assert!(last.text.contains("FATAL") && last.level == Level::Fatal, "{:?}", last);
    assert!(cluster.log_requests().iter().rev().take(3).all(|r| r.previous && !r.follow));
    drop(snapshot);
    drop(logs);

    // A pod that does not exist.
    let logs = session.pod_logs(&pod_ref("default", "nope"), LogOptions::default());
    let status =
        until("the pod to be reported missing", || Some(logs.pod_status()).filter(|s| *s != PodStatus::Loading)).await;
    assert!(
        matches!(&status, PodStatus::Deleted)
            || matches!(&status, PodStatus::Failed(e) if e.kind == ApiErrorKind::NotFound),
        "{status:?}"
    );
    assert!(logs.containers().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failures_are_retried_and_expired_credentials_are_not() {
    let (cluster, session) = start(MockConfig::small()).await;
    let statuses = vec![container_status("app", 0, running(600), json!({}))];
    cluster.add_object(&pods_key(), pod("flaky", "app=json@100", statuses)).expect("add pod");

    // The server fails: the stream keeps trying, and says so.
    cluster.fail_log_requests(Some(Fault::ServerError));
    let logs =
        session.pod_logs(&pod_ref("default", "flaky"), LogOptions { tail_lines: Some(10), ..LogOptions::default() });
    let state = stream_state(
        &logs,
        "app",
        "retrying",
        |state| matches!(state, StreamState::Reconnecting { attempt, .. } if *attempt >= 2),
    )
    .await;
    let StreamState::Reconnecting { error, .. } = &state else { unreachable!() };
    assert_eq!(error.status, Some(500));
    assert!(state.describe().starts_with("Reconnecting in "), "{}", state.describe());
    assert_eq!(logs.stats().lines_received, 0);
    cluster.fail_log_requests(None);
    stream_state(&logs, "app", "streaming", |state| *state == StreamState::Streaming).await;
    until("lines", || (logs.stats().lines_held > 30).then_some(())).await;

    // The connection drops while credentials have expired: that is not retried.
    cluster.fail_log_requests(Some(Fault::Unauthorized));
    cluster.drop_log_streams();
    let state = stream_state(&logs, "app", "refused", |state| matches!(state, StreamState::Unavailable { .. })).await;
    assert!(matches!(&state, StreamState::Unavailable { problem: LogProblem::Unauthorized, .. }), "{state:?}");
    let requests = cluster.log_request_count();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(cluster.log_request_count(), requests);

    // Selecting the container again tries again, and resumes where it stopped.
    cluster.fail_log_requests(None);
    logs.set_containers(ContainerSelection::Only(Vec::new()));
    logs.set_containers(ContainerSelection::All);
    stream_state(&logs, "app", "streaming", |state| *state == StreamState::Streaming).await;
    let before = logs.stats().lines_received;
    until("more lines", || (logs.stats().lines_received > before + 50).then_some(())).await;
    let (sequences, markers) = held(&logs);
    assert_eq!(markers, Vec::<String>::new());
    assert_contiguous(&sequences["app"], "app");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crashed_container_ends_and_its_restart_is_picked_up() {
    // The second OpenSearch cluster of the demo has a crash-looping data pod.
    let config = MockConfig { opensearch_clusters: 2, log_firehose_lines_per_second: 100, ..MockConfig::small() };
    let (namespace, cluster_name) = config.opensearch_cluster(1).expect("the second OpenSearch cluster");
    let (cluster, session) = start(config).await;
    let pod_name = format!("{cluster_name}-nodes-green-1");
    let options =
        LogOptions { containers: ContainerSelection::Only(vec!["opensearch".into()]), ..LogOptions::default() };
    let logs = session.pod_logs(&pod_ref(&namespace, &pod_name), options);

    // What the dead instance wrote is read to its end, which is then reported as such.
    let ended = stream_state(&logs, "opensearch", "ended", |state| matches!(state, StreamState::Ended(_))).await;
    assert_eq!(ended, StreamState::Ended(EndReason::Terminated { exit_code: 1, reason: "Error".into() }));
    assert_eq!(ended.describe(), "Container exited with code 1 (Error)");
    let view = logs.view();
    until("the last lines to show", || (view.snapshot().len() >= 800).then_some(())).await;
    let last_words = {
        let snapshot = view.snapshot();
        assert_eq!(snapshot.len(), 800, "40 seconds at 20 lines a second");
        snapshot.row(799).expect("the last row").text.to_owned()
    };
    assert!(last_words.contains("fatal error in thread [main], exiting"), "{last_words}");
    assert_eq!(cluster.active_log_streams(), 0);
    // A finished log is not asked for again.
    let requests = cluster.log_request_count();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(cluster.log_request_count(), requests);

    // The kubelet starts it again: a marker, then the new instance's lines.
    cluster
        .modify_object(&pods_key(), Some(&namespace), &pod_name, |pod| {
            let status = &mut pod["status"]["containerStatuses"][0];
            let restarts = status["restartCount"].as_i64().unwrap_or(0);
            status["restartCount"] = (restarts + 1).into();
            status["containerID"] = "containerd://the-next-attempt".into();
            status["state"] = running(2);
            status["lastState"] = died(42, 2);
        })
        .expect("modify pod");
    stream_state(&logs, "opensearch", "streaming", |state| *state == StreamState::Streaming).await;
    until("lines of the new instance", || (view.snapshot().len() > 830).then_some(())).await;
    let snapshot = view.snapshot();
    let marker = snapshot.rows(0..snapshot.len()).position(|row| row.kind == RowKind::Marker).expect("a marker");
    assert_eq!(snapshot.row(marker).expect("the marker").text, "container restarted");
    assert_eq!(marker, 800, "after everything the previous instance wrote");
    assert!(snapshot.rows(marker + 1..snapshot.len()).all(|row| row.kind != RowKind::Marker));
    drop(snapshot);

    // The pod goes away: the lines stay, the stream ends.
    cluster.delete_object(&pods_key(), Some(&namespace), &pod_name).expect("delete pod");
    let ended = stream_state(&logs, "opensearch", "ended", |state| matches!(state, StreamState::Ended(_))).await;
    assert_eq!(ended, StreamState::Ended(EndReason::PodDeleted));
    assert_eq!(logs.pod_status(), PodStatus::Deleted);
    assert!(view.snapshot().len() > 830);
    until("the stream to close", || (cluster.active_log_streams() == 0).then_some(())).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_container_added_later_is_picked_up() {
    let (cluster, session) = start(MockConfig::small()).await;
    let statuses = vec![container_status("app", 0, running(600), json!({}))];
    cluster.add_object(&pods_key(), pod("debugged", "app=json@50;debugger=plain@20", statuses)).expect("add pod");
    let logs =
        session.pod_logs(&pod_ref("default", "debugged"), LogOptions { tail_lines: Some(10), ..LogOptions::default() });
    stream_state(&logs, "app", "streaming", |state| *state == StreamState::Streaming).await;
    assert_eq!(logs.containers().len(), 1);

    // `kubectl debug` adds an ephemeral container.
    cluster
        .modify_object(&pods_key(), Some("default"), "debugged", |pod| {
            pod["spec"]["ephemeralContainers"] =
                json!([{"name": "debugger", "image": "registry.example.com/busybox:1"}]);
            pod["status"]["ephemeralContainerStatuses"] =
                json!([container_status("debugger", 0, running(3), json!({}))]);
        })
        .expect("modify pod");
    stream_state(&logs, "debugger", "streaming", |state| *state == StreamState::Streaming).await;
    let debugger = until("lines of the debugger", || status_of(&logs, "debugger").filter(|c| c.lines_held > 20)).await;
    assert_eq!((debugger.index, debugger.info.kind, debugger.selected), (1, ContainerKind::Ephemeral, true));
    assert_eq!(held(&logs).0.keys().collect::<Vec<_>>(), ["app", "debugger"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_firehose_stays_within_its_budget_paused_or_not() {
    let (cluster, session) = start(MockConfig::small()).await;
    let statuses = vec![
        container_status("firehose", 0, running(600), json!({})),
        container_status("quiet", 0, running(600), json!({})),
    ];
    cluster.add_object(&pods_key(), pod("noisy", "firehose=audit@30000;quiet=logfmt@20", statuses)).expect("add pod");
    let limits = LogLimits { max_lines: 20_000, inbox_lines: 4000, ..LogLimits::default() };
    let options = LogOptions { tail_lines: Some(100), limits, ..LogOptions::default() };
    let logs = session.pod_logs(&pod_ref("default", "noisy"), options);

    // Far more arrives than may be kept: the store stays within its budget, and the quiet
    // container keeps its history instead of being pushed out by the noisy one.
    until("the budget to be exceeded", || (logs.stats().lines_evicted > 30_000).then_some(())).await;
    let stats = logs.stats();
    assert!(stats.lines_held <= 20_000 + 4000, "{stats:?}");
    assert!(stats.bytes_held < 16 << 20, "{stats:?}");
    let quiet = status_of(&logs, "quiet").expect("quiet");
    // (All but what arrived since the last flush.)
    assert!(
        quiet.lines_received - quiet.lines_held as u64 <= 5,
        "nothing of the quiet container was evicted: {quiet:?}"
    );
    let (sequences, markers) = held(&logs);
    assert_eq!(markers, Vec::<String>::new(), "an unpaused view keeps up with 30k lines/s");
    assert_contiguous(&sequences["firehose"], "firehose");
    assert_contiguous(&sequences["quiet"], "quiet");

    // Paused: nothing visible changes, and what queues up behind is bounded.
    logs.set_paused(true);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (frozen_first, frozen_len) = {
        let view = logs.view();
        let snapshot = view.snapshot();
        (snapshot.row(0).map(|row| row.id), snapshot.len())
    };
    until("the queue to overflow", || (logs.stats().lines_skipped > 10_000).then_some(())).await;
    let paused = logs.stats();
    assert!(paused.lines_pending <= 4000 + 4096, "{paused:?}");
    {
        let view = logs.view();
        let snapshot = view.snapshot();
        assert_eq!((snapshot.row(0).map(|row| row.id), snapshot.len()), (frozen_first, frozen_len));
    }

    // Resumed: the lines that did not fit are accounted for by a marker where they were.
    logs.set_paused(false);
    let marker = until("the marker", || held(&logs).1.into_iter().next()).await;
    assert!(marker.ends_with(" lines skipped: they arrived faster than they could be shown"), "{marker}");
    let skipped: u64 = marker.split(' ').next().and_then(|n| n.parse().ok()).expect("a count");
    assert!(skipped > 10_000, "{marker}");
    // Across the marker the sequence numbers jump by exactly the number skipped.
    let (sequences, _) = held(&logs);
    let jumps: Vec<u64> =
        sequences["firehose"].windows(2).map(|pair| pair[1] - pair[0]).filter(|step| *step != 1).collect();
    assert_eq!(jumps, [skipped + 1]);

    // A filter over the busy store, while lines keep arriving.
    logs.set_filter(LogFilter { text: "audit event delayed".into(), ..LogFilter::default() }).expect("valid");
    let view = logs.view();
    until("the filter to apply", || {
        (!view.filter_pending() && view.snapshot().filter().text == "audit event delayed").then_some(())
    })
    .await;
    let snapshot = view.snapshot();
    assert!(
        snapshot.len() > 50 && snapshot.len() < snapshot.total_lines() / 10,
        "{} of {}",
        snapshot.len(),
        snapshot.total_lines()
    );
    assert!(
        snapshot
            .rows(0..snapshot.len())
            .all(|row| row.kind == RowKind::Marker || (row.hit && row.level == Level::Warn))
    );
    assert_eq!(snapshot.hit_count() + 1, snapshot.len());
}

/// What a UI frame does: take a snapshot, and while painting from it ask the session about
/// its containers and totals, change a filter, take a second snapshot in a helper. With lines
/// pouring in a flush is always waiting for the lock, and none of that may wait for the flush.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_frame_holding_a_snapshot_never_waits_for_the_flusher() {
    let (cluster, session) = start(MockConfig::small()).await;
    let statuses = vec![container_status("firehose", 0, running(600), json!({}))];
    cluster.add_object(&pods_key(), pod("framed", "firehose=audit@20000", statuses)).expect("add pod");
    let limits = LogLimits { max_lines: 20_000, ..LogLimits::default() };
    let logs = session.pod_logs(&pod_ref("default", "framed"), LogOptions { limits, ..LogOptions::default() });
    until("lines", || (logs.stats().lines_held > 5000).then_some(())).await;

    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let view = logs.view();
        let mut frames = 0u32;
        let until = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < until {
            let snapshot = view.snapshot();
            // Long enough for a flush to come due and queue up behind this snapshot.
            std::thread::sleep(Duration::from_millis(60));
            let containers = logs.containers();
            let stats = logs.stats();
            assert_eq!(containers[0].lines_held, stats.lines_held);
            let _ = (view.filter_pending(), logs.pod_status(), logs.selection(), logs.is_paused());
            let again = view.snapshot();
            assert_eq!(
                (again.len(), again.total_lines(), again.row(0).map(|row| row.id)),
                (snapshot.len(), snapshot.total_lines(), snapshot.row(0).map(|row| row.id)),
                "no line changed under the snapshot"
            );
            let text = if frames.is_multiple_of(2) { "delayed" } else { "" };
            logs.set_filter(LogFilter { text: text.to_owned(), ..LogFilter::default() }).expect("valid");
            logs.set_containers(if frames.is_multiple_of(3) {
                ContainerSelection::Only(vec!["firehose".into()])
            } else {
                ContainerSelection::All
            });
            logs.set_paused(frames % 5 == 4);
            logs.retry();
            if frames == 7 {
                logs.clear();
            }
            drop(again);
            drop(snapshot);
            frames += 1;
            std::thread::sleep(Duration::from_millis(5));
        }
        logs.set_paused(false);
        let _ = done.send((frames, logs));
    });
    let outcome =
        tokio::task::spawn_blocking(move || finished.recv_timeout(Duration::from_secs(15))).await.expect("join");
    let (frames, logs) = match outcome {
        Ok(done) => done,
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("the frame thread panicked"),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            // A thread is stuck on a lock: unwinding would wait for it for ever.
            eprintln!("DEADLOCK: a frame holding a snapshot waited for the flusher");
            std::process::exit(101);
        }
    };
    assert!(frames >= 15, "{frames} frames");
    // And the flusher was not starved either: lines kept arriving in between.
    let before = logs.stats().lines_evicted;
    until("the view to keep moving", || (logs.stats().lines_evicted > before + 5000).then_some(())).await;
}

/// Regression: the session's task registered a new container with its control lock held, and
/// registering took the lock a snapshot holds. A frame that was painting when the pod's
/// containers became known (the first frames of a freshly opened tab) then froze for good on
/// its next question to the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_frame_holding_a_snapshot_never_waits_for_a_container_to_be_registered() {
    let (cluster, session) = start(MockConfig::small()).await;
    let statuses = vec![container_status("app", 0, running(600), json!({}))];
    cluster.add_object(&pods_key(), pod("early", "app=json@200;debugger=plain@20", statuses)).expect("add pod");

    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let logs = session.pod_logs(&pod_ref("default", "early"), LogOptions::default());
        let view = logs.view();
        // Taken before the pod has been fetched, and held across everything below.
        let snapshot = view.snapshot();
        // Everything a frame may ask the session while it paints.
        let ask = || {
            let containers = logs.containers();
            let _ = (logs.stats(), logs.selection(), logs.filter(), logs.is_paused(), view.filter_pending());
            (logs.pod_status() == PodStatus::Present).then_some(containers)
        };
        let deadline = Instant::now() + WAIT;
        let containers = loop {
            if let Some(containers) = ask().filter(|containers| containers.len() == 1) {
                break containers;
            }
            assert!(Instant::now() < deadline, "timed out waiting for the pod's container");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(&*containers[0].info.name, "app");
        // Nothing changed under the snapshot meanwhile (lines wait for it to go), and a
        // second one taken beside it already knows the container by name.
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!((snapshot.len(), snapshot.total_lines(), snapshot.container_name(0)), (0, 0, ""));
        let beside = view.snapshot();
        assert_eq!((beside.len(), beside.container_name(0)), (0, "app"));
        drop(beside);
        drop(snapshot);

        // The same for a container that turns up later, while frames come and go with lines
        // pouring in and the controls in use.
        logs.set_filter(LogFilter { text: "e".into(), ..LogFilter::default() }).expect("valid");
        logs.set_containers(ContainerSelection::Only(vec!["app".into(), "debugger".into()]));
        cluster
            .modify_object(&pods_key(), Some("default"), "early", |pod| {
                pod["spec"]["ephemeralContainers"] =
                    json!([{"name": "debugger", "image": "registry.example.com/busybox:1"}]);
                pod["status"]["ephemeralContainerStatuses"] =
                    json!([container_status("debugger", 0, running(3), json!({}))]);
            })
            .expect("modify pod");
        let deadline = Instant::now() + WAIT;
        loop {
            let snapshot = view.snapshot();
            std::thread::sleep(Duration::from_millis(30));
            let containers = ask().unwrap_or_default();
            logs.retry();
            drop(snapshot);
            if containers.len() == 2 {
                assert!(containers.iter().all(|container| container.selected));
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for the ephemeral container");
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = done.send((logs, session, cluster));
    });
    let outcome =
        tokio::task::spawn_blocking(move || finished.recv_timeout(Duration::from_secs(30))).await.expect("join");
    let (logs, _session, _cluster) = match outcome {
        Ok(done) => done,
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("the frame thread panicked"),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            // A thread is stuck on a lock: unwinding would wait for it for ever.
            eprintln!("DEADLOCK: a frame holding a snapshot waited for a container to be registered");
            std::process::exit(101);
        }
    };
    // With the snapshot gone the lines that waited behind it show up, under the right names.
    until("lines of both containers", || {
        let (sequences, _) = held(&logs);
        (sequences.len() == 2).then_some(())
    })
    .await;
    assert_eq!(held(&logs).0.keys().collect::<Vec<_>>(), ["app", "debugger"]);
}

/// Regression: a connection that broke while the log of a container that is not running was
/// being downloaded passed for the end of the log. The view then showed part of the log,
/// ending in "Container exited with code 1", and never asked for the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_that_is_cut_off_is_resumed_not_taken_for_the_whole_log() {
    let (cluster, session) = start(MockConfig::small()).await;
    // A container that crashed for good (60 seconds at 100 lines a second), and one that
    // restarted, whose previous instance wrote for 40 seconds.
    let statuses = vec![
        container_status("crashed", 0, died(100, 40), json!({})),
        container_status("restarted", 1, running(30), died(80, 40)),
    ];
    cluster.add_object(&pods_key(), pod("cut", "crashed=logfmt@100;restarted=json@100", statuses)).expect("add pod");
    let whole_log = |containers: &str, previous: bool| LogOptions {
        tail_lines: None,
        previous,
        containers: ContainerSelection::Only(vec![containers.into()]),
        ..LogOptions::default()
    };
    let complete = |logs: &LogSession, container: &str, lines: usize| {
        let (sequences, markers) = held(logs);
        assert_eq!(markers, Vec::<String>::new(), "{container}: the resumed download joined up");
        let sequences = &sequences[container];
        assert_eq!((sequences.first(), sequences.len()), (Some(&0), lines), "{container}");
        assert_contiguous(sequences, container);
    };

    // The download breaks twice, both times in the middle of a line.
    cluster.cut_log_responses(2, 150_001);
    let logs = session.pod_logs(&pod_ref("default", "cut"), whole_log("crashed", false));
    let ended = stream_state(&logs, "crashed", "ended", |state| matches!(state, StreamState::Ended(_))).await;
    assert_eq!(ended, StreamState::Ended(EndReason::Terminated { exit_code: 1, reason: "Error".into() }));
    until("every line to show", || (status_of(&logs, "crashed")?.lines_held >= 6000).then_some(())).await;
    complete(&logs, "crashed", 6000);
    let status = status_of(&logs, "crashed").expect("crashed");
    assert_eq!((status.reconnects, status.lines_received), (2, 6000), "{status:?}");
    let requests: Vec<_> = cluster.log_requests().into_iter().filter(|r| r.container == "crashed").collect();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].since_time.is_none() && requests[1..].iter().all(|r| r.since_time.is_some()));
    let last_words = {
        let view = logs.view();
        let snapshot = view.snapshot();
        snapshot.row(snapshot.len() - 1).expect("the last row").text.to_owned()
    };
    assert_eq!(seq_of(&last_words), Some(5999), "{last_words}");

    // A log that has ended is left alone, until someone asks for it again: then it is read
    // on from its last line, which brings nothing new and repeats nothing.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(cluster.log_request_count(), 3);
    logs.retry();
    until("the log to be asked for again", || (cluster.log_request_count() == 4).then_some(())).await;
    stream_state(&logs, "crashed", "ended again", |state| matches!(state, StreamState::Ended(_))).await;
    until("the stream to close", || (cluster.active_log_streams() == 0).then_some(())).await;
    complete(&logs, "crashed", 6000);
    assert_eq!(status_of(&logs, "crashed").expect("crashed").lines_received, 6000);
    drop(logs);

    // The same for a read that does not follow: the previous instance of a container.
    cluster.cut_log_responses(1, 90_001);
    let logs = session.pod_logs(&pod_ref("default", "cut"), whole_log("restarted", true));
    let ended = stream_state(&logs, "restarted", "ended", |state| matches!(state, StreamState::Ended(_))).await;
    assert_eq!(ended, StreamState::Ended(EndReason::Complete));
    until("every line to show", || (status_of(&logs, "restarted")?.lines_held >= 4000).then_some(())).await;
    complete(&logs, "restarted", 4000);
    assert_eq!(status_of(&logs, "restarted").expect("restarted").reconnects, 1);
    let requests: Vec<_> = cluster.log_requests().into_iter().filter(|r| r.container == "restarted").collect();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| r.previous && !r.follow));
    assert!(requests[0].since_time.is_none() && requests[1].since_time.is_some());
}

/// The endpoint itself, as any client sees it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mock_endpoint_honours_the_log_parameters() {
    let (cluster, _session) = start(MockConfig::small()).await;
    let statuses = vec![
        container_status("app", 1, running(100), died(160, 120)),
        container_status("side", 0, json!({"waiting": {"reason": "ContainerCreating"}}), json!({})),
    ];
    cluster.add_object(&pods_key(), pod("raw", "app=logfmt@10;side=plain@1", statuses)).expect("add pod");
    let client = kube::Client::try_from(cluster.kube_config()).expect("client");
    let get = |query: &str| {
        let request = http::Request::get(format!("/api/v1/namespaces/default/pods/raw/log{query}"))
            .body(Vec::new())
            .expect("request");
        let client = client.clone();
        async move { client.request_text(request).await }
    };
    let failure = |result: Result<String, kube::Error>| match result {
        Err(kube::Error::Api(status)) => (status.code, status.message.clone()),
        other => panic!("expected a Status, got {other:?}"),
    };

    // The whole current instance: 100 seconds at 10 lines a second.
    let all = get("?container=app").await.expect("log");
    let lines: Vec<&str> = all.lines().collect();
    assert!((995..=1015).contains(&lines.len()), "{}", lines.len());
    assert!(lines[0].starts_with("ts=") && seq_of(lines[0]) == Some(0), "{}", lines[0]);
    assert_contiguous(&lines.iter().filter_map(|line| seq_of(line)).collect::<Vec<_>>(), "app");

    // tailLines, timestamps, limitBytes.
    let tail = get("?container=app&tailLines=7&timestamps=true").await.expect("log");
    let tail: Vec<&str> = tail.lines().collect();
    assert_eq!(tail.len(), 7);
    assert!(
        tail.iter()
            .all(|line| line.as_bytes()[4] == b'-' && line.as_bytes()[29] == b'Z' && line[31..].starts_with("ts="))
    );
    assert_eq!(seq_of(tail[0]).map(|first| first + 6), seq_of(tail[6]));
    assert_eq!(get("?container=app&limitBytes=100").await.expect("log").len(), 100);
    assert_eq!(get("?container=app&tailLines=0").await.expect("log"), "");

    // sinceTime: everything from that second on; sinceSeconds likewise.
    let stamp = &tail[3][..19];
    let since = get(&format!("?container=app&timestamps=true&sinceTime={stamp}Z")).await.expect("log");
    let first = since.lines().next().expect("a line");
    assert!(&first[..19] >= stamp && seq_of(first) <= seq_of(tail[3]), "{first}");
    let before =
        get(&format!("?container=app&timestamps=true&sinceTime={stamp}Z&tailLines=100000")).await.expect("log");
    assert_eq!(before.lines().next(), since.lines().next());
    let recent = get("?container=app&sinceSeconds=5").await.expect("log").lines().count();
    assert!((40..=60).contains(&recent), "{recent}");

    // The previous instance: 40 seconds at 10 lines a second.
    assert_eq!(get("?container=app&previous=true").await.expect("log").lines().count(), 400);

    // Refusals.
    let (code, message) = failure(get("").await);
    assert_eq!(
        (code, message.as_str()),
        (400, "a container name must be specified for pod raw, choose one of: [app side]")
    );
    let (code, message) = failure(get("?container=nope").await);
    assert_eq!((code, message.as_str()), (400, "container nope is not valid for pod raw"));
    let (code, message) = failure(get("?container=side").await);
    assert_eq!(
        (code, message.as_str()),
        (400, "container \"side\" in pod \"raw\" is waiting to start: ContainerCreating")
    );
    let (code, message) = failure(get("?container=side&previous=true").await);
    assert_eq!((code, message.as_str()), (400, "previous terminated container \"side\" in pod \"raw\" not found"));
    let (code, _) = failure(get("?container=app&tailLines=many").await);
    assert_eq!(code, 400);
    let request = http::Request::get("/api/v1/namespaces/default/pods/missing/log").body(Vec::new()).expect("request");
    let (code, message) = failure(client.request_text(request).await);
    assert_eq!((code, message.as_str()), (404, "pods \"missing\" not found"));
    assert_eq!(cluster.log_requests().last().map(|r| r.status), Some(404));
    assert_eq!(cluster.active_log_streams(), 0);
}
