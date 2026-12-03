//! Descriptor heaps (session 2.6): records as data in the title's slot
//! order, view creation, the diff worker and its gate, the strides table,
//! objects kept alive per slot, views off their element (per 2.1's result).
//!
//! Design (`docs/PHASE2-PLAN.md` section 2, "Descriptors"):
//! - The old record encoding and the title's slot order stay ([`record`]):
//!   the title copies records as bytes with its own CPU code, keeps ordinary
//!   data in the same heap, and shaders index heaps directly. Each heap that
//!   shaders read has a host heap of the same order (`host`).
//! - Slots change at `Create*View` / `CopyDescriptors*` and through records
//!   the title copies as bytes. **Neither makes a host descriptor on the
//!   title's thread or the submit thread**: the methods write the record and
//!   mark the slot ([`heap`]); the **diff worker** (`sync`, subscribed to the
//!   harvest) makes the marked slots and those whose record changed in the
//!   heap's dirty tiles, on the harvest worker and a pool of its own. The
//!   harvest is the line's last gate, so a batch never goes before its slots
//!   are made; [`synced`] (the epoch of [`Gate::HeapSynced`]) is that same
//!   point. (`line::Gate::HeapSynced` stays met: the harvest covers it.)
//! - Buffer and constant buffer views are views of the **mirror** at the
//!   title's own address ([`plan`]); no per-view copy exists. Texture views
//!   show 2.5's host copies (`texture::at`, `texture::of_resource`); a slot
//!   holds **no** copy (its serial and a weak reference only): 2.5's budget
//!   policy lets idle textures go, their slots are written null
//!   ([`textures_gone`]) and made again when the title asks for the view
//!   again.
//! - No dynamic slots, no per-draw tables (`budget::Counter::PerDrawObjects`).
//!
//! **Owns** the descriptor heap table ([`DESCRIPTOR_HEAP`]) and the device
//! slots of [`fill_device`].
//!
//! Budget line: `HeapSyncSlots`, `HeapSyncNs` (exit: 14 k byte-copied slots
//! a frame synced in < 1 ms, off the submit thread), and `HeapGateNs`: what
//! a batch pays for the sync, on the harvest worker's clock from the sync's
//! start to its end ([`Gate`]), plus what a harvest request waited behind a
//! pre-round. `HeapSyncSlots` are the slots the harvests' syncs made, the
//! pair of `HeapSyncNs`. `HeapPreNs`, `HeapPreRounds`, `HeapPreSlots`: the
//! harvest worker's pre-rounds between harvests (off by default,
//! `VICTORY_HEAP_PRE_US`), where the sync makes early what the title has
//! written so far (`sync`'s text; not on the batch path), and the slots
//! they made, counted apart from the syncs'. The descriptor line
//! (target `descriptor`, every 10 s) says what the syncs made.
//!
//! [`Gate::HeapSynced`]: crate::line::Gate::HeapSynced

mod book;
pub(crate) mod fold;
pub mod heap;
#[cfg(test)]
mod model;
#[cfg(windows)]
mod fast;
#[cfg(windows)]
mod host;
#[cfg(windows)]
mod make;
pub mod plan;
mod pool;
pub mod record;
pub(crate) mod round;
#[cfg(windows)]
mod sync;
#[cfg(windows)]
mod texture;

use crate::families::child;
use crate::object::{DESCRIPTOR_HEAP as K_DESCRIPTOR_HEAP, OLD, Table};

pub use record::{RtvRecord, View, dsv_record, forget, record_at, rtv_record, view};

/// The descriptor heap table. Slots 8-10 (`GetDesc` and the two start
/// handles) return structures through a hidden pointer, so they are filled.
pub(crate) static DESCRIPTOR_HEAP: Table<24> = {
    let mut f = child::<K_DESCRIPTOR_HEAP, OLD, 24>();
    f[0] = heap::heap_query as *const ();
    f[2] = heap::heap_release as *const ();
    f[8] = heap::heap_desc as *const (); // 0x40
    f[9] = heap::heap_start as *const (); // 0x48 CPU
    f[10] = heap::heap_start as *const (); // 0x50 GPU
    Table(f)
};

/// The descriptor device slots: 14, 15, 17-24, 61, 70, 71 (heaps, increment
/// size, views, samplers, copies, placed views).
pub(crate) const fn fill_device(mut f: [*const (); 160]) -> [*const (); 160] {
    f[14] = heap::create_heap as *const (); // 0x70
    f[15] = heap::increment_size as *const (); // 0x78
    f[17] = heap::create_cbv as *const (); // 0x88
    f[18] = heap::create_srv as *const (); // 0x90
    f[19] = heap::create_uav as *const (); // 0x98
    f[20] = heap::create_rtv as *const (); // 0xa0
    f[21] = heap::create_dsv as *const (); // 0xa8
    f[22] = heap::create_sampler as *const (); // 0xb0
    f[23] = heap::copy as *const (); // 0xb8
    f[24] = heap::copy_simple as *const (); // 0xc0
    f[61] = heap::create_sampler_x as *const (); // 0x1e8
    f[70] = heap::create_placed_srv as *const (); // 0x230
    f[71] = heap::create_placed_uav as *const (); // 0x238
    f
}

/// At device creation: the null slot shaders clamp view indices to is
/// picked and told to the translator before any pipeline is made.
#[cfg(windows)]
pub(crate) fn start() {
    if let Some(device) = device() {
        host::probe_view_limit(device);
    }
}

/// The host device descriptors are made on: the card side's when it is made
/// (the harness makes its own), else the line's.
#[cfg(windows)]
pub(crate) fn device() -> Option<&'static windows::Win32::Graphics::Direct3D12::ID3D12Device> {
    match crate::memory::card::card() {
        Some(c) => Some(c.device()),
        None => Some(&crate::host::host().device),
    }
}

/// A shader-visible (GPU) descriptor handle as the title passes it to
/// `Set*RootDescriptorTable`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuHandle(pub u64);

