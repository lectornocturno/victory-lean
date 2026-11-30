//! Host descriptors from plans ([`super::plan::Plan`]): views of the mirror,
//! samplers, null views of the right kind, and texture views through 2.5's
//! maker. Every distinct host descriptor is made once in a heap the card
//! never reads and copied into slots that want it (`CopyDescriptorsSimple`,
//! a memory copy inside vkd3d-proton), as the old core's `viewcache.rs` does:
//! a fresh view call costs about a microsecond under Wine, and most slots
//! the title writes are views it wrote before (byte copies above all).
//!
//! The cache key is the final host description (and the resource it views),
//! so a cached descriptor is the one the call would make now. The mirror
//! never moves; a texture's entry holds a reference to its host resource so
//! its pointer is not reused while the entry lives.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use super::plan::{Form, Plan};
use super::record::View;

type Cpu = D3D12_CPU_DESCRIPTOR_HANDLE;

/// What became of a slot.
pub(crate) enum Made {
    /// A view; the host texture the slot must keep (texture views).
    View(Option<super::texture::Kept>),
    /// Null: the memory is not in the mirror (yet).
    Unmirrored,
    /// Null: a texture view 2.5 has no host copy for (counted in
    /// `texture::NOT_MADE`; made again at `descriptor::retexture`).
    Texture,
    /// Null: a filled texture whose first upload is not recorded (its
    /// serial); the slot is made when it is (`HostHeap::take_waiting`).
    Waiting(u32),
    /// Null: refused by the plan, or no view.
    Null,
}

/// Counters of the descriptor line: 0 calls made (cache misses), 1 copies
/// (hits), 2 views made without the cache (shard full), 3 cache clears.
pub(crate) static STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Makes the host descriptor `plan` describes at `at`.
pub(crate) fn make(device: &ID3D12Device, plan: &Plan, view: Option<&View>, at: Cpu) -> Made {
    match *plan {
        Plan::Nothing => {
            null_view(device, at);
            Made::Null
        }
        Plan::Refused { unordered, buffer, .. } => {
            if unordered {
                null_uav(device, buffer, 0, at);
            } else if buffer {
                null_buffer(device, at);
            } else {
                null_cbv(device, at);
            }
            Made::Null
        }
        Plan::Sampler(words) => {
            // SAFETY: the host's 13-word layout, no padding.
            let desc: D3D12_SAMPLER_DESC = unsafe { std::ptr::from_ref(&words).cast::<D3D12_SAMPLER_DESC>().read_unaligned() };
            sampler(device, &desc, at);
            Made::View(None)
        }
        Plan::ConsoleSampler(words) => {
            sampler(device, &crate::sampler::console(&words), at);
            Made::View(None)
        }
        // Texture views are off by default (PM, 2026-11-30):
        // `VICTORY_TEXTURE_VIEWS=1` turns them on. Made, a slot keeps no
        // host texture; the budget policy (`texture::policy`) lets idle ones
        // go and nulls their slots until asked for again.
        Plan::Texture { unordered, dimension } => {
            let mut waiting = None;
            if super::texture::views_on()
                && let Some(v) = view
            {
                match super::texture::make(device, v, at) {
                    super::texture::Got::View(kept) => return Made::View(Some(kept)),
                    super::texture::Got::Waiting(serial) => waiting = Some(serial),
                    super::texture::Got::No => {}
                }
            }
            if unordered {
                null_uav(device, false, dimension, at);
            } else {
                null_texture(device, dimension, at);
            }
            waiting.map_or(Made::Texture, Made::Waiting)
        }
        Plan::Constant { address, bytes, as_raw } => {
            let Some((card, offset, len)) = mirrored(address, u64::from(bytes)) else {
                if as_raw {
                    null_buffer(device, at);
                } else {
                    null_cbv(device, at);
                }
                return Made::Unmirrored;
            };
            if as_raw {
                raw_srv(device, card.mirror(), offset, len, at);
            } else {
                // Not past the mirror range the view was clipped to.
                let size = (len.min(u64::from(bytes)) as u32).next_multiple_of(256);
                cbv(device, &D3D12_CONSTANT_BUFFER_VIEW_DESC { BufferLocation: card.address(offset), SizeInBytes: size }, at);
            }
            Made::View(None)
        }
        Plan::Buffer { unordered, address, bytes, form, .. } => {
            let Some((card, offset, len)) = mirrored(address, bytes) else {
                if unordered {
                    null_uav(device, true, 0, at);
                } else {
                    null_buffer(device, at);
                }
                return Made::Unmirrored;
            };
            let (format, element, flags) = match form {
                Form::Raw => (DXGI_FORMAT_R32_TYPELESS, 4u64, true),
                Form::Typed { format, element } => (DXGI_FORMAT(format as i32), u64::from(element), false),
            };
            // shortcut: such a view is left null (counted, `OFF_ELEMENT`).
            if offset % element != 0 || len / element == 0 {
                // A 12-byte element whose title address is on 12 but whose
                // mirror place is not (the mirror keeps addresses modulo
                // 64 KiB, no multiple of 12).
                OFF_ELEMENT.fetch_add(1, Relaxed);
                if unordered {
                    null_uav(device, true, 0, at);
                } else {
                    null_buffer(device, at);
                }
                return Made::Null;
            }
            let (first, count) = (offset / element, (len / element) as u32);
            if unordered {
                let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV {
                            FirstElement: first,
                            NumElements: count,
                            Flags: if flags { D3D12_BUFFER_UAV_FLAG_RAW } else { D3D12_BUFFER_UAV_FLAG_NONE },
                            ..Default::default()
                        },
                    },
                };
                uav(device, Some(card.mirror()), &desc, at);
            } else {
                buffer_srv(device, card.mirror(), format, first, count, flags, at);
            }
            Made::View(None)
        }
    }
}

