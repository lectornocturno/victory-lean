//! What the capture keeps of title memory and descriptors (milestone 2):
//! the address space as the OS layer told it ([`Model`]: reservations,
//! sections, page mappings, the objects with memory of their own), the
//! start image written from it ([`write_image`]), and at each point of a
//! window the 4 KiB pages that changed since the last one, with bytes, and
//! the descriptor slots the title changed by CPU, decoded ([`point`]).
//!
//! Changes are found by content: a 64-bit hash per page, kept from the last
//! point. That sees every write (the title's, the kernel's, and what the card
//! wrote back since: the old core gives no way to tell those apart here),
//! with no help from the core's own write watching, which covers only the
//! memory it copies.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;

use super::slot::{Slot, SlotView};
use crate::object::This;

const K4: u64 = 4096;
const K64: u64 = 64 << 10;

/// Object kinds the capture keeps.
pub(super) const O_RESOURCE: u8 = 1;
pub(super) const O_HEAP: u8 = 2;
pub(super) const O_FENCE: u8 = 3;
pub(super) const O_DESCRIPTOR_HEAP: u8 = 4;

#[derive(Clone, Copy)]
struct Res {
    len: u64,
    kind: u32,
    protect: u32,
    flags: u64,
    placeholder: bool,
}

/// The address space as told, and the objects alive.
#[derive(Default, Clone)]
pub(super) struct Model {
    reservations: BTreeMap<u64, Res>,
    /// Page mappings: address → (bytes, section, offset).
    views: BTreeMap<u64, (u64, u64, u64)>,
    sections: BTreeMap<u64, u64>,
    pub(super) objects: HashMap<u64, u8>,
    /// Fences whose `GetGPUAddressX` is in the journal already.
    pub(super) fence_addresses: HashSet<u64>,
}

/// Removes `[at, at + len)` from `map` (start → (len, payload)); a cut entry
/// keeps its parts, `shift` moving the right part's payload.
fn cut<T: Copy>(map: &mut BTreeMap<u64, (u64, T)>, at: u64, len: u64, shift: impl Fn(T, u64) -> T) {
    let end = at.saturating_add(len);
    let hit: Vec<u64> = map
        .range(..end)
        .rev()
        .take_while(|(s, (l, _))| *s + *l > at || **s >= at)
        .filter(|(s, (l, _))| *s + *l > at)
        .map(|(s, _)| *s)
        .collect();
    for s in hit {
        let (l, t) = map.remove(&s).unwrap();
        if s < at {
            map.insert(s, (at - s, t));
        }
        if s + l > end {
            map.insert(end, (s + l - end, shift(t, end - s)));
        }
    }
}

impl Model {
    pub(super) fn note(&mut self, kind: u8, a: u64, b: u64, c: u64, d: u64) {
        use super::Note as N;
        const MEM_COMMIT: u32 = 0x1000;
        const MEM_RESERVE: u32 = 0x2000;
        const MEM_REPLACE_PLACEHOLDER: u32 = 0x4000;
        const MEM_RELEASE: u32 = 0x8000;
        const PAGES_64K: u32 = 0x2040_0000;
        match kind {
            k if k == N::Reserved as u8 => {
                let title_kind = c as u32;
                let protect = (c >> 32) as u32 & 0x7fff_ffff;
                let no_base = c >> 63 != 0;
                let new = (no_base || title_kind & MEM_RESERVE != 0) && title_kind & MEM_REPLACE_PLACEHOLDER == 0;
                let inside = self.reservations.range(..=a).next_back().is_some_and(|(s, r)| s + r.len >= a + b);
                if new && !inside {
                    let placeholder = title_kind & PAGES_64K == PAGES_64K && title_kind & MEM_COMMIT == 0;
                    self.reservations.insert(a, Res { len: b, kind: title_kind, protect, flags: d, placeholder });
                }
            }
            k if k == N::Released as u8 => {
                const PRESERVE: u32 = 0x2;
                const COALESCE: u32 = 0x1;
                let free_kind = c as u32;
                if free_kind & MEM_RELEASE != 0 && free_kind & (PRESERVE | COALESCE) == 0 {
                    let len = if b == 0 { self.reservations.get(&a).map_or(0, |r| r.len) } else { b };
                    let mut m: BTreeMap<u64, (u64, Res)> =
                        std::mem::take(&mut self.reservations).into_iter().map(|(s, r)| (s, (r.len, r))).collect();
                    cut(&mut m, a, len, |r, _| r);
                    self.reservations = m.into_iter().map(|(s, (l, mut r))| {
                        r.len = l;
                        (s, r)
                    }).collect();
                }
            }
            k if k == N::View as u8 => {
                self.unmap(a, b);
                self.views.insert(a, (b, c, d));
            }
            k if k == N::Unmapping as u8 => self.unmap(a, b),
            k if k == N::Section as u8 => {
                self.sections.insert(a, b);
            }
            k if k == N::SectionGone as u8 => {
                self.sections.remove(&a);
            }
            _ => {}
        }
    }

    /// Takes `[at, at + len)` out of the page mappings, in place (a run
    /// sees hundreds of thousands of them).
    fn unmap(&mut self, at: u64, len: u64) {
        let end = at.saturating_add(len);
        let mut hit = Vec::new();
        if let Some((&s, &(l, _, _))) = self.views.range(..at).next_back()
            && s + l > at
        {
            hit.push(s);
        }
        hit.extend(self.views.range(at..end).map(|(&s, _)| s));
        for s in hit {
            let (l, section, offset) = self.views.remove(&s).unwrap();
            if s < at {
                self.views.insert(s, (at - s, section, offset));
            }
            if s + l > end {
                self.views.insert(end, (s + l - end, section, offset + (end - s)));
            }
        }
    }
}

