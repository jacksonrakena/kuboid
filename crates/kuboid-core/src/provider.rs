//! Cluster providers: the plugin seam for "where do clusters come from and how do we authenticate".
//!
//! The built-in provider reads kubeconfig files. Optional plugins (for example the Atlassian-only
//! `kuboid-kitt` crate) implement [`ClusterProvider`] and are registered with a
//! [`ProviderRegistry`] by the application at startup. The UI is written purely against this
//! module, so it never needs to know which providers were compiled in.
//!
//! Rules every provider must follow:
//! * Every `async fn` must be awaitable from **any** executor (the UI awaits them on GPUI's
//!   executor, not on tokio). Do the real work on the tokio handle the provider was built with
//!   and await the `JoinHandle`/oneshot.
//! * Never block: no synchronous process spawning or file IO on the calling thread.
//! * Never prompt on stdin/stderr and never open a browser unless the user explicitly triggered
//!   a [`ProviderAction`] whose `interactive` flag is set.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;

/// One selectable cluster (or kubeconfig context) offered by a provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterEntry {
    /// Stable id, unique within the provider (kubeconfig context name, KITT cluster UID, ...).
    pub id: Arc<str>,
    /// Primary label, e.g. the context name or the cluster's full name.
    pub title: Arc<str>,
    /// Secondary label, e.g. `user@cluster` or `aws · us-west-2`.
    pub subtitle: Arc<str>,
    /// Optional grouping label for long lists (e.g. `apollo / dev`). Empty = ungrouped.
    pub group: Arc<str>,
    /// Free-form badges shown next to the title (e.g. `prod`, `gcp`).
    pub tags: Vec<Arc<str>>,
    /// Extra lowercase text matched by the cluster search box (aliases, region, uid, ...).
    pub search_text: Arc<str>,
}

/// A choice the user must (or may) make before connecting, e.g. the KITT access level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectOption {
    /// Machine key, echoed back in [`ConnectRequest::choices`].
    pub key: Arc<str>,
    /// Label shown next to the picker.
    pub label: Arc<str>,
    pub values: Vec<ConnectOptionValue>,
    /// Value preselected in the UI. Must be one of `values`.
    pub default: Arc<str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectOptionValue {
    pub value: Arc<str>,
    pub label: Arc<str>,
    /// Shown as a caution next to the value (e.g. "requires browser approval"). Empty = none.
    pub warning: Arc<str>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConnectRequest {
    /// `(option key, chosen value)` pairs. Missing keys mean "use the option's default".
    pub choices: Vec<(Arc<str>, Arc<str>)>,
}

impl ConnectRequest {
    pub fn choice(&self, key: &str) -> Option<&str> {
        self.choices.iter().find(|(k, _)| &**k == key).map(|(_, v)| &**v)
    }
}

/// Something the user can trigger on a provider: sign in, refresh the cluster list, ...
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderAction {
    pub id: Arc<str>,
    pub label: Arc<str>,
    /// True when running the action may open a browser or otherwise needs the human.
    pub interactive: bool,
}

/// Health of a provider, shown at the top of its panel on the welcome screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderState {
    /// Ready to list and connect.
    Ready {
        /// Optional one-line detail, e.g. "Signed in until 18:58".
        detail: Arc<str>,
    },
    /// Usable, but the user has to do something first (typically sign in).
    ActionRequired { message: Arc<str> },
    /// Cannot be used on this machine (CLI not installed, ...).
    Unavailable { reason: Arc<str> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderStatus {
    pub state: ProviderState,
    /// Actions currently offered (may be empty).
    pub actions: Vec<ProviderAction>,
}

/// Why a provider call failed. `Display` is what the UI shows.
#[derive(Clone, Debug, thiserror::Error)]
pub enum ProviderError {
    /// The user must run one of the provider's interactive actions first.
    #[error("{message}")]
    AuthRequired {
        message: String,
        /// Id of the [`ProviderAction`] that resolves this, if the provider has one.
        action: Option<Arc<str>>,
    },
    /// The user is not allowed to use this cluster / option combination.
    #[error("{0}")]
    AccessDenied(String),
    /// The provider's backing tool or files are missing.
    #[error("{0}")]
    Unavailable(String),
    /// The call took too long and was abandoned.
    #[error("timed out: {0}")]
    Timeout(String),
    #[error("{0}")]
    Other(String),
}

/// Runs when a session ends (disconnect, context switch, app quit). Used by providers that hand
/// out disposable credentials. Must be idempotent and must not panic.
#[async_trait]
pub trait ConnectionCleanup: Send + Sync {
    async fn cleanup(&self);
}

/// The result of a successful [`ClusterProvider::connect`].
pub struct Connection {
    /// Fully resolved client configuration. The provider is responsible for making exec-plugin
    /// commands absolute / PATH-independent and for setting `interactive_mode = Never`.
    pub config: kube::Config,
    /// Name shown in the sidebar for this session (e.g. the context name).
    pub display_name: Arc<str>,
    /// Secondary line (e.g. `read · default` or `user@cluster`).
    pub detail: Arc<str>,
    /// Namespace the provider considers the default for this connection, if any.
    pub default_namespace: Option<Arc<str>>,
    pub cleanup: Option<Arc<dyn ConnectionCleanup>>,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Deliberately omits `config`: it can hold tokens and client keys.
        f.debug_struct("Connection")
            .field("display_name", &self.display_name)
            .field("detail", &self.detail)
            .field("default_namespace", &self.default_namespace)
            .field("has_cleanup", &self.cleanup.is_some())
            .finish()
    }
}

#[async_trait]
pub trait ClusterProvider: Send + Sync + 'static {
    /// Stable machine id, e.g. `"kubeconfig"` or `"kitt"`.
    fn id(&self) -> &'static str;
    /// Tab label on the welcome screen, e.g. `"Kubeconfig"` or `"KITT"`.
    fn name(&self) -> &'static str;
    /// One-line description shown under the tab.
    fn description(&self) -> &'static str;

    /// Cheap health check. Must not trigger interactive authentication.
    async fn status(&self) -> ProviderStatus;

    /// Lists clusters. Must not trigger interactive authentication.
    async fn list(&self) -> Result<Vec<ClusterEntry>, ProviderError>;

    /// Options to present before connecting to `entry` (empty = connect immediately).
    async fn options(&self, entry: &ClusterEntry) -> Result<Vec<ConnectOption>, ProviderError> {
        let _ = entry;
        Ok(Vec::new())
    }

    /// Produces credentials for `entry`. Must not open a browser; if interaction is needed,
    /// return [`ProviderError::AuthRequired`] naming the action to run.
    async fn connect(&self, entry: &ClusterEntry, request: &ConnectRequest) -> Result<Connection, ProviderError>;

    /// Runs one of the actions advertised by [`ClusterProvider::status`]. Returns a short
    /// human-readable result line on success.
    async fn run_action(&self, action_id: &str) -> Result<String, ProviderError> {
        Err(ProviderError::Other(format!("unknown action: {action_id}")))
    }
}

/// The set of providers compiled into / enabled for this build, in display order.
#[derive(Clone, Default)]
pub struct ProviderRegistry {
    providers: Vec<Arc<dyn ClusterProvider>>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, provider: Arc<dyn ClusterProvider>) {
        if self.get(provider.id()).is_none() {
            self.providers.push(provider);
        }
    }

    pub fn providers(&self) -> &[Arc<dyn ClusterProvider>] {
        &self.providers
    }

    pub fn get(&self, id: &str) -> Option<&Arc<dyn ClusterProvider>> {
        self.providers.iter().find(|p| p.id() == id)
    }
}
