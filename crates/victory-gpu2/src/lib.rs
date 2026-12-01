//! The new graphics core (Phase 2): D3D12.X on host D3D12, built to the
//! design of `docs/PHASE2-PLAN.md` section 2 and chosen at build time beside
//! the old core (`victory-gpu`) by `victory-hle`'s `core-new` feature. Read
//! `docs/PHASE2-PLAN.md` section 1 (the mandate) before changing anything
//! here: the invariants on the budget line ([`budget`]) bind every line.
//!
//! Outward, this crate offers the same names as the old core (the facade
//! `victory-hle::gpu` re-exports one or the other): the device and what it
//! makes, the title memory notifications, the module exports, the console
//! and DXGI side, and the bench surface ([`bench`]) the player drives.
//!
//! Inside, the parts and who writes them (each module's header says what it
//! owns and the types it hands to the others):
//!
//! | Module | Part | Session |
//! |---|---|---|
//! | [`object`], [`device`], [`dxgi`], [`console`], [`frame`], [`root`], [`signature`], [`query`] | objects, device, DXGI, pacing (forked from the old core) | 2.0 |
//! | [`families`] | the object layouts the title reads, and every family's table | 2.0, filled by 2.3-2.8 |
//! | [`budget`] | the budget line and invariant counters | 2.0 |
//! | [`line`], `host`, `compose` | queues, fences, the submission line, gates, landing, present | 2.3 |
//! | [`standin`] | stand-ins for 2.4-2.7's families so the title boots (shortcuts) | 2.3, emptied by 2.4-2.7 |
//! | [`memory`] | title memory: mirror, dirty pages, harvest, readback list | 2.4 |
//! | [`resource`], [`texture`] | heaps, resources, textures | 2.5 |
//! | [`descriptor`] | descriptor heaps as data, the diff worker | 2.6 |
//! | [`pipeline`], [`shader_cache`] | pipelines and the translation cache | 2.7 |
//! | [`list`] | list recording and translation onto host lists | 2.3 (recording), 2.8 (translation) |
//! | [`native`], [`clock`], [`cores`], [`sampler`], [`primitive`], [`tdr`] | leaf helpers (forked) | 2.0 |
//!
//! Every shortcut is marked `shortcut:` in code and listed in
//! `docs/phase2-ledger.md`.

// shortcut: the scaffold holds parts for sessions 2.3-2.8 that nothing calls
// yet; dead code is let through until 2.12 (ledger).
#![allow(dead_code)]

pub(crate) mod ambient;
pub mod bench;
pub mod budget;
pub mod cardmem;
pub(crate) mod cast;
pub(crate) mod capture;
#[allow(dead_code)]
mod clock;
#[cfg(windows)]
mod compose;
pub mod console;
pub mod constants;
#[cfg(windows)]
#[allow(dead_code)]
mod cores;
pub mod descriptor;
pub mod device;
pub mod dxgi;
pub mod families;
pub mod frame;
pub(crate) mod ftrace;
pub mod gauges;
pub mod indirect;
#[cfg(windows)]
mod host;
#[cfg(windows)]
pub(crate) mod texback;
pub mod line;
pub mod list;
pub mod memory;
#[cfg(windows)]
pub mod native;
pub mod object;
pub mod pipeline;
#[cfg(windows)]
#[allow(dead_code)]
mod primitive;
pub mod query;
pub mod resource;
pub mod root;
#[cfg(windows)]
#[allow(dead_code)]
mod sampler;
pub mod shader_cache;
pub mod standin;
pub mod signature;
#[cfg(windows)]
#[allow(dead_code)]
mod tdr;
pub mod texture;

pub use bench::PresentHook;
#[cfg(feature = "diagnostics")]
pub use bench::{settle, submit_progress, take_presents, translator_idle, view_faults, waitlog_note};
pub use memory::{
    KernelWrite, Reading, Remapping, kernel_writing, title_memory_allocated, title_memory_freed, title_memory_freeing,
    title_memory_reading, title_memory_remapped, title_memory_remapping, title_memory_section, title_memory_section_gone,
    title_memory_splitting, title_memory_unmapping, title_memory_view, title_memory_written, writing as kernel_will_write,
};

/// The address to give the title for module export `slot` (0 virtual
/// memory setup, 1 device creation, 2 and 3 root signature serialization,
/// 4 the deserializer): `f` itself. The title-side capture is the old
/// core's; the new core is never recorded, only played.
pub fn tap_export(slot: usize, f: usize) -> usize {
    let _ = slot;
    f
}

/// For the title-side capture (the old core's): nothing here.
pub fn title_vm_reserved(at: usize, len: usize, kind: u32, protect: u32, flags: u64, no_base: bool) {
    let _ = (at, len, kind, protect, flags, no_base);
}

/// For the title-side capture (the old core's): nothing here.
pub fn title_vm_released(at: usize, len: usize, kind: u32) {
    let _ = (at, len, kind);
}

/// What holds every title thread but the caller (the old core's capture
/// uses it); kept for the same outward surface.
pub type TitleFreezer = fn(u64) -> (Box<dyn std::any::Any + Send>, [u32; 3]);
static TITLE_FREEZER: std::sync::OnceLock<TitleFreezer> = std::sync::OnceLock::new();

/// Sets the [`TitleFreezer`] (once).
pub fn set_title_freezer(f: TitleFreezer) {
    let _ = TITLE_FREEZER.set(f);
}

/// What ends the run when the host GPU fails (the runtime's crash report).
static ON_FAILURE: std::sync::OnceLock<fn(&str) -> !> = std::sync::OnceLock::new();

/// Sets what a host GPU failure calls (once).
pub fn on_failure(report: fn(&str) -> !) {
    let _ = ON_FAILURE.set(report);
}

/// A host GPU failure: the runtime's report, or a panic without one.
#[allow(dead_code)]
pub(crate) fn failed(what: &str) -> ! {
    match ON_FAILURE.get() {
        Some(report) => report(what),
        None => panic!("host GPU failure: {what}"),
    }
}

/// What the frame is at, for the sampling profiler (the old core's
/// `copystat::phase`): presents made so far, modulo 2^32 (the line has no
/// phases inside a frame).
pub fn frame_phase() -> u32 {
    line::presents() as u32
}
