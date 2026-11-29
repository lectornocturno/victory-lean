//! Gate 0 rigs of the rewrite plan: timing only, the picture may be wrong.
//!
//! `VICTORY_BENCH_EARLY_FENCES`, read once:
//! - `1`: a title queue's fence signal is told to the title when it is
//!   submitted, not when the work before it has run and landed. The title
//!   stops spinning on our line; the card still runs everything in order
//!   (the queued signal sets the same value again later, and a fence never
//!   moves back while this is on).
//! - `2`: as `1`, and a present does not wait for the line either. The line
//!   may grow without bound: cap the run's memory.
//!
//! Unset or `0`: off, the normal build.

use std::sync::OnceLock;

fn level() -> u8 {
    static LEVEL: OnceLock<u8> = OnceLock::new();
    *LEVEL.get_or_init(|| {
        let level = std::env::var("VICTORY_BENCH_EARLY_FENCES").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        if level > 0 {
            tracing::warn!(level, "VICTORY_BENCH_EARLY_FENCES: fences told at submission (timing rig, picture may be wrong)");
        }
        level
    })
}

/// Fences are told at submission.
pub(crate) fn early_fences() -> bool {
    level() >= 1
}

/// A present does not wait for the line.
pub(crate) fn no_present_wait() -> bool {
    level() >= 2
}
