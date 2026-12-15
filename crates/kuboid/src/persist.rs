//! Small JSON state file: last used cluster, recents, per-cluster favourites and namespace
//! selection, appearance. Lives under the platform config dir
//! (`~/Library/Application Support/Kuboid/state.json` on macOS, `$XDG_CONFIG_HOME/kuboid` on
//! Linux); `KUBOID_STATE_DIR` overrides the directory. Never holds credentials.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gpui::{App, BorrowAppContext as _, Global};
use serde::{Deserialize, Serialize};

use crate::theme::ThemePref;

const MAX_RECENTS: usize = 8;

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
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
    pub last: Option<SavedTarget>,
    pub recents: Vec<SavedTarget>,
    pub clusters: BTreeMap<String, ClusterPrefs>,
    pub theme: ThemePref,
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
                };
                state.clusters.insert(key, prefs);
            }
        }
        Some(_) => lossy = true,
    }
    (state, lossy)
}

fn state_dir() -> Option<PathBuf> {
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
        assert!(loaded.prefs("kubeconfig/other").favourites.is_none(), "unknown clusters get default prefs");

        let leftovers: Vec<_> = std::fs::read_dir(dir.state_file().parent().unwrap_or(&dir.0))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(leftovers, ["state.json"], "no temp file is left behind");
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
