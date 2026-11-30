//! The bench surface: what the title-capture player (`victory tplay`,
//! `apps/victory/src/tplay/play.rs`) needs from a core beyond the title's
//! own calls. Both cores offer these names with these signatures; the
//! facade (`victory-hle::gpu::bench`) re-exports one set or the other, and
//! the player reaches them through `victory_hle::*` in diagnostics builds.
//!
//! | Function | The player uses it to | New core |
//! |---|---|---|
//! | [`settle`] | drain what was submitted and let the card finish before a present is played; `true` if the card went idle | 2.3 (line) |
//! | [`translator_idle`] | wait until every handed-over list call is translated | 2.8 (lists) |
//! | [`submit_progress`] | watch for a stall: (jobs put in the line, jobs begun) | 2.3 |
//! | [`take_presents`] | get every presented frame read back: `(frame, width, height, format, row pitch, bytes)` | 2.3 (present) |
//! | [`view_faults`] | count (table entries a shader used that held no view, constant views refused for alignment) | 2.6 |
//! | [`wait_for_every_pipeline`] | wait until pipelines being made are made | 2.7 |
//! | [`preload_texture`] | put a captured texture's subresource straight onto the card copy | 2.5 |
//! | [`read_texture`] | read a texture's subresource back: (row pitch, width, height, bytes) | 2.5 |
//! | [`card_texture_stats`] | the card copy of a texture: (format, width, height, bytes, generation) | 2.5 |
//! | [`waitlog_note`] | put a line of its own in the wait log | 2.3 |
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
pub fn take_presents(hook: PresentHook) {
    let _ = PRESENT_HOOK.set(hook);
}

/// What was submitted drained and the card let finish; whether it went idle.
/// shortcut: nothing is ever submitted yet (2.3), so always idle.
pub fn settle() -> bool {
    true
}

/// Whether every list call handed to translation is translated.
/// shortcut: no translation yet (2.8), so always idle.
pub fn translator_idle() -> bool {
    true
}

/// (jobs put in the submission line, jobs begun). shortcut: no line yet (2.3).
pub fn submit_progress() -> (u64, u64) {
    (0, 0)
}

/// (table entries a shader used that held no view, constant buffer views
/// refused for their alignment) since the start. shortcut: no descriptors
/// yet (2.6).
pub fn view_faults() -> (u64, u64) {
    (0, 0)
}

/// Waits until every pipeline being made is made. shortcut: none are (2.7).
pub fn wait_for_every_pipeline() {}

/// Puts a captured texture subresource onto the card copy of `resource`.
/// shortcut: no textures yet (2.5).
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
    let _ = (resource, level, slice, plane, row_bytes, rows, depth, data);
    Err("new core: textures not written yet (session 2.5)".into())
}

/// Reads a texture subresource back: (row pitch, width, height, bytes).
/// shortcut: no textures yet (2.5).
pub fn read_texture(resource: usize, level: u32, slice: u32, plane: u32) -> Result<(usize, u32, u32, Vec<u8>), String> {
    let _ = (resource, level, slice, plane);
    Err("new core: textures not written yet (session 2.5)".into())
}

/// The card copy of a texture: (format, width, height, bytes, generation).
/// shortcut: no textures yet (2.5).
pub fn card_texture_stats(resource: usize) -> Option<(u32, u32, u32, u64, u64)> {
    let _ = resource;
    None
}

/// A line of the caller's in the wait log. shortcut: no wait log yet (2.3);
/// it goes to the debug log.
pub fn waitlog_note(what: &str) {
    tracing::debug!(target: "waitlog", "{what}");
}
