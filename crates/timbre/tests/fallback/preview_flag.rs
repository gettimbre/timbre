//! End-to-end regressions for clearing `is_preview` and updating stream
//! metadata when Smart Source Resolver or playback fallback substitutes a
//! preview track with a full stream from another provider or the local library.

use crate::harness::{Extra, Stack, drain, header};
use timbre_edge_api::serde_json::{self, Value};
use timbre_edge_runtime::TokioRuntime;
use timbre_kernel::http::Method;

const PREVIEW: &str = "/api/v1/stream/fixture~preview1";
const SOURCE_HDR: &str = "x-timbre-playback-source";
const PREVIEW_HDR: &str = "x-timbre-is-preview";

#[test]
fn smart_source_fallback_to_provider_clears_is_preview_and_updates_stream_metadata() {
    TokioRuntime::block_on(async {
        let stack = Stack::new(
            "preview-remote",
            "",
            &[Extra {
                id: "backup",
                alt: "plays",
                requires_account: false,
                search_delay_ms: 0,
            }],
        )
        .await;

        let resp = stack
            .send(Method::Post, &format!("{PREVIEW}/decision"), &[], b"{}")
            .await;
        assert_eq!(resp.status, 200);
        assert_eq!(header(&resp, SOURCE_HDR).as_deref(), Some("backup"));
        assert_eq!(header(&resp, PREVIEW_HDR).as_deref(), Some("false"));

        let body: Value = serde_json::from_slice(&drain(resp.body).await).unwrap();
        assert_eq!(body.pointer("/mode").unwrap(), "direct");
        assert_eq!(body.pointer("/is_preview").unwrap(), false);
        assert_eq!(body.pointer("/resolved_source").unwrap(), "backup");
        assert_eq!(body.pointer("/resolved_id").unwrap(), "backup~alt1");
        assert_eq!(body.pointer("/source/codec").unwrap(), "vorbis");
        assert_eq!(body.pointer("/source/container").unwrap(), "ogg");
        assert_eq!(body.pointer("/source/duration_ms").unwrap(), 214_000);

        let head = stack.send(Method::Head, PREVIEW, &[], b"").await;
        assert_eq!(head.status, 200);
        assert_eq!(header(&head, SOURCE_HDR).as_deref(), Some("backup"));
        assert_eq!(header(&head, PREVIEW_HDR).as_deref(), Some("false"));

        let part = stack
            .send(Method::Get, PREVIEW, &[("range", "bytes=0-63")], b"")
            .await;
        assert_eq!(part.status, 206);
        assert_eq!(header(&part, SOURCE_HDR).as_deref(), Some("backup"));
        assert_eq!(header(&part, PREVIEW_HDR).as_deref(), Some("false"));
    })
    .unwrap();
}

#[test]
fn smart_source_fallback_to_local_library_clears_is_preview_and_reports_local_metadata() {
    TokioRuntime::block_on(async {
        let stack = Stack::new("preview-library", "", &[]).await;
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

        let resp = stack
            .send(Method::Post, &format!("{PREVIEW}/decision"), &[], b"{}")
            .await;
        assert_eq!(resp.status, 200);
        assert_eq!(header(&resp, SOURCE_HDR).as_deref(), Some("library"));
        assert_eq!(header(&resp, PREVIEW_HDR).as_deref(), Some("false"));

        let body: Value = serde_json::from_slice(&drain(resp.body).await).unwrap();
        assert_eq!(body.pointer("/is_preview").unwrap(), false);
        assert_eq!(body.pointer("/resolved_source").unwrap(), "library");
        assert!(
            body.pointer("/resolved_id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
        );
        assert_eq!(body.pointer("/source/codec").unwrap(), "flac");
        assert_eq!(
            body.pointer("/source/size").and_then(Value::as_u64),
            Some(u64::try_from(file.len()).unwrap())
        );

        let head = stack.send(Method::Head, PREVIEW, &[], b"").await;
        assert_eq!(head.status, 200);
        assert_eq!(header(&head, SOURCE_HDR).as_deref(), Some("library"));
        assert_eq!(header(&head, PREVIEW_HDR).as_deref(), Some("false"));

        let full = stack.send(Method::Get, PREVIEW, &[], b"").await;
        assert_eq!(full.status, 200);
        assert_eq!(header(&full, SOURCE_HDR).as_deref(), Some("library"));
        assert_eq!(header(&full, PREVIEW_HDR).as_deref(), Some("false"));
        assert_eq!(drain(full.body).await, file);
    })
    .unwrap();
}