// ---- Memory queries ----

fn query(at: u64) -> Option<windows_sys::Win32::System::Memory::MEMORY_BASIC_INFORMATION> {
    if let Some(i) = crate::native::query(at as usize) {
        return Some(i);
    }
    // SAFETY: plain data out.
    let mut info: windows_sys::Win32::System::Memory::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: room for one answer.
    let n = unsafe {
        windows_sys::Win32::System::Memory::VirtualQuery(at as *const _, &mut info, size_of_val(&info))
    };
    (n != 0).then_some(info)
}

fn readable(protect: u32) -> bool {
    const PAGE_NOACCESS: u32 = 1;
    const PAGE_GUARD: u32 = 0x100;
    protect & 0xff != 0 && protect & 0xff != PAGE_NOACCESS && protect & PAGE_GUARD == 0
}

/// The committed, readable ranges of `[at, at + len)`: (start, bytes,
/// protection).
fn committed(at: u64, len: u64) -> Vec<(u64, u64, u32)> {
    const MEM_COMMIT: u32 = 0x1000;
    let end = at + len;
    let mut out: Vec<(u64, u64, u32)> = Vec::new();
    let mut p = at;
    while p < end {
        let Some(i) = query(p) else { break };
        let base = i.BaseAddress as u64;
        let stop = (base + i.RegionSize as u64).min(end).max(p + K4);
        if i.State == MEM_COMMIT && readable(i.Protect) {
            match out.last_mut() {
                Some(last) if last.0 + last.1 == p && last.2 == i.Protect => last.1 += stop - p,
                _ => out.push((p, stop - p, i.Protect)),
            }
        }
        p = stop;
    }
    out
}

// ---- Units: what is read ----

/// Up to sixteen 4 KiB pages read at once: where, how many, where they came
/// from, and the key of the first (the rest follow by 4 KiB).
#[derive(Clone, Copy)]
struct Unit {
    at: u64,
    pages: u8,
    origin: u8,
    key: u128,
}

/// The key of a page of a section: (section, offset), so that one page
/// shown in several places is one page.
fn section_key(section: u64, offset: u64) -> u128 {
    1u128 << 127 | u128::from(section) << 64 | u128::from(offset)
}

/// Joins sorted ranges; `minus` taken out of them.
fn ranges_minus(mut r: Vec<(u64, u64)>, minus: &[(u64, u64)]) -> Vec<(u64, u64)> {
    r.sort_unstable();
    let mut joined: Vec<(u64, u64)> = Vec::new();
    for (s, e) in r {
        match joined.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => joined.push((s, e)),
        }
    }
    let mut out = Vec::new();
    for (mut s, e) in joined {
        let from = s;
        for &(ms, me) in minus.iter().filter(|m| m.0 < e && m.1 > from) {
            if me <= s {
                continue;
            }
            if ms > s {
                out.push((s, ms));
            }
            s = s.max(me);
        }
        if s < e {
            out.push((s, e));
        }
    }
    out
}

/// What a point or the image reads, and the descriptor heaps.
pub(super) struct Layout {
    units: Vec<Unit>,
    committed: Vec<(u64, u64, u32)>,
    heaps: Vec<HeapInfo>,
}

#[derive(Clone, Copy)]
pub(super) struct HeapInfo {
    pub(super) object: u64,
    pub(super) kind: u32,
    pub(super) count: u32,
    pub(super) flags: u32,
    pub(super) increment: u32,
    pub(super) start: u64,
}

impl HeapInfo {
    fn end(&self) -> u64 {
        self.start + u64::from(self.count) * u64::from(self.increment)
    }
}

/// The 4 KiB pages descriptor heaps lie in, edge pages included: (start,
/// end), sorted.
pub(super) fn heap_pages(heaps: &[HeapInfo]) -> Vec<(u64, u64)> {
    let mut r: Vec<(u64, u64)> = heaps.iter().map(|h| (h.start / K4 * K4, h.end().next_multiple_of(K4))).filter(|r| r.0 < r.1).collect();
    r.sort_unstable();
    r
}

/// Whether `[from, to)` overlaps one of `ranges`.
pub(super) fn overlaps(ranges: &[(u64, u64)], from: u64, to: u64) -> bool {
    ranges.iter().any(|&(s, e)| s < to && from < e)
}

pub(super) fn heap_info(object: u64) -> HeapInfo {
    let (kind, count, flags, start) = crate::descriptor::heap(object as This).tcapture_info();
    let increment = crate::descriptor::increment_size(std::ptr::null(), kind);
    HeapInfo { object, kind, count, flags, increment, start }
}

