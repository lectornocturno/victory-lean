//! Title memory (session 2.4, "memory spine"): the `title_memory_*`
//! notifications from the OS layer, the address directory, the card-resident
//! mirror, physical dirty tracking with aliases, the harvest, the upload
//! ring and sync list, the "last sent" diff of card-written pages, card-side
//! buffer copies, upload arenas and the readback list.
//!
//! Design (`docs/PHASE2-PLAN.md` section 2, "Memory"; mirror shape from
//! session 2.1's decision in the digest):
//! - The mirror is keyed by title address and **bound once, never rebound**:
//!   a remap marks pages dirty, it does not move the mirror. Aliases of one
//!   physical page are separate tiles; dirtiness is tracked physically, as
//!   the old core's `watch.rs` does.
//! - Dirty pages are harvested **once per batch** by workers into an upload
//!   ring; a sync list copies them up before the batch on the same queue.
//!   The harvest is the line's **last gate** ([`crate::line::Gate::Harvest`]).
//! - Pages the card writes keep a "last sent" copy, so only changed byte runs
//!   go up. Shader writes are copied back **only** for the readback list
//!   ([`Readback`]); any other copy-back counts `budget::Counter::CopybackBytes`.
//!
//! What it hands out (other sessions build on these; change them only with
//! the sessions that use them):
//! - [`locate`]: title address range → [`MirrorRange`] (lists 2.8 for vertex,
//!   index and root views; descriptors 2.6 for buffer views; resources 2.5).
//! - The harvest, **asynchronous**: the line asks for it with
//!   [`request_harvest`] once a batch's fence and value gates are met (never
//!   before: that is why it is last), workers do it, and the line only asks
//!   [`harvested`] and takes the finished [`Harvest`] ([`take_harvest`]). No
//!   harvest work runs on the submit thread.
//! - **One owner of dirtiness.** 2.4 alone reads and resets write watching.
//!   Others that need dirty pages subscribe ([`DirtySubscriber`],
//!   [`subscribe`]): the descriptor diff worker (2.6) for heap pages, the
//!   texture upload trigger (2.5) for live texture memory. The harvest workers
//!   call the subscribers with the runs, and an epoch is
//!   [`harvested`] only when every subscriber has added its card work to the
//!   [`Harvest`]. So the heap's dirty-page sync is part of the last gate.
//!   Between harvests the idle worker runs **pre-rounds** for subscribers
//!   that name memory to look at early (the descriptor heaps): still the
//!   spine's own write watching, on the same thread, and whatever a
//!   pre-round found is dirty for the next harvest too (see "Pre-rounds"
//!   below the worker).
//! - The readback list ([`readback_list`]): fixed at start-up (checked
//!   against 2.2's read trap), named by index ([`ReadbackIndex`]) in the
//!   landing. Nothing else is copied back. A copy-back of anything else
//!   would count `budget::Counter::CopybackBytes` (an invariant, 0).
//! - [`allocate_upload`]: `AllocateUploadX` memory (lists 2.8).
//!
//! Budget line: `PageCopyBytes`, `PageCopyNs` (harvest and sync list),
//! `CopybackBytes` (invariant, must stay 0).
//!
//! Parts: [`directory`] (address → mirror, lock-free), [`physical`] (pages,
//! aliases, guards of view memory), [`harvest`] (one harvest, the "last
//! sent" diff, the ring's space), `win` (write watching, protection, the
//! fault handler), `card` (mirror, binds, sync lists, card-side copies,
//! readback staging), `readback` (the list), `upload` (arenas).
//!
//! Where it stands (session 2.8): the card side is made at host device
//! creation (`host.rs`, `card::init`); resources and views bind their tiles
//! from the bind worker or at translation ([`make_resident`]); the line takes
//! each batch's harvest, sends its card work before the batch, and lands
//! [`landed`] then the readback entries after the host fence.

use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

pub(crate) mod address;
pub(crate) mod asks;
#[cfg(windows)]
pub mod card;
mod directory;
pub mod compare;
pub(crate) mod harvest;
pub(crate) mod held;
pub(crate) mod helpers;
pub(crate) mod instr;
pub mod narrow;
mod physical;
#[cfg(windows)]
pub mod readback;
pub mod scatter;
pub mod scope;
pub mod trace;
#[cfg_attr(not(windows), allow(dead_code))]
#[cfg(any(windows, all(test, target_os = "linux", target_arch = "x86_64")))]
mod safe;
mod upload;
#[cfg(windows)]
mod win;

use directory::RegionKind;
use harvest::Spine;
use instr::Src;

/// The memory device slots: 74 `RegisterPagePoolX`, 75
/// `UnregisterPagePoolX`. shortcut: stand-ins; a pool becomes a mirror
/// region at its first view (`title_memory_view`), which is enough while
/// nothing binds by pool (2.11).
pub(crate) const fn fill_device(f: [*const (); 160]) -> [*const (); 160] {
    f
}

/// The page size dirtiness is tracked in by the kernel (4 KiB) and the tile
/// the mirror and the harvest work in (64 KiB, as `watch.rs` folds them).
pub const PAGE: u64 = 4096;
pub const TILE: u64 = 65536;

/// A run of dirty tiles: the first tile's title address and how many.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageRun {
    pub address: u64,
    pub tiles: u32,
}

/// The dirty 4 KiB parts of one dirty tile: bit `p` of `mask` says bytes
/// `[p * 4096, (p + 1) * 4096)` of the tile at `address` may have been
/// written since the harvest before (never 0; every bit set: the tile is
/// taken whole, written or not: view memory, forced tiles, memory write
/// watching cannot see).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileParts {
    pub address: u64,
    pub mask: u16,
}

impl TileParts {
    /// Every tile of `runs`, whole.
    pub fn whole(runs: &[PageRun]) -> Vec<TileParts> {
        runs.iter().flat_map(|r| (0..u64::from(r.tiles)).map(move |k| TileParts { address: r.address + k * TILE, mask: u16::MAX })).collect()
    }

    /// The byte ranges of the tile's dirty parts, in order, joined where
    /// they touch: `[from, to)` title addresses.
    pub fn ranges(self) -> impl Iterator<Item = (u64, u64)> {
        let mut p = 0;
        std::iter::from_fn(move || {
            while p < 16 && self.mask & (1 << p) == 0 {
                p += 1;
            }
            if p >= 16 {
                return None;
            }
            let first = p;
            while p < 16 && self.mask & (1 << p) != 0 {
                p += 1;
            }
            Some((self.address + first * PAGE, self.address + p * PAGE))
        })
    }
}

/// Which of the mirror's host buffers (opaque; 2.4 resolves it to the host
/// resource when it records copies and views).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MirrorBuffer(pub u32);

/// Where a title address range lives on the card: a range of one mirror
/// buffer. The mirror is laid out so that a title reservation never spans
/// two mirror buffers (whatever shape 2.1 chose), so every range of one
/// title buffer is one `MirrorRange`; [`locate`] answering `None` means the
/// memory is not mirrored, never "split it" (no per-draw splitting or
/// copying).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MirrorRange {
    pub buffer: MirrorBuffer,
    pub offset: u64,
    pub len: u64,
}

/// A harvest's number, in request order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HarvestEpoch(pub u64);

/// Card work recorded off the submit thread, to run on the host queue
/// before a batch (the harvest's sync copies, texture uploads, the heap's
/// slot sync). Opaque host lists, made by the module that recorded them
/// (the line only sends them, in order).
#[derive(Debug, Default)]
pub struct CardWork {
    pub lists: Vec<crate::line::HostList>,
    /// Host lists recorded by the memory spine and its subscribers, sent in
    /// this order (the harvest's sync list first).
    #[cfg(windows)]
    pub host: Vec<windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList>,
    pub bytes: u64,
}

/// One finished harvest: the dirty runs, and the card work that brings the
/// card up to them (sync list, then every subscriber's work).
#[derive(Debug, Default)]
pub struct Harvest {
    pub epoch: HarvestEpoch,
    /// Every harvest up to this epoch has been handed to the line, this one
    /// included: the batch sent after this take gives it to its readback
    /// landings ([`readback::land`]). Sync lists of later harvests run after
    /// the batch, so what they sent is newer than its card results.
    pub through: HarvestEpoch,
    pub runs: Vec<PageRun>,
    pub work: CardWork,
    /// Written entries this harvest's readback list (its first card work)
    /// copies, each with its `through` ([`narrow`]): landed and released at
    /// the landing of the batch that takes this harvest, before its
    /// `Landing::Harvested`.
    pub readbacks: Vec<(ReadbackIndex, HarvestEpoch)>,
}

/// Who else needs a harvest's dirty runs (2.5's texture trigger, 2.6's heap
/// diff). Called on a harvest worker, never on the submit thread; adds card
/// work for the runs it cares about to `into`.
pub trait DirtySubscriber: Send + Sync {
    fn dirty(&self, epoch: HarvestEpoch, runs: &[PageRun], into: &mut CardWork);
    /// [`dirty`](Self::dirty) with the dirty 4 KiB parts of every tile of
    /// `runs` (`parts`: one entry a tile of the runs, in address order): for
    /// a subscriber that looks only at what was written. What the harvest
    /// calls; by default the parts are left out.
    fn dirty_parts(&self, epoch: HarvestEpoch, runs: &[PageRun], parts: &[TileParts], into: &mut CardWork) {
        let _ = parts;
        self.dirty(epoch, runs, into);
    }
    /// [`dirty_parts`](Self::dirty_parts), with `seen`: the parts of `parts`
    /// (a subset, in address order) that are dirty at this harvest only
    /// because a pre-round found them and handed them to
    /// [`early`](Self::early): nothing wrote them after that pre-round's
    /// reset of their write watch. What the harvest calls; by default they
    /// are not told apart (a subscriber that did nothing in `early` must
    /// look at them now).
    fn dirty_seen(&self, epoch: HarvestEpoch, runs: &[PageRun], parts: &[TileParts], seen: &[TileParts], into: &mut CardWork) {
        let _ = seen;
        self.dirty_parts(epoch, runs, parts, into);
    }
    /// Title memory (`[from, to)`) this subscriber wants looked at
    /// **between** harvests too, by the harvest worker's pre-rounds
    /// (`pre_round`): none by default.
    fn early_ranges(&self) -> Vec<(u64, u64)> {
        Vec::new()
    }
    /// Title memory (`(address, len)`) a harvest looks at whatever its
    /// submissions read ([`scope`]): what this subscriber reads from the
    /// harvest's runs. None by default (tracked tiles are always looked at).
    fn always_ranges(&self) -> Vec<(u64, u64)> {
        Vec::new()
    }
    /// A pre-round: `parts` are the dirty parts found under the
    /// [`early_ranges`](Self::early_ranges) of every subscriber since the
    /// last pre-round or harvest (their write watch is reset; read the pages
    /// after this call began, as in a harvest). On the harvest worker,
    /// between harvests, never the submit thread. `stop()` says a harvest is
    /// asked for: return soon (a few hundred microseconds). Whatever of
    /// `parts` the subscriber does not get done it must keep for itself and
    /// do at the next [`dirty_seen`](Self::dirty_seen), which names these
    /// parts in `seen` unless something dirtied them again. A panic here
    /// leaves the parts the next harvest's own finds (not `seen`).
    fn early(&self, parts: &[TileParts], stop: &(dyn Fn() -> bool + Sync)) {
        let _ = (parts, stop);
    }
    /// Batches up to harvest `epoch` have landed (the card work a
    /// subscriber added to them is done): its staging can come back.
    fn landed(&self, epoch: HarvestEpoch) {
        let _ = epoch;
    }
}

static SUBSCRIBERS: std::sync::Mutex<Vec<&'static dyn DirtySubscriber>> = std::sync::Mutex::new(Vec::new());

/// Adds a subscriber (at device creation).
pub fn subscribe(s: &'static dyn DirtySubscriber) {
    SUBSCRIBERS.lock().unwrap_or_else(|e| e.into_inner()).push(s);
}

/// What the title's CPU reads back of the card's writes: the only copy-back
/// there is. Query results do not exist on this title.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadbackKind {
    /// Frame tokens and bottom-of-pipe values the CPU waits on (stored by
    /// the landing as CPU stores: nothing to copy).
    FrameToken,
    Timestamp,
    /// Shader-result buffers the title's CPU reads (named at creation).
    Buffer,
    /// The destination of a title copy in memory no mirrored buffer covers.
    CopyDest,
    /// A range the card writes (`readback::written`): every one is read
    /// back, so that "last sent" follows the card (digest section 17).
    Written,
}

/// An entry of the readback list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Readback {
    pub address: u64,
    pub len: u64,
    pub kind: ReadbackKind,
}

/// An entry's place in the readback list: the landing names entries by it
/// (`line::Landing::Readback`), so nothing outside the list can be copied
/// back. Fixed entries below 256, copy and written entries above.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReadbackIndex(pub u16);

static SPINE: OnceLock<Spine> = OnceLock::new();

/// The spine (made at the first use; the mirror's size from
/// `VICTORY_MIRROR_GIB`, default 128, at most 256: session 2.1).
fn spine() -> &'static Spine {
    SPINE.get_or_init(|| {
        // Reads of title memory fail through the handler: it is there first.
        #[cfg(windows)]
        win::install();
        Spine::new(configured_capacity())
    })
}

/// The mirror's size the spine is (or will be) made with, without making it
/// (the view heap probe at device creation needs M3's run length before the
/// spine exists: I1).
pub(crate) fn configured_capacity() -> u64 {
    let gib = std::env::var("VICTORY_MIRROR_GIB").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(128).clamp(1, 256);
    gib << 30
}

/// The spine if made (the fault handler: never makes it).
fn spine_if_made() -> Option<&'static Spine> {
    // (Made before any guard exists: a guard needs a view, which made it.)
    Some(spine())
}

// ---- The harvest worker ----

#[derive(Default)]
struct Harvests {
    /// Last epoch asked for; last done.
    asked: u64,
    done: u64,
    /// Finished, not yet taken: one harvest serves every epoch asked before
    /// it began (by epoch range: first, last).
    ready: BTreeMap<u64, (u64, Option<Harvest>)>,
    started: bool,
    /// The highest epoch taken: every harvest up to it has been handed to
    /// the line ([`sent_through`]).
    taken: u64,
    /// (2.8j census) The reasons ([`instr::AskWhy`] bits) of the asks since
    /// the worker last began a harvest.
    mask: u32,
    /// What the asks since the worker last began a harvest read
    /// ([`scope`]): taken with them, under this lock.
    scope: Option<scope::Acc>,
}

static HARVESTS: (Mutex<Harvests>, Condvar) =
    (Mutex::new(Harvests { asked: 0, done: 0, ready: BTreeMap::new(), started: false, taken: 0, mask: 0, scope: None }), Condvar::new());

/// (2.8j census) Harvests begun so far: the worker adds one where it takes
/// the asks a harvest serves (under the harvests' lock). The line reads it
/// at a title call and again when it asks: more means a harvest began since.
static BEGINS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Harvests begun so far ([`BEGINS`]; the 2.8j census).
pub(crate) fn begins() -> u64 {
    BEGINS.load(std::sync::atomic::Ordering::Acquire)
}

fn harvests() -> std::sync::MutexGuard<'static, Harvests> {
    HARVESTS.0.lock().unwrap_or_else(|e| e.into_inner())
}

/// [`harvests`] for the worker when it marks a harvest done: its wait for
/// the lock is said ([`held`]).
fn harvests_waited() -> std::sync::MutexGuard<'static, Harvests> {
    let _waiting = held::waiting(held::At::Harvests);
    harvests()
}

/// The harvest worker is about to wait in the descriptor pool (`join`: for
/// its helpers' last jobs; else for its turn): said by the watch until the
/// guard drops. Nothing on any other thread.
pub(crate) fn waiting_on_pool(join: bool) -> Option<held::Waiting> {
    held::waiting(if join { held::At::PoolJoin } else { held::At::PoolTurn })
}

