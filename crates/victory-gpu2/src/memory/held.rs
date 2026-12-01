//! Who holds the spine's locks and what the harvest worker waits on
//! (2.8b, after two silent stalls: the worker and the landing thread parked,
//! the line at its harvest gates, and the watch's own thread parked on a
//! spine lock before it could say anything). Diagnostics only: a few relaxed
//! atomic stores beside each lock, read by `memory::watch` without taking
//! any lock. Platform-free, tested natively.
//!
//! - [`Watched`]: a mutex that notes where it was taken, by which thread and
//!   since when, and how many threads wait for it.
//! - [`waiting`]: the harvest worker's "waiting on" marker, set around every
//!   blocking wait it can sit in (a [`Watched`] lock sets it by itself).
//! - [`StallWatch`]: when a harvest has been asked and not done for over 2 s
//!   (once, then every 10 s).

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};

/// What is waited on, or where a lock is taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum At {
    Nothing = 0,
    // What the harvest worker waits on.
    /// The idle condvar (no harvest asked).
    Idle,
    /// The title's mapping lock, to read (a remap holds it to write).
    Mapping,
    /// The spine's freeing lock, to read (a free holds it to write).
    Freeing,
    /// Ring room (a short sleep for landings).
    RingRoom,
    /// The descriptor pool's join (its helpers' last jobs).
    PoolJoin,
    /// The descriptor pool's one-set-at-a-time lock.
    PoolTurn,
    /// The harvests' own lock (marking a harvest done).
    Harvests,
    /// The card lock (the spine's card tiles and their "last sent").
    Card,
    /// The physical pages' lock (views and guards).
    Physical,
    // Where a watched lock is taken.
    /// The harvest's scan for card tiles with no "last sent".
    HarvestScan,
    /// The harvest's diff of one tile.
    HarvestTile,
    /// The harvest putting back a scatter window's tiles.
    HarvestWindow,
    /// The harvest's step for view memory (guards made again).
    HarvestViews,
    /// The harvest's look at an unwatched range.
    HarvestUnwatched,
    /// A landing storing card results into title memory.
    Land,
    /// `forget_sent` (a free, a remap, an unmapping, a resend).
    Forget,
    /// `card_writes` / `card_written` (translation).
    Declare,
    /// `put_back` (a plan that was not recorded).
    PutBack,
    /// The instruments' gauges and counts.
    Gauges,
    /// The readback step's look at which tiles have a ready slot of the
    /// compare's reference (`Spine::compare_split`).
    CompareSplit,
    /// The write-fault handler (any thread that stores to a guarded page).
    Fault,
    /// A notification of the OS layer (views, unmappings, kernel writes), a bind.
    Notify,
    /// Sealing card tiles (the readback step, 2.8d).
    Seal,
    /// A fetch of a sealed tile (its store into title memory).
    Fetch,
    /// A harvest helper's job, at its join or before a post (2.8g).
    HelperJoin,
    /// Tests.
    Test,
}

impl At {
    const ALL: [At; 27] = [
        At::Nothing,
        At::Idle,
        At::Mapping,
        At::Freeing,
        At::RingRoom,
        At::PoolJoin,
        At::PoolTurn,
        At::Harvests,
        At::Card,
        At::Physical,
        At::HarvestScan,
        At::HarvestTile,
        At::HarvestWindow,
        At::HarvestViews,
        At::HarvestUnwatched,
        At::Land,
        At::Forget,
        At::Declare,
        At::PutBack,
        At::Gauges,
        At::CompareSplit,
        At::Fault,
        At::Notify,
        At::Seal,
        At::Fetch,
        At::HelperJoin,
        At::Test,
    ];

    fn of(n: u64) -> At {
        Self::ALL.get(n as usize).copied().unwrap_or(At::Nothing)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            At::Nothing => "nothing",
            At::Idle => "the idle condvar (no harvest asked)",
            At::Mapping => "the mapping lock (a remap holds it)",
            At::Freeing => "the freeing lock (a free holds it)",
            At::RingRoom => "ring room",
            At::PoolJoin => "the descriptor pool's join",
            At::PoolTurn => "the descriptor pool's turn lock",
            At::Harvests => "the harvests' lock",
            At::Card => "the card lock",
            At::Physical => "the physical lock",
            At::HarvestScan => "harvest-scan",
            At::HarvestTile => "harvest-tile",
            At::HarvestWindow => "harvest-window",
            At::HarvestViews => "harvest-views",
            At::HarvestUnwatched => "harvest-unwatched",
            At::Land => "land",
            At::Forget => "forget-sent",
            At::Declare => "card-writes",
            At::PutBack => "put-back",
            At::Gauges => "gauges",
            At::CompareSplit => "compare-split",
            At::Fault => "write-fault",
            At::Notify => "notify",
            At::Seal => "seal",
            At::Fetch => "fetch",
            At::HelperJoin => "a harvest helper's job (the join)",
            At::Test => "test",
        }
    }
}

