//! The phases of the `alt` switches (`VICTORY_<NAME>=alt`): on in every
//! second period of a switch's own length, all counted from one start, so
//! that switches of different periods cross in every combination.
//!
//! The period is 20 s.

/// Whether switch `name` (`VICTORY_<NAME>`) is in an ON phase now.
pub(crate) fn on(name: &str) -> bool {
    // A member of `VICTORY_SUBMIT_TRIM` set by it alone takes its phase.
    if crate::trim::follows(name) {
        return crate::trim::on();
    }
    // With `VICTORY_SUBMIT_TRIM` set (either way) the seconds are counted on
    // the cheap clock (`crate::clock`): a clock read here is a system call
    // under Wine, and this is asked per fill or per asking by some switches.
    if crate::trim::mode() != 0 {
        static START_CHEAP: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
        let start = *START_CHEAP.get_or_init(crate::clock::since_start);
        return (crate::clock::since_start().saturating_sub(start).as_secs() / period(name)) % 2 == 1;
    }
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let start = *START.get_or_init(std::time::Instant::now);
    (start.elapsed().as_secs() / period(name)) % 2 == 1
}

/// The period of switch `name`, seconds.
pub(crate) fn period(_name: &str) -> u64 {
    20
}
