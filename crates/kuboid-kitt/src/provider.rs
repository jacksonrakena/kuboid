//! [`ClusterProvider`] for KITT: clusters from the local KITT cache, credentials from
//! `atlas kitt agent get-kubeconfig`.
//!
//! Safety properties (each covered by tests):
//! * Only the `read` access level ([`AccessPolicy`]) is shown, offered or requested; everything
//!   else (`admin`, `local`, and any other level) is refused before the CLI is called **and**
//!   again on the kubeconfig it returns. No configuration can widen this.
//! * Nothing here can open a browser except `run_action("login:<env>")`, which the UI only calls
//!   from an explicit click. (`get-kubeconfig` only needs a browser approval above `read`,
//!   which is never requested.) A sign-in holds its lock until the CLI's whole process group
//!   is gone, so a timed-out flow cannot overlap with a new one.
//! * The only kubeconfig ever loaded is the exact disposable file `get-kubeconfig` returned; the
//!   ambient `KUBECONFIG` is never read or passed on.
//! * A path returned by `get-kubeconfig` is tracked, and ever handed to `clean-kubeconfigs`,
//!   only after it has been verified to be a file inside KITT's agent directory.
//! * Every issued kubeconfig stays tracked, in memory and in an on-disk journal, until
//!   `clean-kubeconfigs --kubeconfig <path>` has confirmed its removal. What a crashed or killed
//!   process left behind is cleaned by the next one to start.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use kube::Config;
use kube::config::{ExecInteractiveMode, KubeConfigOptions, Kubeconfig};
use kuboid_core::provider::{
    ClusterEntry, ClusterProvider, ConnectOption, ConnectOptionValue, ConnectRequest, Connection, ConnectionCleanup,
    ProviderAction, ProviderError, ProviderState, ProviderStatus,
};
use tokio::runtime::Handle;

use crate::cli::{
    self, AuthStatus, CliError, Environment, KUBECONFIG_ENV, KittCli, ProcessRunner, Runner, Timeouts, codes, redact,
};
use crate::journal::Journal;
use crate::lock;
use crate::policy::{AccessPolicy, DEFAULT_LEVEL};
use crate::registry::{self, KittCluster, Registry};
use kuboid_core::kubeconfig::harden_exec;

#[cfg(test)]
mod tests;

/// [`ConnectRequest`] key of the access-level choice.
pub const ACCESS_LEVEL_KEY: &str = "access-level";
/// [`ConnectRequest`] key of the namespace choice.
pub const NAMESPACE_KEY: &str = "namespace";
/// Action id that re-reads the cache directory.
pub const REFRESH_ACTION: &str = "refresh";
/// Prefix of the sign-in action ids (`login:prod`, `login:staging`, `login:platdev`).
pub const LOGIN_ACTION_PREFIX: &str = "login:";

/// How long a `get-auth-status` answer is reused; `status()` is called on every panel refresh.
const AUTH_STATUS_TTL: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound of the in-use retry delay during [`KittProvider::cleanup_all`], which runs
/// inside the application's quit budget.
const QUIT_RETRY_DELAY: Duration = Duration::from_millis(500);
const SHUTTING_DOWN: &str = "Kuboid is shutting down; no new KITT connection was opened.";
const POPULATE_HINT: &str = "No KITT clusters are cached on this machine. Run `atlas kitt context` once in a terminal, then choose Refresh cluster list.";

/// The KITT cluster provider (id `"kitt"`).
pub struct KittProvider {
    core: Core,
}

/// Everything the provider's tasks need; cloned into each task spawned on the tokio runtime.
#[derive(Clone)]
struct Core {
    rt: Handle,
    cli: KittCli,
    registry: Registry,
    policy: AccessPolicy,
    auth: Arc<Mutex<Option<(Instant, AuthStatus)>>>,
    /// Held while a sign-in is running so that a double click cannot open two browser flows.
    login: Arc<tokio::sync::Mutex<()>>,
    /// Issued kubeconfigs that have not been confirmed cleaned yet.
    ledger: Arc<Ledger>,
    /// Set once the leftovers of earlier processes have been looked for.
    swept: Arc<AtomicBool>,
    /// Directories that may contain KITT's `kitt-agent-<uid>` runtime directory.
    agent_roots: Vec<PathBuf>,
    clean_retry_delay: Duration,
}