/// Asks for the harvest of everything dirty up to now (the line, once a
/// batch's fence and value gates are met). Returns at once; a worker does it.
pub fn request_harvest() -> HarvestEpoch {
    request_harvest_why(instr::AskWhy::Other)
}

/// [`request_harvest`], saying why (the line's paths; the 2.8j census:
/// counted, nothing else changes).
pub(crate) fn request_harvest_why(why: instr::AskWhy) -> HarvestEpoch {
    // (A harvest asked behind a batch that wrote, or for carried ranges, is
    // there to read results back: it serves no reader. Any other ask that
    // does not say what it reads brings everything.)
    let ask = match why {
        instr::AskWhy::Flush | instr::AskWhy::Carried => scope::Ask::Nothing,
        _ => scope::Ask::All,
    };
    request_harvest_scoped(why, ask)
}

/// [`request_harvest_why`], saying what the ask serves reads ([`scope`]):
/// the harvest it waits for looks at least at that.
pub(crate) fn request_harvest_scoped(why: instr::AskWhy, ask: scope::Ask) -> HarvestEpoch {
    instr::add(instr::N::Asks, 1);
    instr::asked(why);
    let mut h = harvests();
    h.scope.get_or_insert_with(Default::default).add(ask);
    h.mask |= why.bit();
    h.asked += 1;
    let epoch = h.asked;
    // (What a pre-round looks at between its jobs, without the lock.)
    ASKED.store(epoch, std::sync::atomic::Ordering::Release);
    if !h.started {
        h.started = true;
        std::thread::Builder::new()
            .name("victory-harvest".into())
            .spawn(worker)
            .expect("the harvest worker starts");
    }
    HARVESTS.1.notify_all();
    HarvestEpoch(epoch)
}

/// Whether harvest `epoch` (and every subscriber's part of it) is done.
pub fn harvested(epoch: HarvestEpoch) -> bool {
    harvests().done >= epoch.0
}

/// The finished harvest `epoch` (once [`harvested`]), handed over once. It
/// carries the card work of **every** harvest done up to `epoch` that no
/// batch took yet, oldest first: batches of different title queues may be
/// sent in any order, and whichever goes first must bring the card up to
/// date for all of them (a later-taken earlier epoch then gets nothing).
pub fn take_harvest(epoch: HarvestEpoch) -> Option<Harvest> {
    let h = harvests().take(epoch);
    if h.is_some() {
        TAKEN.fetch_max(epoch.0, std::sync::atomic::Ordering::AcqRel);
    }
    h
}

/// The newest harvest epoch taken by the line ([`take_harvest`]).
static TAKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The newest harvest epoch whose card work is on the host queue
/// ([`harvests_sent`]): a fetch reads it before its own copy goes.
static SENT_THROUGH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Held by the line around a send and [`harvests_sent`], and by a fetch
/// around its look at the tile and its own send (2.8d review: a harvest
/// sent between a fetch's read of [`SENT_THROUGH`] and its copy would be on
/// the card before the copy yet counted after it).
pub(crate) static SEND: Mutex<()> = Mutex::new(());

/// The line's hold of [`SEND`] around one send.
pub fn send_order() -> std::sync::MutexGuard<'static, ()> {
    SEND.lock().unwrap_or_else(|e| e.into_inner())
}

/// The line sent what it took (submit thread, right after
/// `ExecuteCommandLists`: one atomic). Every harvest taken so far is on
/// the host queue now (2.8d: a fetch of a sealed tile lands only what a
/// harvest at or below this sent).
pub fn harvests_sent() {
    use std::sync::atomic::Ordering::AcqRel;
    SENT_THROUGH.fetch_max(TAKEN.load(std::sync::atomic::Ordering::Acquire), AcqRel);
}

/// Who asked for a fetch (counted).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FetchWhy {
    Fault,
    Unmap,
    Kernel,
    Track,
    /// A read of ours (`read_title`, a CPU copy at a landing).
    Ours,
}

/// Fetches sealed title tile `tile` (2.8d, `harvest::seal`): the mirror tile
/// is copied to PC memory behind everything sent, the caller waits for the
/// card (once a tile; counted with its wait), and the tile's title memory
/// and "last sent" take it; shared from then on. Never called holding the
/// card or the physical lock. Whether the tile is not sealed any more.
#[cfg(windows)]
pub(crate) fn fetch(tile: u64, why: FetchWhy) -> bool {
    fetch_keeping(tile, why, None)
}

/// [`fetch`], leaving title memory in `keep` as it is (a DMA's bytes).
#[cfg(windows)]
fn fetch_keeping(tile: u64, why: FetchWhy, keep: Option<(usize, usize)>) -> bool {
    use instr::{N, add};
    // One at a time: a second thread that touched the same tile finds it
    // fetched when it gets here.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let s = spine();
    if s.sealed_at(tile).is_none() {
        return true;
    }
    let Some(c) = card::card() else { return false };
    let mut v = 0u64;
    let started = std::time::Instant::now();
    // Under `SEND` (taken by `fetch_tile`): the tile's place and `v` are read
    // right before the copy goes, so every harvest at or below `v` is on the
    // queue ahead of it and none above.
    let bytes = match c.fetch_tile(&mut || {
        v = SENT_THROUGH.load(std::sync::atomic::Ordering::Acquire);
        s.sealed_place(tile)
    }) {
        Ok(Some(b)) => b,
        Ok(None) => return s.sealed_at(tile).is_none(),
        Err(e) => {
            add(N::FetchFailed, 1);
            tracing::error!(error = e, "fetch of a sealed tile failed: it stays sealed");
            return false;
        }
    };
    let ns = started.elapsed().as_nanos() as u64;
    let done = s.fetch_keeping(tile, &bytes, v, keep, &mut win::Win::new(), |at, b| {
        // SAFETY: the tile's title memory, opened by `fetch_apply` for this store.
        unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), at as *mut u8, b.len()) }
    });
    if done.done {
        add(N::Fetches, 1);
        add(N::FetchNs, ns);
        add(
            match why {
                FetchWhy::Fault => N::FetchFault,
                FetchWhy::Unmap => N::FetchUnmap,
                FetchWhy::Kernel => N::FetchKernel,
                FetchWhy::Track | FetchWhy::Ours => N::FetchTrack,
            },
            1,
        );
        crate::budget::add(crate::budget::Counter::Fetches, 1);
        crate::budget::add(crate::budget::Counter::FetchWaitNs, ns);
    }
    s.sealed_at(tile).is_none()
}

/// [`fetch_range`] for a store of ours that follows (a CPU copy's destination).
pub(crate) fn fetch_sealed(at: u64, len: u64) {
    fetch_range(at, len, FetchWhy::Ours);
}

/// Fetches every sealed tile of `[at, at + len)` (a hook before the title's
/// memory there changes hands).
fn fetch_range(at: u64, len: u64, why: FetchWhy) {
    #[cfg(windows)]
    {
        // (Nothing sealed: nothing to fetch or count, as before 2.8i.)
        if harvest::SEALED.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            return;
        }
        let s = spine();
        // Checked before any lock is taken (2.8i: a thread that holds a card
        // shard or the physical lock takes no other; before, `sealed_in`
        // took the card lock first). Cannot fetch here; the access that
        // follows is refused and counted (by the sealed bits, no lock).
        if s.held_by_this_thread() {
            let n = s.sealed_bits_in(at, len);
            if n != 0 {
                instr::add(instr::N::SealedOurs, n);
            }
            return;
        }
        let tiles = s.sealed_in(at, len);
        for t in tiles {
            fetch(t, why);
        }
    }
    #[cfg(not(windows))]
    let _ = (at, len, why);
}


/// The last epoch of the newest finished harvest no batch took that
/// carries readback entries (2.8: the line sends such work on its own when
/// it has nothing else to send, so card results land without a following
/// batch).
pub fn untaken_readbacks() -> Option<HarvestEpoch> {
    let h = harvests();
    h.ready
        .iter()
        .rev()
        .find(|(_, (_, x))| x.as_ref().is_some_and(|x| !x.readbacks.is_empty()))
        .map(|(_, (last, _))| HarvestEpoch(*last))
}

impl Harvests {
    fn take(&mut self, epoch: HarvestEpoch) -> Option<Harvest> {
        if self.done < epoch.0 {
            return None;
        }
        self.taken = self.taken.max(epoch.0);
        let mut out = Harvest { epoch, through: HarvestEpoch(self.taken), ..Harvest::default() };
        let firsts: Vec<u64> = self.ready.range(..=epoch.0).map(|(&f, _)| f).collect();
        for f in firsts {
            let Some((_, slot)) = self.ready.remove(&f) else { continue };
            if let Some(h) = slot {
                out.runs.extend(h.runs);
                out.work.lists.extend(h.work.lists);
                #[cfg(windows)]
                out.work.host.extend(h.work.host);
                out.work.bytes += h.work.bytes;
                out.readbacks.extend(h.readbacks);
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod take_tests {
    use super::*;

    /// A harvest that panicked after taking ranges for readback: they go up
    /// whole at the next harvest (forced, with no "last sent": see
    /// `Spine::resend`).
    #[test]
    fn an_abandoned_harvest_resends_what_it_took() {
        let at = 0x7_7700_0000u64;
        assert!(!spine().is_forced(at));
        abandon(&[], &Taken { ranges: vec![(at + 8, 16), (at + 3 * TILE, 1)], entries: Vec::new() });
        assert!(spine().is_forced(at) && spine().is_forced(at + 3 * TILE));
        assert!(!spine().is_forced(at + TILE));
    }

    /// The watch runs on the thread that must say a stall: with the card
    /// lock and the physical lock held by someone who does not come back
    /// (as at the two stalls of 2.8b, where this thread's lines stopped at
    /// its first look), it still returns, and the gauges show their last
    /// values. (Before: `card_tiles()` waited for the card lock for ever.)
    #[test]
    fn the_watch_waits_for_no_lock_a_stall_may_hold() {
        let s = spine();
        s.with_card_and_physical_held(|| {
            // (The instruments' line is shown, so its gauges are read.)
            instr::add(instr::N::Asks, 1);
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                watch();
                let _ = tx.send(());
            });
            assert!(rx.recv_timeout(std::time::Duration::from_secs(20)).is_ok(), "the watch waited for a lock a stall holds");
            let [card, physical] = s.lock_states();
            assert!(matches!(card.held, Some((held::At::Test, _, _))), "{card:?}");
            assert!(matches!(physical.held, Some((held::At::Test, _, _))), "{physical:?}");
            assert!(s.card_tiles_now().is_none() && s.both_now().is_none() && s.card_windows().is_empty());
        });
        // (Another test may hold the lock for a moment: looked for a while.)
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while s.card_tiles_now().is_none() {
            assert!(std::time::Instant::now() < deadline, "the gauge reads again once the lock is free");
            std::thread::yield_now();
        }
    }

    /// What the stall line says: the counters, the worker's stage and what
    /// it waits on, who holds what, and loudly when the worker is idle.
    #[test]
    fn the_stall_line_names_the_worker_the_holders_and_an_idle_worker() {
        let view = |stage, wait: held::WorkerWait| StallView {
            ms: 3012,
            asked: 4044,
            done: 4042,
            counters_stale: 0,
            stage,
            stage_ms: 3010,
            wait,
            parts: vec![
                held::LockState { what: held::At::Card, held: Some((held::At::Land, 0x1f8, 3011)), waiting: 2 }.shown(),
                held::LockState { what: held::At::Physical, held: None, waiting: 0 }.shown(),
            ],
            busy: vec![("forced", false), ("ring", true), ("staging", true)],
        };
        let stuck = view(2, held::WorkerWait { what: held::At::Card, at: held::At::HarvestTile, ms: 3009 });
        assert!(!stuck.idle_bug());
        assert_eq!(
            stall_line(&stuck),
            "memory: a harvest has been asked and not done for 3012 ms: asked 4044 done 4042 | worker: stage 2 (spine) for 3010 ms, \
             waiting on the card lock at harvest-tile for 3009 ms | the card lock: held at land by thread 0x1f8 for 3011 ms, 2 waiting | \
             the physical lock: free, 0 waiting | other locks taken right now: ring staging (of 3)"
        );
        let idle = view(0, held::WorkerWait { what: held::At::Idle, at: held::At::Nothing, ms: 3009 });
        assert!(idle.idle_bug());
        let l = stall_line(&idle);
        assert!(l.contains("stage 0 (between harvests)") && l.contains("waiting on the idle condvar (no harvest asked) for 3009 ms"), "{l}");
        assert!(l.contains("THE WORKER IS IDLE WITH A HARVEST ASKED: A BUG"), "{l}");
        // A pre-round that stands with a harvest asked is named a pre-round,
        // never an idle worker: with nothing marked (the idle marker covers
        // the condvar waits only), and even if the marker read idle.
        let pre = view(5, held::WorkerWait { what: held::At::Nothing, at: held::At::Nothing, ms: 0 });
        assert!(!pre.idle_bug());
        let l = stall_line(&pre);
        assert!(l.contains("stage 5 (pre-round) for 3010 ms, waiting on nothing we mark") && !l.contains("subscriber") && !l.contains("A BUG"), "{l}");
        let pre = view(5, held::WorkerWait { what: held::At::Idle, at: held::At::Nothing, ms: 3009 });
        assert!(!pre.idle_bug(), "stage 5 is a pre-round, not an idle worker");
        assert!(!stall_line(&pre).contains("A BUG"));
        // On a watched lock inside a pre-round: the lock is named.
        let pre = view(5, held::WorkerWait { what: held::At::Card, at: held::At::HarvestTile, ms: 2500 });
        assert!(stall_line(&pre).contains("stage 5 (pre-round) for 3010 ms, waiting on the card lock at harvest-tile for 2500 ms"), "{}", stall_line(&pre));
        // In a call of the host's (nothing we mark): said as such, not as idle.
        let host = view(13, held::WorkerWait { what: held::At::Nothing, at: held::At::Nothing, ms: 0 });
        assert!(!host.idle_bug());
        assert!(stall_line(&host).contains("stage 13 (subscriber 3) for 3010 ms, waiting on nothing we mark"), "{}", stall_line(&host));
        let mut stale = view(2, held::WorkerWait { what: held::At::Harvests, at: held::At::Nothing, ms: 5 });
        stale.counters_stale = 4;
        assert!(stall_line(&stale).contains("done 4042 (as last read: the harvests' lock was taken at the last 4 looks)"));
    }

    /// The mapping lock says who holds it to write (a remap) while it is held.
    #[test]
    fn a_remap_in_hand_is_named() {
        let held = title_memory_remapping();
        let l = mapping_shown(crate::line::now_ns() / 1_000_000);
        assert!(l.contains(&format!("held to write by thread {:#x}", held::thread())), "{l}");
        drop(held);
        assert!(mapping_shown(0).contains("not held to write"));
    }

    fn done(h: &mut Harvests, first: u64, last: u64, bytes: u64) {
        let mut x = Harvest::default();
        x.work.bytes = bytes;
        h.ready.insert(first, (last, Some(x)));
        h.done = last;
        h.asked = last;
    }

    #[test]
    fn whichever_batch_goes_first_takes_every_earlier_harvest() {
        let mut h = Harvests::default();
        done(&mut h, 5, 5, 10);
        done(&mut h, 6, 6, 20);
        // The batch of epoch 6 goes first: it brings both.
        assert_eq!(h.take(HarvestEpoch(6)).unwrap().work.bytes, 30);
        // Epoch 5's batch, later: nothing left to send, and not an error.
        assert_eq!(h.take(HarvestEpoch(5)).unwrap().work.bytes, 0);
        assert!(h.take(HarvestEpoch(7)).is_none(), "not done yet");
    }

    #[test]
    fn a_harvest_serving_several_epochs_is_handed_out_once() {
        let mut h = Harvests::default();
        done(&mut h, 1, 3, 7);
        assert_eq!(h.take(HarvestEpoch(2)).unwrap().work.bytes, 7);
        assert_eq!(h.take(HarvestEpoch(1)).unwrap().work.bytes, 0);
        assert_eq!(h.take(HarvestEpoch(3)).unwrap().work.bytes, 0);
    }
}

/// Waits for and does harvests, for ever; between them, while none is asked
/// for, it runs the pre-rounds ([`pre_round`]).
///
/// **One thread.** A pre-round and a harvest never overlap: whatever a
/// pre-round did (its write-watch resets, noted in the spine; its
/// subscribers' work, joined before it returns) is complete before the next
/// harvest begins, and so before that harvest is marked done. The harvest
/// stays the last gate of every batch.
fn worker() {
    held::worker_is_me();
    crate::budget::add(crate::budget::Counter::HarvestThreads, spine().threads() as u64);
    crate::budget::add(crate::budget::Counter::CardLock, u64::from(spine().card_lock()));
    crate::budget::add(crate::budget::Counter::CardShards, spine().card_shards() as u64);
    let mut pre = PreClock::new();
    #[cfg(windows)]
    let mut os = win::Win::new();
    #[cfg(not(windows))]
    let mut os = NoOs;
    let mut rule = scope::Rule::default();
    loop {
        let (upto, mask, acc) = {
            let mut h = harvests();
            loop {
                if h.asked != h.done {
                    // (2.8j census) The reasons of the asks this harvest
                    // serves; one more harvest begun.
                    BEGINS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    break (h.asked, std::mem::take(&mut h.mask), h.scope.take().unwrap_or_default());
                }
                // Idle: an untimed wait when pre-rounds are off or nobody
                // wants one, else a timed one until the next is due. The
                // idle marker covers the two waits **only**: held across a
                // pre-round too (as it was), a pre-round that stood with a
                // harvest asked was said to be an idle worker with a lost
                // wake-up, the one thing it was not (2.8b review 2).
                match pre.left() {
                    None => {
                        let _idle = held::waiting(held::At::Idle);
                        h = HARVESTS.1.wait(h).unwrap_or_else(|e| e.into_inner());
                    }
                    Some(left) if !left.is_zero() => {
                        let _idle = held::waiting(held::At::Idle);
                        h = HARVESTS.1.wait_timeout(h, left).unwrap_or_else(|e| e.into_inner()).0;
                    }
                    Some(_) => {
                        let done = h.done;
                        drop(h);
                        let did = pre_round(done, &mut os);
                        pre.done(did);
                        h = harvests();
                    }
                }
            }
        };
        // The worker's wall from here to its next idle wait: its load, since
        // every batch waits on this one thread (`harvest_busy_ms`, 2.8f).
        let busy = std::time::Instant::now();
        // What this harvest looks at (`scope`): the asks' reads, the
        // subscribers' memory, or everything.
        let want = scope::begin(&mut rule, &spine().dir, acc, crate::frame::current(), || {
            let subscribers: Vec<&'static dyn DirtySubscriber> = SUBSCRIBERS.lock().unwrap_or_else(|e| e.into_inner()).clone();
            subscribers.iter().flat_map(|sub| sub.always_ranges()).collect()
        });
        spine().set_want(want);
        crate::budget::add_since(crate::budget::Counter::RvBeginNs, busy);
        let first = harvests().done + 1;
        instr::harvest_mask(mask, (upto + 1).saturating_sub(first));
        let mut out = Harvest { epoch: HarvestEpoch(first), ..Harvest::default() };
        let mut taken = Taken::default();
        let harvest = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| harvest_now(first, &mut out, &mut taken))) {
            Ok(()) => out,
            Err(_) => {
                // The line must not wait for ever; what this harvest held is
                // lost (said loudly). The ranges it took for readback go up
                // whole, and its entries go.
                tracing::error!(epoch = first, "harvest worker panicked: this harvest is empty, title writes may be missing from the mirror");
                abandon(&out.readbacks, &taken);
                // Its lists are never sent: their stamps are not read, and a
                // slot of the compare's reference its sync list would have
                // filled is not ready.
                spine().sync_unsent(first);
                #[cfg(windows)]
                if let Some(c) = card::card() {
                    c.unsent(first);
                }
                let mut empty = Harvest { epoch: HarvestEpoch(first), ..Harvest::default() };
                // Card work the subscribers recorded beside step 4 before the
                // panic (texture uploads: they marked their textures done):
                // sent with the empty harvest, so it is not lost (it does not
                // depend on the sync list).
                for SendWork(w) in std::mem::take(&mut *ORPHANED.lock().unwrap_or_else(|e| e.into_inner())) {
                    #[cfg(windows)]
                    empty.work.host.extend(w.host);
                    empty.work.lists.extend(w.lists);
                    empty.work.bytes += w.bytes;
                }
                empty
            }
        };
        let after_started = std::time::Instant::now();
        // C10: a harvest with no readback entry lands nothing of what it took
        // (its ranges were sealed, given up or carried, or it died): its
        // take lets go now, not at a landing that may never come.
        let entries = !harvest.readbacks.is_empty();
        let mut h = harvests_waited();
        h.ready.insert(first, (upto, Some(harvest)));
        h.done = upto;
        // Harvests nobody took (the line asks without taking until 2.8)
        // are let go after a while.
        let stale: Vec<u64> = h.ready.range(..first.saturating_sub(4096)).map(|(&f, _)| f).collect();
        let resolve = stale.clone();
        for f in stale {
            // Its readbacks never land: their ranges go up whole.
            if let Some((_, Some(x))) = h.ready.remove(&f) {
                abandon(&x.readbacks, &Taken::default());
                spine().sync_unsent(f);
                #[cfg(windows)]
                if let Some(c) = card::card() {
                    c.unsent(f);
                }
            }
        }
        HARVESTS.1.notify_all();
        drop(h);
        // (Out of the harvests' lock: the landing may be woken.)
        for f in resolve {
            narrow::results_resolved(f);
        }
        if !entries {
            narrow::results_resolved(first);
        }
        // The line's submit thread sleeps on an entry blocked at its harvest
        // gate (it polls only memory values): it must be woken, or it waits
        // for the next title call (the house boot ran at one frame in 3 s).
        crate::line::order::wake();
        pre.harvested();
        crate::budget::add_since(crate::budget::Counter::RvAfterNs, after_started);
        crate::budget::add_since(crate::budget::Counter::HarvestBusyNs, busy);
        scope::pass_done(busy.elapsed().as_nanos() as u64);
    }
}

