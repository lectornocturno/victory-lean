//! C5: copies between a texture and a buffer's placed footprint, with the buffer a tile-bound reserved
//! buffer as the new core's mirror is, at the title's own offsets and pitches: aligned as D3D12 asks
//! (offset on 512, pitch on 256) and not (offset and pitch on the element only, which the host takes
//! when it says `UnrestrictedBufferTextureCopyPitchSupported`).
//!
//! Each case runs both ways, with the mirror's own barriers (enhanced, buffer: all work, then the
//! copy, then all work):
//! - **back** (texture → buffer): the buffer's span is filled with a sentinel, the texture with a
//!   pattern; after the copy every texel is at its pitched place and every other byte of the span
//!   (row ends, around it) still holds the sentinel;
//! - **up** (buffer → texture): the footprint holds a pattern, the texture a sentinel; after the
//!   copy the texture holds the pattern where the copy wrote and the sentinel elsewhere.
//!
//! The cases include the shapes the exposure reads back (5x1 and 1x1 RGBA32F), a box and a corner
//! other than the origin. No title data.

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use super::{LIMIT, Options, pattern};
use crate::Report;
use crate::gpu::{Bind, Gpu, R, TILE, err, transition};

#[derive(Clone, Copy, Debug)]
struct Case {
    name: &'static str,
    format: DXGI_FORMAT,
    element: u32,
    width: u32,
    height: u32,
    pitch: u32,
    /// The footprint's offset from a 64 KiB boundary of the buffer.
    offset: u64,
    /// A box (left, top, right, bottom) on the source, and the corner on the destination.
    boxed: Option<[u32; 4]>,
    corner: (u32, u32),
    /// Only within D3D12's own rules (512 / 256).
    aligned: bool,
}

const CASES: [Case; 8] = [
    Case { name: "5x1 RGBA32F, offset 512, pitch 256", format: DXGI_FORMAT_R32G32B32A32_FLOAT, element: 16, width: 5, height: 1, pitch: 256, offset: 512, boxed: None, corner: (0, 0), aligned: true },
    Case { name: "5x1 RGBA32F, offset 16, pitch 80", format: DXGI_FORMAT_R32G32B32A32_FLOAT, element: 16, width: 5, height: 1, pitch: 80, offset: 16, boxed: None, corner: (0, 0), aligned: false },
    Case { name: "1x1 RGBA32F, offset 1040, pitch 16", format: DXGI_FORMAT_R32G32B32A32_FLOAT, element: 16, width: 1, height: 1, pitch: 16, offset: 1040, boxed: None, corner: (0, 0), aligned: false },
    Case { name: "13x7 RGBA8, offset 0, pitch 256", format: DXGI_FORMAT_R8G8B8A8_UNORM, element: 4, width: 13, height: 7, pitch: 256, offset: 0, boxed: None, corner: (0, 0), aligned: true },
    Case { name: "13x7 RGBA8, offset 4, pitch 52", format: DXGI_FORMAT_R8G8B8A8_UNORM, element: 4, width: 13, height: 7, pitch: 52, offset: 4, boxed: None, corner: (0, 0), aligned: false },
    Case { name: "13x7 RGBA8, offset 64, pitch 64", format: DXGI_FORMAT_R8G8B8A8_UNORM, element: 4, width: 13, height: 7, pitch: 64, offset: 64, boxed: None, corner: (0, 0), aligned: false },
    Case { name: "8x4 RGBA32F, box 2..6 x 1..3 at corner 1,2, offset 32, pitch 160", format: DXGI_FORMAT_R32G32B32A32_FLOAT, element: 16, width: 8, height: 4, pitch: 160, offset: 32, boxed: Some([2, 1, 6, 3]), corner: (1, 2), aligned: false },
    Case { name: "13x7 RGBA8 across a 64 KiB tile, offset 65440, pitch 64", format: DXGI_FORMAT_R8G8B8A8_UNORM, element: 4, width: 13, height: 7, pitch: 64, offset: 65440, boxed: None, corner: (0, 0), aligned: false },
];

/// The span checked around a footprint, and where the footprints sit in the reserved buffer.
const AROUND: u64 = 4096;
const AT_TILE: u32 = 30_000;

pub fn run(gpu: &Gpu, _o: &Options) -> Report {
    let mut r = Report::new("footprints");
    if let Err(e) = body(gpu, &mut r) {
        r.check("ran", false, e);
    }
    r
}

