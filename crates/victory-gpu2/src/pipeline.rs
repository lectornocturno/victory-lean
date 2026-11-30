//! Pipelines (session 2.7, small: may roll into 2.6 or 2.8): forked
//! `pipeline/*` (~90 % kept), `TablePlan` moved along, root signatures per
//! T2 (constants as raw views), a test-only constructor from a
//! `NativeProgram`. Pipelines are made at creation or on workers, never per
//! draw. Outward: the pipeline cache and `known` (`victory warm`).

use std::path::PathBuf;
use std::sync::OnceLock;

/// A title pipeline object (its address).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PipelineRef(pub usize);

static DIR: OnceLock<PathBuf> = OnceLock::new();

/// Keeps compiled pipelines in `dir` across runs.
pub fn use_pipeline_cache(dir: PathBuf) {
    let _ = DIR.set(dir);
}

/// Saves the pipeline library (at the title's exit). shortcut: none yet (2.7).
pub fn save_pipeline_cache() {}

/// Waits until every pipeline being made is made. shortcut: none are (2.7).
pub fn wait_for_every_pipeline() {}

/// `victory warm`: host pipelines made ahead of a run. shortcut: the new
/// core knows none yet (2.7); `victory warm` does nothing on it.
pub mod known {
    use std::path::{Path, PathBuf};

    /// How many pipelines are known in `dir`.
    pub fn count(dir: &Path) -> usize {
        let _ = dir;
        0
    }

    /// The key of each pipeline known in `dir`.
    pub fn keys(dir: &Path) -> Vec<String> {
        let _ = dir;
        Vec::new()
    }

    /// What a driver's cached pipelines depend on besides the title's.
    pub fn fingerprint() -> String {
        "new-core".into()
    }

    /// The translations of earlier runs are in `dir`.
    pub fn use_translations(dir: PathBuf) {
        crate::shader_cache::use_shader_cache(dir);
    }

    /// Makes the host pipelines of those of `which`.
    pub fn make(dir: &Path, which: &[usize], each: impl FnMut(usize, Option<(f64, bool)>)) {
        let _ = (dir, which, each);
    }
}

