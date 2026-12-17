//! Ephemeral external music provider ports ([`Providers`], [`RemoteArtwork`])
//! and unified audio delivery primitives ([`ByteSource`], [`TimedStream`],
//! [`ClientDrmTicket`], [`Opened`]).

use crate::artwork::Image;
use crate::entity::{
    AccountView, ArtHash, Delivery, EntityRef, EntitySnapshot, ProviderId, SnapshotScope,
};
use crate::http::Chunks;
use crate::identity::UserName;
use crate::media::{AssetValidator, ByteSpan};
use crate::page::{Page, PageRequest};
use crate::{BoxFuture, Ctx, Fallible, Port, Secret};
use std::pin::Pin;
use std::time::Duration;

mod discovery;
mod fallback;
mod setup;
mod unified_search;
pub use discovery::*;
pub use fallback::*;
pub use setup::*;
pub use unified_search::*;

/// Metadata describing a random-access [`ByteSource`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceMeta {
    /// Exact byte length of the stream.
    pub size: u64,
    /// Canonical container identifier (for example `"flac"`, `"ogg"`, `"webm"`, `"mp4"`).
    pub container: String,
    /// Canonical codec identifier (for example `"flac"`, `"vorbis"`, `"opus"`, `"aac"`, `"mp3"`).
    pub codec: String,
    /// Wire MIME type (for example `"audio/ogg"`, `"audio/webm"`).
    pub mime: String,
    /// Server-minted strong validator (`ETag`) derived from `(entity, format, size)`.
    pub validator: AssetValidator,
    /// Format identifier pinned across locator refreshes.
    pub format_id: String,
    /// Audio bitrate in kbps when known.
    pub bitrate_kbps: Option<u32>,
    /// Sample rate in Hz when known.
    pub sample_rate: Option<u32>,
    /// Channel count when known.
    pub channels: Option<u8>,
    /// Bits per sample when meaningful.
    pub bit_depth: Option<u8>,
    /// Playing duration when known.
    pub duration: Duration,
}

/// Random-access byte source backing both local files and remote `Bytes`
/// streams (progressive HTTP locators or plugin-streamed random-access reads).
///
/// Because [`ByteSource::read`] returns a `'static` [`BoxFuture`],
/// implementations must keep shared state behind `Arc` internally.
pub trait ByteSource: Send + Sync {
    /// Immutable metadata inspected when opening the source.
    fn meta(&self) -> &SourceMeta;

    /// Stream the inclusive byte range `span`.
    fn read(
        &self,
        ctx: &Ctx,
        span: ByteSpan,
    ) -> BoxFuture<Fallible<Pin<Box<dyn Chunks + Send + Sync>>>>;
}

/// Time-seekable encoded audio stream (HLS playlists, Internet radio, live).
pub struct TimedStream {
    /// Wire MIME type.
    pub mime: String,
    /// Canonical container identifier.
    pub container: String,
    /// Canonical codec identifier.
    pub codec: String,
    /// Exact playback start offset reported in `X-Timbre-Start-Ms`.
    pub actual_start: Duration,
    /// Optional total duration (`None` for live radio).
    pub duration: Option<Duration>,
    /// Whether seeking via `offset_ms` is supported.
    pub seekable: bool,
    /// Encoded audio chunk stream.
    pub body: Pin<Box<dyn Chunks + Send + Sync>>,
}

/// Playback ticket for client-side CDM decryption.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientDrmTicket {
    /// DRM scheme identifier (for example `"fixture_cdm"`).
    pub scheme: String,
    /// Storefront / region code (for example `"us"`).
    pub storefront: String,
    /// Provider catalog identifier passed to the client CDM host.
    pub catalog_id: String,
}

/// Opened audio delivery handle returned by [`Providers::open`].
pub enum Opened {
    /// Random-access byte stream served through `/api/v1/stream/{id}` Range.
    Bytes(Box<dyn ByteSource>),
    /// Time-seekable encoded stream served with `X-Timbre-Start-Ms`.
    Timed(TimedStream),
    /// Client-side DRM ticket (`409 stream.client_drm` on server byte endpoints).
    ClientDrm(ClientDrmTicket),
}

/// Lightweight metadata response returned by [`Providers::probe_head`] for
/// `HEAD` requests without starting an upstream audio transfer or taking a
/// stream read permit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamHead {
    /// Random-access byte source metadata (including cached `size` for `Content-Length`).
    Bytes(SourceMeta),
    /// Time-seekable encoded stream headers (no `Content-Length`, no `X-Timbre-Start-Ms`).
    Timed {
        /// Wire MIME type.
        mime: String,
        /// Canonical container identifier.
        container: String,
        /// Canonical codec identifier.
        codec: String,
        /// Optional total duration.
        duration: Option<Duration>,
        /// Whether seeking via `offset_ms` is supported.
        seekable: bool,
    },
    /// Client-side DRM ticket (`409 stream.client_drm`).
    ClientDrm(ClientDrmTicket),
}

