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

use super::heap::Slots;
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
        let views = if fits(UNCAPPED_VIEWS) { UNCAPPED_VIEWS } else { PORTABLE_VIEWS };
        victory_shader::emit::set_view_heap_limit(views - 1);
        tracing::info!(views, "host view heaps hold {views} views; view indices clamp to the null slot at the end");
        views
    })
}

/// Shards of the per-slot locks: whoever makes a slot holds its lock.
const LOCKS: usize = 512;
/// Shards of the kept objects.
const KEPT: usize = 64;

pub(crate) struct HostHeap {
    pub heap: ID3D12DescriptorHeap,
    cpu: usize,
    pub gpu: u64,
    step: u32,
    /// Title slots that have host slots (fewer than the title's when the
    /// host caps the heap: the rest read the null slot).
    pub count: u32,
    sampler: bool,
    /// The record key (`record::key_of`) each slot was last made from; 0:
    /// null. What the diff worker compares a record against.
    made: Box<[AtomicU64]>,
    /// What each host slot is known to show: [`round::UNKNOWN`], or a typed
    /// null with its strides word ([`round::shown`]). Written under the
    /// slot's lock by every host write: a write that is not such a null
    /// stores unknown.
    shown: Box<[AtomicU64]>,
    locks: [Mutex<()>; LOCKS],
    /// View heaps: the bytes per element of the buffer view at each slot,
    /// for shaders that pick buffers by a computed index
    /// (`victory_shader::emit::SLOT_STRIDES`): an upload buffer of
    /// `SLOT_STRIDES_COUNT` dwords, its card address and its mapping.
    strides: Option<(ID3D12Resource, u64, usize)>,
    /// The host texture each slot shows: its serial and a weak reference,
    /// **not** the texture (2.5's budget policy lets idle ones go, and
    /// [`HostHeap::evict_textures`] writes their slots null).
    kept: Box<[Mutex<crate::texture::policy::Book<Shown>>]>,
    /// Slots left null because their memory is not in the mirror yet, and
    /// slots showing a texture (or waiting for one): made again when the
    /// mirror or 2.5 can make them ([`HostHeap::retry`], `retexture`).
    pub unmirrored: Slots,
    /// The locatable epoch (`memory::locatable_epoch`) the unmirrored slots
    /// were last retried at: they are retried only when it has moved.
    retried_at: AtomicU64,
    /// Record keys found unmirrored, until something becomes locatable.
    unmirrored_keys: round::UnmirroredKeys,
    /// Slots null for want of a host texture (refused, past the room).
    pub textures: Slots,
    /// Slots written null because their texture was let go: made again when
    /// asked for (the title re-creates most views every frame).
    pub evicted: Slots,
    /// Slots null until a filled texture's first upload is recorded, by
    /// the texture's serial (taken by [`HostHeap::take_waiting`]).
    upload_wait: Mutex<std::collections::HashMap<u32, Vec<u32>>>,
    /// Slots that keep an object (`kept`), so a slot that keeps none skips its lock.
    keeping: Slots,
    /// Descriptors by record key (`super::fast`).
    fast: Option<super::fast::Fast>,
    /// The typed null block ([`Nulls`]); none: nulls are made in place.
    nulls: Option<Nulls>,
}

