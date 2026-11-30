//! Diagnostics (Phase 2 session 2.2): the read trap. Which title memory the
//! card wrote does a CPU then touch, and whose code is it?
//!
//! On only in diagnostics builds with `VICTORY_READTRAP=1`; otherwise every
//! entry point returns after one relaxed load. It changes timing (every first
//! touch of a trapped page is a fault), so it runs in runs of its own.
//!
//! How: what the card wrote into title memory is told here as it lands
//! ([`card_wrote`]); once a landing is over ([`flush`]) its 4 KiB pages are
//! made no-access, where that is safe: committed private (write-watched)
//! memory that is plain read-write. Views (one physical page at several
//! addresses, guarded by `crate::watch`) are trapped by 64 KiB block, every
//! address of the page at once (session 2.4, [`arm_views`]); a page shown in
//! more than `watch::MANY_VIEWS` places is left alone and counted. The
//! first touch of a trapped page faults into `crate::watch`'s vectored
//! handler, which asks [`on_fault`] first: the page is made read-write again
//! (the data there is what the card wrote, so the access goes on with it),
//! and the address, the faulting instruction and whether it was one of our
//! safe copies go into a ring the presenter drains once a second
//! ([`line`]). Read-write again keeps the kernel's write watching as it was:
//! Wine keeps a page's watch bit across protection changes.
//!
//! The handler takes no lock: the trap's bits are atomics, the ring is
//! atomics, and it calls only `VirtualProtect`/`VirtualQuery`. Two threads
//! faulting on one page: the one that claims it opens it, the other waits
//! for the trap bit to go. A page made no-access while another thread
//! opened it, or one left no-access with no trap bit by a race with
//! [`forget`], is opened by the fallback for pages ever trapped.
//!
//! Before the kernel writes into title memory (file reads) or we write a
//! landing, the trapped pages of the range are opened ([`release`]): the
//! kernel does not fault into our handler.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_MAPPED, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, VirtualProtect,
};

const KP: usize = 4096;

/// What landed.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub(crate) enum Kind {
    /// Shader writes copied back from a host copy.
    CopyBack = 0,
    /// Written in place (in-place copies, card copies landed in title memory).
    InPlace = 1,
    /// Merged pieces of card-memory copies.
    CardMerge = 2,
    /// Bottom-of-pipe values, timestamps.
    Value = 3,
    /// Other card results (copies the title asked for, landed by us).
    Other = 4,
}

const KINDS: [&str; 5] = ["copyback", "inplace", "cardmerge", "value", "other"];

static ON: AtomicBool = AtomicBool::new(false);
/// The view part (`VICTORY_READTRAP_VIEWS=1` as well). Not safe: the title
/// crashed in 4 of 4 headless house runs with it (session 2.4, digest
/// section 14), at writes to view blocks whose real protection and the
/// guards' or native table's view of it had come apart.
static VIEWS_ON: AtomicBool = AtomicBool::new(false);
static ASKED: std::sync::Once = std::sync::Once::new();

/// Whether the trap is on (reads `VICTORY_READTRAP` once).
pub(crate) fn on() -> bool {
    ASKED.call_once(|| {
        if std::env::var("VICTORY_READTRAP").is_ok_and(|v| v == "1") {
            crate::watch::install();
            if std::env::var("VICTORY_READTRAP_VIEWS").is_ok_and(|v| v == "1") {
                VIEWS_ON.store(true, Ordering::SeqCst);
                tracing::warn!("read trap: view memory too (not safe: digest section 14)");
            }
            ON.store(true, Ordering::SeqCst);
            tracing::warn!("read trap on: pages the card wrote are made no-access to the title (diagnostics; timing changes)");
        }
    });
    ON.load(Ordering::Relaxed)
}

/// A bit per 4 KiB page of the address space, in pieces made when first
/// needed and never freed (as `crate::watch`'s bits, at 4 KiB).
struct Bits([AtomicPtr<Piece>; Bits::PIECES]);

type Piece = [AtomicU64; Bits::WORDS];

impl Bits {
    /// 4 GiB a piece.
    const WORDS: usize = 1 << 14;
    /// 128 TiB.
    const PIECES: usize = 1 << 15;

    const fn new() -> Bits {
        Bits([const { AtomicPtr::new(std::ptr::null_mut()) }; Bits::PIECES])
    }

    fn piece(&self, word: usize) -> Option<&Piece> {
        let p = self.0.get(word / Bits::WORDS)?.load(Ordering::Acquire);
        // SAFETY: null or a piece made by `set`, never freed.
        unsafe { p.as_ref() }
    }

    fn word(&self, page: usize) -> Option<&AtomicU64> {
        self.piece(page / 64).map(|p| &p[page / 64 % Bits::WORDS])
    }

    /// Sets the bit; whether it was set.
    fn set(&self, page: usize) -> bool {
        let word = page / 64;
        let Some(place) = self.0.get(word / Bits::WORDS) else {
            return true;
        };
        if place.load(Ordering::Acquire).is_null() {
            let piece = Box::into_raw(Box::new([const { AtomicU64::new(0) }; Bits::WORDS]));
            if place.compare_exchange(std::ptr::null_mut(), piece, Ordering::AcqRel, Ordering::Acquire).is_err() {
                // SAFETY: made just now; another thread's is there.
                drop(unsafe { Box::from_raw(piece) });
            }
        }
        self.word(page).is_some_and(|w| w.fetch_or(1 << (page % 64), Ordering::SeqCst) & 1 << (page % 64) != 0)
    }

