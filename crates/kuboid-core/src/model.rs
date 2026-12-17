//! `TableModel`: the row store behind one live table, owned by the UI thread.
//!
//! The model applies batches of [`StoreEvent`]s from a table watch and answers "which rows, in
//! which order" for a [`ViewSpec`]. Everything here is synchronous and sized for 100k rows:
//! applying an event is O(1) per row, and [`TableModel::compute_view`] precomputes integer sort
//! keys so that no comparison chases more than it must.
//!
//! Row indices are positions in the store and are **not stable**: removal is a `swap_remove`.
//! After [`Changes::rows`] is reported, previously computed views are invalid; identify rows
//! across updates by `uid` ([`TableModel::index_of`]).

use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::SystemTime;

use rustc_hash::FxHashMap;

use crate::types::{Cell, ColumnDef, Row, StoreEvent, WatchStatus};

/// What an [`TableModel::apply`] call changed, so the caller can do the least work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// Rows were added, replaced or removed: recompute the view.
    pub rows: bool,
    /// The column layout changed: rebuild headers (and the view, if sorted by a column).
    pub columns: bool,
    /// Only the watch status or the loading flag changed: repaint the status indicator.
    pub status: bool,
}

impl Changes {
    pub fn any(&self) -> bool {
        self.rows || self.columns || self.status
    }

    /// True when a view computed before the call can no longer be used.
    pub fn invalidates_view(&self) -> bool {
        self.rows || self.columns
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SortKey {
    Name,
    Namespace,
    /// By `metadata.creationTimestamp`; ascending is youngest first.
    Age,
    /// By the cells of the column at this index of [`TableModel::columns`].
    Column(usize),
}

/// Filter and order of a table view.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ViewSpec {
    /// Case-insensitive substring matched against name and namespace (surrounding whitespace is
    /// ignored; empty matches everything). Case folding is ASCII-only on the row side.
    pub text: String,
    /// Also match `text` against every text cell.
    pub search_cells: bool,
    /// Namespaces to show; `None` shows all. An empty set shows no namespaced rows.
    /// Cluster-scoped rows always pass.
    pub namespaces: Option<Arc<HashSet<Arc<str>>>>,
    /// Sort key and `descending`. `None` orders by namespace, then name.
    pub sort: Option<(SortKey, bool)>,
}

static EMPTY_CELL: Cell = Cell::Empty;

/// The row store behind one live table.
#[derive(Debug)]
pub struct TableModel {
    columns: Arc<[ColumnDef]>,
    rows: Vec<Row>,
    /// Parallel to `rows`: the list generation in which the row was last upserted.
    seen: Vec<u32>,
    /// uid → position in `rows`.
    index: FxHashMap<Arc<str>, u32>,
    /// Row count per namespace, maintained incrementally.
    namespaces: FxHashMap<Arc<str>, u32>,
    status: WatchStatus,
    /// Between `ListStarted` and `ListDone`.
    listing: bool,
    /// At least one list has completed.
    loaded: bool,
    list_generation: u32,
    generation: u64,
    columns_generation: u64,
    last_change: Option<SystemTime>,
}

impl Default for TableModel {
    fn default() -> Self {
        Self::new()
    }
}

impl TableModel {
    pub fn new() -> Self {
        Self {
            columns: Arc::from([]),
            rows: Vec::new(),
            seen: Vec::new(),
            index: FxHashMap::default(),
            namespaces: FxHashMap::default(),
            status: WatchStatus::Listing,
            listing: false,
            loaded: false,
            list_generation: 0,
            generation: 0,
            columns_generation: 0,
            last_change: None,
        }
    }

    /// Applies one batch from the watch task, implementing the stale-while-revalidate protocol
    /// documented on [`StoreEvent`]: rows survive a re-list until `ListDone`, which drops those
    /// the new list did not mention.
    pub fn apply(&mut self, batch: Vec<StoreEvent>) -> Changes {
        let mut changes = Changes::default();
        for event in batch {
            match event {
                StoreEvent::Columns(columns) => {
                    if Arc::ptr_eq(&columns, &self.columns) || *columns == *self.columns {
                        continue;
                    }
                    self.columns = columns;
                    changes.columns = true;
                    // Existing cells belong to the old layout. Blank them rather than show them
                    // under the wrong headers; the rows themselves (name, namespace, age) stay
                    // visible until the re-list that always follows replaces or prunes them.
                    for row in &mut self.rows {
                        if !row.cells.is_empty() {
                            row.cells = Box::default();
                            changes.rows = true;
                        }
                    }
                }
                StoreEvent::ListStarted => {
                    self.listing = true;
                    self.list_generation = self.list_generation.wrapping_add(1);
                    changes.status = true;
                }
                StoreEvent::Upsert(rows) => {
                    for row in rows {
                        changes.rows |= self.upsert(row);
                    }
                }
                StoreEvent::Remove(uids) => {
                    for uid in uids {
                        if let Some(&at) = self.index.get(&uid) {
                            self.remove_at(at as usize);
                            changes.rows = true;
                        }
                    }
                }
                StoreEvent::ListDone => {
                    if self.listing {
                        let mut at = 0;
                        while at < self.rows.len() {
                            if self.seen[at] == self.list_generation {
                                at += 1;
                            } else {
                                // The row swapped into `at` is examined next.
                                self.remove_at(at);
                                changes.rows = true;
                            }
                        }
                    }
                    self.listing = false;
                    self.loaded = true;
                    changes.status = true;
                }
                StoreEvent::Status(status) => {
                    if status != self.status {
                        self.status = status;
                        changes.status = true;
                    }
                }
            }
        }
        if changes.rows {
            self.generation += 1;
            self.last_change = Some(SystemTime::now());
        }
        if changes.columns {
            self.columns_generation += 1;
        }
        changes
    }

    /// Inserts or replaces by uid; returns whether anything visible changed.
    fn upsert(&mut self, row: Row) -> bool {
        if let Some(&at) = self.index.get(&row.uid) {
            let at = at as usize;
            self.seen[at] = self.list_generation;
            let old = &mut self.rows[at];
            if *old == row {
                return false;
            }
            if old.namespace != row.namespace {
                let previous = old.namespace.take();
                self.count_namespace(previous.as_ref(), false);
                self.count_namespace(row.namespace.as_ref(), true);
            }
            self.rows[at] = row;
        } else {
            self.count_namespace(row.namespace.as_ref(), true);
            self.index.insert(row.uid.clone(), self.rows.len() as u32);
            self.rows.push(row);
            self.seen.push(self.list_generation);
        }
        true
    }

    /// O(1) removal: the last row moves into the hole and its index entry is repointed.
    fn remove_at(&mut self, at: usize) {
        let row = self.rows.swap_remove(at);
        self.seen.swap_remove(at);
        self.index.remove(&row.uid);
        if let Some(moved) = self.rows.get(at)
            && let Some(slot) = self.index.get_mut(&moved.uid)
        {
            *slot = at as u32;
        }
        self.count_namespace(row.namespace.as_ref(), false);
    }

    fn count_namespace(&mut self, namespace: Option<&Arc<str>>, add: bool) {
        let Some(namespace) = namespace else { return };
        if add {
            match self.namespaces.get_mut(namespace) {
                Some(count) => *count += 1,
                None => {
                    self.namespaces.insert(namespace.clone(), 1);
                }
            }
        } else if let Some(count) = self.namespaces.get_mut(namespace) {
            *count -= 1;
            if *count == 0 {
                self.namespaces.remove(namespace);
            }
        }
    }

    // ---- accessors -------------------------------------------------------------------------

    pub fn columns(&self) -> &Arc<[ColumnDef]> {
        &self.columns
    }

    /// Columns shown by default (`priority == 0`), with their index into [`Self::columns`].
    pub fn default_columns(&self) -> impl Iterator<Item = (usize, &ColumnDef)> {
        self.columns.iter().enumerate().filter(|(_, c)| c.priority == 0)
    }

