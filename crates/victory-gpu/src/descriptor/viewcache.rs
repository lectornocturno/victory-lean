//! Host descriptors made once and copied (`VICTORY_VIEW_CACHE`; review
//! target 3, step 1).
//!
//! Every host slot was made with a fresh `Create*View`: some 75,000 a frame
//! in the world, about a microsecond each under Wine (vkd3d-proton writes
//! each through a Vulkan call that crosses into the Unix side). Most are
//! the same few thousand views again. Here each distinct view is made once
//! in a heap the card never reads, and a slot that wants it gets a copy
//! (`CopyDescriptorsSimple`: a memory copy inside vkd3d-proton).
//!
//! The key is what the host call would have been given, after all of our
//! own choices: the host resource (its pointer), the kind of view and every
//! field of its final description. A cached descriptor is therefore the
//! one the call would make now, by construction: no generation of our host
//! copies can make it stale, since a replaced copy is another resource and
//! another key. What could make it wrong is a pointer reused by a new
//! resource; an entry holds a reference to its resource, so the pointer
//! cannot be reused while the entry lives, and the card never reads a
//! descriptor of freed memory from here. Entries a frame did not use for
//! [`AGE`] frames are let go (and their references with them), so a host
//! copy we released is held at most that long more.
//!
//! `VICTORY_VIEW_CACHE=1` on, `alt` twenty seconds off and twenty on in
//! turn (each change in the log; the cache is emptied when it goes off),
//! unset off: every view made with its host call, as before.
//!
//! On this line `VICTORY_VIEW_CACHE=2` (`alt2`) is level 1: of what level 2
//! added on our own line, the heap pass ahead of the submit thread is this
//! line's own (`VICTORY_HEAP_SYNC_ASIDE`, on unless 0), and the memo of
//! buffer views' look-ups is not here (this line's buffer views have raw
//! twins and homes of their own bytes, and no count of the buffer tables'
//! changes to trust a remembered look-up by).
//! `VICTORY_VIEW_CACHE_CHECK=1`: every hit also compares its resource with
//! what it was when the entry was made (description and address); a
//! mismatch is counted, said, and the view made afresh.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

/// Frames an entry stays after its last use (`VICTORY_VIEW_CACHE_AGE`,
/// default 8: at the picker some views come back every 5 frames).
fn age() -> u64 {
    static AGE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *AGE.get_or_init(|| {
        std::env::var("VICTORY_VIEW_CACHE_AGE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(8).clamp(1, 1000)
    })
}
/// Shards of each cache (each with its own lock and its own slots).
const SHARDS: usize = 64;

/// What `VICTORY_VIEW_CACHE` says: the level it asks for (0 off; 1 the
/// cache; 2 the same on this line, see the module's comment), and whether
/// in turn with off (`alt`, `alt2`).
fn mode() -> (u8, bool) {
    static MODE: std::sync::OnceLock<(u8, bool)> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_VIEW_CACHE").as_deref() {
        Ok("1") => (1, false),
        Ok("2") => (2, false),
        Ok("alt") => (1, true),
        Ok("alt2") => (2, true),
        _ => (0, false),
    })
}

fn check() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_VIEW_CACHE_CHECK").as_deref() == Ok("1"))
}

/// Whether the cache (and the host heaps' slot locks, `HostHeap::mirror`)
/// is on now.
pub(crate) fn on() -> bool {
    level() >= 1
}

/// The level in force now ([`mode`]).
fn level() -> u8 {
    match mode() {
        (level, false) => level,
        (level, true) => {
            static EPOCH: std::sync::OnceLock<crate::clock::Instant> = std::sync::OnceLock::new();
            let on = (EPOCH.get_or_init(crate::clock::Instant::now).elapsed().as_secs() / 20) % 2 == 1;
            static LAST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);
            let last = LAST.swap(u8::from(on), Relaxed);
            if last != u8::from(on) {
                if !on && last == 1 {
                    clear();
                }
                // (Said as `=alt` for both levels: `gamelab phases` reads it.)
                tracing::info!(
                    "host views copied from made ones from now (VICTORY_VIEW_CACHE=alt): {}",
                    if !on {
                        "off, every view made with its host call"
                    } else {
                        "ON"
                    }
                );
            }
            if on { level } else { 0 }
        }
    }
}

