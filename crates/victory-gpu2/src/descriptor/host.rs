//! The host heap behind a title heap that shaders read: the same slot
//! order (translated shaders index heaps directly at the title's positions),
//! every slot made from the record the title slot holds, the strides table,
//! and the host objects each slot keeps alive.
//!
//! There are **no dynamic slots**: no per-draw tables exist in the new core
//! (`budget::Counter::PerDrawObjects`), so every host slot is a title slot,
//! up to the null slot at the end that shaders clamp view indices to.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;

use super::book::{Book, HostWrite, Session};
pub(crate) use super::book::{HIT, KINDS, TEXTURE_HIT, MAKE_NS, NONE, NONE_KEY0, NONE_STALE, NONE_WRONG_KIND, NULL_ALREADY, NULL_HIT, UNMIRRORED_HITS};
use super::make::{self, Made};
use super::plan::{self, ObjectInfo, Plan};
use super::record;
use super::round;

/// The host's limit for shader-visible view heaps on resource binding tiers
/// 1 and 2 (NVIDIA here); hosts that take more get [`UNCAPPED_VIEWS`].
const PORTABLE_VIEWS: u32 = 1_000_000;
/// Every host view heap's size where the host takes more than
/// [`PORTABLE_VIEWS`]: the title's heap (a little over a million) fits.
const UNCAPPED_VIEWS: u32 = 1 << 21;
/// Sampler heaps: shaders clamp sampler indices to 2,047.
const SAMPLER_SLOTS: u32 = 2048;

/// Picks, once, the null slot at the end of every host view heap and tells
/// the translator (`set_view_heap_limit`): a shader keeps the limit it was
/// translated with, so this runs at device creation, before any pipeline.
/// Every host clamps (an index past a heap's end hung NVIDIA and removed
/// the device on AMD; old core `probe_view_limit`). No raw twins in the new
/// core: on this host they never fit (a 2^22 heap is refused), and the old
/// core runs without them here too.
pub(crate) fn probe_view_limit(device: &ID3D12Device) -> u32 {
    static LIMIT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        // SAFETY: plain heap creation; released at once.
        let fits = |count: u32| unsafe {
            device
                .CreateDescriptorHeap::<ID3D12DescriptorHeap>(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: count,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .is_ok()
        };
        // The most this host takes (D2: a search, not two tries; the RTX 4070 Ti under vkd3d-proton
        // takes 1,041,451, the `heaplimit` proof), at least the portable count.
        let views = if fits(UNCAPPED_VIEWS) {
            UNCAPPED_VIEWS
        } else if !fits(PORTABLE_VIEWS) {
            PORTABLE_VIEWS
        } else {
            let (mut lo, mut hi) = (PORTABLE_VIEWS, UNCAPPED_VIEWS);
            while hi - lo > 1 {
                let mid = lo + (hi - lo) / 2;
                if fits(mid) { lo = mid } else { hi = mid }
            }
            lo
        };
        victory_shader::emit::set_view_heap_limit(views - 1);
        // The title slots the host heap holds are those below M3's run of
        // by-address views, which sits just below the null slot (I1: the
        // fold's room, so its identity piece and sink stay below the run).
        let run = crate::memory::address::run(crate::memory::configured_capacity());
        super::fold::init(views, views.saturating_sub(1 + run));
        tracing::info!(views, "host view heaps hold {views} views; view indices clamp to the null slot at the end");
        views
    })
}

/// Shards of the kept objects.
const KEPT: usize = 64;

/// The CPU handles a title slot's view is written to (`HostHeap::ats`): its
/// host slot's, and a fold's twin (N2). No allocation.
struct Ats([D3D12_CPU_DESCRIPTOR_HANDLE; 2], usize);

impl std::ops::Deref for Ats {
    type Target = [D3D12_CPU_DESCRIPTOR_HANDLE];
    fn deref(&self) -> &[D3D12_CPU_DESCRIPTOR_HANDLE] {
        &self.0[..self.1]
    }
}

