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

    /// `GetWriteWatch` with reset over one range; false if it fails.
    fn watch_one(&mut self, at: usize, len: usize, out: &mut Vec<usize>) -> bool {
        const WRITE_WATCH_FLAG_RESET: u32 = 1;
        let mut count = len.div_ceil(4096);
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

    /// `write_watch` piece by committed piece.
    fn watch_pieces(&mut self, at: usize, len: usize, out: &mut Vec<usize>) -> bool {
        // The range may run past its allocation's end (a region holds whole
        // 64 KiB tiles; an allocation need not be a multiple of them), or
        // over pages not committed: one call for the whole range then fails.
        // Each committed piece is asked alone; the rest is not memory the
        // title can write. (Before this, such a range was taken whole at
        // every harvest.)
        let end = at.saturating_add(len);
        let mut p = at;
        let mut any = false;
        while p < end {
            // SAFETY: plain data filled in by the query.
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: a valid out pointer of the right size.
            let n = unsafe { crate::native::VirtualQuery(p as *const _, &mut info, size_of_val(&info)) };
            if n == 0 || info.RegionSize == 0 {
                break;
            }
            let next = (info.BaseAddress as usize).saturating_add(info.RegionSize).min(end);
            if next <= p {
                break;
            }
            if info.State == MEM_COMMIT && self.watch_one(p, next - p, out) {
                any = true;
            }
            p = next;
        }
        any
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

    fn noaccess(&mut self, at: usize, len: usize) -> bool {
        let mut old = 0;
        // SAFETY: title memory; only its protection changes.
        unsafe { crate::native::VirtualProtect(at as *const _, len, windows_sys::Win32::System::Memory::PAGE_NOACCESS, &mut old) != 0 }
    }
}

impl Protect for Win {
    fn protect(&mut self, at: usize, len: usize, readonly: bool) -> bool {
        WinProtect.protect(at, len, readonly)
    }

    fn noaccess(&mut self, at: usize, len: usize) -> bool {
        WinProtect.noaccess(at, len)
    }
}

impl Win {
    /// Committed read-write private memory `[at, at + len)`, all of it, given protection `to`, then its write
    /// watch asked **without reset**: a store made before the protection and not harvested yet opens it again
    /// (`Dirty`). A sealed private tile (no-access) and a quiet chunk (read-only, `harvest::quiet`).
    fn protect_private(&mut self, at: usize, len: usize, to: u32) -> super::harvest::PrivateSeal {
        use super::harvest::PrivateSeal;
        use windows_sys::Win32::System::Memory::{MEM_PRIVATE, VirtualProtect, VirtualQuery};
        if crate::native::query(at).is_some() {
            return PrivateSeal::Failed;
        }
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
        let whole = (info.BaseAddress as usize).saturating_add(info.RegionSize) >= at.saturating_add(len);
        if n == 0 || info.State != MEM_COMMIT || info.Type != MEM_PRIVATE || info.Protect != PAGE_READWRITE || !whole {
            return PrivateSeal::Failed;
        }
        let mut old = 0;
        // SAFETY: committed title memory; only its protection changes.
        if unsafe { VirtualProtect(at as *const _, len, to, &mut old) } == 0 {
            return PrivateSeal::Failed;
        }
        // Write watching without reset: a store made before the protection
        // and not harvested yet shows here.
        let mut count = len.div_ceil(4096);
        if self.found.len() < count {
            self.found.resize(count, 0);
        }
        let mut granularity = 0;
        // SAFETY: the answer buffer holds `count` entries.
        let failed = unsafe { GetWriteWatch(0, at as *const _, len, self.found.as_mut_ptr().cast(), &mut count, &mut granularity) } != 0;
        if failed || count != 0 {
            // SAFETY: as above.
            unsafe { VirtualProtect(at as *const _, len, PAGE_READWRITE, &mut old) };
            return if failed { PrivateSeal::Failed } else { PrivateSeal::Dirty };
        }
        PrivateSeal::Sealed
    }
}

impl Os for Win {
    fn seal_private(&mut self, at: usize, len: usize) -> super::harvest::PrivateSeal {
        self.protect_private(at, len, windows_sys::Win32::System::Memory::PAGE_NOACCESS)
    }

    fn quiet_private(&mut self, at: usize, len: usize) -> super::harvest::PrivateSeal {
        self.protect_private(at, len, PAGE_READONLY)
    }

    fn unseal_private(&mut self, at: usize, len: usize) -> bool {
        let mut old = 0;
        // SAFETY: a sealed private tile or a quiet chunk (committed title memory).
        unsafe { windows_sys::Win32::System::Memory::VirtualProtect(at as *const _, len, PAGE_READWRITE, &mut old) != 0 }
    }

    fn written(&mut self, at: usize, len: usize) -> Option<bool> {
        // One answer is enough: whether any page was written (no reset).
        let mut one = [0usize; 1];
        let mut count = 1usize;
        let mut granularity = 0;
        // SAFETY: the answer buffer holds `count` entries.
        let failed = unsafe { GetWriteWatch(0, at as *const _, len, one.as_mut_ptr().cast(), &mut count, &mut granularity) } != 0;
        (!failed).then_some(count != 0)
    }

    fn write_watch(&mut self, at: usize, len: usize, out: &mut Vec<usize>) -> bool {
        if self.watch_one(at, len, out) {
            return true;
        }
        let started = std::time::Instant::now();
        crate::budget::add(crate::budget::Counter::WatchPieced, 1);
        let any = self.watch_pieces(at, len, out);
        crate::budget::add_since(crate::budget::Counter::WatchPiecedNs, started);
        any
    }

    /// The first 20 ranges whose write watching fails, with what the system
    /// says of their first page (diagnostics: such a range goes up whole at
    /// every harvest).
    fn unwatched(&mut self, at: usize, len: usize) {
        use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
        static TOLD: AtomicU32 = AtomicU32::new(0);
        if TOLD.fetch_add(1, Relaxed) >= 20 {
            return;
        }
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { crate::native::VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
        tracing::warn!(
            target: "memory",
            at = format_args!("{at:#x}"),
            len,
            queried = n != 0,
            base = format_args!("{:#x}", info.AllocationBase as usize),
            region = info.RegionSize,
            state = info.State,
            protect = info.Protect,
            alloc_protect = info.AllocationProtect,
            kind = info.Type,
            "memory: write watching failed for a bound range: it goes up whole at every harvest"
        );
    }

    fn read(&mut self, at: usize, dst: &mut [u8], checked: bool) -> bool {
        // Always a copy that fails instead of faulting: the title frees and
        // decommits after its notification, while a harvest may be reading.
        let _ = checked;
        super::safe::read(at, dst)
    }

    fn shared_read(&self) -> Option<&dyn super::harvest::SharedRead> {
        Some(&SharedWin)
    }
}

/// [`Win::read`] for several threads (step 4's lanes, 2.8g): `safe::read`
/// keeps no state.
struct SharedWin;

impl super::harvest::SharedRead for SharedWin {
    fn read(&self, at: usize, dst: &mut [u8], _checked: bool) -> bool {
        super::safe::read(at, dst)
    }
}

/// Whether `at` is committed read-write memory now.
fn writable(at: usize) -> bool {
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { crate::native::VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    n != 0 && info.State == MEM_COMMIT && info.Protect == PAGE_READWRITE
}

/// Whether `at` can be read (or written, `write`) now.
fn accessible(at: usize, write: bool) -> bool {
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE};
    let info = crate::native::query(at).or_else(|| {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { windows_sys::Win32::System::Memory::VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
        (n != 0).then_some(info)
    });
    let Some(info) = info else { return false };
    if info.State != MEM_COMMIT {
        return false;
    }
    match info.Protect {
        PAGE_READWRITE | PAGE_EXECUTE_READWRITE => true,
        PAGE_READONLY | PAGE_EXECUTE_READ => !write,
        _ => false,
    }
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

/// A fault of the landing thread under the card lock, timed until it drops.
struct LandFault(std::time::Instant);

impl LandFault {
    fn start() -> Option<LandFault> {
        if !super::held::is_landing() {
            return None;
        }
        let s = super::spine_if_made()?;
        s.card_held_by_this_thread().then(|| LandFault(std::time::Instant::now()))
    }
}

impl Drop for LandFault {
    fn drop(&mut self) {
        crate::budget::add_since(crate::budget::Counter::LandFaultNs, self.0);
    }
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
        let ours = super::safe::failing_exit(r.ExceptionAddress as usize);
        // (2.8h) A fault of the landing thread while it holds the card lock
        // (a store into guarded title memory) is timed: `land_fault_ms`.
        let _landing = LandFault::start();
        // Diagnostics (2.8b): an access violation that is not ours goes on
        // to whoever handles it; the first two a process show the last
        // stores of landings (`trace`), marked where one holds the fault's
        // address or a register's value.
        let pass = || {
            static SHOWN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION as NTSTATUS && SHOWN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 2 {
                // SAFETY: the context the system passes.
                let c = unsafe { &*(*info).ContextRecord };
                let fault = if r.NumberParameters >= 2 { r.ExceptionInformation[1] as u64 } else { 0 };
                let near = [
                    fault, c.Rip, c.Rax, c.Rcx, c.Rdx, c.Rbx, c.Rsp, c.Rbp, c.Rsi, c.Rdi, c.R8, c.R9, c.R10, c.R11, c.R12, c.R13, c.R14, c.R15,
                ];
                tracing::error!(target: "memory", "memory: access violation at {:#x} touching {fault:#x} (not ours; passed on)\n{}", r.ExceptionAddress as usize, super::trace::dump(&near));
            }
            EXCEPTION_CONTINUE_SEARCH
        };
        let fail = |exit: usize| {
            // SAFETY: the context the system passes, to go on from.
            unsafe { (*(*info).ContextRecord).Rip = exit as u64 };
            EXCEPTION_CONTINUE_EXECUTION
        };
        // A sealed card tile (2.8d): any access by a title thread fetches it
        // and goes on; an access of ours is refused (counted: a bug if not 0).
        if r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION as NTSTATUS
            && r.NumberParameters >= 2
            && super::labels_on()
            && let Some(spine) = super::spine_if_made()
        {
            let at = r.ExceptionInformation[1];
            // (The decision is the spine's, platform-free: `Spine::on_fault`.)
            use super::harvest::OnFault;
            match spine.on_fault(
                at as u64,
                ours.is_some(),
                |tile| super::fetch(tile, super::FetchWhy::Fault),
                || accessible(at, r.ExceptionInformation[0] == 1),
            ) {
                OnFault::NotSealed => {}
                OnFault::Fetched | OnFault::Again => return EXCEPTION_CONTINUE_EXECUTION,
                OnFault::Pass => return pass(),
                OnFault::RefusedOurs => return fail(ours.expect("refused: ours")),
            }
        }
        if r.ExceptionCode != EXCEPTION_ACCESS_VIOLATION as NTSTATUS
            || r.NumberParameters < 2
            || r.ExceptionInformation[0] != 1
        {
            // A read of ours that met memory not there: the copy fails.
            return match ours {
                Some(exit) => fail(exit),
                None => pass(),
            };
        }
        let at = r.ExceptionInformation[1];
        let Some(spine) = super::spine_if_made() else {
            return EXCEPTION_CONTINUE_SEARCH;
        };
        // A quiet chunk (`harvest::quiet`): woken (read-write, back in step 1) and the write goes again; or woken
        // by another thread since this one faulted (writable now, in private watched memory): go again.
        if super::harvest::quiet::on() {
            if spine.quiet_wake(at as u64, 1, &mut WinProtect) != 0 {
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            if spine.watched_private(at as u64) && writable(at) {
                return EXCEPTION_CONTINUE_EXECUTION;
            }
        }
        let mut p = spine.physical_at(super::held::At::Fault);
        if p.write_fault(at, &mut WinProtect) {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        // Opened by another thread since this one faulted: go again.
        if p.page_at(at / super::TILE as usize * super::TILE as usize).is_some() && writable(at) {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        drop(p);
        match ours {
            Some(exit) => fail(exit),
            None => pass(),
        }
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: the handler only touches the spine's page state and protections.
    ONCE.call_once(|| unsafe {
        AddVectoredExceptionHandler(1, Some(on_write));
    });
}