    /// Clears the bit; whether it was set.
    fn clear(&self, page: usize) -> bool {
        self.word(page).is_some_and(|w| w.fetch_and(!(1 << (page % 64)), Ordering::SeqCst) & 1 << (page % 64) != 0)
    }

    fn test(&self, page: usize) -> bool {
        self.word(page).is_some_and(|w| w.load(Ordering::SeqCst) & 1 << (page % 64) != 0)
    }

    /// The set bits of `[first, last)`, in order (pieces never made are skipped whole).
    fn each(&self, first: usize, last: usize, mut f: impl FnMut(usize)) {
        // (Lengths may be saturated: nothing lies past the address space.)
        let last = last.min(Bits::PIECES * Bits::WORDS * 64);
        let mut page = first;
        while page < last {
            let word = page / 64;
            match self.piece(word) {
                None => page = (word / Bits::WORDS + 1) * Bits::WORDS * 64,
                Some(p) => {
                    let until = ((word + 1) * 64).min(last);
                    let mut bits = p[word % Bits::WORDS].load(Ordering::SeqCst);
                    bits &= u64::MAX << (page % 64);
                    if until % 64 != 0 {
                        bits &= u64::MAX >> (64 - until % 64);
                    }
                    while bits != 0 {
                        f(word * 64 + bits.trailing_zeros() as usize);
                        bits &= bits - 1;
                    }
                    page = until;
                }
            }
        }
    }
}

/// Pages no-access by the trap now.
static TRAPPED: Bits = Bits::new();
/// Pages a thread is opening right now (the claim on a trapped page).
static CLAIMED: Bits = Bits::new();
/// Pages ever trapped (the fallback opens only these).
static EVER: Bits = Bits::new();

/// Counters since the last line.
#[derive(Clone, Copy)]
#[repr(usize)]
enum N {
    /// Pages made no-access, and the calls that did it.
    Armed,
    ArmCalls,
    /// Bytes of card results not trapped: in views; not plain read-write
    /// private memory; protection refused.
    SkipView,
    SkipOther,
    ArmFailed,
    /// Faults that opened a trapped page; that waited for another thread's
    /// opening; that met a page opened since; orphans opened.
    Opened,
    Waited,
    Late,
    Orphan,
    /// Opening failed (the page went): the fault is not ours.
    OpenFailed,
    /// Pages opened before a kernel write or our landing; forgotten at a free or remap.
    Released,
    Forgotten,
    /// Events lost to a full ring.
    Dropped,
    /// Bytes landed (all kinds).
    Landed,
    /// View pages (64 KiB) trapped, counted once a page (not per address);
    /// their addresses made no-access; pages left alone (shown in too many
    /// places, the kernel writing one of its addresses, or no address
    /// could be closed); view pages opened by a fault; by a release.
    ViewArmed,
    ViewAddresses,
    ViewSkipped,
    ViewOpened,
    ViewReleased,
    /// Addresses of an opened group that could not be given back.
    ViewOpenFailed,
}
const COUNTERS: usize = 20;
static COUNT: [AtomicU64; COUNTERS] = [const { AtomicU64::new(0) }; COUNTERS];

fn add(n: N, v: u64) {
    COUNT[n as usize].fetch_add(v, Ordering::Relaxed);
}

/// The fault ring: address, instruction, flags (bit 0 write, bit 1 one of
/// our safe copies, bit 2 present) and the thread, written by the handler,
/// drained by [`line`].
const RING: usize = 1 << 20;
struct Event {
    at: AtomicU64,
    rip: AtomicU64,
    tid: AtomicU64,
    /// `seq << 3 | flags`: the slot is full when `seq` is the writer's turn.
    tag: AtomicU64,
}
static EVENTS: [Event; RING] = [const {
    Event { at: AtomicU64::new(0), rip: AtomicU64::new(0), tid: AtomicU64::new(0), tag: AtomicU64::new(0) }
}; RING];
static WRITTEN: AtomicU64 = AtomicU64::new(0);
static READ: AtomicU64 = AtomicU64::new(0);

fn log_event(at: usize, rip: usize, write: bool, ours: bool) {
    // A slot is taken only while the ring has room, so a full ring loses
    // events without leaving a slot nobody fills.
    let mut n = WRITTEN.load(Ordering::Relaxed);
    loop {
        if n.wrapping_sub(READ.load(Ordering::Acquire)) >= RING as u64 {
            add(N::Dropped, 1);
            return;
        }
        match WRITTEN.compare_exchange_weak(n, n + 1, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => break,
            Err(now) => n = now,
        }
    }
    let e = &EVENTS[n as usize % RING];
    e.at.store(at as u64, Ordering::Relaxed);
    e.rip.store(rip as u64, Ordering::Relaxed);
    // SAFETY: no arguments.
    e.tid.store(u64::from(unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }), Ordering::Relaxed);
    e.tag.store((n + 1) << 3 | 4 | u64::from(ours) << 1 | u64::from(write), Ordering::Release);
}

