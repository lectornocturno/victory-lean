//! Command allocators and lists (session 2.3 records, session 2.8
//! translates).
//!
//! 2.3: allocators and lists as **recorders only**: every list call is
//! written down as it comes (the list object's layout and both table
//! layouts are in [`crate::families`]; the put limits stay 0 so every
//! command is a call), and `Close` hands the recording to translation.
//!
//! 2.8: translation workers turn a [`Recording`] into host lists
//! ([`Translated`]): draw state, pipeline, root constants, table base slots,
//! vertex/index views into the mirror (`memory::locate`), barriers,
//! rectangle lists, value-wait cuts, bench hooks. Translation happens on
//! workers, never on the submit thread, and makes **no** host object or
//! descriptor per draw (`budget::Counter::PerDrawObjects`) and defers **no**
//! CPU step from a draw to submission (`budget::Counter::DeferredSteps`):
//! both invariants read 0.
//!
//! A list submitted again without a reset runs its content again: the
//! translation is kept with the list until its next reset, not consumed by
//! the first submission (the title submits one list every frame without
//! recording it again; see `line`).

/// A title list's recording, from its reset to its close: the calls as
/// they came (2.3 fills it; 2.8 reads it). Opaque for now.
#[derive(Debug, Default)]
pub struct Recording {
    /// Which recording of the list this is (counts resets).
    pub number: u64,
    /// Calls written down.
    pub calls: u64,
}

/// What a recording became on the host (2.8): opaque host lists, the gates
/// its cuts need (value waits inside it), and what landing does after it
/// (bottom-of-pipe values, readbacks it names).
#[derive(Debug, Default)]
pub struct Translated {
    /// The title list (its address) and its recording number.
    pub list: usize,
    pub recording: u64,
    /// Pieces cut at value waits: the gates before each piece after the
    /// first.
    pub cuts: Vec<crate::line::Gate>,
    pub landing: Vec<crate::line::Landing>,
}
