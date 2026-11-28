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

/// 0 off, 1 on, 2 in turn (`alt`: textures are made castable and slots read
/// them for the whole run; the copies nobody reads then are still recorded in
/// every second period, so the periods differ by the copies' cost alone), 3
/// `make`: textures are made castable and nothing else changes (what castable
/// creation costs the card, against a run without the switch).
pub(crate) fn mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_CAST_VIEWS").as_deref().map(str::trim) {
        Ok("1") => 1,
        Ok("alt") => 2,
        Ok("make") => 3,
        _ => 0,
    })
}

/// Counts since the last line: textures made castable, castable creations
/// refused (made as before), slots made on the written texture, slots of
/// such views made on their own texture (that view keeps its copies), reads
/// with the copy left out, reads with it recorded; check: compared, differing,
/// left out (volumes, or more than 16 MB).
static COUNTS: [std::sync::atomic::AtomicU64; 14] = [const { std::sync::atomic::AtomicU64::new(0) }; 14];

fn add(i: usize) {
    COUNTS[i].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Marks a host texture made castable (private data on the object: it goes
/// with the texture).
const CASTABLE: windows::core::GUID = windows::core::GUID::from_u128(0x5c7a_57a1_7e00_4b1e_9d1c_ca57_ab1e_0001);

/// Whether a texture of this host format and these flags is made castable.
pub(crate) fn makes(format: u32, flags: u32) -> bool {
    const UNORDERED: u32 = 4;
    mode() != 0 && flags & UNORDERED != 0 && PAIRS.iter().any(|p| p.0.0 as u32 == format) && ready()
}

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

/// Makes the committed texture `desc` castable to the read formats of its
/// format's pairs, in `state`; `Err` if the driver refuses (the caller makes
/// it as before).
///
/// # Safety
/// `desc` points at a whole `D3D12_RESOURCE_DESC`; `clear`, if given, at a
/// whole clear value.
pub(crate) unsafe fn create(
    device: &ID3D12Device,
    heap: &D3D12_HEAP_PROPERTIES,
    flags: D3D12_HEAP_FLAGS,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
    clear: Option<*const D3D12_CLEAR_VALUE>,
    out: &mut Option<ID3D12Resource>,
) -> Result<(), ()> {
    let Some(layout) = layout_of(state) else {
        // (A first state this does not map: made as before, counted apart.)
        add(13);
        return Err(());
    };
    let Ok(device10) = device.cast::<ID3D12Device10>() else {
        add(1);
        return Err(());
    };
    // SAFETY: the caller's description.
    let d = unsafe { desc.read() };
    let formats: Vec<DXGI_FORMAT> =
        std::iter::once(d.Format).chain(PAIRS.iter().filter(|p| p.0 == d.Format).map(|p| p.1)).collect();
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
    // SAFETY: plain creation; the out pointer is the caller's.
    let made = unsafe {
        device10.CreateCommittedResource3(heap, flags, &d1, layout, clear, None::<&ID3D12ProtectedResourceSession>, Some(&formats), out)
    };
    match (made, out.as_ref()) {
        (Ok(()), Some(t)) => {
            let yes = 1u8;
            // SAFETY: our own marker, one byte.
            let _ = unsafe { t.SetPrivateData(&CASTABLE, 1, Some((&raw const yes).cast())) };
            add(0);
            Ok(())
        }
        _ => {
            *out = None;
            add(1);
            Err(())
        }
    }
}

fn castable(texture: &ID3D12Resource) -> bool {
    let mut byte = 0u8;
    let mut size = 1u32;
    // SAFETY: a live object; our marker, at most one byte back.
    unsafe { texture.GetPrivateData(&CASTABLE, &mut size, Some((&raw mut byte).cast())) }.is_ok() && byte == 1
}

/// What the slots of a placed view were made on (title objects, by
/// address; only views the title placed in memory it fills, the kind
/// `crate::resource::alias_of` looks at): the written texture's host
/// texture (its address), or its own texture (`None`: that view keeps its
/// copies until it is gone). A view with no record has had no slot made
/// with the switch on: its reads keep their copies too.
static VIEWS: std::sync::Mutex<Option<std::collections::HashMap<usize, Option<usize>>>> = std::sync::Mutex::new(None);

fn record(placed: usize) -> Option<Option<usize>> {
    VIEWS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&placed).copied())
}