/// Card results that landed and are not yet trapped.
static PENDING: Mutex<Vec<(usize, usize, Kind)>> = Mutex::new(Vec::new());
/// Serializes arming, and keeps it off memory being placed in place
/// ([`placing`]). Whoever holds it waits for nothing (no asking, no
/// mapping), so it can be taken under those.
static ARMING: Mutex<()> = Mutex::new(());
/// Ranges the kernel writes now ([`kernel_begin`]): not armed. A leaf lock.
static KERNEL: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
/// Of each page ever trapped, what landed there last (for the list).
static OWNERS: Mutex<Option<HashMap<usize, Kind>>> = Mutex::new(None);

/// The card's results landed in title memory `[at, at + len)` (after the
/// bytes are there, or before: they are trapped only at the next [`flush`]).
pub(crate) fn card_wrote(kind: Kind, at: usize, len: usize) {
    if !on() || len == 0 {
        return;
    }
    add(N::Landed, len as u64);
    let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if p.len() < 1 << 20 {
        p.push((at, len, kind));
    } else {
        add(N::Dropped, 1);
    }
}

/// A landing is over: what landed since the last one is made no-access.
pub(crate) fn flush() {
    if !on() {
        return;
    }
    let mut runs = std::mem::take(&mut *PENDING.lock().unwrap_or_else(|e| e.into_inner()));
    if runs.is_empty() {
        return;
    }
    let _arming = ARMING.lock().unwrap_or_else(|e| e.into_inner());
    // Whole pages, merged.
    for r in &mut runs {
        let end = r.0.saturating_add(r.1).div_ceil(KP) * KP;
        r.0 = r.0 / KP * KP;
        r.1 = end - r.0;
    }
    runs.sort_unstable_by_key(|r| r.0);
    let mut merged: Vec<(usize, usize, Kind)> = Vec::with_capacity(runs.len());
    for (at, len, kind) in runs {
        match merged.last_mut() {
            Some(last) if at <= last.0 + last.1 => last.1 = last.1.max(at + len - last.0),
            _ => merged.push((at, len, kind)),
        }
    }
    let kernel = KERNEL.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut owners = OWNERS.lock().unwrap_or_else(|e| e.into_inner());
    let owners = owners.get_or_insert_with(HashMap::new);
    for (start, len, kind) in merged {
        let end = start + len;
        if kernel.iter().any(|&(a, b)| a < end && start < b) {
            add(N::SkipOther, len as u64);
            continue;
        }
        let mut at = start;
        while at < end {
            // SAFETY: plain data filled in by the query.
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: a valid out pointer of the right size.
            if unsafe { crate::native::VirtualQuery(at as *const _, &mut info, size_of_val(&info)) } == 0 {
                add(N::SkipOther, (end - at) as u64);
                break;
            }
            let to = (info.BaseAddress as usize).saturating_add(info.RegionSize).min(end).max(at + KP);
            if crate::native::is_native_view(info.AllocationBase as usize)
                || crate::native::in_pool(at, to - at)
                || info.Type != MEM_PRIVATE
            {
                // (Image memory and the like is no view: left alone.)
                let view = info.Type == MEM_MAPPED
                    || crate::native::is_native_view(info.AllocationBase as usize)
                    || crate::native::in_pool(at, to - at);
                if !view || !VIEWS_ON.load(Ordering::Relaxed) || !arm_views(at, to, kind, &kernel, owners) {
                    add(if view { N::SkipView } else { N::SkipOther }, (to - at) as u64);
                }
            } else if info.State == MEM_COMMIT && info.Protect == PAGE_READWRITE {
                for page in at / KP..to / KP {
                    TRAPPED.set(page);
                    EVER.set(page);
                    if owners.len() < 1 << 22 {
                        owners.insert(page, kind);
                    }
                }
                let mut old = 0;
                // SAFETY: committed private memory of the title, read-write a moment ago.
                if unsafe { VirtualProtect(at as *const _, to - at, PAGE_NOACCESS, &mut old) } == 0 {
                    for page in at / KP..to / KP {
                        TRAPPED.clear(page);
                    }
                    add(N::ArmFailed, (to - at) as u64);
                } else {
                    add(N::Armed, ((to - at) / KP) as u64);
                    add(N::ArmCalls, 1);
                }
            } else if !(info.State == MEM_COMMIT && info.Protect == PAGE_NOACCESS) {
                add(N::SkipOther, (to - at) as u64);
            }
            at = to;
        }
    }
}

// ---- View memory (session 2.4) ----
//
// One physical page shows at several title addresses (views). A card result
// that lands in it is the same bytes at all of them, so all are made
// no-access together, as one group, and the first touch at any of them
// opens all. Unit: the 64 KiB block (views are mapped in it).
//
// The guards (`crate::watch`) make view blocks read-only and give them
// write access back, always through `crate::native::VirtualProtect`, which
// asks [`view_protect`] first: a trapped block keeps its no-access, and what
// the guards ask becomes what it gets when opened ("wanted"). So guards and
// trap never disagree about a block. All of it under `VIEWS`, which is
// taken in the fault handler: whoever holds it touches no title memory
// (protection calls, the native table, which is a leaf, and its own maps).
// Order: guards' lock, then `VIEWS`, then the native table.

const VB: usize = 64 << 10;

/// View blocks no-access by the trap now (by block number).
static VTRAPPED: Bits = Bits::new();
/// View blocks ever trapped (the fallback looks only at these).
static VEVER: Bits = Bits::new();

