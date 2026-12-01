//! The harvest's helper threads (2.8g): a few threads of the spine's own,
//! kept for the run, that take parts of a harvest beside the harvest worker.
//! The worker posts a job to a slot and joins it before the harvest is
//! marked done, so every helper's work is complete (and its stores seen,
//! through the slot's lock) before `done`.
//!
//! **How many** (`VICTORY_HARVEST_THREADS`, default 2 since 2.8h, 1 before; `Spine::threads`):
//! - 1: no helper. The harvest runs on the worker alone, exactly as before.
//! - 2: slot 0 runs the subscribers (texture uploads, then the descriptor
//!   sync) beside step 4 and the sync list's recording.
//! - N > 2: and N - 2 more slots take plain tiles of step 4 beside the worker
//!   (`harvest::Spine::harvest`'s lanes).
//! - 2 and up, also: the readback list is recorded on the last slot beside
//!   steps 1-2 (the labels stay on the worker), joined before step 3.
//!
//! Slots are fixed (slot 0 the subscribers, 1.. the lanes, the last the
//! readback list), so the stall
//! watch can say which helper does what ([`Pool::shown`]). Each helper notes
//! its own waits (`held::helper_is_me`). A job's panic is caught on the
//! helper (which lives on) and raised again on the worker at the join.
//!
//! A slot runs one job at a time: a post waits until the slot's last job has
//! ended (only the one harvest worker posts in the game; tests have a pool a
//! spine).

use std::any::Any;
use std::sync::{Condvar, Mutex, OnceLock};

use super::held;

/// The helper slots there are: slot 0 the subscribers, the last one the
/// readback list, the ones between step 4's lanes (`VICTORY_HARVEST_THREADS`
/// up to this: at most `SLOTS - 2` lanes).
pub(crate) const SLOTS: usize = 8;
/// The slot of the readback list beside steps 1-2.
pub(crate) const READBACK_SLOT: usize = SLOTS - 1;

type Job = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
struct State {
    job: Option<Job>,
    /// A job was posted and has not ended.
    busy: bool,
    /// What the job is (for the stall watch) and when it was posted (ms).
    what: &'static str,
    since: u64,
    /// The job's panic, for the join.
    panic: Option<Box<dyn Any + Send>>,
    /// Jobs ended since the start (the join waits for its own).
    ended: u64,
    posted: u64,
}

struct Slot {
    state: Mutex<State>,
    wake: Condvar,
    done: Condvar,
    marker: &'static held::Marker,
    started: OnceLock<bool>,
}

/// The helper slots of one spine.
pub(crate) struct Pool {
    slots: [Slot; SLOTS],
}

fn now_ms() -> u64 {
    crate::line::now_ns() / 1_000_000
}

impl Pool {
    pub(crate) fn new() -> Pool {
        Pool {
            slots: std::array::from_fn(|_| Slot {
                state: Mutex::new(State::default()),
                wake: Condvar::new(),
                done: Condvar::new(),
                marker: Box::leak(Box::new(held::Marker::new())),
                started: OnceLock::new(),
            }),
        }
    }

    /// Starts slot `i`'s thread at its first use. False: it could not be
    /// started (the caller does the work itself).
    fn start(&'static self, i: usize) -> bool {
        *self.slots[i].started.get_or_init(|| {
            let slot: &'static Slot = &self.slots[i];
            std::thread::Builder::new()
                .name(format!("victory-harvest-helper-{i}"))
                .spawn(move || helper(slot))
                .map_err(|e| tracing::error!(error = %e, slot = i, "harvest helper not started: its work stays on the harvest worker"))
                .is_ok()
        })
    }

