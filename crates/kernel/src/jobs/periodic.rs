use super::run_periodic;
use crate::future::BoxFuture;
use crate::log::LogEvent;
use crate::{Ctx, Fallible, LogFilter, Logger, Registry, Runtime, ThreadRuntime};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const FAILED: LogEvent = LogEvent::new("kernel.periodic_failed");

/// Threads for spawned and blocking work, a timer that never fires, and a
/// count of blocking closures still running.
#[derive(Default)]
struct NoTimer {
    threads: ThreadRuntime,
    in_flight: Arc<AtomicUsize>,
}

impl Runtime for NoTimer {
    fn spawn(&self, task: BoxFuture<()>) {
        self.threads.spawn(task);
    }

    fn run_blocking(&self, work: Box<dyn FnOnce() + Send>) -> BoxFuture<()> {
        let in_flight = Arc::clone(&self.in_flight);
        in_flight.fetch_add(1, Ordering::SeqCst);
        self.threads.run_blocking(Box::new(move || {
            work();
            in_flight.fetch_sub(1, Ordering::SeqCst);
        }))
    }

    fn sleep(&self, _: Duration) -> BoxFuture<()> {
        Box::pin(std::future::pending())
    }

    fn shutdown(&self) -> BoxFuture<()> {
        self.threads.shutdown()
    }
}

fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

static PASSES: AtomicUsize = AtomicUsize::new(0);

#[expect(
    clippy::unnecessary_wraps,
    reason = "run_periodic takes a pass that may fail"
)]
fn pass(_: &Ctx) -> Fallible {
    PASSES.fetch_add(1, Ordering::SeqCst);
    Ok(())
}

// Every periodic job used to park a blocking thread for its whole life,
// waking ten times a second to look at the stop flag.
#[test]
fn a_waiting_periodic_job_holds_no_thread_and_ends_on_the_stop_signal() {
    let runtime = Arc::new(NoTimer::default());
    let kernel = Registry::new().finish(
        Logger::stdout(LogFilter::default()),
        Arc::clone(&runtime) as Arc<dyn Runtime>,
    );
    let ctx = Ctx::root(&kernel);
    let (ended, outcome) = mpsc::channel();
    std::thread::spawn(move || {
        let result = crate::block_on(run_periodic(
            &ctx,
            Duration::ZERO,
            Duration::from_secs(3_600),
            FAILED,
            pass,
        ));
        ended.send(result.is_ok()).ok();
    });
    until("the first pass runs at once", || {
        PASSES.load(Ordering::SeqCst) == 1
    });
    until("no blocking work is held while waiting", || {
        runtime.in_flight.load(Ordering::SeqCst) == 0
    });
    runtime.threads.trigger_shutdown();
    let ok = outcome
        .recv_timeout(Duration::from_secs(5))
        .expect("the stop signal ends the wait");
    assert!(ok, "a stopped job ends without a failure");
    assert_eq!(
        PASSES.load(Ordering::SeqCst),
        1,
        "no pass runs after the stop"
    );
}
