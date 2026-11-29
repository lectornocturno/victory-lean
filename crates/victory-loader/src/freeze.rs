//! Holding the title's threads still for a moment (the title-side capture's
//! points, diagnostics only): every title thread but the caller is
//! suspended, but only where it runs title code. A thread found elsewhere
//! (our runtime, the host's libraries, a wait in the system) may hold a lock
//! the caller is about to need: it is let go and tried again a few times,
//! then left running.

use std::collections::HashMap;
use std::sync::Mutex;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, CONTEXT_CONTROL_AMD64, GetThreadContext};
use windows_sys::Win32::System::Threading::{
    GetThreadDescription, OpenThread, ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION,
    THREAD_SUSPEND_RESUME,
};

/// `GetThreadContext` wants a 16-byte aligned context.
#[repr(C, align(16))]
struct Aligned(CONTEXT);

/// Threads held; resumed when dropped.
pub struct Frozen {
    held: Vec<usize>,
    /// Threads suspended, threads left running (never found in title code),
    /// tries that found a thread outside title code.
    pub counts: [u32; 3],
}

impl Drop for Frozen {
    fn drop(&mut self) {
        for &h in &self.held {
            // SAFETY: threads we suspended and opened.
            unsafe {
                ResumeThread(h as HANDLE);
                CloseHandle(h as HANDLE);
            }
        }
    }
}

/// Whether each thread (by id) is the title's: it starts in a title image,
/// or it is the thread the title's entry point runs on.
static TITLE: Mutex<Option<HashMap<u32, bool>>> = Mutex::new(None);

fn is_title(id: u32, thread: HANDLE, images: &[(usize, usize)]) -> bool {
    let mut cache = TITLE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = cache.get_or_insert_with(HashMap::new);
    if let Some(&t) = cache.get(&id) {
        return t;
    }
    let start = crate::stacks::start_of(thread);
    let mut title = images.iter().any(|&(b, n)| start >= b && start < b + n);
    if !title {
        let mut name: windows_sys::core::PWSTR = std::ptr::null_mut();
        // SAFETY: the system allocates the name; freed below.
        if unsafe { GetThreadDescription(thread, &mut name) } >= 0 && !name.is_null() {
            // SAFETY: a NUL-terminated name.
            let len = (0..256).take_while(|&k| unsafe { *name.add(k) } != 0).count();
            // SAFETY: as above.
            let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(name, len) });
            title = s == "title-main";
            // SAFETY: allocated by GetThreadDescription.
            unsafe { windows_sys::Win32::Foundation::LocalFree(name.cast()) };
        }
    }
    cache.insert(id, title);
    title
}

/// Suspends every title thread but the caller where it runs title code
/// (see the module's comment). Resumed when the result is dropped.
pub fn freeze_title() -> Frozen {
    const ROUNDS: u32 = 20;
    let images = crate::threads::image_ranges();
    let mut frozen = Frozen { held: Vec::new(), counts: [0; 3] };
    let mut pending: Vec<u32> = crate::stacks::other_threads();
    for round in 0..ROUNDS {
        let mut again = Vec::new();
        for id in pending {
            // SAFETY: a thread of this process.
            let h = unsafe { OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, 0, id) };
            if h.is_null() {
                continue;
            }
            if !is_title(id, h, &images) {
                // SAFETY: we opened it.
                unsafe { CloseHandle(h) };
                continue;
            }
            // SAFETY: a thread of this process that is not this one.
            if unsafe { SuspendThread(h) } == u32::MAX {
                // SAFETY: we opened it.
                unsafe { CloseHandle(h) };
                continue;
            }
            // SAFETY: zeroed is a valid CONTEXT.
            let mut c = Aligned(unsafe { std::mem::zeroed() });
            c.0.ContextFlags = CONTEXT_CONTROL_AMD64;
            // SAFETY: a suspended thread; its context is written into ours.
            let rip = if unsafe { GetThreadContext(h, &mut c.0) } != 0 { c.0.Rip as usize } else { 0 };
            if images.iter().any(|&(b, n)| rip >= b && rip < b + n) {
                frozen.held.push(h as usize);
                frozen.counts[0] += 1;
            } else {
                // SAFETY: suspended and opened above.
                unsafe {
                    ResumeThread(h);
                    CloseHandle(h);
                }
                frozen.counts[2] += 1;
                again.push(id);
            }
        }
        pending = again;
        if pending.is_empty() {
            break;
        }
        if round + 1 < ROUNDS {
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
    }
    frozen.counts[1] = pending.len() as u32;
    frozen
}