    /// "Wide" columns (`priority > 0`), hidden unless the user asks for them.
    pub fn wide_columns(&self) -> impl Iterator<Item = (usize, &ColumnDef)> {
        self.columns.iter().enumerate().filter(|(_, c)| c.priority != 0)
    }

    /// Index of the column with this header (ASCII case-insensitive).
    pub fn column_index(&self, header: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name.eq_ignore_ascii_case(header))
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// All rows in store order (arbitrary; use [`Self::compute_view`] for display order).
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// The row at a store index, e.g. an element of a computed view.
    pub fn row(&self, index: usize) -> Option<&Row> {
        self.rows.get(index)
    }

    /// The cell of row `index` under column `column`; [`Cell::Empty`] when either is out of
    /// range (rows keep no cells between a column change and the re-list that follows it).
    pub fn cell(&self, index: usize, column: usize) -> &Cell {
        self.rows.get(index).and_then(|row| row.cells.get(column)).unwrap_or(&EMPTY_CELL)
    }

    /// Current store index of the row with this uid. O(1).
    pub fn index_of(&self, uid: &str) -> Option<usize> {
        self.index.get(uid).map(|&at| at as usize)
    }

    pub fn find(&self, uid: &str) -> Option<&Row> {
        self.index_of(uid).and_then(|at| self.rows.get(at))
    }

    /// Store index of the row with this namespace and name. A linear scan (there is no
    /// secondary index); meant for one-off lookups such as following a link.
    pub fn find_by_name(&self, namespace: Option<&str>, name: &str) -> Option<usize> {
        self.rows.iter().position(|row| &*row.name == name && row.namespace.as_deref() == namespace)
    }

    /// Distinct namespaces with their row counts, sorted by name.
    pub fn namespaces(&self) -> Vec<(Arc<str>, usize)> {
        let mut out: Vec<(Arc<str>, usize)> = self.namespaces.iter().map(|(ns, n)| (ns.clone(), *n as usize)).collect();
        out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Distinct text values of a column with their row counts, most frequent first (ties in
    /// natural order). Non-text and empty cells are not counted.
    pub fn counts_by(&self, column: usize) -> Vec<(Arc<str>, usize)> {
        let mut slots: FxHashMap<&str, usize> = FxHashMap::default();
        let mut out: Vec<(Arc<str>, usize)> = Vec::new();
        for row in &self.rows {
            if let Some(Cell::Text(text)) = row.cells.get(column) {
                match slots.get(&**text) {
                    Some(&slot) => out[slot].1 += 1,
                    None => {
                        slots.insert(text, out.len());
                        out.push((text.clone(), 1));
                    }
                }
            }
        }
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| natural_cmp(&a.0, &b.0)));
        out
    }

    pub fn status(&self) -> &WatchStatus {
        &self.status
    }

    /// A (re-)list is in flight; rows shown meanwhile may be stale.
    pub fn is_loading(&self) -> bool {
        self.listing
    }

    /// At least one list has completed, so an empty table really is empty.
    pub fn has_loaded(&self) -> bool {
        self.loaded
    }

    /// Bumped by every `apply` that changed rows. Cache views against it.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Bumped by every `apply` that changed the column layout.
    pub fn columns_generation(&self) -> u64 {
        self.columns_generation
    }

    /// When rows last changed.
    pub fn last_change(&self) -> Option<SystemTime> {
        self.last_change
    }

    // ---- views -----------------------------------------------------------------------------

    /// Store indices of the rows matching `spec`, in display order.
    ///
    /// Ordering is total and deterministic. The base order is namespace, then name (bytewise),
    /// then uid; an explicit sort is applied stably on top of it, so ties always fall back to
    /// namespace then name, ascending, whatever the direction. Rows with nothing to sort by
    /// (empty cell, no creation time) come last in both directions.
    ///
    /// Column cells sort by what they hold: numbers numerically (as `f64`), booleans false
    /// first, timestamps as ages (ascending = youngest first), and text in natural order,
    /// ASCII case-insensitively, where digit runs compare as numbers (`9` < `10`,
    /// `2/3` < `10/10`, `3 (5m ago)` < `12`). Blank text and `<none>` count as empty.
    pub fn compute_view(&self, spec: &ViewSpec) -> Vec<u32> {
        let mut entries = self.base_order(spec);
        let Some((key, descending)) = spec.sort else {
            return entries.iter().map(|e| e.index).collect();
        };
        let directed = |order: Ordering| if descending { order.reverse() } else { order };

        if key == SortKey::Name {
            entries.sort_by(|a, b| {
                directed(
                    a.prefix
                        .cmp(&b.prefix)
                        .then_with(|| self.rows[a.index as usize].name.cmp(&self.rows[b.index as usize].name)),
                )
            });
            return entries.iter().map(|e| e.index).collect();
        }

        let mut ranks = TextRanks::default();
        if let SortKey::Column(column) = key {
            for entry in &entries {
                if let Some(Cell::Text(text)) = self.rows[entry.index as usize].cells.get(column) {
                    ranks.note(text);
                }
            }
            ranks.finish();
        }
        let mut keyed: Vec<(SortValue, u32)> = Vec::with_capacity(entries.len());
        let mut empty: Vec<u32> = Vec::new();
        for entry in &entries {
            let row = &self.rows[entry.index as usize];
            let value = match key {
                SortKey::Name => None,
                SortKey::Namespace => {
                    (entry.namespace != NO_NAMESPACE).then_some(SortValue(0, u64::from(entry.namespace)))
                }
                SortKey::Age => row.created.map(age_key),
                SortKey::Column(column) => row.cells.get(column).and_then(|cell| ranks.value(cell)),
            };
            match value {
                Some(value) => keyed.push((value, entry.index)),
                None => empty.push(entry.index),
            }
        }
        // Stable, so equal values keep the base order.
        keyed.sort_by(|a, b| directed(a.0.cmp(&b.0)));
        let mut view: Vec<u32> = keyed.into_iter().map(|(_, index)| index).collect();
        view.append(&mut empty);
        view
    }

    /// [`Self::compute_view`]'s filter and base order (namespace, name, uid; `spec.sort` is
    /// not looked at), then a stable sort by `key`: a value that lives outside the model, such
    /// as a pod's CPU usage. Rows whose key is `None` come last in both directions, in base
    /// order; equal keys keep the base order whatever the direction.
    pub fn compute_view_by(&self, spec: &ViewSpec, key: &dyn Fn(&Row) -> Option<u64>, descending: bool) -> Vec<u32> {
        let entries = self.base_order(spec);
        let mut keyed: Vec<(u64, u32)> = Vec::with_capacity(entries.len());
        let mut empty: Vec<u32> = Vec::new();
        for entry in &entries {
            match key(&self.rows[entry.index as usize]) {
                Some(value) => keyed.push((value, entry.index)),
                None => empty.push(entry.index),
            }
        }
        // Stable, so equal values keep the base order.
        keyed.sort_by(|a, b| if descending { b.0.cmp(&a.0) } else { a.0.cmp(&b.0) });
        let mut view: Vec<u32> = keyed.into_iter().map(|(_, index)| index).collect();
        view.append(&mut empty);
        view
    }

    /// The rows passing the filters, in base order: namespace, then name, then uid.
    fn base_order(&self, spec: &ViewSpec) -> Vec<Entry> {
        let mut entries = self.filter(spec);
        entries.sort_unstable_by(|a, b| {
            (a.namespace, a.prefix).cmp(&(b.namespace, b.prefix)).then_with(|| {
                let (ra, rb) = (&self.rows[a.index as usize], &self.rows[b.index as usize]);
                ra.name.cmp(&rb.name).then_with(|| ra.uid.cmp(&rb.uid))
            })
        });
        entries
    }

