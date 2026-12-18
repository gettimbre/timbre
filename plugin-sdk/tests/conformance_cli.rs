//! End-to-end test invoking `timbre-plugin-conformance` against `provider-fixture`.

use std::fs;
use std::process::Command;

#[test]
fn conformance_cli_passes_against_provider_fixture_in_json_mode() {
    let conformance_bin = env!("CARGO_BIN_EXE_timbre-plugin-conformance");
    let fixture_bin = env!("CARGO_BIN_EXE_provider-fixture");

    let fixtures_path = std::env::temp_dir().join(format!(
        "timbre-conformance-fixtures-{}.json",
        std::process::id()
    ));
    let fixtures_json = r#"{
        "queries": ["hello"],
        "track_ids": ["t1", "t2", "http1", "hls1", "drm1", "preview1", "geo1"],
        "collection_ids": ["pl1"],
        "slow_query": "slow"
    }"#;
    fs::write(&fixtures_path, fixtures_json).expect("write fixtures");

    let output = Command::new(conformance_bin)
        .args([
            "--fixtures",
            fixtures_path.to_str().expect("utf8 path"),
            "--format",
            "json",
            fixture_bin,
        ])
        .output()
        .expect("run conformance cli");

    let _ = fs::remove_file(&fixtures_path);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "conformance CLI failed:\nstdout={stdout}\nstderr={stderr}"
    );
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("valid json report");
    assert_eq!(report["failed"].as_u64(), Some(0));
    for id in ["setup.config_fields", "setup.auth_hints", "ops.mixes"] {
        let check = report["checks"]
            .as_array()
            .and_then(|checks| checks.iter().find(|c| c["id"] == id))
            .unwrap_or_else(|| panic!("{id} missing: {stdout}"));
        assert_eq!(check["status"], "pass", "{id}: {stdout}");
    }
    assert!(
        report["passed"].as_u64().unwrap_or(0) >= 10,
        "expected at least 10 passing checks: {stdout}"
    );
}
