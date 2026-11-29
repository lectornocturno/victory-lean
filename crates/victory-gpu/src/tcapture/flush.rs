//! Milestone 3: what the card produced in earlier frames, taken from the old
//! core's host copies into the start image ("Why a flush" in
//! `docs/title-capture.md`), and the bench-only call that puts a texture's
//! texels back into a host copy ([`preload_texture`]).
//!
//! What is taken (complete rather than clever):
//! - Buffers: every host copy the card may have written and that is not
//!   title memory in place (copies shaders were declared to write, and the
//!   copies programs reach by address, whose stores never come back). The
//!   line was drained and the card settled before, so declared writes have
//!   landed in title memory already; what still differs from title memory
//!   is stored, page by page, as memory chunks of origin
//!   [`super::read::ORIGIN_FLUSH`] after the others.
//! - Textures: every title texture the old core never fills from title
//!   memory (render target, depth, unordered access: what only the card
//!   writes) that has a host copy: each subresource's texels, linear, rows
//!   packed ([`super::read::C_TEXTURE`]). Textures the title fills are
//!   filled again from title memory by any core, so they are not taken.

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

use super::mem::{ImageFile, Model, O_DESCRIPTOR_HEAP, O_RESOURCE};
use crate::object::This;

const K4: u64 = 4096;

/// What the flush added.
#[derive(Default, Clone, Copy, Debug)]
pub(super) struct FlushStats {
    /// Copies looked at, pages stored, bytes compared.
    pub(super) buffers: u64,
    pub(super) buffer_pages: u64,
    pub(super) buffer_bytes: u64,
    pub(super) textures: u64,
    pub(super) texture_bytes: u64,
    /// Textures that could not be read back (multisampled, failures).
    pub(super) skipped: u64,
    /// Pages of copies in the PC's memory that differ from title memory
    /// (stale or written: not told apart, not stored); dwords the card wrote
    /// in descriptor heap pages (not stored: descriptors are slots).
    pub(super) stale_pages: u64,
    pub(super) heap_card_dwords: u64,
    pub(super) us: u64,
}

fn readback(device: &ID3D12Device, len: u64, upload: bool) -> Option<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: if upload { D3D12_HEAP_TYPE_UPLOAD } else { D3D12_HEAP_TYPE_READBACK },
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: len.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    let state = if upload { D3D12_RESOURCE_STATE_GENERIC_READ } else { D3D12_RESOURCE_STATE_COPY_DEST };
    // SAFETY: plain creation.
    unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut buffer) }.ok()?;
    buffer
}

/// Runs `record` in a list of ours and waits for it.
fn run(record: impl FnOnce(&crate::host::HostList)) -> bool {
    let Some(host) = crate::host::host() else { return false };
    let Ok(list) = host.new_list() else { return false };
    record(&list);
    list.close();
    host.execute(&[&list]);
    true
}

/// The bytes of a mapped buffer.
fn mapped<T>(buffer: &ID3D12Resource, len: usize, f: impl FnOnce(&[u8]) -> T) -> Option<T> {
    let mut data = std::ptr::null_mut();
    // SAFETY: a readback buffer of at least `len` bytes, its copy done.
    unsafe {
        buffer.Map(0, None, Some(&mut data)).ok()?;
        let out = f(std::slice::from_raw_parts(data.cast::<u8>(), len));
        buffer.Unmap(0, None);
        Some(out)
    }
}

fn location(resource: &ID3D12Resource, sub: Option<u32>, footprint: Option<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer; the location never releases it.
        pResource: unsafe { std::mem::transmute_copy(resource) },
        Type: if footprint.is_some() {
            D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT
        } else {
            D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX
        },
        Anonymous: match footprint {
            Some(p) => D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: p },
            None => D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub.unwrap_or(0) },
        },
    }
}

/// Planes of a format (depth-stencil formats have two).
fn planes(format: i32) -> u32 {
    if matches!(format, 19..=22 | 44..=47) { 2 } else { 1 }
}