pub(crate) struct HostHeap {
    pub heap: ID3D12DescriptorHeap,
    cpu: usize,
    pub gpu: u64,
    step: u32,
    /// Title slots the heap keeps books for: the title's, when it is
    /// folded; else those that have host slots (fewer than the title's when
    /// the host caps the heap: the rest read the null slot).
    pub count: u32,
    /// The fold of this heap's title slots into its host slots (D2,
    /// `super::fold`): the bookkeeping is by title slot, and every host write
    /// goes to [`HostHeap::host_slot`]. None: title slot = host slot.
    fold: Option<victory_shader::emit::HeapFold>,
    sampler: bool,
    /// The slots' bookkeeping (what each was made from and shows, the slot
    /// sets, the key cache's table): `HostHeap` derefs to it.
    book: Book,
    /// View heaps: the bytes per element of the buffer view at each slot,
    /// for shaders that pick buffers by a computed index
    /// (`victory_shader::emit::SLOT_STRIDES`): an upload buffer of
    /// `SLOT_STRIDES_COUNT` dwords, its card address and its mapping.
    strides: Option<(ID3D12Resource, u64, usize)>,
    /// The host texture each slot shows: its serial and a weak reference,
    /// **not** the texture (2.5's budget policy lets idle ones go, and
    /// [`HostHeap::evict_textures`] writes their slots null).
    kept: Box<[Mutex<crate::texture::policy::Book<Shown>>]>,
    /// The locatable epoch (`memory::locatable_epoch`) the unmirrored slots
    /// were last retried at: they are retried only when it has moved.
    retried_at: AtomicU64,
    /// Slots null until a filled texture's first upload is recorded, by
    /// the texture's serial (taken by [`HostHeap::take_waiting`]).
    /// C8: and slots of written textures not named yet, by wait id.
    upload_wait: Mutex<crate::texture::policy::Waits>,
    /// Descriptors by record key (`super::fast`).
    fast: Option<super::fast::Fast>,
    /// The typed null block ([`Nulls`]); none: nulls are made in place.
    nulls: Option<Nulls>,
    /// View heaps: the first slot of the run of title memory by address
    /// (`USER_MEMORY_BASE`), if its views are made.
    pub memory_base: Option<u32>,
}

// SAFETY: D3D12 objects are free-threaded; the strides mapping is written
// one aligned dword at a time.
unsafe impl Send for HostHeap {}
unsafe impl Sync for HostHeap {}

impl std::ops::Deref for HostHeap {
    type Target = Book;
    fn deref(&self) -> &Book {
        &self.book
    }
}

/// The host writes of a make of `host`'s slots, on `device`.
struct Writes<'a> {
    host: &'a HostHeap,
    device: &'a ID3D12Device,
}

impl HostWrite for Writes<'_> {
    fn copy(&self, to: u32, from: u32) {
        if let Some(fast) = &self.host.fast {
            for &at in self.host.ats(to).iter() {
                fast.copy(self.device, at, from);
            }
        }
    }
    fn null(&self, to: u32, kind: round::NullKind) {
        for &at in self.host.ats(to).iter() {
            match &self.host.nulls {
                // SAFETY: a slot of the null block (a CPU-side heap of ours, made
                // once and never written again) to a slot of the host heap.
                Some(nulls) => unsafe { self.device.CopyDescriptorsSimple(1, at, nulls.at(kind), nulls.kind) },
                None => make::null_of(self.device, kind, at),
            }
        }
    }
    fn stride(&self, to: u32, word: u32) {
        self.host.write_stride(to, word);
    }
    // shortcut: a slot shows a texture without holding it, and this touch
    // (a view asked for again, or seen again in a dirty tile) is all that
    // keeps the texture off the budget policy: a view the title wrote once
    // and never asks for again loses its texture when over the line (T3: to
    // a small copy of its smallest levels, which the slot then shows; ledger).
    fn touch(&self, index: u32) {
        if let Some(t) = self.host.kept[index as usize % KEPT].lock().unwrap_or_else(|e| e.into_inner()).payload(index).and_then(|s| s.weak.upgrade()) {
            t.touch_coarse();
        }
    }
    fn unkeep(&self, index: u32) {
        self.host.keep(index, None, (false, 0));
    }
    fn show_texture(&self, to: u32, from: u32, key: u64, mark: round::TextureMark) -> bool {
        let Some(fast) = &self.host.fast else { return false };
        // A record of a released resource object (copied on by the title)
        // names no view any more: the plan path makes its null, as before
        // texture views were cached. (A texture view kept here would keep
        // its texture alive through the touch below.)
        if record::gone_for_good(key) {
            return false;
        }
        // The texture as 2.5 holds it now: none once it was let go (its
        // serial leaves the registry with it; one made again has another).
        // Held until the slot keeps its serial.
        let Some(t) = crate::texture::by_serial(crate::resource::HostResource(mark.serial)) else { return false };
        for &at in self.host.ats(to).iter() {
            fast.copy(self.device, at, from);
        }
        t.touch();
        self.host.keep(to, Some(t), (mark.unordered, mark.dimension));
        true
    }
}

/// The typed null block of a host heap: one null descriptor of every kind
/// the sync writes there (`round::NullKind`: texture views by dimension,
/// unordered texture views, buffer views, unordered buffer views, constant
/// buffer views; the plain sampler in a sampler heap), made once in a
/// CPU-side heap and only copied from afterwards (no lock, no hash, no
/// cache look-up for a null).
struct Nulls {
    _heap: ID3D12DescriptorHeap,
    cpu: usize,
    step: usize,
    kind: D3D12_DESCRIPTOR_HEAP_TYPE,
}

impl Nulls {
    fn new(device: &ID3D12Device, sampler: bool) -> Option<Nulls> {
        let kind = if sampler { D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER } else { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV };
        let kinds = if sampler { vec![round::NullKind::Sampler] } else { round::NullKind::views() };
        // SAFETY: plain heap creation (CPU-side).
        let heap: ID3D12DescriptorHeap = unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: kind, NumDescriptors: kinds.len() as u32, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE, NodeMask: 0 })
        }
        .ok()?;
        // SAFETY: a live heap.
        let (cpu, step) = unsafe { (heap.GetCPUDescriptorHandleForHeapStart().ptr, device.GetDescriptorHandleIncrementSize(kind) as usize) };
        let nulls = Nulls { _heap: heap, cpu, step, kind };
        for k in kinds {
            make::null_of(device, k, nulls.at(k));
        }
        Some(nulls)
    }

    fn at(&self, kind: round::NullKind) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.cpu + kind.index() * self.step }
    }
}

