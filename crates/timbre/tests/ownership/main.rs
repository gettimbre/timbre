//! Ownership upgrade end to end: a remote track the user already keeps in a
//! playlist and stars plays from a local file once one with the same strong
//! key is indexed, under the same id, and manual overrides and the archive
//! gate behave across rescans.

#![expect(
    clippy::unwrap_used,
    reason = "integration assertions must fail loudly"
)]

mod harness;

use harness::{Stack, TONE_FLAC, exists, fixture_pattern_byte, links};
use timbre_edge_api::serde_json::{Value, json};
use timbre_edge_runtime::TokioRuntime;
use timbre_kernel::http::Method;

const T1_ISRC: &str = "USFXT2600001";
const T3_ISRC: &str = "USFXT2600009";
const REMOTE_SIZE: usize = 655_360;

fn remote_t1() -> Vec<u8> {
    (0..u64::try_from(REMOTE_SIZE).unwrap())
        .map(fixture_pattern_byte)
        .collect()
}

fn link(source: &str, native: &str, origin: &str) -> (String, String, String) {
    (source.to_owned(), native.to_owned(), origin.to_owned())
}

fn origin_only() -> Vec<(String, String, String)> {
    vec![link("fixture", "t1", "origin")]
}

#[test]
fn isrc_match_upgrades_a_starred_playlisted_remote_track_to_the_local_file() {
    TokioRuntime::block_on(async {
        let stack = Stack::new("isrc", false).await;
        let (pl_id, cursor) = star_and_playlist_t1(&stack).await;
        let (st, body, local) = stack.stream("fixture~t1").await;
        assert_eq!((st, local), (200, false));
        assert_eq!(body, remote_t1());

        let owned = stack.write_flac(
            "Owned/t1.flac",
            &[("TITLE", "Owned Copy"), ("ISRC", "us-fxt-26-00001")],
        );
        stack.scan(false).await;
        let local_id = stack.local_id("Owned Copy").await;

        let (st, playlist) = stack
            .call(Method::Get, &format!("/api/v1/playlists/{pl_id}"), &[], b"")
            .await;
        assert_eq!(st, 200);
        assert_eq!(
            playlist.pointer("/track_ids/items").unwrap(),
            &json!(["fixture~t1"])
        );
        let (_, full) = stack.call(Method::Get, "/api/v1/sync", &[], b"").await;
        let stars = full.pointer("/activity/stars").unwrap().as_array().unwrap();
        assert_eq!(stars.len(), 1);
        assert_eq!(stars[0].get("id").unwrap(), "fixture~t1");
        let (_, after) = stack
            .call(
                Method::Get,
                "/api/v1/sync",
                &[("entities_since", &cursor)],
                b"",
            )
            .await;
        let upserts = after
            .pointer("/entities/upserts")
            .unwrap()
            .as_array()
            .unwrap();
        let changed: Vec<&Value> = upserts
            .iter()
            .filter(|e| e.get("id").and_then(Value::as_str) == Some("fixture~t1"))
            .collect();
        assert_eq!(changed.len(), 1);
        assert_eq!(
            links(changed[0]),
            vec![
                link("fixture", "t1", "origin"),
                link("local", &local_id, "isrc")
            ]
        );
        assert!(changed[0].get("unavailable").is_none());

        let (st, body, local) = stack.stream("fixture~t1").await;
        assert_eq!((st, local), (200, true));
        assert_eq!(body, owned);
        let ranged = stack
            .send(Method::Head, "/api/v1/stream/fixture~t1", &[], b"")
            .await;
        assert_eq!(ranged.header("accept-ranges"), Some(b"bytes".as_slice()));
        let transcoded = stack
            .send(
                Method::Head,
                "/api/v1/stream/fixture~t1/transcode",
                &[("codec", "mp3")],
                b"",
            )
            .await;
        assert_eq!(transcoded.status, 200);

        overrides_survive_rescans_and_removal_unlinks(&stack, &local_id).await;
    })
    .unwrap();
}

