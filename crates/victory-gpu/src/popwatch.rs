//! Diagnostics: textures that pop (`VICTORY_POP_WATCH`): cut, never set in the best build. What is left answers as
//! with the variable unset. // LEAN-SWEEP

use windows::Win32::Graphics::Direct3D12::*;

/// A frame on its way back: never made. // LEAN-SWEEP
pub(crate) struct Taken;

/// No frame is watched. // LEAN-SWEEP
pub(crate) fn take(_device: &ID3D12Device, _list: &ID3D12GraphicsCommandList, _texture: &ID3D12Resource) -> Option<Taken> {
    None
}

/// Never reached. // LEAN-SWEEP
pub(crate) fn sent(_taken: Taken, _flown: u64, _frame: u64) {}
