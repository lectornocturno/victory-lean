//! What this PC's host and driver take, measured once at the start on
//! memory of our own, on a thread of its own ([`begin`]); until it is done,
//! and for what fails, everything is a copy. Each slab of the title's own
//! sections is read back again when it is opened (`place::verify`): this
//! check runs on sections made the way we make ours, which need not be the
//! way the title's pool is made.

use super::backing::{self, Piece};
use super::limits::SLAB_OPEN_MS;
use super::*;

/// What the start-up check found.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Facts {
    /// A mirror opened shows the card the bytes behind it.
    pub(crate) mirrors: bool,
    /// Private memory, written once per page and opened at its address,
    /// shows the card its bytes.
    pub(crate) private: bool,
    /// A range across two allocations opens and reads right.
    pub(crate) across: bool,
    /// Private memory under write watching opened WITHOUT a write first
    /// read right (for the log: the write is made always).
    pub(crate) watched_reads: bool,
    /// The bytes of a slab: the largest power of two from 16 to 256 MiB that
    /// opens in under [`SLAB_OPEN_MS`], measured on 16 MiB never touched
    /// (the worst case); 0 with no mirrors.
    pub(crate) slab: u64,
    /// Milliseconds that 16 MiB took.
    pub(crate) slab_ms_16: f64,
}

static FACTS: std::sync::OnceLock<Facts> = std::sync::OnceLock::new();

/// The start-up check's findings, once it is done.
pub(crate) fn facts() -> Option<Facts> {
    FACTS.get().copied()
}

/// Starts the check on a thread of its own, once.
pub(super) fn begin() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    let Some(host) = crate::host::host() else { return };
    let device = host.device.clone();
    STARTED.call_once(move || {
        struct Device(ID3D12Device);
        // SAFETY: a free-threaded COM object.
        unsafe impl Send for Device {}
        let device = Device(device);
        let spawned = std::thread::Builder::new().name("victory-inplace-start".into()).spawn(move || {
            let device = device;
            let f = check(&device.0);
            tracing::info!(
                "title memory in place, start-up check: mirrors read right {}, private memory written once and opened reads right {}, \
                 a range across two allocations {}, watched memory opened without that write reads right {}; 16 MiB opened in {:.1} ms: slabs of {} MiB",
                f.mirrors,
                f.private,
                f.across,
                f.watched_reads,
                f.slab_ms_16,
                f.slab >> 20
            );
            let _ = FACTS.set(f);
        });
        if spawned.is_err() {
            let _ = FACTS.set(Facts::default());
        }
    });
}

