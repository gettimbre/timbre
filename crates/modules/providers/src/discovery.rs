//! [`ProviderDiscovery`] port: lyrics, album and artist pages, related tracks,
//! stations and library writes, each behind its plugin capability.

use crate::browse::{BROWSE_TIMEOUT, admit, next_cursor, parse_offset, require_capability};
use crate::failures::ProvidersFailure;
use crate::service::{ProvidersCore, ProvidersService};
use std::sync::Arc;
use timbre_edge_plugin::{PluginAccount, PluginClient};
use timbre_kernel::catalog::Lyrics;
use timbre_kernel::entity::{EntityRef, ProviderId};
use timbre_kernel::identity::UserName;
use timbre_kernel::page::{Page, PageRequest};
use timbre_kernel::providers::{
    AlbumPage, ArtistPage, LibraryWrite, ProviderCapability, ProviderDiscovery, ProviderItem,
    StationAction, StationBatch, StationRequest,
};
use timbre_kernel::{BoxFuture, Ctx, Fallible};

fn provider_of(target: &EntityRef) -> Fallible<ProviderId> {
    target.source.provider().cloned().ok_or_else(|| {
        ProvidersFailure::BadRequest("Reference must target a remote provider.").boxed()
    })
}

/// Capability check, plugin client and the user's account (or `None` when the
/// provider allows anonymous use), in that order.
async fn open(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    provider: &ProviderId,
    capability: ProviderCapability,
    message: &'static str,
) -> Fallible<(PluginClient, Option<PluginAccount>)> {
    require_capability(core, provider, capability, message)?;
    let client = core.supervisor.client(provider)?;
    let account = core.require_account_if_needed(ctx, user, provider).await?;
    Ok((client, account))
}

fn check_station(request: &StationRequest) -> Fallible {
    let same_provider = |r: &EntityRef| r.source.provider() == Some(&request.provider);
    if request.seed.as_ref().is_some_and(|r| !same_provider(r))
        || request.track.as_ref().is_some_and(|r| !same_provider(r))
    {
        return Err(ProvidersFailure::BadRequest(
            "Station references must belong to its provider.",
        )
        .boxed());
    }
    match request.action {
        StationAction::Start => Ok(()),
        StationAction::Next if request.session.is_some() => Ok(()),
        StationAction::Feedback if request.session.is_some() && request.event.is_some() => Ok(()),
        StationAction::Next | StationAction::Feedback => Err(ProvidersFailure::BadRequest(
            "Station `next` needs a session and `feedback` a session and an event.",
        )
        .boxed()),
    }
}

