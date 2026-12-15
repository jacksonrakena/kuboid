//! On-disk record of the kubeconfigs this process has been issued and not yet seen cleaned.
//!
//! The in-memory set dies with the process, so a crash, a `SIGKILL` or a quit that runs out of
//! time would leave disposable kubeconfigs in KITT's agent directory with nothing remembering
//! them. Each Kuboid process therefore mirrors its set into `<dir>/<pid>.list` (one absolute
//! path per line), and the next process to start adopts the lists of processes that no longer
//! run and cleans those paths.
//!
//! Only paths are stored; a kubeconfig is never opened or copied here.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const EXTENSION: &str = "list";
/// Directory name under the application state directory.
const DIR_NAME: &str = "kitt-kubeconfigs";

#[derive(Clone, Debug)]
pub(crate) struct Journal {
    dir: PathBuf,
    pid: u32,
}

/// What earlier processes left behind.
#[derive(Debug, Default)]
pub(crate) struct Leftovers {
    /// Journal files of dead processes; delete them once `paths` are recorded elsewhere.
    pub(crate) files: Vec<PathBuf>,
    pub(crate) paths: BTreeSet<PathBuf>,
}

impl Journal {
    pub(crate) fn new(dir: impl Into<PathBuf>) -> Self {
        Self::for_process(dir, std::process::id())
    }

    pub(crate) fn for_process(dir: impl Into<PathBuf>, pid: u32) -> Self {
        Self { dir: dir.into(), pid }
    }

    /// `<application state dir>/kitt-kubeconfigs`, next to the app's `state.json`
    /// (`KUBOID_STATE_DIR` overrides the location, as it does for the app).
    pub(crate) fn default_dir() -> Option<PathBuf> {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
        let state = if let Some(dir) = var("KUBOID_STATE_DIR") {
            Some(dir)
        } else if cfg!(target_os = "macos") {
            var("HOME").map(|home| home.join("Library/Application Support/Kuboid"))
        } else if cfg!(target_os = "windows") {
            var("APPDATA").map(|dir| dir.join("Kuboid"))
        } else {
            var("XDG_CONFIG_HOME")
                .or_else(|| var("HOME").map(|home| home.join(".config")))
                .map(|dir| dir.join("kuboid"))
        };
        state.map(|dir| dir.join(DIR_NAME))
    }

    fn own_file(&self) -> PathBuf {
        self.dir.join(format!("{}.{EXTENSION}", self.pid))
    }

    /// Replaces this process's list with `paths` (atomically); an empty set removes the file.
    pub(crate) fn store(&self, paths: &BTreeSet<PathBuf>) -> io::Result<()> {
        let file = self.own_file();
        if paths.is_empty() {
            return match fs::remove_file(&file) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        let mut text = String::new();
        for path in paths {
            // Unrepresentable paths cannot be passed to the CLI either; see `cli::path_arg`.
            if let Some(line) = path.to_str().filter(|line| !line.contains('\n')) {
                text.push_str(line);
                text.push('\n');
            }
        }
        fs::create_dir_all(&self.dir)?;
        let temporary = self.dir.join(format!(".{}.tmp", self.pid));
        fs::write(&temporary, text)?;
        fs::rename(&temporary, &file)
    }

    /// The lists of processes that are no longer running, plus a stale list under this
    /// process's own pid (a previous process that happened to have the same pid). Must be
    /// called before the first [`Journal::store`]. Lists of live processes are left alone:
    /// their kubeconfigs are in use.
    pub(crate) fn leftovers(&self) -> Leftovers {
        let mut found = Leftovers::default();
        let Ok(entries) = fs::read_dir(&self.dir) else { return found };
        for entry in entries.flatten() {
            let file = entry.path();
            let Some(pid) = journal_pid(&file) else { continue };
            if pid != self.pid && process_is_running(pid) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&file) else { continue };
            found.paths.extend(text.lines().map(PathBuf::from).filter(|path| path.is_absolute()));
            if pid != self.pid {
                found.files.push(file);
            }
        }
        found
    }

