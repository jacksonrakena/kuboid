//! The built-in cluster provider: contexts from kubeconfig files.
//!
//! The files are read fresh on every call (on the blocking pool), so edits made while the app
//! is running show up on the next refresh. Nothing from the `users` section ever leaves this
//! module except inside the `kube::Config` handed to the session.
//!
//! This module also hosts the two exec-plugin fixes every provider needs in a GUI app
//! ([`resolve_executable`], [`harden_exec`]): a Finder-launched app has no terminal and a
//! minimal `PATH`, so credential plugins must never prompt and must be found without the
//! user's shell environment.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use kube::config::{ExecConfig, ExecInteractiveMode, KubeConfigOptions, Kubeconfig, KubeconfigError};
use tokio::runtime::Handle;

use crate::provider::{
    ClusterEntry, ClusterProvider, ConnectRequest, Connection, ProviderError, ProviderState, ProviderStatus,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Directories searched after `$PATH`, in order. `~` is the user's home directory.
const WELL_KNOWN_DIRS: [&str; 7] =
    ["/opt/homebrew/bin", "/usr/local/bin", "/opt/atlassian/bin", "~/.local/bin", "~/bin", "/usr/bin", "/bin"];

// ---------------------------------------------------------------------------------------------
// Exec plugin hardening (public: reused by other providers)
// ---------------------------------------------------------------------------------------------

static LOGIN_SHELL_PATH: OnceLock<Vec<PathBuf>> = OnceLock::new();

/// Asks the user's login shell for its `PATH` once and remembers it for [`resolve_executable`]
/// and [`harden_exec`]. Blocks for up to three seconds, so call it once at startup from a
/// background thread. Until (and unless) it is called, only `$PATH` and the well-known
/// directories are searched; nothing in this module spawns a shell on its own.
pub fn prime_login_shell_path() {
    LOGIN_SHELL_PATH.get_or_init(read_login_shell_path);
}

const PATH_MARKER: &str = "__KUBOID_PATH__";

fn read_login_shell_path() -> Vec<PathBuf> {
    let Some(shell) = std::env::var_os("SHELL").map(PathBuf::from).filter(|s| s.is_absolute() && s.is_file()) else {
        return Vec::new();
    };
    // fish keeps PATH as a list; everything else is POSIX enough for "$PATH".
    let path_expr = if shell.file_name() == Some(OsStr::new("fish")) { "(string join : $PATH)" } else { "\"$PATH\"" };
    let script = format!("printf '%s%s%s' {PATH_MARKER} {path_expr} {PATH_MARKER}");
    // Login but not interactive: an interactive shell without a terminal fights over job control.
    let mut command = std::process::Command::new(&shell);
    command.args(["-l", "-c", &script]);
    let output = marked_output(command, LOGIN_SHELL_TIMEOUT);
    parse_marked_path(&String::from_utf8_lossy(&output))
}

const LOGIN_SHELL_TIMEOUT: Duration = Duration::from_secs(3);
/// Most profile chatter read while looking for the markers.
const MARKED_OUTPUT_LIMIT: usize = 1024 * 1024;

/// Runs `command` and returns what it printed up to and including the second [`PATH_MARKER`],
/// or nothing when that does not arrive within `timeout`.
///
/// The wait is on the *output*, never on the pipe closing or on the process: a login profile
/// that leaves a background process behind (`some-agent &`) hands it our stdout pipe, which
/// then stays open long after the shell has exited. Reading until end-of-file would block for
/// as long as that process lives.
fn marked_output(mut command: std::process::Command, timeout: Duration) -> Vec<u8> {
    let child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return Vec::new() };
    let Some(mut stdout) = child.stdout.take() else { return Vec::new() };
    let (tx, rx) = std::sync::mpsc::channel();
    // Read on a thread so a chatty profile cannot fill the pipe and stall the shell. The thread
    // stops at the second marker, at end-of-file or at the size limit, whichever comes first;
    // if none ever does (a silent pipe held open by a leftover process) it stays parked in
    // `read` until that process exits, holding nothing but its buffer.
    std::thread::spawn(move || {
        let mut output = Vec::new();
        let mut buffer = [0u8; 4096];
        let (mut markers, mut scanned) = (0, 0);
        while markers < 2 && output.len() < MARKED_OUTPUT_LIMIT {
            match std::io::Read::read(&mut stdout, &mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => output.extend_from_slice(&buffer[..read]),
            }
            markers += count_markers(&output, &mut scanned);
        }
        let _ = tx.send(output);
    });
    let output = rx.recv_timeout(timeout).unwrap_or_default();
    // Either the answer is in or the deadline passed: the shell is of no further use.
    let _ = child.kill();
    let _ = child.wait();
    output
}

