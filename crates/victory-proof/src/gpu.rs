//! The host D3D12 side of the test bed: device, one direct queue, a shader-visible view heap,
//! buffers (committed, reserved with tile mappings), views at any offset, timestamps.
//!
//! Plain and explicit on purpose: each call is the D3D12 call a core would make, so what passes here
//! is what the stack (vkd3d-proton on this machine) accepts.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use victory_shader::emit::host::Host;
use victory_shader::native::NativeProgram;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

pub type R<T> = Result<T, String>;

pub fn err(e: windows::core::Error) -> String {
    format!("{:#x} {}", e.code().0, e.message())
}

/// 64 KiB, the tile size of reserved resources.
pub const TILE: u64 = D3D12_TILED_RESOURCE_TILE_SIZE_IN_BYTES as u64;

/// Views in the shader-visible heap.
pub const VIEWS: u32 = 1 << 16;

/// A translated program and its pipeline.
pub struct Program {
    pub root: ID3D12RootSignature,
    pub pso: ID3D12PipelineState,
    pub shader: victory_shader::emit::HostShader,
}

pub struct Gpu {
    pub host: Host,
    pub dev: ID3D12Device,
    pub queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    value: Cell<u64>,
    /// Lists submitted without a wait, kept alive until the next [`Gpu::wait`].
    pending: RefCell<Vec<(ID3D12CommandAllocator, ID3D12GraphicsCommandList)>>,
    pub views: ID3D12DescriptorHeap,
    /// A CPU-only heap: with [`Gpu::set_copied`] views are made there and copied into `views` with
    /// `CopyDescriptorsSimple`, as a core that keeps descriptors as data would place them.
    stage: ID3D12DescriptorHeap,
    copied: Cell<bool>,
    view_size: usize,
    timestamps: ID3D12QueryHeap,
    pub ts_frequency: u64,
}

pub fn buffer_desc(size: u64, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    }
}

pub fn transition(
    r: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer; the barrier never releases it.
                pResource: unsafe { std::mem::transmute_copy(r) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

pub fn uav_barrier(r: &ID3D12Resource) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(r) },
            }),
        },
    }
}

/// One tile mapping: `count` tiles of the reserved resource from tile `at` onto the heap from
/// its tile `heap_tile`.
#[derive(Clone, Copy, Debug)]
pub struct Bind {
    pub at: u32,
    pub heap_tile: u32,
    pub count: u32,
}