async fn overrides_survive_rescans_and_removal_unlinks(stack: &Stack, local_id: &str) {
    // Rejecting the automatic link restores remote delivery for good.
    let (st, rejected) = stack
        .call(
            Method::Delete,
            &format!("/api/v1/entities/fixture~t1/links/{local_id}"),
            &[],
            b"",
        )
        .await;
    assert_eq!(st, 200);
    assert_eq!(links(&rejected), origin_only());
    stack.scan(true).await;
    assert_eq!(links(&stack.entity("fixture~t1").await), origin_only());
    let (st, body, local) = stack.stream("fixture~t1").await;
    assert_eq!((st, local), (200, false));
    assert_eq!(body, remote_t1());

    // Forgetting the rejection lets the strong key link again.
    let (st, reset) = stack
        .call(
            Method::Delete,
            &format!("/api/v1/entities/fixture~t1/links/{local_id}/override"),
            &[],
            b"",
        )
        .await;
    assert_eq!(st, 200);
    assert_eq!(
        links(&reset),
        vec![
            link("fixture", "t1", "origin"),
            link("local", local_id, "isrc")
        ]
    );

    // Removing the file takes the automatic link away again.
    std::fs::remove_file(stack.path("Owned/t1.flac")).unwrap();
    stack.scan(false).await;
    assert_eq!(links(&stack.entity("fixture~t1").await), origin_only());
}

#[test]
fn ambiguous_keys_only_suggest_and_a_manual_link_survives_rescans() {
    TokioRuntime::block_on(async {
        let stack = Stack::new("ambiguous", false).await;
        let a = stack.write_flac("Dup/a.flac", &[("TITLE", "Dup A"), ("ISRC", T3_ISRC)]);
        stack.write_flac("Dup/b.flac", &[("TITLE", "Dup B"), ("ISRC", T3_ISRC)]);
        stack.write_flac("Solo/t1.flac", &[("TITLE", "Solo"), ("ISRC", T1_ISRC)]);
        stack.scan(false).await;
        let a_id = stack.local_id("Dup A").await;
        let b_id = stack.local_id("Dup B").await;

        // Materialized after the files exist: the reverse direction links too,
        // but two files under one key only suggest.
        for id in ["fixture~t3", "fixture~t1"] {
            assert_eq!(
                stack
                    .send(
                        Method::Put,
                        &format!("/api/v1/favorites/track/{id}"),
                        &[],
                        b""
                    )
                    .await
                    .status,
                204
            );
        }
        let solo = stack.local_id("Solo").await;
        assert_eq!(
            links(&stack.entity("fixture~t1").await),
            vec![
                link("fixture", "t1", "origin"),
                link("local", &solo, "isrc")
            ]
        );
        let suggested = vec![
            link("fixture", "t3", "origin"),
            link("local", &a_id, "suggested"),
            link("local", &b_id, "suggested"),
        ];
        assert_eq!(links(&stack.entity("fixture~t3").await), suggested);
        stack.scan(true).await;
        assert_eq!(links(&stack.entity("fixture~t3").await), suggested);

        let (st, pinned) = stack
            .call(
                Method::Put,
                &format!("/api/v1/entities/fixture~t3/links/{a_id}"),
                &[],
                b"",
            )
            .await;
        assert_eq!(st, 200);
        assert!(links(&pinned).contains(&link("local", &a_id, "user")));
        stack.scan(true).await;
        assert_eq!(
            links(&stack.entity("fixture~t3").await),
            vec![
                link("fixture", "t3", "origin"),
                link("local", &a_id, "user")
            ]
        );
        let (st, body, local) = stack.stream("fixture~t3").await;
        assert_eq!((st, local), (200, true));
        assert_eq!(body, a);

        let (st, missing) = stack
            .call(
                Method::Put,
                "/api/v1/entities/fixture~t3/links/999999",
                &[],
                b"",
            )
            .await;
        assert_eq!(st, 404);
        assert_eq!(
            missing.pointer("/error/code").unwrap(),
            "entities.not_found"
        );
    })
    .unwrap();
}

