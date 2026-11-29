//! What is left of the check of sends up to copies in the card's memory: off,
//! every call does nothing. LEAN-SWEEP: the callers in other modules are
//! inlined by a later pass.

/// Never on. LEAN-SWEEP
pub(crate) fn on() -> bool {
    false
}

/// LEAN-SWEEP
pub(crate) fn note(_copy: u64, _at: usize, _was: &[u8], _new: &[u8]) {}
