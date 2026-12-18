//! Personal stations and generated playlists: one provider's list and the
//! cross-provider feed.

use crate::browse::admit;
use crate::discovery::open;
use crate::log_events;
use crate::service::ProvidersCore;
use crate::supervisor::SlotSummary;
use crate::unified::fanout::{SourceOutcome, join_all, run_source_within};
use std::sync::Arc;
use std::time::Duration;
use timbre_kernel::entity::ProviderId;
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{
    Mix, MixKind, MixSection, ProviderCapability, ProviderHealth, UnifiedSourceState,
};
use timbre_kernel::{Ctx, Fallible, log};

const FEED_TIMEOUT: Duration = Duration::from_secs(8);
const BOOT_WAIT: Duration = Duration::from_secs(2);

pub(crate) async fn list(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    provider: &ProviderId,
    timeout: Duration,
) -> Fallible<Vec<Mix>> {
    let (client, account) = open(
        core,
        ctx,
        user,
        provider,
        ProviderCapability::Mixes,
        "This provider does not offer mixes.",
    )
    .await?;
    let mut mixes = core
        .call_provider(
            ctx,
            provider,
            "mixes",
            client.mixes(provider, account, timeout),
        )
        .await?;
    let art_secret = core.vault.art_secret();
    for mix in &mut mixes {
        match mix.kind {
            MixKind::Playlist => {
                admit(
                    core,
                    ctx,
                    user,
                    provider,
                    std::slice::from_mut(&mut mix.item),
                );
            }
            // A station id is no playlist: a cached snapshot would let it be
            // saved as one.
            MixKind::Station => {
                core.art
                    .stamp_ephemeral(provider, user, art_secret.as_ref(), &mut mix.item);
            }
        }
    }
    Ok(mixes)
}

/// Why `slot` is not asked, if it is not.
fn skip_reason(core: &ProvidersCore, user: &UserName, slot: &SlotSummary) -> Option<String> {
    let id = &slot.descriptor.id;
    if slot.health != ProviderHealth::Ready {
        return Some(slot.health.as_str().to_owned());
    }
    let breaker = core.breaker.snapshot(id);
    if breaker.is_open {
        return Some(breaker.health_state.as_str().to_owned());
    }
    (slot.requires_account && !core.accounts.is_linked(user, id))
        .then(|| "account_not_linked".to_owned())
}

async fn section(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    slot: SlotSummary,
) -> MixSection {
    let skipped = skip_reason(core, user, &slot);
    let provider = slot.descriptor.id;
    let provider_name = slot.descriptor.display_name;
    if let Some(reason) = skipped {
        return MixSection {
            provider,
            provider_name,
            state: UnifiedSourceState::Skipped,
            error: Some(reason),
            mixes: Vec::new(),
        };
    }
    let SourceOutcome { items, status, .. } = run_source_within(
        ctx,
        provider.as_str().to_owned(),
        provider_name.clone(),
        FEED_TIMEOUT,
        list(core, ctx, user, &provider, FEED_TIMEOUT),
    )
    .await;
    if let Some(code) = &status.error {
        log!(
            ctx,
            warn,
            log_events::MIXES_SOURCE_FAILED,
            provider = provider.as_str(),
            state = status.state.as_str(),
            code = code.as_str(),
            elapsed_ms = status.elapsed_ms
        );
    }
    MixSection {
        provider,
        provider_name,
        state: status.state,
        error: status.error,
        mixes: items,
    }
}

pub(crate) async fn feed(core: &Arc<ProvidersCore>, ctx: &Ctx, user: &UserName) -> Vec<MixSection> {
    core.supervisor.wait_initial_startup(ctx, BOOT_WAIT).await;
    let asked = core
        .supervisor
        .summaries()
        .into_iter()
        .filter(|slot| {
            // Before its first handshake a plugin has not declared anything.
            slot.health != ProviderHealth::Disabled
                && (slot.health != ProviderHealth::Ready
                    || slot.descriptor.supports(ProviderCapability::Mixes))
        })
        .map(|slot| section(core, ctx, user, slot))
        .collect();
    join_all(asked).await
}
