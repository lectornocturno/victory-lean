//! `victory replay --raw-constants`: the capture's frame as the new core will lay out constants
//! (T2), for shaders translated with constant buffers as raw views
//! (`victory_shader::emit::set_raw_constants`, `--retranslate ... --raw-constants`). Bench only;
//! nothing of a title run comes here.
//!
//! The capture holds the old core's host calls. Three of them change:
//! - root signatures: a root CBV in the translator's space (`ROOT_CBV_SPACE`: a title root
//!   constant buffer) becomes a root SRV, at the same parameter, with the same flags;
//! - root binds and command-signature arguments of those parameters: CBV → SRV, same address;
//! - descriptors: a constant buffer view becomes a raw view of the same bytes
//!   ([`raw_view`]), except at slots read through descriptor tables of CBVs, which stay constant
//!   buffer views (no pass of ours has such a table today: the only ones are in ignored tests of
//!   `indirect.rs`; the keep set is a guard, a union over the frame, not per heap version).
//!
//! Root CBV addresses are not checked for 16 bytes: the old core binds a root CBV only on 256
//! (it copies others to scratch, `draw.rs` `root_view`), so a capture's are. A root SRV has no
//! size: reads past the constant buffer are not 0 as through the root CBV (a design point of the
//! new core, which binds them in the mirror).

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::wire::{Blob, Cmd, Signature, slot};

/// What `--raw-constants` changes in a frame ([`plan`]).
#[derive(Default)]
pub(super) struct Plan {
    /// Root signatures, by id, with the title's root CBVs as root SRVs (only those that have any).
    pub blobs: HashMap<u32, Vec<u8>>,
    /// (heap, slot) read through our own passes' tables of CBVs: kept as constant buffer views.
    pub keep: HashSet<(u32, u32)>,
    /// Counts for the notes: root parameters, root binds and command-signature arguments changed.
    pub params: usize,
    pub binds: usize,
    pub arguments: usize,
}

/// What a root signature has that the plan needs.
#[derive(Default)]
struct Root {
    /// Parameters that were the title's root CBVs and are root SRVs now.
    srv: HashSet<u32>,
    /// Descriptor tables with CBV ranges: (parameter, [(offset in the table, count)]).
    cbv_tables: HashMap<u32, Vec<(u32, u32)>>,
}

/// Raw views cut short of their constant buffer view's size (at the buffer's end), and the bytes
/// cut (for the notes).
pub(super) static CUT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub(super) static CUT_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Described constant buffer views refused as raw views that were not null (resource and size).
pub(super) static REFUSED_REAL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Root CBVs seen in any space (for the notes).
pub(super) static ROOT_CBVS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Tables of more descriptors than this (unbounded ranges) keep this many.
const MOST_KEPT: u32 = 4096;

/// Reads a root signature blob: the new blob if a parameter changed, and what it has.
///
/// # Safety
/// `blob` is a serialized root signature the host took.
unsafe fn root(blob: &[u8], space: u32) -> Result<(Option<Vec<u8>>, Root)> {
    let mut out = Root::default();
    // SAFETY: the blob is a root signature; the description lives as long as the deserializer.
    unsafe {
        let mut raw = std::ptr::null_mut();
        D3D12CreateVersionedRootSignatureDeserializer(
            blob.as_ptr().cast(),
            blob.len(),
            &ID3D12VersionedRootSignatureDeserializer::IID,
            &mut raw,
        )?;
        let des = ID3D12VersionedRootSignatureDeserializer::from_raw(raw);
        let desc = &*des.GetRootSignatureDescAtVersion(D3D_ROOT_SIGNATURE_VERSION_1_1)?;
        let d = &desc.Anonymous.Desc_1_1;
        let params: &[D3D12_ROOT_PARAMETER1] = if d.NumParameters == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(d.pParameters, d.NumParameters as usize)
        };
        let mut changed = params.to_vec();
        for (i, p) in params.iter().enumerate() {
            let i = i as u32;
            if p.ParameterType == D3D12_ROOT_PARAMETER_TYPE_CBV {
                tracing::debug!("root CBV in space {}", p.Anonymous.Descriptor.RegisterSpace);
                ROOT_CBVS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if p.ParameterType == D3D12_ROOT_PARAMETER_TYPE_CBV && p.Anonymous.Descriptor.RegisterSpace == space {
                changed[i as usize].ParameterType = D3D12_ROOT_PARAMETER_TYPE_SRV;
                out.srv.insert(i);
            }
            if p.ParameterType == D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE {
                let t = &p.Anonymous.DescriptorTable;
                let ranges: &[D3D12_DESCRIPTOR_RANGE1] = if t.NumDescriptorRanges == 0 {
                    &[]
                } else {
                    std::slice::from_raw_parts(t.pDescriptorRanges, t.NumDescriptorRanges as usize)
                };
                let mut next = 0u32;
                for r in ranges {
                    let at = if r.OffsetInDescriptorsFromTableStart == D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND {
                        next
                    } else {
                        r.OffsetInDescriptorsFromTableStart
                    };
                    let n = r.NumDescriptors.min(MOST_KEPT);
                    next = at.saturating_add(n);
                    if r.RangeType == D3D12_DESCRIPTOR_RANGE_TYPE_CBV {
                        out.cbv_tables.entry(i).or_default().push((at, n));
                    }
                }
            }
        }
        if out.srv.is_empty() {
            return Ok((None, out));
        }
        let new = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    NumParameters: changed.len() as u32,
                    pParameters: changed.as_ptr(),
                    ..*d
                },
            },
        };
        let mut made: Option<ID3DBlob> = None;
        let mut error: Option<ID3DBlob> = None;
        if let Err(e) = D3D12SerializeVersionedRootSignature(&new, &mut made, Some(&mut error)) {
            let text = error.map(|b| {
                String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize()))
                    .into_owned()
            });
            bail!("root signature with root SRVs: {e} {}", text.unwrap_or_default());
        }
        let made = made.context("no blob")?;
        let bytes = std::slice::from_raw_parts(made.GetBufferPointer().cast::<u8>(), made.GetBufferSize()).to_vec();
        Ok((Some(bytes), out))
    }
}