    /// Posts `job` to slot `i` (waits for the slot's last job to end first);
    /// the ticket joins it. None if the slot's thread cannot be started: the
    /// job is handed back to be run by the caller.
    pub(crate) fn post(&'static self, i: usize, what: &'static str, job: Job) -> Result<Ticket, Job> {
        if !self.start(i) {
            return Err(job);
        }
        let slot = &self.slots[i];
        let mut s = slot.state.lock().unwrap_or_else(|e| e.into_inner());
        while s.busy {
            let _waiting = held::waiting(held::At::HelperJoin);
            s = slot.done.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.job = Some(job);
        s.busy = true;
        s.what = what;
        s.since = now_ms();
        s.posted += 1;
        let n = s.posted;
        drop(s);
        slot.wake.notify_one();
        Ok(Ticket { slot, n, joined: false })
    }

    /// Runs `lane(k)` for k in 1..=n on slots `first..first + n` and
    /// `lane(0)` on the caller, and returns once all have ended; a lane's
    /// panic is raised again here (after every lane ended).
    #[cfg(test)]
    pub(crate) fn lanes(&'static self, first: usize, n: usize, what: &'static str, lane: &(dyn Fn(usize) + Sync)) {
        // SAFETY: the guard is joined (or dropped, which waits) before `lane` goes.
        let posted = unsafe { self.post_lanes(first, n, what, lane) };
        lane(0);
        posted.join();
    }

    /// Posts `lane(k)` for k in 1..=n to slots `first..first + n` and
    /// returns at once: the caller works meanwhile and then joins
    /// ([`Lanes::join`]). A lane whose slot cannot be started is run by the
    /// caller at the join.
    ///
    /// # Safety
    /// The returned guard must be joined or dropped (never forgotten) before
    /// anything `lane` borrows goes: its drop waits for every posted lane.
    pub(crate) unsafe fn post_lanes<'a>(&'static self, first: usize, n: usize, what: &'static str, lane: &'a (dyn Fn(usize) + Sync)) -> Lanes<'a> {
        // SAFETY: the guard waits for every posted job before `'a` ends (the
        // caller's promise above); the lifetime is only erased for the box.
        let lane_static: &'static (dyn Fn(usize) + Sync) = unsafe { std::mem::transmute::<&'a (dyn Fn(usize) + Sync), &'static (dyn Fn(usize) + Sync)>(lane) };
        let mut tickets = Vec::with_capacity(n);
        let mut mine = Vec::new();
        for k in 1..=n {
            match self.post(first + k - 1, what, Box::new(move || lane_static(k))) {
                Ok(t) => tickets.push(t),
                Err(_) => mine.push(k),
            }
        }
        Lanes { tickets, mine, lane }
    }

    /// Slot `i`'s job is now doing `what` (the stall line says it).
    pub(crate) fn doing(&self, i: usize, what: &'static str) {
        if let Ok(mut s) = self.slots[i].state.lock() {
            s.what = what;
        }
    }

    /// A harvest begins: every helper's longest wait starts afresh.
    pub(crate) fn reset_longest(&self) {
        for slot in &self.slots {
            slot.marker.reset_longest();
        }
    }

    /// The longest wait of each started helper since the harvest began
    /// (for the slow-harvest line).
    pub(crate) fn longest_waits(&self) -> String {
        let l: Vec<String> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.started.get().is_some())
            .map(|(i, s)| format!("helper {i}: {}", s.marker.longest_shown()))
            .collect();
        if l.is_empty() { "no helpers".into() } else { l.join(", ") }
    }

    /// The busy slots in words, for the stall line (no lock waited for: a
    /// slot whose lock is taken right now is said as such).
    pub(crate) fn shown(&self) -> Vec<String> {
        let now = now_ms();
        let mut out = Vec::new();
        for (i, slot) in self.slots.iter().enumerate() {
            if slot.started.get().is_none() {
                continue;
            }
            match slot.state.try_lock() {
                Ok(s) if s.busy => {
                    out.push(format!("helper {i} ({}) for {} ms, {}", s.what, now.saturating_sub(s.since), slot.marker.now().shown()))
                }
                Ok(_) => {}
                Err(_) => out.push(format!("helper {i}: its lock is taken right now")),
            }
        }
        out
    }
}

/// Lanes posted by [`Pool::post_lanes`]: joined by [`join`](Self::join),
/// or waited for by the drop (an unwinding caller).
pub(crate) struct Lanes<'a> {
    tickets: Vec<Ticket>,
    /// Lanes no helper took: the caller runs them at the join.
    mine: Vec<usize>,
    lane: &'a (dyn Fn(usize) + Sync),
}

impl Lanes<'_> {
    /// Runs the lanes no helper took, then waits for every posted one; the
    /// first lane panic is raised again here, after all ended.
    pub(crate) fn join(self) {
        for &k in &self.mine {
            (self.lane)(k);
        }
        let mut panic = None;
        for t in self.tickets {
            if let Err(p) = t.join() {
                panic.get_or_insert(p);
            }
        }
        if let Some(p) = panic {
            std::panic::resume_unwind(p);
        }
    }
}

