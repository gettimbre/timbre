//! Unit tests for concurrent unified search fan-out and partial timeout/failure degradation.

use super::fanout::{degraded_summary, join_all, join_two, run_source, run_source_within};
use super::targets::partition_providers;
use crate::service::ProvidersCore;
use crate::supervisor::SlotSummary;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use timbre_edge_plugin::failures as plugin_fail;
use timbre_edge_runtime::TokioRuntime;
use timbre_kernel::entity::{Delivery, ProviderId};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{
    ProviderAuthKind, ProviderDescriptor, ProviderHealth, UnifiedSourceState,
};
use timbre_kernel::{Ctx, Failure, FailureCode, Format, LogFilter, Logger, Registry, Runtime};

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

fn slot(
    id: &str,
    name: &str,
    health: ProviderHealth,
    supports_search: bool,
    requires_account: bool,
    deliveries: Vec<Delivery>,
) -> SlotSummary {
    SlotSummary {
        descriptor: ProviderDescriptor {
            id: ProviderId::parse(id).expect("provider id"),
            display_name: name.to_owned(),
            version: "0.1.7".to_owned(),
            auth_kind: if requires_account {
                ProviderAuthKind::TokenPaste
            } else {
                ProviderAuthKind::None
            },
            deliveries,
            supports_search,
            supports_collections: false,
            capabilities: Vec::new(),
            account_optional: !requires_account,
        },
        health,
        requires_account,
        last_error: None,
    }
}

#[test]
fn all_scope_includes_anonymous_ready_providers_and_reports_starting_ones() {
    let core = ProvidersCore::default();
    let alice = UserName::parse_canonical("alice").expect("alice");
    let yandex_id = ProviderId::parse("yandex").expect("yandex");
    core.accounts
        .upsert(alice.clone(), yandex_id, Some("alice".to_owned()));

    let slots = vec![
        slot(
            "soundcloud",
            "SoundCloud",
            ProviderHealth::Ready,
            true,
            false,
            vec![Delivery::Bytes, Delivery::Timed],
        ),
        slot(
            "bandcamp",
            "Bandcamp",
            ProviderHealth::Ready,
            true,
            false,
            vec![Delivery::Bytes],
        ),
        slot(
            "ytmusic",
            "YouTube Music",
            ProviderHealth::Ready,
            true,
            false,
            vec![Delivery::Bytes],
        ),
        slot(
            "apple",
            "Apple Music",
            ProviderHealth::Ready,
            true,
            false,
            vec![Delivery::ClientDrm],
        ),
        slot(
            "yandex",
            "Yandex Music",
            ProviderHealth::Ready,
            true,
            true,
            vec![Delivery::Bytes],
        ),
        slot(
            "tidal",
            "TIDAL",
            ProviderHealth::Ready,
            true,
            true,
            vec![Delivery::Bytes],
        ),
        // Pre-HELLO starting plugin reports supports_search=false until handshake finishes.
        slot(
            "booting",
            "booting",
            ProviderHealth::Starting,
            false,
            true,
            Vec::new(),
        ),
        slot(
            "qobuz",
            "Qobuz",
            ProviderHealth::Disabled,
            false,
            true,
            Vec::new(),
        ),
    ];

    let (active, skipped) = partition_providers(&core, &alice, &slots);
    let active_ids: Vec<&str> = active.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(
        active_ids,
        ["soundcloud", "bandcamp", "ytmusic", "apple", "yandex"]
    );
    let apple = active
        .iter()
        .find(|t| t.id.as_str() == "apple")
        .expect("apple");
    assert!(!apple.streamable, "catalog-only provider stays searchable");

    assert_eq!(skipped.len(), 2, "{skipped:?}");
    assert!(skipped.iter().any(|s| {
        s.source == "tidal"
            && s.state == UnifiedSourceState::Skipped
            && s.error.as_deref() == Some("account_not_linked")
    }));
    assert!(skipped.iter().any(|s| {
        s.source == "booting"
            && s.state == UnifiedSourceState::Skipped
            && s.error.as_deref() == Some("starting")
    }));
    let notice = degraded_summary(&skipped).expect("starting plugin triggers degraded note");
    assert!(notice.contains("booting starting"), "{notice}");
    assert!(!notice.contains("TIDAL"), "{notice}");
}

