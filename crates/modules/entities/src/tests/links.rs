//! Strong-key auto-linking and aliases against a stub `Catalog`.

use super::fakes::setup_with;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use timbre_kernel::catalog::{
    Album, AlbumDetail, AlbumOrder, Artist, ArtistDetail, Catalog, CatalogSyncPage, Genre,
    KeyedTrack, Lyrics, MediaSource, OpenedMedia, RandomTracksFilter, ScanStatus, SearchResults,
    SearchWindows, Track, TrackKey,
};
use timbre_kernel::entities::Entities;
use timbre_kernel::entity::{
    EntityChange, EntityKind, EntityRef, LinkOrigin, ProviderId, Resolved, Retention, SnapshotScope,
};
use timbre_kernel::identity::UserName;
use timbre_kernel::page::{Page, PageRequest};
use timbre_kernel::{Ctx, Fallible, Port, SyncCursor, block_on};

/// Answers only strong-key lookups, from a fixed `isrc -> track ids` table.
struct KeyCatalog(HashMap<&'static str, Vec<&'static str>>);

impl Port for KeyCatalog {}

impl Catalog for KeyCatalog {
    fn tracks_by_key(&self, _: &Ctx, key: TrackKey, values: &[&str]) -> Fallible<Vec<KeyedTrack>> {
        let mut out = Vec::new();
        for value in values {
            for track in self
                .0
                .get(value)
                .filter(|_| key == TrackKey::Isrc)
                .into_iter()
                .flatten()
            {
                out.push(KeyedTrack {
                    value: (*value).to_owned(),
                    track_id: (*track).to_owned(),
                });
            }
        }
        Ok(out)
    }
    fn artists(&self, _: &Ctx, _: PageRequest<'_>) -> Fallible<Page<Artist>> {
        unreachable!()
    }
    fn artist(&self, _: &Ctx, _: &str, _: PageRequest<'_>) -> Fallible<ArtistDetail> {
        unreachable!()
    }
    fn album(&self, _: &Ctx, _: &str, _: PageRequest<'_>) -> Fallible<AlbumDetail> {
        unreachable!()
    }
    fn track(&self, _: &Ctx, _: &str) -> Fallible<Track> {
        unreachable!()
    }
    fn tracks(&self, _: &Ctx, _: &[&str], _: PageRequest<'_>) -> Fallible<Page<Track>> {
        unreachable!()
    }
    fn track_durations(&self, _: &Ctx, _: &[&str]) -> Fallible<Vec<(String, Duration)>> {
        unreachable!()
    }
    fn albums_by_ids(&self, _: &Ctx, _: &[&str], _: PageRequest<'_>) -> Fallible<Page<Album>> {
        unreachable!()
    }
    fn artists_by_ids(&self, _: &Ctx, _: &[&str], _: PageRequest<'_>) -> Fallible<Page<Artist>> {
        unreachable!()
    }
    fn albums(&self, _: &Ctx, _: AlbumOrder<'_>, _: PageRequest<'_>) -> Fallible<Page<Album>> {
        unreachable!()
    }
    fn genres(&self, _: &Ctx, _: PageRequest<'_>) -> Fallible<Page<Genre>> {
        unreachable!()
    }
    fn tracks_by_genre(&self, _: &Ctx, _: &str, _: usize, _: usize) -> Fallible<Page<Track>> {
        unreachable!()
    }
    fn random_tracks(&self, _: &Ctx, _: RandomTracksFilter<'_>, _: usize) -> Fallible<Vec<Track>> {
        unreachable!()
    }
    fn artist_tracks(&self, _: &Ctx, _: &str, _: PageRequest<'_>) -> Fallible<Page<Track>> {
        unreachable!()
    }
    fn search(&self, _: &Ctx, _: &str, _: SearchWindows) -> Fallible<SearchResults> {
        unreachable!()
    }
    fn lyrics(&self, _: &Ctx, _: &str, _: PageRequest<'_>) -> Fallible<Page<Lyrics>> {
        unreachable!()
    }
    fn media_source(&self, _: &Ctx, _: &str) -> Fallible<MediaSource> {
        unreachable!()
    }
    fn open_media(&self, _: &Ctx, _: &str) -> Fallible<OpenedMedia> {
        unreachable!()
    }
    fn scan_status(&self, _: &Ctx) -> Fallible<ScanStatus> {
        unreachable!()
    }
    fn start_scan(&self, _: &Ctx, _: bool) -> Fallible<ScanStatus> {
        unreachable!()
    }
    fn sync_since(&self, _: &Ctx, _: SyncCursor, _: usize) -> Fallible<CatalogSyncPage> {
        unreachable!()
    }
}