/// Counters: 0, 1: host view calls made (misses, and every view with the
/// cache off) on the submit thread, on others (all counted as others here);
/// 2, 3: hits (copies) the same; 8: entries let go by age; 9: views made
/// without an entry (shard full); 10: check mismatches; 11: views not
/// cacheable (an unknown dimension); 12, 13: waits on a shard's lock and
/// their nanoseconds.
pub(crate) static STATS: [AtomicU64; 14] = [const { AtomicU64::new(0) }; 14];

/// Entries now, both caches (a level).
static ENTRIES: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    resource: usize,
    /// Kind (1 SRV, 2 UAV, 3 CBV, 4 sampler) and whether a description was
    /// given, then the description's words.
    words: [u32; 15],
}

struct Entry {
    slot: u32,
    used: u64,
    /// Holds the pointer of the key (see the module's comment).
    _resource: Option<ID3D12Resource>,
    /// [`fingerprint`] of the resource when the entry was made.
    print: u64,
}

struct Shard {
    map: HashMap<Key, Entry, std::hash::BuildHasherDefault<Fx>>,
    free: Vec<u32>,
    swept: u64,
}

struct Cache {
    /// Kept alive for the slots below.
    _heap: ID3D12DescriptorHeap,
    cpu: usize,
    step: usize,
    kind: D3D12_DESCRIPTOR_HEAP_TYPE,
    shards: Vec<Mutex<Shard>>,
}

// SAFETY: the heap is used through the free-threaded device calls only.
unsafe impl Send for Cache {}
// SAFETY: as above.
unsafe impl Sync for Cache {}

/// A small multiplicative hasher (the keys are pointers and small words).
#[derive(Default)]
struct Fx(u64);

impl std::hash::Hasher for Fx {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.write_u64(u64::from(*b));
        }
    }
    fn write_u32(&mut self, n: u32) {
        self.write_u64(u64::from(n));
    }
    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

fn slots(sampler: bool) -> u32 {
    static VIEWS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    if sampler {
        return 4096;
    }
    // (The memo has as many as the view cache.)
    *VIEWS.get_or_init(|| {
        std::env::var("VICTORY_VIEW_CACHE_SLOTS")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(1 << 17)
            .clamp(SHARDS as u32 * 16, 1 << 20)
    })
}

fn make_cache(sampler: bool) -> Option<Cache> {
    let host = crate::host::host()?;
    let kind = if sampler {
        D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER
    } else {
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
    };
    let count = slots(sampler);
    // SAFETY: plain heap creation (CPU-side: the card never reads it).
    let heap: ID3D12DescriptorHeap = match unsafe {
        host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: kind,
            NumDescriptors: count,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
            NodeMask: 0,
        })
    } {
        Ok(heap) => heap,
        Err(e) => {
            tracing::warn!(error = %e, sampler, "no heap for the view cache; views made as before");
            return None;
        }
    };
    // SAFETY: a live heap.
    let (cpu, step) = unsafe {
        (heap.GetCPUDescriptorHandleForHeapStart().ptr, host.device.GetDescriptorHandleIncrementSize(kind) as usize)
    };
    let per = count / SHARDS as u32;
    let shards = (0..SHARDS as u32)
        .map(|s| {
            Mutex::new(Shard {
                map: HashMap::default(),
                free: (s * per..(s + 1) * per).rev().collect(),
                swept: 0,
            })
        })
        .collect();
    tracing::info!(slots = count, sampler, age = age(), "view cache made (VICTORY_VIEW_CACHE)");
    Some(Cache { _heap: heap, cpu, step, kind, shards })
}