/// What to read now (queries the host; quick, under the model's lock).
pub(super) fn layout(model: &Model) -> Layout {
    let mut heaps: Vec<HeapInfo> =
        model.objects.iter().filter(|(_, k)| **k == O_DESCRIPTOR_HEAP).map(|(&o, _)| heap_info(o)).collect();
    heaps.sort_by_key(|h| h.start);
    // Descriptor memory travels as slots only: no page that holds any of it
    // is read (edge pages included).
    let heap_pages = heap_pages(&heaps);
    let mut minus: Vec<(u64, u64)> = heap_pages.clone();
    let views: Vec<(u64, u64)> = model.views.iter().map(|(&a, &(l, _, _))| (a, a + l)).collect();
    minus.extend(views.iter().copied());
    minus.sort_unstable();
    let mut committed_all = Vec::new();
    let mut private = Vec::new();
    for (&at, r) in &model.reservations {
        if r.placeholder {
            continue;
        }
        for c in committed(at, r.len) {
            committed_all.push(c);
            private.push((c.0, c.0 + c.1));
        }
    }
    let mut objects = Vec::new();
    for (&o, &k) in &model.objects {
        let memory = match k {
            O_RESOURCE => crate::resource::tcapture_resource(o as This).1,
            O_HEAP => Some(crate::resource::tcapture_heap(o as This)),
            _ => None,
        };
        if let Some((at, len)) = memory.filter(|m| m.1 > 0) {
            let (s, e) = (at / K4 * K4, (at + len).next_multiple_of(K4));
            // Only what is readable (the title's allocator may hand out
            // anything).
            for c in committed(s, e - s) {
                objects.push((c.0, c.0 + c.1));
            }
        }
    }
    let private = ranges_minus(private, &minus);
    let mut minus_objects = minus.clone();
    minus_objects.extend(private.iter().copied());
    minus_objects.sort_unstable();
    let objects = ranges_minus(objects, &minus_objects);
    let mut units = Vec::new();
    for (origin, list) in [(super::read::ORIGIN_RESERVATION, &private), (super::read::ORIGIN_OBJECT, &objects)] {
        for &(s, e) in list {
            let mut p = s;
            while p < e {
                let stop = ((p / K64 + 1) * K64).min(e);
                units.push(Unit { at: p, pages: ((stop - p) / K4) as u8, origin, key: u128::from(p) });
                p = stop;
            }
        }
    }
    let mut seen: HashSet<u128> = HashSet::new();
    for (&at, &(len, section, offset)) in &model.views {
        let mut k = 0;
        while k < len {
            let n = (len - k).min(K64);
            let key = section_key(section, offset + k);
            if seen.insert(key) {
                // (Descriptor heaps placed in view memory: their pages left
                // out too.)
                let a = at + k;
                let mut page = 0;
                let pages = (n / K4).max(1);
                while page < pages {
                    let skip = |p: u64| overlaps(&heap_pages, a + p * K4, a + (p + 1) * K4);
                    if skip(page) {
                        page += 1;
                        continue;
                    }
                    let from = page;
                    while page < pages && !skip(page) {
                        page += 1;
                    }
                    units.push(Unit {
                        at: a + from * K4,
                        pages: (page - from) as u8,
                        origin: super::read::ORIGIN_VIEW,
                        key: key + u128::from(from * K4),
                    });
                }
            }
            k += n;
        }
    }
    Layout { units, committed: committed_all, heaps }
}

// ---- Reading and hashing ----

/// A page's hash: 0 for a page of zeros, never 0 otherwise.
fn hash_page(p: &[u8]) -> u64 {
    debug_assert_eq!(p.len(), K4 as usize);
    const K: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut h = [0x243f_6a88_85a3_08d3u64, 0x1319_8a2e_0370_7344, 0xa409_3822_299f_31d0, 0x082e_fa98_ec4e_6c89];
    let mut any = 0u64;
    for c in p.chunks_exact(32) {
        for k in 0..4 {
            let w = u64::from_le_bytes(c[k * 8..k * 8 + 8].try_into().unwrap());
            any |= w;
            h[k] = (h[k] ^ w).wrapping_mul(K).rotate_left(29);
        }
    }
    if any == 0 {
        return 0;
    }
    let mut x = h[0] ^ h[1].rotate_left(17) ^ h[2].rotate_left(31) ^ h[3].rotate_left(47);
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x | 1
}

/// A page that could not be read.
const UNREAD: u64 = u64::MAX;

/// Reads `u` into `buf` (its pages × 4 KiB); per page, its hash or
/// [`UNREAD`].
fn read_unit(u: &Unit, buf: &mut [u8]) -> [u64; 16] {
    let n = u.pages as usize * K4 as usize;
    let mut hashes = [UNREAD; 16];
    // SAFETY: a copy that fails instead of faulting.
    let whole = unsafe { crate::safecopy::copy(buf.as_mut_ptr(), u.at as *const u8, n) };
    for k in 0..u.pages as usize {
        let page = &mut buf[k * 4096..(k + 1) * 4096];
        // SAFETY: as above.
        if whole || unsafe { crate::safecopy::copy(page.as_mut_ptr(), (u.at + k as u64 * K4) as *const u8, 4096) } {
            hashes[k] = hash_page(page);
        }
    }
    hashes
}

fn workers() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 12)
}

/// One part of a scan for a worker of the pool: raw pointers into the
/// caller's data, which waits until every part is done ([`scan`]).
struct Part {
    units: *const Unit,
    len: usize,
    keep: *const (dyn Fn(&Unit, usize, u64) -> bool + Sync),
    out: *mut ([u64; 16], Vec<u8>),
    done: std::sync::Arc<(std::sync::Mutex<usize>, std::sync::Condvar)>,
}
// SAFETY: the caller keeps what the pointers name alive and untouched until
// the part reports done; parts write disjoint outputs.
unsafe impl Send for Part {}