fn now_ms() -> u64 {
    crate::line::now_ns() / 1_000_000
}

/// This thread's number (the system's on Windows; never 0).
pub(crate) fn thread() -> u32 {
    #[cfg(windows)]
    // SAFETY: no arguments; reads the thread's own block.
    unsafe {
        windows_sys::Win32::System::Threading::GetCurrentThreadId()
    }
    #[cfg(not(windows))]
    {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        std::thread_local! {
            static ME: u32 = NEXT.fetch_add(1, Relaxed);
        }
        ME.with(|m| *m)
    }
}

// ---- The harvest worker's marker ----

/// What a thread waits on (`what << 8 | where`: for a watched lock, the lock
/// and the place it is wanted at), since when (ms), and its longest wait
/// since [`harvest_begins`].
pub(crate) struct Marker {
    wait: AtomicU64,
    since: AtomicU64,
    longest: AtomicU64,
    longest_ms: AtomicU64,
}

impl Marker {
    pub(crate) const fn new() -> Marker {
        Marker { wait: AtomicU64::new(0), since: AtomicU64::new(0), longest: AtomicU64::new(0), longest_ms: AtomicU64::new(0) }
    }

    /// What its thread waits on now.
    pub(crate) fn now(&self) -> WorkerWait {
        let (code, since) = (self.wait.load(Relaxed), self.since.load(Relaxed));
        WorkerWait { what: At::of(code >> 8), at: At::of(code & 0xff), ms: if code == 0 { 0 } else { now_ms().saturating_sub(since) } }
    }

    /// Its longest wait since the last reset, in words.
    pub(crate) fn longest_shown(&self) -> String {
        self.longest()
    }

    /// Starts its longest wait afresh (a harvest begins).
    pub(crate) fn reset_longest(&self) {
        self.longest_ms.store(0, Relaxed);
        self.longest.store(0, Relaxed);
    }

    fn longest(&self) -> String {
        match self.longest_ms.load(Relaxed) {
            0 => "none".into(),
            ms => format!("{} {ms} ms", said(self.longest.load(Relaxed))),
        }
    }
}

/// The harvest worker's.
static WORKER: Marker = Marker::new();

std::thread_local! {
    /// The marker this thread's waits are noted in (the harvest worker's
    /// thread: [`WORKER`]; no other thread has one).
    static MINE: std::cell::Cell<Option<&'static Marker>> = const { std::cell::Cell::new(None) };
}

/// The calling thread is the harvest worker from now on.
pub(crate) fn worker_is_me() {
    MINE.set(Some(&WORKER));
}

/// The calling thread is a harvest helper (2.8g, `helpers`): its waits are
/// noted in its own marker, which the stall line shows beside the worker's.
pub(crate) fn helper_is_me(marker: &'static Marker) {
    MINE.set(Some(marker));
}

std::thread_local! {
    /// Whether this thread is the landing thread (2.8h: its card-lock waits
    /// and its faults under the card lock are counted apart).
    static LANDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The calling thread is the landing thread from now on.
pub(crate) fn landing_is_me() {
    LANDING.set(true);
}

/// Whether the calling thread is the landing thread.
pub(crate) fn is_landing() -> bool {
    LANDING.get()
}

/// The worker's marker is put back when this drops.
pub(crate) struct Waiting {
    of: &'static Marker,
    before: (u64, u64),
    since: u64,
    code: u64,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let ms = now_ms().saturating_sub(self.since);
        if ms > self.of.longest_ms.load(Relaxed) {
            self.of.longest_ms.store(ms, Relaxed);
            self.of.longest.store(self.code, Relaxed);
        }
        self.of.since.store(self.before.1, Relaxed);
        self.of.wait.store(self.before.0, Relaxed);
    }
}

/// The harvest worker is about to wait on `what` (until the guard drops).
/// Nothing on any other thread.
pub(crate) fn waiting(what: At) -> Option<Waiting> {
    waiting_at(what, At::Nothing)
}

