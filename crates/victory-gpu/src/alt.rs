//! The phases of the `alt` switches (`VICTORY_<NAME>=alt`): on in every
//! second period of a switch's own length, all counted from one start, so
//! that switches of different periods cross in every combination.
//!
//! The period is 20 s unless `VICTORY_ALT_PERIODS` names another, as
//! `NAME=40,OTHER=80` (with or without the `VICTORY_` prefix). Switches of
//! 20 s and 40 s then give, in every 80 s: both off, the first on, the
//! second on, both on; `gamelab phases --pairs` tells them apart by the
//! times their switch lines change.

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
pub(crate) fn period(name: &str) -> u64 {
    static PERIODS: std::sync::OnceLock<Vec<(String, u64)>> = std::sync::OnceLock::new();
    let periods = PERIODS.get_or_init(|| {
        let list: Vec<(String, u64)> = std::env::var("VICTORY_ALT_PERIODS")
            .unwrap_or_default()
            .split(',')
            .filter_map(|item| {
                let (n, p) = item.split_once('=')?;
                let n = n.trim();
                let n = if n.starts_with("VICTORY_") { n.to_owned() } else { format!("VICTORY_{n}") };
                Some((n, p.trim().parse::<u64>().ok().filter(|&p| p >= 5)?))
            })
            .collect();
        if !list.is_empty() {
            tracing::info!(?list, "alt switches with periods of their own (VICTORY_ALT_PERIODS), the others 20 s");
        }
        list
    });
    periods.iter().find(|(n, _)| n == name).map_or(20, |&(_, p)| p)
}
