//! The tokio-backed runtime the serving binary runs on.
//!
//! The kernel's `ThreadRuntime` gives every task its own thread, which is
//! right for a CLI command and wrong for a server holding many idle
//! connections. This crate supplies the multi-threaded tokio executor as the
//! same `Runtime` contract, plus the OS shutdown signal, so everything else
//! in the tree stays executor-agnostic.

#![warn(missing_docs)]

use std::sync::Arc;
use std::time::Duration;
use timbre_kernel::{BoxFuture, Runtime};
use tokio::sync::watch;

/// The kernel `Runtime` on tokio's multi-threaded executor.
///
/// One instance backs the whole process: `spawn` schedules tasks on it,
/// `run_blocking` moves closures to tokio's blocking pool, and `shutdown`
/// resolves on the first Ctrl-C / SIGINT / SIGTERM or on an explicit
/// [`TokioRuntime::trigger_shutdown`]. A waiter that arrives after the
/// signal still resolves immediately.
pub struct TokioRuntime {
    handle: tokio::runtime::Handle,
    stopping: watch::Receiver<bool>,
    // Held so the channel never closes while the runtime lives.
    stop: watch::Sender<bool>,
}

impl TokioRuntime {
    /// Build the runtime and start the OS signal listeners. Must be called
    /// from inside a tokio runtime context, e.g. from within
    /// [`TokioRuntime::block_on`].
    #[must_use]
    pub fn current() -> Arc<Self> {
        let (stop, stopping) = watch::channel(false);
        let listening = stop.clone();
        tokio::spawn(async move {
            // `ctrl_c` covers Ctrl-C on Windows and SIGINT on Unix; SIGTERM
            // arrives through the unix-only listener below.
            let interrupted = tokio::signal::ctrl_c();
            #[cfg(unix)]
            let terminated = sigterm();
            #[cfg(not(unix))]
            let terminated = std::future::pending::<()>();
            tokio::select! {
                _ = interrupted => {}
                () = terminated => {}
            }
            // A failed send means `trigger_shutdown` already stopped us.
            let _ = listening.send(true);
        });
        Arc::new(TokioRuntime {
            handle: tokio::runtime::Handle::current(),
            stopping,
            stop,
        })
    }

    /// Resolve every outstanding (and every later) `shutdown` wait now.
    pub fn trigger_shutdown(&self) {
        // The sender lives in `self`, so its receiving half cannot be gone.
        let _ = self.stop.send(true);
    }

    /// Trigger graceful shutdown as soon as standard input reaches EOF or errors.
    ///
    /// Uses a detached OS thread rather than tokio's blocking pool so an open
    /// pipe never delays runtime teardown on Ctrl-C or SIGTERM.
    ///
    /// # Errors
    ///
    /// When the OS refuses to spawn the watcher thread.
    pub fn watch_stdin_eof(self: &Arc<Self>) -> Result<(), std::io::Error> {
        self.watch_reader_eof(std::io::stdin())
    }

    fn watch_reader_eof(
        self: &Arc<Self>,
        mut reader: impl std::io::Read + Send + 'static,
    ) -> Result<(), std::io::Error> {
        let runtime = Arc::clone(self);
        std::thread::Builder::new()
            .name("timbre-stdin-eof".to_owned())
            .spawn(move || {
                let mut buf = [0_u8; 64];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                runtime.trigger_shutdown();
            })?;
        Ok(())
    }

    /// Run `future` on a fresh multi-threaded tokio runtime with the
    /// default worker count, [`worker_threads`]`(0)`.
    ///
    /// # Errors
    ///
    /// When tokio cannot build the runtime, e.g. the process is out of
    /// threads.
    pub fn block_on<T>(future: impl Future<Output = T>) -> Result<T, std::io::Error> {
        Self::block_on_with(0, future)
    }

    /// Run `future` on a fresh multi-threaded tokio runtime with
    /// [`worker_threads`]`(configured)` workers. The binary's `main` uses
    /// this as its only entry into async code.
    ///
    /// # Errors
    ///
    /// When tokio cannot build the runtime, e.g. the process is out of
    /// threads.
    pub fn block_on_with<T>(
        configured: usize,
        future: impl Future<Output = T>,
    ) -> Result<T, std::io::Error> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(worker_threads(configured))
            .enable_all()
            .build()?;
        Ok(runtime.block_on(future))
    }
}

