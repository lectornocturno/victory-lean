//! What a title texture is on the host, worked out from its description
//! alone (platform-free, tested natively): the host description (formats,
//! flags), the colour twins of depth textures shaders also write, the host
//! state a console state stands for, and where each subresource lies in
//! title memory (for uploads by dirty page).
//!
//! Forked from the old core (`victory-gpu/src/resource.rs`: `pc_format`,
//! `target_format`, `family`, `SRGB`, `DEPTH_FORMATS`, `host_texture`'s
//! description, `twin_texture`'s formats; `host.rs`: `texture_state`,
//! `legal_for`). Behaviour unchanged, except that the host's refusals of
//! the target stand-ins are asked through a function the caller gives.

use crate::resource::sizes::{self, BUFFER, ResourceDesc};

/// Resource flags (the console's and the host's alike in these bits).
pub(crate) const RENDER_TARGET: u32 = 0x1;
pub(crate) const DEPTH: u32 = 0x2;
pub(crate) const UNORDERED: u32 = 0x4;
pub(crate) const DENY_SHADER_RESOURCE: u32 = 0x8;
/// Flags the host has of the console's: render target, depth, unordered
/// access, no shader access.
const PC_FLAGS: u32 = 0xf;

const TEXTURE_3D: u32 = 4;

/// Whether a texture described by `desc` takes its contents from title
/// memory: one the card neither renders to nor writes (no target, depth or
/// unordered access flag). Its host copy can be made again from that
/// memory; any other texture's contents exist on the card alone.
pub(crate) fn fills(desc: &ResourceDesc) -> bool {
    desc.dimension != BUFFER && desc.flags & (RENDER_TARGET | DEPTH | UNORDERED) == 0
}

/// A format as the host has it. The console's 16-bit depth with stencil
/// (and its typeless views) has no PC format: the 24-bit ones stand in.
pub(crate) fn pc_format(format: u32) -> u32 {
    match format {
        118 => 45,
        119 => 46,
        120 => 47,
        other => other,
    }
}

/// Target stand-ins: the console renders to and writes B5G5R5A1 (86),
/// B4G4R4A4 (115) and R9G9B9E5 (67); a host that refuses either use for
/// one (NVIDIA) gets RGBA8 (28) for the first two and RGBA16F (10) for the
/// third (same channels in the same order, at least the precision).
pub(crate) const STAND_INS: [(u32, u32); 3] = [(86, 28), (115, 28), (67, 10)];

/// The format of a texture the card renders to or writes, for the title's
/// `format`: a stand-in where `refused(format)` says the host refuses
/// render target or typed unordered access for it.
pub(crate) fn target_format(format: u32, refused: impl Fn(u32) -> bool) -> u32 {
    match STAND_INS.iter().find(|&&(f, _)| f == format) {
        Some(&(f, to)) if refused(f) => to,
        _ => format,
    }
}

/// The typeless format of a format's family (itself if it has none).
pub(crate) fn family(format: u32) -> u32 {
    const FAMILIES: [(u32, u32); 22] = [
        (1, 4),
        (5, 8),
        (9, 14),
        (15, 18),
        (19, 22),
        (23, 25),
        (27, 32),
        (33, 38),
        (39, 43),
        (44, 47),
        (48, 52),
        (53, 59),
        (60, 64),
        (70, 72),
        (73, 75),
        (76, 78),
        (79, 81),
        (82, 84),
        (90, 91),
        (92, 93),
        (94, 96),
        (97, 99),
    ];
    match format {
        87 => 90,
        88 => 92,
        f => FAMILIES.iter().find(|&&(first, last)| (first..=last).contains(&f)).map_or(f, |&(first, _)| first),
    }
}

/// sRGB formats and their linear twins.
pub(crate) const SRGB: [(u32, u32); 3] = [(29, 28), (91, 87), (93, 88)];

/// Depth formats with their typeless family: depth textures that shaders
/// read are typeless on the host, which only allows views of typeless depth
/// resources.
pub(crate) const DEPTH_FORMATS: [(u32, u32); 4] = [(20, 19), (40, 39), (45, 44), (55, 53)];