/// Preferred container/codec pair advertised during remote locator negotiation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatPref {
    /// Canonical container (for example `"webm"`, `"mp4"`, `"ogg"`, `"mp3"`, `"flac"`).
    pub container: String,
    /// Canonical codec (for example `"opus"`, `"aac"`, `"vorbis"`, `"mp3"`, `"flac"`).
    pub codec: String,
    /// Optional bitrate ceiling in kbps.
    pub max_bitrate_kbps: Option<u32>,
}

/// Authentication mechanism supported by a music provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProviderAuthKind {
    /// No user account required (or optional public search).
    None,
    /// Browser OAuth 2.0 Authorization Code + PKCE flow.
    OAuthPkce,
    /// OAuth 2.0 Device Authorization flow.
    OAuthDeviceCode,
    /// User pastes an API/OAuth token.
    TokenPaste,
    /// User imports session cookies.
    Cookies,
}

/// Runtime supervisor health of one provider plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProviderHealth {
    /// Handshake succeeded and health checks pass.
    Ready,
    /// Plugin process is spawning or warming up.
    Starting,
    /// Recent crashes/timeouts tripped backoff; serving degraded status.
    Degraded,
    /// Crash loop exceeded threshold; operator intervention required.
    Failed,
    /// Turned off by the operator; no process runs.
    Disabled,
}

impl ProviderHealth {
    /// Lowercase wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Starting => "starting",
            Self::Degraded => "degraded",
            Self::Failed => "failed",
            Self::Disabled => "disabled",
        }
    }
}

/// Live status of one registered provider for a requesting user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderStatus {
    /// Static plugin descriptor.
    pub descriptor: ProviderDescriptor,
    /// Current supervisor health.
    pub health: ProviderHealth,
    /// Whether `user` currently has a linked account in the vault.
    pub account_linked: bool,
    /// Non-secret display label for the linked account when present.
    pub account_display: Option<String>,
}

/// First step returned by `POST /api/v1/providers/{p}/link`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkStart {
    /// Direct the user's browser to `url` with CSRF `state`.
    OAuthUrl {
        /// Provider authorization URL.
        url: String,
        /// Opaque CSRF state echoed back in `complete_link`.
        state: String,
    },
    /// Show the user `user_code` and `verification_url`.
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
    /// Prompt the user to paste a token or credential.
    TokenPrompt {
        /// Short user-facing guidance.
        instructions: String,
    },
}

/// Secret completion payload sent to `POST /api/v1/providers/{p}/link/complete`.
#[derive(Clone, Debug)]
pub struct LinkCompletion {
    /// Auth method identifier (`"oauth_pkce"`, `"device_code"`, `"token"`).
    pub method: String,
    /// Authorization code, device poll token, or pasted token (never logged).
    pub secret: Secret<String>,
    /// Optional OAuth state or PKCE verifier reference.
    pub state: Option<String>,
}

/// One ephemeral item returned by remote provider search, fetch, or collections.
#[derive(Clone, Debug)]
pub struct ProviderItem {
    /// Source-scoped entity reference.
    pub entity_ref: EntityRef,
    /// Metadata snapshot produced by the provider.
    pub snapshot: EntitySnapshot,
    /// Audio delivery class for this item.
    pub delivery: Delivery,
    /// Whether these fields are `Public` or `Account`-scoped.
    pub scope: SnapshotScope,
    /// Stable provider-local artwork key (never the signed URL).
    pub art_key: Option<String>,
    /// Ephemeral upstream artwork URL (stored in `remote_art`, never exposed as id).
    pub art_url: Option<Secret<String>>,
    /// Optional upstream artwork URL expiration in Unix milliseconds.
    pub art_url_expires_at_ms: Option<u64>,
    /// Item keys outside the protocol, kept in `snapshot.meta.ext`.
    pub unknown_fields: Vec<String>,
}

/// Paginated search results from one provider.
#[derive(Clone, Debug)]
pub struct ProviderSearchPage {
    /// Returned items.
    pub items: Page<ProviderItem>,
    /// Optional non-fatal degradation notice when the provider returned partial data.
    pub degraded: Option<String>,
}

