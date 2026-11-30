//! The graphics core this build runs, chosen at build time: the old core
//! (`victory-gpu`, feature `core-old`, the default and the behaviour
//! reference) or the new one (`victory-gpu2`, feature `core-new`, Phase 2;
//! it wins when both are on). Everything in this crate reaches the core as
//! `crate::gpu::...`, and both cores offer the same outward names: the
//! device and what it makes, the title memory notifications, the module
//! exports, `console`, `dxgi`, `native`, `resource`, `root`, `pipeline`,
//! `shader_cache`.
//!
//! [`bench`] is the surface the title-capture player drives on top of the
//! title's own calls (`victory_gpu2::bench` documents the contract).

#[cfg(feature = "core-new")]
pub use victory_gpu2::*;

#[cfg(all(feature = "core-old", not(feature = "core-new")))]
pub use victory_gpu::*;

#[cfg(not(any(feature = "core-old", feature = "core-new")))]
compile_error!("victory-hle needs a graphics core: feature `core-old` (the default) or `core-new`");

/// The bench surface of the chosen core (the player's ~10 functions).
#[cfg(all(windows, feature = "diagnostics"))]
pub mod bench {
    #[cfg(feature = "core-new")]
    pub use victory_gpu2::bench::{
        PresentHook, card_texture_stats, preload_texture, read_texture, settle, submit_progress, take_presents,
        translator_idle, view_faults, wait_for_every_pipeline, waitlog_note,
    };

    #[cfg(all(feature = "core-old", not(feature = "core-new")))]
    pub use victory_gpu::{
        PresentHook, benchread::card_texture_stats, pipeline::wait_for_every_pipeline, settle, submit_progress,
        take_presents,
        tcapture::{preload_texture, read_texture},
        translator_idle, view_faults, waitlog_note,
    };
}