// ---- Pre-rounds ----
//
// The title writes its descriptor records over several milliseconds and then
// submits; found only at the submission's harvest, all of that work sits on
// the batch path. A **pre-round** moves it ahead of the gate: while no
// harvest is asked for, the harvest worker asks write watching for the
// memory its subscribers name (`DirtySubscriber::early_ranges`: the placed
// descriptor heaps), hands the dirty parts to them (`early`: the descriptor
// sync's own compare and make), and the spine remembers those parts for the
// next harvest (`Spine::pre_watch`).
//
// What holds (tests named where each is made to hold):
// - **One owner of write watching.** The pre-round's look is the spine's own
//   (`Spine::pre_watch`: the helper and the runs of the harvest's step 1),
//   on the harvest worker. No other thread, no other caller.
// - **The harvest sees everything a pre-round saw.** The parts are remembered
//   in the spine and are dirty for the next harvest in every respect: their
//   bytes go up to the mirror, and every subscriber gets them in its runs
//   and parts (`harvest::tests::a_pre_rounds_parts_are_the_next_harvests_too`).
//   A pre-round only adds an earlier look by its subscribers.
// - **No write is missed.** A pre-round resets the write watch first and its
//   subscribers read the pages after (as a harvest does): a write before
//   the reset is in the page when it is read; a write after it dirties the
//   page again, for the next pre-round or the harvest
//   (`a_part_written_again_after_a_pre_round_is_not_seen`).
// - **The harvest is still the last gate.** Every write made before the
//   title submitted is found by the gate's harvest or was found by an
//   earlier pre-round, whose subscribers finished (or kept the rest for the
//   harvest) before the harvest began: one thread does both (`worker`).
// - **Not on the batch path**, unless a harvest is asked for while a
//   pre-round runs: the subscribers look at `stop()` between their jobs and
//   return. What such a request waited is measured ([`PreStop`]) and counted
//   as what the batches pay (`heap_gate_ms`); the pre-rounds' own wall is
//   `heap_pre_ms`, their number `heap_pre_rounds`.
// - Nothing is added to the submit thread but one store: `request_harvest`
//   puts the epoch it already has in one more atomic.

/// The last epoch asked for ([`request_harvest`]), for a look without the lock.
static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Microseconds the idle harvest worker waits before a pre-round
/// (`VICTORY_HEAP_PRE_US`, default 0: no pre-rounds; 1000 was measured, see the ledger). `u64::MAX`: not
/// read yet. (The wait is a condition variable's: on Windows it is rounded
/// up to whole milliseconds.)
static PRE_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);

fn pre_us() -> u64 {
    use std::sync::atomic::Ordering::Relaxed;
    match PRE_US.load(Relaxed) {
        u64::MAX => {
            let us = std::env::var("VICTORY_HEAP_PRE_US").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0).min(1_000_000);
            // (Kept if the harness set it meanwhile.)
            match PRE_US.compare_exchange(u64::MAX, us, Relaxed, Relaxed) {
                Ok(_) => us,
                Err(set) => set,
            }
        }
        us => us,
    }
}

/// Sets the pre-rounds' wait, and returns what it was (the harness: a case
/// with pre-rounds off or on, whatever the environment says). Takes effect
/// at the worker's next wake (a harvest).
pub fn set_pre_us(us: u64) -> u64 {
    let was = pre_us();
    PRE_US.store(us.min(1_000_000), std::sync::atomic::Ordering::Relaxed);
    was
}

/// The pre-rounds' counters, since the start ([`pre_counts`]).
static PRE: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];
const PRE_ROUNDS: usize = 0;
const PRE_EMPTY: usize = 1;
const PRE_NS: usize = 2;
const PRE_EMPTY_NS: usize = 3;
const PRE_CUT: usize = 4;
const PRE_WAITED_NS: usize = 5;

/// The pre-rounds since the start: rounds; of them with nothing dirty;
/// nanoseconds of the worker in all of them; in the empty ones (the cost of
/// its idle wakes: the look itself); rounds a harvest request came behind;
/// nanoseconds harvest requests waited behind a pre-round (in
/// `heap_gate_ms` too).
pub fn pre_counts() -> [u64; 6] {
    PRE.each_ref().map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
}

/// When the idle worker's next pre-round is due.
struct PreClock {
    /// When the worker went idle (after a harvest or a pre-round).
    since: std::time::Instant,
    /// Nobody wanted a pre-round at the last look (no write-watched heap):
    /// none until the next harvest.
    nobody: bool,
    /// Pre-rounds in a row that found nothing dirty (the title is not
    /// writing: the wait grows, up to sixteen times, until one finds
    /// something or a harvest comes).
    empty: u32,
}

/// What a pre-round did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreDid {
    /// No subscriber names memory to look at.
    Nobody,
    /// Nothing was dirty (or the look could not be made now).
    Empty,
    Work,
}

impl PreClock {
    fn new() -> PreClock {
        PreClock { since: std::time::Instant::now(), nobody: false, empty: 0 }
    }

    /// The wait before a pre-round at `us` microseconds, after `empty`
    /// empty ones in a row.
    fn wait_of(us: u64, empty: u32) -> std::time::Duration {
        std::time::Duration::from_micros(us << (empty / 64).min(4))
    }

    /// How long the idle worker waits before its next pre-round (zero: now);
    /// `None`: no pre-round, wait for a harvest.
    fn left(&self) -> Option<std::time::Duration> {
        let us = pre_us();
        if us == 0 || self.nobody {
            return None;
        }
        Some(Self::wait_of(us, self.empty).saturating_sub(self.since.elapsed()))
    }

    fn done(&mut self, did: PreDid) {
        self.since = std::time::Instant::now();
        match did {
            PreDid::Nobody => self.nobody = true,
            PreDid::Empty => self.empty = self.empty.saturating_add(1),
            PreDid::Work => self.empty = 0,
        }
    }

    fn harvested(&mut self) {
        self.since = std::time::Instant::now();
        self.nobody = false;
        self.empty = 0;
    }
}

/// What a pre-round's subscribers ask between their jobs: whether a harvest
/// is asked for. It also notes the last moment none was, so that the time a
/// request waits behind the pre-round is known with nothing on the asker's
/// side: the wait is at most the time from the last "no" to the pre-round's
/// end ([`waited`](Self::waited): never less than the true wait).
struct PreStop<'a> {
    /// The last epoch asked for ([`ASKED`]; a test's own).
    asked: &'a std::sync::atomic::AtomicU64,
    /// The last harvest done when the pre-round began.
    done: u64,
    started: std::time::Instant,
    /// Nanoseconds after `started` of the last look that found no request.
    free: std::sync::atomic::AtomicU64,
}

impl<'a> PreStop<'a> {
    fn new(asked: &'a std::sync::atomic::AtomicU64, done: u64) -> PreStop<'a> {
        PreStop { asked, done, started: std::time::Instant::now(), free: std::sync::atomic::AtomicU64::new(0) }
    }

    fn asked(&self) -> bool {
        self.asked.load(std::sync::atomic::Ordering::Acquire) != self.done
    }

    /// Whether a harvest is asked for (the subscribers' `stop`).
    fn stop(&self) -> bool {
        if self.asked() {
            return true;
        }
        self.free.fetch_max(self.started.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        false
    }

    /// At the pre-round's end: (its wall, the most a harvest request waited
    /// behind it), nanoseconds.
    fn waited(&self) -> (u64, u64) {
        let wall = self.started.elapsed().as_nanos() as u64;
        let waited = if self.asked() { wall.saturating_sub(self.free.load(std::sync::atomic::Ordering::Relaxed)) } else { 0 };
        (wall, waited)
    }
}

/// No platform under the harvest (not Windows): nothing is write-watched.
#[cfg(not(windows))]
struct NoOs;
#[cfg(not(windows))]
impl physical::Protect for NoOs {
    fn protect(&mut self, _: usize, _: usize, _: bool) -> bool {
        false
    }
    fn noaccess(&mut self, _: usize, _: usize) -> bool {
        false
    }
}
#[cfg(not(windows))]
impl harvest::Os for NoOs {
    fn seal_private(&mut self, _: usize, _: usize) -> harvest::PrivateSeal {
        harvest::PrivateSeal::Failed
    }
    fn unseal_private(&mut self, _: usize, _: usize) -> bool {
        false
    }
    fn write_watch(&mut self, _: usize, _: usize, _: &mut Vec<usize>) -> bool {
        false
    }
    fn read(&mut self, _: usize, _: &mut [u8], _: bool) -> bool {
        false
    }
}

/// One pre-round, on the idle harvest worker (`done`: the last harvest
/// done): the spine's write watch of what the subscribers name, then their
/// early look at the dirty parts. See the notes above.
fn pre_round(done: u64, os: &mut impl harvest::Os) -> PreDid {
    let subscribers: Vec<&'static dyn DirtySubscriber> = SUBSCRIBERS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if subscribers.is_empty() {
        return PreDid::Nobody;
    }
    pre_round_with(spine(), &subscribers, done, os)
}

fn pre_round_with(s: &Spine, subscribers: &[&'static dyn DirtySubscriber], done: u64, os: &mut impl harvest::Os) -> PreDid {
    pre_round_on(s, subscribers, &ASKED, done, os)
}

fn pre_round_on(s: &Spine, subscribers: &[&'static dyn DirtySubscriber], asked: &std::sync::atomic::AtomicU64, done: u64, os: &mut impl harvest::Os) -> PreDid {
    use std::sync::atomic::Ordering::Relaxed;
    let ranges: Vec<(u64, u64)> = subscribers.iter().flat_map(|sub| sub.early_ranges()).collect();
    if ranges.is_empty() {
        return PreDid::Nobody;
    }
    // No remap while title memory is watched and read, as in a harvest; a
    // remap under way is not waited for (the harvest takes what it leaves).
    let Ok(_reading) = MAPPING.try_read() else { return PreDid::Empty };
    stage(5);
    let stop = PreStop::new(asked, done);
    let parts = s.pre_watch(os, &ranges);
    if !parts.is_empty() {
        let mut failed = false;
        for sub in subscribers {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sub.early(&parts, &|| stop.stop()))).is_err() {
                tracing::error!("a pre-round's subscriber panicked: its parts are the next harvest's own");
                failed = true;
            }
        }
        // Taken by every subscriber (looked at, or kept by it for the
        // harvest): the harvest may tell them apart. Else they stay its own.
        if !failed {
            s.early_seen(&parts);
        }
    }
    let (wall, waited) = stop.waited();
    stage(0);
    PRE[PRE_ROUNDS].fetch_add(1, Relaxed);
    PRE[PRE_NS].fetch_add(wall, Relaxed);
    crate::budget::add(crate::budget::Counter::HeapPreRounds, 1);
    crate::budget::add(crate::budget::Counter::HeapPreNs, wall);
    if parts.is_empty() {
        PRE[PRE_EMPTY].fetch_add(1, Relaxed);
        PRE[PRE_EMPTY_NS].fetch_add(wall, Relaxed);
    }
    if waited != 0 {
        // What the batch behind that request paid for the pre-round.
        PRE[PRE_CUT].fetch_add(1, Relaxed);
        PRE[PRE_WAITED_NS].fetch_add(waited, Relaxed);
        crate::descriptor::gate_waited(waited);
    }
    if parts.is_empty() { PreDid::Empty } else { PreDid::Work }
}

#[cfg(test)]
mod pre_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    #[test]
    fn the_idle_wait_grows_only_while_pre_rounds_find_nothing() {
        let us = |us, empty| PreClock::wait_of(us, empty).as_micros() as u64;
        assert_eq!((us(1000, 0), us(1000, 63), us(1000, 64), us(1000, 200), us(1000, 100_000)), (1000, 1000, 2000, 8000, 16_000));
        let mut c = PreClock::new();
        c.done(PreDid::Empty);
        c.done(PreDid::Empty);
        assert_eq!(c.empty, 2);
        c.done(PreDid::Work);
        assert_eq!(c.empty, 0);
        // Nobody wants one: no timed wait until a harvest was done.
        c.done(PreDid::Nobody);
        assert_eq!(c.left(), None);
        c.harvested();
        assert!(!c.nobody);
    }

