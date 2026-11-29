//! Holding the title's threads still for a moment (the title-side capture's
//! points, diagnostics only): every title thread but the caller is
//! suspended, but only where it runs title code. A thread found elsewhere
//! (our runtime, the host's libraries, a wait in the system) may hold a lock
//! the caller is about to need: it is let go and tried again a few times,
//! then left running. A thread in ntdll is taken as it is (nearly always a
//! wait). A watchdog lets every held thread go after a few seconds, in case
//! the caller waits for one of them after all.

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
    held: std::sync::Arc<Mutex<Vec<usize>>>,
    /// Threads suspended, threads left running (never found in title code),
    /// tries that found a thread outside title code.
    pub counts: [u32; 3],
    /// Threads left running by where they were last found: ntdll,
    /// kernelbase, kernel32, ucrtbase, our runtime, elsewhere.
    pub outside: [u32; 6],
}

fn resume_all(held: &Mutex<Vec<usize>>) -> usize {
    let all = std::mem::take(&mut *held.lock().unwrap_or_else(|e| e.into_inner()));
    for &h in &all {
        // SAFETY: threads we suspended and opened.
        unsafe {
            ResumeThread(h as HANDLE);
            CloseHandle(h as HANDLE);
        }
    }
    all.len()
}

impl Drop for Frozen {
    fn drop(&mut self) {
        resume_all(&self.held);
        let (lock, _) = watchdog();
        lock.lock().unwrap_or_else(|e| e.into_inner()).take();
        static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n == 0 || n.is_power_of_two() {
            tracing::info!(
                held = self.counts[0],
                left = self.counts[1],
                retries = self.counts[2],
                left_where = ?self.outside,
                "title threads held for a capture point (left running by place: ntdll, kernelbase, kernel32, ucrtbase, runtime, other)"
            );
        }
    }
}

/// How long threads stay held at most.
const MOST: std::time::Duration = std::time::Duration::from_secs(4);

/// The watchdog: the threads held now and when they were.
type Watch = (Mutex<Option<(std::sync::Arc<Mutex<Vec<usize>>>, std::time::Instant)>>, std::sync::Condvar);

fn watchdog() -> &'static Watch {
    static W: std::sync::OnceLock<Watch> = std::sync::OnceLock::new();
    W.get_or_init(|| {
        std::thread::Builder::new()
            .name("victory-freeze-watchdog".into())
            .spawn(|| {
                let (lock, cv) = watchdog();
                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    let wait = match g.as_ref() {
                        Some((held, since)) => {
                            let left = MOST.saturating_sub(since.elapsed());
                            if left.is_zero() {
                                let n = resume_all(held);
                                *g = None;
                                tracing::warn!(threads = n, "title threads held too long: let go (the capture's caller waited for one)");
                                continue;
                            }
                            left
                        }
                        None => std::time::Duration::from_secs(3600),
                    };
                    g = cv.wait_timeout(g, wait).unwrap_or_else(|e| e.into_inner()).0;
                }
            })
            .expect("watchdog thread");
        (Mutex::new(None), std::sync::Condvar::new())
    })
}

/// Ranges of host modules whose code a held thread may be in: ntdll (taken
/// as safe), and the others (only named in the log). Found once, before
/// anything is held (the loader's lock is taken here).
fn modules() -> &'static Vec<(&'static str, usize, usize)> {
    static M: std::sync::OnceLock<Vec<(&'static str, usize, usize)>> = std::sync::OnceLock::new();
    M.get_or_init(|| {
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;
        let mut out = Vec::new();
        for (name, c) in [
            ("ntdll", c"ntdll.dll"),
            ("kernelbase", c"kernelbase.dll"),
            ("kernel32", c"kernel32.dll"),
            ("ucrtbase", c"ucrtbase.dll"),
            ("victory", c"victory.exe"),
        ] {
            // SAFETY: a lookup of a loaded module.
            let base = unsafe { GetModuleHandleA(c.as_ptr().cast()) } as usize;
            if base == 0 {
                continue;
            }
            // SAFETY: a mapped PE image: its headers are readable.
            let size = unsafe {
                let e_lfanew = *((base + 0x3c) as *const u32) as usize;
                *((base + e_lfanew + 0x50) as *const u32) as usize
            };
            out.push((name, base, size));
        }
        out
    })
}

fn module_of(rip: usize) -> &'static str {
    modules().iter().find(|m| rip >= m.1 && rip < m.1 + m.2).map_or("other", |m| m.0)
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
    let _ = modules();
    let (watch, cv) = watchdog();
    let mut frozen = Frozen { held: std::sync::Arc::new(Mutex::new(Vec::new())), counts: [0; 3], outside: [0; 6] };
    // Nothing below allocates while threads are held (one may hold the
    // heap's lock): room is made first.
    let mut held = Vec::with_capacity(512);
    let mut outside = [0u32; 6];
    let mut pending: Vec<u32> = crate::stacks::other_threads();
    let mut again: Vec<u32> = Vec::with_capacity(pending.len());
    // Classified before anything is held (the cache allocates).
    pending.retain(|&id| {
        // SAFETY: a thread of this process.
        let h = unsafe { OpenThread(THREAD_QUERY_INFORMATION, 0, id) };
        if h.is_null() {
            return false;
        }
        let t = is_title(id, h, &images);
        // SAFETY: we opened it.
        unsafe { CloseHandle(h) };
        t
    });
    for round in 0..ROUNDS {
        again.clear();
        for &id in &pending {
            // SAFETY: a thread of this process.
            let h = unsafe { OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, 0, id) };
            if h.is_null() {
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
            let module = module_of(rip);
            if images.iter().any(|&(b, n)| rip >= b && rip < b + n) || (rip != 0 && module == "ntdll") {
                held.push(h as usize);
                frozen.counts[0] += 1;
            } else {
                if round + 1 == ROUNDS {
                    let k = modules().iter().position(|m| m.0 == module).unwrap_or(5);
                    outside[k.min(5)] += 1;
                }
                // SAFETY: suspended and opened above.
                unsafe {
                    ResumeThread(h);
                    CloseHandle(h);
                }
                frozen.counts[2] += 1;
                again.push(id);
            }
        }
        std::mem::swap(&mut pending, &mut again);
        if pending.is_empty() {
            break;
        }
        if round + 1 < ROUNDS {
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
    }
    frozen.counts[1] = pending.len() as u32;
    *frozen.held.lock().unwrap_or_else(|e| e.into_inner()) = held;
    *watch.lock().unwrap_or_else(|e| e.into_inner()) = Some((frozen.held.clone(), std::time::Instant::now()));
    cv.notify_all();
    frozen.outside = outside;
    frozen
}
