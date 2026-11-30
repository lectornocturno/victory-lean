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

/// Times the helpers were woken (job sets of more than one job), since the start.
pub(crate) static WAKES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn pool() -> &'static Pool {
    static POOL: std::sync::OnceLock<&'static Pool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let p: &'static Pool = Box::leak(Box::new(Pool {
            state: Mutex::new(State { job: None, generation: 0, active: 0 }),
            wake: Condvar::new(),
            idle: Condvar::new(),
            one: Mutex::new(()),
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
        WAKES.fetch_add(1, Ordering::Relaxed);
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
        loop {
            let i = next.fetch_add(1, Ordering::AcqRel);
            if i >= n {
                break;
            }
            f(i);
        }
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.job = None;
        while s.active > 0 {
            s = self.idle.wait(s).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
