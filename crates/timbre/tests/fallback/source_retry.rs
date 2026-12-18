//! End-to-end regressions for transient source retries, automatic Smart Source
//! Fallback on persistent 502 source failures, and structured `error.reason`.

use crate::harness::{Extra, Stack, drain, fixture_pattern_byte, header};
use timbre_edge_runtime::TokioRuntime;
use timbre_kernel::http::Method;
use timbre_kernel::testing::json_string_field;

const SOURCE: &str = "x-timbre-playback-source";

fn pattern(start: u64, end: u64) -> Vec<u8> {
    (start..=end).map(fixture_pattern_byte).collect()
}

#[test]
fn transient_502_on_locate_retries_and_succeeds_from_origin_without_fallback() {
    TokioRuntime::block_on(async {
        let stack = Stack::new(
            "retry-transient",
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
            .send(Method::Get, "/api/v1/stream/fixture~flaky1", &[], b"")
            .await;
        assert_eq!(resp.status, 200);
        assert_eq!(header(&resp, SOURCE), None);
        assert_eq!(drain(resp.body).await, pattern(0, 655_359));
        assert_eq!(stack.locates("flaky1"), 2);
        assert_eq!(stack.searches("backup"), 0);

        let retries = stack.logged("providers.locate_retried");
        assert_eq!(retries.len(), 1, "{retries:?}");
        assert_eq!(
            json_string_field(&retries[0], "reason").as_deref(),
            Some("upstream_error")
        );
    })
    .unwrap();
}

#[test]
fn persistent_502_triggers_smart_source_fallback_and_unrecovered_errors_carry_reason() {
    TokioRuntime::block_on(async {
        let with_backup = Stack::new(
            "fallback-502",
            "",
            &[Extra {
                id: "backup",
                alt: "plays",
                requires_account: false,
                search_delay_ms: 0,
            }],
        )
        .await;

        let recovered = with_backup
            .send(Method::Get, "/api/v1/stream/fixture~broken1", &[], b"")
            .await;
        assert_eq!(recovered.status, 200);
        assert_eq!(header(&recovered, SOURCE).as_deref(), Some("backup"));
        assert_eq!(drain(recovered.body).await, pattern(0, 655_359));
        assert_eq!(with_backup.locates("broken1"), 2);

        let without_backup = Stack::new("unrecovered-502", "", &[]).await;
        let resp = without_backup
            .send(Method::Get, "/api/v1/stream/fixture~broken1", &[], b"")
            .await;
        assert_eq!(resp.status, 502);
        assert_eq!(
            header(&resp, "x-timbre-error-code").as_deref(),
            Some("plugin.rpc_error")
        );
        assert_eq!(
            header(&resp, "x-timbre-error-reason").as_deref(),
            Some("upstream_error")
        );
        let body: timbre_edge_api::serde_json::Value =
            timbre_edge_api::serde_json::from_slice(&drain(resp.body).await).unwrap();
        assert_eq!(body.pointer("/error/code").unwrap(), "plugin.rpc_error");
        assert_eq!(body.pointer("/error/reason").unwrap(), "upstream_error");

        let logged = without_backup.logged("stream.source_failed");
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert_eq!(
            json_string_field(&logged[0], "level").as_deref(),
            Some("warn")
        );
        assert_eq!(
            json_string_field(&logged[0], "reason").as_deref(),
            Some("upstream_error")
        );
    })
    .unwrap();
}
