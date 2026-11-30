//! The bench surface: what the title-capture player (`victory tplay`,
//! `apps/victory/src/tplay/play.rs`) needs from a core beyond the title's
//! own calls. Both cores offer these names with these signatures; the
//! facade (`victory-hle::gpu::bench`) re-exports one set or the other, and
//! the player reaches them through `victory_hle::*` in diagnostics builds.
//!
//! | Function | The player uses it to | New core |
//! |---|---|---|
//! | [`settle`] | drain what was submitted and let the card finish before a present is played; `true` if the card went idle | 2.3 (done) |
//! | [`translator_idle`] | wait until every handed-over list call is translated | 2.3 (skeleton), 2.8 |
//! | [`submit_progress`] | watch for a stall: (entries put in the line, entries sent) | 2.3 (done) |
//! | [`take_presents`] | get every presented frame read back: `(frame, width, height, format, row pitch, bytes)` | 2.8 (first frame) |
//! | [`view_faults`] | count (slots left null for want of mirrored memory, constant views refused for alignment) | 2.6 (done) |
//! | [`wait_for_every_pipeline`] | wait until pipelines being made are made | 2.7 |
//! | [`preload_texture`] | put a captured texture's subresource straight onto the card copy | 2.5 (done) |
//! | [`read_texture`] | read a texture's subresource back: (row pitch, width, height, bytes) | 2.5 (done) |
//! | [`card_texture_stats`] | the card copy of a texture: (format, width, height, bytes, generation) | 2.5 (done) |
//! | [`waitlog_note`] | put a line of its own in the wait log (the debug log on the new core) | 2.3 (done) |
//!
//! Plus, outward already: `resource::use_allocator` (the player's own
//! resource memory), the `title_memory_*` notifications, `console` and
//! `dxgi::set_display_size`.
//!
//! Until their session writes them these are stand-ins that report "nothing
//! pending" (so the player does not hang on a core that holds no work) and
//! refuse texture access with a reason.

/// The player's present hook: frame number, width, height, format, row
/// pitch, bytes (the old core's `capture::PresentHook`).
pub type PresentHook = fn(u64, u32, u32, u32, usize, &[u8]);
static PRESENT_HOOK: std::sync::OnceLock<PresentHook> = std::sync::OnceLock::new();

/// The hook [`take_presents`] set, for the present path (2.3).
#[allow(dead_code)]
pub(crate) fn present_hook() -> Option<PresentHook> {
    PRESENT_HOOK.get().copied()
}

/// Every presented frame read back and handed to `hook`.
/// shortcut: the hook is kept but presents are not read back yet (frames
/// are black until 2.8; the read back comes with the first frame).
pub fn take_presents(hook: PresentHook) {
    let _ = PRESENT_HOOK.set(hook);
}

/// What was submitted drained and the card let finish; whether it went idle
/// (within 10 s).
pub fn settle() -> bool {
    crate::line::order::settle(std::time::Duration::from_secs(10))
}

/// Whether every list recording handed to translation is translated.
pub fn translator_idle() -> bool {
    crate::list::skeleton::idle()
}

/// (entries put in the submission line, entries sent).
pub fn submit_progress() -> (u64, u64) {
    crate::line::order::progress()
}

/// (slots left null because their memory is not in the mirror, constant
/// buffer views refused for their alignment: none on the new core).
pub fn view_faults() -> (u64, u64) {
    crate::descriptor::view_faults()
}

/// Every draw waits for its pipeline to be made (the player: frames do not
/// depend on how fast pipelines compile), and the pipeline cache saved at
/// the play's end waits for the workers to finish what is queued.
pub fn wait_for_every_pipeline() {
    crate::pipeline::wait_for_every_pipeline();
}

/// Puts a captured texture subresource onto the card copy of `resource`
/// (rows of `row_bytes`, `rows` per depth slice, `depth` slices).
#[allow(clippy::too_many_arguments)]
pub fn preload_texture(
    resource: usize,
    level: u32,
    slice: u32,
    plane: u32,
    row_bytes: usize,
    rows: u32,
    depth: u32,
    data: &[u8],
) -> Result<(), String> {
    #[cfg(windows)]
    {
        crate::texture::preload_texture(resource, level, slice, plane, row_bytes, rows, depth, data)
    }
    #[cfg(not(windows))]
    {
        let _ = (resource, level, slice, plane, row_bytes, rows, depth, data);
        Err("new core: textures need the host GPU".into())
    }
}

/// Reads a texture subresource back: (row pitch, width, height, bytes).
pub fn read_texture(resource: usize, level: u32, slice: u32, plane: u32) -> Result<(usize, u32, u32, Vec<u8>), String> {
    #[cfg(windows)]
    {
        crate::texture::read_texture(resource, level, slice, plane)
    }
    #[cfg(not(windows))]
    {
        let _ = (resource, level, slice, plane);
        Err("new core: textures need the host GPU".into())
    }
}

/// The card copy of a texture: (format, width, height, bytes, generation).
pub fn card_texture_stats(resource: usize) -> Option<(u32, u32, u32, u64, u64)> {
    #[cfg(windows)]
    {
        crate::texture::card_texture_stats(resource)
    }
    #[cfg(not(windows))]
    {
        let _ = resource;
        None
    }
}

/// A line of the caller's in the wait log. The new core keeps no wait log
/// (the budget line and the stuck-wait warnings stand for it); the note goes
/// to the debug log.
pub fn waitlog_note(what: &str) {
    tracing::debug!(target: "waitlog", "{what}");
}