// SAFETY: D3D12 objects are free-threaded; the strides mapping is written
// one aligned dword at a time.
unsafe impl Send for HostHeap {}
unsafe impl Sync for HostHeap {}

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
        // The last view slot is the null slot shaders clamp to.
        let count = if sampler { title_count.min(size) } else { title_count.min(size - 1) };
        // shortcut: (carried over from the old core) title slots past the
        // host's cap read the null slot.
        if count < title_count {
            tracing::warn!(title_count, count, "host heap capped: title slots past it read the null slot");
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
        let h = HostHeap {
            heap,
            cpu,
            gpu,
            step,
            count,
            sampler,
            made: (0..count).map(|_| AtomicU64::new(0)).collect(),
            shown: (0..count).map(|_| AtomicU64::new(round::UNKNOWN)).collect(),
            locks: [const { Mutex::new(()) }; LOCKS],
            strides,
            kept: (0..KEPT).map(|_| Mutex::new(Default::default())).collect(),
            unmirrored: Slots::new(count as usize),
            retried_at: AtomicU64::new(u64::MAX),
            unmirrored_keys: round::UnmirroredKeys::new(),
            textures: Slots::new(count as usize),
            evicted: Slots::new(count as usize),
            upload_wait: Mutex::new(Default::default()),
            keeping: Slots::new(count as usize),
            fast: super::fast::Fast::new(device, sampler),
            nulls: Nulls::new(device, sampler),
        };
        let started = std::time::Instant::now();
        match h.fill_null(device, kind, size) {
            // Every slot shows the null view (the plain sampler), strides word 0.
            Ok(()) => {
                let null = round::shown(if sampler { round::NullKind::Sampler } else { round::NullKind::VIEW }, 0);
                for s in h.shown.iter() {
                    s.store(null, Ordering::Relaxed);
                }
            }
            Err(e) => tracing::warn!(error = %e, "host descriptor heap not made null"),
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

    fn cpu(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.cpu + index as usize * self.step as usize }
    }

    /// The key slot `index` was last made from (0: null), without its lock.
    pub fn made_key(&self, index: u32) -> u64 {
        self.made.get(index as usize).map_or(0, |k| k.load(Ordering::Acquire))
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

    /// Makes slot `index` from the record at title `handle`, read now under
    /// the slot's lock: unless the slot was made from that record already
    /// (`force`: make it anyway). Whether it was made. (Slots written by API
    /// and retried slots: read last.)
    pub fn make(&self, device: &ID3D12Device, index: u32, handle: u64, force: bool, raw_constants: bool) -> bool {
        if index >= self.count {
            return false;
        }
        let started = crate::clock::Instant::now();
        let _lock = self.locks[index as usize % LOCKS].lock().unwrap_or_else(|e| e.into_inner());
        let mut words = [0u8; 12];
        crate::memory::read_title(handle, &mut words);
        let w = |i: usize| u32::from_le_bytes(words[4 * i..4 * i + 4].try_into().unwrap_or_default());
        let key = record::key_of([w(0), w(1), w(2)]);
        self.make_locked(device, index, key, force, raw_constants, started)
    }

    /// Makes slot `index` from record key `key`, which the caller read from
    /// the slot's record after this harvest's reset (the byte compare: one
    /// read of the dirty range serves the compare and the make; a write
    /// after that read dirtied its page again and is the next harvest's).
    /// Whether it was made.
    pub fn make_key(&self, device: &ID3D12Device, index: u32, key: u64, raw_constants: bool) -> bool {
        if index >= self.count {
            return false;
        }
        let started = crate::clock::Instant::now();
        let _lock = self.locks[index as usize % LOCKS].lock().unwrap_or_else(|e| e.into_inner());
        self.make_locked(device, index, key, false, raw_constants, started)
    }

    /// [`make`](Self::make) with the slot's lock held and its record's key read.
    fn make_locked(&self, device: &ID3D12Device, index: u32, key: u64, force: bool, raw_constants: bool, started: crate::clock::Instant) -> bool {
        let done = |class: usize| {
            if let Some(k) = self.made.get(index as usize) {
                k.store(key, Ordering::Release);
            }
            MAKE_NS[class].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
            true
        };
        if !force && key == self.made_key(index) {
            // Asked for again with the same record. A slot showing a texture
            // tells the texture it is still wanted (what keeps it from the
            // budget policy); one nulled by eviction is made again.
            self.seen_again(index);
            if !crate::texture::policy::needs_make(true, false, self.evicted.contains(index)) {
                return false;
            }
        }
        // No view in the record (data, zeros): the null view, never the plan path.
        if key == 0 {
            KINDS[0].fetch_add(1, Ordering::Relaxed);
            NONE[NONE_KEY0].fetch_add(1, Ordering::Relaxed);
            self.write_null(device, index, if self.sampler { round::NullKind::Sampler } else { round::NullKind::VIEW }, 0);
            self.settle(index, false, false);
            return done(0);
        }
        // (Not a constant record while T2's raw form is on: the key does not
        // say the form, and the caches hold what the other form makes.)
        let keyed = !(raw_constants && key >> 62 == 1);
        // A record seen before: one look-up, and one copy (a view, made once
        // in the cache: the slot then shows a mirror view or a sampler, keeps
        // no object, and is neither unmirrored nor a texture) or its null.
        // shortcut: a key found here (or known unmirrored, below) is not
        // looked up in the view table again: a view whose resource was
        // released since keeps its cached result in slots copied later,
        // until a region leaves or something becomes locatable (ledger).
        if keyed
            && let Some(fast) = &self.fast
            && let Some((cached, stride)) = fast.find(device, key, self.cpu(index))
        {
            return match cached {
                round::Cached::View(_) => {
                    if !self.sampler {
                        self.write_stride(index, stride);
                    }
                    // A view: no typed null.
                    self.show(index, round::UNKNOWN);
                    self.settle(index, false, false);
                    done(HIT)
                }
                round::Cached::Null(kind) => {
                    self.write_null(device, index, kind, stride);
                    self.settle(index, false, false);
                    done(NULL_HIT)
                }
                round::Cached::Texture(kind) => {
                    self.write_null(device, index, kind, stride);
                    self.settle(index, false, true);
                    done(NULL_HIT)
                }
            };
        }
        // Read before the mirror is looked up: a record found unmirrored is
        // known as such only until the first moves, and a view made of a
        // mirror place is kept only if no region left since the second.
        let locatable = crate::memory::locatable_epoch();
        let regions = crate::memory::REGIONS_EPOCH.load(Ordering::Acquire);
        // A record found unmirrored before, and nothing became locatable
        // since: its null again, without the plan and the look-up.
        if keyed && let Some((kind, stride)) = self.unmirrored_keys.get(key, locatable) {
            self.write_null(device, index, kind, stride);
            self.settle(index, true, false);
            UNMIRRORED_HITS.fetch_add(1, Ordering::Relaxed);
            return done(NULL_HIT);
        }
        // (The resource object stays held while the slot is made.)
        let held = record::view_held(key);
        // A sampler heap holds samplers only; a view heap no samplers.
        let view = held.as_ref().map(|(v, _)| v.clone()).filter(|v| v.is_sampler() == self.sampler);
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
        let class = count(&plan);
        if matches!(plan, Plan::Nothing) {
            // Why the slot holds no view: a view that is gone, or one of the
            // other heap kind.
            NONE[if held.is_none() { NONE_STALE } else { NONE_WRONG_KIND }].fetch_add(1, Ordering::Relaxed);
        }
        let stride = if self.sampler { 0 } else { plan::stride_word(view.as_ref(), object) };
        // Plans that are a null whatever the mirror holds: no view, a refused
        // one, a texture while texture views are off (PM, 2026-11-30;
        // `make::make`). Written from the typed null block, and remembered
        // for the key.
        let texture = matches!(plan, Plan::Texture { .. });
        if (matches!(plan, Plan::Nothing | Plan::Refused { .. }) || (texture && !super::texture::views_on()))
            && let Some(kind) = round::null_kind(&plan, false, self.sampler)
        {
            self.write_null(device, index, kind, stride);
            // (A texture not shown stays among those wanting one: `retexture`.)
            self.settle(index, false, texture);
            if keyed && let Some(fast) = &self.fast {
                fast.put_null(key, if texture { round::Cached::Texture(kind) } else { round::Cached::Null(kind) }, stride);
            }
            return done(class);
        }
        // Views whose descriptor cannot change while their key holds: made
        // once, in the key cache, and copied from there.
        // (T2's raw constant views are left out: the key does not say the form.)
        if keyed
            && matches!(plan, Plan::Constant { as_raw: false, .. } | Plan::Buffer { .. } | Plan::Sampler(_) | Plan::ConsoleSampler(_))
            && let Some(fast) = &self.fast
            && let Some((copied, made)) = fast.put(device, key, regions, stride, self.cpu(index), |to| {
                let made = make::make(device, &plan, view.as_ref(), to);
                // (A typed view off its element is a null of the plan's kind
                // for as long as the mirror place holds: kept like a view.)
                (matches!(made, Made::View(None) | Made::Null), made)
            })
        {
            if copied {
                if !self.sampler {
                    self.write_stride(index, stride);
                }
                self.show(index, round::UNKNOWN);
                self.settle(index, false, false);
                return done(class);
            }
            // Not in the mirror (the only make of these plans that is not
            // kept): the null of the view's kind, until something becomes
            // locatable.
            debug_assert!(matches!(made, Some(Made::Unmirrored)));
            if let Some(kind) = round::null_kind(&plan, false, self.sampler) {
                self.write_null(device, index, kind, stride);
                self.settle(index, true, false);
                self.unmirrored_keys.put(key, locatable, kind, stride);
                return done(class);
            }
        }
        // In place: texture views (they keep their texture), T2's raw
        // constants, and anything the key cache had no slot for.
        let made = if self.sampler && matches!(plan, Plan::Nothing) {
            make::null_sampler(device, self.cpu(index));
            Made::Null
        } else {
            make::make(device, &plan, view.as_ref(), self.cpu(index))
        };
        // A host write that is not one of the typed nulls: unknown.
        self.show(index, round::UNKNOWN);
        let waiting = matches!(made, Made::Texture);
        let kept = match made {
            Made::View(kept) => {
                self.unmirrored.remove(index);
                kept
            }
            Made::Unmirrored => {
                self.unmirrored.put(index);
                None
            }
            Made::Waiting(serial) => {
                self.unmirrored.remove(index);
                self.upload_wait.lock().unwrap_or_else(|e| e.into_inner()).entry(serial).or_default().push(index);
                None
            }
            Made::Texture | Made::Null => {
                self.unmirrored.remove(index);
                None
            }
        };
        if waiting {
            self.textures.put(index);
        } else {
            self.textures.remove(index);
        }
        self.evicted.remove(index);
        let shape = match plan {
            Plan::Texture { unordered, dimension } => (unordered, dimension),
            _ => (false, 0),
        };
        self.keep(index, kept, shape);
        if !self.sampler {
            self.write_stride(index, stride);
        }
        done(class)
    }

    /// The sets of a slot that now keeps no texture and waits for no upload:
    /// whether its memory is not in the mirror, and whether it is a texture
    /// not shown (made again at `retexture`).
    fn settle(&self, index: u32, unmirrored: bool, texture: bool) {
        if unmirrored {
            self.unmirrored.put(index);
        } else {
            self.unmirrored.remove(index);
        }
        if texture {
            self.textures.put(index);
        } else {
            self.textures.remove(index);
        }
        self.evicted.remove(index);
        self.keep(index, None, (false, 0));
    }

    /// Makes slot `index` the null `kind` with strides word `stride`, from
    /// the typed null block. **No write** when the slot is known to show
    /// exactly that null and strides word already (counted); a slot whose
    /// state is unknown is always written. Under the slot's lock.
    fn write_null(&self, device: &ID3D12Device, index: u32, kind: round::NullKind, stride: u32) {
        let Some(shows) = self.shown.get(index as usize) else { return };
        let Some(new) = round::null_write(shows.load(Ordering::Relaxed), kind, stride) else {
            NONE[NULL_ALREADY].fetch_add(1, Ordering::Relaxed);
            return;
        };
        match &self.nulls {
            // SAFETY: a slot of the null block (a CPU-side heap of ours, made
            // once and never written again) to a slot of the host heap.
            Some(nulls) => unsafe { device.CopyDescriptorsSimple(1, self.cpu(index), nulls.at(kind), nulls.kind) },
            None => make::null_of(device, kind, self.cpu(index)),
        }
        if !self.sampler {
            self.write_stride(index, stride);
        }
        shows.store(new, Ordering::Relaxed);
    }

    /// Notes what slot `index` shows now (under its lock); what it showed.
    fn show(&self, index: u32, shows: u64) -> u64 {
        self.shown.get(index as usize).map_or(round::UNKNOWN, |s| s.swap(shows, Ordering::Relaxed))
    }

    /// The slots that waited for the first upload of the textures with these
    /// serials (now recorded, or given up): to be made again.
    pub fn take_waiting(&self, ready: &[u32]) -> Vec<u32> {
        let mut w = self.upload_wait.lock().unwrap_or_else(|e| e.into_inner());
        if w.is_empty() {
            return Vec::new();
        }
        ready.iter().filter_map(|s| w.remove(s)).flatten().collect()
    }

    /// A slot whose record is unchanged was looked at again (asked for, or in
    /// a dirty tile): its texture is still wanted. Whether the slot was
    /// nulled by eviction (then it is made again).
    pub fn seen_again(&self, index: u32) -> bool {
        if self.keeping.contains(index)
            && let Some(t) = self.kept[index as usize % KEPT].lock().unwrap_or_else(|e| e.into_inner()).payload(index).and_then(|s| s.weak.upgrade())
        {
            t.touch_coarse();
        }
        self.evicted.contains(index)
    }

    /// Records the texture slot `index` shows (a weak reference and its
    /// serial; `shape` is the view's kind and dimension, for the null view
    /// written if it goes). Called with the slot's lock held and `kept`
    /// alive, so a texture is never let go before its slot has its serial.
    fn keep(&self, index: u32, kept: Option<super::texture::Kept>, shape: (bool, u32)) {
        if kept.is_none() && !self.keeping.contains(index) {
            return;
        }
        let mut shard = self.kept[index as usize % KEPT].lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = kept {
            self.keeping.put(index);
            shard.show(index, t.serial, Shown { weak: std::sync::Arc::downgrade(&t), unordered: shape.0, dimension: shape.1 });
        } else {
            self.keeping.remove(index);
            shard.clear(index);
        }
    }

    /// Writes null into every slot showing a texture whose serial is in
    /// `gone` (let go by 2.5's policy) and notes them as evicted: they are made
    /// again when asked for. Harvest worker; not inside a slot's lock. How many.
    pub fn evict_textures(&self, device: &ID3D12Device, gone: &std::collections::HashSet<u32>) -> u64 {
        if self.sampler || gone.is_empty() {
            return 0;
        }
        // Slots waiting for the first upload of a texture that has gone: null
        // already; made again when asked for.
        {
            let mut w = self.upload_wait.lock().unwrap_or_else(|e| e.into_inner());
            for s in gone {
                for slot in w.remove(s).into_iter().flatten() {
                    self.evicted.put(slot);
                }
            }
        }
        let mut candidates = Vec::new();
        for shard in self.kept.iter() {
            let shard = shard.lock().unwrap_or_else(|e| e.into_inner());
            candidates.extend(shard.candidates(gone));
        }
        let mut nulled = 0;
        for index in candidates {
            let _lock = self.locks[index as usize % LOCKS].lock().unwrap_or_else(|e| e.into_inner());
            let mut shard = self.kept[index as usize % KEPT].lock().unwrap_or_else(|e| e.into_inner());
            // Still showing a texture that went (the slot may have been made
            // again since the candidates were listed).
            let Some(Shown { unordered, dimension, .. }) = shard.evict(index, gone) else { continue };
            drop(shard);
            self.keeping.remove(index);
            if unordered {
                make::null_uav(device, false, dimension, self.cpu(index));
            } else {
                make::null_texture(device, dimension, self.cpu(index));
            }
            // A host write that is not one of the sync's typed nulls (the
            // strides word is the texture view's): unknown, under the lock.
            self.show(index, round::UNKNOWN);
            self.evicted.put(index);
            nulled += 1;
        }
        NULLED.fetch_add(nulled, Ordering::Relaxed);
        nulled
    }

    /// The strides table's word for slot `index` (the test bed).
    pub fn stride(&self, index: u32) -> Option<u32> {
        let (_, _, data) = self.strides.as_ref()?;
        // SAFETY: inside the mapping.
        (index < victory_shader::emit::SLOT_STRIDES_COUNT).then(|| unsafe { (*data as *const u32).add(index as usize).read_volatile() })
    }

    fn write_stride(&self, index: u32, word: u32) {
        if let Some((_, _, data)) = &self.strides
            && index < victory_shader::emit::SLOT_STRIDES_COUNT
        {
            // SAFETY: inside the mapping; shaders read it while we write (an
            // aligned dword: either value is one the slot had).
            unsafe { (*data as *mut u32).add(index as usize).write_volatile(word) };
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

/// Counters of the descriptor line (since the last line): slots made by
/// plan kind, and views off their element.
pub(crate) static KINDS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

/// Thread nanoseconds of the makes, since the start: by plan kind as
/// [`KINDS`] (slots 0-8, the plan path), and slot [`HIT`] the makes that
/// were one copy from the record-key cache (`fast`).
pub(crate) static MAKE_NS: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];
pub(crate) const HIT: usize = 9;
/// [`MAKE_NS`]: the makes that were a null known by the record's key (the
/// key cache's nulls and texture nulls, and keys known unmirrored).
pub(crate) const NULL_HIT: usize = 10;

/// "made: none" split, since the start: the slot held data (key 0), a view
/// that is gone (stale), a view of the other heap kind (the last two: plan
/// path only, the first time a key is seen); and null makes of any kind
/// (none, refused, texture not shown, unmirrored) whose slot already showed
/// exactly that null and strides word: **not written**.
pub(crate) static NONE: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
pub(crate) const NONE_KEY0: usize = 0;
pub(crate) const NONE_STALE: usize = 1;
pub(crate) const NONE_WRONG_KIND: usize = 2;
pub(crate) const NULL_ALREADY: usize = 3;

/// Slots made null from a record key known to be unmirrored (no plan, no
/// mirror look-up), since the start.
pub(crate) static UNMIRRORED_HITS: AtomicU64 = AtomicU64::new(0);

/// The [`KINDS`] slots: nothing, constants, constants off 256 (CBV form),
/// buffers, raw off 16, structured off stride, textures, samplers, refused.
/// The slot counted.
fn count(plan: &Plan) -> usize {
    let i = match plan {
        Plan::Nothing => 0,
        Plan::Constant { .. } if plan.off_spec() => 2,
        Plan::Constant { .. } => 1,
        Plan::Buffer { off: Some(plan::Off::Raw16), .. } => 4,
        Plan::Buffer { off: Some(plan::Off::Stride), .. } => 5,
        Plan::Buffer { .. } => 3,
        Plan::Texture { .. } => 6,
        Plan::Sampler(_) | Plan::ConsoleSampler(_) => 7,
        Plan::Refused { .. } => 8,
    };
    KINDS[i].fetch_add(1, Ordering::Relaxed);
    i
}
