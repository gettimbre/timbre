//! Core `Providers` and `RemoteArtwork` port implementations.

use crate::accounts::AccountIndex;
use crate::art::RemoteArt;
use crate::browse;
use crate::config::Settings;
use crate::failures::ProvidersFailure;
use crate::fallback::Fallbacks;
use crate::link_state::PendingLinks;
use crate::log_events;
use crate::open::{self, LocatorCache};
use crate::permits::StreamPermits;
use crate::snapshot_cache::SnapshotCache;
use crate::supervisor::SupervisorPool;
use crate::vault::Vault;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use timbre_kernel::artwork::Image;
use timbre_kernel::entity::{AccountView, ArtHash, EntityRef, ProviderAccountState, ProviderId};
use timbre_kernel::identity::UserName;
use timbre_kernel::page::{Page, PageRequest};
use timbre_kernel::providers::{
    ClientDrmSession, CollectionKind, FormatPref, LinkCompletion, LinkStart, Opened, ProviderItem,
    ProviderSearchPage, ProviderStatus, Providers, RemoteArtwork, SearchQuery, StreamHead,
    is_loopback_redirect_uri,
};
use timbre_kernel::signals::ProviderUnlinked;
use timbre_kernel::{BoxFuture, Ctx, Fallible, Port, log};

const LINK_TIMEOUT: Duration = Duration::from_secs(15);

/// Shared internal state owned by the `providers` module.
#[derive(Default)]
pub(crate) struct ProvidersCore {
    pub(crate) settings: OnceLock<Arc<Settings>>,
    pub(crate) accounts: AccountIndex,
    pub(crate) vault: Vault,
    pub(crate) supervisor: SupervisorPool,
    pub(crate) snapshots: OnceLock<SnapshotCache>,
    pub(crate) permits: OnceLock<StreamPermits>,
    pub(crate) locators: LocatorCache,
    pub(crate) art: RemoteArt,
    pub(crate) fallbacks: Fallbacks,
    pub(crate) pending_links: PendingLinks,
}

impl ProvidersCore {
    pub(crate) fn configure(&self, settings: Settings) {
        self.supervisor.configure(&settings.plugins);
        let _ = self.snapshots.set(SnapshotCache::new(
            settings.snapshot_cache_entries,
            settings.snapshot_cache_bytes,
        ));
        let _ = self
            .permits
            .set(StreamPermits::new(settings.max_streams_per_user));
        let _ = self.settings.set(Arc::new(settings));
    }

    pub(crate) fn settings(&self) -> Fallible<Arc<Settings>> {
        self.settings
            .get()
            .cloned()
            .ok_or_else(|| ProvidersFailure::NotConfigured.boxed())
    }

    pub(crate) fn permits(&self) -> Fallible<&StreamPermits> {
        self.permits
            .get()
            .ok_or_else(|| ProvidersFailure::NotConfigured.boxed())
    }

    pub(crate) fn snapshots(&self) -> Option<&SnapshotCache> {
        self.snapshots.get()
    }

    fn build_status(&self, user: &UserName, provider: &ProviderId) -> Fallible<ProviderStatus> {
        let Some(slot) = self.supervisor.summary(provider) else {
            return Err(ProvidersFailure::UnknownProvider(provider.as_str().to_owned()).boxed());
        };
        let summary = self.accounts.get(user, provider);
        Ok(ProviderStatus {
            descriptor: slot.descriptor,
            health: slot.health,
            account_linked: summary.is_some(),
            account_display: summary.and_then(|s| s.display),
        })
    }
}

/// Port adapter implementing [`Providers`] and [`RemoteArtwork`].
pub(crate) struct ProvidersService {
    pub(crate) core: Arc<ProvidersCore>,
}

impl ProvidersService {
    pub(crate) fn new() -> Self {
        Self {
            core: Arc::new(ProvidersCore::default()),
        }
    }
}

impl Port for ProvidersService {}

impl RemoteArtwork for ProvidersService {
    fn image(&self, ctx: &Ctx, hash: &ArtHash, size: Option<u32>) -> BoxFuture<Fallible<Image>> {
        RemoteArt::image(Arc::clone(&self.core), ctx.clone(), hash.clone(), size)
    }
}

