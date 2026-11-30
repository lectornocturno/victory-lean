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
}
