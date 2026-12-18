//! Bandcamp is opt-in only for automatic playback fallback: it stays available
//! for direct search and playback, and participates in fallback only when
//! explicitly listed in `[providers].fallback_order`.

use crate::harness::{Extra, Stack, header};
use timbre_edge_runtime::TokioRuntime;
use timbre_kernel::http::Method;

const PREVIEW: &str = "/api/v1/stream/fixture~preview1";
const SOURCE: &str = "x-timbre-playback-source";

#[test]
fn bandcamp_is_skipped_by_default_fallback_and_used_when_explicitly_ordered() {
    TokioRuntime::block_on(async {
        let default_stack = Stack::new(
            "bandcamp-default-skip",
            "",
            &[Extra {
                id: "bandcamp",
                alt: "plays",
                requires_account: false,
                search_delay_ms: 0,
            }],
        )
        .await;
        let denied = default_stack.send(Method::Head, PREVIEW, &[], b"").await;
        assert_eq!(denied.status, 409);
        assert_eq!(header(&denied, SOURCE), None);
        assert_eq!(default_stack.searches("bandcamp"), 0);

        let opt_in_stack = Stack::new(
            "bandcamp-opt-in",
            r#"fallback_order = ["bandcamp"]"#,
            &[Extra {
                id: "bandcamp",
                alt: "plays",
                requires_account: false,
                search_delay_ms: 0,
            }],
        )
        .await;
        let ok = opt_in_stack.send(Method::Head, PREVIEW, &[], b"").await;
        assert_eq!(ok.status, 200);
        assert_eq!(header(&ok, SOURCE).as_deref(), Some("bandcamp"));
        assert_eq!(opt_in_stack.searches("bandcamp"), 1);
    })
    .unwrap();
}