/// The scan's threads, made once (a thread made while the title is held
/// would run the title's thread-attach code).
fn pool() -> &'static Vec<std::sync::Mutex<std::sync::mpsc::Sender<Part>>> {
    static POOL: std::sync::OnceLock<Vec<std::sync::Mutex<std::sync::mpsc::Sender<Part>>>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        (0..workers())
            .map(|k| {
                let (tx, rx) = std::sync::mpsc::channel::<Part>();
                std::thread::Builder::new()
                    .name(format!("victory-tcap-scan-{k}"))
                    .spawn(move || {
                        let mut buf = vec![0u8; K64 as usize];
                        while let Ok(p) = rx.recv() {
                            // SAFETY: see `Part`.
                            let (units, keep) = unsafe { (std::slice::from_raw_parts(p.units, p.len), &*p.keep) };
                            for (i, u) in units.iter().enumerate() {
                                let hashes = read_unit(u, &mut buf);
                                let mut bytes = Vec::new();
                                for k in 0..u.pages as usize {
                                    if hashes[k] != UNREAD && keep(u, k, hashes[k]) {
                                        bytes.extend_from_slice(&buf[k * 4096..(k + 1) * 4096]);
                                    }
                                }
                                // SAFETY: this part's own output slot.
                                unsafe { p.out.add(i).write((hashes, bytes)) };
                            }
                            let (lock, cv) = &*p.done;
                            *lock.lock().unwrap_or_else(|e| e.into_inner()) += 1;
                            cv.notify_all();
                        }
                    })
                    .expect("scan thread");
                std::sync::Mutex::new(tx)
            })
            .collect()
    })
}

/// Makes the scan's threads now, before the title is held.
pub(super) fn warm() {
    let _ = pool();
}

/// Reads `units` on the pool's threads; `keep(unit, hash, page)` says
/// whether a page's bytes are wanted. Per unit: its hashes, and the wanted
/// pages' bytes in order.
fn scan(units: &[Unit], keep: &(dyn Fn(&Unit, usize, u64) -> bool + Sync)) -> Vec<([u64; 16], Vec<u8>)> {
    let pool = pool();
    let mut out: Vec<([u64; 16], Vec<u8>)> = Vec::with_capacity(units.len());
    let per = units.len().div_ceil(pool.len()).max(1);
    let done = std::sync::Arc::new((std::sync::Mutex::new(0usize), std::sync::Condvar::new()));
    let mut parts = 0;
    // SAFETY: a `dyn` pointer of the caller's closure; it outlives the wait
    // below (lifetime erased only for the trip to the workers).
    let keep: *const (dyn Fn(&Unit, usize, u64) -> bool + Sync) = unsafe { std::mem::transmute(keep) };
    for (k, chunk) in units.chunks(per).enumerate() {
        let part = Part {
            units: chunk.as_ptr(),
            len: chunk.len(),
            keep,
            // SAFETY: inside `out`'s room; parts cover disjoint ranges.
            out: unsafe { out.as_mut_ptr().add(k * per) },
            done: done.clone(),
        };
        let _ = pool[k % pool.len()].lock().unwrap_or_else(|e| e.into_inner()).send(part);
        parts += 1;
    }
    let (lock, cv) = &*done;
    let mut n = lock.lock().unwrap_or_else(|e| e.into_inner());
    while *n < parts {
        n = cv.wait(n).unwrap_or_else(|e| e.into_inner());
    }
    drop(n);
    // SAFETY: every slot was written by its part.
    unsafe { out.set_len(units.len()) };
    out
}

// ---- Descriptor slots ----

/// What the slot at `handle` of a heap of type `kind` holds.
pub(super) fn decode_slot(handle: u64, kind: u32, raw: &[u8]) -> SlotView {
    use crate::descriptor::View;
    if raw.iter().all(|&b| b == 0) {
        return SlotView::Empty;
    }
    let mut first = [0u8; 16];
    let n = raw.len().min(16);
    first[..n].copy_from_slice(&raw[..n]);
    if kind == 2 || kind == 3 {
        if let Some(r) = crate::descriptor::rtv_record(handle) {
            return SlotView::RenderTarget { resource: r.resource as u64, desc: r.described() };
        }
        if let Some(r) = crate::descriptor::dsv_record(handle) {
            return SlotView::DepthStencil { resource: r.resource as u64, desc: r.described() };
        }
    }
    let Some([_, i, generation]) = crate::descriptor::record_at(handle) else {
        // No record of ours: the old core reads a null descriptor here.
        return SlotView::Null(first);
    };
    match crate::descriptor::view(handle) {
        Some(View::Constant(address, size)) => SlotView::Constant { address, size },
        Some(View::Shader(r, d)) => SlotView::Shader { resource: r as u64, desc: d },
        Some(View::Unordered(r, c, d)) => SlotView::Unordered { resource: r as u64, counter: c as u64, desc: d },
        Some(View::Sampler(d)) => SlotView::Sampler(d),
        Some(View::ConsoleSampler(d)) => SlotView::ConsoleSampler(d),
        Some(View::Placed(unordered, resource, desc)) => SlotView::Placed { unordered, resource, desc },
        // An entry given to another view since (its resource released).
        None if generation >> 30 == 0 => SlotView::Stale { entry: i, generation },
        None => SlotView::Unknown(first),
    }
}

