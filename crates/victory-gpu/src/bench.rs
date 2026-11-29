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
//!   Black picture; read backs stay stale. The flights in the air when it
//!   goes on land first. Switching back to `0` works, but the picture and
//!   title memory may stay wrong until the title rewrites them: windows
//!   after a return are not clean measurements.
//! - `4`: the same as `3`. (It was `3` with fences told at submission; with
//!   no card work that lets the title reuse memory our translation threads
//!   still read, so the earliest safe tell is the one `3` gives.)
//!
//! Flags after the digit in the switch file: `p` a present does not wait for
//! the line (as `2`; the line stays bounded by its room for submissions,
//! whose wait is timed); `c` the frame clock is released: the title's frame
//! waits end at once instead of on its 33.3 ms ticks, so a title faster than
//! its own pacing shows; `e` (with `3`) fences are told at submission, an
//! experiment that shows how much translation latency the title waits for
//! (our translation may then read memory the title reused; it stopped the
//! title at its own breakpoint within a second); `t` (with `3`) translation
//! only works out what the title can see without the card: resets, closes,
//! written values, memory-value waits, query results and buffer copies, not
//! draws, dispatches, state or barriers (the house runs showed the title's
//! frame without card work following the number of translating threads);
//! `d` (any level) writes the title buffer ranges once, to the switch file's
//! name + `.ranges` (`crate::shadow::gate0_dump`), for CPU load sampling.
//! E.g. `3pc`; flags also work at level `0` (`0c`: the
//! normal build without the title's pacing).
//!
//! Unset or `0`: off, the normal build.
//!
//! `VICTORY_BENCH_SWITCH=<file>` (Windows path): the level is instead read
//! from that file at each present (first byte `0` to `4`; a missing, empty or
//! unreadable file leaves the level as it is), so the rig can be switched on in a scene and off again. Each
//! change is logged with the present count. Once a level >= 1 was on, fences
//! never move back for the rest of the run.
//!
//! `VICTORY_BENCH_BREAK=draws`, read once: a deliberately broken core, for
//! the title-capture bench's own check that a broken build is caught
//! (`docs/title-capture.md`, milestone 4). Every second draw and every
//! second dispatch of the lists translated from recordings
//! (`crate::list::thin`) is left out, counted over all lists together.
//! `draws:<n>` starts at the n-th picture: nothing is left out of the lists
//! translated before the title's present n-1 (a list still being translated
//! at that present can fall on either side). With more than one translation
//! thread, which draws are left out differs from play to play: two broken
//! plays need not match each other.
//! Unset, or any other value: off, nothing is left out. Never for a game
//! run.
//!
//! `VICTORY_BENCH_TEXTURES_NOW=1`, read once: for the title-capture player.
//! The core brings textures shaders pick by index to the card over many
//! frames (a slot is due some frames after it was written, a pass uploads
//! within a budget, and a slot shows its texture a pass after the upload).
//! A game run has had those frames by the time a capture starts; a play
//! starts with every slot of the start image just written and plays two
//! frames, so its surfaces read no texture. With the switch the first pass
//! takes every slot in the queue whenever it is due, without the budgets,
//! and the slots show their textures before the pass ends. Unset: off.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};

static LEVEL: AtomicU8 = AtomicU8::new(0);
static EVER_ON: AtomicBool = AtomicBool::new(false);
static PRESENTS: AtomicU64 = AtomicU64::new(0);
/// Flags of the switch file: [`NO_PRESENT_WAIT`], [`FREE_CLOCK`].
static FLAGS: AtomicU8 = AtomicU8::new(0);
const NO_PRESENT_WAIT: u8 = 1;
const FREE_CLOCK: u8 = 2;
/// The title's fence polls (`GetCompletedValue`) since the last report.
pub(crate) static POLLS: AtomicU64 = AtomicU64::new(0);
/// Fence events the title asked for that were not yet due, set since the last
/// report, and the time from each ask to its setting (microseconds, summed).
pub(crate) static EVENT_WAITS: AtomicU64 = AtomicU64::new(0);
pub(crate) static EVENT_WAIT_US: AtomicU64 = AtomicU64::new(0);
const EARLY_TELL: u8 = 4;
const LIGHT_TRANSLATION: u8 = 8;
const DUMP: u8 = 16;
/// Whether the title buffer ranges were written (flag `d`, once a run).
static DUMPED: AtomicBool = AtomicBool::new(false);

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

fn set_level(level: u8, flags: u8) {
    let old = LEVEL.swap(level, Relaxed);
    let old_flags = FLAGS.swap(flags, Relaxed);
    if level >= 1 {
        EVER_ON.store(true, Relaxed);
    }
    if old != level || old_flags != flags {
        tracing::warn!(
            level,
            no_present_wait = flags & NO_PRESENT_WAIT != 0,
            free_clock = flags & FREE_CLOCK != 0,
            presents = PRESENTS.load(Relaxed),
            flags = flags,
            "VICTORY_BENCH rig level now (timing rig, picture may be wrong)"
        );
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
            set_level(level, 0);
        }
    });
}

