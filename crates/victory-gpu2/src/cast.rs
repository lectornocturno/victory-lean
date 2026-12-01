//! Castable views (Wave C, C6; forked from the old core's `cast.rs`).
//!
//! The title writes some textures as R32_UINT with compute shaders (which
//! cannot write the shared-exponent format) and samples the same memory
//! through views placed there in R9G9B9E5_SHAREDEXP: the sky, the sky and
//! light probes, the bounced light the lighting pass adds. On the host the
//! placed view would be a texture of its own, filled from title memory the
//! card never wrote (2.5's `texture::at`). Here the written texture is made
//! castable to the read format, and the placed view's slot is a view of the
//! written texture in that format: nothing is copied, and the bytes read are
//! the bytes written (the old core's way; its copies for other pairs are not
//! brought back).
//!
//! The written textures that can be read so are kept by address
//! ([`note`] at the title's creation, [`forget`] at its release: title
//! objects, not per draw); a view placed over one of the same shape in the
//! read format is answered with that resource ([`source_for`], at the
//! view's making in the descriptor sync), so the written texture's rules
//! (C8: made when named) hold for the view too.
//!
//! [`ready`] proves on this device, once, before anything relies on it, that
//! the driver takes it: relaxed format casting is reported, a texture of
//! unordered access made castable to the read format is accepted, a write
//! through its R32_UINT view lands, and a shader reading it through a view in
//! the read format gets the values that write encodes.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::resource::sizes::ResourceDesc;

/// The pairs of formats a written texture is made castable for: the format
/// it is written in, the one a placed view reads it in (DXGI numbers).
pub(crate) const PAIRS: [(u32, u32); 1] = [(42, 67)];

/// Counts since the start: textures made castable, castable creations
/// refused (made as before), views placed in a read format answered with
/// the written texture, and such views shown on their own texture (no
/// castable written texture there).
pub(crate) static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

const UNORDERED: u32 = 4;

/// Whether a written texture of this title description is one a placed view
/// may read in another format (the write side of a pair).
fn source_shape(d: &ResourceDesc) -> bool {
    d.dimension != crate::resource::sizes::BUFFER && d.flags & UNORDERED != 0 && PAIRS.iter().any(|p| p.0 == d.format)
}

/// Written textures of a pair's write format, by the address of their
/// memory: the title resources (their object addresses).
static SOURCES: Mutex<BTreeMap<u64, Vec<usize>>> = Mutex::new(BTreeMap::new());

/// The title made resource `r` with description `d` at `address`.
pub(crate) fn note(r: usize, address: u64, d: &ResourceDesc) {
    if source_shape(d) {
        SOURCES.lock().unwrap_or_else(|e| e.into_inner()).entry(address).or_default().push(r);
    }
}

/// The title let go of resource `r` (at `address`, description `d`).
pub(crate) fn forget(r: usize, address: u64, d: &ResourceDesc) {
    if !source_shape(d) {
        return;
    }
    let mut s = SOURCES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(v) = s.get_mut(&address) {
        v.retain(|&x| x != r);
        if v.is_empty() {
            s.remove(&address);
        }
    }
}

/// Whether a written texture `w` is what a view placed in its memory with
/// description `v` reads (the old core's `alias_of` rule, for the pairs):
/// same dimension, size, levels and layers, and `v`'s format the read
/// format of `w`'s.
pub(crate) fn pairs(w: &ResourceDesc, v: &ResourceDesc) -> bool {
    w.dimension == v.dimension
        && w.width == v.width
        && w.height == v.height
        && w.mip_levels == v.mip_levels
        && w.mip_levels >= 1
        && w.depth_or_array_size == v.depth_or_array_size
        && w.sample_count <= 1
        && v.sample_count <= 1
        && PAIRS.iter().any(|p| p.0 == w.format && p.1 == v.format)
}

/// A written title resource a placed view reads, with a reference of ours
/// on it (taken under [`SOURCES`]' lock, which a resource's drop takes
/// before its memory goes; given back when this goes).
#[cfg(windows)]
pub(crate) struct Source(usize);

#[cfg(windows)]
impl Source {
    pub(crate) fn resource(&self) -> crate::resource::ResourceRef {
        crate::resource::ResourceRef(self.0)
    }
}

#[cfg(windows)]
impl Drop for Source {
    fn drop(&mut self) {
        crate::object::release(self.0 as crate::object::This);
    }
}

/// For a view placed at `address` with description `v`: the written title
/// resource there that it reads, held, if casting is proven here.
#[cfg(windows)]
pub(crate) fn source_for(address: u64, v: &ResourceDesc) -> Option<Source> {
    if !PAIRS.iter().any(|p| p.1 == v.format) || !ready() {
        return None;
    }
    let s = SOURCES.lock().unwrap_or_else(|e| e.into_inner());
    s.get(&address)?
        .iter()
        .copied()
        .find(|&r| {
            crate::resource::of(crate::resource::ResourceRef(r)).is_some_and(|res| pairs(&res.desc, v))
                && crate::object::try_add_ref(r as crate::object::This)
        })
        .map(Source)
}

