//! Typed `timbre-provider-v1` JSON message payloads.

use crate::setup::{AuthHint, ConfigFieldSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fmt;

/// Wire protocol version spoken by this SDK.
pub const PROTOCOL_VERSION: u32 = 1;

/// Host handshake payload decoded from the host's `TPV1` `Hello` frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostHello {
    /// Wire protocol version (must be `1`).
    pub protocol: u32,
    /// Maximum `Data` frame payload accepted by the host (`<= 16_384`).
    pub max_data_frame: u32,
    /// Initial per-stream flow-control credit in bytes (for example `262_144`).
    pub initial_window: u32,
}

/// Authentication mechanism advertised by a provider plugin in [`PluginHello`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AuthKind {
    /// No user account required.
    #[serde(rename = "none")]
    None,
    /// Browser OAuth 2.0 Authorization Code + PKCE flow.
    #[serde(rename = "oauth_pkce")]
    OAuthPkce,
    /// OAuth 2.0 Device Authorization flow.
    #[serde(rename = "device_code")]
    DeviceCode,
    /// User pastes an API or session token.
    #[serde(rename = "token_paste")]
    TokenPaste,
    /// User imports session cookies.
    #[serde(rename = "cookies")]
    Cookies,
}

/// Audio delivery class advertised by a provider plugin in [`PluginHello`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// Random-access byte stream (`locate` + `read` or HTTP locator).
    Bytes,
    /// Time-seekable encoded audio stream (`timed` or HLS locator).
    Timed,
    /// Client-side CDM decryption ticket (`locate` returning `client_drm`).
    ClientDrm,
}

/// Operation capability flags advertised by a provider plugin in [`PluginHello`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Ephemeral catalog search.
    Search,
    /// Fresh metadata fetch by entity reference.
    Fetch,
    /// User collection / playlist browsing.
    Collections,
    /// Upstream locator resolution (`edge/fetch` HTTP or HLS).
    Locate,
    /// Direct byte-range streaming through plugin `DATA` frames.
    Read,
    /// Time-seekable streaming through plugin `DATA` frames.
    Timed,
    /// Plain and synced lyrics (`lyrics` op).
    Lyrics,
    /// Album page with tracklist (`album` op).
    Album,
    /// Artist page with top tracks, discography and similar artists (`artist` op).
    Artist,
    /// Tracks related to a seed track (`related` op).
    Related,
    /// Radio / personal wave with listening feedback (`station` op).
    Station,
    /// Likes and playlist edits on the provider account (`library.write` op).
    LibraryWrite,
    /// `collections` honours the `collection_kind` parameter.
    TypedCollections,
    /// Personal stations and generated playlists (`mixes` op).
    Mixes,
}

/// Plugin handshake payload encoded in the plugin's `TPV1` `Hello` frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginHello {
    /// Wire protocol version (must be `1`).
    pub protocol: u32,
    /// Validated lowercase provider identifier (for example `"fixture"`, `"alpha"`).
    pub provider_id: String,
    /// Human-readable provider display name.
    pub display_name: String,
    /// Plugin binary version string.
    pub plugin_version: String,
    /// Account linking mechanism supported by this plugin.
    pub auth_kind: AuthKind,
    /// Audio delivery classes this plugin can produce.
    pub deliveries: Vec<Delivery>,
    /// Supported operation capabilities matching the host `PluginCapability` enum.
    #[serde(default)]
    pub capabilities: Vec<Capability>,
    /// Hostnames permitted for host-side `edge/fetch` HTTP/HLS/artwork requests.
    pub fetch_hosts: Vec<String>,
    /// Search and playback work without a linked account even though
    /// `auth_kind` offers linking (linking then adds personal collections).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub account_optional: bool,
    /// Settings read from the environment that an operator can set from a
    /// client; see [`crate::setup`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_fields: Vec<ConfigFieldSpec>,
    /// Interactive link flows, preferred first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth_hints: Vec<AuthHint>,
}

/// Per-user provider account credentials attached to a [`Request`].
///
/// The [`Debug`] implementation redacts `credential` so secrets never leak to
/// logs or panic diagnostics.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountContext {
    /// Stable provider account identifier.
    #[serde(alias = "account")]
    pub id: String,
    /// Monotonic credential generation for compare-and-swap rotation.
    #[serde(alias = "generation")]
    pub version: u64,
    /// Opaque decrypted credential blob managed by the host vault.
    pub credential: String,
}

impl fmt::Debug for AccountContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountContext")
            .field("id", &self.id)
            .field("version", &self.version)
            .field("credential", &"[redacted]")
            .finish()
    }
}

fn default_params() -> Value {
    Value::Object(Map::new())
}

/// Host-to-plugin `Req` frame JSON payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// Operation name (for example `"search"`, `"fetch"`, `"locate"`, `"read"`).
    pub op: String,
    /// Request deadline budget in milliseconds (or Unix epoch ms if `>= 10^12`).
    pub deadline_ms: u64,
    /// Optional linked provider account credentials for the requesting user.
    #[serde(default)]
    pub account: Option<AccountContext>,
    /// Operation-specific JSON parameters object.
    #[serde(default = "default_params")]
    pub params: Value,
}

const fn default_error_status() -> u16 {
    502
}

/// Structured plugin-to-host `Err` frame JSON payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginError {
    /// Stable machine-readable error code (for example `"not_found"`, `"cancelled"`).
    pub code: String,
    /// User-safe error summary.
    pub message: String,
    /// Suggested HTTP status code mapped by the host (clamped to `400..=599`).
    #[serde(default = "default_error_status")]
    pub status: u16,
    /// Whether retrying the request may succeed.
    pub retryable: bool,
}

