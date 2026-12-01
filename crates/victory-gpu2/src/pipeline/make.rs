//! Host pipelines are made by workers, never by the thread that records or
//! translates a draw with them (forked from the old core's `pipeline/make.rs`). Translating a shader and the host driver's
//! compile take from milliseconds to seconds each (structurisation of the
//! biggest compute programs ~0.4 s, some driver compiles 3.4 s), and
//! the title's first world frame wants over 1,200 new pipelines: made
//! on its recording threads, that frame took more than 30 s and the
//! title's GPU watchdog ended the run (decision 0007, "Pipelines made off
//! the title's threads").
//!
//! In the new core a recording's first bind queues the pipeline
//! ([`request`], no wait); list translation then asks for it ([`ready`]) and
//! waits within a budget per frame, so the cheap ones (menus, one-off passes such as a colour-grading
//! bake) are there at once as before; past the budget a draw or dispatch
//! whose pipeline is not ready is dropped, as an untranslated one is.
//!
//! The default budget is half a second per title frame. A pass the title
//! runs only once and whose pipeline takes longer is lost. Passes over the
//! screen (no vertex input, no depth) have workers and a longer budget of
//! their own ([`SCREEN_BUDGET`]): the title fills its lighting tables with
//! such draws once, at the world's first frame, and behind a world's worth of
//! pipelines they were dropped; that run had no lamps and no diffuse light to
//! its end (run textures-d2, the first after a new translation; Belobug
//! 18e57db8 found the same).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::Shader;
use super::host::{GraphicsState, HostPipeline};

/// What a host pipeline is made from, and the host pipeline once made.
pub(crate) struct Pending {
    shaders: Vec<Arc<Shader>>,
    pub(crate) graphics: Option<Box<GraphicsState>>,
    queue_state: AtomicU8,
    /// Taken by a worker from [`Queue::slow`].
    was_slow: AtomicBool,
    made: OnceLock<Option<Arc<HostPipeline>>>,
    /// What identifies it across runs (shader containers and state), and
    /// whether a draw or dispatch has requested it yet.
    key: String,
    used: AtomicBool,
    /// A pass over the screen ([`GraphicsState::screen_pass`]) or a confirmed
    /// opening-scene / bake producer that must never sit behind cold RT shaders.
    screen: bool,
    /// Confirmed first-scene / bake producer prepared early even on a cold cache.
    scene_input: bool,
    /// Why this pipeline is intentionally skipped (e.g. RT resolve without BVH).
    left_out: Option<&'static str>,
    /// One of the ray-tracing structure builder's (`pipeline::is_builder`):
    /// never run (M3, the old core's rule).
    pub(crate) builder: bool,
    /// When a worker began making it (`host::now_ms`, 0: not begun).
    began_ms: AtomicU64,
    /// Given up on: its making took past [`give_up_after`]; draws no longer
    /// wait for it (the worker may still finish it).
    given_up: AtomicBool,
    /// Taken by whoever counts it out of [`WAITING`] (the worker that made
    /// it or the give-up), so it is counted out once.
    counted_out: AtomicBool,
}

fn named(shaders: &[Arc<Shader>], name: &[u8]) -> bool {
    shaders
        .iter()
        .any(|s| s.stage == "compute" && s.container.windows(name.len()).any(|w| w == name))
}

fn left_out(shaders: &[Arc<Shader>]) -> Option<&'static str> {
    // Without BVH, ~1,000 CS_RaytracingResolve shaders shade no hits while
    // clogging the cold compiler queue.
    if named(shaders, b"CS_RaytracingResolve") {
        return Some("shades ray-tracing hits without BVH, left out");
    }
    if named(shaders, b"CS_ScreenProbes_ActivateRays") {
        return Some("ray activation shader without BVH, left out");
    }
    None
}

/// Confirmed first-scene producers. Prepare these at creation even on a cold
/// launch so cutscene lighting, tiling, and bakes never miss their first frame.
fn scene_input(shaders: &[Arc<Shader>]) -> bool {
    shaders.iter().any(|s| {
        matches!(
            s.hash.as_str(),
            "970c4fbb3b017c0e"
                | "068c90badc86f1fd"
                | "e4a7e088c7780ce8"
                | "ebe4e53f031f5249"
                | "2cc4c197ee29e291"
                | "369cbe906ea72764"
        ) || BAKE_PIXEL_SHADERS.contains(&s.hash.as_str())
    })
}

