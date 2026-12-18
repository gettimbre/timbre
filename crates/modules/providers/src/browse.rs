//! Ephemeral catalog search, batch fetch, and remote collection browsing.

use crate::failures::ProvidersFailure;
use crate::log_events;
use crate::service::ProvidersCore;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use timbre_kernel::entity::{EntityRef, ProviderId};
use timbre_kernel::identity::UserName;
use timbre_kernel::page::{Page, PageRequest};
use timbre_kernel::providers::{
    CollectionKind, ProviderCapability, ProviderItem, ProviderSearchPage, SearchQuery,
};
use timbre_kernel::{Ctx, Cursor, Fallible, log};

/// Unary RPC timeout for search, fetch, and collection browsing.
pub(crate) const BROWSE_TIMEOUT: Duration = Duration::from_secs(15);

/// Stamp artwork ids, remember snapshots for later saves, and note item keys
/// the protocol does not define so plugin authors see what the host kept in `ext`.
pub(crate) fn admit(
    core: &ProvidersCore,
    ctx: &Ctx,
    user: &UserName,
    provider: &ProviderId,
    items: &mut [ProviderItem],
) {
    let art_secret = core.vault.art_secret();
    for item in items {
        core.art
            .stamp_ephemeral(provider, user, art_secret.as_ref(), item);
        if !item.unknown_fields.is_empty() {
            log!(
                ctx,
                debug,
                log_events::ITEM_EXTRA_FIELDS,
                provider = provider.as_str(),
                kind = item.entity_ref.kind.as_str(),
                fields = item.unknown_fields.join(",")
            );
        }
        if let Some(cache) = core.snapshots() {
            cache.put(user, item.clone());
        }
    }
}

/// Fail with `providers.not_supported` unless `provider` advertises `capability`.
pub(crate) fn require_capability(
    core: &ProvidersCore,
    provider: &ProviderId,
    capability: ProviderCapability,
    message: &'static str,
) -> Fallible {
    let Some(summary) = core.supervisor.summary(provider) else {
        return Err(ProvidersFailure::UnknownProvider(provider.as_str().to_owned()).boxed());
    };
    if summary.descriptor.supports(capability) {
        Ok(())
    } else {
        Err(ProvidersFailure::NotSupported(message).boxed())
    }
}

pub(crate) fn next_cursor(has_more: bool, offset: usize, returned: usize) -> Option<Cursor> {
    has_more.then(|| Cursor::new(offset.saturating_add(returned).to_string()))
}

pub(crate) async fn search(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    provider: &ProviderId,
    query: &SearchQuery,
    limit: usize,
    offset: usize,
) -> Fallible<ProviderSearchPage> {
    search_within(
        core,
        ctx,
        user,
        provider,
        query,
        (limit, offset),
        BROWSE_TIMEOUT,
    )
    .await
}

/// [`search`] with its own plugin deadline; `window` is `(limit, offset)`.
pub(crate) async fn search_within(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    provider: &ProviderId,
    query: &SearchQuery,
    window: (usize, usize),
    timeout: Duration,
) -> Fallible<ProviderSearchPage> {
    let (limit, offset) = window;
    let client = core.supervisor.client(provider)?;
    let account = core.require_account_if_needed(ctx, user, provider).await?;
    let mut resp = core
        .call_provider(
            ctx,
            provider,
            "search",
            client.search(provider, account, query, limit, offset, timeout),
        )
        .await?;
    // The cursor advances by what the plugin returned, before filtering, so
    // plugins that ignore `kinds` still page without gaps.
    let next = next_cursor(resp.has_more, offset, resp.items.len());
    resp.items.retain(|item| query.wants(item.entity_ref.kind));
    admit(core, ctx, user, provider, &mut resp.items);
    Ok(ProviderSearchPage {
        items: Page {
            items: resp.items,
            next,
        },
        degraded: resp.degraded,
    })
}

pub(crate) async fn fetch(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    refs: Vec<EntityRef>,
) -> Fallible<Vec<ProviderItem>> {
    let mut grouped: BTreeMap<ProviderId, Vec<EntityRef>> = BTreeMap::new();
    for r in refs {
        let Some(provider) = r.source.provider() else {
            return Err(ProvidersFailure::BadRequest(
                "Cannot fetch a local entity from remote providers.",
            )
            .boxed());
        };
        grouped.entry(provider.clone()).or_default().push(r);
    }
    let mut out = Vec::new();
    for (provider, batch) in grouped {
        let client = core.supervisor.client(&provider)?;
        let account = core.require_account_if_needed(ctx, user, &provider).await?;
        let mut items = core
            .call_provider(
                ctx,
                &provider,
                "fetch",
                client.fetch(&provider, account, &batch, BROWSE_TIMEOUT),
            )
            .await?;
        admit(core, ctx, user, &provider, &mut items);
        // Persist `providers_remote_art` before returning so `entities` commits
        // never point to an art hash missing from durable storage.
        let persist_items = items.clone();
        let ctx_p = ctx.clone();
        ctx.blocking(move || {
            for item in &persist_items {
                crate::art::RemoteArt::persist_mapping(&ctx_p, item)?;
            }
            Ok::<(), Box<dyn timbre_kernel::Failure>>(())
        })
        .await??;
        out.extend(items);
    }
    Ok(out)
}

pub(crate) async fn collections(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    provider: &ProviderId,
    kind: CollectionKind,
    limit: usize,
    offset: usize,
) -> Fallible<Page<ProviderItem>> {
    if kind != CollectionKind::Playlists {
        require_capability(
            core,
            provider,
            ProviderCapability::TypedCollections,
            "This provider only lists playlists.",
        )?;
    }
    let client = core.supervisor.client(provider)?;
    let account = core.require_account_if_needed(ctx, user, provider).await?;
    let mut resp = core
        .call_provider(
            ctx,
            provider,
            "collections",
            client.collections(provider, account, kind, limit, offset, BROWSE_TIMEOUT),
        )
        .await?;
    admit(core, ctx, user, provider, &mut resp.items);
    let next = next_cursor(resp.has_more, offset, resp.items.len());
    Ok(Page {
        items: resp.items,
        next,
    })
}

pub(crate) async fn collection_items(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    collection: EntityRef,
    limit: usize,
    offset: usize,
) -> Fallible<Page<ProviderItem>> {
    let Some(provider) = collection.source.provider().cloned() else {
        return Err(ProvidersFailure::BadRequest(
            "Collection reference must target a remote provider.",
        )
        .boxed());
    };
    let client = core.supervisor.client(&provider)?;
    let account = core.require_account_if_needed(ctx, user, &provider).await?;
    let mut resp = core
        .call_provider(
            ctx,
            &provider,
            "collection_items",
            client.collection_items(
                &provider,
                account,
                &collection,
                limit,
                offset,
                BROWSE_TIMEOUT,
            ),
        )
        .await?;
    admit(core, ctx, user, &provider, &mut resp.items);
    let next = next_cursor(resp.has_more, offset, resp.items.len());
    Ok(Page {
        items: resp.items,
        next,
    })
}

pub(crate) fn parse_offset(page: PageRequest<'_>) -> (usize, usize) {
    let offset = page
        .cursor
        .and_then(|c| c.as_str().parse::<usize>().ok())
        .unwrap_or(0);
    (page.limit, offset)
}
