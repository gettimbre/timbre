//! End-to-end binary tests for `timbre init`, config-source auditing and CWD
//! hardening, and `timbre serve` with built-in post-quantum TLS enabled.
//!
//! Written with zero concrete module assumptions so `cargo xtask removability`
//! passes with any subset of compiled modules.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[expect(clippy::expect_used, reason = "test helper")]
fn temp_dir(tag: &str) -> TempDir {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let path = std::env::temp_dir().join(format!(
        "timbre-init-tls-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&path).expect("create temp dir");
    TempDir(path)
}

#[expect(clippy::expect_used, reason = "test helper")]
fn run_bin_env(
    cwd: &Path,
    extra_env: &[(&str, &str)],
    args: &[&str],
) -> (Vec<String>, Option<i32>) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_timbre"));
    cmd.current_dir(cwd)
        .env_remove("TIMBRE_CONFIG")
        .env_remove("TIMBRE_SERVER__DATA_DIR")
        .env_remove("TIMBRE_HTTP__LISTEN")
        .env("TIMBRE_LOG", "info");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run");
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    (
        stdout.lines().map(str::to_owned).collect(),
        out.status.code(),
    )
}

fn run_bin(cwd: &Path, args: &[&str]) -> (Vec<String>, Option<i32>) {
    run_bin_env(cwd, &[], args)
}

fn run_init(
    cwd: &Path,
    extra_env: &[(&str, &str)],
    cfg: &Path,
    data: &Path,
    extra: &[&str],
) -> (Vec<String>, Option<i32>) {
    let (cfg_s, data_s) = (
        cfg.to_string_lossy().into_owned(),
        data.to_string_lossy().into_owned(),
    );
    let mut args = vec!["init", "--output", &cfg_s, "--data-dir", &data_s];
    args.extend_from_slice(extra);
    run_bin_env(cwd, extra_env, &args)
}

#[expect(clippy::expect_used, reason = "test helper")]
fn field(line: &str, key: &str) -> String {
    let needle = format!("\"{key}\":\"");
    let start = line.find(&needle).expect("logged field") + needle.len();
    let rest = &line[start..];
    rest.find('"')
        .map_or_else(|| rest.to_owned(), |end| rest[..end].to_owned())
}

#[test]
fn init_writes_valid_config_and_enforces_overwrite() {
    let dir = temp_dir("cli");
    let cfg = dir.0.join("timbre.toml");
    let data = dir.0.join("data");
    let music = dir.0.join("music");
    std::fs::create_dir_all(&music).expect("music dir");

    let cfg_path = cfg.to_string_lossy().into_owned();
    let music_path = music.to_string_lossy().into_owned();

    let (help_lines, help_code) = run_bin(&dir.0, &["help"]);
    assert_eq!(help_code, Some(0));
    assert!(help_lines.join("\n").contains("init"), "help lists init");

    let (lines, code) = run_init(
        &dir.0,
        &[],
        &cfg,
        &data,
        &[
            "--music",
            &music_path,
            "--listen",
            "127.0.0.1:0",
            "--tls",
            "self-signed",
        ],
    );
    assert_eq!(code, Some(0), "init succeeds: {lines:?}");
    let joined = lines.join("\n");
    assert!(
        joined.contains(r#""event":"timbre.init_completed""#),
        "{joined}"
    );
    assert!(joined.contains("--config"), "{joined}");
    let written = std::fs::read_to_string(&cfg).expect("read written config");
    assert!(written.contains("mode = \"self_signed\""), "{written}");
    assert!(written.contains("[library]"), "{written}");
    assert!(data.is_dir(), "data_dir created");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let cfg_mode = std::fs::metadata(&cfg)
            .expect("stat cfg")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(cfg_mode, 0o600, "generated config must be owner-only");
        let dir_mode = std::fs::metadata(&data)
            .expect("stat dir")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "generated data_dir must be owner-only");
    }

    let (_, code) = run_init(&dir.0, &[], &cfg, &data, &[]);
    assert_eq!(code, Some(2), "refuses overwrite without --force");

    let (check_lines, check_code) = run_bin(&dir.0, &["--config", &cfg_path, "db", "check"]);
    assert_eq!(check_code, Some(0), "db check ok: {check_lines:?}");
    assert!(
        check_lines.iter().any(|l| {
            l.contains(r#""event":"timbre.config_loaded""#) && l.contains(r#""source":"explicit""#)
        }),
        "explicit config load logged: {check_lines:?}"
    );

    let (acme_lines, acme_code) = run_init(
        &dir.0,
        &[],
        &cfg,
        &data,
        &[
            "--tls",
            "acme",
            "--domain",
            "music.example.com",
            "--contact",
            "ops@example.com",
            "--force",
        ],
    );
    assert_eq!(acme_code, Some(0), "acme init succeeds: {acme_lines:?}");
    let acme_toml = std::fs::read_to_string(&cfg).expect("read acme config");
    assert!(acme_toml.contains("mode = \"acme\""), "{acme_toml}");
    assert!(acme_toml.contains("music.example.com"), "{acme_toml}");
    assert!(acme_toml.contains("0.0.0.0:443"), "{acme_toml}");

    for bad in [
        &["init", "--tls", "acme"][..],
        &["init", "--tls", "acme", "--domain", "   "][..],
        &["init", "--tls", "manual", "--cert", "a.pem"][..],
        &["init", "--device", "phone"][..],
        &["init", "--tls", "bogus"][..],
    ] {
        assert_eq!(run_bin(&dir.0, bad).1, Some(2), "{bad:?}");
    }
}

#[test]
fn init_bootstraps_admin_ignoring_env_overrides_and_broken_cwd_config() {
    let dir = temp_dir("admin");
    // A broken CWD `./timbre.toml` must never stop `timbre init`.
    std::fs::write(dir.0.join("timbre.toml"), "[broken = =").expect("broken cwd toml");

    let (help_lines, _) = run_bin(&dir.0, &["--help"]);
    let has_auth = help_lines.join("\n").contains("user add");
    let admin_cfg = dir.0.join("admin.toml");
    let admin_data = dir.0.join("data-admin");
    let wrong_data = dir.0.join("wrong-env-data");
    let admin_cfg_str = admin_cfg.to_string_lossy().into_owned();
    let wrong_data_str = wrong_data.to_string_lossy().into_owned();

    let (lines, code) = run_init(
        &dir.0,
        &[("TIMBRE_SERVER__DATA_DIR", &wrong_data_str)],
        &admin_cfg,
        &admin_data,
        &[
            "--listen",
            "127.0.0.1:0",
            "--tls",
            "none",
            "--admin",
            "alice",
            "--device",
            "phone",
        ],
    );
    if has_auth {
        assert_eq!(code, Some(0), "admin init succeeds: {lines:?}");
        assert!(
            !wrong_data.exists(),
            "init must ignore TIMBRE_SERVER__DATA_DIR override"
        );
        let secret_line = lines
            .iter()
            .find(|l| !l.starts_with('{') && l.contains('_') && !l.contains(' '))
            .expect("device key printed on stdout");
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains(secret_line.as_str()))
                .count(),
            1,
            "issued device key never appears in logs"
        );
        let (users, ucode) = run_bin(&dir.0, &["--config", &admin_cfg_str, "user", "list"]);
        assert_eq!(ucode, Some(0));
        assert!(users.join("\n").contains("alice"), "alice created in dir");
        let (devs, dcode) = run_bin(
            &dir.0,
            &["--config", &admin_cfg_str, "device", "list", "alice"],
        );
        assert_eq!(dcode, Some(0));
        assert!(devs.join("\n").contains("phone"), "phone created in dir");
    } else {
        assert_eq!(code, Some(1), "missing auth module fails cleanly");
        assert!(
            lines.join("\n").contains(r#""code":"timbre.init_failed""#),
            "typed init_failed code: {lines:?}"
        );
        assert!(
            !admin_cfg.exists(),
            "missing auth must fail before writing config file"
        );
    }
}

