//! What host view a record becomes, before any host call: the buffer math
//! (forked from the old core's `descriptor/host.rs` `buffer_range`,
//! `unordered_range`, `buffer_view_ok`), the constant buffer form, and the
//! counts of views off their element. Pure, so it is tested natively.
//!
//! Every buffer view and constant buffer view is a view of the **mirror** at
//! the title's own address (`memory::locate`): the mirror keeps title
//! addresses modulo 64 KiB, so every alignment the title's address has, the
//! mirror offset has too. No per-view copy exists (the old core's
//! `shadow::exact` copies are gone; mandate item 3).
//!
//! Views off their element (session 2.1, digest section 11 (c)):
//! - structured views become **raw** views at their byte address (the
//!   translator reads indexed loads as raw loads at index × stride; a raw read
//!   through a structured view gives zeros on NVIDIA);
//! - raw views at any 4-byte start read right with dword loads on this
//!   stack; **wide (8/16-byte) loads through a raw view off 16 bytes read
//!   from the boundary below.** Such views are made at their exact start
//!   and counted ([`Off::Raw16`]): whether the translator must split wide
//!   heap loads, or slots carry a bias, is decided from that count (the
//!   PM's, see the ledger).
//! - typed views must start on their element (always true for the console's
//!   formats in practice); one that does not is left null and counted.

use super::record::View;

const BUFFER: u32 = 1;
/// The raw flag of both buffer view kinds.
const RAW: u32 = 1;

/// How a buffer view reads its bytes on the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// A raw view (`R32_TYPELESS`, raw flag) of whole dwords.
    Raw,
    /// A typed view: host (DXGI) format and bytes per element.
    Typed { format: u32, element: u32 },
}

/// Why a view is made where translated shaders may misread it, or left null.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Off {
    /// A raw (or structured, made raw) view that does not start on 16 bytes:
    /// right for dword loads, wrong for 8/16-byte loads.
    Raw16,
    /// A structured view whose address is no multiple of its stride (made
    /// raw: right; counted for the record: no host structured view could
    /// show it).
    Stride,
}

/// The host view a record becomes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Not a view (ordinary data in the heap, or a stale record): null.
    Nothing,
    /// A constant buffer view of title memory (`as_raw`: a raw SRV, T2's
    /// form; else a constant buffer view, which at an address off 256 bytes
    /// is outside D3D12's rules, as `crate::constants` chose: see
    /// [`Plan::off_spec`]).
    Constant { address: u64, bytes: u32, as_raw: bool },
    /// A buffer view of title memory.
    Buffer { unordered: bool, address: u64, bytes: u64, form: Form, off: Option<Off> },
    /// A texture view: 2.5's (`texture`); null until a maker is set.
    Texture { unordered: bool, dimension: u32 },
    /// A sampler, in the host's description (13 words).
    Sampler([u32; 13]),
    /// The console's sampler description (27 words, `sampler::console`).
    ConsoleSampler([u32; 27]),
    /// A buffer view the host would refuse (removes the device), or one off
    /// its element that cannot be made: null of the kind.
    Refused { unordered: bool, buffer: bool, why: &'static str },
}

impl Plan {
    /// A constant buffer view off 256 bytes (D3D12 forbids; this stack reads
    /// it right: 2.1). Counted on the descriptor line.
    pub fn off_spec(&self) -> bool {
        matches!(self, Plan::Constant { address, as_raw: false, .. } if address % 256 != 0)
    }
}

/// What a resource object is, as views need it: its dimension (1 buffer),
/// its GPU (title) address and its width in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectInfo {
    pub dimension: u32,
    pub address: u64,
    pub width: u64,
}

/// A buffer view's fields, whichever kind (the host layouts: shader views
/// have the buffer member at word 4, unordered views at word 2).
#[derive(Clone, Copy, Debug)]
struct BufferFields {
    format: u32,
    first: u64,
    count: u32,
    stride: u32,
    raw: bool,
}

fn fields(words: &[u32; 10], unordered: bool) -> BufferFields {
    let at = if unordered { 2 } else { 4 };
    BufferFields {
        format: words[0],
        first: u64::from(words[at]) | u64::from(words[at + 1]) << 32,
        count: words[at + 2],
        stride: words[at + 3],
        raw: words[8] & RAW != 0,
    }
}

