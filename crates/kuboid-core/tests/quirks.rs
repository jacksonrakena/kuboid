//! How the engine copes with API servers that bend the protocol: watch lines that never decode,
//! lists without a resource version, a Table list followed by a plain-object watch, field
//! selectors that are ignored. The mock cluster is a well-behaved server, so these run against
//! a tiny scripted HTTP server instead. Hermetic: everything is on 127.0.0.1.
#![cfg(feature = "mock")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use kuboid_core::object::ObjectEvent;
use kuboid_core::provider::Connection;
use kuboid_core::session::Session;
use kuboid_core::types::{Cell, ObjectRef, ResourceType, Row, Scope, StoreEvent, TableQuery, TypeKey, WatchStatus};
use kuboid_core::watch::TableWatch;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle;

const WAIT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------------------------
// A scripted API server
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Call {
    /// Path and query as sent.
    target: String,
    watch: bool,
    /// How many requests of the same kind (list or watch) came before this one.
    nth: usize,
}

enum Reply {
    Json(Value),
    /// Newline-delimited watch events, after which the stream stays open for `hold`.
    Stream {
        lines: Vec<Value>,
        hold: Duration,
    },
}

struct Script {
    config: kube::Config,
    calls: Arc<Mutex<Vec<Call>>>,
}

impl Script {
    /// Requests seen so far for collections (not `/version`), lists or watches.
    fn count(&self, watch: bool) -> usize {
        self.calls().iter().filter(|call| call.watch == watch).count()
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    async fn session(&self) -> Session {
        let connection = Connection {
            config: self.config.clone(),
            display_name: "script".into(),
            detail: "test".into(),
            default_namespace: None,
            cleanup: None,
        };
        Session::connect(connection, Handle::current()).await.expect("connect to the scripted server")
    }
}

/// Serves `handler` on a local port: one request per connection, answered and closed.
async fn serve(handler: impl Fn(&Call) -> Reply + Send + Sync + 'static) -> Script {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let addr = listener.local_addr().expect("local address");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let handler = Arc::new(handler);
    let log = calls.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(answer(socket, handler.clone(), log.clone()));
        }
    });
    let url: http::Uri = format!("http://{addr}").parse().expect("valid url");
    Script { config: kube::Config::new(url), calls }
}

async fn answer(mut socket: TcpStream, handler: Arc<dyn Fn(&Call) -> Reply + Send + Sync>, log: Arc<Mutex<Vec<Call>>>) {
    let mut head = Vec::new();
    let mut buffer = [0u8; 2048];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        match socket.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => head.extend_from_slice(&buffer[..read]),
        }
    }
    let head = String::from_utf8_lossy(&head);
    let target = head.split_ascii_whitespace().nth(1).unwrap_or("/").to_owned();
    let reply = if target == "/version" {
        Reply::Json(json!({"major": "1", "minor": "35", "gitVersion": "v1.35.0"}))
    } else {
        let watch = target.contains("watch=true");
        let call = {
            let mut calls = log.lock().unwrap_or_else(PoisonError::into_inner);
            let nth = calls.iter().filter(|call: &&Call| call.watch == watch).count();
            let call = Call { target, watch, nth };
            calls.push(call.clone());
            call
        };
        handler(&call)
    };
    let _ = match reply {
        Reply::Json(body) => {
            let body = body.to_string();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(format!("{head}{body}").as_bytes()).await
        }
        Reply::Stream { lines, hold } => {
            // No Content-Length: the body runs until the connection closes, like a watch.
            let mut out =
                String::from("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n");
            for line in lines {
                out.push_str(&line.to_string());
                out.push('\n');
            }
            let written = socket.write_all(out.as_bytes()).await;
            let _ = socket.flush().await;
            // Stop holding as soon as the client hangs up.
            let _ = tokio::time::timeout(hold, socket.read(&mut buffer)).await;
            written
        }
    };
    let _ = socket.shutdown().await;
}

// ---------------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------------

fn widgets() -> ResourceType {
    ResourceType {
        key: TypeKey::new("example.io", "v1", "widgets"),
        kind: "Widget".into(),
        namespaced: true,
        verbs: vec!["get".into(), "list".into(), "watch".into()],
        short_names: Vec::new(),
        categories: Vec::new(),
    }
}

