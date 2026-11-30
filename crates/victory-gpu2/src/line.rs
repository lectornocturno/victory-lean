//! The submission line (session 2.3, "line, landing, present"): queues,
//! fences, `ExecuteCommandLists(X)`, the line with its gates, value waits
//! and list cuts, frame tokens, the landing thread, `PresentX`, compose and
//! frame pacing.
//!
//! Design (`docs/PHASE2-PLAN.md` section 2, "Line" and "Landing"):
//! - Five title queues onto **one** host queue, in an order that respects
//!   every title queue's own order and the gates between them.
//! - The submit thread does **only** order, gates, stitch, send. Anything
//!   else on it counts `budget::Counter::SubmitOtherNs` (an invariant: 0).
//!   Its worked time is `budget::Counter::SubmitNs` (budget ≤ 5 ms a frame).
//! - A batch waits on its [`Gate`]s in the order of [`Gate::ORDER`]; the
//!   dirty harvest comes **last**, after value and fence gates, or a released
//!   list could read memory the title wrote in response.
//! - Landing, after the host fence, in order: the readback list
//!   (`memory::Readback`), bottom-of-pipe values as CPU stores, fence sets.
//!   Nothing else. Query results do not exist on this title (stub).
//! - No waits on the card inside a frame that the title did not ask for
//!   (`budget::Counter::SyncPoints`, an invariant: 0). Telling a fence at
//!   submission while the card still runs faults the card (digest section 1).
//! - Title waits on fences and memory values count, beyond card completion,
//!   into `budget::Counter::TitleWaitNs` (budget ≤ 3 ms a frame).
//!
//! What it takes from the others: [`crate::list::Translated`] (what a list
//! became), [`crate::memory::harvest`], the descriptor diff's epoch
//! ([`crate::descriptor::HeapEpoch`]).
//!
//! The resubmitted list: one list is submitted every frame, alone and first
//! on its queue, without ever being recorded again (census in the digest,
//! session 2.0). A submission runs what the list holds, every time; the old
//! core ran it empty from its second submission on (`list.rs` `detach`).

/// One of the title's queues, by the order it was made in (at most five).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TitleQueue(pub u8);

/// The title's queues at most.
pub const TITLE_QUEUES: usize = 5;

/// A title fence object (its address).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FenceRef(pub usize);

/// What a batch waits for before it is sent. Every gate is met off the
/// submit thread's critical path except by checking it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    /// The list is translated onto host lists (2.8's workers).
    Translated { list: usize, recording: u64 },
    /// A title fence reached a value (`Queue::Wait`).
    Fence { fence: FenceRef, value: u64 },
    /// A value in title memory met a comparison (`WaitOnMemory32X/64X`).
    Value { address: u64, comparison: u32, reference: u64, wide: bool },
    /// The descriptor diff worker has synced the heap to at least this epoch.
    HeapSynced(crate::descriptor::HeapEpoch),
    /// The dirty harvest for this batch is copied (always the last gate).
    Harvest { epoch: u64 },
}

impl Gate {
    /// The order gates are taken in: a gate's rank (lower first).
    pub const ORDER: [&'static str; 5] = ["Translated", "Fence", "Value", "HeapSynced", "Harvest"];

    /// This gate's rank in [`Gate::ORDER`].
    pub fn rank(&self) -> usize {
        match self {
            Gate::Translated { .. } => 0,
            Gate::Fence { .. } => 1,
            Gate::Value { .. } => 2,
            Gate::HeapSynced(_) => 3,
            Gate::Harvest { .. } => 4,
        }
    }
}

/// What landing does after a batch's host fence, in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Landing {
    /// Copy a readback entry from the card into title memory.
    Readback(crate::memory::Readback),
    /// A bottom-of-pipe value, stored by the CPU (`WriteValueBottomOfPipe32X/64X`).
    Value { address: u64, value: u64, wide: bool },
    /// A title fence takes a value (`Queue::Signal`, `SignalX`).
    FenceSet { fence: FenceRef, value: u64 },
}

/// One unit the submit thread sends: the lists of one title submission (or
/// a piece of one, cut at a value wait), its gates and its landing.
#[derive(Debug, Default)]
pub struct Batch {
    pub queue: Option<TitleQueue>,
    pub lists: Vec<crate::list::Translated>,
    pub gates: Vec<Gate>,
    pub landing: Vec<Landing>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_harvest_is_the_last_gate() {
        let gates = [
            Gate::Harvest { epoch: 1 },
            Gate::Value { address: 0, comparison: 0, reference: 0, wide: false },
            Gate::Fence { fence: FenceRef(0), value: 0 },
            Gate::Translated { list: 0, recording: 0 },
            Gate::HeapSynced(crate::descriptor::HeapEpoch(0)),
        ];
        let mut sorted = gates;
        sorted.sort_by_key(Gate::rank);
        assert!(matches!(sorted[4], Gate::Harvest { .. }));
        for (i, g) in sorted.iter().enumerate() {
            assert_eq!(g.rank(), i);
        }
    }
}
