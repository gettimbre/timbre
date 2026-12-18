//! Real `provider-fixture` tests of the mix feed and of playing its entries.

use crate::tests_discovery::{names, track, with_fixture};
use timbre_kernel::PageRequest;
use timbre_kernel::entity::{EntityKind, EntityRef};
use timbre_kernel::providers::{
    MixKind, ProviderDiscovery, Providers, StationAction, StationRequest, UnifiedSourceState,
};

const ANONYMOUS: &str =
    "[providers.plugins.fixture.env]\nTIMBRE_FIXTURE_ACCOUNT_OPTIONAL = \"1\"\n";

fn start(station: Option<EntityRef>, seed: Option<EntityRef>) -> StationRequest {
    StationRequest {
        provider: names().1,
        action: StationAction::Start,
        seed,
        station,
        session: None,
        event: None,
        track: None,
        position_ms: None,
    }
}

#[test]
fn every_feed_entry_opens_by_its_own_id() {
    with_fixture("mixes", ANONYMOUS, |ctx| async move {
        let (alice, fixture) = names();
        let discovery = ctx
            .ports()
            .get::<dyn ProviderDiscovery>()
            .expect("discovery");
        let sections = discovery.mix_feed(&ctx, &alice).await.expect("feed");
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].provider, fixture);
        assert_eq!(sections[0].state, UnifiedSourceState::Ok);
        let mixes = &sections[0].mixes;
        let kinds: Vec<_> = mixes.iter().map(|m| m.kind).collect();
        assert_eq!(kinds, [MixKind::Station, MixKind::Playlist]);
        assert!(mixes[0].item.snapshot.art_id.is_some());

        let station = mixes[0].item.entity_ref.clone();
        let batch = discovery
            .station(&ctx, &alice, start(Some(station.clone()), None))
            .await
            .expect("listed station starts");
        assert_eq!(batch.session, "st-focus");

        let err = discovery
            .station(&ctx, &alice, start(Some(station), Some(track("t1"))))
            .await
            .expect_err("a station and a seed contradict each other");
        assert_eq!(err.status(), 400);

        let first_page = PageRequest {
            limit: 10,
            cursor: None,
        };
        let items = ctx
            .ports()
            .get::<dyn Providers>()
            .expect("Providers")
            .collection_items(&ctx, &alice, mixes[1].item.entity_ref.clone(), first_page)
            .await
            .expect("listed playlist opens");
        assert_eq!(items.items.len(), 3);
        assert!(items.items.iter().all(|i| {
            i.entity_ref.kind == EntityKind::Track
                && i.entity_ref.source.provider() == Some(&fixture)
        }));
    });
}

#[test]
fn an_unlinked_provider_is_reported_and_one_without_mixes_is_left_out() {
    with_fixture("mixes-unlinked", "", |ctx| async move {
        let (alice, _) = names();
        let discovery = ctx
            .ports()
            .get::<dyn ProviderDiscovery>()
            .expect("discovery");
        let sections = discovery.mix_feed(&ctx, &alice).await.expect("feed");
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].state, UnifiedSourceState::Skipped);
        assert_eq!(sections[0].error.as_deref(), Some("account_not_linked"));
    });
    let legacy = "[providers.plugins.fixture.env]\nTIMBRE_FIXTURE_LEGACY = \"1\"\n";
    with_fixture("mixes-legacy", legacy, |ctx| async move {
        let (alice, fixture) = names();
        let discovery = ctx
            .ports()
            .get::<dyn ProviderDiscovery>()
            .expect("discovery");
        let sections = discovery.mix_feed(&ctx, &alice).await.expect("feed");
        assert!(sections.is_empty());
        let err = discovery
            .mixes(&ctx, &alice, &fixture)
            .await
            .expect_err("mixes not advertised");
        assert_eq!(err.status(), 501);
    });
}
