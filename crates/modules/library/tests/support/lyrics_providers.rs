#![expect(
    clippy::unwrap_used,
    reason = "test harness failures must fail the test"
)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use timbre_kernel::catalog::{LyricLine, Lyrics};
use timbre_kernel::entity::{
    AccountView, ArtistCreditRef, Delivery, EntityKind, EntityRef, EntitySnapshot, ProviderId,
    SnapshotScope,
};
use timbre_kernel::identity::UserName;
use timbre_kernel::page::{Page, PageRequest};
use timbre_kernel::providers::{
    AlbumPage, ArtistPage, ClientDrmSession, CollectionKind, FormatPref, LibraryWrite,
    LinkCompletion, LinkStart, Mix, MixSection, Opened, ProviderAuthKind, ProviderCapability,
    ProviderDescriptor, ProviderDiscovery, ProviderHealth, ProviderHealthState, ProviderItem,
    ProviderSearchPage, ProviderStatus, Providers, SearchQuery, StationBatch, StationRequest,
    StreamHead,
};
use timbre_kernel::{BoxFuture, Ctx, Fallible, Port};

/// Configurable fake `Providers` + `ProviderDiscovery` verifying circuit-breaker
/// skipping and priority order (`apple` -> `yandex` -> `tidal` -> `ytm`).
#[derive(Default)]
pub(crate) struct FakeLyricsProviders {
    pub(crate) statuses: Mutex<Vec<ProviderStatus>>,
    pub(crate) snapshots: Mutex<HashMap<EntityRef, ProviderItem>>,
    pub(crate) search_results: Mutex<HashMap<String, Vec<ProviderItem>>>,
    pub(crate) lyrics_map: Mutex<HashMap<EntityRef, Vec<Lyrics>>>,
    pub(crate) search_calls: Mutex<Vec<String>>,
    pub(crate) lyrics_calls: Mutex<Vec<EntityRef>>,
}

impl FakeLyricsProviders {
    pub(crate) fn status_entry(id: &str, open_circuit: bool, has_lyrics: bool) -> ProviderStatus {
        let pid = ProviderId::parse(id).unwrap();
        let mut caps = vec![ProviderCapability::Search, ProviderCapability::Fetch];
        if has_lyrics {
            caps.push(ProviderCapability::Lyrics);
        }
        ProviderStatus {
            descriptor: ProviderDescriptor {
                id: pid,
                display_name: id.to_owned(),
                version: "1.0.0".to_owned(),
                auth_kind: ProviderAuthKind::None,
                deliveries: vec![Delivery::Bytes],
                supports_search: true,
                supports_collections: false,
                capabilities: caps,
                account_optional: true,
            },
            health: ProviderHealth::Ready,
            health_state: if open_circuit {
                ProviderHealthState::AuthExpired
            } else {
                ProviderHealthState::Healthy
            },
            degraded_reason: open_circuit.then(|| "Session expired".to_owned()),
            retry_after_secs: open_circuit.then_some(300),
            account_linked: true,
            account_display: None,
        }
    }

    pub(crate) fn track_item(
        provider: &str,
        native_id: &str,
        artist: &str,
        title: &str,
        duration_ms: u64,
    ) -> ProviderItem {
        let entity_ref =
            EntityRef::parse_wire(EntityKind::Track, &format!("{provider}~{native_id}")).unwrap();
        ProviderItem {
            entity_ref,
            snapshot: EntitySnapshot {
                title: title.to_owned(),
                artists: vec![ArtistCreditRef {
                    id: String::new(),
                    name: artist.to_owned(),
                    role: None,
                }],
                duration_ms: Some(duration_ms),
                ..EntitySnapshot::default()
            },
            delivery: Delivery::Bytes,
            scope: SnapshotScope::Public,
            art_key: None,
            art_url: None,
            art_url_expires_at_ms: None,
            unknown_fields: Vec::new(),
        }
    }
}

impl Port for FakeLyricsProviders {}

