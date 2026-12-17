//! Decoding `PodMetrics` / `NodeMetrics` (and their lists) into samples.
//!
//! The wire structs borrow from the body and name only the fields that are used; serde skips
//! the rest (labels, managed fields, whatever a later version adds). Nothing here fails on a
//! missing or `null` field: a container without usage counts as zero, an unparseable `window`
//! is 0, and an item without a name is left out.

use std::borrow::Cow;
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use serde::Deserialize;
use serde::de::{Deserializer, Error as DeError, Visitor};
use smallvec::SmallVec;

use super::quantity::{parse_cpu, parse_memory};
use super::{ContainerSample, NodeSample, NodeSamples, PodSample, PodSamples, Usage};
use crate::format::parse_rfc3339;
use crate::types::{ApiError, ApiErrorKind};

/// Go encodes nil slices and absent structs as `null`; treat that like an absent field.
fn null_as_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(deserializer: D) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// How a quantity string becomes a number.
trait Unit {
    fn parse(text: &str) -> Option<u64>;
    /// A bare JSON number: cores, or bytes.
    fn from_number(number: f64) -> Option<u64>;
}

struct Cpu;
struct Memory;

impl Unit for Cpu {
    fn parse(text: &str) -> Option<u64> {
        parse_cpu(text)
    }
    fn from_number(number: f64) -> Option<u64> {
        (number >= 0.0).then(|| (number * 1e9).ceil() as u64)
    }
}

impl Unit for Memory {
    fn parse(text: &str) -> Option<u64> {
        parse_memory(text)
    }
    fn from_number(number: f64) -> Option<u64> {
        (number >= 0.0).then(|| number.ceil() as u64)
    }
}

/// A quantity parsed while it is read, so no string is kept. Anything unreadable is `None`.
struct Quantity<U>(Option<u64>, PhantomData<U>);

impl<U> Default for Quantity<U> {
    fn default() -> Self {
        Quantity(None, PhantomData)
    }
}

impl<'de, U: Unit> Deserialize<'de> for Quantity<U> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct QuantityVisitor<U>(PhantomData<U>);
        impl<U: Unit> Visitor<'_> for QuantityVisitor<U> {
            type Value = Quantity<U>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a quantity")
            }
            fn visit_str<E: DeError>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Quantity(U::parse(v), PhantomData))
            }
            fn visit_u64<E: DeError>(self, v: u64) -> Result<Self::Value, E> {
                Ok(Quantity(U::from_number(v as f64), PhantomData))
            }
            fn visit_i64<E: DeError>(self, v: i64) -> Result<Self::Value, E> {
                Ok(Quantity(U::from_number(v as f64), PhantomData))
            }
            fn visit_f64<E: DeError>(self, v: f64) -> Result<Self::Value, E> {
                Ok(Quantity(U::from_number(v), PhantomData))
            }
            fn visit_bool<E: DeError>(self, _: bool) -> Result<Self::Value, E> {
                Ok(Quantity::default())
            }
            fn visit_unit<E: DeError>(self) -> Result<Self::Value, E> {
                Ok(Quantity::default())
            }
            fn visit_none<E: DeError>(self) -> Result<Self::Value, E> {
                Ok(Quantity::default())
            }
        }
        deserializer.deserialize_any(QuantityVisitor(PhantomData))
    }
}

#[derive(Deserialize, Default)]
struct UsageWire {
    #[serde(default)]
    cpu: Quantity<Cpu>,
    #[serde(default)]
    memory: Quantity<Memory>,
}

impl UsageWire {
    fn usage(&self) -> Usage {
        Usage { cpu_nanos: self.cpu.0.unwrap_or(0), memory_bytes: self.memory.0.unwrap_or(0) }
    }
}

/// A string borrowed from the body when it has no escapes. `null` and non-strings are `None`.
#[derive(Default)]
struct Text<'a>(Option<Cow<'a, str>>);

