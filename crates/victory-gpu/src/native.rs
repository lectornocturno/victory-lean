//! Linux only, on once the runtime turns it on (`victory-hle` xmem: under
//! Wine, with the helper there): the title's physical-page views in its pool
//! reservations are mapped by the native helper (`mmap(MAP_FIXED|MAP_SHARED)`
//! of the section's file inside the placeholder Wine reserved once), not by
//! Wine. Wine then still sees its placeholder there: it refuses
//! `VirtualProtect` (so guards change protection through the helper) and its
//! `VirtualQuery` says "reserved" (so questions about the pool are answered
//! from the table here).
//!
//! The table holds the pool reservations, the views mapped natively in them
//! and the blocks made read-only by our hand. Every helper call that maps,
//! unmaps or protects pool memory is made here, under the table's lock, so
//! the table and the real protections never disagree for longer than one
//! call. The lock is a leaf: nothing else is taken while it is held (the
//! guards' lock and the runtime's are taken before it, never after).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_MAPPED, MEM_PRIVATE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_NOACCESS,
    PAGE_READONLY, PAGE_READWRITE,
};

/// The unit of views and guards: 64 KiB.
const BLOCK: usize = 64 << 10;

/// `PROT_*` as the helper takes them.
const PROT_READ: i64 = 1;
const PROT_WRITE: i64 = 2;

/// The helper's calls, given by the runtime (`victory-hle` owns the helper).
/// Each returns 0 or a unix errno.
#[derive(Clone, Copy)]
pub struct Ops {
    /// `mmap(addr, len, PROT_READ|PROT_WRITE, MAP_SHARED|MAP_FIXED, fd, offset)`.
    pub map: fn(addr: usize, len: usize, fd: i64, offset: u64) -> i64,
    /// Back to an inaccessible anonymous reservation (what Wine leaves).
    pub reserve: fn(addr: usize, len: usize) -> i64,
    /// `mprotect(addr, len, prot)`.
    pub protect: fn(addr: usize, len: usize, prot: i64) -> i64,
    /// A unix fd of the section behind a Windows handle (owned by the
    /// caller, closed with `close`), if the helper can give it.
    pub section_fd: fn(handle: usize) -> Option<i64>,
    /// Closes an fd from `section_fd`.
    pub close: fn(fd: i64),
}

static ON: AtomicBool = AtomicBool::new(false);

struct Table {
    ops: Option<Ops>,
    /// Pool reservations: start to end.
    reserved: BTreeMap<usize, usize>,
    /// Views mapped natively: address to length.
    views: BTreeMap<usize, usize>,
    /// Blocks of those views made read-only by our hand (the guards).
    readonly: BTreeSet<usize>,
}

static TABLE: RwLock<Table> = RwLock::new(Table {
    ops: None,
    reserved: BTreeMap::new(),
    views: BTreeMap::new(),
    readonly: BTreeSet::new(),
});

fn table() -> std::sync::RwLockReadGuard<'static, Table> {
    TABLE.read().unwrap_or_else(|e| e.into_inner())
}

fn table_mut() -> std::sync::RwLockWriteGuard<'static, Table> {
    TABLE.write().unwrap_or_else(|e| e.into_inner())
}

/// The unix file behind each page section with native views, by the
/// section's handle (the runtime owns the fd and tells when it goes).
/// The fd, and whether it is ours to close (taken by [`file_of`]) or the
/// runtime's.
static FILES: RwLock<BTreeMap<usize, (i64, bool)>> = RwLock::new(BTreeMap::new());

/// The runtime's section `handle` is the unix file `fd` (owned by the
/// runtime until [`file_gone`]).
pub fn note_file(handle: usize, fd: i64) {
    let old = FILES.write().unwrap_or_else(|e| e.into_inner()).insert(handle, (fd, false));
    if let Some((old, true)) = old
        && old != fd
        && let Some(ops) = table().ops
    {
        (ops.close)(old);
    }
}

/// The section `handle` is gone (its handle may be given out again): its
/// fd is forgotten, and closed if it was ours.
pub fn file_gone(handle: usize) {
    let gone = FILES.write().unwrap_or_else(|e| e.into_inner()).remove(&handle);
    if let Some((fd, true)) = gone
        && let Some(ops) = table().ops
    {
        (ops.close)(fd);
    }
}

/// The unix file of section `handle`: noted by the runtime, or asked of
/// the helper once and kept until [`file_gone`]. The caller holds the
/// handle open (a title view of the section, or a section of its own).
pub(crate) fn file_of(handle: usize) -> Option<i64> {
    if let Some(&(fd, _)) = FILES.read().unwrap_or_else(|e| e.into_inner()).get(&handle) {
        return Some(fd);
    }
    let ops = table().ops?;
    let fd = (ops.section_fd)(handle)?;
    let mut files = FILES.write().unwrap_or_else(|e| e.into_inner());
    match files.get(&handle) {
        // Noted meanwhile: that one stays.
        Some(&(there, _)) => {
            (ops.close)(fd);
            Some(there)
        }
        None => {
            files.insert(handle, (fd, true));
            Some(fd)
        }
    }
}

