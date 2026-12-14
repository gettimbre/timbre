//! Remote artwork resolution (`pa~<32-hex>`), SSRF-safe download, JPEG
//! re-encoding, and 512 MiB disk LRU cache coordination.

pub(crate) mod disk;
mod store;

use crate::config::{ArtFetchPolicyOverride, Settings};
use crate::failures::ProvidersFailure;
use crate::flight::SingleFlight;
use crate::log_events;
use crate::service::ProvidersCore;
use std::sync::Arc;
use std::time::Duration;
use store::{ArtMapping, ArtMappings, now_ms_u64};
use timbre_edge_crypto::{Digest, hmac_sha256};
use timbre_edge_fetch::{FetchPolicy, FetchRequest, Fetcher};
use timbre_edge_image::{Limits, content_hash, remote_art_hash, thumbnail};
use timbre_kernel::artwork::{Image, ImageBody};
use timbre_kernel::entity::{ArtHash, ArtId, ProviderId, SnapshotScope};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::ProviderItem;
use timbre_kernel::{BoxFuture, Ctx, Fallible, log};

/// Maximum pixel edge stored on disk for remote artwork originals.
const MAX_REMOTE_ART_DIM: u32 = 1_500;
/// Maximum source pixel dimension accepted by the decoder.
const MAX_SOURCE_DIM: u32 = 8_192;
/// Maximum compressed upstream download size (10 MiB).
const MAX_DOWNLOAD_BYTES: u64 = 10 * 1024 * 1024;
/// Upstream artwork HTTP timeout.
const ART_FETCH_TIMEOUT: Duration = Duration::from_secs(15);
/// Timeout for plugin `art.url` re-sign RPCs.
const ART_URL_RPC_TIMEOUT: Duration = Duration::from_secs(10);
/// Treat an `art_url` expiring within 30 seconds as already expired.
const EXPIRY_MARGIN_MS: u64 = 30_000;

const IMAGE_LIMITS: Limits = Limits {
    max_dimension: MAX_SOURCE_DIM,
    max_bytes: 10 * 1024 * 1024,
};

#[derive(Clone)]
struct CachedOriginal {
    bytes: Arc<Vec<u8>>,
    etag: String,
}

/// Hash of an artwork reference. Account-scoped art (private playlist covers,
/// personal mixes) is keyed with a server secret and the user, so its `pa~`
/// id cannot be computed from a user name and an art key; without the secret
/// it gets no id at all.
pub(crate) fn scoped_art_hash(
    provider: &ProviderId,
    user: &UserName,
    scope: SnapshotScope,
    art_key: &str,
    secret: Option<&Digest>,
) -> Option<ArtHash> {
    match scope {
        SnapshotScope::Public => Some(remote_art_hash(provider, art_key)),
        SnapshotScope::Account => {
            let secret = secret?;
            let mut message = Vec::new();
            for part in [provider.as_str(), user.as_str(), art_key] {
                let len = u32::try_from(part.len()).unwrap_or(u32::MAX);
                message.extend_from_slice(&len.to_be_bytes());
                message.extend_from_slice(part.as_bytes());
            }
            let tag = hmac_sha256(secret.as_bytes(), &message);
            let head: [u8; 16] = tag.as_bytes().first_chunk().copied()?;
            Some(ArtHash::from_u128(u128::from_be_bytes(head)))
        }
    }
}

/// Coordinator for remote artwork hashing, lookup, download, resize, and cache.
#[derive(Default)]
pub(crate) struct RemoteArt {
    mappings: ArtMappings,
    /// Keyed by the art hash, which differs per user for account-scoped art,
    /// so one user never receives bytes fetched with another's account.
    flight: SingleFlight<ArtHash, CachedOriginal>,
}

impl RemoteArt {
    /// Compute the deterministic `pa~<32-hex>` wire id for an item, populate
    /// `item.snapshot.art_id`, and insert into the in-memory ephemeral LRU
    /// without touching SQLite.
    pub(crate) fn stamp_ephemeral(
        &self,
        provider: &ProviderId,
        user: &UserName,
        secret: Option<&Digest>,
        item: &mut ProviderItem,
    ) {
        let Some(art_key) = item.art_key.clone() else {
            return;
        };
        let Some(hash) = scoped_art_hash(provider, user, item.scope, &art_key, secret) else {
            item.snapshot.art_id = None;
            return;
        };
        item.snapshot.art_id = Some(ArtId::Remote(hash.clone()).encode());
        self.mappings.put_ephemeral(
            hash,
            ArtMapping {
                provider: provider.clone(),
                art_key,
                art_url: item.art_url.clone(),
                url_expires_at_ms: item.art_url_expires_at_ms,
            },
        );
    }

    /// Persist `providers_remote_art` mapping before `entities` commits.
    pub(crate) fn persist_mapping(ctx: &Ctx, item: &ProviderItem) -> Fallible {
        ArtMappings::persist_mapping(ctx, item)
    }