impl Gpu {
    pub fn new() -> R<Gpu> {
        let host = Host::new(false)?;
        let dev = host.device.clone();
        // SAFETY: D3D12 calls with valid descriptions.
        unsafe {
            let queue: ID3D12CommandQueue = dev
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .map_err(err)?;
            let fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(err)?;
            let views = dev
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: VIEWS,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    ..Default::default()
                })
                .map_err(err)?;
            let stage = dev
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: VIEWS,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                    ..Default::default()
                })
                .map_err(err)?;
            let view_size =
                dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            let mut timestamps: Option<ID3D12QueryHeap> = None;
            dev.CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC {
                    Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                    Count: 1024,
                    NodeMask: 0,
                },
                &mut timestamps,
            )
            .map_err(err)?;
            let ts_frequency = queue.GetTimestampFrequency().map_err(err)?;
            Ok(Gpu {
                host,
                dev,
                queue,
                fence,
                value: Cell::new(0),
                pending: RefCell::new(Vec::new()),
                views,
                stage,
                copied: Cell::new(false),
                view_size,
                timestamps: timestamps.ok_or("no query heap")?,
                ts_frequency,
            })
        }
    }

    /// The adapter's description and the tiled-resources tier.
    pub fn describe(&self) -> String {
        // SAFETY: plain queries.
        unsafe {
            let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
            let _ = self.dev.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS,
                (&raw mut o).cast(),
                size_of_val(&o) as u32,
            );
            let mut va = D3D12_FEATURE_DATA_GPU_VIRTUAL_ADDRESS_SUPPORT::default();
            let _ = self.dev.CheckFeatureSupport(
                D3D12_FEATURE_GPU_VIRTUAL_ADDRESS_SUPPORT,
                (&raw mut va).cast(),
                size_of_val(&va) as u32,
            );
            let name = windows::Win32::Graphics::Dxgi::CreateDXGIFactory2::<
                windows::Win32::Graphics::Dxgi::IDXGIFactory4,
            >(windows::Win32::Graphics::Dxgi::DXGI_CREATE_FACTORY_FLAGS(0))
            .ok()
            .and_then(|f| {
                f.EnumAdapterByLuid::<windows::Win32::Graphics::Dxgi::IDXGIAdapter1>(
                    self.dev.GetAdapterLuid(),
                )
                .ok()
            })
            .and_then(|a| a.GetDesc1().ok())
            .map(|d| {
                let n = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
                format!(
                    "{} ({} MiB card memory)",
                    String::from_utf16_lossy(&d.Description[..n]),
                    d.DedicatedVideoMemory >> 20
                )
            })
            .unwrap_or_else(|| "?".into());
            format!(
                "{name}; tiled resources tier {}; VA bits per resource {}, per process {}; timestamp {} Hz",
                o.TiledResourcesTier.0,
                va.MaxGPUVirtualAddressBitsPerResource,
                va.MaxGPUVirtualAddressBitsPerProcess,
                self.ts_frequency
            )
        }
    }

    pub fn removed(&self) -> Option<String> {
        // SAFETY: plain query.
        unsafe { self.dev.GetDeviceRemovedReason() }.err().map(err)
    }

    /// Translates a program and makes its pipeline.
    pub fn program(&self, native: &NativeProgram) -> R<Program> {
        let shader = crate::program::translate(native).map_err(|e| format!("translate: {e}"))?;
        let (root, pso) = self.host.compute_pipeline(&shader)?;
        Ok(Program { root, pso, shader })
    }

    pub fn committed(
        &self,
        heap: D3D12_HEAP_TYPE,
        size: u64,
        flags: D3D12_RESOURCE_FLAGS,
        state: D3D12_RESOURCE_STATES,
    ) -> R<ID3D12Resource> {
        let mut r: Option<ID3D12Resource> = None;
        // SAFETY: valid descriptions; the out pointer is live.
        unsafe {
            self.dev.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &buffer_desc(size, flags),
                state,
                None,
                &mut r,
            )
        }
        .map_err(err)?;
        r.ok_or_else(|| "no resource".into())
    }

    /// A card buffer shaders may write, in the common state.
    pub fn card_buffer(&self, size: u64) -> R<ID3D12Resource> {
        self.committed(
            D3D12_HEAP_TYPE_DEFAULT,
            size,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
        )
    }

    /// A reserved buffer of `size` bytes (no memory until tiles are mapped), common state.
    pub fn reserved(&self, size: u64) -> R<ID3D12Resource> {
        let mut r: Option<ID3D12Resource> = None;
        // SAFETY: as above.
        unsafe {
            self.dev.CreateReservedResource(
                &buffer_desc(size, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS),
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut r,
            )
        }
        .map_err(err)?;
        r.ok_or_else(|| "no resource".into())
    }

    /// A card heap for buffers, `size` bytes (a multiple of [`TILE`]).
    pub fn card_heap(&self, size: u64) -> R<ID3D12Heap> {
        let mut h: Option<ID3D12Heap> = None;
        // SAFETY: as above.
        unsafe {
            self.dev.CreateHeap(
                &D3D12_HEAP_DESC {
                    SizeInBytes: size,
                    Properties: D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_DEFAULT,
                        ..Default::default()
                    },
                    Alignment: TILE,
                    Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
                },
                &mut h,
            )
        }
        .map_err(err)?;
        h.ok_or_else(|| "no heap".into())
    }

    /// A buffer placed over `size` bytes of `heap` from `offset` (to read a heap directly).
    pub fn placed(&self, heap: &ID3D12Heap, offset: u64, size: u64) -> R<ID3D12Resource> {
        let mut r: Option<ID3D12Resource> = None;
        // SAFETY: valid description; the range is inside the heap.
        unsafe {
            self.dev.CreatePlacedResource(
                heap,
                offset,
                &buffer_desc(size, D3D12_RESOURCE_FLAG_NONE),
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut r,
            )
        }
        .map_err(err)?;
        r.ok_or_else(|| "no resource".into())
    }

    /// Maps tiles of `res` onto `heap` with one `UpdateTileMappings` call.
    pub fn map_tiles(&self, res: &ID3D12Resource, heap: &ID3D12Heap, binds: &[Bind]) {
        let coords: Vec<_> = binds
            .iter()
            .map(|b| D3D12_TILED_RESOURCE_COORDINATE { X: b.at, Y: 0, Z: 0, Subresource: 0 })
            .collect();
        let sizes: Vec<_> = binds
            .iter()
            .map(|b| D3D12_TILE_REGION_SIZE { NumTiles: b.count, ..Default::default() })
            .collect();
        let flags = vec![D3D12_TILE_RANGE_FLAG_NONE; binds.len()];
        let starts: Vec<u32> = binds.iter().map(|b| b.heap_tile).collect();
        let counts: Vec<u32> = binds.iter().map(|b| b.count).collect();
        // SAFETY: the arrays hold `binds.len()` entries each and live through the call.
        unsafe {
            self.queue.UpdateTileMappings(
                res,
                binds.len() as u32,
                Some(coords.as_ptr()),
                Some(sizes.as_ptr()),
                heap,
                binds.len() as u32,
                Some(flags.as_ptr()),
                Some(starts.as_ptr()),
                Some(counts.as_ptr()),
                D3D12_TILE_MAPPING_FLAG_NONE,
            );
        }
    }

    /// An upload buffer holding `data`.
    pub fn upload(&self, data: &[u32]) -> R<ID3D12Resource> {
        let size = ((data.len() * 4) as u64).next_multiple_of(256);
        let b = self.committed(
            D3D12_HEAP_TYPE_UPLOAD,
            size,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        )?;
        // SAFETY: the mapping covers `size` bytes.
        unsafe {
            let mut p = std::ptr::null_mut();
            b.Map(0, None, Some(&mut p)).map_err(err)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), p.cast::<u32>(), data.len());
            b.Unmap(0, None);
        }
        Ok(b)
    }

    pub fn readback(&self, size: u64) -> R<ID3D12Resource> {
        self.committed(
            D3D12_HEAP_TYPE_READBACK,
            size.max(256),
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )
    }

    /// `n` dwords of a readback buffer from byte `at`.
    pub fn read(&self, rb: &ID3D12Resource, at: u64, n: usize) -> R<Vec<u32>> {
        // SAFETY: the caller sized the buffer; the slice is copied out before Unmap.
        unsafe {
            let mut p = std::ptr::null_mut();
            rb.Map(0, None, Some(&mut p)).map_err(err)?;
            let v = std::slice::from_raw_parts(p.cast::<u8>().add(at as usize).cast::<u32>(), n).to_vec();
            rb.Unmap(0, None);
            Ok(v)
        }
    }

    /// Views made from now on: copied in from the CPU-only heap (`true`) or made in place.
    pub fn set_copied(&self, copied: bool) {
        self.copied.set(copied);
    }

    fn at(&self, heap: &ID3D12DescriptorHeap, slot: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        // SAFETY: plain query.
        let mut h = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
        h.ptr += slot as usize * self.view_size;
        h
    }

    /// The shader-visible heap's slot `slot` (views written there directly).
    pub fn view_cpu(&self, slot: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        self.at(&self.views, slot)
    }

    /// Where a view for `slot` is written now.
    fn cpu(&self, slot: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        self.at(if self.copied.get() { &self.stage } else { &self.views }, slot)
    }

    /// After a view was written at `cpu(slot)`: copies it into the shader-visible heap if staged.
    fn place(&self, slot: u32) {
        if self.copied.get() {
            // SAFETY: both slots are inside their heaps.
            unsafe {
                self.dev.CopyDescriptorsSimple(
                    1,
                    self.at(&self.views, slot),
                    self.at(&self.stage, slot),
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                )
            };
        }
    }

    /// A raw SRV of `bytes` from byte `offset` (passed as given: `FirstElement = offset / 4`).
    pub fn raw_srv(&self, slot: u32, res: &ID3D12Resource, offset: u64, bytes: u64) {
        self.buffer_srv(slot, res, DXGI_FORMAT_R32_TYPELESS, offset / 4, bytes / 4, 0, D3D12_BUFFER_SRV_FLAG_RAW);
    }

    /// A structured SRV of `count` records of `stride` bytes from record `first`.
    pub fn structured_srv(&self, slot: u32, res: &ID3D12Resource, first: u64, count: u64, stride: u32) {
        self.buffer_srv(slot, res, DXGI_FORMAT_UNKNOWN, first, count, stride, D3D12_BUFFER_SRV_FLAG_NONE);
    }

    #[allow(clippy::too_many_arguments)]
    fn buffer_srv(
        &self,
        slot: u32,
        res: &ID3D12Resource,
        format: DXGI_FORMAT,
        first: u64,
        count: u64,
        stride: u32,
        flags: D3D12_BUFFER_SRV_FLAGS,
    ) {
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: first,
                    NumElements: count as u32,
                    StructureByteStride: stride,
                    Flags: flags,
                },
            },
        };
        // SAFETY: a valid description and a slot inside the heap.
        unsafe { self.dev.CreateShaderResourceView(res, Some(&desc), self.cpu(slot)) };
        self.place(slot);
    }

    /// A raw UAV of `bytes` from byte `offset`.
    pub fn raw_uav(&self, slot: u32, res: &ID3D12Resource, offset: u64, bytes: u64) {
        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    FirstElement: offset / 4,
                    NumElements: (bytes / 4) as u32,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                    ..Default::default()
                },
            },
        };
        // SAFETY: as above.
        unsafe { self.dev.CreateUnorderedAccessView(res, None, Some(&desc), self.cpu(slot)) };
        self.place(slot);
    }

    /// A constant-buffer view at a card address (unchecked: the point is to see what the stack does).
    pub fn cbv(&self, slot: u32, va: u64, size: u32) {
        // SAFETY: as above.
        unsafe {
            self.dev.CreateConstantBufferView(
                Some(&D3D12_CONSTANT_BUFFER_VIEW_DESC { BufferLocation: va, SizeInBytes: size }),
                self.cpu(slot),
            )
        };
        self.place(slot);
    }

    /// Records a dispatch of `prog` with its table at view slot `table` (entries `table`, `table+1`).
    pub fn dispatch(&self, list: &ID3D12GraphicsCommandList, prog: &Program, table: u32, groups: u32) {
        let mut ud = vec![0u32; prog.shader.user_data_dwords().max(1) as usize];
        for u in &prog.shader.user_data {
            ud[u.index as usize] = table * 32;
        }
        // SAFETY: live objects; the constants are copied at record time.
        unsafe {
            list.SetDescriptorHeaps(&[Some(self.views.clone())]);
            list.SetComputeRootSignature(&prog.root);
            list.SetPipelineState(&prog.pso);
            list.SetComputeRoot32BitConstants(0, ud.len() as u32, ud.as_ptr().cast(), 0);
            list.Dispatch(groups, 1, 1);
        }
    }

    pub fn timestamp(&self, list: &ID3D12GraphicsCommandList, index: u32) {
        // SAFETY: index < 1024.
        unsafe { list.EndQuery(&self.timestamps, D3D12_QUERY_TYPE_TIMESTAMP, index) };
    }

    /// Resolves timestamps `0..n` into `rb` (8 bytes each).
    pub fn resolve_timestamps(&self, list: &ID3D12GraphicsCommandList, n: u32, rb: &ID3D12Resource) {
        // SAFETY: as above.
        unsafe { list.ResolveQueryData(&self.timestamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, n, rb, 0) };
    }

    /// Records one list with `f`, submits it and waits (up to `limit`), checking for device removal.
    pub fn run(&self, limit: Duration, f: impl FnOnce(&ID3D12GraphicsCommandList) -> R<()>) -> R<()> {
        self.submit(f)?;
        self.wait(limit)
    }

    /// Records one list with `f` and submits it without waiting (kept alive until [`Gpu::wait`]).
    pub fn submit(&self, f: impl FnOnce(&ID3D12GraphicsCommandList) -> R<()>) -> R<()> {
        // SAFETY: the allocator and list are kept until the queue has passed them.
        unsafe {
            let alloc: ID3D12CommandAllocator =
                self.dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).map_err(err)?;
            let list: ID3D12GraphicsCommandList = self
                .dev
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
                .map_err(err)?;
            f(&list)?;
            list.Close().map_err(err)?;
            self.queue.ExecuteCommandLists(&[Some(list.cast().map_err(err)?)]);
            self.pending.borrow_mut().push((alloc, list));
        }
        Ok(())
    }

    /// Executes lists made elsewhere (a harvest's sync lists), without waiting. The caller keeps
    /// them alive until the next [`Gpu::wait`].
    pub fn execute(&self, lists: &[ID3D12GraphicsCommandList]) {
        if lists.is_empty() {
            return;
        }
        let all: Vec<Option<ID3D12CommandList>> = lists.iter().map(|l| l.cast().ok()).collect();
        // SAFETY: closed lists on this device.
        unsafe { self.queue.ExecuteCommandLists(&all) };
    }

    /// Signals the queue and waits for it.
    pub fn wait(&self, limit: Duration) -> R<()> {
        let v = self.value.get() + 1;
        self.value.set(v);
        // SAFETY: plain calls on live objects.
        unsafe {
            self.queue.Signal(&self.fence, v).map_err(err)?;
            let start = Instant::now();
            while self.fence.GetCompletedValue() < v {
                if let Some(e) = self.removed() {
                    return Err(format!("device removed: {e}"));
                }
                if start.elapsed() > limit {
                    return Err(format!("no progress in {limit:?} (fence {v})"));
                }
                std::thread::sleep(Duration::from_micros(200));
            }
        }
        self.pending.borrow_mut().clear();
        Ok(())
    }

    /// Timestamp ticks as milliseconds.
    pub fn ms(&self, ticks: u64) -> f64 {
        ticks as f64 * 1000.0 / self.ts_frequency as f64
    }
}
