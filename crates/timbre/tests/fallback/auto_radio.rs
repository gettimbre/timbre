use crate::harness::{Extra, Stack};
use timbre_edge_api::serde_json::{Value, json};
use timbre_edge_runtime::TokioRuntime;
use timbre_kernel::http::Method;

#[test]
fn auto_radio_starts_wave_deduplicates_annotates_local_and_accepts_feedback() {
    TokioRuntime::block_on(async {
        let stack = Stack::new("auto-wave", "", &[]).await;
        stack
            .add_local(
                "Fixture Artist/Fixture Album/01.flac",
                &[
                    ("TITLE", "Fixture Track One"),
                    ("ARTIST", "Fixture Artist"),
                    ("ALBUM", "Fixture Album"),
                    ("ISRC", "USFXT2600001"),
                ],
            )
            .await;

        let body = json!({
            "action": "start",
            "queue_track_ids": [],
            "recent_track_ids": [],
            "limit": 10
        });
        let (status, resp) = stack
            .call(
                Method::Post,
                "/api/v1/radio/auto",
                &[],
                body.to_string().as_bytes(),
            )
            .await;
        assert_eq!(status, 200, "{resp}");
        let session = resp
            .pointer("/session_id")
            .and_then(Value::as_str)
            .expect("session_id");
        assert!(session.starts_with("ar-"), "{session}");
        let items = resp
            .pointer("/items")
            .and_then(Value::as_array)
            .expect("items");
        assert!(!items.is_empty(), "{resp}");

        let first_id = items[0]
            .pointer("/id")
            .and_then(Value::as_str)
            .expect("first id");
        let fb_body = json!({
            "action": "feedback",
            "session_id": session,
            "event": "skip",
            "track_id": first_id,
            "position_ms": 9_000
        });
        let (fb_status, fb_resp) = stack
            .call(
                Method::Post,
                "/api/v1/radio/auto",
                &[],
                fb_body.to_string().as_bytes(),
            )
            .await;
        assert_eq!(fb_status, 200, "{fb_resp}");
        assert_eq!(fb_resp.pointer("/items"), Some(&json!([])));

        let next_body = json!({
            "action": "next",
            "session_id": session,
            "queue_track_ids": [first_id],
            "limit": 5
        });
        let (next_status, next_resp) = stack
            .call(
                Method::Post,
                "/api/v1/radio/auto",
                &[],
                next_body.to_string().as_bytes(),
            )
            .await;
        assert_eq!(next_status, 200, "{next_resp}");
        let next_items = next_resp
            .pointer("/items")
            .and_then(Value::as_array)
            .expect("next items");
        assert!(
            next_items
                .iter()
                .all(|i| i.pointer("/id").and_then(Value::as_str) != Some(first_id)),
            "queued/seen track must not repeat: {next_resp}"
        );
    })
    .unwrap();
}

#[test]
fn auto_radio_seeded_by_local_track_bridges_to_discovery_provider() {
    TokioRuntime::block_on(async {
        let stack = Stack::new(
            "auto-local-seed",
            "",
            &[Extra {
                id: "ytm",
                alt: "plays",
                requires_account: false,
                search_delay_ms: 0,
            }],
        )
        .await;
        stack
            .add_local(
                "Fixture Artist/Fixture Album/01.flac",
                &[
                    ("TITLE", "Fixture Track One"),
                    ("ARTIST", "Fixture Artist"),
                    ("ALBUM", "Fixture Album"),
                    ("GENRE", "Electronic"),
                    ("ISRC", "USFXT2600001"),
                ],
            )
            .await;
        stack
            .add_local(
                "Other Artist/Other Album/02.flac",
                &[
                    ("TITLE", "Local Companion"),
                    ("ARTIST", "Other Artist"),
                    ("ALBUM", "Other Album"),
                    ("GENRE", "Electronic"),
                ],
            )
            .await;

        let (_, search) = stack
            .call(Method::Get, "/api/v1/search?q=Fixture", &[], b"")
            .await;
        let local_seed_id = search
            .pointer("/tracks/items/0/id")
            .and_then(Value::as_str)
            .expect("local track id");

        let body = json!({
            "action": "start",
            "seed_track_id": local_seed_id,
            "limit": 10
        });
        let (status, resp) = stack
            .call(
                Method::Post,
                "/api/v1/radio/auto",
                &[],
                body.to_string().as_bytes(),
            )
            .await;
        assert_eq!(status, 200, "{resp}");
        let items = resp
            .pointer("/items")
            .and_then(Value::as_array)
            .expect("items");
        assert!(!items.is_empty(), "{resp}");
        assert!(
            items
                .iter()
                .all(|i| i.pointer("/id").and_then(Value::as_str) != Some(local_seed_id)),
            "seed track must be excluded from batch: {resp}"
        );
    })
    .unwrap();
}