/// The host description of a title texture: the same size, levels and
/// samples, in the host's layout, with the flags the host has (depth
/// textures lose unordered access: shaders write a twin, [`twin_plan`]),
/// a target stand-in format where the host refuses the title's, typeless
/// where views must be able to name other formats (depth that shaders read,
/// sRGB with unordered access). `None` for a buffer.
pub(crate) fn host_desc(desc: &ResourceDesc, refused: impl Fn(u32) -> bool) -> Option<ResourceDesc> {
    if desc.dimension == BUFFER {
        return None;
    }
    let mut d = *desc;
    d.layout = 0;
    d.alignment = 0;
    d.flags &= PC_FLAGS;
    if d.flags & DEPTH != 0 {
        d.flags &= !UNORDERED;
    }
    d.format = pc_format(d.format);
    if d.flags & (RENDER_TARGET | UNORDERED) != 0 {
        d.format = target_format(d.format, refused);
    }
    if d.flags & DENY_SHADER_RESOURCE == 0
        && let Some(&(_, typeless)) = DEPTH_FORMATS.iter().find(|&&(f, _)| f == d.format)
    {
        d.format = typeless;
    }
    if d.flags & UNORDERED != 0 && SRGB.iter().any(|&(srgb, _)| srgb == d.format) {
        d.format = family(d.format);
    }
    Some(d)
}

/// The clear value a texture is made with, as the host must have it: the
/// format word follows the host description's (stand-ins), the colour or
/// depth and stencil words stay.
pub(crate) fn host_clear(clear: [u32; 5], desc: &ResourceDesc, host: &ResourceDesc) -> [u32; 5] {
    let mut c = clear;
    c[0] = pc_format(c[0]);
    if host.flags & (RENDER_TARGET | UNORDERED) != 0 && pc_format(desc.format) != host.format && c[0] == pc_format(desc.format) {
        c[0] = host.format;
    }
    // A typeless host texture takes the clear value of the typed format the
    // title named (the clear value's own format word).
    c
}

/// The colour twins a depth texture the title also writes as unordered
/// access needs (the host gives depth no unordered access): the twin's
/// format, and for a depth format with a stencil plane, the format of the
/// twin of its depth plane (the first twin then stands for the stencil
/// plane). `None` when the texture needs none, or the kind has no twin
/// (multisampled, other families: counted by the caller).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TwinPlan {
    pub colour: u32,
    pub plane: Option<u32>,
}

pub(crate) fn twin_plan(desc: &ResourceDesc) -> Result<Option<TwinPlan>, ()> {
    if desc.dimension == BUFFER || desc.flags & (DEPTH | UNORDERED) != DEPTH | UNORDERED {
        return Ok(None);
    }
    // R32 and R16 typeless: the families of the depth formats of one plane.
    const ONE_PLANE: [u32; 2] = [39, 53];
    // R32G8X24 and R24G8 typeless: depth with a stencil plane.
    const WITH_STENCIL: [u32; 2] = [19, 44];
    const R8_TYPELESS: u32 = 60;
    let typeless = family(pc_format(desc.format));
    let stencil = WITH_STENCIL.contains(&typeless);
    if !(stencil || ONE_PLANE.contains(&typeless)) || desc.sample_count > 1 {
        return Err(());
    }
    if !stencil {
        return Ok(Some(TwinPlan { colour: typeless, plane: None }));
    }
    // The depth plane's twin: R16 typeless for the console's 16-bit depth
    // with stencil (118-120, whose shaders write 16-bit steps), R32 else.
    let plane = if (118..=120).contains(&desc.format) { 53 } else { 39 };
    Ok(Some(TwinPlan { colour: R8_TYPELESS, plane: Some(plane) }))
}

/// The host description of a twin: the texture's size and levels, colour
/// with unordered access only.
pub(crate) fn twin_desc(desc: &ResourceDesc, format: u32) -> ResourceDesc {
    let mut d = *desc;
    d.layout = 0;
    d.alignment = 0;
    d.flags = UNORDERED;
    d.format = format;
    d
}

/// Host resource states (the legacy bits).
pub(crate) use super::state::host as state;

/// A console state as a host texture state: PC bits only, and none of the
/// buffer-only ones the console allows on textures (vertex, constant and
/// index buffer, stream out, indirect arguments, as in "generic read").
pub(crate) fn texture_state(state: u32) -> u32 {
    const BUFFER_ONLY: u32 = 0x1 | 0x2 | 0x100 | 0x200;
    (state & 0x01ff_ffff) & !BUFFER_ONLY
}

