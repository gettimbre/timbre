//! Wire payload schemas for `timbre-provider-v1` control frames (`HELLO`,
//! `GOAWAY`, `CREDENTIALS_UPDATED`) and kernel descriptor conversion.

use crate::credit::INITIAL_WINDOW;
use crate::failures::{PluginFailure, ProtocolViolation};
use crate::frame::{HELLO_MAGIC, MAX_DATA_FRAME, PROTOCOL_VERSION};
use crate::setup::{WireAuthHint, WireConfigField};
use serde::{Deserialize, Serialize};
use timbre_kernel::entity::{Delivery, ProviderId};
use timbre_kernel::providers::{ProviderAuthKind, ProviderCapability, ProviderDescriptor};
use timbre_kernel::{Fallible, Secret};

/// Maximum UTF-8 byte length permitted for `display_name` in `PluginHello`.
const MAX_DISPLAY_NAME_BYTES: usize = 128;
/// Maximum UTF-8 byte length permitted for `plugin_version` in `PluginHello`.
const MAX_VERSION_BYTES: usize = 64;

/// Host-to-plugin `HELLO` body serialized after the 4-byte `TPV1` magic prefix.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostHello {
    /// Wire protocol version (`1`).
    pub protocol: u32,
    /// Maximum `DATA` frame payload in bytes (`16_384`).
    pub max_data_frame: u32,
    /// Initial per-stream credit window in bytes (`262_144`).
    pub initial_window: u32,
}

impl Default for HostHello {
    fn default() -> Self {
        Self {
            protocol: PROTOCOL_VERSION,
            max_data_frame: MAX_DATA_FRAME,
            initial_window: INITIAL_WINDOW,
        }
    }
}

impl HostHello {
    /// Encode as `TPV1<json>` bytes ready for a `HELLO` frame payload.
    ///
    /// # Errors
    /// Returns `plugin.protocol_error` if fields violate protocol bounds.
    pub fn encode(&self) -> Fallible<Vec<u8>> {
        self.validate()?;
        let json = serde_json::to_vec(self)
            .map_err(|_| PluginFailure::protocol(ProtocolViolation::MalformedPayload))?;
        let mut out = Vec::with_capacity(HELLO_MAGIC.len() + json.len());
        out.extend_from_slice(HELLO_MAGIC);
        out.extend_from_slice(&json);
        Ok(out)
    }

    /// Decode a `TPV1<json>` host `HELLO` payload.
    ///
    /// # Errors
    /// Returns `plugin.protocol_error` on missing magic, bad JSON, or bad bounds.
    pub fn decode(payload: &[u8]) -> Fallible<Self> {
        let json = payload
            .strip_prefix(HELLO_MAGIC)
            .ok_or_else(|| PluginFailure::protocol(ProtocolViolation::BadHelloMagic))?;
        let parsed: Self = serde_json::from_slice(json)
            .map_err(|_| PluginFailure::protocol(ProtocolViolation::MalformedPayload))?;
        parsed.validate()?;
        Ok(parsed)
    }

    fn validate(&self) -> Fallible {
        if self.protocol != PROTOCOL_VERSION {
            return Err(PluginFailure::protocol(
                ProtocolViolation::UnsupportedProtocol(self.protocol),
            ));
        }
        if self.max_data_frame == 0
            || self.max_data_frame > MAX_DATA_FRAME
            || self.initial_window < self.max_data_frame
        {
            return Err(PluginFailure::protocol(ProtocolViolation::MalformedPayload));
        }
        Ok(())
    }
}

/// Wire encoding of [`ProviderAuthKind`] in `PluginHello`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireAuthKind {
    /// No user account required.
    None,
    /// OAuth 2.0 Authorization Code + PKCE.
    OauthPkce,
    /// OAuth 2.0 Device Authorization flow.
    DeviceCode,
    /// Manual token paste.
    TokenPaste,
    /// Imported browser session cookies.
    Cookies,
}

impl From<WireAuthKind> for ProviderAuthKind {
    fn from(kind: WireAuthKind) -> Self {
        match kind {
            WireAuthKind::None => Self::None,
            WireAuthKind::OauthPkce => Self::OAuthPkce,
            WireAuthKind::DeviceCode => Self::OAuthDeviceCode,
            WireAuthKind::TokenPaste => Self::TokenPaste,
            WireAuthKind::Cookies => Self::Cookies,
        }
    }
}

impl From<ProviderAuthKind> for WireAuthKind {
    fn from(kind: ProviderAuthKind) -> Self {
        match kind {
            ProviderAuthKind::None => Self::None,
            ProviderAuthKind::OAuthPkce => Self::OauthPkce,
            ProviderAuthKind::OAuthDeviceCode => Self::DeviceCode,
            ProviderAuthKind::TokenPaste => Self::TokenPaste,
            ProviderAuthKind::Cookies => Self::Cookies,
        }
    }
}