/// The pixel shaders of the texture compositor and decoration bakes (the
/// old core's `draw::BAKE_PIXEL_SHADERS`): one-off passes made early too.
const BAKE_PIXEL_SHADERS: [&str; 7] = [
    "c0a7fe77b1862e10",
    "0d1575a396dfe513",
    "b7cfd8dda91ebb6b",
    "280967ad158cee0b",
    "fa455c8a3c32577b",
    "d126bcae5d5d8d26",
    "fcee612943c008e0",
];

/// Since the start: title pipelines created, host pipelines made, and
/// those refused (a shader that does not translate, or the host said no).
static CREATED: AtomicU64 = AtomicU64::new(0);
static MADE_HERE: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
static LEFT_OUT: AtomicU64 = AtomicU64::new(0);

// SAFETY: D3D12 objects are free-threaded; the graphics state (whose input
// elements point into its own names) is only read after creation.
unsafe impl Send for Pending {}
// SAFETY: as above.
unsafe impl Sync for Pending {}

impl Pending {
    pub(crate) fn new(shaders: Vec<Arc<Shader>>, graphics: Option<Box<GraphicsState>>) -> Pending {
        let mut key = blake3::Hasher::new();
        for s in &shaders {
            key.update(s.stage.as_bytes());
            key.update(s.hash.as_bytes());
        }
        key.update(graphics.as_ref().map(|g| g.describe()).unwrap_or_default().as_bytes());
        let scene_input = scene_input(&shaders);
        let screen = (graphics.as_ref().is_some_and(|g| g.screen_pass())
            && shaders.iter().all(|s| s.stage != "mesh"))
            || scene_input;
        let left_out = left_out(&shaders);
        CREATED.fetch_add(1, Ordering::Relaxed);
        if left_out.is_some() {
            LEFT_OUT.fetch_add(1, Ordering::Relaxed);
        }
        Pending {
            builder: super::of_builder(&shaders),
            screen,
            scene_input,
            left_out,
            shaders,
            graphics,
            queue_state: AtomicU8::new(NOT_QUEUED),
            was_slow: AtomicBool::new(false),
            made: OnceLock::new(),
            key: key.finalize().to_hex()[..32].to_owned(),
            used: AtomicBool::new(false),
            began_ms: AtomicU64::new(0),
            given_up: AtomicBool::new(false),
            counted_out: AtomicBool::new(false),
        }
    }

    fn make(&self) {
        self.made.get_or_init(|| {
            let began = Instant::now();
            let made = HostPipeline::new(&self.shaders, self.graphics.as_deref()).map(Arc::new);
            super::library::note_time(&self.key, began.elapsed().as_millis() as u64);
            let counter = if made.is_some() { &MADE_HERE } else { &REFUSED };
            counter.fetch_add(1, Ordering::Relaxed);
            made
        });
        let (lock, done) = &DONE;
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        done.notify_all();
    }
}

/// Why a pipeline has no host pipeline (diagnostics): its shaders that do
/// not translate, else "refused" or "being made"; `None` if it has one.
#[cfg(feature = "diagnostics")]
pub(crate) fn missing(p: &Pending) -> Option<String> {
    match p.made.get() {
        Some(Some(_)) => None,
        None if p.left_out.is_some() => p.left_out.map(String::from),
        None if p.given_up.load(Ordering::Relaxed) => Some("given up on (its making never ended)".into()),
        None => Some("being made".into()),
        Some(None) => {
            let failed: Vec<String> = p
                .shaders
                .iter()
                .filter(|s| matches!(s.translated.get(), Some(None)))
                .map(|s| format!("{} {}", s.stage, s.hash))
                .collect();
            Some(if failed.is_empty() {
                format!("refused {:?}", p.shaders)
            } else {
                failed.join(" + ")
            })
        }
    }
}

/// Signalled whenever a worker has made a pipeline.
static DONE: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

/// Waiting allowed per title frame, over all threads, for passes over the
/// screen. Below the title's 30 s watchdog. Other pipelines are not waited
/// for: a draw whose pipeline is still being made is left out.
const SCREEN_BUDGET: Duration = Duration::from_secs(10);

/// Pipelines queued and not made yet.
static WAITING: AtomicU64 = AtomicU64::new(0);

