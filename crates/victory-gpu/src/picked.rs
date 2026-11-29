//! Buffers shaders write through views they pick from the heap (`VICTORY_PICKED_WRITES`): cut, never set in the
//! best build. What is left answers as with the variable unset. // LEAN-SWEEP

use std::sync::Arc;

use crate::host::HostList;
use crate::shadow::Shadow;

/// Off. // LEAN-SWEEP
pub(crate) fn on() -> bool {
    false
}

/// Whether what is found is landed: no. // LEAN-SWEEP
pub(crate) fn lands() -> bool {
    false
}

/// Nothing to note (only `crate::host::upcheck`'s test calls it). // LEAN-SWEEP
#[cfg(test)]
pub(crate) fn runs_in(_list: &HostList) {}

/// Nothing to note (only `crate::host::upcheck`'s test calls it). // LEAN-SWEEP
#[cfg(test)]
pub(crate) fn shown(_views: Vec<(Arc<Shadow>, u64, u64)>, _all: bool) {}

/// A range of a copy: title address and bytes.
pub(crate) type Range = (Arc<Shadow>, usize, usize);

/// What is done with a submission: nothing. // LEAN-SWEEP
#[derive(Default)]
pub(crate) struct Ranges {
    /// To be declared.
    pub(crate) written: Vec<Range>,
    /// To be compared only.
    pub(crate) looked: Vec<Range>,
}

/// Nothing to declare or look at. // LEAN-SWEEP
pub(crate) fn declare(_runs: &[&HostList]) -> Ranges {
    Ranges::default()
}

/// Never reached: nothing is looked at. // LEAN-SWEEP
pub(crate) fn found(_copy: &Arc<Shadow>, _at: usize) {}

/// For the frame-rate line: nothing. // LEAN-SWEEP
pub(crate) fn log(_frames: f64) {}

/// Declared writes, per copy (`picked` is always empty). // LEAN-SWEEP
pub(crate) fn with(back: Vec<(Arc<Shadow>, Vec<(usize, usize)>)>, _picked: &[Range]) -> Vec<(Arc<Shadow>, Vec<(usize, usize)>)> {
    back
}
