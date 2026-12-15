//! Async wrapper around the machine-readable KITT CLI contract (`atlas kitt agent ...`).
//!
//! Everything that spawns a process goes through [`Runner`], so every flow can be tested with
//! canned outputs. Invariants enforced here rather than left to callers:
//! * `KUBECONFIG` is removed from every child's environment. The user's shell may export a
//!   context-pool file whose current context is an admin context on a production cluster; the
//!   agent subcommands do not need it and must never see it.
//! * Every command has a hard timeout; when it expires the command's whole process group
//!   (the `atlas` wrapper *and* the plugin it started) is terminated before the call returns.
//! * Arguments are passed as an argv, never through a shell, and are checked so that a value can
//!   never be parsed as a flag.
//! * `clean-kubeconfigs` is never run without an explicit `--kubeconfig` path (the bare form
//!   removes other tools' kubeconfigs).
//! * Anything echoed back from the CLI is redacted before it is shown or logged.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::lock;
use kuboid_core::kubeconfig::resolve_executable;

#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;

/// Environment variable that must never reach an `atlas` child process.
pub const KUBECONFIG_ENV: &str = "KUBECONFIG";

/// Shown wherever the CLI is missing.
pub const INSTALL_HINT: &str = "atlas kitt is required for authentication. Install it from go/kitt-cli";

/// Error codes of the agent contract that Kuboid reacts to.
pub mod codes {
    pub const AUTH_REQUIRED: &str = "AUTH_REQUIRED";
    pub const CLUSTER_NOT_CACHED: &str = "CLUSTER_NOT_CACHED";
    pub const AMBIGUOUS_CLUSTER: &str = "AMBIGUOUS_CLUSTER";
    pub const NO_CLUSTER_ACCESS: &str = "NO_CLUSTER_ACCESS";
    /// Prefix of `ACCESS_NOT_AVAILABLE` and the `ACCESS_APPROVAL_*` family.
    pub const ACCESS_PREFIX: &str = "ACCESS_";
}

/// One process invocation. The environment is not part of the spec on purpose: the only
/// environment change Kuboid ever makes is removing [`KUBECONFIG_ENV`], and [`ProcessRunner`]
/// does that unconditionally.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub timeout: Duration,
}

/// What a finished process produced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RawOutput {
    /// Exit code; `None` when the process was killed by a signal.
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Why a [`Runner`] produced no output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunError {
    /// The process could not be started or awaited; carries a human-readable reason.
    Failed(String),
    /// [`CommandSpec::timeout`] passed. Only returned by runners that enforce the deadline
    /// themselves ([`Runner::enforces_timeout`]), after the process and everything it started
    /// has been terminated.
    TimedOut,
}

impl From<String> for RunError {
    fn from(reason: String) -> Self {
        RunError::Failed(reason)
    }
}

/// Executes a [`CommandSpec`].
///
/// By default an implementation does not apply a timeout: [`KittCli`] wraps the call and drops
/// the future when the deadline passes. A runner that starts real processes should instead
/// return `true` from [`Runner::enforces_timeout`] and honour [`CommandSpec::timeout`] itself,
/// so that it can terminate the whole process tree and only then report [`RunError::TimedOut`].
#[async_trait]
pub trait Runner: Send + Sync + 'static {
    async fn run(&self, spec: &CommandSpec) -> Result<RawOutput, RunError>;

    /// Whether `run` enforces [`CommandSpec::timeout`] itself.
    fn enforces_timeout(&self) -> bool {
        false
    }
}

/// How long a timed-out process tree gets between `SIGTERM` and `SIGKILL`.
const TERMINATE_GRACE: Duration = Duration::from_secs(2);
/// How long to wait for a killed process group to disappear before giving up on confirming it.
const GONE_TIMEOUT: Duration = Duration::from_secs(2);
const GROUP_POLL: Duration = Duration::from_millis(25);

