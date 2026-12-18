//! Settings and interactive link flows a plugin declares in [`PluginHello`].
//!
//! The host stores operator-entered values encrypted and passes them to the
//! plugin as environment variables when it spawns it, so a plugin reads its
//! settings with [`std::env::var`] and must answer `HELLO` even when they are
//! missing.
//!
//! [`PluginHello`]: crate::PluginHello

use serde::{Deserialize, Serialize};

/// Settings the host sets on its own and never accepts as a declared field.
pub const RESERVED_CONFIG_KEYS: &[&str] = &["TIMBRE_PROXY_URL", "TIMBRE_PROVIDER_PROXY"];

/// Settings ending in one of these name a program or file to run or load;
/// the host takes them from `timbre.toml` only and never offers them in setup.
const RESERVED_CONFIG_SUFFIXES: &[&str] = &["_BIN", "_PATH", "_CMD", "_EXEC"];

/// Whether `key` may name a declared setting: `TIMBRE_` followed by
/// upper-case ASCII letters, digits and underscores, at most 64 bytes, not in
/// [`RESERVED_CONFIG_KEYS`] and not ending in `_BIN`, `_PATH`, `_CMD` or
/// `_EXEC`. The host drops other fields.
pub fn is_valid_config_key(key: &str) -> bool {
    let Some(rest) = key.strip_prefix("TIMBRE_") else {
        return false;
    };
    !rest.is_empty()
        && key.len() <= 64
        && rest
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && !RESERVED_CONFIG_KEYS.contains(&key)
        && !RESERVED_CONFIG_SUFFIXES.iter().any(|s| key.ends_with(s))
}

/// How much the plugin needs one setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigRequirement {
    /// Nothing works without it; the host reports `needs_config`.
    Required,
    /// Browsing works; playback needs it.
    Playback,
    /// Tuning only.
    #[default]
    Optional,
}

/// One setting the plugin reads from its environment.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFieldSpec {
    /// Environment variable name, valid per [`is_valid_config_key`].
    pub key: String,
    /// Short label for a form.
    pub label: String,
    /// Mask the input; the host never returns the stored value.
    #[serde(default)]
    pub secret: bool,
    /// How much the plugin needs the value.
    #[serde(default)]
    pub requirement: ConfigRequirement,
    /// Example input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// Value the plugin uses when none is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    /// One or two sentences of guidance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help_text: Option<String>,
    /// `https://` page where the value is obtained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help_url: Option<String>,
    /// Short steps to obtain the value, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub setup_steps: Vec<String>,
}

impl ConfigFieldSpec {
    /// An optional, non-secret setting.
    pub fn new(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            ..Self::default()
        }
    }

    /// Mark the setting secret.
    #[must_use]
    pub const fn secret(mut self) -> Self {
        self.secret = true;
        self
    }

    /// Set how much the plugin needs the setting.
    #[must_use]
    pub const fn requirement(mut self, requirement: ConfigRequirement) -> Self {
        self.requirement = requirement;
        self
    }

    /// Set the guidance text.
    #[must_use]
    pub fn help(mut self, text: impl Into<String>) -> Self {
        self.help_text = Some(text.into());
        self
    }

    /// Set the `https://` page where the value is obtained.
    #[must_use]
    pub fn help_url(mut self, url: impl Into<String>) -> Self {
        self.help_url = Some(url.into());
        self
    }

    /// Set the steps to obtain the value.
    #[must_use]
    pub fn steps<I, S>(mut self, steps: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.setup_steps = steps.into_iter().map(Into::into).collect();
        self
    }
}

/// What a browser-session capture reads once the user has logged in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureKind {
    /// The values of `cookie_names`, joined as `name=value; ...`.
    CookieValue,
    /// The whole `Cookie` request header sent to `cookie_domain`.
    CookieHeader,
    /// The `header_name` request header seen on a request to `url_prefix`.
    NetworkHeader,
}