/// Whether slot bytes begin with a record tag of the old core's.
fn is_record(b: &[u8]) -> bool {
    b.len() >= 4 && matches!(&b[..4], b"vVIE" | b"vRTV" | b"vDSV") || b.iter().all(|&x| x == 0)
}

/// Bytes of a slot the decode looks at (whole records).
fn slot_bytes(h: &HeapInfo) -> usize {
    (h.increment as usize).min(if h.kind == 2 || h.kind == 3 { 48 } else { 16 })
}

/// A heap's memory now (safely copied); `None` if it cannot be read.
fn heap_bytes(h: &HeapInfo) -> Option<Vec<u8>> {
    let len = (h.end() - h.start) as usize;
    let mut b = vec![0u8; len];
    // SAFETY: a copy that fails instead of faulting.
    unsafe { crate::safecopy::copy(b.as_mut_ptr(), h.start as *const u8, len) }.then_some(b)
}

// ---- Other data in descriptor heap pages ----

/// Bytes of a piece of heap page data (records and other data are told
/// apart piece by piece).
const PIECE: usize = 16;

/// The pages descriptor heaps lie in, as the title's other data sees them:
/// the title keeps constants and small buffers in the memory of its view
/// heap, between the descriptors and in what a descriptor leaves of its
/// slot, and the pages' edges hold whatever lies beside a heap. Per joined
/// page range: its start, its bytes with the old core's records zeroed,
/// and which pieces are (part of) a record. `None` for a range that cannot
/// be read.
fn heap_page_data(heaps: &[HeapInfo]) -> Vec<(u64, Option<(Vec<u8>, Vec<bool>)>)> {
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for r in heap_pages(heaps) {
        match ranges.last_mut() {
            Some(last) if r.0 <= last.1 => last.1 = last.1.max(r.1),
            _ => ranges.push(r),
        }
    }
    ranges
        .into_iter()
        .map(|(s, e)| {
            let len = (e - s) as usize;
            let mut b = vec![0u8; len];
            // SAFETY (both): copies that fail instead of faulting.
            if !unsafe { crate::safecopy::copy(b.as_mut_ptr(), s as *const u8, len) } {
                // Page by page: a page that cannot be read stays zero.
                let mut any = false;
                for k in (0..len).step_by(K4 as usize) {
                    any |= unsafe { crate::safecopy::copy(b[k..].as_mut_ptr(), (s as usize + k) as *const u8, K4 as usize) };
                }
                if !any {
                    return (s, None);
                }
            }
            let mut record = vec![false; len / PIECE];
            for h in heaps.iter().filter(|h| h.start >= s && h.end() <= e) {
                let step = h.increment as usize;
                let look = slot_bytes(h);
                for k in 0..h.count as usize {
                    let at = (h.start - s) as usize + k * step;
                    if matches!(&b[at..at + 4], b"vVIE" | b"vRTV" | b"vDSV") {
                        b[at..at + look].fill(0);
                        record[at / PIECE..(at + look).div_ceil(PIECE)].fill(true);
                    }
                }
            }
            (s, Some((b, record)))
        })
        .collect()
}

/// The runs of heap page data that differ from `before` (nothing seen: all
/// that is not zero), cut at the heaps' ends so that a run lies in one
/// heap or in none; `seen` is brought up to date.
fn heap_data_runs(heaps: &[HeapInfo], seen: &mut HashMap<u64, Vec<u8>>) -> Vec<(u64, Vec<u8>)> {
    let mut cuts: Vec<u64> = heaps.iter().flat_map(|h| [h.start, h.end()]).collect();
    cuts.sort_unstable();
    let mut runs: Vec<(u64, Vec<u8>)> = Vec::new();
    for (start, data) in heap_page_data(heaps) {
        let Some((now, record)) = data else { continue };
        let before = seen.get(&start).filter(|b| b.len() == now.len());
        let mut open = false;
        for (i, piece) in now.chunks_exact(PIECE).enumerate() {
            let at = start + (i * PIECE) as u64;
            let changed = !record[i]
                && match before {
                    Some(b) => b[i * PIECE..(i + 1) * PIECE] != *piece,
                    None => piece.iter().any(|&x| x != 0),
                };
            if !changed {
                open = false;
                continue;
            }
            // (A cut inside a piece: a heap not on 16 bytes; the piece goes
            // with the run it starts in.)
            if open && cuts.binary_search(&at).is_err() {
                runs.last_mut().unwrap().1.extend_from_slice(piece);
            } else {
                runs.push((at, piece.to_vec()));
                open = true;
            }
        }
        seen.insert(start, now);
    }
    runs
}

// ---- The diff state ----

/// What the last point saw.
#[derive(Default)]
pub(super) struct Seen {
    /// Page key → hash.
    hashes: HashMap<u128, u64>,
    /// Descriptor heap → its memory as last seen.
    shadows: HashMap<u64, Vec<u8>>,
    heaps: Vec<HeapInfo>,
    /// Heap page range → its other data as last seen (`heap_page_data`).
    heap_data: HashMap<u64, Vec<u8>>,
}

