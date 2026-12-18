//! Wire shapes of provider setup: declared settings, link flows, and the
//! `/api/v1/providers/{provider}/config` and `/enabled` bodies.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use timbre_kernel::Secret;
use timbre_kernel::providers::{AuthHint, ConfigChange, ConfigFieldState, ProviderSetupStatus};

/// One declared setting with what is stored for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ConfigFieldWire {
    /// Environment variable name (`TIMBRE_*`).
    pub key: String,
    /// Form label.
    pub label: String,
    /// Mask the input; the value is never returned.
    pub secret: bool,
    /// `"required"`, `"playback"` or `"optional"`.
    pub requirement: &'static str,
    /// Example input.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// Value the plugin uses when none is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    /// Guidance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help_text: Option<String>,
    /// `https://` page where the value is obtained.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help_url: Option<String>,
    /// Steps to obtain the value.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub setup_steps: Vec<String>,
    /// A value is set in `timbre.toml` or stored.
    pub is_set: bool,
    /// The value; only for non-secret settings and only for callers with
    /// `providers.manage`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

/// One interactive link flow, preferred first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthHintWire {
    /// Authorization code flow returning to a loopback `redirect_uri`.
    OauthLoopback {
        /// Path to listen on.
        #[serde(skip_serializing_if = "Option::is_none")]
        default_redirect_path: Option<String>,
        /// Any loopback port is accepted.
        accepts_redirect_uri: bool,
    },
    /// Device authorization flow.
    DeviceCode {
        /// Seconds between `link/complete` polls.
        poll_interval_secs: u64,
    },
    /// Login on the provider's site, captured by the client.
    BrowserSession {
        /// Login page.
        login_url: String,
        /// Cookie domain.
        cookie_domain: String,
        /// `"cookie_value"`, `"cookie_header"` or `"network_header"`.
        capture_kind: &'static str,
        /// Cookies to capture or wait for.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        cookie_names: Vec<String>,
        /// Header to capture.
        #[serde(skip_serializing_if = "Option::is_none")]
        header_name: Option<String>,
        /// Request URL prefix for the header.
        #[serde(skip_serializing_if = "Option::is_none")]
        url_prefix: Option<String>,
        /// The login page works in an embedded web view.
        allow_embedded_webview: bool,
        /// Guidance.
        instructions: String,
    },
    /// Manual paste.
    PasteSecret {
        /// Guidance.
        #[serde(skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
}

/// Setup fields of one provider, flattened into its `GET /api/v1/providers`
/// entry and returned by the config endpoints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProviderSetupWire {
    /// The plugin is allowed to run.
    pub enabled: bool,
    /// `"disabled"`, `"starting"`, `"needs_config"`, `"ready"`, `"linked"` or `"error"`.
    pub setup_state: &'static str,
    /// Declared settings; empty until the plugin has answered once.
    pub config_fields: Vec<ConfigFieldWire>,
    /// Required settings with no value and no default.
    pub missing_required_config: Vec<String>,
    /// Settings playback needs that have no value and no default.
    pub missing_playback_config: Vec<String>,
    /// Supported link flows, preferred first.
    pub auth_hints: Vec<AuthHintWire>,
    /// Last start failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Response of the config and enabled endpoints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProviderConfigWire {
    /// Provider id.
    pub id: String,
    /// Setup fields.
    #[serde(flatten)]
    pub setup: ProviderSetupWire,
}

/// Body of `PUT /api/v1/providers/{provider}/config`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigPutRequest {
    /// New values by key; `null` or `""` removes the stored value.
    pub values: BTreeMap<String, Option<String>>,
}

impl fmt::Debug for ConfigPutRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigPutRequest")
            .field("keys", &self.values.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl ConfigPutRequest {
    /// Kernel changes, each value wrapped in [`Secret`].
    pub fn into_changes(self) -> Vec<ConfigChange> {
        self.values
            .into_iter()
            .map(|(key, value)| ConfigChange {
                key,
                value: value.map(Secret::new),
            })
            .collect()
    }
}

/// Body of `POST /api/v1/providers/{provider}/enabled`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnabledRequest {
    /// Turn the plugin on or off.
    pub enabled: bool,
}

fn field_wire(state: ConfigFieldState) -> ConfigFieldWire {
    let field = state.field;
    ConfigFieldWire {
        key: field.key,
        label: field.label,
        secret: field.secret,
        requirement: field.requirement.as_str(),
        placeholder: field.placeholder,
        default_value: field.default_value,
        help_text: field.help_text,
        help_url: field.help_url,
        setup_steps: field.setup_steps,
        is_set: state.is_set,
        value: if field.secret { None } else { state.value },
    }
}

fn hint_wire(hint: AuthHint) -> AuthHintWire {
    match hint {
        AuthHint::OAuthLoopback {
            default_redirect_path,
            accepts_redirect_uri,
        } => AuthHintWire::OauthLoopback {
            default_redirect_path,
            accepts_redirect_uri,
        },
        AuthHint::DeviceCode { poll_interval_secs } => {
            AuthHintWire::DeviceCode { poll_interval_secs }
        }
        AuthHint::BrowserSession {
            login_url,
            cookie_domain,
            capture_kind,
            cookie_names,
            header_name,
            url_prefix,
            allow_embedded_webview,
            instructions,
        } => AuthHintWire::BrowserSession {
            login_url,
            cookie_domain,
            capture_kind: capture_kind.as_str(),
            cookie_names,
            header_name,
            url_prefix,
            allow_embedded_webview,
            instructions,
        },
        AuthHint::PasteSecret { instructions } => AuthHintWire::PasteSecret { instructions },
    }
}

/// Convert a kernel [`ProviderSetupStatus`] into its wire fields.
pub fn provider_setup_wire(status: ProviderSetupStatus) -> ProviderSetupWire {
    ProviderSetupWire {
        enabled: status.enabled,
        setup_state: status.state.as_str(),
        config_fields: status.fields.into_iter().map(field_wire).collect(),
        missing_required_config: status.missing_required,
        missing_playback_config: status.missing_playback,
        auth_hints: status.auth_hints.into_iter().map(hint_wire).collect(),
        last_error: status.last_error,
    }
}

/// Convert a kernel [`ProviderSetupStatus`] into the config response.
pub fn provider_config_wire(status: ProviderSetupStatus) -> ProviderConfigWire {
    ProviderConfigWire {
        id: status.provider.as_str().to_owned(),
        setup: provider_setup_wire(status),
    }
}

/// Poll interval of the device flow among `hints`.
pub fn device_poll_secs(hints: &[AuthHint]) -> Option<u64> {
    hints.iter().find_map(|hint| match hint {
        AuthHint::DeviceCode { poll_interval_secs } => Some(*poll_interval_secs),
        _ => None,
    })
}