/// Counts the [`PATH_MARKER`]s that became complete in `output` since the last call;
/// `scanned` is how far earlier calls have looked.
fn count_markers(output: &[u8], scanned: &mut usize) -> usize {
    let marker = PATH_MARKER.as_bytes();
    let mut count = 0;
    while let Some(at) = output[*scanned..].windows(marker.len()).position(|window| window == marker) {
        count += 1;
        *scanned += at + marker.len();
    }
    // A marker may still be arriving: keep its possible beginning for the next call.
    *scanned = (*scanned).max(output.len().saturating_sub(marker.len() - 1));
    count
}

/// Extracts the `PATH` printed between two markers, ignoring whatever the profile echoed.
fn parse_marked_path(output: &str) -> Vec<PathBuf> {
    let Some((_, rest)) = output.split_once(PATH_MARKER) else { return Vec::new() };
    let Some((path, _)) = rest.split_once(PATH_MARKER) else { return Vec::new() };
    std::env::split_paths(path).filter(|dir| dir.is_absolute()).collect()
}

/// `$PATH`, then the well-known directories, then the login shell's `PATH` (when primed);
/// absolute directories only, first occurrence wins.
fn search_dirs(path_env: Option<&OsStr>, home: Option<&Path>, login: &[PathBuf]) -> Vec<PathBuf> {
    let from_env = path_env.into_iter().flat_map(std::env::split_paths);
    let well_known = WELL_KNOWN_DIRS.iter().filter_map(|dir| match dir.strip_prefix("~/") {
        Some(relative) => home.map(|home| home.join(relative)),
        None => Some(PathBuf::from(dir)),
    });
    let mut seen = HashSet::new();
    from_env
        .chain(well_known)
        .chain(login.iter().cloned())
        .filter(|dir| dir.is_absolute() && seen.insert(dir.clone()))
        .collect()
}