/// The real [`Runner`]: `tokio::process` with stdin closed and stdout/stderr captured.
///
/// `atlas` is a wrapper that starts the `kitt` plugin as a child of its own, so killing the
/// direct child is not enough: an orphaned plugin could keep a browser sign-in flow (and its
/// callback listener) alive, or finish writing a kubeconfig nobody tracks. Every command
/// therefore runs in its own process group, and on timeout (or if the future is dropped) the
/// whole group is signalled: `SIGTERM`, a short grace period, then `SIGKILL`. `run` returns
/// only once the group is gone, which is what lets callers hold a lock across a sign-in.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessRunner;

impl ProcessRunner {
    /// Builds the command exactly as it will be spawned (separate so tests can inspect it).
    fn command(spec: &CommandSpec) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&spec.program);
        command
            .args(&spec.args)
            .env_remove(KUBECONFIG_ENV)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // A new process group led by the child, so that its descendants can be signalled too.
        #[cfg(unix)]
        command.process_group(0);
        command
    }

    async fn run_with_grace(spec: &CommandSpec, grace: Duration) -> Result<RawOutput, RunError> {
        use tokio::io::AsyncReadExt;

        let mut child = Self::command(spec).spawn().map_err(|e| RunError::Failed(e.to_string()))?;
        let mut group = ProcessGroup::of(&child);
        let (mut stdout, mut stderr) = (child.stdout.take(), child.stderr.take());

        let finished = tokio::time::timeout(spec.timeout, async {
            let read_out = async {
                let mut bytes = Vec::new();
                if let Some(pipe) = stdout.as_mut() {
                    pipe.read_to_end(&mut bytes).await?;
                }
                std::io::Result::Ok(bytes)
            };
            let read_err = async {
                let mut bytes = Vec::new();
                if let Some(pipe) = stderr.as_mut() {
                    pipe.read_to_end(&mut bytes).await?;
                }
                std::io::Result::Ok(bytes)
            };
            let (status, stdout, stderr) = tokio::join!(child.wait(), read_out, read_err);
            std::io::Result::Ok(RawOutput { status: status?.code(), stdout: stdout?, stderr: stderr? })
        })
        .await;

        match finished {
            Ok(Ok(output)) => {
                // The leader exited and has been reaped: its pid may be reused from here on, so
                // the group must not be signalled any more.
                group.disarm();
                Ok(output)
            }
            Ok(Err(error)) => {
                group.terminate(&mut child, grace).await;
                Err(RunError::Failed(error.to_string()))
            }
            Err(_) => {
                group.terminate(&mut child, grace).await;
                Err(RunError::TimedOut)
            }
        }
    }
}

#[async_trait]
impl Runner for ProcessRunner {
    async fn run(&self, spec: &CommandSpec) -> Result<RawOutput, RunError> {
        Self::run_with_grace(spec, TERMINATE_GRACE).await
    }

    fn enforces_timeout(&self) -> bool {
        true
    }
}

/// The process group of a spawned command. While armed, dropping it kills the group: that is
/// the backstop for a `run` future that is dropped mid-flight (task abort, runtime shutdown).
struct ProcessGroup {
    /// The group id (the leader's pid) while the group may still be signalled.
    #[cfg(unix)]
    pgid: Option<libc::pid_t>,
}

impl ProcessGroup {
    fn of(child: &tokio::process::Child) -> Self {
        #[cfg(not(unix))]
        let _ = child;
        Self {
            #[cfg(unix)]
            // Never 0 or negative: `killpg(0, ..)` would signal Kuboid's own group.
            pgid: child.id().and_then(|pid| libc::pid_t::try_from(pid).ok()).filter(|pid| *pid > 1),
        }
    }

    fn disarm(&mut self) {
        #[cfg(unix)]
        {
            self.pgid = None;
        }
    }

    /// Sends `signal` to the group; false when there is nothing (left) to signal.
    #[cfg(unix)]
    fn signal(&self, signal: libc::c_int) -> bool {
        // SAFETY: `killpg` has no memory-safety preconditions; `pgid` is a group this process
        // created with `process_group(0)` and is always greater than 1.
        self.pgid.is_some_and(|pgid| unsafe { libc::killpg(pgid, signal) } == 0)
    }

