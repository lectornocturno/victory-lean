//! The landing thread: after the host fence passes what was sent, in host
//! fence order, it does what the title sees of that work: the readback list
//! entries, bottom-of-pipe values and timestamps as CPU stores, fence sets.
//! Nothing else (design: `docs/PHASE2-PLAN.md` section 2, "Landing").
//!
//! Items are kept by (host value, the order they came in): a queue's signal
//! with nothing of its queue on the card lands at once, ahead of other
//! queues' work still on the card.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use super::Landing;

/// What is held until the host fence passes a batch (its recordings, with
/// their host lists and readback entries; the harvest's host lists).
pub(crate) type Keep = Vec<Box<dyn std::any::Any + Send + Sync>>;

struct Items {
    /// By (host value, put order): the landings, what they keep, and the
    /// results ticket their signals wait for (C10, [`Hold`]).
    by_value: BTreeMap<(u64, u64), (Vec<Landing>, Keep, u64)>,
    next: u64,
}

static ITEMS: Mutex<Items> = Mutex::new(Items { by_value: BTreeMap::new(), next: 0 });
static READY: Condvar = Condvar::new();
/// The host value everything up to which has landed.
static LANDED: AtomicU64 = AtomicU64::new(0);

fn items() -> std::sync::MutexGuard<'static, Items> {
    ITEMS.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the landing thread is doing (diagnostics, `memory::watch`): 0
/// waiting for something to land, 1 waiting for the card, 2 a harvest's
/// `Harvested`, 3 a readback entry, 4 a value or timestamp, 5 a fence set,
/// 6 after an item's landings (its checks, releases and what it kept); and
/// since when (ms).
static DOING: AtomicU64 = AtomicU64::new(0);
static DOING_SINCE: AtomicU64 = AtomicU64::new(0);

fn doing(what: u64) {
    DOING_SINCE.store(super::now_ns() / 1_000_000, Ordering::Relaxed);
    DOING.store(what, Ordering::Relaxed);
}

/// 2.8c (the card hang): once the card's completed value has stood for
/// [`CARD_STUCK`] while something sent waits to land, says once per stall
/// what the oldest waiting batches hold: the title recordings in them (list,
/// recording, its pieces) and the pipelines those recordings bind (their
/// shaders). Called once a second by `line::watch`; takes the items' lock
/// only if it is free.
pub(crate) fn watch() {
    held_watch();
    static LAST: AtomicU64 = AtomicU64::new(u64::MAX);
    static SINCE: AtomicU64 = AtomicU64::new(0);
    static TOLD: AtomicU64 = AtomicU64::new(u64::MAX);
    let done = super::order::card().completed();
    let now = super::now_ns();
    if LAST.swap(done, Ordering::Relaxed) != done {
        SINCE.store(now, Ordering::Relaxed);
        return;
    }
    if now.saturating_sub(SINCE.load(Ordering::Relaxed)) < CARD_STUCK.as_nanos() as u64 || TOLD.load(Ordering::Relaxed) == done {
        return;
    }
    // What to say is collected under the lock (taken only if free; no call
    // that can wait), then said with it let go.
    struct Rec {
        value: u64,
        list: usize,
        number: u64,
        kind: u32,
        calls: u64,
        pieces: usize,
        pipelines: Vec<String>,
        /// Its calls: `op:arg,arg,..` (at most 4 words each, 160 calls).
        ops: String,
    }
    let (total, batches, recs) = {
        let Ok(i) = ITEMS.try_lock() else { return };
        let mut batches = Vec::new();
        let mut recs = Vec::new();
        for (key, (landing, keep, _)) in i.by_value.iter().filter(|(k, _)| k.0 > done).take(3) {
            let mut seen: Vec<*const crate::list::Recorded> = Vec::new();
            let mut host_lists = 0;
            for k in keep {
                if let Some(lists) = k.downcast_ref::<Vec<std::sync::Arc<super::HostList>>>() {
                    host_lists += lists.len();
                }
                let Some(r) = k.downcast_ref::<std::sync::Arc<crate::list::Recorded>>() else { continue };
                if seen.contains(&std::sync::Arc::as_ptr(r)) {
                    continue;
                }
                seen.push(std::sync::Arc::as_ptr(r));
                // `made`: never waits for or asks for a pipeline.
                #[cfg(windows)]
                let pipelines: Vec<String> = {
                    let mut names: Vec<String> = r.held.0.iter().filter_map(|h| h.made()).map(|p| p.name.clone()).collect();
                    names.sort();
                    names.dedup();
                    names
                };
                #[cfg(not(windows))]
                let pipelines: Vec<String> = Vec::new();
                recs.push(Rec {
                    value: key.0,
                    list: r.list,
                    number: r.number,
                    kind: r.kind,
                    calls: r.calls,
                    pieces: r.translated().map_or(0, |t| t.pieces.len()),
                    pipelines,
                    ops: {
                        use std::fmt::Write as _;
                        let mut o = String::new();
                        for (op, w) in crate::list::record::calls(&r.words).take(160) {
                            let _ = write!(o, " {op}:");
                            for x in w.iter().take(4) {
                                let _ = write!(o, "{x:x},");
                            }
                        }
                        o
                    },
                });
            }
            batches.push((key.0, landing.len(), seen.len(), host_lists));
        }
        (i.by_value.len(), batches, recs)
    };
    if batches.is_empty() {
        return;
    }
    TOLD.store(done, Ordering::Relaxed);
    let secs = now.saturating_sub(SINCE.load(Ordering::Relaxed)) / 1_000_000_000;
    tracing::error!(
        completed = done,
        waiting = total,
        secs,
        landing = doing_now(),
        held = held_now(),
        clobber_bytes = crate::budget::total(crate::budget::Counter::LandClobberBytes),
        frame = crate::frame::current(),
        "card stuck: its completed value has not moved while sent work waits; the oldest waiting batches follow"
    );
    for r in &recs {
        tracing::error!(
            value = r.value,
            list = format_args!("{:#x}", r.list),
            recording = r.number,
            kind = r.kind,
            calls = r.calls,
            pieces = r.pieces,
            pipelines = r.pipelines.len(),
            "card stuck: batch {} holds recording; pipelines: {}",
            r.value,
            r.pipelines.join(" ; ")
        );
        tracing::error!(value = r.value, recording = r.number, "card stuck: the recording's calls:{}", r.ops);
    }
    #[cfg(all(windows, feature = "diagnostics"))]
    crate::list::probe::report(recs.iter().map(|r| (r.list, r.number)).collect());
    #[cfg(all(windows, feature = "diagnostics"))]
    if let Some(m) = crate::list::marks::report() {
        tracing::error!("card stuck: dispatch marks: {m}");
    }
    for (value, landings, recordings, host_lists) in batches {
        tracing::error!(value, landings, recordings, host_lists, "card stuck: batch {value} in all");
    }
}

