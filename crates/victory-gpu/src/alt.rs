//! LEAN-SWEEP: the phases of the `alt` switches (`VICTORY_<NAME>=alt`), left
//! for callers in other partitions that read them only with `alt`; goes with
//! them. On in every second 20 s period, counted from one start.

/// Whether switch `name` is in an ON phase now.
pub(crate) fn on(name: &str) -> bool {
    static START: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
    let start = *START.get_or_init(crate::clock::since_start);
    (crate::clock::since_start().saturating_sub(start).as_secs() / period(name)) % 2 == 1
}

/// The period of switch `name`, seconds.
pub(crate) fn period(_name: &str) -> u64 {
    20
}
