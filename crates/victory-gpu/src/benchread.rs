//! Bench only (the title-capture player's look at a played frame): what a
//! card-written texture's host copy holds, as counts.

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

use crate::object::This;

/// Subresource 0 of title texture `resource` that the card writes (render
/// target, depth, unordered access): format, width, height, bytes that are
/// not zero, bytes. `None` for other resources or a failed read-back.
pub fn card_texture_stats(resource: usize) -> Option<(u32, u32, u32, u64, u64)> {
    let this = resource as This;
    if !crate::resource::is_resource(this) {
        return None;
    }
    let (format, copy) = crate::resource::tcapture_card_texture(this)?;
    let host = crate::host::host()?;
    // SAFETY: a live texture.
    let desc = unsafe { copy.texture.GetDesc() };
    if desc.SampleDesc.Count > 1 {
        return None;
    }
    let mut layout = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let (mut rows, mut row, mut total) = (0u32, 0u64, 0u64);
    // SAFETY: outputs for one subresource.
    unsafe { host.device.GetCopyableFootprints(&desc, 0, 1, 0, Some(&mut layout), Some(&mut rows), Some(&mut row), Some(&mut total)) };
    if total == 0 || total == u64::MAX {
        return None;
    }
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
    let bdesc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: total,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut rb: Option<ID3D12Resource> = None;
    // SAFETY: plain creation.
    unsafe { host.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &bdesc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut rb) }.ok()?;
    let rb = rb?;
    let list = host.new_list().ok()?;
    const COPY_SOURCE: u32 = 0x800;
    list.transition(this, COPY_SOURCE);
    let loc = |r: &ID3D12Resource, sub: Option<u32>| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer; the location never releases it.
        pResource: unsafe { std::mem::transmute_copy(r) },
        Type: if sub.is_some() { D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX } else { D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT },
        Anonymous: match sub {
            Some(s) => D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: s },
            None => D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: layout },
        },
    };
    // SAFETY: a live texture and buffer; the footprint is the runtime's.
    unsafe { list.list.CopyTextureRegion(&loc(&rb, None), 0, 0, 0, &loc(&copy.texture, Some(0)), None) };
    list.close();
    host.execute(&[&list]);
    let mut data = std::ptr::null_mut();
    // SAFETY: the copy ran (execute waits); the buffer spans `total` bytes.
    let (nonzero, bytes) = unsafe {
        rb.Map(0, None, Some(&mut data)).ok()?;
        let all = std::slice::from_raw_parts(data.cast::<u8>(), total as usize);
        let mut nz = 0u64;
        let mut n = 0u64;
        for y in 0..rows as usize {
            let line = &all[layout.Offset as usize + y * layout.Footprint.RowPitch as usize..][..row as usize];
            nz += line.iter().filter(|&&b| b != 0).count() as u64;
            n += row;
        }
        rb.Unmap(0, None);
        (nz, n)
    };
    Some((format, desc.Width as u32, desc.Height, nonzero, bytes))
}
