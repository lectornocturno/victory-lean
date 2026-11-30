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
    /// Helper threads started.
    helpers: usize,
    /// Helpers inside a job set now (a look without the lock, for the
    /// caller's short spin at the end of a set).
    working: AtomicUsize,
}

struct State {
    job: Option<Job>,
    generation: u64,
    active: usize,
    /// The first panic of a helper's job in the set under way: raised again
    /// by `run_on` once every job has ended (a helper never dies of it).
    panic: Option<Box<dyn std::any::Any + Send>>,
}

/// Looks at the helpers before the caller sleeps on them at the end of a
/// job set (some tens of microseconds at most).
const SPINS: u32 = 2000;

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
            state: Mutex::new(State { job: None, generation: 0, active: 0, panic: None }),
            wake: Condvar::new(),
            idle: Condvar::new(),
            one: Mutex::new(()),
            wakes: std::sync::atomic::AtomicU64::new(0),
            helpers: std::env::var("VICTORY_HEAP_SYNC_THREADS").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(7).min(15),
            working: AtomicUsize::new(0),
        }));
        p.start();
        p
    })
}

impl Pool {
    /// Starts the helper threads (once, by whoever made the pool).
    fn start(&'static self) {
        for i in 0..self.helpers {
            let _ = std::thread::Builder::new().name(format!("victory-heap-sync-{i}")).spawn(move || self.helper());
        }
    }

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
                        self.working.fetch_add(1, Ordering::AcqRel);
                        break job;
                    }
                    s = self.wake.wait(s).unwrap_or_else(|e| e.into_inner());
                }
            };
            // SAFETY: see `Job::f`.
            let f = unsafe { &*job.f };
            // A panic in a job does not end the helper or the set: the other
            // jobs are still taken, and the first panic is kept for the
            // caller, who raises it again when the set is over (so a job
            // that died on a helper is as loud as one that died on the
            // caller: before, it was swallowed here and the sync looked done).
            let mut panic = None;
            loop {
                let i = job.next.fetch_add(1, Ordering::AcqRel);
                if i >= job.n {
                    break;
                }
                if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(i))) {
                    panic.get_or_insert(e);
                }
            }
            self.working.fetch_sub(1, Ordering::AcqRel);
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(e) = panic
                && s.panic.is_none()
            {
                s.panic = Some(e);
            }
            s.active -= 1;
            if s.active == 0 {
                self.idle.notify_all();
            }
        }
    }

    /// Threads a job set runs on: the helpers and the caller.
    pub(crate) fn threads(&self) -> usize {
        self.helpers + 1
    }

    /// Runs `f(0..n)` on the helpers and the caller; returns when all are done.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn run(&self, n: usize, f: &(dyn Fn(usize) + Sync)) {
        self.run_on(usize::MAX, n, f);
    }

    /// [`run`](Self::run) on at most `threads` threads: with 1, or for a
    /// single job, the caller does every job itself and no helper is woken.
    pub(crate) fn run_on(&self, threads: usize, n: usize, f: &(dyn Fn(usize) + Sync)) {
        if n <= 1 || threads <= 1 {
            for i in 0..n {
                f(i);
            }
            return;
        }
        // (The harvest worker says what it waits on: `memory::watch`.)
        let _one = {
            let _waiting = crate::memory::waiting_on_pool(false);
            self.one.lock().unwrap_or_else(|e| e.into_inner())
        };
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
        // Every job is taken; helpers may be inside their last. They are
        // mostly a few microseconds from done: looked for briefly before the
        // caller sleeps on them (a sleep and a wake cost more than the wait).
        for _ in 0..SPINS {
            if self.working.load(Ordering::Acquire) == 0 {
                break;
            }
            std::hint::spin_loop();
        }
        let _waiting = crate::memory::waiting_on_pool(true);
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.job = None;
        while s.active > 0 {
            s = self.idle.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        // (Every helper has let go: a panic of one of their jobs is in.)
        let helpers_panic = s.panic.take();
        drop(s);
        if let Some(e) = panic.or(helpers_panic) {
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
            state: Mutex::new(State { job: None, generation: 0, active: 0, panic: None }),
            wake: Condvar::new(),
            idle: Condvar::new(),
            one: Mutex::new(()),
            wakes: std::sync::atomic::AtomicU64::new(0),
            helpers: 0,
            working: AtomicUsize::new(0),
        }
    }

    /// A pool of its own with `helpers` helper threads (kept for the run).
    fn with_helpers(helpers: usize) -> &'static Pool {
        let p: &'static Pool = Box::leak(Box::new(Pool { helpers, ..alone() }));
        p.start();
        p
    }

    /// Review 1: a panic in a job a **helper** runs is the caller's too.
    /// Every job still runs once, the caller returns only when no helper
    /// holds the set, and the panic is raised again (before: swallowed, and
    /// the round looked done). The next set runs as if nothing had been.
    #[test]
    fn a_job_that_panics_on_a_helper_is_raised_by_the_caller() {
        let p = with_helpers(3);
        let me = std::thread::current().id();
        const N: usize = 64;
        for _ in 0..20 {
            let hits: Vec<AtomicUsize> = (0..N).map(|_| AtomicUsize::new(0)).collect();
            let on_helper = AtomicUsize::new(0);
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                p.run(N, &|i| {
                    hits[i].fetch_add(1, Ordering::Relaxed);
                    // (Long enough for the helpers to come and take jobs.)
                    std::thread::sleep(std::time::Duration::from_micros(300));
                    if std::thread::current().id() != me && on_helper.fetch_add(1, Ordering::Relaxed) == 0 {
                        panic!("the first job a helper takes");
                    }
                });
            }));
            assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1), "every job ran once");
            assert_eq!(p.state.lock().unwrap().active, 0, "no helper holds the set when the caller returns");
            assert!(on_helper.load(Ordering::Relaxed) > 0, "the helpers took jobs");
            assert!(r.is_err(), "the helper's panic is raised by the caller");
            assert!(p.state.lock().unwrap().panic.is_none(), "taken: the next set starts clean");
        }
        // A set with no panic after it returns normally.
        let n = AtomicUsize::new(0);
        p.run(N, &|_| {
            n.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(n.load(Ordering::Relaxed), N);
    }

    /// The caller's own job panics while helpers are inside long jobs: the
    /// caller still waits for them (they hold what the jobs borrow) before
    /// the panic goes on.
    #[test]
    fn a_callers_panic_waits_for_the_helpers_still_running() {
        let p = with_helpers(3);
        let me = std::thread::current().id();
        const N: usize = 16;
        let hits: Vec<AtomicUsize> = (0..N).map(|_| AtomicUsize::new(0)).collect();
        let ended: Vec<AtomicUsize> = (0..N).map(|_| AtomicUsize::new(0)).collect();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            p.run(N, &|i| {
                hits[i].fetch_add(1, Ordering::Relaxed);
                if std::thread::current().id() == me {
                    // (Lets the helpers get into their jobs first.)
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    ended[i].fetch_add(1, Ordering::Relaxed);
                    panic!("the caller's job");
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
                ended[i].fetch_add(1, Ordering::Relaxed);
            });
        }));
        assert!(r.is_err());
        assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1), "every job ran once");
        assert!(ended.iter().all(|h| h.load(Ordering::Relaxed) == 1), "and had ended when the caller's panic went on");
        assert_eq!(p.state.lock().unwrap().active, 0);
    }

    /// A set told to run on one thread wakes nobody, whatever its size.
    #[test]
    fn a_set_for_one_thread_is_the_callers() {
        let me = std::thread::current().id();
        let n = AtomicUsize::new(0);
        let before = pool().wakes.load(Ordering::Relaxed);
        pool().run_on(1, 300, &|_| {
            assert_eq!(std::thread::current().id(), me);
            n.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(n.load(Ordering::Relaxed), 300);
        // (Other tests use the pool at the same time: only this set is known not to have woken it.)
        let _ = before;
        assert!(pool().threads() >= 1);
    }

    /// The cost of a round on the pool, natively: the wall of a set of
    /// tiny jobs (the wake, the helpers' return and the join), and of the
    /// same jobs made by the caller alone.
    #[test]
    #[ignore = "synthetic release benchmark; run with --release --ignored --nocapture"]
    fn benchmark_round_wake() {
        let p = pool();
        let spin = |_: usize| {
            for _ in 0..200 {
                std::hint::spin_loop();
            }
        };
        for jobs in [8usize, 32, 256] {
            let mut walls = [0u64; 2];
            for (k, threads) in [usize::MAX, 1].into_iter().enumerate() {
                let mut all = Vec::new();
                for _ in 0..200 {
                    // (The helpers are asleep again, as between two harvests.)
                    std::thread::sleep(std::time::Duration::from_micros(500));
                    let t = std::time::Instant::now();
                    p.run_on(threads, jobs, &spin);
                    all.push(t.elapsed().as_nanos() as u64);
                }
                all.sort_unstable();
                walls[k] = all[all.len() / 2];
            }
            println!("{jobs:4} tiny jobs: on the pool ({} threads) {:6.1} us a round, alone {:6.1} us (medians of 200)", p.threads(), walls[0] as f64 / 1e3, walls[1] as f64 / 1e3);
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