/// C10: a signal held over [`CARD_STUCK`] is said once (by its ticket): the
/// results it waits for have not landed (a harvest not asked, a range carried
/// for want of room, or a hang behind it).
fn held_watch() {
    static TOLD: AtomicU64 = AtomicU64::new(0);
    let (n, since, needs) = (HELD.load(Ordering::Relaxed), HELD_SINCE.load(Ordering::Relaxed), HELD_NEEDS.load(Ordering::Relaxed));
    if n == 0 || super::now_ns().saturating_sub(since) < CARD_STUCK.as_nanos() as u64 || TOLD.swap(needs, Ordering::Relaxed) == needs {
        return;
    }
    crate::budget::add(crate::budget::Counter::StuckWaits, 1);
    tracing::warn!(landing = doing_now(), line = held_now(), "results first: a signal is held for over 3 s");
}

/// How long the card's completed value may stand with work waiting before
/// [`watch`] speaks.
const CARD_STUCK: Duration = Duration::from_secs(3);

/// What the landing thread is doing and for how long, in words (no lock).
pub(crate) fn doing_now() -> String {
    let what = match DOING.load(Ordering::Relaxed) {
        0 => "waiting for something to land",
        1 => "waiting for the card",
        2 => "in a harvest's landed",
        3 => "in a readback entry",
        4 => "in a value store",
        5 => "in a fence set",
        7 => "letting held signals go",
        _ => "after an item's landings (checks, releases, drops)",
    };
    format!("{what} for {} ms", (super::now_ns() / 1_000_000).saturating_sub(DOING_SINCE.load(Ordering::Relaxed)))
}

/// Lands `what` once the host fence reaches `value`.
pub(crate) fn put(value: u64, what: Vec<Landing>) {
    put_keeping(value, what, Vec::new());
}

/// [`put`], holding `keep` until it has landed.
pub(crate) fn put_keeping(value: u64, what: Vec<Landing>, keep: Keep) {
    // C10: the signals here wait for the results of every batch handed over
    // so far (the line put this after handing over what it sent).
    let needs = if results_first() && what.iter().any(holds) { crate::memory::narrow::results_issued() } else { 0 };
    let mut i = items();
    let first = i.by_value.keys().next().copied();
    let key = (value, i.next);
    i.next += 1;
    i.by_value.insert(key, (what, keep, needs));
    drop(i);
    READY.notify_one();
    // The thread may be waiting on the card for something later.
    if first.is_some_and(|f| key < f) {
        super::order::card().interrupt();
    }
}