    /// Serve `pa~<hash>` (original `None` capped at 1500 px, or resized JPEG).
    pub(crate) fn image(
        core: Arc<ProvidersCore>,
        ctx: Ctx,
        hash: ArtHash,
        size: Option<u32>,
    ) -> BoxFuture<Fallible<Image>> {
        Box::pin(async move {
            let requested_size = match size {
                Some(0) => {
                    return Err(
                        ProvidersFailure::BadRequest("Artwork size must be positive.").boxed(),
                    );
                }
                Some(s) => Some(s.min(MAX_REMOTE_ART_DIM)),
                None => None,
            };
            let settings = core.settings()?;
            let size_key = requested_size.unwrap_or(0);

            // 1. Check disk cache first (cached bytes serve any authenticated user).
            if let Some(hit) = read_disk_async(&ctx, &settings, &hash, size_key).await? {
                return Ok(hit);
            }

            // 2. On resized miss, resize directly from an already-cached original.
            if let Some(target) = requested_size
                && let Some(orig) = read_disk_async(&ctx, &settings, &hash, 0).await?
            {
                let orig_bytes = match orig.body {
                    ImageBody::Bytes(b) => b,
                    ImageBody::CacheFile(_) => Vec::new(),
                };
                if !orig_bytes.is_empty() {
                    return resize_and_cache(&ctx, &settings, &hash, target, orig_bytes).await;
                }
            }

            // 3. Look up (provider, art_key) in ephemeral LRU -> SQLite.
            let mapping = core.art.mappings.resolve(&ctx, &hash).await?;

            // 4. Enforce requesting user's own account link on cache miss.
            let user = ctx
                .principal()
                .map(|p| p.user().clone())
                .ok_or_else(|| ProvidersFailure::NotFound("Artwork was not found.").boxed())?;
            let requires_account = core
                .supervisor
                .requires_account(&mapping.provider)
                .ok_or_else(|| ProvidersFailure::NotFound("Artwork was not found.").boxed())?;
            if requires_account && !core.accounts.is_linked(&user, &mapping.provider) {
                return Err(ProvidersFailure::NotFound("Artwork was not found.").boxed());
            }

            // 5. Detached single-flight fetch + decode + disk store of original.
            let flight_key = hash.clone();
            let core_f = Arc::clone(&core);
            let ctx_f = ctx.clone();
            let hash_f = hash.clone();
            let settings_f = Arc::clone(&settings);
            let orig = core
                .art
                .flight
                .run(&ctx, flight_key, move || {
                    Box::pin(async move {
                        fetch_and_store_original(core_f, ctx_f, settings_f, hash_f, user, mapping)
                            .await
                    })
                })
                .await?;

            if let Some(target) = requested_size
                && target < MAX_REMOTE_ART_DIM
            {
                return resize_and_cache(&ctx, &settings, &hash, target, (*orig.bytes).clone())
                    .await;
            }
            Ok(Image {
                body: ImageBody::Bytes((*orig.bytes).clone()),
                mime: "image/jpeg".to_owned(),
                etag: orig.etag,
            })
        })
    }
}

async fn read_disk_async(
    ctx: &Ctx,
    settings: &Arc<Settings>,
    hash: &ArtHash,
    size_key: u32,
) -> Fallible<Option<Image>> {
    let dir = settings.art_cache_dir.clone();
    let hash_c = hash.clone();
    let work_ctx = ctx.clone();
    ctx.blocking(move || disk::read_cached(&work_ctx, &dir, &hash_c, size_key))
        .await?
}

async fn resize_and_cache(
    ctx: &Ctx,
    settings: &Arc<Settings>,
    hash: &ArtHash,
    target: u32,
    original_bytes: Vec<u8>,
) -> Fallible<Image> {
    let dir = settings.art_cache_dir.clone();
    let cap = settings.art_cache_bytes;
    let hash_c = hash.clone();
    let work_ctx = ctx.clone();
    ctx.blocking(move || {
        let jpeg = thumbnail(&original_bytes, target, IMAGE_LIMITS)
            .map_err(|e| ProvidersFailure::ArtFetchFailed(format!("{e:?}")).boxed())?;
        let etag = format!("{:032x}", content_hash(&jpeg));
        disk::store_cached(
            &work_ctx,
            &dir,
            cap,
            &hash_c,
            target,
            "image/jpeg",
            &etag,
            &jpeg,
        )?;
        Ok(Image {
            body: ImageBody::Bytes(jpeg),
            mime: "image/jpeg".to_owned(),
            etag,
        })
    })
    .await?
}