fn body(gpu: &Gpu, r: &mut Report) -> R<()> {
    let mut o13 = D3D12_FEATURE_DATA_D3D12_OPTIONS13::default();
    // SAFETY: plain query.
    let asked = unsafe { gpu.dev.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS13, (&raw mut o13).cast(), size_of_val(&o13) as u32) };
    let unrestricted = asked.is_ok() && o13.UnrestrictedBufferTextureCopyPitchSupported.as_bool();
    r.say(format!("record: UnrestrictedBufferTextureCopyPitchSupported {unrestricted} (asked: {})", asked.is_ok()));
    let heap = gpu.card_heap(4 * TILE)?;
    let m = gpu.reserved(4 << 30)?;
    gpu.map_tiles(&m, &heap, &[Bind { at: AT_TILE, heap_tile: 0, count: 4 }]);
    let base = u64::from(AT_TILE) * TILE + TILE;
    for (k, c) in CASES.iter().enumerate() {
        if !c.aligned && !unrestricted {
            r.say(format!("record: {}: not run (the host does not copy with unrestricted pitch; the core leaves such copies out)", c.name));
            continue;
        }
        let at = base + c.offset;
        for back in [true, false] {
            let label = format!("{}: {}", if back { "texture → buffer" } else { "buffer → texture" }, c.name);
            match one(gpu, &m, at, c, back, k as u32) {
                Ok((bad, what)) => r.check(&label, bad == 0, what),
                Err(e) => r.check(&label, false, e),
            }
        }
    }
    Ok(())
}

