//! Unit tests for concurrent unified search fan-out and partial timeout/failure degradation.

use super::fanout::{degraded_summary, join_all, join_two, run_source};
use std::future::Future;
use std::pin::Pin;
use timbre_edge_plugin::failures as plugin_fail;
use timbre_edge_runtime::TokioRuntime;
use timbre_kernel::providers::UnifiedSourceState;
use timbre_kernel::{Failure, FailureCode};

#[derive(Debug)]
struct FakeFailure {
    code: FailureCode,
}

impl Failure for FakeFailure {
    fn code(&self) -> FailureCode {
        self.code
    }
    fn status(&self) -> u16 {
        504
    }
    fn public_message(&self) -> &'static str {
        "failed"
    }
}

#[test]
fn fanout_degrades_gracefully_on_partial_provider_timeout_and_error() {
    let outcomes = TokioRuntime::block_on(async {
        let f_ok = run_source("yandex".to_owned(), "Yandex Music".to_owned(), async {
            Ok::<Vec<&str>, Box<dyn Failure>>(vec!["track-1", "track-2"])
        });
        let f_timeout = run_source("tidal".to_owned(), "TIDAL".to_owned(), async {
            Err::<Vec<&str>, Box<dyn Failure>>(Box::new(FakeFailure {
                code: plugin_fail::TIMEOUT,
            }))
        });
        let f_err = run_source("ytm".to_owned(), "YouTube Music".to_owned(), async {
            Err::<Vec<&str>, Box<dyn Failure>>(Box::new(FakeFailure {
                code: plugin_fail::UNAVAILABLE,
            }))
        });
        let tasks: Vec<Pin<Box<dyn Future<Output = _>>>> =
            vec![Box::pin(f_ok), Box::pin(f_timeout), Box::pin(f_err)];
        join_all(tasks).await
    })
    .expect("tokio runtime");

    assert_eq!(outcomes.len(), 3);
    assert_eq!(outcomes[0].status.state, UnifiedSourceState::Ok);
    assert_eq!(outcomes[0].items, vec!["track-1", "track-2"]);
    assert_eq!(outcomes[1].status.state, UnifiedSourceState::TimedOut);
    assert_eq!(outcomes[1].status.error.as_deref(), Some("plugin.timeout"));
    assert_eq!(outcomes[2].status.state, UnifiedSourceState::Failed);
    assert_eq!(
        outcomes[2].status.error.as_deref(),
        Some("plugin.unavailable")
    );

    let statuses: Vec<_> = outcomes.into_iter().map(|o| o.status).collect();
    let notice = degraded_summary(&statuses).expect("degraded notice");
    assert!(notice.contains("TIDAL timed out"), "{notice}");
    assert!(notice.contains("YouTube Music unavailable"), "{notice}");
}

#[test]
fn join_two_completes_both_branches_regardless_of_order() {
    let (a, b) =
        TokioRuntime::block_on(join_two(async { 42_u32 }, async { "ok" })).expect("tokio runtime");
    assert_eq!(a, 42);
    assert_eq!(b, "ok");
}