/// Object metadata; version 0 stands for a server that supplies no resource versions at all.
fn meta(name: &str, version: u64) -> Value {
    let mut meta = json!({"name": name, "namespace": "ns", "uid": format!("uid-{name}"),
                          "creationTimestamp": "2024-05-01T12:30:00Z"});
    if version != 0 {
        meta["resourceVersion"] = json!(version.to_string());
    }
    meta
}

fn table_row(name: &str, status: &str, version: u64) -> Value {
    json!({"cells": [name, status], "object": {"kind": "PartialObjectMetadata", "metadata": meta(name, version)}})
}

fn table(resource_version: Option<&str>, rows: Vec<Value>) -> Value {
    json!({
        "kind": "Table", "apiVersion": "meta.k8s.io/v1",
        "metadata": resource_version.map_or_else(|| json!({}), |version| json!({"resourceVersion": version})),
        "columnDefinitions": [
            {"name": "Name", "type": "string", "format": "name", "description": "", "priority": 0},
            {"name": "Status", "type": "string", "format": "", "description": "", "priority": 0}
        ],
        "rows": rows,
    })
}

fn table_event(kind: &str, row: Value) -> Value {
    json!({"type": kind, "object": {"kind": "Table", "apiVersion": "meta.k8s.io/v1", "metadata": {}, "rows": [row]}})
}

/// The consumer side of the `StoreEvent` protocol.
#[derive(Default)]
struct Store {
    rows: HashMap<Arc<str>, Row>,
    listing: Option<Vec<Arc<str>>>,
    lists_done: usize,
    statuses: Vec<WatchStatus>,
}

impl Store {
    fn apply(&mut self, batch: Vec<StoreEvent>) {
        for event in batch {
            match event {
                StoreEvent::Columns(_) => {}
                StoreEvent::ListStarted => self.listing = Some(Vec::new()),
                StoreEvent::Upsert(rows) => {
                    for row in rows {
                        if let Some(seen) = &mut self.listing {
                            seen.push(row.uid.clone());
                        }
                        self.rows.insert(row.uid.clone(), row);
                    }
                }
                StoreEvent::Remove(uids) => uids.iter().for_each(|uid| drop(self.rows.remove(uid))),
                StoreEvent::ListDone => {
                    self.lists_done += 1;
                    let seen = self.listing.take().expect("ListDone without ListStarted");
                    self.rows.retain(|uid, _| seen.contains(uid));
                }
                StoreEvent::Status(status) => self.statuses.push(status),
            }
        }
    }

    fn names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.rows.values().map(|row| &*row.name).collect();
        names.sort_unstable();
        names
    }

    fn retry_attempts(&self) -> Vec<u32> {
        self.statuses
            .iter()
            .filter_map(|status| match status {
                WatchStatus::Retrying { attempt, .. } => Some(*attempt),
                _ => None,
            })
            .collect()
    }

    async fn pump(&mut self, watch: &mut TableWatch, what: &str, done: impl Fn(&Store) -> bool) {
        let result = tokio::time::timeout(WAIT, async {
            while !done(self) {
                let batch = watch.next_batch().await.unwrap_or_else(|| panic!("the watch ended waiting for {what}"));
                self.apply(batch);
            }
        })
        .await;
        assert!(result.is_ok(), "timed out waiting for {what}; statuses: {:?}", self.statuses);
    }

    /// Applies whatever arrives during `time`.
    async fn settle(&mut self, watch: &mut TableWatch, time: Duration) {
        let _ = tokio::time::timeout(time, async {
            while let Some(batch) = watch.next_batch().await {
                self.apply(batch);
            }
        })
        .await;
    }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

