// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! The containers of a pod, as far as reading their logs is concerned: which exist, of which
//! kind, and what each is doing right now.

use std::sync::Arc;

use serde_json::Value;

use crate::format::parse_rfc3339;

/// Where a container is declared in the pod spec.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ContainerKind {
    /// `spec.containers`.
    Regular,
    /// `spec.initContainers` (including restartable "sidecar" init containers).
    Init,
    /// `spec.ephemeralContainers` (`kubectl debug`).
    Ephemeral,
}

/// What a container is doing, from the pod's status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContainerState {
    /// The pod has no status for the container yet (not scheduled, or just created).
    NotStarted,
    /// `reason` is the kubelet's, e.g. `ContainerCreating`, `PodInitializing`,
    /// `ImagePullBackOff`, `CrashLoopBackOff`.
    Waiting {
        reason: Arc<str>,
    },
    Running,
    Terminated {
        exit_code: i32,
        reason: Arc<str>,
    },
}

/// One container of a pod.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerInfo {
    pub name: Arc<str>,
    pub kind: ContainerKind,
    pub state: ContainerState,
    pub restart_count: u32,
    /// Runtime id of the current (or last) instance; empty before the first start.
    pub container_id: Arc<str>,
    /// How the instance before the current one ended, if there was one: its logs are what
    /// `previous` reads, and what a crash-looping container shows while it waits.
    pub last_termination: Option<Termination>,
    /// When the current instance started (unix seconds), while it is running.
    pub started_at: Option<i64>,
}

/// The end of a container instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Termination {
    pub exit_code: i32,
    pub reason: Arc<str>,
    /// Unix seconds.
    pub finished_at: Option<i64>,
}

