//! The poller: the one task of a session that sends metrics requests.
//!
//! It asks the store what is due ([`State::plan`](super::store::State::plan)), sends those
//! requests side by side, hands each answer back, and otherwise sleeps: until the next demand
//! is due, or on the store's `Notify` while nothing is subscribed. It holds the session's
//! `Core` and the store's shared state, never the session, and is aborted by
//! `Session::close()` like every other session task.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::StreamExt;
use futures::stream::FuturesUnordered;

use super::resources::{decode_pod_spec, decode_pod_spec_list};
use super::store::{Answer, Data, Shared, Work, random_unit, unix_now};
use super::{MAX_ROLLUP_BUDGETS, MetricsDemand, wire};
use crate::session::{ACCEPT_JSON, Core};
use crate::types::{ApiError, ApiErrorKind, encode_path_segment, percent_encode};

/// Bodies above this size are decoded off the async workers.
const DECODE_INLINE_LIMIT: usize = 256 * 1024;

/// Marks the store closed when the poller ends (the session was closed or dropped), so that
/// `MetricsSubscription::changed` returns `false` instead of waiting forever.
struct CloseGuard(Arc<Shared>);

impl Drop for CloseGuard {
    fn drop(&mut self) {
        self.0.close();
    }
}

pub(crate) async fn run(shared: Arc<Shared>, core: Arc<Core>) {
    let _closed = CloseGuard(shared.clone());
    let mut in_flight = FuturesUnordered::new();
    loop {
        let (plan, timeout) = {
            let mut state = shared.state.lock();
            (state.plan(Instant::now()), state.intervals.timeout)
        };
        for work in plan.work {
            in_flight.push(fetch(core.clone(), work, timeout));
        }
        let due = async {
            match plan.next {
                Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            Some(answer) = in_flight.next(), if !in_flight.is_empty() => {
                let changed = shared.state.lock().apply(answer, Instant::now(), unix_now(), random_unit());
                if changed {
                    shared.announce();
                }
            }
            () = due => {}
            () = shared.wake.notified() => {}
        }
    }
}

fn decode(demand: &MetricsDemand, body: &[u8]) -> Result<Data, ApiError> {
    Ok(match demand {
        MetricsDemand::AllNodes => Data::Nodes(Arc::new(wire::decode_node_list(body)?)),
        MetricsDemand::Node(_) => Data::Nodes(Arc::new(wire::decode_node(body)?)),
        MetricsDemand::Pod(_) => Data::Pods(Arc::new(wire::decode_pod(body)?)),
        MetricsDemand::AllPods | MetricsDemand::NamespacePods(_) | MetricsDemand::SelectedPods { .. } => {
            Data::Pods(Arc::new(wire::decode_pod_list(body)?))
        }
    })
}

async fn decode_off_thread(demand: &MetricsDemand, body: Bytes) -> Result<Data, ApiError> {
    if body.len() <= DECODE_INLINE_LIMIT {
        return decode(demand, &body);
    }
    let demand = demand.clone();
    tokio::task::spawn_blocking(move || decode(&demand, &body))
        .await
        .unwrap_or_else(|_| Err(ApiError::new(ApiErrorKind::Other, None, "decoding the metrics was interrupted")))
}

fn pod_path(namespace: &str, name: &str) -> String {
    let mut path = String::from("/api/v1/namespaces/");
    encode_path_segment(namespace, &mut path);
    path.push_str("/pods/");
    encode_path_segment(name, &mut path);
    path
}

fn pod_list_path(namespace: Option<&str>, label_selector: &str) -> String {
    let mut path = String::from("/api/v1");
    if let Some(namespace) = namespace {
        path.push_str("/namespaces/");
        encode_path_segment(namespace, &mut path);
    }
    path.push_str("/pods?labelSelector=");
    percent_encode(label_selector, &mut path);
    // One page: a selector that matches more gets no budgets (`continue` says so).
    path.push_str(&format!("&limit={MAX_ROLLUP_BUDGETS}"));
    path
}

/// The answer to a metrics request, or a timeout after `timeout`.
///
/// The session's client answers a 429, 503 or 504 by trying again, with a growing pause, for
/// as long as the session's own request timeout lets it (a minute). An aggregated API whose
/// backend is down answers 503 at once and every time, so without a deadline of its own a
/// poll of it would sit for that minute.
async fn get_within(core: &Core, path: &str, timeout: Duration) -> Result<Bytes, ApiError> {
    match tokio::time::timeout(timeout, core.get(path, ACCEPT_JSON)).await {
        Ok(result) => result,
        Err(_) => Err(ApiError::new(
            ApiErrorKind::Timeout,
            None,
            format!(
                "no answer from the metrics API within {}s (it may be unavailable and answering 503)",
                timeout.as_secs_f64()
            ),
        )),
    }
}

async fn fetch(core: Arc<Core>, work: Work, timeout: Duration) -> Answer {
    match work {
        Work::Demand(demand) => {
            let started = Instant::now();
            let body = get_within(&core, &demand.path(), timeout).await;
            let request = started.elapsed();
            match body {
                Ok(body) => {
                    let bytes = body.len() as u64;
                    let started = Instant::now();
                    let result = decode_off_thread(&demand, body).await;
                    Answer::Demand { demand, result, request, decode: started.elapsed(), bytes }
                }
                Err(error) => Answer::Demand { demand, result: Err(error), request, decode: Duration::ZERO, bytes: 0 },
            }
        }
        Work::PodSpec(key) => {
            let result = match core.get(&pod_path(&key.namespace, &key.name), ACCEPT_JSON).await {
                Ok(body) => decode_pod_spec(&body),
                Err(error) => Err(error),
            };
            Answer::PodSpec { key, result }
        }
        Work::PodSpecList(key) => {
            let result = match core.get(&pod_list_path(key.0.as_deref(), &key.1), ACCEPT_JSON).await {
                Ok(body) => decode_pod_spec_list(&body),
                Err(error) => Err(error),
            };
            Answer::PodSpecList { key, result }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::PodKey;

    #[test]
    fn request_paths() {
        let path = |demand: MetricsDemand| demand.path();
        assert_eq!(path(MetricsDemand::AllNodes), "/apis/metrics.k8s.io/v1beta1/nodes");
        assert_eq!(path(MetricsDemand::Node("ip-10-0-0-1.ec2.internal".into())), {
            "/apis/metrics.k8s.io/v1beta1/nodes/ip-10-0-0-1.ec2.internal"
        });
        assert_eq!(path(MetricsDemand::AllPods), "/apis/metrics.k8s.io/v1beta1/pods");
        assert_eq!(
            path(MetricsDemand::NamespacePods("team-a".into())),
            "/apis/metrics.k8s.io/v1beta1/namespaces/team-a/pods"
        );
        assert_eq!(
            path(MetricsDemand::Pod(PodKey::new("team a", "web?1"))),
            "/apis/metrics.k8s.io/v1beta1/namespaces/team%20a/pods/web%3F1"
        );
        let selected = |namespace: Option<&str>| MetricsDemand::SelectedPods {
            namespace: namespace.map(Arc::from),
            label_selector: "app=web,tier in (a,b)".into(),
        };
        assert_eq!(
            path(selected(Some("team-a"))),
            "/apis/metrics.k8s.io/v1beta1/namespaces/team-a/pods?labelSelector=app%3Dweb%2Ctier%20in%20%28a%2Cb%29"
        );
        assert_eq!(
            path(selected(None)),
            "/apis/metrics.k8s.io/v1beta1/pods?labelSelector=app%3Dweb%2Ctier%20in%20%28a%2Cb%29"
        );
        for demand in [selected(None), MetricsDemand::Pod(PodKey::new("a/b", "c#d"))] {
            let uri: http::Uri = demand.path().parse().expect("a valid request target");
            assert!(!uri.path().contains(' '));
        }
        assert_eq!(pod_path("team-a", "web 1"), "/api/v1/namespaces/team-a/pods/web%201");
        assert_eq!(pod_list_path(None, "a=b"), "/api/v1/pods?labelSelector=a%3Db&limit=200");
        assert_eq!(pod_list_path(Some("ns"), "a=b"), "/api/v1/namespaces/ns/pods?labelSelector=a%3Db&limit=200");
    }

    #[test]
    fn answers_are_decoded_by_demand() {
        let pod = br#"{"metadata":{"name":"p","namespace":"ns"},"containers":[]}"#;
        let list = br#"{"items":[{"metadata":{"name":"p","namespace":"ns"},"containers":[]}]}"#;
        let pods = |demand: MetricsDemand, body: &[u8]| match decode(&demand, body) {
            Ok(Data::Pods(pods)) => pods.len(),
            other => panic!("expected pods, got {other:?}"),
        };
        assert_eq!(pods(MetricsDemand::Pod(PodKey::new("ns", "p")), pod), 1);
        assert_eq!(pods(MetricsDemand::AllPods, list), 1);
        assert_eq!(pods(MetricsDemand::NamespacePods("ns".into()), list), 1);
        let node = br#"{"metadata":{"name":"n"},"usage":{"cpu":"1","memory":"1Gi"}}"#;
        assert!(matches!(decode(&MetricsDemand::Node("n".into()), node), Ok(Data::Nodes(nodes)) if nodes.len() == 1));
        assert!(
            matches!(decode(&MetricsDemand::AllNodes, br#"{"items":[]}"#), Ok(Data::Nodes(nodes)) if nodes.is_empty())
        );
        assert!(decode(&MetricsDemand::AllPods, b"oops").is_err());
    }
}