/// Typed views whose mirror place is off their element (12-byte formats).
pub(crate) static OFF_ELEMENT: AtomicU64 = AtomicU64::new(0);

/// The mirror place of `[address, address + bytes)`, clipped to the region
/// that holds `address` (the console is lax: views reach past their memory).
fn mirrored(address: u64, bytes: u64) -> Option<(&'static crate::memory::card::Card, u64, u64)> {
    let card = crate::memory::card::card()?;
    let r = crate::memory::locate_clipped(address, bytes)?;
    Some((card, r.offset, r.len))
}

fn raw_srv(device: &ID3D12Device, buffer: &ID3D12Resource, offset: u64, len: u64, at: Cpu) {
    buffer_srv(device, buffer, DXGI_FORMAT_R32_TYPELESS, offset / 4, (len / 4).max(1) as u32, true, at);
}

fn buffer_srv(device: &ID3D12Device, buffer: &ID3D12Resource, format: DXGI_FORMAT, first: u64, count: u32, raw: bool, at: Cpu) {
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                FirstElement: first,
                NumElements: count,
                StructureByteStride: 0,
                Flags: if raw { D3D12_BUFFER_SRV_FLAG_RAW } else { D3D12_BUFFER_SRV_FLAG_NONE },
            },
        },
    };
    srv(device, Some(buffer), &desc, at);
}

// ---- Null views ----

fn null_buffer(device: &ID3D12Device, at: Cpu) {
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV { NumElements: 1, Flags: D3D12_BUFFER_SRV_FLAG_RAW, ..Default::default() },
        },
    };
    srv(device, None, &desc, at);
}

fn null_cbv(device: &ID3D12Device, at: Cpu) {
    // SAFETY: a slot of ours; a zero location makes a null view.
    unsafe { device.CreateConstantBufferView(Some(&D3D12_CONSTANT_BUFFER_VIEW_DESC::default()), at) };
}

/// A null view, for slots that hold no view (old core `null_view`).
pub(crate) fn null_view(device: &ID3D12Device, at: Cpu) {
    null_texture(device, 4, at);
}

/// A texture view that reads zeros with the title's view dimension (2D if
/// it names none; old core `null_like`).
pub(super) fn null_texture(device: &ID3D12Device, dimension: u32, at: Cpu) {
    let dimension = if (2..=10).contains(&dimension) { dimension } else { 4 };
    let mut w = [0u32; 10];
    w[1] = dimension;
    match dimension {
        6 => {}
        7 => w[5] = 1,
        3 | 5 | 10 => (w[5], w[7]) = (1, 1),
        _ => w[5] = 1,
    }
    w[0] = DXGI_FORMAT_R8G8B8A8_UNORM.0 as u32;
    w[2] = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    // SAFETY: 40 bytes in the host's layout.
    let desc: D3D12_SHADER_RESOURCE_VIEW_DESC = unsafe { std::ptr::from_ref(&w).cast::<D3D12_SHADER_RESOURCE_VIEW_DESC>().read_unaligned() };
    srv(device, None, &desc, at);
}