fn waiting_at(what: At, at: At) -> Option<Waiting> {
    let of = MINE.get()?;
    let (code, since) = ((what as u64) << 8 | at as u64, now_ms());
    let before = (of.wait.load(Relaxed), of.since.load(Relaxed));
    of.since.store(since, Relaxed);
    of.wait.store(code, Relaxed);
    Some(Waiting { of, before, since, code })
}

/// What the worker waits on now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WorkerWait {
    pub what: At,
    /// For a watched lock: where it is wanted.
    pub at: At,
    pub ms: u64,
}

pub(crate) fn worker_wait() -> WorkerWait {
    WORKER.now()
}

fn said(code: u64) -> String {
    match (At::of(code >> 8), At::of(code & 0xff)) {
        (At::Nothing, _) => "nothing".into(),
        (what, At::Nothing) => what.name().into(),
        (what, at) => format!("{} at {}", what.name(), at.name()),
    }
}

impl WorkerWait {
    pub(crate) fn shown(&self) -> String {
        match self.what {
            At::Nothing => "waiting on nothing we mark (running, or inside a host call)".into(),
            _ => format!("waiting on {} for {} ms", said((self.what as u64) << 8 | self.at as u64), self.ms),
        }
    }
}

/// A harvest begins: the worker's longest wait is counted from here.
pub(crate) fn harvest_begins() {
    WORKER.longest_ms.store(0, Relaxed);
    WORKER.longest.store(0, Relaxed);
}

/// The longest single wait of the worker since [`harvest_begins`].
pub(crate) fn longest_wait() -> String {
    WORKER.longest()
}

// ---- A lock that says who holds it ----

/// A mutex of the spine that notes where it was taken, by which thread and
/// since when, and how many threads wait for it. (A poisoned lock is taken
/// as it is, as everywhere in the spine.)
pub(crate) struct Watched<T> {
    m: Mutex<T>,
    what: At,
    /// `thread << 8 | where`; 0: free (or about to be).
    by: AtomicU64,
    /// When it was taken (ns, `line::now_ns`).
    since: AtomicU64,
    waiting: AtomicU32,
}

pub(crate) struct Held<'a, T> {
    /// Let go in `drop`, after `by` is cleared (as a plain field would be).
    g: std::mem::ManuallyDrop<MutexGuard<'a, T>>,
    by: &'a AtomicU64,
    #[cfg(test)]
    what: (At, At),
}

#[cfg(test)]
std::thread_local! {
    /// Takes and releases of watched locks on this thread, while recording
    /// ([`trace_begin`]): (lock, where, taken).
    static TRACE: std::cell::RefCell<Option<Vec<(At, At, bool)>>> = const { std::cell::RefCell::new(None) };
}

/// Starts recording this thread's takes and releases of watched locks (tests).
#[cfg(test)]
pub(crate) fn trace_begin() {
    TRACE.with(|t| *t.borrow_mut() = Some(Vec::new()));
}

/// Stops recording: what was taken and let go, in order (tests).
#[cfg(test)]
pub(crate) fn trace_end() -> Vec<(At, At, bool)> {
    TRACE.with(|t| t.borrow_mut().take().unwrap_or_default())
}

/// Random yields at every take of a watched lock (the stress test, 2.8h):
/// on while any stress run is on.
#[cfg(test)]
pub(crate) static STRESS_YIELDS: AtomicU32 = AtomicU32::new(0);

#[cfg(test)]
fn stress_yield() {
    if STRESS_YIELDS.load(Relaxed) == 0 {
        return;
    }
    std::thread_local! {
        static SEED: std::cell::Cell<u64> = std::cell::Cell::new(0x9E37_79B9_7F4A_7C15 ^ u64::from(thread()) << 17);
    }
    let r = SEED.with(|s| {
        let mut x = s.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        s.set(x);
        x
    });
    match r % 24 {
        0 => std::thread::sleep(std::time::Duration::from_micros(20 + r % 80)),
        1..=7 => std::thread::yield_now(),
        _ => {}
    }
}

#[cfg(test)]
fn traced(what: At, at: At, taken: bool) {
    // (try_with: a lock let go while the thread's locals go away.)
    let _ = TRACE.try_with(|t| {
        if let Ok(mut t) = t.try_borrow_mut()
            && let Some(v) = t.as_mut()
        {
            v.push((what, at, taken));
        }
    });
}

impl<T> std::ops::Deref for Held<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.g
    }
}

impl<T> std::ops::DerefMut for Held<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.g
    }
}

