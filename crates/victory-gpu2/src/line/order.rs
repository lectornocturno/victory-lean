//! The line itself: what the title gave each queue, in its order, and the
//! submit thread that sends it to the one host queue.
//!
//! Each title queue has a line of entries (a submission, a fence wait, a
//! signal, a present). The submit thread looks at every queue's first entry,
//! in the order the entries came in, and sends each whose gates are met;
//! within a queue the title's order holds, always. A submission waits until
//! its lists are translated, then unfolds into its lists' pieces (cut at
//! value waits), each with its own gates.
//!
//! What the submit thread does is order, gates, stitch and send, and nothing
//! else: the work behind a gate (translation, the harvest, the heap sync) is
//! done by workers, and landing by the landing thread. Its worked time goes
//! to `budget::Counter::SubmitNs`.
//!
//! **Met by order** ([`State::met`]): a fence or value gate is met when the
//! fence or memory holds the value, or when something already sent will set
//! it when it lands: the host queue runs in order, so whatever is sent after
//! it runs after it. That is what keeps the line from waiting on the card.
//!
//! The line is bounded by presents: a present returns to the title once the
//! one before it was sent ([`present`]).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use super::{FenceRef, Gate, Landing, PresentJob, TitleQueue};
use crate::budget::{self, Counter};
use crate::list::Recorded;
use crate::memory::instr::AskWhy;

/// Where the line sends: the host queue, its fence and the swap chain
/// (`crate::host` on Windows; [`Immediate`] in tests and native builds).
pub(crate) trait Card: Send + Sync {
    /// Sends host lists in order, then signals the host fence: the value it
    /// will reach once they have run.
    fn send(&self, lists: &[&super::HostList]) -> u64;
    /// Records and sends what shows a frame, presents it, and signals: the
    /// value.
    fn present(&self, job: &PresentJob) -> u64;
    /// The host fence's value now.
    fn completed(&self) -> u64;
    /// Blocks until the host fence reaches `value` or [`Card::interrupt`] is
    /// called; whether it was reached.
    fn wait(&self, value: u64) -> bool;
    /// Ends a [`Card::wait`] early.
    fn interrupt(&self);
}

/// A card that finishes everything at once (tests, native builds).
#[derive(Default)]
pub(crate) struct Immediate {
    value: AtomicU64,
}

impl Card for Immediate {
    fn send(&self, _: &[&super::HostList]) -> u64 {
        self.value.fetch_add(1, Relaxed) + 1
    }
    fn present(&self, _: &PresentJob) -> u64 {
        self.value.fetch_add(1, Relaxed) + 1
    }
    fn completed(&self) -> u64 {
        self.value.load(Relaxed)
    }
    fn wait(&self, value: u64) -> bool {
        self.completed() >= value
    }
    fn interrupt(&self) {}
}

static CARD: OnceLock<Box<dyn Card>> = OnceLock::new();

/// The card the line sends to (made once, on first use).
pub(crate) fn card() -> &'static dyn Card {
    CARD.get_or_init(|| {
        #[cfg(windows)]
        {
            Box::new(crate::host::host())
        }
        #[cfg(not(windows))]
        {
            Box::new(Immediate::default())
        }
    })
    .as_ref()
}

/// What an entry does once its gates are met.
enum What {
    /// The lists of one submission (unfolded into pieces once translated).
    Submit(Vec<Arc<Recorded>>),
    /// One piece of a list: its host list and its landing. `keep` holds the
    /// recording (its host lists and readback entries) until the batch lands.
    /// `reads`: what it names (`memory::scope`): its harvest looks at least at that.
    Piece {
        host: Option<Arc<super::HostList>>,
        landing: Vec<Landing>,
        keep: Arc<Recorded>,
        written: Arc<Vec<(u64, u64)>>,
        reads: Arc<crate::memory::scope::Reads>,
    },
    /// A queue's signal: landing only, behind the queue's earlier work.
    Signal(Landing),
    /// A frame to show.
    Present(PresentJob),
    /// A fence wait: only its gate.
    Wait,
}

struct Entry {
    seq: u64,
    gates: Vec<Gate>,
    what: What,
    /// The harvest was asked for (its gate is in `gates`).
    harvest_asked: bool,
    /// The harvest the piece goes with ([`Gate::Harvest`]).
    harvest: Option<crate::memory::HarvestEpoch>,
    /// The harvest asked for when its submission unfolded, and the gates
    /// that were met before that asking (that harvest began after anything
    /// the title wrote in response to them). Emptied whenever any gate is
    /// found unmet: value gates need not stay met (an "equal" can fall and
    /// rise again after the title wrote in between).
    submission_harvest: Option<crate::memory::HarvestEpoch>,
    pre_met: Vec<Gate>,
    /// When it was first found blocked, and whether that was reported.
    blocked: Option<Instant>,
    told: bool,
    /// (2.8j census, counters only) Harvests begun when the title made the
    /// call that put it ([`crate::memory::begins`]); whether it stood at a
    /// gate other than its harvest; whether a gate fell after its harvest
    /// was asked.
    call_begins: u64,
    held_at_gate: bool,
    fell: bool,
}

impl Entry {
    fn new(seq: u64, gates: Vec<Gate>, what: What) -> Self {
        Entry {
            seq,
            gates,
            what,
            harvest_asked: false,
            harvest: None,
            submission_harvest: None,
            pre_met: Vec::new(),
            blocked: None,
            told: false,
            call_begins: 0,
            held_at_gate: false,
            fell: false,
        }
    }
}

#[derive(Default)]
struct QueueLine {
    entries: VecDeque<Entry>,
    /// The host fence value of this queue's last work sent (0: none).
    last_card: u64,
    /// (2.8j census) What last let the queue go on: a fence wait that went
    /// (2 set by our landing, 3 by the CPU, 4 met by order) or a piece that
    /// had stood (5 at its harvest only, 6 at a gate), with the entries put
    /// by then ([`State::next_seq`]); and the last wait met by the CPU's
    /// `Signal`: the entries put and the harvests begun when it went.
    released: Option<(usize, u64)>,
    cpu_wait: Option<(u64, u64)>,
}

/// A value something sent will store when it lands, and the host value it
/// lands at (`u64::MAX` while not yet signalled).
#[derive(Clone, Copy)]
struct Pending {
    value: u64,
    card: u64,
}

