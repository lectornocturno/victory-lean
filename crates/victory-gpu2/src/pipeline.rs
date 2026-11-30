//! Pipelines (session 2.7, small: may roll into 2.6 or 2.8): forked
//! `pipeline/*` (~90 % kept), `TablePlan` moved along, root signatures per
//! T2 (constants as raw views), a test-only constructor from a
//! `NativeProgram`. Pipelines are made at creation or on workers, never per
//! draw. Outward: the pipeline cache and `known` (`victory warm`).

//! **Owns** the pipeline table ([`PIPELINE`]) and the device slots of
//! [`fill_device`]. Root signatures (`root`) were forked in 2.0; their
//! changes for constants as raw views are T2's and 2.7's.

pub mod root_layout;

use std::path::PathBuf;
use std::sync::OnceLock;

use crate::families::child;
use crate::object::{OLD, PIPELINE as K_PIPELINE, Table};

/// The pipeline table (2.7).
pub(crate) static PIPELINE: Table<24> = Table(child::<K_PIPELINE, OLD, 24>());

/// The pipeline device slots: 10, 11, 62, 86 (graphics, compute, compute X,
/// stream). Today none.
pub(crate) const fn fill_device(f: [*const (); 160]) -> [*const (); 160] {
    f
}

/// A title pipeline object (its address).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PipelineRef(pub usize);

/// What list translation (2.8) needs of a pipeline: the host pipeline and
/// root signature (opaque handles, 2.7's) and its table plan (which root
/// parameters are tables, and how slots map; 2.7 moves `TablePlan` along).
#[derive(Debug)]
pub struct PipelineInfo {
    pub host: u32,
    pub root_signature: u32,
    pub compute: bool,
}

/// What `pipeline` is, once made (made at creation or on workers, never per
/// draw). shortcut: no pipelines yet (2.7).
pub fn info(pipeline: PipelineRef) -> Option<std::sync::Arc<PipelineInfo>> {
    let _ = pipeline;
    None
}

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