impl<T> Drop for Held<'_, T> {
    fn drop(&mut self) {
        self.by.store(0, Relaxed);
        #[cfg(test)]
        traced(self.what.0, self.what.1, false);
        // SAFETY: dropped once, here; never used after.
        unsafe { std::mem::ManuallyDrop::drop(&mut self.g) };
        // (The stress test's yield right after the release.)
        #[cfg(test)]
        stress_yield();
    }
}

/// A watched lock as [`Watched::state`] found it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LockState {
    pub what: At,
    /// Where it was taken, the thread, for how long (ms); None: free.
    pub held: Option<(At, u32, u64)>,
    pub waiting: u32,
}

impl LockState {
    pub(crate) fn shown(&self) -> String {
        match self.held {
            Some((at, thread, ms)) => {
                format!("{}: held at {} by thread {thread:#x} for {ms} ms, {} waiting", self.what.name(), at.name(), self.waiting)
            }
            None => format!("{}: free, {} waiting", self.what.name(), self.waiting),
        }
    }
}

impl<T> Watched<T> {
    pub(crate) fn new(what: At, value: T) -> Watched<T> {
        Watched { m: Mutex::new(value), what, by: AtomicU64::new(0), since: AtomicU64::new(0), waiting: AtomicU32::new(0) }
    }

    fn taken<'a>(&'a self, g: MutexGuard<'a, T>, at: At) -> Held<'a, T> {
        self.taken_at(g, at).0
    }

    /// [`taken`](Self::taken), and the clock it read (ns, `line::now_ns`).
    fn taken_at<'a>(&'a self, g: MutexGuard<'a, T>, at: At) -> (Held<'a, T>, u64) {
        let now = crate::line::now_ns();
        self.since.store(now, Relaxed);
        self.by.store(u64::from(thread()) << 8 | at as u64, Relaxed);
        #[cfg(test)]
        traced(self.what, at, true);
        let held = Held {
            g: std::mem::ManuallyDrop::new(g),
            by: &self.by,
            #[cfg(test)]
            what: (self.what, at),
        };
        (held, now)
    }

    /// Takes the lock at `at` (waits for it). With waits timed
    /// ([`time_waits`]: a card-lock setting is on) a wait is counted (2.8g:
    /// `harvest_card_wait_ms`, `harvest_physical_wait_ms`,
    /// `helper_lock_wait_ms`; 2.8h: `land_card_wait_ms`,
    /// `title_card_wait_ms`): a lock found free costs no clock read, and a
    /// wait no clock read under the lock beyond the one every take makes
    /// (its end is the time the take notes).
    /// Without, the take is as before 2.8g (2.8h run R1b: the build before
    /// the timed path had no paired presents; R1, with it, had).
    pub(crate) fn lock(&self, at: At) -> Held<'_, T> {
        #[cfg(test)]
        stress_yield();
        if !TIME_WAITS.load(Relaxed) {
            self.waiting.fetch_add(1, Relaxed);
            let mark = waiting_at(self.what, at);
            let g = self.m.lock().unwrap_or_else(|e| e.into_inner());
            drop(mark);
            self.waiting.fetch_sub(1, Relaxed);
            return self.taken(g, at);
        }
        match self.m.try_lock() {
            Ok(g) => return self.taken(g, at),
            Err(std::sync::TryLockError::Poisoned(e)) => return self.taken(e.into_inner(), at),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        // (2.8i) Where the holder took it, as the wait begins: the worker's
        // card waits are split by it. A look before the wait, not under the lock.
        let holder = At::of(self.by.load(Relaxed) & 0xff);
        let started = crate::line::now_ns();
        self.waiting.fetch_add(1, Relaxed);
        let mark = waiting_at(self.what, at);
        let g = self.m.lock().unwrap_or_else(|e| e.into_inner());
        drop(mark);
        self.waiting.fetch_sub(1, Relaxed);
        let (held, now) = self.taken_at(g, at);
        waited(self.what, holder, at, now.saturating_sub(started));
        held
    }

    /// Takes the lock if it is free now (the watch: it never waits).
    pub(crate) fn try_lock(&self, at: At) -> Option<Held<'_, T>> {
        match self.m.try_lock() {
            Ok(g) => Some(self.taken(g, at)),
            Err(std::sync::TryLockError::Poisoned(e)) => Some(self.taken(e.into_inner(), at)),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// Who holds it and how many wait (no lock taken).
    pub(crate) fn state(&self) -> LockState {
        let (by, since) = (self.by.load(Relaxed), self.since.load(Relaxed));
        LockState {
            what: self.what,
            held: (by != 0).then(|| (At::of(by & 0xff), (by >> 8) as u32, (crate::line::now_ns().saturating_sub(since)) / 1_000_000)),
            waiting: self.waiting.load(Relaxed),
        }
    }

    /// Whether thread `thread` holds it (a look: no clock read, no lock).
    pub(crate) fn held_by(&self, thread: u32) -> bool {
        let by = self.by.load(Relaxed);
        by != 0 && (by >> 8) as u32 == thread
    }

    /// Whether one taker has held it for over `ms` (a look).
    pub(crate) fn held_over(&self, ms: u64) -> bool {
        self.state().held.is_some_and(|h| h.2 > ms)
    }
}

