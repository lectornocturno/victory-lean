//! Textures (session 2.5, with [`crate::resource`]): host-texture making and
//! the room policy, the state model, uploads, depth and colour twins.
//!
//! Design (`docs/PHASE2-PLAN.md` section 2, "Textures"; risk 3 of section 5,
//! the likeliest place for a redesign):
//! - State follows the title's own barriers, plus the line's stitch at
//!   submission, from each list's entry and exit states
//!   (`list::Translated::entry`/`exit`, keyed by [`Subresource`]).
//! - Uploads are triggered by **dirty pages of live texture memory**: the
//!   texture module subscribes to the harvest (`memory::DirtySubscriber`) and
//!   records uploads on the harvest workers, not on the submit thread and
//!   not by draws walking tables.
//! - Card memory used by textures must not exceed the old core's on the same
//!   run (ledger entry until 2.9 can measure it). Textures already fill the
//!   card to their line in the city (digest section 4).

/// One subresource of a resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Subresource {
    pub resource: crate::resource::ResourceRef,
    pub index: u32,
}

/// A subresource's state as the title's barriers left it (the host's
/// resource state bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureState(pub u32);

/// The upload trigger: subscribed to the harvest at device creation.
/// shortcut: no textures yet (2.5); it adds no work.
pub(crate) struct UploadTrigger;

impl crate::memory::DirtySubscriber for UploadTrigger {
    fn dirty(&self, epoch: crate::memory::HarvestEpoch, runs: &[crate::memory::PageRun], into: &mut crate::memory::CardWork) {
        let _ = (epoch, runs, into);
    }
}

/// A title texture's host copy and the state it is in, for a present to
/// show. shortcut: no host textures yet (2.5), so presents show black.
#[cfg(windows)]
pub(crate) fn presentable(
    resource: crate::resource::ResourceRef,
) -> Option<(windows::Win32::Graphics::Direct3D12::ID3D12Resource, u32)> {
    let _ = resource;
    None
}
