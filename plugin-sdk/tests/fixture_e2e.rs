//! End-to-end integration tests driving the `provider-fixture` binary over OS pipes.

mod common;

use common::FixtureHarness;
use serde_json::{Value, json};
use std::io::Read;
use std::time::{Duration, Instant};
use timbre_provider_sdk::{
    AccountContext, AuthKind, Capability, CredentialsUpdatedPayload, Delivery, FLAG_END, Frame,
    FrameType, MAX_DATA_FRAME, PluginError, write_frame,
};

fn expected_pattern(pos: u64) -> u8 {
    let mixed = (pos ^ (pos >> 8) ^ (pos >> 16))
        .wrapping_mul(31)
        .wrapping_add(17);
    mixed.to_le_bytes()[0]
}

#[test]
fn stdout_redirection_and_core_ops() {
    let mut fx = FixtureHarness::spawn(262_144);
    assert_eq!(fx.hello.protocol, 1);
    assert_eq!(fx.hello.provider_id, "fixture");
    assert_eq!(fx.hello.display_name, "Fixture Provider");
    assert_eq!(fx.hello.auth_kind, AuthKind::OAuthPkce);
    assert_eq!(
        fx.hello.deliveries,
        vec![Delivery::Bytes, Delivery::Timed, Delivery::ClientDrm]
    );
    assert_eq!(
        fx.hello.capabilities,
        vec![
            Capability::Search,
            Capability::Fetch,
            Capability::Collections,
            Capability::Locate,
            Capability::Read,
            Capability::Timed,
            Capability::Lyrics,
            Capability::Album,
            Capability::Artist,
            Capability::Related,
            Capability::Station,
            Capability::LibraryWrite,
            Capability::TypedCollections,
            Capability::Mixes,
        ]
    );

    // search
    let search = fx.call_json(1, "search", json!({"query": "ambient"}));
    let ids: Vec<&str> = search["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["fixture~t1", "fixture~t2", "fixture~drm1", "fixture~al1"]
    );

    // fetch
    let fetched = fx.call_json(3, "fetch", json!({"refs": ["fixture~t1", "fixture~drm1"]}));
    let items = fetched["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["art_key"], "cover_al1");
    assert_eq!(items[0]["isrc"], "USFXT2600001");
    assert_eq!(items[0]["duration_ms"], 180_000);
    assert_eq!(items[0]["delivery"], "bytes");
    assert_eq!(items[1]["delivery"], "client_drm");

    // collections & collection_items
    let cols = fx.call_json(5, "collections", json!({}));
    assert_eq!(cols["items"][0]["id"], "fixture~pl1");
    let col_items = fx.call_json(7, "collection_items", json!({"collection": "fixture~pl1"}));
    assert_eq!(col_items["items"].as_array().unwrap().len(), 3);

    // locate proxied + client_drm
    let loc_t1 = fx.call_json(9, "locate", json!({"native": "t1"}));
    assert_eq!(
        loc_t1["proxied"],
        json!({"size": 655_360, "format": "ogg_vorbis_320", "mime": "audio/ogg", "container": "ogg", "codec": "vorbis"})
    );
    let loc_drm = fx.call_json(11, "locate", json!({"native": "drm1"}));
    assert_eq!(
        loc_drm,
        json!({"client_drm": {"scheme": "fixture_cdm", "storefront": "us", "catalog_id": "fixture-drm-1"}})
    );
    // PluginError carries explicit HTTP status on Err frames (404, not default 502).
    fx.send_req(13, "locate", json!({"native": "missing"}), None);
    let nf = fx.recv_frame().expect("not_found frame");
    assert_eq!(nf.header.frame_type, FrameType::Err);
    let nf_err: PluginError = serde_json::from_slice(&nf.payload).unwrap();
    assert_eq!(nf_err.code, "not_found");
    assert_eq!(nf_err.status, 404);

    // Graceful GoAway + verify stray println! went strictly to stderr.
    write_frame(
        &mut fx.stdin,
        &Frame::go_away(br#"{"reason":"test_done"}"#.to_vec()).unwrap(),
    )
    .unwrap();
    drop(fx.stdin);
    let status = fx.child.wait().unwrap();
    assert!(status.success(), "expected clean exit, got {status}");

    let mut stderr_text = String::new();
    fx.child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr_text)
        .unwrap();
    assert!(
        stderr_text.contains("rogue stdout test"),
        "stderr: {stderr_text:?}"
    );
}

#[test]
fn account_link_and_refresh_emits_credentials_updated() {
    let mut fx = FixtureHarness::spawn(262_144);
    let begin = fx.call_json(1, "account.begin_link", json!({"method": "oauth_pkce"}));
    assert_eq!(begin["kind"], "oauth_url");
    let completed = fx.call_json(
        3,
        "account.complete_link",
        json!({"method": "oauth_pkce", "secret": "auth-code-123"}),
    );
    assert_eq!(completed["account_id"], "fixture-acct-1");

    for (idx, (req_id, stream, ack_val)) in [(5, 2, true), (7, 4, false)].into_iter().enumerate() {
        let ver = 5 + u64::try_from(idx).unwrap();
        let acct = AccountContext {
            id: "fixture-acct-1".to_owned(),
            version: ver,
            credential: "old".to_owned(),
        };
        fx.send_req(req_id, "account.refresh", json!({}), Some(acct));
        let cred_f = fx.recv_frame().expect("CredentialsUpdated frame");
        assert_eq!(
            (
                cred_f.header.frame_type,
                cred_f.header.stream_id,
                cred_f.header.flags
            ),
            (FrameType::CredentialsUpdated, stream, FLAG_END)
        );
        let cred: CredentialsUpdatedPayload = serde_json::from_slice(&cred_f.payload).unwrap();
        assert_eq!(
            (cred.account.as_str(), cred.generation),
            ("fixture-acct-1", ver + 1)
        );
        let ack_body = serde_json::to_vec(&json!({"accepted": ack_val})).unwrap();
        write_frame(
            &mut fx.stdin,
            &Frame::resp(stream, FLAG_END, ack_body).unwrap(),
        )
        .unwrap();
        let resp_f = fx.recv_frame().expect("refresh resp");
        assert_eq!(
            (resp_f.header.frame_type, resp_f.header.stream_id),
            (FrameType::Resp, req_id)
        );
        let resp: Value = serde_json::from_slice(&resp_f.payload).unwrap();
        assert_eq!(
            (resp["generation"].as_u64(), resp["accepted"].as_bool()),
            (Some(ver + 1), Some(ack_val))
        );
    }
    assert_eq!(
        fx.call_json(9, "collections", json!({}))["items"][0]["id"],
        "fixture~pl1"
    );

    drop(fx.stdin);
    assert!(fx.child.wait().unwrap().success());
}

#[test]
fn read_window_flow_control_and_timed_streaming() {
    // Small 32 KiB initial window forces WINDOW credit replenishment during 80 KiB read.
    let mut fx = FixtureHarness::spawn(32_768);
    let offset = 1_000_u64;
    let total_len = 80_000_usize;
    fx.send_req(
        1,
        "read",
        json!({"native": "t1", "offset": offset, "len": total_len}),
        None,
    );

    let mut received = Vec::with_capacity(total_len);
    let mut ended = false;
    while !ended {
        let frame = fx.recv_frame().expect("read data frame");
        assert_eq!(frame.header.frame_type, FrameType::Data);
        assert_eq!(frame.header.stream_id, 1);
        assert!(frame.payload.len() <= usize::try_from(MAX_DATA_FRAME).unwrap());
        let chunk_len = u32::try_from(frame.payload.len()).unwrap();
        received.extend_from_slice(&frame.payload);
        if frame.header.is_end() {
            ended = true;
        } else if chunk_len > 0 {
            // Replenish window credit incrementally.
            write_frame(&mut fx.stdin, &Frame::window(1, chunk_len).unwrap()).unwrap();
        }
    }
    assert_eq!(received.len(), total_len);
    for (idx, &byte) in received.iter().enumerate() {
        assert_eq!(
            byte,
            expected_pattern(offset + idx as u64),
            "mismatch at {idx}"
        );
    }

    // Timed stream: initial Resp (flags = 0) + Data frames.
    fx.send_req(
        3,
        "timed",
        json!({"native": "t2", "offset_ms": 12_345, "len": 40_000}),
        None,
    );
    let meta_frame = fx.recv_frame().expect("timed initial resp");
    assert_eq!(meta_frame.header.frame_type, FrameType::Resp);
    assert_eq!(meta_frame.header.stream_id, 3);
    assert_eq!(meta_frame.header.flags, 0);
    let meta: Value = serde_json::from_slice(&meta_frame.payload).unwrap();
    assert_eq!(
        meta,
        json!({"container": "mp3", "codec": "mp3", "actual_start_ms": 12_000})
    );

    let mut timed_bytes = Vec::new();
    loop {
        let frame = fx.recv_frame().expect("timed data frame");
        assert_eq!(frame.header.frame_type, FrameType::Data);
        assert_eq!(frame.header.stream_id, 3);
        let chunk_len = u32::try_from(frame.payload.len()).unwrap();
        timed_bytes.extend_from_slice(&frame.payload);
        if frame.header.is_end() {
            break;
        }
        if chunk_len > 0 {
            write_frame(&mut fx.stdin, &Frame::window(3, chunk_len).unwrap()).unwrap();
        }
    }
    assert_eq!(timed_bytes.len(), 40_000);
    assert_eq!(timed_bytes[0], expected_pattern(12_000));

    drop(fx.stdin);
    assert!(fx.child.wait().unwrap().success());
}

#[test]
fn cancel_aborts_slow_ping_bypasses_stall_and_stdin_eof_exits_immediately() {
    let mut fx = FixtureHarness::spawn(262_144);

    // 1. CANCEL aborts "slow" quickly.
    fx.send_req(1, "search", json!({"query": "slow"}), None);
    std::thread::sleep(Duration::from_millis(60));
    let cancel_started = Instant::now();
    write_frame(&mut fx.stdin, &Frame::cancel(1)).unwrap();
    let err_frame = fx.recv_frame().expect("cancel err frame");
    assert_eq!(err_frame.header.frame_type, FrameType::Err);
    assert_eq!(err_frame.header.stream_id, 1);
    assert_eq!(err_frame.header.flags, FLAG_END);
    let err: PluginError = serde_json::from_slice(&err_frame.payload).unwrap();
    assert_eq!(err.code, "cancelled");
    assert!(
        cancel_started.elapsed() < Duration::from_secs(2),
        "cancel took too long: {:?}",
        cancel_started.elapsed()
    );

    // 2. PING answered immediately even while "stall" sleeps 60s.
    fx.send_req(3, "search", json!({"query": "stall"}), None);
    let ping_started = Instant::now();
    let nonce = 0xDEAD_BEEF_CAFE_BABE_u64;
    write_frame(&mut fx.stdin, &Frame::ping(nonce)).unwrap();
    let pong = fx.recv_frame().expect("pong frame");
    assert_eq!(pong.header.frame_type, FrameType::Pong);
    assert_eq!(pong.header.stream_id, 0);
    assert_eq!(pong.decode_nonce().unwrap(), nonce);
    assert!(
        ping_started.elapsed() < Duration::from_secs(2),
        "pong took too long: {:?}",
        ping_started.elapsed()
    );

    // 3. Closing stdin immediately terminates the plugin despite the 60s stall worker.
    let eof_started = Instant::now();
    drop(fx.stdin);
    let status = fx.child.wait().unwrap();
    assert!(status.success(), "stdin EOF should exit 0, got {status}");
    assert!(
        eof_started.elapsed() < Duration::from_secs(2),
        "stdin EOF exit took too long: {:?}",
        eof_started.elapsed()
    );
}

#[test]
fn crash_and_crash_mid_fault_injection() {
    // Immediate crash on query == "crash" -> exit code 42.
    let mut fx_crash = FixtureHarness::spawn(262_144);
    fx_crash.send_req(1, "search", json!({"query": "crash"}), None);
    assert!(fx_crash.recv_frame().is_none());
    let status = fx_crash.child.wait().unwrap();
    assert_eq!(status.code(), Some(42));

    // Mid-stream crash on native == "crash_mid" -> partial bytes then exit code 43.
    let mut fx_mid = FixtureHarness::spawn(262_144);
    fx_mid.send_req(
        1,
        "read",
        json!({"native": "crash_mid", "offset": 0, "len": 65_536, "crash_at_offset": 32_768}),
        None,
    );
    let mut got = Vec::new();
    while let Some(frame) = fx_mid.recv_frame() {
        assert_eq!(frame.header.frame_type, FrameType::Data);
        assert!(!frame.header.is_end());
        got.extend_from_slice(&frame.payload);
    }
    assert_eq!(got.len(), 32_768);
    assert_eq!(got[0], expected_pattern(0));
    assert_eq!(got[32_767], expected_pattern(32_767));
    let mid_status = fx_mid.child.wait().unwrap();
    assert_eq!(mid_status.code(), Some(43));
}
