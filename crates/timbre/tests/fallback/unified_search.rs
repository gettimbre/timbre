use crate::harness::{Extra, Stack};
use timbre_edge_api::serde_json::Value;
use timbre_edge_runtime::TokioRuntime;
use timbre_kernel::http::Method;

async fn setup_unified_stack() -> (Stack, String) {
    let stack = Stack::new(
        "unified-e2e",
        "",
        &[
            Extra {
                id: "tidal",
                alt: "plays",
                requires_account: false,
                search_delay_ms: 0,
            },
            Extra {
                id: "slowprov",
                alt: "plays",
                requires_account: false,
                search_delay_ms: 2_000,
            },
            Extra {
                id: "locked",
                alt: "plays",
                requires_account: true,
                search_delay_ms: 0,
            },
        ],
    )
    .await;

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

    let (_, local_search) = stack
        .call(Method::Get, "/api/v1/search?q=Fixture", &[], b"")
        .await;
    let local_id = local_search
        .pointer("/tracks/items/0/id")
        .and_then(Value::as_str)
        .unwrap()
        .to_owned();
    let (fav_st, _) = stack
        .call(
            Method::Put,
            &format!("/api/v1/favorites/track/{local_id}"),
            &[],
            b"{}",
        )
        .await;
    assert!(fav_st == 200 || fav_st == 204, "favorite status {fav_st}");
    (stack, local_id)
}

fn assert_all_scope_response(resp: &Value, local_id: &str) {
    assert_eq!(resp.pointer("/scope").and_then(Value::as_str), Some("all"));
    let sources = resp.pointer("/sources").and_then(Value::as_array).unwrap();
    assert!(sources.iter().any(|s| {
        s.pointer("/source").and_then(Value::as_str) == Some("slowprov")
            && s.pointer("/state").and_then(Value::as_str) == Some("timed_out")
    }));
    assert!(sources.iter().any(|s| {
        s.pointer("/source").and_then(Value::as_str) == Some("locked")
            && s.pointer("/state").and_then(Value::as_str) == Some("skipped")
    }));
    assert!(resp.pointer("/degraded").and_then(Value::as_str).is_some());

    let items = resp.pointer("/items").and_then(Value::as_array).unwrap();
    assert!(!items.is_empty(), "{resp}");
    let first = items.first().unwrap();
    assert_eq!(first.pointer("/id").and_then(Value::as_str), Some(local_id));
    assert_eq!(
        first.pointer("/source").and_then(Value::as_str),
        Some("library")
    );
    assert_eq!(
        first.pointer("/in_library").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        first.pointer("/is_favorite").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        first.pointer("/quality/tier").and_then(Value::as_str),
        Some("local_lossless")
    );
    let group_sources = first.pointer("/sources").and_then(Value::as_array).unwrap();
    assert!(
        group_sources.len() >= 2,
        "expected deduplicated sources across library + providers: {first}"
    );
    let dupes = items
        .iter()
        .filter(|i| i.pointer("/title").and_then(Value::as_str) == Some("Fixture Track One"))
        .count();
    assert_eq!(dupes, 1, "expected deduplicated track once: {resp}");
}

#[test]
fn unified_search_fans_out_deduplicates_ranks_quality_and_degrades_on_timeout() {
    TokioRuntime::block_on(async {
        let (stack, local_id) = setup_unified_stack().await;

        let (status, resp) = stack
            .call(
                Method::Get,
                "/api/v1/search/unified?q=Fixture&kind=track&timeout_ms=300",
                &[],
                b"",
            )
            .await;
        assert_eq!(status, 200, "{resp}");
        assert_all_scope_response(&resp, &local_id);

        let (lib_st, lib_resp) = stack
            .call(
                Method::Get,
                "/api/v1/search/unified?q=Fixture&source=library&kind=track",
                &[],
                b"",
            )
            .await;
        assert_eq!(lib_st, 200, "{lib_resp}");
        assert_eq!(
            lib_resp.pointer("/scope").and_then(Value::as_str),
            Some("library")
        );
        assert_eq!(
            lib_resp.pointer("/items/0/source").and_then(Value::as_str),
            Some("library")
        );

        let (prov_st, prov_resp) = stack
            .call(
                Method::Get,
                "/api/v1/search/unified?q=Fixture&source=tidal&kind=track",
                &[],
                b"",
            )
            .await;
        assert_eq!(prov_st, 200, "{prov_resp}");
        assert_eq!(
            prov_resp.pointer("/scope").and_then(Value::as_str),
            Some("tidal")
        );
        assert!(
            prov_resp
                .pointer("/items")
                .and_then(Value::as_array)
                .is_some_and(|list| !list.is_empty()),
            "{prov_resp}"
        );
    })
    .unwrap();
}

fn has_source_state(sources: &[Value], source: &str, state: &str, non_empty: bool) -> bool {
    sources.iter().any(|s| {
        s.pointer("/source").and_then(Value::as_str) == Some(source)
            && s.pointer("/state").and_then(Value::as_str) == Some(state)
            && (!non_empty
                || s.pointer("/item_count")
                    .and_then(Value::as_u64)
                    .is_some_and(|n| n > 0))
    })
}

fn item_titles(resp: &Value) -> Vec<&str> {
    resp.pointer("/items")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(|i| i.pointer("/title").and_then(Value::as_str))
        .collect()
}

#[test]
fn all_search_queries_anonymous_providers_and_preserves_partial_results_on_timeout() {
    TokioRuntime::block_on(async {
        let stack = Stack::new(
            "unified-anon-partial",
            "",
            &[
                Extra {
                    id: "soundcloud",
                    alt: "plays",
                    requires_account: false,
                    search_delay_ms: 0,
                },
                Extra {
                    id: "bandcamp",
                    alt: "plays",
                    requires_account: false,
                    search_delay_ms: 0,
                },
                Extra {
                    id: "slowprov",
                    alt: "plays",
                    requires_account: false,
                    search_delay_ms: 2_000,
                },
                Extra {
                    id: "locked",
                    alt: "plays",
                    requires_account: true,
                    search_delay_ms: 0,
                },
            ],
        )
        .await;

        let (sc_st, sc_resp) = stack
            .call(
                Method::Get,
                "/api/v1/search/unified?q=Fixture&source=soundcloud&kind=track",
                &[],
                b"",
            )
            .await;
        assert_eq!(sc_st, 200, "{sc_resp}");
        let sc_titles = item_titles(&sc_resp);
        assert!(!sc_titles.is_empty(), "{sc_resp}");

        let (all_st, all_resp) = stack
            .call(
                Method::Get,
                "/api/v1/search/unified?q=Fixture&source=all&kind=track&timeout_ms=300",
                &[],
                b"",
            )
            .await;
        assert_eq!(all_st, 200, "{all_resp}");

        let sources = all_resp
            .pointer("/sources")
            .and_then(Value::as_array)
            .unwrap();
        assert!(
            has_source_state(sources, "soundcloud", "ok", true),
            "{all_resp}"
        );
        assert!(
            has_source_state(sources, "bandcamp", "ok", true),
            "{all_resp}"
        );
        assert!(
            has_source_state(sources, "slowprov", "timed_out", false),
            "{all_resp}"
        );
        assert!(
            has_source_state(sources, "locked", "skipped", false),
            "{all_resp}"
        );

        let all_titles = item_titles(&all_resp);
        assert!(
            !all_titles.is_empty(),
            "All must never collapse to 0: {all_resp}"
        );
        for title in sc_titles {
            assert!(
                all_titles.contains(&title),
                "All must include SoundCloud match `{title}`: {all_resp}"
            );
        }
    })
    .unwrap();
}
