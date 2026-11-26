//! The submit thread's cheap cuts (`VICTORY_SUBMIT_TRIM=1`, or `alt`; off
//! by default).
//!
//! On this line it is one cut: the cheap clock for timers (`crate::clock`):
//! timers on the submit path read the processor's cycle counter instead of
//! the performance counter, a system call under Wine. (On our own line the
//! switch also turns on five member switches of the upstream fork; this base
//! has its own versions or lacks what they need, so there are none here: an
//! `alt` switch named in `MEMBERS` would follow this one's phase.)
//!
//! `alt`: ON in every second period of its own length (`crate::alt`,
//! `VICTORY_ALT_PERIODS=SUBMIT_TRIM=<s>`, 20 s by default), so that it
//! crosses other `alt` switches in every combination. The phase is taken
//! at each submission the submit thread begins ([`tick`]). Each change is
//! said in the log ("VICTORY_SUBMIT_TRIM=alt): ON" / "off"). The clock
//! leaves no state behind that the other phase reads wrongly: each instant
//! remembers which counter it read.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed};

/// The members' switch names (see the module's text).
const MEMBERS: [&str; 0] = [];

/// `VICTORY_SUBMIT_TRIM`: 0 off, 1 on, 2 in turn.
pub(crate) fn mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = match std::env::var("VICTORY_SUBMIT_TRIM").as_deref().map(str::trim) {
            Ok("1") => 1,
            Ok("alt") => 2,
            _ => 0,
        };
        if mode != 0 {
            crate::clock::start();
            let own: Vec<&str> = MEMBERS.iter().copied().filter(|m| std::env::var_os(m).is_some()).collect();
            tracing::info!(
                mode = if mode == 1 { "1" } else { "alt" },
                period_s = crate::alt::period("VICTORY_SUBMIT_TRIM"),
                ?own,
                "the submit thread's cheap cuts (VICTORY_SUBMIT_TRIM): cheap clock for the submit path's timers"
            );
        }
        mode
    })
}

/// Whether the cuts are on now (ON phase with `alt`).
#[inline]
pub(crate) fn on() -> bool {
    match mode() {
        0 => false,
        1 => true,
        _ if TICKED.load(Relaxed) => PHASE.load(Relaxed),
        _ => phase_now(),
    }
}

/// Whether the phase was taken by [`tick`] at least once (else [`on`] asks
/// the clock itself).
static TICKED: AtomicBool = AtomicBool::new(false);
/// The phase [`tick`] took last.
static PHASE: AtomicBool = AtomicBool::new(false);

/// The submit thread, at each submission it begins: takes the phase for the work that
/// follows (with `alt`).
pub(crate) fn tick() {
    #[cfg(windows)]
    note_submit_thread();
    if mode() != 2 {
        return;
    }
    let on = phase_now();
    PHASE.store(on, Relaxed);
    TICKED.store(true, Relaxed);
}

/// The phase by the clock, said in the log when it changes.
fn phase_now() -> bool {
    let on = crate::alt::on("VICTORY_SUBMIT_TRIM");
    static LAST: AtomicU8 = AtomicU8::new(2);
    if LAST.swap(u8::from(on), Relaxed) != u8::from(on) {
        tracing::info!(
            "the submit thread's cheap cuts from now (VICTORY_SUBMIT_TRIM=alt): {}",
            if on { "ON" } else { "off, as usual" }
        );
    }
    on
}

/// Whether `alt` switch `name` follows this one's phase: a member whose own
/// variable is not set, with this switch set.
pub(crate) fn follows(name: &str) -> bool {
    if mode() == 0 {
        return false;
    }
    static OWN: OnceLock<[bool; MEMBERS.len()]> = OnceLock::new();
    let own = OWN.get_or_init(|| MEMBERS.map(|m| std::env::var_os(m).is_some()));
    MEMBERS.iter().zip(own).any(|(m, &own)| !own && *m == name)
}

/// The submit thread (a handle that may ask its times), once [`tick`] has
/// run on it; 0 before.
#[cfg(windows)]
static SUBMIT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(windows)]
fn note_submit_thread() {
    use windows_sys::Win32::System::Threading::{GetCurrentThreadId, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
    if SUBMIT.load(Relaxed) != 0 {
        return;
    }
    // SAFETY: opens our own thread for queries; the handle is kept for the run.
    let h = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, GetCurrentThreadId()) };
    if !h.is_null() {
        SUBMIT.store(h as usize, Relaxed);
    }
}

/// With the frame log's reading (`frames` in `seconds`): the submit thread's
/// processor time per frame, read from outside it at fixed times, so that
/// work is counted in the reading it happened in. (The usual frame's
/// "submit thread: at work" is counted when a wake ends and only over
/// frames that are not long: while the thread is busy all the time its
/// wakes are long and land in a few readings, which makes that figure
/// swing from 10 to 100 ms and read low in the busier phase.) Said in every
/// run (one call every few seconds), with the phase of this switch.
pub(crate) fn line(frames: usize, seconds: f64) {
    #[cfg(windows)]
    {
        use std::sync::Mutex;
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::GetThreadTimes;
        let h = SUBMIT.load(Relaxed);
        if h == 0 || frames == 0 {
            return;
        }
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
        // SAFETY: a thread handle of ours and four valid out pointers.
        if unsafe { GetThreadTimes(h as _, &mut c, &mut e, &mut k, &mut u) } == 0 {
            return;
        }
        let us = |t: FILETIME| ((u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)) / 10;
        let now = (us(u), us(k));
        static LAST: Mutex<Option<(u64, u64)>> = Mutex::new(None);
        let Some((u0, k0)) = LAST.lock().unwrap_or_else(|e| e.into_inner()).replace(now) else {
            return;
        };
        let n = frames as f64;
        let (user, kernel) = (now.0.saturating_sub(u0) as f64 / 1e3 / n, now.1.saturating_sub(k0) as f64 / 1e3 / n);
        let phase = match mode() {
            0 => "unset",
            1 => "1",
            _ if on() => "alt, ON",
            _ => "alt, off",
        };
        tracing::info!(
            "submit thread on the processor per frame, read every reading (VICTORY_SUBMIT_TRIM={phase}): {:.1} ms (user {:.1}, kernel {:.1}) over {frames} frames in {seconds:.1} s",
            user + kernel,
            user,
            kernel
        );
    }
    #[cfg(not(windows))]
    let _ = (frames, seconds);
}
