//! How shaders read the title's constant buffers (PM, 2026-11-29; `docs/phase2-digest.md` section 16).
//!
//! The title's constant buffers sit on 16 bytes; D3D12 asks 256 of a constant buffer view's
//! address and size. On vkd3d-proton with the NVIDIA driver a constant buffer view at a 16-byte
//! offset reads right (2.1, M), against the rules. The new core uses that (**off-spec CBVs**) where
//! the stack it runs on still allows it, and only there:
//!
//! - [`decide`] runs at host device creation, before any translation: a console program
//!   ([`probe_program`]), translated as the title's are and bound with the new core's root layout,
//!   reads the first and last rows of a constant buffer view at +16 bytes (picked from the heap
//!   through a table, as title shaders do) and of a root constant buffer at +16 bytes, both in card
//!   memory, and the result is compared with what was written. (A first probe written as an SM 5.1
//!   shader with a descriptor table read the table view wrong on this stack; it was not the path
//!   title shaders take.) It logs what the stack is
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

/// The probe's console program (wave32, one thread): the table at `s0` (user data 0) holds a constant
/// buffer at entry 0 and a raw UAV at entry 1; a root constant buffer's address is in `s[4:5]` (root
/// parameter 1). It reads rows 0 and 15 of each constant buffer and stores them at bytes 0, 16 (table)
/// and 32, 48 (root) of the UAV. Hand-built GFX10 words, no title data.
pub fn probe_program() -> victory_shader::native::NativeProgram {
    use victory_shader::native::{ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource};
    let s_mov = |d: u32, s: u32| 0xBE80_0300 | d << 16 | s;
    let s_load_x4 = |d: u32, base: u32, at: u32| [0xF408_0000 | d << 6 | base >> 1, 0xFA00_0000 | at];
    let s_buffer_load_x4 = |d: u32, base: u32, at: u32| [0xF428_0000 | d << 6 | base >> 1, 0xFA00_0000 | at];
    let v_mov = |d: u32, s: u32| 0x7E00_0200 | d << 17 | s;
    // buffer_store_dwordx4 v[d:d+3], off, s[12:15], 0 offset:at
    let store_x4 = |d: u32, at: u32| [0xE078_0000 | at, 0x8003_0000 | d << 8];
    let mut w = vec![s_mov(2, 0), s_mov(3, 0x80)];
    w.extend(s_load_x4(8, 2, 0));
    w.extend(s_load_x4(12, 2, 32));
    // The root constant buffer's descriptor in s[24:27], built around s[4:5].
    w.extend([0x8819_FF05, 0x0010_0000, s_mov(24, 4), s_mov(26, 0xC1), s_mov(27, 0xFF), 0x1101_4FAC]);
    w.extend(s_buffer_load_x4(16, 8, 0));
    w.extend(s_buffer_load_x4(20, 8, 240));
    w.extend(s_buffer_load_x4(28, 24, 0));
    w.extend(s_buffer_load_x4(32, 24, 240));
    for i in 0..8 {
        w.push(v_mov(4 + i, 16 + i));
        w.push(v_mov(12 + i, 28 + i));
    }
    for (n, at) in [0, 16, 32, 48].into_iter().enumerate() {
        w.extend(store_x4(4 + 4 * n as u32, at));
    }
    w.push(0xBF81_0000); // s_endpgm
    let param = |root, sgprs, user_data, slot| RootParam { root, table_offset_dwords: 0, sgprs, base_register: 0, user_data, slot };
    let used = |kind, root, table_offset_dwords, user_data| UsedResource {
        kind,
        root,
        table_offset_dwords,
        lower_bound: 0,
        stride: 0,
        dwords: 4,
        user_data,
        slot: 0,
    };
    NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 32,
        layout: vec![param(RootType::Table, 1, 0, 0), param(RootType::Descriptor, 2, 4, 1)],
        used: vec![
            used(ResourceType::Cbv, RootType::Table, 0, 0),
            used(ResourceType::Uav, RootType::Table, 8, 0),
            used(ResourceType::Cbv, RootType::Descriptor, 0, 4),
        ],
        io: StageIo::Cs(ComputeIo { rsrc2: 2 << 1, threads: [1, 1, 1] }),
        code: w.iter().flat_map(|x| x.to_le_bytes()).collect(),
    }
}

