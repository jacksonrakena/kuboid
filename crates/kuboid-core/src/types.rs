//! Shared vocabulary between the Kubernetes engine (tokio side) and the row model / UI.
//!
//! Design notes:
//! * Lists are fetched through the server-side **Table** API with metadata-only row objects, so
//!   a row is a handful of interned strings instead of a full JSON object. Full objects are only
//!   fetched for the single resource shown in the detail pane.
//! * Everything here is cheap to clone (`Arc<str>`) and `Send + Sync`, because rows are built on
//!   tokio worker threads and consumed on the UI thread.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// Identifies a resource collection on the API server.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TypeKey {
    /// API group; empty for the core group.
    pub group: Arc<str>,
    pub version: Arc<str>,
    /// Lowercase plural resource name, e.g. `pods`.
    pub plural: Arc<str>,
}

impl TypeKey {
    pub fn new(group: &str, version: &str, plural: &str) -> Self {
        Self { group: group.into(), version: version.into(), plural: plural.into() }
    }

    /// `v1` for the core group, otherwise `group/version`.
    pub fn api_version(&self) -> String {
        if self.group.is_empty() { self.version.to_string() } else { format!("{}/{}", self.group, self.version) }
    }

    /// Collection URL path: `/api/v1/pods`, `/apis/apps/v1/namespaces/ns/deployments`, ...
    pub fn url_path(&self, namespace: Option<&str>) -> String {
        let root = if self.group.is_empty() {
            format!("/api/{}", self.version)
        } else {
            format!("/apis/{}/{}", self.group, self.version)
        };
        match namespace {
            Some(ns) => {
                let mut path = root;
                path.push_str("/namespaces/");
                encode_path_segment(ns, &mut path);
                path.push('/');
                path.push_str(&self.plural);
                path
            }
            None => format!("{root}/{}", self.plural),
        }
    }
}

/// Percent-encodes everything but RFC 3986 unreserved characters (safe for query values and
/// path segments alike).
pub(crate) fn percent_encode(value: &str, out: &mut String) {
    percent_encode_except(value, out, |_| false);
}

/// Percent-encodes one URL path segment. Group, version and plural come from discovery and are
/// URL-safe, but namespaces and object names are data: Kubernetes only forbids `/` and `%` in
/// the names of some kinds (RBAC roles and bindings), so `team?admin`, `a#b` or `my role` are
/// legal names. `:` and `@` are allowed verbatim in a path segment and stay readable
/// (`system:controller:x`).
pub(crate) fn encode_path_segment(segment: &str, out: &mut String) {
    percent_encode_except(segment, out, |byte| matches!(byte, b':' | b'@'));
}

fn percent_encode_except(value: &str, out: &mut String, keep: impl Fn(u8) -> bool) {
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') || keep(byte) {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(char::from(b"0123456789ABCDEF"[usize::from(byte >> 4)]));
            out.push(char::from(b"0123456789ABCDEF"[usize::from(byte & 0xf)]));
        }
    }
}

impl fmt::Display for TypeKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.group.is_empty() {
            write!(f, "{}/{}", self.version, self.plural)
        } else {
            write!(f, "{}/{}/{}", self.group, self.version, self.plural)
        }
    }
}

/// A resource type as reported by API discovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceType {
    pub key: TypeKey,
    /// e.g. `Pod`.
    pub kind: Arc<str>,
    pub namespaced: bool,
    /// Lowercase verbs supported by the server (`list`, `watch`, `get`, ...).
    pub verbs: Vec<Arc<str>>,
    /// kubectl short names (`po`, `svc`, `deploy`).
    pub short_names: Vec<Arc<str>>,
    pub categories: Vec<Arc<str>>,
}

impl ResourceType {
    pub fn supports(&self, verb: &str) -> bool {
        self.verbs.iter().any(|v| &**v == verb)
    }

    /// True when the type can be shown in a live table.
    pub fn listable(&self) -> bool {
        self.supports("list")
    }

    /// Sidebar group label: `Core` for the core group, otherwise the group name.
    pub fn group_label(&self) -> &str {
        if self.key.group.is_empty() { "Core" } else { &self.key.group }
    }
}

