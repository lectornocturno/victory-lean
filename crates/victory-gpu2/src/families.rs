//! Every object family's function table, in every layout the title uses,
//! and the object layouts the title's inlined code reads. Slot numbers are
//! the old core's and the capture schema's (`victory_tcapture::schema`):
//! queues and lists have an old and a newer layout (`device::newer`, set
//! when the device is created as `ID3D12Device11`); the newer queue has two
//! methods more before `Signal` (old slot `s >= 14` sits at `s + 2`), the
//! newer list two more before `ExecuteIndirect` (old `s >= 59` at `s + 2`)
//! and three of its own (142, 146, 148).
//!
//! Every slot starts as a stand-in that names itself (`object::missing`);
//! the session that writes a family fills its slots here (or moves the table
//! to its module and points to it from here), in **both** layouts. The
//! device's table is `device::FUNCTIONS`; the DXGI tables are in `dxgi`.
//!
//! | Family | Table(s) | Session |
//! |---|---|---|
//! | queue | [`QUEUE`], [`NEWER_QUEUE`] | 2.3 |
//! | fence | [`FENCE`] | 2.3 |
//! | allocator | [`ALLOCATOR`] | 2.3 |
//! | list | [`LIST`], [`NEWER_LIST`] | 2.3 (recording), 2.8 |
//! | heap, resource | [`HEAP`], [`RESOURCE`] | 2.4, 2.5 |
//! | descriptor heap | [`DESCRIPTOR_HEAP`] | 2.6 |
//! | pipeline | [`PIPELINE`] | 2.7 |
//! | root signature, query heap, command signature | `root`, `query`, `signature` | forked (2.0) |
//!
//! The layouts below are the prefixes the title reads; a family's own
//! fields follow its prefix (`#[repr(C)]`, prefix first). Their offsets are
//! asserted, as in the old core.
#![allow(dead_code)]

use std::sync::atomic::AtomicU64;

use crate::object::{
    self, ALLOCATOR as K_ALLOCATOR, DESCRIPTOR_HEAP as K_DESCRIPTOR_HEAP, FENCE as K_FENCE, HEAP as K_HEAP,
    LIST as K_LIST, NEWER_LIST as L_NEWER_LIST, NEWER_QUEUE as L_NEWER_QUEUE, OLD, Object,
    PIPELINE as K_PIPELINE, QUEUE as K_QUEUE, RESOURCE as K_RESOURCE, Table,
};

/// A device child's table in layout `L`: stand-ins, the object methods
/// (private data, name) and `GetDevice` (slot 7).
const fn child<const KIND: usize, const L: u8, const N: usize>() -> [*const (); N] {
    let mut f = object::d3d12_object(object::missing_table_in::<KIND, L, N>());
    f[7] = object::parent_device as *const ();
    f
}

pub(crate) static HEAP: Table<24> = Table(child::<K_HEAP, OLD, 24>());
pub(crate) static RESOURCE: Table<32> = Table(child::<K_RESOURCE, OLD, 32>());
pub(crate) static FENCE: Table<24> = Table(child::<K_FENCE, OLD, 24>());
pub(crate) static QUEUE: Table<36> = Table(child::<K_QUEUE, OLD, 36>());
pub(crate) static NEWER_QUEUE: Table<36> = Table(child::<K_QUEUE, L_NEWER_QUEUE, 36>());
pub(crate) static ALLOCATOR: Table<24> = Table(child::<K_ALLOCATOR, OLD, 24>());
pub(crate) static LIST: Table<160> = Table(child::<K_LIST, OLD, 160>());
pub(crate) static NEWER_LIST: Table<160> = Table(child::<K_LIST, L_NEWER_LIST, 160>());
pub(crate) static DESCRIPTOR_HEAP: Table<24> = Table(child::<K_DESCRIPTOR_HEAP, OLD, 24>());
pub(crate) static PIPELINE: Table<24> = Table(child::<K_PIPELINE, OLD, 24>());

/// A newer layout's slot for an old queue slot.
pub(crate) const fn newer_queue_slot(s: usize) -> usize {
    if s >= 14 { s + 2 } else { s }
}

/// A newer layout's slot for an old list slot.
pub(crate) const fn newer_list_slot(s: usize) -> usize {
    if s >= 59 { s + 2 } else { s }
}