impl KittProvider {
    /// `rt` is the tokio runtime all process spawning and file IO runs on.
    pub fn new(rt: Handle) -> Self {
        Self {
            core: Core {
                rt,
                cli: KittCli::new(Arc::new(ProcessRunner)),
                registry: Registry::new(registry::default_home()),
                policy: AccessPolicy::from_env(),
                auth: Arc::default(),
                login: Arc::default(),
                // Unit tests must never touch the real application state directory.
                ledger: Arc::new(Ledger::new(if cfg!(test) { None } else { Journal::default_dir().map(Journal::new) })),
                swept: Arc::default(),
                agent_roots: vec![PathBuf::from("/tmp"), PathBuf::from("/private/tmp"), std::env::temp_dir()],
                clean_retry_delay: Duration::from_secs(2),
            },
        }
    }

    /// Replaces process execution (tests).
    pub fn with_runner(mut self, runner: Arc<dyn Runner>) -> Self {
        self.core.cli = self.core.cli.with_runner(runner);
        self
    }

    /// Pins the `atlas` path instead of searching for it; `None` simulates "not installed".
    pub fn with_atlas(mut self, atlas: Option<PathBuf>) -> Self {
        self.core.cli = self.core.cli.with_atlas(atlas);
        self
    }

    /// Uses another KITT state directory than `~/.kube/kitt`.
    pub fn with_home(mut self, kitt_home: impl Into<PathBuf>) -> Self {
        self.core.registry = Registry::new(Some(kitt_home.into()));
        self
    }

    /// Sets the policy. There is only one ([`AccessPolicy`] is `read`-only), so this exists
    /// for call sites that want to state it explicitly.
    pub fn with_policy(mut self, policy: AccessPolicy) -> Self {
        self.core.policy = policy;
        self
    }

    pub fn with_timeouts(mut self, timeouts: Timeouts) -> Self {
        self.core.cli = self.core.cli.with_timeouts(timeouts);
        self
    }

    /// Directories under which a `kitt-agent-*` directory is accepted (default: the system
    /// temporary directories).
    pub fn with_agent_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.core.agent_roots = roots;
        self
    }

    /// Delay before the single retry of a cleanup that KITT skipped as in-use.
    pub fn with_clean_retry_delay(mut self, delay: Duration) -> Self {
        self.core.clean_retry_delay = delay;
        self
    }

    /// Where the paths of issued kubeconfigs are journaled so that a later run can clean up
    /// after a crash (default: `kitt-kubeconfigs` in the application state directory); `None`
    /// keeps them in memory only. Call before the provider is used.
    pub fn with_journal_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.core.ledger = Arc::new(Ledger::new(dir.map(Journal::new)));
        self
    }

    /// Kubeconfigs issued by this provider (or adopted from a crashed run) that have not been
    /// confirmed cleaned.
    pub fn live_kubeconfigs(&self) -> Vec<PathBuf> {
        lock(&self.core.ledger.state).live.iter().cloned().collect()
    }

    /// Removes every kubeconfig this provider issued and has not cleaned yet, concurrently.
    /// Call on quit: from this call on the provider refuses new connections, so nothing can be
    /// issued behind the sweep's back. Safe to call more than once; whatever could not be
    /// confirmed removed stays journaled and is retried by a later call or the next start.
    pub async fn cleanup_all(&self) {
        let cleaner = self.core.cleaner();
        if let Err(error) = self.core.rt.spawn(async move { cleaner.clean_all().await }).await {
            tracing::warn!(%error, "KITT cleanup task failed");
        }
    }

    /// Runs `work` on the tokio runtime so the returned future can be awaited from any executor.
    async fn on_rt<T, F>(&self, work: impl FnOnce(Core) -> F) -> Result<T, ProviderError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, ProviderError>> + Send + 'static,
    {
        match self.core.rt.spawn(work(self.core.clone())).await {
            Ok(result) => result,
            Err(error) => Err(ProviderError::Other(format!("KITT task failed: {error}"))),
        }
    }
}