/// Wire encoding of [`Delivery`] in `PluginHello`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireDelivery {
    /// Random-access byte stream.
    Bytes,
    /// Time-seekable stream (`HLS`, radio, live).
    Timed,
    /// Client-side DRM playback ticket.
    ClientDrm,
}

impl From<WireDelivery> for Delivery {
    fn from(delivery: WireDelivery) -> Self {
        match delivery {
            WireDelivery::Bytes => Self::Bytes,
            WireDelivery::Timed => Self::Timed,
            WireDelivery::ClientDrm => Self::ClientDrm,
        }
    }
}

impl From<Delivery> for WireDelivery {
    fn from(delivery: Delivery) -> Self {
        match delivery {
            Delivery::Bytes => Self::Bytes,
            Delivery::Timed => Self::Timed,
            Delivery::ClientDrm => Self::ClientDrm,
        }
    }
}

/// Capability flags declared by a provider plugin in `PluginHello`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginCapability {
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
    /// Plain and synced lyrics (`lyrics`).
    Lyrics,
    /// Album page with tracklist (`album`).
    Album,
    /// Artist page (`artist`).
    Artist,
    /// Related tracks (`related`).
    Related,
    /// Radio / personal wave with feedback (`station`).
    Station,
    /// Likes and playlist edits on the provider account (`library.write`).
    LibraryWrite,
    /// `collections` filtered by `collection_kind`.
    TypedCollections,
    /// Personal stations and generated playlists (`mixes`).
    Mixes,
    /// A capability this host does not know; ignored so newer plugins still load.
    #[serde(other)]
    Unknown,
}

impl PluginCapability {
    /// The kernel capability, `None` for [`PluginCapability::Unknown`].
    pub const fn to_kernel(self) -> Option<ProviderCapability> {
        Some(match self {
            Self::Search => ProviderCapability::Search,
            Self::Fetch => ProviderCapability::Fetch,
            Self::Collections => ProviderCapability::Collections,
            Self::Locate => ProviderCapability::Locate,
            Self::Read => ProviderCapability::Read,
            Self::Timed => ProviderCapability::Timed,
            Self::Lyrics => ProviderCapability::Lyrics,
            Self::Album => ProviderCapability::Album,
            Self::Artist => ProviderCapability::Artist,
            Self::Related => ProviderCapability::Related,
            Self::Station => ProviderCapability::Station,
            Self::LibraryWrite => ProviderCapability::LibraryWrite,
            Self::TypedCollections => ProviderCapability::TypedCollections,
            Self::Mixes => ProviderCapability::Mixes,
            Self::Unknown => return None,
        })
    }
}

/// Plugin-to-host `HELLO` body serialized after the 4-byte `TPV1` magic prefix.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginHello {
    /// Wire protocol version (`1`).
    pub protocol: u32,
    /// Lowercase provider identifier validated against [`ProviderId`].
    pub provider_id: String,
    /// Human-readable provider display name.
    pub display_name: String,
    /// Plugin semantic version string.
    pub plugin_version: String,
    /// Account linking mechanism supported by the plugin.
    pub auth_kind: WireAuthKind,
    /// Delivery classes this plugin can produce.
    pub deliveries: Vec<WireDelivery>,
    /// Operation capabilities advertised by the plugin.
    #[serde(default)]
    pub capabilities: Vec<PluginCapability>,
    /// Upstream hostnames permitted for host-side `edge/fetch` redirects.
    #[serde(default)]
    pub fetch_hosts: Vec<String>,
    /// Search and playback work without a linked account even though
    /// `auth_kind` offers linking.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub account_optional: bool,
    /// Declared settings; read through [`PluginHello::config_fields`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_fields: Vec<WireConfigField>,
    /// Declared link flows; read through [`PluginHello::auth_hints`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth_hints: Vec<WireAuthHint>,
}

impl PluginHello {
    /// Encode as `TPV1<json>` bytes ready for a `HELLO` frame payload.
    ///
    /// # Errors
    /// Returns `plugin.protocol_error` if required fields fail validation.
    pub fn encode(&self) -> Fallible<Vec<u8>> {
        self.validate()?;
        let json = serde_json::to_vec(self)
            .map_err(|_| PluginFailure::protocol(ProtocolViolation::MalformedPayload))?;
        let mut out = Vec::with_capacity(HELLO_MAGIC.len() + json.len());
        out.extend_from_slice(HELLO_MAGIC);
        out.extend_from_slice(&json);
        Ok(out)
    }

