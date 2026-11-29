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
//! - `3`: no card work. A submission's lists are not sent: in the line's
//!   order their bottom-of-pipe writes are done on the CPU and they are
//!   recycled; fences are set when the line reaches their signal. Nothing
//!   runs on the card, so nothing the title reuses can fault it. The title's
//!   calls into our layer and the translation of its lists stay as they are.
//!   Black picture; read backs stay stale. Not meant to be switched off again.
//! - `4`: as `3`, and fences are told at submission as with `1`.
//!
//! Unset or `0`: off, the normal build.
//!
//! `VICTORY_BENCH_SWITCH=<file>` (Windows path): the level is instead read
//! from that file at each present (first byte `0` to `4`; a missing file
//! is `0`), so the rig can be switched on in a scene and off again. Each
//! change is logged with the present count. Once a level >= 1 was on, fences
//! never move back for the rest of the run.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};

static LEVEL: AtomicU8 = AtomicU8::new(0);
static EVER_ON: AtomicBool = AtomicBool::new(false);
static PRESENTS: AtomicU64 = AtomicU64::new(0);

fn switch_file() -> Option<&'static std::path::PathBuf> {
    static FILE: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    FILE.get_or_init(|| {
        let file = std::env::var_os("VICTORY_BENCH_SWITCH").filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
        if let Some(f) = &file {
            tracing::warn!(file = %f.display(), "VICTORY_BENCH_SWITCH: rig level read from this file at each present");
        }
        file
    })
    .as_ref()
}

fn set_level(level: u8) {
    let old = LEVEL.swap(level, Relaxed);
    if level >= 1 {
        EVER_ON.store(true, Relaxed);
    }
    if old != level {
        tracing::warn!(level, presents = PRESENTS.load(Relaxed), "VICTORY_BENCH rig level now (timing rig, picture may be wrong)");
    }
}

fn init() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        if switch_file().is_some() {
            return;
        }
        let level = std::env::var("VICTORY_BENCH_EARLY_FENCES").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        if level > 0 {
            tracing::warn!(level, "VICTORY_BENCH_EARLY_FENCES: fences told at submission (timing rig, picture may be wrong)");
            set_level(level);
        }
    });
}

/// Called at each present: with a switch file, takes its level.
pub(crate) fn at_present() {
    init();
    PRESENTS.fetch_add(1, Relaxed);
    if let Some(file) = switch_file() {
        let level = match std::fs::read(file) {
            Ok(b) => match b.first() {
                Some(b'1') => 1,
                Some(b'2') => 2,
                Some(b'3') => 3,
                Some(b'4') => 4,
                _ => 0,
            },
            Err(_) => 0,
        };
        set_level(level);
    }
}

/// Fences are told at submission.
pub(crate) fn early_fences() -> bool {
    init();
    matches!(LEVEL.load(Relaxed), 1 | 2 | 4)
}

/// Submissions are not sent to the card (levels 3 and 4).
pub(crate) fn drop_card() -> bool {
    init();
    LEVEL.load(Relaxed) >= 3
}

/// A fence's landing must not move it back (a level >= 1 was on at some point).
pub(crate) fn fences_never_back() -> bool {
    init();
    EVER_ON.load(Relaxed)
}

/// A present does not wait for the line.
pub(crate) fn no_present_wait() -> bool {
    init();
    LEVEL.load(Relaxed) == 2
}
