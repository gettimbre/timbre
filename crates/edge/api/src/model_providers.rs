//! `/api/v1/providers` wire request/response DTOs and kernel conversions.

use crate::model_meta::{ItemMetaWire, item_meta_wire};
use crate::model_provider_setup::ProviderSetupWire;
use serde::{Deserialize, Serialize};
use std::fmt;
use timbre_kernel::Secret;
use timbre_kernel::entity::ArtistCreditRef;
use timbre_kernel::providers::{
    LinkCompletion, LinkStart, ProviderAuthKind, ProviderItem, ProviderStatus,
};

/// Response for `GET /api/v1/providers`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProvidersListWire {
    /// Status of every configured external provider for the calling user.
    pub providers: Vec<ProviderStatusWire>,
}

/// Status of one configured external provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent JSON flags of the public wire shape"
)]
pub struct ProviderStatusWire {
    /// Lowercase provider identifier (for example `"sc"`, `"sp"`, `"fixture"`).
    pub id: String,
    /// Human-readable display name.
    pub display_name: String,
    /// Plugin version string.
    pub version: String,
    /// Supported account linking mechanism.
    pub auth_kind: &'static str,
    /// Audio delivery classes produced by this provider.
    pub deliveries: Vec<&'static str>,
    /// Whether catalog search is supported.
    pub supports_search: bool,
    /// Whether remote playlist/collection browsing is supported.
    pub supports_collections: bool,
    /// Every operation the plugin advertises.
    pub capabilities: Vec<&'static str>,
    /// Browsing and playback work without linking an account.
    pub account_optional: bool,
    /// Current supervisor health (`"ready"`, `"starting"`, `"degraded"`, `"failed"`).
    pub health: &'static str,
    /// Runtime health state (`"healthy"`, `"degraded"`, `"auth_expired"`, `"ip_blocked"`).
    pub health_state: &'static str,
    /// Human-safe degradation explanation when `health_state != "healthy"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
    /// Seconds until the circuit breaker allows a half-open recovery probe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    /// Whether the calling user has a linked account in the vault.
    pub account_linked: bool,
    /// Non-secret display name of the linked account, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_display: Option<String>,
    /// Setup fields; absent when the server runs without provider setup.
    #[serde(flatten)]
    pub setup: Option<ProviderSetupWire>,
}

/// Optional JSON request body for `POST /api/v1/providers/{provider}/link`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeginLinkRequest {
    /// Optional auth flow variant (`"oauth_pkce"`, `"device_code"`, `"token"`).
    #[serde(default)]
    pub method: Option<String>,
    /// Loopback URI the client listens on for an authorization code flow
    /// (`http://127.0.0.1:<port>/...` or `http://[::1]:<port>/...`).
    #[serde(default)]
    pub redirect_uri: Option<String>,
}

/// First step returned by `POST /api/v1/providers/{provider}/link`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LinkStartWire {
    /// Direct the user's browser to `url` with CSRF `state`.
    OauthUrl {
        /// Provider authorization URL.
        url: String,
        /// Opaque CSRF state echoed back in `complete_link`.
        state: String,
    },
    /// Display `user_code` and `verification_url` to the user.
    DeviceCode {
        /// Verification page URL.
        verification_url: String,
        /// Short code entered by the user.
        user_code: String,
        /// Lifetime in seconds.
        expires_in_secs: u64,
        /// Opaque token passed back in `complete_link`.
        poll_token: String,
    },
    /// Prompt the user to paste an API/OAuth token.
    TokenPrompt {
        /// Short guidance text.
        instructions: String,
    },
}

/// Secret JSON request body for `POST /api/v1/providers/{provider}/link/complete`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompleteLinkRequest {
    /// Auth method identifier (`"oauth_pkce"`, `"device_code"`, `"token"`).
    pub method: String,
    /// Authorization code, poll token, or pasted token (never printed).
    pub secret: String,
    /// Optional CSRF state or PKCE verifier reference.
    #[serde(default)]
    pub state: Option<String>,
}

impl fmt::Debug for CompleteLinkRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompleteLinkRequest")
            .field("method", &self.method)
            .field("secret", &timbre_kernel::REDACTED)
            .field("state", &self.state)
            .finish()
    }
}

impl CompleteLinkRequest {
    /// Convert into the kernel [`LinkCompletion`] wrapping `secret` in [`Secret`].
    pub fn into_kernel(self) -> LinkCompletion {
        LinkCompletion {
            method: self.method,
            secret: Secret::new(self.secret),
            state: self.state,
        }
    }
}

/// Inline artist credit on a remote provider item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProviderArtistWire {
    /// Wire entity identifier for the artist.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Credit role (`main`, `featured`, `remixer`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

/// Wire representation of one ephemeral remote [`ProviderItem`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ProviderItemWire {
    /// Wire entity reference (`<provider>~<native>`).
    pub id: String,
    /// Entity kind (`"track"`, `"album"`, `"artist"`, `"playlist"`).
    pub kind: &'static str,
    /// Display title.
    pub title: String,
    /// Inline credited artists.
    pub artists: Vec<ProviderArtistWire>,
    /// Parent album wire id when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_ref: Option<String>,
    /// Parent album title when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_name: Option<String>,
    /// Duration in milliseconds when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// ISRC when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// Opaque server-hashed artwork id (`pa~<32-hex>`), when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub art_id: Option<String>,
    /// Explicit content flag when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit: Option<bool>,
    /// Track number when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_number: Option<u32>,
    /// Disc number when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disc_number: Option<u32>,
    /// Release year when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    /// Audio delivery class (`"bytes"`, `"timed"`, `"client_drm"`).
    pub delivery: &'static str,
    /// Playable format hints when reported.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub playable_formats: Vec<String>,
    /// Upstream liked state for this account.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_liked: Option<bool>,
    /// Account storefront / region.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Extended metadata keys.
    #[serde(flatten)]
    pub meta: ItemMetaWire,
}

