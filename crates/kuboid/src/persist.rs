//! Small JSON state file: last used cluster, recents, per-cluster favourites and namespace
//! selection, appearance, and the windows and tabs to bring back at the next start. Lives under the platform config dir
//! (`~/Library/Application Support/Kuboid/state.json` on macOS, `$XDG_CONFIG_HOME/kuboid` on
//! Linux); `KUBOID_STATE_DIR` overrides the directory. Never holds credentials.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gpui::{App, BorrowAppContext as _, Global};
use serde::{Deserialize, Serialize};

use kuboid_core::types::{ObjectRef, TypeKey};

use crate::nav::{MAX_HISTORY, ObjectTab, Route};
use crate::theme::ThemePref;

const MAX_RECENTS: usize = 8;
/// Most windows, and tabs per window, read back from the state file.
const MAX_WINDOWS: usize = 16;
const MAX_TABS: usize = 64;

/// A cluster the user connected to, with the option choices used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTarget {
    pub provider: String,
    pub cluster: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub choices: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ClusterPrefs {
    /// Pinned resource types as `TypeKey` display strings. `None` = never customised (seeded).
    pub favourites: Option<Vec<String>>,
    /// Selected namespaces; `None` = all.
    pub namespaces: Option<Vec<String>>,
    /// Collapsed sidebar groups.
    pub collapsed: Vec<String>,
    /// A short name the user gave the cluster, shown instead of its own on tabs.
    pub alias: Option<String>,
    /// The identity colour the user picked, by name (`cluster_identity::Hue`); `None` = the one
    /// derived from the cluster's key.
    pub color: Option<String>,
    /// The user marked the cluster as one to be careful with: its tabs and toolbar say so.
    pub caution: bool,
}

/// A route as saved: plain strings, so a type this build or cluster does not know costs nothing
/// but that entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SavedRoute {
    Overview,
    Table {
        #[serde(default)]
        group: String,
        version: String,
        plural: String,
    },
    Object {
        #[serde(default)]
        group: String,
        version: String,
        plural: String,
        #[serde(default)]
        namespace: Option<String>,
        name: String,
        #[serde(default)]
        tab: String,
    },
}

impl SavedRoute {
    pub fn of(route: &Route) -> Self {
        let parts = |key: &TypeKey| (key.group.to_string(), key.version.to_string(), key.plural.to_string());
        match route {
            Route::Overview => SavedRoute::Overview,
            Route::Table(key) => {
                let (group, version, plural) = parts(key);
                SavedRoute::Table { group, version, plural }
            }
            Route::Object { r, tab } => {
                let (group, version, plural) = parts(&r.ty);
                SavedRoute::Object {
                    group,
                    version,
                    plural,
                    namespace: r.namespace.as_ref().map(|ns| ns.to_string()),
                    name: r.name.to_string(),
                    tab: tab.label().to_ascii_lowercase(),
                }
            }
        }
    }

    /// `None` for an entry that cannot name anything (a hand-edited file).
    pub fn to_route(&self) -> Option<Route> {
        let key = |group: &str, version: &str, plural: &str| {
            (!version.is_empty() && !plural.is_empty()).then(|| TypeKey::new(group, version, plural))
        };
        match self {
            SavedRoute::Overview => Some(Route::Overview),
            SavedRoute::Table { group, version, plural } => key(group, version, plural).map(Route::Table),
            SavedRoute::Object { group, version, plural, namespace, name, tab } => {
                let ty = key(group, version, plural).filter(|_| !name.is_empty())?;
                let namespace = namespace.as_deref().filter(|ns| !ns.is_empty()).map(Arc::from);
                let tab = ObjectTab::ALL
                    .into_iter()
                    .find(|known| known.label().eq_ignore_ascii_case(tab))
                    .unwrap_or_default();
                Some(Route::Object { r: ObjectRef { ty, namespace, name: name.as_str().into() }, tab })
            }
        }
    }
}

/// What a table of one resource type was searching for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedTableView {
    pub search: String,
    pub search_cells: bool,
}

/// Everything needed to bring a tab back: where it was connected, where it had been and what
/// its tables were searching for. Also what a closed tab leaves behind for "reopen closed tab".
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedTab {
    /// `None` = the cluster picker.
    pub target: Option<SavedTarget>,
    pub history: Vec<SavedRoute>,
    pub index: usize,
    /// By resource type, as its `TypeKey` prints (`apps/v1/deployments`).
    pub views: BTreeMap<String, SavedTableView>,
    pub sidebar_collapsed: bool,
    pub sidebar_width: Option<f32>,
}

impl SavedTab {
    /// The saved history as routes, with the index of the current one. Entries that cannot be
    /// read are dropped; the index follows what is left.
    pub fn routes(&self) -> (Vec<Route>, usize) {
        let mut routes = Vec::with_capacity(self.history.len());
        let mut index = 0;
        for (at, saved) in self.history.iter().enumerate() {
            if let Some(route) = saved.to_route() {
                if at <= self.index {
                    index = routes.len();
                }
                routes.push(route);
            }
        }
        (routes, index)
    }