/// Whether watched locks time their waits ([`Watched::lock`]).
static TIME_WAITS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether watched locks time their waits from now on (2.8h: only with a
/// card-lock setting on, unless `VICTORY_LOCK_WAITS=0`; the default takes
/// them as before 2.8g).
pub(crate) fn time_waits(on: bool) {
    TIME_WAITS.store(on, Relaxed);
}

/// A watched lock was waited for `ns` (2.8g): counted when the waiter is
/// the harvest worker (by lock) or a helper (both locks together); a wait
/// for the card lock by the landing thread, or by any other thread (2.8h).
/// The worker's card waits also by where the holder took the lock as the
/// wait began (`holder`, 2.8i): a landing, a declaration (translation), a
/// fetch or fault; the rest is the total less these. The worker's physical
/// waits also by where it takes the lock (`at`, 2.8j census): step 4's
/// sealed check (`HarvestTile`), step 2's views (`HarvestViews`); the rest is
/// the total less these.
fn waited(what: At, holder: At, at: At, ns: u64) {
    use crate::budget::{Counter, add};
    match MINE.get() {
        Some(m) if std::ptr::eq(m, &WORKER) => match what {
            At::Card => {
                add(Counter::HarvestCardWaitNs, ns);
                match holder {
                    At::Land => add(Counter::HarvestCardWaitLandNs, ns),
                    At::Declare => add(Counter::HarvestCardWaitDeclareNs, ns),
                    At::Fetch => add(Counter::HarvestCardWaitFetchNs, ns),
                    _ => {}
                }
            }
            At::Physical => {
                add(Counter::HarvestPhysicalWaitNs, ns);
                match at {
                    At::HarvestTile => add(Counter::HarvestPhysicalWaitTileNs, ns),
                    At::HarvestViews => add(Counter::HarvestPhysicalWaitViewsNs, ns),
                    _ => {}
                }
            }
            _ => {}
        },
        Some(_) => add(Counter::HelperLockWaitNs, ns),
        None if what == At::Card => add(if LANDING.get() { Counter::LandCardWaitNs } else { Counter::TitleCardWaitNs }, ns),
        None => {}
    }
}

/// Whether a plain mutex is taken right now (a look; nothing waits).
pub(crate) fn busy<T>(m: &Mutex<T>) -> bool {
    matches!(m.try_lock(), Err(std::sync::TryLockError::WouldBlock))
}

// ---- A harvest asked and not done ----

/// A harvest asked and not done for this long is said.
pub(crate) const STALL_MS: u64 = 2000;
/// And said again this often while it lasts.
pub(crate) const AGAIN_MS: u64 = 10_000;

/// Looks at the harvests' counters once a second: when the same `done` has
/// stood with more asked for over [`STALL_MS`], it says so once, then every
/// [`AGAIN_MS`], until `done` moves.
#[derive(Debug, Default)]
pub(crate) struct StallWatch {
    /// The `done` last seen with more asked, and since when (ms); None:
    /// nothing was pending at the last look.
    pending: Option<(u64, u64)>,
    /// When this stall was last said (0: not yet).
    told: u64,
}

/// What a look found to say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stall {
    /// How long the harvest has been asked and not done, at least (ms).
    pub ms: u64,
    /// The first report of this stall (counted in `stuck_waits`).
    pub first: bool,
}

impl StallWatch {
    pub(crate) const fn new() -> StallWatch {
        StallWatch { pending: None, told: 0 }
    }

