//! Single background scheduler for catalogue-adjacent work: link repair and the
//! Store / Scoop / Chocolatey shelf refreshes.
//!
//! Every job used to get its own thread the moment startup finished, so a cold
//! start fired the repair probe and three shelf fetches at the same instant.
//! They now share one priority queue with a fixed ceiling on concurrent jobs:
//! the first paint is already done before anything here runs, and the next
//! round of network work waits for a free slot.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, OnceLock};

/// Most background jobs allowed to run at the same time.
pub const MAX_PARALLEL: usize = 2;

type Job = Box<dyn FnOnce() + Send + 'static>;

/// Lower number runs first.
pub mod priority {
    /// Verify download links, keeping the catalog honest.
    pub const REPAIR: u8 = 0;
    /// Store shelf is the fastest to warm and feeds the landing page.
    pub const STORE: u8 = 1;
    /// Scoop needs one archive download.
    pub const SCOOP: u8 = 2;
    /// Chocolatey is ~220 probes; slowest, so it goes last.
    pub const CHOCO: u8 = 3;
}

struct State {
    queue: VecDeque<(u8, Job)>,
}

static STATE: OnceLock<(Mutex<State>, Condvar)> = OnceLock::new();

fn state() -> &'static (Mutex<State>, Condvar) {
    STATE.get_or_init(|| {
        (
            Mutex::new(State {
                queue: VecDeque::new(),
            }),
            Condvar::new(),
        )
    })
}

fn ensure_workers() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        for i in 0..MAX_PARALLEL {
            let spawned = std::thread::Builder::new()
                .name(format!("allstore-bg-{i}"))
                .spawn(worker);
            if let Err(e) = spawned {
                crate::net::warn(&format!("SCHED worker spawn failed: {e}"));
            }
        }
    });
}

fn worker() {
    let (lock, cv) = state();
    loop {
        let job = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while guard.queue.is_empty() {
                guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            // Stable priority pop: lowest number first, FIFO within a class.
            let idx = guard
                .queue
                .iter()
                .enumerate()
                .min_by_key(|(i, (prio, _))| (*prio, *i))
                .map(|(i, _)| i)
                .unwrap_or(0);
            guard.queue.remove(idx).map(|(_, job)| job)
        };
        if let Some(job) = job {
            // A panicking job must not take its worker slot with it: with only
            // two slots, two panics would stop the whole background queue for
            // the rest of the session.
            let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            if panicked.is_err() {
                crate::net::error("SCHED job panicked; worker slot reclaimed");
            }
        }
    }
}

/// Queue a background job. `priority` is one of [`priority`]'s constants.
pub fn submit(priority: u8, job: impl FnOnce() + Send + 'static) {
    ensure_workers();
    let (lock, cv) = state();
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    guard.queue.push_back((priority, Box::new(job)));
    cv.notify_one();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn a_job_runs_and_priority_picks_the_cheapest_next() {
        // Pure selection rule: lower number first, FIFO inside a class.
        let mut q: VecDeque<(u8, ())> = VecDeque::new();
        q.push_back((priority::CHOCO, ()));
        q.push_back((priority::REPAIR, ()));
        q.push_back((priority::SCOOP, ()));
        let idx = q
            .iter()
            .enumerate()
            .min_by_key(|(i, (prio, _))| (*prio, *i))
            .map(|(i, _)| i)
            .unwrap();
        assert_eq!(idx, 1, "repair outranks shelf jobs");

        let (tx, rx) = mpsc::channel();
        submit(priority::STORE, move || {
            let _ = tx.send(42);
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).expect("job ran"),
            42
        );
    }

    #[test]
    fn panicking_jobs_do_not_consume_the_worker_slots() {
        // Fill every slot with a job that panics, then prove a later job still
        // runs: without catch_unwind both workers would be gone for good.
        let (done_tx, done_rx) = mpsc::channel::<()>();
        for _ in 0..MAX_PARALLEL {
            let tx = done_tx.clone();
            submit(priority::REPAIR, move || {
                let _ = tx.send(());
                panic!("intentional test panic");
            });
        }
        for _ in 0..MAX_PARALLEL {
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("panic job started");
        }
        // Give both workers a moment to unwind into the next loop iteration.
        std::thread::sleep(Duration::from_millis(50));
        let (tx, rx) = mpsc::channel();
        submit(priority::STORE, move || {
            let _ = tx.send(9u8);
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5))
                .expect("queued job ran after panics"),
            9
        );
    }

    #[test]
    fn at_most_the_parallel_cap_runs_at_once() {
        // Occupy every slot, then prove a further job waits for one to end.
        let (started_tx, started_rx) = mpsc::channel::<u8>();
        let mut releases = Vec::new();
        for i in 0..MAX_PARALLEL {
            let (release_tx, release_rx) = mpsc::channel::<()>();
            releases.push(release_tx);
            let tx = started_tx.clone();
            submit(priority::REPAIR, move || {
                let _ = tx.send(i as u8);
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            });
        }
        for _ in 0..MAX_PARALLEL {
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("slot occupied");
        }
        let (third_tx, third_rx) = mpsc::channel();
        submit(priority::CHOCO, move || {
            let _ = third_tx.send(());
        });
        assert!(
            third_rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "a third job must wait while every slot is busy"
        );
        // Releasing the running jobs lets the queued one through.
        for tx in &releases {
            let _ = tx.send(());
        }
        third_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("queued job ran once a slot freed up");
    }
}