/// Host textures let go (evicted), held until every batch sent before they
/// were let go has landed (the card may still read them in a list in flight):
/// the host value that lands them (`line::order::sent` + 1), object.
static RETIRED: Mutex<Vec<(u64, super::texture::Kept)>> = Mutex::new(Vec::new());

pub(crate) fn retire(t: super::texture::Kept) {
    let sent = crate::line::order::sent();
    // Nothing sent on the line yet (the harness, the bench's own queue runs
    // to completion): no batch can show it, it goes now.
    if sent == 0 {
        drop(t);
        return;
    }
    RETIRED.lock().unwrap_or_else(|e| e.into_inner()).push((sent + 1, t));
}

/// What a slot shows of a texture.
struct Shown {
    weak: std::sync::Weak<crate::texture::HostTexture>,
    unordered: bool,
    dimension: u32,
}

/// The book counts a slot on its texture while the slot shows it (T3).
impl crate::texture::policy::Shows for Shown {
    fn up(&self) {
        if let Some(t) = self.weak.upgrade() {
            t.shown.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    fn down(&self) {
        if let Some(t) = self.weak.upgrade() {
            let _ = t.shown.fetch_update(std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed, |n| n.checked_sub(1));
        }
    }
}

pub(crate) fn sweep_retired() {
    let landed = crate::line::landing::landed();
    RETIRED.lock().unwrap_or_else(|e| e.into_inner()).retain(|(at, _)| landed < *at);
}

impl HostHeap {
    pub fn new(device: &ID3D12Device, sampler: bool, title_count: u32) -> Option<HostHeap> {
        let (kind, size) = if sampler {
            (D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, SAMPLER_SLOTS)
        } else {
            (D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, probe_view_limit(device))
        };
        // The last view slot is the null slot shaders clamp to; below it the
        // run of title memory by address (M3: a null view, then a view of
        // each window of the mirror; `memory::address`). shortcut: (carried
        // over from the old core, whose dynamic slots came out of the
        // title's the same way) where the heap is not folded, title slots at
        // the run read it, not the null slot; the title's highest seen is
        // about 720,000. Folded, no title slot has a host slot at or past
        // the identity piece's end, which lies below the run.
        let run = crate::memory::address::run(crate::memory::mirror_capacity());
        let base = (!sampler).then(|| size - 1 - run);
        // The title heap the fold is for (D2), while its identity piece and
        // sink stay below the run (the sink is the slot at `identity_end`):
        // every title slot has its books here, and a host slot unless it lies
        // in a hole. (N2: the sink is the slot at `identity_end + twin`, the
        // identity piece's twin below it.)
        let fold = if sampler { None } else { super::fold::for_heap(title_count).filter(|f| base.is_some_and(|b| f.sink < b)) };
        let count = match base {
            _ if fold.is_some() => title_count,
            None => title_count.min(size),
            Some(base) => title_count.min(base),
        };
        // shortcut: (carried over from the old core) title slots past the
        // host's cap read the null slot, where the heap is not folded.
        if count < title_count {
            tracing::warn!(title_count, count, "host heap capped: title slots past it read the null slot");
        }
        if let Some(f) = &fold {
            tracing::info!(title_count, identity_end = f.identity_end, size, "host heap folded: title slots past the identity piece live in the title's holes");
        } else if !sampler
            && let Some(f) = super::fold::fold()
            && f.holes.iter().any(|&(start, len)| len > 0 && title_count > start)
        {
            // Shaders fold every heap index they compute: in another view heap this
            // large, indices in the holes or past the identity piece would read wrong.
            tracing::error!(title_count, "view heap fold: a second view heap that shaders' folded indices would misread (the fixed fold does not hold here)");
        }
        // SAFETY: plain heap creation.
        let heap: ID3D12DescriptorHeap = match unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: kind, NumDescriptors: size, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, NodeMask: 0 })
        } {
            Ok(h) => h,
            Err(e) => {
                tracing::error!(error = %e, size, sampler, "no host descriptor heap");
                return None;
            }
        };
        // SAFETY: a live shader-visible heap.
        let (cpu, gpu, step) = unsafe {
            (heap.GetCPUDescriptorHandleForHeapStart().ptr, heap.GetGPUDescriptorHandleForHeapStart().ptr, device.GetDescriptorHandleIncrementSize(kind))
        };
        let strides = (!sampler).then(|| strides_buffer(device)).flatten();
        let fast = super::fast::Fast::new(device, sampler);
        let h = HostHeap {
            heap,
            cpu,
            gpu,
            step,
            count,
            fold,
            sampler,
            book: Book::new(count, sampler, fast.as_ref().map_or(0, |f| f.count)),
            strides,
            kept: (0..KEPT).map(|_| Mutex::new(Default::default())).collect(),
            retried_at: AtomicU64::new(u64::MAX),
            upload_wait: Mutex::new(Default::default()),
            fast,
            nulls: Nulls::new(device, sampler),
            memory_base: None,
        };
        let started = std::time::Instant::now();
        match h.fill_null(device, kind, size) {
            // Every slot shows the null view (the plain sampler), strides word 0.
            Ok(()) => {
                h.book.show_all(round::shown(if sampler { round::NullKind::Sampler } else { round::NullKind::VIEW }, 0));
            }
            Err(e) => tracing::warn!(error = %e, "host descriptor heap not made null"),
        }
        let mut h = h;
        if let Some(base) = base
            && crate::memory::address::write_run(device, |i| h.cpu(i), base)
        {
            h.memory_base = Some(base);
        }
        tracing::info!(size, count, sampler, ms = started.elapsed().as_millis() as u64, "host descriptor heap");
        Some(h)
    }

    /// Every slot null: one null slot in a CPU-side heap, doubled by copies
    /// to a block, the block copied over the heap (old core `fill_null`).
    fn fill_null(&self, device: &ID3D12Device, kind: D3D12_DESCRIPTOR_HEAP_TYPE, total: u32) -> windows::core::Result<()> {
        const BLOCK: u32 = 1 << 16;
        // SAFETY: plain heap creation and copies inside live heaps.
        unsafe {
            let block: ID3D12DescriptorHeap =
                device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: kind, NumDescriptors: BLOCK, ..Default::default() })?;
            let start = block.GetCPUDescriptorHandleForHeapStart();
            let at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + (i * self.step) as usize };
            if self.sampler {
                make::null_sampler(device, start);
            } else {
                make::null_view(device, start);
            }
            let mut filled = 1;
            while filled < BLOCK {
                let n = filled.min(BLOCK - filled);
                device.CopyDescriptorsSimple(n, at(filled), start, kind);
                filled += n;
            }
            let mut done = 0;
            while done < total {
                let n = BLOCK.min(total - done);
                device.CopyDescriptorsSimple(n, self.cpu(done), start, kind);
                done += n;
            }
        }
        Ok(())
    }

    /// The CPU handle of host slot `index`.
    fn cpu(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.cpu + index as usize * self.step as usize }
    }

    /// The host slot of title slot `index` (D2's fold; without one, the same
    /// slot). None: no host slot (in a hole of a folded heap, or past the
    /// books).
    pub fn host_slot(&self, index: u32) -> Option<u32> {
        match &self.fold {
            Some(f) => f.host(index),
            None => (index < self.count).then_some(index),
        }
    }

    /// The CPU handle of title slot `index`'s host slot. Called only for
    /// slots that have one (the makes check first); else, folded, the null
    /// slot's (written null again, harmless), and unfolded the slot itself
    /// (as before the fold).
    fn at(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        debug_assert!(self.host_slot(index).is_some(), "title slot {index} has no host slot");
        self.cpu(self.host_slot(index).unwrap_or(self.fold.map_or(index, |f| f.null)))
    }

    /// The CPU handles title slot `index`'s view is written to: its host
    /// slot's ([`HostHeap::at`]) and, folded, the twin behind a seam just
    /// before it (N2: a table that reads past its piece's end reads on there).
    /// Every write of a slot's view goes to each.
    fn ats(&self, index: u32) -> Ats {
        let mut a = Ats([self.at(index); 2], 1);
        if let Some(t) = self.fold.and_then(|f| f.twin_of(index)) {
            a.0[1] = self.cpu(t);
            a.1 = 2;
        }
        a
    }

    /// The host slots of title slot `index`: its own and its twin (the
    /// strides table; the test bed).
    pub fn host_slots(&self, index: u32) -> [Option<u32>; 2] {
        match &self.fold {
            Some(f) => f.hosts(index),
            None => [self.host_slot(index), None],
        }
    }

    /// Whether a make of title slot `index` stops here for want of a host
    /// slot: past the books, or (counted, alarm 1) a view the title wrote
    /// into a hole of a folded heap (key `key`, 0: none).
    fn no_host_slot(&self, index: u32, key: impl FnOnce() -> u64) -> bool {
        if index >= self.count {
            return true;
        }
        if self.host_slot(index).is_some() {
            return false;
        }
        if key() != 0 {
            super::fold::hole_write(index);
        }
        true
    }

    /// Whether the unmirrored slots are to be retried by a sync that read
    /// locatable epoch `now` at its start (before it made anything): only
    /// when something became locatable since they were last retried. Notes
    /// `now` as retried.
    pub fn retry_unmirrored(&self, now: u64) -> bool {
        round::retry_unmirrored(self.retried_at.swap(now, Ordering::AcqRel), now)
    }

    /// The card address of the strides table (view heaps).
    pub fn strides_gpu(&self) -> Option<u64> {
        self.strides.as_ref().map(|s| s.1)
    }

    /// The makes of one job of a sync, on `device` ([`Maker`]).
    pub fn maker<'a>(&'a self, device: &'a ID3D12Device, raw_constants: bool) -> Maker<'a> {
        Maker { host: self, device, raw_constants, s: Session::new(&self.book, Writes { host: self, device }) }
    }
}