/// Identifies one object.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ObjectRef {
    pub ty: TypeKey,
    /// `None` for cluster-scoped objects.
    pub namespace: Option<Arc<str>>,
    pub name: Arc<str>,
}

impl ObjectRef {
    /// `/api/v1/namespaces/ns/pods/name`, with namespace and name percent-encoded.
    pub fn url_path(&self) -> String {
        let mut path = self.ty.url_path(self.namespace.as_deref());
        path.push('/');
        encode_path_segment(&self.name, &mut path);
        path
    }
}

/// Which namespaces a list/watch covers. Namespace *filtering* in the UI is done locally on a
/// `Scope::All` store; `Scope::Namespace` exists for users whose RBAC forbids cluster-wide lists.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    All,
    Namespace(Arc<str>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TableQuery {
    pub label_selector: Option<String>,
    pub field_selector: Option<String>,
    /// Engine-side capture: one extra Text column ([`OWNER_COLUMN`], `format: "owner"`,
    /// priority 1) after the label columns, holding the uids of the object's ownerReferences
    /// joined with a space, or [`Cell::Empty`]. Nothing is sent to the server (there is no
    /// such selector) and nothing is filtered, so everyone looking for the children of some
    /// object in a namespace shares one watch and picks its own rows ([`Row`] by cell).
    pub owner_column: bool,
    /// Like `kubectl get -L`: one extra Text column per key, appended after the server's
    /// columns (`format: "label"`, priority 1), holding the label's value or [`Cell::Empty`].
    pub label_columns: Vec<Arc<str>>,
}

/// Header of the column `TableQuery::owner_column` appends.
pub const OWNER_COLUMN: &str = "Owners";
/// `ColumnDef::format` of the column `TableQuery::owner_column` appends.
pub const OWNER_FORMAT: &str = "owner";

/// How a column's cells should be interpreted for sorting and rendering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColumnKind {
    Text,
    Integer,
    Number,
    Boolean,
    /// Cells are [`Cell::Time`]; rendered as a live, ticking age (`3d 4h`).
    Age,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnDef {
    /// Header text as sent by the server, e.g. `Ready`, `Status`, `Age`.
    pub name: Arc<str>,
    pub kind: ColumnKind,
    /// Server `format` hint (`name`, `date-time`, ...). May be empty.
    pub format: Arc<str>,
    pub description: Arc<str>,
    /// 0 = default column; >0 = "wide" column (hidden by default, like `kubectl get -o wide`).
    pub priority: i32,
}

/// One table cell. Strings are interned per watch, so equal values share an allocation.
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Empty,
    Text(Arc<str>),
    Int(i64),
    Num(f64),
    Bool(bool),
    /// Unix timestamp in seconds (UTC).
    Time(i64),
}

impl Cell {
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Cell::Text(s) => Some(s),
            _ => None,
        }
    }
}

/// One object in a table. Built once on a tokio thread, then shared immutably.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub uid: Arc<str>,
    pub name: Arc<str>,
    pub namespace: Option<Arc<str>>,
    /// `metadata.creationTimestamp` as unix seconds.
    pub created: Option<i64>,
    /// True when `metadata.deletionTimestamp` is set.
    pub deleting: bool,
    /// One cell per entry of the store's current column list, in the same order.
    pub cells: Box<[Cell]>,
}

/// Classified API failure, suitable for showing to the user and for deciding whether to retry.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ApiError {
    pub kind: ApiErrorKind,
    /// HTTP status code, when the server answered.
    pub status: Option<u16>,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ApiErrorKind {
    /// 401: credentials missing/expired.
    Unauthorized,
    /// 403: RBAC denies the request.
    Forbidden,
    /// 404: resource type or object does not exist.
    NotFound,
    /// 410: resourceVersion too old (handled internally by re-listing).
    Gone,
    /// 405/406/415/501, a request the server rejects as malformed (400/422, e.g. a bad
    /// selector), or a response we cannot interpret. Never retried.
    Unsupported,
    /// Connection refused, DNS, TLS, reset, ...
    Network,
    Timeout,
    /// The exec credential plugin failed.
    Auth,
    Decode,
    Other,
}

