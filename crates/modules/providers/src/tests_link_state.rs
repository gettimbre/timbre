use crate::link_state::PendingLinks;
use timbre_kernel::Secret;
use timbre_kernel::entity::ProviderId;
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{LinkCompletion, LinkStart};

#[test]
fn oauth_state_is_bound_to_initiating_user_and_single_use() {
    let links = PendingLinks::default();
    let provider = ProviderId::parse("spotify").expect("provider");
    let alice = UserName::parse_canonical("alice").expect("alice");
    let bob = UserName::parse_canonical("bob").expect("bob");

    links.record_start(
        &provider,
        &alice,
        &LinkStart::OAuthUrl {
            url: "https://accounts.example/auth".to_owned(),
            state: "state-alice-1".to_owned(),
        },
    );

    let completion = LinkCompletion {
        method: "oauth_pkce".to_owned(),
        secret: Secret::new("code-123".to_owned()),
        state: Some("state-alice-1".to_owned()),
    };

    // Another user presenting Alice's state is rejected without consuming Alice's flow.
    let bob_err = links
        .verify_completion(&provider, &bob, &completion)
        .expect_err("bob must not complete alice's oauth state");
    assert_eq!(bob_err.status(), 400);
    assert_eq!(bob_err.code().as_str(), "providers.bad_request");

    // Alice still succeeds with her own state, and consuming blocks replay.
    let token = links
        .verify_completion(&provider, &alice, &completion)
        .expect("alice owns her state")
        .expect("bound state returned");
    assert_eq!(token, "state-alice-1");
    links.consume(&provider, &token);

    let replay_err = links
        .verify_completion(&provider, &alice, &completion)
        .expect_err("consumed state must not replay");
    assert_eq!(replay_err.status(), 400);
}

#[test]
fn device_code_poll_token_rejects_other_users_and_allows_owner_retries() {
    let links = PendingLinks::default();
    let provider = ProviderId::parse("tidal").expect("provider");
    let alice = UserName::parse_canonical("alice").expect("alice");
    let bob = UserName::parse_canonical("bob").expect("bob");

    links.record_start(
        &provider,
        &alice,
        &LinkStart::DeviceCode {
            verification_url: "https://link.example".to_owned(),
            user_code: "ABCD-1234".to_owned(),
            expires_in_secs: 300,
            poll_token: "poll-alice-1".to_owned(),
        },
    );

    let completion = LinkCompletion {
        method: "device_code".to_owned(),
        secret: Secret::new("poll-alice-1".to_owned()),
        state: None,
    };

    assert!(
        links
            .verify_completion(&provider, &bob, &completion)
            .is_err()
    );

    // Owner can poll repeatedly until linking completes and consumes the token.
    assert_eq!(
        links
            .verify_completion(&provider, &alice, &completion)
            .expect("first poll")
            .as_deref(),
        Some("poll-alice-1")
    );
    assert_eq!(
        links
            .verify_completion(&provider, &alice, &completion)
            .expect("second poll before consume")
            .as_deref(),
        Some("poll-alice-1")
    );
    links.remove_user(&alice);
    // Direct token-paste methods with no state continue to pass without a prior begin_link.
    let paste = LinkCompletion {
        method: "token".to_owned(),
        secret: Secret::new("user-token".to_owned()),
        state: None,
    };
    assert_eq!(
        links
            .verify_completion(&provider, &bob, &paste)
            .expect("token paste allowed"),
        None
    );
}