static VIEWS: std::sync::OnceLock<Option<Cache>> = std::sync::OnceLock::new();
static SAMPLERS: std::sync::OnceLock<Option<Cache>> = std::sync::OnceLock::new();

fn cache(sampler: bool) -> Option<&'static Cache> {
    if sampler { &SAMPLERS } else { &VIEWS }.get_or_init(|| make_cache(sampler)).as_ref()
}

/// Lets go of every entry (the cache turned off).
fn clear() {
    for which in 0..2 {
        let sampler = which == 1;
        let made = match which {
            0 => VIEWS.get(),
            _ => SAMPLERS.get(),
        };
        let Some(Some(c)) = made else { continue };
        let mut gone = Vec::new();
        for (s, shard) in c.shards.iter().enumerate() {
            let mut shard = shard.lock().unwrap_or_else(|e| e.into_inner());
            for (_, entry) in shard.map.drain() {
                gone.push(entry._resource);
            }
            let total = slots(sampler) / SHARDS as u32;
            shard.free = (s as u32 * total..(s as u32 + 1) * total).rev().collect();
        }
        ENTRIES.fetch_sub(gone.len() as u64, Relaxed);
        for r in gone.into_iter().flatten() {
            crate::host::retire(r);
        }
    }
}

/// A resource's description and address, hashed (check mode).
fn fingerprint(resource: Option<&ID3D12Resource>) -> u64 {
    let Some(r) = resource else { return 0 };
    if !check() {
        return 0;
    }
    use std::hash::Hasher;
    // SAFETY: a live resource.
    let d = unsafe { r.GetDesc() };
    let mut h = Fx::default();
    h.write_u64(d.Dimension.0 as u64);
    h.write_u64(d.Width);
    h.write_u64(u64::from(d.Height));
    h.write_u64(u64::from(d.DepthOrArraySize) | u64::from(d.MipLevels) << 16);
    h.write_u64(d.Format.0 as u64);
    h.write_u64(d.Flags.0 as u64);
    if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        // SAFETY: a live buffer.
        h.write_u64(unsafe { r.GetGPUVirtualAddress() });
    }
    h.finish() | 1
}

/// Whether this is the submit thread (not told apart on this line).
fn is_submit() -> bool {
    false
}

/// Puts the view `key` names at `at`: a copy of the cached one, or `make`
/// into the cache (then copied), or `make` at `at` itself with the cache
/// off or full.
fn put(sampler: bool, key: Option<Key>, resource: Option<&ID3D12Resource>, at: D3D12_CPU_DESCRIPTOR_HANDLE, make: impl Fn(D3D12_CPU_DESCRIPTOR_HANDLE)) {
    let s = usize::from(!is_submit());
    let direct = |make: &dyn Fn(D3D12_CPU_DESCRIPTOR_HANDLE)| {
        STATS[s].fetch_add(1, Relaxed);
        make(at);
    };
    if !on() {
        return direct(&make);
    }
    let Some(key) = key else {
        STATS[11].fetch_add(1, Relaxed);
        return direct(&make);
    };
    let Some(c) = cache(sampler) else {
        return direct(&make);
    };
    let Some(host) = crate::host::host() else { return };
    use std::hash::{BuildHasher, Hash, Hasher};
    let mut h = std::hash::BuildHasherDefault::<Fx>::default().build_hasher();
    key.hash(&mut h);
    let shard = &c.shards[(h.finish() >> 40) as usize % SHARDS];
    let mut shard = match shard.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let t = crate::clock::Instant::now();
            let g = shard.lock().unwrap_or_else(|e| e.into_inner());
            STATS[12].fetch_add(1, Relaxed);
            STATS[13].fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
            g
        }
    };
    let now = crate::frame::current();
    let mut gone: Vec<Option<ID3D12Resource>> = Vec::new();
    if now >= shard.swept + age() {
        sweep(&mut shard, now, age(), &mut gone);
    }
    let cpu = |slot: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: c.cpu + slot as usize * c.step };
    let mut hit = None;
    if let Some(entry) = shard.map.get_mut(&key) {
        if check() && entry.print != fingerprint(resource) {
            STATS[10].fetch_add(1, Relaxed);
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!("a view cache hit whose resource changed since (VICTORY_VIEW_CACHE_CHECK): made afresh"));
        } else {
            entry.used = now;
            hit = Some(entry.slot);
        }
    }
    if hit.is_none() {
        if let Some(old) = shard.map.remove(&key) {
            // A check mismatch: the entry goes.
            shard.free.push(old.slot);
            gone.push(old._resource);
            ENTRIES.fetch_sub(1, Relaxed);
        }
        if shard.free.is_empty() {
            // Full: what this frame did not use goes first.
            sweep(&mut shard, now, 1, &mut gone);
        }
        if let Some(slot) = shard.free.pop() {
            make(cpu(slot));
            STATS[s].fetch_add(1, Relaxed);
            shard.map.insert(key, Entry { slot, used: now, _resource: resource.cloned(), print: fingerprint(resource) });
            ENTRIES.fetch_add(1, Relaxed);
            // SAFETY: a slot of our CPU-side heap, just made, to a slot of
            // the caller's.
            unsafe { host.device.CopyDescriptorsSimple(1, at, cpu(slot), c.kind) };
        } else {
            STATS[9].fetch_add(1, Relaxed);
            drop(shard);
            retire_all(gone);
            return direct(&make);
        }
    } else if let Some(slot) = hit {
        STATS[2 + s].fetch_add(1, Relaxed);
        // SAFETY: as above; the entry (and its resource) live under the lock.
        unsafe { host.device.CopyDescriptorsSimple(1, at, cpu(slot), c.kind) };
    }
    drop(shard);
    retire_all(gone);
}