#[test]
fn hung_provider_times_out_at_wall_deadline_without_dropping_fast_results() {
    let started = Instant::now();
    let outcomes = TokioRuntime::block_on(async {
        let runtime = TokioRuntime::current();
        let kernel = Registry::new().finish(
            Logger::new(
                LogFilter::parse("error").unwrap_or_default(),
                Format::Json,
                Box::new(timbre_kernel::testing::Shared::default()),
                timbre_kernel::testing::fixed,
            ),
            Arc::clone(&runtime) as Arc<dyn Runtime>,
        );
        let ctx = Ctx::root(&kernel);
        let budget = Duration::from_millis(120);

        let fast_tracks: Vec<String> = (1..=10)
            .map(|n| format!("Heretoir - Retreat to hibernate #{n}"))
            .collect();
        let f_fast = run_source_within(
            &ctx,
            "soundcloud".to_owned(),
            "SoundCloud".to_owned(),
            budget,
            async move { Ok::<Vec<String>, Box<dyn Failure>>(fast_tracks) },
        );
        let f_hung = run_source_within(
            &ctx,
            "hung".to_owned(),
            "Hung Provider".to_owned(),
            budget,
            async { std::future::pending::<timbre_kernel::Fallible<Vec<String>>>().await },
        );
        let tasks: Vec<Pin<Box<dyn Future<Output = _>>>> = vec![Box::pin(f_fast), Box::pin(f_hung)];
        join_all(tasks).await
    })
    .expect("tokio runtime");

    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0].status.state, UnifiedSourceState::Ok);
    assert_eq!(outcomes[0].items.len(), 10);
    assert_eq!(outcomes[1].status.state, UnifiedSourceState::TimedOut);
    assert_eq!(outcomes[1].status.error.as_deref(), Some("plugin.timeout"));
}

#[test]
fn open_circuit_breaker_skips_provider_in_zero_ms_and_recovers_on_reset() {
    use timbre_edge_plugin::failures::PluginFailure;
    use timbre_kernel::entity::{EntityKind, EntityRef};
    use timbre_kernel::providers::PlaybackFallback;

    let service = crate::service::ProvidersService::new();
    let core = Arc::clone(&service.core);
    let resources = timbre_kernel::Resources::new()
        .with(Arc::new(timbre_edge_config::Config::empty()))
        .expect("config resource");
    let kernel = Registry::new().finish_with_resources(
        Logger::new(
            LogFilter::parse("error").unwrap_or_default(),
            Format::Json,
            Box::new(timbre_kernel::testing::Shared::default()),
            timbre_kernel::testing::fixed,
        ),
        Arc::new(timbre_kernel::ThreadRuntime::new()),
        resources,
    );
    let ctx = Ctx::root(&kernel);
    let settings = crate::config::Settings::load(&ctx).expect("default settings");
    core.configure(settings);
    let alice = UserName::parse_canonical("alice").expect("alice");
    let ytm = ProviderId::parse("ytmusic").expect("ytmusic");
    let slots = vec![
        slot(
            "soundcloud",
            "SoundCloud",
            ProviderHealth::Ready,
            true,
            false,
            vec![Delivery::Bytes],
        ),
        slot(
            "ytmusic",
            "YouTube Music",
            ProviderHealth::Ready,
            true,
            false,
            vec![Delivery::Bytes],
        ),
    ];

    // Trip the breaker on ytmusic with 3 consecutive IpBlocked failures.
    let err = PluginFailure::RpcError {
        remote_code: "RATE_LIMITED".to_owned(),
        message: "HTTP 429 bot check".to_owned(),
        retryable: true,
        status: 502,
    };
    for _ in 0..3 {
        core.breaker.record_failure(&ctx, &ytm, &err, false);
    }

    // Unified search skips ytmusic immediately while keeping soundcloud active.
    let (active, skipped) = partition_providers(&core, &alice, &slots);
    assert_eq!(
        active.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        vec!["soundcloud"]
    );
    assert!(skipped.iter().any(|s| {
        s.source == "ytmusic"
            && s.state == UnifiedSourceState::Skipped
            && s.error.as_deref() == Some("ip_blocked")
    }));

    // Smart Source Fallback skips ytmusic as its own source immediately.
    let ytm_track = EntityRef::parse_wire(EntityKind::Track, "ytmusic~vid123").expect("ytm track");
    let sc_track = EntityRef::parse_wire(EntityKind::Track, "soundcloud~sc1").expect("sc track");
    assert!(service.skips_own(&alice, &ytm_track));
    assert!(!service.skips_own(&alice, &sc_track));

    // Resetting the breaker (e.g. after re-login/reload) restores ytmusic immediately.
    core.breaker.reset(Some(&ctx), &ytm, "account_linked");
    let (active_after, _) = partition_providers(&core, &alice, &slots);
    assert_eq!(
        active_after
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        vec!["soundcloud", "ytmusic"]
    );
    assert!(!service.skips_own(&alice, &ytm_track));
}
