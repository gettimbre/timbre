use super::state::CircuitOpenInfo;
use super::*;
use std::time::Duration;
use timbre_edge_plugin::PluginFailure;
use timbre_kernel::providers::ProviderHealthState;

fn pid(name: &str) -> ProviderId {
    ProviderId::parse(name).expect("valid provider id")
}

#[test]
fn closed_open_half_open_closed_and_backoff_escalation() {
    let cb = CircuitBreaker::default();
    let p = pid("ytm");
    let t0 = Instant::now();

    // 2 IpBlocked errors keep the circuit closed.
    for _ in 0..2 {
        assert!(matches!(
            cb.record_class_at(
                &p,
                ProviderErrorClass::IpBlocked,
                "bot check".to_owned(),
                false,
                t0
            ),
            FailureTransition::None
        ));
        assert!(!cb.snapshot_at(&p, t0).is_open);
    }

    // 3rd consecutive IpBlocked trips Open for 300s.
    let opened = cb.record_class_at(
        &p,
        ProviderErrorClass::IpBlocked,
        "bot check".to_owned(),
        false,
        t0,
    );
    assert!(matches!(
        opened,
        FailureTransition::Opened {
            state: ProviderHealthState::IpBlocked,
            retry_after_secs: 300,
            ..
        }
    ));

    let snap = cb.snapshot_at(&p, t0 + Duration::from_secs(10));
    assert!(snap.is_open);
    assert_eq!(snap.health_state, ProviderHealthState::IpBlocked);
    assert_eq!(snap.degraded_reason.as_deref(), Some("bot check"));
    assert_eq!(snap.retry_after_secs, Some(290));

    // Rejects calls while open.
    assert!(matches!(
        cb.begin_call_at(&p, t0 + Duration::from_secs(299)),
        BeginOutcome::Rejected(CircuitOpenInfo {
            health_state: ProviderHealthState::IpBlocked,
            retry_after_secs: 1
        })
    ));

    // After 300s, strictly one half-open probe is admitted; concurrent callers are rejected.
    let t1 = t0 + Duration::from_secs(300);
    assert!(matches!(
        cb.begin_call_at(&p, t1),
        BeginOutcome::Allowed { is_probe: true }
    ));
    assert!(matches!(
        cb.begin_call_at(&p, t1),
        BeginOutcome::Rejected(CircuitOpenInfo {
            health_state: ProviderHealthState::IpBlocked,
            ..
        })
    ));

    // If the probe fails, backoff escalates from 300s -> 900s.
    let escalated = cb.record_class_at(
        &p,
        ProviderErrorClass::IpBlocked,
        "still blocked".to_owned(),
        true,
        t1,
    );
    assert!(matches!(
        escalated,
        FailureTransition::Opened {
            state: ProviderHealthState::IpBlocked,
            retry_after_secs: 900,
            ..
        }
    ));
    assert!(cb.snapshot_at(&p, t1 + Duration::from_secs(899)).is_open);

    // After 900s, a new probe succeeds -> Closed.
    let t2 = t1 + Duration::from_mins(15);
    assert!(matches!(
        cb.begin_call_at(&p, t2),
        BeginOutcome::Allowed { is_probe: true }
    ));
    assert!(cb.record_success_inner(&p));
    let closed = cb.snapshot_at(&p, t2);
    assert!(!closed.is_open);
    assert_eq!(closed.health_state, ProviderHealthState::Healthy);
    assert_eq!(closed.degraded_reason, None);
    assert_eq!(closed.retry_after_secs, None);
}

#[test]
fn auth_expired_trips_at_3_transient_trips_at_5_and_not_found_never_trips() {
    let cb = CircuitBreaker::default();
    let t0 = Instant::now();

    let qobuz = pid("qobuz");
    for i in 0..20 {
        let _ = cb.record_class_at(
            &qobuz,
            ProviderErrorClass::NotFound,
            String::new(),
            false,
            t0 + Duration::from_secs(i),
        );
    }
    assert!(!cb.snapshot_at(&qobuz, t0).is_open);

    // AuthExpired trips on 3rd failure.
    for _ in 0..2 {
        let _ = cb.record_class_at(
            &qobuz,
            ProviderErrorClass::AuthExpired,
            "cookies expired".to_owned(),
            false,
            t0,
        );
        assert!(!cb.snapshot_at(&qobuz, t0).is_open);
    }
    let _ = cb.record_class_at(
        &qobuz,
        ProviderErrorClass::AuthExpired,
        "cookies expired".to_owned(),
        false,
        t0,
    );
    assert_eq!(
        cb.snapshot_at(&qobuz, t0).health_state,
        ProviderHealthState::AuthExpired
    );
    assert!(cb.snapshot_at(&qobuz, t0).is_open);

    // Instant reset (e.g. after login / cookie refresh).
    cb.reset(None, &qobuz, "account_linked");
    let after_reset = cb.snapshot_at(&qobuz, t0);
    assert!(!after_reset.is_open);
    assert_eq!(after_reset.health_state, ProviderHealthState::Healthy);

    // Transient trips on 5th consecutive failure.
    let yandex = pid("yandex");
    for _ in 0..4 {
        let _ = cb.record_class_at(
            &yandex,
            ProviderErrorClass::Transient,
            "timeout".to_owned(),
            false,
            t0,
        );
        assert!(!cb.snapshot_at(&yandex, t0).is_open);
    }
    let _ = cb.record_class_at(
        &yandex,
        ProviderErrorClass::Transient,
        "timeout".to_owned(),
        false,
        t0,
    );
    let ysnap = cb.snapshot_at(&yandex, t0);
    assert!(ysnap.is_open);
    assert_eq!(ysnap.health_state, ProviderHealthState::Degraded);
    assert_eq!(ysnap.retry_after_secs, Some(300));
}

