//! End-to-end regressions for explicit `?prefer_provider=<p>` source switching:
//! - Bypassing linked local copies, disk stream cache, and Smart Source Fallback.
//! - Not polluting the Smart Source Fallback cache.
//! - Finding local library tracks without ISRC under single-column FTS.

use crate::harness::{Extra, Stack, drain, fixture_pattern_byte, header};
use timbre_edge_runtime::TokioRuntime;
use timbre_kernel::http::Method;

const SOURCE: &str = "x-timbre-playback-source";

fn pattern(start: u64, end: u64) -> Vec<u8> {
    (start..=end).map(fixture_pattern_byte).collect()
}

#[test]
fn local_flac_with_isrc_and_prefer_provider_plays_remote_not_local() {
    TokioRuntime::block_on(async {
        let stack = Stack::new(
            "prefer-remote-over-local",
            "",
            &[Extra {
                id: "soundcloud",
                alt: "plays",
                requires_account: false,
                search_delay_ms: 0,
            }],
        )
        .await;
        let local_flac = stack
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

        let head = stack
            .send(
                Method::Head,
                "/api/v1/stream/1?prefer_provider=soundcloud",
                &[],
                b"",
            )
            .await;
        assert_eq!(head.status, 200);
        assert_eq!(header(&head, SOURCE).as_deref(), Some("soundcloud"));
        assert_eq!(header(&head, "content-type").as_deref(), Some("audio/ogg"));
        assert_eq!(header(&head, "content-length").as_deref(), Some("655360"));

        let get = stack
            .send(
                Method::Get,
                "/api/v1/stream/1?prefer_provider=soundcloud",
                &[],
                b"",
            )
            .await;
        assert_eq!(get.status, 200);
        assert_eq!(header(&get, SOURCE).as_deref(), Some("soundcloud"));
        assert_eq!(header(&get, "content-type").as_deref(), Some("audio/ogg"));
        let remote_bytes = drain(get.body).await;
        assert_eq!(remote_bytes, pattern(0, 655_359));
        assert_ne!(remote_bytes, local_flac);

        let local_get = stack.send(Method::Get, "/api/v1/stream/1", &[], b"").await;
        assert_eq!(local_get.status, 200);
        assert_eq!(header(&local_get, SOURCE), None);
        assert_eq!(drain(local_get.body).await, local_flac);
    })
    .unwrap();
}

#[test]
fn explicit_provider_switching_bypasses_and_does_not_poison_fallback_cache() {
    TokioRuntime::block_on(async {
        let stack = Stack::new(
            "prefer-switch-no-cache",
            r#"fallback_order = ["ytm", "soundcloud"]"#,
            &[
                Extra {
                    id: "ytm",
                    alt: "plays",
                    requires_account: false,
                    search_delay_ms: 0,
                },
                Extra {
                    id: "soundcloud",
                    alt: "plays",
                    requires_account: false,
                    search_delay_ms: 0,
                },
            ],
        )
        .await;

        // First switch explicitly to ytm, then soundcloud, then back to ytm.
        let r1 = stack
            .send(
                Method::Get,
                "/api/v1/stream/fixture~preview1?prefer_provider=ytm",
                &[],
                b"",
            )
            .await;
        assert_eq!(r1.status, 200);
        assert_eq!(header(&r1, SOURCE).as_deref(), Some("ytm"));
        assert_eq!(drain(r1.body).await, pattern(0, 655_359));
        assert_eq!(stack.searches("ytm"), 1);
        assert_eq!(stack.searches("soundcloud"), 0);

        let r2 = stack
            .send(
                Method::Get,
                "/api/v1/stream/fixture~preview1?prefer_provider=soundcloud",
                &[],
                b"",
            )
            .await;
        assert_eq!(r2.status, 200);
        assert_eq!(header(&r2, SOURCE).as_deref(), Some("soundcloud"));
        assert_eq!(drain(r2.body).await, pattern(0, 655_359));
        assert_eq!(stack.searches("soundcloud"), 1);

        // Switching to a provider must NOT have poisoned the fallback cache
        // for plain requests: plain request should resolve via fallback_order
        // (`ytm`) without reusing `soundcloud`.
        let plain = stack
            .send(Method::Head, "/api/v1/stream/fixture~preview1", &[], b"")
            .await;
        assert_eq!(plain.status, 200);
        assert_eq!(header(&plain, SOURCE).as_deref(), Some("ytm"));

        // Even after fallback cache holds `ytm`, explicit `?prefer_provider=soundcloud`
        // still goes directly to soundcloud (and does NOT play cached ytm).
        let before_sc_searches = stack.searches("soundcloud");
        let r3 = stack
            .send(
                Method::Head,
                "/api/v1/stream/fixture~preview1?prefer_provider=soundcloud",
                &[],
                b"",
            )
            .await;
        assert_eq!(r3.status, 200);
        assert_eq!(header(&r3, SOURCE).as_deref(), Some("soundcloud"));
        assert_eq!(stack.searches("soundcloud"), before_sc_searches + 1);

        // And switching back to a playable track's own provider hits it directly
        // even when a local FLAC with matching ISRC exists!
        let _local = stack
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
        let before_fixture_locates = stack.locates("t1");
        let own = stack
            .send(
                Method::Head,
                "/api/v1/stream/fixture~t1?prefer_provider=fixture",
                &[],
                b"",
            )
            .await;
        assert_eq!(own.status, 200);
        assert_eq!(header(&own, SOURCE).as_deref(), Some("fixture"));
        assert_eq!(stack.locates("t1"), before_fixture_locates + 1);
    })
    .unwrap();
}

#[test]
fn real_library_fts_matches_single_column_title_when_combined_query_misses() {
    TokioRuntime::block_on(async {
        let stack = Stack::new("fts-no-isrc", "", &[]).await;
        let _local = stack
            .add_local(
                "Quiet Artist/Demo Album/01.flac",
                &[
                    ("TITLE", "Midnight Signal"),
                    ("ARTIST", "Quiet Artist"),
                    ("ALBUM", "Demo Album"),
                ],
            )
            .await;

        let (s1, combined) = stack
            .call(
                Method::Get,
                "/api/v1/search?q=Quiet Artist Midnight Signal",
                &[],
                b"",
            )
            .await;
        assert_eq!(s1, 200);
        assert_eq!(
            combined
                .pointer("/tracks/items")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            0
        );

        let (s2, title_only) = stack
            .call(Method::Get, "/api/v1/search?q=Midnight Signal", &[], b"")
            .await;
        assert_eq!(s2, 200);
        assert_eq!(
            title_only
                .pointer("/tracks/items")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
    })
    .unwrap();
}