struct State {
    queues: Vec<QueueLine>,
    next_seq: u64,
    /// Entries put in and sent (taken off their queue), for the bench.
    put: u64,
    sent: u64,
    /// Presents in the line, not yet sent.
    presents: usize,
    pending_fences: BTreeMap<usize, Pending>,
    pending_values: BTreeMap<u64, Pending>,
    /// (2.8j census) The last value our landing stored at each address
    /// ([`Landing::Value`]s that landed; a short map, emptied when long).
    landed_values: BTreeMap<u64, u64>,
    /// (Tests) The reasons of the asks this state made, in order.
    #[cfg(test)]
    asked: Vec<AskWhy>,
}

struct Line {
    state: Mutex<State>,
    /// Something for the submit thread to look at.
    work: Condvar,
    /// Something was sent (presents and `settle` wait on it).
    moved: Condvar,
}

static LINE: Line = Line { state: Mutex::new(State::new()), work: Condvar::new(), moved: Condvar::new() };

impl State {
    const fn new() -> Self {
        State {
            queues: Vec::new(),
            next_seq: 0,
            put: 0,
            sent: 0,
            presents: 0,
            pending_fences: BTreeMap::new(),
            pending_values: BTreeMap::new(),
            landed_values: BTreeMap::new(),
            #[cfg(test)]
            asked: Vec::new(),
        }
    }
}

fn lock() -> MutexGuard<'static, State> {
    LINE.state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Puts an entry at the end of `queue`'s line and has the line looked at.
fn put(queue: TitleQueue, gates: Vec<Gate>, what: What) {
    start();
    let mut s = lock();
    let q = usize::from(queue.0);
    if s.queues.len() <= q {
        s.queues.resize_with(q + 1, QueueLine::default);
    }
    let seq = s.next_seq;
    s.next_seq += 1;
    s.put += 1;
    if matches!(what, What::Present(_)) {
        s.presents += 1;
    }
    let mut e = Entry::new(seq, gates, what);
    e.call_begins = crate::memory::begins();
    s.queues[q].entries.push_back(e);
    drop(s);
    LINE.work.notify_one();
}

/// A submission's lists go into the line.
pub(crate) fn submit(queue: TitleQueue, lists: Vec<Arc<Recorded>>) {
    let gates = lists.iter().map(|r| Gate::Translated { list: r.list, recording: r.number }).collect();
    put(queue, gates, What::Submit(lists));
}

/// A queue's signal goes into the line.
pub(crate) fn signal(queue: TitleQueue, fence: FenceRef, value: u64) {
    put(queue, Vec::new(), What::Signal(Landing::FenceSet { fence, value }));
}

/// A queue's fence wait goes into the line.
pub(crate) fn wait(queue: TitleQueue, fence: FenceRef, value: u64) {
    put(queue, vec![Gate::Fence { fence, value }], What::Wait);
}

/// The presents the line holds ahead (unsent) before a present returns.
const PRESENTS_AHEAD: usize = 1;

/// A present goes into the line; returns once the line holds no more than
/// [`PRESENTS_AHEAD`] unsent presents.
pub(crate) fn present(queue: TitleQueue, job: PresentJob) {
    put(queue, Vec::new(), What::Present(job));
    let since = Instant::now();
    let mut told = false;
    let mut s = lock();
    while s.presents > PRESENTS_AHEAD {
        s = LINE.moved.wait_timeout(s, Duration::from_secs(1)).unwrap_or_else(|e| e.into_inner()).0;
        if !told && since.elapsed() > STUCK {
            told = true;
            budget::add(Counter::StuckWaits, 1);
            tracing::warn!(frame = job.frame, line = %s.summary(), "the title has waited in PresentX for over 2 s");
        }
    }
    drop(s);
    // A wait on us before the card, which `title_wait_ms` cannot see (2.8f).
    budget::add_since(Counter::PresentWaitNs, since);
    // (2.8l, `VICTORY_FRAME_TRACE=1`; one cached test when off.) The present's row of the frame trace.
    crate::ftrace::record(since.elapsed());
}

/// The highest host value signalled so far (sends and presents).
static SENT: AtomicU64 = AtomicU64::new(0);

/// The highest host value signalled so far: anything the card may still
/// read through an object let go now has landed once
/// `landing::landed() >= sent()` (descriptor slots' objects, released heaps).
pub(crate) fn sent() -> u64 {
    SENT.load(Relaxed)
}

/// What the submit thread is doing: 0 looking or idle, 1 sending, 2
/// presenting; and since when ([`super::now_ns`]).
static DOING: AtomicU64 = AtomicU64::new(0);
static DOING_SINCE: AtomicU64 = AtomicU64::new(0);

fn doing(what: u64) {
    DOING_SINCE.store(super::now_ns(), Relaxed);
    DOING.store(what, Relaxed);
}

/// Reports a submit thread inside a host call for over 2 s (once a call);
/// called every second (`line::watch`).
pub(crate) fn watch() {
    static TOLD: AtomicU64 = AtomicU64::new(u64::MAX);
    let (what, since) = (DOING.load(Relaxed), DOING_SINCE.load(Relaxed));
    if what != 0 && super::now_ns() - since > STUCK.as_nanos() as u64 && TOLD.swap(since, Relaxed) != since {
        budget::add(Counter::StuckWaits, 1);
        let call = if what == 1 { "sending" } else { "presenting" };
        tracing::warn!(call, "the submit thread has been in a host call for over 2 s");
    }
}

/// Something an entry may stand at moved (a fence signalled by the CPU, a
/// recording translated, something landed).
pub(crate) fn wake() {
    // The flag closes the window between the submit thread's last look and
    // its wait (a notify while it is still in `pass` would be lost).
    WOKEN.store(true, std::sync::atomic::Ordering::Release);
    LINE.work.notify_one();
}

/// Set by [`wake`]; the submit thread looks again instead of waiting.
static WOKEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// (entries put in, entries sent) since the start.
pub(crate) fn progress() -> (u64, u64) {
    let s = lock();
    (s.put, s.sent)
}