fn note(placed: usize, on: Option<usize>) {
    VIEWS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(placed, on);
}

/// The title let go of `placed`: its record goes.
pub(crate) fn forget(placed: usize) {
    if mode() != 0
        && let Some(m) = VIEWS.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
    {
        m.remove(&placed);
    }
}

/// For a slot of the title's view (`placed`, read in `format`) placed over
/// the memory of `source`, which the host writes: the written texture, if the
/// slot reads it through a view in `format` (castable, a pair's read format,
/// the switch on, and no slot of the view was made on its own texture).
/// Otherwise the slot shows `placed` as before, and the view keeps its
/// copies.
pub(crate) fn slot_texture(placed: usize, source: usize, format: DXGI_FORMAT) -> Option<ID3D12Resource> {
    if !matches!(mode(), 1 | 2) {
        return None;
    }
    if record(placed) == Some(None) {
        add(3);
        return None;
    }
    let found = crate::resource::host_resource(source as crate::object::This)
        .filter(|t| castable(t) && PAIRS.iter().any(|p| p.1 == format))
        .cloned();
    match &found {
        Some(t) => {
            add(2);
            note(placed, Some(t.as_raw() as usize));
        }
        None => {
            add(3);
            note(placed, None);
        }
    }
    found
}

/// A slot of view `placed` made on its own texture, read in `format`: if
/// it is a view of the kind cast slots are made for, it keeps its copies
/// until it is gone.
pub(crate) fn own_slot(placed: usize, format: DXGI_FORMAT) {
    if matches!(mode(), 1 | 2)
        && PAIRS.iter().any(|p| p.1 == format)
        && crate::resource::placed_filled(placed as crate::object::This)
    {
        add(3);
        note(placed, None);
    }
}

/// Whether a read of the title's view `placed` over the memory of `source`
/// goes to the written texture through its slots, so its copy can be left
/// out: every slot of the view was made on the written texture, and that is
/// `source`'s host texture now. A view whose slots show an older written
/// texture (the title made another one at that address since) is counted
/// and keeps its copies until its slots are made again.
pub(crate) fn reads_source(placed: usize, source: usize) -> bool {
    if !matches!(mode(), 1 | 2) {
        return false;
    }
    let Some(Some(on)) = record(placed) else { return false };
    match crate::resource::host_resource(source as crate::object::This) {
        Some(t) if t.as_raw() as usize == on => castable(t),
        _ => {
            add(9);
            false
        }
    }
}

/// With the switch on: a texture the host writes came or went at `address`;
/// the slots of views placed there are made again (on the texture that is
/// there now).
pub(crate) fn target_moved(address: u64) {
    if matches!(mode(), 1 | 2) {
        crate::descriptor::host::levels_changed(address);
    }
}

/// Whether the copy of a view that [`reads_source`] is still recorded: never
/// with `1`; with `alt` in the periods that are off (logged when it turns).
pub(crate) fn copies_too() -> bool {
    match mode() {
        1 => false,
        2 => {
            let on = crate::alt::on("VICTORY_CAST_VIEWS");
            static LAST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);
            if LAST.swap(u8::from(on), std::sync::atomic::Ordering::Relaxed) != u8::from(on) {
                tracing::info!(
                    "views placed in another format read the written texture with no copy from now (VICTORY_CAST_VIEWS=alt): {}",
                    if on { "ON" } else { "off, as usual (the copies are made, nothing reads them)" }
                );
            }
            !on
        }
        _ => true,
    }
}

