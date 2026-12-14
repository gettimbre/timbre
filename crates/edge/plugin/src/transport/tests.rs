use super::*;
use crate::frame::{FrameType, read_frame, write_frame};
use crate::protocol::{PluginCapability, WireAuthKind, WireDelivery};
use timbre_kernel::testing::Shared;
use timbre_kernel::{Format, LogFilter, Logger, Registry, ThreadRuntime};

fn test_ctx() -> Ctx {
    let sink = Shared::default();
    let filter = LogFilter::parse("debug").unwrap();
    let logger = Logger::new(
        filter,
        Format::Json,
        Box::new(sink),
        timbre_kernel::testing::fixed,
    );
    let kernel = Registry::new().finish(logger, Arc::new(ThreadRuntime::new()));
    Ctx::root(&kernel)
}

fn mock_hello() -> PluginHello {
    PluginHello {
        protocol: 1,
        provider_id: "mock".to_owned(),
        display_name: "Mock".to_owned(),
        plugin_version: "0.1.0".to_owned(),
        auth_kind: WireAuthKind::None,
        deliveries: vec![WireDelivery::Bytes],
        capabilities: vec![PluginCapability::Search],
        fetch_hosts: vec![],
        account_optional: false,
        config_fields: Vec::new(),
        auth_hints: Vec::new(),
    }
}

fn mock_params() -> HandshakeParams {
    HandshakeParams {
        provider_label: "mock".to_owned(),
        handshake_timeout: Duration::from_secs(2),
        expected_provider_id: Some("mock".to_owned()),
        credentials_hook: None,
        cancel_grace: Duration::from_secs(5),
    }
}

#[tokio::test]
async fn a_plugin_that_pings_without_reading_is_disconnected() {
    let (host_w, mut plugin_r) = tokio::io::duplex(1024);
    let (mut plugin_w, host_r) = tokio::io::duplex(65_536);

    let plugin_task = tokio::spawn(async move {
        let _host_hello = read_frame(&mut plugin_r).await.unwrap().unwrap();
        write_frame(&mut plugin_w, &Frame::hello_plugin(&mock_hello()).unwrap())
            .await
            .unwrap();
        for nonce in 0..100_000_u64 {
            if write_frame(&mut plugin_w, &Frame::ping(nonce))
                .await
                .is_err()
            {
                break;
            }
        }
        plugin_r
    });

    let (_transport, _, disconnected) = PluginTransport::handshake_and_attach(
        test_ctx(),
        host_r,
        host_w,
        None::<tokio::io::DuplexStream>,
        mock_params(),
    )
    .await
    .unwrap();

    let reason = tokio::time::timeout(Duration::from_secs(10), disconnected)
        .await
        .expect("the host hangs up instead of queueing PONGs")
        .unwrap();
    assert_eq!(
        reason,
        DisconnectReason::ProtocolViolation(crate::failures::ProtocolViolation::ControlBacklog)
    );
    drop(plugin_task.await.unwrap());
}

#[tokio::test]
async fn stream_id_exhaustion_emits_goaway_before_wrapping() {
    let (host_w, mut plugin_r) = tokio::io::duplex(65_536);
    let (mut plugin_w, host_r) = tokio::io::duplex(65_536);

    let plugin_task = tokio::spawn(async move {
        let _host_hello = read_frame(&mut plugin_r).await.unwrap().unwrap();
        write_frame(&mut plugin_w, &Frame::hello_plugin(&mock_hello()).unwrap())
            .await
            .unwrap();
        let frame = read_frame(&mut plugin_r).await.unwrap().unwrap();
        assert_eq!(frame.frame_type, FrameType::GoAway);
        assert_eq!(
            frame.goaway_reason().unwrap().as_deref(),
            Some("stream_id_exhausted")
        );
    });

    let (transport, _, _) = PluginTransport::handshake_and_attach(
        test_ctx(),
        host_r,
        host_w,
        None::<tokio::io::DuplexStream>,
        mock_params(),
    )
    .await
    .unwrap();

    transport
        .state
        .next_stream_id
        .store(u64::from(u32::MAX) + 2, Ordering::SeqCst);

    let err = transport
        .call(
            "search",
            None,
            serde_json::json!({}),
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), crate::failures::PROTOCOL_ERROR);
    plugin_task.await.unwrap();
}