/// Pipelines queued and not made yet (for the frame line).
pub(crate) fn waiting() -> u64 {
    WAITING.load(Ordering::Relaxed)
}

/// Whether `p` is settled: made, refused, left out or given up on (no
/// longer "being made").
pub(crate) fn settled(p: &Pending) -> bool {
    p.made.get().is_some() || p.left_out.is_some() || p.given_up.load(Ordering::Relaxed)
}

/// The host pipeline if it is made; never waits or queues.
pub(crate) fn made(p: &Pending) -> Option<Arc<HostPipeline>> {
    p.made.get()?.clone()
}

/// A recording binds the pipeline for the first time: queued for the
/// workers as asked for (no wait), and noted for the next run's early list.
pub(crate) fn request(p: &Arc<Pending>) {
    if p.left_out.is_some() {
        return;
    }
    if !p.used.swap(true, Ordering::Relaxed) {
        super::library::note_used(&p.key);
    }
    if p.made.get().is_none() {
        start(p, REQUESTED);
    }
}

/// The host pipeline if it is made (or is made within the frame's budget);
/// queues it on first use.
pub(crate) fn ready(p: &Arc<Pending>) -> Option<Arc<HostPipeline>> {
    if p.left_out.is_some() {
        return None;
    }
    // A still-pending pipeline was requested by the title too. Prewarm it
    // on the next launch, even if this run never got to use it.
    if !p.used.load(Ordering::Relaxed) && !p.used.swap(true, Ordering::Relaxed) {
        super::library::note_used(&p.key);
    }
    if p.made.get().is_none() {
        if p.given_up.load(Ordering::Relaxed) || give_up(p) {
            return None;
        }
        start(p, REQUESTED);
        wait(p, crate::frame::current());
    }
    p.made.get()?.clone()
}

/// How long a worker may take over one pipeline before draws stop waiting
/// for it (ms). On Wine a pipeline whose compile ended the worker thread
/// (vkd3d-proton's DXIL converter ran out of stack) stayed "being made" for
/// the whole run, and every frame one draw waited the whole budget for it.
const GIVE_UP_AFTER: u64 = 20_000;

/// Gives up on `p` if a worker began it longer than [`GIVE_UP_AFTER`] ago;
/// whether it did. Logged once per pipeline.
fn give_up(p: &Pending) -> bool {
    let limit = GIVE_UP_AFTER;
    let began = p.began_ms.load(Ordering::Relaxed);
    if began == 0 || super::now_ms().saturating_sub(began) < limit {
        return false;
    }
    if p.given_up.swap(true, Ordering::Relaxed) {
        return true;
    }
    if !p.counted_out.swap(true, Ordering::Relaxed) {
        count_out(false);
    }
    let kinds: Vec<&str> = p.shaders.iter().map(|s| s.stage).collect();
    tracing::warn!(
        seconds = limit / 1000,
        stages = ?kinds,
        shaders = ?p.shaders,
        translated = p.shaders.iter().all(|s| s.translated.get().is_some_and(|t| t.is_some())),
        "a host pipeline was given up on: its making did not end; its draws are dropped without waiting"
    );
    true
}

/// One pipeline less waiting: the workers ran out of work when it was the last.
/// `on_worker`: called by a worker, which may save the library (seconds for a
/// large one); a give-up runs on the thread that asked for the pipeline (list
/// translation), which must not.
fn count_out(on_worker: bool) {
    if WAITING.fetch_sub(1, Ordering::Relaxed) == 1 && on_worker {
        drained();
    } else if on_worker {
        super::library::save(false);
    }
}

/// At the title's creation of a pipeline: starts it at once if an earlier
/// run drew with it (during loading, so the world's first frames find it),
/// or if it is a confirmed opening-scene / bake producer.
pub(crate) fn early(p: &Arc<Pending>) {
    if p.left_out.is_some() {
        return;
    }
    if !p.shaders.is_empty() && (p.scene_input || super::library::wanted_early(&p.key)) {
        super::library::EARLY.fetch_add(1, Ordering::Relaxed);
        start(p, if p.scene_input { REQUESTED } else { EARLY });
    }
}