impl<'de: 'a, 'a> Deserialize<'de> for Text<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TextVisitor<'a>(PhantomData<&'a ()>);
        impl<'de: 'a, 'a> Visitor<'de> for TextVisitor<'a> {
            type Value = Text<'a>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a string")
            }
            fn visit_borrowed_str<E: DeError>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(Text(Some(Cow::Borrowed(v))))
            }
            fn visit_str<E: DeError>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Text(Some(Cow::Owned(v.to_owned()))))
            }
            fn visit_bool<E: DeError>(self, _: bool) -> Result<Self::Value, E> {
                Ok(Text(None))
            }
            fn visit_u64<E: DeError>(self, _: u64) -> Result<Self::Value, E> {
                Ok(Text(None))
            }
            fn visit_i64<E: DeError>(self, _: i64) -> Result<Self::Value, E> {
                Ok(Text(None))
            }
            fn visit_f64<E: DeError>(self, _: f64) -> Result<Self::Value, E> {
                Ok(Text(None))
            }
            fn visit_unit<E: DeError>(self) -> Result<Self::Value, E> {
                Ok(Text(None))
            }
            fn visit_none<E: DeError>(self) -> Result<Self::Value, E> {
                Ok(Text(None))
            }
        }
        deserializer.deserialize_any(TextVisitor(PhantomData))
    }
}

#[derive(Deserialize, Default)]
struct MetaWire<'a> {
    #[serde(borrow, default)]
    name: Text<'a>,
    #[serde(borrow, default)]
    namespace: Text<'a>,
}

#[derive(Deserialize)]
struct ContainerWire<'a> {
    #[serde(borrow, default)]
    name: Text<'a>,
    #[serde(default, deserialize_with = "null_as_default")]
    usage: UsageWire,
}

#[derive(Deserialize)]
struct PodMetricsWire<'a> {
    #[serde(borrow, default, deserialize_with = "null_as_default")]
    metadata: MetaWire<'a>,
    #[serde(borrow, default)]
    timestamp: Text<'a>,
    #[serde(borrow, default)]
    window: Text<'a>,
    #[serde(borrow, default, deserialize_with = "null_as_default")]
    containers: Vec<ContainerWire<'a>>,
}

#[derive(Deserialize)]
struct NodeMetricsWire<'a> {
    #[serde(borrow, default, deserialize_with = "null_as_default")]
    metadata: MetaWire<'a>,
    #[serde(borrow, default)]
    timestamp: Text<'a>,
    #[serde(borrow, default)]
    window: Text<'a>,
    #[serde(default, deserialize_with = "null_as_default")]
    usage: UsageWire,
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct ListWire<T> {
    #[serde(default = "Vec::new", deserialize_with = "null_as_default")]
    items: Vec<T>,
}

fn decode_error(error: serde_json::Error) -> ApiError {
    ApiError::new(ApiErrorKind::Decode, None, format!("unexpected metrics response: {error}"))
}

/// A Go duration (`15.02s`, `1m30s`, `500ms`, `1h`) in milliseconds; 0 when it is not one.
pub(crate) fn window_ms(text: &str) -> u32 {
    let text = text.trim();
    let mut rest = text.strip_prefix('+').unwrap_or(text);
    if rest.is_empty() {
        return 0;
    }
    let mut total = 0.0f64;
    while !rest.is_empty() {
        let number_len = rest.bytes().take_while(|b| b.is_ascii_digit() || *b == b'.').count();
        let Ok(number) = rest[..number_len].parse::<f64>() else { return 0 };
        rest = &rest[number_len..];
        let unit_len = rest.bytes().take_while(|b| !(b.is_ascii_digit() || *b == b'.')).count();
        let scale = match &rest[..unit_len] {
            "ns" => 1e-6,
            "us" | "µs" | "μs" => 1e-3,
            "ms" => 1.0,
            "s" => 1e3,
            "m" => 60e3,
            "h" => 3600e3,
            _ => return 0,
        };
        rest = &rest[unit_len..];
        total += number * scale;
    }
    if total.is_finite() && total >= 0.0 { total.min(f64::from(u32::MAX)) as u32 } else { 0 }
}

fn timing(timestamp: Option<&str>, window: Option<&str>) -> (i64, u32) {
    (timestamp.and_then(parse_rfc3339).unwrap_or(0), window.map_or(0, window_ms))
}

/// Container names repeat across thousands of pods: one allocation per distinct name.
#[derive(Default)]
struct Names<'a>(FxHashMap<Cow<'a, str>, Arc<str>>);

