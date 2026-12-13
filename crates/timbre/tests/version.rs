//! `timbre --version` is what the installers run after unpacking, often from
//! a directory whose `timbre.toml` (if any) belongs to someone else.

use std::process::{Command, Stdio};

#[test]
fn version_answers_without_reading_a_config() {
    let dir = std::env::temp_dir().join(format!("timbre-version-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temp dir");
    std::fs::write(dir.join("timbre.toml"), "not = [valid").expect("a broken config");
    for flag in ["--version", "-V"] {
        let output = Command::new(env!("CARGO_BIN_EXE_timbre"))
            .arg(flag)
            .current_dir(&dir)
            .env_remove("TIMBRE_CONFIG")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("the binary runs");
        assert_eq!(output.status.code(), Some(0), "`{flag}` exits 0");
        assert_eq!(
            String::from_utf8(output.stdout).expect("stdout is utf-8"),
            format!("timbre {}\n", env!("CARGO_PKG_VERSION"))
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
