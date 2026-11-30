//! How shaders read the title's constant buffers (PM, 2026-11-29; `docs/phase2-digest.md` section 16).
//!
//! The title's constant buffers sit on 16 bytes; D3D12 asks 256 of a constant buffer view's
//! address and size. On vkd3d-proton with the NVIDIA driver a constant buffer view at a 16-byte
//! offset reads right (2.1, M), against the rules. The new core uses that (**off-spec CBVs**) where
//! the stack it runs on still allows it, and only there:
//!
//! - [`decide`] runs at host device creation, before any translation: it makes a constant buffer
//!   view at +16 bytes in a table and a root constant buffer at +16 bytes, has a compute shader read
//!   their first and last rows, and compares with what was written. It logs what the stack is
//!   (adapter, driver version as DXGI reports it, the `d3d12.dll` loaded) beside the result.
//! - Pass: [`Constants::OffSpecCbv`]. The translator reads constant buffers as constant buffers
//!   (`victory_shader::emit::set_raw_constants(false)`), root constant buffers stay root CBVs;
//!   views are made at the title's address with the size rounded up to 256 (a size that is not a
//!   multiple of 256 is refused by vkd3d-proton: 2.1, M). Session 2.6 makes the views, 2.8 binds.
//! - Fail (or `VICTORY_CONSTANTS=raw`): [`Constants::Raw`], T2's raw views
//!   (`set_raw_constants(true)`), with a warning: on capture C they cost 1.7 ms of card time and
//!   changed the picture (section 16).
//!
//! What off-spec costs: reads past the title's size up to the next 256 bytes see the memory there,
//! where the console reads 0 (I: no title shader is known to read past its constants).

use std::sync::OnceLock;

/// How constant buffers are read (see the module notes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Constants {
    /// Constant buffer views at the title's 16-byte offsets, size rounded up to 256.
    OffSpecCbv,
    /// Raw views at the title's slots, read with raw loads (T2).
    Raw,
}

impl Constants {
    /// Whether the translator reads constant buffers as raw views.
    pub fn raw(self) -> bool {
        self == Constants::Raw
    }
}

static CHOSEN: OnceLock<Constants> = OnceLock::new();

/// The choice [`decide`] made; None before the host device exists.
pub fn chosen() -> Option<Constants> {
    CHOSEN.get().copied()
}

/// The size of a constant buffer view of `title` bytes on the off-spec path: rounded up to 256
/// (and at least 256), capped at D3D12's 64 KiB.
pub fn view_size(title: u32) -> u32 {
    title.clamp(1, 64 << 10).next_multiple_of(256)
}

/// The probe's verdict and the stack's identity as a choice: `forced` is `VICTORY_CONSTANTS`.
fn choose(probe: Result<(), String>, forced: Option<&str>) -> (Constants, String) {
    match (forced, probe) {
        (Some("raw"), _) => (Constants::Raw, "raw views (VICTORY_CONSTANTS=raw)".into()),
        (_, Ok(())) => (Constants::OffSpecCbv, "constant buffer views at 16-byte offsets (the probe read right)".into()),
        (_, Err(why)) => (
            Constants::Raw,
            format!("raw views: this stack does not read constant buffer views at 16-byte offsets right ({why}); T2's path costs card time and changed capture C's picture"),
        ),
    }
}

/// Decides how constants are read, once, on the host device before anything is translated, and
/// tells the translator.
#[cfg(windows)]
pub(crate) fn decide(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    queue: &windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue,
) -> Constants {
    *CHOSEN.get_or_init(|| {
        let forced = std::env::var("VICTORY_CONSTANTS").ok();
        let probe = if forced.as_deref() == Some("raw") { Ok(()) } else { probe::run(device, queue) };
        let (chosen, why) = choose(probe, forced.as_deref());
        let stack = probe::stack(device);
        if chosen == Constants::OffSpecCbv {
            tracing::info!("constants: {why}; stack: {stack}");
        } else {
            tracing::warn!("constants: {why}; stack: {stack}");
        }
        victory_shader::emit::set_raw_constants(chosen.raw());
        chosen
    })
}

#[cfg(windows)]
mod probe {
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::Win32::Graphics::Dxgi::*;
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::core::{Interface, s};

    /// Reads rows 0 and 15 of a table CBV (`t`) and a root CBV (`r`), each 256 bytes at +16.
    const SOURCE: &str = r"
struct Rows { uint4 row[16]; };
ConstantBuffer<Rows> t : register(b0);
ConstantBuffer<Rows> r : register(b1);
RWByteAddressBuffer o : register(u0);
[numthreads(1, 1, 1)]
void main() {
    o.Store4(0, t.row[0]);
    o.Store4(16, t.row[15]);
    o.Store4(32, r.row[0]);
    o.Store4(48, r.row[15]);
}
";