struct ViewTrap {
    /// Trapped block: the protection it gets when opened, and its group.
    blocks: HashMap<usize, (u32, u64)>,
    /// Group: the blocks (every address of one physical page) armed together.
    groups: HashMap<u64, Vec<usize>>,
    next: u64,
}

static VIEWS: Mutex<Option<ViewTrap>> = Mutex::new(None);

fn views_lock() -> std::sync::MutexGuard<'static, Option<ViewTrap>> {
    VIEWS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Sets `[at, at + VB)` to `prot` (no-access, read-only or read-write) past
/// the trap's look; whether done.
fn set_view(at: usize, prot: u32) -> bool {
    let give = match prot {
        PAGE_NOACCESS => None,
        PAGE_READONLY => Some(true),
        _ => Some(false),
    };
    if let Some(done) = crate::native::trap_protect(at, at + VB, give) {
        return done;
    }
    let mut old = 0;
    // SAFETY: a title view block; only its protection changes.
    unsafe { crate::native::virtual_protect_host(at as *const _, VB, prot, &mut old) != 0 }
}

/// Under the arming lock, from [`flush`]: card results landed in view memory
/// `[start, end)`; its blocks are trapped at every address that shows them.
/// Whether anything was (else the caller counts the bytes skipped).
fn arm_views(
    start: usize,
    end: usize,
    kind: Kind,
    kernel: &[(usize, usize)],
    owners: &mut HashMap<usize, Kind>,
) -> bool {
    let mut any = false;
    for block in start / VB..end.div_ceil(VB) {
        if VTRAPPED.test(block) {
            any = true;
            continue;
        }
        // Every address of the page (the views table's lock, let go before ours).
        let mut group = crate::inplace::pages_of(block * VB);
        if group.is_empty() {
            group.push(block * VB);
        }
        if group.len() > crate::watch::MANY_VIEWS
            || group.iter().any(|&a| kernel.iter().any(|&(k0, k1)| k0 < a + VB && a < k1))
        {
            add(N::ViewSkipped, 1);
            continue;
        }
        // No change of mapping under way (the views table may still list an
        // address being unmapped): held while the group is armed.
        let Some(_reading) = crate::watch::title_memory_reading_now() else {
            add(N::ViewSkipped, 1);
            continue;
        };
        let mut guard = views_lock();
        let t = guard.get_or_insert_with(|| ViewTrap { blocks: HashMap::new(), groups: HashMap::new(), next: 0 });
        let id = t.next;
        t.next += 1;
        let mut armed = Vec::new();
        for &a in &group {
            let b = a / VB;
            if t.blocks.contains_key(&b) {
                continue;
            }
            // SAFETY: plain data filled in by the query.
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: a valid out pointer of the right size.
            if unsafe { crate::native::VirtualQuery(a as *const _, &mut info, size_of_val(&info)) } == 0
                || info.State != MEM_COMMIT
                || info.Type != MEM_MAPPED
                || !matches!(info.Protect, PAGE_READONLY | PAGE_READWRITE)
                // One protection over the whole block, given back whole.
                || (info.BaseAddress as usize) > a
                || (info.BaseAddress as usize).saturating_add(info.RegionSize) < a + VB
            {
                continue;
            }
            // (The bit ahead of the protection: a fault in between waits for `VIEWS`.)
            VTRAPPED.set(b);
            VEVER.set(b);
            if set_view(b * VB, PAGE_NOACCESS) {
                t.blocks.insert(b, (info.Protect, id));
                armed.push(b);
                if owners.len() < 1 << 22 {
                    for p in b * VB / KP..(b + 1) * VB / KP {
                        owners.insert(p, kind);
                    }
                }
            } else {
                VTRAPPED.clear(b);
            }
        }
        if armed.is_empty() {
            add(N::ViewSkipped, 1);
            continue;
        }
        add(N::ViewArmed, 1);
        add(N::ViewAddresses, armed.len() as u64);
        t.groups.insert(id, armed);
        any = true;
    }
    any
}

/// A fault in a view block the trap once held but holds no more: its
/// protection may have been left behind by a race (the table and the real
/// protection disagreeing). It is given the guards' protection again, under
/// `VIEWS`; whether the access may go again. The same block faulting this
/// way again and again is let go (the fault is not ours).
fn view_fallback(block: usize) -> bool {
    static LAST: AtomicU64 = AtomicU64::new(u64::MAX);
    static REPEATS: AtomicU64 = AtomicU64::new(0);
    if LAST.swap(block as u64, Ordering::Relaxed) == block as u64 {
        if REPEATS.fetch_add(1, Ordering::Relaxed) >= 8 {
            REPEATS.store(0, Ordering::Relaxed);
            return false;
        }
    } else {
        REPEATS.store(0, Ordering::Relaxed);
    }
    let _guard = views_lock();
    if VTRAPPED.test(block) {
        // Armed again meanwhile: the next fault opens it as usual.
        return true;
    }
    let give = if crate::watch::block_guarded(block) { PAGE_READONLY } else { PAGE_READWRITE };
    set_view(block * VB, give)
}