/// The host value everything up to which has landed.
pub(crate) fn landed() -> u64 {
    LANDED.load(Ordering::Acquire)
}

pub(crate) fn start() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new().name("victory-landing".into()).spawn(serve);
        if let Err(e) = spawned {
            crate::failed(&format!("no landing thread: {e}"));
        }
    });
}

fn serve() {
    crate::memory::held::landing_is_me();
    let card = super::order::card();
    let on = results_first();
    let mut hold = Hold::default();
    // The host value everything up to which has landed, signals held or not.
    let mut raw = 0u64;
    'serve: loop {
        if on && release(&mut hold, raw) {
            super::order::wake();
        }
        let (key, (what, keep, needs)) = {
            let mut i = items();
            loop {
                if let Some((&key, _)) = i.by_value.iter().next() {
                    if card.completed() >= key.0 {
                        let what = i.by_value.remove(&key).unwrap_or_default();
                        break (key, what);
                    }
                    drop(i);
                    doing(1);
                    card.wait(key.0);
                    doing(0);
                    if on && hold.ready(crate::memory::narrow::results_upto()) {
                        continue 'serve;
                    }
                    i = items();
                    continue;
                }
                // (Looked at under the items' lock: `results_moved` takes it
                // before it notifies.)
                if on && hold.ready(crate::memory::narrow::results_upto()) {
                    continue 'serve;
                }
                i = READY.wait(i).unwrap_or_else(|e| e.into_inner());
            }
        };
        let done = super::now_ns();
        // The readback protocol's checks: the entries as landed (against the
        // order they were sent in).
        let mut landed = Vec::new();
        let mut once = Vec::new();
        for l in what {
            match l {
                Landing::Readback(i, _) => landed.push(i.0),
                Landing::ReadbackOnce(i, _) => {
                    landed.push(i.0);
                    once.push(i);
                }
                _ => {}
            }
            if on {
                // (`upto` read afresh: this item's own `Harvested` may have moved it.)
                match hold.offer(key.0, needs, l, done, crate::memory::narrow::results_upto()) {
                    Some(l) => land(l, done),
                    None => crate::budget::add(crate::budget::Counter::ResultsHeld, 1),
                }
            } else {
                land(l, done);
            }
        }
        doing(6);
        crate::list::translate::checks::landed(key.0, &landed);
        // A harvest's readback entries go once landed (after the checks).
        let had_once = !once.is_empty();
        for i in once {
            crate::list::translate::checks::released(i.0);
            crate::memory::readback_done(i);
        }
        if had_once {
            // Their staging room is back, and a compare that overflowed has
            // carried its ranges: if ranges are carried, the line may ask a
            // harvest for them when nothing else is coming (the `wake`
            // below makes it look).
            crate::memory::narrow::entries_landed();
        }
        drop(keep);
        // Everything below the next item's value has landed.
        let next = items().by_value.keys().next().map(|k| k.0);
        let upto = match next {
            Some(n) if n <= key.0 => n.saturating_sub(1),
            _ => key.0,
        };
        raw = raw.max(upto);
        if on {
            release(&mut hold, raw);
        }
        publish(&hold, raw);
        super::order::wake();
        doing(0);
    }
}

/// Results before signals (C10; on by default since I1, `VICTORY_RESULTS_FIRST=0`
/// off): a batch's fence sets, values and timestamps are held until the card
/// results of every batch handed over before them have landed in title memory
/// ([`Hold`]). Off: they land with their batch (the old path, which loses a
/// title store made between "done" and the results' landing, digest 43).
pub(crate) fn results_first() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("VICTORY_RESULTS_FIRST").map_or(true, |v| v.trim() != "0"))
}

/// What the title sees as "done": held by [`Hold`] when results come first.
fn holds(l: &Landing) -> bool {
    matches!(l, Landing::FenceSet { .. } | Landing::Value { .. } | Landing::Timestamp { .. })
}

/// One signal held: the host value it came with, the results ticket it
/// waits for, and when the card finished it.
#[derive(Debug, PartialEq)]
pub(crate) struct Held {
    pub at: u64,
    pub needs: u64,
    pub landing: Landing,
    pub done: u64,
}