/// `state` without the bits a texture with host flags `flags` may not be
/// in (render target, unordered access, depth without their flag; shader
/// resource with shader access denied).
pub(crate) fn legal_for(flags: u32, state: u32) -> u32 {
    const FORBIDDEN: [(u32, bool, u32); 4] = [(0x1, false, 0x4), (0x4, false, 0x8), (0x2, false, 0x10 | 0x20), (0x8, true, 0x40 | 0x80)];
    FORBIDDEN.iter().filter(|&&(flag, deny, _)| (flags & flag != 0) == deny).fold(state, |s, &(_, _, bits)| s & !bits)
}

/// The host state a texture made with host flags `flags` starts in, for
/// the console state the title named at creation.
pub(crate) fn initial_state(flags: u32, title_state: u32) -> u32 {
    legal_for(flags, texture_state(title_state))
}

/// Where one subresource of a title texture lies in its memory: byte range
/// from the texture's start, and its host subresource index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    pub plane: u32,
    pub mip: u32,
    pub slice: u32,
    pub index: u32,
    pub start: u64,
    pub end: u64,
}

/// Every subresource of the texture `desc` describes, in host order (mip,
/// then array slice, then plane), with the bytes it takes in title memory.
/// Mips in the tail share the tail block; a layout whose subresources are
/// not apart (3D, thick, multisampled) gives every subresource the whole
/// plane. `None` for a description the console layout does not know.
pub(crate) fn spans(desc: &ResourceDesc) -> Option<Vec<Span>> {
    let t = sizes::texture_layout(desc)?;
    let first = &t.planes.first()?.layout;
    let mips = first.desc.mips;
    let slices = if desc.dimension == TEXTURE_3D { 1 } else { u32::from(desc.depth_or_array_size).max(1) };
    let mut out = Vec::with_capacity((mips * slices) as usize * t.planes.len());
    for (p, plane) in t.planes.iter().enumerate() {
        let l = &plane.layout;
        let whole = desc.dimension == TEXTURE_3D || l.thick || l.desc.samples > 1;
        let eb = u64::from(l.desc.element_bytes);
        for slice in 0..slices {
            for mip in 0..mips {
                let (start, end) = if whole {
                    (0, l.size)
                } else {
                    let m = l.mips.get(mip as usize)?;
                    let base = u64::from(slice) * l.slice_size;
                    match m.tail {
                        Some(_) => (base, base + l.alignment),
                        None => {
                            let s = base + m.offset;
                            (s, s + u64::from(m.pitch) * u64::from(m.rows) * u64::from(m.depth_pitch.max(1)) * eb)
                        }
                    }
                };
                out.push(Span {
                    plane: p as u32,
                    mip,
                    slice,
                    index: mip + slice * mips + p as u32 * mips * slices,
                    start: plane.offset + start,
                    end: plane.offset + end.min(l.size),
                });
            }
        }
    }
    Some(out)
}

/// The spans of `spans` (a texture at title address `base`) that overlap
/// any of the dirty `runs` (title address, length), in order.
pub(crate) fn dirty_spans(spans: &[Span], base: u64, runs: &[(u64, u64)]) -> Vec<Span> {
    spans
        .iter()
        .filter(|s| {
            let (a, b) = (base + s.start, base + s.end);
            runs.iter().any(|&(r, len)| r < b && a < r + len)
        })
        .copied()
        .collect()
}

/// Whether a filled texture can be made from a later level than its views
/// ask (C8, the old core's `reducible`): a 2D texture the title fills, one
/// slice, more than one level, one sample, one plane, block-compressed, in
/// a swizzle mode with addressing here. (The old core also asked that it be
/// placed and not an alias; here every filled texture is uploaded from its
/// title memory by address, and aliases are not made: castable views.)
pub(crate) fn reducible(desc: &ResourceDesc) -> bool {
    small_ok(desc) && sizes::texture_layout(desc).is_some_and(|t| t.planes[0].layout.desc.block > 1)
}

