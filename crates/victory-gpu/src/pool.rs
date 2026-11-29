//! LEAN-SWEEP: what other partitions still call of the blocks textures and
//! their staging buffers were cut from. Every texture and staging buffer is
//! an allocation of its own: nothing is pooled.

use windows::Win32::Graphics::Direct3D12::*;

/// Whether textures are cut from blocks: never.
pub(crate) fn on() -> bool {
    false
}

/// Bytes of the texture blocks no texture holds: none.
pub(crate) fn texture_room() -> u64 {
    0
}

/// Part of a block of upload memory: never made.
pub(crate) struct StagingPiece(());

/// Upload memory from a block: never (`None`: not pooled).
pub(crate) fn staging(_host: &crate::host::Host, _bytes: u64) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8)> {
    None
}

/// Whether `texture` was made in a block in the last second: never.
pub(crate) fn fresh(_texture: &ID3D12Resource) -> bool {
    false
}

/// A texture in a block: never (`None`: not pooled).
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture(
    _device: &ID3D12Device,
    _desc: *const D3D12_RESOURCE_DESC,
    _state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    None
}
