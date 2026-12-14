//! Plugin stdio over overlapped named pipes on Windows.
//!
//! tokio drives the anonymous pipes of `Stdio::piped()` through its blocking
//! pool on Windows, so every open pipe parks one thread for the plugin's
//! whole life and every write hops through another. Overlapped pipes are
//! driven by the reactor instead. Each pipe is created the way std creates
//! its own anonymous pipes: first instance only, a single instance, remote
//! clients refused, and the child's end opened at once.

use std::hash::{BuildHasher, RandomState};
use std::io;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

/// The host's ends, connected.
pub(super) struct HostEnds {
    pub(super) stdin: NamedPipeServer,
    pub(super) stdout: NamedPipeServer,
    pub(super) stderr: NamedPipeServer,
}

/// The child's ends, handed to the command as its stdio.
pub(super) struct ChildEnds {
    pub(super) stdin: Stdio,
    pub(super) stdout: Stdio,
    pub(super) stderr: Stdio,
}

pub(super) async fn open() -> io::Result<(HostEnds, ChildEnds)> {
    let (stdin, child_stdin) = pipe(true).await?;
    let (stdout, child_stdout) = pipe(false).await?;
    let (stderr, child_stderr) = pipe(false).await?;
    Ok((
        HostEnds {
            stdin,
            stdout,
            stderr,
        },
        ChildEnds {
            stdin: child_stdin,
            stdout: child_stdout,
            stderr: child_stderr,
        },
    ))
}

async fn pipe(to_child: bool) -> io::Result<(NamedPipeServer, Stdio)> {
    let name = unique_name();
    let host = ServerOptions::new()
        .first_pipe_instance(true)
        .max_instances(1)
        .reject_remote_clients(true)
        .access_inbound(!to_child)
        .access_outbound(to_child)
        .create(&name)?;
    let child = std::fs::OpenOptions::new()
        .read(to_child)
        .write(!to_child)
        .open(&name)?;
    host.connect().await?;
    Ok((host, Stdio::from(child)))
}

fn unique_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    let salt = RandomState::new().hash_one(serial);
    format!(
        r"\\.\pipe\timbre-plugin-{}-{serial}-{salt:016x}",
        std::process::id()
    )
}

#[cfg(test)]
mod tests {
    use super::super::{CommandLauncher, PluginConfig, PluginLauncher};
    use crate::checksum::{encode_hex, hash_file_sync};
    use std::path::PathBuf;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // A plugin must read what the host writes, the host must read what the
    // plugin prints, and the plugin's exit must end both streams; a parent
    // copy of a child end left open would hang the reader forever.
    #[test]
    fn a_launched_process_talks_over_its_pipes_and_its_exit_ends_them() {
        let system = std::env::var_os("SystemRoot").expect("Windows names its system root");
        let echo = PathBuf::from(system).join("System32").join("findstr.exe");
        let pin = encode_hex(&hash_file_sync(&echo).expect("the system binary is readable"));
        let mut config = PluginConfig::new(&echo, pin);
        config.args = vec!["/R".to_owned(), "^".to_owned()];
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("the tokio runtime starts");
        runtime.block_on(async {
            let mut spawned = CommandLauncher
                .spawn(&config)
                .await
                .expect("the process starts");
            spawned
                .stdin
                .write_all(b"first\r\nsecond\r\n")
                .await
                .expect("the host writes");
            drop(spawned.stdin);
            let mut printed = String::new();
            tokio::time::timeout(
                Duration::from_secs(10),
                spawned.stdout.read_to_string(&mut printed),
            )
            .await
            .expect("stdout ends when the process exits")
            .expect("stdout reads");
            assert_eq!(printed, "first\r\nsecond\r\n");
            let mut errors = String::new();
            let mut stderr = spawned.stderr.expect("stderr is piped");
            tokio::time::timeout(Duration::from_secs(10), stderr.read_to_string(&mut errors))
                .await
                .expect("stderr ends when the process exits")
                .expect("stderr reads");
            assert_eq!(errors, "");
            spawned.child.kill_and_wait().await;
        });
    }
}
