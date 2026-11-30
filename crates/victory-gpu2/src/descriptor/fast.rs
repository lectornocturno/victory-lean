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

use std::sync::atomic::Ordering;

use windows::Win32::Graphics::Direct3D12::*;

use super::round::{Cached, KeyTable};
pub(crate) use super::book::{NULL_HITS, NULL_PUTS, STATS, TEXTURE_HITS, VIEW_HITS, VIEW_PUTS};

pub(crate) struct Fast {
    _heap: ID3D12DescriptorHeap,
    cpu: usize,
    step: usize,
    kind: D3D12_DESCRIPTOR_HEAP_TYPE,
    /// Slots of the heap (the key table over them is the book's: `Book::table`).
    pub count: u32,
}

// SAFETY: used through free-threaded device calls only.
unsafe impl Send for Fast {}
unsafe impl Sync for Fast {}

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
        Some(Fast { _heap: heap, cpu, step, kind, count })
    }

    fn at(&self, slot: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.cpu + slot as usize * self.step }
    }

    /// Copies the descriptor in slot `from` of this heap to `to` (a hit:
    /// called under the key table shard's lock, `Book::quick`).
    pub fn copy(&self, device: &ID3D12Device, to: D3D12_CPU_DESCRIPTOR_HANDLE, from: u32) {
        // SAFETY: a slot of our CPU-side heap to the caller's slot.
        unsafe { device.CopyDescriptorsSimple(1, to, self.at(from), self.kind) };
    }

    /// Makes the view of `key` once: `make` makes it in a slot of ours and
    /// says whether it is a view to keep; if so it is copied to `to` (under
    /// the shard's lock) and kept for the key. `regions`: the regions epoch
    /// read before the mirror was looked up. What `make` gave (and whether
    /// `to` was written: only when it said to keep), or `None` when there
    /// was no slot (the caller makes the view in place).
    pub fn put<R>(&self, table: &KeyTable, sampler: bool, device: &ID3D12Device, key: u64, regions: u64, stride: u32, to: D3D12_CPU_DESCRIPTOR_HANDLE, make: impl FnOnce(D3D12_CPU_DESCRIPTOR_HANDLE) -> (bool, R)) -> Option<(bool, Option<R>)> {
        table.put_view(key, sampler, regions, stride, |slot, fresh| {
            let (keep, r) = if fresh {
                let (keep, r) = make(self.at(slot));
                (keep, Some(r))
            } else {
                // Put meanwhile by another slot of the same key.
                (true, None)
            };
            if keep {
                // SAFETY: as in `copy`.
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
}

/// `key` makes no view in a heap of this kind, whatever the mirror holds:
/// `cached` (a null, or a texture null while texture views are off).
pub(crate) fn put_null(table: &KeyTable, sampler: bool, key: u64, cached: Cached, stride: u32) {
    table.put_null(key, sampler, crate::memory::REGIONS_EPOCH.load(Ordering::Acquire), cached, stride);
    STATS[NULL_PUTS].fetch_add(1, Ordering::Relaxed);
}
