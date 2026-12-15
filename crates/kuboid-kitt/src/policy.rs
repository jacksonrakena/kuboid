//! Which KITT access levels Kuboid is willing to use.
//!
//! Kuboid is a read-only viewer, so the policy is a **closed allowlist with one entry**: `read`.
//! There is no opt-in. KITT's level namespace is open-ended (`devro`, `write`, `istio-admin`,
//! `sysadmin`, ...), every level above `read` needs a browser approval per issuance on prod, and
//! `connect()` must never be able to open a browser, so nothing but `read` can be offered or
//! requested, whatever the environment says.
//!
//! On top of the allowlist sits a denylist used to describe refusals and to double-check what
//! the CLI hands back; it matches any level that merely *contains* `admin` or `local`.

/// Formerly a comma-separated list of extra access levels to offer. It is **ignored**: the
/// variable is inherited ambiently (shell profile, launchd), which made a privilege escalation
/// persist without any in-app decision. Kept only so that setting it can be reported.
pub const ALLOW_LEVELS_ENV: &str = "KUBOID_KITT_ALLOW_LEVELS";

/// The only level ever offered or requested: KITT's canonical low-risk, read-only role.
pub const DEFAULT_LEVEL: &str = "read";

/// Never offered, never requested, and refused if the CLI ever hands back such a kubeconfig.
/// Matched as case-insensitive substrings, see [`AccessPolicy::is_denied`].
pub const DENIED_LEVELS: [&str; 2] = ["admin", "local"];

/// The access-level policy. There is exactly one policy (`read` only); the type exists so that
/// call sites state which rule they are applying.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccessPolicy {
    _closed: (),
}

impl AccessPolicy {
    /// The read-only policy. [`ALLOW_LEVELS_ENV`] is not honoured; if it is set, that is logged.
    pub fn from_env() -> Self {
        if std::env::var_os(ALLOW_LEVELS_ENV).is_some_and(|value| !value.is_empty()) {
            tracing::warn!(
                "{ALLOW_LEVELS_ENV} is set but ignored: Kuboid only uses the {DEFAULT_LEVEL:?} access level"
            );
        }
        Self::default()
    }

    /// The read-only policy. The argument (the former value of [`ALLOW_LEVELS_ENV`]) is ignored:
    /// no input can widen the allowlist.
    pub fn parse(_allow_levels: Option<&str>) -> Self {
        Self::default()
    }

    /// Whether `level` is, or looks like a variant of, a forbidden level: any spelling that
    /// contains `admin` or `local` (`Admin`, `istio-admin`, `sysadmin`, ...).
    pub fn is_denied(level: &str) -> bool {
        let level = level.to_ascii_lowercase();
        DENIED_LEVELS.iter().any(|denied| level.contains(denied))
    }

    /// True for exactly [`DEFAULT_LEVEL`].
    pub fn allows(&self, level: &str) -> bool {
        level == DEFAULT_LEVEL
    }

    /// Why `level` is refused, or `Ok` if it may be used.
    pub fn check(&self, level: &str) -> Result<(), String> {
        if self.allows(level) {
            Ok(())
        } else if Self::is_denied(level) {
            Err(format!("Kuboid never connects with the {level:?} access level"))
        } else {
            Err(format!("Kuboid only connects with the {DEFAULT_LEVEL:?} access level, not {level:?}"))
        }
    }

    /// Caution text for an allowed level. Always empty: `read` is the only allowed level.
    pub fn warning(&self, _level: &str) -> &'static str {
        ""
    }

    /// The levels of `levels` that may be shown, offered and requested, in the given order.
    pub fn filter<'a>(&self, levels: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
        levels.into_iter().filter(|level| self.allows(level)).collect()
    }
}
