//! Operator setup of provider plugins: the settings a plugin declares, the
//! interactive link flows it supports, and the [`ProviderSetup`] port that
//! stores settings and restarts one plugin at a time.

use crate::entity::ProviderId;
use crate::{BoxFuture, Ctx, Fallible, Port, Secret};

/// Longest accepted setting name, in bytes.
pub const MAX_CONFIG_KEY_BYTES: usize = 64;
/// Longest accepted setting value, in bytes.
pub const MAX_CONFIG_VALUE_BYTES: usize = 4096;

/// Settings the host sets on its own; a plugin may neither declare nor
/// receive them through stored overrides.
const RESERVED_CONFIG_KEYS: &[&str] = &["TIMBRE_PROXY_URL", "TIMBRE_PROVIDER_PROXY"];

/// A setting that names a program or file for the plugin to run or load is
/// operator-only: it may come from `timbre.toml`, never from a stored
/// override that an API caller can write.
const RESERVED_CONFIG_SUFFIXES: &[&str] = &["_BIN", "_PATH", "_CMD", "_EXEC"];

/// Whether `key` may name a plugin setting: `TIMBRE_` followed by upper-case
/// ASCII letters, digits and underscores, not reserved by the host and not
/// naming an executable or a path.
pub fn is_valid_config_key(key: &str) -> bool {
    let Some(rest) = key.strip_prefix("TIMBRE_") else {
        return false;
    };
    !rest.is_empty()
        && key.len() <= MAX_CONFIG_KEY_BYTES
        && rest
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && !RESERVED_CONFIG_KEYS.contains(&key)
        && !RESERVED_CONFIG_SUFFIXES.iter().any(|s| key.ends_with(s))
}

/// Whether `value` can be passed to a child process environment.
pub fn is_valid_config_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_CONFIG_VALUE_BYTES
        && !value.chars().any(char::is_control)
}

/// Whether `url` is an absolute `https://` URL with a host and no whitespace.
pub fn is_https_url(url: &str) -> bool {
    url.len() <= 2048
        && url
            .strip_prefix("https://")
            .and_then(|rest| rest.split(['/', '?', '#']).next())
            .is_some_and(|host| !host.is_empty() && !host.contains('@'))
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Whether `uri` is a loopback OAuth redirect: `http://127.0.0.1:<port>/...`
/// or `http://[::1]:<port>/...` with an explicit non-zero port, no userinfo,
/// no fragment and no whitespace.
pub fn is_loopback_redirect_uri(uri: &str) -> bool {
    if uri.len() > 512 || uri.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some(rest) = uri.strip_prefix("http://") else {
        return false;
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    if tail.contains('#') {
        return false;
    }
    let port = if let Some(port) = authority.strip_prefix("127.0.0.1:") {
        port
    } else if let Some(port) = authority.strip_prefix("[::1]:") {
        port
    } else {
        return false;
    };
    !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p != 0)
}

/// How much a plugin needs one setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConfigRequirement {
    /// Nothing works without it.
    Required,
    /// Browsing works; playback needs it.
    Playback,
    /// Tuning only.
    Optional,
}

impl ConfigRequirement {
    /// Lowercase wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Playback => "playback",
            Self::Optional => "optional",
        }
    }
}

/// One setting a plugin reads from its environment, as declared in its
/// `HELLO`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigField {
    /// Environment variable name, valid per [`is_valid_config_key`].
    pub key: String,
    /// Short label for a form.
    pub label: String,
    /// The value is never returned once stored.
    pub secret: bool,
    /// How much the plugin needs the value.
    pub requirement: ConfigRequirement,
    /// Example input.
    pub placeholder: Option<String>,
    /// Value the plugin uses when none is set.
    pub default_value: Option<String>,
    /// One or two sentences of guidance.
    pub help_text: Option<String>,
    /// `https://` page where the value is obtained.
    pub help_url: Option<String>,
    /// Short numbered steps to obtain the value.
    pub setup_steps: Vec<String>,
}