#[test]
fn archive_requires_an_archivable_byte_source_and_a_configured_import_dir() {
    TokioRuntime::block_on(async {
        let disabled = Stack::new("archive-off", false).await;
        let (st, err) = disabled
            .call(
                Method::Post,
                "/api/v1/entities/fixture~arc1/archive",
                &[],
                b"",
            )
            .await;
        assert_eq!(st, 409);
        assert_eq!(
            err.pointer("/error/code").unwrap(),
            "entities.archive_disabled"
        );
        drop(disabled);

        let stack = Stack::new("archive-on", true).await;
        let resp = stack
            .send_as(
                &stack.bob,
                Method::Post,
                "/api/v1/entities/fixture~arc1/archive",
                &[],
                b"",
            )
            .await;
        assert_eq!(resp.status, 403);
        let err: Value =
            timbre_edge_api::serde_json::from_slice(resp.body.as_bytes().unwrap_or(&[])).unwrap();
        assert_eq!(err.pointer("/error/code").unwrap(), "entities.forbidden");
        assert!(!exists(&stack.path("Archive/fixture/arc1.flac")));

        for refused in ["fixture~t1", "fixture~t2", "fixture~drm1"] {
            let (st, err) = stack
                .call(
                    Method::Post,
                    &format!("/api/v1/entities/{refused}/archive"),
                    &[],
                    b"",
                )
                .await;
            assert_eq!(st, 403, "{refused}");
            assert_eq!(
                err.pointer("/error/code").unwrap(),
                "entities.archive_forbidden"
            );
        }
        assert!(!exists(&stack.path("Archive/fixture/t1.ogg")));

        let (st, done) = stack
            .call(
                Method::Post,
                "/api/v1/entities/fixture~arc1/archive",
                &[],
                b"",
            )
            .await;
        assert_eq!(st, 200, "{done}");
        let track_id = done
            .pointer("/track_id")
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(done.pointer("/id").unwrap(), "fixture~arc1");
        assert_eq!(done.pointer("/bytes").unwrap(), TONE_FLAC.len());
        assert_eq!(done.pointer("/reused").unwrap(), false);
        assert_eq!(
            std::fs::read(stack.path("Archive/fixture/arc1.flac")).unwrap(),
            TONE_FLAC
        );

        let entity = stack.entity("fixture~arc1").await;
        assert_eq!(entity.get("archivable").unwrap(), true);
        assert_eq!(
            links(&entity),
            vec![
                link("fixture", "arc1", "origin"),
                link("local", &track_id, "user")
            ]
        );
        let (st, body, local) = stack.stream("fixture~arc1").await;
        assert_eq!((st, local), (200, true));
        assert_eq!(body, TONE_FLAC);

        let (st, again) = stack
            .call(
                Method::Post,
                "/api/v1/entities/fixture~arc1/archive",
                &[],
                b"",
            )
            .await;
        assert_eq!(st, 200);
        assert_eq!(again.pointer("/reused").unwrap(), true);
        assert_eq!(
            again.pointer("/track_id").unwrap().as_str().unwrap(),
            track_id
        );
    })
    .unwrap();
}

/// Star `fixture~t1`, put it in a playlist, and return the playlist id and
/// the entities sync cursor taken afterwards.
async fn star_and_playlist_t1(stack: &Stack) -> (String, String) {
    assert_eq!(
        stack
            .send(Method::Put, "/api/v1/favorites/track/fixture~t1", &[], b"")
            .await
            .status,
        204
    );
    let (st, created) = stack
        .call(
            Method::Post,
            "/api/v1/playlists",
            &[],
            br#"{"name":"Mine","track_ids":["fixture~t1"]}"#,
        )
        .await;
    assert_eq!(st, 201);
    let pl_id = created.pointer("/id").unwrap().as_str().unwrap().to_owned();
    let (st, before) = stack.call(Method::Get, "/api/v1/sync", &[], b"").await;
    assert_eq!(st, 200);
    let cursor = before
        .pointer("/entities/next_cursor")
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
    (pl_id, cursor)
}