/// Whether the frame's budget is one for all threads together: a thread
/// that waits takes what is left of it and gives back what it did not
/// use. Counted only when a wait had ended, the budget was one per thread:
/// each of the title's five recording threads began its first wait of a
/// frame with nothing counted yet and waited the whole half second, 2.5 s
/// of waiting in every frame in which pipelines were being made (runs
/// 34-49: "2504 ms waiting for pipelines" in each such frame).
///
/// Waits for `p` while frame `frame` has budget left.
fn wait(p: &Pending, frame: u64) {
    if WAIT_FOR_EVERY.load(Ordering::Relaxed) {
        return wait_whole(p);
    }
    if !p.screen {
        return;
    }
    let budget = SCREEN_BUDGET;
    // The frame the budget belongs to, and what was waited of it (or is
    // taken by a thread waiting now).
    static SPENT: Mutex<(u64, Duration)> = Mutex::new((u64::MAX, Duration::ZERO));
    let spent_of = &SPENT;
    let left = {
        let mut spent = spent_of.lock().unwrap_or_else(|e| e.into_inner());
        if spent.0 != frame {
            *spent = (frame, Duration::ZERO);
        }
        let left = budget.saturating_sub(spent.1);
        spent.1 += left;
        left
    };
    if left.is_zero() {
        return;
    }
    let started = Instant::now();
    let (lock, done) = &DONE;
    let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
    while p.made.get().is_none() {
        let rest = left.saturating_sub(started.elapsed());
        if rest.is_zero() {
            break;
        }
        held = done.wait_timeout(held, rest).unwrap_or_else(|e| e.into_inner()).0;
    }
    drop(held);
    let waited = started.elapsed().min(left);
    if waited > Duration::from_millis(500) {
        tracing::info!(
            ms = waited.as_millis() as u64,
            made = p.made.get().is_some(),
            shaders = ?p.shaders,
            "a pass over the screen was waited for"
        );
    }
    {
        let mut spent = spent_of.lock().unwrap_or_else(|e| e.into_inner());
        // A frame that began meanwhile has its own budget.
        if spent.0 == frame {
            spent.1 = spent.1.saturating_sub(left - waited);
        }
    }
}

/// The title-capture player: every draw waits for its pipeline (up to the
/// give-up time), so that a played frame does not depend on how fast
/// pipelines were made (`wait_for_every_pipeline`).
static WAIT_FOR_EVERY: AtomicBool = AtomicBool::new(false);

pub(crate) fn wait_for_every_pipeline() {
    WAIT_FOR_EVERY.store(true, Ordering::Relaxed);
}

/// The player at its end ([`wait_for_every_pipeline`]): waits until the
/// workers have made every pipeline queued (each up to the give-up time), so
/// that the library saved holds them. Does nothing in a title run.
pub(crate) fn drain_for_player() {
    if !WAIT_FOR_EVERY.load(Ordering::Relaxed) || !workers() {
        return;
    }
    let started = Instant::now();
    let (lock, done) = &DONE;
    let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut last = (u64::MAX, Instant::now());
    while WAITING.load(Ordering::Relaxed) > 0 {
        // A pipeline a worker has had past the give-up time is given up on,
        // as a draw would: its compile may never end (four of the house's
        // compute pipelines never do on this driver, on the old core too).
        let stuck: Vec<Arc<Pending>> = IN_HAND.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(p, _)| p.clone()).collect();
        for p in &stuck {
            give_up(p);
        }
        let waiting = WAITING.load(Ordering::Relaxed);
        if waiting == 0 {
            break;
        }
        if waiting != last.0 {
            last = (waiting, Instant::now());
        } else if last.1.elapsed() > Duration::from_millis(GIVE_UP_AFTER * 2) {
            let now = super::now_ms();
            let held: Vec<String> = IN_HAND
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(p, began)| format!("{:?} ({} s)", p.shaders, now.saturating_sub(*began) / 1000))
                .collect();
            let queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            tracing::warn!(
                waiting,
                in_hand = ?held,
                queued = ?(queue.screen.len(), queue.requested.len(), queue.early.len(), queue.slow.len(), queue.slow_now),
                "pipelines still queued with no progress; not waiting for them (in hand: a worker began them and never ended)"
            );
            break;
        }
        held = done.wait_timeout(held, Duration::from_millis(200)).unwrap_or_else(|e| e.into_inner()).0;
    }
    drop(held);
    tracing::info!(ms = started.elapsed().as_millis() as u64, "pipeline workers drained");
}