    /// `stop` is false until a harvest is asked for; the wait counted for a
    /// request is the time since the last look that found none, so never
    /// less than what the request waited.
    #[test]
    fn a_request_behind_a_pre_round_is_counted_from_the_last_free_look() {
        let asked = AtomicU64::new(7);
        let free = PreStop::new(&asked, 7);
        assert!(!free.stop());
        std::thread::sleep(std::time::Duration::from_millis(2));
        let (wall, waited) = free.waited();
        assert!(wall >= 2_000_000 && waited == 0, "no request: nothing waited ({wall}, {waited})");
        // A request is there (the epochs differ): stop, and the wait runs
        // from the last free look (the pre-round's start here).
        let behind = PreStop::new(&asked, 7);
        assert!(!behind.stop());
        asked.store(8, Relaxed);
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert!(behind.stop());
        let (wall, waited) = behind.waited();
        assert!(waited >= 2_000_000 && waited <= wall, "({wall}, {waited})");
    }

    /// A subscriber that looks at ranges in pre-rounds.
    struct Early {
        ranges: Vec<(u64, u64)>,
        got: std::sync::Mutex<Vec<TileParts>>,
        calls: AtomicU64,
        panics: bool,
    }

    impl DirtySubscriber for Early {
        fn dirty(&self, _: HarvestEpoch, _: &[PageRun], _: &mut CardWork) {}
        fn early_ranges(&self) -> Vec<(u64, u64)> {
            self.ranges.clone()
        }
        fn early(&self, parts: &[TileParts], stop: &(dyn Fn() -> bool + Sync)) {
            self.calls.fetch_add(1, Relaxed);
            let _ = stop();
            self.got.lock().unwrap().extend_from_slice(parts);
            assert!(!self.panics, "the test's panic");
        }
    }

    fn early(ranges: Vec<(u64, u64)>, panics: bool) -> &'static Early {
        Box::leak(Box::new(Early { ranges, got: Default::default(), calls: AtomicU64::new(0), panics }))
    }

    /// The pre-round as the worker runs it, on a spine and a platform of
    /// the test's own: nobody to look for, nothing dirty, dirty parts handed
    /// to the subscriber and told seen to the harvest, and a subscriber
    /// that panics (its parts stay the harvest's own finds).
    #[test]
    fn a_pre_round_hands_the_dirty_parts_on_and_the_harvest_still_has_them() {
        use harvest::tests::{FakeOs, nothing};
        let base = 0x100_0000u64;
        let spine = || {
            let s = Spine::new(64 * TILE);
            s.dir.add(base, 2 * TILE, RegionKind::Watched).unwrap();
            s.dir.bind_mark(0, 2);
            (s, FakeOs::default(), Mutex::new(harvest::Ring::new(32 * TILE)), vec![0u8; 32 * TILE as usize])
        };
        let (s, mut os, ring, mut mem) = spine();
        let asked = AtomicU64::new(0);
        let pre_round_with = |s: &Spine, subs: &[&'static dyn DirtySubscriber], os: &mut FakeOs| pre_round_on(s, subs, &asked, 0, os);
        assert_eq!(pre_round_with(&s, &[], &mut os), PreDid::Nobody);
        let quiet = early(Vec::new(), false);
        assert_eq!(pre_round_with(&s, &[quiet], &mut os), PreDid::Nobody, "a subscriber with no ranges");
        let sub = early(vec![(base, base + 2 * TILE)], false);
        assert_eq!(pre_round_with(&s, &[sub], &mut os), PreDid::Empty);
        assert_eq!(sub.calls.load(Relaxed), 0, "nothing dirty: nobody is called");
        os.write(base + 3 * PAGE, &[9]);
        assert_eq!(pre_round_with(&s, &[quiet, sub], &mut os), PreDid::Work);
        let want = vec![TileParts { address: base, mask: 1 << 3 }];
        assert_eq!(*sub.got.lock().unwrap(), want);
        let plan = s.harvest(1, &mut os, &ring, &mut mem, || false);
        assert_eq!((plan.parts.clone(), plan.seen.clone(), plan.copies.len()), (want.clone(), want.clone(), 1), "the harvest still sends the page");
        assert!(nothing(&s.harvest(2, &mut os, &ring, &mut mem, || false)));
        // A subscriber that panics: the worker goes on, and the parts are not "seen".
        let (s, mut os, ring, mut mem) = spine();
        let bad = early(vec![(base, base + TILE)], true);
        os.write(base + 3 * PAGE, &[9]);
        assert_eq!(pre_round_with(&s, &[bad], &mut os), PreDid::Work);
        let plan = s.harvest(1, &mut os, &ring, &mut mem, || false);
        assert_eq!((plan.parts, plan.seen, plan.copies.len()), (want, Vec::new(), 1));
    }
}

/// Where the harvest worker is (diagnostics, [`watch`]): 0 idle, 1 waiting
/// for remaps to end, 2 the spine's harvest, 3 the sync list, 5 a pre-round,
/// 10 + i subscriber i; and since when (ms since the start of the process's clock).
static STAGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static STAGE_SINCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The plan the harvest worker is recording (stage 3): its copies and bytes
/// (for [`watch`]: a harvest that stands there shows its size).
static PLAN_COPIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PLAN_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Milliseconds the harvest in hand spent by stage ([`stage_class`]), for
/// the line of a harvest that took over a second.
static SPENT: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// A stage's class: 0 idle, 1 remap lock, 2 spine, 3 sync list, 4 readback
/// list, 5 subscribers.
fn stage_class(n: u64) -> usize {
    match n {
        0..=4 => n as usize,
        _ => 5,
    }
}

fn stage_name(n: u64) -> String {
    match n {
        0 => "0 (between harvests)".into(),
        1 => "1 (remap lock)".into(),
        2 => "2 (spine)".into(),
        3 => "3 (sync list)".into(),
        4 => "4 (readback list)".into(),
        5 => "5 (pre-round)".into(),
        9 => "9 (the subscribers beside step 4: their join)".into(),
        n => format!("{n} (subscriber {})", n.saturating_sub(10)),
    }
}

fn stage(n: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let now = crate::line::now_ns() / 1_000_000;
    let before = STAGE.load(Relaxed);
    SPENT[stage_class(before)].fetch_add(now.saturating_sub(STAGE_SINCE.load(Relaxed)), Relaxed);
    STAGE_SINCE.store(now, Relaxed);
    STAGE.store(n, Relaxed);
}