/// Maps `len` bytes of `fd` from `offset` at `at`, an address of ours
/// outside the pool (a mirror: the table does not know it, guards never
/// touch it). False if native remapping is off or the helper refuses.
pub(crate) fn map_mirror(at: usize, len: usize, fd: i64, offset: u64) -> bool {
    let Some(ops) = table().ops else { return false };
    let err = (ops.map)(at, len, fd, offset);
    if err != 0 {
        tracing::warn!(err, len, "native mirror: mmap refused");
    }
    err == 0
}

/// `[at, at + len)` of a mirror back to an inaccessible reservation (what
/// Wine left there before [`map_mirror`]).
pub(crate) fn unmap_mirror(at: usize, len: usize) -> bool {
    let Some(ops) = table().ops else { return false };
    (ops.reserve)(at, len) == 0
}

/// Turns native remapping on for the rest of the run (it cannot be turned
/// off again: views mapped natively stay so).
pub fn enable(ops: Ops) {
    table_mut().ops = Some(ops);
    ON.store(true, Ordering::Release);
}

/// Whether native remapping is on.
pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

impl Table {
    /// The reservation holding `at`: (start, end).
    fn reservation(&self, at: usize) -> Option<(usize, usize)> {
        self.reserved.range(..=at).next_back().filter(|(_, end)| at < **end).map(|(&s, &e)| (s, e))
    }

    /// The native view holding `at`: (address, length).
    fn view(&self, at: usize) -> Option<(usize, usize)> {
        self.views.range(..=at).next_back().filter(|(base, len)| at < **base + **len).map(|(&b, &l)| (b, l))
    }

    /// Whether every block of `[from, to)` lies in a native view.
    fn all_mapped(&self, from: usize, to: usize) -> bool {
        let mut at = from;
        while at < to {
            let Some((base, len)) = self.view(at) else { return false };
            at = base + len;
        }
        true
    }

    fn ops(&self) -> Ops {
        self.ops.expect("native remapping is on, so its calls are set")
    }
}

/// A pool reservation `[start, start + len)` (a placeholder of 64 KiB
/// pages): views mapped there from now on are native.
pub fn reserve(start: usize, len: usize) {
    if !on() || len == 0 {
        return;
    }
    table_mut().reserved.insert(start, start + len);
}

/// Whether `[at, at + len)` lies in one pool reservation (views mapped there
/// are native).
pub fn in_pool(at: usize, len: usize) -> bool {
    on() && table().reservation(at).is_some_and(|(_, end)| at.saturating_add(len) <= end)
}

/// Whether the view at `at` was mapped natively.
pub fn is_native_view(at: usize) -> bool {
    on() && table().views.contains_key(&at)
}

/// Maps `len` bytes of the file `fd` from `offset` at `at` (in a pool
/// reservation), read-write, in place of what is there. False if the helper
/// refuses (errno logged).
pub fn map(at: usize, len: usize, fd: i64, offset: u64) -> bool {
    let mut t = table_mut();
    let err = (t.ops().map)(at, len, fd, offset);
    if err != 0 {
        tracing::warn!(err, len, "native remap: mmap of physical pages refused");
        return false;
    }
    let blocks: Vec<usize> = t.readonly.range(at / BLOCK..(at + len).div_ceil(BLOCK)).copied().collect();
    for b in blocks {
        t.readonly.remove(&b);
    }
    // The runtime unmaps a range before it maps there: no view of the table
    // overlaps it. Should one, it is cut (the mmap replaced those pages).
    let end = at + len;
    let overlapping: Vec<(usize, usize)> = t
        .views
        .range(..end)
        .rev()
        .take_while(|(b, l)| **b + **l > at)
        .map(|(&b, &l)| (b, l))
        .collect();
    if !overlapping.is_empty() {
        tracing::warn!(n = overlapping.len(), "native remap: a mapping over views still noted (cut)");
    }
    for (b, l) in overlapping {
        t.views.remove(&b);
        if b < at {
            t.views.insert(b, at - b);
        }
        if b + l > end {
            t.views.insert(end, b + l - end);
        }
    }
    t.views.insert(at, len);
    true
}