fn default_search_dirs() -> Vec<PathBuf> {
    let login = LOGIN_SHELL_PATH.get().map(Vec::as_slice).unwrap_or_default();
    search_dirs(std::env::var_os("PATH").as_deref(), std::env::home_dir().as_deref(), login)
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn resolve_in(command: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    if command.is_empty() {
        return None;
    }
    let path = Path::new(command);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    // `./plugin`-style commands are relative to a kubeconfig file; kube resolves those itself.
    if command.contains(std::path::MAIN_SEPARATOR) {
        return None;
    }
    dirs.iter().map(|dir| dir.join(command)).find(|candidate| is_executable(candidate))
}

/// Finds the executable a kubeconfig `exec.command` refers to, the way a login shell would,
/// even when this process was started by Finder with a bare-bones `PATH`.
///
/// Absolute paths are returned as they are. Bare names are searched in `$PATH`, then
/// `/opt/homebrew/bin`, `/usr/local/bin`, `/opt/atlassian/bin`, `~/.local/bin`, `~/bin`,
/// `/usr/bin`, `/bin`, then the login shell's `PATH` if [`prime_login_shell_path`] was called.
pub fn resolve_executable(command: &str) -> Option<PathBuf> {
    resolve_in(command, &default_search_dirs())
}

/// Makes every exec credential plugin in `kubeconfig` safe to run from a GUI app:
/// never interactive, command resolved to an absolute path, and a usable `PATH` in the
/// plugin's environment so that tools it spawns itself (`atlas` → its plugins) are found too.
pub fn harden_exec(kubeconfig: &mut Kubeconfig) {
    let dirs = default_search_dirs();
    for named in &mut kubeconfig.auth_infos {
        if let Some(exec) = named.auth_info.as_mut().and_then(|auth| auth.exec.as_mut()) {
            harden_with(exec, &dirs);
        }
    }
}

/// [`harden_exec`] for a single exec configuration.
pub fn harden_exec_config(exec: &mut ExecConfig) {
    harden_with(exec, &default_search_dirs());
}

fn harden_with(exec: &mut ExecConfig, dirs: &[PathBuf]) {
    // Otherwise the plugin inherits our stdin/stderr and may sit waiting for a terminal.
    exec.interactive_mode = Some(ExecInteractiveMode::Never);

    let resolved = exec.command.as_deref().and_then(|command| resolve_in(command, dirs));
    if let Some(command) = resolved.as_deref().and_then(Path::to_str) {
        exec.command = Some(command.to_owned());
    }

    // PATH for the plugin: what the kubeconfig asked for, the plugin's own directory, then ours.
    let env = exec.env.get_or_insert_default();
    let configured: Vec<PathBuf> = env
        .iter()
        .filter(|entry| entry.get("name").is_some_and(|name| name == "PATH"))
        .filter_map(|entry| entry.get("value"))
        .flat_map(std::env::split_paths)
        .collect();
    let plugin_dir = resolved.as_deref().and_then(Path::parent).map(Path::to_path_buf);
    let mut seen = HashSet::new();
    let path: Vec<&str> = configured
        .iter()
        .chain(plugin_dir.iter())
        .chain(dirs)
        .filter(|dir| !dir.as_os_str().is_empty() && seen.insert(dir.as_path()))
        // A directory that cannot be an element of PATH is simply left out.
        .filter_map(|dir| dir.to_str().filter(|dir| !dir.contains(':')))
        .collect();
    env.retain(|entry| entry.get("name").is_none_or(|name| name != "PATH"));
    env.push(HashMap::from([("name".to_owned(), "PATH".to_owned()), ("value".to_owned(), path.join(":"))]));
}

// ---------------------------------------------------------------------------------------------
// Provider
// ---------------------------------------------------------------------------------------------

/// Lists kubeconfig contexts and connects to them.
pub struct KubeconfigProvider {
    rt: Handle,
    source: Source,
}

#[derive(Clone)]
enum Source {
    /// `$KUBECONFIG` (all files merged, first definition wins) or `~/.kube/config`.
    Environment,
    Path(PathBuf),
}

/// The merged kubeconfig plus where it came from.
struct Loaded {
    kubeconfig: Kubeconfig,
    /// Human-readable location(s), with the home directory abbreviated.
    origin: String,
    /// Files that existed and were read.
    files: usize,
}

impl KubeconfigProvider {
    /// Reads `$KUBECONFIG` or `~/.kube/config`. `rt` runs the file IO and config assembly.
    pub fn new(rt: Handle) -> Self {
        Self { rt, source: Source::Environment }
    }

    /// Reads exactly `path`, ignoring `$KUBECONFIG`.
    pub fn with_path(rt: Handle, path: impl Into<PathBuf>) -> Self {
        Self { rt, source: Source::Path(path.into()) }
    }

    /// Loads the kubeconfig on the blocking pool; awaitable from any executor.
    async fn load(&self) -> Result<Loaded, ProviderError> {
        let source = self.source.clone();
        self.rt
            .spawn_blocking(move || load(&source))
            .await
            .map_err(|_| ProviderError::Other("reading the kubeconfig was interrupted".into()))?
    }
}

fn display_path(path: &Path) -> String {
    match std::env::home_dir().and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(relative) => format!("~/{}", relative.display()),
        None => path.display().to_string(),
    }
}