impl Providers for ProvidersService {
    fn status(&self, _ctx: &Ctx, user: &UserName) -> BoxFuture<Fallible<Vec<ProviderStatus>>> {
        let core = Arc::clone(&self.core);
        let user = user.clone();
        Box::pin(async move {
            let slots = core.supervisor.summaries();
            let statuses = slots
                .into_iter()
                .map(|slot| {
                    let summary = core.accounts.get(&user, &slot.descriptor.id);
                    ProviderStatus {
                        descriptor: slot.descriptor,
                        health: slot.health,
                        account_linked: summary.is_some(),
                        account_display: summary.and_then(|s| s.display),
                    }
                })
                .collect();
            Ok(statuses)
        })
    }

    fn begin_link(
        &self,
        _ctx: &Ctx,
        user: &UserName,
        provider: &ProviderId,
        method: Option<&str>,
        redirect_uri: Option<&str>,
    ) -> BoxFuture<Fallible<LinkStart>> {
        let core = Arc::clone(&self.core);
        let user = user.clone();
        let provider = provider.clone();
        let method = method.map(str::to_owned);
        let redirect_uri = redirect_uri.map(str::to_owned);
        Box::pin(async move {
            if redirect_uri
                .as_deref()
                .is_some_and(|uri| !is_loopback_redirect_uri(uri))
            {
                return Err(ProvidersFailure::BadRequest(
                    "redirect_uri must be http://127.0.0.1:<port>/... or http://[::1]:<port>/...",
                )
                .boxed());
            }
            let client = core.supervisor.client(&provider)?;
            let start = client
                .begin_link(method.as_deref(), redirect_uri.as_deref(), LINK_TIMEOUT)
                .await?;
            core.pending_links.record_start(&provider, &user, &start);
            Ok(start)
        })
    }

