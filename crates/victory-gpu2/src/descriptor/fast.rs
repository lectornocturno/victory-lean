//! Host descriptors by record key, for records seen before (byte copies of a
//! view above all): one descriptor copy, without the record table's lock, the
//! plan, the mirror look-up or the description's hash.
//!
//! Only for records whose host descriptor cannot change while their key
//! holds: constant buffer and buffer views made on the mirror (a title
//! address keeps its mirror place while its region lives: the cache is
//! emptied when a region leaves, `memory::REGIONS_EPOCH`) and samplers.
//! Textures and slots left null are never put here.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;

const SHARDS: usize = 64;

struct Shard {
    /// Record key -> (slot of our heap, strides word).
    map: HashMap<u64, (u32, u32)>,
    free: Vec<u32>,
    all: std::ops::Range<u32>,
    epoch: u64,
}

pub(crate) struct Fast {
    _heap: ID3D12DescriptorHeap,
    cpu: usize,
    step: usize,
    kind: D3D12_DESCRIPTOR_HEAP_TYPE,
    shards: Vec<Mutex<Shard>>,
}

// SAFETY: used through free-threaded device calls only.
unsafe impl Send for Fast {}
unsafe impl Sync for Fast {}

/// Hits and misses (puts) since the start.
pub(crate) static STATS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

impl Fast {
    pub fn new(device: &ID3D12Device, sampler: bool) -> Option<Fast> {
        let kind = if sampler { D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER } else { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV };
        let count: u32 = if sampler { 4096 } else { 1 << 18 };
        // SAFETY: plain heap creation (CPU-side).
        let heap: ID3D12DescriptorHeap = unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: kind, NumDescriptors: count, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE, NodeMask: 0 })
        }
        .ok()?;
        // SAFETY: a live heap.
        let (cpu, step) = unsafe { (heap.GetCPUDescriptorHandleForHeapStart().ptr, device.GetDescriptorHandleIncrementSize(kind) as usize) };
        let per = count / SHARDS as u32;
        let shards = (0..SHARDS as u32)
            .map(|s| Mutex::new(Shard { map: HashMap::new(), free: (s * per..(s + 1) * per).rev().collect(), all: s * per..(s + 1) * per, epoch: 0 }))
            .collect();
        Some(Fast { _heap: heap, cpu, step, kind, shards })
    }

    fn shard(&self, key: u64) -> std::sync::MutexGuard<'_, Shard> {
        let h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut s = self.shards[(h >> 58) as usize % SHARDS].lock().unwrap_or_else(|e| e.into_inner());
        let epoch = crate::memory::REGIONS_EPOCH.load(Ordering::Acquire);
        if s.epoch != epoch {
            s.epoch = epoch;
            s.map.clear();
            s.free = s.all.clone().rev().collect();
        }
        s
    }

    fn at(&self, slot: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.cpu + slot as usize * self.step }
    }

    /// Copies the descriptor of `key` to `to`: its strides word, if the key is here.
    pub fn copy(&self, device: &ID3D12Device, key: u64, to: D3D12_CPU_DESCRIPTOR_HANDLE) -> Option<u32> {
        let s = self.shard(key);
        let &(slot, stride) = s.map.get(&key)?;
        // SAFETY: a slot of our CPU-side heap to the caller's slot, under the shard's lock.
        unsafe { device.CopyDescriptorsSimple(1, to, self.at(slot), self.kind) };
        STATS[0].fetch_add(1, Ordering::Relaxed);
        Some(stride)
    }

    /// Keeps the descriptor at `from` (just made, in a host heap) for `key`:
    /// it is made again by `make` into our slot (a shader-visible heap is no
    /// copy source).
    pub fn put(&self, key: u64, stride: u32, make: impl FnOnce(D3D12_CPU_DESCRIPTOR_HANDLE)) {
        let mut s = self.shard(key);
        if s.map.contains_key(&key) {
            return;
        }
        if s.free.is_empty() {
            s.map.clear();
            s.free = s.all.clone().rev().collect();
        }
        let Some(slot) = s.free.pop() else { return };
        make(self.at(slot));
        s.map.insert(key, (slot, stride));
        STATS[1].fetch_add(1, Ordering::Relaxed);
    }
}
