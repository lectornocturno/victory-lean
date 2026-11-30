//! The submission line (session 2.3, "line, landing, present"): queues,
//! fences, `ExecuteCommandLists(X)`, the line with its gates, value waits
//! and list cuts, frame tokens, the landing thread, `PresentX`, compose and
//! frame pacing. **Owns** the queue and fence tables ([`QUEUE`],
//! [`NEWER_QUEUE`], [`FENCE`]) and the device slots of [`fill_device`].
//!
//! Design (`docs/PHASE2-PLAN.md` section 2, "Line" and "Landing"):
//! - Five title queues onto **one** host queue, in an order that respects
//!   every title queue's own order and the gates between them.
//! - The submit thread does **only** order, gates, stitch, send. It checks
//!   gates; it never does their work. Anything else on it counts
//!   `budget::Counter::SubmitOtherNs` (an invariant: 0). Its worked time is
//!   `budget::Counter::SubmitNs` (budget ≤ 5 ms a frame).
//! - A batch's [`Gate`]s are met in [`Gate::rank`] order. Once its fence and
//!   value gates are met, the line *requests* the harvest
//!   (`memory::request_harvest`, returns at once; workers do it) and the
//!   batch waits on [`Gate::Harvest`], **last**: a released list must not
//!   read memory the title wrote in response to a value or fence. The
//!   harvest includes the heap's dirty-page sync and the texture uploads
//!   (`memory::DirtySubscriber`), so they are behind the same gate.
//!   [`Gate::HeapSynced`] covers only slots written by API calls
//!   (`Create*View`, `CopyDescriptors`).
//! - What goes to the host queue for a batch, in order: the harvest's card
//!   work, the stitch (state transitions from each list's exit states to the
//!   next one's entry states, [`crate::list::Translated`]), the lists, the
//!   readback copies the batch's landing names, the host fence.
//! - Landing, after the host fence, in order: the readback list entries
//!   ([`Landing::Readback`], by index into `memory::readback_list`),
//!   bottom-of-pipe values as CPU stores, fence sets. Nothing else. Query
//!   results do not exist on this title.
//! - No waits on the card inside a frame that the title did not ask for
//!   (`budget::Counter::SyncPoints`, an invariant: 0). Telling a fence at
//!   submission while the card still runs faults the card (digest section 1).
//! - Title waits on fences and memory values count, beyond card completion,
//!   into `budget::Counter::TitleWaitNs` (budget ≤ 3 ms a frame).
//!
//! The resubmitted list: one list is submitted every frame, alone and first
//! on its queue, without ever being recorded again (census in the digest,
//! session 2.0). A submission runs what the list holds, every time; the old
//! core ran it empty from its second submission on (`list.rs` `detach`).

use crate::families::child;
use crate::object::{FENCE as K_FENCE, NEWER_QUEUE as L_NEWER_QUEUE, OLD, QUEUE as K_QUEUE, Table};

/// The queue table, old layout (2.3 fills it).
pub(crate) static QUEUE: Table<36> = Table(child::<K_QUEUE, OLD, 36>());
/// The queue table, newer layout: old slot `s >= 14` at `s + 2`
/// ([`crate::families::newer_queue_slot`]). Filled together with [`QUEUE`].
pub(crate) static NEWER_QUEUE: Table<36> = Table(child::<K_QUEUE, L_NEWER_QUEUE, 36>());
/// The fence table. Fill slots 8 (`GetCompletedValue`) and 12
/// (`GetGPUAddressX`) before handing out a fence: they return values, and a
/// stand-in would answer `E_NOTIMPL` as one.
pub(crate) static FENCE: Table<24> = Table(child::<K_FENCE, OLD, 24>());

/// The line's device slots: 8 `CreateCommandQueue`, 36 `CreateFence`, 48
/// `CreateCommandQueueX`. Today none: stand-ins.
pub(crate) const fn fill_device(f: [*const (); 160]) -> [*const (); 160] {
    f
}

/// One of the title's queues, by the order it was made in (at most five).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TitleQueue(pub u8);

/// The title's queues at most.
pub const TITLE_QUEUES: usize = 5;

/// A title fence object (its address).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FenceRef(pub usize);

/// A host command list ready to send (opaque: the module that recorded it
/// owns it; 2.3 defines the handle and how it is recycled).
#[derive(Debug, PartialEq, Eq)]
pub struct HostList(pub u32);

/// What a batch waits for before it is sent, in [`Gate::rank`] order. The
/// submit thread only checks gates; others meet them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    /// The list is translated onto host lists (2.8's workers).
    Translated { list: usize, recording: u64 },
    /// A title fence reached a value (`Queue::Wait`).
    Fence { fence: FenceRef, value: u64 },
    /// A value in title memory met a comparison (`WaitOnMemory32X/64X`).
    Value { address: u64, comparison: u32, reference: u64, wide: bool },
    /// Descriptor slots written by API calls are in place up to this epoch
    /// (dirty-page changes to heaps come with the harvest).
    HeapSynced(crate::descriptor::HeapEpoch),
    /// The harvest requested after the gates above were met is done, with
    /// every subscriber's work (always the last gate).
    Harvest(crate::memory::HarvestEpoch),
}

impl Gate {
    /// This gate's rank: gates are met lowest first; the harvest is last.
    pub fn rank(&self) -> usize {
        match self {
            Gate::Translated { .. } => 0,
            Gate::Fence { .. } => 1,
            Gate::Value { .. } => 2,
            Gate::HeapSynced(_) => 3,
            Gate::Harvest(_) => 4,
        }
    }
}

/// What landing does after a batch's host fence, in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Landing {
    /// Copy readback list entry into title memory (the card copy was sent
    /// before the host fence).
    Readback(crate::memory::ReadbackIndex),
    /// A bottom-of-pipe value, stored by the CPU (`WriteValueBottomOfPipe32X/64X`).
    Value { address: u64, value: u64, wide: bool },
    /// A title fence takes a value (`Queue::Signal`, `SignalX`).
    FenceSet { fence: FenceRef, value: u64 },
}

/// One unit the submit thread sends: the lists of one title submission (or
/// a piece of one, cut at a value wait), its gates, the card work before it
/// and its landing. Sessions add to it only through these fields.
#[derive(Debug, Default)]
pub struct Batch {
    pub queue: Option<TitleQueue>,
    pub gates: Vec<Gate>,
    /// Card work before the lists (the harvest's, once its gate is met).
    pub before: Vec<crate::memory::CardWork>,
    /// Shared with the list: it keeps its translation until its next reset,
    /// so a list submitted again runs it again.
    pub lists: Vec<std::sync::Arc<crate::list::Translated>>,
    pub landing: Vec<Landing>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_harvest_is_the_last_gate() {
        let gates = [
            Gate::Harvest(crate::memory::HarvestEpoch(1)),
            Gate::Value { address: 0, comparison: 0, reference: 0, wide: false },
            Gate::Fence { fence: FenceRef(0), value: 0 },
            Gate::Translated { list: 0, recording: 0 },
            Gate::HeapSynced(crate::descriptor::HeapEpoch(0)),
        ];
        let mut sorted = gates;
        sorted.sort_by_key(Gate::rank);
        assert!(matches!(sorted[4], Gate::Harvest(_)));
        for (i, g) in sorted.iter().enumerate() {
            assert_eq!(g.rank(), i);
        }
    }
}