impl ContainerInfo {
    /// Whether an instance exists (or existed) whose log can be read at all.
    pub fn has_logs(&self) -> bool {
        match self.state {
            ContainerState::Running | ContainerState::Terminated { .. } => true,
            ContainerState::Waiting { .. } | ContainerState::NotStarted => self.last_termination.is_some(),
        }
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn termination(state: &Value) -> Option<Termination> {
    let terminated = state.get("terminated")?;
    Some(Termination {
        exit_code: terminated.get("exitCode").and_then(Value::as_i64).unwrap_or(0) as i32,
        reason: text(terminated, "reason").into(),
        finished_at: parse_rfc3339(text(terminated, "finishedAt")),
    })
}

/// The containers of a pod object, regular ones first (in spec order), then init containers,
/// then ephemeral ones.
pub fn containers_of(pod: &Value) -> Vec<ContainerInfo> {
    const SOURCES: [(ContainerKind, &str, &str); 3] = [
        (ContainerKind::Regular, "containers", "containerStatuses"),
        (ContainerKind::Init, "initContainers", "initContainerStatuses"),
        (ContainerKind::Ephemeral, "ephemeralContainers", "ephemeralContainerStatuses"),
    ];
    let list = |parent: &str, key: &str| -> &[Value] {
        pod.get(parent).and_then(|p| p.get(key)).and_then(Value::as_array).map_or(&[], Vec::as_slice)
    };
    let mut containers = Vec::new();
    for (kind, spec_key, status_key) in SOURCES {
        let statuses = list("status", status_key);
        for spec in list("spec", spec_key) {
            let name = text(spec, "name");
            if name.is_empty() {
                continue;
            }
            let status = statuses.iter().find(|status| text(status, "name") == name);
            let current = status.and_then(|status| status.get("state"));
            let state = match current {
                None => ContainerState::NotStarted,
                Some(state) => {
                    if let Some(terminated) = termination(state) {
                        ContainerState::Terminated { exit_code: terminated.exit_code, reason: terminated.reason }
                    } else if state.get("running").is_some() {
                        ContainerState::Running
                    } else if let Some(waiting) = state.get("waiting") {
                        ContainerState::Waiting { reason: text(waiting, "reason").into() }
                    } else {
                        ContainerState::NotStarted
                    }
                }
            };
            containers.push(ContainerInfo {
                name: name.into(),
                kind,
                state,
                restart_count: status
                    .and_then(|status| status.get("restartCount"))
                    .and_then(Value::as_u64)
                    .map_or(0, |count| u32::try_from(count).unwrap_or(u32::MAX)),
                container_id: status.map_or("", |status| text(status, "containerID")).into(),
                last_termination: status.and_then(|status| status.get("lastState")).and_then(termination),
                started_at: current
                    .and_then(|state| state.get("running"))
                    .and_then(|running| parse_rfc3339(text(running, "startedAt"))),
            });
        }
    }
    containers
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn finds_regular_init_and_ephemeral_containers_with_their_states() {
        let pod = json!({
            "spec": {
                "initContainers": [{"name": "init-sysctl"}, {"name": "istio-init"}],
                "containers": [{"name": "opensearch"}, {"name": "exporter"}, {"name": "shipper"}, {"name": "new"}],
                "ephemeralContainers": [{"name": "debugger-x7k2p"}],
            },
            "status": {
                "initContainerStatuses": [
                    {"name": "init-sysctl", "restartCount": 0, "containerID": "containerd://aa",
                     "state": {"terminated": {"exitCode": 0, "reason": "Completed", "finishedAt": "2026-12-16T01:02:03Z"}}},
                ],
                "containerStatuses": [
                    {"name": "exporter", "restartCount": 0, "containerID": "containerd://bb",
                     "state": {"running": {"startedAt": "2026-12-16T01:02:03Z"}}, "lastState": {}},
                    {"name": "opensearch", "restartCount": 14, "containerID": "containerd://cc",
                     "state": {"waiting": {"reason": "CrashLoopBackOff", "message": "back-off 5m0s"}},
                     "lastState": {"terminated": {"exitCode": 137, "reason": "OOMKilled", "finishedAt": "2026-12-16T01:00:00Z"}}},
                    {"name": "shipper", "restartCount": 0, "state": {"waiting": {"reason": "ContainerCreating"}}},
                ],
                "ephemeralContainerStatuses": [
                    {"name": "debugger-x7k2p", "containerID": "containerd://dd",
                     "state": {"terminated": {"exitCode": 130, "reason": "Error"}}},
                ],
            },
        });
        let containers = containers_of(&pod);
        let summary: Vec<(&str, ContainerKind, &ContainerState, u32, bool)> =
            containers.iter().map(|c| (&*c.name, c.kind, &c.state, c.restart_count, c.has_logs())).collect();
        let waiting = |reason: &str| ContainerState::Waiting { reason: reason.into() };
        let terminated = |exit_code, reason: &str| ContainerState::Terminated { exit_code, reason: reason.into() };
        assert_eq!(
            summary,
            [
                ("opensearch", ContainerKind::Regular, &waiting("CrashLoopBackOff"), 14, true),
                ("exporter", ContainerKind::Regular, &ContainerState::Running, 0, true),
                ("shipper", ContainerKind::Regular, &waiting("ContainerCreating"), 0, false),
                ("new", ContainerKind::Regular, &ContainerState::NotStarted, 0, false),
                ("init-sysctl", ContainerKind::Init, &terminated(0, "Completed"), 0, true),
                ("istio-init", ContainerKind::Init, &ContainerState::NotStarted, 0, false),
                ("debugger-x7k2p", ContainerKind::Ephemeral, &terminated(130, "Error"), 0, true),
            ]
        );
        assert_eq!(&*containers[0].container_id, "containerd://cc");
        assert_eq!(
            containers[0].last_termination,
            Some(Termination { exit_code: 137, reason: "OOMKilled".into(), finished_at: Some(1_797_382_800) })
        );
        assert_eq!(containers[1].last_termination, None);
        assert_eq!(containers[1].started_at, Some(1_797_382_923));
        assert_eq!(containers[3].container_id.len(), 0);
    }

    #[test]
    fn tolerates_pods_without_spec_or_status() {
        assert_eq!(containers_of(&json!({})), []);
        assert_eq!(containers_of(&json!({"spec": {"containers": "nonsense"}, "status": null})), []);
        let unscheduled = containers_of(&json!({"spec": {"containers": [{"name": "app"}, {"image": "nameless"}]}}));
        assert_eq!(unscheduled.len(), 1);
        assert_eq!(unscheduled[0].state, ContainerState::NotStarted);
    }
}
