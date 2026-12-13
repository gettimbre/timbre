//! `timbre health` against a real `timbre serve`: the container `HEALTHCHECK`
//! runs it with the server's own config, so the no-argument form must find
//! the listener from `[http].listen`.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Output, Stdio};

#[expect(
    clippy::expect_used,
    reason = "test helper: a probe that cannot run fails the test"
)]
fn health(data_dir: &Path, listen: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_timbre"))
        .env("TIMBRE_LOG", "info")
        .env("TIMBRE_SERVER__DATA_DIR", data_dir)
        .env("TIMBRE_HTTP__LISTEN", format!(r#"["{listen}"]"#))
        .arg("health")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("the probe runs")
}

#[test]
fn health_follows_the_server_up_and_down() {
    let dir = std::env::temp_dir().join(format!("timbre-health-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    let mut server = Command::new(env!("CARGO_BIN_EXE_timbre"))
        .env("TIMBRE_LOG", "info")
        .env("TIMBRE_SERVER__DATA_DIR", &dir)
        .env("TIMBRE_HTTP__LISTEN", r#"["127.0.0.1:0"]"#)
        .arg("serve")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the server starts");
    let mut log = BufReader::new(server.stdout.take().expect("stdout is piped"));
    let address = loop {
        let mut line = String::new();
        assert_ne!(log.read_line(&mut line).expect("the log flows"), 0);
        if let Some(rest) = line.split(r#""addr":""#).nth(1) {
            break rest.split('"').next().expect("a closing quote").to_owned();
        }
    };
    // A pipe nobody reads fills up and stalls the server's log writer.
    std::thread::spawn(move || std::io::copy(&mut log, &mut std::io::sink()));

    let up = health(&dir, &address, &[]);
    assert_eq!(up.status.code(), Some(0), "{up:?}");
    let explicit = health(&dir, "127.0.0.1:9", &[&address]);
    assert_eq!(explicit.status.code(), Some(0), "{explicit:?}");

    let _ = server.kill();
    let _ = server.wait();
    let down = health(&dir, &address, &[]);
    assert_eq!(down.status.code(), Some(1), "{down:?}");
    let stdout = String::from_utf8_lossy(&down.stdout);
    assert!(
        stdout.contains(r#""event":"timbre.health_failed""#)
            && stdout.contains(&format!(r#""address":"{address}""#)),
        "{stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
