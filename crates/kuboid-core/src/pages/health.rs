//! Health of one related row, read from the cells `kubectl get` would print.
//!
//! Columns are found by header, ignoring case. In order: the definition's own `status` rule,
//! `Terminating` for a row being deleted, the rule of a known kind, then the generic rule (the
//! first of `Status`, `Phase`, `Health`, `State`, `Ready`, `Available`).

use std::sync::Arc;

use super::model::Tone;
use super::template::Tones;
use crate::format::cell_text;
use crate::types::{Cell, ColumnDef, Row, TypeKey};

#[derive(Clone, Debug, PartialEq)]
pub struct Health {
    pub text: Arc<str>,
    pub tone: Tone,
    /// `None` when the kind has no notion of readiness (counted in totals only).
    pub ready: Option<bool>,
}

impl Health {
    fn new(text: impl Into<Arc<str>>, tone: Tone, ready: Option<bool>) -> Self {
        Self { text: text.into(), tone, ready }
    }

    fn unknown() -> Self {
        Self::new("", Tone::Neutral, None)
    }
}

/// A definition's `status: {column, tones}` override.
#[derive(Clone, Debug, PartialEq)]
pub struct StatusRule {
    pub column: Arc<str>,
    pub tones: Tones,
}

/// Tone of a `Status`/`Phase` table cell, for any kind (pod phases and reasons, node conditions,
/// namespace and volume phases, ...). Bad wins over warn: `Init:CrashLoopBackOff` is bad.
/// (The app's `theme::cell_status_tone` is the same table.)
pub fn status_tone(text: &str) -> Tone {
    const BAD: &[&str] = &[
        "BackOff",
        "Error",
        "Failed",
        "ErrImage",
        "OOMKilled",
        "NotReady",
        "Lost",
        "Evicted",
        "Invalid",
        "Unschedulable",
        "DeadlineExceeded",
        "Unhealthy",
    ];
    const WARN: &[&str] = &[
        "Pending",
        "ContainerCreating",
        "PodInitializing",
        "Init:",
        "Terminating",
        "SchedulingDisabled",
        "Progressing",
        "Released",
        "Unknown",
    ];
    const GOOD: &[&str] =
        &["Running", "Active", "Bound", "Ready", "Completed", "Succeeded", "Complete", "Available", "Healthy", "True"];
    if BAD.iter().any(|bad| text.contains(bad)) {
        Tone::Bad
    } else if WARN.iter().any(|warn| text.contains(warn)) {
        Tone::Warn
    } else if GOOD.contains(&text) {
        Tone::Good
    } else {
        Tone::Neutral
    }
}

/// The leading `n/m` of cells like `2/3` or `0/1 of 3`.
pub fn ready_ratio(text: &str) -> Option<(i64, i64)> {
    let (have, rest) = text.trim().split_once('/')?;
    let want_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    Some((have.trim().parse().ok()?, rest[..want_len].parse().ok()?))
}

/// Index of the column with `header`, ignoring case.
pub fn column_index(columns: &[ColumnDef], header: &str) -> Option<usize> {
    columns.iter().position(|column| column.name.eq_ignore_ascii_case(header))
}

/// The cell of `row` under `header`.
pub fn cell<'a>(columns: &[ColumnDef], row: &'a Row, header: &str) -> Option<&'a Cell> {
    row.cells.get(column_index(columns, header)?)
}

/// A cell as trimmed text (`None` for an empty cell and kubectl's `<none>`).
fn text(columns: &[ColumnDef], row: &Row, header: &str) -> Option<String> {
    let cell = cell(columns, row, header)?;
    let text = cell_text(cell, 0);
    let text = text.trim();
    (!text.is_empty() && text != "<none>").then(|| text.to_owned())
}