/// A slot by heap and index (what a table base becomes on the host).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SlotIndex {
    /// The title's descriptor heap (its first record's address).
    pub heap: usize,
    pub index: u32,
}

/// The slot a GPU handle names, in a heap shaders read. No host call.
pub fn slot_of(handle: GpuHandle) -> Option<SlotIndex> {
    let (h, index) = heap::find(handle.0)?;
    Some(SlotIndex { heap: h.start as usize, index })
}

/// The host heap behind the title heap whose first record is at `heap`
/// (2.8 binds it with `SetDescriptorHeaps`; the harness reads through it),
/// with its strides table's card address (view heaps). `None` until the
/// first sync made it.
#[cfg(windows)]
pub fn host_heap(heap: usize) -> Option<(windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap, Option<u64>)> {
    let h = heap::visible_heaps().into_iter().find(|h| h.start as usize == heap)?;
    let host = h.host.get()?.as_ref()?;
    Some((host.heap.clone(), host.strides_gpu()))
}

/// The host slot of title slot `index` of the title heap at `heap` (D2's
/// fold; None: no host slot, or no host heap yet).
#[cfg(windows)]
pub(crate) fn host_slot(heap: usize, index: u32) -> Option<u32> {
    let h = heap::visible_heaps().into_iter().find(|h| h.start as usize == heap)?;
    h.host.get()?.as_ref()?.host_slot(index)
}

/// The address a shader finds in the descriptor at `handle` (old core
/// `descriptor::host::view_address`): where a buffer view starts, or the
/// ray-tracing structure of a structure's view (no resource: its
/// description holds the address). 0 for anything else.
#[cfg(windows)]
pub fn view_address(handle: u64) -> u64 {
    const STRUCTURE: u32 = 11;
    match view(handle) {
        Some(record::View::Shader(_, Some(desc))) if desc[1] == STRUCTURE => u64::from(desc[4]) | u64::from(desc[5]) << 32,
        _ => buffer_view(handle).map_or(0, |(a, _, _)| a),
    }
}

/// The first slot of the run of title memory by address in the host heap
/// behind title heap `heap` (M3, `memory::address`), if it has one.
#[cfg(windows)]
pub fn memory_base(heap: usize) -> Option<u32> {
    let h = heap::visible_heaps().into_iter().find(|h| h.start as usize == heap)?;
    h.host.get()?.as_ref()?.memory_base
}

/// The title memory the buffer or constant view in slot `handle` shows:
/// (address, bytes), and whether it is an unordered access view. None for
/// anything else (2.8: the ranges a list writes through UAVs in tables, and
/// the addresses shaders take of views).
#[cfg(windows)]
pub fn buffer_view(handle: u64) -> Option<(u64, u64, bool)> {
    let v = view(handle)?;
    match plan::plan(Some(&v), host::info, false) {
        plan::Plan::Constant { address, bytes, .. } => Some((address, u64::from(bytes), false)),
        plan::Plan::Buffer { unordered, address, bytes, .. } => Some((address, bytes, unordered)),
        _ => None,
    }
}

/// C5: the resource object of the unordered access view in slot `handle`,
/// if one is there (the water read back: translation's unordered entries).
#[cfg(windows)]
pub fn unordered_resource(handle: u64) -> Option<usize> {
    match view(handle)? {
        record::View::Unordered(r, _, _) if r != 0 => Some(r),
        _ => None,
    }
}

/// The heap shaders read that holds `handle`: its first record, its step
/// (bytes per slot) and whether it is a sampler heap.
pub fn heap_of(handle: u64) -> Option<(u64, u32, bool)> {
    let (h, _) = heap::find(handle)?;
    Some((h.start, h.step, h.samplers()))
}

/// The user word of a descriptor table at `handle` (`bind.rs` `user_word`):
/// the byte offset of its first descriptor in its host heap. In the folded
/// view heap (D2) the title slot's host slot; a table starting where the
/// title slot has none (a hole, past the top) reads the null slot (every
/// entry past it is clamped to it by the shader). None: outside the heaps.
pub fn table_word(handle: u64) -> Option<u32> {
    let (h, _) = heap::find(handle)?;
    let at = handle - h.start;
    let step = u64::from(h.step.max(1));
    if h.samplers() {
        return Some(at as u32);
    }
    match fold::for_heap(h.desc.count) {
        Some(f) => {
            let host = f.host((at / step) as u32).unwrap_or(f.null);
            Some((u64::from(host) * step + at % step) as u32)
        }
        None => Some(at as u32),
    }
}

/// What a table at `handle` whose last entry is at dword `last_dword` reads
/// (counted per draw on the descriptor line, D2): whether any of its slots
/// read the null slot for want of a host slot (with the fold: starting in a
/// hole or past the title's top; without: past the host heap's cap), and
/// whether it crosses a piece of the fold (alarm 2). Sampler heaps: neither.
#[cfg(windows)]
pub(crate) fn table_reads(handle: u64, last_dword: u32) -> (bool, bool) {
    let Some((h, _)) = heap::find(handle) else { return (false, false) };
    if h.samplers() {
        return (false, false);
    }
    let step = u64::from(h.step.max(1));
    let first = ((handle - h.start) / step) as u32;
    let last = ((handle + u64::from(last_dword) * 4 - h.start) / step) as u32;
    match fold::for_heap(h.desc.count) {
        Some(f) => match f.table(first, last) {
            victory_shader::emit::FoldTable::Folded(_) => (false, false),
            victory_shader::emit::FoldTable::Crosses(_) => {
                fold::crossing(first, last);
                (false, true)
            }
            victory_shader::emit::FoldTable::Null => (true, false),
        },
        None => {
            let cap = h.host.get().and_then(|x| x.as_ref()).map_or(u32::MAX, |x| x.count);
            (last >= cap, false)
        }
    }
}

