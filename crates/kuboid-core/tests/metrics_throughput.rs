//! Cost of one cluster-wide poll of pod metrics on a big cluster: the mock's large
//! configuration (300 namespaces, about 20,000 pods), over HTTP on 127.0.0.1.
//!
//! Prints its measurements; run it optimised to get meaningful ones:
//!
//! ```text
//! cargo test -p kuboid-core --release --features mock --test metrics_throughput -- --nocapture
//! ```
#![cfg(feature = "mock")]

use std::time::{Duration, Instant};

use kuboid_core::metrics::{MetricsDemand, MetricsState, PodKey};
use kuboid_core::mock::{MockCluster, MockConfig};
use kuboid_core::provider::Connection;
use kuboid_core::session::Session;
use kuboid_core::types::TypeKey;
use tokio::runtime::Handle;

#[tokio::test(flavor = "multi_thread")]
async fn one_poll_of_every_pod_of_a_large_cluster() {
    let config = MockConfig { churn_per_second: 0.0, ..MockConfig::large() };
    let cluster = MockCluster::start(config, &Handle::current()).expect("start mock cluster");
    let connection = Connection {
        config: cluster.kube_config(),
        display_name: "mock".into(),
        detail: "test".into(),
        default_namespace: None,
        cleanup: None,
    };
    let session = Session::connect(connection, Handle::current()).await.expect("connect to mock cluster");
    session.discover().await.expect("discovery");
    let store = session.metrics();
    let pods_in_cluster = cluster.object_count(&TypeKey::new("", "v1", "pods"));

    let started = Instant::now();
    let _sub = store.subscribe(vec![MetricsDemand::AllPods, MetricsDemand::AllNodes]);
    let deadline = started + Duration::from_secs(120);
    while !matches!(store.state(&MetricsDemand::AllPods), MetricsState::Ready { .. })
        || !matches!(store.state(&MetricsDemand::AllNodes), MetricsState::Ready { .. })
    {
        assert!(Instant::now() < deadline, "no answer: {:?}", store.state(&MetricsDemand::AllPods));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let first_answer = started.elapsed();

    let stats = store.stats();
    let pods = stats.demands.iter().find(|demand| demand.demand == MetricsDemand::AllPods).expect("the pods demand");
    let nodes = stats.demands.iter().find(|demand| demand.demand == MetricsDemand::AllNodes).expect("the nodes demand");
    let samples = store.pods(&MetricsDemand::AllPods).expect("samples");

    // The join a table does per visible row, here for every pod there is.
    let keys: Vec<PodKey> = samples.iter().map(|(namespace, name, _)| PodKey::new(namespace, name)).collect();
    let lookups = Instant::now();
    let mut cpu = 0u64;
    for key in &keys {
        cpu += samples.get(&key.namespace, &key.name).map_or(0, |sample| sample.usage.cpu_nanos);
    }
    let lookups = lookups.elapsed();

    println!("pods in the cluster          {pods_in_cluster}");
    println!("pods with a sample           {} ({} containers)", samples.len(), samples.containers());
    println!("pod metrics answer           {} bytes", pods.last_bytes);
    println!("  request (send to last byte) {:?}", pods.last_request);
    println!("  decode                      {:?}", pods.last_decode);
    println!("  interval in force           {:?}", pods.interval);
    println!("node metrics answer          {} bytes, {} nodes", nodes.last_bytes, nodes.samples);
    println!("  request                     {:?}", nodes.last_request);
    println!("  decode                      {:?}", nodes.last_decode);
    println!("first answer for both        {first_answer:?}");
    println!("{} lookups                 {lookups:?} ({cpu} nanocores in total)", keys.len());

    assert!(
        samples.len() > pods_in_cluster / 2 && samples.len() <= pods_in_cluster,
        "{} of {pods_in_cluster}",
        samples.len()
    );
    assert_eq!(nodes.samples, cluster.object_count(&TypeKey::new("", "v1", "nodes")));
    assert!(pods.last_bytes > 1_000_000 && cpu > 0);
    assert_eq!(stats.errors, 0);
    session.close().await;
}
