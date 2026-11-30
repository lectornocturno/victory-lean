//! D3D12.X on host D3D12.
//!
//! D3D12.X records commands from code inlined into the title, which writes
//! packets into the command list while its put pointer is below a limit and
//! calls the list's method otherwise. Our lists keep the limits at zero, so
//! every command arrives here as a call, to be run on host D3D12. The
//! title's GPU addresses are CPU addresses (console memory is unified).
//!
//! [`device`] is the device object titles create, [`dxgi`] its adapter side,
//! [`resource`] heaps and resources, [`fence`] fences, [`queue`] command
//! queues, [`list`] command allocators and lists, [`descriptor`]
//! descriptor heaps, [`root`] root signatures, [`query`] query heaps,
//! [`signature`] command signatures, [`pipeline`] pipeline states,
//! [`frame`] frame pacing, [`object`] what all console graphics objects
//! share, [`console`] which console model the title sees. Planned:
//! `present` (swap chain).

mod alt;
mod bench;
#[cfg(all(windows, feature = "diagnostics"))]
pub mod benchread;
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) mod waitlog;

/// Bench: a line of the caller's in the wait log (`VICTORY_WAITLOG`).
#[cfg(all(windows, feature = "diagnostics"))]
pub fn waitlog_note(what: &str) {
    waitlog::line(format_args!("{what}"));
}
#[allow(dead_code)]
mod clock;
mod trim;
#[cfg(windows)]
mod ambient;
#[cfg(all(windows, feature = "diagnostics"))]
mod capture;
#[cfg(windows)]
mod compose;
pub mod console;
#[cfg(windows)]
mod cast;
#[cfg(all(windows, feature = "diagnostics"))]
mod census;
#[cfg(all(windows, feature = "diagnostics"))]
mod copystat;
#[cfg(all(windows, feature = "diagnostics"))]
mod readtrap;
/// Diagnostics: for the loader's instruction emulation (`readtrap`).
#[cfg(all(windows, feature = "diagnostics"))]
pub fn readtrap_open(at: usize, len: usize) -> bool {
    readtrap::open_for_emulation(at, len)
}
#[cfg(windows)]
mod cores;
pub mod descriptor;
pub mod device;
#[cfg(windows)]
mod draw;
pub mod dxgi;
pub mod fence;
pub mod frame;
#[cfg(all(windows, feature = "diagnostics"))]
mod book;
#[cfg(windows)]
mod host;
#[cfg(windows)]
mod indirect;
#[cfg(windows)]
mod inplace;
#[cfg(windows)]
mod land;
pub mod list;
pub mod object;
pub mod pipeline;
#[cfg(windows)]
mod pool;
#[cfg(windows)]
mod primitive;
pub mod query;
pub mod queue;
#[cfg(all(windows, feature = "diagnostics"))]
pub mod replay;
#[cfg(windows)]
mod residency;
pub mod resource;
pub mod root;
#[cfg(windows)]
mod safecopy;
#[cfg(windows)]
mod sampler;
#[cfg(windows)]
pub mod shader_cache;
#[cfg(windows)]
mod memory;
#[cfg(windows)]
pub mod native;
#[cfg(windows)]
mod shadow;
pub mod signature;
#[cfg(windows)]
mod tdr;
#[cfg(windows)]
mod texture;
#[cfg(windows)]
mod upload;
#[cfg(windows)]
mod watch;
#[cfg(windows)]
mod texback;
#[cfg(all(windows, feature = "diagnostics"))]
pub mod tcapture;

/// The address to give the title for module export `slot` (the title-side
/// capture's stub for it when `VICTORY_TCAPTURE` is set, else `f`): 0
/// virtual memory setup, 1 device creation, 2 and 3 root signature
/// serialization, 4 the deserializer.
pub fn tap_export(slot: usize, f: usize) -> usize {
    #[cfg(all(windows, feature = "diagnostics"))]
    return tcapture::tap_export(slot, f);
    #[cfg(not(all(windows, feature = "diagnostics")))]
    {
        let _ = slot;
        f
    }
}