impl<'a> Names<'a> {
    fn intern(&mut self, name: Cow<'a, str>) -> Arc<str> {
        if let Some(known) = self.0.get(&name) {
            return known.clone();
        }
        let shared: Arc<str> = Arc::from(&*name);
        self.0.insert(name, shared.clone());
        shared
    }
}

fn add_pod<'a>(samples: &mut PodSamples, names: &mut Names<'a>, namespaces: &mut Names<'a>, pod: PodMetricsWire<'a>) {
    let (Some(name), Some(namespace)) = (pod.metadata.name.0, pod.metadata.namespace.0) else { return };
    if name.is_empty() {
        return;
    }
    let (at, window_ms) = timing(pod.timestamp.0.as_deref(), pod.window.0.as_deref());
    let mut usage = Usage::default();
    let mut containers: SmallVec<[ContainerSample; 2]> = SmallVec::with_capacity(pod.containers.len());
    for container in pod.containers {
        let container_usage = container.usage.usage();
        usage.add(container_usage);
        containers.push(ContainerSample {
            name: names.intern(container.name.0.unwrap_or(Cow::Borrowed(""))),
            usage: container_usage,
        });
    }
    let sample = PodSample { usage, containers, at, window_ms };
    let namespace = namespaces.intern(namespace);
    let pods = samples.by_namespace.entry(namespace).or_default();
    let added = sample.containers.len();
    match pods.insert(Arc::from(&*name), sample) {
        // The same pod twice in one answer: the later one wins.
        Some(replaced) => samples.containers = samples.containers + added - replaced.containers.len(),
        None => {
            samples.len += 1;
            samples.containers += added;
        }
    }
}

/// A `PodMetricsList`.
pub(crate) fn decode_pod_list(body: &[u8]) -> Result<PodSamples, ApiError> {
    let list: ListWire<PodMetricsWire> = serde_json::from_slice(body).map_err(decode_error)?;
    let mut samples = PodSamples::default();
    let (mut names, mut namespaces) = (Names::default(), Names::default());
    for pod in list.items {
        add_pod(&mut samples, &mut names, &mut namespaces, pod);
    }
    Ok(samples)
}

/// One `PodMetrics`, as a snapshot of one pod.
pub(crate) fn decode_pod(body: &[u8]) -> Result<PodSamples, ApiError> {
    let pod: PodMetricsWire = serde_json::from_slice(body).map_err(decode_error)?;
    let mut samples = PodSamples::default();
    add_pod(&mut samples, &mut Names::default(), &mut Names::default(), pod);
    Ok(samples)
}

fn add_node(samples: &mut NodeSamples, node: NodeMetricsWire) {
    let Some(name) = node.metadata.name.0.filter(|name| !name.is_empty()) else { return };
    let (at, window_ms) = timing(node.timestamp.0.as_deref(), node.window.0.as_deref());
    samples.by_name.insert(Arc::from(&*name), NodeSample { usage: node.usage.usage(), at, window_ms });
}

/// A `NodeMetricsList`.
pub(crate) fn decode_node_list(body: &[u8]) -> Result<NodeSamples, ApiError> {
    let list: ListWire<NodeMetricsWire> = serde_json::from_slice(body).map_err(decode_error)?;
    let mut samples = NodeSamples::default();
    for node in list.items {
        add_node(&mut samples, node);
    }
    Ok(samples)
}