#[async_trait]
impl ClusterProvider for KittProvider {
    fn id(&self) -> &'static str {
        "kitt"
    }

    fn name(&self) -> &'static str {
        "KITT"
    }

    fn description(&self) -> &'static str {
        "Atlassian KITT clusters, read-only, signed in through the atlas CLI"
    }

    async fn status(&self) -> ProviderStatus {
        let status = self.on_rt(|core| async move {
            core.adopt_leftovers().await;
            Ok(core.status().await)
        });
        match status.await {
            Ok(status) => status,
            Err(error) => ProviderStatus {
                state: ProviderState::Unavailable { reason: error.to_string().into() },
                actions: Vec::new(),
            },
        }
    }

    async fn list(&self) -> Result<Vec<ClusterEntry>, ProviderError> {
        self.on_rt(|core| async move {
            core.adopt_leftovers().await;
            let snapshot = core.snapshot().await?;
            Ok(snapshot.clusters.iter().map(|cluster| cluster.to_entry_with(&core.policy)).collect())
        })
        .await
    }

    async fn options(&self, entry: &ClusterEntry) -> Result<Vec<ConnectOption>, ProviderError> {
        let id = entry.id.clone();
        self.on_rt(|core| async move { core.options(&core.cluster(&id).await?) }).await
    }

    async fn connect(&self, entry: &ClusterEntry, request: &ConnectRequest) -> Result<Connection, ProviderError> {
        let (id, request) = (entry.id.clone(), request.clone());
        self.on_rt(|core| async move { core.connect(&id, &request).await }).await
    }

    async fn run_action(&self, action_id: &str) -> Result<String, ProviderError> {
        let action = action_id.to_owned();
        self.on_rt(|core| async move { core.run_action(&action).await }).await
    }
}

impl Core {
    fn cleaner(&self) -> Cleaner {
        Cleaner { cli: self.cli.clone(), ledger: self.ledger.clone(), retry_delay: self.clean_retry_delay }
    }

    /// Once per provider: adopts the kubeconfigs journaled by Kuboid processes that no longer
    /// run (crash, kill, quit that ran out of time) and cleans them in the background. Only
    /// paths that still are files inside KITT's agent directory are ever handed to the CLI.
    async fn adopt_leftovers(&self) {
        let Some(journal) = self.ledger.journal.clone() else { return };
        if self.swept.swap(true, Ordering::SeqCst) {
            return;
        }
        let roots = self.agent_roots.clone();
        let found = tokio::task::spawn_blocking(move || {
            let mut leftovers = journal.leftovers();
            leftovers.paths.retain(|path| check_agent_path(path, &roots).is_ok());
            leftovers
        })
        .await;
        let Ok(leftovers) = found else { return };
        // Recorded under this process before the old lists go away, so a crash in between
        // loses nothing.
        if self.ledger.adopt(&leftovers.paths) {
            Journal::discard(&leftovers.files);
        }
        if !leftovers.paths.is_empty() {
            tracing::info!(count = leftovers.paths.len(), "cleaning KITT kubeconfigs left by an earlier run");
        }
        for path in leftovers.paths {
            let cleaner = self.cleaner();
            self.rt.spawn(async move { cleaner.clean(&path).await });
        }
    }

    async fn snapshot(&self) -> Result<Arc<registry::Snapshot>, ProviderError> {
        self.registry.snapshot().await.map_err(|error| ProviderError::Other(error.to_string()))
    }

    async fn cluster(&self, uid: &str) -> Result<KittCluster, ProviderError> {
        self.snapshot().await?.find(uid).cloned().ok_or_else(|| {
            ProviderError::Other(format!(
                "Cluster {uid} is no longer in the local KITT cache. Choose Refresh cluster list."
            ))
        })
    }

    async fn auth_status(&self) -> Result<AuthStatus, CliError> {
        if let Some((at, status)) = lock(&self.auth).as_ref()
            && at.elapsed() < AUTH_STATUS_TTL
        {
            return Ok(status.clone());
        }
        let status = self.cli.auth_status().await?;
        *lock(&self.auth) = Some((Instant::now(), status.clone()));
        Ok(status)
    }

    async fn status(&self) -> ProviderStatus {
        if self.cli.atlas().await.is_err() {
            let reason = format!("The atlas CLI was not found. {}", cli::INSTALL_HINT);
            return ProviderStatus { state: ProviderState::Unavailable { reason: reason.into() }, actions: Vec::new() };
        }
        let cache_note = match self.registry.snapshot().await {
            Ok(snapshot) if snapshot.clusters.is_empty() => Some(POPULATE_HINT.to_owned()),
            Ok(_) => None,
            Err(error) => Some(error.to_string()),
        };
        let auth = self.auth_status().await;
        let signed_in = |env: Environment| {
            auth.as_ref().is_ok_and(|status| {
                status.identities.iter().any(|id| id.authenticated && id.environment == env.as_str())
            })
        };
        let mut actions: Vec<ProviderAction> = Environment::ALL
            .into_iter()
            .filter(|env| !signed_in(*env))
            .map(|env| ProviderAction {
                id: login_action_id(env),
                label: format!("Sign in ({env})").into(),
                interactive: true,
            })
            .collect();
        actions.push(ProviderAction {
            id: REFRESH_ACTION.into(),
            label: "Refresh cluster list".into(),
            interactive: false,
        });

        let sign_in_note = match &auth {
            Err(error) => Some(format!("Could not check the KITT sign-in status: {error}")),
            Ok(status) if !status.identities.iter().any(|id| id.authenticated) => {
                Some("Not signed in to KITT. Choose Sign in to authenticate in your browser.".to_owned())
            }
            Ok(_) => None,
        };
        let state = match (sign_in_note, cache_note, &auth) {
            (None, None, Ok(status)) => {
                ProviderState::Ready { detail: signed_in_detail(status, Timestamp::now(), &TimeZone::system()).into() }
            }
            (sign_in, cache, _) => ProviderState::ActionRequired {
                message: [sign_in, cache].into_iter().flatten().collect::<Vec<_>>().join(" ").into(),
            },
        };
        ProviderStatus { state, actions }
    }

