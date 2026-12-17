//! The cluster overview: one card per well-known kind, counting objects by health state.
//!
//! Cards are computed from the same server-side Table rows the list views use (the columns
//! `kubectl get` prints), so the overview needs no full objects. Columns are looked up by header
//! name; a row whose state cannot be determined (missing column, unrecognised value) lands in an
//! explicit "Unknown" bucket that is part of the totals and of the rendered segments.

use std::sync::LazyLock;

use smallvec::SmallVec;

use crate::types::{Cell, ColumnDef, Row, TypeKey};

/// Colour family of a state. In page definitions: `good | bad | warn | info | neutral`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tone {
    Good,
    Bad,
    Warn,
    Info,
    #[default]
    Neutral,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StateDef {
    pub name: &'static str,
    pub tone: Tone,
}

/// Returned by `classify` for rows that fit none of a card's states.
pub const UNKNOWN: usize = usize::MAX;

/// How the "Unknown" bucket is presented.
pub const UNKNOWN_STATE: StateDef = StateDef { name: "Unknown", tone: Tone::Neutral };

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Pods,
    PersistentVolumeClaims,
    Nodes,
    ReplicaSets,
    DaemonSets,
    StatefulSets,
    CronJobs,
    Jobs,
    /// Kinds with no health of their own: Active unless being deleted.
    Lifecycle,
}

impl Kind {
    /// Headers of the columns the classifier reads, in the order it expects them.
    fn headers(self) -> &'static [&'static str] {
        match self {
            Kind::Pods | Kind::PersistentVolumeClaims | Kind::Nodes => &["Status"],
            Kind::ReplicaSets | Kind::DaemonSets => &["Desired", "Ready"],
            Kind::StatefulSets => &["Ready"],
            Kind::CronJobs => &["Suspend"],
            Kind::Jobs => &["Status", "Completions"],
            Kind::Lifecycle => &[],
        }
    }
}

#[derive(Debug)]
pub struct DashboardCard {
    pub ty: TypeKey,
    pub title: &'static str,
    /// The states a row can be classified into, in display order. "Unknown" is implicit.
    pub states: &'static [StateDef],
    kind: Kind,
}

impl DashboardCard {
    /// Resolves the columns this card reads against a table's column list. Do this once per
    /// table (or column change), then classify rows with the result.
    pub fn classifier(&self, columns: &[ColumnDef]) -> Classifier {
        let mut cols = [None; 2];
        for (slot, header) in cols.iter_mut().zip(self.kind.headers()) {
            *slot = columns.iter().position(|c| c.name.eq_ignore_ascii_case(header));
        }
        Classifier { kind: self.kind, cols }
    }

    /// Index into [`DashboardCard::states`] for one row, or [`UNKNOWN`]. Convenience for single
    /// rows; use [`DashboardCard::classifier`] in loops.
    pub fn classify(&self, columns: &[ColumnDef], row: &Row) -> usize {
        self.classifier(columns).classify(row)
    }

    /// The definition for a state index returned by `classify` ([`UNKNOWN_STATE`] for
    /// [`UNKNOWN`] or anything out of range).
    pub fn state(&self, index: usize) -> &StateDef {
        self.states.get(index).unwrap_or(&UNKNOWN_STATE)
    }
}

/// A card's classification rule bound to a concrete column layout.
#[derive(Clone, Copy, Debug)]
pub struct Classifier {
    kind: Kind,
    cols: [Option<usize>; 2],
}