/// What a browser-session capture reads once the user has logged in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CaptureKind {
    /// The values of the named cookies.
    CookieValue,
    /// The whole `Cookie` request header sent to `cookie_domain`.
    CookieHeader,
    /// One request header seen on requests to `url_prefix`.
    NetworkHeader,
}

impl CaptureKind {
    /// Lowercase wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CookieValue => "cookie_value",
            Self::CookieHeader => "cookie_header",
            Self::NetworkHeader => "network_header",
        }
    }
}

/// An interactive link flow a plugin supports, in its order of preference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthHint {
    /// Authorization code flow returning to a loopback redirect the client
    /// listens on.
    OAuthLoopback {
        /// Path the client should listen on, for example `/callback`.
        default_redirect_path: Option<String>,
        /// The plugin accepts any loopback `redirect_uri` in `begin_link`;
        /// otherwise only the one it is configured with.
        accepts_redirect_uri: bool,
    },
    /// Device authorization flow; `complete_link` answers
    /// `plugin.auth_pending` until the user confirms.
    DeviceCode {
        /// Seconds between polls.
        poll_interval_secs: u64,
    },
    /// The user logs in on the provider's site and the client captures the
    /// session from it.
    BrowserSession {
        /// `https://` page that starts the login.
        login_url: String,
        /// Domain the session cookies belong to.
        cookie_domain: String,
        /// What to capture.
        capture_kind: CaptureKind,
        /// Cookies to capture for [`CaptureKind::CookieValue`]; also the
        /// cookies whose presence marks a finished login.
        cookie_names: Vec<String>,
        /// Header to capture for [`CaptureKind::NetworkHeader`].
        header_name: Option<String>,
        /// Request URL prefix for [`CaptureKind::NetworkHeader`].
        url_prefix: Option<String>,
        /// The login page works inside an embedded web view; when `false`
        /// the client offers the system browser or pasting instead.
        allow_embedded_webview: bool,
        /// Short guidance shown next to the login.
        instructions: String,
    },
    /// The user pastes a token or cookie by hand.
    PasteSecret {
        /// Short guidance shown next to the input.
        instructions: Option<String>,
    },
}

/// How far an operator has set up one provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SetupState {
    /// Turned off by the operator; no process runs.
    Disabled,
    /// Enabled plugin is spawning, handshaking, or restarting.
    Starting,
    /// A required setting is missing.
    NeedsConfig,
    /// Running and usable; the calling user has no linked account.
    Ready,
    /// Running and the calling user has a linked account.
    Linked,
    /// The plugin failed to start or keeps crashing.
    Error,
}

impl SetupState {
    /// Lowercase wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Starting => "starting",
            Self::NeedsConfig => "needs_config",
            Self::Ready => "ready",
            Self::Linked => "linked",
            Self::Error => "error",
        }
    }
}

/// One declared setting with what is stored for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigFieldState {
    /// The declaration.
    pub field: ConfigField,
    /// A value is set in `timbre.toml` or stored by an operator.
    pub is_set: bool,
    /// The value, only for non-secret settings and only for operators.
    pub value: Option<String>,
}

/// Setup view of one configured provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderSetupStatus {
    /// Provider id.
    pub provider: ProviderId,
    /// The plugin is allowed to run.
    pub enabled: bool,
    /// Overall state for the calling user.
    pub state: SetupState,
    /// Declared settings; empty until the plugin has answered `HELLO` once.
    pub fields: Vec<ConfigFieldState>,
    /// Keys of required settings with no value and no default.
    pub missing_required: Vec<String>,
    /// Keys of playback settings with no value and no default.
    pub missing_playback: Vec<String>,
    /// Supported interactive link flows, preferred first.
    pub auth_hints: Vec<AuthHint>,
    /// Public message of the last start failure.
    pub last_error: Option<String>,
}

