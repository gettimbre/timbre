//! Playback fallback end to end: a remote track its own provider refuses as
//! preview only plays from the library or from another provider, and every
//! request of one playback reads the same source.

#![expect(
    clippy::unwrap_used,
    reason = "integration fixture setup failures must fail the test loudly"
)]

mod auto_radio;
mod bandcamp_fallback;
mod harness;
mod prefer_provider;
mod preview_flag;
mod source_retry;
mod unified_search;

use harness::{Extra, Stack, drain, fixture_pattern_byte, header};
use std::time::{Duration, Instant};
use timbre_edge_runtime::TokioRuntime;
use timbre_kernel::http::Method;
use timbre_kernel::testing::json_string_field;

const PREVIEW: &str = "/api/v1/stream/fixture~preview1";
const SECOND_PREVIEW: &str = "/api/v1/stream/fixture~preview2";
const THIRD_PREVIEW: &str = "/api/v1/stream/fixture~preview3";
const SOURCE: &str = "x-timbre-playback-source";

fn pattern(start: u64, end: u64) -> Vec<u8> {
    (start..=end).map(fixture_pattern_byte).collect()
}

#[test]
fn a_preview_only_track_plays_from_the_next_provider_on_every_request() {
    TokioRuntime::block_on(async {
        let stack = Stack::new(
            "remote",
            r#"fallback_order = ["locked", "decoy", "backup"]"#,
            &[
                Extra {
                    id: "locked",
                    alt: "plays",
                    requires_account: true,
                    search_delay_ms: 0,
                },
                Extra {
                    id: "decoy",
                    alt: "refuses",
                    requires_account: false,
                    search_delay_ms: 0,
                },
                Extra {
                    id: "backup",
                    alt: "plays",
                    requires_account: false,
                    search_delay_ms: 0,
                },
            ],
        )
        .await;

        let decision = stack
            .send(Method::Post, &format!("{PREVIEW}/decision"), &[], b"{}")
            .await;
        assert_eq!(decision.status, 200);
        assert_eq!(header(&decision, SOURCE).as_deref(), Some("backup"));

        let head = stack.send(Method::Head, PREVIEW, &[], b"").await;
        assert_eq!(head.status, 200);
        assert_eq!(header(&head, "content-length").as_deref(), Some("655360"));
        assert_eq!(header(&head, "accept-ranges").as_deref(), Some("bytes"));
        assert_eq!(header(&head, "content-type").as_deref(), Some("audio/ogg"));
        assert_eq!(header(&head, SOURCE).as_deref(), Some("backup"));

        for (start, end) in [(0_u64, 99_u64), (300_000, 300_999), (655_000, 655_359)] {
            let range = format!("bytes={start}-{end}");
            let part = stack
                .send(Method::Get, PREVIEW, &[("range", range.as_str())], b"")
                .await;
            assert_eq!(part.status, 206, "{range}");
            assert_eq!(
                header(&part, "content-range"),
                Some(format!("bytes {start}-{end}/655360"))
            );
            assert_eq!(header(&part, SOURCE).as_deref(), Some("backup"));
            assert_eq!(drain(part.body).await, pattern(start, end), "{range}");
        }

        assert_eq!(stack.searches("backup"), 1);
        assert_eq!(stack.searches("decoy"), 1);
        assert_eq!(stack.searches("locked"), 0);

        let own = stack
            .send(Method::Get, "/api/v1/stream/fixture~t1", &[], b"")
            .await;
        assert_eq!(own.status, 200);
        assert_eq!(header(&own, SOURCE), None);
        assert_eq!(drain(own.body).await, pattern(0, 655_359));
    })
    .unwrap();
}