fn bytes_of(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn words_of(bytes: &[u8]) -> Vec<u32> {
    bytes.chunks(4).map(|c| {
        let mut w = [0u8; 4];
        w[..c.len()].copy_from_slice(c);
        u32::from_le_bytes(w)
    }).collect()
}

/// `n` bytes of a pattern tagged `tag`.
fn filled(tag: u32, n: usize) -> Vec<u8> {
    bytes_of(&(0..n.div_ceil(4) as u32).map(|i| pattern(tag, i)).collect::<Vec<_>>())[..n].to_vec()
}

/// One case one way: (wrong bytes, what).
fn one(gpu: &Gpu, m: &ID3D12Resource, at: u64, c: &Case, back: bool, k: u32) -> R<(usize, String)> {
    let e = c.element as usize;
    let (w, h) = (c.width as usize, c.height as usize);
    // The texture is the footprint's size; its own (aligned) footprint for filling and reading it.
    let tex = texture(gpu, c)?;
    let tight = (w * e).next_multiple_of(256);
    let tex_bytes = tight * h;
    // The checked span of the buffer: AROUND before and after the footprint.
    let span = c.pitch as usize * (h - 1) + w * e;
    let lo = at - AROUND;
    let len = span + 2 * AROUND as usize;
    let sentinel = filled(0xE0 + k, len);
    let texels = filled(0x90 + k, tex_bytes);
    let (src_box, (cx, cy)) = (c.boxed.unwrap_or([0, 0, c.width, c.height]), c.corner);
    // What the source holds (in the texture's tight rows, or the footprint's), what the destination
    // starts as, and what it must end as.
    let fp_at = |x: usize, y: usize| AROUND as usize + y * c.pitch as usize + x * e;
    let tx_at = |x: usize, y: usize| y * tight + x * e;
    let start_tex = if back { texels.clone() } else { filled(0xC0 + k, tex_bytes) };
    let (mut want_buf, mut want_tex) = (sentinel.clone(), start_tex.clone());
    let mut buf_start = sentinel.clone();
    if !back {
        // The footprint holds the pattern.
        for y in 0..h {
            for x in 0..w {
                buf_start[fp_at(x, y)..][..e].copy_from_slice(&texels[tx_at(x, y)..][..e]);
            }
        }
        want_buf = buf_start.clone();
    }
    for yy in 0..(src_box[3] - src_box[1]) as usize {
        for xx in 0..(src_box[2] - src_box[0]) as usize {
            let (sx, sy) = (src_box[0] as usize + xx, src_box[1] as usize + yy);
            let (dx, dy) = (cx as usize + xx, cy as usize + yy);
            if back {
                want_buf[fp_at(dx, dy)..][..e].copy_from_slice(&texels[tx_at(sx, sy)..][..e]);
            } else {
                want_tex[tx_at(dx, dy)..][..e].copy_from_slice(&texels[tx_at(sx, sy)..][..e]);
            }
        }
    }
    let up_buf = gpu.upload(&words_of(&buf_start))?;
    let up_tex = gpu.upload(&words_of(&start_tex))?;
    let rb_buf = gpu.readback(len.next_multiple_of(4) as u64)?;
    let rb_tex = gpu.readback(tex_bytes as u64)?;
    let own = |r: &ID3D12Resource| footprint(r, 0, c, c.width, c.height, tight as u32);
    let placed = footprint(m, at, c, c.width, c.height, c.pitch);
    let sub = |r: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer, not released.
        pResource: unsafe { std::mem::transmute_copy(r) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
    };
    let b = D3D12_BOX { left: src_box[0], top: src_box[1], front: 0, right: src_box[2], bottom: src_box[3], back: 1 };
    let boxed = c.boxed.is_some().then_some(&raw const b);
    gpu.run(LIMIT, |l| {
        // SAFETY: live resources; every range inside them.
        unsafe {
            // Start states: the span and the texture as above.
            mirror_barrier(l, m, true)?;
            l.CopyBufferRegion(m, lo, &up_buf, 0, len as u64);
            l.CopyTextureRegion(&sub(&tex), 0, 0, 0, &own(&up_tex), None);
            mirror_barrier(l, m, false)?;
            // The copy under test, between the mirror's own barriers (as the core records it).
            mirror_barrier(l, m, true)?;
            if back {
                l.ResourceBarrier(&[transition(&tex, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                l.CopyTextureRegion(&placed, cx, cy, 0, &sub(&tex), boxed);
            } else {
                l.CopyTextureRegion(&sub(&tex), cx, cy, 0, &placed, boxed);
                l.ResourceBarrier(&[transition(&tex, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            }
            mirror_barrier(l, m, false)?;
            // Read both out.
            mirror_barrier(l, m, true)?;
            l.CopyBufferRegion(&rb_buf, 0, m, lo, len as u64);
            l.CopyTextureRegion(&own(&rb_tex), 0, 0, 0, &sub(&tex), None);
            mirror_barrier(l, m, false)?;
        }
        Ok(())
    })?;
    let got_buf = bytes_of(&gpu.read(&rb_buf, 0, len.div_ceil(4))?);
    let got_tex = bytes_of(&gpu.read(&rb_tex, 0, tex_bytes / 4)?);
    let diff = |got: &[u8], want: &[u8]| (0..want.len()).filter(|&i| got.get(i) != Some(&want[i])).collect::<Vec<_>>();
    // Only the texture's rows that hold texels are compared (row ends of its own footprint are ours).
    let rows: Vec<usize> = (0..h).flat_map(|y| (0..w * e).map(move |x| y * tight + x)).collect();
    let tex_bad: Vec<usize> = rows.iter().copied().filter(|&i| got_tex.get(i) != Some(&want_tex[i])).collect();
    let buf_bad = diff(&got_buf, &want_buf);
    let bad = buf_bad.len() + tex_bad.len();
    let what = match (buf_bad.first(), tex_bad.first()) {
        (None, None) => format!("{} buffer bytes and {} texture bytes right", len, rows.len()),
        (Some(&i), _) => format!("{} buffer bytes wrong, first at span byte {} (footprint byte {}): got {:#04x} want {:#04x}; {} texture bytes wrong", buf_bad.len(), i, i as i64 - AROUND as i64, got_buf[i], want_buf[i], tex_bad.len()),
        (None, Some(&i)) => format!("{} texture bytes wrong, first at row {} byte {}: got {:#04x} want {:#04x}", tex_bad.len(), i / tight, i % tight, got_tex[i], want_tex[i]),
    };
    Ok((bad, what))
}

fn texture(gpu: &Gpu, c: &Case) -> R<ID3D12Resource> {
    let mut t: Option<ID3D12Resource> = None;
    // SAFETY: a valid description; the out pointer is live.
    unsafe {
        gpu.dev.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(c.width),
                Height: c.height,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: c.format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut t,
        )
    }
    .map_err(err)?;
    t.ok_or_else(|| "no texture".into())
}

fn footprint(r: &ID3D12Resource, offset: u64, c: &Case, width: u32, height: u32, pitch: u32) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer, not released.
        pResource: unsafe { std::mem::transmute_copy(r) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: offset,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: c.format, Width: width, Height: height, Depth: 1, RowPitch: pitch },
            },
        },
    }
}

/// The mirror's copy barriers (`memory::card::before_copy` / `after_copy`): all work, then the copy
/// (`before`), or the copy, then all work.
fn mirror_barrier(l: &ID3D12GraphicsCommandList, m: &ID3D12Resource, before: bool) -> R<()> {
    let copy = D3D12_BARRIER_ACCESS(D3D12_BARRIER_ACCESS_COPY_SOURCE.0 | D3D12_BARRIER_ACCESS_COPY_DEST.0);
    let (sync, access) = if before {
        ((D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_SYNC_COPY), (D3D12_BARRIER_ACCESS_COMMON, copy))
    } else {
        ((D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_SYNC_ALL), (copy, D3D12_BARRIER_ACCESS_COMMON))
    };
    let l7: ID3D12GraphicsCommandList7 = l.cast().map_err(err)?;
    let b = D3D12_BUFFER_BARRIER {
        SyncBefore: sync.0,
        SyncAfter: sync.1,
        AccessBefore: access.0,
        AccessAfter: access.1,
        pResource: std::mem::ManuallyDrop::new(Some(m.clone())),
        Offset: 0,
        Size: u64::MAX,
    };
    let g = D3D12_BARRIER_GROUP { Type: D3D12_BARRIER_TYPE_BUFFER, NumBarriers: 1, Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: &b } };
    // SAFETY: the barrier lives through the call.
    unsafe { l7.Barrier(&[g]) };
    drop(std::mem::ManuallyDrop::into_inner(b.pResource));
    Ok(())
}