/// Unmaps `[from, to)` of the native view `(view, view_len)`: that part
/// becomes reserved again, what stays of the view stays mapped (read-write
/// again, as the runtime tells the guards of the whole view) and is noted as
/// views of their own. False if the helper refuses.
pub fn unmap(view: usize, view_len: usize, from: usize, to: usize) -> bool {
    let mut t = table_mut();
    let ops = t.ops();
    let end = view + view_len;
    let err = (ops.reserve)(from, to - from);
    if err != 0 {
        tracing::warn!(err, len = to - from, "native remap: unmapping physical pages refused");
        return false;
    }
    // What stays and was read-only by our hand is read-write again.
    for (a, b) in [(view, from), (to, end)] {
        if a < b && t.readonly.range(a / BLOCK..b.div_ceil(BLOCK)).next().is_some() {
            (ops.protect)(a, b - a, PROT_READ | PROT_WRITE);
        }
    }
    let blocks: Vec<usize> = t.readonly.range(view / BLOCK..end.div_ceil(BLOCK)).copied().collect();
    for b in blocks {
        t.readonly.remove(&b);
    }
    t.views.remove(&view);
    if view < from {
        t.views.insert(view, from - view);
    }
    if to < end {
        t.views.insert(to, end - to);
    }
    true
}

/// The views noted in `[from, to)` were let go of by the host (a release of
/// the reservation): they are forgotten, and so is the reservation there.
pub fn released(from: usize, to: usize) {
    if !on() {
        return;
    }
    let mut t = table_mut();
    let gone: Vec<usize> = t.views.range(from..to).map(|(&a, _)| a).collect();
    for a in gone {
        t.views.remove(&a);
    }
    let blocks: Vec<usize> = t.readonly.range(from / BLOCK..to.div_ceil(BLOCK)).copied().collect();
    for b in blocks {
        t.readonly.remove(&b);
    }
    // Reservations overlapping the range keep what lies outside it.
    let hit: Vec<(usize, usize)> = t
        .reserved
        .range(..to)
        .filter(|(_, end)| **end > from)
        .map(|(&s, &e)| (s, e))
        .collect();
    for (s, e) in hit {
        t.reserved.remove(&s);
        if s < from {
            t.reserved.insert(s, from);
        }
        if e > to {
            t.reserved.insert(to, e);
        }
    }
}

/// Changes the protection of blocks `[from, to)` (byte addresses) if they lie
/// in pool reservations: `Some(done)`, done only if every block is in a
/// native view (a reserved block cannot be protected, as on the host);
/// `None` for memory outside the pool, which the host protects.
pub(crate) fn protect(from: usize, to: usize, readonly: bool) -> Option<bool> {
    if !on() || from >= to {
        return None;
    }
    let mut t = table_mut();
    let in_pool = t.reservation(from).is_some() || t.reservation(to - 1).is_some();
    if !in_pool {
        return None;
    }
    if !t.all_mapped(from, to) {
        return Some(false);
    }
    let prot = if readonly { PROT_READ } else { PROT_READ | PROT_WRITE };
    if (t.ops().protect)(from, to - from, prot) != 0 {
        return Some(false);
    }
    for b in from / BLOCK..to.div_ceil(BLOCK) {
        if readonly {
            t.readonly.insert(b);
        } else {
            t.readonly.remove(&b);
        }
    }
    Some(true)
}

/// Diagnostics (`crate::readtrap`): makes the native-view blocks `[from, to)`
/// no-access (`None`) or gives them `Some(readonly)` back. Outside the pool:
/// `None`; else whether it was done. Making them no-access leaves the
/// table's read-only set as the guards left it (the trap gives that back).
#[cfg(feature = "diagnostics")]
pub(crate) fn trap_protect(from: usize, to: usize, give: Option<bool>) -> Option<bool> {
    if let Some(readonly) = give {
        return protect(from, to, readonly);
    }
    if !on() || from >= to {
        return None;
    }
    let t = table_mut();
    if t.reservation(from).is_none() && t.reservation(to - 1).is_none() {
        return None;
    }
    if !t.all_mapped(from, to) {
        return Some(false);
    }
    Some((t.ops().protect)(from, to - from, 0) == 0)
}

/// A write faulted at `at` and the guards did not take it: if `at` is in a
/// native view, read-only by our hand (the guards forgot the block at a
/// remapping a moment before its protection followed), it is made writable
/// again and true is returned (the write can go on). False for anything else.
/// (Only our guards make native views read-only: the host refuses the
/// title's own protection changes there.)
pub(crate) fn open_forgotten(at: usize) -> bool {
    if !on() {
        return false;
    }
    let mut t = table_mut();
    let block = at / BLOCK;
    if t.view(at).is_none() {
        return false;
    }
    t.readonly.remove(&block);
    // Always: a write that faulted must not fault again for ever.
    (t.ops().protect)(block * BLOCK, BLOCK, PROT_READ | PROT_WRITE) == 0
}