/// Footprints of subresources `first..first + n` of `desc`.
fn footprints(
    device: &ID3D12Device,
    desc: &D3D12_RESOURCE_DESC,
    first: u32,
    n: u32,
) -> (Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>, Vec<u32>, Vec<u64>, u64) {
    let mut layouts = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n as usize];
    let mut rows = vec![0u32; n as usize];
    let mut sizes = vec![0u64; n as usize];
    let mut total = 0u64;
    // SAFETY: outputs of `n` entries each.
    unsafe {
        device.GetCopyableFootprints(
            desc,
            first,
            n,
            0,
            Some(layouts.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            Some(sizes.as_mut_ptr()),
            Some(&mut total),
        )
    };
    (layouts, rows, sizes, total)
}

/// The card's bytes of a copy (`len` from its start).
fn copy_bytes(shadow: &crate::shadow::Shadow, len: u64) -> Option<Vec<u8>> {
    if let Some(data) = shadow.tcapture_mapped() {
        let mut b = vec![0u8; len as usize];
        // SAFETY: a copy that fails instead of faulting, from the copy's
        // mapping of at least `len` bytes.
        return unsafe { crate::safecopy::copy(b.as_mut_ptr(), data, len as usize) }.then_some(b);
    }
    let host = crate::host::host()?;
    let rb = readback(&host.device, len, false)?;
    let ok = run(|list| {
        // SAFETY: both live; offsets inside both.
        unsafe { list.list.CopyBufferRegion(&rb, 0, &shadow.buffer, 0, len) };
    });
    if !ok {
        return None;
    }
    mapped(&rb, len as usize, <[u8]>::to_vec)
}