impl Classifier {
    fn cell<'a>(&self, row: &'a Row, slot: usize) -> Option<&'a Cell> {
        row.cells.get(self.cols[slot]?)
    }

    fn text<'a>(&self, row: &'a Row, slot: usize) -> Option<&'a str> {
        self.cell(row, slot)?.as_text().map(str::trim).filter(|s| !s.is_empty())
    }

    fn int(&self, row: &Row, slot: usize) -> Option<i64> {
        match self.cell(row, slot)? {
            Cell::Int(n) => Some(*n),
            Cell::Num(n) if n.is_finite() => Some(*n as i64),
            Cell::Text(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    /// Parses the leading `n/m` of cells like `2/3` or `0/1 of 3`.
    fn ratio(&self, row: &Row, slot: usize) -> Option<(i64, i64)> {
        let (have, rest) = self.text(row, slot)?.split_once('/')?;
        let want_len = rest.bytes().take_while(u8::is_ascii_digit).count();
        Some((have.trim().parse().ok()?, rest[..want_len].parse().ok()?))
    }

    /// Index into the card's states for `row`, or [`UNKNOWN`].
    pub fn classify(&self, row: &Row) -> usize {
        let ready = |ok: bool| if ok { 0 } else { 1 };
        match self.kind {
            Kind::Pods => classify_pod(row.deleting, self.text(row, 0)),
            Kind::PersistentVolumeClaims => match self.text(row, 0) {
                _ if row.deleting => 3,
                Some("Bound") => 0,
                Some("Pending") => 1,
                Some("Lost") => 2,
                Some("Terminating") => 3,
                _ => UNKNOWN,
            },
            // `Ready`, `NotReady`, `Unknown`, each optionally followed by `,SchedulingDisabled`.
            Kind::Nodes => match self.text(row, 0).and_then(|s| s.split(',').next()) {
                Some("Ready") => 0,
                Some("NotReady") => 1,
                _ => UNKNOWN,
            },
            // A workload scaled to zero is ready (the old app counted it as not ready).
            Kind::ReplicaSets | Kind::DaemonSets => match (self.int(row, 0), self.int(row, 1)) {
                (Some(desired), Some(have)) => ready(have >= desired),
                _ => UNKNOWN,
            },
            Kind::StatefulSets => match self.ratio(row, 0) {
                Some((have, want)) => ready(have >= want),
                None => UNKNOWN,
            },
            Kind::CronJobs => match self.cell(row, 0) {
                Some(Cell::Bool(suspended)) => usize::from(*suspended),
                Some(Cell::Text(s)) if s.eq_ignore_ascii_case("false") => 0,
                Some(Cell::Text(s)) if s.eq_ignore_ascii_case("true") => 1,
                _ => UNKNOWN,
            },
            Kind::Jobs => match self.text(row, 0) {
                Some("Complete" | "SuccessCriteriaMet") => 0,
                Some("Failed" | "FailureTarget") => 1,
                Some("Running") => 2,
                Some("Suspended") => 3,
                Some(_) => UNKNOWN,
                // Servers before 1.30 print no Status column; Completions still tells done
                // from in-flight (but cannot tell failed).
                None => match self.ratio(row, 1) {
                    Some((done, want)) if done >= want => 0,
                    Some(_) => 2,
                    None => UNKNOWN,
                },
            },
            Kind::Lifecycle => usize::from(row.deleting),
        }
    }
}

/// Maps kubectl's pod Status column (phase, or the most relevant container reason).
fn classify_pod(deleting: bool, status: Option<&str>) -> usize {
    const RUNNING: usize = 0;
    const COMPLETED: usize = 1;
    const PENDING: usize = 2;
    const FAILED: usize = 3;
    const TERMINATING: usize = 4;
    let Some(status) = status else {
        return if deleting { TERMINATING } else { UNKNOWN };
    };
    match status {
        _ if deleting => TERMINATING,
        "Terminating" => TERMINATING,
        "Running" => RUNNING,
        "Completed" | "Succeeded" => COMPLETED,
        // `NotReady`: sidecars still running after the main containers finished.
        "Pending" | "ContainerCreating" | "PodInitializing" | "SchedulingGated" | "NotReady" => PENDING,
        "Unknown" | "NodeLost" | "ContainerStatusUnknown" => UNKNOWN,
        // `Init:1/3` is init containers progressing; `Init:Error`, `Init:CrashLoopBackOff`, ... are failures.
        s if s.strip_prefix("Init:").is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit())) => PENDING,
        // Everything else kubectl prints here is a failure reason: CrashLoopBackOff, Error,
        // ImagePullBackOff, ErrImagePull, OOMKilled, Evicted, CreateContainerConfigError, ...
        _ => FAILED,
    }
}