#[cfg(windows)]
pub(crate) use card::{castable, create, ready};

#[cfg(windows)]
mod card {
    use std::sync::OnceLock;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::core::{Interface, s};

    use super::{COUNTS, PAIRS, Relaxed};

    /// Marks a host texture made castable (private data on the object: it
    /// goes with the texture).
    const CASTABLE: windows::core::GUID = windows::core::GUID::from_u128(0x5c7a_57a1_7e00_4b1e_9d1c_ca57_ab1e_0001);

    /// The layout a texture made castable starts in, for the state the host
    /// would have made it in (None: one this does not map; made as before).
    fn layout_of(state: D3D12_RESOURCE_STATES) -> Option<D3D12_BARRIER_LAYOUT> {
        const SHADER: i32 = 0x40 | 0x80;
        Some(match state.0 {
            0 => D3D12_BARRIER_LAYOUT_COMMON,
            0x8 => D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS,
            0x400 => D3D12_BARRIER_LAYOUT_COPY_DEST,
            0x800 => D3D12_BARRIER_LAYOUT_COPY_SOURCE,
            0x4 => D3D12_BARRIER_LAYOUT_RENDER_TARGET,
            s if s & !SHADER == 0 => D3D12_BARRIER_LAYOUT_SHADER_RESOURCE,
            _ => return None,
        })
    }

