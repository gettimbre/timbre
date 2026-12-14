use super::{cleanup_stale, replace_file};
use crate::test_ctx;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("timbre-release-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_default()
}

#[test]
fn the_new_file_takes_the_place_and_the_previous_one_is_kept_as_old() {
    let (ctx, _) = test_ctx();
    let dir = TempDir::new("swap-plain");
    let target = dir.0.join("timbre.exe");
    std::fs::write(&target, b"v1").expect("write");
    let replaced = replace_file(&ctx, &target, b"v2").expect("replaces");
    assert_eq!(read(&target), b"v2");
    assert_eq!(replaced.old().map(read), Some(b"v1".to_vec()));
    replace_file(&ctx, &target, b"v3").expect("replaces again");
    assert_eq!(read(&target), b"v3");
    assert_eq!(read(&dir.0.join("timbre.exe.old")), b"v2");
    assert!(!dir.0.join("timbre.exe.new").exists());

    let replaced = replace_file(&ctx, &target, b"v4").expect("replaces");
    replaced.undo().expect("undo");
    assert_eq!(read(&target), b"v3");
}

/// A long-running copy of a system program, started from `path`.
fn run_copy(path: &Path) -> Child {
    #[cfg(windows)]
    let (program, args) = (
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()))
            .join("System32")
            .join("PING.EXE"),
        ["-n", "60", "127.0.0.1"],
    );
    #[cfg(not(windows))]
    let (program, args) = (
        ["/bin/sleep", "/usr/bin/sleep"]
            .into_iter()
            .map(PathBuf::from)
            .find(|candidate| candidate.exists())
            .expect("a sleep binary"),
        ["60", ""],
    );
    std::fs::copy(&program, path).expect("copy the program");
    Command::new(path)
        .args(args.iter().filter(|arg| !arg.is_empty()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the copy")
}

#[test]
fn a_running_executable_is_replaced_and_its_old_image_cleaned_up_later() {
    let (ctx, _) = test_ctx();
    let dir = TempDir::new("swap-running");
    let target = dir.0.join(crate::binary_name("timbre"));
    let mut first = run_copy(&target);
    let running = read(&target);

    replace_file(&ctx, &target, b"new server").expect("a running executable is replaced");
    assert_eq!(read(&target), b"new server");
    let old = dir.0.join(format!("{}.old", crate::binary_name("timbre")));
    assert_eq!(read(&old), running);

    // The first `.old` is still the image of a running process: the next
    // update must use another slot.
    replace_file(&ctx, &target, b"newer server").expect("replaced again");
    assert_eq!(read(&target), b"newer server");
    if cfg!(windows) {
        assert!(old.exists(), "the running image cannot be removed");
        assert_eq!(cleanup_stale(&ctx, &target), 1, "only the free slot goes");
    }

    let _ = first.kill();
    let _ = first.wait();
    cleanup_stale(&ctx, &target);
    assert!(!old.exists());
    let leftovers: Vec<_> = std::fs::read_dir(&dir.0)
        .expect("list")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect();
    assert_eq!(
        leftovers,
        [std::ffi::OsString::from(crate::binary_name("timbre"))]
    );
}