/// An interactive link flow, listed in the plugin's order of preference.
///
/// Whatever the flow captures is sent unchanged as `secret` to
/// `account.complete_link` with `method` set to the flow's `kind`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthHint {
    /// Authorization code flow returning to a loopback `redirect_uri` the
    /// client listens on. `account.begin_link` receives it as
    /// `params.redirect_uri` and must put it in the authorization URL.
    OauthLoopback {
        /// Path the client should listen on, for example `/callback`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_redirect_path: Option<String>,
        /// Any loopback port works; otherwise only the configured URI does.
        #[serde(default)]
        accepts_redirect_uri: bool,
    },
    /// Device authorization flow. `account.complete_link` answers
    /// [`PluginError::auth_pending`] until the user confirms and
    /// [`PluginError::auth_slow_down`] when polled too fast.
    ///
    /// [`PluginError::auth_pending`]: crate::PluginError::auth_pending
    /// [`PluginError::auth_slow_down`]: crate::PluginError::auth_slow_down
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
        /// Cookies to capture; their presence also marks a finished login.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        cookie_names: Vec<String>,
        /// Header to capture for [`CaptureKind::NetworkHeader`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        header_name: Option<String>,
        /// Request URL prefix for [`CaptureKind::NetworkHeader`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url_prefix: Option<String>,
        /// The login page works inside an embedded web view; `false` makes
        /// the client offer the system browser or pasting instead.
        #[serde(default = "default_true")]
        allow_embedded_webview: bool,
        /// Short guidance shown next to the login.
        #[serde(default)]
        instructions: String,
    },
    /// The user pastes a token or cookie by hand.
    PasteSecret {
        /// Short guidance shown next to the input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
}

const fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_keys_follow_the_host_rule() {
        assert!(is_valid_config_key("TIMBRE_APP_SECRET"));
        for bad in [
            "PATH",
            "LD_PRELOAD",
            "TIMBRE_",
            "TIMBRE_lower",
            "TIMBRE_PROXY_URL",
            "TIMBRE_PROVIDER_PROXY",
            "TIMBRE_TOOL_BIN",
            "TIMBRE_STORE_PATH",
        ] {
            assert!(!is_valid_config_key(bad), "{bad}");
        }
    }

    #[test]
    fn auth_hints_use_the_documented_wire_shape() {
        let hints = vec![
            AuthHint::OauthLoopback {
                default_redirect_path: Some("/callback".to_owned()),
                accepts_redirect_uri: true,
            },
            AuthHint::DeviceCode {
                poll_interval_secs: 5,
            },
            AuthHint::PasteSecret { instructions: None },
        ];
        let json = serde_json::to_string(&hints).unwrap();
        assert_eq!(
            json,
            r#"[{"kind":"oauth_loopback","default_redirect_path":"/callback","accepts_redirect_uri":true},{"kind":"device_code","poll_interval_secs":5},{"kind":"paste_secret"}]"#
        );
        let session: AuthHint = serde_json::from_str(
            r#"{"kind":"browser_session","login_url":"https://login.example/","cookie_domain":".example","capture_kind":"cookie_value","cookie_names":["sid"]}"#,
        )
        .unwrap();
        assert_eq!(
            session,
            AuthHint::BrowserSession {
                login_url: "https://login.example/".to_owned(),
                cookie_domain: ".example".to_owned(),
                capture_kind: CaptureKind::CookieValue,
                cookie_names: vec!["sid".to_owned()],
                header_name: None,
                url_prefix: None,
                allow_embedded_webview: true,
                instructions: String::new(),
            }
        );
    }

    #[test]
    fn a_field_without_optional_keys_decodes_as_optional_and_public() {
        let field: ConfigFieldSpec =
            serde_json::from_str(r#"{"key":"TIMBRE_X","label":"X"}"#).unwrap();
        assert_eq!(field, ConfigFieldSpec::new("TIMBRE_X", "X"));
        let secret = ConfigFieldSpec::new("TIMBRE_S", "S")
            .secret()
            .requirement(ConfigRequirement::Playback);
        assert_eq!(
            serde_json::to_string(&secret).unwrap(),
            r#"{"key":"TIMBRE_S","label":"S","secret":true,"requirement":"playback"}"#
        );
    }
}