async fn fetch_and_store_original(
    core: Arc<ProvidersCore>,
    ctx: Ctx,
    settings: Arc<Settings>,
    hash: ArtHash,
    user: timbre_kernel::identity::UserName,
    mapping: ArtMapping,
) -> Fallible<CachedOriginal> {
    let now = now_ms_u64();
    let url_usable = mapping.art_url.as_ref().is_some_and(|_| {
        mapping
            .url_expires_at_ms
            .is_none_or(|exp| exp > now.saturating_add(EXPIRY_MARGIN_MS))
    });
    let url = if url_usable && let Some(existing) = mapping.art_url {
        existing
    } else {
        let client = core.supervisor.client(&mapping.provider)?;
        let account = core
            .load_account_for(&ctx, &user, &mapping.provider)
            .await?;
        let resolved = client
            .resolve_art_url(account, &mapping.art_key, ART_URL_RPC_TIMEOUT)
            .await?;
        core.art.mappings.put_ephemeral(
            hash.clone(),
            ArtMapping {
                provider: mapping.provider.clone(),
                art_key: mapping.art_key.clone(),
                art_url: Some(resolved.url.clone()),
                url_expires_at_ms: resolved.expires_at_ms,
            },
        );
        resolved.url
    };

    let policy = build_fetch_policy(&core, &ctx, &mapping.provider);
    let fetcher = Fetcher::new(policy)?;
    let resp = fetcher
        .fetch_bytes(&ctx, FetchRequest::get(url.expose().clone()))
        .await?;
    if !(200..300).contains(&resp.status) {
        return Err(ProvidersFailure::ArtFetchFailed(format!(
            "upstream returned HTTP {}",
            resp.status
        ))
        .boxed());
    }

    let raw_bytes = resp.bytes;
    let dir = settings.art_cache_dir.clone();
    let cap = settings.art_cache_bytes;
    let hash_c = hash.clone();
    let prov_label = mapping.provider.as_str().to_owned();
    let work_ctx = ctx.clone();
    ctx.blocking(move || {
        let jpeg = thumbnail(&raw_bytes, MAX_REMOTE_ART_DIM, IMAGE_LIMITS)
            .map_err(|e| ProvidersFailure::ArtFetchFailed(format!("{e:?}")).boxed())?;
        let etag = format!("{:032x}", content_hash(&jpeg));
        let len = u64::try_from(jpeg.len()).unwrap_or(u64::MAX);
        disk::store_cached(&work_ctx, &dir, cap, &hash_c, 0, "image/jpeg", &etag, &jpeg)?;
        log!(
            work_ctx,
            debug,
            log_events::ART_CACHED,
            provider = prov_label.as_str(),
            hash = hash_c.as_str(),
            bytes = len
        );
        Ok(CachedOriginal {
            bytes: Arc::new(jpeg),
            etag,
        })
    })
    .await?
}

fn build_fetch_policy(core: &ProvidersCore, ctx: &Ctx, provider: &ProviderId) -> FetchPolicy {
    if let Some(override_policy) = ctx.resource::<ArtFetchPolicyOverride>() {
        return override_policy.0.clone();
    }
    FetchPolicy {
        allow_http: false,
        fetch_hosts: core.supervisor.allowed_hosts(provider),
        proxy_url: core.supervisor.proxy_url(provider),
        max_redirects: 5,
        max_bytes: MAX_DOWNLOAD_BYTES,
        timeout: ART_FETCH_TIMEOUT,
        idle_timeout: ART_FETCH_TIMEOUT,
        ..FetchPolicy::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_art_hash_is_per_user_and_public_art_is_shared() {
        let p = ProviderId::parse("demo").expect("provider");
        let alice = UserName::parse_canonical("alice").expect("alice");
        let bob = UserName::parse_canonical("bob").expect("bob");
        let secret = hmac_sha256(b"server", b"art");
        let hash =
            |user: &UserName, scope| scoped_art_hash(&p, user, scope, "cover1", Some(&secret));
        assert_ne!(
            hash(&alice, SnapshotScope::Account),
            hash(&bob, SnapshotScope::Account)
        );
        assert_eq!(
            hash(&alice, SnapshotScope::Public),
            hash(&bob, SnapshotScope::Public)
        );
    }

    #[test]
    fn account_art_hash_depends_on_the_server_secret() {
        let p = ProviderId::parse("demo").expect("provider");
        let alice = UserName::parse_canonical("alice").expect("alice");
        let unkeyed = remote_art_hash(&p, "alice\u{1f}cover1");
        let ours = hmac_sha256(b"server-a", b"art");
        let theirs = hmac_sha256(b"server-b", b"art");
        let hash = |secret| scoped_art_hash(&p, &alice, SnapshotScope::Account, "cover1", secret);
        let keyed = hash(Some(&ours)).expect("keyed");
        assert_ne!(keyed, unkeyed);
        assert_ne!(Some(keyed), hash(Some(&theirs)));
        assert_eq!(hash(None), None);
    }
}