    /// Decode a `TPV1<json>` plugin `HELLO` payload and validate its fields.
    ///
    /// # Errors
    /// Returns `plugin.protocol_error` on missing magic, unsupported version,
    /// invalid `provider_id`, or malformed JSON.
    pub fn decode(payload: &[u8]) -> Fallible<Self> {
        let json = payload
            .strip_prefix(HELLO_MAGIC)
            .ok_or_else(|| PluginFailure::protocol(ProtocolViolation::BadHelloMagic))?;
        let parsed: Self = serde_json::from_slice(json)
            .map_err(|_| PluginFailure::protocol(ProtocolViolation::MalformedPayload))?;
        parsed.validate()?;
        Ok(parsed)
    }

    /// Convert a validated `PluginHello` into a kernel [`ProviderDescriptor`].
    ///
    /// # Errors
    /// Returns `plugin.protocol_error` if validation fails.
    pub fn to_descriptor(&self) -> Fallible<ProviderDescriptor> {
        self.validate()?;
        let id = ProviderId::parse(&self.provider_id)
            .map_err(|_| PluginFailure::protocol(ProtocolViolation::MalformedPayload))?;
        let deliveries = self
            .deliveries
            .iter()
            .copied()
            .map(Delivery::from)
            .collect();
        Ok(ProviderDescriptor {
            id,
            display_name: self.display_name.clone(),
            version: self.plugin_version.clone(),
            auth_kind: ProviderAuthKind::from(self.auth_kind),
            deliveries,
            supports_search: self.capabilities.contains(&PluginCapability::Search),
            supports_collections: self.capabilities.contains(&PluginCapability::Collections),
            capabilities: {
                let mut caps: Vec<ProviderCapability> = self
                    .capabilities
                    .iter()
                    .filter_map(|c| c.to_kernel())
                    .collect();
                caps.sort_unstable();
                caps.dedup();
                caps
            },
            account_optional: self.account_optional || self.auth_kind == WireAuthKind::None,
        })
    }

    fn validate(&self) -> Fallible {
        if self.protocol != PROTOCOL_VERSION {
            return Err(PluginFailure::protocol(
                ProtocolViolation::UnsupportedProtocol(self.protocol),
            ));
        }
        ProviderId::parse(&self.provider_id)
            .map_err(|_| PluginFailure::protocol(ProtocolViolation::MalformedPayload))?;
        if self.display_name.is_empty()
            || self.display_name.len() > MAX_DISPLAY_NAME_BYTES
            || self.plugin_version.is_empty()
            || self.plugin_version.len() > MAX_VERSION_BYTES
        {
            return Err(PluginFailure::protocol(ProtocolViolation::MalformedPayload));
        }
        Ok(())
    }
}

/// Optional JSON body of a `GOAWAY` (`0x0A`) frame.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoAwayPayload {
    /// Human-readable drain reason.
    #[serde(default)]
    pub reason: String,
}

/// Wire JSON body of a plugin-initiated `CREDENTIALS_UPDATED` (`0x0B`) frame.
///
/// The credential payload is stored in [`Secret`] so it is never printed in
/// `Debug` output or logs.
#[derive(Clone, Debug)]
pub struct CredentialsUpdate {
    /// Provider-scoped account identifier.
    pub account: String,
    /// Monotonic credential generation for compare-and-swap persistence.
    pub generation: u64,
    /// Updated serialized credential blob (never logged).
    pub credential: Secret<String>,
}

#[derive(Serialize, Deserialize)]
struct WireCredentialsUpdate {
    account: String,
    generation: u64,
    credential: String,
}

impl CredentialsUpdate {
    /// Encode as UTF-8 JSON bytes for a `CREDENTIALS_UPDATED` frame.
    ///
    /// # Errors
    /// Returns `plugin.protocol_error` if JSON encoding fails.
    pub fn encode(&self) -> Fallible<Vec<u8>> {
        let wire = WireCredentialsUpdate {
            account: self.account.clone(),
            generation: self.generation,
            credential: self.credential.expose().clone(),
        };
        serde_json::to_vec(&wire)
            .map_err(|_| PluginFailure::protocol(ProtocolViolation::MalformedPayload))
    }

    /// Decode from UTF-8 JSON bytes of a `CREDENTIALS_UPDATED` frame.
    ///
    /// # Errors
    /// Returns `plugin.protocol_error` when the payload is not valid JSON or
    /// omits required fields.
    pub fn decode(payload: &[u8]) -> Fallible<Self> {
        let wire: WireCredentialsUpdate = serde_json::from_slice(payload)
            .map_err(|_| PluginFailure::protocol(ProtocolViolation::MalformedPayload))?;
        if wire.account.is_empty() {
            return Err(PluginFailure::protocol(ProtocolViolation::MalformedPayload));
        }
        Ok(Self {
            account: wire.account,
            generation: wire.generation,
            credential: Secret::new(wire.credential),
        })
    }
}