/// The makes of one job of a sync, in a row: a [`Session`] of the heap's
/// book (the stripe lock held over a row of slots, the job's own counts)
/// and the plan path.
pub(crate) struct Maker<'a> {
    host: &'a HostHeap,
    device: &'a ID3D12Device,
    raw_constants: bool,
    s: Session<'a, Writes<'a>>,
}

impl Maker<'_> {
    /// The host writes of this job's makes.
    pub fn writes(&self) -> &impl HostWrite {
        &self.s.w
    }

    /// Makes slot `index` from the record at title `handle`, read now under
    /// the slot's stripe lock: unless the slot was made from that record
    /// already (`force`: make it anyway). Whether it was made. (Slots written
    /// by API and retried slots: read last.)
    pub fn make(&mut self, index: u32, handle: u64, force: bool) -> bool {
        let read = || {
            let mut words = [0u8; 12];
            crate::memory::read_title(handle, &mut words);
            let w = |i: usize| u32::from_le_bytes(words[4 * i..4 * i + 4].try_into().unwrap_or_default());
            record::key_of([w(0), w(1), w(2)])
        };
        if self.host.no_host_slot(index, read) {
            return false;
        }
        self.s.begin(index);
        let key = read();
        self.make_locked(index, key, force)
    }

    /// Makes slot `index` from record key `key`, which the caller read from
    /// the slot's record after this harvest's reset (the byte compare: one
    /// read of the dirty range serves the compare and the make; a write
    /// after that read dirtied its page again and is the next harvest's).
    /// Whether it was made.
    pub fn make_key(&mut self, index: u32, key: u64) -> bool {
        if self.host.no_host_slot(index, || key) {
            return false;
        }
        self.s.begin(index);
        self.make_locked(index, key, false)
    }

    /// A make with the slot's stripe lock held and its record's key read.
    fn make_locked(&mut self, index: u32, key: u64, force: bool) -> bool {
        let (host, device, raw_constants) = (self.host, self.device, self.raw_constants);
        // (Not a constant record while T2's raw form is on: the key does not
        // say the form, and the caches hold what the other form makes.)
        let keyed = !(raw_constants && key >> 62 == 1);
        // An unchanged record, a record with no view, a record the key cache
        // knows (`Session::quick`).
        if let Some(made) = self.s.quick(index, key, force, keyed) {
            return made;
        }
        // Read before the mirror is looked up: a record found unmirrored is
        // known as such only until the first moves, and a view made of a
        // mirror place is kept only if no region left since the second.
        let locatable = crate::memory::locatable_epoch();
        let regions = crate::memory::REGIONS_EPOCH.load(Ordering::Acquire);
        // A record found unmirrored before, and nothing became locatable
        // since: its null again, without the plan and the look-up.
        if keyed && let Some((kind, stride)) = host.unmirrored_keys.get(key, locatable) {
            self.s.write_null(index, kind, stride);
            self.s.settle(index, true, false, false);
            self.s.tally.unmirrored_hits += 1;
            return self.s.done(index, key, NULL_HIT);
        }
        // (The resource object stays held while the slot is made.)
        let held = record::view_held(key);
        // A sampler heap holds samplers only; a view heap no samplers.
        let view = held.as_ref().map(|(v, _)| v.clone()).filter(|v| v.is_sampler() == host.sampler);
        // (What the view's resource object is: asked once, for the plan and
        // the strides word.)
        let asked: std::cell::Cell<Option<Option<ObjectInfo>>> = std::cell::Cell::new(None);
        let object = |r: usize| match asked.get() {
            Some(known) => known,
            None => {
                let known = info(r);
                asked.set(Some(known));
                known
            }
        };
        let plan = plan::plan(view.as_ref(), object, raw_constants);
        let class = class_of(&plan);
        self.s.tally.kinds[class] += 1;
        if matches!(plan, Plan::Nothing) {
            // Why the slot holds no view: a view that is gone, or one of the
            // other heap kind.
            self.s.tally.none[if held.is_none() { NONE_STALE } else { NONE_WRONG_KIND }] += 1;
        }
        let stride = if host.sampler { 0 } else { plan::stride_word(view.as_ref(), object) };
        // Plans that are a null whatever the mirror holds: no view, a refused
        // one, a texture while texture views are off (PM, 2026-11-30;
        // `make::make`). Written from the typed null block, and remembered
        // for the key.
        let texture = matches!(plan, Plan::Texture { .. });
        if (matches!(plan, Plan::Nothing | Plan::Refused { .. }) || (texture && !super::texture::views_on()))
            && let Some(kind) = round::null_kind(&plan, false, host.sampler)
        {
            self.s.write_null(index, kind, stride);
            // (A texture not shown stays among those wanting one: `retexture`.)
            self.s.settle(index, false, texture, false);
            // Remembered for the key only when it holds for good. A record
            // that names no view **now** may name one later: the compare
            // reads records unlocked while the title writes them, so a key
            // can be torn (the entry of one record, the generation of
            // another) or ahead of its entry's generation, and that entry
            // reaches that generation when its index is used again. Such a
            // null is written and not remembered (cached, every later copy
            // of the real record would have shown the null). A view that is
            // gone (a generation behind its entry's), one of the other heap
            // kind, a refused one and a texture not shown do hold.
            let holds = held.is_some() || record::gone_for_good(key);
            if keyed && holds && let Some(table) = &host.book.table {
                self.s.tally.stats[super::fast::NULL_PUTS] += 1;
                super::fast::put_null(table, host.sampler, key, if texture { round::Cached::Texture(kind) } else { round::Cached::Null(kind) }, stride);
            }
            return self.s.done(index, key, class);
        }
        // Views whose descriptor cannot change while their key holds: made
        // once, in the key cache, and copied from there.
        // (T2's raw constant views are left out: the key does not say the form.)
        if keyed
            && matches!(plan, Plan::Constant { as_raw: false, .. } | Plan::Buffer { .. } | Plan::Sampler(_) | Plan::ConsoleSampler(_))
            && let Some(fast) = &host.fast
            && let Some(table) = &host.book.table
            && let Some((copied, made)) = fast.put(table, host.sampler, device, key, regions, stride, &host.ats(index), |to| {
                let made = make::make(device, &plan, view.as_ref(), to);
                // (A typed view off its element is a null of the plan's kind
                // for as long as the mirror place holds: kept like a view.)
                (matches!(made, Made::View(None) | Made::Null), made)
            })
        {
            if copied {
                // (Made now, or put meanwhile by another slot of the key.)
                self.s.tally.stats[if made.is_some() { super::fast::VIEW_PUTS } else { super::fast::VIEW_HITS }] += 1;
                if !host.sampler {
                    host.write_stride(index, stride);
                }
                host.show(index, round::UNKNOWN);
                // (A constant buffer or buffer view: of a mirror place.)
                self.s.settle(index, false, false, !host.sampler);
                return self.s.done(index, key, class);
            }
            // Not in the mirror (the only make of these plans that is not
            // kept): the null of the view's kind, until something becomes
            // locatable.
            debug_assert!(matches!(made, Some(Made::Unmirrored)));
            if let Some(kind) = round::null_kind(&plan, false, host.sampler) {
                self.s.write_null(index, kind, stride);
                self.s.settle(index, true, false, false);
                host.unmirrored_keys.put(key, locatable, kind, stride);
                return self.s.done(index, key, class);
            }
        }
        // In place: T2's raw constants, and anything the key cache had no
        // slot for. Texture views (texture views on): made once per record
        // key and texture in the key cache (`Session::texture_view`), and
        // kept by the slot below.
        let made = if host.sampler && matches!(plan, Plan::Nothing) {
            make::null_sampler(device, host.at(index));
            Made::Null
        } else if let Plan::Texture { unordered, dimension } = plan
            && super::texture::views_on()
            && let Some(v) = view.as_ref()
            && let Some(null) = round::null_kind(&plan, false, host.sampler)
        {
            let got = match super::texture::resolve(v) {
                super::texture::Got::View(t) => {
                    let serial = t.serial;
                    super::book::Resolved::Ready(t, serial)
                }
                super::texture::Got::Waiting(serial) => super::book::Resolved::Waiting(serial),
                super::texture::Got::No => super::book::Resolved::No,
            };
            let fast = host.fast.as_ref();
            let write = |slot: Option<u32>, t: &super::texture::Kept| match (slot, fast) {
                (Some(slot), Some(fast)) => super::texture::write(device, v, t, fast.at(slot)),
                (Some(_), None) => false,
                (None, _) => host.ats(index).iter().fold(true, |ok, &at| super::texture::write(device, v, t, at) && ok),
            };
            // (No key cache heap: no table either, `Book::new`; so `Some(slot)` comes with `fast`.)
            match self.s.texture_view(index, key, keyed && fast.is_some(), stride, (unordered, dimension), null, got, write) {
                super::book::TextureMade::Shown(t) => Made::View(Some(t)),
                super::book::TextureMade::Waiting(serial) => Made::Waiting(serial),
                super::book::TextureMade::Null => Made::Texture,
            }
        } else {
            // The slot's own host slot, then its twin (N2). A buffer or constant view looks the
            // mirror up at each make: if the two makes disagree (a place became locatable, or
            // went, between them) they are made again; still apart, both are written null and the
            // slot waits as unmirrored (retried when something becomes locatable).
            let ats = host.ats(index);
            let mut made = make::make(device, &plan, view.as_ref(), ats[0]);
            if let Some(&twin) = ats.get(1) {
                let same = |a: &Made, b: &Made| std::mem::discriminant(a) == std::mem::discriminant(b);
                let mut other = make::make(device, &plan, view.as_ref(), twin);
                if !same(&made, &other) {
                    made = make::make(device, &plan, view.as_ref(), ats[0]);
                    other = make::make(device, &plan, view.as_ref(), twin);
                }
                if !same(&made, &other)
                    && let Some(kind) = round::null_kind(&plan, false, host.sampler)
                {
                    for &at in ats.iter() {
                        make::null_of(device, kind, at);
                    }
                    made = Made::Unmirrored;
                }
            }
            made
        };
        // A host write that is not one of the typed nulls: unknown.
        host.show(index, round::UNKNOWN);
        // A constant buffer or buffer view made in place (T2's raw constants,
        // no cache slot) is of a mirror place too (`Book::stale_mirror`).
        host.set_mirror(index, matches!(made, Made::View(_)) && matches!(plan, Plan::Constant { .. } | Plan::Buffer { .. }));
        let waiting = matches!(made, Made::Texture);
        let kept = match made {
            Made::View(kept) => {
                host.unmirrored.remove(index);
                kept
            }
            Made::Unmirrored => {
                host.unmirrored.put(index);
                None
            }
            Made::Waiting(serial) => {
                host.unmirrored.remove(index);
                host.upload_wait.lock().unwrap_or_else(|e| e.into_inner()).put(serial, index);
                None
            }
            Made::Texture | Made::Null => {
                host.unmirrored.remove(index);
                None
            }
        };
        if waiting {
            host.textures.put(index);
        } else {
            host.textures.remove(index);
        }
        host.evicted.remove(index);
        let shape = match plan {
            Plan::Texture { unordered, dimension } => (unordered, dimension),
            _ => (false, 0),
        };
        host.keep(index, kept, shape);
        if !host.sampler {
            host.write_stride(index, stride);
        }
        self.s.done(index, key, class)
    }
}