/// A watch line that can never be decoded used to cost a full LIST every 250-500 ms forever:
/// each successful list reset the backoff, so every round was "attempt 1".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undecodable_watch_lines_back_off_instead_of_relisting_in_a_loop() {
    let script = serve(|call| {
        if call.watch {
            Reply::Stream { lines: vec![json!({"type": "SOMETHING_NEW", "object": {}})], hold: Duration::from_secs(60) }
        } else {
            Reply::Json(table(Some("10"), vec![table_row("a", "Ready", 1)]))
        }
    })
    .await;
    let session = script.session().await;
    let mut watch = session.watch_table(&widgets(), Scope::All, TableQuery::default());
    let mut store = Store::default();
    store.pump(&mut watch, "three retries", |store| store.retry_attempts().len() >= 3).await;

    // The delay escalates across the re-lists in between...
    assert_eq!(store.retry_attempts(), [1, 2, 3]);
    let delays: Vec<Duration> = store
        .statuses
        .iter()
        .filter_map(|status| match status {
            WatchStatus::Retrying { retry_in, .. } => Some(*retry_in),
            _ => None,
        })
        .collect();
    assert!(delays[2] >= Duration::from_secs(1), "third retry waits {:?}", delays[2]);
    // ...and each failed stream costs exactly one list.
    assert_eq!(script.count(false), 3, "lists so far");
    assert_eq!(store.names(), ["a"], "the rows stay visible throughout");
    assert_eq!(session.stats().relists, 2);
    session.close().await;
}

/// A list without a resource version is followed by a watch without one, which replays every
/// object as ADDED and cannot be resumed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watches_without_a_resource_version_lose_no_deletions() {
    let script = serve(|call| match (call.watch, call.nth) {
        (false, 0) => Reply::Json(table(
            None,
            vec![table_row("a", "Ready", 0), table_row("b", "Ready", 0), table_row("c", "Ready", 0)],
        )),
        // `c` is deleted while no watch is open.
        (false, _) => Reply::Json(table(None, vec![table_row("a", "Ready", 0)])),
        // The replay, with `b` deleted inside the same flush window; then the stream closes.
        (true, 0) => Reply::Stream {
            lines: vec![
                table_event("ADDED", table_row("a", "Ready", 0)),
                table_event("ADDED", table_row("b", "Ready", 0)),
                table_event("ADDED", table_row("c", "Ready", 0)),
                table_event("DELETED", table_row("b", "Ready", 0)),
            ],
            hold: Duration::from_millis(300),
        },
        (true, _) => Reply::Stream { lines: vec![table_event("ADDED", table_row("a", "Ready", 0))], hold: WAIT },
    })
    .await;
    let session = script.session().await;
    let mut watch = session.watch_table(&widgets(), Scope::All, TableQuery::default());
    let mut store = Store::default();
    store.pump(&mut watch, "the first list", |store| store.lists_done == 1).await;
    assert_eq!(store.names(), ["a", "b", "c"]);

    // The deletion of a replayed row must reach the consumer: it holds that row from the list.
    store.pump(&mut watch, "b to be removed", |store| !store.names().contains(&"b")).await;
    assert_eq!((store.lists_done, script.count(false)), (1, 1), "removed by the watch event, not by a re-list");
    assert_eq!(store.names(), ["a", "c"]);
    let first_watch = &script.calls()[1];
    assert!(first_watch.watch && !first_watch.target.contains("resourceVersion"), "{first_watch:?}");

    // When the stream ends there is nothing to resume from, so the collection is listed again
    // and what vanished in between is pruned.
    store.pump(&mut watch, "the re-list", |store| store.lists_done == 2).await;
    assert_eq!(store.names(), ["a"]);
    assert!(store.statuses.iter().all(|status| !matches!(status, WatchStatus::Failed(_))), "{:?}", store.statuses);
    session.close().await;
}

/// A server that honours the Table request for LIST but sends plain objects on WATCH: applying
/// those would replace populated rows with blank ones.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plain_object_watch_after_a_table_list_falls_back_to_polling() {
    let script = serve(|call| {
        if call.watch {
            let object = json!({"kind": "Widget", "apiVersion": "example.io/v1", "metadata": meta("web", 11),
                                "status": {"phase": "Degraded"}});
            Reply::Stream { lines: vec![json!({"type": "MODIFIED", "object": object})], hold: WAIT }
        } else {
            let status = if call.nth == 0 { "Ready" } else { "Degraded" };
            Reply::Json(table(Some("10"), vec![table_row("web", status, 10), table_row("db", "Ready", 9)]))
        }
    })
    .await;
    let session = script.session().await;
    let mut watch = session.watch_table(&widgets(), Scope::All, TableQuery::default());
    let mut store = Store::default();
    let status_of = |store: &Store, name: &str| {
        store.rows.values().find(|row| &*row.name == name).map(|row| row.cells[1].clone()).expect("row")
    };
    store.pump(&mut watch, "the first list", |store| store.lists_done == 1).await;
    assert_eq!(status_of(&store, "web"), Cell::Text("Ready".into()));

    // The change still arrives, through a re-list, and no cell was ever blanked.
    while store.lists_done < 2 {
        let batch = tokio::time::timeout(WAIT, watch.next_batch()).await.expect("in time").expect("watch running");
        store.apply(batch);
        for row in store.rows.values() {
            assert!(row.cells.iter().all(|cell| *cell != Cell::Empty), "blank cell in {row:?}");
        }
    }
    assert_eq!(status_of(&store, "web"), Cell::Text("Degraded".into()));
    assert_eq!(status_of(&store, "db"), Cell::Text("Ready".into()));

    // From here on the type is polled: the watch that cannot be used is not opened again, and
    // nothing is reported as an error to retry.
    store.settle(&mut watch, Duration::from_secs(2)).await;
    assert_eq!(script.count(true), 1, "watch requests");
    assert_eq!(script.count(false), 2, "list requests");
    assert_eq!(store.statuses.last(), Some(&WatchStatus::Live));
    assert!(store.retry_attempts().is_empty(), "{:?}", store.statuses);
    session.close().await;
}