/// What the watch saw of a harvest asked and not done ([`stall_line`]).
struct StallView {
    ms: u64,
    asked: u64,
    done: u64,
    /// The harvests' lock was taken at this many looks in a row (the
    /// counters are then those of the last look that had it).
    counters_stale: u64,
    stage: u64,
    stage_ms: u64,
    wait: held::WorkerWait,
    /// The watched locks, the mapping lock, the landing thread: one part each.
    parts: Vec<String>,
    /// The other locks: taken right now or not.
    busy: Vec<(&'static str, bool)>,
}

impl StallView {
    /// The worker sits at its idle wait with a harvest asked: nothing will
    /// ever do it (a lost request or wake-up). Only between harvests (stage
    /// 0): a worker inside a pre-round (stage 5) is not idle, whatever its
    /// marker reads (the idle marker no longer covers a pre-round; this is
    /// the second guard against saying so).
    fn idle_bug(&self) -> bool {
        self.wait.what == held::At::Idle && self.stage == 0
    }
}

/// The line of a harvest asked and not done for over 2 s.
fn stall_line(v: &StallView) -> String {
    let mut l = format!(
        "memory: a harvest has been asked and not done for {} ms: asked {} done {}{} | worker: stage {} for {} ms, {}",
        v.ms,
        v.asked,
        v.done,
        if v.counters_stale != 0 { format!(" (as last read: the harvests' lock was taken at the last {} looks)", v.counters_stale) } else { String::new() },
        stage_name(v.stage),
        v.stage_ms,
        v.wait.shown(),
    );
    if v.idle_bug() {
        l.push_str(" | THE WORKER IS IDLE WITH A HARVEST ASKED: A BUG (a lost request or wake-up; nothing will do this harvest)");
    }
    for part in &v.parts {
        l.push_str(" | ");
        l.push_str(part);
    }
    let taken: Vec<&str> = v.busy.iter().filter(|b| b.1).map(|b| b.0).collect();
    l.push_str(" | other locks taken right now: ");
    l.push_str(&if taken.is_empty() { "none".to_string() } else { taken.join(" ") });
    l.push_str(&format!(" (of {})", v.busy.len()));
    l
}

/// The harvests' counters as the watch last read them (it only ever tries
/// the lock): asked, done, and how many looks in a row found the lock taken.
static SEEN: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Says when a harvest has been asked and not done for over 2 s (once, then
/// every 10 s while it lasts; counted once in `stuck_waits`), whatever the
/// worker is doing: the counters, the worker's stage and what it waits on,
/// who holds the card lock and the physical lock and how many wait for each,
/// the mapping lock, which other locks are taken right now, and what the
/// landing thread is doing. **It waits for no lock** (it tries them): the
/// thread it runs on must never be caught in the stall it is there to say.
fn stall_watch() {
    use std::sync::atomic::Ordering::Relaxed;
    static WATCH: Mutex<held::StallWatch> = Mutex::new(held::StallWatch::new());
    let Ok(mut watch) = WATCH.try_lock() else { return };
    let now = crate::line::now_ns() / 1_000_000;
    match HARVESTS.0.try_lock() {
        Ok(h) => {
            SEEN[0].store(h.asked, Relaxed);
            SEEN[1].store(h.done, Relaxed);
            SEEN[2].store(0, Relaxed);
        }
        Err(std::sync::TryLockError::Poisoned(e)) => {
            let h = e.into_inner();
            SEEN[0].store(h.asked, Relaxed);
            SEEN[1].store(h.done, Relaxed);
            SEEN[2].store(0, Relaxed);
        }
        Err(std::sync::TryLockError::WouldBlock) => {
            SEEN[2].fetch_add(1, Relaxed);
        }
    }
    let (asked, done, stale) = (SEEN[0].load(Relaxed), SEEN[1].load(Relaxed), SEEN[2].load(Relaxed));
    // (The lock taken at several looks in a row is a stall of its own: the
    // line asks under it.)
    let Some(stall) = watch.look(now, if stale >= 2 { asked.max(done + 1) } else { asked }, done) else { return };
    drop(watch);
    if stall.first {
        crate::budget::add(crate::budget::Counter::StuckWaits, 1);
    }
    let mut parts = Vec::new();
    let mut busy: Vec<(&'static str, bool)> = vec![("harvests", stale != 0), ("hand-over", narrow::busy())];
    if let Some(s) = SPINE.get() {
        parts.extend(s.locks_shown());
        busy.extend(s.busy_locks());
        busy.push(("regions", s.dir.cursor_now().is_none()));
    }
    parts.push(mapping_shown(now));
    #[cfg(windows)]
    {
        if let Some(c) = card::card() {
            busy.extend(c.busy_locks());
        }
        busy.push(("readback-list", readback::busy()));
        busy.push(("native-table(write)", crate::native::table_busy()));
    }
    parts.push(format!(
        "landing thread: {}; host values sent {} landed {}",
        crate::line::landing::doing_now(),
        crate::line::order::sent(),
        crate::line::landing::landed()
    ));
    // The harvest's helpers (2.8g): what each busy one does and waits on.
    parts.extend(spine().helpers.shown());
    let v = StallView {
        ms: stall.ms,
        asked,
        done,
        counters_stale: stale,
        stage: STAGE.load(Relaxed),
        stage_ms: now.saturating_sub(STAGE_SINCE.load(Relaxed)),
        wait: held::worker_wait(),
        parts,
        busy,
    };
    if v.idle_bug() {
        tracing::error!(target: "memory", "{}", stall_line(&v));
    } else {
        tracing::warn!(target: "memory", "{}", stall_line(&v));
    }
}

/// Reports a harvest asked and not done for over 2 s ([`stall_watch`]) and a
/// harvest stage that has lasted over 2 s (once a stage); called every
/// second with the line's watch. Waits for no lock.
pub(crate) fn watch() {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    stall_watch();
    static TOLD: AtomicU64 = AtomicU64::new(u64::MAX);
    let (n, since) = (STAGE.load(Relaxed), STAGE_SINCE.load(Relaxed));
    if n != 0 && (crate::line::now_ns() / 1_000_000).saturating_sub(since) > 2000 && TOLD.swap(since, Relaxed) != since {
        crate::budget::add(crate::budget::Counter::StuckWaits, 1);
        tracing::warn!(
            stage = n,
            plan_copies = PLAN_COPIES.load(Relaxed),
            plan_bytes = PLAN_BYTES.load(Relaxed),
            waiting = held::worker_wait().shown(),
            "memory: a harvest has stood at one stage for over 2 s (1 remap lock, 2 spine, 3 sync list, 4 readback list, 5 pre-round, 10+ subscriber; the plan is the last one that reached stage 3)"
        );
    }
    // The instruments' line (2.8b), on this thread once a second.
    // (Never makes the spine: a line with no spine shows no gauges.)
    // The gauges only try the locks they read under (a gauge whose lock is
    // taken right now shows its last value; the "both" set and the windows
    // are left off that line): at both stalls of 2.8b this thread's lines
    // stopped at its first look after the stall, parked on a lock here, and
    // nothing was said.
    // The "both" set's gauges and the windows walk every card tile: only
    // with `VICTORY_INSTR=1`.
    static LAST: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
    instr::line(
        || {
            SPINE.get().map_or_else(instr::Gauges::default, |s| {
                if let Some(c) = s.dir.cursor_now() {
                    LAST[0].store(c, Relaxed);
                }
                if let Some(t) = s.card_tiles_now() {
                    LAST[1].store(t as u64, Relaxed);
                }
                if let Some(p) = s.physical.try_lock(held::At::Gauges) {
                    LAST[2].store(p.sealed_lost, Relaxed);
                    LAST[3].store(p.sealed_skipped, Relaxed);
                }
                instr::Gauges {
                    cursor: LAST[0].load(Relaxed),
                    card_tiles: LAST[1].load(Relaxed) as usize,
                    sealed: harvest::SEALED.load(Relaxed),
                    sealed_lost: LAST[2].load(Relaxed),
                    sealed_dropped: LAST[3].load(Relaxed),
                    both: if instr::on() { s.both_now() } else { None },
                    ..instr::Gauges::default()
                }
            })
        },
        || SPINE.get().map_or_else(Vec::new, |s| s.card_windows()),
    );
}

/// What a harvest's readback step took, for [`abandon`] if it panics: the
/// ranges taken from the hand-over, and the entries made and not given back.
#[derive(Default)]
struct Taken {
    ranges: Vec<(u64, u64)>,
    entries: Vec<ReadbackIndex>,
}

/// A harvest that will never be sent (it panicked, or nobody took it): the
/// ranges it took go up whole, its readback entries go and their writes are
/// no longer in flight (`readbacks`: the entries it carries; `taken`: what a
/// panicked readback step had).
fn abandon(readbacks: &[(ReadbackIndex, HarvestEpoch)], taken: &Taken) {
    let s = spine();
    for &(a, len) in &taken.ranges {
        // resend: the readback step died with these ranges in hand (they are
        // in no entry and not carried: `narrow::read_back` empties the list
        // when it is over). What it did with them is not known.
        s.resend(a, len, Src::Abandon);
    }
    #[cfg(windows)]
    {
        for &(i, _) in readbacks {
            for (address, len) in readback::ranges(i) {
                // resend: this harvest's lists are never sent. Its own diff
                // may have moved "last sent" of these tiles for copies that
                // die with it, so what the mirror holds against "last sent"
                // is unknowable there, card results included: whole, from
                // title memory. (A carry would land the card's bytes against
                // a "last sent" the mirror never got.)
                s.resend(address, len, Src::Abandon);
            }
            readback_done(i);
        }
        for &i in &taken.entries {
            if !readbacks.iter().any(|&(r, _)| r == i) {
                readback::release(i);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = readbacks;
}

/// One harvest, numbered by the first epoch it serves, into `out`.
fn harvest_now(epoch: u64, out: &mut Harvest, taken: &mut Taken) {
    use std::sync::atomic::Ordering::Relaxed;
    let started = std::time::Instant::now();
    held::harvest_begins();
    spine().helpers.reset_longest();
    stage(0);
    for s in &SPENT {
        s.store(0, Relaxed);
    }
    harvest_staged(epoch, out, taken);
    stage(0);
    // A harvest that took over a second says where the time went (every
    // batch waits for it): by stage, and its longest single wait.
    let ms = started.elapsed().as_millis() as u64;
    if ms > 1000 {
        let spent: Vec<u64> = SPENT.iter().map(|s| s.load(Relaxed)).collect();
        tracing::warn!(
            target: "memory",
            "memory: harvest {epoch} took {ms} ms: remap lock {} spine {} sync list {} readback list {} subscribers {} | longest wait: {} | helpers' longest waits: {} | readback entries {}",
            spent[1],
            spent[2],
            spent[3],
            spent[4],
            spent[5],
            held::longest_wait(),
            spine().helpers.longest_waits(),
            out.readbacks.len(),
        );
    }
}

fn harvest_staged(epoch: u64, out: &mut Harvest, taken: &mut Taken) {
    let started = std::time::Instant::now();
    // The dirty parts of the tiles of `out.runs` (the subscribers').
    #[cfg(windows)]
    let parts: Vec<TileParts>;
    #[cfg(not(windows))]
    let parts: Vec<TileParts> = Vec::new();
    // Of them, those only a pre-round found (`harvest::Plan::seen`).
    #[cfg(windows)]
    let seen: Vec<TileParts>;
    #[cfg(not(windows))]
    let seen: Vec<TileParts> = Vec::new();
    #[cfg(not(windows))]
    let _ = (epoch, &taken);
    // The subscribers ran beside step 4 (2.8g): done.
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut subscribers_beside = false;
    #[cfg(windows)]
    {
        let s = spine();
        // No remap while title memory is read.
        stage(1);
        let mapping_started = std::time::Instant::now();
        let reading = {
            let _waiting = held::waiting(held::At::Mapping);
            title_memory_reading()
        };
        crate::budget::add_since(crate::budget::Counter::RvMappingNs, mapping_started);
        stage(2);
        let mut os = win::Win::new();
        if let Some(c) = card::card() {
            // The narrow readback, first: the card's results of the batches
            // sent since the last harvest (see `narrow`).
            stage(4);
            let readback_started = std::time::Instant::now();
            // With helpers (2.8g): the labels here, the list beside steps 1-2.
            let beside_ranges = if s.threads() >= 2 {
                let r = readback_ranges(true, epoch);
                // Until the job has them, they are the worker's: abandoned
                // (resent) if it panics before then.
                taken.ranges = r.clone().unwrap_or_default();
                r
            } else {
                readbacks(c, epoch, out, taken);
                None
            };
            crate::budget::add_since(crate::budget::Counter::HarvestReadbackNs, readback_started);
            crate::budget::add_since(crate::budget::Counter::RvRbRangesNs, readback_started);
            stage(2);
            let mut memory = c.ring_memory();
            let spine_started = std::time::Instant::now();
            // A tile forced at an address that shows a page sealed for
            // another tile (a bind there): that tile is fetched first, so
            // the read below sees the card's bytes (2.8d review).
            let fetch_started = std::time::Instant::now();
            for t in s.sealed_behind_forced() {
                fetch(t, FetchWhy::Track);
            }
            crate::budget::add_since(crate::budget::Counter::RvFetchSealedNs, fetch_started);
            let mut readback_job = beside_ranges.map(|r| {
                taken.ranges.clear();
                ReadbackJob::start(s, c, epoch, r)
            });
            // With helpers (2.8g): the subscribers, beside step 4.
            let mut beside_job: Option<BesideJob> = None;
            let harvest_epoch = out.epoch;
            let plan = s.harvest_beside(epoch, &mut os, &c.ring, &mut memory, || {
                // The ring is full: wait for landings (on this worker, never
                // the submit thread) if any are out, briefly; else the rest
                // goes up at the next harvest.
                let taken = harvests().taken;
                if started.elapsed().as_millis() >= 50 || !c.ring.lock().unwrap_or_else(|e| e.into_inner()).in_flight(taken) {
                    return false;
                }
                let _waiting = held::waiting(held::At::RingRoom);
                std::thread::sleep(std::time::Duration::from_millis(1));
                true
            }, || {
                if let Some(j) = readback_job.take() {
                    let joined = std::time::Instant::now();
                    j.join(out, taken);
                    crate::budget::add_since(crate::budget::Counter::RvRbJoinNs, joined);
                    // Its resends forced tiles after the look above: one
                    // that shows a page sealed for another tile is fetched
                    // first here too (2.8d review).
                    for t in s.sealed_behind_forced() {
                        fetch(t, FetchWhy::Track);
                    }
                }
            }, |b| beside_job = Some(BesideJob::start(s, harvest_epoch, b)));
            PLAN_COPIES.store(plan.copies.len() as u64, std::sync::atomic::Ordering::Relaxed);
            PLAN_BYTES.store(plan.bytes, std::sync::atomic::Ordering::Relaxed);
            stage(3);
            if plan.copies.len() > instr::BIG_PLAN {
                // Said before the recording starts (a stall there shows its
                // size; `watch` has it too), at most once a second: these
                // come up to ~30 a frame at the loads they describe, and the
                // line is on the worker every batch waits for (`big_plans`
                // on the instruments' line counts every one).
                static T: card::Rare = card::Rare::new();
                if let Some(n) = T.now() {
                    tracing::warn!(
                        target: "memory",
                        "memory: big plan epoch {epoch} copies {} scatter_records {} bytes {} tiles {} diffed {} | {} | big plans since the last line {n}",
                        plan.copies.len(),
                        plan.records(),
                        plan.bytes,
                        plan.tiles,
                        plan.diffed,
                        plan.counts.shown()
                    );
                }
            }
            // (Counted only for a list that goes: a plan put back comes
            // again at the next harvest and is counted there.)
            let sent = |out: &mut Harvest| {
                crate::budget::add(crate::budget::Counter::PageCopyBytes, plan.bytes);
                crate::budget::add(crate::budget::Counter::SyncCopies, plan.copies.len() as u64);
                crate::budget::add(crate::budget::Counter::ScatterRecords, plan.records());
                crate::budget::add(crate::budget::Counter::ScatterWindows, plan.scatter.len() as u64);
                // (Merge mode: `page_copy_mb` holds the merged parts too.)
                crate::budget::add(crate::budget::Counter::MergeBytes, plan.merges.iter().map(|m| m.len).sum());
                crate::budget::add(crate::budget::Counter::MergeTiles, plan.merged);
                crate::budget::add(crate::budget::Counter::AckRecords, plan.acks.map_or(0, |a| u64::from(a.count)));
                crate::budget::add(crate::budget::Counter::MergeNoSlotVisits, plan.noslot);
                out.work.bytes += plan.bytes;
            };
            // Recording the sync list: `harvest_record_ms` (2.8f).
            let record_started = std::time::Instant::now();
            let recorded = c.record_sync(epoch, &plan.copies, &plan.scatter, &plan.refs, &plan.merge_lists, plan.acks);
            crate::budget::add_since(crate::budget::Counter::HarvestRecordNs, record_started);
            match recorded {
                Ok(Some(list)) => {
                    out.work.host.push(list);
                    sent(out);
                }
                Ok(None) => {}
                Err(e) => {
                    // "Last sent" is put back as it was and the tiles forced:
                    // exactly these bytes come again at the next harvest.
                    tracing::error!(error = e, "harvest: sync list not recorded; its tiles go up at the next harvest");
                    s.put_back(&plan);
                }
            }
            crate::budget::add_since(crate::budget::Counter::HarvestNs, spine_started);
            // The subscribers' card work goes after the sync list, as when
            // they ran here; the worker waits for them only now.
            if let Some(job) = beside_job.take() {
                // Title memory is not read from here on: remaps need not wait
                // for the subscribers (when they ran here, the lock was let
                // go before them too).
                drop(reading);
                subscribers_beside = true;
                stage(9);
                let joined = std::time::Instant::now();
                job.join(&mut out.work);
                crate::budget::add_since(crate::budget::Counter::RvBesideJoinNs, joined);
            } else {
                drop(reading);
            }
            let stats_started = std::time::Instant::now();
            stats(&plan);
            crate::budget::add_since(crate::budget::Counter::RvStatsNs, stats_started);
            out.runs = plan.runs;
            parts = plan.parts;
            seen = plan.seen;
        } else {
            let _reading = reading;
            // No card side yet: nothing is bound, so nothing goes up; the
            // dirty state is still taken (guards, resets).
            let _ = narrow::take_handed_at(epoch);
            let ring = Mutex::new(harvest::Ring::new(0));
            let plan = s.harvest(epoch, &mut os, &ring, &mut Vec::new(), || false);
            out.runs = plan.runs;
            parts = plan.parts;
            seen = plan.seen;
        }
    }
    crate::budget::add(crate::budget::Counter::Harvests, 1);
    if !subscribers_beside {
        let subscribers: Vec<&'static dyn DirtySubscriber> = SUBSCRIBERS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for (i, sub) in subscribers.into_iter().enumerate() {
            stage(10 + i as u64);
            sub.dirty_seen(out.epoch, &out.runs, &parts, &seen, &mut out.work);
        }
    }
    let _ = (started, &parts, &seen);
}

/// The subscribers of one harvest on helper slot 0, beside step 4 (2.8g):
/// started once the harvest's dirty runs and parts are final
/// (`Spine::harvest_beside`), joined by the worker once its sync list is
/// recorded, before the harvest is done. Their card work goes after the
/// sync list, in subscriber order (texture uploads, then the descriptor
/// sync, which adds none), as when they ran on the worker.
///
/// They run while the worker holds the mapping lock's and the freeing
/// lock's read sides: neither subscriber takes those (a subscriber that
/// did would wait behind a remap or free that waits for the worker). Every
/// other lock they take (the card and physical locks, the forced set, a
/// fetch's, binds) is one title threads take beside a harvest too.
struct BesideJob {
    ticket: Option<helpers::Ticket>,
    /// No helper could take it: run at the join, on the worker, where the
    /// subscribers ran before 2.8g.
    pending: Option<Box<dyn FnOnce() + Send>>,
    shared: std::sync::Arc<BesideShared>,
}

/// What the subscribers' job hands back ([`BesideJob`]).
#[derive(Default)]
struct BesideShared {
    work: Mutex<Option<SendWork>>,
    /// The job runs on a helper (else on the worker: the descriptor sync's
    /// gate counts as before).
    on_helper: std::sync::atomic::AtomicBool,
    /// When the last subscriber (the descriptor sync) started.
    last_started: Mutex<Option<std::time::Instant>>,
}

/// Card work of subscribers whose harvest panicked after they recorded it
/// (`BesideJob`'s drop): the worker sends it with the empty harvest.
static ORPHANED: Mutex<Vec<SendWork>> = Mutex::new(Vec::new());

/// A harvest's card work moved between threads (its host lists are
/// free-threaded D3D12 objects).
struct SendWork(CardWork);
// SAFETY: D3D12 command lists may be used from any thread; this one is used
// by one thread at a time (the helper, then the worker after the join).
unsafe impl Send for SendWork {}

impl BesideJob {
    fn start(s: &'static Spine, epoch: HarvestEpoch, b: harvest::Beside) -> BesideJob {
        const STEPS: [&str; 4] = ["subscriber 0 (texture uploads)", "subscriber 1 (descriptor sync)", "subscriber 2", "subscriber 3"];
        let subscribers: Vec<&'static dyn DirtySubscriber> = SUBSCRIBERS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let shared = std::sync::Arc::new(BesideShared::default());
        let mine = shared.clone();
        let pool = s.helpers;
        let job: Box<dyn FnOnce() + Send> = Box::new(move || {
            let started = std::time::Instant::now();
            let on_helper = mine.on_helper.load(std::sync::atomic::Ordering::Acquire);
            // On a helper, what the batch pays for the descriptor sync is the
            // worker's wait at the join (`heap_gate_ms`), not its wall here.
            let _beside = on_helper.then(crate::descriptor::Beside::now);
            let mut w = CardWork::default();
            let n = subscribers.len();
            for (i, sub) in subscribers.into_iter().enumerate() {
                if on_helper {
                    pool.doing(0, STEPS[i.min(STEPS.len() - 1)]);
                } else {
                    stage(10 + i as u64);
                }
                if i + 1 == n {
                    *mine.last_started.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
                }
                sub.dirty_seen(epoch, &b.runs, &b.parts, &b.seen, &mut w);
            }
            if on_helper {
                crate::budget::add_since(crate::budget::Counter::HarvestBesideNs, started);
            }
            *mine.work.lock().unwrap_or_else(|e| e.into_inner()) = Some(SendWork(w));
        });
        shared.on_helper.store(true, std::sync::atomic::Ordering::Release);
        match s.helpers.post(0, "subscribers", job) {
            Ok(t) => BesideJob { ticket: Some(t), pending: None, shared },
            Err(job) => {
                // No helper: they run at the join, on the worker.
                shared.on_helper.store(false, std::sync::atomic::Ordering::Release);
                BesideJob { ticket: None, pending: Some(job), shared }
            }
        }
    }

    /// Waits for the subscribers and appends their card work; their panic
    /// is raised again here (the harvest is then lost, as when they ran on
    /// the worker). What the batch paid for the descriptor sync
    /// (`heap_gate_ms`): the part of the wait after the sync began (the
    /// texture subscriber's overhang is not the sync's).
    fn join(mut self, into: &mut CardWork) {
        if let Some(job) = self.pending.take() {
            job();
        }
        if let Some(t) = self.ticket.take() {
            let waited = std::time::Instant::now();
            let r = t.join();
            let end = std::time::Instant::now();
            crate::budget::add(crate::budget::Counter::HarvestJoinNs, (end - waited).as_nanos() as u64);
            let from = match *self.shared.last_started.lock().unwrap_or_else(|e| e.into_inner()) {
                Some(at) if at > waited => at,
                _ => waited,
            };
            crate::descriptor::gate_waited(end.saturating_duration_since(from).as_nanos() as u64);
            if let Err(p) = r {
                std::panic::resume_unwind(p);
            }
        }
        if let Some(SendWork(w)) = self.shared.work.lock().unwrap_or_else(|e| e.into_inner()).take() {
            #[cfg(windows)]
            into.host.extend(w.host);
            into.lists.extend(w.lists);
            into.bytes += w.bytes;
        }
    }
}

impl Drop for BesideJob {
    /// Dropped unjoined (the harvest panicked): waits for the helper, and
    /// keeps what the subscribers recorded for the worker's empty harvest
    /// (`ORPHANED`): the texture subscriber marks its textures uploaded as
    /// it records, so its lists must go.
    fn drop(&mut self) {
        if let Some(t) = self.ticket.take() {
            let _ = t.join();
        }
        if let Some(w) = self.shared.work.lock().unwrap_or_else(|e| e.into_inner()).take() {
            ORPHANED.lock().unwrap_or_else(|e| e.into_inner()).push(w);
        }
    }
}

/// The readback list of harvest `epoch` (the first card work it carries),
/// for the ranges the batches sent since the last harvest wrote (unioned,
/// with what earlier harvests carried): one written entry a range, copied
/// mirror → staging whole; or, with the card-side compare on, one entry for
/// the compare set of the parts on tiles with a ready slot of the reference
/// (compared on the card, only the changed blocks copied to staging) and
/// whole entries for the rest ([`narrow::read_back`]). A range that finds
/// no staging room, no entry, or whose list is not recorded is carried to
/// the next harvest: nothing is forced for it.
#[cfg(windows)]
fn readbacks(c: &card::Card, epoch: u64, out: &mut Harvest, taken: &mut Taken) {
    let Some(ranges) = readback_ranges(false, epoch) else { return };
    let mut got = Vec::new();
    let list = readback_record(c, epoch, &ranges, &mut got, taken);
    out.readbacks.extend(got);
    if let Some(list) = list {
        instr::add(instr::N::RbLists, 1);
        out.work.host.insert(0, list);
    }
}

/// The readback step's first part, on the worker: the ranges handed over
/// since the last harvest, and the labels (seals: they must come before
/// step 1's write-watch resets). None: nothing to read back.
/// `beside`: the list will be recorded on a helper ([`ReadbackJob`]); the
/// hand-over knows a step is under way until it ends (`narrow::step_done`).
#[cfg(windows)]
fn readback_ranges(beside: bool, epoch: u64) -> Option<Vec<(u64, u64)>> {
    let handed = if beside { narrow::take_handed_beside(epoch) } else { narrow::take_handed_at(epoch) };
    let ranges = narrow::union(&handed);
    // (2.8j census) The union's bytes, and those the last one had too.
    instr::readback_union(&ranges, false);
    if ranges.is_empty() {
        instr::readback_union(&[], true);
        if beside {
            narrow::step_done();
        }
        return None;
    }
    instr::add(instr::N::RbRanges, ranges.len() as u64);
    let s = spine();
    // (Instruments, the "both" set: what the ranges cover. Counts only; a
    // walk of every range under two locks, so behind the switch.)
    if instr::on() {
        instr::readback(&s.readback_counts(&ranges));
    }
    // Labels (2.8d): parts on sealed (card-only) tiles are not read back or
    // compared; new card tiles are sealed where they can be.
    let ranges = if labels_on() {
        let fixed: Vec<(u64, u64)> = readback::fixed().iter().map(|r| (r.address, r.len)).collect();
        let listed = move |t: u64| fixed.iter().any(|&(a, l)| a < t + TILE && t < a + l);
        let label_started = std::time::Instant::now();
        let ranges = s.label(&ranges, &mut win::Win::new(), &listed);
        crate::budget::add_since(crate::budget::Counter::HarvestLabelNs, label_started);
        ranges
    } else {
        ranges
    };
    // (2.8j census) What is read back or compared, and its repeat.
    instr::readback_union(&ranges, true);
    if ranges.is_empty() {
        if beside {
            narrow::step_done();
        }
        return None;
    }
    Some(ranges)
}

/// The readback step's second part: the readback list of `ranges` (the
/// labels' leftovers), its entries added to `out`; the list, if recorded.
/// On the worker, or beside steps 1-2 on a helper ([`ReadbackJob`], 2.8g).
#[cfg(windows)]
fn readback_record(
    c: &card::Card,
    epoch: u64,
    ranges: &[(u64, u64)],
    out: &mut Vec<(ReadbackIndex, HarvestEpoch)>,
    taken: &mut Taken,
) -> Option<windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList> {
    let s = spine();
    // (Merge mode's audit: its tiles are picked before the step splits its ranges.)
    let mut audit = s.audit_pick(epoch, harvest::AUDIT_TILES);
    // (The scope check's picks ride the same list: mirror tiles only.)
    audit.extend(s.check_take());
    let mut stage = CardStage { card: c, list: None, audit };
    let before = out.len();
    let narrow::Step { carried, lost } = narrow::read_back(s, epoch, ranges, &mut stage, out, taken);
    if !carried.is_empty() {
        static T: card::Rare = card::Rare::new();
        if let Some(n) = T.now() {
            tracing::warn!(
                target: "memory",
                ranges = carried.len(),
                bytes = carried.iter().map(|r| r.1).sum::<u64>(),
                staging_free = c.readback.lock().unwrap_or_else(|e| e.into_inner()).free_bytes(),
                times = n,
                "harvest: written ranges found no readback room now; carried to the next harvest (nothing forced)"
            );
        }
    }
    // Every byte the card wrote is read now, carried, or given up and
    // counted: the pieces of the three, joined where they touch, must cover
    // each range.
    let mut pieces: Vec<(u64, u64)> =
        out[before..].iter().flat_map(|&(i, _)| readback::ranges(i)).collect();
    pieces.extend(carried.iter().chain(&lost).copied());
    pieces.sort_unstable();
    let mut joined: Vec<(u64, u64)> = Vec::with_capacity(pieces.len());
    for (a, len) in pieces {
        match joined.last_mut() {
            Some(last) if last.0 + last.1 >= a => last.1 = last.1.max(a + len - last.0),
            _ => joined.push((a, len)),
        }
    }
    let must: Vec<(u64, u64)> = ranges.iter().copied().filter(|&(a, l)| must_read_back(a, l)).collect();
    // (`joined` is sorted and joined where pieces touch: the binary-search form of the check.)
    crate::list::translate::checks::report(crate::list::translate::checks::covered_joined(&must, &joined));
    // Back into the hand-over before this harvest's own diff runs: their
    // tiles stay in flight (`narrow::pending_tiles`).
    narrow::carry(carried);
    debug_assert!(stage.list.is_none() || out.len() > before);
    stage.list
}

/// The readback list recorded on a helper beside steps 1-2 (2.8g, two or
/// more harvest threads): posted once the labels are done (they seal, and
/// stay on the worker before step 1), joined before step 3, so that
/// whatever it forces (a range given up is resent) and puts back in the
/// hand-over (carried ranges, in flight for step 4) is there for this
/// harvest's steps 3-4, as when it ran first on the worker. Its list goes
/// first in the harvest's card work. It shares nothing with steps 1-2 but
/// locks: the card lock (the compare's split) and the in-flight set.
///
/// Dropped unjoined (the harvest unwinds), it waits for the helper and
/// abandons what the helper took (`abandon`), as the worker does with its own.
#[cfg(windows)]
struct ReadbackJob {
    ticket: Option<helpers::Ticket>,
    done: std::sync::Arc<Mutex<Option<ReadbackDone>>>,
}

#[cfg(windows)]
struct ReadbackDone {
    readbacks: Vec<(ReadbackIndex, HarvestEpoch)>,
    taken: Taken,
    list: Option<SendList>,
    panic: Option<Box<dyn std::any::Any + Send>>,
}

/// A recorded host list moved between threads.
#[cfg(windows)]
struct SendList(windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList);
// SAFETY: D3D12 command lists may be used from any thread; one thread at a time here.
#[cfg(windows)]
unsafe impl Send for SendList {}

#[cfg(windows)]
impl ReadbackJob {
    fn start(s: &'static Spine, c: &'static card::Card, epoch: u64, ranges: Vec<(u64, u64)>) -> ReadbackJob {
        let done = std::sync::Arc::new(Mutex::new(None));
        let mine = done.clone();
        let job: Box<dyn FnOnce() + Send> = Box::new(move || {
            let started = std::time::Instant::now();
            let (mut readbacks, mut taken) = (Vec::new(), Taken::default());
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| readback_record(c, epoch, &ranges, &mut readbacks, &mut taken)));
            narrow::step_done();
            crate::budget::add_since(crate::budget::Counter::HarvestReadbackNs, started);
            let (list, panic) = match r {
                Ok(l) => (l.map(SendList), None),
                Err(p) => (None, Some(p)),
            };
            *mine.lock().unwrap_or_else(|e| e.into_inner()) = Some(ReadbackDone { readbacks, taken, list, panic });
        });
        match s.helpers.post(helpers::READBACK_SLOT, "readback list", job) {
            Ok(t) => ReadbackJob { ticket: Some(t), done },
            Err(job) => {
                job();
                ReadbackJob { ticket: None, done }
            }
        }
    }

    fn wait(&mut self) -> Option<ReadbackDone> {
        if let Some(t) = self.ticket.take() {
            let waited = std::time::Instant::now();
            // (The job catches the step's panic: it comes back in `done`.)
            let r = t.join();
            crate::budget::add_since(crate::budget::Counter::HarvestJoinNs, waited);
            if let Err(p) = r {
                // Outside the step (its counters or hand-back): nothing came
                // back; said, and raised again.
                narrow::step_done();
                tracing::error!("harvest: the readback list's helper job panicked outside its step");
                std::panic::resume_unwind(p);
            }
        }
        self.done.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Waits for the list and takes its entries into the harvest (the list
    /// first in its card work). If the step panicked, what it took is
    /// abandoned here (its ranges resent: they are forced before this
    /// harvest's step 3, so they go up whole now) and the harvest goes on:
    /// steps 1-2 have taken their finds already, and a panic raised now
    /// would lose them.
    fn join(mut self, out: &mut Harvest, taken: &mut Taken) {
        let Some(d) = self.wait() else { return };
        if d.panic.is_some() {
            tracing::error!(epoch = out.epoch.0, "harvest: the readback step panicked on its helper; its ranges are resent whole");
            abandon(&d.readbacks, &d.taken);
            return;
        }
        out.readbacks.extend(d.readbacks);
        taken.ranges.extend(d.taken.ranges);
        taken.entries.extend(d.taken.entries);
        if let Some(SendList(list)) = d.list {
            instr::add(instr::N::RbLists, 1);
            out.work.host.insert(0, list);
        }
    }
}

#[cfg(windows)]
impl Drop for ReadbackJob {
    fn drop(&mut self) {
        if let Some(d) = self.wait() {
            abandon(&d.readbacks, &d.taken);
        }
    }
}

/// The card side of the readback step ([`narrow::Stage`]).
#[cfg(windows)]
struct CardStage<'a> {
    card: &'a card::Card,
    /// The readback list, once recorded.
    list: Option<windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList>,
    /// Merge mode's audit: the tiles this harvest's list copies back whole (`harvest::merge::Audit`).
    audit: Vec<harvest::AuditPick>,
}

#[cfg(windows)]
impl narrow::Stage for CardStage<'_> {
    fn piece(&self) -> u64 {
        self.card.readback_piece()
    }

    fn known(&self, at: u64, len: u64) -> bool {
        must_read_back(at, len)
    }

    fn entry(&mut self, at: u64, len: u64) -> Option<ReadbackIndex> {
        readback::written(at, len)
    }

    fn release(&mut self, index: ReadbackIndex) {
        readback::release(index);
    }

    fn record(&mut self, epoch: u64, entries: &[ReadbackIndex]) -> Result<Vec<narrow::Copied>, String> {
        let (list, got) = self.card.record_readbacks(epoch, entries, &self.audit)?;
        self.list = list;
        Ok(got)
    }

    fn compares(&self) -> bool {
        self.card.compares()
    }

    fn set_entry(&mut self, set: compare::Set) -> Option<ReadbackIndex> {
        readback::written_set(set)
    }
}

/// Card results over `[at, at + len)` will not be read back: the tiles go
/// up whole from title memory at the next harvest (`Spine::resend`). Only
/// for results that are gone or unknowable: a readback that merely finds no
/// room is carried ([`narrow::read_back`]), never resent.
pub fn resend(at: u64, len: u64) {
    spine().resend(at, len, Src::Resend);
}

/// [`resend`], counted for `why` (instruments).
pub(crate) fn resend_from(why: Src, at: u64, len: u64) {
    spine().resend(at, len, why);
}

/// A translation that writes `[at, at + len)` on the card came (`true`) or
/// went (`false`): while one lives, the tiles' sync copies stay exact byte
/// runs ([`narrow`]).
pub fn writes_alive(at: u64, len: u64, add: bool) {
    spine().in_flight(at, len, add);
}

/// A readback entry of a harvest landed (the landing, after
/// `readback::land`): its tiles' write is no longer in flight, and the entry
/// goes.
pub fn readback_done(index: ReadbackIndex) {
    #[cfg(windows)]
    {
        for (address, len) in readback::ranges(index) {
            spine().in_flight(address, len, false);
        }
        readback::release(index);
    }
    #[cfg(not(windows))]
    let _ = index;
}

/// The compare's reference: slots taken, slots it has, and whole sends of
/// card tiles that found it full (each such tile is read back whole). None
/// with the compare off. (The house proof fails on tiles not compared and
/// says why.)
/// Bytes of compared harvests' ranges read back whole since start because
/// their tiles had no ready slot of the compare's reference (the proofs:
/// with the compare on, a tile handed over must not take that road).
pub fn compare_noref_bytes() -> u64 {
    instr::total(instr::N::RbNorefBytes)
}

/// Whether card tiles are labelled and sealed (2.8d): on by default since
/// 2026-12-03 (the reference configuration, `docs/BASELINE.md`);
/// `VICTORY_SEAL=0` turns it off.
pub fn labels_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = !std::env::var("VICTORY_SEAL").is_ok_and(|v| v.trim() == "0");
        if on {
            tracing::info!(target: "memory", "memory: sealing on (VICTORY_SEAL=0 turns it off): card tiles the title does not touch are sealed (no readback, no compare; the first touch fetches)");
        }
        on
    })
}