/// Opens trapped view block `block` and every other address of its page.
/// `Some(true)`: opened here; `Some(false)`: not trapped any more (opened
/// by another thread); `None`: giving a block back failed (the fault is not
/// ours to take).
fn open_view(block: usize) -> Option<bool> {
    let mut guard = views_lock();
    let Some(t) = guard.as_mut() else {
        return Some(false);
    };
    let Some(&(_, id)) = t.blocks.get(&block) else {
        return Some(false);
    };
    let mut ok = true;
    for b in t.groups.remove(&id).unwrap_or_default() {
        if let Some((wanted, _)) = t.blocks.remove(&b) {
            // Read-only only where the guards hold the block now: a write
            // then faults into them. Anything else is read-write (what the
            // guards asked may be stale by a path that does not go through
            // `native::VirtualProtect`).
            let _ = wanted;
            let give = if crate::watch::block_guarded(b) { PAGE_READONLY } else { PAGE_READWRITE };
            let done = set_view(b * VB, give);
            if !done {
                // Another address that went meanwhile: counted, not the fault's.
                add(N::ViewOpenFailed, 1);
            }
            if b == block {
                ok = done;
            }
            VTRAPPED.clear(b);
        }
    }
    ok.then_some(true)
}

/// The title unmaps, frees or remaps `[at, at + len)`: its view blocks leave
/// the trap, read-write again. The page's other addresses stay trapped.
fn forget_views(at: usize, len: usize) {
    let mut blocks = Vec::new();
    VTRAPPED.each(at / VB, at.saturating_add(len).div_ceil(VB), |b| blocks.push(b));
    if blocks.is_empty() {
        return;
    }
    let mut guard = views_lock();
    let Some(t) = guard.as_mut() else {
        return;
    };
    for b in blocks {
        if let Some((_, id)) = t.blocks.remove(&b) {
            if let Some(g) = t.groups.get_mut(&id) {
                g.retain(|&x| x != b);
            }
            // Read-write again: the mapping may stay, whole or in part (a
            // native unmap keeps what it does not reserve; a free of a view
            // fails), and the guards forget the block here too (unmapping)
            // or open it (free). Failing on memory already gone is harmless.
            set_view(b * VB, PAGE_READWRITE);
            add(N::Forgotten, 1);
        }
        VTRAPPED.clear(b);
    }
}

/// From `crate::native::VirtualProtect`, while the trap is on: if
/// `[at, at + len)` holds trapped view blocks, they keep no-access and take
/// `prot` as what they get when opened; the rest is changed as asked. `old`
/// is the first block's (as wanted, if trapped). `None`: no trapped block
/// there, the caller goes on.
pub(crate) fn view_protect(at: usize, len: usize, prot: u32, old: *mut u32) -> Option<i32> {
    if len == 0 {
        return None;
    }
    let (first, last) = (at / VB, at.saturating_add(len).div_ceil(VB));
    let mut any = false;
    VTRAPPED.each(first, last, |_| any = true);
    if !any {
        return None;
    }
    let mut guard = views_lock();
    let Some(t) = guard.as_mut() else {
        return None;
    };
    if !(first..last).any(|b| t.blocks.contains_key(&b)) {
        return None;
    }
    let mut ok = true;
    let mut first_old: Option<u32> = None;
    let mut run: Option<usize> = None;
    let flush_run = |from: usize, to: usize, first_old: &mut Option<u32>, ok: &mut bool| {
        // (Clipped to the caller's range at its ends.)
        let (a, b) = ((from * VB).max(at), (to * VB).min(at.saturating_add(len)));
        let mut o = 0;
        // SAFETY: the caller's memory, as it asked.
        *ok &= unsafe { crate::native::virtual_protect_host(a as *const _, b - a, prot, &mut o) } != 0;
        first_old.get_or_insert(o);
    };
    for b in first..last {
        if let Some(entry) = t.blocks.get_mut(&b) {
            if let Some(from) = run.take() {
                flush_run(from, b, &mut first_old, &mut ok);
            }
            first_old.get_or_insert(entry.0);
            if matches!(prot, PAGE_READONLY | PAGE_READWRITE) {
                entry.0 = prot;
            }
        } else if run.is_none() {
            run = Some(b);
        }
    }
    if let Some(from) = run {
        flush_run(from, last, &mut first_old, &mut ok);
    }
    if !old.is_null() {
        // SAFETY: the caller's out pointer.
        unsafe { *old = first_old.unwrap_or(PAGE_READWRITE) };
    }
    Some(i32::from(ok))
}

/// What [`open`] found.
#[derive(PartialEq, Eq)]
enum Opening {
    /// Open now (by this thread or another).
    Open,
    /// Another thread is still opening it.
    Busy,
    /// The protection could not be changed (the page went).
    Failed,
}

/// Opens trapped page `page` if this thread can claim it; whether it is open.
fn open(page: usize) -> bool {
    open_page(page) == Opening::Open
}

fn open_page(page: usize) -> Opening {
    if CLAIMED.set(page) {
        // Another thread opens it: wait for its trap bit to go.
        for _ in 0..1 << 20 {
            if !TRAPPED.test(page) {
                return Opening::Open;
            }
            std::hint::spin_loop();
        }
        add(N::Waited, 1);
        return if TRAPPED.test(page) { Opening::Busy } else { Opening::Open };
    }
    let mut old = 0;
    // SAFETY: a page the trap made no-access.
    let ok = unsafe { VirtualProtect((page * KP) as *const _, KP, PAGE_READWRITE, &mut old) } != 0;
    TRAPPED.clear(page);
    CLAIMED.clear(page);
    if !ok {
        add(N::OpenFailed, 1);
        return Opening::Failed;
    }
    Opening::Open
}

