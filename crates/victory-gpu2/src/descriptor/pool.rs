//! A few threads of the diff worker's own (see [`Pool`]).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// A few threads of the diff worker's own, kept for the run (a thread made
/// per sync costs tens of microseconds under Wine, at some 20 syncs a frame).
/// The caller works too and returns when every job is done.
pub(crate) struct Pool {
    state: Mutex<State>,
    wake: Condvar,
    idle: Condvar,
    /// One job set at a time.
    one: Mutex<()>,
    /// Times the helpers were woken (job sets of more than one job).
    wakes: std::sync::atomic::AtomicU64,
}

struct State {
    job: Option<Job>,
    generation: u64,
    active: usize,
}

#[derive(Clone)]
struct Job {
    /// Lives until `run` returns (it waits for every helper to let go).
    f: *const (dyn Fn(usize) + Sync),
    next: Arc<AtomicUsize>,
    n: usize,
}

// SAFETY: `f` is used only between `run`'s start and its wait for `active == 0`.
unsafe impl Send for Job {}

/// Times the pool's helpers were woken (job sets of more than one job), since the start.
pub(crate) fn wakes() -> u64 {
    pool().wakes.load(Ordering::Relaxed)
}

pub(crate) fn pool() -> &'static Pool {
    static POOL: std::sync::OnceLock<&'static Pool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let p: &'static Pool = Box::leak(Box::new(Pool {
            state: Mutex::new(State { job: None, generation: 0, active: 0 }),
            wake: Condvar::new(),
            idle: Condvar::new(),
            one: Mutex::new(()),
            wakes: std::sync::atomic::AtomicU64::new(0),
        }));
        let helpers = std::env::var("VICTORY_HEAP_SYNC_THREADS").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(7).min(15);
        for i in 0..helpers {
            let _ = std::thread::Builder::new().name(format!("victory-heap-sync-{i}")).spawn(move || p.helper());
        }
        p
    })
}

impl Pool {
    fn helper(&self) {
        let mut seen = 0;
        loop {
            let job = {
                let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if s.generation != seen
                        && let Some(job) = s.job.clone()
                    {
                        seen = s.generation;
                        s.active += 1;
                        break job;
                    }
                    s = self.wake.wait(s).unwrap_or_else(|e| e.into_inner());
                }
            };
            // SAFETY: see `Job::f`.
            let f = unsafe { &*job.f };
            loop {
                let i = job.next.fetch_add(1, Ordering::AcqRel);
                if i >= job.n {
                    break;
                }
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(i)));
            }
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            s.active -= 1;
            if s.active == 0 {
                self.idle.notify_all();
            }
        }
    }

    /// Runs `f(0..n)` on the helpers and the caller; returns when all are done.
    pub(crate) fn run(&self, n: usize, f: &(dyn Fn(usize) + Sync)) {
        if n <= 1 {
            for i in 0..n {
                f(i);
            }
            return;
        }
        let _one = self.one.lock().unwrap_or_else(|e| e.into_inner());
        self.wakes.fetch_add(1, Ordering::Relaxed);
        let next = Arc::new(AtomicUsize::new(0));
        {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: the lifetime is erased; `run` waits below until no
            // helper holds `f` before it returns.
            let f: *const (dyn Fn(usize) + Sync) = unsafe { std::mem::transmute::<&(dyn Fn(usize) + Sync), &'static (dyn Fn(usize) + Sync)>(f) };
            s.job = Some(Job { f, next: next.clone(), n });
            s.generation += 1;
        }
        self.wake.notify_all();
        // A panic in a job of the caller's must not let `run` return while a
        // helper still holds `f` (and what it borrows): it is caught, the
        // other jobs are done and the helpers waited for, and only then is
        // it raised again.
        let mut panic = None;
        loop {
            let i = next.fetch_add(1, Ordering::AcqRel);
            if i >= n {
                break;
            }
            if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(i))) {
                panic.get_or_insert(e);
            }
        }
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.job = None;
        while s.active > 0 {
            s = self.idle.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        drop(s);
        if let Some(e) = panic {
            std::panic::resume_unwind(e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pool of its own, with no helpers (the caller does every job).
    fn alone() -> Pool {
        Pool {
            state: Mutex::new(State { job: None, generation: 0, active: 0 }),
            wake: Condvar::new(),
            idle: Condvar::new(),
            one: Mutex::new(()),
            wakes: std::sync::atomic::AtomicU64::new(0),
        }
    }

    #[test]
    fn the_pool_runs_every_job_once() {
        for n in [0usize, 1, 2, 7, 1000] {
            let hits: Vec<AtomicUsize> = (0..n).map(|_| AtomicUsize::new(0)).collect();
            pool().run(n, &|i| {
                hits[i].fetch_add(1, Ordering::Relaxed);
            });
            assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1), "n {n}");
        }
    }

    /// One wake a job set, none for a single job.
    #[test]
    fn a_job_set_is_one_wake_and_a_single_job_none() {
        let p = alone();
        let n = AtomicUsize::new(0);
        p.run(1, &|_| {
            n.fetch_add(1, Ordering::Relaxed);
        });
        p.run(0, &|_| {
            n.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(n.load(Ordering::Relaxed), 1);
        assert_eq!(p.wakes.load(Ordering::Relaxed), 0);
        // (No helper threads on this pool: the caller does every job itself.)
        p.run(300, &|_| {
            n.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(n.load(Ordering::Relaxed), 301);
        assert_eq!(p.wakes.load(Ordering::Relaxed), 1, "the set of 300 woke the helpers once");
    }

    /// A panic in one of the caller's jobs: every other job still runs, the
    /// helpers are waited for, and the panic is the caller's afterwards.
    #[test]
    fn a_panicking_job_does_not_end_the_round_early() {
        let hits: Vec<AtomicUsize> = (0..500).map(|_| AtomicUsize::new(0)).collect();
        let p = alone();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            p.run(500, &|i| {
                hits[i].fetch_add(1, Ordering::Relaxed);
                if i == 3 {
                    panic!("job 3");
                }
            });
        }));
        assert!(r.is_err(), "raised again");
        assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1), "every job ran once");
        assert_eq!(p.state.lock().unwrap().active, 0);
    }
}