fn retire_all(gone: Vec<Option<ID3D12Resource>>) {
    for r in gone.into_iter().flatten() {
        crate::host::retire(r);
    }
}

/// Lets go of the entries not used in the last `age` frames.
fn sweep(shard: &mut Shard, now: u64, age: u64, gone: &mut Vec<Option<ID3D12Resource>>) {
    shard.swept = now;
    let before = shard.map.len();
    let free = &mut shard.free;
    shard.map.retain(|_, e| {
        let keep = e.used + age > now;
        if !keep {
            free.push(e.slot);
            gone.push(e._resource.take());
        }
        keep
    });
    let n = (before - shard.map.len()) as u64;
    STATS[8].fetch_add(n, Relaxed);
    ENTRIES.fetch_sub(n, Relaxed);
}

fn key(kind: u32, resource: Option<&ID3D12Resource>, desc: Option<&[u32]>) -> Key {
    let mut words = [0u32; 15];
    words[0] = kind | u32::from(desc.is_some()) << 8;
    if let Some(d) = desc {
        words[1..=d.len()].copy_from_slice(d);
    }
    Key { resource: resource.map_or(0, |r| r.as_raw() as usize), words }
}

/// The words of a union member: `n` of them from its start.
///
/// # Safety
/// The first `n` words of `union` must be initialised (the member its
/// dimension says is that long).
unsafe fn union_words<U>(union: &U, n: usize) -> [u32; 8] {
    let mut out = [0u32; 8];
    let p = std::ptr::from_ref(union).cast::<u32>();
    for (i, w) in out.iter_mut().enumerate().take(n.min(8).min(size_of::<U>() / 4)) {
        // SAFETY: the caller's.
        *w = unsafe { p.add(i).read_unaligned() };
    }
    out
}