impl Seen {
    /// A create-view or copy call wrote the slots at `handles` through the
    /// core: in the window it is in the record stream, so the next point
    /// does not carry it again.
    pub(super) fn api_wrote(&mut self, handles: &[u64]) {
        for &handle in handles {
            let Some(h) = self.heaps.iter().find(|h| handle >= h.start && handle < h.end()) else { continue };
            let Some(shadow) = self.shadows.get_mut(&h.object) else { continue };
            let at = (handle - h.start) as usize;
            let n = (h.increment as usize).min(shadow.len().saturating_sub(at));
            // SAFETY: a copy that fails instead of faulting.
            let _ = unsafe { crate::safecopy::copy(shadow[at..].as_mut_ptr(), handle as *const u8, n) };
        }
    }
}

// ---- The start image ----

/// Totals of an image, for the log and the window summary.
#[derive(Default, Clone, Copy)]
pub(super) struct ImageStats {
    pub(super) bytes: u64,
    pub(super) stored: u64,
    pub(super) spanned: u64,
    pub(super) slots: u64,
    pub(super) unknown_slots: u64,
    /// Other data in heap pages: runs, bytes.
    pub(super) heap_data: (u64, u64),
    pub(super) unread_pages: u64,
    pub(super) flush: super::flush::FlushStats,
}

pub(super) struct ImageFile {
    w: std::io::BufWriter<std::fs::File>,
    bytes: u64,
}

impl ImageFile {
    pub(super) fn chunk(&mut self, tag: u32, body: &[u8]) -> std::io::Result<()> {
        self.w.write_all(&tag.to_le_bytes())?;
        self.w.write_all(&(body.len() as u64).to_le_bytes())?;
        self.w.write_all(body)?;
        self.bytes += 12 + body.len() as u64;
        Ok(())
    }
}

/// What the start point was like, for the info chunk.
pub(super) struct StartInfo {
    pub(super) window: u32,
    pub(super) core_frame: u64,
    pub(super) time_ns: u64,
    pub(super) idle: bool,
    pub(super) rounds: u32,
    pub(super) queued: u64,
}