    fn complete_link(
        &self,
        ctx: &Ctx,
        user: &UserName,
        provider: &ProviderId,
        completion: LinkCompletion,
    ) -> BoxFuture<Fallible<ProviderStatus>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let user = user.clone();
        let provider = provider.clone();
        Box::pin(async move {
            let bound_token =
                core.pending_links
                    .verify_completion(&provider, &user, &completion)?;
            let client = core.supervisor.client(&provider)?;
            let completed = client.complete_link(&completion, LINK_TIMEOUT).await?;
            let key_path = core.settings()?.key_file.clone();

            let core_w = Arc::clone(&core);
            let ctx_w = ctx.clone();
            let user_w = user.clone();
            let prov_w = provider.clone();
            let display_w = completed.display.clone();
            let cred_w = completed.credential;
            ctx.blocking(move || {
                core_w.vault.save_link(
                    &ctx_w,
                    &key_path,
                    &user_w,
                    &prov_w,
                    display_w.as_deref(),
                    &cred_w,
                )
            })
            .await??;

            if let Some(token) = bound_token {
                core.pending_links.consume(&provider, &token);
            }
            core.accounts
                .upsert(user.clone(), provider.clone(), completed.display);
            core.locators.invalidate_user_provider(&user, &provider);
            core.fallbacks.clear_refusal(&user, &provider);
            core.fallbacks.forget_user(&user);
            log!(
                ctx,
                info,
                log_events::LINKED,
                user = user.as_str(),
                provider = provider.as_str()
            );
            core.build_status(&user, &provider)
        })
    }

    fn unlink(&self, ctx: &Ctx, user: &UserName, provider: &ProviderId) -> BoxFuture<Fallible> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let user = user.clone();
        let provider = provider.clone();
        Box::pin(async move {
            if core.supervisor.requires_account(&provider).is_none() {
                return Err(
                    ProvidersFailure::UnknownProvider(provider.as_str().to_owned()).boxed(),
                );
            }
            let ctx_w = ctx.clone();
            let user_w = user.clone();
            let prov_w = provider.clone();
            let removed = ctx
                .blocking(move || Vault::unlink(&ctx_w, &user_w, &prov_w))
                .await??;

            // Publish ProviderUnlinked strictly AFTER vault commit.
            core.accounts.remove(&user, &provider);
            if let Some(cache) = core.snapshots() {
                cache.invalidate_user_provider(&user, &provider);
            }
            core.locators.invalidate_user_provider(&user, &provider);
            core.fallbacks.forget_user(&user);
            if removed {
                log!(
                    ctx,
                    info,
                    log_events::UNLINKED,
                    user = user.as_str(),
                    provider = provider.as_str()
                );
            }
            ctx.publish(&ProviderUnlinked { user, provider });
            Ok(())
        })
    }

    fn search(
        &self,
        ctx: &Ctx,
        user: &UserName,
        provider: &ProviderId,
        query: SearchQuery,
        limit: usize,
        offset: usize,
    ) -> BoxFuture<Fallible<ProviderSearchPage>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let user = user.clone();
        let provider = provider.clone();
        Box::pin(async move {
            browse::search(&core, &ctx, &user, &provider, &query, limit, offset).await
        })
    }

    fn fetch(
        &self,
        ctx: &Ctx,
        user: &UserName,
        refs: Vec<EntityRef>,
    ) -> BoxFuture<Fallible<Vec<ProviderItem>>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let user = user.clone();
        Box::pin(async move { browse::fetch(&core, &ctx, &user, refs).await })
    }

    fn collections(
        &self,
        ctx: &Ctx,
        user: &UserName,
        provider: &ProviderId,
        kind: CollectionKind,
        page: PageRequest<'_>,
    ) -> BoxFuture<Fallible<Page<ProviderItem>>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let user = user.clone();
        let provider = provider.clone();
        let (limit, offset) = browse::parse_offset(page);
        Box::pin(async move {
            browse::collections(&core, &ctx, &user, &provider, kind, limit, offset).await
        })
    }

    fn collection_items(
        &self,
        ctx: &Ctx,
        user: &UserName,
        collection: EntityRef,
        page: PageRequest<'_>,
    ) -> BoxFuture<Fallible<Page<ProviderItem>>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let user = user.clone();
        let (limit, offset) = browse::parse_offset(page);
        Box::pin(async move {
            browse::collection_items(&core, &ctx, &user, collection, limit, offset).await
        })
    }

    fn probe_head(
        &self,
        ctx: &Ctx,
        user: &UserName,
        track: EntityRef,
        accept: Vec<FormatPref>,
    ) -> BoxFuture<Fallible<StreamHead>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let user = user.clone();
        Box::pin(async move { open::probe_head(&core, &ctx, &user, &track, &accept).await })
    }

    fn open(
        &self,
        ctx: &Ctx,
        user: &UserName,
        track: EntityRef,
        accept: Vec<FormatPref>,
        offset: Duration,
    ) -> BoxFuture<Fallible<Opened>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let user = user.clone();
        Box::pin(async move { open::open_track(&core, &ctx, &user, track, &accept, offset).await })
    }

    fn account_view(&self, user: &UserName) -> AccountView {
        let providers = self
            .core
            .supervisor
            .summaries()
            .into_iter()
            .map(|slot| {
                let linked = self.core.accounts.is_linked(user, &slot.descriptor.id);
                ProviderAccountState {
                    provider: slot.descriptor.id,
                    health: slot.health,
                    linked,
                    requires_account: slot.requires_account,
                }
            })
            .collect();
        AccountView { providers }
    }

    fn cached_snapshot(&self, user: &UserName, entity_ref: &EntityRef) -> Option<ProviderItem> {
        self.core.snapshots()?.get(user, entity_ref)
    }

    fn remember_art(&self, ctx: &Ctx, item: &ProviderItem) -> Fallible {
        RemoteArt::persist_mapping(ctx, item)
    }

    fn client_drm_session(
        &self,
        _ctx: &Ctx,
        _user: &UserName,
        _provider: &ProviderId,
        _scheme: &str,
    ) -> BoxFuture<Fallible<ClientDrmSession>> {
        Box::pin(async {
            Err(ProvidersFailure::NotSupported(
                "Client-side DRM playback sessions are not enabled on this server.",
            )
            .boxed())
        })
    }
}