#[test]
fn abandoned_half_open_probe_releases_slot_and_auth_error_maps_to_relink() {
    let cb = Arc::new(CircuitBreaker::default());
    let p = pid("spotify");
    let t0 = Instant::now();
    for _ in 0..3 {
        let _ = cb.record_class_at(
            &p,
            ProviderErrorClass::AuthExpired,
            "login required".to_owned(),
            false,
            t0,
        );
    }
    let err = CircuitOpenInfo {
        health_state: ProviderHealthState::AuthExpired,
        retry_after_secs: 250,
    }
    .into_failure(&p);
    assert_eq!(err.code(), crate::failures::RELINK_REQUIRED);
    assert_eq!(err.status(), 409);
    assert_eq!(err.reason(), Some("auth_expired"));
    assert_eq!(err.retry_after_secs(), Some(250));

    let t1 = t0 + Duration::from_secs(300);
    assert!(matches!(
        cb.begin_call_at(&p, t1),
        BeginOutcome::Allowed { is_probe: true }
    ));
    // Simulate a dropped/cancelled probe future.
    cb.abandon_probe(&p);
    assert!(matches!(
        cb.begin_call_at(&p, t1),
        BeginOutcome::Allowed { is_probe: true }
    ));
    // A NotFound response during half-open proves the provider is reachable again -> Closed.
    let res = cb.record_class_at(&p, ProviderErrorClass::NotFound, String::new(), true, t1);
    assert!(matches!(res, FailureTransition::ClosedOnNotFound));
    assert_eq!(
        cb.snapshot_at(&p, t1).health_state,
        ProviderHealthState::Healthy
    );

    // Ensure non-provider errors don't count toward opening the breaker.
    let bad = PluginFailure::Cancelled { stream_id: 9 };
    assert!(classify_provider_failure(&bad).is_none());
}

#[test]
fn not_found_while_closed_does_not_reset_failure_counters() {
    let cb = CircuitBreaker::default();
    let p = pid("tidal");
    let t0 = Instant::now();
    for i in 0..4 {
        let _ = cb.record_class_at(
            &p,
            ProviderErrorClass::Transient,
            "timeout".to_owned(),
            false,
            t0 + Duration::from_secs(i),
        );
    }
    let res = cb.record_class_at(
        &p,
        ProviderErrorClass::NotFound,
        String::new(),
        false,
        t0 + Duration::from_secs(4),
    );
    assert!(matches!(res, FailureTransition::None));
    let opened = cb.record_class_at(
        &p,
        ProviderErrorClass::Transient,
        "timeout".to_owned(),
        false,
        t0 + Duration::from_secs(5),
    );
    assert!(matches!(opened, FailureTransition::Opened { .. }));
    assert!(cb.snapshot_at(&p, t0 + Duration::from_secs(5)).is_open);
}

#[test]
fn late_not_found_of_a_normal_call_does_not_close_a_half_open_circuit() {
    let cb = CircuitBreaker::default();
    let p = pid("tidal");
    let t0 = Instant::now();
    let fail = |class, is_probe, at| cb.record_class_at(&p, class, String::new(), is_probe, at);
    for _ in 0..3 {
        let _ = fail(ProviderErrorClass::IpBlocked, false, t0);
    }
    let t1 = t0 + Duration::from_secs(300);
    assert!(matches!(
        cb.begin_call_at(&p, t1),
        BeginOutcome::Allowed { is_probe: true }
    ));
    let late = fail(ProviderErrorClass::NotFound, false, t1);
    assert!(matches!(late, FailureTransition::None));
    assert!(
        matches!(cb.begin_call_at(&p, t1), BeginOutcome::Rejected(_)),
        "the probe is still the only admitted call"
    );
}