fn load(source: &Source) -> Result<Loaded, ProviderError> {
    let paths: Vec<PathBuf> = match source {
        Source::Path(path) => vec![path.clone()],
        Source::Environment => {
            let from_env: Vec<PathBuf> = std::env::var_os("KUBECONFIG")
                .map(|value| std::env::split_paths(&value).filter(|p| !p.as_os_str().is_empty()).collect())
                .unwrap_or_default();
            if from_env.is_empty() {
                std::env::home_dir().map(|home| vec![home.join(".kube").join("config")]).unwrap_or_default()
            } else {
                from_env
            }
        }
    };
    let origin = paths.iter().map(|p| display_path(p)).collect::<Vec<_>>().join(", ");
    let mut merged = Kubeconfig::default();
    let mut files = 0;
    for path in &paths {
        let kubeconfig = match Kubeconfig::read_from(path) {
            Ok(kubeconfig) => kubeconfig,
            // Like kubectl, files listed in $KUBECONFIG that do not exist are skipped.
            Err(KubeconfigError::ReadConfig(io, _)) if io.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(ProviderError::Other(describe_load_error(path, &error))),
        };
        files += 1;
        merged = merged.merge(kubeconfig).map_err(|error| ProviderError::Other(describe_load_error(path, &error)))?;
    }
    Ok(Loaded { kubeconfig: merged, origin, files })
}

/// Explains a kubeconfig problem without echoing file content: YAML errors come with a
/// snippet of the offending lines, which in a kubeconfig can be a token or a key.
fn describe_load_error(path: &Path, error: &KubeconfigError) -> String {
    let path = display_path(path);
    match error {
        KubeconfigError::Parse(parse) => match parse.location() {
            Some(location) => {
                format!("{path} is not a valid kubeconfig (line {}, column {})", location.line(), location.column())
            }
            None => format!("{path} is not a valid kubeconfig"),
        },
        KubeconfigError::ReadConfig(io, _) => format!("cannot read {path}: {io}"),
        other => format!("{path}: {other}"),
    }
}

fn entries(kubeconfig: &Kubeconfig) -> Vec<ClusterEntry> {
    kubeconfig
        .contexts
        .iter()
        .map(|named| {
            let context = named.context.as_ref();
            let cluster = context.map_or("", |c| c.cluster.as_str());
            let user = context.and_then(|c| c.user.as_deref()).unwrap_or("");
            let namespace = context.and_then(|c| c.namespace.as_deref()).unwrap_or("");
            // The API server's address is worth searching by; it is not secret.
            let server = kubeconfig
                .clusters
                .iter()
                .find(|c| c.name == cluster)
                .and_then(|c| c.cluster.as_ref())
                .and_then(|c| c.server.as_deref())
                .unwrap_or("");
            let current = kubeconfig.current_context.as_deref() == Some(named.name.as_str());
            ClusterEntry {
                id: named.name.as_str().into(),
                title: named.name.as_str().into(),
                subtitle: subtitle(user, cluster).into(),
                group: "".into(),
                tags: if current { vec!["current".into()] } else { Vec::new() },
                search_text: format!("{} {user} {cluster} {namespace} {server}", named.name).to_lowercase().into(),
            }
        })
        .collect()
}

fn subtitle(user: &str, cluster: &str) -> String {
    match (user.is_empty(), cluster.is_empty()) {
        (false, false) => format!("{user}@{cluster}"),
        (true, _) => cluster.to_owned(),
        (false, true) => user.to_owned(),
    }
}

#[async_trait]
impl ClusterProvider for KubeconfigProvider {
    fn id(&self) -> &'static str {
        "kubeconfig"
    }

    fn name(&self) -> &'static str {
        "Kubeconfig"
    }

    fn description(&self) -> &'static str {
        "Contexts from $KUBECONFIG or ~/.kube/config"
    }

    async fn status(&self) -> ProviderStatus {
        let state = match self.load().await {
            Ok(loaded) if loaded.files == 0 => {
                ProviderState::Unavailable { reason: format!("No kubeconfig found at {}", loaded.origin).into() }
            }
            Ok(loaded) => {
                let detail = match loaded.kubeconfig.contexts.len() {
                    0 => format!("No contexts defined in {}", loaded.origin),
                    1 => format!("1 context in {}", loaded.origin),
                    n => format!("{n} contexts in {}", loaded.origin),
                };
                ProviderState::Ready { detail: detail.into() }
            }
            Err(error) => ProviderState::Unavailable { reason: error.to_string().into() },
        };
        ProviderStatus { state, actions: Vec::new() }
    }

    async fn list(&self) -> Result<Vec<ClusterEntry>, ProviderError> {
        Ok(entries(&self.load().await?.kubeconfig))
    }

    async fn connect(&self, entry: &ClusterEntry, _request: &ConnectRequest) -> Result<Connection, ProviderError> {
        let source = self.source.clone();
        let name = entry.id.clone();
        let task = self.rt.spawn(async move {
            // Blocking: file IO, plus PATH probing for exec plugins.
            let prepared = tokio::task::spawn_blocking(move || {
                let mut loaded = load(&source)?;
                harden_exec(&mut loaded.kubeconfig);
                Ok::<_, ProviderError>(loaded.kubeconfig)
            });
            let kubeconfig =
                prepared.await.map_err(|_| ProviderError::Other("reading the kubeconfig was interrupted".into()))??;
            connection_for(kubeconfig, &name).await
        });
        task.await.map_err(|_| ProviderError::Other("connecting was interrupted".into()))?
    }
}