    /// Whether any process of the group still exists (signal 0 only probes).
    #[cfg(unix)]
    fn exists(&self) -> bool {
        self.signal(0)
    }

    /// Stops the whole group and reaps the leader: `SIGTERM`, up to `grace` for everything to
    /// exit, then `SIGKILL`. Returns once the group is gone (or cannot be confirmed gone within
    /// [`GONE_TIMEOUT`], which is logged).
    #[cfg(unix)]
    async fn terminate(&mut self, child: &mut tokio::process::Child, grace: Duration) {
        let deadline = tokio::time::Instant::now() + grace;
        self.signal(libc::SIGTERM);
        // The leader first: until it is reaped its pid, and so the group id, cannot be reused.
        let mut reaped = tokio::time::timeout_at(deadline, child.wait()).await.is_ok();
        // Then whatever the leader left behind gets the rest of the grace period. Once the
        // leader is reaped the group id is only safe to signal while members remain, so stop
        // at the first probe that finds none.
        while self.exists() && tokio::time::Instant::now() < deadline && reaped {
            tokio::time::sleep(GROUP_POLL).await;
        }
        if self.exists() {
            self.signal(libc::SIGKILL);
        }
        if !reaped {
            reaped = child.wait().await.is_ok();
        }
        let gone_by = tokio::time::Instant::now() + GONE_TIMEOUT;
        while self.exists() && tokio::time::Instant::now() < gone_by {
            tokio::time::sleep(GROUP_POLL).await;
        }
        if !reaped || self.exists() {
            tracing::warn!("a timed-out atlas process group could not be confirmed gone");
        }
        self.disarm();
    }

    #[cfg(not(unix))]
    async fn terminate(&mut self, child: &mut tokio::process::Child, _grace: Duration) {
        let _ = child.kill().await;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // Cannot wait here; `kill_on_drop` makes tokio reap the leader in the background.
        #[cfg(unix)]
        self.signal(libc::SIGKILL);
    }
}

/// Per-command deadlines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timeouts {
    /// Commands that only read local caches (`get-auth-status`, `list-access`, `clean-kubeconfigs`).
    pub metadata: Duration,
    /// Commands that may talk to KITT services (`get-kubeconfig`, `refresh-credentials`).
    pub network: Duration,
    /// `start-authentication`, which waits for the human in a browser.
    pub interactive: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            metadata: Duration::from_secs(20),
            network: Duration::from_secs(60),
            interactive: Duration::from_secs(300),
        }
    }
}

/// SLAuth identity environments. Each cluster needs exactly one of them; which one is only
/// reliably known from an `AUTH_REQUIRED` error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Environment {
    Prod,
    Staging,
    Platdev,
}

impl Environment {
    /// Display order: almost every cluster uses the `prod` identity.
    pub const ALL: [Environment; 3] = [Environment::Prod, Environment::Staging, Environment::Platdev];

    pub fn as_str(self) -> &'static str {
        match self {
            Environment::Prod => "prod",
            Environment::Staging => "staging",
            Environment::Platdev => "platdev",
        }
    }
}

impl fmt::Display for Environment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Environment {
    type Err = ();

    /// Exact match only: this parses values that end up in an argv.
    fn from_str(s: &str) -> Result<Self, ()> {
        Environment::ALL.into_iter().find(|e| e.as_str() == s).ok_or(())
    }
}

/// The structured error object the agent commands print: `{code, message, nextAction, command}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentError {
    pub code: String,
    /// Redacted and truncated.
    pub message: String,
    pub next_action: String,
    /// Suggested follow-up argv. Untrusted: see [`validate_auth_argv`].
    pub command: Vec<String>,
}

impl AgentError {
    pub fn is(&self, code: &str) -> bool {
        self.code == code
    }