/// [`probe_program`] translated as the title's programs are, with constant buffers read as constant
/// buffers.
pub(crate) fn probe_shader() -> Result<victory_shader::emit::HostShader, String> {
    use victory_shader::{emit, io, resource, spill, structure};
    let native = probe_program();
    let c = victory_shader::Container { digest: [0; 16], version: (1, 0), parts: Vec::new() };
    let was = victory_shader::emit::raw_constants();
    victory_shader::emit::set_raw_constants(false);
    let out = (|| {
        let p = spill::build(&native)?;
        let st = structure::structure(&p)?;
        let res = resource::track(&p, &native.layout, native.stage, Some(&st))?;
        let io = io::raise(&p, &native)?;
        emit::emit(&c, &native, &p, &st, &io, &res)
    })();
    victory_shader::emit::set_raw_constants(was);
    out.map_err(|e| format!("the probe does not translate: {e}"))
}

/// The harness (session 2.7): runs the probe's program ([`probe_program`]) as `pipeline`, a host
/// pipeline made by `pipeline::from_native` on `device`, with the probe's data (a constant buffer
/// view at +16 in a table and a root constant buffer at +16); Ok if what it stored is right.
/// Needs the off-spec path (the program reads a root constant buffer).
#[cfg(windows)]
pub fn run_probe_as(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    queue: &windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue,
    pipeline: &crate::pipeline::PipelineInfo,
) -> Result<(), String> {
    let stage = pipeline.stages.first().ok_or("a pipeline without stages")?;
    let user = stage.user_data.map(|(p, _)| p);
    let cbv = stage.root_cbvs.first().map(|&(_, p)| p).ok_or("the pipeline has no root constant buffer")?;
    let got = probe::run_on(device, queue, &pipeline.root, &pipeline.pso, user, cbv, &stage.translated().host)?;
    probe::check(got)
}

#[cfg(windows)]
mod probe {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::Win32::Graphics::Dxgi::*;
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::core::Interface;

    use super::Constants;
    use crate::pipeline::root_layout;

    /// Bytes of the source buffer; dword `i` holds [`word`]`(i)`.
    const SIZE: u64 = 8192;
    /// Where the table's and the root's constant buffers begin: 16 bytes past a 256-byte boundary.
    const TABLE_AT: u64 = 16;
    const ROOT_AT: u64 = 4096 + 16;

    fn word(i: u64) -> u32 {
        0x7E57_0000 ^ i as u32
    }

    /// What the program must store: rows 0 and 15 of each constant buffer.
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

    fn transition(res: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    // SAFETY: a borrowed interface pointer, alive while the barrier is recorded.
                    pResource: unsafe { std::mem::transmute_copy(res) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        }
    }

    /// The probe: Ok if both constant buffers read right.
    pub(super) fn run(device: &ID3D12Device, queue: &ID3D12CommandQueue) -> Result<(), String> {
        check(read(device, queue)?)
    }

    /// Ok if `got` is what the program must store.
    pub(super) fn check(got: [u32; 16]) -> Result<(), String> {
        let want = expected();
        let wrong: Vec<&str> = ["table row 0", "table row 15", "root row 0", "root row 15"]
            .into_iter()
            .enumerate()
            .filter(|(n, _)| got[n * 4..n * 4 + 4] != want[n * 4..n * 4 + 4])
            .map(|(_, what)| what)
            .collect();
        if wrong.is_empty() { Ok(()) } else { Err(format!("wrong: {}", wrong.join(", "))) }
    }