/// Short-lived client-side DRM playback session for a matching `scheme`.
#[derive(Clone, Debug)]
pub struct ClientDrmSession {
    /// DRM scheme identifier negotiated between client and provider plugin.
    pub scheme: String,
    /// Opaque session payload consumed by the client CDM (never logged).
    pub payload: Secret<String>,
}

/// Async remote artwork fetcher backed by `remote_art`, DNS-pinned `edge/fetch`,
/// `edge/image` decode/re-encode, and a bounded 512 MiB disk LRU cache.
pub trait RemoteArtwork: Port {
    /// Fetch an original (`None`, capped at 1500 px) or resized JPEG thumbnail
    /// for a validated remote [`ArtHash`].
    fn image(&self, ctx: &Ctx, hash: &ArtHash, size: Option<u32>) -> BoxFuture<Fallible<Image>>;
}

/// Ephemeral remote music provider coordinator port.
pub trait Providers: Port {
    /// Inspect health and per-user account status of every configured provider.
    fn status(&self, ctx: &Ctx, user: &UserName) -> BoxFuture<Fallible<Vec<ProviderStatus>>>;

    /// Begin linking a user account for `provider`. `redirect_uri` is a
    /// loopback URI the client listens on for an authorization code flow.
    fn begin_link(
        &self,
        ctx: &Ctx,
        user: &UserName,
        provider: &ProviderId,
        method: Option<&str>,
        redirect_uri: Option<&str>,
    ) -> BoxFuture<Fallible<LinkStart>>;

    /// Complete account linking and persist encrypted credentials in the vault.
    fn complete_link(
        &self,
        ctx: &Ctx,
        user: &UserName,
        provider: &ProviderId,
        completion: LinkCompletion,
    ) -> BoxFuture<Fallible<ProviderStatus>>;

    /// Unlink `user`'s account from `provider` and purge account-scoped snapshots.
    fn unlink(&self, ctx: &Ctx, user: &UserName, provider: &ProviderId) -> BoxFuture<Fallible>;

    /// Run an ephemeral search against one provider.
    fn search(
        &self,
        ctx: &Ctx,
        user: &UserName,
        provider: &ProviderId,
        query: SearchQuery,
        limit: usize,
        offset: usize,
    ) -> BoxFuture<Fallible<ProviderSearchPage>>;

    /// Fetch fresh remote metadata for one or more references on one provider.
    fn fetch(
        &self,
        ctx: &Ctx,
        user: &UserName,
        refs: Vec<EntityRef>,
    ) -> BoxFuture<Fallible<Vec<ProviderItem>>>;

    /// Browse the user's remote playlists/collections on `provider`.
    fn collections(
        &self,
        ctx: &Ctx,
        user: &UserName,
        provider: &ProviderId,
        kind: CollectionKind,
        page: PageRequest<'_>,
    ) -> BoxFuture<Fallible<Page<ProviderItem>>>;

    /// Browse items inside one remote playlist/collection on `provider`.
    fn collection_items(
        &self,
        ctx: &Ctx,
        user: &UserName,
        collection: EntityRef,
        page: PageRequest<'_>,
    ) -> BoxFuture<Fallible<Page<ProviderItem>>>;

    /// Probe remote playback metadata for `HEAD` without starting a stream.
    fn probe_head(
        &self,
        ctx: &Ctx,
        user: &UserName,
        track: EntityRef,
        accept: Vec<FormatPref>,
    ) -> BoxFuture<Fallible<StreamHead>>;

    /// Open a remote track for streaming (`Bytes`, `Timed`, or `ClientDrm`).
    fn open(
        &self,
        ctx: &Ctx,
        user: &UserName,
        track: EntityRef,
        accept: Vec<FormatPref>,
        offset: Duration,
    ) -> BoxFuture<Fallible<Opened>>;

    /// Memory-only snapshot of `user`'s linked accounts and supervisor health.
    fn account_view(&self, user: &UserName) -> AccountView;

    /// Memory-only snapshot cache lookup used by `Entities::materialize`.
    fn cached_snapshot(&self, user: &UserName, entity_ref: &EntityRef) -> Option<ProviderItem>;

    /// Persist a cached item's `(provider, art_key)` mapping before materializing.
    ///
    /// # Errors
    /// Returns a storage failure if persistence fails.
    fn remember_art(&self, ctx: &Ctx, item: &ProviderItem) -> Fallible {
        let _ = (ctx, item);
        Ok(())
    }

    /// Issue a short-lived client-side DRM playback session for `scheme`.
    fn client_drm_session(
        &self,
        ctx: &Ctx,
        user: &UserName,
        provider: &ProviderId,
        scheme: &str,
    ) -> BoxFuture<Fallible<ClientDrmSession>>;
}