/// The prefix of a command list the title's inlined code reads.
#[repr(C)]
pub(crate) struct ListPrefix {
    pub object: Object,
    /// The list type.
    pub kind: u32,
    /// The put pointer, then the plain, draw, API and unbiased API limits:
    /// all **zero**, so every inline check fails and every command is a call.
    pub put: [u64; 5],
    pub reserved: [u32; 64],
    /// State the inline code keeps for building packets; unused by us.
    pub graphics_root_headers: [u32; 128],
    pub compute_root_headers: [u32; 128],
    pub pipeline_shadow: [u32; 8],
    /// Newer titles' lists are larger: the title's state flush copies a
    /// pipeline's 32 bytes to +0x544..+0x564 and tests +0x548, so its layout
    /// runs past 0x560 to an unknown size. This keeps our fields clear.
    pub newer: [u32; 256],
}
const _: () = assert!(std::mem::offset_of!(ListPrefix, put) == 0x18);
const _: () = assert!(std::mem::offset_of!(ListPrefix, pipeline_shadow) + 32 == 0x560);

impl ListPrefix {
    pub(crate) const fn new(table: *const *const (), kind: u32) -> Self {
        ListPrefix {
            object: Object::with_table(table),
            kind,
            put: [0; 5],
            reserved: [0; 64],
            graphics_root_headers: [0; 128],
            compute_root_headers: [0; 128],
            pipeline_shadow: [0; 8],
            newer: [0; 256],
        }
    }
}

/// A queue's description as the title passes it.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct QueueDesc {
    pub kind: u32,
    pub priority: i32,
    pub flags: u32,
    pub nodes: u32,
}

/// The prefix of a queue: the title reads the list type right after the
/// header.
#[repr(C)]
pub(crate) struct QueuePrefix {
    pub object: Object,
    pub kind: u32,
    pub desc: QueueDesc,
}
const _: () = assert!(std::mem::offset_of!(QueuePrefix, kind) == 0x10);

/// The prefix of a fence: titles read the value straight from memory at
/// the fence's GPU address (`GetGPUAddressX`, slot 12), which is this field.
#[repr(C)]
pub(crate) struct FencePrefix {
    pub object: Object,
    pub value: AtomicU64,
    pub flags: u32,
}
const _: () = assert!(std::mem::offset_of!(FencePrefix, value) == 0x10);

/// The prefix of a pipeline: 32 bytes the title copies inline into the
/// list (its state flush); zero.
#[repr(C)]
pub(crate) struct PipelinePrefix {
    pub object: Object,
    pub packet: [u32; 8],
}
const _: () = assert!(std::mem::offset_of!(PipelinePrefix, packet) == 0x10);

/// The prefix of an allocator.
#[repr(C)]
pub(crate) struct AllocatorPrefix {
    pub object: Object,
    pub kind: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{MAX_SLOTS, is_missing};

    /// Every slot of every table is filled: a stand-in that names its own
    /// slot in the table's own layout, or a written method.
    #[test]
    fn every_slot_is_filled_in_its_layout() {
        let tables: [(&[*const ()], usize, u8); 10] = [
            (&HEAP.0, K_HEAP, OLD),
            (&RESOURCE.0, K_RESOURCE, OLD),
            (&FENCE.0, K_FENCE, OLD),
            (&QUEUE.0, K_QUEUE, OLD),
            (&NEWER_QUEUE.0, K_QUEUE, L_NEWER_QUEUE),
            (&ALLOCATOR.0, K_ALLOCATOR, OLD),
            (&LIST.0, K_LIST, OLD),
            (&NEWER_LIST.0, K_LIST, L_NEWER_LIST),
            (&DESCRIPTOR_HEAP.0, K_DESCRIPTOR_HEAP, OLD),
            (&PIPELINE.0, K_PIPELINE, OLD),
        ];
        for (t, kind, l) in tables {
            assert!(t.len() <= MAX_SLOTS);
            for (i, f) in t.iter().enumerate() {
                assert!(!f.is_null(), "{} slot {i}", object::KINDS[kind]);
                if i > 7 {
                    assert!(is_missing(kind, l, i, *f), "{} slot {i}", object::KINDS[kind]);
                }
            }
        }
        // The newer layouts' stand-ins name the method the slot holds there.
        assert_eq!(object::method_name(K_QUEUE, L_NEWER_QUEUE, newer_queue_slot(30)), "queue.30 PresentX");
        assert_eq!(object::method_name(K_LIST, L_NEWER_LIST, newer_list_slot(137)), "list.137 ResetX");
    }
}
