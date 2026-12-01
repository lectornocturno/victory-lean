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
    by_value: BTreeMap<(u64, u64), (Vec<Landing>, Keep)>,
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
        for (key, (landing, keep)) in i.by_value.iter().filter(|(k, _)| k.0 > done).take(3) {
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
    let mut i = items();
    let first = i.by_value.keys().next().copied();
    let key = (value, i.next);
    i.next += 1;
    i.by_value.insert(key, (what, keep));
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
    loop {
        let (key, (what, keep)) = {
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
                    i = items();
                    continue;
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
            land(l, done);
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
        LANDED.fetch_max(upto, Ordering::AcqRel);
        super::order::wake();
        doing(0);
    }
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
            let value = if system { system_timestamp() } else { card_timestamp() };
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

fn system_timestamp() -> u64 {
    #[cfg(windows)]
    {
        let mut count = 0;
        // SAFETY: a valid out pointer.
        unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut count) };
        count as u64
    }
    #[cfg(not(windows))]
    0
}

/// Waits until nothing is left to land (bench only); whether that happened
/// before `deadline`.
pub(crate) fn settle(deadline: Instant) -> bool {
    loop {
        if items().by_value.is_empty() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}