impl PluginError {
    /// Create a new [`PluginError`] with default HTTP status `502`.
    pub fn new(code: impl Into<String>, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            status: default_error_status(),
            retryable,
        }
    }

    /// Override the suggested HTTP status code on this error.
    #[must_use]
    pub const fn with_status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }

    /// Build a non-retryable `"invalid_request"` (`400`) error.
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new("invalid_request", message, false).with_status(400)
    }

    /// Build a non-retryable `"not_found"` (`404`) error.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("not_found", message, false).with_status(404)
    }

    /// Build a non-retryable `"cancelled"` (`499`) error.
    pub fn cancelled() -> Self {
        Self::new("cancelled", "request cancelled", false).with_status(499)
    }

    /// Build a non-retryable `"unauthorized"` (`401`) error.
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new("unauthorized", message, false).with_status(401)
    }

    /// Build a retryable `"rate_limited"` (`429`) error.
    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self::new("rate_limited", message, true).with_status(429)
    }

    /// Build a retryable `"unavailable"` (`503`) error.
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new("unavailable", message, true).with_status(503)
    }

    /// Build the retryable `"auth_pending"` (`409`) error a device flow's
    /// `account.complete_link` answers until the user confirms.
    pub fn auth_pending() -> Self {
        Self::new("auth_pending", "waiting for the user to confirm", true).with_status(409)
    }

    /// Build the retryable `"auth_slow_down"` (`409`) error asking the client
    /// to poll a device flow less often.
    pub fn auth_slow_down() -> Self {
        Self::new("auth_slow_down", "polling too fast", true).with_status(409)
    }

    /// Build a non-retryable `"config_missing"` (`503`) error for an
    /// operation that needs a setting the operator has not set.
    pub fn config_missing(key: &str) -> Self {
        Self::new("config_missing", format!("{key} is not set"), false).with_status(503)
    }

    /// Build a non-retryable `"internal"` (`500`) error.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("internal", message, false).with_status(500)
    }
}

impl fmt::Display for PluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for PluginError {}

/// Optional JSON payload of a `GoAway` frame.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoAwayPayload {
    /// Human-readable reason the host or plugin is draining.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// JSON payload of a `CredentialsUpdated` (`0x0B`) frame.
///
/// The [`Debug`] implementation redacts `credential`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialsUpdatedPayload {
    /// Provider account identifier whose credential rotated.
    pub account: String,
    /// New monotonic credential generation for host CAS validation.
    pub generation: u64,
    /// Rotated secret credential payload.
    pub credential: String,
}

impl fmt::Debug for CredentialsUpdatedPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialsUpdatedPayload")
            .field("account", &self.account)
            .field("generation", &self.generation)
            .field("credential", &"[redacted]")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_kind_wire_strings_match_protocol_spec() {
        let cases = [
            (AuthKind::None, "\"none\""),
            (AuthKind::OAuthPkce, "\"oauth_pkce\""),
            (AuthKind::DeviceCode, "\"device_code\""),
            (AuthKind::TokenPaste, "\"token_paste\""),
            (AuthKind::Cookies, "\"cookies\""),
        ];
        for (kind, expected) in cases {
            let encoded = serde_json::to_string(&kind).unwrap();
            assert_eq!(encoded, expected);
            let decoded: AuthKind = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, kind);
        }
    }

    #[test]
    fn plugin_hello_and_request_wire_roundtrip() {
        let hello = PluginHello {
            protocol: PROTOCOL_VERSION,
            provider_id: "fixture".to_owned(),
            display_name: "Fixture Provider".to_owned(),
            plugin_version: "0.1.0".to_owned(),
            auth_kind: AuthKind::OAuthPkce,
            deliveries: vec![Delivery::Bytes, Delivery::Timed, Delivery::ClientDrm],
            capabilities: vec![Capability::Search, Capability::Read],
            fetch_hosts: vec!["cdn.fixture.invalid".to_owned()],
            account_optional: false,
            config_fields: vec![ConfigFieldSpec::new("TIMBRE_FIXTURE_TOKEN", "Token").secret()],
            auth_hints: vec![AuthHint::PasteSecret { instructions: None }],
        };
        let encoded = serde_json::to_string(&hello).unwrap();
        let decoded: PluginHello = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, hello);

        let raw_req =
            r#"{"op":"search","deadline_ms":5000,"account":null,"params":{"query":"hi"}}"#;
        let req: Request = serde_json::from_str(raw_req).unwrap();
        assert_eq!(req.op, "search");
        assert_eq!(req.deadline_ms, 5000);
        assert!(req.account.is_none());
        assert_eq!(req.params["query"], "hi");

        // Accept host `PluginAccount` field names (`account`, `generation`) as well as (`id`, `version`).
        let host_req = r#"{"op":"fetch","deadline_ms":3000,"account":{"account":"acct-1","generation":7,"credential":"tok"},"params":{}}"#;
        let parsed: Request = serde_json::from_str(host_req).unwrap();
        let acct = parsed.account.unwrap();
        assert_eq!(acct.id, "acct-1");
        assert_eq!(acct.version, 7);
        assert_eq!(acct.credential, "tok");
    }

    #[test]
    fn account_and_credential_update_redact_secrets_in_debug() {
        let acct = AccountContext {
            id: "u1".to_owned(),
            version: 3,
            credential: "super-secret-token".to_owned(),
        };
        assert!(!format!("{acct:?}").contains("super-secret-token"));

        let update = CredentialsUpdatedPayload {
            account: "u1".to_owned(),
            generation: 4,
            credential: "rotated-secret-token".to_owned(),
        };
        assert!(!format!("{update:?}").contains("rotated-secret-token"));
    }
}