fn srv_key(resource: Option<&ID3D12Resource>, desc: Option<&D3D12_SHADER_RESOURCE_VIEW_DESC>) -> Option<Key> {
    let Some(d) = desc else {
        return Some(key(1, resource, None));
    };
    // Words of each dimension's member (D3D12_SRV_DIMENSION_*), its fields
    // being 4-byte ones but the buffer's first element (two words).
    let n = match d.ViewDimension.0 {
        1 => 5,
        2 => 3,
        3 => 5,
        4 => 4,
        5 => 6,
        6 => 0,
        7 => 2,
        8 | 9 => 3,
        10 => 5,
        11 => 2,
        _ => return None,
    };
    // SAFETY: the member the dimension says, `n` words long.
    let u = unsafe { union_words(&d.Anonymous, n) };
    let mut w = [0u32; 11];
    w[0] = d.Format.0 as u32;
    w[1] = d.ViewDimension.0 as u32;
    w[2] = d.Shader4ComponentMapping;
    w[3..11].copy_from_slice(&u);
    Some(key(1, resource, Some(&w)))
}

fn uav_key(resource: Option<&ID3D12Resource>, desc: Option<&D3D12_UNORDERED_ACCESS_VIEW_DESC>) -> Option<Key> {
    let Some(d) = desc else {
        return Some(key(2, resource, None));
    };
    // The buffer member: first element (two words), elements, stride,
    // counter offset (two words), flags.
    let n = match d.ViewDimension.0 {
        1 => 7,
        2 => 1,
        3 => 3,
        4 => 2,
        5 => 4,
        6 => 0,
        7 => 2,
        8 => 3,
        _ => return None,
    };
    // SAFETY: the member the dimension says, `n` words long.
    let u = unsafe { union_words(&d.Anonymous, n) };
    let mut w = [0u32; 10];
    w[0] = d.Format.0 as u32;
    w[1] = d.ViewDimension.0 as u32;
    w[2..10].copy_from_slice(&u);
    Some(key(2, resource, Some(&w)))
}

/// `CreateShaderResourceView`, through the cache when it is on.
pub(crate) fn srv(
    device: &ID3D12Device,
    resource: Option<&ID3D12Resource>,
    desc: Option<&D3D12_SHADER_RESOURCE_VIEW_DESC>,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    let key = if on() { srv_key(resource, desc) } else { None };
    put(false, key, resource, at, |to| {
        // SAFETY: the caller's resource and description, a slot of ours.
        unsafe { device.CreateShaderResourceView(resource, desc.map(std::ptr::from_ref), to) }
    });
}

/// `CreateUnorderedAccessView` without a counter, through the cache when
/// it is on.
pub(crate) fn uav(
    device: &ID3D12Device,
    resource: Option<&ID3D12Resource>,
    desc: Option<&D3D12_UNORDERED_ACCESS_VIEW_DESC>,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    let key = if on() { uav_key(resource, desc) } else { None };
    put(false, key, resource, at, |to| {
        // SAFETY: the caller's resource and description, a slot of ours.
        unsafe { device.CreateUnorderedAccessView(resource, None::<&ID3D12Resource>, desc.map(std::ptr::from_ref), to) }
    });
}

/// `CreateConstantBufferView` of memory `holder` holds, through the cache
/// when it is on (`holder`: the buffer the address lies in, which the
/// entry then holds).
pub(crate) fn cbv(
    device: &ID3D12Device,
    holder: Option<&ID3D12Resource>,
    desc: &D3D12_CONSTANT_BUFFER_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    let key = (on() && holder.is_some()).then(|| {
        let w = [desc.BufferLocation as u32, (desc.BufferLocation >> 32) as u32, desc.SizeInBytes];
        key(3, holder, Some(&w))
    });
    put(false, key, holder, at, |to| {
        // SAFETY: the caller's description, a slot of ours.
        unsafe { device.CreateConstantBufferView(Some(desc), to) }
    });
}

/// `CreateSampler`, through the cache when it is on.
pub(crate) fn sampler(device: &ID3D12Device, desc: &D3D12_SAMPLER_DESC, at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let key = on().then(|| {
        // SAFETY: 13 four-byte fields, no padding.
        let w: [u32; 13] = unsafe { std::ptr::from_ref(desc).cast::<[u32; 13]>().read_unaligned() };
        key(4, None, Some(&w))
    });
    put(true, key, None, at, |to| {
        // SAFETY: the caller's description, a slot of ours.
        unsafe { device.CreateSampler(desc, to) }
    });
}