    /// Levels of `cluster` that the policy lets Kuboid use, `read` first. The error never
    /// names the levels the cluster *is* cached with: those are not Kuboid's to advertise.
    fn offered_levels<'a>(&self, cluster: &'a KittCluster) -> Result<Vec<&'a str>, ProviderError> {
        let offered = self.policy.filter(cluster.access_levels());
        if offered.is_empty() {
            return Err(ProviderError::AccessDenied(format!(
                "Kuboid only connects with the {DEFAULT_LEVEL:?} access level, and {} has no cached {DEFAULT_LEVEL} access.",
                cluster.name
            )));
        }
        Ok(offered)
    }

    fn options(&self, cluster: &KittCluster) -> Result<Vec<ConnectOption>, ProviderError> {
        let offered = self.offered_levels(cluster)?;
        // `offered` is non-empty and lists `read` first when it is granted.
        let default_level = offered[0];
        let value = |value: &str, warning: &str| ConnectOptionValue {
            value: value.into(),
            label: value.into(),
            warning: warning.into(),
        };
        let mut options = vec![ConnectOption {
            key: ACCESS_LEVEL_KEY.into(),
            label: "Access level".into(),
            values: offered.iter().map(|level| value(level, self.policy.warning(level))).collect(),
            default: default_level.into(),
        }];

        // Options cannot depend on each other, so the namespace list is the union over the
        // offered levels; `connect` checks the pair against the actual grants.
        let mut namespaces: Vec<&str> = Vec::new();
        for namespace in offered.iter().flat_map(|level| cluster.namespaces(level)) {
            if !namespaces.contains(&namespace) {
                namespaces.push(namespace);
            }
        }
        if namespaces.len() > 1 {
            options.push(ConnectOption {
                key: NAMESPACE_KEY.into(),
                label: "Namespace".into(),
                values: namespaces.iter().map(|namespace| value(namespace, "")).collect(),
                default: default_namespace(&cluster.namespaces(default_level)).into(),
            });
        }
        Ok(options)
    }

    /// Resolves and validates the `(access level, namespace)` to request.
    fn choose(&self, cluster: &KittCluster, request: &ConnectRequest) -> Result<(String, String), ProviderError> {
        let level = match request.choice(ACCESS_LEVEL_KEY) {
            Some(level) => level,
            None => self.offered_levels(cluster)?[0],
        };
        self.policy.check(level).map_err(ProviderError::AccessDenied)?;
        let namespaces = cluster.namespaces(level);
        if namespaces.is_empty() {
            return Err(ProviderError::AccessDenied(format!("{} has no cached {level:?} access.", cluster.name)));
        }
        let namespace = request.choice(NAMESPACE_KEY).unwrap_or_else(|| default_namespace(&namespaces));
        if !namespaces.contains(&namespace) {
            return Err(ProviderError::AccessDenied(format!(
                "{} grants {level:?} access to {} only, not to namespace {namespace:?}.",
                cluster.name,
                namespaces.join(", ")
            )));
        }
        Ok((level.to_owned(), namespace.to_owned()))
    }

    async fn connect(&self, uid: &str, request: &ConnectRequest) -> Result<Connection, ProviderError> {
        self.adopt_leftovers().await;
        let cluster = self.cluster(uid).await?;
        let (level, namespace) = self.choose(&cluster, request)?;
        if self.ledger.is_closed() {
            return Err(ProviderError::Other(SHUTTING_DOWN.to_owned()));
        }
        let atlas = self.cli.atlas().await.map_err(provider_error)?;

        let issued = match self.cli.get_kubeconfig(&cluster.uid, &level, Some(&namespace), false).await {
            // KITT's own cache can lag behind the directory we listed from: refresh it, once.
            Err(CliError::Agent(error)) if error.is(codes::CLUSTER_NOT_CACHED) => {
                self.cli.get_kubeconfig(&cluster.uid, &level, Some(&namespace), true).await
            }
            other => other,
        }
        .map_err(|error| connect_error(error, &cluster.name))?;

        // The path is process output. Until it is known to be a file inside KITT's agent
        // directory it is neither tracked nor ever passed to `clean-kubeconfigs`: a path that
        // fails this is by definition not known to be a file Kuboid was issued.
        let path = PathBuf::from(&issued.kubeconfig);
        let (file, roots) = (path.clone(), self.agent_roots.clone());
        tokio::task::spawn_blocking(move || check_agent_path(&file, &roots))
            .await
            .map_err(|error| ProviderError::Other(format!("KITT task failed: {error}")))?
            .map_err(unusable_kubeconfig)?;

        // From here on the file is ours to remove, whatever happens next.
        self.ledger.insert(&path);
        let cleaner = self.cleaner();
        if self.ledger.is_closed() {
            // `cleanup_all` started while the kubeconfig was being issued and may have missed it.
            cleaner.clean(&path).await;
            return Err(ProviderError::Other(SHUTTING_DOWN.to_owned()));
        }

        let expected =
            Expected { uid: cluster.uid.clone(), level: level.clone(), atlas, roots: self.agent_roots.clone() };
        let adopted = async {
            if !issued.access_level.is_empty() && issued.access_level != level {
                return Err(wrong_level(&issued.access_level, &level));
            }
            if !issued.cluster_uid.is_empty() && issued.cluster_uid != cluster.uid {
                return Err(ProviderError::Other(format!(
                    "KITT returned a kubeconfig for cluster {:?}",
                    issued.cluster_uid
                )));
            }
            let file = path.clone();
            let loaded = tokio::task::spawn_blocking(move || load_agent_kubeconfig(&file, &expected))
                .await
                .map_err(|error| ProviderError::Other(format!("KITT task failed: {error}")))??;
            let options = KubeConfigOptions { context: Some(loaded.context), cluster: None, user: None };
            let mut config = Config::from_custom_kubeconfig(loaded.kubeconfig, &options).await.map_err(|error| {
                ProviderError::Other(format!("KITT kubeconfig could not be used: {}", redact(&error.to_string())))
            })?;
            config.connect_timeout = Some(CONNECT_TIMEOUT);
            // Watches are long-lived; a read timeout would cut them off.
            config.read_timeout = None;
            Ok((config, loaded.namespace))
        }
        .await;

        match adopted {
            Ok((config, context_namespace)) => {
                let namespace = context_namespace.unwrap_or(namespace);
                Ok(Connection {
                    config,
                    display_name: cluster.name.as_str().into(),
                    detail: format!("{level} · {namespace}").into(),
                    default_namespace: Some(namespace.into()),
                    cleanup: Some(Arc::new(Lease { cleaner, path, rt: self.rt.clone() })),
                })
            }
            Err(error) => {
                cleaner.clean(&path).await;
                Err(error)
            }
        }
    }

    async fn run_action(&self, action_id: &str) -> Result<String, ProviderError> {
        if action_id == REFRESH_ACTION {
            // Directory walk only: nothing here may start a CLI command, let alone a browser.
            let snapshot = self.registry.refresh().await.map_err(|error| ProviderError::Other(error.to_string()))?;
            let skipped = if snapshot.skipped == 0 {
                String::new()
            } else {
                format!(" (skipped {} unreadable)", snapshot.skipped)
            };
            return Ok(match snapshot.clusters.len() {
                0 => POPULATE_HINT.to_owned(),
                1 => format!("Found 1 cluster{skipped}"),
                n => format!("Found {n} clusters{skipped}"),
            });
        }
        let environment: Environment = action_id
            .strip_prefix(LOGIN_ACTION_PREFIX)
            .and_then(|env| env.parse().ok())
            .ok_or_else(|| ProviderError::Other(format!("unknown action: {action_id}")))?;
        let Ok(_running) = self.login.try_lock() else {
            return Err(ProviderError::Other(
                "A KITT sign-in is already in progress. Finish it in your browser.".to_owned(),
            ));
        };
        let result = self.cli.start_authentication(environment).await;
        *lock(&self.auth) = None;
        let result = result.map_err(provider_error)?;
        Ok(format!(
            "Signed in to {environment}{}",
            until(result.expires_at.as_deref(), Timestamp::now(), &TimeZone::system())
        ))
    }
}