/// A null unordered view: of a buffer, or a texture of the title's dimension.
pub(super) fn null_uav(device: &ID3D12Device, buffer: bool, dimension: u32, at: Cpu) {
    let mut desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_UINT,
        ViewDimension: if buffer { D3D12_UAV_DIMENSION_BUFFER } else { D3D12_UAV_DIMENSION_TEXTURE2D },
        ..Default::default()
    };
    if !buffer {
        match D3D12_UAV_DIMENSION(dimension as i32) {
            D3D12_UAV_DIMENSION_TEXTURE1D => desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1D,
            D3D12_UAV_DIMENSION_TEXTURE1DARRAY => {
                desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1DARRAY;
                desc.Anonymous.Texture1DArray = D3D12_TEX1D_ARRAY_UAV { ArraySize: 1, ..Default::default() };
            }
            D3D12_UAV_DIMENSION_TEXTURE2DARRAY => {
                desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
                desc.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_UAV { ArraySize: 1, ..Default::default() };
            }
            D3D12_UAV_DIMENSION_TEXTURE3D => {
                desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D;
                desc.Anonymous.Texture3D = D3D12_TEX3D_UAV { WSize: u32::MAX, ..Default::default() };
            }
            _ => {}
        }
    }
    uav(device, None, &desc, at);
}

/// A plain point sampler.
pub(crate) fn null_sampler(device: &ID3D12Device, at: Cpu) {
    let desc = D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
        ..Default::default()
    };
    sampler(device, &desc, at);
}

/// The null descriptor of `kind` (what [`make`] and the heap write for a
/// plan that is no view: `round::null_kind`).
pub(super) fn null_of(device: &ID3D12Device, kind: super::round::NullKind, at: Cpu) {
    use super::round::NullKind;
    match kind {
        NullKind::Sampler => null_sampler(device, at),
        NullKind::Cbv => null_cbv(device, at),
        NullKind::BufferSrv => null_buffer(device, at),
        NullKind::BufferUav => null_uav(device, true, 0, at),
        NullKind::TextureUav(dimension) => null_uav(device, false, u32::from(dimension), at),
        NullKind::TextureSrv(dimension) => null_texture(device, u32::from(dimension), at),
    }
}

// The unordered view dimensions `null_uav` tells apart are the numbers
// `round::UAV_DIMENSIONS` folds by.
const _: () = assert!(
    D3D12_UAV_DIMENSION_TEXTURE1D.0 == 2
        && D3D12_UAV_DIMENSION_TEXTURE1DARRAY.0 == 3
        && D3D12_UAV_DIMENSION_TEXTURE2D.0 == 4
        && D3D12_UAV_DIMENSION_TEXTURE2DARRAY.0 == 5
        && D3D12_UAV_DIMENSION_TEXTURE3D.0 == 8
);

// ---- The cache ----

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    resource: usize,
    /// Kind (1 SRV, 2 UAV, 3 CBV, 4 sampler), then the description's words.
    words: [u32; 15],
}

struct Shard {
    map: HashMap<Key, (u32, Option<ID3D12Resource>), std::hash::BuildHasherDefault<Fx>>,
    free: Vec<u32>,
    all: std::ops::Range<u32>,
}

struct Cache {
    _heap: ID3D12DescriptorHeap,
    cpu: usize,
    step: usize,
    kind: D3D12_DESCRIPTOR_HEAP_TYPE,
    shards: Vec<Mutex<Shard>>,
}

// SAFETY: used through free-threaded device calls only.
unsafe impl Send for Cache {}
unsafe impl Sync for Cache {}

const SHARDS: usize = 64;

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

fn make_cache(device: &ID3D12Device, sampler: bool) -> Option<Cache> {
    let kind = if sampler { D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER } else { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV };
    let count: u32 = if sampler { 4096 } else { 1 << 18 };
    // SAFETY: plain heap creation (CPU-side: the card never reads it).
    let heap: ID3D12DescriptorHeap = match unsafe {
        device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: kind, NumDescriptors: count, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE, NodeMask: 0 })
    } {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!(error = %e, sampler, "no heap for the descriptor cache; views made in place");
            return None;
        }
    };
    // SAFETY: a live heap.
    let (cpu, step) = unsafe { (heap.GetCPUDescriptorHandleForHeapStart().ptr, device.GetDescriptorHandleIncrementSize(kind) as usize) };
    let per = count / SHARDS as u32;
    let shards = (0..SHARDS as u32)
        .map(|s| Mutex::new(Shard { map: HashMap::default(), free: (s * per..(s + 1) * per).rev().collect(), all: s * per..(s + 1) * per }))
        .collect();
    Some(Cache { _heap: heap, cpu, step, kind, shards })
}

