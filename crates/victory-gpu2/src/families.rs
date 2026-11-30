//! Every object family's function table, in every layout the title uses,
//! and the object layouts the title's inlined code reads. Slot numbers are
//! the old core's and the capture schema's (`victory_tcapture::schema`):
//! queues and lists have an old and a newer layout (`device::newer`, set
//! when the device is created as `ID3D12Device11`); the newer queue has two
//! methods more before `Signal` (old slot `s >= 14` sits at `s + 2`), the
//! newer list two more before `ExecuteIndirect` (old `s >= 59` at `s + 2`)
//! and three of its own (142, 146, 148).
//!
//! Every slot starts as a stand-in that names itself (`object::missing`).
//! Each family's table lives in the module that owns it, and so do that
//! module's device slots (a `fill_device` the device table chains), so no
//! two sessions edit the same lines:
//!
//! | Family | Table(s) | Device slots | Session |
//! |---|---|---|---|
//! | queue, fence | `line::{QUEUE, NEWER_QUEUE, FENCE}` | `line::fill_device` | 2.3 |
//! | allocator, list | `list::{ALLOCATOR, LIST, NEWER_LIST}` | `list::fill_device` | 2.3 (recording), 2.8 |
//! | page pools | none | `memory::fill_device` | 2.4 |
//! | heap, resource | `resource::{HEAP, RESOURCE}` | `resource::fill_device` | 2.5 |
//! | descriptor heap | `descriptor::DESCRIPTOR_HEAP` | `descriptor::fill_device` | 2.6 |
//! | pipeline | `pipeline::PIPELINE` | `pipeline::fill_device` | 2.7 |
//! | root signature, query heap, command signature | `root`, `query`, `signature` | in `device` | forked (2.0); root changes are T2's and 2.7's |
//! | device, DXGI | `device::FUNCTIONS`, `dxgi` | | 2.0 |
//!
//! Slot 0 (`QueryInterface`) is a stand-in in every table until its family
//! is written. **Before handing out an object, fill every slot that returns
//! a value rather than an `HRESULT`** (fence 8 and 12, resource 11,
//! descriptor heap 8-10, list 8): a stand-in answers `E_NOTIMPL`, which the
//! title would take as a value or an address.
//!
//! The layouts below are the prefixes the title reads; a family's own
//! fields follow its prefix (`#[repr(C)]`, prefix first). Their offsets are
//! asserted, as in the old core.
#![allow(dead_code)]

use std::sync::atomic::AtomicU64;

use crate::object::{self, Object};

/// A device child's table in layout `L`: stand-ins, the object methods
/// (private data, name) and `GetDevice` (slot 7).
pub(crate) const fn child<const KIND: usize, const L: u8, const N: usize>() -> [*const (); N] {
    let mut f = object::d3d12_object(object::missing_table_in::<KIND, L, N>());
    f[7] = object::parent_device as *const ();
    f
}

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
    use crate::object::{
        ALLOCATOR as K_ALLOCATOR, DESCRIPTOR_HEAP as K_DESCRIPTOR_HEAP, FENCE as K_FENCE, HEAP as K_HEAP,
        LIST as K_LIST, MAX_SLOTS, NEWER_LIST as L_NEWER_LIST, NEWER_QUEUE as L_NEWER_QUEUE, OLD,
        PIPELINE as K_PIPELINE, QUEUE as K_QUEUE, RESOURCE as K_RESOURCE, is_missing,
    };
    use crate::{descriptor, line, list, pipeline, resource};

    /// Every slot of every table is filled: a stand-in that names its own
    /// slot in the table's own layout, or a written method.
    #[test]
    fn every_slot_is_filled_in_its_layout() {
        // (table, family, layout, whether its session wrote it yet)
        let tables: [(&[*const ()], usize, u8, bool); 10] = [
            (&resource::HEAP.0, K_HEAP, OLD, false),
            (&resource::RESOURCE.0, K_RESOURCE, OLD, false),
            (&line::FENCE.0, K_FENCE, OLD, true),
            (&line::QUEUE.0, K_QUEUE, OLD, true),
            (&line::NEWER_QUEUE.0, K_QUEUE, L_NEWER_QUEUE, true),
            (&list::ALLOCATOR.0, K_ALLOCATOR, OLD, true),
            (&list::LIST.0, K_LIST, OLD, true),
            (&list::NEWER_LIST.0, K_LIST, L_NEWER_LIST, true),
            (&descriptor::DESCRIPTOR_HEAP.0, K_DESCRIPTOR_HEAP, OLD, false),
            (&pipeline::PIPELINE.0, K_PIPELINE, OLD, false),
        ];
        for (t, kind, l, written) in tables {
            assert!(t.len() <= MAX_SLOTS);
            for (i, f) in t.iter().enumerate() {
                assert!(!f.is_null(), "{} slot {i}", object::KINDS[kind]);
                if i > 7 && !written {
                    assert!(is_missing(kind, l, i, *f), "{} slot {i}", object::KINDS[kind]);
                }
                // A stand-in names its own slot in its own layout, never another's.
                for other in 0..t.len() {
                    if other != i {
                        assert!(!is_missing(kind, l, other, *f), "{} slot {i}", object::KINDS[kind]);
                    }
                }
            }
        }
        // The slots that return values are written in the families 2.3 wrote.
        for (t, kind) in [(&line::FENCE.0[..], K_FENCE), (&list::LIST.0[..], K_LIST)] {
            for i in [8usize, 12].into_iter().filter(|&i| kind == K_FENCE || i == 8) {
                assert!(!is_missing(kind, OLD, i, t[i]), "{} slot {i}", object::KINDS[kind]);
            }
        }
        // The newer layouts' stand-ins name the method the slot holds there.
        assert_eq!(object::method_name(K_QUEUE, L_NEWER_QUEUE, newer_queue_slot(30)), "queue.30 PresentX");
        assert_eq!(object::method_name(K_LIST, L_NEWER_LIST, newer_list_slot(137)), "list.137 ResetX");
    }
}