fn login_action_id(environment: Environment) -> Arc<str> {
    format!("{LOGIN_ACTION_PREFIX}{environment}").into()
}

/// `default` when granted, else the first namespace. `namespaces` must be non-empty.
fn default_namespace<'a>(namespaces: &[&'a str]) -> &'a str {
    namespaces
        .iter()
        .copied()
        .find(|namespace| *namespace == "default")
        .or(namespaces.first().copied())
        .unwrap_or("default")
}

/// E.g. `Signed in to prod until 18:58, staging until 16 Dec 09:00`.
fn signed_in_detail(status: &AuthStatus, now: Timestamp, tz: &TimeZone) -> String {
    let identities: Vec<String> = status
        .identities
        .iter()
        .filter(|identity| identity.authenticated)
        .map(|identity| format!("{}{}", identity.environment, until(identity.expires_at.as_deref(), now, tz)))
        .collect();
    format!("Signed in to {}", identities.join(", "))
}

/// ` until HH:MM` (with the date unless it is today) in `tz`, or empty when unknown.
fn until(expires_at: Option<&str>, now: Timestamp, tz: &TimeZone) -> String {
    let Some(expiry) = expires_at.and_then(|text| text.parse::<Timestamp>().ok()) else { return String::new() };
    let expiry = expiry.to_zoned_datetime(tz.clone());
    let format = if expiry.date() == now.to_zoned_datetime(tz.clone()).date() { "%H:%M" } else { "%-d %b %H:%M" };
    format!(" until {}", expiry.strftime(format))
}

