//! Linux only, off by default (`VICTORY_LINUX_HELPER=1`): a probe of the
//! native helper (`linux/helper/`, a Wine unix library paired with the
//! builtin PE `victory_linux.dll`). Once, some seconds after the title's
//! page pool exists, it checks on the pool's real memory that the helper
//! loads, that the pool section's unix fd can be mapped natively
//! (`mmap(MAP_FIXED|MAP_SHARED)`) inside a placeholder, that the bytes match
//! the title's own view, and that userfaultfd async write-protect plus one
//! `PAGEMAP_SCAN` reports exactly the pages written. It touches only a
//! placeholder of its own; its writes are atomic adds of zero (the bytes
//! never change). Then it compares the cost of native and Wine remaps in the
//! process as it is, and logs what Wine reports about a native mapping
//! before and after the placeholder is freed.
//!
//! The helper must be found as a Wine builtin: `WINEDLLPATH` must name the
//! folder holding `victory_linux.dll` and `victory_linux.so`; Wine passes it
//! to the process as `WINEDLLDIR<n>`, from which the DLL is loaded by its full
//! path (Proton's loader does not find an unknown builtin by bare name).

use std::ffi::c_void;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Memory::{
    MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE,
    MEM_RESERVE_PLACEHOLDER, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile3,
    PAGE_NOACCESS, PAGE_READWRITE, UnmapViewOfFile2, VirtualAlloc2, VirtualFree, VirtualQuery,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use super::{PAGE, on_wine, physical};

const HELLO: u32 = 0;
const HANDLE_FD: u32 = 1;
const MAP: u32 = 2;
const RESERVE: u32 = 3;
const UFFD_OPEN: u32 = 4;
const UFFD_WP: u32 = 5;
const SCAN: u32 = 6;
const MAPS_AT: u32 = 7;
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
#[repr(C)]
#[derive(Default)]
struct UffdOpen {
    fd: i64,
    features: u64,
    err: i64,
}
#[repr(C)]
#[derive(Default)]
struct UffdWp {
    uffd: i64,
    addr: u64,
    len: u64,
    do_register: i64,
    err: i64,
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Region {
    start: u64,
    end: u64,
    categories: u64,
}
#[repr(C)]
#[derive(Default)]
struct Scan {
    start: u64,
    end: u64,
    protect: u64,
    vec: u64,
    vec_len: u64,
    regions: u64,
    pages: u64,
    walk_end: u64,
    ns: u64,
    err: i64,
}
#[repr(C)]
struct MapsAt {
    addr: u64,
    line: [u8; 256],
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

    fn maps_line(&self, addr: usize) -> String {
        let mut q = MapsAt { addr: addr as u64, line: [0; 256], err: 0 };
        self.call(MAPS_AT, &mut q);
        if q.err != 0 {
            return "(no unix mapping)".into();
        }
        let line = String::from_utf8_lossy(&q.line[..q.line.iter().position(|&b| b == 0).unwrap_or(256)]).to_string();
        // Drop the address range; keep permissions, offset, device, inode and backing.
        line.split_once(' ').map(|(_, rest)| rest.split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or(line)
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

pub(super) fn enabled() -> bool {
    on_wine() && std::env::var_os("VICTORY_LINUX_HELPER").is_some_and(|v| v == "1")
}

/// Starts the probe once, for the first pool section.
pub(super) fn probe_later() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let delay = std::env::var("VICTORY_LINUX_HELPER_DELAY").ok().and_then(|s| s.parse().ok()).unwrap_or(30u64);
        let _ = std::thread::Builder::new().name("linux-helper-probe".into()).spawn(move || {
            std::thread::sleep(Duration::from_secs(delay));
            match probe() {
                Ok(()) => tracing::info!("linux helper probe: done"),
                Err(e) => tracing::warn!("linux helper probe: stopped: {e}"),
            }
        });
    });
}

fn median(mut v: Vec<f64>) -> (f64, f64) {
    v.sort_by(|a, b| a.total_cmp(b));
    (v[v.len() / 2], v[v.len() * 95 / 100])
}

fn probe() -> Result<(), String> {
    let t = Instant::now();
    let helper = Helper::load()?;
    let mut hello = Hello::default();
    helper.call(HELLO, &mut hello);
    tracing::info!(
        version = hello.version,
        unprivileged_userfaultfd = hello.unpriv_uffd,
        load_us = t.elapsed().as_micros() as u64,
        "linux helper probe: helper loaded"
    );

    // A title view of the pool, and its section, held while we work.
    let (section, title_at, index, views) = {
        let physical = physical();
        let views = physical.views.len();
        // A view whose first 4 KiB are not all zero, if one is near the middle.
        let (&at, (_, slice)) = physical
            .views
            .iter()
            .skip(views / 2)
            .take(4000)
            // SAFETY: a mapped title view, readable.
            .find(|(at, _)| unsafe { std::slice::from_raw_parts(**at as *const u8, 4096) }.iter().any(|&b| b != 0))
            .or_else(|| physical.views.iter().nth(views / 2))
            .ok_or("no title view of the pool yet")?;
        (Arc::clone(&slice.section), at, slice.index, views)
    };
    let mut hf = HandleFd { handle: section.handle as u64, fd: -1, fs_magic: 0, size: 0, path: [0; 192], err: 0 };
    helper.call(HANDLE_FD, &mut hf);
    if hf.fd < 0 {
        return Err(format!("no unix fd behind the pool section (status {:#x})", hf.err));
    }
    let fd = hf.fd;
    tracing::info!(
        fs_magic = format_args!("{:#x}", hf.fs_magic),
        size_mib = hf.size >> 20,
        memfd = hf.path.starts_with(b"/memfd:"),
        title_views = views,
        "linux helper probe: pool section fd"
    );

    // Our own placeholder, 64 slots.
    const SLOTS: usize = 64;
    // SAFETY: a fresh reservation of our own.
    let base = unsafe {
        VirtualAlloc2(GetCurrentProcess(), std::ptr::null(), SLOTS * PAGE, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, std::ptr::null_mut(), 0)
    } as usize;
    if base == 0 {
        return Err("no placeholder for the probe".into());
    }
    let native_map = |slot: usize, page: usize, pages: usize| -> i64 {
        let mut m = Map { addr: (base + slot * PAGE) as u64, len: (pages * PAGE) as u64, offset: (page * PAGE) as u64, fd, ..Default::default() };
        let s = helper.call(MAP, &mut m);
        if s != 0 { s as i64 } else { m.err }
    };

    // (a) native remap of the title's page; compare with the title's view.
    let t = Instant::now();
    let err = native_map(0, index, 1);
    let first_us = t.elapsed().as_secs_f64() * 1e6;
    if err != 0 {
        return Err(format!("(a) native mmap of the pool fd refused: errno {err}"));
    }
    // SAFETY: both are 64 KiB of the same section page, readable.
    let same = unsafe {
        std::slice::from_raw_parts(base as *const u8, PAGE) == std::slice::from_raw_parts(title_at as *const u8, PAGE)
    };
    let nonzero = unsafe { std::slice::from_raw_parts(base as *const u8, PAGE) }.iter().any(|&b| b != 0);
    tracing::info!(same_bytes_as_title_view = same, nonzero, first_us, "linux helper probe: (a) native mmap of a pool page");

    // Cost: native remaps of pool pages into our slots, then Wine's way.
    let pages = section.pages;
    let mut rng = 0x9e3779b97f4a7c15u64;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng as usize
    };
    let mut native = Vec::new();
    for k in 0..400 {
        let t = Instant::now();
        if native_map(1 + k % 31, next() % pages, 1) != 0 {
            return Err("native remap failed".into());
        }
        native.push(t.elapsed().as_secs_f64() * 1e6);
    }
    for slot in 1..32 {
        let mut r = Map { addr: (base + slot * PAGE) as u64, len: PAGE as u64, ..Default::default() };
        helper.call(RESERVE, &mut r);
    }
    let process = unsafe { GetCurrentProcess() };
    let (mut wmap, mut wunmap) = (Vec::new(), Vec::new());
    for k in 0..60 {
        let at = base + (1 + k % 31) * PAGE;
        let t = Instant::now();
        // SAFETY: our placeholder; split, map, unmap back to a placeholder.
        let ok = unsafe {
            VirtualFree(at as *mut c_void, PAGE, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER);
            MapViewOfFile3(section.handle, process, at as *const c_void, ((next() % pages) * PAGE) as u64, PAGE, MEM_REPLACE_PLACEHOLDER, PAGE_READWRITE, std::ptr::null_mut(), 0).Value as usize == at
        };
        wmap.push(t.elapsed().as_secs_f64() * 1e6);
        let t = Instant::now();
        // SAFETY: the view just mapped.
        unsafe { UnmapViewOfFile2(process, MEMORY_MAPPED_VIEW_ADDRESS { Value: at as *mut c_void }, MEM_PRESERVE_PLACEHOLDER) };
        wunmap.push(t.elapsed().as_secs_f64() * 1e6);
        if !ok {
            return Err("Wine remap in the probe placeholder failed".into());
        }
    }
    let (n50, n95) = median(native);
    let (m50, m95) = median(wmap);
    let (u50, u95) = median(wunmap);
    tracing::info!(
        native_remap_us_median = n50, native_remap_us_p95 = n95,
        wine_split_map_us_median = m50, wine_split_map_us_p95 = m95,
        wine_unmap_us_median = u50, wine_unmap_us_p95 = u95,
        title_views = physical().views.len(),
        "linux helper probe: remap cost, native vs Wine"
    );

    // (b) userfaultfd async write-protect + PAGEMAP_SCAN on 16 pool pages
    // (one native mapping of 1 MiB at slots 40..56).
    let mut u = UffdOpen::default();
    helper.call(UFFD_OPEN, &mut u);
    if u.fd < 0 {
        return Err(format!("(b) userfaultfd refused: errno {}", u.err));
    }
    let first = next() % (pages - 16);
    if native_map(40, first, 16) != 0 {
        return Err("native map of 16 pages failed".into());
    }
    let r0 = base + 40 * PAGE;
    let len = 16 * PAGE;
    let touch = |offset: usize| {
        // SAFETY: inside our 1 MiB native mapping. A compare-exchange of a
        // byte with itself writes without changing it, whoever else writes
        // it (an atomic add of zero would be lowered to a plain load).
        let byte = unsafe { &*((r0 + offset) as *const std::sync::atomic::AtomicU8) };
        let mut v = byte.load(std::sync::atomic::Ordering::Relaxed);
        while let Err(now) = byte.compare_exchange(v, v, std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed) {
            v = now;
        }
    };
    for off in (0..len).step_by(4096) {
        touch(off);
    }
    let t = Instant::now();
    let mut w = UffdWp { uffd: u.fd, addr: r0 as u64, len: len as u64, do_register: 1, err: 0 };
    helper.call(UFFD_WP, &mut w);
    let register_us = t.elapsed().as_secs_f64() * 1e6;
    if w.err != 0 {
        return Err(format!("(b) UFFDIO_REGISTER/WRITEPROTECT refused: errno {}", w.err));
    }
    let mut vec = vec![Region::default(); 1024];
    let mut scan = |protect: bool| -> Result<(Vec<u64>, f64, f64), String> {
        let mut s = Scan { start: r0 as u64, end: (r0 + len) as u64, protect: protect as u64, vec: vec.as_mut_ptr() as u64, vec_len: 1024, ..Default::default() };
        let t = Instant::now();
        helper.call(SCAN, &mut s);
        let us = t.elapsed().as_secs_f64() * 1e6;
        if s.err != 0 {
            return Err(format!("(b) PAGEMAP_SCAN refused: errno {}", s.err));
        }
        let mut written = Vec::new();
        for r in &vec[..s.regions as usize] {
            let mut p = r.start;
            while p < r.end {
                written.push((p - r0 as u64) / 4096);
                p += 4096;
            }
        }
        Ok((written, us, s.ns as f64 / 1e3))
    };
    let (before, _, _) = scan(true)?;
    let want = [3u64, 17, 18, 200];
    for &p in &want {
        touch(p as usize * 4096 + 123);
    }
    let (got, scan_us, scan_ioctl_us) = scan(true)?;
    let (again, _, _) = scan(true)?;
    tracing::info!(
        after_register = before.len(),
        written = want.len(),
        found = got.len(),
        exact = got == want,
        after_rescan = again.len(),
        register_us,
        scan_us,
        scan_ioctl_us,
        "linux helper probe: (b) userfaultfd async write-protect + PAGEMAP_SCAN on pool pages"
    );

    // What Wine reports about the native mapping, then after freeing.
    let query = |at: usize| {
        let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a query into a local.
        unsafe { VirtualQuery(at as *const c_void, &mut m, size_of::<MEMORY_BASIC_INFORMATION>()) };
        (m.State, m.Type, m.Protect)
    };
    let (state, kind, protect) = query(r0);
    tracing::info!(
        state = format_args!("{state:#x}"), kind = format_args!("{kind:#x}"), protect = format_args!("{protect:#x}"),
        unix = helper.maps_line(r0),
        "linux helper probe: VirtualQuery of a native mapping (Wine still sees its placeholder)"
    );
    // Wine split our placeholder into pieces (the Wine remaps above): free
    // each piece.
    let mut freed = 0;
    let mut at = base;
    while at < base + SLOTS * PAGE {
        let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a query into a local.
        if unsafe { VirtualQuery(at as *const c_void, &mut m, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
            break;
        }
        // SAFETY: a piece of our placeholder; Wine releases what lies in it.
        freed += unsafe { VirtualFree(m.BaseAddress, 0, MEM_RELEASE) } as usize;
        at = m.BaseAddress as usize + m.RegionSize;
    }
    let (state, _, _) = query(r0);
    tracing::info!(
        pieces_freed = freed,
        state = format_args!("{state:#x}"),
        unix = helper.maps_line(r0),
        "linux helper probe: after VirtualFree(MEM_RELEASE) of the placeholder"
    );
    for fd in [u.fd, fd] {
        let mut c = [fd, 0i64];
        helper.call(CLOSE, &mut c);
    }
    drop(section);
    Ok(())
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