/// From `crate::watch`'s vectored handler, first: an access violation at
/// `at` (`write`) by the instruction at `rip` (`ours`: one of our safe
/// copies). Whether it was the trap's, and the access can go on.
pub(crate) fn on_fault(at: usize, write: bool, rip: usize, ours: bool) -> bool {
    if !ON.load(Ordering::Relaxed) {
        return false;
    }
    if VTRAPPED.test(at / VB) {
        return match open_view(at / VB) {
            Some(true) => {
                add(N::ViewOpened, 1);
                log_event(at, rip, write, ours);
                true
            }
            // Opened by another thread meanwhile: the access goes again.
            Some(false) => true,
            None => false,
        };
    }
    if VEVER.test(at / VB) && view_fallback(at / VB) {
        add(N::Orphan, 1);
        return true;
    }
    let page = at / KP;
    if TRAPPED.test(page) {
        return match open_page(page) {
            Opening::Open => {
                add(N::Opened, 1);
                log_event(at, rip, write, ours);
                true
            }
            // Another thread is opening it: the access faults again and
            // comes back here (never handed on: that is the crash reporter).
            Opening::Busy => true,
            Opening::Failed => false,
        };
    }
    if !EVER.test(page) {
        return false;
    }
    // Opened since this thread faulted; or left no-access by a race.
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    if unsafe { crate::native::VirtualQuery(at as *const _, &mut info, size_of_val(&info)) } == 0
        || info.State != MEM_COMMIT
        || info.Type != MEM_PRIVATE
    {
        return false;
    }
    match info.Protect {
        PAGE_READWRITE => {
            add(N::Late, 1);
            true
        }
        PAGE_READONLY if !write => {
            add(N::Late, 1);
            true
        }
        PAGE_NOACCESS => {
            let mut old = 0;
            // SAFETY: a page the trap made no-access before.
            let ok = unsafe { VirtualProtect((page * KP) as *const _, KP, PAGE_READWRITE, &mut old) } != 0;
            if ok {
                add(N::Orphan, 1);
                log_event(at, rip, write, ours);
            }
            ok
        }
        _ => false,
    }
}

/// Before the kernel or we write `[at, at + len)`: its trapped pages are opened.
pub(crate) fn release(at: usize, len: usize) {
    if !ON.load(Ordering::Relaxed) || len == 0 {
        return;
    }
    let (first, last) = (at / KP, at.saturating_add(len).div_ceil(KP));
    let mut pages = Vec::new();
    TRAPPED.each(first, last, |p| pages.push(p));
    for p in pages {
        if open(p) {
            add(N::Released, 1);
        }
    }
    let mut blocks = Vec::new();
    VTRAPPED.each(at / VB, at.saturating_add(len).div_ceil(VB), |b| blocks.push(b));
    for b in blocks {
        if open_view(b) == Some(true) {
            add(N::ViewReleased, 1);
        }
    }
}

/// The title frees or remaps `[at, at + len)`: its trap bits go (the
/// protection goes with the memory).
pub(crate) fn forget(at: usize, len: usize) {
    if !ON.load(Ordering::Relaxed) || len == 0 {
        return;
    }
    let (first, last) = (at / KP, at.saturating_add(len).div_ceil(KP));
    let mut pages = Vec::new();
    TRAPPED.each(first, last, |p| pages.push(p));
    for p in pages {
        if TRAPPED.clear(p) {
            add(N::Forgotten, 1);
        }
    }
    // Nor does the fallback open what comes to be at these addresses.
    // (Left open: a landing armed between this and the free itself would
    // leave bits on the next memory; it needs card results landing in
    // memory the title frees at that moment.)
    let mut ever = Vec::new();
    EVER.each(first, last, |p| ever.push(p));
    for p in ever {
        EVER.clear(p);
    }
    forget_views(at, len);
}

/// Whether the trap is on (no environment read).
pub(crate) fn active() -> bool {
    ON.load(Ordering::Relaxed)
}

/// The kernel writes `[at, at + len)` until [`kernel_end`] with the same
/// range: its trapped pages are opened and none is armed meanwhile.
pub(crate) fn kernel_begin(at: usize, len: usize) {
    if !active() || len == 0 {
        return;
    }
    let end = at.saturating_add(len);
    // (Under the arming lock: a landing being armed now is done before the
    // range is opened, and the next one sees the range.)
    let _arming = ARMING.lock().unwrap_or_else(|e| e.into_inner());
    KERNEL.lock().unwrap_or_else(|e| e.into_inner()).push((at, end));
    release(at, len);
}

pub(crate) fn kernel_end(at: usize, len: usize) {
    if !active() || len == 0 {
        return;
    }
    let end = at.saturating_add(len);
    let mut k = KERNEL.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = k.iter().position(|&r| r == (at, end)) {
        k.swap_remove(i);
    }
}