thread_local! {
    /// Title textures given unordered access in the draw being bound.
    static DRAW_WRITES: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A draw or dispatch begins to be bound.
#[inline]
pub(crate) fn draw_begins() {
    if mode() != 0 {
        DRAW_WRITES.with(|w| w.borrow_mut().clear());
    }
}

/// Title texture `resource` gets unordered access in the draw being bound.
#[inline]
pub(crate) fn written(resource: usize) {
    if mode() != 0 {
        DRAW_WRITES.with(|w| w.borrow_mut().push(resource));
    }
}

/// Whether the draw being bound gives `resource` unordered access (so far).
pub(crate) fn written_in_draw(resource: usize) -> bool {
    DRAW_WRITES.with(|w| w.borrow().contains(&resource))
}

/// A read counted for the status line: copy left out or recorded.
pub(crate) fn read(copied: bool) {
    add(if copied { 5 } else { 4 });
}

/// For the frame-rate line.
pub(crate) fn log(frames: f64) {
    if mode() == 0 {
        return;
    }
    #[cfg(feature = "diagnostics")]
    compare_old();
    let c: Vec<u64> = COUNTS.iter().map(|c| c.swap(0, std::sync::atomic::Ordering::Relaxed)).collect();
    let f = |i: usize| c[i] as f64 / frames;
    tracing::info!(
        "castable views (VICTORY_CAST_VIEWS), per frame: {:.2} textures made castable, {:.2} refused, {:.2} made as before \
         for a first state not mapped; slots {:.2} on the \
         written texture, {:.2} on their own; reads {:.1} with no copy, {:.1} with the copy; check: {} compared, {} \
         differ, {} too big, {} not checked as the written texture was read already in the list, {} not checked as \
         {} were pending, {} whose copies never ran (since the last line); {} reads of views whose slots show an older \
         written texture",
        f(0), f(1), f(13), f(2), f(3), f(4), f(5), c[6], c[7], c[8], c[10], c[11], CHECK_PENDING, c[12], c[9]
    );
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

/// `VICTORY_CAST_VIEWS_CHECK=<n>` (diagnostics; 0 or unset: off): every n-th
/// read of a view that reads the written texture, the old copy is made into
/// the view's own texture as well, and both that texture and the written one
/// are copied into buffers the CPU reads; some seconds later (the list has
/// long run) their bytes are compared. The buffers are filled with two other
/// patterns before, so a copy that did not run shows as a difference.
#[cfg(feature = "diagnostics")]
pub(crate) fn check_every() -> u64 {
    static N: OnceLock<u64> = OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_CAST_VIEWS_CHECK").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

#[cfg(feature = "diagnostics")]
pub(crate) fn check_now() -> bool {
    static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let every = check_every();
    every != 0 && SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % every == 0
}

#[cfg(feature = "diagnostics")]
struct Pending {
    buffers: [ID3D12Resource; 2],
    /// Every level and layer: offset, rows, row pitch, bytes of a row.
    parts: Vec<(u64, u32, u64, u64)>,
    at: std::time::Instant,
}
// SAFETY: buffers only the CPU maps after the card is done with them.
#[cfg(feature = "diagnostics")]
unsafe impl Send for Pending {}

#[cfg(feature = "diagnostics")]
static PENDING: std::sync::Mutex<Vec<Pending>> = std::sync::Mutex::new(Vec::new());
#[cfg(feature = "diagnostics")]
const CHECK_MOST: u64 = 16 << 20;
/// The most checks waiting for their copies to run.
const CHECK_PENDING: usize = 32;

/// A check skipped: the written texture was read in the list already (the
/// copy is made only at a list's first read, as the old path made it).
#[cfg(feature = "diagnostics")]
pub(crate) fn check_skipped() {
    add(10);
}

/// Records the check's copies (after the old copy into `placed` was
/// recorded): `placed` and `source` (title textures) into two buffers.
#[cfg(feature = "diagnostics")]
pub(crate) fn check(list: &crate::host::HostList, placed: crate::object::This, source: crate::object::This) {
    const COPY_SOURCE: u32 = 0x800;
    let (Some(host), Some(to), Some(from)) = (
        crate::host::host(),
        crate::resource::host_resource(placed),
        crate::resource::host_resource(source),
    ) else {
        return;
    };
    if PENDING.lock().unwrap_or_else(|e| e.into_inner()).len() >= CHECK_PENDING {
        add(11);
        return;
    }
    // SAFETY: plain queries on live textures.
    let desc = unsafe { from.GetDesc() };
    let layers = if desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(desc.DepthOrArraySize) };
    let count = u32::from(desc.MipLevels) * layers;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); count as usize];
    let mut rows = vec![0u32; count as usize];
    let mut row_bytes = vec![0u64; count as usize];
    let mut bytes = 0u64;
    // SAFETY: every subresource's layout into our own vectors of that length.
    unsafe {
        host.device.GetCopyableFootprints(
            &desc,
            0,
            count,
            0,
            Some(footprints.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            Some(row_bytes.as_mut_ptr()),
            Some(&mut bytes),
        )
    };
    // (Volumes: their slices are rows of rows; left out.)
    if count == 0 || bytes == 0 || bytes > CHECK_MOST || footprints.iter().any(|f| f.Footprint.Depth != 1) {
        add(8);
        return;
    }
    let make = |fill: u8| -> Option<ID3D12Resource> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let mut b: Option<ID3D12Resource> = None;
        // SAFETY: plain creation; then our own mapping of the whole buffer.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: bytes,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut b,
                )
                .ok()?;
            let b = b?;
            let mut data = std::ptr::null_mut();
            b.Map(0, None, Some(&mut data)).ok()?;
            std::ptr::write_bytes(data.cast::<u8>(), fill, bytes as usize);
            b.Unmap(0, None);
            Some(b)
        }
    };
    let (Some(a), Some(b)) = (make(0xaa), make(0x55)) else { return };
    // The list holds them until it has run.
    list.keep(&a);
    list.keep(&b);
    crate::list::ensure_state(list, placed, COPY_SOURCE);
    crate::list::ensure_state(list, source, COPY_SOURCE);
    let location = |texture: &ID3D12Resource, index: u32| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: index },
    };
    let into = |buffer: &ID3D12Resource, footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
    };
    // The view's own texture holds the source's texels under another format
    // of their width: the same footprints (`crate::texture::alias` makes the
    // copy only then).
    // SAFETY: a live texture.
    let placed_format = unsafe { to.GetDesc() }.Format;
    for (index, footprint) in footprints.iter().enumerate() {
        let mut placed_footprint = *footprint;
        placed_footprint.Footprint.Format = placed_format;
        // SAFETY: an open list, live textures in the copy source state, our
        // buffers in the copy destination state, as big as the footprints.
        unsafe {
            list.list.CopyTextureRegion(&into(&a, placed_footprint), 0, 0, 0, &location(to, index as u32), None);
            list.list.CopyTextureRegion(&into(&b, *footprint), 0, 0, 0, &location(from, index as u32), None);
        }
    }
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).push(Pending {
        buffers: [a, b],
        parts: (0..footprints.len())
            .map(|i| (footprints[i].Offset, rows[i], u64::from(footprints[i].Footprint.RowPitch), row_bytes[i]))
            .collect(),
        at: std::time::Instant::now(),
    });
}