#[test]
fn serve_boots_with_self_signed_pq_tls_and_audits_cwd_config() {
    let dir = temp_dir("serve-tls");
    let cfg = dir.0.join("timbre.toml");
    let data = dir.0.join("data");

    let (init_lines, init_code) = run_init(
        &dir.0,
        &[],
        &cfg,
        &data,
        &["--listen", "127.0.0.1:0", "--tls", "self-signed"],
    );
    assert_eq!(init_code, Some(0), "init ok: {init_lines:?}");

    let (addr, joined) = spawn_and_probe_tls(&dir.0);
    assert!(
        joined.contains(r#""event":"timbre.config_loaded""#)
            && joined.contains(r#""source":"cwd""#),
        "CWD config load must be logged: {joined}"
    );
    assert!(
        joined.contains(r#""event":"tls.provider_selected""#)
            && joined.contains(r#""groups":"X25519MLKEM768"#)
            && (joined.contains(r#""top_suite":"TLS13_AES_256_GCM_SHA384""#)
                || joined.contains(r#""top_suite":"TLS13_CHACHA20_POLY1305_SHA256""#)),
        "PQ TLS provider must be selected: {joined}"
    );
    assert!(
        joined.contains(r#""event":"tls.cert_loaded""#)
            && joined.contains(r#""mode":"self_signed""#),
        "self-signed cert must load: {joined}"
    );
    assert_ne!(addr, "");

    let bad_cfg = dir.0.join("bad-manual.toml");
    std::fs::write(
        &bad_cfg,
        format!(
            "[server]\ndata_dir = {:?}\n[http]\nlisten = [\"127.0.0.1:0\"]\n[tls]\nenabled = true\nmode = \"manual\"\ncert_file = {:?}\nkey_file = {:?}\n",
            data.to_string_lossy(),
            dir.0.join("missing.pem").to_string_lossy(),
            dir.0.join("missing.key").to_string_lossy(),
        ),
    )
    .expect("write bad cfg");
    let bad_path = bad_cfg.to_string_lossy().into_owned();
    let (bad_lines, bad_code) = run_bin(&dir.0, &["--config", &bad_path, "serve"]);
    assert_eq!(bad_code, Some(1), "missing cert fails startup");
    let bad_text = bad_lines.join("\n");
    assert!(
        bad_text.contains(r#""code":"tls.io_failed""#)
            && !bad_text.contains(r#""event":"timbre.started""#),
        "fails cleanly before started: {bad_text}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // Group-writable implicit CWD `./timbre.toml` is refused fail-closed.
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o664)).expect("chmod");
        let (cwd_lines, cwd_code) = run_bin(&dir.0, &["db", "check"]);
        assert_eq!(cwd_code, Some(1), "group-writable CWD config refused");
        assert!(
            cwd_lines.join("\n").contains(r#""code":"config.invalid""#),
            "refusal code is config.invalid: {cwd_lines:?}"
        );

        // World-writable explicit `--config` logs unfiltered `timbre.config_permissive`
        // even under `TIMBRE_LOG=error`.
        let cfg_path = cfg.to_string_lossy().into_owned();
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o666)).expect("chmod");
        let (perm_lines, perm_code) = run_bin_env(
            &dir.0,
            &[("TIMBRE_LOG", "error")],
            &["--config", &cfg_path, "db", "check"],
        );
        assert_eq!(perm_code, Some(0));
        assert!(
            perm_lines
                .iter()
                .any(|l| l.contains(r#""event":"timbre.config_permissive""#)),
            "world-writable explicit config warns unconditionally: {perm_lines:?}"
        );
    }
}

#[expect(
    clippy::expect_used,
    reason = "test helper: server startup and TCP probe must succeed"
)]
fn spawn_and_probe_tls(cwd: &Path) -> (String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_timbre"))
        .current_dir(cwd)
        .env_remove("TIMBRE_CONFIG")
        .env_remove("TIMBRE_SERVER__DATA_DIR")
        .env_remove("TIMBRE_HTTP__LISTEN")
        .env("TIMBRE_LOG", "info")
        .args(["serve"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn timbre serve");
    let mut reader = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut startup = Vec::new();
    let addr = loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("read log");
        assert_ne!(n, 0, "server exited before listening: {startup:?}");
        let is_listening = line.contains(r#""event":"http.listening""#);
        startup.push(line);
        if is_listening {
            let last = startup.last().expect("last line");
            break field(last, "addr");
        }
    };
    let sock = addr.to_socket_addrs().expect("addr").next().expect("one");
    let mut plain = TcpStream::connect(sock).expect("connect tls port");
    plain
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let _ = plain.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let mut buf = [0u8; 64];
    let n = plain.read(&mut buf).unwrap_or(0);
    assert!(
        buf.get(..n)
            .is_none_or(|slice| !slice.starts_with(b"HTTP/")),
        "TLS port must never answer plaintext HTTP"
    );
    let _ = child.kill();
    let _ = child.wait();
    (addr, startup.join(""))
}