    fn read(device: &ID3D12Device, queue: &ID3D12CommandQueue) -> Result<[u32; 16], String> {
        let e = |e: windows::core::Error| format!("the probe failed to run: {e}");
        let shader = super::probe_shader()?;
        let layout = root_layout::layout(&[(&shader, D3D12_SHADER_VISIBILITY_ALL.0)], Constants::OffSpecCbv)?;
        let user = layout.stages[0].user_data.map(|(p, _)| p);
        let cbv = layout.stages[0].cbvs.first().map(|&(_, p)| p).ok_or("the probe has no root constant buffer")?;
        let blob = root_layout::serialize(&layout, &[], true).map_err(e)?;
        // SAFETY: plain creation with valid descriptions.
        let (root, pso) = unsafe {
            let root: ID3D12RootSignature = device.CreateRootSignature(0, &blob).map_err(e)?;
            let pso: ID3D12PipelineState = device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: shader.dxil.as_ptr().cast(), BytecodeLength: shader.dxil.len() },
                    ..Default::default()
                })
                .map_err(e)?;
            (root, pso)
        };
        run_on(device, queue, &root, &pso, user, cbv, &shader)
    }

    /// The probe's program run as `pso` under `root` (user data at parameter `user`, the root
    /// constant buffer at `cbv`): what it stored.
    pub(super) fn run_on(
        device: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        root: &ID3D12RootSignature,
        pso: &ID3D12PipelineState,
        user: Option<u32>,
        cbv: u32,
        shader: &victory_shader::emit::HostShader,
    ) -> Result<[u32; 16], String> {
        let e = |e: windows::core::Error| format!("the probe failed to run: {e}");
        // SAFETY: D3D12 calls on objects made here, with valid descriptions; the mapped ranges are
        // inside the buffers; the event and fence live through the wait.
        unsafe {

            // The constants in card memory, as the mirror holds them.
            let upload = buffer(device, D3D12_HEAP_TYPE_UPLOAD, SIZE, false, D3D12_RESOURCE_STATE_GENERIC_READ).map_err(e)?;
            let mut at = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut at)).map_err(e)?;
            for (i, w) in std::slice::from_raw_parts_mut(at.cast::<u32>(), (SIZE / 4) as usize).iter_mut().enumerate() {
                *w = word(i as u64);
            }
            upload.Unmap(0, None);
            let source = buffer(device, D3D12_HEAP_TYPE_DEFAULT, SIZE, false, D3D12_RESOURCE_STATE_COMMON).map_err(e)?;
            let out = buffer(device, D3D12_HEAP_TYPE_DEFAULT, 256, true, D3D12_RESOURCE_STATE_UNORDERED_ACCESS).map_err(e)?;
            let back = buffer(device, D3D12_HEAP_TYPE_READBACK, 256, false, D3D12_RESOURCE_STATE_COPY_DEST).map_err(e)?;

            let heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 2,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .map_err(e)?;
            let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            let cpu = heap.GetCPUDescriptorHandleForHeapStart();
            let va = source.GetGPUVirtualAddress();
            // The off-spec view: 16 bytes past a 256-byte boundary, size 256.
            device.CreateConstantBufferView(
                Some(&D3D12_CONSTANT_BUFFER_VIEW_DESC { BufferLocation: va + TABLE_AT, SizeInBytes: super::view_size(256) }),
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

            // User data: the table at heap slot 0 (its byte offset in 32-byte console records).
            let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
            for u in &shader.user_data {
                if u.root == victory_shader::native::RootType::Table {
                    ud[u.index as usize] = 0;
                }
            }

            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).map_err(e)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, pso).map_err(e)?;
            list.ResourceBarrier(&[transition(&source, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
            list.CopyBufferRegion(&source, 0, &upload, 0, SIZE);
            list.ResourceBarrier(&[transition(&source, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
            list.SetDescriptorHeaps(&[Some(heap.clone())]);
            list.SetComputeRootSignature(root);
            if let Some(p) = user {
                list.SetComputeRoot32BitConstants(p, ud.len() as u32, ud.as_ptr().cast(), 0);
            }
            // The off-spec root constant buffer: 16 bytes past a 256-byte boundary.
            list.SetComputeRootConstantBufferView(cbv, va + ROOT_AT);
            list.Dispatch(1, 1, 1);
            list.ResourceBarrier(&[transition(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            list.CopyResource(&back, &out);
            list.Close().map_err(e)?;
            queue.ExecuteCommandLists(&[Some(list.cast().map_err(e)?)]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(e)?;
            queue.Signal(&fence, 1).map_err(e)?;
            let event = CreateEventW(None, false, false, None).map_err(e)?;
            fence.SetEventOnCompletion(1, event).map_err(e)?;
            // A probe that has not finished in 10 s counts as failed.
            WaitForSingleObject(event, 10_000);
            let _ = windows::Win32::Foundation::CloseHandle(event);
            if fence.GetCompletedValue() < 1 {
                return Err("the probe did not finish in 10 s".into());
            }
            let mut at = std::ptr::null_mut();
            back.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 64 }), Some(&mut at)).map_err(e)?;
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

    /// The probe program translates with constant buffers read as constant buffers: one root CBV
    /// (root parameter 1), the table through the heap, user data for the table.
    #[test]
    fn the_probe_program_translates_as_title_programs_do() {
        let s = probe_shader().expect("translates");
        assert_eq!(s.root_cbvs, vec![1]);
        assert!(s.root_srvs.is_empty());
        assert!(s.user_data_dwords() > 0);
        let l = crate::pipeline::root_layout::layout(&[(&s, 0)], Constants::OffSpecCbv).unwrap();
        assert_eq!(l.stages[0].cbvs.len(), 1);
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