/// What `VirtualQuery` would say of `at` if the host knew of the native
/// views: `None` outside the pool reservations.
pub fn query(at: usize) -> Option<MEMORY_BASIC_INFORMATION> {
    if !on() {
        return None;
    }
    let t = table();
    let (start, end) = t.reservation(at)?;
    let page = at & !0xfff;
    // SAFETY: plain data.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    info.BaseAddress = page as *mut _;
    if let Some((base, len)) = t.view(at) {
        // To the end of the view, or of the blocks with this block's
        // protection.
        let ro = t.readonly.contains(&(at / BLOCK));
        let mut stop = base + len;
        let next_change = if ro {
            (at / BLOCK + 1..(base + len).div_ceil(BLOCK)).find(|b| !t.readonly.contains(b))
        } else {
            t.readonly.range(at / BLOCK + 1..(base + len).div_ceil(BLOCK)).next().copied()
        };
        if let Some(b) = next_change {
            stop = stop.min(b * BLOCK);
        }
        info.AllocationBase = base as *mut _;
        info.AllocationProtect = PAGE_READWRITE;
        info.RegionSize = stop - page;
        info.State = MEM_COMMIT;
        info.Protect = if ro { PAGE_READONLY } else { PAGE_READWRITE };
        info.Type = MEM_MAPPED;
    } else {
        let next_view = t.views.range(at..end).next().map_or(end, |(&a, _)| a);
        info.AllocationBase = start as *mut _;
        info.AllocationProtect = PAGE_NOACCESS;
        info.RegionSize = next_view - page;
        info.State = MEM_RESERVE;
        info.Protect = 0;
        info.Type = MEM_PRIVATE;
    }
    Some(info)
}

/// Whether `block` (a block number) lies in a pool reservation and no native
/// view: a placeholder, in which pages come to be only by the runtime's
/// mapping.
pub(crate) fn placeholder(block: usize) -> Option<bool> {
    if !on() {
        return None;
    }
    let t = table();
    let at = block * BLOCK;
    t.reservation(at)?;
    Some(t.view(at).is_none())
}

/// `VirtualProtect` of our own memory with the host's signature: blocks in
/// the pool reservations through the helper ([`protect`]; only read-only and
/// read-write are asked there, and the old protection is said as one of
/// them, that of the first block), elsewhere the host's.
///
/// # Safety
/// As the host's: `old` must be writable.
#[allow(non_snake_case)]
pub(crate) unsafe fn VirtualProtect(
    at: *const core::ffi::c_void,
    len: usize,
    prot: u32,
    old: *mut u32,
) -> windows_sys::core::BOOL {
    // Diagnostics: view blocks the read trap holds no-access keep that
    // protection; what is asked of them is what they get when opened.
    #[cfg(feature = "diagnostics")]
    if crate::readtrap::active()
        && let Some(done) = crate::readtrap::view_protect(at as usize, len, prot, old)
    {
        return done;
    }
    // SAFETY: the caller's arguments.
    unsafe { virtual_protect_host(at, len, prot, old) }
}

/// [`VirtualProtect`] without the read trap's look.
///
/// # Safety
/// As the host's: `old` must be writable.
pub(crate) unsafe fn virtual_protect_host(
    at: *const core::ffi::c_void,
    len: usize,
    prot: u32,
    old: *mut u32,
) -> windows_sys::core::BOOL {
    let from = at as usize;
    if on() && matches!(prot, PAGE_READONLY | PAGE_READWRITE) && len != 0 {
        let was = query(from).map(|info| info.Protect);
        if let Some(was) = was {
            return match protect(from & !(BLOCK - 1), (from + len).next_multiple_of(BLOCK), prot == PAGE_READONLY) {
                Some(true) => {
                    // SAFETY: the caller's out pointer.
                    unsafe { *old = if was == PAGE_READONLY { PAGE_READONLY } else { PAGE_READWRITE } };
                    1
                }
                _ => 0,
            };
        }
    }
    // SAFETY: the caller's arguments.
    unsafe { windows_sys::Win32::System::Memory::VirtualProtect(at, len, prot, old) }
}

/// `VirtualQuery` of our own memory with the host's signature, answered from
/// the table in the pool reservations ([`virtual_query`]).
///
/// # Safety
/// As the host's: `info` must hold `len` bytes.
#[allow(non_snake_case)]
pub(crate) unsafe fn VirtualQuery(at: *const core::ffi::c_void, info: *mut MEMORY_BASIC_INFORMATION, len: usize) -> usize {
    if len >= size_of::<MEMORY_BASIC_INFORMATION>()
        && !info.is_null()
        && let Some(answer) = query(at as usize)
    {
        // SAFETY: room checked above.
        unsafe { info.write(answer) };
        return size_of::<MEMORY_BASIC_INFORMATION>();
    }
    // SAFETY: the caller's arguments.
    unsafe { windows_sys::Win32::System::Memory::VirtualQuery(at, info, len) }
}