/// Each way of opening tried on memory of our own with known bytes, and
/// what the card reads compared.
fn check(device: &ID3D12Device) -> Facts {
    let mut f = Facts::default();
    let Ok(mut rig) = Rig::new(device) else {
        tracing::warn!("title memory in place: no queue for the start-up check: copies only");
        return f;
    };
    let pattern = |seed: u8| -> Vec<u8> { (0..K64).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) | 1).collect() };
    let reads = |rig: &mut Rig, heap: &windows::core::Result<ID3D12Heap>, offset: u64, want: &[u8]| -> bool {
        let Ok(heap) = heap else { return false };
        let Ok(buffer) = place(device, heap, 0, offset + want.len() as u64) else { return false };
        rig.fetch(&buffer, offset, want.len()).is_ok_and(|got| got == want)
    };
    let invalid = windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    // SAFETY (the whole block): memory and sections of our own, made and
    // released here.
    unsafe {
        if backing::backing().supported() {
            // A mirror of the second page of a section of ours.
            let section = mem::CreateFileMappingW(invalid, std::ptr::null(), mem::PAGE_READWRITE | mem::SEC_COMMIT, 0, (2 * K64) as u32, std::ptr::null());
            if !section.is_null() {
                let view = mem::MapViewOfFile(section, mem::FILE_MAP_WRITE, 0, 0, 2 * K64);
                if !view.Value.is_null() {
                    let want = pattern(5);
                    std::ptr::copy_nonoverlapping(want.as_ptr(), view.Value.cast::<u8>().add(K64), K64);
                    if let Ok(mirror) = backing::backing().mirror(&[Piece { section: section as usize, offset: K64 as u64, bytes: K64 }]) {
                        let heap = open(device, From::Part(mirror.base, K64));
                        f.mirrors = reads(&mut rig, &heap, 0, &want);
                        drop(heap);
                    }
                    mem::UnmapViewOfFile(view);
                }
                backing::backing().section_gone(section as usize);
                windows_sys::Win32::Foundation::CloseHandle(section);
            }
            // What opening a stretch costs: 16 MiB of a section never touched.
            const MB: usize = 16;
            let section = mem::CreateFileMappingW(invalid, std::ptr::null(), mem::PAGE_READWRITE | mem::SEC_COMMIT, 0, (MB << 20) as u32, std::ptr::null());
            if f.mirrors && !section.is_null() {
                if let Ok(mirror) = backing::backing().mirror(&[Piece { section: section as usize, offset: 0, bytes: MB << 20 }]) {
                    let started = crate::clock::Instant::now();
                    let heap = open(device, From::Part(mirror.base, MB << 20));
                    let ms = started.elapsed().as_secs_f64() * 1000.0;
                    if heap.is_ok() {
                        f.slab_ms_16 = ms;
                        let per_mb = (ms / MB as f64).max(1e-3);
                        let fits = (SLAB_OPEN_MS / per_mb) as u64;
                        f.slab = (16u64..=256).rev().filter(|m| m.is_power_of_two()).find(|&m| m <= fits).unwrap_or(16) << 20;
                    }
                    drop(heap);
                }
                backing::backing().section_gone(section as usize);
            }
            if !section.is_null() {
                windows_sys::Win32::Foundation::CloseHandle(section);
            }
        }
        // Private, write-watched memory as `xmem` makes the title's.
        const SIZE: usize = 8 * K64;
        let base = mem::VirtualAlloc(std::ptr::null(), SIZE, mem::MEM_RESERVE | mem::MEM_COMMIT | MEM_WRITE_WATCH, mem::PAGE_READWRITE).cast::<u8>();
        if !base.is_null() {
            let want = pattern(9);
            std::ptr::copy_nonoverlapping(want.as_ptr(), base, K64);
            std::ptr::copy_nonoverlapping(want.as_ptr(), base.add(4 * K64), K64);
            // As an asking leaves them.
            mem::ResetWriteWatch(base.cast(), SIZE);
            let heap = open(device, From::Part(base as usize, 4 * K64));
            f.watched_reads = reads(&mut rig, &heap, 0, &want);
            drop(heap);
            let heap = place::open_private(device, base as usize + 4 * K64, 4 * K64, false).map_err(|e| e.unwrap_or_else(windows::core::Error::empty));
            f.private = reads(&mut rig, &heap, 0, &want);
            drop(heap);
            mem::VirtualFree(base.cast(), 0, mem::MEM_RELEASE);
        }
        // Two allocations side by side (one placeholder split in two).
        let process = windows_sys::Win32::System::Threading::GetCurrentProcess();
        let hole = mem::VirtualAlloc2(process, std::ptr::null(), 2 * SIZE, mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER, mem::PAGE_NOACCESS, std::ptr::null_mut(), 0).cast::<u8>();
        if !hole.is_null() {
            mem::VirtualFree(hole.cast(), SIZE, mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER);
            let one = mem::VirtualAlloc2(process, hole.cast(), SIZE, mem::MEM_RESERVE | mem::MEM_COMMIT | mem::MEM_REPLACE_PLACEHOLDER, mem::PAGE_READWRITE, std::ptr::null_mut(), 0);
            let two = mem::VirtualAlloc2(process, hole.add(SIZE).cast(), SIZE, mem::MEM_RESERVE | mem::MEM_COMMIT | mem::MEM_REPLACE_PLACEHOLDER, mem::PAGE_READWRITE, std::ptr::null_mut(), 0);
            if !one.is_null() && !two.is_null() {
                let want = pattern(13);
                std::ptr::copy_nonoverlapping(want.as_ptr(), hole.add(SIZE - K64 / 2), K64);
                if place::private_ready(hole as usize, 2 * SIZE, true) && !place::private_ready(hole as usize, 2 * SIZE, false) {
                    let heap = place::open_private(device, hole as usize, 2 * SIZE, true).map_err(|e| e.unwrap_or_else(windows::core::Error::empty));
                    f.across = reads(&mut rig, &heap, (SIZE - K64 / 2) as u64, &want);
                    drop(heap);
                }
            }
            for half in [hole, hole.add(SIZE)] {
                mem::VirtualFree(half.cast(), 0, mem::MEM_RELEASE);
            }
        }
    }
    f
}