/// Compares the check's buffers recorded more than three seconds ago.
#[cfg(feature = "diagnostics")]
pub(crate) fn compare_old() {
    let old: Vec<Pending> = {
        let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        let (old, young) = pending.drain(..).partition(|p| p.at.elapsed().as_secs() >= 1);
        *pending = young;
        old
    };
    for p in old {
        let len = p.parts.iter().map(|&(o, r, pitch, rb)| o + u64::from(r.saturating_sub(1)) * pitch + rb).max().unwrap_or(0) as usize;
        let read = |b: &ID3D12Resource| -> Option<Vec<u8>> {
            let mut data = std::ptr::null_mut();
            // SAFETY: our own buffer, which the card has long been done with.
            unsafe {
                b.Map(0, None, Some(&mut data)).ok()?;
                let v = std::slice::from_raw_parts(data.cast::<u8>(), len).to_vec();
                b.Unmap(0, None);
                Some(v)
            }
        };
        let (Some(a), Some(b)) = (read(&p.buffers[0]), read(&p.buffers[1])) else { continue };
        // Not run yet while either still holds its fill in every row (no
        // texture holds 0xaa or 0x55 in every byte of every row): looked at
        // again later, given up after 30 s.
        let filled = |v: &[u8], fill: u8| {
            p.parts.iter().all(|&(offset, rows, pitch, row)| {
                (0..u64::from(rows)).all(|r| {
                    let at = (offset + r * pitch) as usize;
                    v[at..at + row as usize].iter().all(|&x| x == fill)
                })
            })
        };
        if filled(&a, 0xaa) || filled(&b, 0x55) {
            if p.at.elapsed().as_secs() < 30 {
                PENDING.lock().unwrap_or_else(|e| e.into_inner()).push(p);
            } else {
                add(12);
            }
            continue;
        }
        let same = p.parts.iter().all(|&(offset, rows, pitch, row)| {
            (0..u64::from(rows)).all(|r| {
                let at = (offset + r * pitch) as usize;
                a[at..at + row as usize] == b[at..at + row as usize]
            })
        });
        add(6);
        if !same {
            add(7);
            tracing::warn!("VICTORY_CAST_VIEWS_CHECK: the view's own texture after its copy differs from the written texture");
        }
    }
}