/// Whether a filled texture can be let go to a small copy of its smallest
/// levels (T3, [`small_level`]): the shape [`reducible`] asks for, in any
/// format (block-compressed or not): 2D, one slice, more than one level,
/// one sample, one plane, a swizzle with addressing here.
pub(crate) fn small_ok(desc: &ResourceDesc) -> bool {
    const TEXTURE_2D: u32 = 3;
    if !fills(desc) || desc.dimension != TEXTURE_2D || desc.depth_or_array_size != 1 || desc.mip_levels <= 1 || desc.sample_count > 1 {
        return false;
    }
    sizes::texture_layout(desc).filter(|t| t.planes.len() == 1).is_some_and(|t| !t.planes[0].layout.desc.swizzle.xor())
}

/// The level a filled texture's small copy begins at (T3: what a texture let
/// go for room keeps, so its slots show its smallest levels and never go
/// null): the largest copy whose card bytes (`alloc` of the level it would
/// begin at) are at most `limit`, else the smallest copy there can be.
/// Levels as [`base_level`] picks them (whole blocks; the console's tail
/// begins at its first level). `None`: no copy smaller than the whole
/// ([`small_ok`] fails, or no level past 0 can begin one).
pub(crate) fn small_level(desc: &ResourceDesc, alloc: impl Fn(u32) -> u64, limit: u64) -> Option<u32> {
    if !small_ok(desc) {
        return None;
    }
    let mut last = 0;
    for first in 1..u32::from(desc.mip_levels) {
        let base = level_in(desc, first);
        if base == 0 || base == last {
            continue;
        }
        last = base;
        if alloc(base) <= limit {
            return Some(base);
        }
    }
    (last > 0).then_some(last)
}

/// The first level the host copy of a filled texture begins at for views
/// that start at `first` (the old core's `base_level` and `read_from`):
/// `first` itself, lowered to one whose sides are whole blocks, and 0 where
/// the console keeps the larger levels between the smaller ones, for a
/// texture that is not [`reducible`] in shape, or for `first` 0. The
/// smallest levels share the tail block: a first level in the tail begins
/// at the tail's first.
pub(crate) fn base_level(desc: &ResourceDesc, first: u32) -> u32 {
    if first == 0 || !reducible(desc) {
        return 0;
    }
    level_in(desc, first)
}

/// [`base_level`]'s levels for a texture its caller found of [`small_ok`]'s
/// shape (any format).
fn level_in(desc: &ResourceDesc, first: u32) -> u32 {
    if first == 0 {
        return 0;
    }
    let Some(t) = sizes::texture_layout(desc) else { return 0 };
    let layout = &t.planes[0].layout;
    if layout.slices != 1 || layout.mips.is_empty() {
        return 0;
    }
    let read_from = {
        let f = first.min(layout.first_tail_mip).min(layout.mips.len() as u32 - 1);
        if layout.bytes_from(f) < layout.size { f } else { 0 }
    };
    let block = u64::from(layout.desc.block.max(1));
    let whole = |side: u64| side != 0 && side.is_multiple_of(block);
    let mut base = read_from.min(u32::from(desc.mip_levels) - 1);
    while base > 0 && !(whole(desc.width >> base) && whole(u64::from(desc.height) >> base)) {
        base -= 1;
    }
    base
}

/// The description of a texture's levels from `base` on (its host copy
/// made smaller).
pub(crate) fn from_level(desc: &ResourceDesc, base: u32) -> ResourceDesc {
    let mut d = *desc;
    if base > 0 {
        d.width = (d.width >> base).max(1);
        d.height = (d.height >> base).max(1);
        d.mip_levels -= base as u16;
    }
    d
}

/// A shader view's description words (the host's layout, 10 words) for a
/// host copy whose level 0 is title level `base` (C8): the first level,
/// the level count and the least-detail clamp shift down by `base`; a view
/// that began above `base` begins at the copy's level 0 with as many fewer
/// levels (at least one). Dimensions without levels are left.
pub(crate) fn shift_levels(w: &mut [u32; 10], base: u32) {
    if base == 0 {
        return;
    }
    // (ViewDimension -> the clamp's word: 1D 6, 1D array 8, 2D 7, 2D array
    // 9, 3D 6, cube 6, cube array 8; the first level is word 4 and the
    // count word 5 in all of them.)
    let clamp = match w[1] {
        2 | 8 | 9 => 6,
        3 | 10 => 8,
        4 => 7,
        5 => 9,
        _ => return,
    };
    let first = w[4];
    let below = base.saturating_sub(first);
    w[4] = first.saturating_sub(base);
    if w[5] != u32::MAX && below > 0 {
        w[5] = w[5].saturating_sub(below).max(1);
    }
    let c = f32::from_bits(w[clamp]);
    w[clamp] = (c - base as f32).max(0.0).to_bits();
}