/// CLI failures that mean the same thing for every command.
fn provider_error(error: CliError) -> ProviderError {
    match error {
        CliError::NotInstalled => ProviderError::Unavailable(error.to_string()),
        CliError::Timeout { .. } => ProviderError::Timeout(error.to_string()),
        other => ProviderError::Other(other.to_string()),
    }
}

/// Maps a `get-kubeconfig` failure. Nothing here retries: repeated authentication or access
/// failures are reported, never looped on.
fn connect_error(error: CliError, cluster: &str) -> ProviderError {
    let CliError::Agent(agent) = &error else { return provider_error(error) };
    if agent.is(codes::AUTH_REQUIRED) {
        return match agent.login_environment() {
            Ok(environment) => ProviderError::AuthRequired {
                message: format!("Sign in to KITT ({environment}) to connect to {cluster}."),
                action: Some(login_action_id(environment)),
            },
            // The suggested command is not the plain sign-in: do not run it, do not guess.
            Err(refusal) => ProviderError::AuthRequired {
                message: format!("KITT requires authentication for {cluster}, but Kuboid {refusal}. {}", agent.message),
                action: None,
            },
        };
    }
    if agent.is_access_denied() {
        return ProviderError::AccessDenied(format!("{} ({})", agent.message, agent.code));
    }
    if agent.is(codes::AMBIGUOUS_CLUSTER) {
        return ProviderError::Other(format!("KITT could not identify {cluster} unambiguously: {}", agent.message));
    }
    provider_error(error)
}

fn wrong_level(got: &str, wanted: &str) -> ProviderError {
    ProviderError::AccessDenied(format!(
        "KITT returned a kubeconfig with {got:?} access instead of {wanted:?}; it was discarded."
    ))
}

fn unusable_kubeconfig(reason: String) -> ProviderError {
    ProviderError::Other(format!("KITT returned an unusable kubeconfig: {reason}"))
}

/// What the kubeconfig returned by `get-kubeconfig` must look like.
struct Expected {
    uid: String,
    level: String,
    /// Absolute path the exec plugin command is pinned to.
    atlas: PathBuf,
    roots: Vec<PathBuf>,
}

struct Loaded {
    kubeconfig: Kubeconfig,
    context: String,
    namespace: Option<String>,
}