/// C10, results before signals. The landing used to store a batch's fence
/// sets, values and timestamps when the batch landed, but the batch's card
/// results reach title memory only with the readback of the next harvest
/// (`memory::narrow`). Told "done" in between, the title could store over a
/// result not yet landed: a store of the old value was not sent up (it
/// equals "last sent") and the late landing put the card's value back; any
/// other store was overwritten by the late landing. Now such a landing waits
/// here until every batch handed over before it was put has its results in
/// title memory (`narrow::Results`). First in, first out: a held signal
/// holds back the ones behind it, so a fence's values never go backwards.
/// The line still counts them as met by order (the landed value stays below
/// the first held one).
#[derive(Default)]
pub(crate) struct Hold {
    q: std::collections::VecDeque<Held>,
}

impl Hold {
    /// Lands `l` now (returned) or keeps it: kept if it is a signal and its
    /// results are not all in (`needs > upto`), or something is held before it.
    pub(crate) fn offer(&mut self, at: u64, needs: u64, l: Landing, done: u64, upto: u64) -> Option<Landing> {
        if !holds(&l) || (self.q.is_empty() && needs <= upto) {
            return Some(l);
        }
        self.q.push_back(Held { at, needs, landing: l, done });
        None
    }

    /// Whether the first held one may land now.
    pub(crate) fn ready(&self, upto: u64) -> bool {
        self.q.front().is_some_and(|h| h.needs <= upto)
    }

    /// The held ones that may land now, in order.
    pub(crate) fn take(&mut self, upto: u64) -> Vec<Held> {
        let mut out = Vec::new();
        while self.ready(upto) {
            out.extend(self.q.pop_front());
        }
        out
    }

    /// The host value of the first held one.
    pub(crate) fn first_at(&self) -> Option<u64> {
        self.q.front().map(|h| h.at)
    }

    pub(crate) fn len(&self) -> usize {
        self.q.len()
    }

    /// The first held one's ticket and when its card work finished.
    fn oldest(&self) -> Option<(u64, u64)> {
        self.q.front().map(|h| (h.needs, h.done))
    }
}

/// Lands what [`Hold`] lets go; whether anything went.
fn release(hold: &mut Hold, raw: u64) -> bool {
    let ready = hold.take(crate::memory::narrow::results_upto());
    if ready.is_empty() {
        return false;
    }
    let now = super::now_ns();
    doing(7);
    for h in ready {
        crate::budget::add(crate::budget::Counter::ResultsHoldNs, now.saturating_sub(h.done));
        land(h.landing, h.done);
    }
    publish(hold, raw);
    true
}

/// [`LANDED`] from `raw`, kept below the first held signal (the line counts
/// pending signals as met by order until they land), and the hold's gauges.
fn publish(hold: &Hold, raw: u64) {
    let landed = hold.first_at().map_or(raw, |a| raw.min(a.saturating_sub(1)));
    LANDED.fetch_max(landed, Ordering::AcqRel);
    HELD.store(hold.len() as u64, Ordering::Relaxed);
    let (needs, since) = hold.oldest().unwrap_or((0, 0));
    HELD_NEEDS.store(needs, Ordering::Relaxed);
    HELD_SINCE.store(since, Ordering::Relaxed);
}

/// The signals held now, the oldest one's ticket and its card finish (ns).
static HELD: AtomicU64 = AtomicU64::new(0);
static HELD_NEEDS: AtomicU64 = AtomicU64::new(0);
static HELD_SINCE: AtomicU64 = AtomicU64::new(0);

/// Signals held now (no lock).
pub(crate) fn held() -> u64 {
    HELD.load(Ordering::Relaxed)
}

/// The results the hold waits for moved off the landing thread
/// (`narrow::results_resolved`): the landing looks again.
pub(crate) fn results_moved() {
    super::order::card().interrupt();
    let _i = items();
    READY.notify_one();
}

/// The hold in words (watch and stall reports; no lock).
pub(crate) fn held_now() -> String {
    let n = HELD.load(Ordering::Relaxed);
    if n == 0 {
        return "no signal held".into();
    }
    format!(
        "{n} signals held, the oldest for {} ms waiting for results ticket {} (in title memory up to {}, issued {})",
        super::now_ns().saturating_sub(HELD_SINCE.load(Ordering::Relaxed)) / 1_000_000,
        HELD_NEEDS.load(Ordering::Relaxed),
        crate::memory::narrow::results_upto(),
        crate::memory::narrow::results_issued(),
    )
}

