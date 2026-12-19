//! Test doubles for `timbre-entities` unit tests.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use timbre_edge_sqlite::SharedDatabase;
use timbre_kernel::entity::{
    AccountView, ArtistCreditRef, AudioFormat, Delivery, EntityKind, EntityMeta, EntityRef,
    EntitySnapshot, Loudness, PreviewInfo, ProviderAccountState, ProviderId, SnapshotScope,
};
use timbre_kernel::identity::UserName;
use timbre_kernel::page::{Page, PageRequest};
use timbre_kernel::playlists::{
    CreatePlaylist, PlaylistDetail, PlaylistSummary, PlaylistSyncPage, Playlists, UpdatePlaylist,
};
use timbre_kernel::providers::{
    ClientDrmSession, CollectionKind, FormatPref, LinkCompletion, LinkStart, Opened,
    ProviderHealth, ProviderItem, ProviderSearchPage, ProviderStatus, Providers, SearchQuery,
    StreamHead,
};
use timbre_kernel::testing::Shared;
use timbre_kernel::{
    BoxFuture, Ctx, Fallible, Format, LogFilter, Logger, Port, Registry, Resources, SyncCursor,
    ThreadRuntime,
};

pub(super) struct TempDir(PathBuf);

impl TempDir {
    pub(super) fn new(label: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "timbre-entities-test-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        Self(dir)
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) struct StubProviders {
    cached: Mutex<HashMap<String, ProviderItem>>,
    fetchable: Mutex<HashMap<String, ProviderItem>>,
    pub(super) linked_alice: AtomicBool,
    pub(super) remembered_art: AtomicUsize,
}

impl Port for StubProviders {}

impl StubProviders {
    pub(super) fn new() -> Self {
        let mut cached = HashMap::new();
        let mut fetchable = HashMap::new();
        let sc = ProviderId::parse("sc").expect("sc");
        cached.insert(
            "sc~t1".to_owned(),
            mk_item(&sc, "t1", "Cached Track", Delivery::Bytes),
        );
        fetchable.insert(
            "sc~t2".to_owned(),
            mk_item(&sc, "t2", "Fetched Track", Delivery::Timed),
        );
        fetchable.insert(
            "sc~t3".to_owned(),
            mk_item(&sc, "t3", "Third Track", Delivery::Bytes),
        );
        fetchable.insert(
            "sc~drm".to_owned(),
            mk_item(&sc, "drm", "DRM Track", Delivery::ClientDrm),
        );
        Self {
            cached: Mutex::new(cached),
            fetchable: Mutex::new(fetchable),
            linked_alice: AtomicBool::new(true),
            remembered_art: AtomicUsize::new(0),
        }
    }
    /// Make `sc~<native>` fetchable with the given `isrc`, `art_id` and `scope`.
    pub(super) fn add_scoped_art(
        &self,
        native: &str,
        isrc: &str,
        art_id: &str,
        scope: SnapshotScope,
    ) {
        self.add_keyed(native, isrc);
        if let Some(item) = self
            .fetchable
            .lock()
            .expect("lock")
            .get_mut(&format!("sc~{native}"))
        {
            item.snapshot.art_id = Some(art_id.to_owned());
            item.scope = scope;
        }
    }