    /// The route the tab was showing.
    pub fn current(&self) -> Option<Route> {
        let (routes, index) = self.routes();
        routes.into_iter().nth(index)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedBounds {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SavedMode {
    #[default]
    Windowed,
    Maximized,
    Fullscreen,
}

/// One window: where it was (the bounds to restore to, even when maximized) and its tabs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedWindow {
    pub bounds: SavedBounds,
    pub mode: SavedMode,
    /// The display's UUID, when the platform reports one.
    pub display: Option<String>,
    pub active: usize,
    pub tabs: Vec<SavedTab>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
    pub last: Option<SavedTarget>,
    pub recents: Vec<SavedTarget>,
    pub clusters: BTreeMap<String, ClusterPrefs>,
    pub theme: ThemePref,
    /// The windows open when the app last quit, front to back as they were registered.
    pub windows: Vec<SavedWindow>,
}

impl AppState {
    pub fn cluster_key(provider: &str, cluster: &str) -> String {
        format!("{provider}/{cluster}")
    }

    pub fn prefs(&self, key: &str) -> ClusterPrefs {
        self.clusters.get(key).cloned().unwrap_or_default()
    }

    pub fn prefs_mut(&mut self, key: &str) -> &mut ClusterPrefs {
        self.clusters.entry(key.to_string()).or_default()
    }

    /// The namespace selection saved for the cluster `key`; `None` = all namespaces. Names that
    /// cannot be namespaces (a hand-edited file) are dropped; an empty list means all.
    pub fn namespaces(&self, key: &str) -> Option<HashSet<Arc<str>>> {
        let saved = self.clusters.get(key)?.namespaces.as_ref()?;
        let names: HashSet<Arc<str>> =
            saved.iter().map(|name| name.trim()).filter(|name| !name.is_empty()).map(Arc::from).collect();
        (!names.is_empty()).then_some(names)
    }

    /// Saves the namespace selection of the cluster `key` (sorted, so the file is stable);
    /// `None` or an empty set = all namespaces. Other clusters keep theirs.
    pub fn set_namespaces(&mut self, key: &str, selection: Option<&HashSet<Arc<str>>>) {
        let saved = selection.filter(|set| !set.is_empty()).map(|set| {
            let mut names: Vec<String> = set.iter().map(|name| name.to_string()).collect();
            names.sort();
            names
        });
        if saved.is_none() && !self.clusters.contains_key(key) {
            return;
        }
        self.prefs_mut(key).namespaces = saved;
    }

    /// Records a successful connection as the last used cluster and the newest recent.
    pub fn remember(&mut self, target: SavedTarget) {
        self.recents.retain(|r| !(r.provider == target.provider && r.cluster == target.cluster));
        self.recents.insert(0, target.clone());
        self.recents.truncate(MAX_RECENTS);
        self.last = Some(target);
    }
}

/// The loaded state plus where to write it back. A GPUI global.
pub struct Persist {
    state: AppState,
    path: Option<Arc<PathBuf>>,
    revision: u64,
    /// Revision of the newest save written (or being written) to `path`.
    written: Arc<Mutex<u64>>,
}

impl Global for Persist {}

/// One save of the state file, to run off the UI thread.
struct WriteJob {
    path: Arc<PathBuf>,
    bytes: Vec<u8>,
    revision: u64,
    written: Arc<Mutex<u64>>,
}

impl WriteJob {
    /// Writes atomically (temp file + rename). Saves are serialised, and one that lost the race
    /// to a newer revision is dropped.
    fn run(self) -> std::io::Result<()> {
        let mut written = self.written.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.revision <= *written {
            return Ok(());
        }
        *written = self.revision;
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, &self.bytes)?;
        std::fs::rename(&tmp, &*self.path)
    }
}

impl Persist {
    /// Reads the state file. A missing file yields the defaults; a damaged one keeps every part
    /// that can still be read (see [`parse_state`]) and is backed up as `state.json.corrupt`.
    pub fn load() -> Self {
        Self::load_from(state_dir().map(|dir| dir.join("state.json")))
    }

    fn load_from(path: Option<PathBuf>) -> Self {
        let state = match path.as_deref().map(std::fs::read) {
            Some(Ok(bytes)) => {
                let (state, lossy) = parse_state(&bytes);
                if lossy && let Some(path) = path.as_deref() {
                    // The next save replaces the file: keep what could not be read in full.
                    let backup = path.with_extension("json.corrupt");
                    match std::fs::copy(path, &backup) {
                        Ok(_) => tracing::warn!(
                            "{} could not be read in full; the original was kept as {}",
                            path.display(),
                            backup.display()
                        ),
                        Err(error) => tracing::warn!(
                            "{} could not be read in full and could not be backed up: {error}",
                            path.display()
                        ),
                    }
                }
                state
            }
            Some(Err(error)) => {
                if error.kind() != std::io::ErrorKind::NotFound
                    && let Some(path) = path.as_deref()
                {
                    tracing::warn!("could not read {}: {error}", path.display());
                }
                AppState::default()
            }
            None => AppState::default(),
        };
        Self { state, path: path.map(Arc::new), revision: 0, written: Arc::default() }
    }