const fn state(name: &'static str, tone: Tone) -> StateDef {
    StateDef { name, tone }
}

const ACTIVE: StateDef = state("Active", Tone::Good);
const TERMINATING: StateDef = state("Terminating", Tone::Neutral);
const POD_STATES: &[StateDef] = &[
    state("Running", Tone::Good),
    state("Completed", Tone::Good),
    state("Pending", Tone::Warn),
    state("Failed", Tone::Bad),
    TERMINATING,
];
const PVC_STATES: &[StateDef] =
    &[state("Bound", Tone::Good), state("Pending", Tone::Warn), state("Lost", Tone::Bad), TERMINATING];
const READY_STATES: &[StateDef] = &[state("Ready", Tone::Good), state("NotReady", Tone::Bad)];
const CRONJOB_STATES: &[StateDef] = &[ACTIVE, state("Suspended", Tone::Warn)];
const JOB_STATES: &[StateDef] = &[
    state("Complete", Tone::Good),
    state("Failed", Tone::Bad),
    state("Running", Tone::Info),
    state("Suspended", Tone::Warn),
];
const LIFECYCLE_STATES: &[StateDef] = &[ACTIVE, TERMINATING];

static CARDS: LazyLock<Vec<DashboardCard>> = LazyLock::new(|| {
    let card = |group, version, plural, title, states, kind| DashboardCard {
        ty: TypeKey::new(group, version, plural),
        title,
        states,
        kind,
    };
    vec![
        card("", "v1", "pods", "Pods", POD_STATES, Kind::Pods),
        card("", "v1", "persistentvolumeclaims", "Persistent Volume Claims", PVC_STATES, Kind::PersistentVolumeClaims),
        card("", "v1", "nodes", "Nodes", READY_STATES, Kind::Nodes),
        card(
            "apiextensions.k8s.io",
            "v1",
            "customresourcedefinitions",
            "Custom Resource Definitions",
            LIFECYCLE_STATES,
            Kind::Lifecycle,
        ),
        card("apps", "v1", "replicasets", "ReplicaSets", READY_STATES, Kind::ReplicaSets),
        card("apps", "v1", "daemonsets", "DaemonSets", READY_STATES, Kind::DaemonSets),
        card("apps", "v1", "statefulsets", "StatefulSets", READY_STATES, Kind::StatefulSets),
        card("batch", "v1", "cronjobs", "CronJobs", CRONJOB_STATES, Kind::CronJobs),
        card("batch", "v1", "jobs", "Jobs", JOB_STATES, Kind::Jobs),
        card("", "v1", "resourcequotas", "Resource Quotas", LIFECYCLE_STATES, Kind::Lifecycle),
    ]
});

/// The overview cards, in display order.
pub fn cards() -> &'static [DashboardCard] {
    &CARDS
}

/// Per-state counts for one card.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CardSummary {
    /// All rows, including unknown ones.
    pub total: usize,
    /// One count per entry of the card's `states`, in the same order.
    pub counts: SmallVec<[usize; 6]>,
    /// Rows that fit none of the states.
    pub unknown: usize,
}

impl CardSummary {
    /// The non-empty segments to draw, in state order with "Unknown" last. Their counts always
    /// add up to `total`.
    pub fn segments<'a>(&'a self, card: &'a DashboardCard) -> impl Iterator<Item = (&'a StateDef, usize)> + 'a {
        card.states
            .iter()
            .zip(self.counts.iter().copied())
            .chain(std::iter::once((&UNKNOWN_STATE, self.unknown)))
            .filter(|(_, n)| *n > 0)
    }
}

