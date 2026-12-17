//! `PageDef` (as written) -> `CompiledPage` (paths and templates parsed, references checked).
//!
//! Everything that can be wrong with a definition is found here, once, when the registry is
//! built, and reported as a [`DefError`] that names the file and the field. Evaluating a
//! compiled page cannot fail.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

pub(super) use super::cond::Cond;
use super::cond::Rule;
use super::def::{
    BadgeDef, BuiltinSection, ColumnDef, CondDef, FieldDef, Format, JoinShow, LinkDef, MetricsDef, PageDef, RelatedDef,
    SectionDef, SortDef,
};
use super::health::StatusRule;
use super::model::{Tone, limits};
use super::path::Path;
use super::template::{Template, TextMap, Tones};

/// A problem with a page definition. Shown in the debug HUD, a toast and a banner on the
/// affected kinds; never a crash.
#[derive(Clone, Debug, PartialEq)]
pub struct DefError {
    /// "user:mycrd.yaml" or "builtin:opensearch/opensearchcluster.yaml".
    pub source: String,
    /// "line 12 column 7" (YAML) or "sections[2].table.columns[1].value" (compile).
    pub location: Option<String>,
    pub message: String,
    /// `(group, kind)` the file was for, when its `match` could still be read.
    pub kinds: Vec<(String, String)>,
}

impl fmt::Display for DefError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.location {
            Some(location) => write!(f, "{} {location}: {}", self.source, self.message),
            None => write!(f, "{}: {}", self.source, self.message),
        }
    }
}

/// Which types a page is for.
#[derive(Clone, Debug, PartialEq)]
pub struct Matcher {
    pub group: Arc<str>,
    pub kinds: Vec<Arc<str>>,
    pub version: Option<Arc<str>>,
}

