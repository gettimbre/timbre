//! End-to-end tests for server diagnostics:
//! - Rolling sanitized JSON log file (`<data_dir>/logs/timbre-server.log`)
//! - Authenticated `GET /api/v1/diagnostics/bundle` with redacted ring buffer
//! - Public, rate-limited, strictly validated `POST /api/v1/diagnostics/reports`

#![expect(
    clippy::unwrap_used,
    reason = "integration test setup failures must fail loudly"
)]

#[path = "../src/modules.rs"]
mod modules;

use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use timbre_edge_api::serde_json::{self, Value};
use timbre_edge_config::Config;
use timbre_edge_runtime::TokioRuntime;
use timbre_edge_sqlite::SharedDatabase;
use timbre_kernel::http::{Body, Method, Request, Response};
use timbre_kernel::route::RouteMatch;
use timbre_kernel::signals::DeviceIssued;
use timbre_kernel::testing::Shared;
use timbre_kernel::{
    Ctx, DEFAULT_LOG_MAX_FILES, DIAGNOSTIC_RING_CAPACITY, Fallible, Format, Kernel, LogEvent,
    LogFilter, Logger, Port, Resources, RollingLogFile, Runtime, log,
};

struct CapturedSecret(Mutex<Option<String>>);
impl Port for CapturedSecret {}

#[expect(
    clippy::unnecessary_wraps,
    reason = "signature is Handler<DeviceIssued>"
)]
fn capture_secret(ctx: &Ctx, sig: &DeviceIssued) -> Fallible {
    if let Some(slot) = ctx.ports().get::<CapturedSecret>() {
        *slot.0.lock().unwrap() = Some(sig.secret.expose().clone());
    }
    Ok(())
}

struct DiagStack {
    kernel: Arc<Kernel>,
    runtime: Arc<TokioRuntime>,
    alice_key: String,
    data_dir: PathBuf,
    dir: PathBuf,
    log_sink: Shared,
}

impl Drop for DiagStack {
    fn drop(&mut self) {
        self.runtime.trigger_shutdown();
        let _ = self.kernel.wait_jobs(Duration::from_secs(5));
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl DiagStack {
    async fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("timbre-diag-e2e-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let data_dir = dir.join("data");
        let music_dir = dir.join("music");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&music_dir).unwrap();

        let toml = format!(
            "[server]\ndata_dir = {:?}\n\n[library]\nroots = [{:?}]\nscan_on_start = false\nwatch = false\n",
            data_dir.display().to_string(),
            music_dir.display().to_string(),
        );
        let cfg = dir.join("timbre.toml");
        fs::write(&cfg, toml).unwrap();

        let resources = Resources::new()
            .with(Arc::new(Config::load(Some(&cfg)).unwrap()))
            .unwrap()
            .with(Arc::new(SharedDatabase::new(
                data_dir.join("timbre.db"),
                |_, _| Ok(()),
            )))
            .unwrap();

        let captured = Arc::new(CapturedSecret(Mutex::new(None)));
        let mut reg = modules::registry().unwrap();
        reg.provide(Arc::clone(&captured)).unwrap();
        reg.on::<DeviceIssued>(capture_secret);
        let runtime = TokioRuntime::current();
        let log_sink = Shared::default();
        let rolling = RollingLogFile::open(
            data_dir.join("logs").join("timbre-server.log"),
            1024 * 1024,
            DEFAULT_LOG_MAX_FILES,
        )
        .unwrap();
        let kernel = reg.finish_with_resources(
            Logger::with_file_sink(
                LogFilter::parse("info").unwrap(),
                Format::Pretty,
                Box::new(log_sink.clone()),
                Some(Box::new(rolling)),
                SystemTime::now,
            ),
            Arc::clone(&runtime) as Arc<dyn Runtime>,
            resources,
        );
        kernel.check_config().unwrap();

        let cli = Ctx::root(&kernel).for_cli();
        let (add_user, _) = kernel.find_command(&["user".into(), "add".into()]).unwrap();
        add_user(cli.clone(), vec!["alice".into(), "--admin".into()])
            .await
            .unwrap();
        let (issue, _) = kernel
            .find_command(&["device".into(), "issue".into()])
            .unwrap();
        issue(cli, vec!["alice".into(), "desktop".into()])
            .await
            .unwrap();
        let alice_key = captured.0.lock().unwrap().take().unwrap();

        Self {
            kernel,
            runtime,
            alice_key,
            data_dir,
            dir,
            log_sink,
        }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        authed: bool,
        client_ip: IpAddr,
        body: &[u8],
    ) -> Response {
        let (clean_path, raw_query) = path.split_once('?').unwrap_or((path, ""));
        let query: Vec<(String, String)> = raw_query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let matched = match self.kernel.find_route(method, clean_path) {
            RouteMatch::Found(m) => Some(m),
            _ => None,
        }
        .unwrap();
        let mut headers = vec![("content-type".to_owned(), b"application/json".to_vec())];
        if authed {
            headers.push((
                "x-timbre-key".to_owned(),
                self.alice_key.as_bytes().to_vec(),
            ));
        }
        let req = Request {
            method,
            path: clean_path.to_owned(),
            param: matched.param().map(str::to_owned),
            params: matched.params().to_vec(),
            query,
            headers,
            peer: SocketAddr::new(client_ip, 40_000),
            client: client_ip,
            from_trusted_proxy: false,
            body: if body.is_empty() {
                Body::Empty
            } else {
                Body::Bytes(body.to_vec())
            },
        };
        match self
            .kernel
            .guarded(Ctx::root(&self.kernel), &matched, &req)
            .await
        {
            Ok(auth) => auth.run(req).await.unwrap(),
            Err(denied) => denied,
        }
    }
    async fn post_report(&self, ip_octet: u8, body: &[u8]) -> Response {
        let ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, ip_octet));
        self.send(Method::Post, "/api/v1/diagnostics/reports", false, ip, body)
            .await
    }
}