/// A posted job; [`join`](Self::join) waits for it to end. Dropped unjoined
/// (an unwinding worker), it still waits: what the job borrows or writes
/// must not outlive its harvest.
pub(crate) struct Ticket {
    slot: &'static Slot,
    n: u64,
    joined: bool,
}

impl Ticket {
    /// Waits for the job to end; its panic, if it panicked.
    pub(crate) fn join(mut self) -> Result<(), Box<dyn Any + Send>> {
        self.joined = true;
        self.wait()
    }

    fn wait(&self) -> Result<(), Box<dyn Any + Send>> {
        let mut s = self.slot.state.lock().unwrap_or_else(|e| e.into_inner());
        while s.ended < self.n {
            let _waiting = held::waiting(held::At::HelperJoin);
            s = self.slot.done.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        match s.panic.take() {
            Some(p) => Err(p),
            None => Ok(()),
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if !self.joined {
            let _ = self.wait();
        }
    }
}

fn helper(slot: &'static Slot) {
    held::helper_is_me(slot.marker);
    loop {
        let job = {
            let mut s = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(j) = s.job.take() {
                    break j;
                }
                s = slot.wake.wait(s).unwrap_or_else(|e| e.into_inner());
            }
        };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        let mut s = slot.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(p) = r {
            s.panic = Some(p);
        }
        s.busy = false;
        s.ended += 1;
        drop(s);
        slot.done.notify_all();
    }
}

/// `VICTORY_HARVEST_THREADS`: threads that work a harvest, the worker
/// included (1..=SLOTS). Default 2 (the PM, 2.8h, after run R2: the
/// subscribers and the readback list beside the worker); 1: the harvest on
/// the worker alone, as before 2.8g.
pub(crate) fn threads_from_env() -> usize {
    std::env::var("VICTORY_HARVEST_THREADS").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(2).clamp(1, SLOTS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn pool() -> &'static Pool {
        Box::leak(Box::new(Pool::new()))
    }

    #[test]
    fn lanes_all_run_and_are_joined_before_the_call_returns() {
        let p = pool();
        let seen: Vec<AtomicUsize> = (0..4).map(|_| AtomicUsize::new(0)).collect();
        for _ in 0..100 {
            p.lanes(1, 3, "test", &|k| {
                std::thread::sleep(std::time::Duration::from_micros(50));
                seen[k].fetch_add(1, Ordering::Relaxed);
            });
            // Every lane of this call ended before it returned.
            let n = seen[0].load(Ordering::Relaxed);
            assert!(seen.iter().all(|s| s.load(Ordering::Relaxed) == n));
        }
    }

    #[test]
    fn a_lanes_panic_comes_back_to_the_caller_after_all_ended_and_the_helper_lives() {
        let p = pool();
        let ended = AtomicUsize::new(0);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            p.lanes(1, 2, "test", &|k| {
                if k == 2 {
                    panic!("lane 2");
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
                ended.fetch_add(1, Ordering::Relaxed);
            })
        }));
        assert!(r.is_err());
        assert_eq!(ended.load(Ordering::Relaxed), 2, "lanes 0 and 1 ended before the panic came back");
        // The helper of slot 2 still works.
        let ok = AtomicUsize::new(0);
        p.lanes(1, 2, "test", &|_| {
            ok.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(ok.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn a_ticket_joins_its_job_and_its_drop_waits() {
        let p = pool();
        let flag = std::sync::Arc::new(AtomicUsize::new(0));
        let f = flag.clone();
        let t = p
            .post(0, "test", Box::new(move || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                f.store(1, Ordering::SeqCst);
            }))
            .ok()
            .unwrap();
        drop(t);
        assert_eq!(flag.load(Ordering::SeqCst), 1, "the drop waited for the job");
        let t = p.post(0, "test", Box::new(|| panic!("job"))).ok().unwrap();
        assert!(t.join().is_err());
        // A busy slot is said by the stall line.
        let t = p.post(0, "subscribers", Box::new(|| std::thread::sleep(std::time::Duration::from_millis(50)))).ok().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        let shown = p.shown();
        assert!(shown.iter().any(|l| l.starts_with("helper 0 (subscribers) for ")), "{shown:?}");
        t.join().unwrap();
        assert!(p.shown().is_empty());
    }
}