/// Upper bound on the automatic worker count.
///
/// Workers only accept connections and move bytes: SQLite, file reads and
/// transcoding run on the blocking pool. On a 32-core host four workers
/// served the same throughput and latency as one per core, while 2 fell
/// behind on four parallel transcodes.
pub const AUTO_WORKER_LIMIT: usize = 4;

/// The worker count for a configured value: the value itself, or for `0`
/// one per available core up to [`AUTO_WORKER_LIMIT`].
#[must_use]
pub fn worker_threads(configured: usize) -> usize {
    if configured > 0 {
        return configured;
    }
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(AUTO_WORKER_LIMIT)
}

#[cfg(unix)]
async fn sigterm() {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut stream) => {
            stream.recv().await;
        }
        // No listener for SIGTERM: Ctrl-C remains the stop path.
        Err(_) => std::future::pending::<()>().await,
    }
}

impl Runtime for TokioRuntime {
    fn spawn(&self, task: BoxFuture<()>) {
        self.handle.spawn(task);
    }

    fn run_blocking(&self, work: Box<dyn FnOnce() + Send>) -> BoxFuture<()> {
        let sent = self.handle.spawn_blocking(work);
        Box::pin(async move {
            // A panicked or cancelled closure still completes the awaiter:
            // the kernel contract is "resolved after the work ran", and the
            // panic itself is reported on the thread that caused it.
            let _ = sent.await;
        })
    }

    fn sleep(&self, duration: Duration) -> BoxFuture<()> {
        // `Sleep` binds to the timer of the runtime current at its creation;
        // callers may sit on a thread outside it.
        let _entered = self.handle.enter();
        Box::pin(tokio::time::sleep(duration))
    }

    fn shutdown(&self) -> BoxFuture<()> {
        let mut stopping = self.stopping.clone();
        Box::pin(async move {
            // Check before awaiting: a signal that fired earlier must not be
            // missed by a waiter that starts after it.
            while !*stopping.borrow_and_update() {
                // The sender lives until the runtime does; an error means it
                // is gone, which is as good as stopped.
                if stopping.changed().await.is_err() {
                    break;
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    // The kernel `Runtime` contract, proven against this executor: blocking
    // work resolves its awaiter with its effect visible, spawn runs, and
    // `shutdown` resolves on the trigger and again for a late waiter.
    #[test]
    fn the_tokio_runtime_honours_the_kernel_contract() {
        TokioRuntime::block_on(async {
            let runtime = TokioRuntime::current();
            let ran = Arc::new(AtomicBool::new(false));
            let marking = Arc::clone(&ran);
            runtime
                .run_blocking(Box::new(move || marking.store(true, Ordering::SeqCst)))
                .await;
            assert!(ran.load(Ordering::SeqCst), "the blocking closure ran");

            let spawned = Arc::new(AtomicBool::new(false));
            let marking = Arc::clone(&spawned);
            runtime.spawn(Box::pin(
                async move { marking.store(true, Ordering::SeqCst) },
            ));
            runtime.trigger_shutdown();
            runtime.shutdown().await;
            runtime.shutdown().await;
            // The spawned task was scheduled, not run inline: give the worker
            // a bounded number of yields before calling the contract broken.
            for _ in 0..1_000 {
                if spawned.load(Ordering::SeqCst) {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(spawned.load(Ordering::SeqCst), "the spawned task ran");
        })
        .expect("the tokio runtime starts");
    }

    // The executor once started one worker per core: 32 idle threads on a
    // 32-core host before a single request.
    #[test]
    fn the_worker_count_is_bounded_unless_configured() {
        let workers = |configured| {
            TokioRuntime::block_on_with(configured, async {
                tokio::runtime::Handle::current().metrics().num_workers()
            })
            .expect("the tokio runtime starts")
        };
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        assert_eq!(workers(0), cores.min(AUTO_WORKER_LIMIT));
        assert_eq!(workers(6), 6, "a configured count is used as given");
    }

    #[test]
    fn watch_reader_eof_triggers_shutdown_when_pipe_closes() {
        TokioRuntime::block_on(async {
            let runtime = TokioRuntime::current();
            runtime
                .watch_reader_eof(std::io::Cursor::new(b"ignore-bytes".to_vec()))
                .expect("watcher spawns");
            tokio::time::timeout(Duration::from_secs(5), runtime.shutdown())
                .await
                .expect("EOF resolves shutdown promptly");
        })
        .expect("the tokio runtime starts");
    }
}