impl HostHeap {

    /// The slots that waited for the first upload of the textures with these
    /// serials (now recorded, or given up): to be made again.
    pub fn take_waiting(&self, ready: &[u64]) -> Vec<u32> {
        self.upload_wait.lock().unwrap_or_else(|e| e.into_inner()).take(ready)
    }

    /// Records the texture slot `index` shows (a weak reference and its
    /// serial; `shape` is the view's kind and dimension, for the null view
    /// written if it goes). Called with the slot's lock held and `kept`
    /// alive, so a texture is never let go before its slot has its serial.
    ///
    /// T3: each texture counts the slots that show it (`HostTexture::shown`),
    /// here, under the shard's lock: one shown by none is let go whole, one
    /// shown is let go only to a small copy. A slot booked on a copy whose
    /// slots were already moved off it (`moved`) is counted and made again
    /// at the next sync (it cannot happen while slots are made only by the
    /// sync, after the upload trigger that moves them: `MOVED_LATE` 0).
    fn keep(&self, index: u32, kept: Option<super::texture::Kept>, shape: (bool, u32)) {
        use std::sync::atomic::Ordering::Relaxed;
        if kept.is_none() && !self.keeping.contains(index) {
            return;
        }
        let mut shard = self.kept[index as usize % KEPT].lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = kept {
            self.keeping.put(index);
            if t.moved.load(Relaxed) {
                crate::texture::MOVED_LATE.fetch_add(1, Relaxed);
                self.redo.put(index);
            }
            // (Counted on `t` by the book; `t` is held, so the count's
            // weak reference is live.)
            shard.show(index, t.serial, Shown { weak: std::sync::Arc::downgrade(&t), unordered: shape.0, dimension: shape.1 });
        } else {
            self.keeping.remove(index);
            shard.clear(index);
        }
    }

