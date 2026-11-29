//! What was the card-memory census (a switch, off in every play build): what
//! is left are the entry points other modules still call, each doing what it
//! did with the switch off - nothing. LEAN-SWEEP: a later pass removes the
//! calls and this module.

use std::sync::atomic::AtomicU64;

use windows::core::Interface;

/// What was counted.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    IndirectScratch,
    BatchPlace,
    PlaceBetween,
    CardSteps,
    CardHashes,
    IndirectBudget,
    TitleCopies,
    OtherCard,
    SendUpload,
    ListScratch,
    OtherUpload,
    SendMapped,
    TitleCopiesMapped,
    ListScratchMapped,
    OtherMapped,
}

/// Always off. LEAN-SWEEP
pub(crate) fn on() -> bool {
    false
}

/// LEAN-SWEEP
pub(crate) fn tag(_object: &impl Interface, _kind: Kind, _bytes: u64) {}

/// LEAN-SWEEP
pub(crate) fn allocator(_object: &impl Interface) {}

/// LEAN-SWEEP
pub(crate) fn allocator_reset() {}

/// LEAN-SWEEP
pub(crate) fn list_reset(_last: &AtomicU64) {}

/// LEAN-SWEEP
pub(crate) fn swap_chain(_buffers: u32, _width: u32, _height: u32) {}

/// LEAN-SWEEP
#[cfg(feature = "diagnostics")]
pub(crate) fn lines(_lists: [u64; 2], _old: [u64; 3]) -> Option<[String; 2]> {
    None
}

/// LEAN-SWEEP
#[cfg(feature = "diagnostics")]
pub(crate) fn more_lines(_used: [[u64; 2]; 3], _alive_other: u64, _idle: [[u64; 2]; 3]) -> Option<Vec<String>> {
    None
}

/// LEAN-SWEEP
pub(crate) fn period_from() -> u64 {
    0
}

/// Why a texture wanted has no card copy.
#[derive(Clone, Copy)]
pub(crate) enum Want {
    Room,
    Away,
    Partly,
}

/// LEAN-SWEEP
pub(crate) fn not_reached(_n: u64) {}

/// Why a texture slot shows the gray stand-in or a null view.
#[derive(Clone, Copy)]
pub(crate) enum Blank {
    Room,
}

/// LEAN-SWEEP
pub(crate) fn blank(_why: Blank, _dimension: u32) {}

/// What a slot's wait was last spent on.
#[derive(Clone, Copy)]
pub(crate) enum WaitWhy {
    Away,
    Room,
}

/// Why a texture pass stopped.
#[derive(Clone, Copy)]
pub(crate) enum Stop {
    Bytes,
    Time,
    Reserve,
    Upload,
    RefusalCap,
    SlotCap,
    Nothing,
}

/// LEAN-SWEEP
pub(crate) fn pass_stopped(_why: Stop, _beyond: u64) {}

/// The texture pass's stages.
pub(crate) mod stage {
    pub(crate) const UPKEEP: usize = 0;
    pub(crate) const DUE: usize = 1;
    pub(crate) const LOOKUP: usize = 2;
    pub(crate) const RECHECK: usize = 3;
    pub(crate) const MAPPED: usize = 4;
    pub(crate) const ROOM: usize = 5;
    pub(crate) const SAME: usize = 8;
    pub(crate) const RECORD: usize = 10;
    pub(crate) const PRINT: usize = 11;
    pub(crate) const SHOW_AFTER: usize = 12;
    pub(crate) const OTHER: usize = 13;
}

/// The timer of one texture pass: inert. LEAN-SWEEP
pub(crate) struct PassTimer;

impl PassTimer {
    #[inline]
    pub(crate) fn new(_kind: usize) -> PassTimer {
        PassTimer
    }

    #[inline]
    pub(crate) fn lap(&mut self, _stage: usize) {}

    #[inline]
    pub(crate) fn handed(&mut self, _n: usize) {}

    #[inline]
    pub(crate) fn looked(&mut self) {}

    #[inline]
    pub(crate) fn uploaded(&mut self, _bytes: u64) {}

    pub(crate) fn finish(self, _why: Stop) {}
}

/// LEAN-SWEEP
pub(crate) fn finished(_last: u64) {}