fn int(columns: &[ColumnDef], row: &Row, header: &str) -> Option<i64> {
    match cell(columns, row, header)? {
        Cell::Int(n) => Some(*n),
        Cell::Num(n) if n.is_finite() => Some(*n as i64),
        Cell::Text(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn ratio_health(have: i64, want: i64) -> Health {
    let ready = have >= want;
    // Nothing wanted (scaled to zero) is neither a problem nor a success.
    let tone = match (ready, want) {
        (true, 0) => Tone::Neutral,
        (true, _) => Tone::Good,
        (false, _) => Tone::Warn,
    };
    Health::new(format!("{have}/{want}"), tone, Some(ready))
}

/// Health of `row` of a table of `ty`, with an optional definition override.
pub fn row_health(ty: &TypeKey, columns: &[ColumnDef], row: &Row, rule: Option<&StatusRule>) -> Health {
    if let Some(rule) = rule {
        let text = text(columns, row, &rule.column).unwrap_or_default();
        let tone = rule.tones.tone(&serde_json::Value::String(text.clone()));
        return Health::new(text, tone, Some(tone == Tone::Good));
    }
    if row.deleting {
        return Health::new("Terminating", Tone::Warn, Some(false));
    }
    let status = || text(columns, row, "Status");
    match (&*ty.group, &*ty.plural) {
        ("", "pods") => {
            let Some(status) = status() else { return Health::unknown() };
            let ratio = text(columns, row, "Ready").and_then(|ready| ready_ratio(&ready));
            match (status.as_str(), ratio) {
                ("Running", Some((have, want))) if have < want => {
                    Health::new(format!("Running {have}/{want}"), Tone::Warn, Some(false))
                }
                ("Running", _) => Health::new(status, Tone::Good, Some(true)),
                ("Completed" | "Succeeded", _) => Health::new(status, Tone::Good, Some(true)),
                _ => {
                    let tone = match status_tone(&status) {
                        Tone::Neutral | Tone::Good => Tone::Warn,
                        tone => tone,
                    };
                    Health::new(status, tone, Some(false))
                }
            }
        }
        ("apps", "deployments" | "statefulsets") => match text(columns, row, "Ready").and_then(|r| ready_ratio(&r)) {
            Some((have, want)) => ratio_health(have, want),
            None => Health::unknown(),
        },
        ("apps", "replicasets" | "daemonsets") => match (int(columns, row, "Ready"), int(columns, row, "Desired")) {
            (Some(have), Some(want)) => ratio_health(have, want),
            _ => Health::unknown(),
        },
        ("batch", "jobs") => {
            let completions = text(columns, row, "Completions");
            let state = status().or_else(|| {
                // Older servers print no Status column: read the completions.
                let (have, want) = ready_ratio(completions.as_deref()?)?;
                Some(if have >= want { "Complete" } else { "Running" }.to_owned())
            });
            match state.as_deref() {
                Some("Complete") => Health::new("Complete", Tone::Good, Some(true)),
                Some("Running") => Health::new("Running", Tone::Info, Some(false)),
                Some("Failed") => Health::new("Failed", Tone::Bad, Some(false)),
                Some(other) => Health::new(other, Tone::Warn, Some(false)),
                None => Health::unknown(),
            }
        }
        ("batch", "cronjobs") => match cell(columns, row, "Suspend") {
            Some(Cell::Bool(true)) => Health::new("Suspended", Tone::Warn, Some(false)),
            Some(Cell::Text(s)) if s.eq_ignore_ascii_case("true") => Health::new("Suspended", Tone::Warn, Some(false)),
            Some(_) => Health::new("Active", Tone::Good, Some(true)),
            None => Health::unknown(),
        },
        ("", "persistentvolumeclaims" | "persistentvolumes") => match status() {
            Some(status) => {
                let bound = status == "Bound";
                let tone = if bound { Tone::Good } else { warn_unless_bad(&status) };
                Health::new(status, tone, Some(bound))
            }
            None => Health::unknown(),
        },
        ("", "nodes") => match status() {
            Some(status) => {
                let ready = status.starts_with("Ready") && !status.contains("SchedulingDisabled");
                let tone = if ready { Tone::Good } else { warn_unless_bad(&status) };
                Health::new(status, tone, Some(ready))
            }
            None => Health::unknown(),
        },
        ("", "namespaces") => match status() {
            Some(status) => {
                let active = status == "Active";
                let tone = if active { Tone::Good } else { warn_unless_bad(&status) };
                Health::new(status, tone, Some(active))
            }
            None => Health::unknown(),
        },
        _ => generic_health(columns, row),
    }
}

fn warn_unless_bad(status: &str) -> Tone {
    match status_tone(status) {
        Tone::Bad => Tone::Bad,
        _ => Tone::Warn,
    }
}

/// Any other kind: the first present of the usual status columns.
fn generic_health(columns: &[ColumnDef], row: &Row) -> Health {
    for header in ["Status", "Phase", "Health", "State", "Ready", "Available"] {
        let Some(cell) = cell(columns, row, header) else { continue };
        let text = match cell {
            Cell::Bool(true) => "True".to_owned(),
            Cell::Bool(false) => "False".to_owned(),
            other => cell_text(other, 0).trim().to_owned(),
        };
        if text.is_empty() || text == "<none>" {
            continue;
        }
        let tone = super::template::default_tone(&text);
        return Health::new(text, tone, (tone != Tone::Neutral).then_some(tone == Tone::Good));
    }
    Health::unknown()
}

/// The cell columns a related list shows for rows of `ty`, by header. Empty: the first three
/// default columns that are not `Name` or `Age` (see [`fallback_columns`]).
pub fn default_columns(ty: &TypeKey) -> &'static [&'static str] {
    match (&*ty.group, &*ty.plural) {
        ("", "pods") => &["Ready", "Status", "Restarts", "Node"],
        ("apps", "deployments") => &["Ready", "Up-to-date", "Available"],
        ("apps", "statefulsets") => &["Ready"],
        ("apps", "daemonsets") => &["Desired", "Ready", "Available"],
        ("apps", "replicasets") => &["Desired", "Current", "Ready"],
        ("batch", "jobs") => &["Status", "Completions", "Duration"],
        ("batch", "cronjobs") => &["Schedule", "Suspend", "Last Schedule"],
        ("", "services") => &["Type", "Cluster-IP", "Port(s)"],
        ("", "persistentvolumeclaims") => &["Status", "Capacity", "StorageClass"],
        ("", "persistentvolumes") => &["Capacity", "Status", "Claim"],
        ("", "nodes") => &["Status", "Roles", "Version"],
        _ => &[],
    }
}

/// For kinds without [`default_columns`]: the first three priority-0 columns that are not
/// `Name` or `Age`.
pub fn fallback_columns(columns: &[ColumnDef]) -> Vec<Arc<str>> {
    columns
        .iter()
        .filter(|c| c.priority == 0 && !c.name.eq_ignore_ascii_case("name") && !c.name.eq_ignore_ascii_case("age"))
        .take(3)
        .map(|c| c.name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::testing::rows;

    fn health(group: &str, plural: &str, headers: &[&str], cells: &[&str]) -> (String, Tone, Option<bool>) {
        let (columns, rows) = rows(headers, &[cells]);
        let h = row_health(&TypeKey::new(group, "v1", plural), &columns, &rows[0], None);
        (h.text.to_string(), h.tone, h.ready)
    }

    #[test]
    fn known_kinds() {
        let pod = |ready: &str, status: &str| health("", "pods", &["Name", "Ready", "Status"], &["p", ready, status]);
        assert_eq!(pod("2/2", "Running"), ("Running".into(), Tone::Good, Some(true)));
        assert_eq!(pod("1/2", "Running"), ("Running 1/2".into(), Tone::Warn, Some(false)));
        assert_eq!(pod("0/1", "Completed"), ("Completed".into(), Tone::Good, Some(true)));
        assert_eq!(pod("0/1", "CrashLoopBackOff"), ("CrashLoopBackOff".into(), Tone::Bad, Some(false)));
        assert_eq!(pod("0/1", "Pending"), ("Pending".into(), Tone::Warn, Some(false)));
        assert_eq!(pod("0/1", "SomethingNew"), ("SomethingNew".into(), Tone::Warn, Some(false)));
        assert_eq!(health("", "pods", &["Name"], &["p"]), (String::new(), Tone::Neutral, None));

        let ready = |plural: &str, ready: &str| health("apps", plural, &["Name", "Ready"], &["x", ready]);
        assert_eq!(ready("deployments", "3/3"), ("3/3".into(), Tone::Good, Some(true)));
        assert_eq!(ready("deployments", "1/3"), ("1/3".into(), Tone::Warn, Some(false)));
        assert_eq!(ready("statefulsets", "0/0"), ("0/0".into(), Tone::Neutral, Some(true)));
        assert_eq!(ready("statefulsets", "2/3"), ("2/3".into(), Tone::Warn, Some(false)));

        let sets = |plural: &str, desired: &str, ready: &str| {
            health("apps", plural, &["Name", "Desired", "Current", "Ready"], &["x", desired, desired, ready])
        };
        assert_eq!(sets("replicasets", "3", "3"), ("3/3".into(), Tone::Good, Some(true)));
        assert_eq!(sets("daemonsets", "5", "4"), ("4/5".into(), Tone::Warn, Some(false)));

        let job = |status: &str| health("batch", "jobs", &["Name", "Status", "Completions"], &["j", status, "0/1"]);
        assert_eq!(job("Complete"), ("Complete".into(), Tone::Good, Some(true)));
        assert_eq!(job("Running"), ("Running".into(), Tone::Info, Some(false)));
        assert_eq!(job("Failed"), ("Failed".into(), Tone::Bad, Some(false)));
        assert_eq!(job("Suspended"), ("Suspended".into(), Tone::Warn, Some(false)));
        let old = |completions: &str| health("batch", "jobs", &["Name", "Completions"], &["j", completions]);
        assert_eq!(old("1/1"), ("Complete".into(), Tone::Good, Some(true)));
        assert_eq!(old("0/1"), ("Running".into(), Tone::Info, Some(false)));

        let cron = |suspend: &str| health("batch", "cronjobs", &["Name", "Suspend"], &["c", suspend]);
        assert_eq!(cron("False"), ("Active".into(), Tone::Good, Some(true)));
        assert_eq!(cron("True"), ("Suspended".into(), Tone::Warn, Some(false)));

        let volume = |plural: &str, status: &str| health("", plural, &["Name", "Status"], &["v", status]);
        assert_eq!(volume("persistentvolumeclaims", "Bound"), ("Bound".into(), Tone::Good, Some(true)));
        assert_eq!(volume("persistentvolumeclaims", "Pending"), ("Pending".into(), Tone::Warn, Some(false)));
        assert_eq!(volume("persistentvolumeclaims", "Lost"), ("Lost".into(), Tone::Bad, Some(false)));
        assert_eq!(volume("persistentvolumes", "Released"), ("Released".into(), Tone::Warn, Some(false)));
        assert_eq!(volume("persistentvolumes", "Available"), ("Available".into(), Tone::Warn, Some(false)));

        let node = |status: &str| health("", "nodes", &["Name", "Status"], &["n", status]);
        assert_eq!(node("Ready"), ("Ready".into(), Tone::Good, Some(true)));
        assert_eq!(node("Ready,SchedulingDisabled"), ("Ready,SchedulingDisabled".into(), Tone::Warn, Some(false)));
        assert_eq!(node("NotReady"), ("NotReady".into(), Tone::Bad, Some(false)));

        let namespace = |status: &str| health("", "namespaces", &["Name", "Status"], &["n", status]);
        assert_eq!(namespace("Active"), ("Active".into(), Tone::Good, Some(true)));
        assert_eq!(namespace("Terminating"), ("Terminating".into(), Tone::Warn, Some(false)));
    }

    #[test]
    fn any_other_kind_reads_the_usual_columns() {
        let crd = |headers: &[&str], cells: &[&str]| health("example.com", "widgets", headers, cells);
        assert_eq!(crd(&["Name", "Health", "Nodes"], &["c", "green", "6"]), ("green".into(), Tone::Good, Some(true)));
        assert_eq!(crd(&["Name", "health"], &["c", "yellow"]), ("yellow".into(), Tone::Warn, Some(false)));
        assert_eq!(crd(&["Name", "Health"], &["c", "red"]), ("red".into(), Tone::Bad, Some(false)));
        assert_eq!(crd(&["Name", "Phase"], &["c", "Healthy"]), ("Healthy".into(), Tone::Good, Some(true)));
        assert_eq!(crd(&["Name", "Phase"], &["c", "Reticulating"]), ("Reticulating".into(), Tone::Neutral, None));
        assert_eq!(crd(&["Name", "Ready"], &["c", "2/3"]), ("2/3".into(), Tone::Warn, Some(false)));
        assert_eq!(crd(&["Name", "Ready"], &["c", "True"]), ("True".into(), Tone::Good, Some(true)));
        assert_eq!(crd(&["Name", "Available"], &["c", "False"]), ("False".into(), Tone::Warn, Some(false)));
        assert_eq!(
            crd(&["Name", "Status", "Phase"], &["c", "", "Failed"]),
            ("Failed".into(), Tone::Bad, Some(false)),
            "an empty Status falls through to Phase"
        );
        assert_eq!(crd(&["Name", "Data"], &["c", "3"]), (String::new(), Tone::Neutral, None));
    }

    #[test]
    fn deleting_rows_and_definition_rules() {
        let (columns, mut rows) = rows(&["Name", "Ready", "Status", "State"], &[&["p", "1/1", "Running", "CREATED"]]);
        let pods = TypeKey::new("", "v1", "pods");
        let tones =
            Tones::compile(&[("CREATED".to_owned(), Tone::Good), ("*".to_owned(), Tone::Bad)].into_iter().collect());
        let rule = StatusRule { column: "state".into(), tones: tones.expect("valid") };
        let h = row_health(&pods, &columns, &rows[0], Some(&rule));
        assert_eq!((&*h.text, h.tone, h.ready), ("CREATED", Tone::Good, Some(true)));
        rows[0].deleting = true;
        let h = row_health(&pods, &columns, &rows[0], None);
        assert_eq!((&*h.text, h.tone, h.ready), ("Terminating", Tone::Warn, Some(false)));
        // The definition's rule is asked first, even for a row being deleted.
        assert_eq!(row_health(&pods, &columns, &rows[0], Some(&rule)).tone, Tone::Good);
    }

    #[test]
    fn status_cells_and_ratios() {
        for (text, tone) in [
            ("Running", Tone::Good),
            ("Init:0/2", Tone::Warn),
            ("Ready,SchedulingDisabled", Tone::Warn),
            ("Init:CrashLoopBackOff", Tone::Bad),
            ("NotReady,SchedulingDisabled", Tone::Bad),
            ("", Tone::Neutral),
            ("<none>", Tone::Neutral),
        ] {
            assert_eq!(status_tone(text), tone, "{text:?}");
        }
        assert_eq!(ready_ratio("2/3"), Some((2, 3)));
        assert_eq!(ready_ratio(" 0/1 of 3"), Some((0, 1)));
        assert_eq!(ready_ratio("True"), None);
        assert_eq!(ready_ratio("a/b"), None);
    }

    #[test]
    fn default_columns_per_kind() {
        assert_eq!(default_columns(&TypeKey::new("", "v1", "pods")), ["Ready", "Status", "Restarts", "Node"]);
        assert_eq!(default_columns(&TypeKey::new("apps", "v1", "statefulsets")), ["Ready"]);
        assert!(default_columns(&TypeKey::new("example.com", "v1", "widgets")).is_empty());
        let (columns, _) = rows(&["Name", "Health", "Nodes", "Version", "Stable", "Age"], &[]);
        assert_eq!(fallback_columns(&columns).iter().map(|c| &**c).collect::<Vec<_>>(), ["Health", "Nodes", "Version"]);
    }
}
