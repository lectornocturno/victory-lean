//! Textures (session 2.5, with [`crate::resource`]): host-texture making and
//! the room policy, the state model, uploads, depth and colour twins.
//!
//! Design (`docs/PHASE2-PLAN.md` section 2, "Textures"; risk 3 of section 5,
//! the likeliest place for a redesign):
//! - State follows the title's own barriers, plus a stitch at submission
//!   (the line's; 2.3).
//! - Uploads are triggered by **dirty pages of live texture memory**
//!   ([`textures_touched`] over the harvest's runs), not by draws walking
//!   tables.
//! - Card memory used by textures must not exceed the old core's on the same
//!   run (ledger entry until 2.9 can measure it). Textures already fill the
//!   card to their line in the city (digest section 4).
//!
//! What it hands out: [`TextureState`] (the stitch reads it) and
//! [`textures_touched`] (the line asks it which textures a harvest dirtied).

/// A texture subresource's state as the title's barriers left it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureState(pub u32);

/// The live textures whose memory the runs touch (they upload before the
/// batch). shortcut: no textures yet (2.5).
pub fn textures_touched(runs: &[crate::memory::PageRun]) -> Vec<crate::resource::ResourceRef> {
    let _ = runs;
    Vec::new()
}