fn track(native: &str) -> EntityRef {
    EntityRef::remote(
        ProviderId::parse("sc").expect("sc"),
        EntityKind::Track,
        native,
    )
    .expect("ref")
}

fn local_links(
    entities: &dyn Entities,
    ctx: &Ctx,
    user: &UserName,
    id: &str,
) -> Vec<(String, LinkOrigin)> {
    let resolved = entities
        .resolve_stored(ctx, user, EntityKind::Track, &[id])
        .expect("resolve");
    let entity = resolved[0].entity().expect("stored");
    entity
        .sources
        .iter()
        .filter(|l| l.source.is_local())
        .map(|l| (l.native.as_str().to_owned(), l.origin))
        .collect()
}

fn setup_keyed(label: &str) -> (super::fakes::TempDir, Arc<timbre_kernel::Kernel>) {
    let catalog = Arc::new(KeyCatalog(HashMap::from([
        ("USAAA2600001", vec!["7"]),
        ("USBBB2600002", vec!["8"]),
    ])));
    let (dir, kernel, providers, _) = setup_with(label, move |reg| {
        reg.provide::<dyn Catalog>(catalog as Arc<dyn Catalog>)
            .expect("catalog");
    });
    providers.add_keyed("k1", "US-AAA-26-00001");
    providers.add_keyed("k2", "USAAA2600001");
    providers.add_keyed("k3", "usbbb2600002");
    (dir, kernel)
}

#[test]
fn a_key_shared_by_two_of_a_users_entities_only_suggests() {
    let (_dir, kernel) = setup_keyed("shared-key");
    let ctx = Ctx::root(&kernel);
    let entities = ctx.ports().get::<dyn Entities>().expect("Entities");
    let alice = UserName::parse_canonical("alice").expect("alice");
    let bob = UserName::parse_canonical("bob").expect("bob");
    let refs = vec![track("k1"), track("k2"), track("k3")];
    block_on(entities.materialize(&ctx, &alice, refs, Retention::Durable)).expect("alice");
    block_on(entities.materialize(&ctx, &bob, vec![track("k1")], Retention::Durable)).expect("bob");

    let suggested = vec![("7".to_owned(), LinkOrigin::Suggested)];
    assert_eq!(local_links(&*entities, &ctx, &alice, "sc~k1"), suggested);
    assert_eq!(local_links(&*entities, &ctx, &alice, "sc~k2"), suggested);
    assert_eq!(
        entities.local_source(&ctx, &alice, "sc~k1").expect("k1"),
        None
    );
    assert_eq!(
        local_links(&*entities, &ctx, &alice, "sc~k3"),
        vec![("8".to_owned(), LinkOrigin::Isrc)]
    );
    assert_eq!(
        entities.local_source(&ctx, &alice, "sc~k3").expect("k3"),
        Some("8".to_owned())
    );
    // Bob keeps only one entity under the key, so his links automatically.
    assert_eq!(
        entities.local_source(&ctx, &bob, "sc~k1").expect("bob k1"),
        Some("7".to_owned())
    );
}