/// Writes the flush into the image (see the module's comment).
pub(super) fn write(f: &mut ImageFile, model: &Model) -> std::io::Result<FlushStats> {
    let began = std::time::Instant::now();
    let mut st = FlushStats::default();
    if crate::host::host().is_none() {
        return Ok(st);
    }
    // Descriptor memory travels as slots only: pages holding any of it are
    // never flushed.
    let heaps: Vec<_> =
        model.objects.iter().filter(|(_, k)| **k == O_DESCRIPTOR_HEAP).map(|(&o, _)| super::mem::heap_info(o)).collect();
    let heap_pages = super::mem::heap_pages(&heaps);
    // Buffers: what the card wrote and title memory does not have yet. Only
    // a copy in the card's memory says what that is: its card side against
    // its CPU side (what the card side was last known to hold), leaving out
    // what the CPU side has newer. A copy in the PC's memory differs from
    // title memory also where it is only stale (ranges not refreshed since
    // the title wrote them): those are counted, never stored.
    let mut log: Vec<(u64, u64, bool, bool, u64, u64, bool)> = Vec::new();
    for shadow in crate::shadow::tcapture_card_written() {
        let (start, len) = shadow.span();
        let len = len.min(shadow.width());
        if len == 0 {
            continue;
        }
        st.buffers += 1;
        let Some(card) = copy_bytes(&shadow, len) else {
            st.skipped += 1;
            continue;
        };
        st.buffer_bytes += len;
        let reference = shadow.tcapture_card_reference().and_then(|(data, dirty)| {
            let mut b = vec![0u8; len as usize];
            // SAFETY: a copy that fails instead of faulting, from the CPU
            // side's mapping of at least `len` bytes.
            unsafe { crate::safecopy::copy(b.as_mut_ptr(), data, len as usize) }.then_some((b, dirty))
        });
        let in_heap = super::mem::overlaps(&heap_pages, start, start + len);
        let (first, end) = (start / K4 * K4, (start + len).next_multiple_of(K4));
        let mut run: Option<(u64, Vec<u8>)> = None;
        let flush_run = |run: &mut Option<(u64, Vec<u8>)>, f: &mut ImageFile, st: &mut FlushStats| -> std::io::Result<()> {
            if let Some((at, bytes)) = run.take() {
                let pages = (bytes.len() as u64 / K4) as u32;
                let mut bitmap = vec![0xffu8; (pages as usize).div_ceil(8)];
                if pages % 8 != 0 {
                    *bitmap.last_mut().unwrap() = (1u8 << (pages % 8)) - 1;
                }
                let mut body = Vec::with_capacity(13 + bitmap.len() + bytes.len());
                body.extend_from_slice(&at.to_le_bytes());
                body.extend_from_slice(&pages.to_le_bytes());
                body.push(super::read::ORIGIN_FLUSH);
                body.extend_from_slice(&bitmap);
                body.extend_from_slice(&bytes);
                f.chunk(super::read::C_MEMORY, &body)?;
                st.buffer_pages += u64::from(pages);
            }
            Ok(())
        };
        let (mut differ, mut wrote) = (0u64, 0u64);
        let mut page = vec![0u8; K4 as usize];
        let mut p = first;
        while p < end {
            // SAFETY: a copy that fails instead of faulting.
            let readable = unsafe { crate::safecopy::copy(page.as_mut_ptr(), p as *const u8, K4 as usize) };
            let (from, to) = (p.max(start), (p + K4).min(start + len));
            let (a, b) = ((from - start) as usize, (to - start) as usize);
            let ours = &card[a..b];
            let heap_page = super::mem::overlaps(&heap_pages, p, p + K4);
            let mut store = false;
            if readable && page[(from - p) as usize..(to - p) as usize] != *ours {
                differ += 1;
                if let Some((was, dirty)) = &reference {
                    // The dwords the card changed, not newer on the CPU side.
                    let mut changed = false;
                    let mut o = a & !3;
                    while o < b {
                        let e = (o + 4).min(b);
                        let o0 = o.max(a);
                        if card[o0..e] != was[o0..e] && !dirty.iter().any(|d| d.0 < e && o0 < d.1) {
                            changed = true;
                            if heap_page {
                                st.heap_card_dwords += 1;
                            } else {
                                let at = (start + o0 as u64 - p) as usize;
                                page[at..at + (e - o0)].copy_from_slice(&card[o0..e]);
                            }
                        }
                        o += 4;
                    }
                    store = changed && !heap_page;
                    wrote += u64::from(changed);
                } else {
                    st.stale_pages += 1;
                }
            }
            if store {
                match &mut run {
                    Some((at, bytes)) if *at + bytes.len() as u64 == p => bytes.extend_from_slice(&page),
                    _ => {
                        flush_run(&mut run, f, &mut st)?;
                        run = Some((p, page.clone()));
                    }
                }
            } else {
                flush_run(&mut run, f, &mut st)?;
            }
            p += K4;
        }
        flush_run(&mut run, f, &mut st)?;
        if differ > 0 {
            log.push((start, len, reference.is_some(), shadow.tcapture_window(), differ, wrote, in_heap));
        }
    }
    log.sort_by(|x, y| y.4.cmp(&x.4));
    for (start, len, carded, window, differ, wrote, in_heap) in log.iter().take(12) {
        tracing::info!(
            start = format_args!("{start:#x}"),
            len,
            carded,
            by_address = window,
            pages_differing_from_title = differ,
            pages_card_wrote = wrote,
            over_descriptor_heap = in_heap,
            "title capture flush: a copy that differs from title memory"
        );
    }
    // Textures the card writes.
    let objects: Vec<u64> = model.objects.iter().filter(|(_, k)| **k == O_RESOURCE).map(|(&o, _)| o).collect();
    for object in objects {
        let Some((format, copy)) = crate::resource::tcapture_card_texture(object as This) else { continue };
        match texture(f, object, format, &copy) {
            Ok(Some(bytes)) => {
                st.textures += 1;
                st.texture_bytes += bytes;
            }
            Ok(None) => st.skipped += 1,
            Err(e) => return Err(e),
        }
    }
    st.us = began.elapsed().as_micros() as u64;
    Ok(st)
}