    /// Writes null into every slot showing a texture whose serial is in
    /// `gone` and notes them as evicted: they are made again when asked for.
    /// Harvest worker; not inside a slot's lock. How many. T3: only a texture
    /// no slot shows is let go whole, so this nulls slots only when a small
    /// copy could not be made or nothing is under a replaced copy's key
    /// (counted: `null_slots` on the texture line).
    pub fn evict_textures(&self, device: &ID3D12Device, gone: &std::collections::HashSet<u32>) -> u64 {
        self.unshow_textures(device, gone, false)
    }

    /// Writes null into the slots that show a copy replaced under its key
    /// (C8's larger copy, T3's small one) and has them made again at the
    /// next sync (`redo`): their records now find the copy there now. T3:
    /// called once that copy's first upload is recorded, in the upload
    /// trigger before this harvest's sync, which makes them again (only a
    /// batch already on the card can read the null meanwhile).
    pub fn replace_textures(&self, device: &ID3D12Device, old: &std::collections::HashSet<u32>) -> u64 {
        self.unshow_textures(device, old, true)
    }

    fn unshow_textures(&self, device: &ID3D12Device, gone: &std::collections::HashSet<u32>, again: bool) -> u64 {
        if self.sampler || gone.is_empty() {
            return 0;
        }
        // Slots waiting for the first upload of a texture that has gone: null
        // already; made again when asked for (replaced by a larger copy, C8:
        // at the next sync).
        {
            let slots = self.upload_wait.lock().unwrap_or_else(|e| e.into_inner()).take_serials(gone);
            for slot in slots {
                if again { self.redo.put(slot) } else { self.evicted.put(slot) }
            }
        }
        let mut candidates = Vec::new();
        for shard in self.kept.iter() {
            let shard = shard.lock().unwrap_or_else(|e| e.into_inner());
            candidates.extend(shard.candidates(gone));
        }
        let mut nulled = 0;
        for index in candidates {
            let _lock = self.book.lock(index);
            let mut shard = self.kept[index as usize % KEPT].lock().unwrap_or_else(|e| e.into_inner());
            // Still showing a texture that went (the slot may have been made
            // again since the candidates were listed).
            let Some(Shown { unordered, dimension, .. }) = shard.evict(index, gone) else { continue };
            drop(shard);
            self.keeping.remove(index);
            for &at in self.ats(index).iter() {
                if unordered {
                    make::null_uav(device, false, dimension, at);
                } else {
                    make::null_texture(device, dimension, at);
                }
            }
            // A host write that is not one of the sync's typed nulls (the
            // strides word is the texture view's): unknown, under the lock.
            self.show(index, round::UNKNOWN);
            if again {
                self.redo.put(index);
            } else {
                self.evicted.put(index);
            }
            nulled += 1;
        }
        NULLED.fetch_add(nulled, Ordering::Relaxed);
        nulled
    }

