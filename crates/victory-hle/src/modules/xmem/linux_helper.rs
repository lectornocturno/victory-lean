//! Linux only: the native helper (`linux/helper/`, a Wine unix library paired
//! with the builtin PE `victory_linux.dll`) for the native remaps
//! (`VICTORY_NATIVE_REMAP=1`): loading it, the pool sections' unix fds, and
//! the self-test of guard faults on native pages.
//!
//! The helper must be found as a Wine builtin: `WINEDLLPATH` must name the
//! folder holding `victory_linux.dll` and `victory_linux.so`; Wine passes it
//! to the process as `WINEDLLDIR<n>`, from which the DLL is loaded by its full
//! path (Proton's loader does not find an unknown builtin by bare name).

use std::ffi::c_void;

use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Memory::{
    MEM_RELEASE, MEM_RESERVE, MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc2,
    VirtualFree,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use super::PAGE;

const HELLO: u32 = 0;
const HANDLE_FD: u32 = 1;
const MAP: u32 = 2;
const RESERVE: u32 = 3;
const CLOSE: u32 = 9;
const PROTECT: u32 = 10;

#[repr(C)]
#[derive(Default)]
struct Hello {
    version: u64,
    pid: u64,
    unpriv_uffd: i64,
    err: i64,
}
#[repr(C)]
struct HandleFd {
    handle: u64,
    fd: i64,
    fs_magic: u64,
    size: u64,
    path: [u8; 192],
    err: i64,
}
#[repr(C)]
#[derive(Default)]
struct Map {
    addr: u64,
    len: u64,
    offset: u64,
    fd: i64,
    prot: i64,
    err: i64,
}

type Call = unsafe extern "system" fn(u32, *mut c_void) -> i32;
type Open = unsafe extern "system" fn() -> i32;

struct Helper {
    call: Call,
}

impl Helper {
    fn call<T>(&self, code: u32, args: &mut T) -> i32 {
        // SAFETY: `args` is the struct the unix side expects for `code`.
        unsafe { (self.call)(code, (args as *mut T).cast()) }
    }

    /// Loads `victory_linux.dll` from the first `WINEDLLDIR<n>` holding it.
    fn load() -> Result<Helper, String> {
        let mut tried = 0;
        for n in 0..16 {
            let Some(dir) = std::env::var_os(format!("WINEDLLDIR{n}")) else { break };
            let dir = dir.to_string_lossy().to_string();
            let dir = dir.strip_prefix(r"\??\").unwrap_or(&dir).to_string();
            let path: Vec<u16> = format!(r"{dir}\victory_linux.dll").encode_utf16().chain([0]).collect();
            tried += 1;
            // SAFETY: a NUL-terminated path.
            let module = unsafe { LoadLibraryW(path.as_ptr()) };
            if module.is_null() {
                continue;
            }
            // SAFETY: exports of our own DLL with these signatures.
            let (open, call) = unsafe {
                (
                    GetProcAddress(module, c"vl_open".as_ptr().cast()),
                    GetProcAddress(module, c"vl_call".as_ptr().cast()),
                )
            };
            let (Some(open), Some(call)) = (open, call) else {
                return Err("victory_linux.dll without its exports".into());
            };
            // SAFETY: as above.
            let (open, call): (Open, Call) = unsafe { (std::mem::transmute(open), std::mem::transmute(call)) };
            // SAFETY: no arguments.
            let status = unsafe { open() };
            if status != 0 {
                return Err(format!(
                    "victory_linux.dll loaded but its unix library did not (status {status:#x}; is its folder in WINEDLLPATH and victory_linux.so next to it?)"
                ));
            }
            return Ok(Helper { call });
        }
        Err(format!("victory_linux.dll not found in {tried} WINEDLLDIR folders (set WINEDLLPATH to the helper folder)"))
    }
}

/// The helper, loaded once for the run (native remapping); `None` if it
/// cannot be loaded or is older than the calls we need.
fn shared() -> Option<&'static Helper> {
    static HELPER: std::sync::OnceLock<Option<Helper>> = std::sync::OnceLock::new();
    HELPER
        .get_or_init(|| {
            let helper = match Helper::load() {
                Ok(h) => h,
                Err(e) => {
                    tracing::warn!("native remap: no helper: {e}");
                    return None;
                }
            };
            let mut hello = Hello::default();
            helper.call(HELLO, &mut hello);
            if hello.version < 2 {
                tracing::warn!(version = hello.version, "native remap: helper too old (needs version 2)");
                return None;
            }
            Some(helper)
        })
        .as_ref()
}

fn op_map(addr: usize, len: usize, fd: i64, offset: u64) -> i64 {
    let Some(h) = shared() else { return libc_einval() };
    let mut m = Map { addr: addr as u64, len: len as u64, offset, fd, ..Default::default() };
    let s = h.call(MAP, &mut m);
    if s != 0 { s as i64 } else { m.err }
}

fn op_reserve(addr: usize, len: usize) -> i64 {
    let Some(h) = shared() else { return libc_einval() };
    let mut m = Map { addr: addr as u64, len: len as u64, ..Default::default() };
    let s = h.call(RESERVE, &mut m);
    if s != 0 { s as i64 } else { m.err }
}

fn op_protect(addr: usize, len: usize, prot: i64) -> i64 {
    let Some(h) = shared() else { return libc_einval() };
    let mut m = Map { addr: addr as u64, len: len as u64, prot, ..Default::default() };
    let s = h.call(PROTECT, &mut m);
    if s != 0 { s as i64 } else { m.err }
}

fn libc_einval() -> i64 {
    22
}

/// The helper's calls for `victory_gpu::native`, if the helper loads.
pub(super) fn native_ops() -> Option<victory_gpu::native::Ops> {
    shared()?;
    Some(victory_gpu::native::Ops { map: op_map, reserve: op_reserve, protect: op_protect, section_fd, close })
}

/// A unix fd of the section behind `handle` (owned by the caller: [`close`]).
pub(super) fn section_fd(handle: usize) -> Option<i64> {
    let h = shared()?;
    let mut hf = HandleFd { handle: handle as u64, fd: -1, fs_magic: 0, size: 0, path: [0; 192], err: 0 };
    h.call(HANDLE_FD, &mut hf);
    if hf.fd < 0 {
        tracing::warn!(status = format_args!("{:#x}", hf.err), "native remap: no unix fd behind a page section");
        return None;
    }
    Some(hf.fd)
}

/// Closes an fd from [`section_fd`].
pub(super) fn close(fd: i64) {
    if let Some(h) = shared() {
        let mut c = [fd, 0i64];
        h.call(CLOSE, &mut c);
    }
}

/// Native remapping's one assumption about Wine that the probe did not
/// check: a write to a natively mapped page made read-only by the helper
/// (Wine sees its placeholder there, "reserved, no access") reaches our
/// vectored handlers as an access violation with the write flag, and the
/// write goes on once the handler gives write access back. Checked once on
/// a page of our own (a one-page section) before native remapping is
/// turned on; it stays off if this fails.
pub(super) fn fault_selftest() -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use windows_sys::Win32::Foundation::{CloseHandle, EXCEPTION_ACCESS_VIOLATION, INVALID_HANDLE_VALUE, NTSTATUS};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
        RemoveVectoredExceptionHandler,
    };
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, SEC_COMMIT};
    static AT: AtomicUsize = AtomicUsize::new(0);
    /// 0 not seen; else 1 + the access flag the handler was given.
    static SEEN: AtomicU64 = AtomicU64::new(0);
    unsafe extern "system" fn on_fault(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the system passes the exception being dispatched.
        let r = unsafe { &*(*info).ExceptionRecord };
        let at = AT.load(Ordering::Relaxed);
        if r.ExceptionCode != EXCEPTION_ACCESS_VIOLATION as NTSTATUS
            || r.NumberParameters < 2
            || at == 0
            || !(at..at + PAGE).contains(&r.ExceptionInformation[1])
        {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        SEEN.store(1 + r.ExceptionInformation[0] as u64, Ordering::Relaxed);
        if op_protect(at, PAGE, 3) != 0 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        EXCEPTION_CONTINUE_EXECUTION
    }
    // SAFETY: a one-page section of our own.
    let section = unsafe {
        CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE | SEC_COMMIT, 0, PAGE as u32, std::ptr::null())
    };
    if section.is_null() {
        return Err("no section for the test".into());
    }
    let result = (|| {
        let fd = section_fd(section as usize).ok_or("no unix fd behind the test section")?;
        // SAFETY: a fresh placeholder of our own.
        let base = unsafe {
            VirtualAlloc2(GetCurrentProcess(), std::ptr::null(), PAGE, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, std::ptr::null_mut(), 0)
        } as usize;
        if base == 0 {
            close(fd);
            return Err("no placeholder for the test".to_string());
        }
        let r = (|| {
            if op_map(base, PAGE, fd, 0) != 0 {
                return Err("mmap refused".to_string());
            }
            // SAFETY: our native page, read-write.
            unsafe { std::ptr::write_volatile((base + 64) as *mut u8, 1) };
            if op_protect(base, PAGE, 1) != 0 {
                return Err("mprotect refused".to_string());
            }
            AT.store(base, Ordering::Relaxed);
            SEEN.store(0, Ordering::Relaxed);
            // SAFETY: a handler that only acts on our test page.
            let handler = unsafe { AddVectoredExceptionHandler(1, Some(on_fault)) };
            // SAFETY: our native page; the write faults once and is let on.
            unsafe { std::ptr::write_volatile((base + 64) as *mut u8, 2) };
            // SAFETY: as above, read back.
            let value = unsafe { std::ptr::read_volatile((base + 64) as *const u8) };
            // SAFETY: the handler added above.
            unsafe { RemoveVectoredExceptionHandler(handler) };
            AT.store(0, Ordering::Relaxed);
            // Copy-back writes title memory with the kernel's process
            // memory call (wineserver writes it through /proc): said, not
            // required.
            #[link(name = "ntdll", kind = "raw-dylib")]
            unsafe extern "system" {
                fn NtWriteVirtualMemory(p: *mut c_void, at: *mut c_void, from: *const c_void, n: usize, done: *mut usize) -> i32;
            }
            let byte = 0x5au8;
            let mut done = 0;
            // SAFETY: our native page, read-write again.
            let status = unsafe { NtWriteVirtualMemory(GetCurrentProcess(), (base + 128) as *mut c_void, (&raw const byte).cast(), 1, &mut done) };
            // SAFETY: as above.
            let landed = unsafe { std::ptr::read_volatile((base + 128) as *const u8) } == byte;
            tracing::info!(status = format_args!("{status:#x}"), landed, "native remap: NtWriteVirtualMemory into a native page (copy-back's way)");
            match SEEN.load(Ordering::Relaxed) {
                0 => Err("the write did not fault into our handler".to_string()),
                seen if seen != 2 => Err(format!("the fault reached our handler with access flag {} (not write)", seen - 1)),
                _ if value != 2 => Err("the write did not land after the handler".to_string()),
                _ => Ok(()),
            }
        })();
        op_reserve(base, PAGE);
        // SAFETY: our placeholder.
        unsafe { VirtualFree(base as *mut c_void, 0, MEM_RELEASE) };
        close(fd);
        r
    })();
    // SAFETY: our handle.
    unsafe { CloseHandle(section) };
    result
}