    /// Rows passing the namespace and text filters, with their base sort keys, in store order.
    fn filter(&self, spec: &ViewSpec) -> Vec<Entry> {
        // Per-namespace facts are computed once and found by one cheap hash per row.
        let mut names: Vec<&Arc<str>> = self.namespaces.keys().collect();
        names.sort_unstable();
        let namespaces: FxHashMap<&str, (u32, bool)> = names
            .into_iter()
            .enumerate()
            .map(|(rank, ns)| {
                (&**ns, (rank as u32, spec.namespaces.as_ref().is_none_or(|allowed| allowed.contains(ns))))
            })
            .collect();
        let needle = spec.text.trim().to_lowercase();
        let needle = needle.as_bytes();

        let mut entries =
            Vec::with_capacity(if needle.is_empty() && spec.namespaces.is_none() { self.rows.len() } else { 0 });
        for (index, row) in self.rows.iter().enumerate() {
            let namespace = match &row.namespace {
                None => NO_NAMESPACE,
                Some(ns) => match namespaces.get(&**ns) {
                    Some(&(rank, true)) => rank,
                    _ => continue,
                },
            };
            if !needle.is_empty()
                && !contains_ignore_case(row.name.as_bytes(), needle)
                && !row.namespace.as_ref().is_some_and(|ns| contains_ignore_case(ns.as_bytes(), needle))
                && !(spec.search_cells
                    && row
                        .cells
                        .iter()
                        .any(|cell| cell.as_text().is_some_and(|text| contains_ignore_case(text.as_bytes(), needle))))
            {
                continue;
            }
            entries.push(Entry { prefix: name_prefix(&row.name), namespace, index: index as u32 });
        }
        entries
    }
}

/// Namespace rank of cluster-scoped rows: after every real namespace.
const NO_NAMESPACE: u32 = u32::MAX;

/// A row that passed the filters, carrying enough of its base sort key (namespace rank and the
/// first 16 bytes of the name) inline that most comparisons never touch the row.
struct Entry {
    prefix: u128,
    namespace: u32,
    index: u32,
}

fn name_prefix(name: &str) -> u128 {
    let bytes = name.as_bytes();
    let mut prefix = [0u8; 16];
    let len = bytes.len().min(16);
    prefix[..len].copy_from_slice(&bytes[..len]);
    u128::from_be_bytes(prefix)
}

/// `needle` must already be lowercase. Only ASCII letters in `haystack` are case-folded.
fn contains_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    let Some(&first) = needle.first() else { return true };
    if needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|window| {
        window[0].to_ascii_lowercase() == first && window.iter().zip(needle).all(|(h, n)| h.to_ascii_lowercase() == *n)
    })
}

/// A precomputed, cheaply comparable sort key: value class (numbers < booleans < times < text),
/// then an order-preserving integer within the class.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SortValue(u8, u64);

/// Ascending = youngest first, i.e. larger timestamps first.
fn age_key(timestamp: i64) -> SortValue {
    SortValue(2, !((timestamp as u64) ^ (1 << 63)))
}

/// Maps a float onto integers with the same order. `None` for NaN.
fn number_key(n: f64) -> Option<SortValue> {
    if n.is_nan() {
        return None;
    }
    // `+ 0.0` folds -0.0 into 0.0.
    let bits = (n + 0.0).to_bits();
    Some(SortValue(0, if bits >> 63 == 1 { !bits } else { bits | (1 << 63) }))
}

/// Ranks the distinct text values of a column in natural order, so rows sort by an integer and
/// the (comparatively slow) natural comparison runs only between distinct values.
#[derive(Default)]
struct TextRanks<'a> {
    slots: FxHashMap<&'a str, u32>,
    /// Slot → rank, valid after `finish`.
    ranks: Vec<u32>,
}

impl<'a> TextRanks<'a> {
    fn is_blank(text: &str) -> bool {
        let text = text.trim();
        text.is_empty() || text == "<none>"
    }

    fn note(&mut self, text: &'a str) {
        if !Self::is_blank(text) {
            let next = self.slots.len() as u32;
            self.slots.entry(text).or_insert(next);
        }
    }

    fn finish(&mut self) {
        let mut ordered: Vec<(&str, u32)> = self.slots.iter().map(|(text, slot)| (*text, *slot)).collect();
        ordered.sort_unstable_by(|a, b| natural_cmp(a.0, b.0));
        self.ranks = vec![0; ordered.len()];
        for (rank, (_, slot)) in ordered.into_iter().enumerate() {
            self.ranks[slot as usize] = rank as u32;
        }
    }

    fn value(&self, cell: &Cell) -> Option<SortValue> {
        match cell {
            Cell::Empty => None,
            Cell::Int(n) => number_key(*n as f64),
            Cell::Num(n) => number_key(*n),
            Cell::Bool(b) => Some(SortValue(1, u64::from(*b))),
            Cell::Time(t) => Some(age_key(*t)),
            Cell::Text(text) => {
                let slot = *self.slots.get(&**text)?;
                Some(SortValue(3, u64::from(*self.ranks.get(slot as usize)?)))
            }
        }
    }
}

