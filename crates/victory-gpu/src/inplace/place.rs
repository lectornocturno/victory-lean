//! What is opened in place, and how it is kept right (see the top of
//! `inplace`): slabs and runs of view memory by section offset, mirrors of
//! asks that are not one run, private memory at its address; the log of
//! changes that tells an opening made while its memory changed; the counts.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8};

use super::backing::{self, Piece};
use super::limits::{self, ASK_MOST, FAILED_MS, RUN_REACH, SLAB_IDLE_MS};
use super::*;

/// The longest run, for the tables that look runs up by start.
pub(crate) const RUN_MOST: u64 = (2 * RUN_REACH + 2 * K64) as u64;

/// The kinds of memory opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// View memory in one run of a section, in a slab ([`place_run`]).
    Run = 0,
    /// View memory of an ask that is not one run, through its own mirror.
    Ask = 1,
    /// Private memory under a window, at the title's address.
    Private = 2,
}

const CLASSES: [&str; 3] = ["view memory by section offset", "view memory through own mirrors", "private memory"];

/// Per class: regions in place now, their bytes, regions the card wrote.
static NOW: [[AtomicU64; 3]; 3] = [const { [const { AtomicU64::new(0) }; 3] }; 3];

/// Why an ask took the copy, since the start, in the order of [`REASONS`].
#[derive(Clone, Copy)]
pub(super) enum Why {
    NotReady,
    Unverified,
    Substituted,
    NotView,
    Holes,
    PrivateNotReadWrite,
    NoFile,
    MirrorRefused,
    HostRefused,
    OverMost,
    Changed,
    FailedLately,
}

const REASONS: [&str; 12] = [
    "start-up check not passed (yet)",
    "the section not yet shown to read right (its slabs so far held only zeros)",
    "the section's slab was not the title's memory when read back: the section is copied",
    "not view memory",
    "a part of it shows nothing",
    "private memory not committed read-write throughout",
    "a section's file unknown",
    "mirror refused",
    "the host refused the open",
    "over the pin budget (VICTORY_INPLACE_MB)",
    "the memory changed while it was opened",
    "failed a moment ago",
];

static TURNED_DOWN: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
/// Regions let go because their memory changed.
static LET_GO: AtomicU64 = AtomicU64::new(0);

pub(super) fn turned_down<T>(why: Why) -> Option<T> {
    TURNED_DOWN[why as usize].fetch_add(1, Ordering::Relaxed);
    None
}

/// The caller dropped what it was given: its memory changed meanwhile.
pub(crate) fn changed_meanwhile() {
    TURNED_DOWN[Why::Changed as usize].fetch_add(1, Ordering::Relaxed);
}

/// What keeps a heap and the memory under it.
enum Keep {
    /// A heap of the region's own, and the mirror it is opened on (after
    /// the heap: field order).
    Own { _heap: ID3D12Heap, _mirror: Option<backing::Mirror> },
    /// A slab, shared.
    Slab { _slab: Arc<Slab> },
}

/// What keeps title memory in place, counted while it lives.
pub(crate) struct Held {
    /// Bytes from the buffer's first byte to the title memory's first.
    pub(crate) bias: u64,
    class: Class,
    at: u64,
    bytes: u64,
    id: u64,
    written: Arc<AtomicBool>,
    _keep: Keep,
}

impl Held {
    fn new(keep: Keep, class: Class, at: u64, bytes: u64, bias: u64) -> Held {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        RANGES.write().unwrap_or_else(|e| e.into_inner()).insert((at, id), at + bytes);
        LONGEST.fetch_max(bytes, Ordering::Relaxed);
        let now = &NOW[class as usize];
        now[0].fetch_add(1, Ordering::Relaxed);
        now[1].fetch_add(bytes, Ordering::Relaxed);
        Held { bias, class, at, bytes, id, written: Default::default(), _keep: keep }
    }

    /// Whether the card wrote it (for the check).
    pub(super) fn written_flag(&self) -> Arc<AtomicBool> {
        self.written.clone()
    }