/// Waits until the line is empty and the card has run what was sent
/// (bench only: the title never waits like this); whether that happened
/// within `limit`.
pub(crate) fn settle(limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    let mut s = lock();
    while s.queues.iter().any(|q| !q.entries.is_empty()) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        s = LINE.moved.wait_timeout(s, left.min(Duration::from_millis(10))).unwrap_or_else(|e| e.into_inner()).0;
    }
    drop(s);
    super::landing::settle(deadline)
}

fn start() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        super::landing::start();
        let spawned = std::thread::Builder::new().name("victory-submit".into()).spawn(serve);
        if let Err(e) = spawned {
            crate::failed(&format!("no submit thread: {e}"));
        }
    });
}

/// How often the line looks again while an entry stands at a value in
/// memory (which the title's CPU may write without telling us).
const POLL: Duration = Duration::from_millis(1);

/// The longest the submit thread sleeps with nothing to poll.
const IDLE: Duration = Duration::from_millis(20);

/// How long an entry may stand at its gates before it is reported.
const STUCK: Duration = Duration::from_secs(2);

/// The submit thread.
fn serve() {
    let card = card();
    let mut s = lock();
    loop {
        let began = Instant::now();
        let polling;
        (s, polling) = pass(s, card);
        budget::add_since(Counter::SubmitNs, began);
        if WOKEN.swap(false, std::sync::atomic::Ordering::AcqRel) {
            continue;
        }
        if polling {
            s = LINE.work.wait_timeout(s, POLL).unwrap_or_else(|e| e.into_inner()).0;
        } else {
            // Bounded: a wake between the flag's look and this wait (its
            // notify is not under the lock) costs at most IDLE.
            s = LINE.work.wait_timeout(s, IDLE).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

/// Reads the 4 or 8 bytes at a title address without faulting: `None` if
/// they cannot be read. shortcut: such a wait counts as met (the old core's
/// rule).
fn read_value(address: u64, wide: bool) -> Option<u64> {
    let bytes = if wide { 8 } else { 4 };
    let mut raw = [0u8; 8];
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut done = 0usize;
        // SAFETY: the kernel reads; a page not there fails the call instead
        // of faulting.
        let ok = unsafe {
            ReadProcessMemory(GetCurrentProcess(), address as *const _, raw.as_mut_ptr().cast(), bytes, &mut done)
        };
        (ok != 0 && done == bytes).then(|| u64::from_le_bytes(raw))
    }
    #[cfg(not(windows))]
    {
        if address == 0 {
            return None;
        }
        // SAFETY: tests pass their own memory.
        unsafe { std::ptr::copy_nonoverlapping(address as *const u8, raw.as_mut_ptr(), bytes) };
        Some(u64::from_le_bytes(raw))
    }
}

/// How a gate is met.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Met {
    No,
    /// By what the title can see now (a fence's value, memory): the title
    /// may have written memory in response, so a harvest that began before
    /// this was seen does not cover it.
    Seen,
    /// By order only (a store or signal sent and not landed), or not a
    /// title-visible gate: nothing the title did in response can exist yet.
    Order,
}

impl State {
    /// Whether `gate` is met now, or by order (see the module's text).
    fn met(&self, gate: &Gate) -> bool {
        self.met_how(gate) != Met::No
    }

    /// How `gate` is met.
    fn met_how(&self, gate: &Gate) -> Met {
        let by = |seen: bool, order: bool| if seen { Met::Seen } else if order { Met::Order } else { Met::No };
        match *gate {
            Gate::Translated { .. } => Met::Order, // checked by the submission
            Gate::Fence { fence, value } => by(
                super::fence::completed(fence.0 as *const _) >= value,
                self.pending_fences.get(&fence.0).is_some_and(|p| p.value >= value),
            ),
            Gate::Value { address, comparison, reference, wide } => {
                let now = match read_value(address, wide) {
                    Some(v) => v,
                    None => {
                        static ONCE: std::sync::Once = std::sync::Once::new();
                        ONCE.call_once(|| {
                            tracing::warn!(address = format_args!("{address:#x}"), "a value waited for cannot be read: the wait counts as met");
                        });
                        return Met::Seen;
                    }
                };
                by(
                    super::compares(now, comparison, reference, wide),
                    self.pending_values.get(&address).is_some_and(|p| super::compares(p.value, comparison, reference, wide)),
                )
            }
            Gate::HeapSynced(epoch) => by(false, crate::descriptor::synced() >= epoch),
            Gate::Harvest(epoch) => by(false, crate::memory::harvested(epoch)),
        }
    }

    /// The line in a few words: each queue's entries and what its first one
    /// stands at.
    fn summary(&self) -> String {
        let mut out = format!("presents {}", self.presents);
        for (i, q) in self.queues.iter().enumerate() {
            let Some(e) = q.entries.front() else { continue };
            let what = match e.what {
                What::Submit(_) => "submission",
                What::Piece { .. } => "piece",
                What::Signal(_) => "signal",
                What::Present(_) => "present",
                What::Wait => "wait",
            };
            let unmet: Vec<&Gate> = e.gates.iter().filter(|g| !self.met(g)).collect();
            out += &format!("; queue {i}: {} entries, first a {what}, unmet {unmet:?}", q.entries.len());
        }
        out
    }

    /// Notes what `landing` will store once it lands at host value `card`.
    fn pending(&mut self, landing: &[Landing], card: u64) {
        for l in landing {
            match *l {
                Landing::FenceSet { fence, value } => {
                    self.pending_fences.insert(fence.0, Pending { value, card });
                }
                Landing::Value { address, value, .. } => {
                    self.pending_values.insert(address, Pending { value, card });
                }
                Landing::Timestamp { .. } | Landing::Readback(..) | Landing::ReadbackOnce(..) | Landing::Harvested(_) | Landing::Clamps(_) => {}
            }
        }
    }

    /// Gives the pending stores of what was just signalled their host value.
    fn signalled(&mut self, card: u64) {
        for p in self.pending_fences.values_mut().chain(self.pending_values.values_mut()) {
            if p.card == u64::MAX {
                p.card = card;
            }
        }
    }

    /// Forgets pending stores that have landed (memory holds them now).
    fn landed(&mut self, landed: u64) {
        self.pending_fences.retain(|_, p| p.card > landed);
        // (2.8j census) What landed, kept by address.
        let mut kept = std::mem::take(&mut self.landed_values);
        self.pending_values.retain(|&a, p| {
            if p.card > landed {
                return true;
            }
            kept.insert(a, p.value);
            false
        });
        if kept.len() > 4096 {
            kept.clear();
        }
        self.landed_values = kept;
    }

    /// (2.8j census) What memory holds at `e`'s gates seen met since its
    /// unfold (not before it): 0 what a store of ours not yet landed would
    /// store too, 1 the last value our landing stored there, 2 other (the
    /// worst of them).
    fn seen_class(&self, e: &Entry) -> usize {
        let mut worst = 0;
        for g in &e.gates {
            if !matches!(g, Gate::Fence { .. } | Gate::Value { .. }) || e.pre_met.contains(g) || self.met_how(g) != Met::Seen {
                continue;
            }
            let c = match *g {
                Gate::Value { address, comparison, reference, wide } => {
                    let low = if wide { u64::MAX } else { 0xffff_ffff };
                    if self.pending_values.get(&address).is_some_and(|p| super::compares(p.value, comparison, reference, wide)) {
                        0
                    } else if read_value(address, wide)
                        .is_some_and(|v| self.landed_values.get(&address).is_some_and(|&l| (l ^ v) & low == 0))
                    {
                        1
                    } else {
                        2
                    }
                }
                _ => 2,
            };
            worst = worst.max(c);
        }
        worst
    }

}

/// One look at the line: sends what may go, oldest first. Returns the guard
/// back and whether an entry stands at a value in memory (look again soon).
/// Presents are made with the lock let go.
fn pass(mut s: MutexGuard<'static, State>, card: &'static dyn Card) -> (MutexGuard<'static, State>, bool) {
    {
        s.landed(super::landing::landed());
        // Pieces taken but not yet signalled: their host lists and landing,
        // and the queues they belong to.
        let mut lists: Vec<Arc<super::HostList>> = Vec::new();
        let mut landing: Vec<Landing> = Vec::new();
        let mut keep: super::landing::Keep = Vec::new();
        let mut queues: Vec<usize> = Vec::new();
        // What the pieces taken write (handed to the spine at send).
        let mut written: Vec<Arc<Vec<(u64, u64)>>> = Vec::new();
        let mut polling = false;
        // Whether this look sent anything.
        let mut moved = false;
        loop {
            // The queue whose first entry came in first and may go.
            let mut order: Vec<(u64, usize)> =
                s.queues.iter().enumerate().filter_map(|(i, q)| q.entries.front().map(|e| (e.seq, i))).collect();
            order.sort_unstable();
            let mut went = false;
            for (_, q) in order {
                match s.step(q) {
                    Step::Blocked { value } => polling |= value,
                    Step::Unfolded => went = true,
                    Step::Dropped { after } => {
                        if after == u64::MAX {
                            // Its signal is in the batch being taken: this
                            // queue goes with that batch's host value.
                            if !queues.contains(&q) {
                                queues.push(q);
                            }
                        } else {
                            s.queues[q].last_card = s.queues[q].last_card.max(after);
                        }
                        s.sent += 1;
                        went = true;
                    }
                    Step::Piece { host, landing: mut l, keep: recording, harvest, written: w } => {
                        // The batch's harvest: its card work goes first, and
                        // its landing comes before the batch's readbacks.
                        if let Some(mut h) = harvest.and_then(crate::memory::take_harvest) {
                            crate::list::translate::checks::took();
                            l = batch_landing(&h, l);
                            #[cfg(windows)]
                            for list in std::mem::take(&mut h.work.host) {
                                lists.push(Arc::new(super::HostList { list, allocator: None }));
                            }
                            lists.extend(std::mem::take(&mut h.work.lists).into_iter().map(Arc::new));
                        }
                        written.push(w);
                        s.pending(&l, u64::MAX);
                        lists.extend(host);
                        landing.extend(l);
                        keep.push(Box::new(recording));
                        queues.push(q);
                        s.sent += 1;
                        went = true;
                    }
                    Step::Signal(l) => {
                        // Behind this queue's own earlier work only; if that
                        // was taken in this look, signal it first.
                        if queues.contains(&q) {
                            s.flush(card, &mut lists, &mut landing, &mut keep, &mut queues, &mut written);
                        }
                        let mut at = s.queues[q].last_card;
                        // C10 (review): with results first a signal may be
                        // held behind one of another queue at a higher host
                        // value; put at its own queue's value, which may have
                        // landed already, the line would forget it as pending
                        // (`landed`) while it is still held. At the highest
                        // value sent it is ordered after everything sent and
                        // waits for nothing more (it waits for every ticket
                        // issued in any case).
                        if super::landing::results_first() {
                            at = at.max(SENT.load(Relaxed));
                        }
                        s.pending(std::slice::from_ref(&l), at);
                        super::landing::put(at, vec![l]);
                        s.sent += 1;
                        went = true;
                    }
                    Step::Present(job) => {
                        s.flush(card, &mut lists, &mut landing, &mut keep, &mut queues, &mut written);
                        s.sent += 1;
                        s.presents -= 1;
                        // The swap chain may block: not under the lock.
                        drop(s);
                        doing(2);
                        let at = card.present(&job);
                        doing(0);
                        SENT.fetch_max(at, Relaxed);
                        s = lock();
                        s.queues[q].last_card = at;
                        LINE.moved.notify_all();
                        went = true;
                    }
                }
                if went {
                    break;
                }
            }
            if !went {
                break;
            }
            moved = true;
        }
        s.flush(card, &mut lists, &mut landing, &mut keep, &mut queues, &mut written);
        // Nothing else to send: a finished harvest whose readbacks no batch
        // took goes on its own (its card work, then a signal; its landing:
        // the readbacks, then `Harvested`), so card results reach title
        // memory without waiting for the title's next submission.
        if !moved
            && let Some(epoch) = crate::memory::untaken_readbacks()
            && let Some(mut h) = crate::memory::take_harvest(epoch)
        {
            crate::list::translate::checks::took();
            let mut alone: Vec<Arc<super::HostList>> = Vec::new();
            #[cfg(windows)]
            for list in std::mem::take(&mut h.work.host) {
                alone.push(Arc::new(super::HostList { list, allocator: None }));
            }
            alone.extend(std::mem::take(&mut h.work.lists).into_iter().map(Arc::new));
            let l = batch_landing(&h, Vec::new());
            let entries: Vec<u16> = l.iter().filter_map(|x| if let Landing::ReadbackOnce(i, _) = x { Some(i.0) } else { None }).collect();
            let refs: Vec<&super::HostList> = alone.iter().map(|x| x.as_ref()).collect();
            doing(1);
            let at = {
                // (No fetch of a sealed tile between the send and its note.)
                let _send = crate::memory::send_order();
                let at = card.send(&refs);
                crate::memory::harvests_sent();
                at
            };
            doing(0);
            crate::list::translate::checks::sent(at, &entries);
            SENT.fetch_max(at, Relaxed);
            s.signalled(at);
            ALONE.fetch_add(1, Relaxed);
            super::landing::put_keeping(at, l, vec![Box::new(alone)]);
        }
        // Ranges a harvest could not read back for want of room, or whose
        // compare overflowed, wait in the hand-over for the next harvest
        // (`memory::narrow`: carried). With nothing sent in this look and no
        // submission waiting, no harvest is coming for them: one is asked
        // for, as `flush` asks one behind a batch that wrote (the harvest's
        // readbacks then go alone, above). Once per landing that came while
        // they were carried, so a range that still finds no room does not
        // keep the harvest worker turning. Here: one atomic looked at when
        // the line is otherwise idle.
        if !moved && s.queues.iter().all(|q| q.entries.is_empty()) && crate::memory::narrow::carried_wants_harvest() {
            CARRIED_ASKS.fetch_add(1, Relaxed);
            crate::memory::request_harvest_why(AskWhy::Carried);
        } else if !moved && super::landing::results_first() && super::landing::held() > 0 && crate::memory::narrow::carried_now() {
            // C10 (review): a held signal may wait for carried ranges with
            // no landing to come (no entry out, a list not recorded, a
            // harvest that died) and a title that waits on it submits
            // nothing: a harvest is asked for them, at most every 20 ms.
            static LAST: AtomicU64 = AtomicU64::new(0);
            let now = super::now_ns();
            if now.saturating_sub(LAST.load(Relaxed)) >= 20_000_000 {
                LAST.store(now, Relaxed);
                CARRIED_ASKS.fetch_add(1, Relaxed);
                crate::memory::request_harvest_why(AskWhy::Carried);
            }
        }
        LINE.moved.notify_all();
        (s, polling)
    }
}

/// Harvests asked for carried ranges alone (no submission was coming).
pub(crate) static CARRIED_ASKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Harvests whose readbacks were sent alone (no batch took them).
pub(crate) static ALONE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A batch's landing once it took harvest `h`: the harvests' readback
/// entries first, each with its own `through` (`memory::narrow`: before
/// `Harvested`, which lets later harvests drop the undo entries they need),
/// then `Harvested`, then the pieces' own landing, whose readbacks take the
/// take's `through`.
fn batch_landing(h: &crate::memory::Harvest, mut l: Vec<Landing>) -> Vec<Landing> {
    for x in l.iter_mut() {
        if let Landing::Readback(_, through) = x {
            *through = h.through;
        }
    }
    let mut out: Vec<Landing> = h.readbacks.iter().map(|&(i, t)| Landing::ReadbackOnce(i, t)).collect();
    out.push(Landing::Harvested(h.epoch));
    out.extend(l);
    out
}

impl State {
    /// Signals what was taken in this look, as one host submission.
    fn flush(
        &mut self,
        card: &dyn Card,
        lists: &mut Vec<Arc<super::HostList>>,
        landing: &mut Vec<Landing>,
        keep: &mut super::landing::Keep,
        queues: &mut Vec<usize>,
        written: &mut Vec<Arc<Vec<(u64, u64)>>>,
    ) {
        if queues.is_empty() {
            return;
        }
        let refs: Vec<&super::HostList> = lists.iter().map(|l| l.as_ref()).collect();
        doing(1);
        // What these pieces write is read back by the next harvest
        // (`memory::narrow`; `Arc` moves, no per-range work here). Handed
        // BEFORE the send: from here until its readback lands the ranges count
        // as in flight, so no harvest joins sync copies over them; after the
        // send the batch could land and its recording drop first.
        let wrote = written.iter().any(|w| !w.is_empty());
        crate::memory::narrow::handed(std::mem::take(written));
        let at = {
            // (No fetch of a sealed tile between the send and its note.)
            let _send = crate::memory::send_order();
            let at = card.send(&refs);
            crate::memory::harvests_sent();
            at
        };
        doing(0);
        // A harvest after this batch reads its results back, whether or not
        // the title submits again (sent alone if no batch takes it).
        if wrote && (super::landing::results_first() || self.queues.iter().all(|q| q.entries.is_empty())) {
            // (Only when nothing waits in any queue: a waiting submission asks
            // a harvest of its own, which reads these ranges back. C10: with
            // results first, always: this batch's signals wait for that
            // readback, and a submission waiting at a gate may have asked
            // its harvest before this batch was sent.)
            crate::memory::request_harvest_why(AskWhy::Flush);
        }
        // The readback protocol's checks: what this batch names.
        let entries: Vec<u16> = landing
            .iter()
            .filter_map(|l| match l {
                Landing::Readback(i, _) | Landing::ReadbackOnce(i, _) => Some(i.0),
                _ => None,
            })
            .collect();
        crate::list::translate::checks::sent(at, &entries);
        SENT.fetch_max(at, Relaxed);
        self.signalled(at);
        for &q in queues.iter() {
            self.queues[q].last_card = at;
        }
        // The host lists sent are held with the recordings until landing.
        keep.push(Box::new(std::mem::take(lists)));
        super::landing::put_keeping(at, std::mem::take(landing), std::mem::take(keep));
        lists.clear();
        queues.clear();
    }

    /// Looks at queue `q`'s first entry.
    fn step(&mut self, q: usize) -> Step {
        let blocked = |e: &mut Entry, gate: Option<&Gate>| {
            let since = *e.blocked.get_or_insert_with(Instant::now);
            if !e.told && since.elapsed() > STUCK {
                e.told = true;
                budget::add(Counter::StuckWaits, 1);
                tracing::warn!(queue = q, gate = ?gate, "an entry of the line stands at its gate for over 2 s");
            }
            Step::Blocked { value: matches!(gate, Some(Gate::Value { .. })) }
        };
        // A submission unfolds once its lists are translated.
        {
            let Some(e) = self.queues[q].entries.front_mut() else {
                return Step::Blocked { value: false };
            };
            if let What::Submit(lists) = &e.what {
                if lists.iter().any(|r| r.translated().is_none()) {
                    let gate = e.gates.first().copied();
                    return blocked(e, gate.as_ref());
                }
                let Some(Entry { seq, what: What::Submit(lists), blocked, call_begins, .. }) = self.queues[q].entries.pop_front() else {
                    unreachable!()
                };
                // One harvest for the submission, asked for now (after the
                // title's call, and after the queue's earlier entries, such
                // as a fence wait, went). Pieces whose gates are all met
                // before the asking, or later met by order only, go with it;
                // a piece whose gate the title could see met later asks again
                // (`step`). That is about one harvest a submission, not one a
                // piece (2.6 measured ~245 a frame at the house).
                #[cfg(all(windows, feature = "diagnostics"))]
                if crate::list::probe::view_check_on() {
                    for r in &lists {
                        crate::list::probe::views_sent(r.list, r.number);
                    }
                }
                let mut pieces = Vec::new();
                for r in &lists {
                    // (C6: a recording unfolded again may be translated again.)
                    r.unfolded.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    for p in &r.translated().expect("checked").pieces {
                        let mut e = Entry::new(
                            seq,
                            p.gates.clone(),
                            What::Piece { host: p.host.clone(), landing: p.landing.clone(), keep: r.clone(), written: p.written.clone(), reads: p.reads.clone() },
                        );
                        e.pre_met = e.gates.iter().filter(|g| self.met(g)).copied().collect();
                        pieces.push(e);
                    }
                }
                if pieces.is_empty() {
                    let keep = lists.first().cloned();
                    if let Some(keep) = keep {
                        pieces.push(Entry::new(seq, Vec::new(), What::Piece { host: None, landing: Vec::new(), keep, written: Arc::default(), reads: Arc::default() }));
                    }
                }
                if !pieces.is_empty() {
                    // (2.8j census) What released it last, and whether a
                    // harvest began since the title's call (and since a
                    // wait ahead met by the CPU went, if one did).
                    let line = &self.queues[q];
                    let note = line.released.filter(|r| r.1 > seq).map(|r| r.0);
                    let class = if blocked.is_some() && note != Some(3) { 1 } else { note.unwrap_or(0) };
                    let need = match line.cpu_wait {
                        Some((after, begun)) if after > seq => begun.max(call_begins),
                        _ => call_begins,
                    };
                    let why = AskWhy::unfold(class, crate::memory::begins() > need);
                    #[cfg(test)]
                    self.asked.push(why);
                    // (What its pieces name: the harvest looks at least at that.)
                    let reads = pieces.iter().filter_map(|e| if let What::Piece { reads, .. } = &e.what { Some(reads.clone()) } else { None }).collect();
                    let asked = crate::memory::request_harvest_scoped(why, crate::memory::scope::Ask::Reads(reads));
                    for e in &mut pieces {
                        e.submission_harvest = Some(asked);
                    }
                }
                let entries = &mut self.queues[q].entries;
                for p in pieces.into_iter().rev() {
                    entries.push_front(p);
                }
                return Step::Unfolded;
            }
        }
        // Gates in rank order, the harvest last.
        let (first_unmet, seen, why) = {
            let e = self.queues[q].entries.front().expect("looked at");
            let mut gates = e.gates.clone();
            gates.sort_by_key(Gate::rank);
            let mut seen = false;
            let mut unmet = None;
            for g in gates {
                match self.met_how(&g) {
                    Met::No => {
                        unmet = Some(g);
                        break;
                    }
                    Met::Seen => seen |= matches!(g, Gate::Fence { .. } | Gate::Value { .. }) && !e.pre_met.contains(&g),
                    Met::Order => {}
                }
            }
            // (2.8j census) Why the piece asks below, if it does.
            let asks = unmet.is_none() && !e.harvest_asked && matches!(e.what, What::Piece { .. }) && (e.submission_harvest.is_none() || seen);
            let why = asks.then(|| {
                const B1: [AskWhy; 3] = [AskWhy::B1Pending, AskWhy::B1Landed, AskWhy::B1Other];
                const B2: [AskWhy; 3] = [AskWhy::B2SeenPending, AskWhy::B2SeenLanded, AskWhy::B2SeenOther];
                match (e.fell, e.submission_harvest.is_none(), seen) {
                    (true, _, true) => AskWhy::B3Seen,
                    (true, _, false) => AskWhy::B3Order,
                    (false, true, false) => AskWhy::B2Order,
                    (false, true, true) => B2[self.seen_class(e)],
                    (false, false, _) => B1[self.seen_class(e)],
                }
            });
            (unmet, seen, why)
        };
        #[cfg(test)]
        self.asked.extend(why);
        let e = self.queues[q].entries.front_mut().expect("looked at");
        if let Some(gate) = first_unmet {
            if !matches!(gate, Gate::Harvest(_)) {
                // A gate that was met is not now: the harvest asked for (or
                // the submission's) may predate what the title writes before
                // it is met again, so both are forgotten.
                e.pre_met.clear();
                e.submission_harvest = None;
                e.held_at_gate = true;
                if e.harvest_asked {
                    e.fell = true;
                    e.harvest_asked = false;
                    e.harvest = None;
                    e.gates.retain(|g| !matches!(g, Gate::Harvest(_)));
                }
            }
            return blocked(e, Some(&gate));
        }
        if !e.harvest_asked && matches!(e.what, What::Piece { .. }) {
            e.harvest_asked = true;
            // The submission's harvest serves unless a gate the title can
            // see was met after it was asked for: then the title may have
            // written memory in response, and only a harvest begun now
            // brings it (the harvest is the last gate).
            let epoch = match e.submission_harvest {
                Some(asked) if !seen => asked,
                _ => {
                    let ask = match &e.what {
                        What::Piece { reads, .. } => crate::memory::scope::Ask::Reads(vec![reads.clone()]),
                        _ => crate::memory::scope::Ask::All,
                    };
                    crate::memory::request_harvest_scoped(why.unwrap_or(AskWhy::Other), ask)
                }
            };
            e.harvest = Some(epoch);
            e.gates.push(Gate::Harvest(epoch));
            if !crate::memory::harvested(epoch) {
                return blocked(e, Some(&Gate::Harvest(epoch)));
            }
        }
        let e = self.queues[q].entries.pop_front().expect("looked at");
        // (2.8j census) What lets the queue go on: a fence wait (by who met
        // it), or a piece that stood (at its harvest only, or at a gate).
        let note = match e.what {
            What::Wait => e.gates.iter().find_map(|g| match *g {
                Gate::Fence { fence, value } => Some(if super::fence::completed(fence.0 as *const _) < value {
                    4
                } else if super::fence::set_by_card(fence.0 as *const _) {
                    2
                } else {
                    3
                }),
                _ => None,
            }),
            What::Piece { .. } if e.blocked.is_some() => Some(if e.held_at_gate { 6 } else { 5 }),
            _ => None,
        };
        if let Some(class) = note {
            let after = self.next_seq;
            let line = &mut self.queues[q];
            line.released = Some((class, after));
            if class == 3 {
                line.cpu_wait = Some((after, crate::memory::begins()));
            }
        }
        match e.what {
            What::Piece { host, landing, keep, written, .. } => Step::Piece { host, landing, keep, harvest: e.harvest, written },
            What::Signal(l) => Step::Signal(l),
            What::Present(job) => Step::Present(job),
            What::Wait => {
                // A wait met by order only (the fence's signal is sent, not
                // landed) ties the queue to that signal: what this queue
                // lands later (a signal of its own) must not land before it.
                let mut after = 0u64;
                for g in &e.gates {
                    if let Gate::Fence { fence, value } = *g {
                        if super::fence::completed(fence.0 as *const _) < value {
                            if let Some(p) = self.pending_fences.get(&fence.0).filter(|p| p.value >= value) {
                                after = after.max(p.card);
                            }
                        }
                    }
                }
                Step::Dropped { after }
            }
            What::Submit(_) => unreachable!("unfolded above"),
        }
    }
}

enum Step {
    Blocked { value: bool },
    Unfolded,
    /// A fence wait went; `after`: the host value its queue's later landings
    /// must not come before (`u64::MAX`: a signal in the batch being taken).
    Dropped { after: u64 },
    Piece {
        host: Option<Arc<super::HostList>>,
        landing: Vec<Landing>,
        keep: Arc<Recorded>,
        harvest: Option<crate::memory::HarvestEpoch>,
        written: Arc<Vec<(u64, u64)>>,
    },
    Signal(Landing),
    Present(PresentJob),
}

#[cfg(test)]
mod tests {
    //! The line's order on a card that finishes at once. Tests share the one
    //! line, so each uses queues and fences of its own.
    use super::*;
    use crate::list::{Piece, Recorded, Translated};

    fn fence() -> (crate::object::This, FenceRef) {
        let mut f = std::ptr::null();
        let iid = crate::object::guid(0x0a753dcf, 0xc4d8, 0x4b91, [0xad, 0xf6, 0xbe, 0x5a, 0x60, 0xd9, 0x5a, 0x76]);
        assert_eq!(super::super::fence::create(std::ptr::null(), 0, 0, &iid, &mut f), crate::object::S_OK);
        (f, FenceRef(f as usize))
    }

    fn translated(pieces: Vec<Piece>) -> Arc<Recorded> {
        let r = Recorded { list: 1, number: 1, kind: 0, words: Vec::new(), calls: 0, held: Default::default(), translated: OnceLock::new(), again: OnceLock::new(), unfolded: Default::default(), uploads: Default::default() };
        let _ = r.translated.set(Translated { pieces, ..Translated::default() });
        Arc::new(r)
    }

    fn until(what: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !what() {
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// (2.8j census) A local line: `put` without the submit thread.
    fn put_local(s: &mut State, q: usize, gates: Vec<Gate>, what: What) {
        if s.queues.len() <= q {
            s.queues.resize_with(q + 1, QueueLine::default);
        }
        let seq = s.next_seq;
        s.next_seq += 1;
        let mut e = Entry::new(seq, gates, what);
        e.call_begins = crate::memory::begins();
        s.queues[q].entries.push_back(e);
    }

    /// Steps queue `q` until it unfolds, sends a piece, drops a wait or
    /// stands at a gate other than its harvest; a piece's landing is noted
    /// as `pass` does. What it came to.
    fn step_local(s: &mut State, q: usize) -> &'static str {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "timed out");
            match s.step(q) {
                Step::Unfolded => return "unfolded",
                Step::Dropped { .. } => return "dropped",
                Step::Piece { landing, .. } => {
                    s.pending(&landing, u64::MAX);
                    return "piece";
                }
                Step::Blocked { .. } => {
                    let e = s.queues[q].entries.front().expect("an entry");
                    if e.gates.iter().any(|g| !matches!(g, Gate::Harvest(_)) && !s.met(g)) {
                        return "blocked";
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                _ => return "other",
            }
        }
    }

    fn submission(pieces: Vec<Piece>) -> What {
        What::Submit(vec![translated(pieces)])
    }

    /// The census names the ask paths: a consumer submitted before its
    /// producer and released by order is `b2_order`; a value gate the CPU
    /// met after the unfold is `b1_other`, or `b1_landed` when memory holds
    /// the last value our landing stored there.
    #[test]
    fn the_census_names_the_piece_paths() {
        let value = Box::new(AtomicU64::new(0));
        let address = (&raw const *value) as u64;
        let gate = |r: u64| Gate::Value { address, comparison: 3, reference: r, wide: false };
        let mut s = State::new();
        // A consumer (queue 1) before its producer (queue 0).
        put_local(&mut s, 1, Vec::new(), submission(vec![Piece { gates: vec![gate(9)], ..Piece::default() }]));
        let store = Landing::Value { address, value: 9, wide: false };
        put_local(&mut s, 0, Vec::new(), submission(vec![Piece { landing: vec![store], ..Piece::default() }]));
        assert_eq!(step_local(&mut s, 1), "unfolded");
        assert_eq!(step_local(&mut s, 1), "blocked");
        assert_eq!(step_local(&mut s, 0), "unfolded");
        assert_eq!(step_local(&mut s, 0), "piece");
        assert_eq!(step_local(&mut s, 1), "piece", "met by order");
        assert!(matches!(s.asked[..], [AskWhy::ANothing | AskWhy::ANothingBegun, AskWhy::ANothing | AskWhy::ANothingBegun, AskWhy::B2Order]), "{:?}", s.asked);
        // Two pieces; the second's gate is unmet at the unfold and met by the
        // CPU before it is looked at.
        s.asked.clear();
        put_local(&mut s, 2, Vec::new(), submission(vec![Piece::default(), Piece { gates: vec![gate(3)], ..Piece::default() }]));
        assert_eq!(step_local(&mut s, 2), "unfolded");
        assert_eq!(step_local(&mut s, 2), "piece");
        value.store(3, Relaxed);
        assert_eq!(step_local(&mut s, 2), "piece");
        assert_eq!(s.asked[1..], [AskWhy::B1Other], "{:?}", s.asked);
        // The same, with 4 stored by our landing (landed, so memory holds it).
        s.asked.clear();
        put_local(&mut s, 2, Vec::new(), submission(vec![Piece::default(), Piece { gates: vec![gate(4)], ..Piece::default() }]));
        assert_eq!(step_local(&mut s, 2), "unfolded");
        assert_eq!(step_local(&mut s, 2), "piece");
        s.pending(&[Landing::Value { address, value: 4, wide: false }], 7);
        value.store(4, Relaxed);
        s.landed(7);
        assert_eq!(step_local(&mut s, 2), "piece");
        assert_eq!(s.asked[1..], [AskWhy::B1Landed], "{:?}", s.asked);
    }

    /// The census names what released a submission behind a fence wait:
    /// the CPU's `Signal`, our landing, or order (its signal sent).
    #[test]
    fn the_census_names_what_released_a_submission() {
        for (how, want) in [(0, AskWhy::AFenceCpu), (1, AskWhy::AFenceCard), (2, AskWhy::AFenceOrder)] {
            let (f, r) = fence();
            let mut s = State::new();
            put_local(&mut s, 0, vec![Gate::Fence { fence: r, value: 1 }], What::Wait);
            put_local(&mut s, 0, Vec::new(), submission(vec![Piece::default()]));
            assert_eq!(step_local(&mut s, 0), "blocked");
            match how {
                0 => super::super::fence::set(f, 1, 0),
                1 => super::super::fence::set(f, 1, 12345),
                _ => s.pending(&[Landing::FenceSet { fence: r, value: 1 }], u64::MAX),
            }
            assert_eq!(step_local(&mut s, 0), "dropped");
            assert_eq!(step_local(&mut s, 0), "unfolded");
            // (A harvest of another test may have begun meanwhile: either flag.)
            assert!(s.asked.len() == 1 && (s.asked[0] == want || s.asked[0] as usize == want as usize + 1), "{how}: {:?}", s.asked);
        }
    }

    /// A batch lands its harvests' readbacks (their own `through`) before
    /// `Harvested`, then its pieces' landing with the take's `through`.
    #[test]
    fn a_batch_lands_the_harvest_readbacks_first_with_their_own_through() {
        use crate::memory::{Harvest, HarvestEpoch as E, ReadbackIndex as I};
        let h = Harvest { epoch: E(9), through: E(9), readbacks: vec![(I(300), E(4)), (I(301), E(7))], ..Harvest::default() };
        let piece = vec![Landing::Value { address: 8, value: 1, wide: false }, Landing::Readback(I(5), E(0))];
        assert_eq!(
            batch_landing(&h, piece),
            vec![
                Landing::ReadbackOnce(I(300), E(4)),
                Landing::ReadbackOnce(I(301), E(7)),
                Landing::Harvested(E(9)),
                Landing::Value { address: 8, value: 1, wide: false },
                Landing::Readback(I(5), E(9)),
            ]
        );
    }

    /// A queue waiting for another queue's signal goes behind it (met by
    /// order), and every fence lands.
    #[test]
    fn queues_wait_for_each_others_signals() {
        let (fa, a) = fence();
        let (fb, b) = fence();
        let (q0, q1) = (TitleQueue(40), TitleQueue(41));
        wait(q1, a, 1);
        signal(q1, b, 7);
        submit(q0, vec![translated(vec![Piece::default()])]);
        signal(q0, a, 1);
        until(|| super::super::fence::completed(fb) == 7);
        assert_eq!(super::super::fence::completed(fa), 1);
    }

    /// A piece's value wait stands until memory holds the value, and the
    /// queue's later entries stand behind it.
    #[test]
    fn a_value_wait_holds_its_queue() {
        let (f, r) = fence();
        let value = Box::new(AtomicU64::new(0));
        let address = (&raw const *value) as u64;
        let q = TitleQueue(42);
        let gate = Gate::Value { address, comparison: 7, reference: 3, wide: true };
        submit(q, vec![translated(vec![Piece { gates: vec![gate], ..Piece::default() }])]);
        signal(q, r, 2);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(super::super::fence::completed(f), 0, "held");
        value.store(3, Relaxed);
        until(|| super::super::fence::completed(f) == 2);
    }

    /// A value another queue's piece stores when it lands meets a wait for
    /// it by order, before it has landed.
    #[test]
    fn a_stored_value_meets_waits_by_order() {
        let (f, r) = fence();
        let value = Box::new(AtomicU64::new(0));
        let address = (&raw const *value) as u64;
        let (q0, q1) = (TitleQueue(43), TitleQueue(44));
        let gate = Gate::Value { address, comparison: 3, reference: 9, wide: false };
        submit(q1, vec![translated(vec![Piece { gates: vec![gate], ..Piece::default() }])]);
        signal(q1, r, 1);
        let store = Landing::Value { address, value: 9, wide: false };
        submit(q0, vec![translated(vec![Piece { landing: vec![store], ..Piece::default() }])]);
        until(|| super::super::fence::completed(f) == 1);
        assert_eq!(value.load(Relaxed), 9);
    }
}