/// Does one landing item; `done` is when the card was seen to finish.
fn land(l: Landing, done: u64) {
    doing(match &l {
        Landing::Harvested(_) => 2,
        Landing::Readback(..) | Landing::ReadbackOnce(..) => 3,
        Landing::Value { .. } | Landing::Timestamp { .. } => 4,
        Landing::FenceSet { .. } => 5,
        Landing::Clamps(_) => 4,
    });
    match l {
        Landing::Harvested(epoch) => crate::memory::landed(epoch),
        #[cfg(windows)]
        Landing::Readback(index, through) => crate::memory::readback::land(index, through),
        #[cfg(windows)]
        Landing::ReadbackOnce(index, through) => crate::memory::readback::land(index, through),
        #[cfg(not(windows))]
        Landing::Readback(..) | Landing::ReadbackOnce(..) => {}
        Landing::Value { address, value, wide } => store(address, value, wide, done),
        Landing::Timestamp { address, system } => {
            // (C10 review: as of the card's finish, so a held timestamp does
            // not carry the hold.)
            let age = super::now_ns().saturating_sub(done);
            let value = if system { system_timestamp(age) } else { card_timestamp().saturating_sub(age / (1_000_000_000 / super::TIMESTAMP_FREQUENCY)) };
            store(address, value, true, done);
        }
        Landing::FenceSet { fence, value } => super::fence::set(fence.0 as *const _, value, done),
        #[cfg(windows)]
        Landing::Clamps(id) => crate::indirect::land(id),
        #[cfg(not(windows))]
        Landing::Clamps(_) => {}
    }
}

fn store(address: u64, value: u64, wide: bool, done: u64) {
    if address == 0 {
        return;
    }
    // SAFETY: the title names writable memory of its own (GPU addresses are
    // CPU addresses).
    unsafe {
        if wide {
            (address as *mut u64).write_unaligned(value);
        } else {
            (address as *mut u32).write_unaligned(value as u32);
        }
    }
    super::fence::wake_address(address as *const _);
    super::fence::stored(address, done);
}

/// The card's clock: [`super::TIMESTAMP_FREQUENCY`] ticks a second since the
/// start (our card work is on the CPU's timeline).
fn card_timestamp() -> u64 {
    super::now_ns() / (1_000_000_000 / super::TIMESTAMP_FREQUENCY)
}

/// The CPU's performance counter, `age` ns ago.
fn system_timestamp(age: u64) -> u64 {
    #[cfg(windows)]
    {
        let (mut count, mut freq) = (0, 0);
        // SAFETY: valid out pointers.
        unsafe {
            windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut count);
            windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut freq);
        }
        (count as u64).saturating_sub((u128::from(age) * freq as u128 / 1_000_000_000) as u64)
    }
    #[cfg(not(windows))]
    {
        let _ = age;
        0
    }
}

/// Waits until nothing is left to land (bench only); whether that happened
/// before `deadline`.
pub(crate) fn settle(deadline: Instant) -> bool {
    loop {
        if items().by_value.is_empty() && HELD.load(Ordering::Relaxed) == 0 {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// C10: the hold on its own.
#[cfg(test)]
mod hold_tests {
    use super::*;

    fn value(v: u64) -> Landing {
        Landing::Value { address: 0x100, value: v, wide: false }
    }

    #[test]
    fn only_signals_wait_and_they_go_in_order() {
        let mut h = Hold::default();
        assert_eq!(h.offer(1, 0, value(1), 0, 0), Some(value(1)), "nothing to wait for");
        assert_eq!(h.offer(2, 3, value(2), 0, 0), None, "its results are not in");
        // Not signals: never held, even behind a held one.
        let rb = Landing::ReadbackOnce(crate::memory::ReadbackIndex(4), crate::memory::HarvestEpoch(1));
        assert_eq!(h.offer(3, 9, rb, 0, 0), Some(rb));
        assert_eq!(h.offer(3, 9, Landing::Harvested(crate::memory::HarvestEpoch(2)), 0, 0), Some(Landing::Harvested(crate::memory::HarvestEpoch(2))));
        assert_eq!(h.offer(3, 9, Landing::Clamps(1), 0, 0), Some(Landing::Clamps(1)));
        // A signal whose results are in waits behind the held one.
        assert_eq!(h.offer(4, 0, value(4), 0, 9), None, "behind a held signal");
        let ts = Landing::Timestamp { address: 8, system: false };
        assert_eq!(h.offer(5, 9, ts, 0, 0), None);
        assert_eq!((h.len(), h.first_at()), (3, Some(2)));
        assert!(!h.ready(2) && h.take(2).is_empty());
        let got: Vec<u64> = h.take(3).iter().map(|x| x.at).collect();
        assert_eq!(got, vec![2, 4], "the first, and the one behind it whose results are in");
        assert_eq!(h.first_at(), Some(5));
        assert_eq!(h.take(9).len(), 1);
        assert_eq!(h.first_at(), None);
    }
}