/// Writes `image-<window>.bin` from what title memory holds now, and makes
/// it the last point seen. Title memory must not be remapped meanwhile
/// (the caller holds [`crate::watch::title_memory_reading`]).
pub(super) fn write_image(
    path: &std::path::Path,
    model: &Model,
    seen: &mut Seen,
    info: &StartInfo,
    began: std::time::Instant,
) -> std::io::Result<ImageStats> {
    use super::read::*;
    let file = std::fs::File::create(path)?;
    let mut f = ImageFile { w: std::io::BufWriter::with_capacity(16 << 20, file), bytes: 0 };
    f.w.write_all(super::IMAGE_MAGIC)?;
    f.w.write_all(&1u32.to_le_bytes())?;
    f.bytes = 12;
    let lay = layout(model);
    let mut stats = ImageStats::default();

    let mut b = Vec::new();
    b.extend_from_slice(&(model.reservations.len() as u32).to_le_bytes());
    for (&at, r) in &model.reservations {
        b.extend_from_slice(&at.to_le_bytes());
        b.extend_from_slice(&r.len.to_le_bytes());
        b.extend_from_slice(&r.kind.to_le_bytes());
        b.extend_from_slice(&r.protect.to_le_bytes());
        b.extend_from_slice(&r.flags.to_le_bytes());
        b.push(u8::from(r.placeholder));
    }
    f.chunk(C_RESERVATIONS, &b)?;
    b.clear();
    b.extend_from_slice(&(lay.committed.len() as u32).to_le_bytes());
    for &(at, len, protect) in &lay.committed {
        b.extend_from_slice(&at.to_le_bytes());
        b.extend_from_slice(&len.to_le_bytes());
        b.extend_from_slice(&protect.to_le_bytes());
    }
    f.chunk(C_COMMITTED, &b)?;
    b.clear();
    b.extend_from_slice(&(model.sections.len() as u32).to_le_bytes());
    for (&id, &bytes) in &model.sections {
        b.extend_from_slice(&id.to_le_bytes());
        b.extend_from_slice(&bytes.to_le_bytes());
    }
    f.chunk(C_SECTIONS, &b)?;
    b.clear();
    b.extend_from_slice(&(model.views.len() as u32).to_le_bytes());
    for (&at, &(len, section, offset)) in &model.views {
        for v in [at, len, section, offset] {
            b.extend_from_slice(&v.to_le_bytes());
        }
    }
    f.chunk(C_VIEWS, &b)?;

    // Descriptor heaps and their slots.
    b.clear();
    b.extend_from_slice(&(lay.heaps.len() as u32).to_le_bytes());
    for h in &lay.heaps {
        b.extend_from_slice(&h.object.to_le_bytes());
        for v in [h.kind, h.count, h.flags, h.increment] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&h.start.to_le_bytes());
    }
    f.chunk(C_HEAPS, &b)?;
    seen.shadows.clear();
    seen.heaps = lay.heaps.clone();
    let mut slots = Vec::new();
    let mut n = 0u32;
    for h in &lay.heaps {
        let Some(mem) = heap_bytes(h) else { continue };
        let step = h.increment as usize;
        let look = slot_bytes(h);
        for k in 0..h.count as usize {
            let raw = &mem[k * step..k * step + look];
            if raw.iter().all(|&x| x == 0) {
                continue;
            }
            let handle = h.start + (k * step) as u64;
            let view = decode_slot(handle, h.kind, raw);
            if matches!(view, SlotView::Unknown(_)) {
                stats.unknown_slots += 1;
            }
            Slot { handle, view }.encode(&mut slots);
            n += 1;
        }
        seen.shadows.insert(h.object, mem);
    }
    stats.slots = u64::from(n);
    b.clear();
    b.extend_from_slice(&n.to_le_bytes());
    b.extend_from_slice(&slots);
    f.chunk(C_SLOTS, &b)?;
    drop(slots);
    // What else the heaps' pages hold (after the slots: the player writes
    // it over what its slot writes left).
    seen.heap_data.clear();
    let data = heap_data_runs(&lay.heaps, &mut seen.heap_data);
    b.clear();
    b.extend_from_slice(&(data.len() as u32).to_le_bytes());
    for (at, bytes) in &data {
        b.extend_from_slice(&at.to_le_bytes());
        b.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        b.extend_from_slice(bytes);
        stats.heap_data.1 += bytes.len() as u64;
    }
    stats.heap_data.0 = data.len() as u64;
    f.chunk(C_HEAP_DATA, &b)?;
    drop(data);

    // Fences and objects with memory.
    b.clear();
    let fences: Vec<u64> = model.objects.iter().filter(|(_, k)| **k == O_FENCE).map(|(&o, _)| o).collect();
    b.extend_from_slice(&(fences.len() as u32).to_le_bytes());
    for &o in &fences {
        b.extend_from_slice(&o.to_le_bytes());
        b.extend_from_slice(&crate::fence::value_address(o as This).to_le_bytes());
        b.extend_from_slice(&crate::fence::completed(o as This).to_le_bytes());
    }
    f.chunk(C_FENCES, &b)?;
    b.clear();
    let objects: Vec<(u64, u8)> =
        model.objects.iter().filter(|(_, k)| matches!(**k, O_RESOURCE | O_HEAP)).map(|(&o, &k)| (o, k)).collect();
    b.extend_from_slice(&(objects.len() as u32).to_le_bytes());
    for &(o, k) in &objects {
        let (address, bytes) = if k == O_RESOURCE {
            let (a, m) = crate::resource::tcapture_resource(o as This);
            (a, m.map_or(0, |m| m.1))
        } else {
            crate::resource::tcapture_heap(o as This)
        };
        b.extend_from_slice(&o.to_le_bytes());
        b.push(if k == O_RESOURCE { OBJ_RESOURCE } else { OBJ_HEAP });
        b.extend_from_slice(&address.to_le_bytes());
        b.extend_from_slice(&bytes.to_le_bytes());
    }
    f.chunk(C_OBJECTS, &b)?;

    // Memory, in batches of units read on several threads.
    seen.hashes.clear();
    let mut skipped: Vec<(u64, u64)> = Vec::new();
    const BATCH: usize = 4096;
    for batch in lay.units.chunks(BATCH) {
        let read = scan(batch, &|_, _, h| h != 0);
        // Chunks: runs of units that follow each other, of one origin.
        let mut i = 0;
        while i < batch.len() {
            let mut j = i + 1;
            let mut pages = u32::from(batch[i].pages);
            while j < batch.len()
                && batch[j].origin == batch[i].origin
                && batch[j].at == batch[j - 1].at + u64::from(batch[j - 1].pages) * K4
                && pages + u32::from(batch[j].pages) <= 16384
            {
                pages += u32::from(batch[j].pages);
                j += 1;
            }
            let mut bitmap = vec![0u8; (pages as usize).div_ceil(8)];
            let mut data_len = 0usize;
            let mut page = 0usize;
            for (u, (hashes, bytes)) in batch[i..j].iter().zip(&read[i..j]) {
                for k in 0..u.pages as usize {
                    let h = hashes[k];
                    let key = u.key + u128::from(k as u64 * K4);
                    if h == UNREAD {
                        stats.unread_pages += 1;
                        let at = u.at + k as u64 * K4;
                        match skipped.last_mut() {
                            Some(last) if last.0 + last.1 == at => last.1 += K4,
                            _ => skipped.push((at, K4)),
                        }
                    } else {
                        seen.hashes.insert(key, h);
                        if h != 0 {
                            bitmap[page / 8] |= 1 << (page % 8);
                        }
                    }
                    page += 1;
                }
                data_len += bytes.len();
            }
            let mut head = Vec::with_capacity(13 + bitmap.len());
            head.extend_from_slice(&batch[i].at.to_le_bytes());
            head.extend_from_slice(&pages.to_le_bytes());
            head.push(batch[i].origin);
            head.extend_from_slice(&bitmap);
            let len = (head.len() + data_len) as u64;
            f.w.write_all(&C_MEMORY.to_le_bytes())?;
            f.w.write_all(&len.to_le_bytes())?;
            f.w.write_all(&head)?;
            for (_, bytes) in &read[i..j] {
                f.w.write_all(bytes)?;
            }
            f.bytes += 12 + len;
            stats.stored += data_len as u64;
            stats.spanned += u64::from(pages) * K4;
            i = j;
        }
    }
    // Milestone 3: what the card produced in earlier frames, from the old
    // core's host copies, after title memory (it overrides it).
    stats.flush = super::flush::write(&mut f, model)?;
    b.clear();
    b.extend_from_slice(&(skipped.len() as u32).to_le_bytes());
    for (at, len) in &skipped {
        b.extend_from_slice(&at.to_le_bytes());
        b.extend_from_slice(&len.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
    }
    f.chunk(C_SKIPPED, &b)?;
    b.clear();
    b.extend_from_slice(&info.window.to_le_bytes());
    b.extend_from_slice(&info.core_frame.to_le_bytes());
    b.extend_from_slice(&info.time_ns.to_le_bytes());
    b.extend_from_slice(&(began.elapsed().as_micros() as u64).to_le_bytes());
    b.push(u8::from(info.idle));
    b.extend_from_slice(&info.rounds.to_le_bytes());
    b.extend_from_slice(&info.queued.to_le_bytes());
    f.chunk(C_INFO, &b)?;
    f.chunk(C_END, &[])?;
    f.w.flush()?;
    stats.bytes = f.bytes;
    Ok(stats)
}

