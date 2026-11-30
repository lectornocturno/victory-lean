//! Command allocators and lists (session 2.3 records, session 2.8
//! translates). **Owns** the allocator and list tables ([`ALLOCATOR`],
//! [`LIST`], [`NEWER_LIST`]) and the device slots of [`fill_device`]. 2.3
//! fills the recording slots; 2.8 changes only what recording hands over,
//! not the slots (so the two do not edit the same lines).
//!
//! 2.3: allocators and lists as **recorders only**: every list call is
//! written down as it comes (the list object's prefix is
//! `families::ListPrefix`: the put limits stay 0 so every command is a
//! call), and `Close` hands the [`Recording`] to translation.
//!
//! 2.8: translation workers turn a [`Recording`] into a [`Translated`]: draw
//! state, pipeline, root constants, table base slots, vertex/index views
//! into the mirror (`memory::locate`), barriers, rectangle lists, value-wait
//! cuts, bench hooks. Translation runs on workers, never on the submit
//! thread, and makes **no** host object or descriptor per draw
//! (`budget::Counter::PerDrawObjects`) and defers **no** CPU step from a
//! draw to submission (`budget::Counter::DeferredSteps`): both read 0.
//!
//! A list submitted again without a reset runs its content again: the
//! translation stays with the list until its next reset, not consumed by
//! the first submission (the title submits one list every frame without
//! recording it again; see `line`).

use crate::families::child;
use crate::object::{ALLOCATOR as K_ALLOCATOR, LIST as K_LIST, NEWER_LIST as L_NEWER_LIST, OLD, Table};

/// The allocator table (2.3).
pub(crate) static ALLOCATOR: Table<24> = Table(child::<K_ALLOCATOR, OLD, 24>());
/// The list table, old layout (2.3 fills it).
pub(crate) static LIST: Table<160> = Table(child::<K_LIST, OLD, 160>());
/// The list table, newer layout: old slot `s >= 59` at `s + 2`
/// ([`crate::families::newer_list_slot`]), plus 142, 146 (`Barrier`) and
/// 148 (`AllocateUploadX`) of its own. Filled together with [`LIST`].
pub(crate) static NEWER_LIST: Table<160> = Table(child::<K_LIST, L_NEWER_LIST, 160>());

/// The list device slots: 9 `CreateCommandAllocator`, 12
/// `CreateCommandList`, 73 `CreateCommandListX`. Today none: stand-ins.
pub(crate) const fn fill_device(f: [*const (); 160]) -> [*const (); 160] {
    f
}

/// A title list's recording, from its reset to its close: the calls as
/// they came (2.3 fills it; 2.8 reads it). Opaque for now.
#[derive(Debug, Default)]
pub struct Recording {
    /// Which recording of the list this is (counts resets).
    pub number: u64,
    /// Calls written down.
    pub calls: u64,
}

/// What a recording became on the host (2.8): host lists cut at value
/// waits, the gates before each piece after the first, what landing does
/// after it, and the texture states it needs at entry and leaves at exit
/// (the line's stitch transitions between lists from these).
#[derive(Debug, Default)]
pub struct Translated {
    /// The title list (its address) and its recording number.
    pub list: usize,
    pub recording: u64,
    /// The pieces, in order; `cuts[i]` are the gates before `pieces[i + 1]`.
    pub pieces: Vec<crate::line::HostList>,
    pub cuts: Vec<Vec<crate::line::Gate>>,
    pub landing: Vec<crate::line::Landing>,
    pub entry: Vec<(crate::texture::Subresource, crate::texture::TextureState)>,
    pub exit: Vec<(crate::texture::Subresource, crate::texture::TextureState)>,
}