    /// True for "you may not have this access" outcomes, which must never be retried.
    pub fn is_access_denied(&self) -> bool {
        self.code == codes::NO_CLUSTER_ACCESS || self.code.starts_with(codes::ACCESS_PREFIX)
    }

    /// For `AUTH_REQUIRED`: the identity environment to sign in to, taken from the suggested
    /// argv if (and only if) that argv is exactly the allowlisted sign-in command.
    pub fn login_environment(&self) -> Result<Environment, CliError> {
        validate_auth_argv(&self.command)
    }
}

/// Accepts exactly `["atlas","kitt","agent","start-authentication","--environment",<env>]` with
/// `<env>` one of `platdev|staging|prod`. Anything else (extra flags such as `--force`, another
/// program, another subcommand, `--environment=x` spellings) is refused: the argv comes from
/// process output and is never trusted beyond naming an environment.
pub fn validate_auth_argv(argv: &[String]) -> Result<Environment, CliError> {
    const PREFIX: [&str; 5] = ["atlas", "kitt", "agent", "start-authentication", "--environment"];
    let refused = || CliError::Refused(format!("unexpected sign-in command from KITT: {}", display_argv(argv)));
    let [prefix @ .., env] = argv else { return Err(refused()) };
    if prefix.len() != PREFIX.len() || prefix.iter().zip(PREFIX).any(|(got, want)| got != want) {
        return Err(refused());
    }
    env.parse().map_err(|()| refused())
}

fn display_argv(argv: &[String]) -> String {
    if argv.is_empty() {
        return "(none)".to_owned();
    }
    truncate(&redact(&format!("{argv:?}")), EXCERPT_CHARS)
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum CliError {
    #[error("{INSTALL_HINT}")]
    NotInstalled,
    #[error("could not run atlas: {0}")]
    Spawn(String),
    #[error("`atlas kitt agent {command}` did not finish within {} s", after.as_secs())]
    Timeout { command: String, after: Duration },
    /// The CLI reported a structured error (on stdout or stderr, whatever the exit status).
    #[error("{} ({})", .0.message, .0.code)]
    Agent(AgentError),
    /// Non-zero exit without a structured error.
    #[error("`atlas kitt agent {command}` failed{}: {excerpt}", status.map(|s| format!(" (exit {s})")).unwrap_or_default())]
    Failed { command: String, status: Option<i32>, excerpt: String },
    /// Exit status 0 but the output was not the expected JSON.
    #[error("unexpected output from `atlas kitt agent {command}`: {excerpt}")]
    BadOutput { command: String, excerpt: String },
    /// Kuboid declined to run something (unsafe argument, non-allowlisted argv).
    #[error("refused: {0}")]
    Refused(String),
}

/// `agent get-auth-status`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AuthStatus {
    pub identities: Vec<Identity>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct Identity {
    pub environment: String,
    pub authenticated: bool,
    /// RFC 3339; absent when not authenticated.
    pub expires_at: Option<String>,
}

/// `agent start-authentication`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct AuthResult {
    pub environment: String,
    pub source: String,
    pub expires_at: Option<String>,
}

/// `agent list-access`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AccessList {
    pub name: String,
    pub uid: String,
    pub environment: String,
    pub contexts: Vec<AccessContext>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct AccessContext {
    pub access_level: String,
    pub namespace: String,
}

/// `agent get-kubeconfig`. Only `kubeconfig` is guaranteed non-empty.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct IssuedKubeconfig {
    /// Absolute path of the disposable exec-credential kubeconfig.
    pub kubeconfig: String,
    pub cluster: String,
    #[serde(rename = "clusterUID")]
    pub cluster_uid: String,
    pub environment: String,
    pub access_level: String,
    pub namespace: String,
}

/// `agent refresh-credentials`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct Refreshed {
    pub kubeconfig: String,
    pub expires_at: Option<String>,
}

/// `agent clean-kubeconfigs`. The element shapes of `kubeconfigs` and `skipped` are not
/// documented, so they are kept as raw JSON and only tested for emptiness.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Cleaned {
    pub action: String,
    pub kubeconfigs: Value,
    pub skipped: Value,
}

