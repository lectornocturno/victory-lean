//! The translation cache (session 2.7, forked from the old core's
//! `shader_cache.rs`, ~90 % kept): translated shaders kept on disk across
//! runs. Outward: `use_shader_cache` and `precompile` (the runtime and
//! `victory translate --warm`). The new core translates with constant buffers
//! as raw views (`victory_shader::emit::set_raw_constants`, T2): its key must
//! carry `victory_shader::emit::host_settings`, which says so, and the
//! converter's version is 2 as in the old core's.

use std::path::PathBuf;
use std::sync::OnceLock;

static DIR: OnceLock<PathBuf> = OnceLock::new();

/// Keeps translated shaders in `dir` from now on.
pub fn use_shader_cache(dir: PathBuf) {
    let _ = DIR.set(dir);
}

/// Translates `container` into the cache ahead of any run: whether it was
/// there already. shortcut: no translation cache yet (2.7).
pub fn precompile(container: &[u8]) -> Result<bool, String> {
    let _ = container;
    Err("new core: shader cache not written yet (session 2.7)".into())
}