/// A format as the host has it (the console's 16-bit depth with stencil has
/// no PC format: the 24-bit ones stand in; old core `pc_format`).
pub fn pc_format(format: u32) -> u32 {
    match format {
        118 => 45,
        119 => 46,
        120 => 47,
        other => other,
    }
}

/// The typeless format of a format's family (itself if it has none).
fn family(format: u32) -> u32 {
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

/// Bytes per element of a typed buffer format the host takes (not
/// typeless, not block-compressed); `None` otherwise.
fn typed_element(format: u32) -> Option<u32> {
    let typeless = family(format) == format && family(format + 1) == format;
    match crate::resource::sizes::element(format) {
        Some((bytes, 1)) if format != 0 && !typeless && bytes > 0 => Some(bytes as u32),
        _ => None,
    }
}

/// The plan for a buffer view at `base` with description `words`.
fn buffer(unordered: bool, base: u64, words: &[u32; 10]) -> Plan {
    let f = fields(words, unordered);
    let refused = |why| Plan::Refused { unordered, buffer: true, why };
    if f.count == 0 {
        return refused("no elements");
    }
    if f.raw || f.stride > 0 {
        let element = if f.raw { 4 } else { u64::from(f.stride) };
        let Some(start) = f.first.checked_mul(element).and_then(|o| o.checked_add(base)) else {
            return refused("past the address space");
        };
        let bytes = u64::from(f.count) * element;
        if start % 4 != 0 {
            return refused("raw or structured view not on 4 bytes");
        }
        // shortcut: a raw view off 16 bytes is made at its exact start, where
        // 8/16-byte loads misread (2.1). Counted; the fix (the translator
        // splits wide heap loads, or slots carry a bias) is the PM's (ledger).
        let off = if start % 16 != 0 {
            Some(Off::Raw16)
        } else if f.stride > 0 && start % u64::from(f.stride) != 0 {
            Some(Off::Stride)
        } else {
            None
        };
        return Plan::Buffer { unordered, address: start, bytes: bytes.next_multiple_of(4), form: Form::Raw, off };
    }
    let format = pc_format(f.format);
    let Some(element) = typed_element(format) else {
        return refused("typed view of a format the host has no buffers of");
    };
    let Some(start) = f.first.checked_mul(u64::from(element)).and_then(|o| o.checked_add(base)) else {
        return refused("past the address space");
    };
    if start % u64::from(element) != 0 {
        return refused("typed view not on its element");
    }
    Plan::Buffer {
        unordered,
        address: start,
        bytes: u64::from(f.count) * u64::from(element),
        form: Form::Typed { format, element },
        off: None,
    }
}

/// The plan for `view`. `object` tells what a resource object is (none: not
/// known, so its views are textures for 2.5 to make). `raw_constants`: T2's
/// form (the translator's switch, `victory_shader::emit::raw_constants`).
pub fn plan(view: Option<&View>, object: impl Fn(usize) -> Option<ObjectInfo>, raw_constants: bool) -> Plan {
    let Some(view) = view else {
        return Plan::Nothing;
    };
    match view {
        View::Constant(address, size) => {
            if *size == 0 {
                return Plan::Refused { unordered: false, buffer: false, why: "empty constant buffer" };
            }
            // The PM's decision (2026-11-29, `crate::constants`): off-spec
            // constant buffer views at the title's own address where the
            // probe at device creation passes, T2's raw views otherwise.
            let bytes = if raw_constants { size.next_multiple_of(16) } else { crate::constants::view_size(*size) };
            Plan::Constant { address: *address, bytes, as_raw: raw_constants }
        }
        View::Placed(unordered, resource, desc) if resource[0] == BUFFER => {
            let base = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            match desc[..10].try_into() {
                Ok(words) if desc[1] == BUFFER => buffer(*unordered, base, words),
                _ => Plan::Refused { unordered: *unordered, buffer: true, why: "placed buffer with a texture view" },
            }
        }
        View::Placed(unordered, _, desc) => Plan::Texture { unordered: *unordered, dimension: desc[1] },
        View::Shader(r, desc) | View::Unordered(r, _, desc) => {
            let unordered = matches!(view, View::Unordered(..));
            match object(*r) {
                Some(info) if info.dimension == BUFFER => match desc {
                    Some(words) if words[1] == BUFFER => buffer(unordered, info.address, words),
                    Some(_) => Plan::Refused { unordered, buffer: true, why: "buffer with a texture view" },
                    // No description: the whole buffer, raw.
                    None => Plan::Buffer {
                        unordered,
                        address: info.address,
                        bytes: info.width & !3,
                        form: Form::Raw,
                        off: (info.address % 16 != 0).then_some(Off::Raw16),
                    },
                },
                Some(_) if desc.is_some_and(|d| d[1] == BUFFER) => {
                    Plan::Refused { unordered, buffer: true, why: "texture with a buffer view" }
                }
                _ => Plan::Texture { unordered, dimension: desc.map_or(0, |d| d[1]) },
            }
        }
        View::Sampler(desc) => Plan::Sampler(*desc),
        View::ConsoleSampler(desc) => Plan::ConsoleSampler(*desc),
    }
}

/// The bytes per element a shader picking this slot's buffer by a computed
/// index multiplies by, and the format kind bits
/// (`victory_shader::emit::SLOT_STRIDES`; old core `view_stride_word`): 0
/// for anything but a buffer view.
pub fn stride_word(view: Option<&View>, object: impl Fn(usize) -> Option<ObjectInfo>) -> u32 {
    use victory_shader::emit::{VIEW_INTEGER, VIEW_SIGNED};
    let Some(view) = view else { return 0 };
    let (words, unordered): (&[u32; 10], bool) = match view {
        View::Shader(r, Some(d)) if d[1] == BUFFER && object(*r).is_some_and(|i| i.dimension == BUFFER) => (d, false),
        View::Unordered(r, _, Some(d)) if d[1] == BUFFER && object(*r).is_some_and(|i| i.dimension == BUFFER) => {
            (d, true)
        }
        View::Placed(unordered, resource, d) if resource[0] == BUFFER && d[1] == BUFFER => {
            let Ok(w) = d[..10].try_into() else { return 0 };
            (w, *unordered)
        }
        _ => return 0,
    };
    let f = fields(words, unordered);
    let format = pc_format(f.format);
    let bytes = if f.stride > 0 {
        f.stride
    } else if f.raw {
        1
    } else {
        crate::resource::sizes::element(format).map_or(0, |(b, _)| b as u32)
    };
    let kind = if f.stride == 0 && !f.raw {
        match format {
            3 | 7 | 12 | 17 | 25 | 30 | 36 | 42 | 50 | 57 | 62 => VIEW_INTEGER,
            4 | 8 | 14 | 18 | 32 | 38 | 43 | 52 | 59 | 64 => VIEW_INTEGER | VIEW_SIGNED,
            _ => 0,
        }
    } else {
        0
    };
    bytes | kind
}

#[cfg(test)]
mod tests {
    use super::*;

    fn srv(format: u32, first: u64, count: u32, stride: u32, raw: bool) -> [u32; 10] {
        [format, BUFFER, 0x1688, 0, first as u32, (first >> 32) as u32, count, stride, u32::from(raw), 0]
    }

    fn uav(format: u32, first: u64, count: u32, stride: u32, raw: bool) -> [u32; 10] {
        [format, BUFFER, first as u32, (first >> 32) as u32, count, stride, 0, 0, u32::from(raw), 0]
    }

    fn placed(unordered: bool, base: u64, view: [u32; 10]) -> View {
        let mut resource = [0u32; 14];
        resource[0] = BUFFER;
        let mut desc = [0u32; 16];
        desc[..10].copy_from_slice(&view);
        (desc[10], desc[11]) = (base as u32, (base >> 32) as u32);
        View::Placed(unordered, resource, desc)
    }

    const NONE: fn(usize) -> Option<ObjectInfo> = |_| None;

    #[test]
    fn raw_views_at_their_byte_address_and_off_16_counted() {
        let p = plan(Some(&placed(false, 0x10_0000, srv(1, 2, 64, 0, true))), NONE, false);
        assert_eq!(p, Plan::Buffer { unordered: false, address: 0x10_0008, bytes: 256, form: Form::Raw, off: Some(Off::Raw16) });
        let p = plan(Some(&placed(true, 0x10_0000, uav(1, 4, 64, 0, true))), NONE, false);
        assert_eq!(p, Plan::Buffer { unordered: true, address: 0x10_0010, bytes: 256, form: Form::Raw, off: None });
    }

    #[test]
    fn structured_views_become_raw() {
        // 456-byte records at a place no multiple of 456 nor 16 (the culling's constants).
        let p = plan(Some(&placed(false, 0x20_0008, srv(0, 0, 3, 456, false))), NONE, false);
        assert_eq!(p, Plan::Buffer { unordered: false, address: 0x20_0008, bytes: 1368, form: Form::Raw, off: Some(Off::Raw16) });
        // Record 1 of stride 12 at 0x20_0020: on 16, no multiple of 12.
        let p = plan(Some(&placed(false, 0x20_0014, srv(0, 1, 4, 12, false))), NONE, false);
        assert_eq!(p, Plan::Buffer { unordered: false, address: 0x20_0020, bytes: 48, form: Form::Raw, off: Some(Off::Stride) });
    }

    #[test]
    fn typed_views_keep_their_format() {
        // R32G32B32A32_FLOAT (2), 16 bytes, elements 3.. of a buffer at 0x30_0000.
        let p = plan(Some(&placed(false, 0x30_0000, srv(2, 3, 10, 0, false))), NONE, false);
        assert_eq!(p, Plan::Buffer { unordered: false, address: 0x30_0030, bytes: 160, form: Form::Typed { format: 2, element: 16 }, off: None });
        // A typeless format without the raw flag: refused (the host would remove the device).
        assert!(matches!(plan(Some(&placed(false, 0x30_0000, srv(1, 0, 4, 0, false))), NONE, false), Plan::Refused { .. }));
        // No elements: refused.
        assert!(matches!(plan(Some(&placed(false, 0x30_0000, srv(2, 0, 0, 0, false))), NONE, false), Plan::Refused { .. }));
    }

    #[test]
    fn constants_by_mode() {
        let v = View::Constant(0x4000_0010, 200);
        assert_eq!(plan(Some(&v), NONE, false), Plan::Constant { address: 0x4000_0010, bytes: 256, as_raw: false });
        assert!(plan(Some(&v), NONE, false).off_spec());
        assert_eq!(plan(Some(&v), NONE, true), Plan::Constant { address: 0x4000_0010, bytes: 208, as_raw: true });
        assert!(!plan(Some(&v), NONE, true).off_spec());
    }

    #[test]
    fn objects_by_what_they_are() {
        let buffer = |_| Some(ObjectInfo { dimension: BUFFER, address: 0x50_0000, width: 4096 });
        let texture = |_| Some(ObjectInfo { dimension: 3, address: 0, width: 512 });
        let v = View::Shader(7, Some(srv(1, 4, 16, 0, true)));
        assert_eq!(plan(Some(&v), buffer, false), Plan::Buffer { unordered: false, address: 0x50_0010, bytes: 64, form: Form::Raw, off: None });
        assert!(matches!(plan(Some(&v), texture, false), Plan::Refused { .. }), "a texture with a buffer view");
        let t = View::Shader(7, Some([28, 4, 0x1688, 0, 0, 1, 0, 0, 0, 0]));
        assert_eq!(plan(Some(&t), texture, false), Plan::Texture { unordered: false, dimension: 4 });
        assert_eq!(plan(Some(&t), NONE, false), Plan::Texture { unordered: false, dimension: 4 });
        assert_eq!(plan(None, NONE, false), Plan::Nothing);
    }

    #[test]
    fn stride_words() {
        use victory_shader::emit::{VIEW_INTEGER, VIEW_SIGNED};
        assert_eq!(stride_word(Some(&placed(false, 0, srv(0, 0, 3, 456, false))), NONE), 456);
        assert_eq!(stride_word(Some(&placed(false, 0, srv(1, 0, 3, 0, true))), NONE), 1);
        // R32_UINT (42), R16_SINT (59).
        assert_eq!(stride_word(Some(&placed(false, 0, srv(42, 0, 3, 0, false))), NONE), 4 | VIEW_INTEGER);
        assert_eq!(stride_word(Some(&placed(false, 0, srv(59, 0, 3, 0, false))), NONE), 2 | VIEW_INTEGER | VIEW_SIGNED);
        assert_eq!(stride_word(Some(&View::Constant(0, 256)), NONE), 0);
    }
}