/// The plan for a frame: its root signatures (`roots`), its lists' commands (root binds of
/// changed parameters become SRV binds, in place) and its command signatures (likewise).
pub(super) fn plan(roots: &[(u32, Blob)], lists: &mut [Vec<Cmd>], signatures: &mut [Signature]) -> Result<Plan> {
    let space = victory_shader::emit::ROOT_CBV_SPACE;
    let mut plan = Plan::default();
    let mut known: HashMap<u32, Root> = HashMap::new();
    for (id, blob) in roots {
        // SAFETY: a blob the host took when the capture was made.
        let (new, r) = unsafe { root(&blob.0, space) }.with_context(|| format!("root signature {id}"))?;
        plan.params += r.srv.len();
        if let Some(new) = new {
            plan.blobs.insert(*id, new);
        }
        known.insert(*id, r);
    }
    for list in lists.iter_mut() {
        // The bound root signature, compute and graphics; a list starts with none.
        let mut bound: [Option<u32>; 2] = [None, None];
        for c in list.iter_mut() {
            match c {
                Cmd::RootSignature { graphics, root } => bound[usize::from(*graphics)] = Some(*root),
                Cmd::Table { graphics, param, heap, slot } => {
                    let tables = bound[usize::from(*graphics)].and_then(|r| known.get(&r)).and_then(|r| r.cbv_tables.get(param));
                    for &(at, n) in tables.into_iter().flatten() {
                        for i in 0..n {
                            plan.keep.insert((*heap, slot.saturating_add(at + i)));
                        }
                    }
                }
                Cmd::RootView { graphics, kind, param, .. } if *kind == slot::CBV => {
                    let srv = bound[usize::from(*graphics)].and_then(|r| known.get(&r)).is_some_and(|r| r.srv.contains(param));
                    if srv {
                        *kind = slot::SRV;
                        plan.binds += 1;
                    }
                }
                _ => {}
            }
        }
    }
    for s in signatures {
        let Some(r) = known.get(&s.root) else { continue };
        for a in &mut s.args {
            if a[0] == D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT_BUFFER_VIEW.0 as u32 && r.srv.contains(&a[1]) {
                a[0] = D3D12_INDIRECT_ARGUMENT_TYPE_SHADER_RESOURCE_VIEW.0 as u32;
                plan.arguments += 1;
            }
        }
    }
    Ok(plan)
}

/// The raw view that stands for constant buffer view `cbv` of `buffer` (whose start is at
/// `buffer_va`, `width` bytes): the same first byte, as many bytes (to the buffer's end at most),
/// rounded down to 16 so that rows read whole or not at all. None if the view does not begin on
/// 16 bytes inside the buffer (the shaders' 16-byte rows would read the wrong bytes).
pub(super) fn raw_view(cbv: &D3D12_CONSTANT_BUFFER_VIEW_DESC, buffer_va: u64, width: u64) -> Option<D3D12_SHADER_RESOURCE_VIEW_DESC> {
    let first = cbv.BufferLocation.checked_sub(buffer_va)?;
    if !first.is_multiple_of(16) || first >= width {
        return None;
    }
    let want = u64::from(cbv.SizeInBytes);
    let bytes = want.min(width - first) & !15;
    if bytes < want {
        CUT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        CUT_BYTES.fetch_add(want - bytes, std::sync::atomic::Ordering::Relaxed);
    }
    Some(D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                FirstElement: first / 4,
                NumElements: (bytes / 4) as u32,
                StructureByteStride: 0,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
            },
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cbv(at: u64, size: u32) -> D3D12_CONSTANT_BUFFER_VIEW_DESC {
        D3D12_CONSTANT_BUFFER_VIEW_DESC { BufferLocation: at, SizeInBytes: size }
    }

    /// A raw view shows the constant buffer's bytes: same start, same size (cut at the buffer's
    /// end, on 16), and none for a start off 16 bytes or outside the buffer.
    #[test]
    fn a_constant_buffer_views_raw_twin() {
        let base = 0x1_0000;
        let v = raw_view(&cbv(base + 512, 256), base, 4096).unwrap();
        let b = unsafe { v.Anonymous.Buffer };
        assert_eq!((b.FirstElement, b.NumElements, b.Flags), (128, 64, D3D12_BUFFER_SRV_FLAG_RAW));
        let cut = unsafe { raw_view(&cbv(base + 4096 - 48, 256), base, 4096).unwrap().Anonymous.Buffer };
        assert_eq!((cut.FirstElement, cut.NumElements), ((4096 - 48) / 4, 12));
        let odd = unsafe { raw_view(&cbv(base, 256), base, 4100).unwrap().Anonymous.Buffer };
        assert_eq!(odd.NumElements, 64);
        assert!(raw_view(&cbv(base + 8, 256), base, 4096).is_none());
        assert!(raw_view(&cbv(base - 256, 256), base, 4096).is_none());
        assert!(raw_view(&cbv(base + 4096, 256), base, 4096).is_none());
    }
}
