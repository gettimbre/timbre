//! Plugin process configuration, launcher trait, OS `tokio::process::Command`
//! launcher with SHA-256 pinning, and exponential backoff calculation.

use crate::checksum::verify_binary_sha256;
use crate::credit::CANCEL_GRACE_PERIOD;
use crate::failures::PluginFailure;
use crate::rpc::CredentialsCallback;
use std::fmt;
use std::path::PathBuf;
#[cfg(not(windows))]
use std::process::Stdio;
use std::time::Duration;
use timbre_kernel::{BoxFuture, Fallible};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::{Child, Command};

/// Type-erased async reader for plugin `stdout` or `stderr`.
pub type BoxAsyncRead = Box<dyn AsyncRead + Unpin + Send + 'static>;
/// Type-erased async writer for plugin `stdin`.
pub type BoxAsyncWrite = Box<dyn AsyncWrite + Unpin + Send + 'static>;

/// Configuration for one supervised out-of-process provider plugin.
#[derive(Clone)]
pub struct PluginConfig {
    /// Path to the plugin executable binary.
    pub binary: PathBuf,
    /// Required 64-character hex SHA-256 digest pinning `binary`.
    pub sha256: String,
    /// Optional expected `provider_id` verified during `HELLO`.
    pub expected_provider_id: Option<String>,
    /// Command-line arguments passed to the plugin process.
    pub args: Vec<String>,
    /// Extra environment variables passed to the plugin process.
    pub env: Vec<(String, String)>,
    /// Timeout for the initial `HELLO` handshake (default 15s).
    pub handshake_timeout: Duration,
    /// Interval between background `PING` probes (default 10s).
    pub ping_interval: Duration,
    /// Wait ceiling for a matching `PONG` before killing the plugin (default 30s).
    pub pong_timeout: Duration,
    /// Initial exponential restart backoff (default 1s).
    pub backoff_base: Duration,
    /// Maximum exponential restart backoff cap (default 60s).
    pub backoff_max: Duration,
    /// Sliding window over which crashes are counted (default 5 minutes).
    pub crash_window: Duration,
    /// Crash count within `crash_window` that trips `ProviderHealth::Failed` (default 5).
    pub max_crashes_in_window: usize,
    /// Grace duration after `CANCEL` during which late `DATA` frames are dropped (default 5s).
    pub cancel_grace: Duration,
    /// Optional host hook for plugin-initiated `CREDENTIALS_UPDATED` frames.
    pub credentials_hook: Option<CredentialsCallback>,
}

impl PluginConfig {
    /// Construct a configuration using all `timbre-provider-v1` production defaults.
    pub fn new(binary: impl Into<PathBuf>, sha256: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            sha256: sha256.into(),
            expected_provider_id: None,
            args: Vec::new(),
            env: Vec::new(),
            handshake_timeout: Duration::from_secs(15),
            ping_interval: Duration::from_secs(10),
            pong_timeout: Duration::from_secs(30),
            backoff_base: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            crash_window: Duration::from_secs(300),
            max_crashes_in_window: 5,
            cancel_grace: CANCEL_GRACE_PERIOD,
            credentials_hook: None,
        }
    }
}

impl fmt::Debug for PluginConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginConfig")
            .field("binary", &self.binary)
            .field("sha256", &self.sha256)
            .field("expected_provider_id", &self.expected_provider_id)
            .field("args", &self.args)
            .field("env_count", &self.env.len())
            .field("handshake_timeout", &self.handshake_timeout)
            .field("ping_interval", &self.ping_interval)
            .field("pong_timeout", &self.pong_timeout)
            .field("backoff_base", &self.backoff_base)
            .field("backoff_max", &self.backoff_max)
            .field("crash_window", &self.crash_window)
            .field("max_crashes_in_window", &self.max_crashes_in_window)
            .field("cancel_grace", &self.cancel_grace)
            .field("has_credentials_hook", &self.credentials_hook.is_some())
            .finish()
    }
}

/// Exit status reported when a plugin child process terminates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildExit {
    /// Process exit code, when the process exited normally.
    pub code: Option<i32>,
    /// Unix terminating signal number, when killed by a signal.
    pub signal: Option<i32>,
}

impl ChildExit {
    fn from_status(status: std::process::ExitStatus) -> Self {
        #[cfg(unix)]
        let signal = {
            use std::os::unix::process::ExitStatusExt as _;
            status.signal()
        };
        #[cfg(not(unix))]
        let signal = None;
        Self {
            code: status.code(),
            signal,
        }
    }

    /// Compact human-readable label (`code=1`, `signal=9`, or `unknown`).
    #[must_use]
    pub fn describe(self) -> String {
        match (self.code, self.signal) {
            (Some(code), _) => format!("code={code}"),
            (None, Some(sig)) => format!("signal={sig}"),
            (None, None) => "unknown".to_owned(),
        }
    }
}

/// Lifecycle handle for one running plugin child process (real OS child or test double).
pub trait ChildHandle: Send + Sync + 'static {
    /// Forcefully terminate and reap the child process (`kill` + `wait`).
    fn kill_and_wait(self: Box<Self>) -> BoxFuture<()>;

    /// Reap the child process, preserving its natural exit status when it
    /// already exited before falling back to a forced kill.
    fn reap(self: Box<Self>) -> BoxFuture<Option<ChildExit>> {
        Box::pin(async move {
            self.kill_and_wait().await;
            None
        })
    }
}

