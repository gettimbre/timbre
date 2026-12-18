//! API integration tests for on-demand cover art enrichment on `/api/v1/artwork`,
//! immutable cache headers for `tr-<id>-<32-hex>`, and non-blocking playback
//! enrichment triggers on `/api/v1/stream`.

mod support;

use support::{Features, Harness, drain};
use timbre_kernel::http::Method;

#[test]
fn artwork_enriches_on_demand_and_stream_enqueues_track() {
    let h = Harness::new(Features::default(), "");
    let alice = [("x-timbre-key", "alice_key")];

    // Missing unhashed album id triggers on-demand enrichment and returns mutable cache headers.
    let resp = h.send(
        Method::Get,
        "/api/v1/artwork/al-42",
        &[("size", "256")],
        &alice,
        &[],
        false,
    );
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("content-type"), Some(&b"image/jpeg"[..]));
    assert_eq!(
        resp.header("cache-control"),
        Some(&b"private, max-age=300, must-revalidate"[..])
    );
    assert_eq!(drain(resp.body), b"ENRICHEDJPG");
    assert_eq!(
        *h.enricher.resolved.lock().unwrap(),
        vec![("al-42".to_owned(), Some(256))]
    );

    // Content-hashed track artwork id is treated as immutable.
    let tr = h.send(
        Method::Get,
        "/api/v1/artwork/tr-1-0123456789abcdef0123456789abcdef",
        &[],
        &alice,
        &[],
        false,
    );
    assert_eq!(tr.status, 200);
    assert_eq!(
        tr.header("cache-control"),
        Some(&b"private, max-age=31536000, immutable"[..])
    );

    // Streaming a local track triggers non-blocking background artwork enrichment.
    let stream = h.send(Method::Get, "/api/v1/stream/tr1", &[], &alice, &[], false);
    assert_eq!(stream.status, 200);
    assert_eq!(*h.enricher.enqueued.lock().unwrap(), vec!["tr1".to_owned()]);
}