    /// Makes the committed texture `desc` castable to the read formats of
    /// its format's pairs, in `state`, if it is one (a pair's write format
    /// with unordered access) and the probe passed. `None`: not one, or the
    /// driver refused (the caller makes it as before).
    pub(crate) fn create(
        device: &ID3D12Device,
        heap: &D3D12_HEAP_PROPERTIES,
        d: &D3D12_RESOURCE_DESC,
        state: D3D12_RESOURCE_STATES,
        clear: Option<*const D3D12_CLEAR_VALUE>,
    ) -> Option<ID3D12Resource> {
        if !d.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) || !PAIRS.iter().any(|p| p.0 == d.Format.0 as u32) || !ready() {
            return None;
        }
        let refused = || {
            COUNTS[1].fetch_add(1, Relaxed);
            None
        };
        let Some(layout) = layout_of(state) else { return refused() };
        let Ok(device10) = device.cast::<ID3D12Device10>() else { return refused() };
        let formats: Vec<DXGI_FORMAT> = std::iter::once(d.Format)
            .chain(PAIRS.iter().filter(|p| p.0 == d.Format.0 as u32).map(|p| DXGI_FORMAT(p.1 as i32)))
            .collect();
        let d1 = D3D12_RESOURCE_DESC1 {
            Dimension: d.Dimension,
            Alignment: d.Alignment,
            Width: d.Width,
            Height: d.Height,
            DepthOrArraySize: d.DepthOrArraySize,
            MipLevels: d.MipLevels,
            Format: d.Format,
            SampleDesc: d.SampleDesc,
            Layout: d.Layout,
            Flags: d.Flags,
            SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
        };
        let mut out: Option<ID3D12Resource> = None;
        // SAFETY: plain creation; the clear value, if given, is the caller's whole one.
        let made = unsafe {
            device10.CreateCommittedResource3(heap, D3D12_HEAP_FLAG_NONE, &d1, layout, clear, None::<&ID3D12ProtectedResourceSession>, Some(&formats), &mut out)
        };
        match (made, out) {
            (Ok(()), Some(t)) => {
                let yes = 1u8;
                // SAFETY: our own marker, one byte.
                let _ = unsafe { t.SetPrivateData(&CASTABLE, 1, Some((&raw const yes).cast())) };
                COUNTS[0].fetch_add(1, Relaxed);
                Some(t)
            }
            _ => refused(),
        }
    }

    /// Whether `texture` was made castable here.
    pub(crate) fn castable(texture: &ID3D12Resource) -> bool {
        let mut byte = 0u8;
        let mut size = 1u32;
        // SAFETY: a live object; our marker, at most one byte back.
        unsafe { texture.GetPrivateData(&CASTABLE, &mut size, Some((&raw mut byte).cast())) }.is_ok() && byte == 1
    }

    /// Whether the driver takes castable views of [`PAIRS`] (proven once).
    pub(crate) fn ready() -> bool {
        static READY: OnceLock<bool> = OnceLock::new();
        *READY.get_or_init(|| match probe(&crate::texture::device()) {
            Ok(()) => {
                tracing::info!("castable views: the probe passed: R32_UINT written, read through an R9G9B9E5_SHAREDEXP view with the values written");
                true
            }
            Err(why) => {
                tracing::warn!(why, "castable views: the probe failed; views placed in the read format keep textures of their own");
                false
            }
        })
    }

    /// 1.0, 0.5 and 0.25 as R9G9B9E5_SHAREDEXP: exponent 16 (bias 15, nine bits
    /// of mantissa: a step of 2^-8), mantissas 256, 128, 64.
    const PACKED: u32 = 256 | (128 << 9) | (64 << 18) | (16 << 27);
    const WANT: [f32; 3] = [1.0, 0.5, 0.25];
    const SIDE: u32 = 8;

    const SOURCE: &str = "#define RS \"DescriptorTable(SRV(t0)), UAV(u0)\"\n\
    Texture2D<float4> t : register(t0);\n\
    RWByteAddressBuffer o : register(u0);\n\
    [RootSignature(RS)]\n\
    [numthreads(1, 1, 1)]\n\
    void main() { float4 v = t.Load(int3(3, 5, 0)); o.Store3(0, asuint(v.rgb)); o.Store(12, 0x600dd00d); }\n";

    fn probe(device: &ID3D12Device) -> Result<(), &'static str> {
        // SAFETY: plain queries and creation of objects of our own; the list is
        // recorded and run here, and waited for.
        unsafe {
            let mut o12 = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
            device
                .CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS12,
                    (&raw mut o12).cast(),
                    size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
                )
                .map_err(|_| "no OPTIONS12")?;
            if !o12.RelaxedFormatCastingSupported.as_bool() {
                return Err("relaxed format casting is not reported");
            }
            let device10: ID3D12Device10 = device.cast().map_err(|_| "no ID3D12Device10")?;
            let desc = D3D12_RESOURCE_DESC1 {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(SIDE),
                Height: SIDE,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT(PAIRS[0].0 as i32),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            };
            let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
            let mut texture: Option<ID3D12Resource> = None;
            device10
                .CreateCommittedResource3(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_BARRIER_LAYOUT_COMMON,
                    None,
                    None::<&ID3D12ProtectedResourceSession>,
                    Some(&[DXGI_FORMAT(PAIRS[0].0 as i32), DXGI_FORMAT(PAIRS[0].1 as i32)]),
                    &mut texture,
                )
                .map_err(|_| "a castable texture of unordered access is refused")?;
            let texture = texture.ok_or("no texture")?;
            let buffer = |kind: D3D12_HEAP_TYPE, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES| {
                let mut b: Option<ID3D12Resource> = None;
                device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &D3D12_RESOURCE_DESC {
                            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                            Width: 256,
                            Height: 1,
                            DepthOrArraySize: 1,
                            MipLevels: 1,
                            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                            Flags: flags,
                            ..Default::default()
                        },
                        state,
                        None,
                        &mut b,
                    )
                    .ok()?;
                b
            };
            let out = buffer(D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)
                .ok_or("no output buffer")?;
            let back = buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST).ok_or("no read-back buffer")?;
            let views: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 2,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .map_err(|_| "no view heap")?;
            let cpu_views: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                    NodeMask: 0,
                })
                .map_err(|_| "no view heap")?;
            let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            let (cpu0, gpu0) = (views.GetCPUDescriptorHandleForHeapStart(), views.GetGPUDescriptorHandleForHeapStart());
            let cpu1 = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu0.ptr + step };
            let gpu1 = D3D12_GPU_DESCRIPTOR_HANDLE { ptr: gpu0.ptr + step as u64 };
            // Slot 0: the read view, in the other format; slot 1 (and the CPU
            // heap): the written view.
            let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT(PAIRS[0].1 as i32),
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
            };
            device.CreateShaderResourceView(&texture, Some(&srv), cpu0);
            let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT(PAIRS[0].0 as i32),
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            device.CreateUnorderedAccessView(&texture, None, Some(&uav), cpu1);
            let cpu_uav = cpu_views.GetCPUDescriptorHandleForHeapStart();
            device.CreateUnorderedAccessView(&texture, None, Some(&uav), cpu_uav);
            let mut code: Option<ID3DBlob> = None;
            D3DCompile(SOURCE.as_ptr().cast(), SOURCE.len(), s!("cast"), None, None, s!("main"), s!("cs_5_1"), 0, 0, &mut code, None)
                .map_err(|_| "the probe's shader does not compile")?;
            let code = code.ok_or("no shader")?;
            let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes).map_err(|_| "no root signature")?;
            let pso: ID3D12PipelineState = device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
                    ..Default::default()
                })
                .map_err(|_| "no pipeline")?;
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .map_err(|_| "no queue")?;
            let allocator: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).map_err(|_| "no allocator")?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).map_err(|_| "no list")?;
            let barrier = |resource: &ID3D12Resource, from: D3D12_RESOURCE_STATES, to: D3D12_RESOURCE_STATES| D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::transmute_copy(resource),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: from,
                        StateAfter: to,
                    }),
                },
            };
            list.SetDescriptorHeaps(&[Some(views.clone())]);
            list.ResourceBarrier(&[barrier(&texture, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            // The write: through the R32_UINT view (a shader of the layer's).
            list.ClearUnorderedAccessViewUint(gpu1, cpu_uav, &texture, &[PACKED; 4], &[]);
            list.ResourceBarrier(&[barrier(
                &texture,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            )]);
            // The read: a shader of ours through the other format's view.
            list.SetComputeRootSignature(&root);
            list.SetPipelineState(&pso);
            list.SetComputeRootDescriptorTable(0, gpu0);
            list.SetComputeRootUnorderedAccessView(1, out.GetGPUVirtualAddress());
            list.Dispatch(1, 1, 1);
            list.ResourceBarrier(&[barrier(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            list.CopyBufferRegion(&back, 0, &out, 0, 16);
            list.Close().map_err(|_| "the list does not close")?;
            queue.ExecuteCommandLists(&[Some(list.cast().map_err(|_| "no list")?)]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(|_| "no fence")?;
            let event: HANDLE = CreateEventW(None, false, false, None).map_err(|_| "no event")?;
            let waited = queue
                .Signal(&fence, 1)
                .and_then(|()| fence.SetEventOnCompletion(1, event))
                .map(|()| WaitForSingleObject(event, 10_000).0);
            let _ = windows::Win32::Foundation::CloseHandle(event);
            let waited = waited.map_err(|_| "no signal or wait")?;
            if waited != 0 {
                return Err("the probe's list did not finish");
            }
            if device.GetDeviceRemovedReason().is_err() {
                return Err("the device was lost");
            }
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).map_err(|_| "no read-back")?;
            let words = std::slice::from_raw_parts(data.cast::<u32>(), 4).to_vec();
            back.Unmap(0, None);
            if words[3] != 0x600d_d00d {
                return Err("the shader did not run");
            }
            let got: Vec<f32> = words[..3].iter().map(|w| f32::from_bits(*w)).collect();
            tracing::info!(?got, want = ?WANT, "castable views probe: the values read through the cast view");
            if got.iter().zip(WANT).any(|(g, w)| (g - w).abs() > 1e-6) {
                return Err("the cast view reads other values than written");
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tex(dimension: u32, w: u64, h: u32, depth: u16, mips: u16, format: u32, flags: u32) -> ResourceDesc {
        ResourceDesc { dimension, alignment: 0, width: w, height: h, depth_or_array_size: depth, mip_levels: mips, format, sample_count: 1, sample_quality: 0, layout: 0, flags }
    }

    #[test]
    fn pairs_by_shape_and_format() {
        let w = tex(3, 256, 128, 6, 4, 42, UNORDERED);
        assert!(source_shape(&w));
        assert!(!source_shape(&tex(3, 256, 128, 6, 4, 42, 0)), "not written through unordered access");
        assert!(!source_shape(&tex(3, 256, 128, 6, 4, 41, UNORDERED)), "another format");
        assert!(pairs(&w, &tex(3, 256, 128, 6, 4, 67, 0)));
        assert!(!pairs(&w, &tex(3, 256, 128, 6, 4, 42, 0)), "read in its own format");
        assert!(!pairs(&w, &tex(3, 128, 128, 6, 4, 67, 0)), "another size");
        assert!(!pairs(&w, &tex(3, 256, 128, 1, 4, 67, 0)), "other layers");
        assert!(!pairs(&w, &tex(3, 256, 128, 6, 1, 67, 0)), "other levels");
        assert!(!pairs(&w, &tex(4, 256, 128, 6, 4, 67, 0)), "another dimension");
    }

    #[test]
    fn sources_kept_by_address() {
        let w = tex(3, 64, 64, 1, 1, 42, UNORDERED);
        note(0x1000, 0xabc000, &w);
        note(0x2000, 0xabc000, &w);
        note(0x3000, 0xdef000, &tex(3, 64, 64, 1, 1, 28, UNORDERED));
        {
            let s = SOURCES.lock().unwrap();
            assert_eq!(s.get(&0xabc000), Some(&vec![0x1000, 0x2000]));
            assert!(!s.contains_key(&0xdef000), "not a pair's write format");
        }
        forget(0x1000, 0xabc000, &w);
        forget(0x2000, 0xabc000, &w);
        assert!(!SOURCES.lock().unwrap().contains_key(&0xabc000));
    }
}