impl ApiError {
    pub fn new(kind: ApiErrorKind, status: Option<u16>, message: impl Into<String>) -> Self {
        Self { kind, status, message: message.into() }
    }

    /// Whether retrying without user action can plausibly succeed.
    pub fn retryable(&self) -> bool {
        matches!(self.kind, ApiErrorKind::Gone | ApiErrorKind::Network | ApiErrorKind::Timeout | ApiErrorKind::Other)
    }
}

/// Connection state of one table watch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchStatus {
    /// Initial (or repeated) LIST in progress.
    Listing,
    /// LIST complete, WATCH established; rows are live.
    Live,
    /// A transient failure occurred; the watch will retry after `retry_in`.
    Retrying { error: ApiError, attempt: u32, retry_in: Duration },
    /// A permanent failure (forbidden, unsupported, ...). The watch task has stopped.
    Failed(ApiError),
}

/// Messages from a table watch task to its consumer. They arrive in batches
/// (`Vec<StoreEvent>`), already coalesced on the tokio side, so the UI applies a whole batch and
/// repaints once.
///
/// Stale-while-revalidate protocol for (re)lists:
/// `ListStarted` → any number of `Upsert` pages → `ListDone`. Consumers keep showing old rows
/// during a re-list and, on `ListDone`, drop every row that was not upserted since `ListStarted`.
#[derive(Clone, Debug, PartialEq)]
pub enum StoreEvent {
    /// The column layout (sent before the first `Upsert`, and again if it ever changes; a change
    /// is always followed by a full re-list).
    Columns(Arc<[ColumnDef]>),
    ListStarted,
    /// Insert-or-replace by `uid`.
    Upsert(Vec<Row>),
    /// Remove by `uid`.
    Remove(Vec<Arc<str>>),
    ListDone,
    Status(WatchStatus),
}

/// Counters exposed for the debug HUD and the probe CLI.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EngineStats {
    pub active_table_watches: usize,
    pub active_object_watches: usize,
    pub requests: u64,
    pub bytes_received: u64,
    pub watch_events: u64,
    pub relists: u64,
    pub errors: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_paths_encode_namespace_and_name() {
        let pods = TypeKey::new("", "v1", "pods");
        assert_eq!(pods.url_path(None), "/api/v1/pods");
        assert_eq!(pods.url_path(Some("team-a")), "/api/v1/namespaces/team-a/pods");
        assert_eq!(pods.url_path(Some("a/b?c")), "/api/v1/namespaces/a%2Fb%3Fc/pods");
        let plain = ObjectRef { ty: pods, namespace: Some("team-a".into()), name: "web-5d9c7.b_1~x".into() };
        assert_eq!(plain.url_path(), "/api/v1/namespaces/team-a/pods/web-5d9c7.b_1~x");

        let roles = TypeKey::new("rbac.authorization.k8s.io", "v1", "clusterroles");
        let path = |name: &str| ObjectRef { ty: roles.clone(), namespace: None, name: name.into() }.url_path();
        // Colons are legal in a path segment and common in RBAC names.
        assert_eq!(path("system:controller:x"), "/apis/rbac.authorization.k8s.io/v1/clusterroles/system:controller:x");
        // Characters that would end the path, start a query or fragment, or are not valid in a URL.
        assert_eq!(path("team?admin"), "/apis/rbac.authorization.k8s.io/v1/clusterroles/team%3Fadmin");
        assert_eq!(path("a#b"), "/apis/rbac.authorization.k8s.io/v1/clusterroles/a%23b");
        assert_eq!(path("my role"), "/apis/rbac.authorization.k8s.io/v1/clusterroles/my%20role");
        assert_eq!(path("ü&x=1;y"), "/apis/rbac.authorization.k8s.io/v1/clusterroles/%C3%BC%26x%3D1%3By");
        for name in ["team?admin", "a#b", "my role", "sp\u{e9}cial+\"q\"", "system:x@y"] {
            let uri: http::Uri = path(name).parse().unwrap_or_else(|e| panic!("{name:?} gives an invalid URI: {e}"));
            assert_eq!(uri.query(), None, "{name:?} must not leak into the query");
            assert_eq!(uri.path().matches('/').count(), 5, "{name:?} must stay one segment");
        }
    }
}
