//! The submit thread's processor time per frame ([`line`]), and the start of
//! the cheap clock (`crate::clock`) that timers on the submit path read.

use std::sync::atomic::Ordering::Relaxed;

/// The submit thread, at each submission it begins: noted for [`line`]; the
/// cheap clock's start is taken if not taken yet.
pub(crate) fn tick() {
    #[cfg(windows)]
    note_submit_thread();
    crate::clock::start();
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
/// run (one call every few seconds).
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
        tracing::info!(
            "submit thread on the processor per frame, read every reading: {:.1} ms (user {:.1}, kernel {:.1}) over {frames} frames in {seconds:.1} s",
            user + kernel,
            user,
            kernel
        );
    }
    #[cfg(not(windows))]
    let _ = (frames, seconds);
}