/// For the title-side capture: the title's `XMemVirtualAlloc` returned
/// `at` (null: refused) for these arguments; `no_base` if it passed no
/// address.
pub fn title_vm_reserved(at: usize, len: usize, kind: u32, protect: u32, flags: u64, no_base: bool) {
    #[cfg(all(windows, feature = "diagnostics"))]
    if at != 0 {
        let c = u64::from(kind) | u64::from(protect & 0x7fff_ffff) << 32 | u64::from(no_base) << 63;
        tcapture::note(tcapture::Note::Reserved, at as u64, len as u64, c, flags);
    }
    #[cfg(not(all(windows, feature = "diagnostics")))]
    let _ = (at, len, kind, protect, flags, no_base);
}

/// For the title-side capture: what holds every title thread but the
/// caller still for at most the given milliseconds (dropping it lets them
/// go sooner), with its counts (suspended,
/// left running, retries). Given by the runtime, which knows the title's
/// images.
pub type TitleFreezer = fn(u64) -> (Box<dyn std::any::Any + Send>, [u32; 3]);
static TITLE_FREEZER: std::sync::OnceLock<TitleFreezer> = std::sync::OnceLock::new();

/// Sets the [`TitleFreezer`] (once).
pub fn set_title_freezer(f: TitleFreezer) {
    let _ = TITLE_FREEZER.set(f);
}

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn freeze_title(most_ms: u64) -> Option<(Box<dyn std::any::Any + Send>, [u32; 3])> {
    TITLE_FREEZER.get().map(|f| f(most_ms))
}

/// For the title-side capture: the title's own `VirtualFree`.
pub fn title_vm_released(at: usize, len: usize, kind: u32) {
    #[cfg(all(windows, feature = "diagnostics"))]
    tcapture::note(tcapture::Note::Released, at as u64, len as u64, u64::from(kind), 0);
    #[cfg(not(all(windows, feature = "diagnostics")))]
    let _ = (at, len, kind);
}

#[cfg(windows)]
pub use host::on_failure;
#[cfg(all(windows, feature = "diagnostics"))]
pub use capture::ask as capture_next_frame;
#[cfg(all(windows, feature = "diagnostics"))]
pub use capture::{PresentHook, take_presents};

/// Jobs put in the submission line and jobs begun by our thread, for the
/// stall watch (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub fn submit_progress() -> (u64, u64) {
    queue::submit_progress()
}

/// What the frame is at (`copystat::phase`), for the sampling profiler.
#[cfg(all(windows, feature = "diagnostics"))]
pub fn frame_phase() -> u32 {
    copystat::phase()
}
/// The title-capture player: what was submitted drained and the card let
/// finish (as the recorder does at a window's start), before a present is
/// played; whether the card went idle.
#[cfg(all(windows, feature = "diagnostics"))]
pub fn settle() -> bool {
    for _ in 0..8 {
        queue::before_sync();
        host::settle_now(host::WHY_SYNC);
        if queue::queued() == 0 && host::card_idle() {
            return true;
        }
    }
    false
}
/// The title-capture player: whether every list call handed to the
/// translating threads is translated (none waits, none is being run). What
/// an open list has not handed over yet does not count, so this does not
/// wait for lists the title still records.
#[cfg(all(windows, feature = "diagnostics"))]
pub fn translator_idle() -> bool {
    list::thin::idle()
}

/// The title-capture player: table entries a shader used that held no view,
/// and constant buffer views refused for their alignment on the host, since
/// the start.
#[cfg(all(windows, feature = "diagnostics"))]
pub fn view_faults() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (
        draw::TABLE_ENTRIES_WITHOUT_VIEW.load(Relaxed),
        descriptor::host::CONSTANT_VIEWS_REFUSED.load(Relaxed),
    )
}
#[cfg(windows)]
pub use inplace::{title_memory_freeing, title_memory_section, title_memory_section_gone, title_memory_view};
#[cfg(windows)]
pub use watch::{
    kernel_writing, title_memory_allocated, title_memory_freed, title_memory_reading, title_memory_remapped,
    title_memory_remapping, title_memory_splitting, title_memory_unmapping, title_memory_written,
    writing as kernel_will_write,
};