#[test]
fn a_library_copy_is_chosen_before_any_provider() {
    TokioRuntime::block_on(async {
        let stack = Stack::new(
            "library",
            "",
            &[Extra {
                id: "backup",
                alt: "plays",
                requires_account: false,
                search_delay_ms: 0,
            }],
        )
        .await;
        let file = stack
            .add_local(
                "Fixture Artist/Fixture Album/07.flac",
                &[
                    ("TITLE", "Fixture Preview Only Track"),
                    ("ARTIST", "Fixture Artist"),
                    ("ALBUM", "Fixture Album"),
                    ("ISRC", "USFXT2600007"),
                ],
            )
            .await;

        let head = stack.send(Method::Head, PREVIEW, &[], b"").await;
        assert_eq!(head.status, 200);
        assert_eq!(header(&head, SOURCE).as_deref(), Some("library"));
        let full = stack.send(Method::Get, PREVIEW, &[], b"").await;
        assert_eq!(full.status, 200);
        assert_eq!(header(&full, SOURCE).as_deref(), Some("library"));
        assert_eq!(drain(full.body).await, file);
        assert_eq!(stack.searches("backup"), 0);
    })
    .unwrap();
}

#[test]
fn with_fallback_off_the_own_refusal_is_returned() {
    TokioRuntime::block_on(async {
        let stack = Stack::new(
            "off",
            "fallback_enabled = false",
            &[Extra {
                id: "backup",
                alt: "plays",
                requires_account: false,
                search_delay_ms: 0,
            }],
        )
        .await;
        let resp = stack.send(Method::Get, PREVIEW, &[], b"").await;
        assert_eq!(resp.status, 409);
        assert_eq!(header(&resp, SOURCE), None);
        let (status, body) = stack.call(Method::Get, PREVIEW, &[], b"").await;
        assert_eq!(status, 409);
        assert_eq!(
            body.pointer("/error/code").unwrap(),
            "providers.track_unavailable"
        );
        assert_eq!(stack.searches("backup"), 0);
    })
    .unwrap();
}

#[test]
fn an_unresolved_fallback_logs_why_each_source_missed_once() {
    TokioRuntime::block_on(async {
        let stack = Stack::new(
            "unresolved",
            "",
            &[Extra {
                id: "decoy",
                alt: "refuses",
                requires_account: false,
                search_delay_ms: 0,
            }],
        )
        .await;
        for _ in 0..2 {
            let (status, body) = stack.call(Method::Get, PREVIEW, &[], b"").await;
            assert_eq!(status, 409);
            assert_eq!(
                body.pointer("/error/code").unwrap(),
                "providers.track_unavailable"
            );
        }
        let lines = stack.logged("providers.fallback_unresolved");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(
            json_string_field(&lines[0], "level").as_deref(),
            Some("info")
        );
        assert_eq!(
            json_string_field(&lines[0], "track").as_deref(),
            Some("fixture~preview1")
        );
        assert_eq!(
            json_string_field(&lines[0], "sources").as_deref(),
            Some("library=no_match decoy=providers.track_unavailable")
        );
    })
    .unwrap();
}

fn slow(id: &'static str, alt: &'static str) -> Extra {
    Extra {
        id,
        alt,
        requires_account: false,
        search_delay_ms: SLOW_SEARCH.as_millis().try_into().unwrap(),
    }
}

const SLOW_SEARCH: Duration = Duration::from_millis(1_500);

#[test]
fn slow_providers_are_searched_at_once_and_the_configured_order_still_wins() {
    TokioRuntime::block_on(async {
        let stack = Stack::new(
            "concurrent",
            r#"fallback_order = ["slow_a", "slow_b", "slow_c", "fast"]"#,
            &[
                slow("slow_a", "refuses"),
                slow("slow_b", "refuses"),
                slow("slow_c", "plays"),
                Extra {
                    id: "fast",
                    alt: "plays",
                    requires_account: false,
                    search_delay_ms: 0,
                },
            ],
        )
        .await;

        let started = Instant::now();
        let head = stack.send(Method::Head, PREVIEW, &[], b"").await;
        let elapsed = started.elapsed();

        assert_eq!(head.status, 200);
        assert_eq!(header(&head, SOURCE).as_deref(), Some("slow_c"));
        assert!(
            elapsed < SLOW_SEARCH * 2,
            "three slow searches took {elapsed:?}, one-by-one would take {:?}",
            SLOW_SEARCH * 3
        );
        for id in ["slow_a", "slow_b", "slow_c", "fast"] {
            assert_eq!(stack.searches(id), 1, "{id}");
        }
    })
    .unwrap();
}