/// The pipelines line: title pipelines created, host pipelines made (and of
/// them loaded from the library), refused, left out, still queued.
pub(crate) fn summary() {
    use super::library::{EARLY, LOADED, MADE};
    tracing::info!(
        created = CREATED.load(Ordering::Relaxed),
        made = MADE_HERE.load(Ordering::Relaxed),
        loaded = LOADED.load(Ordering::Relaxed),
        compiled = MADE.load(Ordering::Relaxed),
        refused = REFUSED.load(Ordering::Relaxed),
        left_out = LEFT_OUT.load(Ordering::Relaxed),
        started_early = EARLY.load(Ordering::Relaxed),
        waiting = WAITING.load(Ordering::Relaxed),
        "pipelines"
    );
}

/// Waits for `p` until it is made or given up on.
fn wait_whole(p: &Pending) {
    let limit = Duration::from_millis(GIVE_UP_AFTER);
    let started = Instant::now();
    let (lock, done) = &DONE;
    let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
    while p.made.get().is_none() && !p.given_up.load(Ordering::Relaxed) {
        let rest = limit.saturating_sub(started.elapsed());
        if rest.is_zero() {
            break;
        }
        held = done.wait_timeout(held, rest.min(Duration::from_millis(100))).unwrap_or_else(|e| e.into_inner()).0;
    }
}

const NOT_QUEUED: u8 = 0;
const EARLY: u8 = 1;
const REQUESTED: u8 = 2;
const MAKING: u8 = 3;

/// How many workers may make pipelines at once that are known to take long
/// and that no draw has asked for: a quarter of them. On a fresh cache (a
/// change of the translator or the driver) the early list begins with
/// programs that take tens of seconds each: all 16 workers were in them
/// through the whole of the title's loading, 97 pipelines made in 20 s, and
/// the first minute and a half of the world ran at 0.5 to 1.6 s a frame,
/// dropping up to 2,900 draws a frame (run shaders-1).
fn slow_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| (worker_count(std::thread::available_parallelism().map_or(2, |n| n.get())) / 4).max(1))
}

struct Queue {
    /// Requested passes over the screen: before all others, and the only ones
    /// [`SCREEN_WORKERS`] take.
    screen: VecDeque<Arc<Pending>>,
    early: VecDeque<Arc<Pending>>,
    /// Those of the early ones known to take long, and how many of them are
    /// being made ([`slow_limit`]).
    slow: VecDeque<Arc<Pending>>,
    slow_now: usize,
    requested: VecDeque<Arc<Pending>>,
}

impl Queue {
    const fn new() -> Self {
        Self {
            screen: VecDeque::new(),
            early: VecDeque::new(),
            slow: VecDeque::new(),
            slow_now: 0,
            requested: VecDeque::new(),
        }
    }

    /// Queues an unrequested pipeline or promotes one queued at creation.
    /// Returns whether it is new to the queue, or `None` if nothing changed.
    fn push(&mut self, p: &Arc<Pending>, priority: u8) -> Option<bool> {
        self.push_as(p, priority, super::library::slow(&p.key))
    }

    fn push_as(&mut self, p: &Arc<Pending>, priority: u8, slow: bool) -> Option<bool> {
        let prev = p.queue_state.load(Ordering::Relaxed);
        if prev >= priority {
            return None;
        }
        p.queue_state.store(priority, Ordering::Relaxed);
        if priority == REQUESTED && p.screen {
            self.screen.push_back(p.clone());
        } else if priority == REQUESTED {
            self.requested.push_back(p.clone());
        } else if slow {
            self.slow.push_back(p.clone());
        } else {
            self.early.push_back(p.clone());
        }
        Some(prev == NOT_QUEUED)
    }

    fn pop(&mut self, screens_only: bool, slow_limit: usize) -> Option<Arc<Pending>> {
        // An early entry can have been promoted and claimed already.
        let unclaimed = |list: &mut VecDeque<Arc<Pending>>| {
            std::iter::from_fn(|| list.pop_front()).find(|p| p.queue_state.load(Ordering::Relaxed) == EARLY)
        };
        let mut p = self.screen.pop_front();
        if p.is_none() && !screens_only {
            p = self.requested.pop_front().or_else(|| unclaimed(&mut self.early));
            if p.is_none() && self.slow_now < slow_limit {
                p = unclaimed(&mut self.slow);
                if let Some(p) = &p {
                    p.was_slow.store(true, Ordering::Relaxed);
                    self.slow_now += 1;
                }
            }
        }
        let p = p?;
        p.queue_state.store(MAKING, Ordering::Relaxed);
        Some(p)
    }
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue::new());
static AVAILABLE: Condvar = Condvar::new();