/// One stored setting change; `None` removes the stored value.
#[derive(Clone, Debug)]
pub struct ConfigChange {
    /// Setting name.
    pub key: String,
    /// New value (never logged), or `None` to remove it.
    pub value: Option<Secret<String>>,
}

/// Operator setup of provider plugins without restarting the server.
pub trait ProviderSetup: Port {
    /// Setup view of every configured provider for the calling principal.
    fn setup_all(&self, ctx: &Ctx) -> BoxFuture<Fallible<Vec<ProviderSetupStatus>>>;

    /// Setup view of one provider; needs `providers.manage`.
    fn setup(&self, ctx: &Ctx, provider: &ProviderId) -> BoxFuture<Fallible<ProviderSetupStatus>>;

    /// Store setting changes encrypted, then restart only this plugin with
    /// them; needs `providers.manage`.
    fn configure(
        &self,
        ctx: &Ctx,
        provider: &ProviderId,
        changes: Vec<ConfigChange>,
    ) -> BoxFuture<Fallible<ProviderSetupStatus>>;

    /// Turn a plugin on (spawn it) or off (stop it); needs
    /// `providers.manage`.
    fn set_enabled(
        &self,
        ctx: &Ctx,
        provider: &ProviderId,
        enabled: bool,
    ) -> BoxFuture<Fallible<ProviderSetupStatus>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_keys_need_the_timbre_prefix_and_skip_host_owned_names() {
        assert!(is_valid_config_key("TIMBRE_APP_ID"));
        assert!(is_valid_config_key("TIMBRE_X2"));
        assert!(is_valid_config_key("TIMBRE_BINARY_QUALITY"));
        for bad in [
            "PATH",
            "SYSTEMROOT",
            "LD_PRELOAD",
            "TIMBRE_",
            "TIMBRE_app",
            "TIMBRE_A-B",
            "TIMBRE_PROXY_URL",
            "TIMBRE_PROVIDER_PROXY",
            "timbre_x",
            "TIMBRE_DOWNLOADER_BIN",
            "TIMBRE_COOKIES_PATH",
            "TIMBRE_HOOK_CMD",
            "TIMBRE_HOOK_EXEC",
        ] {
            assert!(!is_valid_config_key(bad), "{bad}");
        }
        assert!(!is_valid_config_key(&format!("TIMBRE_{}", "A".repeat(60))));
    }

    #[test]
    fn config_values_reject_control_characters_and_empty_text() {
        assert!(is_valid_config_value("abc def"));
        assert!(!is_valid_config_value(""));
        assert!(!is_valid_config_value("a\nb"));
        assert!(!is_valid_config_value("a\0b"));
        assert!(!is_valid_config_value(
            &"x".repeat(MAX_CONFIG_VALUE_BYTES + 1)
        ));
    }

    #[test]
    fn help_urls_must_be_https_with_a_host() {
        assert!(is_https_url("https://developer.example/apps"));
        for bad in [
            "http://developer.example/",
            "https://",
            "https:///x",
            "https://user@host/",
            "javascript:alert(1)",
            "https://a b/",
        ] {
            assert!(!is_https_url(bad), "{bad}");
        }
    }

    #[test]
    fn redirect_uris_must_be_loopback_http_with_a_port() {
        assert!(is_loopback_redirect_uri("http://127.0.0.1:53682/callback"));
        assert!(is_loopback_redirect_uri("http://[::1]:8080/cb?x=1"));
        assert!(is_loopback_redirect_uri("http://127.0.0.1:1"));
        for bad in [
            "https://evil.example/callback",
            "http://localhost:8080/cb",
            "http://127.0.0.1/cb",
            "http://127.0.0.1:0/cb",
            "http://127.0.0.1:99999/cb",
            "http://127.0.0.1.evil.example:80/cb",
            "http://127.0.0.1:80@evil.example/cb",
            "http://127.0.0.1:8080/cb#frag",
            "http://127.0.0.2:8080/cb",
        ] {
            assert!(!is_loopback_redirect_uri(bad), "{bad}");
        }
    }
}