/// Counts `rows` (cells laid out as `columns`) by the card's states.
pub fn summarize<'a>(
    card: &DashboardCard,
    columns: &[ColumnDef],
    rows: impl IntoIterator<Item = &'a Row>,
) -> CardSummary {
    let classifier = card.classifier(columns);
    let mut summary = CardSummary { total: 0, counts: SmallVec::from_elem(0, card.states.len()), unknown: 0 };
    for row in rows {
        summary.total += 1;
        match summary.counts.get_mut(classifier.classify(row)) {
            Some(count) => *count += 1,
            None => summary.unknown += 1,
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ColumnKind;

    fn columns(names: &[&str]) -> Vec<ColumnDef> {
        names
            .iter()
            .map(|n| ColumnDef {
                name: (*n).into(),
                kind: ColumnKind::Text,
                format: "".into(),
                description: "".into(),
                priority: 0,
            })
            .collect()
    }

    fn row(cells: Vec<Cell>) -> Row {
        Row { uid: "u".into(), name: "n".into(), namespace: None, created: None, deleting: false, cells: cells.into() }
    }

    fn text(s: &str) -> Cell {
        Cell::Text(s.into())
    }

    fn card(plural: &str) -> &'static DashboardCard {
        cards().iter().find(|c| &*c.ty.plural == plural).unwrap_or_else(|| panic!("no card for {plural}"))
    }

    /// Classifies a row and returns the state's name.
    fn state_of(plural: &str, headers: &[&str], row: &Row) -> &'static str {
        let card = card(plural);
        card.state(card.classify(&columns(headers), row)).name
    }

    #[test]
    fn card_order_and_types() {
        let keys: Vec<String> = cards().iter().map(|c| c.ty.to_string()).collect();
        assert_eq!(
            keys,
            [
                "v1/pods",
                "v1/persistentvolumeclaims",
                "v1/nodes",
                "apiextensions.k8s.io/v1/customresourcedefinitions",
                "apps/v1/replicasets",
                "apps/v1/daemonsets",
                "apps/v1/statefulsets",
                "batch/v1/cronjobs",
                "batch/v1/jobs",
                "v1/resourcequotas",
            ]
        );
        for card in cards() {
            assert!(!card.states.is_empty() && !card.title.is_empty());
            assert!(card.states.iter().all(|s| s.name != UNKNOWN_STATE.name));
            assert_eq!(card.state(UNKNOWN), &UNKNOWN_STATE);
        }
    }

    #[test]
    fn pods() {
        let headers = ["Name", "Ready", "Status", "Restarts", "Age"];
        let pod = |status: &str| row(vec![text("p"), text("1/1"), text(status), text("0"), Cell::Time(0)]);
        let cases = [
            ("Running", "Running"),
            ("Completed", "Completed"),
            ("Succeeded", "Completed"),
            ("Pending", "Pending"),
            ("ContainerCreating", "Pending"),
            ("PodInitializing", "Pending"),
            ("SchedulingGated", "Pending"),
            ("Init:0/2", "Pending"),
            ("Init:Error", "Failed"),
            ("Init:CrashLoopBackOff", "Failed"),
            ("CrashLoopBackOff", "Failed"),
            ("Error", "Failed"),
            ("ImagePullBackOff", "Failed"),
            ("ErrImagePull", "Failed"),
            ("OOMKilled", "Failed"),
            ("Evicted", "Failed"),
            ("CreateContainerConfigError", "Failed"),
            ("Terminating", "Terminating"),
            ("Unknown", "Unknown"),
            ("", "Unknown"),
        ];
        for (status, want) in cases {
            assert_eq!(state_of("pods", &headers, &pod(status)), want, "{status}");
        }
        // The deletion timestamp wins over whatever the status says, even with no status at all.
        let mut deleting = pod("Running");
        deleting.deleting = true;
        assert_eq!(state_of("pods", &headers, &deleting), "Terminating");
        assert_eq!(state_of("pods", &["Name"], &deleting), "Terminating");
        // Missing column, short row, non-text cell: Unknown rather than a guess or a panic.
        assert_eq!(state_of("pods", &["Name", "Age"], &pod("Running")), "Unknown");
        assert_eq!(state_of("pods", &headers, &row(vec![text("p")])), "Unknown");
        assert_eq!(state_of("pods", &["Status"], &row(vec![Cell::Int(1)])), "Unknown");
        // Header lookup ignores case.
        assert_eq!(state_of("pods", &["NAME", "READY", "STATUS"], &pod("Running")), "Running");
        let tones: Vec<Tone> = card("pods").states.iter().map(|s| s.tone).collect();
        assert_eq!(tones, [Tone::Good, Tone::Good, Tone::Warn, Tone::Bad, Tone::Neutral]);
    }

    #[test]
    fn persistent_volume_claims() {
        let headers = ["Name", "Status", "Volume"];
        let pvc = |status: &str| row(vec![text("c"), text(status), text("pv")]);
        for (status, want) in [
            ("Bound", "Bound"),
            ("Pending", "Pending"),
            ("Lost", "Lost"),
            ("Terminating", "Terminating"),
            ("Weird", "Unknown"),
        ] {
            assert_eq!(state_of("persistentvolumeclaims", &headers, &pvc(status)), want);
        }
        let mut deleting = pvc("Bound");
        deleting.deleting = true;
        assert_eq!(state_of("persistentvolumeclaims", &headers, &deleting), "Terminating");
    }

    #[test]
    fn nodes() {
        let headers = ["Name", "Status", "Roles"];
        let node = |status: &str| row(vec![text("n"), text(status), text("worker")]);
        for (status, want) in [
            ("Ready", "Ready"),
            ("Ready,SchedulingDisabled", "Ready"),
            ("NotReady", "NotReady"),
            ("NotReady,SchedulingDisabled", "NotReady"),
            ("Unknown", "Unknown"),
        ] {
            assert_eq!(state_of("nodes", &headers, &node(status)), want);
        }
    }

    #[test]
    fn replicasets_and_daemonsets() {
        let rs = ["Name", "Desired", "Current", "Ready", "Age"];
        let set = |desired: Cell, ready: Cell| row(vec![text("r"), desired, Cell::Int(9), ready, Cell::Time(0)]);
        assert_eq!(state_of("replicasets", &rs, &set(Cell::Int(3), Cell::Int(3))), "Ready");
        assert_eq!(state_of("replicasets", &rs, &set(Cell::Int(3), Cell::Int(2))), "NotReady");
        assert_eq!(state_of("replicasets", &rs, &set(Cell::Int(0), Cell::Int(0))), "Ready");
        assert_eq!(state_of("replicasets", &rs, &set(text("3"), text("3"))), "Ready");
        assert_eq!(state_of("replicasets", &rs, &set(Cell::Num(3.0), Cell::Num(1.0))), "NotReady");
        assert_eq!(state_of("replicasets", &rs, &set(Cell::Int(3), Cell::Empty)), "Unknown");
        assert_eq!(state_of("replicasets", &["Name", "Desired"], &set(Cell::Int(3), Cell::Int(3))), "Unknown");

        let ds = ["Name", "Desired", "Current", "Ready", "Up-to-date", "Available"];
        assert_eq!(state_of("daemonsets", &ds, &set(Cell::Int(5), Cell::Int(5))), "Ready");
        assert_eq!(state_of("daemonsets", &ds, &set(Cell::Int(5), Cell::Int(4))), "NotReady");
    }

    #[test]
    fn statefulsets() {
        let headers = ["Name", "Ready", "Age"];
        let sts = |ready: &str| row(vec![text("s"), text(ready)]);
        assert_eq!(state_of("statefulsets", &headers, &sts("3/3")), "Ready");
        assert_eq!(state_of("statefulsets", &headers, &sts("0/0")), "Ready");
        assert_eq!(state_of("statefulsets", &headers, &sts("2/3")), "NotReady");
        assert_eq!(state_of("statefulsets", &headers, &sts("three")), "Unknown");
        assert_eq!(state_of("statefulsets", &headers, &sts("/")), "Unknown");
    }

    #[test]
    fn cronjobs() {
        let headers = ["Name", "Schedule", "Timezone", "Suspend", "Active"];
        let cj = |suspend: Cell| row(vec![text("c"), text("* * * * *"), text("<none>"), suspend, Cell::Int(0)]);
        assert_eq!(state_of("cronjobs", &headers, &cj(Cell::Bool(false))), "Active");
        assert_eq!(state_of("cronjobs", &headers, &cj(Cell::Bool(true))), "Suspended");
        assert_eq!(state_of("cronjobs", &headers, &cj(text("False"))), "Active");
        assert_eq!(state_of("cronjobs", &headers, &cj(text("True"))), "Suspended");
        assert_eq!(state_of("cronjobs", &headers, &cj(Cell::Empty)), "Unknown");
    }

    #[test]
    fn jobs() {
        let headers = ["Name", "Status", "Completions", "Duration"];
        let job = |status: &str, completions: &str| row(vec![text("j"), text(status), text(completions)]);
        for (status, want) in [
            ("Complete", "Complete"),
            ("SuccessCriteriaMet", "Complete"),
            ("Failed", "Failed"),
            ("FailureTarget", "Failed"),
            ("Running", "Running"),
            ("Suspended", "Suspended"),
            ("Terminating", "Unknown"),
        ] {
            assert_eq!(state_of("jobs", &headers, &job(status, "0/1")), want);
        }
        // No Status column (older servers): fall back to Completions.
        let old = ["Name", "Completions", "Duration"];
        let old_job = |completions: &str| row(vec![text("j"), text(completions)]);
        assert_eq!(state_of("jobs", &old, &old_job("1/1")), "Complete");
        assert_eq!(state_of("jobs", &old, &old_job("0/1")), "Running");
        assert_eq!(state_of("jobs", &old, &old_job("2/1 of 3")), "Complete");
        assert_eq!(state_of("jobs", &old, &old_job("0/1 of 3")), "Running");
        assert_eq!(state_of("jobs", &["Name"], &old_job("1/1")), "Unknown");
    }

    #[test]
    fn lifecycle_kinds() {
        for plural in ["customresourcedefinitions", "resourcequotas"] {
            let mut r = row(vec![text("x")]);
            assert_eq!(state_of(plural, &["Name", "Created At"], &r), "Active");
            assert_eq!(state_of(plural, &[], &r), "Active");
            r.deleting = true;
            assert_eq!(state_of(plural, &["Name"], &r), "Terminating");
        }
    }

    #[test]
    fn summary_counts_unknown() {
        let headers = columns(&["Name", "Status"]);
        let rows: Vec<Row> = ["Running", "Running", "Completed", "CrashLoopBackOff", "Unknown", ""]
            .iter()
            .map(|s| row(vec![text("p"), text(s)]))
            .collect();
        let card = card("pods");
        let summary = summarize(card, &headers, &rows);
        assert_eq!(summary.total, 6);
        assert_eq!(summary.counts.as_slice(), [2, 1, 0, 1, 0]);
        assert_eq!(summary.unknown, 2);
        let segments: Vec<(&str, Tone, usize)> = summary.segments(card).map(|(s, n)| (s.name, s.tone, n)).collect();
        assert_eq!(
            segments,
            [
                ("Running", Tone::Good, 2),
                ("Completed", Tone::Good, 1),
                ("Failed", Tone::Bad, 1),
                ("Unknown", Tone::Neutral, 2)
            ]
        );
        assert_eq!(segments.iter().map(|s| s.2).sum::<usize>(), summary.total);

        let empty = summarize(card, &headers, std::iter::empty());
        assert_eq!((empty.total, empty.unknown, empty.counts.len()), (0, 0, 5));
        assert_eq!(empty.segments(card).count(), 0);
    }
}