/// The key a texture is known by: its title address and description, with
/// the description's filler words left out (words 1 and 13 of the 56 bytes:
/// the title leaves what its stack held there, and two views of one texture
/// that differed only in them made two host copies in the old core).
pub(crate) fn key_words(desc: &ResourceDesc) -> [u32; 14] {
    // SAFETY: 56 bytes of plain data.
    let mut w: [u32; 14] = unsafe { std::mem::transmute_copy(desc) };
    w[1] = 0;
    w[13] = 0;
    w
}

/// The description in `words` (56 bytes, as views placed in memory give it).
pub(crate) fn from_words(words: &[u32; 14]) -> ResourceDesc {
    // SAFETY: 56 bytes in the description's layout.
    unsafe { words.as_ptr().cast::<ResourceDesc>().read_unaligned() }
}


/// C5 (counted only, for the water readback's design): the kinds of texture
/// the old core copied back into title memory after the lists whose shaders
/// wrote them (`G/texback.rs` `KINDS`: width, height, format; the ocean's
/// height and displacement maps found by the upstream trace).
pub(crate) const WATER_KINDS: [(u64, u32, u32); 4] = [(256, 256, 41), (256, 256, 16), (64, 64, 16), (128, 128, 36)];

/// Textures made of a water kind with unordered access, and their bytes
/// (said for the first 16).
pub(crate) static WATER_MADE: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether a texture of this description is of a water kind with unordered
/// access (the water read back's targets).
pub(crate) fn is_water(width: u64, height: u32, format: u32, flags: u32) -> bool {
    flags & UNORDERED != 0 && WATER_KINDS.contains(&(width, height, format))
}

/// Whether any water-kind texture was made (translation looks no further
/// while none is).
pub(crate) fn water_made() -> bool {
    WATER_MADE[0].load(std::sync::atomic::Ordering::Relaxed) != 0
}