    /// Bytes of the source buffer; dword `i` holds [`word`]`(i)`.
    const SIZE: u64 = 8192;
    /// Where the table's and the root's views begin: 16 bytes past a 256-byte boundary.
    const TABLE_AT: u64 = 16;
    const ROOT_AT: u64 = 4096 + 16;

    fn word(i: u64) -> u32 {
        0x7E57_0000 ^ i as u32
    }

    /// What the shader must store: rows 0 and 15 of each view.
    fn expected() -> [u32; 16] {
        let mut out = [0; 16];
        for (n, at) in [TABLE_AT, TABLE_AT + 240, ROOT_AT, ROOT_AT + 240].into_iter().enumerate() {
            for k in 0..4 {
                out[n * 4 + k] = word(at / 4 + k as u64);
            }
        }
        out
    }

    fn buffer(device: &ID3D12Device, heap: D3D12_HEAP_TYPE, size: u64, uav: bool, state: D3D12_RESOURCE_STATES) -> windows::core::Result<ID3D12Resource> {
        let props = D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: if uav { D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS } else { D3D12_RESOURCE_FLAG_NONE },
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: valid descriptions; the out pointer is ours.
        unsafe { device.CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut made)? };
        made.ok_or_else(windows::core::Error::empty)
    }

    /// The probe: Ok if both views read right.
    pub(super) fn run(device: &ID3D12Device, queue: &ID3D12CommandQueue) -> Result<(), String> {
        let got = read(device, queue).map_err(|e| format!("the probe failed to run: {e}"))?;
        let want = expected();
        let wrong: Vec<&str> = ["table row 0", "table row 15", "root row 0", "root row 15"]
            .into_iter()
            .enumerate()
            .filter(|(n, _)| got[n * 4..n * 4 + 4] != want[n * 4..n * 4 + 4])
            .map(|(_, what)| what)
            .collect();
        if wrong.is_empty() { Ok(()) } else { Err(format!("wrong: {}", wrong.join(", "))) }
    }

    fn read(device: &ID3D12Device, queue: &ID3D12CommandQueue) -> windows::core::Result<[u32; 16]> {
        // SAFETY: D3D12 calls on objects made here, with valid descriptions; the mapped ranges are
        // inside the buffers; the event and fence live through the wait.
        unsafe {
            let mut code: Option<ID3DBlob> = None;
            D3DCompile(SOURCE.as_ptr().cast(), SOURCE.len(), s!("constants"), None, None, s!("main"), s!("cs_5_1"), 0, 0, &mut code, None)?;
            let code = code.ok_or_else(windows::core::Error::empty)?;
            let ranges = [
                D3D12_DESCRIPTOR_RANGE {
                    RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_CBV,
                    NumDescriptors: 1,
                    BaseShaderRegister: 0,
                    RegisterSpace: 0,
                    OffsetInDescriptorsFromTableStart: 0,
                },
                D3D12_DESCRIPTOR_RANGE {
                    RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
                    NumDescriptors: 1,
                    BaseShaderRegister: 0,
                    RegisterSpace: 0,
                    OffsetInDescriptorsFromTableStart: 1,
                },
            ];
            let params = [
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 2, pDescriptorRanges: ranges.as_ptr() },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                },
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV,
                    Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 1, RegisterSpace: 0 } },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                },
            ];
            let desc = D3D12_ROOT_SIGNATURE_DESC { NumParameters: 2, pParameters: params.as_ptr(), ..Default::default() };
            let mut blob: Option<ID3DBlob> = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
            let blob = blob.ok_or_else(windows::core::Error::empty)?;
            let root: ID3D12RootSignature = device
                .CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()))?;
            let pso: ID3D12PipelineState = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.GetBufferPointer(), BytecodeLength: code.GetBufferSize() },
                ..Default::default()
            })?;

            let source = buffer(device, D3D12_HEAP_TYPE_UPLOAD, SIZE, false, D3D12_RESOURCE_STATE_GENERIC_READ)?;
            let mut at = std::ptr::null_mut();
            source.Map(0, None, Some(&mut at))?;
            let words = std::slice::from_raw_parts_mut(at.cast::<u32>(), (SIZE / 4) as usize);
            for (i, w) in words.iter_mut().enumerate() {
                *w = word(i as u64);
            }
            source.Unmap(0, None);
            let out = buffer(device, D3D12_HEAP_TYPE_DEFAULT, 256, true, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
            let back = buffer(device, D3D12_HEAP_TYPE_READBACK, 256, false, D3D12_RESOURCE_STATE_COPY_DEST)?;

            let heap: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 2,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?;
            let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            let cpu = heap.GetCPUDescriptorHandleForHeapStart();
            let va = source.GetGPUVirtualAddress();
            // The off-spec view: an address 16 bytes past a 256-byte boundary.
            device.CreateConstantBufferView(
                Some(&D3D12_CONSTANT_BUFFER_VIEW_DESC { BufferLocation: va + TABLE_AT, SizeInBytes: 256 }),
                cpu,
            );
            device.CreateUnorderedAccessView(
                &out,
                None,
                Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV { FirstElement: 0, NumElements: 64, Flags: D3D12_BUFFER_UAV_FLAG_RAW, ..Default::default() },
                    },
                }),
                D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu.ptr + step },
            );

            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, &pso)?;
            list.SetDescriptorHeaps(&[Some(heap.clone())]);
            list.SetComputeRootSignature(&root);
            list.SetComputeRootDescriptorTable(0, heap.GetGPUDescriptorHandleForHeapStart());
            list.SetComputeRootConstantBufferView(1, va + ROOT_AT);
            list.Dispatch(1, 1, 1);
            let barrier = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::transmute_copy(&out),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                    }),
                },
            };
            list.ResourceBarrier(&[barrier]);
            list.CopyResource(&back, &out);
            list.Close()?;
            queue.ExecuteCommandLists(&[Some(list.cast()?)]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            queue.Signal(&fence, 1)?;
            let event = CreateEventW(None, false, false, None)?;
            fence.SetEventOnCompletion(1, event)?;
            // A probe that has not finished in 10 s counts as failed.
            WaitForSingleObject(event, 10_000);
            let _ = windows::Win32::Foundation::CloseHandle(event);
            if fence.GetCompletedValue() < 1 {
                return Err(windows::core::Error::empty());
            }
            let mut at = std::ptr::null_mut();
            back.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 64 }), Some(&mut at))?;
            let mut got = [0u32; 16];
            got.copy_from_slice(std::slice::from_raw_parts(at.cast::<u32>(), 16));
            back.Unmap(0, Some(&D3D12_RANGE::default()));
            Ok(got)
        }
    }

    /// What the stack is, for the log: the adapter, the driver version DXGI reports, the
    /// `d3d12.dll` loaded.
    pub(super) fn stack(device: &ID3D12Device) -> String {
        // SAFETY: plain queries.
        unsafe {
            let luid = device.GetAdapterLuid();
            let adapter = CreateDXGIFactory1::<IDXGIFactory4>().and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(luid));
            let (name, ids, driver) = match &adapter {
                Ok(a) => {
                    let d = a.GetDesc1().unwrap_or_default();
                    let end = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
                    let driver = a
                        .CheckInterfaceSupport(&IDXGIDevice::IID)
                        .map(|v| {
                            let v = v as u64;
                            format!("{}.{}.{}.{}", v >> 48, (v >> 32) & 0xFFFF, (v >> 16) & 0xFFFF, v & 0xFFFF)
                        })
                        .unwrap_or_else(|_| "?".into());
                    (String::from_utf16_lossy(&d.Description[..end]), format!("{:04x}:{:04x}", d.VendorId, d.DeviceId), driver)
                }
                Err(_) => ("?".into(), "?".into(), "?".into()),
            };
            let module = windows::Win32::System::LibraryLoader::GetModuleHandleW(windows::core::w!("d3d12.dll"))
                .ok()
                .map(|m| {
                    let mut path = [0u16; 512];
                    let n = windows::Win32::System::LibraryLoader::GetModuleFileNameW(Some(m), &mut path) as usize;
                    String::from_utf16_lossy(&path[..n])
                })
                .unwrap_or_else(|| "?".into());
            format!("{name} ({ids}), driver {driver}, d3d12 {module}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_probe_decides_unless_raw_is_forced() {
        assert_eq!(choose(Ok(()), None).0, Constants::OffSpecCbv);
        assert_eq!(choose(Err("wrong: root row 0".into()), None).0, Constants::Raw);
        assert_eq!(choose(Ok(()), Some("raw")).0, Constants::Raw);
        // Anything but `raw` does not skip the probe's verdict.
        assert_eq!(choose(Err("x".into()), Some("cbv")).0, Constants::Raw);
        assert!(choose(Err("wrong: table row 0".into()), None).1.contains("table row 0"));
    }

    #[test]
    fn off_spec_views_are_rounded_up_to_256() {
        assert_eq!(view_size(0), 256);
        assert_eq!(view_size(16), 256);
        assert_eq!(view_size(256), 256);
        assert_eq!(view_size(272), 512);
        assert_eq!(view_size(1 << 20), 64 << 10);
    }
}