/// Merge mode's audit (`VICTORY_MERGE_AUDIT`) of the card tile at `address`: its audits that found
/// nothing off, and those that found bytes off (the proofs ask).
pub fn audit_of(address: u64) -> Option<(u32, u32)> {
    spine().audit_of(address)
}

/// Sealed card tiles now.
pub fn sealed_tiles() -> u64 {
    harvest::SEALED.load(std::sync::atomic::Ordering::Relaxed)
}


pub fn compare_state() -> Option<(u32, u32, u64)> {
    let s = spine();
    s.compare_slots().map(|(used, slots)| (used, slots, s.compare_no_room()))
}

/// The spine's own line (target `memory`), every 300th harvest.
#[cfg(windows)]
fn stats(plan: &harvest::Plan) {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static N: AtomicU64 = AtomicU64::new(0);
    static SUM: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
    SUM[0].fetch_add(plan.tiles, Relaxed);
    SUM[1].fetch_add(plan.diffed, Relaxed);
    SUM[2].fetch_add(plan.copies.len() as u64, Relaxed);
    SUM[3].fetch_add(plan.whole_unwatched, Relaxed);
    SUM[4].fetch_add(plan.whole_views, Relaxed);
    SUM[5].fetch_add(plan.whole_forced, Relaxed);
    SUM[6].fetch_add(plan.all_parts, Relaxed);
    // (2.8b: card tiles diffed by how they came, sent whole for want of
    // "last sent", and tiles put back for want of ring room.)
    static MORE: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
    MORE[0].fetch_add(plan.counts.diffed[0], Relaxed);
    MORE[1].fetch_add(plan.counts.diffed[1], Relaxed);
    MORE[2].fetch_add(plan.counts.diffed[2], Relaxed);
    MORE[3].fetch_add(plan.counts.card_first, Relaxed);
    MORE[4].fetch_add(plan.counts.ring_full, Relaxed);
    if N.fetch_add(1, Relaxed) % 300 == 299 {
        let s = spine();
        let (orphaned, refused) = s.dir.losses();
        // The physical lock is let go before the card lock is asked for
        // (`card_tiles`): a landing holds the card lock while its store into
        // title memory may fault on a guarded page, and the fault handler
        // takes the physical lock. Holding one and asking the other here
        // deadlocked the harvest worker against the landing (runs
        // s28b-r6-on1 / -on2: the line stood at a harvest never done).
        let (guards, faults, many) = {
            let p = s.physical();
            (p.guards, p.faults, p.many)
        };
        let card_tiles = s.card_tiles();
        // (The compare's card memory beside the mirror's, and how full its
        // reference is: slots taken of all, and whole sends that found none.)
        let (ref_used, ref_slots) = s.compare_slots().unwrap_or((0, 0));
        tracing::info!(
            target: "memory",
            "memory: harvests 300 tiles {} diffed {} copies {} | whole: unwatched {} views {} forced {} all_parts {} | card tiles {} | bound_mb {:.1} | orphaned_mb {:.1} refused {} | guards {} faults {} many {} | readback_mb {:.1} readback_stored_mb {:.1} | card diffed: forced {} views {} watched {} first {} ring_full {} | cursor_mb {:.1} | compare: card_mb {:.1} ref_slots {}/{} ref_no_room {}",
            SUM[0].swap(0, Relaxed),
            SUM[1].swap(0, Relaxed),
            SUM[2].swap(0, Relaxed),
            SUM[3].swap(0, Relaxed),
            SUM[4].swap(0, Relaxed),
            SUM[5].swap(0, Relaxed),
            SUM[6].swap(0, Relaxed),
            card_tiles,
            card::card().map_or(0, |c| c.bound_bytes()) as f64 / 1e6,
            orphaned as f64 / 1e6,
            refused,
            guards,
            faults,
            many,
            readback::BYTES.load(Relaxed) as f64 / 1e6,
            readback::STORED.load(Relaxed) as f64 / 1e6,
            MORE[0].swap(0, Relaxed),
            MORE[1].swap(0, Relaxed),
            MORE[2].swap(0, Relaxed),
            MORE[3].swap(0, Relaxed),
            MORE[4].swap(0, Relaxed),
            s.dir.cursor() as f64 / 1e6,
            card::card().map_or(0, |c| c.compare_card_bytes()) as f64 / 1e6,
            ref_used,
            ref_slots,
            s.compare_no_room(),
        );
    }
}