    /// Make `sc~<native>` fetchable as a byte track carrying `isrc`.
    pub(super) fn add_keyed(&self, native: &str, isrc: &str) {
        let sc = ProviderId::parse("sc").expect("sc");
        let mut item = mk_item(&sc, native, native, Delivery::Bytes);
        item.snapshot.isrc = Some(isrc.to_owned());
        item.snapshot.meta = EntityMeta::default();
        self.fetchable
            .lock()
            .expect("lock")
            .insert(format!("sc~{native}"), item);
    }
}

pub(super) fn sample_meta() -> EntityMeta {
    EntityMeta {
        release_date: Some("2024-05-01".to_owned()),
        genres: vec!["Rock".to_owned()],
        bpm: Some(128),
        loudness: Loudness {
            replay_gain_db: Some(-6.5),
            peak: None,
            lufs: Some(-9.0),
        },
        preview: Some(PreviewInfo {
            is_preview: true,
            full_duration_ms: Some(200_000),
        }),
        formats: vec![AudioFormat {
            codec: "flac".to_owned(),
            bitrate_kbps: None,
            sample_rate_hz: Some(96_000),
            bit_depth: Some(24),
            lossless: Some(true),
        }],
        ext: Some(r#"{"vendor":1}"#.to_owned()),
        ..EntityMeta::default()
    }
}

fn mk_item(provider: &ProviderId, native: &str, title: &str, delivery: Delivery) -> ProviderItem {
    ProviderItem {
        entity_ref: EntityRef::remote(provider.clone(), EntityKind::Track, native).expect("ref"),
        snapshot: EntitySnapshot {
            title: title.to_owned(),
            duration_ms: Some(180_000),
            art_id: Some("pa~0123456789abcdef0123456789abcdef".to_owned()),
            artists: vec![ArtistCreditRef {
                id: "sc~a1".to_owned(),
                name: "Guest".to_owned(),
                role: Some("featured".to_owned()),
            }],
            meta: sample_meta(),
            ..EntitySnapshot::default()
        },
        delivery,
        scope: SnapshotScope::Public,
        art_key: Some(format!("art_{native}")),
        art_url: None,
        art_url_expires_at_ms: None,
        unknown_fields: Vec::new(),
    }
}

impl Providers for StubProviders {
    fn status(&self, _: &Ctx, _: &UserName) -> BoxFuture<Fallible<Vec<ProviderStatus>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn begin_link(
        &self,
        _: &Ctx,
        _: &UserName,
        _: &ProviderId,
        _: Option<&str>,
        _: Option<&str>,
    ) -> BoxFuture<Fallible<LinkStart>> {
        Box::pin(async { unreachable!() })
    }
    fn complete_link(
        &self,
        _: &Ctx,
        _: &UserName,
        _: &ProviderId,
        _: LinkCompletion,
    ) -> BoxFuture<Fallible<ProviderStatus>> {
        Box::pin(async { unreachable!() })
    }
    fn unlink(&self, _: &Ctx, _: &UserName, _: &ProviderId) -> BoxFuture<Fallible> {
        Box::pin(async { Ok(()) })
    }
    fn search(
        &self,
        _: &Ctx,
        _: &UserName,
        _: &ProviderId,
        _: SearchQuery,
        _: usize,
        _: usize,
    ) -> BoxFuture<Fallible<ProviderSearchPage>> {
        Box::pin(async { unreachable!() })
    }
    fn fetch(
        &self,
        _: &Ctx,
        _: &UserName,
        refs: Vec<EntityRef>,
    ) -> BoxFuture<Fallible<Vec<ProviderItem>>> {
        let items: Vec<ProviderItem> = {
            let map = self.fetchable.lock().expect("lock");
            refs.iter()
                .filter_map(|r| map.get(&r.encode_wire()).cloned())
                .collect()
        };
        Box::pin(async move { Ok(items) })
    }
    fn collections(
        &self,
        _: &Ctx,
        _: &UserName,
        _: &ProviderId,
        _: CollectionKind,
        _: PageRequest<'_>,
    ) -> BoxFuture<Fallible<Page<ProviderItem>>> {
        Box::pin(async { unreachable!() })
    }
    fn collection_items(
        &self,
        _: &Ctx,
        _: &UserName,
        _: EntityRef,
        _: PageRequest<'_>,
    ) -> BoxFuture<Fallible<Page<ProviderItem>>> {
        Box::pin(async { unreachable!() })
    }
    fn probe_head(
        &self,
        _: &Ctx,
        _: &UserName,
        _: EntityRef,
        _: Vec<FormatPref>,
    ) -> BoxFuture<Fallible<StreamHead>> {
        Box::pin(async { unreachable!() })
    }
    fn open(
        &self,
        _: &Ctx,
        _: &UserName,
        _: EntityRef,
        _: Vec<FormatPref>,
        _: Duration,
    ) -> BoxFuture<Fallible<Opened>> {
        Box::pin(async { unreachable!() })
    }
    fn account_view(&self, user: &UserName) -> AccountView {
        AccountView {
            providers: vec![ProviderAccountState {
                provider: ProviderId::parse("sc").expect("sc"),
                health: ProviderHealth::Ready,
                linked: user.as_str() == "alice" && self.linked_alice.load(Ordering::SeqCst),
                requires_account: true,
            }],
        }
    }
    fn cached_snapshot(&self, _: &UserName, entity_ref: &EntityRef) -> Option<ProviderItem> {
        self.cached
            .lock()
            .expect("lock")
            .get(&entity_ref.encode_wire())
            .cloned()
    }
    fn remember_art(&self, _: &Ctx, _: &ProviderItem) -> Fallible {
        self.remembered_art.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn client_drm_session(
        &self,
        _: &Ctx,
        _: &UserName,
        _: &ProviderId,
        _: &str,
    ) -> BoxFuture<Fallible<ClientDrmSession>> {
        Box::pin(async { unreachable!() })
    }
}

pub(super) struct StubPlaylists(pub(super) Mutex<Vec<String>>);
impl Port for StubPlaylists {}

impl Playlists for StubPlaylists {
    fn list(
        &self,
        _: &Ctx,
        _: &UserName,
        _: Option<&UserName>,
        _: PageRequest<'_>,
    ) -> Fallible<Page<PlaylistSummary>> {
        unreachable!()
    }
    fn get(&self, _: &Ctx, _: &UserName, _: &str, _: PageRequest<'_>) -> Fallible<PlaylistDetail> {
        unreachable!()
    }
    fn create(&self, _: &Ctx, _: &UserName, _: &CreatePlaylist<'_>) -> Fallible<PlaylistSummary> {
        unreachable!()
    }
    fn update(
        &self,
        _: &Ctx,
        _: &UserName,
        _: &str,
        _: &UpdatePlaylist<'_>,
    ) -> Fallible<PlaylistSummary> {
        unreachable!()
    }
    fn delete(&self, _: &Ctx, _: &UserName, _: &str) -> Fallible {
        unreachable!()
    }
    fn sync_since(
        &self,
        _: &Ctx,
        _: &UserName,
        _: SyncCursor,
        _: usize,
    ) -> Fallible<PlaylistSyncPage> {
        unreachable!()
    }
    fn referenced_tracks(
        &self,
        _: &Ctx,
        _: &UserName,
        candidates: &[&str],
    ) -> Fallible<Vec<String>> {
        let kept = self.0.lock().expect("lock");
        Ok(candidates
            .iter()
            .filter(|id| kept.iter().any(|k| k == **id))
            .map(|id| (*id).to_owned())
            .collect())
    }
}

pub(super) fn setup(
    label: &str,
) -> (
    TempDir,
    Arc<timbre_kernel::Kernel>,
    Arc<StubProviders>,
    Arc<StubPlaylists>,
) {
    setup_with(label, |_| {})
}

/// [`setup`] with extra registrations (for example a `Catalog`).
pub(super) fn setup_with(
    label: &str,
    extra: impl FnOnce(&mut Registry),
) -> (
    TempDir,
    Arc<timbre_kernel::Kernel>,
    Arc<StubProviders>,
    Arc<StubPlaylists>,
) {
    let dir = TempDir::new(label);
    let providers = Arc::new(StubProviders::new());
    let playlists = Arc::new(StubPlaylists(Mutex::new(Vec::new())));
    let mut reg = Registry::new()
        .module("entities", crate::register)
        .expect("register");
    reg.provide::<dyn Providers>(Arc::clone(&providers) as Arc<dyn Providers>)
        .expect("providers");
    reg.provide::<dyn Playlists>(Arc::clone(&playlists) as Arc<dyn Playlists>)
        .expect("playlists");
    extra(&mut reg);
    let res = Resources::new()
        .with(Arc::new(SharedDatabase::new(
            dir.path().join("timbre.db"),
            |_, _| Ok(()),
        )))
        .expect("db");
    let logger = Logger::new(
        LogFilter::parse("warn").unwrap_or_default(),
        Format::Json,
        Box::new(Shared::default()),
        timbre_kernel::testing::fixed,
    );
    let kernel = reg.finish_with_resources(logger, Arc::new(ThreadRuntime::new()), res);
    kernel.check_config().expect("config");
    (dir, kernel, providers, playlists)
}