/// Reads and validates an agent kubeconfig, then makes its exec plugin PATH-independent and
/// non-interactive. Blocking. Never repairs a file that does not have the expected shape.
fn load_agent_kubeconfig(path: &Path, expected: &Expected) -> Result<Loaded, ProviderError> {
    let unusable = unusable_kubeconfig;

    check_agent_path(path, &expected.roots).map_err(unusable)?;
    let mut kubeconfig = Kubeconfig::read_from(path).map_err(|error| unusable(redact(&error.to_string())))?;

    let [named] = kubeconfig.contexts.as_slice() else {
        return Err(unusable(format!("expected exactly one context, found {}", kubeconfig.contexts.len())));
    };
    let context = named.name.clone();
    // Context names are `<full cluster name>.<accessLevel>`.
    let (cluster_name, level) =
        context.rsplit_once('.').ok_or_else(|| unusable("context name has no access level".to_owned()))?;
    if AccessPolicy::is_denied(level) || level != expected.level {
        return Err(wrong_level(level, &expected.level));
    }
    if !cluster_name.ends_with(&format!("-{}", expected.uid)) {
        return Err(unusable(format!("context {context:?} is not for cluster {}", expected.uid)));
    }
    let details = named.context.as_ref().ok_or_else(|| unusable("context has no body".to_owned()))?;
    let namespace = details.namespace.clone().filter(|namespace| !namespace.is_empty());
    let user = details.user.clone().unwrap_or_default();

    let exec = kubeconfig
        .auth_infos
        .iter_mut()
        .find(|candidate| candidate.name == user)
        .and_then(|candidate| candidate.auth_info.as_mut()?.exec.as_mut())
        .ok_or_else(|| unusable("no exec credential plugin for the context's user".to_owned()))?;
    let is_atlas = exec
        .command
        .as_deref()
        .is_some_and(|command| Path::new(command).file_name().is_some_and(|name| name == "atlas"));
    if !is_atlas {
        return Err(unusable("the credential plugin is not atlas".to_owned()));
    }
    exec.command = Some(expected.atlas.to_string_lossy().into_owned());
    // The plugin locates its state through KUBECONFIG pointing at this very file; keep KITT's
    // entry and only add one if it is missing. (This also shadows any ambient KUBECONFIG.)
    let env = exec.env.get_or_insert_default();
    if !env.iter().any(|entry| entry.get("name").is_some_and(|name| name == KUBECONFIG_ENV)) {
        env.push(
            [("name".to_owned(), KUBECONFIG_ENV.to_owned()), ("value".to_owned(), path.to_string_lossy().into_owned())]
                .into(),
        );
    }
    if let Some(dropped) = exec.drop_env.as_mut() {
        dropped.retain(|name| name != KUBECONFIG_ENV);
    }

    harden_exec(&mut kubeconfig);
    // Re-assert the two properties a GUI cannot live without, whatever `harden_exec` did.
    for exec in kubeconfig.auth_infos.iter_mut().filter_map(|user| user.auth_info.as_mut()?.exec.as_mut()) {
        exec.interactive_mode = Some(ExecInteractiveMode::Never);
    }
    Ok(Loaded { kubeconfig, context, namespace })
}

/// The file must be a regular file directly inside `<root>/kitt-agent-<uid>/`.
fn check_agent_path(path: &Path, roots: &[PathBuf]) -> Result<(), String> {
    let outside = || format!("{} is not inside KITT's agent directory", path.display());
    let meta = fs::symlink_metadata(path).map_err(|error| format!("{}: {error}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let canonical = fs::canonicalize(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let agent_dir = canonical.parent().ok_or_else(outside)?;
    let named_agent =
        agent_dir.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with("kitt-agent-"));
    let root = agent_dir.parent().ok_or_else(outside)?;
    let known_root = roots.iter().filter_map(|root| fs::canonicalize(root).ok()).any(|candidate| candidate == root);
    if named_agent && known_root { Ok(()) } else { Err(outside()) }
}

/// The kubeconfigs this provider is responsible for removing.
struct Ledger {
    state: Mutex<LedgerState>,
    /// Mirror of `live` on disk, so that a later process can finish the job.
    journal: Option<Journal>,
}

#[derive(Default)]
struct LedgerState {
    /// Issued (or adopted) and not yet confirmed removed. A path leaves this set only after a
    /// `clean-kubeconfigs` that did not skip it, or once the file is verifiably gone.
    live: BTreeSet<PathBuf>,
    /// Members of `live` with a cleanup in flight; keeps cleanups of one path from overlapping.
    cleaning: BTreeSet<PathBuf>,
    /// Set by `cleanup_all`: no further kubeconfig may be issued.
    closed: bool,
}

impl Ledger {
    fn new(journal: Option<Journal>) -> Self {
        Self { state: Mutex::default(), journal }
    }

    /// Writes `live` to the journal; false if that failed. Called with the state locked so
    /// that journal writes happen in the order of the changes they record.
    fn persist(&self, state: &LedgerState) -> bool {
        let Some(journal) = &self.journal else { return true };
        match journal.store(&state.live) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(%error, "could not journal the issued KITT kubeconfigs");
                false
            }
        }
    }

    fn insert(&self, path: &Path) {
        let mut state = lock(&self.state);
        state.live.insert(path.to_owned());
        self.persist(&state);
    }

    /// Takes over `paths` from earlier processes; false if they could not be journaled.
    fn adopt(&self, paths: &BTreeSet<PathBuf>) -> bool {
        let mut state = lock(&self.state);
        state.live.extend(paths.iter().cloned());
        self.persist(&state)
    }

    fn is_live(&self, path: &Path) -> bool {
        lock(&self.state).live.contains(path)
    }

    fn is_closed(&self) -> bool {
        lock(&self.state).closed
    }

    /// Stops further issuance and returns everything that still needs cleaning.
    fn close(&self) -> Vec<PathBuf> {
        let mut state = lock(&self.state);
        state.closed = true;
        state.live.iter().cloned().collect()
    }

    fn is_cleaning(&self) -> bool {
        !lock(&self.state).cleaning.is_empty()
    }

    /// Claims the cleanup of `path`; false if it is not live or already being cleaned.
    fn begin_clean(&self, path: &Path) -> bool {
        let mut state = lock(&self.state);
        state.live.contains(path) && state.cleaning.insert(path.to_owned())
    }

    fn end_clean(&self, path: &Path, removed: bool) {
        let mut state = lock(&self.state);
        state.cleaning.remove(path);
        if removed && state.live.remove(path) {
            self.persist(&state);
        }
    }
}