    /// Defaults that are never written to disk (self-test).
    pub fn in_memory() -> Self {
        Self::load_from(None)
    }

    pub fn get(cx: &App) -> &AppState {
        &cx.global::<Persist>().state
    }

    /// Mutates the state and writes it out in the background.
    pub fn update<R>(cx: &mut App, f: impl FnOnce(&mut AppState) -> R) -> R {
        let (result, job) = cx.update_global::<Persist, _>(|persist, _| persist.mutate(f));
        if let Some(job) = job {
            cx.background_executor()
                .spawn(async move {
                    let path = job.path.clone();
                    if let Err(error) = job.run() {
                        tracing::warn!("could not save {}: {error}", path.display());
                    }
                })
                .detach();
        }
        result
    }

    /// Writes the current state now, on this thread: what quitting does, since a save handed to
    /// the background executor may never run once the app is on its way out.
    pub fn flush(cx: &mut App) {
        let job = cx.update_global::<Persist, _>(|persist, _| persist.mutate(|_| ()).1);
        if let Some(job) = job {
            let path = job.path.clone();
            if let Err(error) = job.run() {
                tracing::warn!("could not save {}: {error}", path.display());
            }
        }
    }

    fn mutate<R>(&mut self, f: impl FnOnce(&mut AppState) -> R) -> (R, Option<WriteJob>) {
        let result = f(&mut self.state);
        self.revision += 1;
        let job = self.path.clone().zip(serde_json::to_vec_pretty(&self.state).ok()).map(|(path, bytes)| WriteJob {
            path,
            bytes,
            revision: self.revision,
            written: self.written.clone(),
        });
        (result, job)
    }
}

/// Reads a state file leniently: every top-level field, every recent and every cluster's
/// preferences is decoded on its own, so one value this build does not understand (a theme from
/// a newer build, a hand-edited typo) costs only that value. The flag reports whether anything
/// was dropped.
fn parse_state(bytes: &[u8]) -> (AppState, bool) {
    use serde_json::Value;

    /// Decodes `value`, or notes the loss and falls back to the default.
    fn take<T: serde::de::DeserializeOwned + Default>(value: Option<Value>, lossy: &mut bool) -> T {
        match value {
            None => T::default(),
            Some(value) => serde_json::from_value(value).unwrap_or_else(|_| {
                *lossy = true;
                T::default()
            }),
        }
    }

    let Ok(Value::Object(mut root)) = serde_json::from_slice::<Value>(bytes) else {
        return (AppState::default(), true);
    };
    let mut lossy = false;
    let mut state = AppState {
        last: take(root.remove("last"), &mut lossy),
        theme: take(root.remove("theme"), &mut lossy),
        ..AppState::default()
    };
    match root.remove("recents") {
        None => {}
        Some(Value::Array(items)) => {
            for item in items {
                match serde_json::from_value::<SavedTarget>(item) {
                    Ok(target) => state.recents.push(target),
                    Err(_) => lossy = true,
                }
            }
            state.recents.truncate(MAX_RECENTS);
        }
        Some(_) => lossy = true,
    }
    match root.remove("clusters") {
        None => {}
        Some(Value::Object(clusters)) => {
            for (key, prefs) in clusters {
                let Value::Object(mut prefs) = prefs else {
                    lossy = true;
                    continue;
                };
                let prefs = ClusterPrefs {
                    favourites: take(prefs.remove("favourites"), &mut lossy),
                    namespaces: take(prefs.remove("namespaces"), &mut lossy),
                    collapsed: take(prefs.remove("collapsed"), &mut lossy),
                    alias: take(prefs.remove("alias"), &mut lossy),
                    color: take(prefs.remove("color"), &mut lossy),
                    caution: take(prefs.remove("caution"), &mut lossy),
                };
                state.clusters.insert(key, prefs);
            }
        }
        Some(_) => lossy = true,
    }
    match root.remove("windows") {
        None => {}
        Some(Value::Array(windows)) => {
            for window in windows.into_iter().take(MAX_WINDOWS) {
                match parse_window(window, &mut lossy) {
                    Some(window) => state.windows.push(window),
                    None => lossy = true,
                }
            }
        }
        Some(_) => lossy = true,
    }
    (state, lossy)
}

/// Takes the field `name` out of a JSON object and decodes it; `None` when absent or unreadable.
fn take_field<T: serde::de::DeserializeOwned>(
    object: &mut serde_json::Map<String, serde_json::Value>,
    name: &str,
) -> Option<T> {
    object.remove(name).and_then(|value| serde_json::from_value(value).ok())
}

/// Decodes one saved window, each tab on its own. `None` when not one tab could be read.
fn parse_window(value: serde_json::Value, lossy: &mut bool) -> Option<SavedWindow> {
    use serde_json::Value;
    let Value::Object(mut window) = value else { return None };
    let Some(Value::Array(tabs)) = window.remove("tabs") else { return None };
    let tabs: Vec<SavedTab> = tabs.into_iter().take(MAX_TABS).filter_map(|tab| parse_tab(tab, lossy)).collect();
    if tabs.is_empty() {
        return None;
    }
    let bounds: SavedBounds = take_field(&mut window, "bounds").unwrap_or_else(|| {
        *lossy = true;
        SavedBounds::default()
    });
    let active = take_field::<usize>(&mut window, "active").unwrap_or_default().min(tabs.len() - 1);
    Some(SavedWindow {
        bounds,
        mode: take_field(&mut window, "mode").unwrap_or_default(),
        display: take_field::<Option<String>>(&mut window, "display").flatten(),
        active,
        tabs,
    })
}

/// Decodes one saved tab, each history entry on its own: an entry this build cannot read costs
/// only that entry (the index follows), a tab of the wrong shape costs only that tab.
fn parse_tab(value: serde_json::Value, lossy: &mut bool) -> Option<SavedTab> {
    use serde_json::Value;
    let Value::Object(mut tab) = value else {
        *lossy = true;
        return None;
    };
    let target = match tab.remove("target") {
        None | Some(Value::Null) => None,
        Some(value) => match serde_json::from_value::<SavedTarget>(value) {
            Ok(target) => Some(target),
            // A tab that no longer knows its cluster is of no use.
            Err(_) => {
                *lossy = true;
                return None;
            }
        },
    };
    let saved_index = tab.remove("index").and_then(|value| value.as_u64()).unwrap_or_default() as usize;
    let (mut history, mut index) = (Vec::new(), 0);
    if let Some(Value::Array(entries)) = tab.remove("history") {
        for (at, entry) in entries.into_iter().enumerate() {
            match serde_json::from_value::<SavedRoute>(entry) {
                Ok(route) if route.to_route().is_some() => {
                    if at <= saved_index {
                        index = history.len();
                    }
                    history.push(route);
                }
                _ => *lossy = true,
            }
        }
    }
    if history.len() > MAX_HISTORY {
        let start = (index + 1).saturating_sub(MAX_HISTORY).min(history.len() - MAX_HISTORY);
        history.drain(..start);
        history.truncate(MAX_HISTORY);
        index -= start;
    }
    Some(SavedTab {
        target,
        history,
        index,
        views: take_field(&mut tab, "views").unwrap_or_default(),
        sidebar_collapsed: take_field(&mut tab, "sidebar_collapsed").unwrap_or_default(),
        sidebar_width: take_field::<Option<f32>>(&mut tab, "sidebar_width").flatten().filter(|width| width.is_finite()),
    })
}

/// Where the app keeps its files (`KUBOID_STATE_DIR` overrides the platform's place).
pub(crate) fn state_dir() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = var("KUBOID_STATE_DIR") {
        return Some(dir);
    }
    if cfg!(target_os = "macos") {
        var("HOME").map(|home| home.join("Library/Application Support/Kuboid"))
    } else if cfg!(target_os = "windows") {
        var("APPDATA").map(|dir| dir.join("Kuboid"))
    } else {
        var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|home| home.join(".config"))).map(|dir| dir.join("kuboid"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(provider: &str, cluster: &str) -> SavedTarget {
        SavedTarget {
            provider: provider.into(),
            cluster: cluster.into(),
            title: cluster.to_uppercase(),
            choices: vec![],
        }
    }

    /// A fresh directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("kuboid-persist-{name}-{}", std::process::id()));
            std::fs::remove_dir_all(&dir).ok();
            Self(dir)
        }

        fn state_file(&self) -> PathBuf {
            self.0.join("nested").join("state.json")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn state_round_trips_through_the_file() {
        let dir = TempDir::new("round-trip");
        let mut persist = Persist::load_from(Some(dir.state_file()));
        assert!(persist.state.last.is_none() && persist.state.recents.is_empty(), "a missing file yields defaults");

        let ((), job) = persist.mutate(|state| {
            state.remember(target("kubeconfig", "prod"));
            state.theme = ThemePref::Dark;
            let prefs = state.prefs_mut("kubeconfig/prod");
            prefs.namespaces = Some(vec!["default".into(), "payments".into()]);
            prefs.favourites = Some(vec!["v1/pods".into()]);
            prefs.collapsed = vec!["Core".into()];
            prefs.alias = Some("pe".into());
            prefs.color = Some("teal".into());
            prefs.caution = true;
        });
        // The directory does not exist yet: saving creates it.
        assert!(job.is_some_and(|job| job.run().is_ok()));

        let loaded = Persist::load_from(Some(dir.state_file())).state;
        assert_eq!(loaded.last, Some(target("kubeconfig", "prod")));
        assert_eq!(loaded.recents, [target("kubeconfig", "prod")]);
        assert_eq!(loaded.theme, ThemePref::Dark);
        let prefs = loaded.prefs("kubeconfig/prod");
        assert_eq!(prefs.namespaces.as_deref(), Some(&["default".to_string(), "payments".to_string()][..]));
        assert_eq!(prefs.favourites.as_deref(), Some(&["v1/pods".to_string()][..]));
        assert_eq!(prefs.collapsed, ["Core"]);
        assert_eq!((prefs.alias.as_deref(), prefs.color.as_deref(), prefs.caution), (Some("pe"), Some("teal"), true));
        assert!(loaded.prefs("kubeconfig/other").favourites.is_none(), "unknown clusters get default prefs");
        let other = loaded.prefs("kubeconfig/other");
        assert_eq!((other.alias, other.color, other.caution), (None, None, false), "no identity set by default");

        let leftovers: Vec<_> = std::fs::read_dir(dir.state_file().parent().unwrap_or(&dir.0))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(leftovers, ["state.json"], "no temp file is left behind");
    }

    /// A cluster's identity settings are read one by one, like its other preferences: a value
    /// this build cannot read costs only itself.
    #[test]
    fn a_cluster_identity_that_cannot_be_read_costs_only_that_value() {
        let file = br#"{"clusters": {
            "kitt/prod": {"alias": "pe", "color": 7, "caution": true, "namespaces": ["default"]},
            "kitt/dev": {"alias": ["x"], "color": "pink", "caution": "yes"}
        }}"#;
        let (state, lossy) = parse_state(file);
        assert!(lossy, "the values that could not be read are reported");
        let prod = state.prefs("kitt/prod");
        assert_eq!((prod.alias.as_deref(), prod.color, prod.caution), (Some("pe"), None, true));
        assert_eq!(prod.namespaces.as_deref(), Some(&["default".to_string()][..]));
        let dev = state.prefs("kitt/dev");
        assert_eq!((dev.alias, dev.color.as_deref(), dev.caution), (None, Some("pink"), false));
        // A state file written before clusters had an identity reads without loss.
        let (old, lossy) = parse_state(br#"{"clusters": {"kitt/prod": {"collapsed": ["Core"]}}}"#);
        assert!(!lossy);
        assert_eq!((old.prefs("kitt/prod").alias, old.prefs("kitt/prod").caution), (None, false));
    }

    fn set(names: &[&str]) -> HashSet<Arc<str>> {
        names.iter().map(|name| Arc::from(*name)).collect()
    }

    /// The namespace selection is global within a cluster and remembered per cluster
    /// (provider + cluster id) across restarts.
    #[test]
    fn the_namespace_selection_is_saved_per_cluster_and_survives_a_restart() {
        let dir = TempDir::new("namespaces");
        let prod = AppState::cluster_key("kubeconfig", "prod");
        let demo = AppState::cluster_key("demo", "prod");
        let mut persist = Persist::load_from(Some(dir.state_file()));
        assert_eq!(persist.state.namespaces(&prod), None, "nothing saved: all namespaces");

        let ((), job) = persist.mutate(|state| {
            state.set_namespaces(&prod, Some(&set(&["payments", "default"])));
            state.set_namespaces(&demo, Some(&set(&["team-a"])));
        });
        assert!(job.is_some_and(|job| job.run().is_ok()));

        // A restart: the file is all there is.
        let mut restarted = Persist::load_from(Some(dir.state_file()));
        assert_eq!(restarted.state.namespaces(&prod), Some(set(&["default", "payments"])));
        assert_eq!(restarted.state.namespaces(&demo), Some(set(&["team-a"])), "same id, other provider");
        assert_eq!(restarted.state.prefs(&prod).namespaces, Some(vec!["default".to_string(), "payments".to_string()]));
        assert_eq!(restarted.state.namespaces("kubeconfig/dev"), None);

        // Clearing one cluster's selection leaves the other's alone, and survives a restart too.
        let ((), job) = restarted.mutate(|state| state.set_namespaces(&prod, None));
        assert!(job.is_some_and(|job| job.run().is_ok()));
        let state = Persist::load_from(Some(dir.state_file())).state;
        assert_eq!(state.namespaces(&prod), None);
        assert_eq!(state.namespaces(&demo), Some(set(&["team-a"])));
    }

    #[test]
    fn an_empty_or_blank_saved_selection_means_all_namespaces() {
        let mut state = AppState::default();
        state.set_namespaces("a/b", Some(&HashSet::new()));
        assert!(state.clusters.is_empty(), "clearing a cluster that has no entry creates none");
        state.set_namespaces("a/b", Some(&set(&["x"])));
        state.set_namespaces("a/b", Some(&HashSet::new()));
        assert_eq!(state.prefs("a/b").namespaces, None);
        state.prefs_mut("a/b").namespaces = Some(vec![]);
        assert_eq!(state.namespaces("a/b"), None);
        state.prefs_mut("a/b").namespaces = Some(vec!["  ".into(), " team-a ".into()]);
        assert_eq!(state.namespaces("a/b"), Some(set(&["team-a"])));
    }

    #[test]
    fn a_save_that_lost_the_race_is_dropped() {
        let dir = TempDir::new("race");
        let mut persist = Persist::load_from(Some(dir.state_file()));
        let ((), older) = persist.mutate(|state| state.theme = ThemePref::Light);
        let ((), newer) = persist.mutate(|state| state.theme = ThemePref::Dark);
        // The background executor may run the saves out of order.
        assert!(newer.is_some_and(|job| job.run().is_ok()));
        assert!(older.is_some_and(|job| job.run().is_ok()));
        assert_eq!(Persist::load_from(Some(dir.state_file())).state.theme, ThemePref::Dark);
    }

    #[test]
    fn corrupt_or_foreign_files_fall_back_gracefully() {
        let dir = TempDir::new("corrupt");
        let path = dir.state_file();
        std::fs::create_dir_all(path.parent().unwrap_or(&dir.0)).ok();

        std::fs::write(&path, b"{ not json").ok();
        let persist = Persist::load_from(Some(path.clone()));
        assert!(persist.state.last.is_none() && persist.state.clusters.is_empty());
        assert_eq!(persist.state.theme, ThemePref::System);

        // Fields from other versions are ignored, missing ones defaulted.
        let foreign = br#"{"theme":"light","future":{"x":1},"last":{"provider":"demo","cluster":"demo-small"},
            "clusters":{"demo/demo-small":{"namespaces":["a"],"unknown":true}}}"#;
        std::fs::write(&path, foreign).ok();
        let state = Persist::load_from(Some(path)).state;
        assert_eq!(state.theme, ThemePref::Light);
        let last = state.last.clone().map(|last| (last.cluster, last.title, last.choices.len()));
        assert_eq!(last, Some(("demo-small".into(), String::new(), 0)));
        assert_eq!(state.prefs("demo/demo-small").namespaces, Some(vec!["a".to_string()]));
    }

    #[test]
    fn one_bad_value_costs_only_that_value_and_the_file_is_backed_up() {
        let dir = TempDir::new("lenient");
        let path = dir.state_file();
        std::fs::create_dir_all(path.parent().unwrap_or(&dir.0)).ok();
        // A theme from a newer build, a mistyped namespace list, a recent without a cluster and
        // a cluster entry of the wrong shape, among values that are fine.
        let damaged = br#"{"theme":"auto",
            "last":{"provider":"kubeconfig","cluster":"prod"},
            "recents":[{"provider":"kubeconfig","cluster":"prod"},{"provider":"kubeconfig"},
                       {"provider":"demo","cluster":"demo-small","choices":[["a","b"]]}],
            "clusters":{"kubeconfig/prod":{"favourites":["v1/pods"],"namespaces":"default","collapsed":["Core"]},
                        "demo/demo-small":7,
                        "kubeconfig/dev":{"namespaces":["a"]}}}"#;
        std::fs::write(&path, damaged).ok();

        let mut persist = Persist::load_from(Some(path.clone()));
        let state = &persist.state;
        assert_eq!(state.theme, ThemePref::System, "the unknown theme falls back");
        assert_eq!(state.last.as_ref().map(|last| &*last.cluster), Some("prod"));
        let recents: Vec<&str> = state.recents.iter().map(|recent| &*recent.cluster).collect();
        assert_eq!(recents, ["prod", "demo-small"], "the readable recents survive");
        assert_eq!(state.recents[1].choices, [("a".to_string(), "b".to_string())]);
        let prod = state.prefs("kubeconfig/prod");
        assert_eq!(prod.favourites, Some(vec!["v1/pods".to_string()]));
        assert_eq!(prod.namespaces, None, "only the mistyped field is dropped");
        assert_eq!(prod.collapsed, ["Core"]);
        assert_eq!(state.prefs("kubeconfig/dev").namespaces, Some(vec!["a".to_string()]));

        // The original is kept next to the state file before any save can replace it.
        let backup = path.with_extension("json.corrupt");
        assert_eq!(std::fs::read(&backup).ok().as_deref(), Some(&damaged[..]));
        let ((), job) = persist.mutate(|state| state.theme = ThemePref::Dark);
        assert!(job.is_some_and(|job| job.run().is_ok()));
        assert_eq!(std::fs::read(&backup).ok().as_deref(), Some(&damaged[..]));
        let reloaded = Persist::load_from(Some(path)).state;
        assert_eq!(reloaded.prefs("kubeconfig/prod").favourites, Some(vec!["v1/pods".to_string()]));
    }

    #[test]
    fn readable_files_are_not_reported_as_damaged() {
        let fine = br#"{"theme":"light","future":{"x":1},"clusters":{"a/b":{"unknown":true}}}"#;
        let (state, lossy) = parse_state(fine);
        assert!(!lossy, "unknown fields are not damage");
        assert_eq!(state.theme, ThemePref::Light);
        assert!(parse_state(b"{ not json").1 && parse_state(b"[]").1);
    }

    fn pods() -> SavedRoute {
        SavedRoute::Table { group: String::new(), version: "v1".into(), plural: "pods".into() }
    }

    fn saved_tab() -> SavedTab {
        SavedTab {
            target: Some(target("kubeconfig", "prod")),
            history: vec![
                SavedRoute::Overview,
                pods(),
                SavedRoute::Object {
                    group: "apps".into(),
                    version: "v1".into(),
                    plural: "deployments".into(),
                    namespace: Some("payments".into()),
                    name: "api".into(),
                    tab: "yaml".into(),
                },
            ],
            index: 2,
            views: BTreeMap::from([(
                "v1/pods".to_string(),
                SavedTableView { search: "api".into(), search_cells: true },
            )]),
            sidebar_collapsed: true,
            sidebar_width: Some(312.),
        }
    }

    #[test]
    fn routes_convert_to_their_saved_form_and_back() {
        let object = Route::Object {
            r: ObjectRef {
                ty: TypeKey::new("apps", "v1", "deployments"),
                namespace: Some("payments".into()),
                name: "api".into(),
            },
            tab: ObjectTab::Yaml,
        };
        let node = Route::Object {
            r: ObjectRef { ty: TypeKey::new("", "v1", "nodes"), namespace: None, name: "n1".into() },
            tab: ObjectTab::Events,
        };
        for route in [Route::Overview, Route::Table(TypeKey::new("", "v1", "pods")), object, node] {
            assert_eq!(SavedRoute::of(&route).to_route().as_ref(), Some(&route), "{route:?}");
        }
        // An unknown tab falls back to the first; a route that names nothing is dropped.
        let odd = SavedRoute::Object {
            group: String::new(),
            version: "v1".into(),
            plural: "pods".into(),
            namespace: Some(String::new()),
            name: "a".into(),
            tab: "no-such-tab".into(),
        };
        assert!(matches!(odd.to_route(), Some(Route::Object { r, tab: ObjectTab::Overview }) if r.namespace.is_none()));
        let nameless = SavedRoute::Table { group: "apps".into(), version: String::new(), plural: "x".into() };
        assert_eq!(nameless.to_route(), None);
        assert_eq!(
            serde_json::to_string(&pods()).ok().as_deref(),
            Some(r#"{"kind":"table","group":"","version":"v1","plural":"pods"}"#)
        );
    }

    #[test]
    fn windows_and_tabs_round_trip_through_the_file() {
        let dir = TempDir::new("windows");
        let mut persist = Persist::load_from(Some(dir.state_file()));
        let window = SavedWindow {
            bounds: SavedBounds { x: 40., y: 60., width: 1400., height: 750. },
            mode: SavedMode::Maximized,
            display: Some("37D8832A-2D66-02CA-B9F7-8F30A301B230".into()),
            active: 1,
            tabs: vec![SavedTab::default(), saved_tab()],
        };
        let second = SavedWindow { tabs: vec![saved_tab()], ..SavedWindow::default() };
        let ((), job) = persist.mutate(|state| state.windows = vec![window.clone(), second.clone()]);
        assert!(job.is_some_and(|job| job.run().is_ok()));

        let loaded = Persist::load_from(Some(dir.state_file())).state;
        assert_eq!(loaded.windows, [window, second], "order, active tab, bounds and every tab survive");
        let tab = &loaded.windows[0].tabs[1];
        let (routes, index) = tab.routes();
        assert_eq!((routes.len(), index), (3, 2));
        assert!(matches!(tab.current(), Some(Route::Object { tab: ObjectTab::Yaml, .. })));
        assert_eq!(loaded.windows[0].tabs[0].current(), None, "a picker tab has no route");
        assert!(!dir.state_file().with_extension("json.corrupt").exists(), "nothing was lost");
    }

    #[test]
    fn damaged_windows_cost_only_what_cannot_be_read() {
        let damaged = br#"{"windows":[
            {"bounds":{"x":1,"y":2,"width":900,"height":600},"mode":"sideways","active":7,"tabs":[
                {"target":{"provider":"kubeconfig","cluster":"prod"},"index":2,"history":[
                    {"kind":"overview"},{"kind":"terminal","pod":"x"},{"kind":"table","version":"v1","plural":"pods"},
                    {"kind":"table","version":"","plural":"pods"}],
                 "views":{"v1/pods":{"search":"api"}},"sidebar_width":"wide"},
                {"target":{"provider":"kubeconfig"}},
                "not a tab",
                {"history":[{"kind":"overview"}]}]},
            {"bounds":{"x":0,"y":0,"width":800,"height":600},"tabs":[{"target":7}]},
            {"tabs":"none"},
            42,
            {"tabs":[{}]}]}"#;
        let (state, lossy) = parse_state(damaged);
        assert!(lossy);
        assert_eq!(state.windows.len(), 2, "windows without a readable tab are dropped");
        let window = &state.windows[0];
        assert_eq!(window.bounds, SavedBounds { x: 1., y: 2., width: 900., height: 600. });
        assert_eq!(window.mode, SavedMode::Windowed, "an unknown mode falls back");
        assert_eq!((window.tabs.len(), window.active), (2, 1), "the active index is clamped to the tabs left");
        let tab = &window.tabs[0];
        assert_eq!(tab.history, [SavedRoute::Overview, pods()], "unreadable entries are dropped");
        assert_eq!(tab.index, 1, "the index follows the entry it pointed at");
        assert_eq!(tab.views.get("v1/pods").map(|view| &*view.search), Some("api"));
        assert_eq!(tab.sidebar_width, None);
        assert_eq!(window.tabs[1].target, None, "a tab without a target is a cluster picker");
        // A window whose bounds are missing still comes back (centred by the caller).
        assert_eq!(state.windows[1].bounds, SavedBounds::default());
        assert_eq!(state.windows[1].tabs, [SavedTab::default()]);

        // Not an array at all: no windows, the rest of the file is kept.
        let (state, lossy) = parse_state(br#"{"theme":"dark","windows":{"a":1}}"#);
        assert!(lossy && state.windows.is_empty());
        assert_eq!(state.theme, ThemePref::Dark);
        // A file from before tabs existed is not damaged.
        let (state, lossy) = parse_state(br#"{"theme":"dark"}"#);
        assert!(!lossy && state.windows.is_empty());
    }

    #[test]
    fn a_long_saved_history_is_capped_around_the_current_entry() {
        let entries: Vec<String> =
            (0..MAX_HISTORY + 30).map(|n| format!(r#"{{"kind":"table","version":"v1","plural":"t{n}"}}"#)).collect();
        let json = format!(
            r#"{{"windows":[{{"tabs":[{{"index":{},"history":[{}]}}]}}]}}"#,
            MAX_HISTORY + 10,
            entries.join(",")
        );
        let (state, _) = parse_state(json.as_bytes());
        let tab = &state.windows[0].tabs[0];
        assert_eq!(tab.history.len(), MAX_HISTORY);
        assert!(
            matches!(&tab.history[tab.index], SavedRoute::Table { plural, .. } if *plural == format!("t{}", MAX_HISTORY + 10))
        );
    }

    #[test]
    fn flushing_writes_on_the_calling_thread() {
        let dir = TempDir::new("flush");
        let mut persist = Persist::load_from(Some(dir.state_file()));
        // A save that never ran (the app quit first) followed by what `flush` does.
        let ((), lost) = persist
            .mutate(|state| state.windows = vec![SavedWindow { tabs: vec![saved_tab()], ..SavedWindow::default() }]);
        drop(lost);
        let ((), job) = persist.mutate(|_| ());
        assert!(job.is_some_and(|job| job.run().is_ok()));
        assert_eq!(Persist::load_from(Some(dir.state_file())).state.windows.len(), 1);
    }

    #[test]
    fn in_memory_state_is_never_written() {
        let mut persist = Persist::in_memory();
        let (theme, job) = persist.mutate(|state| {
            state.theme = state.theme.next();
            state.theme
        });
        assert_eq!(theme, ThemePref::Light);
        assert!(job.is_none());
        assert_eq!(persist.state.theme, ThemePref::Light);
    }

    #[test]
    fn recents_are_deduplicated_newest_first_and_capped() {
        let mut state = AppState::default();
        for n in 0..MAX_RECENTS + 3 {
            state.remember(target("kubeconfig", &format!("c{n}")));
        }
        assert_eq!(state.recents.len(), MAX_RECENTS);
        assert_eq!(state.recents[0].cluster, format!("c{}", MAX_RECENTS + 2));

        state.remember(target("kubeconfig", "c5"));
        assert_eq!(state.recents[0].cluster, "c5");
        assert_eq!(state.recents.iter().filter(|recent| recent.cluster == "c5").count(), 1);
        assert_eq!(state.last.as_ref().map(|last| &*last.cluster), Some("c5"));

        // The same cluster id under another provider is a different cluster.
        state.remember(target("demo", "c5"));
        assert_eq!(state.recents.iter().filter(|recent| recent.cluster == "c5").count(), 2);
        assert_eq!(AppState::cluster_key("demo", "c5"), "demo/c5");
    }
}