impl Cleaned {
    /// Whether the (single) requested path was skipped, e.g. because it is still in use.
    pub fn was_skipped(&self) -> bool {
        match &self.skipped {
            Value::Null | Value::Bool(false) => false,
            Value::Array(items) => !items.is_empty(),
            Value::Object(fields) => !fields.is_empty(),
            Value::String(text) => !text.is_empty(),
            Value::Bool(true) | Value::Number(_) => true,
        }
    }
}

/// Handle to the `atlas kitt agent` command set. Cheap to clone.
#[derive(Clone)]
pub struct KittCli {
    runner: Arc<dyn Runner>,
    /// Resolved once; a miss is retried on the next call so installing the CLI while Kuboid is
    /// running works without a restart.
    atlas: Arc<Mutex<Option<PathBuf>>>,
    /// False when the path was injected (tests): never search the machine then.
    discover: bool,
    timeouts: Timeouts,
}

impl KittCli {
    pub fn new(runner: Arc<dyn Runner>) -> Self {
        Self { runner, atlas: Arc::default(), discover: true, timeouts: Timeouts::default() }
    }

    /// Pins the `atlas` location (`None` = behave as if it is not installed) instead of searching.
    pub fn with_atlas(mut self, atlas: Option<PathBuf>) -> Self {
        self.atlas = Arc::new(Mutex::new(atlas));
        self.discover = false;
        self
    }

    pub fn with_runner(mut self, runner: Arc<dyn Runner>) -> Self {
        self.runner = runner;
        self
    }

    pub fn with_timeouts(mut self, timeouts: Timeouts) -> Self {
        self.timeouts = timeouts;
        self
    }

    /// Absolute path of the `atlas` wrapper, or [`CliError::NotInstalled`].
    pub async fn atlas(&self) -> Result<PathBuf, CliError> {
        if let Some(path) = lock(&self.atlas).clone() {
            return Ok(path);
        }
        if !self.discover {
            return Err(CliError::NotInstalled);
        }
        let found = tokio::task::spawn_blocking(|| resolve_executable("atlas")).await.ok().flatten();
        let path = found.ok_or(CliError::NotInstalled)?;
        *lock(&self.atlas) = Some(path.clone());
        Ok(path)
    }

    /// Cached identity status. Never opens a browser.
    pub async fn auth_status(&self) -> Result<AuthStatus, CliError> {
        self.agent("get-auth-status", Vec::new(), self.timeouts.metadata).await
    }

    /// Establishes the cached identity for `environment`. **May open the user's browser**: call
    /// only in direct response to an explicit user action. `--force` is never passed.
    pub async fn start_authentication(&self, environment: Environment) -> Result<AuthResult, CliError> {
        let args = vec!["--environment".to_owned(), environment.as_str().to_owned()];
        self.agent("start-authentication", args, self.timeouts.interactive).await
    }

    /// Access levels and namespaces KITT has cached for a cluster (exact name or UID).
    pub async fn list_access(&self, cluster: &str) -> Result<AccessList, CliError> {
        check_value("cluster", cluster)?;
        self.agent("list-access", vec![cluster.to_owned()], self.timeouts.metadata).await
    }

    /// Issues a disposable exec-credential kubeconfig. The caller owns the returned path and
    /// must hand it to [`KittCli::clean_kubeconfig`] when done.
    pub async fn get_kubeconfig(
        &self,
        cluster: &str,
        access_level: &str,
        namespace: Option<&str>,
        refresh_cache: bool,
    ) -> Result<IssuedKubeconfig, CliError> {
        check_value("cluster", cluster)?;
        check_value("access level", access_level)?;
        let mut args = vec![cluster.to_owned(), "--access-level".to_owned(), access_level.to_owned()];
        if let Some(namespace) = namespace {
            check_value("namespace", namespace)?;
            args.extend(["--namespace".to_owned(), namespace.to_owned()]);
        }
        if refresh_cache {
            args.push("--refresh-cache".to_owned());
        }
        let issued: IssuedKubeconfig = self.agent("get-kubeconfig", args, self.timeouts.network).await?;
        if !Path::new(&issued.kubeconfig).is_absolute() {
            return Err(CliError::BadOutput {
                command: "get-kubeconfig".to_owned(),
                excerpt: "no absolute kubeconfig path in the result".to_owned(),
            });
        }
        Ok(issued)
    }