impl ProviderDiscovery for ProvidersService {
    fn lyrics(
        &self,
        ctx: &Ctx,
        user: &UserName,
        track: EntityRef,
    ) -> BoxFuture<Fallible<Vec<Lyrics>>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let user = user.clone();
        Box::pin(async move {
            let provider = provider_of(&track)?;
            let (client, account) = open(
                &core,
                &ctx,
                &user,
                &provider,
                ProviderCapability::Lyrics,
                "This provider does not offer lyrics.",
            )
            .await?;
            core.call_provider(
                &ctx,
                &provider,
                "lyrics",
                client.lyrics(account, &track, BROWSE_TIMEOUT),
            )
            .await
        })
    }

    fn album(
        &self,
        ctx: &Ctx,
        user: &UserName,
        album: EntityRef,
    ) -> BoxFuture<Fallible<AlbumPage>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let user = user.clone();
        Box::pin(async move {
            let provider = provider_of(&album)?;
            let (client, account) = open(
                &core,
                &ctx,
                &user,
                &provider,
                ProviderCapability::Album,
                "This provider does not offer album pages.",
            )
            .await?;
            let mut page = core
                .call_provider(
                    &ctx,
                    &provider,
                    "album",
                    client.album(&provider, account, &album, BROWSE_TIMEOUT),
                )
                .await?;
            admit(
                &core,
                &ctx,
                &user,
                &provider,
                std::slice::from_mut(&mut page.album),
            );
            admit(&core, &ctx, &user, &provider, &mut page.tracks);
            Ok(page)
        })
    }

    fn artist(
        &self,
        ctx: &Ctx,
        user: &UserName,
        artist: EntityRef,
    ) -> BoxFuture<Fallible<ArtistPage>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let user = user.clone();
        Box::pin(async move {
            let provider = provider_of(&artist)?;
            let (client, account) = open(
                &core,
                &ctx,
                &user,
                &provider,
                ProviderCapability::Artist,
                "This provider does not offer artist pages.",
            )
            .await?;
            let mut page = core
                .call_provider(
                    &ctx,
                    &provider,
                    "artist",
                    client.artist(&provider, account, &artist, BROWSE_TIMEOUT),
                )
                .await?;
            admit(
                &core,
                &ctx,
                &user,
                &provider,
                std::slice::from_mut(&mut page.artist),
            );
            for section in [&mut page.top_tracks, &mut page.albums, &mut page.similar] {
                admit(&core, &ctx, &user, &provider, section);
            }
            Ok(page)
        })
    }

    fn related(
        &self,
        ctx: &Ctx,
        user: &UserName,
        seed: EntityRef,
        page: PageRequest<'_>,
    ) -> BoxFuture<Fallible<Page<ProviderItem>>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let user = user.clone();
        let (limit, offset) = parse_offset(page);
        Box::pin(async move {
            let provider = provider_of(&seed)?;
            let (client, account) = open(
                &core,
                &ctx,
                &user,
                &provider,
                ProviderCapability::Related,
                "This provider does not offer related tracks.",
            )
            .await?;
            let mut resp = core
                .call_provider(
                    &ctx,
                    &provider,
                    "related",
                    client.related(&provider, account, &seed, limit, offset, BROWSE_TIMEOUT),
                )
                .await?;
            admit(&core, &ctx, &user, &provider, &mut resp.items);
            let next = next_cursor(resp.has_more, offset, resp.items.len());
            Ok(Page {
                items: resp.items,
                next,
            })
        })
    }

    fn station(
        &self,
        ctx: &Ctx,
        user: &UserName,
        request: StationRequest,
    ) -> BoxFuture<Fallible<StationBatch>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let user = user.clone();
        Box::pin(async move {
            check_station(&request)?;
            let (client, account) = open(
                &core,
                &ctx,
                &user,
                &request.provider,
                ProviderCapability::Station,
                "This provider does not offer stations.",
            )
            .await?;
            let mut batch = core
                .call_provider(
                    &ctx,
                    &request.provider,
                    "station",
                    client.station(account, &request, BROWSE_TIMEOUT),
                )
                .await?;
            admit(&core, &ctx, &user, &request.provider, &mut batch.items);
            Ok(batch)
        })
    }

    fn write(
        &self,
        ctx: &Ctx,
        user: &UserName,
        provider: &ProviderId,
        change: LibraryWrite,
    ) -> BoxFuture<Fallible> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let user = user.clone();
        let provider = provider.clone();
        Box::pin(async move {
            let targets: Vec<&EntityRef> = match &change {
                LibraryWrite::Like { target, .. } => vec![target],
                LibraryWrite::PlaylistTracks {
                    playlist, tracks, ..
                } => std::iter::once(playlist).chain(tracks).collect(),
            };
            if targets
                .iter()
                .any(|r| r.source.provider() != Some(&provider))
            {
                return Err(ProvidersFailure::BadRequest(
                    "Library writes must target the provider's own items.",
                )
                .boxed());
            }
            require_capability(
                &core,
                &provider,
                ProviderCapability::LibraryWrite,
                "This provider does not accept library changes.",
            )?;
            let client = core.supervisor.client(&provider)?;
            // Writes always act on a real account, even where browsing is anonymous.
            let Some(account) = core.load_account_for(&ctx, &user, &provider).await? else {
                return Err(ProvidersFailure::RelinkRequired(provider.as_str().to_owned()).boxed());
            };
            core.call_provider(
                &ctx,
                &provider,
                "library_write",
                client.library_write(Some(account), &change, BROWSE_TIMEOUT),
            )
            .await?;
            if let Some(cache) = core.snapshots() {
                cache.invalidate_user_provider(&user, &provider);
            }
            Ok(())
        })
    }
}
