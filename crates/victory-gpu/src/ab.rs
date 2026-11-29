//! Switches that change while the title runs (`VICTORY_AB`): cut, never set in the best build.
//! What is left answers as with the variable unset. // LEAN-SWEEP

/// Whether `switch` is on now, if it is one of those that change: never. // LEAN-SWEEP
pub(crate) fn pick(_switch: &str) -> Option<bool> {
    None
}

/// The number of `switch` among those that change: none. // LEAN-SWEEP
pub(crate) fn bit(_switch: &str) -> Option<u32> {
    None
}

/// Whether the switch of that number is on now: off. // LEAN-SWEEP
pub(crate) fn on(_bit: u32) -> bool {
    false
}

/// The title's present ends on this thread: nothing changes. // LEAN-SWEEP
pub(crate) fn presented(_change: impl Fn(&str, bool, bool)) {}