/// Batches up to harvest `epoch` have landed (the line, after their host
/// fence): the ring's space and the sync lists come back. Call it before the
/// batch's readback landings: a harvest waiting for ring room holds the
/// spine's card-tile lock that the landings take.
pub fn landed(epoch: HarvestEpoch) {
    // C10: the readback entries of the harvests up to `epoch` have landed
    // (they come before `Harvested` in a batch's landing).
    narrow::results_landed(epoch.0);
    spine().landed(epoch.0);
    #[cfg(windows)]
    if let Some(c) = card::card() {
        c.landed(epoch.0);
    }
    let subscribers: Vec<&'static dyn DirtySubscriber> = SUBSCRIBERS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for sub in subscribers {
        sub.landed(epoch);
    }
}

// ---- What others ask ----

/// The readback list's fixed entries (shader-result buffers named at their
/// creation, [`readback::buffer`]). Copy entries come and go per copy.
pub fn readback_list() -> Vec<Readback> {
    #[cfg(windows)]
    {
        readback::fixed()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// A log line at most once a second: `now` gives the times it was asked
/// since the last line it let through (that one included). For lines on a
/// path that can repeat at every harvest (about 30 a frame) for as long as a
/// condition lasts.
pub(crate) struct Rare {
    last_ms: std::sync::atomic::AtomicU64,
    asked: std::sync::atomic::AtomicU64,
}

impl Rare {
    pub(crate) const fn new() -> Rare {
        Rare { last_ms: std::sync::atomic::AtomicU64::new(0), asked: std::sync::atomic::AtomicU64::new(0) }
    }

    pub(crate) fn now(&self) -> Option<u64> {
        use std::sync::atomic::Ordering::Relaxed;
        let n = self.asked.fetch_add(1, Relaxed) + 1;
        let t = crate::line::now_ns() / 1_000_000 + 1000;
        let last = self.last_ms.load(Relaxed);
        if t >= last + 1000 && self.last_ms.compare_exchange(last, t, Relaxed, Relaxed).is_ok() {
            self.asked.store(0, Relaxed);
            return Some(n);
        }
        None
    }
}

/// Whether `[at, at + len)` lies inside a buffer of `size` bytes (the
/// always-on guards: a copy or a view that would pass its buffer is left
/// out and counted, never sent).
pub(crate) fn inside(at: u64, len: u64, size: u64) -> bool {
    at.checked_add(len).is_some_and(|end| end <= size)
}

/// The mirror's size in bytes (the reserved buffer's).
pub fn mirror_capacity() -> u64 {
    spine().dir.capacity()
}

#[cfg(test)]
mod guard_tests {
    use super::inside;

    #[test]
    fn a_range_is_inside_only_if_it_ends_within_the_buffer() {
        assert!(inside(0, 16, 16) && inside(8, 8, 16) && inside(16, 0, 16));
        assert!(!inside(8, 9, 16) && !inside(17, 0, 16));
        assert!(!inside(u64::MAX - 3, 8, u64::MAX), "an end that wraps is outside");
    }
}

/// The mirror range of `[address, address + len)`: one region, every tile
/// bound. None means not mirrored, never "split it". No lock.
pub fn locate(address: u64, len: u64) -> Option<MirrorRange> {
    spine().dir.locate(address, len).map(|(offset, len)| MirrorRange { buffer: MirrorBuffer(0), offset, len })
}

/// As [`locate`], with the range cut at the end of the region that holds
/// `address` (the console is lax: views reach past their memory). None if
/// the region's part of it is not wholly bound.
pub fn locate_clipped(address: u64, len: u64) -> Option<MirrorRange> {
    let s = spine();
    let (_, r) = s.dir.lookup(address)?;
    let len = len.min(r.end() - address);
    locate(address, len)
}

/// Bytes from `address` to the end of the directory region that holds it
/// (2.8: root views have no size; they reach at most this far). None if no
/// region holds it. No lock.
pub fn region_rest(address: u64) -> Option<u64> {
    let s = spine();
    let (_, r) = s.dir.lookup(address)?;
    Some(r.end() - address)
}

/// Moves whenever title memory that [`locate`] refused may now be located:
/// after a bind is marked, after a freed region is taken back with its bound
/// tiles, and when the card side is made (`directory::Directory::locatable`).
/// The descriptor sync retries its unmirrored slots only when it moved.
pub(crate) fn locatable_epoch() -> u64 {
    spine().dir.locatable()
}

/// [`region_kind_name`] of private memory with write watching (what a
/// pre-round can look at).
pub(crate) const WATCHED_REGION: &str = "private write-watched";

/// What the region holding `address` is, in words (the descriptor line: how
/// the dirtiness of a descriptor heap's memory is found).
pub(crate) fn region_kind_name(address: u64) -> &'static str {
    match spine().dir.lookup(address).map(|(_, r)| r.kind) {
        Some(RegionKind::Watched) => WATCHED_REGION,
        Some(RegionKind::Pool) => "view memory",
        None => "no region",
    }
}

/// Binds card memory under slots `[from, to)` of the compare's reference
/// (C2: `compare::Slots::grow`, on the harvest thread that handed a slot
/// out, before its sync list is sent): the bound mark reached. With no card
/// side or no compare pass (native tests, the harness's spine alone) the
/// slots need none, and `to` is given.
pub(crate) fn bind_reference(from: u32, to: u32) -> u32 {
    #[cfg(windows)]
    {
        card::card().map_or(to, |c| c.bind_reference(from, to))
    }
    #[cfg(not(windows))]
    {
        let _ = from;
        to
    }
}

/// Title memory by address (M3) for the harness's proof: the directory's
/// entry of a page at mirror byte `mirror` ([`address::entry`]), the window
/// one heap slot views, the run's length for a mirror of `capacity` bytes,
/// and the run's views.
pub mod by_address {
    pub const WINDOW: u64 = super::address::WINDOW;
    pub fn entry(mirror: u64, window: u64, windows: u32, closed: bool) -> Option<[u32; 2]> {
        super::address::entry_in(mirror, window, windows, closed)
    }
    pub fn run(capacity: u64, window: u64) -> u32 {
        super::address::run_in(capacity, window)
    }
    #[cfg(windows)]
    pub use super::address::host::write_views;
}

/// Binds the mirror tiles of `[address, address + len)` (once, never
/// rebound) so that it can be [`locate`]d after the next harvest brings its
/// contents up. False if it is not title memory the directory knows, there
/// is no card side yet, or the room is used up. Resources and views call it
/// when they are made (2.5, 2.6); shortcut: every one is bound, in the order
/// asked, up to the room (the residency policy is 2.11's).
pub fn make_resident(address: u64, len: u64) -> bool {
    make_resident_as(address, len, asks::Asker::Other)
}

/// [`make_resident`], the asker named (`asks`: counters only).
pub(crate) fn make_resident_as(address: u64, len: u64, who: asks::Asker) -> bool {
    #[cfg(windows)]
    {
        card::card().is_some_and(|c| c.bind_as(address, len, who))
    }
    #[cfg(not(windows))]
    {
        let _ = (address, len, who);
        false
    }
}

/// Binds the mirror tiles of `[address, address + len)` soon, on the bind
/// worker, batched with every other range asked for meanwhile into one
/// tile-mapping call per card heap ([`card::Card::bind_many`]). Resources
/// ask at creation (2.5): binding where they are made, never per draw, and
/// not on the title's thread. A caller that needs the range located now
/// (translation) calls [`make_resident`], which binds at once.
pub fn bind_soon(address: u64, len: u64) {
    #[cfg(windows)]
    {
        if card::card().is_none() || len == 0 {
            return;
        }
        static WORK: (Mutex<(Vec<(u64, u64, asks::Asker)>, bool)>, Condvar) = (Mutex::new((Vec::new(), false)), Condvar::new());
        let mut w = WORK.0.lock().unwrap_or_else(|e| e.into_inner());
        w.0.push((address, len, asks::Asker::Buffer));
        if !w.1 {
            w.1 = true;
            let spawned = std::thread::Builder::new().name("victory-bind".into()).spawn(|| {
                loop {
                    {
                        let mut w = WORK.0.lock().unwrap_or_else(|e| e.into_inner());
                        while w.0.is_empty() {
                            w = WORK.1.wait(w).unwrap_or_else(|e| e.into_inner());
                        }
                    }
                    // A short pause gathers the ranges of a burst of creations
                    // into one call.
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    let batch = std::mem::take(&mut WORK.0.lock().unwrap_or_else(|e| e.into_inner()).0);
                    if let Some(c) = card::card() {
                        // A range refused (not title memory, or no room) must
                        // not keep the rest from being bound.
                        let mut rest = &batch[..];
                        while !rest.is_empty() {
                            let n = c.bind_many(rest);
                            rest = &rest[(n + 1).min(rest.len())..];
                        }
                    }
                }
            });
            if spawned.is_err() {
                w.1 = false;
                tracing::warn!("mirror: bind worker not started");
            }
        }
        WORK.1.notify_one();
    }
    #[cfg(not(windows))]
    let _ = (address, len);
}

/// Tracks the title memory of `[address, address + len)` (a texture's): the
/// harvest hands its dirty runs to the subscribers without mirroring it
/// (`harvest::Spine::track`). `None` if no part of it is title memory the
/// directory knows; else the token [`untrack`] takes back.
pub fn track(address: u64, len: u64) -> Option<Tracked> {
    // Subscribers read title memory of tracked tiles: none may be sealed.
    fetch_range(address, len, FetchWhy::Track);
    let t = spine().track(address, len).map(Tracked);
    // And after: a seal between the first fetch and the tracked bit.
    fetch_range(address, len, FetchWhy::Track);
    t
}

/// What one [`track`] counted (its mirror tiles).
#[derive(Debug)]
pub struct Tracked(Vec<u64>);

impl Tracked {
    /// How many tiles it counted.
    pub fn tiles(&self) -> usize {
        self.0.len()
    }
}

/// Undoes one [`track`].
pub fn untrack(t: Tracked) {
    spine().untrack(&t.0);
}

/// Mirror tiles tracked now (any number of asks each).
pub fn tracked_tiles() -> usize {
    spine().tracked_tiles()
}

/// Whether the tile of title address `address` is tracked ([`track`]).
pub(crate) fn is_tracked(address: u64) -> bool {
    let s = spine();
    s.dir.mirror_of(address / TILE * TILE).is_some_and(|m| s.dir.is_tracked(m / TILE))
}

/// Forces the tiles of `[address, address + len)` dirty at the next harvest
/// (a subscriber that could not take what a harvest handed it: it comes
/// again).
pub fn force(address: u64, len: u64) {
    force_clipped(address as usize, len as usize, Src::Force);
}

/// [`force`], counted for `why` (instruments).
pub(crate) fn force_from(why: Src, address: u64, len: u64) {
    force_clipped(address as usize, len as usize, why);
}

/// The card writes `[address, address + len)` in a list being translated
/// (a UAV, a copy destination, a storing root view): from the next harvest
/// on, only the bytes the title changes go up there. Its results must be read
/// back ([`must_read_back`], [`readback::written`]) or "last sent" goes
/// stale. List translation tells it (`list::translate`): root UAVs, unordered
/// buffer views in tables, copy destinations (`Card::record_copy`).
pub fn card_writes(address: u64, len: u64) {
    // (A quiet chunk holds no card tile: one declared card-written wakes it first, `harvest::quiet`.)
    #[cfg(windows)]
    spine().quiet_wake(address, len, &mut protect());
    spine().card_writes(address, len);
}

/// Quiet chunks over `[at, at + len)` leave the set with no protection change (`harvest::quiet`): the mapping
/// there changed (a view's protection is the guards').
fn quiet_drop(at: usize, len: usize) {
    let s = spine();
    s.quiet.wake(at as u64, len as u64, |_, _| true);
    s.quiet.forget(at as u64, len as u64);
}

/// Whether the card writes any tile of `[address, address + len)` (a list
/// told [`card_writes`] so). Rectangle vertices expanded on the CPU must not
/// come from there (the title memory may not hold the card's bytes yet).
pub fn card_written(address: u64, len: u64) -> bool {
    spine().card_written(address, len)
}

/// Whether card results written to `[address, address + len)` must be read
/// back into title memory after the batch (2.8 asks it for each range a
/// list writes, with [`card_writes`], and records a [`readback::written`]
/// entry for it).
///
/// True for every range of title memory the spine knows (private memory and
/// page pools alike; PM decision after digest section 17). Without the
/// card's results in title memory, "last sent" cannot follow the card, and a
/// title store of the value a tile held before the card changed it (a
/// counter reset, a memset) would not reach the mirror. For view memory it
/// is also the old core's rule (2.4's view trap could not say what the
/// title's CPU reads there). Cost (I, digest section 10): ~19 MB a frame of
/// card results at the house, ~12 of it in views, read back; the landing
/// stores only what changed.
pub fn must_read_back(address: u64, len: u64) -> bool {
    let s = spine();
    let end = address.saturating_add(len);
    !s.dir.live_in(address, end).is_empty()
}

/// What upload memory is handed out in: [`allocate_upload`] takes whole ones.
pub const UPLOAD_CHUNK: u64 = upload::CHUNK as u64;

/// `AllocateUploadX` memory: `bytes` at `align`, outside title reservations
/// and inside [4 GiB, 2^37) (translated shaders address 40 bits), mirrored.
/// Whole chunks ([`UPLOAD_CHUNK`]), the caller's until it gives them back
/// with [`free_upload`] (2.8c: never reused before; no wrap).
pub fn allocate_upload(bytes: u64, align: u64) -> Option<u64> {
    #[cfg(windows)]
    {
        upload::allocate(bytes, align)
    }
    #[cfg(not(windows))]
    {
        let _ = (bytes, align);
        None
    }
}

/// Gives back memory from [`allocate_upload`].
pub fn free_upload(address: u64, bytes: u64) {
    #[cfg(windows)]
    upload::free(address, bytes);
    let _ = (address, bytes);
}

/// Reads title memory (what is not there reads as zeros).
#[cfg(windows)]
pub(crate) fn read_title(at: u64, dst: &mut [u8]) {
    let _ = spine();
    // Our reads of title memory see the card's bytes of a sealed tile.
    fetch_range(at, dst.len() as u64, FetchWhy::Ours);
    safe::read(at as usize, dst);
}

/// Title bytes as the CPU sees them, with no fetch of sealed tiles (the
/// chain probe reads while the card is stuck). False if some were not there.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn read_title_plain(at: u64, dst: &mut [u8]) -> bool {
    // (A sealed tile is not read: our read would be refused and counted as
    // a bug, `sealed_ours`.)
    if spine().sealed_bits_in(at, dst.len() as u64) != 0 {
        return false;
    }
    safe::read(at as usize, dst)
}