    /// Eagerly renews the token behind an agent kubeconfig.
    pub async fn refresh_credentials(&self, kubeconfig: &Path) -> Result<Refreshed, CliError> {
        let args = vec!["--kubeconfig".to_owned(), path_arg(kubeconfig)?];
        self.agent("refresh-credentials", args, self.timeouts.network).await
    }

    /// Removes exactly one agent kubeconfig. There is deliberately no "clean everything" form.
    pub async fn clean_kubeconfig(&self, kubeconfig: &Path) -> Result<Cleaned, CliError> {
        let args = vec!["--kubeconfig".to_owned(), path_arg(kubeconfig)?];
        self.agent("clean-kubeconfigs", args, self.timeouts.metadata).await
    }

    async fn agent<T: DeserializeOwned>(
        &self,
        command: &'static str,
        args: Vec<String>,
        timeout: Duration,
    ) -> Result<T, CliError> {
        let program = self.atlas().await?;
        let mut argv = vec!["kitt".to_owned(), "agent".to_owned(), command.to_owned()];
        argv.extend(args);
        let spec = CommandSpec { program, args: argv, timeout };
        let timed_out = || CliError::Timeout { command: command.to_owned(), after: timeout };
        let ran = if self.runner.enforces_timeout() {
            // The runner stops the process tree itself and only then reports the timeout;
            // cutting it short here would leave that termination half done.
            self.runner.run(&spec).await
        } else {
            tokio::time::timeout(timeout, self.runner.run(&spec)).await.unwrap_or(Err(RunError::TimedOut))
        };
        let output = match ran {
            Ok(output) => output,
            Err(RunError::Failed(reason)) => return Err(CliError::Spawn(truncate(&redact(&reason), EXCERPT_CHARS))),
            Err(RunError::TimedOut) => return Err(timed_out()),
        };
        interpret(command, &output)
    }
}

/// Turns raw process output into a typed result or the most specific error available.
fn interpret<T: DeserializeOwned>(command: &str, output: &RawOutput) -> Result<T, CliError> {
    let stdout = find_json_object(&output.stdout);
    // Whether errors go to stdout or stderr is not specified: accept either, whatever the status.
    let error = stdout
        .as_ref()
        .and_then(agent_error)
        .or_else(|| find_json_object(&output.stderr).as_ref().and_then(agent_error));
    if let Some(error) = error {
        return Err(CliError::Agent(error));
    }
    if output.status != Some(0) {
        let source =
            if output.stderr.iter().any(|b| !b.is_ascii_whitespace()) { &output.stderr } else { &output.stdout };
        return Err(CliError::Failed { command: command.to_owned(), status: output.status, excerpt: excerpt(source) });
    }
    let bad_output = || CliError::BadOutput { command: command.to_owned(), excerpt: excerpt(&output.stdout) };
    let object = stdout.ok_or_else(bad_output)?;
    serde_json::from_value(Value::Object(object)).map_err(|_| bad_output())
}

/// The whole text as a JSON object, or failing that the last line that is one (tolerates log
/// noise around the payload).
fn find_json_object(bytes: &[u8]) -> Option<Map<String, Value>> {
    fn object(text: &str) -> Option<Map<String, Value>> {
        match serde_json::from_str(text) {
            Ok(Value::Object(object)) => Some(object),
            _ => None,
        }
    }
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim();
    object(text).or_else(|| text.lines().rev().map(str::trim).filter(|line| line.starts_with('{')).find_map(object))
}