/// Builds the connection for exactly the context `name` (never the current-context).
async fn connection_for(kubeconfig: Kubeconfig, name: &str) -> Result<Connection, ProviderError> {
    let Some(context) = kubeconfig.contexts.iter().find(|c| c.name == name).and_then(|c| c.context.as_ref()) else {
        return Err(ProviderError::Other(format!("context \"{name}\" is no longer in the kubeconfig")));
    };
    let detail = subtitle(context.user.as_deref().unwrap_or(""), &context.cluster);
    let default_namespace = context.namespace.as_deref().filter(|ns| !ns.is_empty()).map(Arc::<str>::from);
    let options = KubeConfigOptions { context: Some(name.to_owned()), cluster: None, user: None };
    let mut config = kube::Config::from_custom_kubeconfig(kubeconfig, &options)
        .await
        .map_err(|error| ProviderError::Other(format!("context \"{name}\": {error}")))?;
    config.connect_timeout = Some(CONNECT_TIMEOUT);
    // Watches stay open for minutes; requests are bounded individually by the engine instead.
    config.read_timeout = None;
    Ok(Connection { config, display_name: name.into(), detail: detail.into(), default_namespace, cleanup: None })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    use super::*;

    const SECRET_TOKEN: &str = "s3cr3t-token-value";

    fn sample(plugin: &str) -> String {
        format!(
            r#"apiVersion: v1
kind: Config
current-context: staging
clusters:
- name: prod-cluster
  cluster:
    server: https://prod.example.com:6443
- name: local
  cluster:
    server: http://127.0.0.1:18080
contexts:
- name: prod
  context:
    cluster: prod-cluster
    user: alice
    namespace: team-a
- name: staging
  context:
    cluster: local
    user: exec-user
- name: dangling
  context:
    cluster: does-not-exist
    user: alice
users:
- name: alice
  user:
    token: {SECRET_TOKEN}
- name: exec-user
  user:
    exec:
      apiVersion: client.authentication.k8s.io/v1
      command: {plugin}
      args: ["get-token"]
      interactiveMode: IfAvailable
      env:
      - name: PATH
        value: /custom/bin
      - name: OTHER
        value: kept
"#
        )
    }

    fn write(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, content).expect("write test file");
        path
    }

    fn make_executable(path: &Path) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod test file");
    }

    #[test]
    fn resolves_executables_in_order() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let (first, second) = (tmp.path().join("first"), tmp.path().join("second"));
        std::fs::create_dir_all(&first).expect("mkdir");
        std::fs::create_dir_all(&second).expect("mkdir");
        make_executable(&write(&second, "plugin", "#!/bin/sh\n"));
        write(&first, "plugin", "not executable");
        make_executable(&write(&first, "other", "#!/bin/sh\n"));
        std::fs::create_dir_all(second.join("directory")).expect("mkdir");
        let dirs = [tmp.path().join("missing"), first.clone(), second.clone()];

        // The non-executable file in `first` is skipped.
        assert_eq!(resolve_in("plugin", &dirs), Some(second.join("plugin")));
        assert_eq!(resolve_in("other", &dirs), Some(first.join("other")));
        assert_eq!(resolve_in("directory", &dirs), None);
        assert_eq!(resolve_in("nope", &dirs), None);
        assert_eq!(resolve_in("", &dirs), None);
        // Absolute paths are taken as they are, existing or not.
        assert_eq!(resolve_in("/does/not/exist", &dirs), Some(PathBuf::from("/does/not/exist")));
        // Relative paths with a separator are not ours to resolve.
        assert_eq!(resolve_in("./plugin", &dirs), None);
        assert_eq!(resolve_in("second/plugin", &dirs), None);

        assert_eq!(resolve_executable("/abs/tool"), Some(PathBuf::from("/abs/tool")));
        let sh = resolve_executable("sh").expect("a POSIX system has sh");
        assert!(sh.is_absolute() && is_executable(&sh));
    }

    #[test]
    fn search_dirs_order_and_dedup() {
        let dirs = search_dirs(
            Some(OsStr::new("/usr/bin:/custom/bin::relative/bin:/usr/bin")),
            Some(Path::new("/Users/jane")),
            &[PathBuf::from("/nix/bin"), PathBuf::from("/custom/bin")],
        );
        let expected = [
            "/usr/bin",
            "/custom/bin",
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/opt/atlassian/bin",
            "/Users/jane/.local/bin",
            "/Users/jane/bin",
            "/bin",
            "/nix/bin",
        ];
        assert_eq!(dirs, expected.map(PathBuf::from));
        // Without a home directory the `~` entries are dropped, not mangled.
        let dirs = search_dirs(None, None, &[]);
        assert_eq!(
            dirs,
            ["/opt/homebrew/bin", "/usr/local/bin", "/opt/atlassian/bin", "/usr/bin", "/bin"].map(PathBuf::from)
        );
    }

    #[test]
    fn login_shell_output_parsing() {
        let noisy = format!("Welcome!\nmotd {PATH_MARKER}/a/bin:/b/bin:relative:{PATH_MARKER}\ntrailing");
        assert_eq!(parse_marked_path(&noisy), [PathBuf::from("/a/bin"), PathBuf::from("/b/bin")]);
        assert!(parse_marked_path("no markers").is_empty());

        // Markers are counted across reads of any size, each exactly once.
        let bytes = noisy.as_bytes();
        for step in [1, 2, 7, PATH_MARKER.len(), 4096] {
            let (mut total, mut scanned) = (0, 0);
            for end in (step..bytes.len()).step_by(step).chain([bytes.len()]) {
                total += count_markers(&bytes[..end], &mut scanned);
            }
            assert_eq!(total, 2, "read size {step}");
        }
        assert!(parse_marked_path(&format!("{PATH_MARKER}/a/bin")).is_empty());
    }

    #[test]
    fn marked_output_never_waits_for_a_process_that_keeps_the_pipe_open() {
        let sh = |script: &str| {
            let mut command = std::process::Command::new("/bin/sh");
            command.args(["-c", script]);
            command
        };
        // A profile that leaves a background process holding stdout: the shell exits at once,
        // the pipe stays open. The answer must not wait for end-of-file.
        let started = Instant::now();
        let script = format!("sleep 8 & printf 'motd\\n%s%s%s' {PATH_MARKER} /a/bin:/b/bin {PATH_MARKER}");
        let output = marked_output(sh(&script), Duration::from_secs(6));
        assert!(started.elapsed() < Duration::from_secs(4), "waited {:?} for the pipe to close", started.elapsed());
        assert_eq!(
            parse_marked_path(&String::from_utf8_lossy(&output)),
            [PathBuf::from("/a/bin"), PathBuf::from("/b/bin")]
        );

        // No markers and a held pipe, or a shell stuck in its profile: give up at the deadline.
        for script in ["sleep 8 & echo noise", "sleep 8"] {
            let started = Instant::now();
            let output = marked_output(sh(script), Duration::from_millis(300));
            let took = started.elapsed();
            assert!(output.is_empty(), "{script:?}");
            assert!(took >= Duration::from_millis(300) && took < Duration::from_secs(4), "{script:?} took {took:?}");
        }
        // A command that cannot be started is simply no answer.
        assert!(marked_output(std::process::Command::new("/nonexistent/shell"), Duration::from_secs(1)).is_empty());
    }

    #[test]
    fn hardening_fixes_mode_command_and_path() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).expect("mkdir");
        make_executable(&write(&bin, "my-plugin", "#!/bin/sh\n"));
        let dirs = [bin.clone(), PathBuf::from("/usr/bin")];

        let mut kubeconfig = Kubeconfig::from_yaml(&sample("my-plugin")).expect("valid kubeconfig");
        for named in &mut kubeconfig.auth_infos {
            if let Some(exec) = named.auth_info.as_mut().and_then(|a| a.exec.as_mut()) {
                harden_with(exec, &dirs);
            }
        }
        let exec = kubeconfig.auth_infos[1].auth_info.as_ref().and_then(|a| a.exec.as_ref()).expect("exec user");
        assert_eq!(exec.interactive_mode, Some(ExecInteractiveMode::Never));
        assert_eq!(exec.command.as_deref(), bin.join("my-plugin").to_str());
        assert_eq!(exec.args.as_deref(), Some(&["get-token".to_owned()][..]));
        let env = exec.env.as_ref().expect("env");
        let value = |name: &str| {
            let matches: Vec<_> = env.iter().filter(|e| e.get("name").is_some_and(|n| n == name)).collect();
            assert_eq!(matches.len(), 1, "exactly one {name} entry");
            matches[0].get("value").cloned().expect("value")
        };
        // The kubeconfig's own PATH comes first, then the plugin's directory, then the search dirs.
        assert_eq!(value("PATH"), format!("/custom/bin:{}:/usr/bin", bin.display()));
        assert_eq!(value("OTHER"), "kept");

        // Unresolvable commands are left alone but still get a PATH and non-interactive mode.
        let mut exec = ExecConfig {
            api_version: None,
            command: Some("no-such-plugin".into()),
            args: None,
            env: None,
            drop_env: None,
            install_hint: None,
            interactive_mode: None,
            provide_cluster_info: false,
            cluster: None,
            other: Default::default(),
        };
        harden_with(&mut exec, &dirs);
        assert_eq!(exec.command.as_deref(), Some("no-such-plugin"));
        assert_eq!(exec.interactive_mode, Some(ExecInteractiveMode::Never));
        let env = exec.env.expect("env");
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].get("value").map(String::as_str), Some(format!("{}:/usr/bin", bin.display()).as_str()));

        // The public entry points apply the same fixes using the real search path.
        let mut kubeconfig = Kubeconfig::from_yaml(&sample("sh")).expect("valid kubeconfig");
        harden_exec(&mut kubeconfig);
        let exec = kubeconfig.auth_infos[1].auth_info.as_ref().and_then(|a| a.exec.as_ref()).expect("exec user");
        assert!(exec.command.as_deref().is_some_and(|c| c.starts_with('/') && c.ends_with("/sh")));
        assert_eq!(exec.interactive_mode, Some(ExecInteractiveMode::Never));
        let mut single = exec.clone();
        single.interactive_mode = None;
        harden_exec_config(&mut single);
        assert_eq!(single.interactive_mode, Some(ExecInteractiveMode::Never));
    }

    #[tokio::test]
    async fn lists_contexts_without_secrets() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let path = write(tmp.path(), "config", &sample("/bin/echo"));
        let provider = KubeconfigProvider::with_path(Handle::current(), &path);
        assert_eq!((provider.id(), provider.name()), ("kubeconfig", "Kubeconfig"));

        let entries = provider.list().await.expect("list");
        let summary: Vec<_> = entries.iter().map(|e| (&*e.id, &*e.title, &*e.subtitle, e.tags.len())).collect();
        assert_eq!(
            summary,
            [
                ("prod", "prod", "alice@prod-cluster", 0),
                ("staging", "staging", "exec-user@local", 1),
                ("dangling", "dangling", "alice@does-not-exist", 0),
            ]
        );
        assert_eq!(&*entries[1].tags[0], "current");
        assert!(entries[0].search_text.contains("team-a") && entries[0].search_text.contains("prod.example.com"));
        assert!(!format!("{entries:?}").contains(SECRET_TOKEN));

        let status = provider.status().await;
        assert!(status.actions.is_empty());
        assert!(
            matches!(status.state, ProviderState::Ready { ref detail } if detail.starts_with("3 contexts in ")),
            "{status:?}"
        );
        assert!(provider.options(&entries[0]).await.expect("options").is_empty());
    }

    #[tokio::test]
    async fn file_changes_are_picked_up() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let path = tmp.path().join("config");
        let provider = KubeconfigProvider::with_path(Handle::current(), &path);

        // Missing file: an empty list and an explanation, not an error.
        assert!(provider.list().await.expect("list").is_empty());
        let status = provider.status().await;
        assert!(
            matches!(status.state, ProviderState::Unavailable { ref reason } if reason.starts_with("No kubeconfig found at ")),
            "{status:?}"
        );

        // Empty file.
        std::fs::write(&path, "").expect("write");
        assert!(provider.list().await.expect("list").is_empty());
        let status = provider.status().await;
        assert!(
            matches!(status.state, ProviderState::Ready { ref detail } if detail.starts_with("No contexts defined in ")),
            "{status:?}"
        );

        std::fs::write(&path, sample("/bin/echo")).expect("write");
        assert_eq!(provider.list().await.expect("list").len(), 3);
    }

    #[tokio::test]
    async fn malformed_files_are_errors_that_do_not_leak() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let broken = format!(
            "apiVersion: v1\nusers:\n- name: a\n  user:\n    token: {SECRET_TOKEN}\n   bad-indent: [unclosed\n"
        );
        for content in [broken.as_str(), "contexts: 17\n", "- just\n- a list\n", "\u{0}\u{1}binary"] {
            let path = write(tmp.path(), "config", content);
            let provider = KubeconfigProvider::with_path(Handle::current(), &path);
            let error = provider.list().await.expect_err("malformed kubeconfig").to_string();
            assert!(error.contains("config"), "{error}");
            assert!(!error.contains(SECRET_TOKEN), "{error}");
            let status = provider.status().await;
            let ProviderState::Unavailable { reason } = status.state else { panic!("unavailable: {status:?}") };
            assert!(!reason.contains(SECRET_TOKEN));
        }
        // A directory instead of a file.
        let provider = KubeconfigProvider::with_path(Handle::current(), tmp.path());
        assert!(provider.list().await.is_err());
    }

    #[tokio::test]
    async fn connects_to_exactly_the_requested_context() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let path = write(tmp.path(), "config", &sample("sh"));
        let provider = KubeconfigProvider::with_path(Handle::current(), &path);
        let entries = provider.list().await.expect("list");
        let request = ConnectRequest::default();

        // Not the current-context.
        let prod = provider.connect(&entries[0], &request).await.expect("connect prod");
        assert_eq!(prod.config.cluster_url.to_string(), "https://prod.example.com:6443/");
        assert_eq!((&*prod.display_name, &*prod.detail), ("prod", "alice@prod-cluster"));
        assert_eq!(prod.default_namespace.as_deref(), Some("team-a"));
        assert_eq!(prod.config.connect_timeout, Some(Duration::from_secs(10)));
        assert_eq!(prod.config.read_timeout, None);
        assert!(prod.cleanup.is_none());
        assert!(!format!("{prod:?}").contains(SECRET_TOKEN));

        let staging = provider.connect(&entries[1], &request).await.expect("connect staging");
        assert_eq!(staging.config.cluster_url.to_string(), "http://127.0.0.1:18080/");
        assert_eq!(staging.default_namespace, None);
        let exec = staging.config.auth_info.exec.as_ref().expect("exec plugin kept");
        assert_eq!(exec.interactive_mode, Some(ExecInteractiveMode::Never));
        assert!(exec.command.as_deref().is_some_and(|c| c.starts_with('/')), "{:?}", exec.command);
        let path_env =
            exec.env.as_ref().and_then(|env| env.iter().find(|e| e.get("name").is_some_and(|n| n == "PATH")));
        assert!(path_env.and_then(|e| e.get("value")).is_some_and(|v| v.starts_with("/custom/bin:")));

        // Broken reference and vanished context: errors, never panics.
        let error = provider.connect(&entries[2], &request).await.expect_err("dangling cluster").to_string();
        assert!(error.contains("dangling"), "{error}");
        std::fs::write(&path, "").expect("write");
        let error = provider.connect(&entries[0], &request).await.expect_err("context removed").to_string();
        assert!(error.contains("no longer in the kubeconfig"), "{error}");
    }
}