/// What [`placing`] holds.
pub(crate) struct Placing(#[allow(dead_code)] Option<std::sync::MutexGuard<'static, ()>>);

/// Memory `[at, at + len)` is about to be opened in place (the driver locks
/// only writable pages): its trapped pages are opened, and none is armed
/// until what this returns is dropped.
pub(crate) fn placing(at: usize, len: usize) -> Placing {
    if !active() {
        return Placing(None);
    }
    let guard = ARMING.lock().unwrap_or_else(|e| e.into_inner());
    release(at, len);
    Placing(Some(guard))
}

/// For the loader's emulation of the title's instructions (`clzero` and
/// the like), which asks whether memory is writable before it writes:
/// opens the trapped pages of `[at, at + len)`, each logged as a write of
/// the title's. Whether any was opened.
pub fn open_for_emulation(at: usize, len: usize) -> bool {
    if !active() || len == 0 {
        return false;
    }
    // A trapped view block (64 KiB, every address of its page).
    if VTRAPPED.test(at / VB) {
        let mut blocks = Vec::new();
        VTRAPPED.each(at / VB, at.saturating_add(len).div_ceil(VB), |b| blocks.push(b));
        for b in blocks {
            if open_view(b) == Some(true) {
                add(N::ViewOpened, 1);
                log_event(b * VB, 0, true, false);
            }
        }
        // Open now, by us or by another thread since the loader looked.
        return true;
    }
    // Only when the first page is the trap's (not read-only for another reason).
    if !TRAPPED.test(at / KP) {
        return false;
    }
    let (first, last) = (at / KP, at.saturating_add(len).div_ceil(KP).min(at / KP + 1024));
    let mut any = false;
    TRAPPED.each(first, last, |p| {
        if open(p) {
            add(N::Opened, 1);
            log_event(p * KP, 0, true, false);
            any = true;
        }
    });
    any
}

/// Who touched it, by the faulting instruction.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Who {
    /// Our safe copies (the core reading or writing title memory).
    CoreCopy,
    /// Other code of our executable (the core, or the runtime on a title thread).
    Ours,
    /// Code in no module: the title's.
    Title,
    /// Another module (Wine, the driver).
    Other,
}
const WHO: [&str; 4] = ["core", "ours", "title", "other"];

/// The module holding `rip`: its base and whether it is our executable; none: no module.
fn module_of(rip: usize) -> Option<(usize, bool, String)> {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
        GetModuleHandleExW, GetModuleHandleW,
    };
    let mut module = std::ptr::null_mut();
    // SAFETY: an out pointer; the address is only looked up.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            rip as *const u16,
            &mut module,
        )
    } != 0;
    if !found || module.is_null() {
        return None;
    }
    // SAFETY: no name: our executable.
    let exe = unsafe { GetModuleHandleW(std::ptr::null()) };
    let mut name = [0u16; 260];
    // SAFETY: a buffer of that length.
    let n = unsafe { GetModuleFileNameW(module, name.as_mut_ptr(), name.len() as u32) } as usize;
    let name = String::from_utf16_lossy(&name[..n.min(name.len())]);
    let base = name.rsplit(['\\', '/']).next().unwrap_or("").to_string();
    Some((module as usize, module == exe, base))
}

/// What the list keeps of each owner.
#[derive(Default)]
struct Entry {
    reads: u64,
    writes: u64,
    pages: std::collections::HashSet<usize>,
    who: [u64; 4],
}

#[derive(Default)]
struct Report {
    /// (kind, owner start, owner length) to what touched it.
    list: HashMap<(Kind, u64, u64), Entry>,
    /// Faulting places outside safe copies: (module, offset) to count, by who.
    places: HashMap<(String, usize), (u64, Who)>,
    /// Faults by who and read/write since the last line.
    who: [[u64; 2]; 4],
    /// Per thread: faults by who.
    threads: HashMap<u64, [u64; 4]>,
    lines: u64,
}

static REPORT: Mutex<Option<Report>> = Mutex::new(None);

