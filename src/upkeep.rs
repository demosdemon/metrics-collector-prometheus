use std::sync::mpsc::{sync_channel, SyncSender};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::CollectorHandle;

/// Stops the background upkeep thread when dropped.
///
/// # Blocking in `Drop`
///
/// Dropping the guard signals the thread and **joins** it. The join is brief —
/// the thread parks in `recv_timeout` and wakes on the signal rather than
/// sleeping out the interval — but it is still a blocking call. Dropping a
/// guard on an async runtime's worker stalls that worker until the join
/// completes.
///
/// For a guard held for the process lifetime, or owned by synchronous code,
/// `Drop` is the right default. To tear down from an async context, call
/// [`shutdown`](Self::shutdown) inside `spawn_blocking` instead.
#[derive(Debug)]
pub struct UpkeepGuard {
    stop: Option<SyncSender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl UpkeepGuard {
    /// Stops the thread and waits for it to exit.
    ///
    /// Identical to dropping the guard, but callable from a context where the
    /// blocking join can be moved off the current thread.
    pub fn shutdown(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        // Dropping the sender disconnects the channel, which wakes recv_timeout
        // immediately whether or not the send succeeds.
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            // A panic inside the upkeep thread is not re-raised here: joining
            // an already-unwound thread returns `Err`, and propagating that
            // via `.unwrap()` during `Drop` would risk a double panic if this
            // guard is itself being dropped while unwinding. The upkeep
            // thread only ever calls `CollectorHandle::run_upkeep`, so a
            // panic there is a bug worth surfacing -- but surfacing it by
            // aborting the *caller's* unwind is worse than losing it.
            let _ = thread.join();
        }
    }
}

impl Drop for UpkeepGuard {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

pub(crate) fn spawn(handle: CollectorHandle, interval: Duration) -> UpkeepGuard {
    let (stop, rx) = sync_channel::<()>(1);
    let thread = std::thread::Builder::new()
        .name("metrics-upkeep".to_owned())
        .spawn(move || loop {
            // Timeout => interval elapsed, run upkeep. Disconnected => the
            // guard was dropped, exit.
            match rx.recv_timeout(interval) {
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => handle.run_upkeep(),
                _ => return,
            }
        })
        .expect("failed to spawn upkeep thread");

    UpkeepGuard { stop: Some(stop), thread: Some(thread) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn upkeep_guard_stops_the_thread_promptly() {
        use std::time::{Duration, Instant};

        let recorder = crate::PrometheusCollectorBuilder::new().build();
        let handle = recorder.handle();

        // A long interval: if shutdown waited out the sleep, this would take an
        // hour. recv_timeout wakes on the signal instead.
        let guard = handle.spawn_upkeep(Duration::from_secs(3600));
        let start = Instant::now();
        guard.shutdown();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "shutdown must not wait out the interval"
        );
    }

    #[test]
    fn dropping_the_guard_also_stops_the_thread() {
        use std::time::Duration;

        let recorder = crate::PrometheusCollectorBuilder::new().build();
        let handle = recorder.handle();
        let start = std::time::Instant::now();
        drop(handle.spawn_upkeep(Duration::from_secs(3600)));
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