    /// The strides table's word for title slot `index` (the test bed): at its
    /// host slot, where shaders read it.
    pub fn stride(&self, index: u32) -> Option<u32> {
        self.stride_at(self.host_slot(index)?)
    }

    /// The strides table's word at host slot `index` (the test bed).
    pub fn stride_at(&self, index: u32) -> Option<u32> {
        let (_, _, data) = self.strides.as_ref()?;
        // SAFETY: inside the mapping.
        (index < victory_shader::emit::SLOT_STRIDES_COUNT).then(|| unsafe { (*data as *const u32).add(index as usize).read_volatile() })
    }

    /// Writes title slot `index`'s strides word at its host slot (shaders
    /// read the table at the index they fold, and tables at their folded base).
    fn write_stride(&self, index: u32, word: u32) {
        let Some((_, _, data)) = &self.strides else { return };
        // (At its twin too, N2: a table reading on into the twin reads its strides there.)
        for index in self.host_slots(index).into_iter().flatten() {
            if index < victory_shader::emit::SLOT_STRIDES_COUNT {
                // SAFETY: inside the mapping; shaders read it while we write (an
                // aligned dword: either value is one the slot had).
                unsafe { (*data as *mut u32).add(index as usize).write_volatile(word) };
            }
        }
    }
}