    /// Deletes journal files returned by [`Journal::leftovers`].
    pub(crate) fn discard(files: &[PathBuf]) {
        for file in files {
            if let Err(error) = fs::remove_file(file)
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(file = %file.display(), %error, "could not remove a stale KITT kubeconfig journal");
            }
        }
    }
}

/// The pid in `<pid>.list`.
fn journal_pid(file: &Path) -> Option<u32> {
    if file.extension()? != EXTENSION {
        return None;
    }
    file.file_stem()?.to_str()?.parse().ok()
}

/// Errs on the side of "running": a list is only adopted when its process is certainly gone.
fn process_is_running(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else { return true };
        if pid <= 0 {
            return true;
        }
        // SAFETY: signal 0 only probes for existence; `pid` is positive, so no group is addressed.
        if unsafe { libc::kill(pid, 0) } == 0 {
            return true;
        }
        io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pid that certainly names no running process: a child that has exited and been reaped.
    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("/usr/bin/true").spawn().expect("spawn true");
        let pid = child.id();
        child.wait().expect("reap");
        pid
    }

    fn set(paths: &[&str]) -> BTreeSet<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn a_list_is_written_per_process_and_removed_when_empty() {
        let dir = tempfile::tempdir().expect("temp dir");
        let journal = Journal::for_process(dir.path().join("nested"), 4242);
        journal.store(&set(&["/tmp/kitt-agent-1/a", "/tmp/kitt-agent-1/b"])).expect("store");
        let file = dir.path().join("nested").join("4242.list");
        assert_eq!(fs::read_to_string(&file).expect("read"), "/tmp/kitt-agent-1/a\n/tmp/kitt-agent-1/b\n");

        journal.store(&BTreeSet::new()).expect("store empty");
        assert!(!file.exists());
        journal.store(&BTreeSet::new()).expect("removing twice is fine");
    }

    #[test]
    fn only_lists_of_dead_processes_are_adopted() {
        let dir = tempfile::tempdir().expect("temp dir");
        let dead = Journal::for_process(dir.path(), dead_pid());
        dead.store(&set(&["/tmp/kitt-agent-1/dead"])).expect("store");
        // This test process stands in for "another Kuboid that is still running".
        let running = Journal::for_process(dir.path(), std::process::id());
        running.store(&set(&["/tmp/kitt-agent-1/in-use"])).expect("store");
        fs::write(dir.path().join("notes.txt"), "/tmp/kitt-agent-1/unrelated\n").expect("write");
        fs::write(dir.path().join("x.list"), "/tmp/kitt-agent-1/unrelated\n").expect("write");

        let starting = Journal::for_process(dir.path(), dead_pid());
        let leftovers = starting.leftovers();
        assert_eq!(leftovers.paths, set(&["/tmp/kitt-agent-1/dead"]));
        assert_eq!(leftovers.files, [dead.own_file()]);

        Journal::discard(&leftovers.files);
        assert!(!dead.own_file().exists());
        assert!(running.own_file().exists(), "a running process's list is never touched");
        assert!(starting.leftovers().paths.is_empty());
    }

    #[test]
    fn a_stale_list_under_the_own_pid_is_adopted_but_not_deleted() {
        let dir = tempfile::tempdir().expect("temp dir");
        let journal = Journal::for_process(dir.path(), 4242);
        fs::write(journal.own_file(), "/tmp/kitt-agent-1/old\nrelative/ignored\n").expect("write");
        let leftovers = journal.leftovers();
        assert_eq!(leftovers.paths, set(&["/tmp/kitt-agent-1/old"]));
        assert!(leftovers.files.is_empty());
    }

    #[test]
    fn a_missing_directory_has_no_leftovers() {
        let dir = tempfile::tempdir().expect("temp dir");
        let leftovers = Journal::for_process(dir.path().join("absent"), 1).leftovers();
        assert!(leftovers.paths.is_empty() && leftovers.files.is_empty());
    }
}