// ---- A point of the window ----

/// What a point found.
pub(super) struct Point {
    /// (address, bytes) runs of changed pages.
    pub(super) runs: Vec<(u64, Vec<u8>)>,
    pub(super) slots: Vec<Slot>,
    /// (address, bytes) runs of other data in heap pages that changed.
    pub(super) heap_data: Vec<(u64, Vec<u8>)>,
    pub(super) unknown_slots: u64,
    pub(super) us: u64,
}

/// The pages and slots that changed since the last point (or the image).
pub(super) fn point(lay: Layout, seen: &mut Seen) -> Point {
    let began = std::time::Instant::now();
    let hashes = &seen.hashes;
    let read = scan(&lay.units, &|u, k, h| {
        let key = u.key + u128::from(k as u64 * K4);
        hashes.get(&key).copied().unwrap_or(0) != h
    });
    let mut changed: Vec<(u64, &[u8])> = Vec::new();
    let mut updates = Vec::new();
    for (u, (hs, bytes)) in lay.units.iter().zip(&read) {
        let mut at = 0;
        for k in 0..u.pages as usize {
            let h = hs[k];
            if h == UNREAD {
                continue;
            }
            let key = u.key + u128::from(k as u64 * K4);
            if seen.hashes.get(&key).copied().unwrap_or(0) != h {
                changed.push((u.at + k as u64 * K4, &bytes[at..at + 4096]));
                updates.push((key, h));
                at += 4096;
            }
        }
    }
    changed.sort_unstable_by_key(|c| c.0);
    let mut runs: Vec<(u64, Vec<u8>)> = Vec::new();
    for (at, page) in changed {
        match runs.last_mut() {
            Some(last) if last.0 + last.1.len() as u64 == at => last.1.extend_from_slice(page),
            _ => runs.push((at, page.to_vec())),
        }
    }
    drop(read);
    for (key, h) in updates {
        seen.hashes.insert(key, h);
    }
    // Descriptor slots changed by the title's CPU.
    let mut slots = Vec::new();
    let mut unknown_slots = 0;
    for h in &lay.heaps {
        let Some(now) = heap_bytes(h) else { continue };
        let step = h.increment as usize;
        let look = slot_bytes(h);
        let before = seen.shadows.entry(h.object).or_insert_with(|| vec![0; now.len()]);
        if before.len() != now.len() {
            *before = vec![0; now.len()];
        }
        if before[..] == now[..] {
            continue;
        }
        for k in 0..h.count as usize {
            let r = k * step..k * step + look;
            if before[r.clone()] != now[r.clone()] {
                let handle = h.start + (k * step) as u64;
                let view = decode_slot(handle, h.kind, &now[r.clone()]);
                // Other data changing in heap memory: null before and after.
                if matches!(view, SlotView::Null(_)) && !is_record(&before[r]) {
                    continue;
                }
                if matches!(view, SlotView::Unknown(_)) {
                    unknown_slots += 1;
                }
                slots.push(Slot { handle, view });
            }
        }
        *before = now;
    }
    let heap_data = heap_data_runs(&lay.heaps, &mut seen.heap_data);
    seen.heaps = lay.heaps;
    Point { runs, slots, heap_data, unknown_slots, us: began.elapsed().as_micros() as u64 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_keep_both_sides() {
        let mut m: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
        m.insert(0x1000, (0x4000, 100));
        cut(&mut m, 0x2000, 0x1000, |o, by| o + by);
        let v: Vec<_> = m.into_iter().collect();
        assert_eq!(v, vec![(0x1000, (0x1000, 100)), (0x3000, (0x2000, 100 + 0x2000))]);
    }

    #[test]
    fn heap_pages_take_edge_pages_whole() {
        let h = HeapInfo { object: 1, kind: 0, count: 3, flags: 0, increment: 32, start: 0x1fe0 };
        let pages = heap_pages(&[h]);
        assert_eq!(pages, vec![(0x1000, 0x3000)]);
        assert!(overlaps(&pages, 0x1000, 0x2000) && overlaps(&pages, 0x2000, 0x3000) && !overlaps(&pages, 0x3000, 0x4000));
    }

    #[test]
    fn ranges_join_and_lose_what_is_taken_out() {
        let r = ranges_minus(vec![(0, 10), (5, 20), (30, 40)], &[(8, 12), (35, 50)]);
        assert_eq!(r, vec![(0, 8), (12, 20), (30, 35)]);
    }

    #[test]
    fn zero_pages_hash_to_zero_and_others_do_not() {
        let mut p = vec![0u8; 4096];
        assert_eq!(hash_page(&p), 0);
        p[4095] = 1;
        let a = hash_page(&p);
        assert_ne!(a, 0);
        p[4095] = 2;
        assert_ne!(hash_page(&p), a);
    }
}
