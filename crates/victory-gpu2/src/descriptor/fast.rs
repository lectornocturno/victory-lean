//! Host results by record key, for records seen before (byte copies of a
//! view above all): one look-up and one descriptor copy, without the record
//! table's lock, the plan, the mirror look-up or the description's hash.
//!
//! Three kinds of entry (`round::Cached`, where the table itself lives and
//! is tested):
//! - views whose host descriptor cannot change while their key holds:
//!   constant buffer and buffer views made on the mirror (a title address
//!   keeps its mirror place while its region lives: these go when a region
//!   leaves, `memory::REGIONS_EPOCH`) and samplers. The descriptor is made
//!   **once**, in a slot of this cache's own CPU-side heap, and copied from
//!   there under the shard's lock, the first time too;
//! - records that make no view (a view that is gone, one of the other heap
//!   kind, a refused one): the null of their kind, written from the heap's
//!   typed null block;
//! - texture views while texture views are off: the null of their dimension.
//!
//! Texture views that are made, and slots left null for want of mirror
//! memory, are never put here (the latter are `round::UnmirroredKeys`').

use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;

use super::round::{Cached, KeyTable};

pub(crate) struct Fast {
    _heap: ID3D12DescriptorHeap,
    cpu: usize,
    step: usize,
    kind: D3D12_DESCRIPTOR_HEAP_TYPE,
    sampler: bool,
    table: KeyTable,
}

// SAFETY: used through free-threaded device calls only.
unsafe impl Send for Fast {}
unsafe impl Sync for Fast {}

/// Since the start: view hits (one copy), views put (made once into the
/// cache), null hits, texture-null hits, nulls put.
pub(crate) static STATS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
pub(crate) const VIEW_HITS: usize = 0;
pub(crate) const VIEW_PUTS: usize = 1;
pub(crate) const NULL_HITS: usize = 2;
pub(crate) const TEXTURE_HITS: usize = 3;
pub(crate) const NULL_PUTS: usize = 4;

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
        Some(Fast { _heap: heap, cpu, step, kind, sampler, table: KeyTable::new(count) })
    }

    fn at(&self, slot: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.cpu + slot as usize * self.step }
    }

    /// What is cached for `key`, with its strides word. A view is copied to
    /// `to` here, under the shard's lock; a null is the caller's to write.
    pub fn find(&self, device: &ID3D12Device, key: u64, to: D3D12_CPU_DESCRIPTOR_HANDLE) -> Option<(Cached, u32)> {
        let regions = crate::memory::REGIONS_EPOCH.load(Ordering::Acquire);
        let found = self.table.find(key, self.sampler, regions, |cached, stride| {
            if let Cached::View(slot) = cached {
                // SAFETY: a slot of our CPU-side heap to the caller's slot, under the shard's lock.
                unsafe { device.CopyDescriptorsSimple(1, to, self.at(slot), self.kind) };
            }
            (cached, stride)
        })?;
        let i = match found.0 {
            Cached::View(_) => VIEW_HITS,
            Cached::Null(_) => NULL_HITS,
            Cached::Texture(_) => TEXTURE_HITS,
        };
        STATS[i].fetch_add(1, Ordering::Relaxed);
        Some(found)
    }

    /// Makes the view of `key` once: `make` makes it in a slot of ours and
    /// says whether it is a view to keep; if so it is copied to `to` (under
    /// the shard's lock) and kept for the key. `regions`: the regions epoch
    /// read before the mirror was looked up. What `make` gave (and whether
    /// `to` was written: only when it said to keep), or `None` when there
    /// was no slot (the caller makes the view in place).
    pub fn put<R>(&self, device: &ID3D12Device, key: u64, regions: u64, stride: u32, to: D3D12_CPU_DESCRIPTOR_HANDLE, make: impl FnOnce(D3D12_CPU_DESCRIPTOR_HANDLE) -> (bool, R)) -> Option<(bool, Option<R>)> {
        self.table.put_view(key, self.sampler, regions, stride, |slot, fresh| {
            let (keep, r) = if fresh {
                let (keep, r) = make(self.at(slot));
                (keep, Some(r))
            } else {
                // Put meanwhile by another slot of the same key.
                (true, None)
            };
            if keep {
                // SAFETY: as in `find`.
                unsafe { device.CopyDescriptorsSimple(1, to, self.at(slot), self.kind) };
                if fresh {
                    STATS[VIEW_PUTS].fetch_add(1, Ordering::Relaxed);
                } else {
                    STATS[VIEW_HITS].fetch_add(1, Ordering::Relaxed);
                }
            }
            (keep, (keep, r))
        })
    }

    /// `key` makes no view here, whatever the mirror holds: `cached` (a
    /// null, or a texture null while texture views are off).
    pub fn put_null(&self, key: u64, cached: Cached, stride: u32) {
        self.table.put_null(key, self.sampler, crate::memory::REGIONS_EPOCH.load(Ordering::Acquire), cached, stride);
        STATS[NULL_PUTS].fetch_add(1, Ordering::Relaxed);
    }
}
