//! Playback fallback: where a remote track plays from when its own source
//! cannot deliver full audio.

use crate::entity::{EntityRef, ProviderId};
use crate::identity::UserName;
use crate::{BoxFuture, Ctx, Failure, Fallible, Port};

/// Label of a fallback served from the local library.
pub const LIBRARY_SOURCE: &str = "library";

/// The source a remote track is served from instead of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FallbackTarget {
    /// A local catalog track.
    Library {
        /// Opaque catalog track id.
        track_id: String,
    },
    /// The same recording on another provider.
    Remote {
        /// Remote track reference on the fallback provider.
        track: EntityRef,
    },
}

/// How the fallback candidate was matched to the original track.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MatchMethod {
    /// Equal normalized ISRC.
    Isrc,
    /// Title, primary artist and duration agree.
    Metadata,
}

impl MatchMethod {
    /// Lowercase wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Isrc => "isrc",
            Self::Metadata => "metadata",
        }
    }
}

/// A resolved fallback for one `(user, track)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedFallback {
    /// Where the audio comes from.
    pub target: FallbackTarget,
    /// How the target was matched.
    pub match_method: MatchMethod,
}

impl ResolvedFallback {
    /// `library` or the fallback provider id, as reported in
    /// `X-Timbre-Playback-Source`.
    pub fn source_label(&self) -> &str {
        match &self.target {
            FallbackTarget::Library { .. } => LIBRARY_SOURCE,
            FallbackTarget::Remote { track } => track
                .source
                .provider()
                .map_or(LIBRARY_SOURCE, |provider| provider.as_str()),
        }
    }
}

/// Resolves and remembers playback fallbacks for remote tracks.
pub trait PlaybackFallback: Port {
    /// Whether `failure`, raised by a remote track's own source before any
    /// audio byte was sent, should be answered with a fallback. Always
    /// `false` when fallback is turned off.
    fn applies_to(&self, failure: &dyn Failure) -> bool;

    /// The fallback already resolved for `(user, track)`, if any.
    fn cached(&self, user: &UserName, track: &EntityRef) -> Option<ResolvedFallback>;

    /// Whether `track`'s own source recently refused `user`'s account as
    /// preview only, so a fallback is resolved before that source is asked.
    fn skips_own(&self, user: &UserName, track: &EntityRef) -> bool;

    /// Whether `provider` recently refused playback repeatedly for `user`
    /// (preview-only, DRM, or audio key failures on multiple distinct tracks),
    /// so discovery features such as Auto-Radio should pick another live
    /// source without tripping the provider circuit breaker.
    fn is_provider_refused(&self, _user: &UserName, _provider: &ProviderId) -> bool {
        false
    }

    /// Find a playable copy of `track` for `user`: the local library first,
    /// then other ready providers. `None` when nothing matches well enough.
    fn resolve(
        &self,
        ctx: &Ctx,
        user: &UserName,
        track: &EntityRef,
    ) -> BoxFuture<Fallible<Option<ResolvedFallback>>>;

    /// Smart Source Resolver: proactively find a strictly higher-priority
    /// source for `track` (Local FLAC/ALAC > Local lossy > Lossless providers >
    /// lower-tier providers) before playing from the track's own provider.
    ///
    /// Returns `Ok(None)` when smart resolution is disabled, `track` already
    /// comes from the highest available tier, or no strictly better match
    /// exists.
    fn resolve_preferred(
        &self,
        _ctx: &Ctx,
        _user: &UserName,
        _track: &EntityRef,
    ) -> BoxFuture<Fallible<Option<ResolvedFallback>>> {
        Box::pin(async { Ok(None) })
    }

    /// Manually resolve and pin `(user, track)` to a specific audio source
    /// (`"library"`/`"local"` or a configured provider id such as `"ytm"`,
    /// `"soundcloud"`, `"spotify"`, `"tidal"`, `"yandex"`).
    ///
    /// Returns `Ok(Some(hit))` when a playable copy is found on that source,
    /// or `Ok(None)` when the track is not available there.
    fn select_source(
        &self,
        _ctx: &Ctx,
        _user: &UserName,
        _track: &EntityRef,
        _target: &str,
    ) -> BoxFuture<Fallible<Option<ResolvedFallback>>> {
        Box::pin(async { Ok(None) })
    }

    /// Drop the remembered fallback of `(user, track)` after it failed to play.
    fn forget(&self, user: &UserName, track: &EntityRef);
}