/// One texture's chunk; its texel bytes, `None` if it cannot be read back.
fn texture(
    f: &mut ImageFile,
    object: u64,
    format: u32,
    copy: &crate::resource::HostTexture,
) -> std::io::Result<Option<u64>> {
    let Some(host) = crate::host::host() else { return Ok(None) };
    // SAFETY: a live texture.
    let desc = unsafe { copy.texture.GetDesc() };
    if desc.SampleDesc.Count > 1 {
        return Ok(None);
    }
    let mips = u32::from(desc.MipLevels.max(1));
    let array = if desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(desc.DepthOrArraySize) };
    let n = mips * array * planes(desc.Format.0);
    let (layouts, rows, sizes, total) = footprints(&host.device, &desc, 0, n);
    if total == 0 || total == u64::MAX {
        return Ok(None);
    }
    let Some(rb) = readback(&host.device, total, false) else { return Ok(None) };
    let ok = run(|list| {
        const COPY_SOURCE: u32 = 0x800;
        list.transition(object as This, COPY_SOURCE);
        for (i, l) in layouts.iter().enumerate() {
            let dst = location(&rb, None, Some(*l));
            let src = location(&copy.texture, Some(i as u32), None);
            // SAFETY: a live texture and buffer; the footprint is the runtime's.
            unsafe { list.list.CopyTextureRegion(&dst, 0, 0, 0, &src, None) };
        }
    });
    if !ok {
        return Ok(None);
    }
    let Some(packed) = mapped(&rb, total as usize, |all| {
        let mut table = Vec::new();
        let mut data = Vec::new();
        for (i, l) in layouts.iter().enumerate() {
            let i32_ = i as u32;
            let (mip, slice, plane) = (i32_ % mips, (i32_ / mips) % array, i32_ / (mips * array));
            let fp = l.Footprint;
            let row = sizes[i] as usize;
            let before = data.len();
            for z in 0..fp.Depth as usize {
                for y in 0..rows[i] as usize {
                    let at = l.Offset as usize + (z * rows[i] as usize + y) * fp.RowPitch as usize;
                    data.extend_from_slice(&all[at..at + row]);
                }
            }
            for v in [copy.base + mip, slice, plane, fp.Width, fp.Height, fp.Depth, row as u32, rows[i], 0] {
                table.extend_from_slice(&v.to_le_bytes());
            }
            table.extend_from_slice(&((data.len() - before) as u64).to_le_bytes());
        }
        (table, data)
    }) else {
        return Ok(None);
    };
    let (table, data) = packed;
    let mut body = Vec::with_capacity(48 + table.len() + data.len());
    body.extend_from_slice(&object.to_le_bytes());
    body.extend_from_slice(&format.to_le_bytes());
    body.extend_from_slice(&(desc.Format.0 as u32).to_le_bytes());
    body.extend_from_slice(&(desc.Dimension.0 as u32).to_le_bytes());
    body.extend_from_slice(&desc.Width.to_le_bytes());
    body.extend_from_slice(&desc.Height.to_le_bytes());
    body.extend_from_slice(&u32::from(desc.DepthOrArraySize).to_le_bytes());
    body.extend_from_slice(&mips.to_le_bytes());
    body.extend_from_slice(&copy.base.to_le_bytes());
    body.extend_from_slice(&n.to_le_bytes());
    body.extend_from_slice(&table);
    body.extend_from_slice(&data);
    f.chunk(super::read::C_TEXTURE, &body)?;
    Ok(Some(data.len() as u64))
}

