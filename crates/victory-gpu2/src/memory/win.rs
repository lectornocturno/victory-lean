//! The platform under the harvest: the kernel's write watching, protection
//! of view memory (native views through the helper, `crate::native`), reads
//! of title memory, and the handler that takes writes to guarded pages.
//!
//! The handler runs on the faulting title thread and takes the physical
//! pages' lock (`Spine::physical`). Whoever holds that lock touches no title
//! memory (protection calls and its own tables only), so the handler cannot
//! wait for itself.

use windows_sys::Win32::System::Memory::{
    GetWriteWatch, MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_READONLY, PAGE_READWRITE,
};

use super::harvest::Os;
use super::physical::Protect;

/// Protection and reads as the title's memory has them.
pub(crate) struct Win {
    found: Vec<usize>,
}

impl Win {
    pub fn new() -> Win {
        Win { found: Vec::new() }
    }
}

/// Protection for the guards, through the native helper in pool memory.
pub(crate) struct WinProtect;

impl Protect for WinProtect {
    fn protect(&mut self, at: usize, len: usize, readonly: bool) -> bool {
        let mut old = 0;
        let prot = if readonly { PAGE_READONLY } else { PAGE_READWRITE };
        // SAFETY: title view memory; only its protection changes.
        unsafe { crate::native::VirtualProtect(at as *const _, len, prot, &mut old) != 0 }
    }
}

impl Protect for Win {
    fn protect(&mut self, at: usize, len: usize, readonly: bool) -> bool {
        WinProtect.protect(at, len, readonly)
    }
}

impl Os for Win {
    fn write_watch(&mut self, at: usize, len: usize, out: &mut Vec<usize>) -> bool {
        const WRITE_WATCH_FLAG_RESET: u32 = 1;
        let mut count = len / 4096;
        if self.found.len() < count {
            self.found.resize(count, 0);
        }
        let mut granularity = 0;
        // SAFETY: the answer buffer holds `count` entries.
        let failed = unsafe {
            GetWriteWatch(WRITE_WATCH_FLAG_RESET, at as *const _, len, self.found.as_mut_ptr().cast(), &mut count, &mut granularity)
        } != 0;
        if failed {
            return false;
        }
        out.extend_from_slice(&self.found[..count]);
        true
    }

    fn read(&mut self, at: usize, dst: &mut [u8], checked: bool) -> bool {
        if !checked {
            // SAFETY: pages the kernel or a guard says were written: committed,
            // and nothing frees or unmaps them while the harvest holds the
            // freeing and mapping locks.
            unsafe { std::ptr::copy_nonoverlapping(at as *const u8, dst.as_mut_ptr(), dst.len()) };
            return true;
        }
        let mut all = true;
        let end = at + dst.len();
        let mut p = at;
        while p < end {
            let (ok, to) = readable(p);
            let to = to.min(end).max(p + 1);
            let piece = &mut dst[p - at..to - at];
            if ok {
                // SAFETY: committed readable memory, held as above.
                unsafe { std::ptr::copy_nonoverlapping(p as *const u8, piece.as_mut_ptr(), piece.len()) };
            } else {
                piece.fill(0);
                all = false;
            }
            p = to;
        }
        all
    }
}

/// Whether `at` is committed readable memory, and where that answer ends.
fn readable(at: usize) -> (bool, usize) {
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { crate::native::VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    if n == 0 {
        return (false, (at | 0xfff) + 1);
    }
    let end = (info.BaseAddress as usize).saturating_add(info.RegionSize);
    (info.State == MEM_COMMIT && matches!(info.Protect, PAGE_READONLY | PAGE_READWRITE), end)
}

/// Whether `at` is committed read-write memory now.
fn writable(at: usize) -> bool {
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { crate::native::VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    n != 0 && info.State == MEM_COMMIT && info.Protect == PAGE_READWRITE
}

/// The extent of the reservation (pool) holding `at`: (start, end).
pub(crate) fn pool_extent(at: usize) -> Option<(usize, usize)> {
    if let Some(r) = crate::native::reservation_of(at) {
        return Some(r);
    }
    let ask = |a: usize| {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { crate::native::VirtualQuery(a as *const _, &mut info, size_of_val(&info)) };
        (n != 0).then_some(info)
    };
    let first = ask(at)?;
    let base = first.AllocationBase as usize;
    if base == 0 {
        return None;
    }
    let mut end = (first.BaseAddress as usize).saturating_add(first.RegionSize);
    while let Some(i) = ask(end).filter(|i| i.AllocationBase as usize == base) {
        let next = (i.BaseAddress as usize).saturating_add(i.RegionSize);
        if next <= end {
            break;
        }
        end = next;
    }
    Some((base, end))
}

/// Installs the handler that takes writes to guarded pages (once, first).
pub(crate) fn install() {
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, NTSTATUS};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
    };
    unsafe extern "system" fn on_write(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the system passes the exception being dispatched.
        let r = unsafe { &*(*info).ExceptionRecord };
        if r.ExceptionCode != EXCEPTION_ACCESS_VIOLATION as NTSTATUS
            || r.NumberParameters < 2
            || r.ExceptionInformation[0] != 1
        {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let at = r.ExceptionInformation[1];
        let Some(spine) = super::spine_if_made() else {
            return EXCEPTION_CONTINUE_SEARCH;
        };
        let mut p = spine.physical();
        if p.write_fault(at, &mut WinProtect) {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        // Opened by another thread since this one faulted: go again.
        if p.page_at(at / super::TILE as usize * super::TILE as usize).is_some() && writable(at) {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        EXCEPTION_CONTINUE_SEARCH
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: the handler only touches the spine's page state and protections.
    ONCE.call_once(|| unsafe {
        AddVectoredExceptionHandler(1, Some(on_write));
    });
}