/// Connected stdio pipes and process handle returned by a [`PluginLauncher`].
pub struct SpawnedPlugin {
    /// Host-to-plugin `stdin` pipe.
    pub stdin: BoxAsyncWrite,
    /// Plugin-to-host `stdout` pipe.
    pub stdout: BoxAsyncRead,
    /// Optional plugin `stderr` pipe drained by the host.
    pub stderr: Option<BoxAsyncRead>,
    /// Process handle used to kill and reap the child.
    pub child: Box<dyn ChildHandle>,
}

/// Spawns one instance of a plugin process.
///
/// Production code uses [`CommandLauncher`], which verifies the binary's
/// SHA-256 digest before spawning via `tokio::process::Command`; tests may
/// supply an in-memory duplex implementation.
pub trait PluginLauncher: Send + Sync + 'static {
    /// Verify integrity and launch one plugin process.
    fn spawn(&self, config: &PluginConfig) -> BoxFuture<Fallible<SpawnedPlugin>>;
}

struct OsChildHandle(Child);

impl ChildHandle for OsChildHandle {
    fn kill_and_wait(mut self: Box<Self>) -> BoxFuture<()> {
        Box::pin(async move {
            let _ = self.0.kill().await;
            let _ = self.0.wait().await;
        })
    }

    fn reap(mut self: Box<Self>) -> BoxFuture<Option<ChildExit>> {
        Box::pin(async move {
            if let Ok(Some(status)) = self.0.try_wait() {
                return Some(ChildExit::from_status(status));
            }
            if let Ok(Ok(status)) =
                tokio::time::timeout(Duration::from_millis(150), self.0.wait()).await
            {
                return Some(ChildExit::from_status(status));
            }
            let _ = self.0.kill().await;
            self.0.wait().await.ok().map(ChildExit::from_status)
        })
    }
}

/// Minimal allowlist of non-secret OS environment variables inherited by
/// spawned plugin processes after `Command::env_clear()`.
#[cfg(windows)]
const ALLOWED_BASE_ENV: &[&str] = &[
    "PATH",
    "SYSTEMROOT",
    "WINDIR",
    "TEMP",
    "TMP",
    "PATHEXT",
    "COMSPEC",
];

/// Minimal allowlist of non-secret OS environment variables inherited by
/// spawned plugin processes after `Command::env_clear()`.
#[cfg(not(windows))]
const ALLOWED_BASE_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

/// Collect the minimal non-secret base environment forwarded to plugin
/// processes so host secrets (such as `TIMBRE_*`) are never inherited.
pub fn sanitized_base_env() -> Vec<(String, String)> {
    ALLOWED_BASE_ENV
        .iter()
        .filter_map(|&key| std::env::var(key).ok().map(|val| (key.to_owned(), val)))
        .collect()
}

/// Production launcher that verifies SHA-256 binary pinning and spawns the
/// plugin with a cleared allowlisted environment, piped `stdin`/`stdout`/`stderr`,
/// and `kill_on_drop(true)`.
#[derive(Clone, Copy, Debug, Default)]
pub struct CommandLauncher;

impl PluginLauncher for CommandLauncher {
    fn spawn(&self, config: &PluginConfig) -> BoxFuture<Fallible<SpawnedPlugin>> {
        let binary = config.binary.clone();
        let sha256 = config.sha256.clone();
        let args = config.args.clone();
        let env = config.env.clone();
        Box::pin(async move {
            verify_binary_sha256(&binary, &sha256).await?;
            let mut cmd = Command::new(&binary);
            cmd.env_clear()
                .envs(sanitized_base_env())
                .envs(env.iter().map(|(k, v)| (k, v)))
                .args(&args)
                .kill_on_drop(true);
            #[cfg(windows)]
            let host = {
                let (host, child) = super::pipes::open().await.map_err(|err| {
                    PluginFailure::SpawnFailed {
                        reason: format!("failed to open plugin pipes: {err}"),
                    }
                    .boxed()
                })?;
                cmd.stdin(child.stdin)
                    .stdout(child.stdout)
                    .stderr(child.stderr);
                host
            };
            #[cfg(not(windows))]
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let child = cmd.spawn().map_err(|err| {
                PluginFailure::SpawnFailed {
                    reason: format!("failed to spawn {}: {err}", binary.display()),
                }
                .boxed()
            })?;
            // The command holds the parent's copies of the child's pipe ends;
            // the plugin's exit reads as end of file only once they are closed.
            drop(cmd);
            #[cfg(windows)]
            return Ok(SpawnedPlugin {
                stdin: Box::new(host.stdin),
                stdout: Box::new(host.stdout),
                stderr: Some(Box::new(host.stderr)),
                child: Box::new(OsChildHandle(child)),
            });
            #[cfg(not(windows))]
            {
                let mut child = child;
                let stdin = child.stdin.take().ok_or_else(|| {
                    PluginFailure::SpawnFailed {
                        reason: "spawned child missing piped stdin".to_owned(),
                    }
                    .boxed()
                })?;
                let stdout = child.stdout.take().ok_or_else(|| {
                    PluginFailure::SpawnFailed {
                        reason: "spawned child missing piped stdout".to_owned(),
                    }
                    .boxed()
                })?;
                let stderr = child.stderr.take();
                Ok(SpawnedPlugin {
                    stdin: Box::new(stdin),
                    stdout: Box::new(stdout),
                    stderr: stderr.map(|s| Box::new(s) as BoxAsyncRead),
                    child: Box::new(OsChildHandle(child)),
                })
            }
        })
    }
}

/// Compute exponential restart backoff `min(base * 2^attempt, max)` without overflow.
pub fn backoff_for_attempt(base: Duration, max: Duration, attempt: u32) -> Duration {
    let shift = attempt.min(30);
    let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    base.saturating_mul(factor).min(max)
}
