//! Castable views (`VICTORY_CAST_VIEWS=1|alt`, off by default).
//!
//! The title writes some textures as R32_UINT with compute shaders (which
//! cannot write the shared-exponent format) and samples the same memory
//! through views placed there in R9G9B9E5_SHAREDEXP (`crate::resource::alias_of`).
//! On the host these are two textures, so what the shaders wrote is copied
//! over before every read (`crate::texture::alias`: texture to buffer to
//! texture, 83 copies a frame in a house, 4-11 ms of the card's frame). With
//! this switch the written texture is made castable to the read format, and
//! the slot reads it directly through a view in that format: nothing is
//! copied, and the bytes read are the bytes written.
//!
//! [`ready`] proves on this device, once, before anything relies on it, that
//! the driver takes it: relaxed format casting is reported, a texture of
//! unordered access made castable to the read format is accepted, a write
//! through its R32_UINT view lands, and a shader reading it through a view in
//! the read format gets the values that write encodes.

use std::sync::OnceLock;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, s};

/// 0 off, 1 on, 2 in turn (`alt`).
pub(crate) fn mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_CAST_VIEWS").as_deref().map(str::trim) {
        Ok("1") => 1,
        Ok("alt") => 2,
        _ => 0,
    })
}

/// The pairs of formats a written texture is made castable for: the format
/// it is written in, the one a placed view reads it in.
pub(crate) const PAIRS: [(DXGI_FORMAT, DXGI_FORMAT); 1] = [(DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R9G9B9E5_SHAREDEXP)];

/// Whether the driver takes castable views of [`PAIRS`] (proven once, with
/// the switch set; false without it).
pub(crate) fn ready() -> bool {
    static READY: OnceLock<bool> = OnceLock::new();
    *READY.get_or_init(|| {
        if mode() == 0 {
            return false;
        }
        let Some(host) = crate::host::host() else { return false };
        match probe(&host.device) {
            Ok(()) => {
                tracing::info!("castable views (VICTORY_CAST_VIEWS): the probe passed: R32_UINT written, read through an R9G9B9E5_SHAREDEXP view with the values written");
                true
            }
            Err(why) => {
                tracing::warn!(why, "castable views (VICTORY_CAST_VIEWS): the probe failed; the copies stay");
                false
            }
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
            Format: PAIRS[0].0,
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
                Some(&[PAIRS[0].0, PAIRS[0].1]),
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
            Format: PAIRS[0].1,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
        };
        device.CreateShaderResourceView(&texture, Some(&srv), cpu0);
        let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: PAIRS[0].0,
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
        queue.Signal(&fence, 1).map_err(|_| "no signal")?;
        fence.SetEventOnCompletion(1, event).map_err(|_| "no wait")?;
        let waited = WaitForSingleObject(event, 10_000).0;
        let _ = windows::Win32::Foundation::CloseHandle(event);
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