fn body_json(resp: &Response) -> (u16, Value) {
    let status = resp.status;
    assert!(matches!(resp.body, Body::Empty | Body::Bytes(_)));
    let bytes = resp.body.as_bytes().unwrap_or(&[]);
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(bytes).unwrap()
    };
    (status, json)
}

#[test]
fn diagnostic_bundle_requires_auth_and_returns_redacted_ring_and_rolling_file_logs() {
    TokioRuntime::block_on(async {
        let stack = DiagStack::new("bundle").await;
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

        let unauth = stack
            .send(Method::Get, "/api/v1/diagnostics/bundle", false, ip, b"")
            .await;
        assert_eq!(unauth.status, 401);

        let ctx = Ctx::root(&stack.kernel);
        let leaky_event = LogEvent::new("timbre.diag_test_warn");
        let leaky_detail = "upstream failed X-Timbre-Key: tk_leak_999 Authorization: Bearer jwt_leak_888 Cookie: sid=cookie_leak_777 https://u:pw@cdn.example/a?token=q_leak_666&ok=1";
        log!(
            ctx,
            warn,
            leaky_event,
            detail = leaky_detail,
            api_key = "field_leak_555",
            code = "plugin.timeout"
        );
        assert!(stack.kernel.flush_log());

        let resp = stack
            .send(Method::Get, "/api/v1/diagnostics/bundle", true, ip, b"")
            .await;
        let (status, bundle) = body_json(&resp);
        assert_eq!(status, 200);
        assert_eq!(
            bundle.pointer("/server/version").and_then(Value::as_str),
            Some(timbre_edge_api::SERVER_VERSION)
        );
        assert_eq!(
            bundle.pointer("/server/protocol").and_then(Value::as_str),
            Some("v1")
        );
        assert_eq!(
            bundle.pointer("/server/os").and_then(Value::as_str),
            Some(std::env::consts::OS)
        );
        assert_eq!(
            bundle.pointer("/log_buffer_capacity").and_then(Value::as_u64),
            Some(u64::try_from(DIAGNOSTIC_RING_CAPACITY).unwrap())
        );

        let serialized = serde_json::to_string(&bundle).unwrap();
        for secret in [
            "tk_leak_999",
            "jwt_leak_888",
            "cookie_leak_777",
            "q_leak_666",
            "field_leak_555",
            "u:pw",
            stack.alice_key.as_str(),
        ] {
            assert!(!serialized.contains(secret), "leaked `{secret}` in bundle");
        }
        let logs = bundle.pointer("/logs").and_then(Value::as_array).unwrap();
        let warn_entry = logs
            .iter()
            .find(|entry| entry.pointer("/event").and_then(Value::as_str) == Some("timbre.diag_test_warn"))
            .expect("warn event captured in ring buffer");
        assert_eq!(
            warn_entry.pointer("/fields/code").and_then(Value::as_str),
            Some("plugin.timeout")
        );
        assert_eq!(
            warn_entry.pointer("/fields/api_key").and_then(Value::as_str),
            Some(timbre_kernel::REDACTED)
        );

        // Verify the rolling server log file exists and is sanitized JSON.
        let file_text =
            fs::read_to_string(stack.data_dir.join("logs").join("timbre-server.log")).unwrap();
        assert!(file_text.contains("timbre.diag_test_warn"));
        for secret in ["tk_leak_999", "jwt_leak_888", "cookie_leak_777", "q_leak_666", "field_leak_555"] {
            assert!(!file_text.contains(secret), "leaked `{secret}` in rolling log file");
        }
    })
    .unwrap();
}