/// The strides table: an upload buffer, zeroed.
fn strides_buffer(device: &ID3D12Device) -> Option<(ID3D12Resource, u64, usize)> {
    let bytes = u64::from(victory_shader::emit::SLOT_STRIDES_COUNT) * 4;
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: valid descriptions; the mapping is the whole buffer.
    unsafe {
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut buffer,
            )
            .ok()?;
        let buffer = buffer?;
        let mut data = std::ptr::null_mut();
        buffer.Map(0, None, Some(&mut data)).ok()?;
        std::ptr::write_bytes(data.cast::<u8>(), 0, bytes as usize);
        let gpu = buffer.GetGPUVirtualAddress();
        Some((buffer, gpu, data as usize))
    }
}

/// What a resource object is, from its own methods (whoever made it: 2.5's
/// resources or the stand-ins): `GetDesc` (0x50) and `GetGPUVirtualAddress`
/// (0x58).
pub(crate) fn info(resource: usize) -> Option<ObjectInfo> {
    if resource == 0 {
        return None;
    }
    let this = resource as crate::object::This;
    if !crate::object::try_add_ref(this) {
        return None;
    }
    let mut desc = [0u32; 14];
    crate::object::slot::<extern "system" fn(crate::object::This, *mut [u32; 14])>(this, 0x50)(this, &mut desc);
    let address = crate::object::slot::<extern "system" fn(crate::object::This) -> u64>(this, 0x58)(this);
    crate::object::release(this);
    Some(ObjectInfo { dimension: desc[0], address, width: u64::from(desc[4]) | u64::from(desc[5]) << 32 })
}



/// Slots written null because their texture was let go, since the start.
pub(crate) static NULLED: AtomicU64 = AtomicU64::new(0);

/// The [`KINDS`] slots: nothing, constants, constants off 256 (CBV form),
/// buffers, raw off 16, structured off stride, textures, samplers, refused.
fn class_of(plan: &Plan) -> usize {
    match plan {
        Plan::Nothing => 0,
        Plan::Constant { .. } if plan.off_spec() => 2,
        Plan::Constant { .. } => 1,
        Plan::Buffer { off: Some(plan::Off::Raw16), .. } => 4,
        Plan::Buffer { off: Some(plan::Off::Stride), .. } => 5,
        Plan::Buffer { .. } => 3,
        Plan::Texture { .. } => 6,
        Plan::Sampler(_) | Plan::ConsoleSampler(_) => 7,
        Plan::Refused { .. } => 8,
    }
}