/// One `NodeMetrics`, as a snapshot of one node.
pub(crate) fn decode_node(body: &[u8]) -> Result<NodeSamples, ApiError> {
    let node: NodeMetricsWire = serde_json::from_slice(body).map_err(decode_error)?;
    let mut samples = NodeSamples::default();
    add_node(&mut samples, node);
    Ok(samples)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn a_pod_list_becomes_samples() {
        let body = br#"{"kind":"PodMetricsList","apiVersion":"metrics.k8s.io/v1beta1","metadata":{},"items":[
          {"metadata":{"name":"api-7c9","namespace":"team-a","creationTimestamp":"2026-12-17T01:01:50Z","labels":{"app":"api"}},
           "timestamp":"2026-12-17T01:01:50Z","window":"15.02s",
           "containers":[{"name":"api","usage":{"cpu":"1532011n","memory":"14388Ki"}},
                         {"name":"istio-proxy","usage":{"cpu":"3m","memory":"40Mi"}}]},
          {"metadata":{"name":"web-1","namespace":"team-b"},"timestamp":"2026-12-17T01:02:05Z","window":"1m0s",
           "containers":[{"name":"web","usage":{"cpu":"0","memory":"0"}}]}
        ]}"#;
        let samples = decode_pod_list(body).expect("decodes");
        assert_eq!((samples.len(), samples.containers()), (2, 3));
        let api = samples.get("team-a", "api-7c9").expect("the pod has a sample");
        assert_eq!(api.usage, Usage { cpu_nanos: 1_532_011 + 3_000_000, memory_bytes: 14_388 * 1024 + (40 << 20) });
        assert_eq!(api.container("api").map(|c| c.usage.cpu_nanos), Some(1_532_011));
        assert_eq!(api.container("nope"), None);
        assert_eq!((api.at, api.window_ms), (parse_rfc3339("2026-12-17T01:01:50Z").unwrap_or(0), 15_020));
        assert_eq!(samples.get("team-b", "web-1").map(|s| (s.usage, s.window_ms)), Some((Usage::default(), 60_000)));
        assert_eq!(samples.get("team-a", "web-1"), None);
        assert_eq!(samples.iter().count(), 2);
    }

    #[test]
    fn missing_null_and_unknown_fields_are_tolerated() {
        let body = br#"{"items":[
          {"metadata":{"name":"no-containers","namespace":"a"},"timestamp":"2026-12-17T01:01:50Z","window":"30s"},
          {"metadata":{"name":"null-containers","namespace":"a"},"timestamp":null,"window":null,"containers":null},
          {"metadata":{"name":"empty-usage","namespace":"a"},"containers":[{"name":"c","usage":{}},{"name":"d","usage":null},{"name":"e"}]},
          {"metadata":{"name":"odd","namespace":"a","future":{"x":[1,2]}},"window":"soon","future":true,
           "containers":[{"name":"c","usage":{"cpu":"lots","memory":12345,"gpu":"1"},"extra":1}]},
          {"metadata":{"name":"numbers","namespace":"a"},"containers":[{"name":"c","usage":{"cpu":0.25,"memory":null}}]},
          {"metadata":{"namespace":"a"},"containers":[]},
          {"metadata":null},
          {}
        ]}"#;
        let samples = decode_pod_list(body).expect("decodes");
        assert_eq!(samples.len(), 5, "items without a name are left out");
        let get = |name: &str| samples.get("a", name).unwrap_or_else(|| panic!("{name} has a sample"));
        assert_eq!((get("no-containers").containers.len(), get("no-containers").window_ms), (0, 30_000));
        assert_eq!((get("null-containers").at, get("null-containers").window_ms), (0, 0));
        assert_eq!((get("empty-usage").containers.len(), get("empty-usage").usage), (3, Usage::default()));
        assert_eq!(get("odd").usage, Usage { cpu_nanos: 0, memory_bytes: 12_345 });
        assert_eq!(get("odd").window_ms, 0, "an unparseable window is 0, never an error");
        assert_eq!(get("numbers").usage.cpu_nanos, 250_000_000);

        assert!(decode_pod_list(b"{}").expect("no items").is_empty());
        assert!(decode_pod_list(br#"{"items":null}"#).expect("null items").is_empty());
        let error = decode_pod_list(b"<html>").expect_err("not JSON");
        assert_eq!(error.kind, ApiErrorKind::Decode);
        assert!(decode_pod_list(br#"{"items":{}}"#).is_err());
    }

    #[test]
    fn single_objects_and_nodes() {
        let pod = br#"{"kind":"PodMetrics","metadata":{"name":"p","namespace":"ns"},"timestamp":"2026-12-17T01:01:50Z",
            "window":"15s","containers":[{"name":"c","usage":{"cpu":"250m","memory":"1Gi"}}]}"#;
        let samples = decode_pod(pod).expect("decodes");
        assert_eq!(
            samples.get("ns", "p").map(|s| s.usage),
            Some(Usage { cpu_nanos: 250_000_000, memory_bytes: 1 << 30 })
        );

        let nodes = br#"{"items":[
            {"metadata":{"name":"node-a"},"timestamp":"2026-12-17T01:01:50Z","window":"20s","usage":{"cpu":"3100m","memory":"24Gi"}},
            {"metadata":{"name":"node-b"},"usage":null},
            {"metadata":{}}]}"#;
        let samples = decode_node_list(nodes).expect("decodes");
        assert_eq!(samples.len(), 2);
        let a = samples.get("node-a").expect("node-a");
        assert_eq!((a.usage.cpu_nanos, a.usage.memory_bytes, a.window_ms), (3_100_000_000, 24 << 30, 20_000));
        assert_eq!(samples.get("node-b").map(|s| s.usage), Some(Usage::default()));
        let one = decode_node(br#"{"metadata":{"name":"n"},"usage":{"cpu":"1","memory":"1Ki"}}"#).expect("decodes");
        assert_eq!(one.get("n").map(|s| s.usage.cpu_nanos), Some(1_000_000_000));
        assert!(decode_node(b"7").is_err());
    }

    #[test]
    fn go_durations() {
        let cases = [
            ("15.02s", 15_020),
            ("15s", 15_000),
            ("1m0s", 60_000),
            ("1m30.5s", 90_500),
            ("500ms", 500),
            ("1h", 3_600_000),
            ("1500us", 1),
            ("2000000ns", 2),
            ("", 0),
            ("soon", 0),
            ("15", 0),
            ("-5s", 0),
            ("1.2.3s", 0),
        ];
        for (text, ms) in cases {
            assert_eq!(window_ms(text), ms, "{text:?}");
        }
    }

    #[test]
    fn escaped_names_are_not_lost() {
        let body = br#"{"items":[{"metadata":{"name":"web\u002d1","namespace":"team\u002da"},
            "containers":[{"name":"c\u0031","usage":{"cpu":"1m","memory":"1Mi"}}]}]}"#;
        let samples = decode_pod_list(body).expect("decodes");
        let sample = samples.get("team-a", "web-1").expect("unescaped names");
        assert_eq!(&*sample.containers[0].name, "c1");
    }

    /// A list the size of a 20,000-pod cluster's answer decodes, and container names are shared.
    #[test]
    fn a_fifteen_megabyte_list() {
        let mut body =
            String::from(r#"{"kind":"PodMetricsList","apiVersion":"metrics.k8s.io/v1beta1","metadata":{},"items":["#);
        let pods = 24_000;
        for i in 0..pods {
            if i > 0 {
                body.push(',');
            }
            body.push_str(&format!(
                r#"{{"metadata":{{"name":"workload-{i:05}-7c9f8d6b5-x2k4q","namespace":"team-{ns:03}","creationTimestamp":"2026-12-17T01:01:50Z","labels":{{"app.kubernetes.io/name":"workload-{i:05}","app.kubernetes.io/instance":"workload-{i:05}","app.kubernetes.io/managed-by":"Helm","pod-template-hash":"7c9f8d6b5","tier":"backend","padding":"{pad}"}}}},"timestamp":"2026-12-17T01:01:50Z","window":"15.02s","containers":[{{"name":"app","usage":{{"cpu":"{cpu}n","memory":"{mem}Ki"}}}},{{"name":"istio-proxy","usage":{{"cpu":"3m","memory":"40Mi"}}}}]}}"#,
                ns = i % 300,
                pad = "x".repeat(160),
                cpu = 1_000_000 + i,
                mem = 10_000 + i,
            ));
        }
        body.push_str("]}");
        assert!(body.len() > 15_000_000, "{} bytes", body.len());
        let started = Instant::now();
        let samples = decode_pod_list(body.as_bytes()).expect("decodes");
        let elapsed = started.elapsed();
        assert_eq!((samples.len(), samples.containers()), (pods, pods * 2));
        let first = samples.get("team-000", "workload-00000-7c9f8d6b5-x2k4q").expect("first pod");
        let last = samples.get("team-299", "workload-23999-7c9f8d6b5-x2k4q").expect("last pod");
        assert!(Arc::ptr_eq(&first.containers[0].name, &last.containers[0].name), "container names are interned");
        assert_eq!(last.usage.cpu_nanos, 1_000_000 + 23_999 + 3_000_000);
        println!("decoded {} bytes, {pods} pods in {elapsed:?}", body.len());
    }
}