impl Matcher {
    pub fn matches(&self, group: &str, version: &str, kind: &str) -> bool {
        *self.group == *group
            && self.kinds.iter().any(|k| k.eq_ignore_ascii_case(kind))
            && self.version.as_deref().is_none_or(|v| v == version)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CBadge {
    pub text: Template,
    pub tone: Option<Tone>,
    pub tones: Option<Tones>,
    pub on: Option<Template>,
    pub map: Option<TextMap>,
    pub cond: Cond,
    pub tooltip: Option<Template>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CLink {
    pub kind: Template,
    pub group: Template,
    pub api_version: Option<Template>,
    pub namespace: Option<Template>,
    pub prefix: Option<Template>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CField {
    pub label: Arc<str>,
    pub value: Template,
    pub format: Option<Format>,
    pub tones: Option<Tones>,
    pub map: Option<TextMap>,
    pub link: Option<CLink>,
    pub cond: Cond,
    pub keep: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum JoinOn {
    Label(Arc<str>),
    Name,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CJoin {
    pub related: Arc<str>,
    pub on: JoinOn,
    pub equals: Template,
    pub show: JoinShow,
    pub want: Option<Template>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum CCell {
    Value(Template),
    Join(CJoin),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CColumn {
    pub title: Arc<str>,
    pub cell: CCell,
    pub format: Option<Format>,
    pub tones: Option<Tones>,
    pub map: Option<TextMap>,
    pub link: Option<CLink>,
    pub flex: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CTable {
    pub rows: Path,
    pub columns: Vec<CColumn>,
    pub empty: Option<Arc<str>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CProgress {
    pub label: Arc<str>,
    pub have: Template,
    pub want: Template,
    pub cond: Cond,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CMessage {
    pub tone: Tone,
    /// Tone by the value of the template, when the definition has `tones`.
    pub tones: Option<(Tones, Template)>,
    pub title: Template,
    pub detail: Option<Template>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum CBody {
    Fields(Vec<CField>),
    Badges(Vec<CBadge>),
    Conditions(Path),
    Table(CTable),
    Progress(Vec<CProgress>),
    Related(Arc<str>),
    Message(CMessage),
    Builtin(BuiltinSection),
    Metrics(CMetrics),
    Slot,
}

/// `metrics:` of a section.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum CMetrics {
    /// The object itself: a Pod or a Node.
    Own,
    /// The pods of a related query.
    Of { related: Arc<str>, group_by: Option<Arc<str>>, limit: usize },
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CSection {
    pub id: Arc<str>,
    /// `None`: the related query's title.
    pub title: Option<Arc<str>>,
    pub cond: Cond,
    pub collapsed: bool,
    pub hide_empty: bool,
    pub body: CBody,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CSelector {
    pub from: Option<Path>,
    pub labels: Vec<(String, Template)>,
    pub fields: Vec<(String, Template)>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CRelated {
    pub id: Arc<str>,
    pub title: Option<Arc<str>>,
    pub kind: Option<Template>,
    pub group: Template,
    pub api_version: Option<Template>,
    pub namespace: Option<Template>,
    pub cluster: bool,
    pub cond: Cond,
    pub selector: Option<CSelector>,
    pub owned: bool,
    pub names: Option<Template>,
    pub owners: bool,
    pub all: bool,
    pub matching: Option<CRowMatch>,
    pub optional: bool,
    pub sort: SortDef,
    pub labels: Vec<Arc<str>>,
    pub group_by: Option<Arc<str>>,
    pub columns: Vec<Arc<str>>,
    pub status: Option<StatusRule>,
    pub want: Option<Template>,
    pub limit: Option<usize>,
    pub header: bool,
}

/// `match:` of a related entry.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct CRowMatch {
    pub column: Arc<str>,
    pub test: CRowTest,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum CRowTest {
    Equals(Template),
    Selects(Path),
}

/// Ids the framework plans queries under itself: a definition's entry of that name would be
/// merged with them (`owners`) or shadow them (`self`, `children`).
pub const RESERVED_RELATED_IDS: [&str; 3] = ["owners", "self", "children"];

/// A definition ready to be evaluated.
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledPage {
    pub matcher: Matcher,
    pub(super) defaults: bool,
    pub(super) badges: Vec<CBadge>,
    pub(super) stats: Vec<CField>,
    /// In the order their sections appear, then the rest by id.
    pub(super) related: Vec<CRelated>,
    /// Id of the entry with `owners: true`, else `owners` (the lookups the defaults plan):
    /// what `builtin: owners` shows.
    pub(super) owners_id: Arc<str>,
    pub(super) sections: Vec<CSection>,
}

impl CompiledPage {
    pub(super) fn has_builtin(&self, builtin: BuiltinSection) -> bool {
        self.sections.iter().any(|section| section.body == CBody::Builtin(builtin))
    }
}

struct Compiler<'a> {
    source: &'a str,
    kinds: Vec<(String, String)>,
    /// User files may not use hooks' slots or cluster-wide owner scans.
    user: bool,
    errors: Vec<DefError>,
}

impl Compiler<'_> {
    fn error(&mut self, location: impl Into<String>, message: impl Into<String>) {
        self.errors.push(DefError {
            source: self.source.to_owned(),
            location: Some(location.into()).filter(|l| !l.is_empty()),
            message: message.into(),
            kinds: self.kinds.clone(),
        });
    }

    fn path(&mut self, location: &str, text: &str) -> Path {
        Path::parse(text).unwrap_or_else(|error| {
            self.error(location, format!("invalid path {text:?}: {error}"));
            Path::parse(".").unwrap_or_else(|_| unreachable!("`.` is a path"))
        })
    }

    fn opt_path(&mut self, location: &str, text: &Option<String>) -> Option<Path> {
        text.as_deref().map(|text| self.path(location, text))
    }

    fn template(&mut self, location: &str, text: &str) -> Template {
        Template::parse(text).unwrap_or_else(|error| {
            self.error(location, format!("invalid template {text:?}: {error}"));
            Template::literal("")
        })
    }

    fn opt_template(&mut self, location: &str, text: &Option<String>) -> Option<Template> {
        text.as_deref().map(|text| self.template(location, text))
    }

    fn tones(&mut self, location: &str, tones: &Option<BTreeMap<String, Tone>>) -> Option<Tones> {
        let tones = tones.as_ref()?;
        match Tones::compile(tones) {
            Ok(tones) => Some(tones),
            Err(message) => {
                self.error(format!("{location}.tones"), message);
                None
            }
        }
    }

    fn rule(&mut self, location: &str, def: &Option<CondDef>) -> Option<Rule> {
        match Rule::compile(def.as_ref()?) {
            Ok(rule) => Some(rule),
            Err((at, error)) => {
                let text = match (def.as_ref()?, at) {
                    (CondDef::One(text), _) => text.clone(),
                    (CondDef::All(items) | CondDef::Any { any: items }, Some(at)) => items[at].clone(),
                    _ => String::new(),
                };
                let location = at.map_or_else(|| location.to_owned(), |at| format!("{location}[{at}]"));
                self.error(location, format!("invalid condition {text:?}: {error}"));
                None
            }
        }
    }

    fn cond(&mut self, location: &str, when: &Option<CondDef>, unless: &Option<CondDef>) -> Cond {
        Cond {
            when: self.rule(&format!("{location}.when"), when),
            unless: self.rule(&format!("{location}.unless"), unless),
        }
    }

    fn link(&mut self, location: &str, link: &Option<LinkDef>) -> Option<CLink> {
        let link = link.as_ref()?;
        if link.api_version.is_some() && !link.group.is_empty() {
            self.error(format!("{location}.link"), "give `group` or `api_version`, not both");
        }
        Some(CLink {
            kind: self.template(&format!("{location}.link.kind"), &link.kind),
            group: self.template(&format!("{location}.link.group"), &link.group),
            api_version: self.opt_template(&format!("{location}.link.api_version"), &link.api_version),
            namespace: self.opt_template(&format!("{location}.link.namespace"), &link.namespace),
            prefix: self.opt_template(&format!("{location}.link.prefix"), &link.prefix),
        })
    }

    fn badge(&mut self, location: &str, badge: &BadgeDef) -> CBadge {
        CBadge {
            text: self.template(&format!("{location}.text"), &badge.text),
            tone: badge.tone,
            tones: self.tones(location, &badge.tones),
            on: self.opt_template(&format!("{location}.on"), &badge.on),
            map: badge.map.as_ref().map(TextMap::compile),
            cond: self.cond(location, &badge.when, &badge.unless),
            tooltip: self.opt_template(&format!("{location}.tooltip"), &badge.tooltip),
        }
    }

    fn field(&mut self, location: &str, field: &FieldDef) -> CField {
        CField {
            label: field.label.as_str().into(),
            value: self.template(&format!("{location}.value"), &field.value),
            format: field.format,
            tones: self.tones(location, &field.tones),
            map: field.map.as_ref().map(TextMap::compile),
            link: self.link(location, &field.link),
            cond: self.cond(location, &field.when, &field.unless),
            keep: field.keep,
        }
    }

    fn column(&mut self, location: &str, column: &ColumnDef, related: &BTreeMap<String, RelatedDef>) -> CColumn {
        let cell = match (&column.value, &column.join) {
            (Some(value), None) => CCell::Value(self.template(&format!("{location}.value"), value)),
            (None, Some(join)) => {
                let at = format!("{location}.join");
                match related.get(&join.related) {
                    None => self.error(format!("{at}.related"), unknown_related(&join.related, related)),
                    Some(def) => {
                        if let Some(label) = &join.label
                            && !def.labels.contains(label)
                        {
                            self.error(
                                format!("{at}.label"),
                                format!(
                                    "the label {label:?} is not captured by related.{}: add it to its `labels`",
                                    join.related
                                ),
                            );
                        }
                    }
                }
                let on = match (&join.label, join.name) {
                    (Some(label), None | Some(false)) => JoinOn::Label(label.as_str().into()),
                    (None, Some(true)) => JoinOn::Name,
                    _ => {
                        self.error(&at, "a join needs exactly one of `label` and `name: true`");
                        JoinOn::Name
                    }
                };
                CCell::Join(CJoin {
                    related: join.related.as_str().into(),
                    on,
                    equals: self.template(&format!("{at}.equals"), &join.equals),
                    show: join.show,
                    want: self.opt_template(&format!("{at}.want"), &join.want),
                })
            }
            _ => {
                self.error(location, "a column needs exactly one of `value` and `join`");
                CCell::Value(Template::literal(""))
            }
        };
        CColumn {
            title: column.title.as_str().into(),
            cell,
            format: column.format,
            tones: self.tones(location, &column.tones),
            map: column.map.as_ref().map(TextMap::compile),
            link: self.link(location, &column.link),
            flex: column.flex,
        }
    }

    fn related(&mut self, id: &str, def: &RelatedDef) -> CRelated {
        let at = format!("related.{id}");
        if id.is_empty() || id.contains('/') {
            self.error(&at, "a related id cannot be empty or contain `/` (ids like `owners/0` are the framework's)");
        } else if RESERVED_RELATED_IDS.contains(&id) && !(id == "owners" && def.owners) {
            let hint = if id == "owners" { " (or make it the `owners: true` entry)" } else { "" };
            self.error(
                &at,
                format!("the related id {id:?} is reserved for the page's own lookups: choose another name{hint}"),
            );
        }
        let selections = [def.selector.is_some(), def.owned, def.names.is_some(), def.owners, def.all];
        let chosen = selections.iter().filter(|chosen| **chosen).count();
        let selector_and_owned = def.selector.is_some() && def.owned && chosen == 2;
        if chosen == 0 {
            self.error(&at, "a related entry needs one of `selector`, `owned`, `names`, `owners` or `all`");
        } else if chosen > 1 && !selector_and_owned {
            self.error(&at, "choose one of `selector`, `owned`, `names`, `owners` and `all` (only `owned` may accompany `selector`)");
        }
        if def.all && def.cluster {
            self.error(&at, "`all` lists one namespace and cannot be combined with `cluster`");
        }
        if def.owned && def.cluster && self.user {
            self.error(
                &at,
                "`owned` with `cluster` would download the whole collection; it is not available to user definitions",
            );
        }
        if def.kind.is_none() && !def.owners {
            self.error(format!("{at}.kind"), "`kind` is required (unless `owners: true`)");
        }
        if def.api_version.is_some() && !def.group.is_empty() {
            self.error(&at, "give `group` or `api_version`, not both");
        }
        if let Some(group_by) = &def.group_by
            && !def.labels.contains(group_by)
        {
            self.error(format!("{at}.group_by"), format!("the label {group_by:?} is not captured: add it to `labels`"));
        }
        match def.limit {
            Some(0) => self.error(format!("{at}.limit"), "`limit` must be at least 1"),
            Some(limit) if limit > limits::MAX_RELATED_LIMIT => self.error(
                format!("{at}.limit"),
                format!("`limit` can be at most {} (the rest is counted as \"+n more\")", limits::MAX_RELATED_LIMIT),
            ),
            _ => {}
        }
        if def.optional && def.names.is_none() {
            self.error(format!("{at}.optional"), "`optional` applies to `names` lookups only");
        }
        let matching = def.matching.as_ref().and_then(|matching| {
            let test = match (&matching.equals, &matching.selects) {
                (Some(equals), None) => CRowTest::Equals(self.template(&format!("{at}.match.equals"), equals)),
                (None, Some(selects)) => CRowTest::Selects(self.path(&format!("{at}.match.selects"), selects)),
                _ => {
                    self.error(format!("{at}.match"), "a match needs exactly one of `equals` and `selects`");
                    return None;
                }
            };
            if def.names.is_some() || def.owners {
                self.error(
                    format!("{at}.match"),
                    "`match` narrows a list (`all`, `selector` or `owned`), not a lookup by name",
                );
            }
            Some(CRowMatch { column: matching.column.as_str().into(), test })
        });
        let selector = def.selector.as_ref().map(|selector| {
            if selector.from.is_none() && selector.labels.is_empty() && selector.fields.is_empty() {
                self.error(format!("{at}.selector"), "a selector needs `from`, `labels` or `fields`");
            }
            CSelector {
                from: self.opt_path(&format!("{at}.selector.from"), &selector.from),
                labels: selector
                    .labels
                    .iter()
                    .map(|(key, value)| (key.clone(), self.template(&format!("{at}.selector.labels.{key}"), value)))
                    .collect(),
                fields: selector
                    .fields
                    .iter()
                    .map(|(key, value)| (key.clone(), self.template(&format!("{at}.selector.fields.{key}"), value)))
                    .collect(),
            }
        });
        let status = def.status.as_ref().and_then(|status| match Tones::compile(&status.tones) {
            Ok(tones) => Some(StatusRule { column: status.column.as_str().into(), tones }),
            Err(message) => {
                self.error(format!("{at}.status.tones"), message);
                None
            }
        });
        CRelated {
            id: id.into(),
            title: def.title.as_deref().map(Arc::from),
            kind: self.opt_template(&format!("{at}.kind"), &def.kind),
            group: self.template(&format!("{at}.group"), &def.group),
            api_version: self.opt_template(&format!("{at}.api_version"), &def.api_version),
            namespace: self.opt_template(&format!("{at}.namespace"), &def.namespace),
            cluster: def.cluster,
            cond: self.cond(&at, &def.when, &def.unless),
            selector,
            owned: def.owned,
            names: self.opt_template(&format!("{at}.names"), &def.names),
            owners: def.owners,
            all: def.all,
            matching,
            optional: def.optional,
            sort: def.sort.unwrap_or_default(),
            labels: def.labels.iter().map(|label| Arc::from(label.as_str())).collect(),
            group_by: def.group_by.as_deref().map(Arc::from),
            columns: def.columns.iter().map(|column| Arc::from(column.as_str())).collect(),
            status,
            want: self.opt_template(&format!("{at}.want"), &def.want),
            limit: def.limit,
            header: def.header.unwrap_or(def.selector.is_some() || def.owned),
        }
    }

    fn section(&mut self, at: usize, section: &SectionDef, related: &BTreeMap<String, RelatedDef>) -> Option<CSection> {
        let location = format!("sections[{at}]");
        let bodies = [
            ("fields", section.fields.is_some()),
            ("badges", section.badges.is_some()),
            ("conditions", section.conditions.is_some()),
            ("table", section.table.is_some()),
            ("progress", section.progress.is_some()),
            ("related", section.related.is_some()),
            ("message", section.message.is_some()),
            ("builtin", section.builtin.is_some()),
            ("slot", section.slot.is_some()),
            ("metrics", section.metrics.is_some()),
        ];
        let given: Vec<&str> = bodies.iter().filter(|(_, given)| *given).map(|(name, _)| *name).collect();
        if given.len() != 1 {
            let names: Vec<&str> = bodies.iter().map(|(name, _)| *name).collect();
            let message = match given.len() {
                0 => format!("a section needs exactly one of {}", names.join(", ")),
                _ => format!("a section needs exactly one body, but has {}", given.join(" and ")),
            };
            self.error(&location, message);
            return None;
        }
        let mut default_title = None;
        let body = if let Some(fields) = &section.fields {
            let fields = fields.iter().enumerate().map(|(i, f)| self.field(&format!("{location}.fields[{i}]"), f));
            CBody::Fields(fields.collect())
        } else if let Some(badges) = &section.badges {
            let badges = badges.iter().enumerate().map(|(i, b)| self.badge(&format!("{location}.badges[{i}]"), b));
            CBody::Badges(badges.collect())
        } else if let Some(path) = &section.conditions {
            default_title = Some("Conditions");
            CBody::Conditions(self.path(&format!("{location}.conditions"), path))
        } else if let Some(table) = &section.table {
            if table.columns.is_empty() {
                self.error(format!("{location}.table.columns"), "a table needs at least one column");
            }
            if table.columns.iter().filter(|column| column.flex).count() > 1 {
                self.error(format!("{location}.table.columns"), "at most one column can be `flex`");
            }
            let columns = table
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| self.column(&format!("{location}.table.columns[{i}]"), c, related));
            CBody::Table(CTable {
                columns: columns.collect(),
                rows: self.path(&format!("{location}.table.rows"), &table.rows),
                empty: table.empty.as_deref().map(Arc::from),
            })
        } else if let Some(progress) = &section.progress {
            let bars = progress.iter().enumerate().map(|(i, p)| {
                let at = format!("{location}.progress[{i}]");
                CProgress {
                    label: p.label.as_str().into(),
                    have: self.template(&format!("{at}.have"), &p.have),
                    want: self.template(&format!("{at}.want"), &p.want),
                    cond: self.cond(&at, &p.when, &p.unless),
                }
            });
            CBody::Progress(bars.collect())
        } else if let Some(id) = &section.related {
            if !related.contains_key(id) {
                self.error(format!("{location}.related"), unknown_related(id, related));
            }
            CBody::Related(id.as_str().into())
        } else if let Some(message) = &section.message {
            let tones = match (&message.tones, &message.on) {
                (Some(_), Some(on)) => self
                    .tones(&format!("{location}.message"), &message.tones)
                    .map(|tones| (tones, self.template(&format!("{location}.message.on"), on))),
                (None, None) => None,
                _ => {
                    self.error(format!("{location}.message"), "`tones` and `on` go together");
                    None
                }
            };
            CBody::Message(CMessage {
                tone: message.tone,
                tones,
                title: self.template(&format!("{location}.message.title"), &message.title),
                detail: self.opt_template(&format!("{location}.message.detail"), &message.detail),
            })
        } else if let Some(builtin) = section.builtin {
            default_title = Some(match builtin {
                BuiltinSection::Metadata => "Metadata",
                BuiltinSection::Owners => "Owners",
                BuiltinSection::PrinterColumns => "Summary",
                BuiltinSection::SpecScalars => "Spec",
                BuiltinSection::StatusScalars => "Status",
                BuiltinSection::Children => "Children",
            });
            CBody::Builtin(builtin)
        } else if let Some(metrics) = &section.metrics {
            default_title = Some("Metrics");
            CBody::Metrics(self.metrics(&location, metrics, related))
        } else {
            if self.user {
                self.error(
                    format!("{location}.slot"),
                    "`slot` is filled by Rust code and is only available to built-in pages",
                );
            }
            CBody::Slot
        };
        let title = section.title.as_deref().or(default_title).map(Arc::<str>::from);
        let id: Arc<str> = match (&section.id, &body) {
            (Some(id), _) => id.as_str().into(),
            (None, CBody::Related(id)) => id.clone(),
            (None, CBody::Slot) => section.slot.as_deref().unwrap_or_default().into(),
            (None, _) => slug(title.as_deref().unwrap_or_default()).into(),
        };
        if title.is_none() && !matches!(body, CBody::Related(_) | CBody::Slot) {
            self.error(&location, "a section needs a `title`");
        }
        if id.is_empty() {
            self.error(&location, "a section needs an `id` or a `title` to derive one from");
        }
        Some(CSection {
            id,
            title,
            cond: self.cond(&location, &section.when, &section.unless),
            collapsed: section.collapsed,
            hide_empty: section.hide_empty,
            body,
        })
    }
}

impl Compiler<'_> {
    fn metrics(&mut self, location: &str, metrics: &MetricsDef, related: &BTreeMap<String, RelatedDef>) -> CMetrics {
        let at = format!("{location}.metrics");
        let of = match metrics {
            MetricsDef::Own(what) if what == "self" => {
                let pod_or_node = |(group, kind): &(String, String)| {
                    group.is_empty() && (kind.eq_ignore_ascii_case("Pod") || kind.eq_ignore_ascii_case("Node"))
                };
                if self.kinds.is_empty() || !self.kinds.iter().all(pod_or_node) {
                    self.error(
                        &at,
                        "`metrics: self` is for pages of the core kinds Pod and Node; use `metrics: {of: <related id>}` for the pods of a related query",
                    );
                }
                return CMetrics::Own;
            }
            MetricsDef::Own(other) => {
                self.error(&at, format!("expected `self` or `{{of: <related id>}}`, found {other:?}"));
                return CMetrics::Own;
            }
            MetricsDef::Of(of) => of,
        };
        let mut group_by = of.group_by.clone();
        match related.get(&of.of) {
            None => self.error(format!("{at}.of"), unknown_related(&of.of, related)),
            Some(def) => {
                // A templated kind is checked when the page is built.
                let literal = |text: &str| !text.contains('{');
                let not_pods =
                    def.kind.as_deref().is_some_and(|kind| literal(kind) && !kind.eq_ignore_ascii_case("Pod"))
                        || (literal(&def.group) && !def.group.is_empty())
                        || def.api_version.as_deref().is_some_and(|version| literal(version) && version != "v1")
                        || def.owners;
                if not_pods {
                    self.error(
                        format!("{at}.of"),
                        format!(
                            "related.{} does not list pods: metrics are shown for a query whose `kind` is Pod",
                            of.of
                        ),
                    );
                }
                match &of.group_by {
                    Some(label) if !def.labels.contains(label) => self.error(
                        format!("{at}.group_by"),
                        format!("the label {label:?} is not captured by related.{}: add it to its `labels`", of.of),
                    ),
                    Some(_) => {}
                    None => group_by = def.group_by.clone(),
                }
            }
        }
        match of.limit {
            Some(0) => self.error(format!("{at}.limit"), "`limit` must be at least 1"),
            Some(limit) if limit > limits::MAX_METRICS_LIMIT => self.error(
                format!("{at}.limit"),
                format!("`limit` can be at most {} (the total still covers every pod)", limits::MAX_METRICS_LIMIT),
            ),
            _ => {}
        }
        CMetrics::Of {
            related: of.of.as_str().into(),
            group_by: group_by.as_deref().map(Arc::from),
            limit: of.limit.unwrap_or(limits::DEFAULT_METRICS_LIMIT).clamp(1, limits::MAX_METRICS_LIMIT),
        }
    }
}

fn unknown_related(id: &str, related: &BTreeMap<String, RelatedDef>) -> String {
    let known: Vec<&str> = related.keys().map(String::as_str).collect();
    match known.len() {
        0 => format!("there is no related entry {id:?} (the definition has no `related:`)"),
        _ => format!("there is no related entry {id:?}; known: {}", known.join(", ")),
    }
}

/// `Node pools` → `node-pools`.
pub(super) fn slug(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_owned()
}

/// The `(group, kind)` pairs a definition is for.
pub(super) fn kinds_of(def: &PageDef) -> Vec<(String, String)> {
    def.matcher.kind.0.iter().map(|kind| (def.matcher.group.clone(), kind.clone())).collect()
}

/// Checks and compiles `def`. `fallback` exempts the generic page from needing a kind; `user`
/// applies the restrictions on user files.
pub fn compile(def: &PageDef, source: &str, user: bool, fallback: bool) -> Result<CompiledPage, Vec<DefError>> {
    let mut c = Compiler { source, kinds: kinds_of(def), user, errors: Vec::new() };
    if def.matcher.kind.0.is_empty() && !fallback {
        c.error("match.kind", "a page must name the kind (or kinds) it is for");
    }
    if def.matcher.kind.0.iter().any(String::is_empty) {
        c.error("match.kind", "a kind cannot be empty");
    }
    let badges: Vec<CBadge> =
        def.header.badges.iter().enumerate().map(|(i, b)| c.badge(&format!("header.badges[{i}]"), b)).collect();
    let stats: Vec<CField> =
        def.header.stats.iter().enumerate().map(|(i, f)| c.field(&format!("header.stats[{i}]"), f)).collect();
    let mut related: Vec<CRelated> = def.related.iter().map(|(id, def)| c.related(id, def)).collect();
    let sections: Vec<CSection> =
        def.sections.iter().enumerate().filter_map(|(at, section)| c.section(at, section, &def.related)).collect();

    let mut seen = BTreeSet::new();
    for (at, section) in sections.iter().enumerate() {
        if !seen.insert(section.id.clone()) {
            c.error(
                format!("sections[{at}]"),
                format!("the section id {:?} is used twice; give one of them an `id`", section.id),
            );
        }
    }
    // Header rollups and query priority follow the order of the sections.
    let position = |id: &Arc<str>| {
        sections.iter().position(|s| matches!(&s.body, CBody::Related(r) if r == id)).unwrap_or(usize::MAX)
    };
    related.sort_by_key(|r| position(&r.id));
    let owner_entries: Vec<&CRelated> = related.iter().filter(|r| r.owners).collect();
    if owner_entries.len() > 1 {
        c.error("related", "only one related entry can have `owners: true`");
    }
    let owners_id: Arc<str> = owner_entries.first().map_or_else(|| "owners".into(), |r| r.id.clone());

    if !c.errors.is_empty() {
        return Err(c.errors);
    }
    Ok(CompiledPage {
        matcher: Matcher {
            group: def.matcher.group.as_str().into(),
            kinds: def.matcher.kind.0.iter().map(|kind| Arc::from(kind.as_str())).collect(),
            version: def.matcher.version.as_deref().map(Arc::from),
        },
        defaults: def.defaults.unwrap_or(true),
        badges,
        stats,
        related,
        owners_id,
        sections,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::registry::parse_documents;

    /// Compiles one YAML document as a user file and returns its errors as `location: message`.
    fn errors(yaml: &str) -> Vec<String> {
        let (defs, parse_errors) = parse_documents("user:test.yaml", yaml);
        assert!(parse_errors.is_empty(), "{parse_errors:?}");
        match compile(&defs[0].1, "user:test.yaml", true, false) {
            Ok(_) => Vec::new(),
            Err(errors) => errors
                .iter()
                .map(|e| {
                    assert_eq!(e.source, "user:test.yaml");
                    format!("{}: {}", e.location.as_deref().unwrap_or("-"), e.message)
                })
                .collect(),
        }
    }

    fn one_error(yaml: &str) -> String {
        let errors = errors(yaml);
        assert_eq!(errors.len(), 1, "{errors:#?}");
        errors.into_iter().next().unwrap_or_default()
    }

    const HEAD: &str = "match: {group: example.com, kind: Widget}\n";

    #[test]
    fn related_ids_and_limits_are_checked() {
        let related = |entry: &str| one_error(&format!("{HEAD}related:\n  {entry}\n"));
        // Ids the framework plans queries under.
        for id in ["self", "children"] {
            assert_eq!(
                related(&format!("{id}: {{kind: Pod, owned: true}}")),
                format!(
                    "related.{id}: the related id {id:?} is reserved for the page's own lookups: choose another name"
                )
            );
        }
        assert!(related("owners: {kind: Pod, owned: true}").contains("(or make it the `owners: true` entry)"));
        assert!(errors(&format!("{HEAD}related:\n  owners: {{owners: true}}\n")).is_empty());
        assert!(
            related("a/b: {kind: Pod, owned: true}")
                .starts_with("related.a/b: a related id cannot be empty or contain `/`")
        );
        assert!(related("\"\": {kind: Pod, owned: true}").starts_with("related.: a related id cannot be empty"));
        // Only one entry can be the owners.
        let twice = errors(&format!("{HEAD}related:\n  a: {{owners: true}}\n  b: {{owners: true}}\n"));
        assert_eq!(twice.len(), 1, "{twice:?}");
        // The limit is bounded both ways.
        assert_eq!(
            related("pods: {kind: Pod, owned: true, limit: 0}"),
            "related.pods.limit: `limit` must be at least 1"
        );
        let over = related(&format!("pods: {{kind: Pod, owned: true, limit: {}}}", limits::MAX_RELATED_LIMIT + 1));
        assert!(over.starts_with("related.pods.limit: ") && over.contains("200"), "{over}");
        assert!(errors(&format!("{HEAD}related:\n  pods: {{kind: Pod, owned: true, limit: 200}}\n")).is_empty());
        // What only makes sense for one way of finding things.
        assert!(related("pods: {kind: Pod, owned: true, optional: true}").starts_with("related.pods"));
        assert!(
            related("pods: {kind: Pod, names: \"{.spec.pod}\", match: {column: Status, equals: Running}}")
                .starts_with("related.pods")
        );
        assert_eq!(
            related("pods: {kind: Pod, all: true, match: {column: Status}}"),
            "related.pods.match: a match needs exactly one of `equals` and `selects`"
        );
    }

    #[test]
    fn a_valid_definition_compiles() {
        let yaml = r#"
match: {group: example.com, kind: [Widget, Gadget], version: v1}
header:
  badges:
    - {text: "{.status.phase}", tones: {Ready: good, "*": info}}
  stats:
    - {label: Size, value: "{.spec.size}"}
related:
  pods:
    kind: Pod
    selector: {labels: {widget: "{.metadata.name}"}}
    labels: [pool]
    group_by: pool
  config:
    kind: ConfigMap
    owned: true
sections:
  - title: Spec
    fields:
      - {label: Size, value: "{.spec.size}", tones: {">10": warn}}
  - title: Parts
    table:
      rows: .spec.parts
      columns:
        - {title: Name, value: "{.name}", flex: true}
        - title: Pods
          join: {related: pods, label: pool, equals: "{.name}", show: ready}
  - {related: config}
  - {related: pods, hide_empty: true}
"#;
        assert_eq!(errors(yaml), Vec::<String>::new());
        let (defs, _) = parse_documents("user:test.yaml", yaml);
        let page = compile(&defs[0].1, "user:test.yaml", true, false).expect("valid");
        assert!(
            page.matcher.matches("example.com", "v1", "Gadget") && page.matcher.matches("example.com", "v1", "widget")
        );
        assert!(!page.matcher.matches("example.com", "v2", "Widget") && !page.matcher.matches("", "v1", "Widget"));
        assert_eq!(page.sections.iter().map(|s| &*s.id).collect::<Vec<_>>(), ["spec", "parts", "config", "pods"]);
        assert_eq!(page.related.iter().map(|r| &*r.id).collect::<Vec<_>>(), ["config", "pods"], "section order");
        assert!(page.related.iter().all(|r| r.header) && page.defaults);
    }

    #[test]
    fn a_page_must_name_its_kind() {
        assert_eq!(
            one_error("match: {group: example.com}\n"),
            "match.kind: a page must name the kind (or kinds) it is for"
        );
        let (defs, _) = parse_documents("builtin:generic.yaml", "match: {kind: []}\n");
        assert!(compile(&defs[0].1, "generic", false, true).is_ok(), "the fallback is exempt");
    }

    #[test]
    fn sections_need_exactly_one_body_and_unique_ids() {
        let none = one_error(&format!("{HEAD}sections:\n  - title: Empty\n"));
        assert!(none.starts_with("sections[0]: a section needs exactly one of fields, badges"), "{none}");
        let two =
            one_error(&format!("{HEAD}sections:\n  - {{title: Both, fields: [], conditions: .status.conditions}}\n"));
        assert_eq!(two, "sections[0]: a section needs exactly one body, but has fields and conditions");
        let twice =
            one_error(&format!("{HEAD}sections:\n  - {{title: Spec, fields: []}}\n  - {{title: spec, badges: []}}\n"));
        assert_eq!(twice, "sections[1]: the section id \"spec\" is used twice; give one of them an `id`");
        let untitled = one_error(&format!("{HEAD}sections:\n  - {{id: x, fields: []}}\n"));
        assert_eq!(untitled, "sections[0]: a section needs a `title`");
        let slot = one_error(&format!("{HEAD}sections:\n  - {{slot: containers, title: Containers}}\n"));
        assert!(slot.starts_with("sections[0].slot: `slot` is filled by Rust code"), "{slot}");
        let (defs, _) = parse_documents("builtin:x.yaml", &format!("{HEAD}sections:\n  - {{slot: containers}}\n"));
        let page = compile(&defs[0].1, "builtin:x.yaml", false, false).expect("built-ins may use slots");
        assert_eq!((&*page.sections[0].id, &page.sections[0].body), ("containers", &CBody::Slot));
    }

    #[test]
    fn paths_and_templates_are_parsed() {
        let path = one_error(&format!("{HEAD}sections:\n  - {{title: C, conditions: status.conditions}}\n"));
        assert!(
            path.starts_with("sections[0].conditions: invalid path \"status.conditions\": a path starts with"),
            "{path}"
        );
        let template =
            one_error(&format!("{HEAD}sections:\n  - title: S\n    fields:\n      - {{label: A, value: \"{{.a\"}}\n"));
        assert!(
            template.starts_with("sections[0].fields[0].value: invalid template \"{.a\": `{` without a closing"),
            "{template}"
        );
        let when = one_error(&format!(
            "{HEAD}header:\n  badges:\n    - {{text: Error, tone: bad, when: \".status..error\"}}\n"
        ));
        assert!(when.starts_with("header.badges[0].when: invalid condition \".status..error\": expected"), "{when}");
        let in_list = one_error(&format!(
            "{HEAD}header:\n  badges:\n    - {{text: Error, tone: bad, unless: [.a, \".b = c\"]}}\n"
        ));
        assert!(
            in_list.starts_with("header.badges[0].unless[1]: invalid condition \".b = c\": expected `==`"),
            "{in_list}"
        );
        let column = one_error(&format!(
            "{HEAD}sections:\n  - title: T\n    table:\n      rows: .spec.items\n      columns:\n        - {{title: A, value: \"{{.x[}}\"}}\n"
        ));
        assert!(column.starts_with("sections[0].table.columns[0].value: invalid template"), "{column}");
        let selector = one_error(&format!(
            "{HEAD}related:\n  pods:\n    kind: Pod\n    selector: {{labels: {{app: \"{{metadata.name}}\"}}}}\n"
        ));
        assert!(selector.starts_with("related.pods.selector.labels.app: invalid template"), "{selector}");
    }

    #[test]
    fn related_references_are_checked() {
        let section = one_error(&format!(
            "{HEAD}related:\n  pods: {{kind: Pod, owned: true}}\nsections:\n  - {{related: pod}}\n"
        ));
        assert_eq!(section, "sections[0].related: there is no related entry \"pod\"; known: pods");
        let join = one_error(&format!(
            "{HEAD}sections:\n  - title: T\n    table:\n      rows: .spec.items\n      columns:\n        - title: Pods\n          join: {{related: pods, label: pool, equals: \"{{.name}}\"}}\n"
        ));
        assert!(
            join.starts_with("sections[0].table.columns[0].join.related: there is no related entry \"pods\""),
            "{join}"
        );
        let label = one_error(&format!(
            "{HEAD}related:\n  pods: {{kind: Pod, owned: true, labels: [zone]}}\nsections:\n  - title: T\n    table:\n      rows: .spec.items\n      columns:\n        - title: Pods\n          join: {{related: pods, label: pool, equals: \"{{.name}}\"}}\n"
        ));
        assert!(
            label.starts_with("sections[0].table.columns[0].join.label: the label \"pool\" is not captured"),
            "{label}"
        );
        let group_by = one_error(&format!("{HEAD}related:\n  pods: {{kind: Pod, owned: true, group_by: pool}}\n"));
        assert_eq!(group_by, "related.pods.group_by: the label \"pool\" is not captured: add it to `labels`");
        let both = one_error(&format!(
            "{HEAD}related:\n  pods: {{kind: Pod, owned: true}}\nsections:\n  - title: T\n    table:\n      rows: .spec.items\n      columns:\n        - title: Pods\n          join: {{related: pods, equals: \"{{.name}}\"}}\n"
        ));
        assert_eq!(both, "sections[0].table.columns[0].join: a join needs exactly one of `label` and `name: true`");
        let cell = one_error(&format!(
            "{HEAD}sections:\n  - title: T\n    table:\n      rows: .spec.items\n      columns:\n        - {{title: Nothing}}\n"
        ));
        assert_eq!(cell, "sections[0].table.columns[0]: a column needs exactly one of `value` and `join`");
    }

    #[test]
    fn related_entries_need_one_selection() {
        let none = one_error(&format!("{HEAD}related:\n  pods: {{kind: Pod}}\n"));
        assert!(none.starts_with("related.pods: a related entry needs one of"), "{none}");
        let all_cluster = one_error(&format!("{HEAD}related:\n  pods: {{kind: Pod, all: true, cluster: true}}\n"));
        assert!(all_cluster.starts_with("related.pods: `all` lists one namespace"), "{all_cluster}");
        let owned_cluster = one_error(&format!("{HEAD}related:\n  pods: {{kind: Pod, owned: true, cluster: true}}\n"));
        assert!(owned_cluster.starts_with("related.pods: `owned` with `cluster` would download"), "{owned_cluster}");
        let (defs, _) = parse_documents(
            "builtin:x.yaml",
            &format!("{HEAD}related:\n  pods: {{kind: Pod, owned: true, cluster: true}}\n"),
        );
        assert!(compile(&defs[0].1, "builtin:x.yaml", false, false).is_ok(), "built-ins may scan a collection");
        let several =
            one_error(&format!("{HEAD}related:\n  pods: {{kind: Pod, owned: true, names: \"{{.spec.pod}}\"}}\n"));
        assert!(several.starts_with("related.pods: choose one of"), "{several}");
        let kind = one_error(&format!("{HEAD}related:\n  pods: {{owned: true}}\n"));
        assert_eq!(kind, "related.pods.kind: `kind` is required (unless `owners: true`)");
        assert_eq!(errors(&format!("{HEAD}related:\n  parents: {{owners: true}}\n")), Vec::<String>::new());
        assert_eq!(
            errors(&format!(
                "{HEAD}related:\n  rs: {{kind: ReplicaSet, group: apps, owned: true, selector: {{from: .spec.selector}}}}\n"
            )),
            Vec::<String>::new(),
            "owned may accompany a selector"
        );
        let empty = one_error(&format!("{HEAD}related:\n  pods: {{kind: Pod, selector: {{}}}}\n"));
        assert_eq!(empty, "related.pods.selector: a selector needs `from`, `labels` or `fields`");
    }

    #[test]
    fn tone_keys_must_be_comparable() {
        let field = one_error(&format!(
            "{HEAD}sections:\n  - title: S\n    fields:\n      - {{label: Retries, value: \"{{.status.retries}}\", tones: {{\">lots\": warn}}}}\n"
        ));
        assert_eq!(field, "sections[0].fields[0].tones: tone key \">lots\" is not a comparison with a number");
        let status = one_error(&format!(
            "{HEAD}related:\n  pods: {{kind: Pod, owned: true, status: {{column: Status, tones: {{\"<=x\": bad}}}}}}\n"
        ));
        assert!(status.starts_with("related.pods.status.tones: tone key"), "{status}");
    }

    #[test]
    fn several_problems_are_all_reported() {
        let yaml = format!(
            "{HEAD}related:\n  pods: {{kind: Pod}}\nsections:\n  - {{title: A}}\n  - {{related: nope}}\n  - title: F\n    fields:\n      - {{label: X, value: \"{{.a\"}}\n"
        );
        let found = errors(&yaml);
        assert_eq!(found.len(), 4, "{found:#?}");
        let (defs, _) = parse_documents("user:test.yaml", &yaml);
        let errors = compile(&defs[0].1, "user:test.yaml", true, false).expect_err("invalid");
        assert!(errors.iter().all(|e| e.kinds == [("example.com".to_owned(), "Widget".to_owned())]));
        assert_eq!(
            errors[0].to_string(),
            "user:test.yaml related.pods: a related entry needs one of `selector`, `owned`, `names`, `owners` or `all`"
        );
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("Node pools"), "node-pools");
        assert_eq!(slug("  Volume claims (PVC) "), "volume-claims-pvc");
        assert_eq!(slug("Spec"), "spec");
        assert_eq!(slug("---"), "");
    }
}