    pub(crate) fn look(&mut self, now: u64, asked: u64, done: u64) -> Option<Stall> {
        if asked <= done {
            self.pending = None;
            self.told = 0;
            return None;
        }
        let since = match self.pending {
            Some((d, since)) if d == done => since,
            _ => {
                self.pending = Some((done, now));
                self.told = 0;
                now
            }
        };
        let ms = now.saturating_sub(since);
        if ms <= STALL_MS || (self.told != 0 && now.saturating_sub(self.told) < AGAIN_MS) {
            return None;
        }
        let first = self.told == 0;
        self.told = now.max(1);
        Some(Stall { ms, first })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lock's own notes and a waiter's marker, for the shape the two
    /// stalls point at: a landing holds the card lock and does not come back
    /// (it waits for something else), the harvest worker wants the card lock.
    /// The watch reads who holds, who waits and for what, with no lock.
    #[test]
    fn a_held_lock_says_who_holds_it_and_the_worker_says_what_it_waits_on() {
        let card: &'static Watched<u32> = Box::leak(Box::new(Watched::new(At::Card, 7)));
        assert_eq!(card.state(), LockState { what: At::Card, held: None, waiting: 0 });
        let landing = card.lock(At::Land);
        let me = thread();
        let s = card.state();
        assert!(matches!(s.held, Some((At::Land, t, _)) if t == me), "{s:?}");
        assert!(card.try_lock(At::Gauges).is_none(), "the watch does not wait for it");
        // A thread with a marker (as the harvest worker has) wants the lock.
        // (A marker of the test's own: the real worker may run beside it.)
        let mark: &'static Marker = Box::leak(Box::new(Marker::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            assert!(waiting(At::Idle).is_none(), "a thread with no marker notes nothing");
            MINE.set(Some(mark));
            tx.send(()).unwrap();
            let g = card.lock(At::HarvestTile);
            let seen = *g;
            drop(g);
            seen
        });
        rx.recv().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let w = mark.now();
            if w.what == At::Card {
                assert_eq!(w.at, At::HarvestTile);
                assert!(w.shown().contains("the card lock at harvest-tile"), "{}", w.shown());
                break;
            }
            assert!(std::time::Instant::now() < deadline, "the thread never said what it waits on");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(card.state().waiting, 1);
        assert!(card.state().shown().contains("held at land by thread"), "{}", card.state().shown());
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(card.held_over(1) && !card.held_over(60_000));
        drop(landing);
        assert_eq!(worker.join().unwrap(), 7);
        assert_eq!(mark.now().what, At::Nothing, "the marker is put back once the lock is had");
        assert_eq!(card.state(), LockState { what: At::Card, held: None, waiting: 0 });
        assert!(mark.longest().contains("the card lock at harvest-tile"), "{}", mark.longest());
    }

    #[test]
    fn a_harvest_asked_and_not_done_is_said_once_then_every_ten_seconds() {
        let mut w = StallWatch::new();
        // Harvests going by: done moves at every look.
        for (t, done) in [(0, 10), (1000, 14), (2000, 19), (3000, 25), (4000, 31)] {
            assert_eq!(w.look(t, done + 2, done), None, "at {t}");
        }
        // Caught up, then one asked that is never done.
        assert_eq!(w.look(5000, 33, 33), None);
        assert_eq!(w.look(6000, 34, 33), None);
        assert_eq!(w.look(7000, 34, 33), None);
        assert_eq!(w.look(8000, 35, 33), None, "2 s exactly is not over 2 s");
        assert_eq!(w.look(9000, 35, 33), Some(Stall { ms: 3000, first: true }));
        for t in (10_000..19_000).step_by(1000) {
            assert_eq!(w.look(t, 35, 33), None, "at {t}");
        }
        assert_eq!(w.look(19_000, 35, 33), Some(Stall { ms: 13_000, first: false }));
        assert_eq!(w.look(20_000, 35, 33), None);
        // It moves again: a later stall is a new one.
        assert_eq!(w.look(21_000, 36, 35), None);
        assert_eq!(w.look(22_000, 36, 36), None);
        assert_eq!(w.look(23_000, 37, 36), None);
        assert_eq!(w.look(26_000, 37, 36), Some(Stall { ms: 3000, first: true }));
    }

    #[test]
    fn every_place_has_a_name_of_its_own() {
        let mut names: Vec<&str> = At::ALL.iter().map(|a| a.name()).collect();
        for (k, a) in At::ALL.iter().enumerate() {
            assert_eq!(*a as usize, k, "the table is in the enum's order");
        }
        names.sort_unstable();
        let n = names.len();
        names.dedup();
        assert_eq!(names.len(), n);
    }
}