/// A server that ignores `fieldSelector=metadata.name=...` answers a single-object watch with
/// the whole collection. Only the watched object may ever be shown or reported as deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_single_object_watch_ignores_other_objects() {
    // List items come without apiVersion/kind, watch events with them, as from a real server.
    let item =
        |name: &str, version: u64, phase: &str| json!({"metadata": meta(name, version), "status": {"phase": phase}});
    let widget = move |name: &str, version: u64, phase: &str| {
        let mut object = json!({"apiVersion": "example.io/v1", "kind": "Widget"});
        object.as_object_mut().expect("object").extend(item(name, version, phase).as_object().expect("object").clone());
        object
    };
    let script = serve(move |call| {
        assert!(call.target.contains("fieldSelector=metadata.name%3Dtarget"), "{call:?}");
        if call.watch {
            Reply::Stream {
                lines: vec![
                    json!({"type": "MODIFIED", "object": widget("aaa", 11, "Changed")}),
                    json!({"type": "DELETED", "object": widget("zzz", 12, "Gone")}),
                    json!({"type": "ADDED", "object": widget("new", 13, "New")}),
                    json!({"type": "MODIFIED", "object": widget("target", 14, "Running")}),
                    json!({"type": "DELETED", "object": widget("aaa", 15, "Gone")}),
                ],
                hold: WAIT,
            }
        } else {
            Reply::Json(json!({
                "kind": "WidgetList", "apiVersion": "example.io/v1", "metadata": {"resourceVersion": "10"},
                "items": [item("aaa", 3, "Pending"), item("target", 7, "Pending"), item("zzz", 5, "Pending")],
            }))
        }
    })
    .await;
    let session = script.session().await;
    let reference = ObjectRef { ty: widgets().key, namespace: Some("ns".into()), name: "target".into() };
    let mut watch = session.watch_object(&widgets(), &reference);

    let mut seen = Vec::new();
    let collected = tokio::time::timeout(WAIT, async {
        while seen.last() != Some(&("target".to_owned(), "Running".to_owned())) {
            match watch.next().await.expect("the watch keeps running") {
                ObjectEvent::Updated(object) => {
                    let phase = object.value()["status"]["phase"].as_str().unwrap_or_default().to_owned();
                    assert_eq!(object.kind(), Some("Widget"));
                    seen.push((object.name().unwrap_or_default().to_owned(), phase));
                }
                ObjectEvent::Deleted => panic!("another object's deletion was reported for the watched one"),
                ObjectEvent::Status(WatchStatus::Failed(error)) => panic!("the watch failed: {error:?}"),
                ObjectEvent::Status(_) => {}
            }
        }
    })
    .await;
    assert!(collected.is_ok(), "timed out; saw {seen:?}");
    assert_eq!(seen, [("target".to_owned(), "Pending".to_owned()), ("target".to_owned(), "Running".to_owned())]);

    // The trailing deletion of another object changes nothing either.
    let more = tokio::time::timeout(Duration::from_secs(1), watch.next()).await;
    assert!(more.is_err(), "unexpected event {more:?}");
    assert_eq!((script.count(false), script.count(true)), (1, 1));
    session.close().await;
}
