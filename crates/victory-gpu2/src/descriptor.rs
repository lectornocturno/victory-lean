//! Descriptor heaps (session 2.6): records as data in the title's slot
//! order, view creation, the diff worker and its gate, the strides table,
//! objects kept alive per slot, views off their element (per 2.1's result).
//!
//! Design (`docs/PHASE2-PLAN.md` section 2, "Descriptors"):
//! - The old record encoding and the title's slot order stay: the title
//!   copies records as bytes with its own CPU code, keeps ordinary data in
//!   the same heap, and shaders index heaps directly.
//! - Slots change at `Create*View` / `CopyDescriptors` (a submission gates
//!   on those being in place: [`HeapEpoch`], `line::Gate::HeapSynced`) and
//!   through a dirty-page **diff worker** off the submit thread.
//! - No dynamic slots, no per-draw tables (`budget::Counter::PerDrawObjects`).
//!
//! - The diff worker gets its dirty heap pages from the harvest (it
//!   subscribes, `memory::DirtySubscriber`; 2.4 alone owns write watching),
//!   so slot changes made by the title's CPU are synced behind the harvest
//!   gate. API-written slots are covered by [`HeapEpoch`].
//!
//! **Owns** the descriptor heap table ([`DESCRIPTOR_HEAP`]) and the device
//! slots of [`fill_device`].
//!
//! Budget line: `HeapSyncSlots`, `HeapSyncNs` (exit: 14 k byte-copied slots
//! a frame synced in < 1 ms, off the submit thread).

use crate::families::child;
use crate::object::{DESCRIPTOR_HEAP as K_DESCRIPTOR_HEAP, OLD, Table};

/// The descriptor heap table. Fill slots 8-10 (`GetDesc` and the two start
/// handles) before handing out a heap: they return structures through a
/// hidden pointer, which a stand-in would leave unwritten.
pub(crate) static DESCRIPTOR_HEAP: Table<24> = Table(child::<K_DESCRIPTOR_HEAP, OLD, 24>());

/// The descriptor device slots: 14, 15, 17-24, 61, 70, 71 (heaps, increment
/// size, views, samplers, copies, placed views). Today none.
pub(crate) const fn fill_device(f: [*const (); 160]) -> [*const (); 160] {
    f
}

/// A shader-visible (GPU) descriptor handle as the title passes it to
/// `Set*RootDescriptorTable`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuHandle(pub u64);

/// A slot by heap and index (what a table base becomes on the host).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SlotIndex {
    /// The descriptor heap object (its address).
    pub heap: usize,
    pub index: u32,
}

/// The slot a GPU handle names. shortcut: no heaps yet (2.6).
pub fn slot_of(handle: GpuHandle) -> Option<SlotIndex> {
    let _ = handle;
    None
}

/// The diff worker, subscribed to the harvest at device creation.
/// shortcut: no heaps yet (2.6); it adds no work.
pub(crate) struct DiffWorker;

impl crate::memory::DirtySubscriber for DiffWorker {
    fn dirty(&self, epoch: crate::memory::HarvestEpoch, runs: &[crate::memory::PageRun], into: &mut crate::memory::CardWork) {
        let _ = (epoch, runs, into);
    }
}

/// How far API-written slots are in place: a submission recorded after the
/// title wrote slots by API waits for an epoch at least this.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HeapEpoch(pub u64);

/// A slot: its title CPU descriptor address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SlotAddress(pub u64);

/// The epoch API-written slots have reached. shortcut: no heaps yet (2.6).
pub fn synced() -> HeapEpoch {
    HeapEpoch(0)
}