/// Start or promote work for a draw without waiting behind the entire early
/// list. Queue changes and worker claims happen under the same lock.
fn start(p: &Arc<Pending>, priority: u8) {
    if p.queue_state.load(Ordering::Relaxed) >= priority {
        return;
    }
    if !workers() {
        // shortcut: (carried over) no worker thread could be started: the
        // pipeline is made on the calling thread (2.12: fail instead).
        if p.queue_state.swap(MAKING, Ordering::Relaxed) == NOT_QUEUED {
            p.make();
        }
        return;
    }
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(new) = queue.push(p, priority) {
        if new {
            PEAK.fetch_max(WAITING.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
        }
        // (One woken could be a worker that takes passes over the screen
        // alone: it would leave the pipeline to nobody.)
        AVAILABLE.notify_all();
    }
}

/// What each worker has in hand, and since when (`super::now_ms`): one a
/// worker began and never ended (its thread ended inside the driver's
/// compiler, as vkd3d-proton's converter running out of stack did on the old
/// core) stays here.
static IN_HAND: Mutex<Vec<(Arc<Pending>, u64)>> = Mutex::new(Vec::new());

/// Workers that make passes over the screen alone, besides the others.
const SCREEN_WORKERS: usize = 2;

fn next(screens_only: bool) -> Arc<Pending> {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(p) = queue.pop(screens_only, slow_limit()) {
            return p;
        }
        queue = AVAILABLE.wait(queue).unwrap_or_else(|e| e.into_inner());
    }
}

/// How many workers make pipelines: two thirds of the logical processors, 2
/// to 16. They run below the title's own threads, and a cold cache queues
/// hundreds at once.
fn worker_count(processors: usize) -> usize {
    worker_count_for(processors, false)
}

fn worker_count_for(processors: usize, limited_ram: bool) -> usize {
    if limited_ram { (processors * 3 / 4).clamp(2, 8) } else { (processors * 2 / 3).clamp(2, 16) }
}