/// Bench only (the title-side capture's player): fills subresource (`level`
/// as the title counts it, `slice`, `plane`) of title texture `resource`'s
/// host copy with linear texels, `row_bytes` per row, `rows` rows per depth
/// slice, `depth` slices (as in [`super::read::TextureSub`]). The host copy
/// is made if it is not there. Waits until the copy has run.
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
    let host = crate::host::host().ok_or("no host device")?;
    let copy = crate::resource::host_copy(resource as This).ok_or("no host copy (a buffer, or refused)")?;
    // SAFETY: a live texture.
    let desc = unsafe { copy.texture.GetDesc() };
    let mips = u32::from(desc.MipLevels.max(1));
    let array = if desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(desc.DepthOrArraySize) };
    let mip = level.checked_sub(copy.base).filter(|&m| m < mips).ok_or("level not in the host copy")?;
    if slice >= array || plane >= planes(desc.Format.0) {
        return Err("slice or plane out of range".into());
    }
    let sub = mip + slice * mips + plane * mips * array;
    let (layouts, frows, sizes, total) = footprints(&host.device, &desc, sub, 1);
    let l = layouts[0];
    let row = sizes[0] as usize;
    let n_rows = frows[0].min(rows) as usize;
    let n_depth = l.Footprint.Depth.min(depth) as usize;
    let take = row.min(row_bytes);
    if data.len() < n_depth * rows as usize * row_bytes {
        return Err("texels shorter than rows say".into());
    }
    let upload = readback(&host.device, total, true).ok_or("no upload buffer")?;
    let mut p = std::ptr::null_mut();
    // SAFETY: an upload buffer of `total` bytes; rows written inside it.
    unsafe {
        upload.Map(0, None, Some(&mut p)).map_err(|e| e.to_string())?;
        let base = p.cast::<u8>();
        for z in 0..n_depth {
            for y in 0..n_rows {
                let from = (z * rows as usize + y) * row_bytes;
                let to = l.Offset as usize + (z * frows[0] as usize + y) * l.Footprint.RowPitch as usize;
                std::ptr::copy_nonoverlapping(data.as_ptr().add(from), base.add(to), take);
            }
        }
        upload.Unmap(0, None);
    }
    let ok = run(|list| {
        const COPY_DEST: u32 = 0x400;
        list.transition(resource as This, COPY_DEST);
        let dst = location(&copy.texture, Some(sub), None);
        let src = location(&upload, None, Some(l));
        // SAFETY: a live texture and buffer; the footprint is the runtime's.
        unsafe { list.list.CopyTextureRegion(&dst, 0, 0, 0, &src, None) };
    });
    if ok { Ok(()) } else { Err("no list".into()) }
}

/// Bench only (the title-side capture's player): the linear texels of
/// subresource (`level` as the title counts it, `slice`, `plane`) of title
/// texture `resource`'s host copy as they are once what was submitted has
/// run, rows packed (bytes per row, rows per depth slice, depth slices,
/// texels): what [`preload_texture`] takes. To compare a play's targets
/// with a start image's.
pub fn read_texture(resource: usize, level: u32, slice: u32, plane: u32) -> Result<(usize, u32, u32, Vec<u8>), String> {
    let host = crate::host::host().ok_or("no host device")?;
    let copy = crate::resource::host_copy(resource as This).ok_or("no host copy (a buffer, or refused)")?;
    // SAFETY: a live texture.
    let desc = unsafe { copy.texture.GetDesc() };
    if desc.SampleDesc.Count > 1 {
        return Err("multisampled".into());
    }
    let mips = u32::from(desc.MipLevels.max(1));
    let array = if desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(desc.DepthOrArraySize) };
    let mip = level.checked_sub(copy.base).filter(|&m| m < mips).ok_or("level not in the host copy")?;
    if slice >= array || plane >= planes(desc.Format.0) {
        return Err("slice or plane out of range".into());
    }
    let sub = mip + slice * mips + plane * mips * array;
    let (layouts, rows, sizes, total) = footprints(&host.device, &desc, sub, 1);
    if total == 0 || total == u64::MAX {
        return Err("no footprint".into());
    }
    let l = layouts[0];
    let rb = readback(&host.device, total, false).ok_or("no readback buffer")?;
    let ok = run(|list| {
        const COPY_SOURCE: u32 = 0x800;
        list.transition(resource as This, COPY_SOURCE);
        let dst = location(&rb, None, Some(D3D12_PLACED_SUBRESOURCE_FOOTPRINT { Offset: 0, ..l }));
        let src = location(&copy.texture, Some(sub), None);
        // SAFETY: a live texture and buffer; the footprint is the runtime's.
        unsafe { list.list.CopyTextureRegion(&dst, 0, 0, 0, &src, None) };
    });
    if !ok {
        return Err("no list".into());
    }
    let row = sizes[0] as usize;
    let fp = l.Footprint;
    mapped(&rb, total as usize, |all| {
        let mut data = Vec::with_capacity(row * rows[0] as usize * fp.Depth as usize);
        for z in 0..fp.Depth as usize {
            for y in 0..rows[0] as usize {
                let at = (z * rows[0] as usize + y) * fp.RowPitch as usize;
                data.extend_from_slice(&all[at..at + row]);
            }
        }
        (row, rows[0], fp.Depth, data)
    })
    .ok_or_else(|| "readback not mapped".into())
}