/// Counts `desc` if it is of a water kind with unordered access.
pub(crate) fn note_water(desc: &ResourceDesc, bytes: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    if desc.dimension == BUFFER || desc.flags & UNORDERED == 0 || !WATER_KINDS.contains(&(desc.width, desc.height, desc.format)) {
        return;
    }
    let n = WATER_MADE[0].fetch_add(1, Relaxed) + 1;
    let all = WATER_MADE[1].fetch_add(bytes, Relaxed) + bytes;
    if n <= 16 || n.is_power_of_two() {
        tracing::info!(n, width = desc.width, height = desc.height, format = desc.format, mips = desc.mip_levels, layers = desc.depth_or_array_size, all_bytes = all, "texture: one of a water kind with unordered access made (C5, counted)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tex(w: u64, h: u32, array: u16, mips: u16, format: u32, flags: u32) -> ResourceDesc {
        ResourceDesc {
            dimension: 3,
            alignment: 0,
            width: w,
            height: h,
            depth_or_array_size: array,
            mip_levels: mips,
            format,
            sample_count: 1,
            sample_quality: 0,
            layout: 0,
            flags,
        }
    }

    #[test]
    fn host_descriptions_follow_the_old_core() {
        let never = |_| false;
        let always = |_| true;
        // A title-filled texture: unchanged but for the layout.
        let d = tex(256, 256, 1, 9, 71, 0);
        let h = host_desc(&d, never).unwrap();
        assert_eq!((h.format, h.flags, h.layout, h.alignment), (71, 0, 0, 0));
        // Depth that shaders read: typeless; depth + unordered access loses the latter.
        let h = host_desc(&tex(64, 64, 1, 1, 40, DEPTH | UNORDERED), never).unwrap();
        assert_eq!((h.format, h.flags), (39, DEPTH));
        // Depth shaders never read stays typed.
        let h = host_desc(&tex(64, 64, 1, 1, 40, DEPTH | DENY_SHADER_RESOURCE), never).unwrap();
        assert_eq!(h.format, 40);
        // The console's 16-bit depth with stencil has a 24-bit stand-in.
        assert_eq!(host_desc(&tex(8, 8, 1, 1, 118, DEPTH), never).unwrap().format, 44);
        // Target stand-ins where the host refuses.
        assert_eq!(host_desc(&tex(8, 8, 1, 1, 86, RENDER_TARGET), always).unwrap().format, 28);
        assert_eq!(host_desc(&tex(8, 8, 1, 1, 86, RENDER_TARGET), never).unwrap().format, 86);
        assert_eq!(host_desc(&tex(8, 8, 1, 1, 86, 0), always).unwrap().format, 86, "only for targets");
        // sRGB with unordered access: typeless.
        assert_eq!(host_desc(&tex(8, 8, 1, 1, 29, UNORDERED), never).unwrap().format, 27);
        // Console-only flag bits are dropped.
        assert_eq!(host_desc(&tex(8, 8, 1, 1, 28, 0x101), never).unwrap().flags, RENDER_TARGET);
        let mut b = tex(8, 1, 1, 1, 0, 0);
        b.dimension = BUFFER;
        assert!(host_desc(&b, never).is_none());
    }

    #[test]
    fn twins_by_depth_family() {
        assert_eq!(twin_plan(&tex(8, 8, 1, 1, 40, DEPTH)), Ok(None), "no unordered access, no twin");
        assert_eq!(twin_plan(&tex(8, 8, 1, 1, 40, DEPTH | UNORDERED)), Ok(Some(TwinPlan { colour: 39, plane: None })));
        assert_eq!(twin_plan(&tex(8, 8, 1, 1, 55, DEPTH | UNORDERED)), Ok(Some(TwinPlan { colour: 53, plane: None })));
        assert_eq!(twin_plan(&tex(8, 8, 1, 1, 45, DEPTH | UNORDERED)), Ok(Some(TwinPlan { colour: 60, plane: Some(39) })));
        assert_eq!(twin_plan(&tex(8, 8, 1, 1, 119, DEPTH | UNORDERED)), Ok(Some(TwinPlan { colour: 60, plane: Some(53) })));
        let mut ms = tex(8, 8, 1, 1, 40, DEPTH | UNORDERED);
        ms.sample_count = 4;
        assert_eq!(twin_plan(&ms), Err(()));
        assert_eq!(twin_desc(&tex(8, 8, 1, 1, 40, DEPTH | UNORDERED), 39).flags, UNORDERED);
    }

    #[test]
    fn states_lose_what_the_flags_forbid() {
        // Generic read on a title-filled texture: shader resource bits stay, buffer bits go.
        assert_eq!(initial_state(0, 0xac3), state::SHADER_RESOURCE | 0x800);
        // A depth texture asked for in render target state: not a render target.
        assert_eq!(initial_state(DEPTH, state::RENDER_TARGET | state::DEPTH_WRITE), state::DEPTH_WRITE);
        // Shader access denied: no shader resource bits.
        assert_eq!(initial_state(DEPTH | DENY_SHADER_RESOURCE, state::DEPTH_READ | state::PIXEL_SHADER_RESOURCE), state::DEPTH_READ);
        // Console bits above the PC's are dropped.
        assert_eq!(texture_state(0x0400_0004), state::RENDER_TARGET);
    }

    #[test]
    fn spans_cover_each_subresource_where_the_layout_puts_it() {
        // 256x256 BC1, 9 mips, 2 slices, the library's pick (4 KiB S).
        let d = tex(256, 256, 2, 9, 71, 0);
        let s = spans(&d).unwrap();
        assert_eq!(s.len(), 18);
        let t = sizes::texture_layout(&d).unwrap();
        let l = &t.planes[0].layout;
        for x in &s {
            assert!(x.start < x.end && x.end <= t.size, "{x:?}");
            assert_eq!(x.index, x.mip + x.slice * 9);
            assert!(x.start >= u64::from(x.slice) * l.slice_size && x.end <= u64::from(x.slice + 1) * l.slice_size, "{x:?}");
        }
        // Mip 0 is the largest and lies after the smaller ones in its slice.
        let m0 = s.iter().find(|x| x.mip == 0 && x.slice == 0).unwrap();
        let m1 = s.iter().find(|x| x.mip == 1 && x.slice == 0).unwrap();
        assert!(m0.end - m0.start > m1.end - m1.start);
        assert!(m0.start >= m1.end, "smaller mips nearer the start: {m0:?} {m1:?}");
        // Every byte a texel of mip 0 slice 1 lands on is inside its span.
        for (x, y) in [(0u32, 0u32), (63, 63), (17, 40)] {
            let at = l.offset(0, x, y, 1).unwrap();
            let sp = s.iter().find(|q| q.mip == 0 && q.slice == 1).unwrap();
            assert!((sp.start..sp.end).contains(&at), "{at} not in {sp:?}");
        }
        // Dirty runs pick the overlapping subresources only.
        let base = 0x1000_0000;
        let hit = dirty_spans(&s, base, &[(base + m0.start, 1)]);
        assert_eq!(hit.iter().map(|x| (x.mip, x.slice)).collect::<Vec<_>>(), vec![(0, 0)]);
        assert_eq!(dirty_spans(&s, base, &[(base, t.size)]).len(), 18);
        assert!(dirty_spans(&s, base, &[(base + t.size, 65536)]).is_empty());
    }

    #[test]
    fn spans_of_depth_with_stencil_name_both_planes() {
        let d = tex(64, 64, 1, 1, 45, DEPTH);
        let s = spans(&d).unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!((s[1].plane, s[1].index), (1, 1));
        assert!(s[1].start >= s[0].end);
    }

    #[test]
    fn keys_leave_the_filler_out() {
        let mut a = tex(64, 64, 1, 1, 28, 0);
        let mut b = a;
        // Word 1 is the padding after the dimension; word 13 the tail padding.
        // SAFETY: plain data.
        unsafe {
            let wa = (&raw mut a).cast::<u32>();
            wa.add(1).write(7);
            let wb = (&raw mut b).cast::<u32>();
            wb.add(13).write(9);
        }
        assert_eq!(key_words(&a), key_words(&b));
        assert_eq!(from_words(&key_words(&a)).width, 64);
    }
    #[test]
    fn base_levels_follow_the_old_core() {
        // 1024x1024 BC1 (71), 11 levels: reducible.
        let d = tex(1024, 1024, 1, 11, 71, 0);
        assert!(reducible(&d));
        assert_eq!(base_level(&d, 0), 0);
        assert_eq!(base_level(&d, 2), 2);
        // Levels in the tail begin at the tail's first, in whole blocks.
        let b = base_level(&d, 10);
        assert!(b > 0 && b < 10, "{b}");
        assert!((1024u64 >> b).is_multiple_of(4));
        // Sides not in whole blocks at the level asked: a larger level.
        let odd = tex(1000, 1000, 1, 10, 71, 0);
        let b = base_level(&odd, 3);
        assert!(b <= 3 && (1000u64 >> b).is_multiple_of(4) && (1000u64 >> b) != 0, "{b}");
        assert_eq!(base_level(&odd, 1), 1, "500 is whole blocks");
        // Not reducible: not block-compressed, an array, one level, a target.
        for n in [tex(1024, 1024, 1, 11, 28, 0), tex(1024, 1024, 2, 11, 71, 0), tex(1024, 1024, 1, 1, 71, 0), tex(1024, 1024, 1, 11, 71, RENDER_TARGET)] {
            assert!(!reducible(&n), "{n:?}");
            assert_eq!(base_level(&n, 3), 0);
        }
        // The description from a level on.
        let h = from_level(&d, 2);
        assert_eq!((h.width, h.height, h.mip_levels), (256, 256, 9));
        assert_eq!(key_words(&from_level(&d, 0)), key_words(&d));
    }
    // ---- T3: small copies ----

    /// Card bytes of a copy from level `base`: the levels' bytes (4x4
    /// blocks of `block` bytes, or `texel` bytes a texel) rounded up to
    /// 64 KiB, as a committed texture takes them.
    fn bytes_from(d: &ResourceDesc, base: u32, block: u64, texel: u64) -> u64 {
        let mut sum = 0;
        for l in base..u32::from(d.mip_levels) {
            let (w, h) = ((d.width >> l).max(1), (u64::from(d.height) >> l).max(1));
            sum += if block > 0 { w.div_ceil(4) * h.div_ceil(4) * block } else { w * h * texel };
        }
        sum.next_multiple_of(64 << 10)
    }

    #[test]
    fn small_copies_take_any_format_of_the_reducible_shape() {
        // Block-compressed (BC1 71) and plain (RGBA8 28) 2D textures with levels.
        assert!(small_ok(&tex(1024, 1024, 1, 11, 71, 0)));
        assert!(small_ok(&tex(256, 256, 1, 9, 28, 0)));
        // Plain formats can have a small copy, but the room's cut stays C8's.
        assert!(!reducible(&tex(256, 256, 1, 9, 28, 0)));
        assert_eq!(base_level(&tex(256, 256, 1, 9, 28, 0), 3), 0);
        // Not: an array, one level, a target, unordered access, 3D, multisampled.
        let mut ms = tex(256, 256, 1, 9, 28, 0);
        ms.sample_count = 4;
        let mut d3 = tex(64, 64, 4, 7, 28, 0);
        d3.dimension = 4;
        for n in [tex(256, 256, 2, 9, 28, 0), tex(256, 256, 1, 1, 71, 0), tex(256, 256, 1, 9, 28, RENDER_TARGET), tex(256, 256, 1, 9, 28, UNORDERED), d3, ms] {
            assert!(!small_ok(&n), "{n:?}");
            assert_eq!(small_level(&n, |_| 0, 64 << 10), None, "{n:?}");
        }
    }

    #[test]
    fn the_small_copy_is_the_largest_tail_that_fits() {
        // 2048x2048 BC1, 12 levels: 2.7 MB. Level 5 (64x64) and below are 2.7 KB
        // (one 64 KiB allocation); level 4 (128x128) and below 10.9 KB; level 3
        // (256x256) and below 43.7 KB; level 2 (512x512) 175 KB.
        let d = tex(2048, 2048, 1, 12, 71, 0);
        let alloc = |b: u32| bytes_from(&d, b, 8, 0);
        let b = small_level(&d, alloc, 64 << 10).expect("a small copy");
        assert!(alloc(b) <= 64 << 10, "{b}");
        assert!(b == 0 || alloc(b - 1) > 64 << 10 || base_level(&d, b - 1) == b, "the largest that fits: {b}");
        assert!((2048u64 >> b).is_multiple_of(4), "whole blocks: {b}");
        assert!(b >= 3, "{b}");
        // Nothing fits the limit: the smallest copy there can be (the deepest level a copy can begin at).
        let deepest = small_level(&d, |_| u64::MAX, 64 << 10).expect("the smallest copy");
        assert!(deepest >= b && deepest > 0);
        assert_eq!(deepest, base_level(&d, 11), "as the room's cut would begin it");
        // Plain RGBA8 256x256, 9 levels: level 2 (64x64, 21.8 KB with its tail) fits, level 1 (87 KB) does not.
        let p = tex(256, 256, 1, 9, 28, 0);
        let pb = small_level(&p, |b| bytes_from(&p, b, 0, 4), 64 << 10).expect("a small copy");
        assert!(pb >= 2, "{pb}");
        assert!(bytes_from(&p, pb, 0, 4) <= 64 << 10);
    }

    #[test]
    fn views_shift_by_the_copys_first_level() {
        // A 2D view of levels 3.. (all), clamp 3.5, on a copy from level 2.
        let mut w = [0u32; 10];
        w[1] = 4;
        w[4] = 3;
        w[5] = u32::MAX;
        w[7] = 3.5f32.to_bits();
        shift_levels(&mut w, 2);
        assert_eq!((w[4], w[5], f32::from_bits(w[7])), (1, u32::MAX, 1.5));
        // A view from level 0, 4 levels, on a copy from level 2: levels 0..2 of it.
        let mut w = [0u32; 10];
        w[1] = 4;
        w[5] = 4;
        shift_levels(&mut w, 2);
        assert_eq!((w[4], w[5], f32::from_bits(w[7])), (0, 2, 0.0));
        // One level below the copy: still one level.
        let mut w = [0u32; 10];
        w[1] = 5;
        w[4] = 0;
        w[5] = 1;
        w[9] = 0;
        shift_levels(&mut w, 3);
        assert_eq!((w[4], w[5]), (0, 1));
        // Base 0, and a dimension without levels: unchanged.
        let mut w = [7u32; 10];
        w[1] = 4;
        let before = w;
        shift_levels(&mut w, 0);
        assert_eq!(w, before);
        w[1] = 6; // 2D multisampled
        shift_levels(&mut w, 2);
        let mut expect = before;
        expect[1] = 6;
        assert_eq!(w, expect);
    }
}