/// Every slot left null for want of a host texture (refused, past the room)
/// is made again at the next sync (2.5 calls it when room comes free). Slots
/// nulled by eviction are not: they are made again when asked for.
pub fn retexture() {
    #[cfg(windows)]
    sync::retexture();
}

/// Holds a host texture let go until every batch sent so far has landed (the
/// card may still read it).
#[cfg(windows)]
pub(crate) fn retire_texture(t: std::sync::Arc<crate::texture::HostTexture>) {
    host::retire(t);
}

/// Writes null into the slots that showed the host textures with these
/// serials (they were let go). Harvest worker.
pub(crate) fn textures_gone(serials: &[u32]) {
    #[cfg(windows)]
    {
        let Some(device) = device() else { return };
        let set: std::collections::HashSet<u32> = serials.iter().copied().collect();
        for heap in heap::visible_heaps() {
            if let Some(Some(host)) = heap.host.get() {
                host.evict_textures(device, &set);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = serials;
}

/// Filled textures whose first upload is recorded (or given up), by serial,
/// and written textures named for the first time, by
/// `texture::wait_id` (C8): slots waiting for them are made at the next
/// sync.
#[cfg(windows)]
pub(crate) fn textures_ready(ids: &[u64]) {
    sync::textures_ready(ids);
}

/// Filled copies replaced by larger ones (C8: a view of larger levels than
/// the copy began at): the slots that showed them are written null and made
/// again at the next sync. Harvest worker.
pub(crate) fn textures_replaced(serials: &[u32]) {
    #[cfg(windows)]
    {
        let Some(device) = device() else { return };
        let set: std::collections::HashSet<u32> = serials.iter().copied().collect();
        for heap in heap::visible_heaps() {
            if let Some(Some(host)) = heap.host.get() {
                host.replace_textures(device, &set);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = serials;
}

/// Slots now null because their texture was let go and not asked for again.
pub(crate) fn evicted_slots() -> u64 {
    #[cfg(windows)]
    {
        heap::visible_heaps().iter().filter_map(|h| h.host.get()?.as_ref().map(|h| h.evicted.len())).sum()
    }
    #[cfg(not(windows))]
    0
}

/// Subscribes the diff worker to the harvest, once (at device creation, and
/// at the first heap: the test bed makes heaps without a device).
pub(crate) fn subscribe() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| crate::memory::subscribe(&DiffWorker));
}

/// The diff worker, subscribed to the harvest ([`subscribe`]).
pub(crate) struct DiffWorker;

impl crate::memory::DirtySubscriber for DiffWorker {
    fn dirty(&self, epoch: crate::memory::HarvestEpoch, runs: &[crate::memory::PageRun], into: &mut crate::memory::CardWork) {
        // (No parts given: every tile whole.)
        self.dirty_parts(epoch, runs, &crate::memory::TileParts::whole(runs), into);
    }

    /// The sync of one harvest: only records with a byte in a dirty 4 KiB
    /// part of a dirty tile are compared.
    fn dirty_parts(&self, epoch: crate::memory::HarvestEpoch, runs: &[crate::memory::PageRun], parts: &[crate::memory::TileParts], into: &mut crate::memory::CardWork) {
        self.dirty_seen(epoch, runs, parts, &[], into);
    }

    /// The placed heaps shaders read whose memory the spine write-watches:
    /// what the harvest worker's pre-rounds look at between harvests
    /// (`sync`'s text). None: no pre-round runs.
    ///
    /// shortcut: none while texture views are on
    /// (on by default; `VICTORY_TEXTURE_VIEWS=0` turns them off): making a texture's slot
    /// asks 2.5 for its host copy and waits for its upload, which stays the
    /// harvest's work, after the texture subscriber (ledger).
    fn early_ranges(&self) -> Vec<(u64, u64)> {
        #[cfg(windows)]
        if texture::views_on() {
            return Vec::new();
        }
        heap::visible_heaps()
            .iter()
            .filter(|h| h.placed && !matches!(h.watch, heap::Watch::None) && h.region == crate::memory::WATCHED_REGION)
            .map(|h| (h.start, h.end()))
            .collect()
    }

    /// Every heap's memory: the sync reads its records from the harvest's
    /// runs, so a scoped harvest looks at them whatever its submissions read
    /// (`memory::scope`).
    fn always_ranges(&self) -> Vec<(u64, u64)> {
        heap::visible_heaps().iter().map(|h| (h.start, h.end() - h.start)).collect()
    }

    /// A pre-round's part of the sync: the compare and make of the records
    /// in `parts` and of the API-asked slots so far, in short jobs that look
    /// at `stop`. What it does not get to stays in the heaps' `left` ranges
    /// and `asked` sets, for the next round. (A panic is the worker's to
    /// catch: the parts are then the next harvest's own finds.)
    fn early(&self, parts: &[crate::memory::TileParts], stop: &(dyn Fn() -> bool + Sync)) {
        #[cfg(windows)]
        sync::pre(parts, stop);
        #[cfg(not(windows))]
        let _ = (parts, stop);
    }

    /// The sync of one harvest. `seen`: the parts only a pre-round found
    /// (compared by it, or kept in the heaps' `left` ranges).
    fn dirty_seen(
        &self,
        epoch: crate::memory::HarvestEpoch,
        runs: &[crate::memory::PageRun],
        parts: &[crate::memory::TileParts],
        seen: &[crate::memory::TileParts],
        into: &mut crate::memory::CardWork,
    ) {
        // Descriptor writes are CPU stores into the host heaps: no card work.
        let _ = (epoch, into);
        // What the batch pays: from here, on the harvest worker's clock, to
        // the end of everything the sync does (the guard's drop).
        let _gate = Gate::start();
        #[cfg(windows)]
        {
            let synced = heap::WRITTEN.load(std::sync::atomic::Ordering::Acquire);
            if std::panic::catch_unwind(|| sync::sync(runs, parts, seen)).is_err() {
                // (What the job that panicked held is kept and comes again
                // at the next sync, so a job that always panics says this
                // at every harvest: at most once a second.)
                static T: crate::memory::card::Rare = crate::memory::card::Rare::new();
                if let Some(times) = T.now() {
                    tracing::error!(times, "descriptor sync panicked: slots of this harvest may be missing until the next (what the job held is kept and tried again)");
                }
            }
            SYNCED.fetch_max(synced, std::sync::atomic::Ordering::AcqRel);
            line();
        }
        #[cfg(not(windows))]
        let _ = (runs, parts, seen);
    }
}

/// Nanoseconds the harvest worker spent between the start of a descriptor
/// sync and its end, since the start, plus what harvest requests waited
/// behind a pre-round ([`gate_waited`]): what batches paid for the descriptor
/// sync (`budget::Counter::HeapGateNs`, `heap_gate_ms` on the budget line).
/// Measured on the worker that the harvest's `done` waits for. With the
/// subscribers beside step 4 (2.8g, two or more harvest threads), the
/// sync's own wall is not what the batch pays: the guard counts nothing
/// there ([`Beside`]) and the worker adds its wait at the subscribers' join
/// ([`gate_waited`]).
pub(crate) static GATE_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// See [`GATE_NS`]: from [`Gate::start`] to the drop, on the caller's clock
/// (a drop guard, so a panic in between still counts and ends it).
pub(crate) struct Gate(std::time::Instant);

impl Gate {
    pub(crate) fn start() -> Gate {
        Gate(std::time::Instant::now())
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        // Beside step 4 (2.8g) the batch pays only the worker's wait at the
        // subscribers' join, which the worker counts (`gate_waited`).
        if BESIDE.get() {
            return;
        }
        let ns = self.0.elapsed().as_nanos() as u64;
        GATE_NS.fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
        crate::budget::add(crate::budget::Counter::HeapGateNs, ns);
    }
}

std::thread_local! {
    /// This thread runs the subscribers beside step 4 ([`Beside`]).
    static BESIDE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Held while the subscribers run on a harvest helper beside step 4 (2.8g,
/// `memory`'s `BesideJob`): the sync's [`Gate`] then counts nothing, as its
/// wall is not what the batch pays; the worker counts its wait at the join.
pub(crate) struct Beside(());

impl Beside {
    pub(crate) fn now() -> Beside {
        BESIDE.set(true);
        Beside(())
    }
}

impl Drop for Beside {
    fn drop(&mut self) {
        BESIDE.set(false);
    }
}

/// How far API-written slots are in place: a submission recorded after the
/// title wrote slots by API waits for an epoch at least this.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HeapEpoch(pub u64);

/// A slot: its title CPU descriptor address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SlotAddress(pub u64);

/// API writes counted before the last finished sync began.
static SYNCED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The epoch API-written slots have reached: every slot written by API
/// before the last finished sync began is made ([`written`] gives the epoch
/// of the writes so far).
pub fn synced() -> HeapEpoch {
    HeapEpoch(SYNCED.load(std::sync::atomic::Ordering::Acquire))
}

/// The epoch of every API write so far (a gate on [`synced`] reaching it
/// waits for those slots).
pub fn written() -> HeapEpoch {
    HeapEpoch(heap::WRITTEN.load(std::sync::atomic::Ordering::Acquire))
}

/// Binds the memory `view` shows into the mirror, on the title's thread at
/// the view method, so that the harvest that carries the slot also carries
/// the memory (a bind made inside the sync would reach the card one harvest
/// late). Nothing if the memory is bound already (a lock-free look).
fn bind_for(view: &View) {
    let object = |r: usize| {
        #[cfg(windows)]
        {
            host::info(r)
        }
        #[cfg(not(windows))]
        {
            let _ = r;
            None
        }
    };
    let (address, bytes) = match plan::plan(Some(view), object, false) {
        plan::Plan::Constant { address, bytes, .. } => (address, u64::from(bytes)),
        plan::Plan::Buffer { address, bytes, .. } => (address, bytes),
        _ => return,
    };
    // A view over a descriptor heap's own memory: a reader of the heap's
    // bytes on the card (counted; none is known).
    heap::count_over_heap(heap::OVER_VIEWS, address, bytes);
    if crate::memory::locate_clipped(address, bytes).is_none() {
        crate::memory::make_resident_as(address, bytes, crate::memory::asks::Asker::BufferView);
    }
}

/// A root view, vertex or index view of `[address, address + len)` is bound
/// by translation: counted if it reads a placed descriptor heap's own bytes
/// (`heap::OVER_HEAP`).
#[inline]
pub(crate) fn count_over_heap_root(address: u64, len: u64) {
    heap::count_over_heap(heap::OVER_ROOTS, address, len);
}

/// A title buffer copy of `len` bytes from `src` to `dst` is recorded:
/// counted if either end is a placed descriptor heap's own memory.
#[inline]
pub(crate) fn count_over_heap_copy(dst: u64, src: u64, len: u64) {
    if heap::over_heap(dst, len) || heap::over_heap(src, len) {
        heap::OVER_HEAP[heap::OVER_COPIES].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A harvest request waited `ns` behind a pre-round (`memory`'s `PreStop`):
/// part of what the batches pay for the descriptor sync.
pub(crate) fn gate_waited(ns: u64) {
    GATE_NS.fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
    crate::budget::add(crate::budget::Counter::HeapGateNs, ns);
}

/// (Slots whose memory was not in the mirror when made, constant buffer
/// views refused for alignment) since the start, for the bench. The new core
/// refuses none for alignment (the mirror keeps the title's addresses).
pub fn view_faults() -> (u64, u64) {
    #[cfg(windows)]
    {
        let unmirrored: u64 =
            heap::visible_heaps().iter().filter_map(|h| h.host.get()?.as_ref()).map(|host| host.unmirrored.len()).sum();
        (unmirrored, 0)
    }
    #[cfg(not(windows))]
    {
        (0, 0)
    }
}

/// The descriptor line (target `descriptor`), every 10 s while syncs run.
#[cfg(windows)]
fn line() {
    use std::sync::Mutex;
    use std::sync::atomic::Ordering::Relaxed;
    /// The counters a line takes differences of (since the start).
    #[derive(Clone, Copy)]
    struct More {
        fast: [u64; 8],
        none: [u64; 4],
        make_ns: [u64; 12],
        view_calls: u64,
        api_slot_writes: u64,
        pool_wakes: u64,
        jobs: u64,
        regions_epoch: u64,
        unmirrored_hits: u64,
        locatable_epoch: u64,
        gate_ns: u64,
        pre: [u64; 6],
        pre_sync: [u64; 6],
        not_made: [u64; 4],
        null_tables: [u64; 2],
    }
    static LAST: Mutex<Option<(std::time::Instant, [u64; 9], [u64; 10], [u64; 4], u64, More)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    if last.as_ref().is_some_and(|l| now.duration_since(l.0).as_secs() < 10) {
        return;
    }
    let done = sync::DONE.each_ref().map(|c| c.load(Relaxed));
    let kinds = host::KINDS.each_ref().map(|c| c.load(Relaxed));
    let cache = make::STATS.each_ref().map(|c| c.load(Relaxed));
    let more = More {
        fast: fast::STATS.each_ref().map(|c| c.load(Relaxed)),
        none: host::NONE.each_ref().map(|c| c.load(Relaxed)),
        make_ns: host::MAKE_NS.each_ref().map(|c| c.load(Relaxed)),
        view_calls: heap::VIEW_CALLS.load(Relaxed),
        api_slot_writes: heap::WRITTEN.load(Relaxed),
        pool_wakes: pool::wakes(),
        jobs: sync::JOBS.load(Relaxed),
        regions_epoch: crate::memory::REGIONS_EPOCH.load(Relaxed),
        unmirrored_hits: host::UNMIRRORED_HITS.load(Relaxed),
        locatable_epoch: crate::memory::locatable_epoch(),
        gate_ns: GATE_NS.load(Relaxed),
        pre: crate::memory::pre_counts(),
        pre_sync: sync::PRE.each_ref().map(|c| c.load(Relaxed)),
        not_made: texture::NOT_MADE.each_ref().map(|c| c.load(Relaxed)),
        null_tables: fold::NULL_TABLES.each_ref().map(|c| c.load(Relaxed)),
    };
    let frame = crate::frame::current();
    let Some((_, d0, k0, c0, f0, m0)) = last.replace((now, done, kinds, cache, frame, more)) else {
        return;
    };
    drop(last);
    let frames = (frame - f0).max(1) as f64;
    let d = |i: usize| (done[i] - d0[i]) as f64 / frames;
    let k = |i: usize| (kinds[i] - k0[i]) as f64 / frames;
    let c = |i: usize| (cache[i] - c0[i]) as f64 / frames;
    let syncs = (done[sync::SYNCS] - d0[sync::SYNCS]).max(1) as f64;
    // Thread nanoseconds a make, by class: the plan kinds of `host::KINDS`
    // (their slots summed), and the record-key cache's hits.
    let per_make = |ns: &[usize], n: f64| ns.iter().map(|&i| more.make_ns[i] - m0.make_ns[i]).sum::<u64>() as f64 / n.max(1.0);
    let kind_ns = |slots: &[usize]| per_make(slots, slots.iter().map(|&i| kinds[i] - k0[i]).sum::<u64>() as f64);
    let fast_hits = (more.fast[fast::VIEW_HITS] - m0.fast[fast::VIEW_HITS]) as f64;
    // (Nulls known by the record's key: the key cache's, and keys known unmirrored.)
    let null_hits = [fast::NULL_HITS, fast::TEXTURE_HITS].iter().map(|&i| more.fast[i] - m0.fast[i]).sum::<u64>() as f64
        + (more.unmirrored_hits - m0.unmirrored_hits) as f64;
    let looked = (done[sync::LOOKED] - d0[sync::LOOKED]).max(1) as f64;
    let (wall_p50, wall_p90, wall_n) = sync::walls();
    let heaps: Vec<String> = heap::visible_heaps()
        .iter()
        .map(|h| format!("{} slots {} {} start_mod_64k {:#x} {}", if h.samplers() { "samplers" } else { "views" }, h.desc.count, h.region, h.start % crate::memory::TILE, h.watch.name()))
        .collect();
    tracing::info!(
        target: "descriptor",
        "descriptor: per frame (over {frames:.0}) syncs {:.1}, slots made by API {:.0}, by byte copies {:.0} (of {:.0} looked at), retried {:.0}; \
         sync {:.3} ms a frame, {:.1} us a sync | made: none {:.0} constants {:.0} constants off 256 {:.0} buffers {:.0} raw off 16 {:.0} \
         structured off stride {:.0} textures {:.0} samplers {:.0} refused {:.0} | typed off element {} | cache calls {:.0} copies {:.0} \
         uncached {:.0} clears {:.1} | unmirrored now {} | fast_hits {:.0} fast_puts {:.0} fast_null_hits {:.0} fast_texture_hits {:.0} \
         fast_null_puts {:.0} | texture_view_hits {:.0} texture_view_puts {:.0} texture_view_stale {:.0} texture_view_hit_ns {:.0} \
         texture_not_made: no_host_copy {:.0} no_twin {:.0} waiting {:.0} unnamed {:.0} (plan path, never cached) | none_key0 {:.0} none_stale {:.0} \
         none_wrong_kind {:.0} null_already {:.0} | thread ms a frame: compare_ms {:.3} make_ms {:.3}; compare_ns_a_record {:.1}; ns a make: \
         hit_ns {:.0} null_hit_ns {:.0} none_ns {:.0} constants_ns {:.0} buffers_ns {:.0} textures_ns {:.0} samplers_ns {:.0} refused_ns {:.0} | \
         view_calls {:.0} api_slot_writes {:.0} | pool_wakes_a_sync {:.2} jobs_a_sync {:.2} | sync_wall_p50_us {:.1} sync_wall_p90_us {:.1} (last second, {} syncs) | \
         regions_epoch_moves {} ({:.2} a frame) locatable_epoch_moves {} unmirrored_hits {:.0} | gate_ms {:.3} | \
         pre: heap_pre_rounds {:.1} (empty {:.1}, with work {:.1}) heap_pre_ms {:.3} (empty ones {:.3}) cut {:.2} (with work {:.2}) waited_ms {:.3} (in gate_ms) \
         heap_pre_slots {:.0} (in the slots made by API and by byte copies above; not in the budget line's heap_sync_slots) looked {:.0} left_to_later {:.0} put_back {:.0} | views_over_heap {} records_over_heap {} roots_over_heap {} copies_over_heap {} \
         heaps_not_noted {} | null_tables: draws {:.1} dispatches {:.1} (a table with slots that have no host slot: they read null) | \
         fold {} alarms: hole_writes {} crossing_tables {} computed_into_hole {} (since the start; any above 0: the fixed fold does not hold) hole_slots {} | heaps: {}",
        d(sync::SYNCS),
        d(sync::BY_API),
        d(sync::BY_BYTES),
        d(sync::LOOKED),
        d(sync::RETRIED),
        d(sync::NANOS) / 1e6,
        (done[sync::NANOS] - d0[sync::NANOS]) as f64 / 1e3 / syncs,
        k(0),
        k(1),
        k(2),
        k(3),
        k(4),
        k(5),
        k(6),
        k(7),
        k(8),
        make::OFF_ELEMENT.load(Relaxed),
        c(0),
        c(1),
        c(2),
        c(3),
        view_faults().0,
        fast_hits / frames,
        (more.fast[fast::VIEW_PUTS] - m0.fast[fast::VIEW_PUTS]) as f64 / frames,
        (more.fast[fast::NULL_HITS] - m0.fast[fast::NULL_HITS]) as f64 / frames,
        (more.fast[fast::TEXTURE_HITS] - m0.fast[fast::TEXTURE_HITS]) as f64 / frames,
        (more.fast[fast::NULL_PUTS] - m0.fast[fast::NULL_PUTS]) as f64 / frames,
        (more.fast[fast::TEXTURE_VIEW_HITS] - m0.fast[fast::TEXTURE_VIEW_HITS]) as f64 / frames,
        (more.fast[fast::TEXTURE_VIEW_PUTS] - m0.fast[fast::TEXTURE_VIEW_PUTS]) as f64 / frames,
        (more.fast[fast::TEXTURE_VIEW_STALE] - m0.fast[fast::TEXTURE_VIEW_STALE]) as f64 / frames,
        per_make(&[host::TEXTURE_HIT], (more.fast[fast::TEXTURE_VIEW_HITS] - m0.fast[fast::TEXTURE_VIEW_HITS]) as f64),
        (more.not_made[0] - m0.not_made[0]) as f64 / frames,
        (more.not_made[1] - m0.not_made[1]) as f64 / frames,
        (more.not_made[2] - m0.not_made[2]) as f64 / frames,
        (more.not_made[3] - m0.not_made[3]) as f64 / frames,
        (more.none[host::NONE_KEY0] - m0.none[host::NONE_KEY0]) as f64 / frames,
        (more.none[host::NONE_STALE] - m0.none[host::NONE_STALE]) as f64 / frames,
        (more.none[host::NONE_WRONG_KIND] - m0.none[host::NONE_WRONG_KIND]) as f64 / frames,
        (more.none[host::NULL_ALREADY] - m0.none[host::NULL_ALREADY]) as f64 / frames,
        d(sync::COMPARE_NS) / 1e6,
        d(sync::MAKE_NS) / 1e6,
        (done[sync::COMPARE_NS] - d0[sync::COMPARE_NS]) as f64 / looked,
        per_make(&[host::HIT], fast_hits),
        per_make(&[host::NULL_HIT], null_hits),
        kind_ns(&[0]),
        kind_ns(&[1, 2]),
        kind_ns(&[3, 4, 5]),
        kind_ns(&[6]),
        kind_ns(&[7]),
        kind_ns(&[8]),
        (more.view_calls - m0.view_calls) as f64 / frames,
        (more.api_slot_writes - m0.api_slot_writes) as f64 / frames,
        (more.pool_wakes - m0.pool_wakes) as f64 / syncs,
        (more.jobs - m0.jobs) as f64 / syncs,
        wall_p50 as f64 / 1e3,
        wall_p90 as f64 / 1e3,
        wall_n,
        more.regions_epoch - m0.regions_epoch,
        (more.regions_epoch - m0.regions_epoch) as f64 / frames,
        more.locatable_epoch - m0.locatable_epoch,
        (more.unmirrored_hits - m0.unmirrored_hits) as f64 / frames,
        (more.gate_ns - m0.gate_ns) as f64 / 1e6 / frames,
        (more.pre[0] - m0.pre[0]) as f64 / frames,
        (more.pre[1] - m0.pre[1]) as f64 / frames,
        (more.pre_sync[sync::PRE_ROUNDS] - m0.pre_sync[sync::PRE_ROUNDS]) as f64 / frames,
        (more.pre[2] - m0.pre[2]) as f64 / 1e6 / frames,
        (more.pre[3] - m0.pre[3]) as f64 / 1e6 / frames,
        (more.pre[4] - m0.pre[4]) as f64 / frames,
        (more.pre_sync[sync::PRE_BEHIND] - m0.pre_sync[sync::PRE_BEHIND]) as f64 / frames,
        (more.pre[5] - m0.pre[5]) as f64 / 1e6 / frames,
        (more.pre_sync[sync::PRE_MADE] - m0.pre_sync[sync::PRE_MADE]) as f64 / frames,
        (more.pre_sync[sync::PRE_LOOKED] - m0.pre_sync[sync::PRE_LOOKED]) as f64 / frames,
        (more.pre_sync[sync::PRE_LEFT] - m0.pre_sync[sync::PRE_LEFT]) as f64 / frames,
        (more.pre_sync[sync::PRE_PUT_BACK] - m0.pre_sync[sync::PRE_PUT_BACK]) as f64 / frames,
        heap::OVER_HEAP[heap::OVER_VIEWS].load(Relaxed),
        heap::OVER_HEAP[heap::OVER_RECORDS].load(Relaxed),
        heap::OVER_HEAP[heap::OVER_ROOTS].load(Relaxed),
        heap::OVER_HEAP[heap::OVER_COPIES].load(Relaxed),
        heap::HEAP_RANGES_FULL.load(Relaxed),
        (more.null_tables[0] - m0.null_tables[0]) as f64 / frames,
        (more.null_tables[1] - m0.null_tables[1]) as f64 / frames,
        fold::fold().map_or_else(|| "off".to_string(), |f| format!("on (identity to {}, top {})", f.identity_end, f.top)),
        fold::alarms()[0],
        fold::alarms()[1],
        fold::alarms()[2],
        fold::hole_slots().map_or_else(|| "0".to_string(), |(n, lo, hi)| format!("{n} (lowest {lo:#x}, highest {hi:#x})")),
        heaps.join("; "),
    );
}

/// What the test bed (`victory-proof`, proof `heaps`) drives: the title's
/// own calls with plain types. No title data.
#[cfg(windows)]
pub mod harness {
    use super::heap;

    /// A shader-visible heap of `count` slots of `kind` placed at title
    /// memory `at` (told to the spine already); its first record. Kept for
    /// the run.
    pub fn heap(kind: u32, count: u32, at: u64) -> Option<u64> {
        let step = heap::increment(kind)?;
        #[repr(C)]
        struct Extended(heap::HeapDesc, u64, u64);
        let e = Extended(heap::HeapDesc { kind, count, flags: 1, nodes: 1 }, at, u64::from(step) * u64::from(count));
        let mut out: crate::object::This = std::ptr::null();
        let hr = heap::create_heap(std::ptr::null(), &e.0, &heap::HEAP_IIDS[0], &mut out);
        (hr == crate::object::S_OK).then_some(at)
    }

    /// A view heap shaders do **not** read, of `count` slots placed at
    /// memory `at` (the title's staging heaps: views are made there by API
    /// and copied into the heap shaders read as bytes, so a record's first
    /// sight by the sync is a byte copy). Its first record. Kept for the run.
    pub fn staging_heap(count: u32, at: u64) -> Option<u64> {
        #[repr(C)]
        struct Extended(heap::HeapDesc, u64, u64);
        let e = Extended(heap::HeapDesc { kind: heap::VIEWS_KIND, count, flags: 0, nodes: 1 }, at, 32 * u64::from(count));
        let mut out: crate::object::This = std::ptr::null();
        let hr = heap::create_heap(std::ptr::null(), &e.0, &heap::HEAP_IIDS[0], &mut out);
        (hr == crate::object::S_OK).then_some(at)
    }

    /// `CreatePlacedShaderResourceViewX` / `...UnorderedAccessViewX` of a
    /// 2D texture placed at `address`, with view dimension `dimension` (the
    /// host's numbers). With texture views off (the default) its slots are
    /// null views of that dimension and no texture is asked for.
    pub fn placed_texture(handle: u64, unordered: bool, address: u64, dimension: u32) {
        let mut resource = [0u32; 14];
        resource[0] = 3;
        let mut desc = [0u32; 16];
        desc[1] = dimension;
        (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
        if unordered {
            heap::create_placed_uav(std::ptr::null(), &resource, &desc, handle);
        } else {
            heap::create_placed_srv(std::ptr::null(), &resource, &desc, handle);
        }
    }

    /// Whether texture views are made (`VICTORY_TEXTURE_VIEWS=1`).
    pub fn texture_views() -> bool {
        super::texture::views_on()
    }

    /// The key cache's counters since the start: view hits, views put, null
    /// hits, texture-null hits, nulls put (`fast::STATS`).
    pub fn key_cache() -> [u64; 5] {
        std::array::from_fn(|i| super::fast::STATS[i].load(std::sync::atomic::Ordering::Relaxed))
    }

    /// `CreatePlacedShaderResourceViewX` / `...UnorderedAccessViewX` of a
    /// buffer at `base` with the host-layout view description `view`.
    pub fn placed_buffer(handle: u64, unordered: bool, base: u64, bytes: u64, view: [u32; 10]) {
        let mut resource = [0u32; 14];
        resource[0] = 1;
        (resource[4], resource[5]) = (bytes as u32, (bytes >> 32) as u32);
        let mut desc = [0u32; 16];
        desc[..10].copy_from_slice(&view);
        (desc[10], desc[11]) = (base as u32, (base >> 32) as u32);
        if unordered {
            heap::create_placed_uav(std::ptr::null(), &resource, &desc, handle);
        } else {
            heap::create_placed_srv(std::ptr::null(), &resource, &desc, handle);
        }
    }

    /// `CreateConstantBufferView`.
    pub fn cbv(handle: u64, address: u64, size: u32) {
        heap::create_cbv(std::ptr::null(), &[address as u32, (address >> 32) as u32, size, 0], handle);
    }

    /// `CopyDescriptorsSimple` of view records.
    pub fn copy(dst: u64, src: u64, count: u32) {
        heap::copy_simple(std::ptr::null(), count, dst, src, heap::VIEWS_KIND);
    }

    /// The host heap behind the heap at `start`, and its strides table's address.
    pub fn host(start: u64) -> Option<(windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap, Option<u64>)> {
        super::host_heap(start as usize)
    }

    /// The strides table's word for slot `index` of the heap at `start`.
    pub fn stride(start: u64, index: u32) -> Option<u32> {
        let h = heap::visible_heaps().into_iter().find(|h| h.start == start)?;
        h.host.get()?.as_ref()?.stride(index)
    }

    /// N2: the strides table's words at title slot `index`'s host slot and at its twin.
    pub fn stride_slots(start: u64, index: u32) -> [Option<u32>; 2] {
        let Some(h) = heap::visible_heaps().into_iter().find(|h| h.start == start) else { return [None; 2] };
        let Some(Some(host)) = h.host.get() else { return [None; 2] };
        host.host_slots(index).map(|s| s.and_then(|s| host.stride_at(s)))
    }

    /// D2: the view heap's fold (None: off or not needed).
    pub fn fold() -> Option<victory_shader::emit::HeapFold> {
        super::fold::fold()
    }

    /// D2: the fold's alarms since the start: title views written into a
    /// hole, tables crossing a piece, lanes whose computed index fell into a
    /// hole (read from the alarm buffer).
    pub fn fold_alarms() -> [u64; 3] {
        super::fold::alarms()
    }

    /// D2: the card address of the alarm buffer shaders count computed
    /// indices into a hole in (bound as `u<SLOT_HEAP_GUARD>`).
    pub fn fold_guard() -> Option<u64> {
        super::fold::guard_gpu()
    }

    /// D2: what a table at `handle` with its last entry at dword
    /// `last_dword` reads, as a list binding it counts it (`bind.rs`): (any
    /// slot null for want of a host slot, crossing a piece of the fold).
    pub fn table_reads(handle: u64, last_dword: u32) -> (bool, bool) {
        super::table_reads(handle, last_dword)
    }

    /// D2: the host slot of title slot `index` of the heap at `start`.
    pub fn host_slot(start: u64, index: u32) -> Option<u32> {
        let h = heap::visible_heaps().into_iter().find(|h| h.start == start)?;
        h.host.get()?.as_ref()?.host_slot(index)
    }

    /// The key a slot was last made from (0: null).
    pub fn made(start: u64, index: u32) -> Option<u64> {
        let h = heap::visible_heaps().into_iter().find(|h| h.start == start)?;
        Some(h.host.get()?.as_ref()?.made_key(index))
    }

    /// The syncs' counters since the start: syncs, slots made by API, by
    /// byte copies, slots looked at, retried, nanoseconds, dirty ranges,
    /// nanoseconds comparing, nanoseconds making.
    ///
    /// The nanoseconds are **what the batches paid**: the harvest worker's
    /// wall from the start of each sync to its end ([`super::GATE_NS`],
    /// `heap_gate_ms` on the budget line), which the proof's speed checks
    /// read. It is never less than the sync's own wall ([`sync_ns`]).
    pub fn done() -> [u64; 9] {
        let mut d = super::sync::DONE.each_ref().map(|c| c.load(std::sync::atomic::Ordering::Relaxed));
        d[super::sync::NANOS] = super::GATE_NS.load(std::sync::atomic::Ordering::Relaxed);
        d
    }

    /// The syncs' own wall since the start, nanoseconds (`heap_sync_ms` on
    /// the budget line).
    pub fn sync_ns() -> u64 {
        super::sync::DONE[super::sync::NANOS].load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Host writes left out since the start: null makes whose slot already
    /// showed exactly that null and strides word.
    pub fn nulls_not_written() -> u64 {
        super::host::NONE[super::host::NULL_ALREADY].load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The pre-rounds since the start: rounds, of them with nothing dirty,
    /// nanoseconds of the harvest worker in all of them, in the empty ones,
    /// rounds a harvest request came behind, nanoseconds such requests
    /// waited (counted in [`done`]'s nanoseconds too: the batches paid
    /// them); then of the pre-rounds' syncs: rounds with work, slots made
    /// (`heap_pre_slots`: not in `heap_sync_slots`), records looked at,
    /// records left to a later round, slots put back, rounds with work that
    /// a harvest was asked for behind.
    pub fn pre() -> [u64; 12] {
        let mut out = [0; 12];
        out[..6].copy_from_slice(&crate::memory::pre_counts());
        for (to, from) in out[6..].iter_mut().zip(&super::sync::PRE) {
            *to = from.load(std::sync::atomic::Ordering::Relaxed);
        }
        out
    }

    /// Whether a pre-round's jobs are under way right now (a harvest asked
    /// for at this moment comes behind a pre-round with work).
    pub fn pre_working() -> bool {
        super::sync::PRE_WORKING.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Sets the idle harvest worker's wait before a pre-round, microseconds
    /// (0: no pre-rounds), and returns what it was. Takes effect at the
    /// worker's next wake (a harvest).
    pub fn set_pre_us(us: u64) -> u64 {
        crate::memory::set_pre_us(us)
    }

    /// Times the sync pool's helpers were woken, since the start.
    pub fn pool_wakes() -> u64 {
        super::pool::wakes()
    }

    /// Slots made per kind since the start (`host::KINDS`).
    pub fn kinds() -> [u64; 10] {
        super::host::KINDS.each_ref().map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The gate metric is the wall between the start of the sync and its
    /// end on the worker's clock, counted even when the sync panics, and it
    /// is on the budget line.
    #[test]
    fn the_gate_counts_the_workers_wall_from_start_to_end() {
        use crate::budget::{Counter, total};
        let read = || (GATE_NS.load(std::sync::atomic::Ordering::Relaxed), total(Counter::HeapGateNs));
        let before = read();
        {
            let _gate = Gate::start();
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        let after = read();
        assert!(after.0 - before.0 >= 3_000_000, "{}", after.0 - before.0);
        assert!(after.1 - before.1 >= 3_000_000, "the budget line's counter takes the same wall");
        let r = std::panic::catch_unwind(|| {
            let _gate = Gate::start();
            std::thread::sleep(std::time::Duration::from_millis(2));
            panic!("a sync that panics");
        });
        assert!(r.is_err());
        assert!(read().0 - after.0 >= 2_000_000);
    }
}