#[test]
fn diagnostic_reports_endpoint_validates_sanitizes_persists_and_rate_limits() {
    TokioRuntime::block_on(async {
    let stack = DiagStack::new("reports").await;
    let payload = serde_json::json!({
        "kind": "playback_error",
        "app": "timbre-desktop",
        "app_version": "0.1.7",
        "server_version": "0.1.7",
        "os": "windows",
        "os_version": "11",
        "arch": "x86_64",
        "mode": "standalone",
        "error_code": "plugin.rpc_error",
        "error_reason": "upstream_error",
        "provider": "yandex",
        "message": "failed with X-Timbre-Key: tk_secret_body and https://cdn.test/track?token=tok_body",
        "stack": "at play() Cookie: sid=cookie_stack\nat fetch() Authorization: Bearer bearer_stack",
        "context": {
            "tab": "all",
            "x-timbre-key": "ctx_key_leak",
            "safe_url": "https://cdn.test/x?p=subsonic_pw&v=1"
        },
        "recent_logs": ["WARN playback failed Cookie: sid=log_cookie"],
        "client_timestamp_ms": 1_734_500_000_000_u64
    });
    let raw_body = serde_json::to_vec(&payload).unwrap();

    // Works without authentication (public opt-in reporting).
    let (status, accepted) = body_json(&stack.post_report(7, &raw_body).await);
    assert_eq!(status, 201, "{accepted}");
    assert_eq!(accepted.pointer("/accepted").unwrap(), true);
    let report_id = accepted.pointer("/report_id").and_then(Value::as_str).unwrap();
    assert!(report_id.starts_with("rpt-"), "{report_id}");

    // Stored file is strictly redacted.
    let report_files: Vec<PathBuf> = fs::read_dir(stack.data_dir.join("crash_reports"))
        .unwrap()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    assert_eq!(report_files.len(), 1);
    let stored_text = fs::read_to_string(&report_files[0]).unwrap();
    for secret in [
        "tk_secret_body",
        "tok_body",
        "cookie_stack",
        "bearer_stack",
        "ctx_key_leak",
        "subsonic_pw",
        "log_cookie",
    ] {
        assert!(!stored_text.contains(secret), "leaked `{secret}` in stored report");
    }
    assert!(stored_text.contains("v=1"));
    assert!(stack.kernel.flush_log());
    let file_logs =
        fs::read_to_string(stack.data_dir.join("logs").join("timbre-server.log")).unwrap();
    assert!(
        file_logs.contains(r#""event":"api.diagnostic_report_received""#),
        "summary log event must be written to rolling JSON log file: {file_logs}"
    );
    assert!(
        stack.log_sink.text().contains("api.diagnostic_report_received"),
        "summary log event must be written to primary sink"
    );

    // Oversize (> 64 KiB) rejected with 413.
    let huge = format!(
        r#"{{"kind":"crash","app_version":"0.1.7","os":"windows","message":"{}"}}"#,
        "a".repeat(66_000)
    );
    let (over_status, over_body) = body_json(&stack.post_report(8, huge.as_bytes()).await);
    assert_eq!(over_status, 413);
    assert_eq!(over_body.pointer("/error/code").and_then(Value::as_str), Some("api.payload_too_large"));

    // Unknown field and invalid kind rejected with 400.
    let bad_unknown = stack
        .post_report(9, br#"{"kind":"crash","app_version":"0.1.7","os":"windows","extra":true}"#)
        .await;
    assert_eq!(bad_unknown.status, 400);
    let bad_kind = stack
        .post_report(10, br#"{"kind":"unknown_kind","app_version":"0.1.7","os":"windows"}"#)
        .await;
    assert_eq!(bad_kind.status, 400);

    // Rate limit enforces 10 reports per IP within window and returns 429 + Retry-After.
    let minimal = br#"{"kind":"other","app_version":"0.1.7","os":"linux"}"#;
    for _ in 0..10 {
        assert_eq!(stack.post_report(20, minimal).await.status, 201);
    }
    let throttled = stack.post_report(20, minimal).await;
    assert!(throttled.header("retry-after").is_some());
    let (throttled_status, throttled_body) = body_json(&throttled);
    assert_eq!(throttled_status, 429);
    assert_eq!(throttled_body.pointer("/error/code").and_then(Value::as_str), Some("api.rate_limited"));
    assert!(throttled_body.pointer("/error/retry_after_secs").and_then(Value::as_u64).is_some_and(|s| s >= 1));
    })
    .unwrap();
}