    /// The card writes this region (declared by a list): counted once.
    pub(crate) fn written(&self) {
        if !self.written.swap(true, Ordering::Relaxed) {
            NOW[self.class as usize][2].fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        RANGES.write().unwrap_or_else(|e| e.into_inner()).remove(&(self.at, self.id));
        let now = &NOW[self.class as usize];
        now[0].fetch_sub(1, Ordering::Relaxed);
        now[1].fetch_sub(self.bytes, Ordering::Relaxed);
        if self.written.load(Ordering::Relaxed) {
            now[2].fetch_sub(1, Ordering::Relaxed);
        }
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// The title memory in place now, by (start, id): end; and the longest
/// region ever placed (the reach of a look-up by start).
static RANGES: std::sync::RwLock<BTreeMap<(u64, u64), u64>> = std::sync::RwLock::new(BTreeMap::new());
static LONGEST: AtomicU64 = AtomicU64::new(0);

/// Whether anything in place touches `[at, at + len)` (a quick look before
/// the tables are taken: the title frees small blocks very often).
fn in_place_over(at: u64, len: u64) -> bool {
    let r = RANGES.read().unwrap_or_else(|e| e.into_inner());
    let end = at.saturating_add(len);
    let reach = LONGEST.load(Ordering::Relaxed);
    r.range((at.saturating_sub(reach), 0)..(end, 0)).any(|(_, &e)| e > at)
}

/// A buffer placed over title memory, and what keeps it.
pub(crate) struct Placed {
    pub(crate) buffer: ID3D12Resource,
    pub(crate) held: Held,
    /// The host GPU address of the title memory's first byte.
    pub(crate) gpu: u64,
}

fn placed(buffer: ID3D12Resource, held: Held) -> Placed {
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() } + held.bias;
    Placed { buffer, held, gpu }
}

// The log of changes: for each 64 KiB block of title memory that was
// remapped, unmapped or freed, the number of the last change and when.
// An opening takes the number before it looks at the memory and is kept
// only if no block of its range changed since ("insert, then check": the
// caller inserts it first, so a change after the check finds it in the
// table). A change is noted when the tables already say what the memory
// shows now: a remap twice, before (what it showed is gone) and after (the
// new view is in the table).

struct Changes {
    next: u64,
    blocks: BTreeMap<u64, (u64, u64)>,
    /// The highest number of a change no longer kept: an opening older
    /// than it is taken as changed.
    forgotten: u64,
}

static CHANGES: std::sync::Mutex<Changes> = std::sync::Mutex::new(Changes { next: 1, blocks: BTreeMap::new(), forgotten: 0 });

/// The number the next change will have.
pub(crate) fn changes() -> u64 {
    CHANGES.lock().unwrap_or_else(|e| e.into_inner()).next
}

/// Notes a change of title memory `[at, at + len)` (only while anything is
/// opened in place).
pub(super) fn note_change(at: usize, len: usize) {
    if !on() || len == 0 {
        return;
    }
    let now = crate::host::now_ms();
    let mut c = CHANGES.lock().unwrap_or_else(|e| e.into_inner());
    let n = c.next;
    c.next += 1;
    let (first, last) = ((at / K64) as u64, (at.saturating_add(len - 1) / K64) as u64);
    for block in first..=last {
        c.blocks.insert(block, (n, now));
    }
    // What is older than any opening still under way goes.
    if c.blocks.len() > 1 << 18 {
        let mut forgotten = c.forgotten;
        c.blocks.retain(|_, e| {
            let keep = now < e.1 + 10_000;
            if !keep {
                forgotten = forgotten.max(e.0);
            }
            keep
        });
        c.forgotten = forgotten;
    }
}

/// Whether title memory `[at, at + len)` changed since [`changes`] said
/// `since`.
pub(crate) fn changed_since(since: u64, at: u64, len: u64) -> bool {
    let c = CHANGES.lock().unwrap_or_else(|e| e.into_inner());
    if since <= c.forgotten {
        return true;
    }
    let (first, last) = (at / K64 as u64, (at + len.max(1) - 1) / K64 as u64);
    c.blocks.range(first..=last).any(|(_, e)| e.0 >= since)
}

/// Whether title memory `[at, at + len)` changed in the last second (the
/// check counts regions placed again right after a remap apart).
fn recently_changed(at: u64, len: u64) -> bool {
    let now = crate::host::now_ms();
    let c = CHANGES.lock().unwrap_or_else(|e| e.into_inner());
    let (first, last) = (at / K64 as u64, (at + len.max(1) - 1) / K64 as u64);
    c.blocks.range(first..=last).any(|(_, e)| now < e.1 + 1000)
}

/// Title memory `[at, at + len)` is about to show something else, or the
/// title is about to decommit, free or protect it: the change is noted and
/// what is in place there is let go (the tables forget it; its heap goes
/// when the last list and slot that hold it do).
pub fn title_memory_freeing(at: usize, len: usize) {
    if !on() {
        return;
    }
    note_change(at, len);
    if !in_place_over(at as u64, len as u64) {
        return;
    }
    let gone = crate::shadow::in_place_let_go(at as u64, len as u64);
    LET_GO.fetch_add(gone, Ordering::Relaxed);
}

// Failures, remembered for a moment: an ask refused is not tried again at
// every ask (each try is a mirror and an open) until its memory changes or
// [`FAILED_MS`] passed.

static FAILED: std::sync::Mutex<Option<std::collections::HashMap<(u64, u64), (u64, u64)>>> = std::sync::Mutex::new(None);

fn failed_lately(at: u64, len: u64) -> bool {
    let until = {
        let f = FAILED.lock().unwrap_or_else(|e| e.into_inner());
        f.as_ref().and_then(|f| f.get(&(at, len)).copied())
    };
    until.is_some_and(|(since, until)| crate::host::now_ms() < until && !changed_since(since, at, len))
}

fn failed(at: u64, len: u64, since: u64) {
    let now = crate::host::now_ms();
    let mut f = FAILED.lock().unwrap_or_else(|e| e.into_inner());
    let f = f.get_or_insert_with(Default::default);
    if f.len() > 1 << 16 {
        f.retain(|_, e| now < e.1);
    }
    f.insert((at, len), (since, now + FAILED_MS));
}

// Private memory under windows, at the title's address.

/// Whether every page of `[at, at + len)` is private memory, committed and
/// read-write (nothing more, no guard), all in one allocation unless the
/// host takes ranges across allocations ([`startup::Facts::across`]). Asks
/// the host once per region of pages that share a state.
pub(crate) fn private_ready(at: usize, len: usize, across: bool) -> bool {
    let end = at.saturating_add(len);
    let (mut q, mut first) = (at, None);
    while q < end {
        let Some(info) = backing::backing().query(q) else { return false };
        if info.State != mem::MEM_COMMIT || info.Type != mem::MEM_PRIVATE || info.Protect != mem::PAGE_READWRITE || info.RegionSize == 0 {
            return false;
        }
        let base = info.AllocationBase as usize;
        if !across && *first.get_or_insert(base) != base {
            return false;
        }
        q = (info.BaseAddress as usize).saturating_add(info.RegionSize);
    }
    true
}

/// Opens private memory `[at, at + len)` (64 KiB lines) at its own address.
/// While the write watching's asking of those pages is held (an asking may
/// make watched pages read-only again on this host), the range is checked
/// ([`private_ready`]) and each 4 KiB page written once by an atomic add of
/// zero (it changes no byte, also beside the title's own writes), so that
/// the driver finds each page writable: it locks only writable pages, and
/// in place of others the host may hand out other memory without a word.
/// `Err(None)` if the range is not ready (nothing asked of the host).
pub(super) fn open_private(device: &ID3D12Device, at: usize, len: usize, across: bool) -> Result<ID3D12Heap, Option<windows::core::Error>> {
    let _asking = crate::watch::hold_pages(at, at + len);
    if !private_ready(at, len, across) {
        return Err(None);
    }
    for page in (at..at + len).step_by(4096) {
        // SAFETY: committed read-write memory (checked above). A free of
        // the title's between the check and here would fault as any title
        // write to freed memory; the change log drops the opening then.
        unsafe { std::sync::atomic::AtomicU8::from_ptr(page as *mut u8).fetch_add(0, Ordering::Relaxed) };
    }
    open(device, From::Part(at, len)).map_err(Some)
}

/// Opens the 64 KiB pages that hold private title memory `[start, start +
/// len)` at its address and places one buffer over all of them. `Err` with
/// nothing if the memory is not ready (nothing was asked of the host), with
/// the host's error if it refused.
pub(crate) fn place_part(device: &ID3D12Device, start: u64, len: u64) -> Result<Placed, Option<windows::core::Error>> {
    let at = start & !(K64 as u64 - 1);
    let bytes = (start + len.max(1)).next_multiple_of(K64 as u64) - at;
    let across = startup::facts().is_some_and(|f| f.across);
    let heap = open_private(device, at as usize, bytes as usize, across)?;
    let buffer = place(device, &heap, 0, bytes).map_err(Some)?;
    Ok(placed(buffer, Held::new(Keep::Own { _heap: heap, _mirror: None }, Class::Private, at, bytes, start - at)))
}

/// Whether [`place_for`] could say yes for a window (a cheap look, so that
/// the caller drops its lock only when it is worth it).
pub(crate) fn wanted(window: bool) -> bool {
    window && kinds().1
}

/// A window of private title memory `[start, start + len)` in place, if
/// private memory is on and every region of it is ready; `None` leaves the
/// caller to make a copy. View memory under windows is never opened here:
/// its asks are runs or own mirrors ([`place_run`], [`place_ask`]) before
/// any window is looked for. The caller holds none of the shadow tables'
/// locks, and keeps the region only if its memory did not change meanwhile
/// ([`changed_since`] with a number from [`changes`] taken before).
pub(crate) fn place_for(start: u64, len: u64, window: bool) -> Option<Placed> {
    if !wanted(window) {
        return None;
    }
    let since = changes();
    let facts = startup::facts().filter(|f| f.private);
    if facts.is_none() {
        return turned_down(Why::NotReady);
    }
    let at = (start as usize) & !(K64 - 1);
    let bytes = ((start + len.max(1)) as usize).next_multiple_of(K64) - at;
    if is_view(at as u64, (at + bytes) as u64) {
        return turned_down(Why::NotView);
    }
    if failed_lately(at as u64, bytes as u64) {
        return turned_down(Why::FailedLately);
    }
    if pinned() + bytes as u64 > limits::most() {
        return turned_down(Why::OverMost);
    }
    let host = crate::host::host()?;
    match place_part(&host.device, start, len) {
        Ok(placed) => {
            check::queue(&placed, at, vec![0, bytes - K64], false, since, false);
            Some(placed)
        }
        Err(e) => {
            failed(at as u64, bytes as u64, since);
            match e {
                None => turned_down(Why::PrivateNotReadWrite),
                Some(e) => {
                    if TURNED_DOWN[Why::HostRefused as usize].load(Ordering::Relaxed) < 8 {
                        tracing::warn!(len, error = %e, "title memory not opened in place: a copy instead");
                    }
                    turned_down(Why::HostRefused)
                }
            }
        }
    }
}

// View memory by section offset.

/// A section's mirror, all of it: what its slabs are opened on (each slab
/// keeps it while it lives).
struct SectionMap {
    mirror: Arc<backing::Mirror>,
    bytes: u64,
    slabs: std::sync::Mutex<BTreeMap<u64, Arc<Slab>>>,
    /// Slab indexes not to be opened again before a moment (ms): their
    /// read-back was all zeros and the section is not shown right yet.
    retry: std::sync::Mutex<BTreeMap<u64, u64>>,
    /// [`UNKNOWN`], [`VERIFIED`] or [`SUBSTITUTED`].
    state: AtomicU8,
}

const UNKNOWN: u8 = 0;
const VERIFIED: u8 = 1;
const SUBSTITUTED: u8 = 2;

/// A heap opened on a stretch of a section's mirror.
pub(crate) struct Slab {
    heap: ID3D12Heap,
    bytes: u64,
    /// `crate::host::moment` of the last buffer placed in it.
    used: AtomicU64,
    /// After the heap (field order): what it is opened on.
    _mirror: Arc<backing::Mirror>,
}

impl Drop for Slab {
    fn drop(&mut self) {
        SLABS[0].fetch_sub(1, Ordering::Relaxed);
        SLABS[1].fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// Slabs open now and their bytes; opened since the start and the
/// microseconds that took; let go idle.
static SLABS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// Slab read-backs: the title's bytes, all zeros (undecided), other bytes.
static VERIFY: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

static SECTION_MAPS: std::sync::RwLock<BTreeMap<usize, Arc<SectionMap>>> = std::sync::RwLock::new(BTreeMap::new());

/// Whether asks for view memory are placed in place at all.
pub(crate) fn runs_wanted() -> bool {
    kinds().0 && startup::facts().is_some_and(|f| f.mirrors && f.slab > 0)
}

fn mirror_why(e: backing::NoMirror) -> Why {
    match e {
        backing::NoMirror::Unsupported => Why::NotReady,
        backing::NoMirror::NoFile => Why::NoFile,
        backing::NoMirror::Refused => Why::MirrorRefused,
    }
}

/// The mirror of all of section `section`, made at the first ask into it.
fn section_map(section: usize) -> Result<Arc<SectionMap>, Why> {
    if let Some(map) = SECTION_MAPS.read().unwrap_or_else(|e| e.into_inner()).get(&section) {
        return Ok(map.clone());
    }
    let bytes = views().sections.iter().find(|s| s.0 == section).map(|s| s.1).ok_or(Why::NotView)? & !(K64 as u64 - 1);
    let mut maps = SECTION_MAPS.write().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = maps.get(&section) {
        return Ok(map.clone());
    }
    let mirror = backing::backing().mirror(&[Piece { section, offset: 0, bytes: bytes as usize }]).map_err(mirror_why)?;
    let map = Arc::new(SectionMap {
        mirror: Arc::new(mirror),
        bytes,
        slabs: Default::default(),
        retry: Default::default(),
        state: AtomicU8::new(UNKNOWN),
    });
    maps.insert(section, map.clone());
    Ok(map)
}

/// Whether section `section` was shown to read right (asks may mirror it).
fn verified(section: usize) -> bool {
    SECTION_MAPS.read().unwrap_or_else(|e| e.into_inner()).get(&section).is_some_and(|m| m.state.load(Ordering::Relaxed) == VERIFIED)
}

/// The section is gone: its mirror and slabs are let go here (what is
/// placed in a slab keeps it, and the slab its mirror, until it goes).
pub(super) fn section_gone(section: usize) {
    SECTION_MAPS.write().unwrap_or_else(|e| e.into_inner()).remove(&section);
}

/// What the card reads of a slab against what the CPU reads at the same
/// place of the mirror.
enum Read {
    Same,
    AllZero,
    Other,
}

/// A queue of our own for read-backs (made once, used under its lock).
struct Reader(Rig);
// SAFETY: free-threaded COM objects and an event handle, used by one
// thread at a time under the lock.
unsafe impl Send for Reader {}
static READER: std::sync::Mutex<Option<Reader>> = std::sync::Mutex::new(None);

/// One 4 KiB piece of the slab that holds something else than zeros
/// (looked for at the start of each 64 KiB page), read by the card and
/// compared with what the CPU reads there just before and just after.
fn verify(device: &ID3D12Device, heap: &ID3D12Heap, base: usize, bytes: u64) -> Read {
    const PIECE: usize = 4096;
    let nonzero = (0..bytes as usize).step_by(K64).find(|&at| {
        let mut chunk = [0u8; PIECE];
        crate::host::copy_mapped(chunk.as_mut_ptr(), (base + at) as *const u8, PIECE, false);
        chunk.iter().any(|&b| b != 0)
    });
    let Some(at) = nonzero else { return Read::AllZero };
    let mut reader = READER.lock().unwrap_or_else(|e| e.into_inner());
    if reader.is_none() {
        match Rig::new(device) {
            Ok(rig) => *reader = Some(Reader(rig)),
            Err(_) => return Read::AllZero,
        }
    }
    let Some(Reader(rig)) = reader.as_mut() else { return Read::AllZero };
    let Ok(buffer) = place(device, heap, at as u64, K64 as u64) else { return Read::Other };
    let mut before = [0u8; PIECE];
    crate::host::copy_mapped(before.as_mut_ptr(), (base + at) as *const u8, PIECE, false);
    let Ok(got) = rig.fetch(&buffer, 0, PIECE) else { return Read::Other };
    let mut after = [0u8; PIECE];
    crate::host::copy_mapped(after.as_mut_ptr(), (base + at) as *const u8, PIECE, false);
    if (0..PIECE).all(|i| got[i] == before[i] || got[i] == after[i]) { Read::Same } else { Read::Other }
}

/// The slab of `map` that holds `offset`, opened if it is not. A slab
/// opened is read back ([`verify`]): the title's bytes, it is kept and the
/// section is shown right; other bytes, the section is copied from then on;
/// only zeros, it is kept if the section was shown right by another slab,
/// else let go and tried again in a moment.
fn slab_of(device: &ID3D12Device, map: &SectionMap, offset: u64, size: u64) -> Result<(u64, Arc<Slab>), Why> {
    match map.state.load(Ordering::Relaxed) {
        SUBSTITUTED => return Err(Why::Substituted),
        _ => {}
    }
    let index = offset / size;
    let mut slabs = map.slabs.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slab) = slabs.get(&index) {
        slab.used.store(crate::host::moment(), Ordering::Relaxed);
        return Ok((index * size, slab.clone()));
    }
    let now = crate::host::now_ms();
    if map.retry.lock().unwrap_or_else(|e| e.into_inner()).get(&index).is_some_and(|&until| now < until) {
        return Err(Why::Unverified);
    }
    let start = index * size;
    let bytes = size.min(map.bytes - start);
    if pinned() + bytes > limits::most() {
        return Err(Why::OverMost);
    }
    let started = crate::clock::Instant::now();
    // (Under the section's slab lock: one open per slab, a few a run.)
    let base = map.mirror.base + start as usize;
    let heap = open(device, From::Part(base, bytes as usize)).map_err(|_| Why::HostRefused)?;
    let read = verify(device, &heap, base, bytes);
    SLABS[2].fetch_add(1, Ordering::Relaxed);
    SLABS[3].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
    match read {
        Read::Same => {
            VERIFY[0].fetch_add(1, Ordering::Relaxed);
            map.state.store(VERIFIED, Ordering::Relaxed);
        }
        Read::AllZero => {
            VERIFY[1].fetch_add(1, Ordering::Relaxed);
            if map.state.load(Ordering::Relaxed) != VERIFIED {
                map.retry.lock().unwrap_or_else(|e| e.into_inner()).insert(index, now + FAILED_MS);
                return Err(Why::Unverified);
            }
        }
        Read::Other => {
            VERIFY[2].fetch_add(1, Ordering::Relaxed);
            map.state.store(SUBSTITUTED, Ordering::Relaxed);
            tracing::warn!(slab_mb = bytes >> 20, "title memory in place: a slab read back other bytes than the title's: this section is copied from now on");
            return Err(Why::Substituted);
        }
    }
    // Diagnostics: the card addresses the slab covers, so that a card fault
    // that decodes as a real address can be placed inside or outside one.
    #[cfg(feature = "diagnostics")]
    if let Ok(whole) = place(device, &heap, 0, bytes) {
        // SAFETY: a live buffer, dropped at once.
        let gpu = unsafe { whole.GetGPUVirtualAddress() };
        tracing::info!(index, card = format_args!("{gpu:#x}..{:#x}", gpu + bytes), "title memory in place: slab opened");
    }
    SLABS[0].fetch_add(1, Ordering::Relaxed);
    SLABS[1].fetch_add(bytes, Ordering::Relaxed);
    let slab = Arc::new(Slab { heap, bytes, used: AtomicU64::new(crate::host::moment()), _mirror: map.mirror.clone() });
    slabs.insert(index, slab.clone());
    Ok((start, slab))
}

/// Slabs nothing is placed in, unused for [`SLAB_IDLE_MS`], are let go (the
/// pages the driver locked are free again).
pub(super) fn slabs_idle() {
    let maps: Vec<Arc<SectionMap>> = SECTION_MAPS.read().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
    for map in maps {
        let mut slabs = map.slabs.lock().unwrap_or_else(|e| e.into_inner());
        let before = slabs.len();
        slabs.retain(|_, s| Arc::strong_count(s) > 1 || !crate::host::long_ago(s.used.load(Ordering::Relaxed), SLAB_IDLE_MS, 4));
        SLABS[4].fetch_add((before - slabs.len()) as u64, Ordering::Relaxed);
    }
}

/// The bytes the driver holds locked for us: slabs, own mirrors and
/// private memory in place (runs lie in slabs).
fn pinned() -> u64 {
    SLABS[1].load(Ordering::Relaxed) + NOW[Class::Ask as usize][1].load(Ordering::Relaxed) + NOW[Class::Private as usize][1].load(Ordering::Relaxed)
}

/// The run of one section around `[address, end)`, cut to one slab and to
/// [`RUN_REACH`] each way (so never longer than [`RUN_MOST`]): (address,
/// bytes, section, offset). `None` if the ask is not all in one run of a
/// section within a slab.
fn run_around(address: usize, end: usize, slab: u64) -> Option<(usize, usize, usize, u64)> {
    let v = views();
    let (&base, &(bytes, section, offset)) = v.views.range(..=address).next_back().filter(|(b, view)| **b + view.0 > address)?;
    let at_offset = offset + (address - base) as u64;
    let slab_start = at_offset - at_offset % slab;
    let slab_end = slab_start + slab;
    let floor = address.saturating_sub(RUN_REACH) & !(K64 - 1);
    let ceiling = (address + RUN_REACH).next_multiple_of(K64);
    // Backwards: views that end where this run begins and continue it.
    let (mut from, mut from_offset) = (base, offset);
    while from > floor && from_offset > slab_start {
        let Some((&b, &(n, s, o))) = v.views.range(..from).next_back() else { break };
        if b + n != from || s != section || o + n as u64 != from_offset {
            break;
        }
        (from, from_offset) = (b, o);
    }
    if from_offset < slab_start {
        from += (slab_start - from_offset) as usize;
        from_offset = slab_start;
    }
    if from < floor {
        from_offset += (floor - from) as u64;
        from = floor;
    }
    // Forwards.
    let (mut to, mut to_offset) = (base + bytes, offset + bytes as u64);
    while to < ceiling && to_offset < slab_end {
        let Some(&(n, s, o)) = v.views.get(&to) else { break };
        if s != section || o != to_offset {
            break;
        }
        (to, to_offset) = (to + n, to_offset + n as u64);
    }
    if to_offset > slab_end {
        to -= (to_offset - slab_end) as usize;
    }
    to = to.min(ceiling);
    debug_assert!(((to - from) as u64) <= RUN_MOST);
    (from <= address && end <= to && to > from).then_some((from, to - from, section, from_offset))
}

/// An ask for view memory `[address, end)` (without a size: `unsized_ask`)
/// placed by section offset: the run it lies in and a buffer over it in its
/// slab. `None` if it is not one run within a slab (or anything fails: the
/// reason is counted).
pub(crate) fn place_run(address: u64, end: u64, unsized_ask: bool) -> Option<(u64, u64, Placed)> {
    if !runs_wanted() {
        return None;
    }
    let since = changes();
    let facts = startup::facts()?;
    let end = if unsized_ask { address + 1 } else { end.max(address + 1) };
    let (at, len, section, offset) = run_around(address as usize, end as usize, facts.slab)?;
    let host = crate::host::host()?;
    let map = section_map(section).map_err(turned_down::<()>).ok()?;
    let (slab_start, slab) = slab_of(&host.device, &map, offset, facts.slab).map_err(turned_down::<()>).ok()?;
    let Ok(buffer) = place(&host.device, &slab.heap, offset - slab_start, len as u64) else {
        return turned_down(Why::HostRefused);
    };
    let placed = placed(buffer, Held::new(Keep::Slab { _slab: slab }, Class::Run, at as u64, len as u64, 0));
    let after = recently_changed(at as u64, len as u64);
    check::queue(&placed, at, if len > K64 { vec![0, len - K64] } else { vec![0] }, true, since, after);
    Some((at as u64, len as u64, placed))
}

/// Whether any of `[address, end)` is view memory (a view touches it, or it
/// lies where the title maps views).
pub(crate) fn is_view(address: u64, end: u64) -> bool {
    let (at, end) = (address as usize, end.max(address + 1) as usize);
    views().views.range(..end).next_back().is_some_and(|(b, v)| *b + v.0 > at) || backing::backing().in_pool(at, end - at)
}

/// An ask for view memory `[address, end)` that is not one run of a
/// section (scattered pages) mirrored on its own 64 KiB pages: a remap
/// elsewhere does not touch it. `None` for asks longer than [`ASK_MOST`],
/// with a part that shows nothing, of a section not yet shown to read right
/// ([`slab_of`]), or anything that fails (counted, and not tried again for
/// a moment).
pub(crate) fn place_ask(address: u64, end: u64) -> Option<(u64, u64, Placed)> {
    if !runs_wanted() || end <= address {
        return None;
    }
    let since = changes();
    let at = address & !(K64 as u64 - 1);
    let bytes = end.next_multiple_of(K64 as u64) - at;
    if bytes > ASK_MOST {
        return None;
    }
    if failed_lately(at, bytes) {
        return turned_down(Why::FailedLately);
    }
    let result = (|| {
        if pinned() + bytes > limits::most() {
            return Err(Why::OverMost);
        }
        let pieces = view_pieces(at as usize, bytes as usize).ok_or(Why::Holes)?;
        if !pieces.iter().all(|p| verified(p.section)) {
            return Err(Why::Unverified);
        }
        let host = crate::host::host().ok_or(Why::NotReady)?;
        #[cfg(feature = "diagnostics")]
        let opening = AskOpening(crate::clock::Instant::now(), std::cell::Cell::new(false));
        let mirror = backing::backing().mirror(&pieces).map_err(mirror_why)?;
        let heap = open(&host.device, From::Part(mirror.base, bytes as usize)).map_err(|_| Why::HostRefused)?;
        let buffer = place(&host.device, &heap, 0, bytes).map_err(|_| Why::HostRefused)?;
        #[cfg(feature = "diagnostics")]
        {
            opening.1.set(true);
            drop(opening);
        }
        let pages = if bytes > K64 as u64 { vec![0, bytes as usize - K64] } else { vec![0] };
        let placed = placed(buffer, Held::new(Keep::Own { _heap: heap, _mirror: Some(mirror) }, Class::Ask, at, bytes, 0));
        check::queue(&placed, at as usize, pages, true, since, recently_changed(at, bytes));
        Ok(placed)
    })();
    match result {
        Ok(placed) => Some((at, bytes, placed)),
        Err(why) => {
            failed(at, bytes, since);
            turned_down(why)
        }
    }
}

/// Diagnostics: the mirrors of asks' own pages opened (mirror, heap and
/// buffer), those that failed on the way, and the microseconds all took.
#[cfg(feature = "diagnostics")]
static ASK_OPENS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Times one opening of an ask's own mirror, counted when dropped (also
/// when it fails on the way).
#[cfg(feature = "diagnostics")]
struct AskOpening(crate::clock::Instant, std::cell::Cell<bool>);

#[cfg(feature = "diagnostics")]
impl Drop for AskOpening {
    fn drop(&mut self) {
        ASK_OPENS[if self.1.get() { 0 } else { 1 }].fetch_add(1, Ordering::Relaxed);
        ASK_OPENS[2].fetch_add(self.0.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
}

/// The ask mirrors' part of the status line (diagnostics builds).
fn ask_opens_line() -> String {
    #[cfg(feature = "diagnostics")]
    {
        let [ok, failed, us] = [0, 1, 2].map(|i| ASK_OPENS[i].load(Ordering::Relaxed));
        format!("; own-ask mirrors opened {ok} ({failed} failed on the way), {:.1} ms in all", us as f64 / 1000.0)
    }
    #[cfg(not(feature = "diagnostics"))]
    String::new()
}

/// The line of what is in place, every ten seconds.
pub(super) fn say() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if now < last + 10_000 || LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return;
    }
    let classes: Vec<String> = CLASSES
        .iter()
        .zip(&NOW)
        .map(|(name, c)| {
            let [n, bytes, written] = [0, 1, 2].map(|i| c[i].load(Ordering::Relaxed));
            format!("{name} {n} regions {} MB ({written} written by the card)", bytes >> 20)
        })
        .collect();
    let down: Vec<String> = REASONS
        .iter()
        .zip(&TURNED_DOWN)
        .filter_map(|(why, n)| {
            let n = n.load(Ordering::Relaxed);
            (n > 0).then(|| format!("{n} {why}"))
        })
        .collect();
    let s = |i: usize| SLABS[i].load(Ordering::Relaxed);
    let v = |i: usize| VERIFY[i].load(Ordering::Relaxed);
    tracing::info!(
        "title memory in place: {}; slabs open {} ({} MB), opened {} times ({:.1} ms each), let go idle {}; slab read-backs: {} the title's bytes, \
         {} only zeros, {} other bytes{}; pin budget {} MB; copies instead, since the start: {}; {} let go because their memory changed; {}",
        classes.join(", "),
        s(0),
        s(1) >> 20,
        s(2),
        s(3) as f64 / 1000.0 / s(2).max(1) as f64,
        s(4),
        v(0),
        v(1),
        v(2),
        ask_opens_line(),
        limits::most() >> 20,
        if down.is_empty() { "none".to_owned() } else { down.join(", ") },
        LET_GO.load(Ordering::Relaxed),
        check::line()
    );
}