/// Once a second on the presenter thread: the trap's line, and every 30th
/// time the readback list so far.
pub(crate) fn line(frames: f64) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    let frames = frames.max(1.0);
    let mut report = REPORT.lock().unwrap_or_else(|e| e.into_inner());
    let report = report.get_or_insert_with(Report::default);
    let mut events = Vec::new();
    let end = WRITTEN.load(Ordering::Acquire);
    let mut n = READ.load(Ordering::Relaxed);
    while n < end {
        let e = &EVENTS[n as usize % RING];
        let tag = e.tag.load(Ordering::Acquire);
        if tag >> 3 != n + 1 {
            // Not written yet (the writer is between its count and its store).
            break;
        }
        events.push((e.at.load(Ordering::Relaxed) as usize, e.rip.load(Ordering::Relaxed) as usize, e.tid.load(Ordering::Relaxed), tag & 7));
        n += 1;
    }
    READ.store(n, Ordering::Release);
    let kinds: Vec<Option<Kind>> = {
        let owners = OWNERS.lock().unwrap_or_else(|e| e.into_inner());
        events.iter().map(|&(at, ..)| owners.as_ref().and_then(|o| o.get(&(at / KP)).copied())).collect()
    };
    let mut modules: HashMap<usize, Option<(usize, bool, String)>> = HashMap::new();
    for (&(at, rip, tid, flags), kind) in events.iter().zip(kinds) {
        let write = flags & 1 != 0;
        let who = if flags & 2 != 0 {
            Who::CoreCopy
        } else {
            let m = modules.entry(rip).or_insert_with(|| module_of(rip)).clone();
            let who = match &m {
                None => Who::Title,
                Some((_, true, _)) => Who::Ours,
                // The title's own image, as the loader names it.
                Some((_, _, name)) if name.starts_with("victory-image-") => Who::Title,
                Some(_) => Who::Other,
            };
            let place = match m {
                None => ("title".to_string(), rip),
                Some((base, _, name)) => (name, rip - base),
            };
            if report.places.len() < 1 << 14 || report.places.contains_key(&place) {
                report.places.entry(place).or_insert((0, who)).0 += 1;
            }
            who
        };
        report.who[who as usize][usize::from(write)] += 1;
        report.threads.entry(tid).or_default()[who as usize] += 1;
        let kind = kind.unwrap_or(Kind::Other);
        let (start, len) = match crate::shadow::peek(at as u64, 1) {
            Some(s) => s.span(),
            None => match crate::inplace::shown_bytes(at, 1) {
                Some(n) if n > 0 => (u64::MAX, 0),
                _ => ((at / (64 << 10) * (64 << 10)) as u64, 64 << 10),
            },
        };
        let entry = report.list.entry((kind, start, len)).or_default();
        if write {
            entry.writes += 1;
        } else {
            entry.reads += 1;
        }
        if entry.pages.len() < 1 << 16 {
            entry.pages.insert(at / KP);
        }
        entry.who[who as usize] += 1;
    }
    let c: Vec<u64> = COUNT.iter().map(|c| c.swap(0, Ordering::Relaxed)).collect();
    let w = std::mem::take(&mut report.who);
    tracing::info!(
        "readtrap: view_armed={:.2} view_addr={:.2} view_skipped={:.2} view_opened={:.2} view_released={:.2} view_open_failed={} armed_pg={:.1} arm_calls={:.1} landed_mb={:.3} skip_view_mb={:.3} skip_other_mb={:.3} arm_failed_mb={:.3} opened={:.1} waited={} late={} orphan={} open_failed={} released={:.1} forgotten={} dropped={} title_r={:.2} title_w={:.2} ours_r={:.2} ours_w={:.2} core_r={:.2} core_w={:.2} other_r={:.2} other_w={:.2}",
        c[N::ViewArmed as usize] as f64 / frames,
        c[N::ViewAddresses as usize] as f64 / frames,
        c[N::ViewSkipped as usize] as f64 / frames,
        c[N::ViewOpened as usize] as f64 / frames,
        c[N::ViewReleased as usize] as f64 / frames,
        c[N::ViewOpenFailed as usize],
        c[N::Armed as usize] as f64 / frames,
        c[N::ArmCalls as usize] as f64 / frames,
        c[N::Landed as usize] as f64 / frames / 1e6,
        c[N::SkipView as usize] as f64 / frames / 1e6,
        c[N::SkipOther as usize] as f64 / frames / 1e6,
        c[N::ArmFailed as usize] as f64 / frames / 1e6,
        c[N::Opened as usize] as f64 / frames,
        c[N::Waited as usize],
        c[N::Late as usize],
        c[N::Orphan as usize],
        c[N::OpenFailed as usize],
        c[N::Released as usize] as f64 / frames,
        c[N::Forgotten as usize],
        c[N::Dropped as usize],
        w[Who::Title as usize][0] as f64 / frames,
        w[Who::Title as usize][1] as f64 / frames,
        w[Who::Ours as usize][0] as f64 / frames,
        w[Who::Ours as usize][1] as f64 / frames,
        w[Who::CoreCopy as usize][0] as f64 / frames,
        w[Who::CoreCopy as usize][1] as f64 / frames,
        w[Who::Other as usize][0] as f64 / frames,
        w[Who::Other as usize][1] as f64 / frames,
    );
    report.lines += 1;
    if report.lines % 10 != 0 {
        return;
    }
    let mut list: Vec<_> = report.list.iter().collect();
    list.sort_by_key(|(_, e)| std::cmp::Reverse(e.who[Who::Title as usize] + e.who[Who::Ours as usize] + e.who[Who::Other as usize]));
    tracing::info!("readtrap-list: {} owners touched so far (top 40 by faults outside our safe copies)", list.len());
    for ((kind, start, len), e) in list.iter().take(40) {
        tracing::info!(
            "readtrap-list: kind={} owner={} len={} pages={} reads={} writes={} core={} ours={} title={} other={}",
            KINDS[*kind as usize],
            if *start == u64::MAX { "view".to_string() } else { format!("{start:#x}") },
            len,
            e.pages.len(),
            e.reads,
            e.writes,
            e.who[0],
            e.who[1],
            e.who[2],
            e.who[3]
        );
    }
    let mut places: Vec<_> = report.places.iter().collect();
    places.sort_by_key(|(_, (n, _))| std::cmp::Reverse(*n));
    for ((module, offset), (n, who)) in places.iter().take(30) {
        tracing::info!("readtrap-place: who={} module={module} offset={offset:#x} faults={n}", WHO[*who as usize]);
    }
    let mut threads: Vec<_> = report.threads.iter().collect();
    threads.sort_by_key(|(_, w)| std::cmp::Reverse(w.iter().sum::<u64>()));
    for (tid, w) in threads.iter().take(20) {
        tracing::info!("readtrap-thread: tid={tid} core={} ours={} title={} other={}", w[0], w[1], w[2], w[3]);
    }
}