/// Called at each present: with a switch file, takes its level.
pub(crate) fn at_present() {
    init();
    let presents = PRESENTS.fetch_add(1, Relaxed) + 1;
    if presents % 150 == 0 {
        let (waits, us) = (EVENT_WAITS.swap(0, Relaxed) as f64, EVENT_WAIT_US.swap(0, Relaxed) as f64);
        tracing::info!(
            polls = POLLS.swap(0, Relaxed) as f64 / 150.0,
            event_waits = waits / 150.0,
            event_wait_ms_each = if waits > 0.0 { us / waits / 1000.0 } else { 0.0 },
            event_wait_ms_per_frame = us / 150.0 / 1000.0,
            level = LEVEL.load(Relaxed),
            flags = FLAGS.load(Relaxed),
            "gate0 title fence polls per frame (GetCompletedValue), and its fence events not yet due when asked: per frame, ms from ask to set; over the last 150 presents"
        );
    }
    if let Some(file) = switch_file() {
        let (level, flags) = match std::fs::read(file) {
            Ok(b) => {
                let level = match b.first() {
                    Some(&d @ b'0'..=b'4') => d - b'0',
                    _ => return,
                };
                let mut flags = 0;
                for c in b.iter().skip(1) {
                    match c {
                        b'p' => flags |= NO_PRESENT_WAIT,
                        b'c' => flags |= FREE_CLOCK,
                        b'e' => flags |= EARLY_TELL,
                        b't' => flags |= LIGHT_TRANSLATION,
                        b'd' => flags |= DUMP,
                        _ => {}
                    }
                }
                (level, flags)
            }
            // (A file being rewritten reads empty: the level stays.)
            Err(_) => return,
        };
        set_level(level, flags);
        if flags & DUMP != 0 && !DUMPED.swap(true, Relaxed) {
            let mut ranges = file.clone().into_os_string();
            ranges.push(".ranges");
            crate::shadow::gate0_dump(std::path::Path::new(&ranges));
        }
    }
}

/// `VICTORY_BENCH_BREAK`: the present the break starts at, `None` when off.
fn break_from() -> Option<u64> {
    static FROM: OnceLock<Option<u64>> = OnceLock::new();
    *FROM.get_or_init(|| {
        let value = std::env::var("VICTORY_BENCH_BREAK").ok()?;
        let from = match value.trim().strip_prefix("draws") {
            Some("") => Some(1),
            Some(rest) => rest.strip_prefix(':').and_then(|n| n.parse().ok()),
            None => None,
        };
        match from {
            Some(from) => tracing::warn!(from, "VICTORY_BENCH_BREAK: every second draw and dispatch of the translated lists left out from this present on (broken on purpose, test only; nothing is left out where lists are not translated from recordings)"),
            None => tracing::warn!(value = %value, "VICTORY_BENCH_BREAK: not understood (want draws or draws:<n>), off"),
        }
        from
    })
}

/// Whether this draw or dispatch is left out (`VICTORY_BENCH_BREAK=draws`:
/// every second one). Always false without the variable.
pub(crate) fn break_draw() -> bool {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    match break_from() {
        None => false,
        Some(from) => PRESENTS.load(Relaxed) + 1 >= from && COUNT.fetch_add(1, Relaxed) % 2 == 1,
    }
}

/// Fences are told at submission (levels 1 and 2).
pub(crate) fn early_fences() -> bool {
    init();
    matches!(LEVEL.load(Relaxed), 1 | 2)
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

/// A present does not wait for the line (level 2, or the `p` flag).
pub(crate) fn no_present_wait() -> bool {
    init();
    LEVEL.load(Relaxed) == 2 || FLAGS.load(Relaxed) & NO_PRESENT_WAIT != 0
}

/// Fences are told at submission while card work is dropped (the `e` flag).
/// An experiment: the title may then reuse memory our translation threads
/// still read (a crash of ours, not of the card, is possible).
pub(crate) fn early_with_drop() -> bool {
    drop_card() && FLAGS.load(Relaxed) & EARLY_TELL != 0
}

/// While card work is dropped, translation only works out what the title can
/// see without the card (the `t` flag; `crate::list::thin`).
pub(crate) fn light_translation() -> bool {
    drop_card() && FLAGS.load(Relaxed) & LIGHT_TRANSLATION != 0
}

/// The title's frame waits end at once (the `c` flag).
pub(crate) fn free_clock() -> bool {
    FLAGS.load(Relaxed) & FREE_CLOCK != 0
}

/// `VICTORY_BENCH_TEXTURES_NOW`: textures picked by index are all brought
/// to the card by the pass that finds them queued.
pub(crate) fn textures_now() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_BENCH_TEXTURES_NOW").is_ok_and(|v| v == "1");
        if on {
            tracing::warn!("VICTORY_BENCH_TEXTURES_NOW: textures picked by index are uploaded at once, without the frames' budgets (bench only)");
        }
        on
    })
}
