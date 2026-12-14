use super::{cleanup_stale, lock, replace_file};
use crate::failures::INSTALL_FAILED;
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

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.0)
            .expect("list")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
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
    assert_eq!(
        dir.names(),
        ["timbre.exe", "timbre.exe.lock", "timbre.exe.old"]
    );

    let replaced = replace_file(&ctx, &target, b"v4").expect("replaces");
    replaced.undo().expect("undo");
    assert_eq!(read(&target), b"v3");
}

#[test]
fn a_second_update_of_the_same_file_is_refused_and_touches_nothing() {
    let (ctx, _) = test_ctx();
    let dir = TempDir::new("swap-locked");
    let target = dir.0.join("timbre.exe");
    std::fs::write(&target, b"v1").expect("write");
    // The first updater, between staging its file and the swap.
    let held = lock(&target).expect("first updater");
    let staged = dir.0.join("timbre.exe.1-2-0.new");
    std::fs::write(&staged, b"half of v2").expect("write");

    let error = replace_file(&ctx, &target, b"v3").expect_err("refused while locked");
    assert_eq!(error.code(), INSTALL_FAILED);
    assert_eq!(cleanup_stale(&ctx, &target), 0, "cleanup waits as well");
    assert_eq!(read(&target), b"v1");
    assert_eq!(read(&staged), b"half of v2");

    drop(held);
    replace_file(&ctx, &target, b"v3").expect("free again");
    assert_eq!(read(&target), b"v3");
    assert_eq!(
        cleanup_stale(&ctx, &target),
        2,
        "the staged leftover and the .old"
    );
    assert_eq!(dir.names(), ["timbre.exe", "timbre.exe.lock"]);
}

#[test]
fn a_swap_interrupted_between_its_renames_is_repaired_from_the_newest_old() {
    let (ctx, _) = test_ctx();
    let dir = TempDir::new("swap-crash");
    let target = dir.0.join("provider-alpha.exe");
    // What a crash on Windows leaves: no target, the moved-aside file and
    // an older `.old` still there from the update before.
    let older = dir.0.join("provider-alpha.exe.1.old");
    std::fs::write(&older, b"v0").expect("write");
    let old = dir.0.join("provider-alpha.exe.old");
    std::fs::write(&old, b"v1").expect("write");
    let modified = std::fs::metadata(&older)
        .and_then(|meta| meta.modified())
        .expect("mtime");
    std::fs::File::options()
        .write(true)
        .open(&older)
        .and_then(|file| file.set_modified(modified - std::time::Duration::from_secs(60)))
        .expect("age the older copy");
    std::fs::write(dir.0.join("provider-alpha.exe.7-8-0.new"), b"v2").expect("write");

    cleanup_stale(&ctx, &target);
    assert_eq!(read(&target), b"v1");
    assert_eq!(
        dir.names(),
        ["provider-alpha.exe", "provider-alpha.exe.lock"]
    );

    std::fs::remove_file(&target).expect("remove");
    std::fs::write(&old, b"v1").expect("write");
    replace_file(&ctx, &target, b"v2").expect("an update repairs first");
    assert_eq!(read(&target), b"v2");
    assert_eq!(read(&old), b"v1");
}

#[test]
fn files_that_only_look_like_leftovers_are_kept() {
    let (ctx, _) = test_ctx();
    let dir = TempDir::new("swap-foreign");
    let target = dir.0.join("timbre");
    std::fs::write(&target, b"v1").expect("write");
    for name in ["timbre.notes.new", "timbre.old.txt", "timbre-x.old"] {
        std::fs::write(dir.0.join(name), b"keep").expect("write");
    }
    std::fs::write(dir.0.join("timbre.new"), b"stale").expect("write");
    assert_eq!(cleanup_stale(&ctx, &target), 1);
    assert_eq!(
        dir.names(),
        [
            "timbre",
            "timbre-x.old",
            "timbre.lock",
            "timbre.notes.new",
            "timbre.old.txt"
        ]
    );
}

#[cfg(unix)]
#[test]
fn the_replacement_keeps_the_owner_and_mode_of_the_file_it_replaces() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let (ctx, _) = test_ctx();
    let dir = TempDir::new("swap-owner");
    let target = dir.0.join("provider-alpha");
    std::fs::write(&target, b"v1").expect("write");
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o750)).expect("chmod");
    // Handing a file to another user takes root; elsewhere the mode is
    // what can be checked.
    let other = std::os::unix::fs::chown(&target, Some(65534), Some(65534)).is_ok();
    replace_file(&ctx, &target, b"v2").expect("replaces");
    let meta = std::fs::metadata(&target).expect("meta");
    assert_eq!(meta.permissions().mode() & 0o7777, 0o750);
    if other {
        assert_eq!((meta.uid(), meta.gid()), (65534, 65534));
    }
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
    let name = crate::binary_name("timbre");
    assert_eq!(dir.names(), [name.clone(), format!("{name}.lock")]);
}