/// Runs `clean-kubeconfigs --kubeconfig <path>` for issued kubeconfigs.
#[derive(Clone)]
struct Cleaner {
    cli: KittCli,
    ledger: Arc<Ledger>,
    retry_delay: Duration,
}

/// Releases a cleanup claim, also when the cleaning task is cancelled half-way.
struct Claim<'a> {
    ledger: &'a Ledger,
    path: &'a Path,
    removed: bool,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.ledger.end_clean(self.path, self.removed);
    }
}

impl Cleaner {
    /// Cleans `path` if it is still live and not already being cleaned.
    async fn clean(&self, path: &Path) {
        self.clean_with(path, self.retry_delay).await;
    }

    async fn clean_with(&self, path: &Path, retry_delay: Duration) {
        if !self.ledger.begin_clean(path) {
            return;
        }
        let mut claim = Claim { ledger: &self.ledger, path, removed: false };
        claim.removed = self.remove(path, retry_delay).await;
    }

    /// Stops issuance, then cleans everything live concurrently: at quit the time budget is
    /// shared, so one slow or in-use kubeconfig must not starve the others.
    async fn clean_all(&self) {
        let retry_delay = self.retry_delay.min(QUIT_RETRY_DELAY);
        let mut tasks = tokio::task::JoinSet::new();
        for path in self.ledger.close() {
            let cleaner = self.clone();
            tasks.spawn(async move { cleaner.clean_with(&path, retry_delay).await });
        }
        while tasks.join_next().await.is_some() {}
        // Cleanups that were already running elsewhere (a disconnect racing the quit) count too.
        while self.ledger.is_cleaning() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Whether `path` is gone. Failures are logged, never raised: there is nothing a caller
    /// could do about them, and the path stays live (and journaled) for a later attempt.
    async fn remove(&self, path: &Path, retry_delay: Duration) -> bool {
        for attempt in 0..2 {
            match self.cli.clean_kubeconfig(path).await {
                Ok(result) if !result.was_skipped() => return true,
                // Typically "in-use": a credential plugin run is still holding the lock.
                Ok(_) if attempt == 0 => tokio::time::sleep(retry_delay).await,
                Ok(_) => {
                    tracing::warn!(path = %path.display(), "KITT skipped cleaning a kubeconfig twice; will retry later")
                }
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "KITT kubeconfig cleanup failed; will retry later");
                    break;
                }
            }
        }
        // Not confirmed by the CLI. Only a file that is verifiably gone may be forgotten.
        matches!(fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    }
}

/// Owns one issued kubeconfig. Cleanup runs when the session calls [`ConnectionCleanup::cleanup`]
/// and, if that did not confirm the removal (or never ran), once more when the last reference
/// to the connection's cleanup handle is dropped.
struct Lease {
    cleaner: Cleaner,
    path: PathBuf,
    rt: Handle,
}

#[async_trait]
impl ConnectionCleanup for Lease {
    async fn cleanup(&self) {
        let (cleaner, path) = (self.cleaner.clone(), self.path.clone());
        if let Err(error) = self.rt.spawn(async move { cleaner.clean(&path).await }).await {
            tracing::warn!(%error, "KITT cleanup task failed");
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.cleaner.ledger.is_live(&self.path) {
            let (cleaner, path) = (self.cleaner.clone(), std::mem::take(&mut self.path));
            self.rt.spawn(async move { cleaner.clean(&path).await });
        }
    }
}