#[test]
fn an_alias_redirects_in_sync_and_resolution_and_can_be_undone() {
    let (_dir, kernel) = setup_keyed("alias");
    let ctx = Ctx::root(&kernel);
    let entities = ctx.ports().get::<dyn Entities>().expect("Entities");
    let alice = UserName::parse_canonical("alice").expect("alice");
    let refs = vec![track("k2"), track("k3")];
    block_on(entities.materialize(&ctx, &alice, refs, Retention::Durable)).expect("mat");
    let before = entities
        .sync_since(&ctx, &alice, SyncCursor::START, 100)
        .expect("sync")
        .next_cursor;

    entities
        .record_alias(&ctx, &alice, "sc~k2", "sc~k3")
        .expect("alias");
    assert!(
        entities
            .record_alias(&ctx, &alice, "sc~k3", "sc~k2")
            .is_err()
    );
    let merged = entities
        .resolve_stored(&ctx, &alice, EntityKind::Track, &["sc~k2"])
        .expect("resolve");
    let Resolved::Present(entity) = &merged[0] else {
        panic!("the alias resolves to the surviving entity");
    };
    assert_eq!(entity.canonical_id, "sc~k3");
    let natives: Vec<&str> = entity.sources.iter().map(|l| l.native.as_str()).collect();
    assert_eq!(natives, ["k2", "k3", "7", "8"]);
    let delta = entities
        .sync_since(&ctx, &alice, before, 100)
        .expect("delta");
    assert!(delta.changes.iter().any(|c| matches!(
        c,
        EntityChange::Alias { from_id, to_id, .. } if from_id == "sc~k2" && to_id == "sc~k3"
    )));

    entities
        .remove_alias(&ctx, &alice, "sc~k2")
        .expect("unalias");
    let restored = entities
        .resolve_stored(&ctx, &alice, EntityKind::Track, &["sc~k2"])
        .expect("resolve");
    assert_eq!(restored[0].entity().expect("k2").canonical_id, "sc~k2");
}

#[test]
fn linked_art_id_requires_same_user_and_public_art_scope() {
    let catalog = Arc::new(KeyCatalog(HashMap::from([
        ("USPUB2600001", vec!["10"]),
        ("USACC2600002", vec!["11"]),
    ])));
    let (_dir, kernel, providers, _) = setup_with("linked-art-scope", move |reg| {
        reg.provide::<dyn Catalog>(catalog as Arc<dyn Catalog>)
            .expect("catalog");
    });
    let pub_art = "pa~11111111111111111111111111111111";
    let acc_art = "pa~22222222222222222222222222222222";
    providers.add_scoped_art("pub1", "USPUB2600001", pub_art, SnapshotScope::Public);
    providers.add_scoped_art("acc1", "USACC2600002", acc_art, SnapshotScope::Account);

    let ctx = Ctx::root(&kernel);
    let entities = ctx.ports().get::<dyn Entities>().expect("Entities");
    let alice = UserName::parse_canonical("alice").expect("alice");
    let bob = UserName::parse_canonical("bob").expect("bob");

    block_on(entities.materialize(
        &ctx,
        &alice,
        vec![track("pub1"), track("acc1")],
        Retention::Durable,
    ))
    .expect("materialize");

    // Public art returns for the owning user, never for another user.
    assert_eq!(
        entities
            .linked_art_id(&ctx, &alice, "10")
            .expect("alice pub"),
        Some(pub_art.to_owned())
    );
    assert_eq!(
        entities.linked_art_id(&ctx, &bob, "10").expect("bob pub"),
        None
    );

    // Account-scoped art is never promoted even for its owner.
    assert_eq!(
        entities
            .linked_art_id(&ctx, &alice, "11")
            .expect("alice acc"),
        None
    );

    // Legacy rows with NULL art_scope are never promoted.
    crate::config::shared_db(&ctx)
        .expect("shared_db")
        .get(&ctx)
        .expect("db")
        .write(|tx| {
            tx.execute(
                "UPDATE entities_item SET art_scope = NULL WHERE user = 'alice' AND canonical_id = 'sc~pub1'",
                [],
            )
            .expect("clear art_scope");
            Ok(())
        })
        .expect("write");
    assert_eq!(
        entities
            .linked_art_id(&ctx, &alice, "10")
            .expect("alice legacy null"),
        None
    );
}