/// Two different tracks of the primary account refused as preview only,
/// each asked from its own source once.
async fn refused_twice(tag: &str) -> Stack {
    let stack = Stack::new(
        tag,
        "",
        &[Extra {
            id: "backup",
            alt: "plays",
            requires_account: false,
            search_delay_ms: 0,
        }],
    )
    .await;
    for (path, native) in [(PREVIEW, "preview1"), (SECOND_PREVIEW, "preview2")] {
        let head = stack.send(Method::Head, path, &[], b"").await;
        assert_eq!(header(&head, SOURCE).as_deref(), Some("backup"), "{native}");
        assert_eq!(stack.locates(native), 1, "{native}");
    }
    stack
}

#[test]
fn an_account_refused_twice_skips_its_own_source_for_the_next_track() {
    TokioRuntime::block_on(async {
        let stack = refused_twice("refused").await;
        let third = stack.send(Method::Head, THIRD_PREVIEW, &[], b"").await;
        assert_eq!(third.status, 200);
        assert_eq!(header(&third, SOURCE).as_deref(), Some("backup"));
        assert_eq!(stack.locates("preview3"), 0);
    })
    .unwrap();
}

#[test]
fn a_relinked_account_asks_its_own_source_again() {
    TokioRuntime::block_on(async {
        let stack = refused_twice("relinked").await;
        stack.link_fixture().await;
        let third = stack.send(Method::Head, THIRD_PREVIEW, &[], b"").await;
        assert_eq!(third.status, 200);
        assert_eq!(header(&third, SOURCE).as_deref(), Some("backup"));
        assert_eq!(stack.locates("preview3"), 1);
    })
    .unwrap();
}

#[test]
fn smart_resolver_upgrades_playable_remote_track_to_local_flac_before_providers() {
    TokioRuntime::block_on(async {
        let stack = Stack::new(
            "smart-local",
            "",
            &[Extra {
                id: "tidal",
                alt: "plays",
                requires_account: false,
                search_delay_ms: 0,
            }],
        )
        .await;
        let file = stack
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

        let resp = stack
            .send(Method::Get, "/api/v1/stream/fixture~t1", &[], b"")
            .await;
        assert_eq!(resp.status, 200);
        assert_eq!(header(&resp, SOURCE).as_deref(), Some("library"));
        assert_eq!(drain(resp.body).await, file);
        assert_eq!(stack.searches("tidal"), 0);
    })
    .unwrap();
}

#[test]
fn smart_resolver_upgrades_to_lossless_provider_and_falls_back_to_origin_on_miss() {
    TokioRuntime::block_on(async {
        let stack = Stack::new(
            "smart-remote",
            "",
            &[Extra {
                id: "tidal",
                alt: "plays",
                requires_account: false,
                search_delay_ms: 0,
            }],
        )
        .await;

        let upgraded = stack
            .send(Method::Head, "/api/v1/stream/fixture~t1", &[], b"")
            .await;
        assert_eq!(upgraded.status, 200);
        assert_eq!(header(&upgraded, SOURCE).as_deref(), Some("tidal"));

        // `t3` is not in tidal's search catalog: falls back cleanly to `fixture`.
        let origin = stack
            .send(Method::Head, "/api/v1/stream/fixture~t3", &[], b"")
            .await;
        assert_eq!(origin.status, 200);
        assert_eq!(header(&origin, SOURCE), None);
    })
    .unwrap();
}