fn agent_error(object: &Map<String, Value>) -> Option<AgentError> {
    let text = |key: &str| object.get(key).and_then(Value::as_str).unwrap_or_default();
    let code = text("code");
    if code.is_empty() {
        return None;
    }
    let command = match object.get("command") {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    // A non-string element would silently change the argv: treat the whole thing as absent.
    let complete = matches!(object.get("command"), Some(Value::Array(items)) if items.len() == command.len());
    Some(AgentError {
        code: truncate(code, 64),
        message: truncate(&redact(text("message")), MESSAGE_CHARS),
        next_action: truncate(&redact(text("nextAction")), EXCERPT_CHARS),
        command: if complete { command } else { Vec::new() },
    })
}

/// Rejects values that could be parsed as a flag or are not plausible KITT identifiers
/// (cluster names/UIDs, access levels and namespaces are all DNS-label-like).
fn check_value(what: &str, value: &str) -> Result<(), CliError> {
    let ok = !value.is_empty()
        && value.len() <= 253
        && !value.starts_with('-')
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if ok { Ok(()) } else { Err(CliError::Refused(format!("invalid {what}: {}", truncate(value, 64)))) }
}

pub(crate) fn is_safe_identifier(value: &str) -> bool {
    check_value("", value).is_ok()
}

fn path_arg(path: &Path) -> Result<String, CliError> {
    match path.to_str() {
        Some(text) if path.is_absolute() => Ok(text.to_owned()),
        _ => Err(CliError::Refused("kubeconfig path must be absolute UTF-8".to_owned())),
    }
}

const EXCERPT_CHARS: usize = 300;
const MESSAGE_CHARS: usize = 600;

/// A short, single-line, redacted excerpt of process output for error messages.
fn excerpt(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.is_empty() {
        return "(no output)".to_owned();
    }
    truncate(&redact(&single_line), EXCERPT_CHARS)
}

fn truncate(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// Replaces credential-looking substrings: JWTs (`eyJ….….…`), `Bearer <value>`, and the value
/// of anything keyed `token`, `password` or `secret` (`"token":"…"`, `id_token=…`).
pub fn redact(text: &str) -> String {
    const MARK: &str = "[redacted]";
    let bytes = text.as_bytes();
    let token_byte = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=' | b'~');
    let run_end = |start: usize| start + bytes[start..].iter().take_while(|b| token_byte(**b)).count();
    let lower = text.to_ascii_lowercase();

    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let rest = &lower[i..];
        let boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        // JWT: three base64url segments, the first starting with `eyJ` (`{"` encoded).
        if boundary && text[i..].starts_with("eyJ") {
            let end = run_end(i);
            if end - i >= 16 && text[i..end].contains('.') {
                out.push_str(MARK);
                i = end;
                continue;
            }
        }
        if boundary && rest.starts_with("bearer ") {
            let start = i + "bearer ".len();
            let end = run_end(start);
            if end > start {
                out.push_str(&text[i..start]);
                out.push_str(MARK);
                i = end;
                continue;
            }
        }
        if let Some(key) = ["token", "password", "secret"].into_iter().find(|key| rest.starts_with(key)) {
            // key, optional closing quote, `:` or `=`, optional space and opening quote, value.
            let mut j = i + key.len();
            j += usize::from(bytes.get(j) == Some(&b'"'));
            if matches!(bytes.get(j), Some(b':' | b'=')) {
                j += 1;
                j += bytes[j..].iter().take_while(|b| **b == b' ').count();
                j += usize::from(bytes.get(j) == Some(&b'"'));
                let end = run_end(j);
                if end - j >= 8 {
                    out.push_str(&text[i..j]);
                    out.push_str(MARK);
                    i = end;
                    continue;
                }
            }
        }
        // Copy one whole character (the scanners above only ever stop on ASCII boundaries).
        let next = (i + 1..=bytes.len()).find(|n| text.is_char_boundary(*n)).unwrap_or(bytes.len());
        out.push_str(&text[i..next]);
        i = next;
    }
    out
}