/// Starts the workers ([`worker_count`]) on first use.
fn workers() -> bool {
    static RUNNING: OnceLock<bool> = OnceLock::new();
    *RUNNING.get_or_init(|| {
        let mut running = false;
        let workers = worker_count_for(
            std::thread::available_parallelism().map_or(2, |n| n.get()),
            // shortcut: the old core asked its residency module whether host
            // RAM is short (fewer workers then); the new core has none yet (2.11).
            false,
        );
        tracing::info!(workers, "pipeline workers");
        for i in 0..workers + SCREEN_WORKERS {
            let screens_only = i >= workers;
            let spawned = std::thread::Builder::new()
                .name(format!("victory-pipelines-{i}"))
                .spawn(move || {
                    // Below the title's own threads (loading, recording),
                    // and the streaming one, which is below normal itself.
                    let lowest = !screens_only;
                    // SAFETY: a plain call on our own thread.
                    unsafe {
                        use windows::Win32::System::Threading::*;
                        let priority = if lowest { THREAD_PRIORITY_LOWEST } else { THREAD_PRIORITY_BELOW_NORMAL };
                        let _ = SetThreadPriority(GetCurrentThread(), priority);
                    }
                    loop {
                        let p = next(screens_only);
                        let began = super::now_ms().max(1);
                        p.began_ms.store(began, Ordering::Relaxed);
                        IN_HAND.lock().unwrap_or_else(|e| e.into_inner()).push((p.clone(), began));
                        p.make();
                        IN_HAND.lock().unwrap_or_else(|e| e.into_inner()).retain(|(q, _)| !Arc::ptr_eq(q, &p));
                        if p.was_slow.load(Ordering::Relaxed) {
                            let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                            queue.slow_now -= 1;
                            AVAILABLE.notify_all();
                        }
                        if !p.counted_out.swap(true, Ordering::Relaxed) {
                            count_out(true);
                        }
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!(error = %e, "no pipeline worker");
            } else {
                running = true;
            }
        }
        running
    })
}

/// The most pipelines waiting at once since the workers last ran out.
static PEAK: AtomicU64 = AtomicU64::new(0);

/// The workers ran out of work: logged after a batch of 10 or more, and
/// the cache saved (at most every 20 s).
fn drained() {
    use super::library::{EARLY, LOADED, MADE};
    if PEAK.swap(0, Ordering::Relaxed) >= 10 {
        tracing::info!(
            made = MADE.load(Ordering::Relaxed),
            loaded = LOADED.load(Ordering::Relaxed),
            started_early = EARLY.load(Ordering::Relaxed),
            "host pipelines all made"
        );
    }
    super::library::save(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_count_follows_the_processors() {
        assert_eq!(worker_count(1), 2);
        assert_eq!(worker_count(24), 16);
        assert_eq!(worker_count(64), 16);
        assert_eq!(worker_count_for(8, true), 6);
        assert_eq!(worker_count_for(16, true), 8);
        assert_eq!(worker_count_for(24, true), 8);
    }

    /// A first use queues the pipeline and, within the budget, gets the
    /// worker's answer (here: no host pipeline for no shaders).
    #[test]
    fn first_use_is_made_by_a_worker() {
        let p = Arc::new(Pending::new(Vec::new(), None));
        assert!(ready(&p).is_none());
        assert_ne!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
        let started = Instant::now();
        while p.made.get().is_none() && started.elapsed() < Duration::from_secs(10) {
            std::thread::yield_now();
        }
        assert!(matches!(p.made.get(), Some(None)));
    }

    #[test]
    fn pending_pipeline_is_recorded_for_the_next_launch() {
        let mut p = Pending::new(Vec::new(), None);
        p.key = "pending-pipeline-test".to_owned();
        // Simulate a worker that has taken the job but cannot finish it yet.
        p.queue_state.store(MAKING, Ordering::Relaxed);
        let p = Arc::new(p);

        assert!(!super::super::library::wanted_early(&p.key));
        assert!(ready(&p).is_none());
        assert!(p.made.get().is_none());
        assert!(super::super::library::wanted_early(&p.key));
    }

    #[test]
    fn draws_promote_early_pipelines_without_claiming_them_twice() {
        let earlier = Arc::new(Pending::new(Vec::new(), None));
        let promoted = Arc::new(Pending::new(Vec::new(), None));
        let requested = Arc::new(Pending::new(Vec::new(), None));
        let mut queue = Queue::new();

        assert_eq!(queue.push(&earlier, EARLY), Some(true));
        assert_eq!(queue.push(&promoted, EARLY), Some(true));
        assert_eq!(queue.push(&requested, REQUESTED), Some(true));
        assert_eq!(queue.push(&promoted, REQUESTED), Some(false));
        assert_eq!(queue.push(&promoted, REQUESTED), None);

        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &requested));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &promoted));
        assert_eq!(queue.push(&promoted, REQUESTED), None);
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &earlier));
        assert!(queue.pop(false, 1).is_none());
    }

    #[test]
    fn pipelines_known_to_take_long_leave_workers_for_the_others() {
        let new = || Arc::new(Pending::new(Vec::new(), None));
        let (long, longer, asked, quick) = (new(), new(), new(), new());
        let mut queue = Queue::new();
        for p in [&long, &longer, &asked] {
            assert_eq!(queue.push_as(p, EARLY, true), Some(true));
        }
        assert_eq!(queue.push_as(&quick, EARLY, false), Some(true));
        // The quick one first, then one long one at a time; one a draw asks
        // for waits for nobody.
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &quick));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &long));
        assert!(queue.pop(false, 1).is_none());
        assert_eq!(queue.push_as(&asked, REQUESTED, true), Some(false));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &asked));
        assert!(!asked.was_slow.load(Ordering::Relaxed));
        assert!(queue.pop(false, 1).is_none());
        queue.slow_now -= 1;
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &longer));
        assert!(queue.pop(false, 1).is_none());
    }

    /// Passes over the screen go before all others, and workers of their own
    /// take nothing else.
    #[test]
    fn passes_over_the_screen_go_first() {
        let of = |screen| {
            let mut p = Pending::new(Vec::new(), None);
            p.screen = screen;
            Arc::new(p)
        };
        let (world, screen) = (of(false), of(true));
        let mut queue = Queue::new();
        assert_eq!(queue.push(&world, REQUESTED), Some(true));
        assert_eq!(queue.push(&screen, REQUESTED), Some(true));
        assert!(Arc::ptr_eq(&queue.pop(true, 1).unwrap(), &screen));
        assert!(queue.pop(true, 1).is_none());
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &world));
    }
}
