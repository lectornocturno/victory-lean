//! Descriptor heaps (session 2.6): records as data in the title's slot
//! order, view creation, the diff worker and its gate, the strides table,
//! objects kept alive per slot, views off their element (per 2.1's result).
//!
//! Design (`docs/PHASE2-PLAN.md` section 2, "Descriptors"):
//! - The old record encoding and the title's slot order stay: the title
//!   copies records as bytes with its own CPU code, keeps ordinary data in
//!   the same heap, and shaders index heaps directly.
//! - Slots change at `Create*View` / `CopyDescriptors` and through a
//!   dirty-page **diff worker** off the submit thread; a submission gates on
//!   the worker having reached its epoch ([`HeapEpoch`],
//!   `line::Gate::HeapSynced`).
//! - No dynamic slots, no per-draw tables (`budget::Counter::PerDrawObjects`).
//!
//! Budget line: `HeapSyncSlots`, `HeapSyncNs` (exit: 14 k byte-copied slots
//! a frame synced in < 1 ms, off the submit thread).

/// How far the diff worker has synced the heaps: a submission recorded
/// after the title wrote slots waits for an epoch at least this.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HeapEpoch(pub u64);

/// A slot: its title CPU descriptor address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SlotAddress(pub u64);

/// The epoch the diff worker has reached. shortcut: no heaps yet (2.6).
pub fn synced() -> HeapEpoch {
    HeapEpoch(0)
}