/// Natural, ASCII case-insensitive ordering: digit runs compare by numeric value (of any
/// length), everything else bytewise. Strings equal under those rules fall back to plain byte
/// order, so the result is a total order consistent with `==`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    fn digit_run(bytes: &[u8], from: usize) -> (usize, usize) {
        let mut start = from;
        while bytes.get(start) == Some(&b'0') {
            start += 1;
        }
        let mut end = start;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        (start, end)
    }

    let (x, y) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    loop {
        match (x.get(i), y.get(j)) {
            (None, None) => return x.cmp(y),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(p), Some(q)) if p.is_ascii_digit() && q.is_ascii_digit() => {
                // Without leading zeros, the longer run is the larger number.
                let ((si, ei), (sj, ej)) = (digit_run(x, i), digit_run(y, j));
                let order = (ei - si).cmp(&(ej - sj)).then_with(|| x[si..ei].cmp(&y[sj..ej]));
                if order != Ordering::Equal {
                    return order;
                }
                (i, j) = (ei, ej);
            }
            (Some(p), Some(q)) => {
                let order = p.to_ascii_lowercase().cmp(&q.to_ascii_lowercase());
                if order != Ordering::Equal {
                    return order;
                }
                (i, j) = (i + 1, j + 1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ApiError, ApiErrorKind, ColumnKind};
    use std::collections::{BTreeMap, HashMap};
    use std::time::{Duration, Instant};

    fn column(name: &str, kind: ColumnKind, priority: i32) -> ColumnDef {
        ColumnDef { name: name.into(), kind, format: "".into(), description: "".into(), priority }
    }

    fn columns(names: &[&str]) -> Arc<[ColumnDef]> {
        names.iter().map(|n| column(n, ColumnKind::Text, 0)).collect()
    }

    fn row(uid: &str, namespace: Option<&str>, name: &str, cells: Vec<Cell>) -> Row {
        Row {
            uid: uid.into(),
            name: name.into(),
            namespace: namespace.map(Into::into),
            created: None,
            deleting: false,
            cells: cells.into(),
        }
    }

    fn text(s: &str) -> Cell {
        Cell::Text(s.into())
    }

    fn uids(model: &TableModel) -> Vec<String> {
        let mut out: Vec<String> = model.rows().iter().map(|r| r.uid.to_string()).collect();
        out.sort();
        out
    }

    fn names(model: &TableModel, spec: &ViewSpec) -> Vec<String> {
        model.compute_view(spec).iter().map(|&i| model.rows()[i as usize].name.to_string()).collect()
    }

    fn sorted(key: SortKey, descending: bool) -> ViewSpec {
        ViewSpec { sort: Some((key, descending)), ..ViewSpec::default() }
    }

    /// Every internal invariant the accessors rely on.
    fn check_integrity(model: &TableModel) {
        assert_eq!(model.index.len(), model.rows.len());
        assert_eq!(model.seen.len(), model.rows.len());
        for (at, row) in model.rows.iter().enumerate() {
            assert_eq!(model.index_of(&row.uid), Some(at), "index entry of {}", row.uid);
        }
        let mut counts: BTreeMap<Arc<str>, usize> = BTreeMap::new();
        for row in &model.rows {
            if let Some(ns) = &row.namespace {
                *counts.entry(ns.clone()).or_default() += 1;
            }
        }
        assert_eq!(model.namespaces(), counts.into_iter().collect::<Vec<_>>());
    }

    #[test]
    fn initial_list() {
        let mut model = TableModel::new();
        assert!(!model.is_loading() && !model.has_loaded() && model.is_empty());
        assert_eq!(model.status(), &WatchStatus::Listing);
        assert_eq!(model.apply(Vec::new()), Changes::default());

        let changes = model.apply(vec![
            StoreEvent::Status(WatchStatus::Listing),
            StoreEvent::Columns(columns(&["Name"])),
            StoreEvent::ListStarted,
        ]);
        assert_eq!(changes, Changes { rows: false, columns: true, status: true });
        assert!(model.is_loading() && !model.has_loaded());
        assert_eq!((model.generation(), model.columns_generation()), (0, 1));
        assert_eq!(model.last_change(), None);

        let changes = model
            .apply(vec![StoreEvent::Upsert(vec![row("1", Some("a"), "x", vec![]), row("2", Some("b"), "y", vec![])])]);
        assert_eq!(changes, Changes { rows: true, columns: false, status: false });
        assert!(changes.invalidates_view() && changes.any());
        assert_eq!(model.len(), 2);
        assert!(model.is_loading());

        let changes = model.apply(vec![StoreEvent::ListDone, StoreEvent::Status(WatchStatus::Live)]);
        assert_eq!(changes, Changes { rows: false, columns: false, status: true });
        assert!(!changes.invalidates_view());
        assert!(!model.is_loading() && model.has_loaded());
        assert_eq!(model.status(), &WatchStatus::Live);
        assert_eq!(model.generation(), 1);
        assert!(model.last_change().is_some());
        check_integrity(&model);
    }

    #[test]
    fn relist_keeps_stale_rows_until_done_then_prunes() {
        let mut model = TableModel::new();
        let all: Vec<Row> = (0..6).map(|i| row(&i.to_string(), Some("ns"), &format!("n{i}"), vec![])).collect();
        model.apply(vec![StoreEvent::ListStarted, StoreEvent::Upsert(all.clone()), StoreEvent::ListDone]);
        assert_eq!(model.len(), 6);

        // Re-list: rows 1, 3 and 5 are gone, 6 is new, 2 changed.
        let changes = model.apply(vec![StoreEvent::ListStarted]);
        assert_eq!(changes, Changes { rows: false, columns: false, status: true });
        assert_eq!(model.len(), 6, "old rows stay visible during the re-list");

        let mut changed = all[2].clone();
        changed.deleting = true;
        let changes = model.apply(vec![StoreEvent::Upsert(vec![all[0].clone(), changed.clone()])]);
        assert!(changes.rows, "row 2 changed");
        assert_eq!(model.len(), 6);
        // An identical upsert is not a change, but still marks the row as seen.
        let changes = model.apply(vec![StoreEvent::Upsert(vec![all[4].clone()])]);
        assert_eq!(changes, Changes::default());
        model.apply(vec![StoreEvent::Upsert(vec![row("6", Some("ns"), "n6", vec![])])]);
        assert_eq!(model.len(), 7);

        let changes = model.apply(vec![StoreEvent::ListDone]);
        assert_eq!(changes, Changes { rows: true, columns: false, status: true });
        assert_eq!(uids(&model), ["0", "2", "4", "6"]);
        assert_eq!(model.find("2"), Some(&changed));
        assert_eq!(model.find("1"), None);
        check_integrity(&model);

        // A re-list that returns nothing empties the table.
        model.apply(vec![StoreEvent::ListStarted, StoreEvent::ListDone]);
        assert!(model.is_empty() && model.has_loaded());
        assert!(model.namespaces().is_empty());
        check_integrity(&model);
    }

    #[test]
    fn watch_events_between_lists() {
        let mut model = TableModel::new();
        model.apply(vec![
            StoreEvent::ListStarted,
            StoreEvent::Upsert(vec![row("1", Some("a"), "x", vec![])]),
            StoreEvent::ListDone,
        ]);

        // Live events are not pruned by a stray ListDone (no ListStarted before it).
        model.apply(vec![StoreEvent::Upsert(vec![row("2", Some("a"), "y", vec![])])]);
        let changes = model.apply(vec![StoreEvent::ListDone]);
        assert!(!changes.rows);
        assert_eq!(uids(&model), ["1", "2"]);

        // Removing an unknown uid is a no-op; a known one reports a change.
        assert_eq!(model.apply(vec![StoreEvent::Remove(vec!["nope".into()])]), Changes::default());
        assert_eq!(
            model.apply(vec![StoreEvent::Remove(vec!["1".into(), "nope".into(), "1".into()])]),
            Changes { rows: true, ..Changes::default() }
        );
        assert_eq!(uids(&model), ["2"]);

        // A row removed during a re-list, after having been listed, stays removed.
        model.apply(vec![
            StoreEvent::ListStarted,
            StoreEvent::Upsert(vec![row("2", Some("a"), "y", vec![]), row("3", Some("a"), "z", vec![])]),
            StoreEvent::Remove(vec!["3".into()]),
            StoreEvent::ListDone,
        ]);
        assert_eq!(uids(&model), ["2"]);

        // Remove then re-add within one batch; duplicate uids in one upsert: last wins.
        model.apply(vec![
            StoreEvent::Remove(vec!["2".into()]),
            StoreEvent::Upsert(vec![
                row("2", Some("b"), "y2", vec![]),
                row("4", None, "c", vec![]),
                row("4", None, "c2", vec![]),
            ]),
        ]);
        assert_eq!(uids(&model), ["2", "4"]);
        assert_eq!(model.find("2").map(|r| &*r.name), Some("y2"));
        assert_eq!(model.find("4").map(|r| &*r.name), Some("c2"));
        assert_eq!(model.namespaces(), [(Arc::from("b"), 1)]);
        check_integrity(&model);
    }

    #[test]
    fn namespace_change_on_replace_keeps_counts() {
        let mut model = TableModel::new();
        model.apply(vec![StoreEvent::Upsert(vec![row("1", Some("a"), "x", vec![]), row("2", Some("a"), "y", vec![])])]);
        model.apply(vec![StoreEvent::Upsert(vec![row("1", Some("b"), "x", vec![])])]);
        assert_eq!(model.namespaces(), [(Arc::from("a"), 1), (Arc::from("b"), 1)]);
        model.apply(vec![StoreEvent::Upsert(vec![row("2", None, "y", vec![])])]);
        assert_eq!(model.namespaces(), [(Arc::from("b"), 1)]);
        check_integrity(&model);
    }

    #[test]
    fn column_change() {
        let mut model = TableModel::new();
        let first = columns(&["Name", "Status"]);
        model.apply(vec![
            StoreEvent::Columns(first.clone()),
            StoreEvent::ListStarted,
            StoreEvent::Upsert(vec![
                row("1", Some("a"), "x", vec![text("x"), text("Running")]),
                row("2", Some("a"), "y", vec![text("y"), text("Pending")]),
            ]),
            StoreEvent::ListDone,
        ]);
        assert_eq!(model.cell(0, 1), &text("Running"));

        // The same layout again (same or equal Arc) is not a change.
        assert_eq!(model.apply(vec![StoreEvent::Columns(first.clone())]), Changes::default());
        assert_eq!(model.apply(vec![StoreEvent::Columns(columns(&["Name", "Status"]))]), Changes::default());
        assert_eq!(model.columns_generation(), 1);

        // A new layout blanks existing cells (they would sit under the wrong headers) but
        // keeps the rows until the re-list replaces or prunes them.
        let second = columns(&["Name", "Phase", "Node"]);
        let changes = model.apply(vec![StoreEvent::Columns(second.clone())]);
        assert_eq!(changes, Changes { rows: true, columns: true, status: false });
        assert_eq!(model.columns_generation(), 2);
        assert!(Arc::ptr_eq(model.columns(), &second));
        assert_eq!(model.len(), 2);
        assert_eq!(model.cell(0, 1), &Cell::Empty);
        assert_eq!(model.cell(99, 0), &Cell::Empty);
        assert_eq!(names(&model, &sorted(SortKey::Column(1), false)), ["x", "y"]);

        model.apply(vec![
            StoreEvent::ListStarted,
            StoreEvent::Upsert(vec![row("1", Some("a"), "x", vec![text("x"), text("Running"), text("n1")])]),
            StoreEvent::ListDone,
        ]);
        assert_eq!(uids(&model), ["1"]);
        assert_eq!(model.cell(0, 2), &text("n1"));

        // Changing columns on an empty or cell-less table reports no row change.
        let mut empty = TableModel::new();
        assert_eq!(empty.apply(vec![StoreEvent::Columns(first)]), Changes { columns: true, ..Changes::default() });
    }

    #[test]
    fn status_changes() {
        let mut model = TableModel::new();
        assert_eq!(model.apply(vec![StoreEvent::Status(WatchStatus::Listing)]), Changes::default());
        assert_eq!(
            model.apply(vec![StoreEvent::Status(WatchStatus::Live)]),
            Changes { status: true, ..Changes::default() }
        );
        let failed = WatchStatus::Failed(ApiError::new(ApiErrorKind::Forbidden, Some(403), "nope"));
        model.apply(vec![StoreEvent::Status(failed.clone())]);
        assert_eq!(model.status(), &failed);
        let retrying = WatchStatus::Retrying {
            error: ApiError::new(ApiErrorKind::Network, None, "reset"),
            attempt: 2,
            retry_in: Duration::from_secs(4),
        };
        assert_eq!(
            model.apply(vec![StoreEvent::Status(retrying.clone())]),
            Changes { status: true, ..Changes::default() }
        );
        assert_eq!(model.status(), &retrying);
        assert_eq!(model.generation(), 0);
    }

    #[test]
    fn accessors() {
        let mut model = TableModel::new();
        let cols: Arc<[ColumnDef]> = Arc::from(vec![
            column("Name", ColumnKind::Text, 0),
            column("Status", ColumnKind::Text, 0),
            column("Node", ColumnKind::Text, 1),
            column("Age", ColumnKind::Age, 0),
        ]);
        model.apply(vec![
            StoreEvent::Columns(cols),
            StoreEvent::Upsert(vec![
                row(
                    "1",
                    Some("kube-system"),
                    "coredns",
                    vec![text("coredns"), text("Running"), text("n1"), Cell::Time(5)],
                ),
                row("2", Some("default"), "web", vec![text("web"), text("Running"), text("n2"), Cell::Time(6)]),
                row("3", Some("default"), "db", vec![text("db"), text("Pending"), Cell::Empty, Cell::Time(7)]),
                row("4", None, "coredns", vec![text("coredns"), text("Error"), Cell::Int(3)]),
            ]),
        ]);
        assert_eq!(
            model.default_columns().map(|(i, c)| (i, &*c.name)).collect::<Vec<_>>(),
            [(0, "Name"), (1, "Status"), (3, "Age")]
        );
        assert_eq!(model.wide_columns().map(|(i, c)| (i, &*c.name)).collect::<Vec<_>>(), [(2, "Node")]);
        assert_eq!(model.column_index("status"), Some(1));
        assert_eq!(model.column_index("Missing"), None);
        assert_eq!(model.len(), 4);
        assert_eq!(model.row(1).map(|r| &*r.uid), Some("2"));
        assert!(model.row(4).is_none());
        assert_eq!(model.cell(2, 2), &Cell::Empty);
        assert_eq!(model.cell(3, 3), &Cell::Empty, "short rows read as empty cells");
        assert_eq!(model.index_of("3"), Some(2));
        assert_eq!(model.index_of("x"), None);
        assert_eq!(model.find_by_name(Some("kube-system"), "coredns"), Some(0));
        assert_eq!(model.find_by_name(None, "coredns"), Some(3));
        assert_eq!(model.find_by_name(Some("default"), "coredns"), None);
        assert_eq!(model.namespaces(), [(Arc::from("default"), 2), (Arc::from("kube-system"), 1)]);
        assert_eq!(model.counts_by(1), [(Arc::from("Running"), 2), (Arc::from("Error"), 1), (Arc::from("Pending"), 1)]);
        assert_eq!(model.counts_by(2), [(Arc::from("n1"), 1), (Arc::from("n2"), 1)]);
        assert!(model.counts_by(9).is_empty());
    }

    fn sample() -> TableModel {
        let mut model = TableModel::new();
        let cols: Arc<[ColumnDef]> = Arc::from(vec![
            column("Ready", ColumnKind::Text, 0),
            column("Restarts", ColumnKind::Text, 0),
            column("Replicas", ColumnKind::Integer, 0),
            column("Load", ColumnKind::Number, 0),
            column("Suspend", ColumnKind::Boolean, 0),
            column("Last", ColumnKind::Age, 0),
            column("Node", ColumnKind::Text, 1),
        ]);
        let mk = |uid: &str, ns: &str, name: &str, created: Option<i64>, cells: Vec<Cell>| {
            let mut r = row(uid, Some(ns), name, cells);
            r.created = created;
            r
        };
        model.apply(vec![
            StoreEvent::Columns(cols),
            StoreEvent::Upsert(vec![
                mk(
                    "u1",
                    "b",
                    "web-10",
                    Some(100),
                    vec![
                        text("2/3"),
                        text("10"),
                        Cell::Int(10),
                        Cell::Num(0.5),
                        Cell::Bool(true),
                        Cell::Time(50),
                        text("node-b"),
                    ],
                ),
                mk(
                    "u2",
                    "a",
                    "web-9",
                    Some(300),
                    vec![
                        text("10/10"),
                        text("9"),
                        Cell::Int(9),
                        Cell::Num(-1.5),
                        Cell::Bool(false),
                        Cell::Time(70),
                        text("Node-A"),
                    ],
                ),
                mk(
                    "u3",
                    "b",
                    "api",
                    None,
                    vec![
                        text("1/1"),
                        text("3 (5m ago)"),
                        Cell::Int(-2),
                        Cell::Num(12.0),
                        Cell::Empty,
                        Cell::Empty,
                        text("<none>"),
                    ],
                ),
                mk(
                    "u4",
                    "a",
                    "db",
                    Some(200),
                    vec![
                        Cell::Empty,
                        text("0"),
                        Cell::Empty,
                        Cell::Num(f64::NAN),
                        Cell::Bool(false),
                        Cell::Time(60),
                        text("node-b"),
                    ],
                ),
                mk(
                    "u5",
                    "c",
                    "api",
                    Some(300),
                    vec![
                        text("0/1"),
                        text("12 (2h ago)"),
                        Cell::Int(9),
                        Cell::Num(0.5),
                        Cell::Bool(true),
                        Cell::Time(70),
                        text(""),
                    ],
                ),
            ]),
        ]);
        model
    }

    /// `ns/name` of the view rows, for readable assertions.
    fn view(model: &TableModel, spec: &ViewSpec) -> Vec<String> {
        model
            .compute_view(spec)
            .iter()
            .map(|&i| {
                let r = &model.rows()[i as usize];
                format!("{}/{}", r.namespace.as_deref().unwrap_or("-"), r.name)
            })
            .collect()
    }

    #[test]
    fn default_order_is_namespace_then_name() {
        let model = sample();
        assert_eq!(view(&model, &ViewSpec::default()), ["a/db", "a/web-9", "b/api", "b/web-10", "c/api"]);
        assert_eq!(view(&model, &sorted(SortKey::Namespace, false)), ["a/db", "a/web-9", "b/api", "b/web-10", "c/api"]);
        // Descending namespace keeps names ascending within a namespace.
        assert_eq!(view(&model, &sorted(SortKey::Namespace, true)), ["c/api", "b/api", "b/web-10", "a/db", "a/web-9"]);
    }

    #[test]
    fn sort_by_name() {
        let model = sample();
        assert_eq!(view(&model, &sorted(SortKey::Name, false)), ["b/api", "c/api", "a/db", "b/web-10", "a/web-9"]);
        // Ties (the two `api`s) stay in namespace order.
        assert_eq!(view(&model, &sorted(SortKey::Name, true)), ["a/web-9", "b/web-10", "a/db", "b/api", "c/api"]);
    }

    #[test]
    fn sort_by_age() {
        let model = sample();
        // Youngest (largest timestamp) first; ties by namespace; no timestamp last.
        assert_eq!(view(&model, &sorted(SortKey::Age, false)), ["a/web-9", "c/api", "a/db", "b/web-10", "b/api"]);
        assert_eq!(view(&model, &sorted(SortKey::Age, true)), ["b/web-10", "a/db", "a/web-9", "c/api", "b/api"]);
        // A time column behaves the same way.
        assert_eq!(view(&model, &sorted(SortKey::Column(5), false)), ["a/web-9", "c/api", "a/db", "b/web-10", "b/api"]);
        assert_eq!(view(&model, &sorted(SortKey::Column(5), true)), ["b/web-10", "a/db", "a/web-9", "c/api", "b/api"]);
    }

    #[test]
    fn sort_by_typed_columns() {
        let model = sample();
        // Ready (`n/m` text): by leading numbers; empty last in both directions.
        assert_eq!(view(&model, &sorted(SortKey::Column(0), false)), ["c/api", "b/api", "b/web-10", "a/web-9", "a/db"]);
        assert_eq!(view(&model, &sorted(SortKey::Column(0), true)), ["a/web-9", "b/web-10", "b/api", "c/api", "a/db"]);
        // Restarts (`3 (5m ago)` text): 0, 3, 9, 10, 12.
        assert_eq!(view(&model, &sorted(SortKey::Column(1), false)), ["a/db", "b/api", "a/web-9", "b/web-10", "c/api"]);
        assert_eq!(view(&model, &sorted(SortKey::Column(1), true)), ["c/api", "b/web-10", "a/web-9", "b/api", "a/db"]);
        // Integer: numeric (negative first), ties by namespace, empty last.
        assert_eq!(view(&model, &sorted(SortKey::Column(2), false)), ["b/api", "a/web-9", "c/api", "b/web-10", "a/db"]);
        assert_eq!(view(&model, &sorted(SortKey::Column(2), true)), ["b/web-10", "a/web-9", "c/api", "b/api", "a/db"]);
        // Number: NaN counts as empty.
        assert_eq!(view(&model, &sorted(SortKey::Column(3), false)), ["a/web-9", "b/web-10", "c/api", "b/api", "a/db"]);
        assert_eq!(view(&model, &sorted(SortKey::Column(3), true)), ["b/api", "b/web-10", "c/api", "a/web-9", "a/db"]);
        // Boolean: false first.
        assert_eq!(view(&model, &sorted(SortKey::Column(4), false)), ["a/db", "a/web-9", "b/web-10", "c/api", "b/api"]);
        assert_eq!(view(&model, &sorted(SortKey::Column(4), true)), ["b/web-10", "c/api", "a/db", "a/web-9", "b/api"]);
        // Text: case-insensitive; `<none>` and blank count as empty.
        assert_eq!(view(&model, &sorted(SortKey::Column(6), false)), ["a/web-9", "a/db", "b/web-10", "b/api", "c/api"]);
        assert_eq!(view(&model, &sorted(SortKey::Column(6), true)), ["a/db", "b/web-10", "a/web-9", "b/api", "c/api"]);
        // A column that does not exist leaves the base order.
        assert_eq!(view(&model, &sorted(SortKey::Column(42), true)), view(&model, &ViewSpec::default()));
    }

    #[test]
    fn natural_ordering() {
        let mut values = vec![
            "10",
            "9",
            "1",
            "02",
            "2",
            "3 (5m ago)",
            "12 (1h ago)",
            "2/3",
            "10/10",
            "1/1",
            "b",
            "A",
            "a",
            "a10",
            "a9",
            "",
            "a09",
        ];
        values.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            values,
            [
                "",
                "1",
                "1/1",
                "02",
                "2",
                "2/3",
                "3 (5m ago)",
                "9",
                "10",
                "10/10",
                "12 (1h ago)",
                "A",
                "a",
                "a09",
                "a9",
                "a10",
                "b"
            ]
        );
        assert_eq!(natural_cmp("99999999999999999999999999", "100000000000000000000000000"), Ordering::Less);
        assert_eq!(natural_cmp("x", "x"), Ordering::Equal);
        // Antisymmetric on every pair.
        for a in &values {
            for b in &values {
                assert_eq!(natural_cmp(a, b), natural_cmp(b, a).reverse(), "{a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn filters() {
        let model = sample();
        let spec = |text: &str, search_cells: bool| ViewSpec { text: text.into(), search_cells, ..ViewSpec::default() };
        assert_eq!(view(&model, &spec("WEB", false)), ["a/web-9", "b/web-10"]);
        assert_eq!(view(&model, &spec("  api ", false)), ["b/api", "c/api"]);
        // Namespace text matches too.
        assert_eq!(view(&model, &spec("c", false)), ["c/api"]);
        assert!(view(&model, &spec("node", false)).is_empty());
        // Cells only when asked; case-insensitive.
        assert_eq!(view(&model, &spec("node-a", true)), ["a/web-9"]);
        assert_eq!(view(&model, &spec("ago", true)), ["b/api", "c/api"]);
        assert!(view(&model, &spec("zzz", true)).is_empty());

        let only = |list: &[&str]| ViewSpec {
            namespaces: Some(Arc::new(list.iter().map(|s| Arc::from(*s)).collect())),
            ..ViewSpec::default()
        };
        assert_eq!(view(&model, &only(&["a"])), ["a/db", "a/web-9"]);
        assert_eq!(view(&model, &only(&["c", "a", "missing"])), ["a/db", "a/web-9", "c/api"]);
        assert!(view(&model, &only(&[])).is_empty());
        // Filters combine with each other and with sorting.
        let combined = ViewSpec { text: "web".into(), sort: Some((SortKey::Column(2), true)), ..only(&["a", "b"]) };
        assert_eq!(view(&model, &combined), ["b/web-10", "a/web-9"]);
    }

    #[test]
    fn views_can_be_sorted_by_a_key_from_outside_the_model() {
        let model = sample();
        let by = |spec: &ViewSpec, key: &dyn Fn(&Row) -> Option<u64>, descending: bool| -> Vec<String> {
            model
                .compute_view_by(spec, key, descending)
                .iter()
                .map(|&i| {
                    let r = &model.rows()[i as usize];
                    format!("{}/{}", r.namespace.as_deref().unwrap_or("-"), r.name)
                })
                .collect()
        };
        // No row has a key: the base order, and the same rows `compute_view` gives.
        let none = |_: &Row| None;
        let all = ViewSpec::default();
        assert_eq!(by(&all, &none, false), view(&model, &all));
        assert_eq!(by(&all, &none, true), view(&model, &all));

        // Usage by uid; u3 (b/api) has no sample; u2 and u5 tie.
        let usage = |row: &Row| match &*row.uid {
            "u1" => Some(500),
            "u2" | "u5" => Some(200),
            "u4" => Some(900),
            _ => None,
        };
        assert_eq!(by(&all, &usage, false), ["a/web-9", "c/api", "b/web-10", "a/db", "b/api"]);
        // Descending: ties keep the base order, and the row without a key is still last.
        assert_eq!(by(&all, &usage, true), ["a/db", "b/web-10", "a/web-9", "c/api", "b/api"]);

        // The filters are `compute_view`'s; `spec.sort` is not looked at.
        let only_b_and_c = ViewSpec {
            namespaces: Some(Arc::new(["b", "c"].into_iter().map(Arc::from).collect())),
            sort: Some((SortKey::Name, true)),
            ..ViewSpec::default()
        };
        assert_eq!(by(&only_b_and_c, &usage, true), ["b/web-10", "c/api", "b/api"]);
        let text = ViewSpec { text: "web".into(), ..ViewSpec::default() };
        assert_eq!(by(&text, &usage, false), ["a/web-9", "b/web-10"]);
        let unsorted = ViewSpec { sort: None, ..only_b_and_c.clone() };
        let filtered: Vec<String> = view(&model, &unsorted);
        let mut same_rows = by(&only_b_and_c, &usage, false);
        same_rows.sort();
        assert_eq!(same_rows, {
            let mut rows = filtered;
            rows.sort();
            rows
        });
        assert!(by(&ViewSpec { text: "zzz".into(), ..ViewSpec::default() }, &usage, false).is_empty());
    }

    #[test]
    fn cluster_scoped_rows() {
        let mut model = TableModel::new();
        model.apply(vec![StoreEvent::Upsert(vec![
            row("1", None, "node-b", vec![]),
            row("2", None, "node-a", vec![]),
            row("3", Some("z"), "stray", vec![]),
        ])]);
        // Cluster-scoped rows sort after namespaced ones and pass any namespace filter.
        assert_eq!(view(&model, &ViewSpec::default()), ["z/stray", "-/node-a", "-/node-b"]);
        let none = ViewSpec { namespaces: Some(Arc::new(HashSet::new())), ..ViewSpec::default() };
        assert_eq!(view(&model, &none), ["-/node-a", "-/node-b"]);
        assert_eq!(view(&model, &sorted(SortKey::Namespace, true)), ["z/stray", "-/node-a", "-/node-b"]);
    }

    #[test]
    fn long_common_name_prefixes_and_duplicate_names() {
        let mut model = TableModel::new();
        let long = "a-very-long-common-deployment-prefix-";
        model.apply(vec![StoreEvent::Upsert(vec![
            row("3", Some("ns"), &format!("{long}c"), vec![]),
            row("1", Some("ns"), &format!("{long}a"), vec![]),
            row("2", Some("ns"), &format!("{long}b"), vec![]),
            row("5", Some("ns"), "a-very-long-comm", vec![]),
            // Same namespace and name, different uid (delete + recreate overlap): uid decides.
            row("9", Some("ns"), &format!("{long}a"), vec![]),
        ])]);
        let order = |spec: &ViewSpec| -> Vec<String> {
            model.compute_view(spec).iter().map(|&i| model.rows()[i as usize].uid.to_string()).collect()
        };
        assert_eq!(order(&ViewSpec::default()), ["5", "1", "9", "2", "3"]);
        assert_eq!(order(&sorted(SortKey::Name, true)), ["3", "2", "1", "9", "5"]);
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// The obviously-correct model the real one is checked against.
    #[derive(Default)]
    struct Naive {
        rows: HashMap<String, Row>,
        seen: Option<HashSet<String>>,
    }

    impl Naive {
        fn apply(&mut self, event: &StoreEvent) {
            match event {
                StoreEvent::ListStarted => self.seen = Some(HashSet::new()),
                StoreEvent::Upsert(rows) => {
                    for row in rows {
                        self.rows.insert(row.uid.to_string(), row.clone());
                        if let Some(seen) = &mut self.seen {
                            seen.insert(row.uid.to_string());
                        }
                    }
                }
                StoreEvent::Remove(uids) => {
                    for uid in uids {
                        self.rows.remove(&**uid);
                    }
                }
                StoreEvent::ListDone => {
                    if let Some(seen) = self.seen.take() {
                        self.rows.retain(|uid, _| seen.contains(uid));
                    }
                }
                StoreEvent::Columns(_) | StoreEvent::Status(_) => {}
            }
        }

        /// Expected view: a plain comparison sort over whole rows.
        fn view(&self, spec: &ViewSpec) -> Vec<String> {
            let needle = spec.text.trim().to_lowercase();
            let mut rows: Vec<&Row> = self
                .rows
                .values()
                .filter(|r| {
                    r.namespace.as_ref().is_none_or(|ns| spec.namespaces.as_ref().is_none_or(|set| set.contains(ns)))
                })
                .filter(|r| {
                    r.name.to_lowercase().contains(&needle)
                        || r.namespace.as_ref().is_some_and(|ns| ns.to_lowercase().contains(&needle))
                        || (spec.search_cells
                            && r.cells.iter().any(|c| c.as_text().is_some_and(|t| t.to_lowercase().contains(&needle))))
                })
                .collect();
            let base = |a: &&Row, b: &&Row| {
                (a.namespace.is_none(), &a.namespace, &a.name, &a.uid).cmp(&(
                    b.namespace.is_none(),
                    &b.namespace,
                    &b.name,
                    &b.uid,
                ))
            };
            let cell_order = |a: &Cell, b: &Cell| match (a, b) {
                (Cell::Int(x), Cell::Int(y)) => x.cmp(y),
                (Cell::Text(x), Cell::Text(y)) => natural_cmp(x, y),
                (Cell::Time(x), Cell::Time(y)) => y.cmp(x),
                _ => Ordering::Equal,
            };
            rows.sort_by(|a, b| {
                let Some((key, descending)) = spec.sort else { return base(a, b) };
                let (primary, a_empty, b_empty) = match key {
                    SortKey::Name => (a.name.cmp(&b.name), false, false),
                    SortKey::Namespace => (a.namespace.cmp(&b.namespace), a.namespace.is_none(), b.namespace.is_none()),
                    SortKey::Age => (b.created.cmp(&a.created), a.created.is_none(), b.created.is_none()),
                    SortKey::Column(c) => {
                        let empty = |r: &Row| matches!(r.cells.get(c), None | Some(Cell::Empty));
                        let order = match (a.cells.get(c), b.cells.get(c)) {
                            (Some(x), Some(y)) => cell_order(x, y),
                            _ => Ordering::Equal,
                        };
                        (order, empty(a), empty(b))
                    }
                };
                let primary = match (a_empty, b_empty) {
                    (true, true) => Ordering::Equal,
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    (false, false) if descending => primary.reverse(),
                    (false, false) => primary,
                };
                primary.then_with(|| base(a, b))
            });
            rows.iter().map(|r| r.uid.to_string()).collect()
        }
    }

    fn random_row(rng: &mut Rng, uid_space: u64) -> Row {
        let uid = rng.below(uid_space);
        let statuses = ["Running", "Pending", "CrashLoopBackOff", "Completed", "running"];
        Row {
            uid: format!("uid-{uid}").into(),
            // Names collide across uids and share long prefixes on purpose.
            name: format!("workload-with-long-prefix-{}", rng.below(40)).into(),
            namespace: (rng.below(10) != 0).then(|| format!("ns-{}", rng.below(5)).into()),
            created: (rng.below(8) != 0).then(|| rng.below(1000) as i64),
            deleting: rng.below(10) == 0,
            cells: vec![
                if rng.below(6) == 0 { Cell::Empty } else { Cell::Int(rng.below(20) as i64 - 5) },
                if rng.below(6) == 0 { Cell::Empty } else { text(statuses[rng.below(5) as usize]) },
                if rng.below(6) == 0 { Cell::Empty } else { text(&format!("{}/{}", rng.below(12), rng.below(12))) },
                if rng.below(6) == 0 { Cell::Empty } else { Cell::Time(rng.below(50) as i64) },
            ]
            .into(),
        }
    }

    /// Random event sequences: the store must match the naive model after every batch, keep its
    /// index intact through swap-removes, and produce the same views as a plain sort.
    #[test]
    fn random_operations_match_reference() {
        for seed in 1..=40u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let uid_space = 20 + rng.below(200);
            let mut model = TableModel::new();
            let mut naive = Naive::default();
            for step in 0..120 {
                let batch: Vec<StoreEvent> = (0..1 + rng.below(4))
                    .map(|_| match rng.below(20) {
                        0 => StoreEvent::ListStarted,
                        1 | 2 => StoreEvent::ListDone,
                        3..=7 => StoreEvent::Remove(
                            (0..rng.below(12)).map(|_| format!("uid-{}", rng.below(uid_space)).into()).collect(),
                        ),
                        8 => StoreEvent::Status(WatchStatus::Live),
                        _ => StoreEvent::Upsert((0..rng.below(25)).map(|_| random_row(&mut rng, uid_space)).collect()),
                    })
                    .collect();
                for event in &batch {
                    naive.apply(event);
                }
                let before = model.rows().to_vec();
                let changes = model.apply(batch);

                check_integrity(&model);
                assert_eq!(model.is_loading(), naive.seen.is_some(), "seed {seed} step {step}");
                let mut got: Vec<&Row> = model.rows().iter().collect();
                got.sort_by(|a, b| a.uid.cmp(&b.uid));
                let mut want: Vec<&Row> = naive.rows.values().collect();
                want.sort_by(|a, b| a.uid.cmp(&b.uid));
                assert_eq!(got, want, "seed {seed} step {step}");
                if !changes.rows {
                    assert_eq!(model.rows(), before, "rows changed without being reported (seed {seed} step {step})");
                }

                if step % 10 == 0 {
                    let namespaces: HashSet<Arc<str>> =
                        (0..rng.below(4)).map(|_| Arc::from(format!("ns-{}", rng.below(5)))).collect();
                    let keys = [
                        None,
                        Some(SortKey::Name),
                        Some(SortKey::Namespace),
                        Some(SortKey::Age),
                        Some(SortKey::Column(rng.below(5) as usize)),
                    ];
                    let spec = ViewSpec {
                        text: ["", "-1", "NS-2", "run", "/1"][rng.below(5) as usize].into(),
                        search_cells: rng.below(2) == 0,
                        namespaces: (rng.below(2) == 0).then(|| Arc::new(namespaces)),
                        sort: keys[rng.below(5) as usize].map(|key| (key, rng.below(2) == 0)),
                    };
                    let view: Vec<String> =
                        model.compute_view(&spec).iter().map(|&i| model.rows()[i as usize].uid.to_string()).collect();
                    assert_eq!(view, naive.view(&spec), "seed {seed} step {step} spec {spec:?}");
                }
            }
        }
    }

    /// 100k pod-like rows: prints timings, and in release builds asserts a generous bound.
    #[test]
    fn compute_view_on_100k_rows() {
        const ROWS: usize = 100_000;
        let mut rng = Rng(0x1234_5678_9ABC_DEF1);
        // Cell strings are interned by the watch; mimic that for the low-cardinality columns.
        let statuses: Vec<Arc<str>> = ["Running", "Running", "Running", "Completed", "Pending", "CrashLoopBackOff"]
            .iter()
            .map(|s| Arc::from(*s))
            .collect();
        let namespaces: Vec<Arc<str>> = (0..200).map(|i| Arc::from(format!("team-{i:03}-services"))).collect();
        let nodes: Vec<Arc<str>> =
            (0..500).map(|i| Arc::from(format!("ip-10-0-{}-{}.ec2.internal", i / 250, i % 250))).collect();
        let rows: Vec<Row> = (0..ROWS)
            .map(|i| {
                let restarts = rng.below(30);
                Row {
                    uid: format!("{:08x}-0000-4000-8000-{:012x}", i, rng.next() & 0xFFFF_FFFF_FFFF).into(),
                    name: format!("service-{}-{:x}-{:05x}", rng.below(800), rng.below(1 << 36), rng.below(1 << 20))
                        .into(),
                    namespace: Some(namespaces[rng.below(200) as usize].clone()),
                    created: Some(1_700_000_000 + rng.below(10_000_000) as i64),
                    deleting: false,
                    cells: vec![
                        text(&format!("{}/{}", rng.below(4), 3)),
                        Cell::Text(statuses[rng.below(6) as usize].clone()),
                        text(&if restarts.is_multiple_of(3) {
                            restarts.to_string()
                        } else {
                            format!("{restarts} ({}m ago)", rng.below(60))
                        }),
                        Cell::Time(1_700_000_000 + rng.below(10_000_000) as i64),
                        text(&format!("10.{}.{}.{}", rng.below(256), rng.below(256), rng.below(256))),
                        Cell::Text(nodes[rng.below(500) as usize].clone()),
                        Cell::Int(rng.below(1_000_000) as i64),
                    ]
                    .into(),
                }
            })
            .collect();

        let mut model = TableModel::new();
        let started = Instant::now();
        model.apply(vec![StoreEvent::ListStarted, StoreEvent::Upsert(rows.clone()), StoreEvent::ListDone]);
        let initial = started.elapsed();
        let started = Instant::now();
        model.apply(vec![StoreEvent::ListStarted, StoreEvent::Upsert(rows), StoreEvent::ListDone]);
        let relist = started.elapsed();
        let started = Instant::now();
        model.apply(vec![StoreEvent::Remove(model.rows().iter().step_by(10).map(|r| r.uid.clone()).collect())]);
        let remove = started.elapsed();
        println!("apply: initial list {initial:?}, identical re-list {relist:?}, remove 10% {remove:?}");
        assert_eq!(model.len(), ROWS - ROWS / 10);
        check_integrity(&model);

        let some_namespaces: HashSet<Arc<str>> = namespaces.iter().take(20).cloned().collect();
        let specs: Vec<(&str, ViewSpec)> = vec![
            ("default order", ViewSpec::default()),
            ("name desc", sorted(SortKey::Name, true)),
            ("age", sorted(SortKey::Age, false)),
            ("status (6 distinct)", sorted(SortKey::Column(1), false)),
            ("restarts (natural text)", sorted(SortKey::Column(2), true)),
            ("ip (all distinct text)", sorted(SortKey::Column(4), false)),
            ("int column", sorted(SortKey::Column(6), true)),
            ("time column", sorted(SortKey::Column(3), false)),
            ("text filter", ViewSpec { text: "service-42".into(), ..ViewSpec::default() }),
            (
                "text filter incl. cells, no hits",
                ViewSpec { text: "no-such-thing".into(), search_cells: true, ..ViewSpec::default() },
            ),
            ("20 of 200 namespaces", ViewSpec { namespaces: Some(Arc::new(some_namespaces)), ..ViewSpec::default() }),
        ];
        let mut worst = Duration::ZERO;
        for (label, spec) in &specs {
            let started = Instant::now();
            let view = model.compute_view(spec);
            let took = started.elapsed();
            worst = worst.max(took);
            println!("compute_view [{label}]: {} rows in {took:?}", view.len());
        }
        assert_eq!(model.compute_view(&specs[0].1).len(), model.len());
        assert!(model.compute_view(&specs[9].1).is_empty());
        if !cfg!(debug_assertions) {
            assert!(worst < Duration::from_millis(250), "slowest compute_view took {worst:?}");
        }
    }
}