/// Response for `GET /api/v1/providers/{provider}/search`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ProviderSearchWire {
    /// Matching ephemeral items.
    pub items: Vec<ProviderItemWire>,
    /// Zero-based offset applied.
    pub offset: usize,
    /// Requested page size limit.
    pub limit: usize,
    /// Whether more pages remain.
    pub has_more: bool,
    /// Next continuation cursor, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Optional non-fatal degradation notice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degraded: Option<String>,
}

/// Convert a kernel [`ProviderStatus`] into its wire representation.
pub fn provider_status_wire(status: ProviderStatus) -> ProviderStatusWire {
    let auth_kind = match status.descriptor.auth_kind {
        ProviderAuthKind::None => "none",
        ProviderAuthKind::OAuthPkce => "oauth_pkce",
        ProviderAuthKind::OAuthDeviceCode => "device_code",
        ProviderAuthKind::TokenPaste => "token_paste",
        ProviderAuthKind::Cookies => "cookies",
    };
    ProviderStatusWire {
        id: status.descriptor.id.as_str().to_owned(),
        display_name: status.descriptor.display_name,
        version: status.descriptor.version,
        auth_kind,
        deliveries: status
            .descriptor
            .deliveries
            .into_iter()
            .map(timbre_kernel::entity::Delivery::as_str)
            .collect(),
        supports_search: status.descriptor.supports_search,
        supports_collections: status.descriptor.supports_collections,
        capabilities: status
            .descriptor
            .capabilities
            .iter()
            .map(|c| c.as_str())
            .collect(),
        account_optional: status.descriptor.account_optional,
        health: status.health.as_str(),
        health_state: status.health_state.as_str(),
        degraded_reason: status.degraded_reason,
        retry_after_secs: status.retry_after_secs,
        account_linked: status.account_linked,
        account_display: status.account_display,
        setup: None,
    }
}

/// Convert a kernel [`LinkStart`] into its wire representation.
pub fn link_start_wire(start: LinkStart) -> LinkStartWire {
    match start {
        LinkStart::OAuthUrl { url, state } => LinkStartWire::OauthUrl { url, state },
        LinkStart::DeviceCode {
            verification_url,
            user_code,
            expires_in_secs,
            poll_token,
        } => LinkStartWire::DeviceCode {
            verification_url,
            user_code,
            expires_in_secs,
            poll_token,
        },
        LinkStart::TokenPrompt { instructions } => LinkStartWire::TokenPrompt { instructions },
    }
}

/// Convert a kernel [`ProviderItem`] into its wire representation.
pub fn provider_item_wire(item: ProviderItem) -> ProviderItemWire {
    let s = item.snapshot;
    ProviderItemWire {
        id: item.entity_ref.encode_wire(),
        kind: item.entity_ref.kind.as_str(),
        title: s.title,
        artists: s
            .artists
            .into_iter()
            .map(|ArtistCreditRef { id, name, role }| ProviderArtistWire { id, name, role })
            .collect(),
        album_ref: s.album_ref,
        album_name: s.album_name,
        duration_ms: s.duration_ms,
        isrc: s.isrc,
        art_id: s.art_id,
        explicit: s.explicit,
        track_number: s.track_number,
        disc_number: s.disc_number,
        year: s.year,
        delivery: item.delivery.as_str(),
        playable_formats: s.playable_formats,
        provider_liked: s.provider_liked,
        region: s.region,
        meta: item_meta_wire(s.meta),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use timbre_kernel::entity::{Delivery, ProviderId};
    use timbre_kernel::providers::{ProviderDescriptor, ProviderHealth, ProviderHealthState};

    fn base_status() -> ProviderStatus {
        ProviderStatus {
            descriptor: ProviderDescriptor {
                id: ProviderId::parse("ytm").expect("id"),
                display_name: "YouTube Music".to_owned(),
                version: "0.2.0".to_owned(),
                auth_kind: ProviderAuthKind::Cookies,
                deliveries: vec![Delivery::Bytes],
                supports_search: true,
                supports_collections: true,
                capabilities: Vec::new(),
                account_optional: false,
            },
            health: ProviderHealth::Ready,
            health_state: ProviderHealthState::Healthy,
            degraded_reason: None,
            retry_after_secs: None,
            account_linked: true,
            account_display: Some("alice".to_owned()),
        }
    }

    #[test]
    fn provider_status_wire_health_fields_are_additive_and_backward_compatible() {
        let healthy = serde_json::to_string(&provider_status_wire(base_status())).expect("json");
        assert!(healthy.contains(r#""health":"ready""#), "{healthy}");
        assert!(healthy.contains(r#""health_state":"healthy""#), "{healthy}");
        assert!(!healthy.contains("degraded_reason"), "{healthy}");
        assert!(!healthy.contains("retry_after_secs"), "{healthy}");

        let mut degraded = base_status();
        degraded.health_state = ProviderHealthState::AuthExpired;
        degraded.degraded_reason = Some("authentication expired; re-login required".to_owned());
        degraded.retry_after_secs = Some(300);
        let degraded_json = serde_json::to_string(&provider_status_wire(degraded)).expect("json");
        assert!(
            degraded_json.contains(r#""health":"ready""#),
            "{degraded_json}"
        );
        assert!(
            degraded_json.contains(r#""health_state":"auth_expired""#),
            "{degraded_json}"
        );
        assert!(
            degraded_json
                .contains(r#""degraded_reason":"authentication expired; re-login required""#),
            "{degraded_json}"
        );
        assert!(
            degraded_json.contains(r#""retry_after_secs":300"#),
            "{degraded_json}"
        );
    }
}