static VIEWS: std::sync::OnceLock<Option<Cache>> = std::sync::OnceLock::new();
static SAMPLERS: std::sync::OnceLock<Option<Cache>> = std::sync::OnceLock::new();

fn cache(device: &ID3D12Device, sampler: bool) -> Option<&'static Cache> {
    if sampler { &SAMPLERS } else { &VIEWS }.get_or_init(|| make_cache(device, sampler)).as_ref()
}

/// Puts the descriptor `key` names at `at`: a copy of the cached one, or
/// `make` into the cache and then copied.
fn put(device: &ID3D12Device, sampler: bool, key: Key, resource: Option<&ID3D12Resource>, at: Cpu, make: impl Fn(Cpu)) {
    let Some(c) = cache(device, sampler) else {
        STATS[2].fetch_add(1, Relaxed);
        return make(at);
    };
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::hash::BuildHasherDefault::<Fx>::default().build_hasher();
    std::hash::Hash::hash(&key, &mut h);
    let mut shard = c.shards[(h.finish() >> 40) as usize % SHARDS].lock().unwrap_or_else(|e| e.into_inner());
    let cpu = |slot: u32| Cpu { ptr: c.cpu + slot as usize * c.step };
    let slot = match shard.map.get(&key) {
        Some(&(slot, _)) => {
            STATS[1].fetch_add(1, Relaxed);
            slot
        }
        None => {
            if shard.free.is_empty() {
                // Full: start the shard afresh (the slots that copied from it
                // hold their own descriptors).
                shard.map.clear();
                let all = shard.all.clone();
                shard.free = all.rev().collect();
                STATS[3].fetch_add(1, Relaxed);
            }
            let Some(slot) = shard.free.pop() else {
                STATS[2].fetch_add(1, Relaxed);
                drop(shard);
                return make(at);
            };
            make(cpu(slot));
            STATS[0].fetch_add(1, Relaxed);
            shard.map.insert(key, (slot, resource.cloned()));
            slot
        }
    };
    // SAFETY: a slot of our CPU-side heap to a slot of the caller's; the
    // entry lives under the lock.
    unsafe { device.CopyDescriptorsSimple(1, at, cpu(slot), c.kind) };
}

fn key(kind: u32, resource: Option<&ID3D12Resource>, words: &[u32]) -> Key {
    let mut w = [0u32; 15];
    w[0] = kind;
    w[1..=words.len()].copy_from_slice(words);
    Key { resource: resource.map_or(0, |r| r.as_raw() as usize), words: w }
}

/// The first `n` words of a description (its union member the dimension names).
fn desc_words<T>(desc: &T, n: usize) -> [u32; 14] {
    let mut out = [0u32; 14];
    let p = std::ptr::from_ref(desc).cast::<u32>();
    for (i, w) in out.iter_mut().enumerate().take(n.min(size_of::<T>() / 4)) {
        // SAFETY: inside the description.
        *w = unsafe { p.add(i).read_unaligned() };
    }
    out
}

fn srv(device: &ID3D12Device, resource: Option<&ID3D12Resource>, desc: &D3D12_SHADER_RESOURCE_VIEW_DESC, at: Cpu) {
    put(device, false, key(1, resource, &desc_words(desc, 10)), resource, at, |to| {
        // SAFETY: a valid description; a slot of ours.
        unsafe { device.CreateShaderResourceView(resource, Some(desc), to) }
    });
}

fn uav(device: &ID3D12Device, resource: Option<&ID3D12Resource>, desc: &D3D12_UNORDERED_ACCESS_VIEW_DESC, at: Cpu) {
    put(device, false, key(2, resource, &desc_words(desc, 10)), resource, at, |to| {
        // SAFETY: as above.
        unsafe { device.CreateUnorderedAccessView(resource, None::<&ID3D12Resource>, Some(desc), to) }
    });
}

fn cbv(device: &ID3D12Device, desc: &D3D12_CONSTANT_BUFFER_VIEW_DESC, at: Cpu) {
    let w = [desc.BufferLocation as u32, (desc.BufferLocation >> 32) as u32, desc.SizeInBytes];
    put(device, false, key(3, None, &w), None, at, |to| {
        // SAFETY: as above.
        unsafe { device.CreateConstantBufferView(Some(desc), to) }
    });
}

fn sampler(device: &ID3D12Device, desc: &D3D12_SAMPLER_DESC, at: Cpu) {
    put(device, true, key(4, None, &desc_words(desc, 13)[..13]), None, at, |to| {
        // SAFETY: as above.
        unsafe { device.CreateSampler(desc, to) }
    });
}
