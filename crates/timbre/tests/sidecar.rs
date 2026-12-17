//! Sidecar lifecycle behavior of `timbre serve --exit-on-stdin-eof`.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct TempDir(PathBuf);

impl TempDir {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[expect(
    clippy::expect_used,
    reason = "test helper: a scratch directory the test cannot run without"
)]
fn temp_dir(tag: &str) -> TempDir {
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let path = std::env::temp_dir().join(format!(
        "timbre-sidecar-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&path).expect("create scratch dir");
    TempDir(path)
}

#[test]
fn serve_exits_cleanly_when_stdin_closes_with_exit_on_stdin_eof() {
    let dir = temp_dir("stdin-eof");
    let mut child = Command::new(env!("CARGO_BIN_EXE_timbre"))
        .env("TIMBRE_LOG", "info")
        .env("TIMBRE_SERVER__DATA_DIR", dir.path().as_os_str())
        .env("TIMBRE_HTTP__LISTEN", r#"["127.0.0.1:0"]"#)
        .args(["serve", "--exit-on-stdin-eof"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn timbre serve");

    let stdin = child.stdin.take().expect("piped stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("read stdout");
        assert_ne!(n, 0, "server exited before reporting http.listening");
        let listening = line.contains(r#""event":"http.listening""#);
        lines.push(line);
        if listening {
            break;
        }
    }

    // Closing the parent's write end of stdin must trigger graceful shutdown.
    drop(stdin);

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll child") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("server did not exit after stdin closed");
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    let mut rest = String::new();
    let _ = std::io::Read::read_to_string(&mut reader, &mut rest);
    lines.extend(rest.lines().map(str::to_owned));

    assert_eq!(
        status.code(),
        Some(0),
        "clean stdin-EOF shutdown exits 0: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains(r#""event":"timbre.stopped""#)),
        "timbre.stopped logged on clean shutdown: {lines:?}"
    );
}

#[test]
fn serve_rejects_unknown_flags_with_usage_exit_code() {
    let dir = temp_dir("bad-flag");
    let output = Command::new(env!("CARGO_BIN_EXE_timbre"))
        .env("TIMBRE_LOG", "info")
        .env("TIMBRE_SERVER__DATA_DIR", dir.path().as_os_str())
        .env("TIMBRE_HTTP__LISTEN", r#"["127.0.0.1:0"]"#)
        .args(["serve", "--bogus"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run timbre serve --bogus");
    assert_eq!(output.status.code(), Some(2));
    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    assert!(
        stdout.contains(r#""event":"timbre.usage""#) && stdout.contains("--bogus"),
        "usage error names bad flag: {stdout}"
    );
}
