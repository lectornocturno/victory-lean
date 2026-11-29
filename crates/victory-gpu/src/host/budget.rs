//! What is left of the frame budget's card side: no capture is ever made.
//! LEAN-SWEEP: the callers in other modules are inlined by a later pass.

use windows::Win32::Graphics::Direct3D12::*;

/// Never: no capture runs. LEAN-SWEEP
#[inline(always)]
pub(crate) fn counting() -> bool {
    false
}

/// A target set in one word: width, height, colour targets, a depth target,
/// the format (DXGI number) of the first colour target or else of the depth.
pub(crate) fn signature(width: u64, height: u32, colours: usize, depth: bool, format: u32) -> u64 {
    (width.min(0xffff)) | u64::from(height.min(0xffff)) << 16 | (colours.min(15) as u64) << 32 | u64::from(depth) << 36
        | u64::from(format.min(0xff)) << 40
}

/// The size of mip `mip` of `resource`, and its format.
pub(crate) fn size_of(resource: &ID3D12Resource, mip: u32) -> (u64, u32, u32) {
    // SAFETY: a plain query.
    let desc = unsafe { resource.GetDesc() };
    ((desc.Width >> mip).max(1), (desc.Height >> mip).max(1), desc.Format.0 as u32)
}