/// Stores into title memory where it is there (a CPU store: write watching
/// and the guards see it; a guarded view page is opened by the handler);
/// what cannot be stored is dropped, counted in the log.
#[cfg(windows)]
pub(crate) fn write_title(at: u64, bytes: &[u8]) {
    let _ = spine();
    if !safe::store(at as usize, bytes) {
        tracing::debug!(len = bytes.len(), "readback: title memory not there (or not writable), store dropped");
    }
}

/// [`write_title`] for the runs `(offset, length)` of the block `bytes` at `at` (2.8l: one guarded call).
#[cfg(windows)]
fn write_title_runs(at: u64, bytes: &[u8], runs: &[harvest::Run]) {
    let _ = spine();
    if !safe::store_runs(at as usize, bytes, runs) {
        tracing::debug!(runs = runs.len(), "readback: title memory not there (or not writable), a store dropped");
    }
}

// ---- The notifications (the OS layer) ----

/// Title memory's mapping lock: remaps take it to write, readers that must
/// not see a remap half done take it to read.
static MAPPING: RwLock<()> = RwLock::new(());

/// The mapping lock's writers, for the watch: the thread that holds it to
/// write (0: none), since when (ms), and how many wait to.
static MAPPING_BY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static MAPPING_SINCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static MAPPING_WANTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The mapping lock in words (no lock taken; `now` in ms).
fn mapping_shown(now: u64) -> String {
    use std::sync::atomic::Ordering::Relaxed;
    let wanted = MAPPING_WANTED.load(Relaxed);
    match MAPPING_BY.load(Relaxed) {
        0 => format!("the mapping lock: not held to write, {wanted} remaps waiting"),
        by => format!(
            "the mapping lock: held to write by thread {by:#x} for {} ms, {wanted} remaps waiting",
            now.saturating_sub(MAPPING_SINCE.load(Relaxed))
        ),
    }
}

/// Held while the OS layer changes title mappings ([`title_memory_remapping`]).
pub struct Remapping(#[allow(dead_code)] RwLockWriteGuard<'static, ()>);

impl Drop for Remapping {
    fn drop(&mut self) {
        MAPPING_BY.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}
/// Held while reading title memory that must not be remapped meanwhile
/// ([`title_memory_reading`]).
pub struct Reading(#[allow(dead_code)] RwLockReadGuard<'static, ()>);
/// Held while the kernel writes title memory for the title (file reads):
/// its view pages stay open and dirty until it drops.
pub struct KernelWrite(usize, usize);

impl Drop for KernelWrite {
    fn drop(&mut self) {
        let s = spine();
        s.physical().kernel_end(self.0, self.1);
        force_clipped(self.0, self.1, Src::KernelWrite);
    }
}

/// Forces the tiles of `[at, at + len)` that lie in live regions (a length
/// may be the title's, saturated: `fread`'s size times count).
fn force_clipped(at: usize, len: usize, why: Src) {
    let s = spine();
    let (a, b) = (at as u64, (at as u64).saturating_add(len as u64));
    for r in s.dir.live_in(a, b) {
        let (x, y) = (a.max(r.start), b.min(r.end()));
        s.force(x, y - x, why);
    }
}

#[cfg(windows)]
fn protect() -> win::WinProtect {
    win::WinProtect
}

/// The OS layer is about to change title mappings: until the guard drops.
pub fn title_memory_remapping() -> Remapping {
    use std::sync::atomic::Ordering::Relaxed;
    MAPPING_WANTED.fetch_add(1, Relaxed);
    let held = MAPPING.write().unwrap_or_else(|e| e.into_inner());
    MAPPING_WANTED.fetch_sub(1, Relaxed);
    MAPPING_SINCE.store(crate::line::now_ns() / 1_000_000, Relaxed);
    MAPPING_BY.store(u64::from(held::thread()), Relaxed);
    Remapping(held)
}

/// Holds remaps off while the caller reads title memory.
pub fn title_memory_reading() -> Reading {
    Reading(MAPPING.read().unwrap_or_else(|e| e.into_inner()))
}

/// The title allocated graphics memory: a mirror region (bound when
/// resources and views there ask).
pub fn title_memory_allocated(at: usize, len: usize) {
    quiet_drop(at, len);
    asks::title(asks::Title::Allocs, 1);
    asks::title(asks::Title::AllocBytes, len as u64);
    match spine().dir.add(at as u64, len as u64, RegionKind::Watched) {
        // Taken back with its tiles bound (or committed anew): what the title
        // holds now goes up.
        Ok(_) => force_clipped(at, len, Src::Allocated),
        Err(e) => {
            asks::title(asks::Title::AllocRefused, 1);
            tracing::debug!(?e, len, "mirror: allocation not mirrored")
        }
    }
}

/// Bumped whenever a region leaves the directory (a title address may then
/// come back at another mirror place): caches of mirror places compare it.
pub static REGIONS_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The title freed graphics memory (`len` 0: the whole allocation at `at`).
pub fn title_memory_freed(at: usize, len: usize) {
    REGIONS_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    let s = spine();
    let _free = s.freeing.write().unwrap_or_else(|e| e.into_inner());
    let len = if len != 0 {
        len as u64
    } else {
        match s.dir.lookup(at as u64) {
            Some((_, r)) if r.start == at as u64 => r.len,
            _ => return,
        }
    };
    asks::title(asks::Title::Frees, 1);
    asks::title(asks::Title::FreedBytes, len);
    // Quiet chunks over it are opened before it goes (`harvest::quiet`; a call on memory gone fails harmlessly).
    #[cfg(windows)]
    s.quiet_wake(at as u64, len, &mut protect());
    s.quiet.forget(at as u64, len);
    // (C5: a water read back over this memory no longer lands.)
    #[cfg(windows)]
    crate::texback::replaced(at as u64, len);
    // Sealed tiles the free does not take whole, or that show a view's page
    // (which outlives the address), keep their bytes: fetched first.
    if harvest::SEALED.load(std::sync::atomic::Ordering::Relaxed) != 0 {
        let end = at as u64 + len;
        for t in s.sealed_in(at as u64, len) {
            if t < at as u64 || t + TILE > end || s.physical().page_at(t as usize).is_some() {
                fetch_range(t, TILE, FetchWhy::Unmap);
            }
        }
    }
    // forget_sent: the memory is gone; whatever comes at these addresses next
    // is other memory, and "last sent" of the old one says nothing about it.
    s.forget_sent(at as u64, len, Src::Freed);
    if !s.dir.remove(at as u64, len).is_empty() {
        // And after the region left: a mirror place looked up between the
        // bump above and the removal was stamped with the epoch of the
        // bump, and must not be taken for one of after the removal.
        REGIONS_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// The title is about to free memory (nothing may read it from now on).
pub fn title_memory_freeing(at: usize, len: usize) {
    title_memory_freed(at, len);
}

/// Title memory now shows other pages (a view follows): its tiles take
/// them whole at the next harvest.
pub fn title_memory_remapped(at: usize, len: usize) {
    quiet_drop(at, len);
    asks::title(asks::Title::Remaps, 1);
    asks::title(asks::Title::RemapBytes, len as u64);
    // (C5: a water read back over this memory no longer lands.)
    #[cfg(windows)]
    crate::texback::replaced(at as u64, len as u64);
    let s = spine();
    // forget_sent + force: the addresses show other physical pages now. The
    // mirror tile holds the old pages' bytes (card results included), which
    // are not this memory's: whole, from what the title shows there now.
    s.forget_sent(at as u64, len as u64, Src::Remapped);
    force_clipped(at, len, Src::Remapped);
}

/// Title memory is about to be unmapped: it shows nothing from now on.
pub fn title_memory_unmapping(at: usize, len: usize) {
    quiet_drop(at, len);
    asks::title(asks::Title::Unmaps, 1);
    asks::title(asks::Title::UnmapBytes, len as u64);
    // A sealed tile's bytes live only in the mirror: fetched while its
    // address still shows the page (the page may be shown again elsewhere).
    fetch_range(at as u64, len as u64, FetchWhy::Unmap);
    let s = spine();
    // forget_sent: the addresses show nothing from now on; a later view there
    // is other memory ("last sent" taken again when it goes up whole).
    s.forget_sent(at as u64, len as u64, Src::Unmapping);
    {
        let mut p = s.physical();
        p.unmapping(at, len);
        // (Opened under the same lock: no fault finds it half done.)
        #[cfg(windows)]
        p.open_lost(&mut protect());
    }
}

/// A view is about to be split (the unmapping and the new views follow).
pub fn title_memory_splitting(at: usize, len: usize) {
    let _ = (at, len);
}

/// A section (physical memory the title maps at several addresses) was
/// made. Its pages are known by their views ([`title_memory_view`]).
pub fn title_memory_section(section: usize, bytes: u64, committed: bool) {
    let _ = (section, bytes, committed);
}

/// A section is gone.
pub fn title_memory_section_gone(section: usize) {
    spine().physical().section_gone(section);
}

/// A view of a section was mapped at `at`: the pool around it is a mirror
/// region (made at its first view), and the pages' aliases are noted.
pub fn title_memory_view(at: usize, len: usize, section: usize, offset: u64) {
    asks::title(asks::Title::Views, 1);
    asks::title(asks::Title::ViewBytes, len as u64);
    let s = spine();
    // A sealed page shown at a second address: fetched first (at its own
    // address), so the new one shows its bytes.
    if harvest::SEALED.load(std::sync::atomic::Ordering::Relaxed) != 0 {
        let olds: Vec<usize> = {
            let p = s.physical();
            (0..len.div_ceil(TILE as usize))
                .filter_map(|k| p.page_at_section(section, offset + (k as u64) * TILE))
                .collect()
        };
        for a in olds {
            fetch_range(a as u64, TILE, FetchWhy::Unmap);
        }
    }
    #[cfg(windows)]
    {
        win::install();
        if s.dir.lookup(at as u64).is_none() {
            let (start, end) = win::pool_extent(at).unwrap_or((at, at + len));
            if let Err(e) = s.dir.add(start as u64, (end - start) as u64, RegionKind::Pool) {
                tracing::debug!(?e, len, "mirror: pool not mirrored");
            }
        }
    }
    let mut p = s.physical();
    p.view(at, len, section, offset);
    #[cfg(windows)]
    p.open_lost(&mut protect());
}

/// Title memory was written by a path write watching and the guards do not
/// see (`pages`: a DMA into physical pages).
pub fn title_memory_written(at: usize, len: usize, pages: bool) {
    let _ = pages;
    // (A DMA that did not fault: its chunks back in step 1, `harvest::quiet`; the range is forced below too.)
    #[cfg(windows)]
    spine().quiet_wake(at as u64, len as u64, &mut protect());
    // Written already (a DMA that does not fault): a sealed tile is
    // fetched with the written bytes kept (offsets in its page, whichever
    // address the DMA went through), which then go up as a title store
    // (2.8d reviews: neither the DMA's bytes nor the card's are lost).
    #[cfg(windows)]
    {
        let s = spine();
        let (a0, a1) = (at as u64, at as u64 + len as u64);
        // Checked before any lock is taken (2.8i): such a thread fetches
        // nothing; its sealed tiles' DMA bytes are lost (counted by the
        // sealed bits, no lock).
        // (Nothing sealed: nothing to fetch, as before 2.8i.)
        let none = harvest::SEALED.load(std::sync::atomic::Ordering::Relaxed) == 0;
        let held = !none && s.held_by_this_thread();
        if held {
            let n = s.sealed_bits_in(a0, a1 - a0);
            if n != 0 {
                instr::add(instr::N::SealedDmaLost, n);
            }
        }
        let mut b = a0 / TILE * TILE;
        while b < a1 && !held && !none {
            let keep = ((a0.max(b) - b) as usize, (a1.min(b + TILE) - b) as usize);
            for t in s.sealed_in(b, TILE) {
                if !fetch_keeping(t, FetchWhy::Kernel, Some(keep)) {
                    // The tile stays sealed: the next fetch stores the card's
                    // bytes over the DMA's (counted).
                    instr::add(instr::N::SealedDmaLost, 1);
                }
            }
            b += TILE;
        }
    }
    #[cfg(windows)]
    spine().physical().written(at, len, &mut protect());
    force_clipped(at, len, Src::Written);
}

/// The kernel is about to write title memory for the title: until the guard
/// drops, its view pages are open (the kernel does not fault into us).
pub fn kernel_writing(at: usize, len: usize) -> KernelWrite {
    // (Quiet chunks opened first: the kernel does not fault into us, `harvest::quiet`.)
    #[cfg(windows)]
    spine().quiet_wake(at as u64, len as u64, &mut protect());
    fetch_range(at as u64, len as u64, FetchWhy::Kernel);
    #[cfg(windows)]
    spine().physical().kernel_begin(at, len, &mut protect());
    KernelWrite(at, len)
}

/// The kernel will write title memory (no guard): its view pages are opened.
pub fn writing(at: usize, len: usize) {
    #[cfg(windows)]
    spine().quiet_wake(at as u64, len as u64, &mut protect());
    fetch_range(at as u64, len as u64, FetchWhy::Kernel);
    #[cfg(windows)]
    spine().physical().written(at, len, &mut protect());
    force_clipped(at, len, Src::Writing);
}