impl Providers for FakeLyricsProviders {
    fn status(&self, _: &Ctx, _: &UserName) -> BoxFuture<Fallible<Vec<ProviderStatus>>> {
        let out = self.statuses.lock().unwrap().clone();
        Box::pin(async move { Ok(out) })
    }
    fn begin_link(
        &self,
        _: &Ctx,
        _: &UserName,
        _: &ProviderId,
        _: Option<&str>,
        _: Option<&str>,
    ) -> BoxFuture<Fallible<LinkStart>> {
        unreachable!()
    }
    fn complete_link(
        &self,
        _: &Ctx,
        _: &UserName,
        _: &ProviderId,
        _: LinkCompletion,
    ) -> BoxFuture<Fallible<ProviderStatus>> {
        unreachable!()
    }
    fn unlink(&self, _: &Ctx, _: &UserName, _: &ProviderId) -> BoxFuture<Fallible> {
        unreachable!()
    }
    fn search(
        &self,
        _: &Ctx,
        _: &UserName,
        provider: &ProviderId,
        _: SearchQuery,
        _: usize,
        _: usize,
    ) -> BoxFuture<Fallible<ProviderSearchPage>> {
        self.search_calls
            .lock()
            .unwrap()
            .push(provider.as_str().to_owned());
        let items = self
            .search_results
            .lock()
            .unwrap()
            .get(provider.as_str())
            .cloned()
            .unwrap_or_default();
        Box::pin(async move {
            Ok(ProviderSearchPage {
                items: Page { items, next: None },
                degraded: None,
            })
        })
    }
    fn fetch(
        &self,
        _: &Ctx,
        _: &UserName,
        refs: Vec<EntityRef>,
    ) -> BoxFuture<Fallible<Vec<ProviderItem>>> {
        let map = self.snapshots.lock().unwrap();
        let out = refs
            .into_iter()
            .filter_map(|r| map.get(&r).cloned())
            .collect();
        Box::pin(async move { Ok(out) })
    }
    fn collections(
        &self,
        _: &Ctx,
        _: &UserName,
        _: &ProviderId,
        _: CollectionKind,
        _: PageRequest<'_>,
    ) -> BoxFuture<Fallible<Page<ProviderItem>>> {
        unreachable!()
    }
    fn collection_items(
        &self,
        _: &Ctx,
        _: &UserName,
        _: EntityRef,
        _: PageRequest<'_>,
    ) -> BoxFuture<Fallible<Page<ProviderItem>>> {
        unreachable!()
    }
    fn probe_head(
        &self,
        _: &Ctx,
        _: &UserName,
        _: EntityRef,
        _: Vec<FormatPref>,
    ) -> BoxFuture<Fallible<StreamHead>> {
        unreachable!()
    }
    fn open(
        &self,
        _: &Ctx,
        _: &UserName,
        _: EntityRef,
        _: Vec<FormatPref>,
        _: Duration,
    ) -> BoxFuture<Fallible<Opened>> {
        unreachable!()
    }
    fn account_view(&self, _: &UserName) -> AccountView {
        AccountView {
            providers: Vec::new(),
        }
    }
    fn cached_snapshot(&self, _: &UserName, entity_ref: &EntityRef) -> Option<ProviderItem> {
        self.snapshots.lock().unwrap().get(entity_ref).cloned()
    }
    fn client_drm_session(
        &self,
        _: &Ctx,
        _: &UserName,
        _: &ProviderId,
        _: &str,
    ) -> BoxFuture<Fallible<ClientDrmSession>> {
        unreachable!()
    }
}

impl ProviderDiscovery for FakeLyricsProviders {
    fn lyrics(&self, _: &Ctx, _: &UserName, track: EntityRef) -> BoxFuture<Fallible<Vec<Lyrics>>> {
        self.lyrics_calls.lock().unwrap().push(track.clone());
        let out = self
            .lyrics_map
            .lock()
            .unwrap()
            .get(&track)
            .cloned()
            .unwrap_or_default();
        Box::pin(async move { Ok(out) })
    }
    fn album(&self, _: &Ctx, _: &UserName, _: EntityRef) -> BoxFuture<Fallible<AlbumPage>> {
        unreachable!()
    }
    fn artist(&self, _: &Ctx, _: &UserName, _: EntityRef) -> BoxFuture<Fallible<ArtistPage>> {
        unreachable!()
    }
    fn related(
        &self,
        _: &Ctx,
        _: &UserName,
        _: EntityRef,
        _: PageRequest<'_>,
    ) -> BoxFuture<Fallible<Page<ProviderItem>>> {
        unreachable!()
    }
    fn station(
        &self,
        _: &Ctx,
        _: &UserName,
        _: StationRequest,
    ) -> BoxFuture<Fallible<StationBatch>> {
        unreachable!()
    }
    fn mixes(&self, _: &Ctx, _: &UserName, _: &ProviderId) -> BoxFuture<Fallible<Vec<Mix>>> {
        unreachable!()
    }
    fn mix_feed(&self, _: &Ctx, _: &UserName) -> BoxFuture<Fallible<Vec<MixSection>>> {
        unreachable!()
    }
    fn write(&self, _: &Ctx, _: &UserName, _: &ProviderId, _: LibraryWrite) -> BoxFuture<Fallible> {
        unreachable!()
    }
}

pub(crate) fn synced_fixture(label: &str) -> Lyrics {
    Lyrics {
        language: Some("en".to_owned()),
        description: None,
        synced: true,
        lines: vec![
            LyricLine {
                start: Some(Duration::from_millis(100)),
                text: Arc::from(format!("{label} line 1")),
                words: Vec::new(),
            },
            LyricLine {
                start: Some(Duration::from_millis(400)),
                text: Arc::from(format!("{label} line 2")),
                words: Vec::new(),
            },
            LyricLine {
                start: Some(Duration::from_millis(700)),
                text: Arc::from(format!("{label} line 3")),
                words: Vec::new(),
            },
        ],
    }
}
