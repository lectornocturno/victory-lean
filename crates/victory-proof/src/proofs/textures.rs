//! Resources and textures of the new core (`victory-gpu2::resource`, `::texture`, session 2.5) on
//! the real host stack: synthetic title textures in synthetic title memory, told to the memory spine
//! as the OS layer would tell it, uploaded by the harvest's trigger, and read on the card. No title
//! data.
//!
//! Tests:
//! - `filled`: a title-filled texture (RGBA8, 9 levels, 2 slices, the console's 4 KiB layout) in
//!   write-watched memory: made by `texture::at`, uploaded whole at the next harvest, **sampled** by a
//!   compute shader (point sampling at texel centres, every level and slice) and read back. Then a CPU
//!   write into one subresource: only the subresources in the written tiles go up again.
//! - `view_memory`: the same through a section view (view guards, not write watching).
//! - `target`: a render target made at its resource's creation (clear value, state), cleared by
//!   lists whose barriers the state model stitches, read back; a bench preload read back.
//! - `twin`: a depth texture with unordered access gets its colour twin.
//! - `room`: a texture nothing holds is let go, one held is not; its memory stops being tracked.
//! - `small` (T3): a texture a slot shows (counted by hand: no host heaps here) is let go to a small
//!   copy of its smallest levels under its key; the old copy stands in until the small one's first
//!   upload, then moves off; every level of the small copy samples as the title's; a forced remake
//!   does not grow it, the title's ask does (the small copy standing in until the larger one is
//!   uploaded, which then samples whole); a small copy a slot shows is kept, one no slot shows goes.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use victory_formats::texture::{Dimension, Swizzle, Texture, TextureDesc};
use victory_gpu2::budget::{Counter, total};
use victory_gpu2::memory::card;
use victory_gpu2::memory::{harvested, landed, request_harvest, take_harvest, title_memory_allocated, title_memory_remapping, title_memory_view};
use victory_gpu2::resource;
use victory_gpu2::texture::state::host as state;
use victory_gpu2::texture::{self, HostTexture};
use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::System::Memory::*;
use windows::core::{PCWSTR, s};

use super::{LIMIT, Options, pattern};
use crate::Report;
use crate::gpu::{Gpu, R, err, transition};

const WRITE_WATCH: u32 = 0x0020_0000;
/// RGBA8 UNORM, its typeless family.
const RGBA8: u32 = 28;

pub fn run(gpu: &Gpu, _o: &Options) -> Report {
    let mut r = Report::new("textures");
    if let Err(e) = card::init(&gpu.dev, &gpu.queue, 1 << 30) {
        r.check("setup", false, e);
        return r;
    }
    texture::subscribe();
    let sampler = match Sampler::new(gpu) {
        Ok(s) => s,
        Err(e) => {
            r.check("setup: sampling shader", false, e);
            return r;
        }
    };
    let tests: [(&str, fn(&Gpu, &Sampler, &mut Report) -> R<()>); 6] =
        [("filled", filled), ("view_memory", view_memory), ("target", target), ("twin", twin), ("room", room), ("small", small)];
    for (name, f) in tests {
        if let Err(e) = f(gpu, &sampler, &mut r) {
            r.check(name, false, e);
        }
        if let Some(e) = gpu.removed() {
            r.check(name, false, format!("device removed: {e}"));
            return r;
        }
    }
    let (live, bytes, refused, let_go) = texture::stats();
    r.say(format!(
        "budget: texture_card_mb {:.1} texture_upload_mb (total) {:.1} | host textures {live} ({:.1} MB) refused {refused} let go {let_go} | subresource uploads {}",
        total(Counter::TextureCardBytes) as f64 / 1e6,
        total(Counter::TextureUploadBytes) as f64 / 1e6,
        bytes as f64 / 1e6,
        texture::upload::UPLOADED.load(Relaxed),
    ));
    r
}

// ---- Synthetic title textures ----

/// A D3D12 resource description as 14 words (the title's 56 bytes).
fn words(dimension: u32, width: u64, height: u32, array: u16, mips: u16, format: u32, layout: u32, flags: u32) -> [u32; 14] {
    let mut w = [0u32; 14];
    w[0] = dimension;
    w[4] = width as u32;
    w[5] = (width >> 32) as u32;
    w[6] = height;
    w[7] = u32::from(array) | u32::from(mips) << 16;
    w[8] = format;
    w[9] = 1;
    w[11] = layout;
    w[12] = flags;
    w
}

/// The console layout of a 2D RGBA8 texture (4 KiB S, the layout library's pick for a texture the
/// title fills).
fn layout(width: u32, height: u32, array: u32, mips: u32) -> R<Texture> {
    Texture::new(&TextureDesc {
        dimension: Dimension::Tex2d,
        width,
        height,
        depth_or_array: array,
        mips,
        format: RGBA8,
        samples: 1,
        swizzle: Swizzle::SW_4KB_S,
    })
    .map_err(|e| format!("layout: {e:?}"))
}

/// The texel pattern of (`tag`, mip, slice): one dword per texel, row by row.
fn texels(tag: u32, w: u32, h: u32, mip: u32, slice: u32) -> Vec<u32> {
    (0..w * h).map(|i| pattern(tag ^ (mip << 4) ^ (slice << 8), i)).collect()
}

/// Tiles every subresource's pattern into title memory at `at` (CPU stores, as the title's own
/// streaming would write it).
fn fill(t: &Texture, at: usize, tag: u32, only: Option<(u32, u32)>) -> R<()> {
    let l = &t.planes[0].layout;
    // SAFETY: `at` is title memory of the texture's size, made by the test.
    let mem = unsafe { std::slice::from_raw_parts_mut(at as *mut u8, t.size as usize) };
    let mut copy = mem.to_vec();
    for slice in 0..l.slices {
        for mip in 0..l.desc.mips {
            if only.is_some_and(|o| o != (mip, slice)) {
                continue;
            }
            let (w, h) = ((l.desc.width >> mip).max(1), (l.desc.height >> mip).max(1));
            let px = texels(tag, w, h, mip, slice);
            let bytes: Vec<u8> = px.iter().flat_map(|p| p.to_le_bytes()).collect();
            l.tile(&mut copy, mip, slice, &bytes, w as usize * 4, (w * h) as usize * 4).map_err(|e| format!("tile: {e:?}"))?;
        }
    }
    // Only the bytes that change are stored: a CPU write of the subresource, not of the texture.
    for (i, (m, c)) in mem.iter_mut().zip(&copy).enumerate() {
        if *m != *c {
            // SAFETY: inside the memory.
            unsafe { (at as *mut u8).add(i).write_volatile(*c) };
        }
    }
    Ok(())
}

fn watched(bytes: usize) -> R<usize> {
    // SAFETY: a fresh allocation.
    let p = unsafe { VirtualAlloc(None, bytes, MEM_RESERVE | MEM_COMMIT | VIRTUAL_ALLOCATION_TYPE(WRITE_WATCH), PAGE_READWRITE) };
    if p.is_null() {
        return Err("VirtualAlloc (write watch) failed".into());
    }
    title_memory_allocated(p as usize, bytes);
    Ok(p as usize)
}

/// One batch: the harvest (with the texture uploads), its card work first on the queue, then the
/// test's list, wait, landing.
fn cycle(gpu: &Gpu, f: impl FnOnce(&ID3D12GraphicsCommandList) -> R<()>) -> R<()> {
    let e = request_harvest();
    let start = Instant::now();
    while !harvested(e) {
        if start.elapsed() > Duration::from_secs(5) {
            return Err("harvest not done in 5 s".into());
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    let h = take_harvest(e).ok_or("harvest not handed over")?;
    gpu.execute(&h.work.host);
    gpu.run(LIMIT, f)?;
    landed(e);
    drop(h);
    Ok(())
}

// ---- Sampling on the card ----

const SAMPLE: &str = r#"
#define RS "DescriptorTable(SRV(t0), UAV(u0)), RootConstants(num32BitConstants=4, b0), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_POINT, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP)"
Texture2DArray<float4> tex : register(t0);
RWByteAddressBuffer outp : register(u0);
SamplerState pt : register(s0);
cbuffer C : register(b0) { uint w; uint h; uint mip; uint slice; };
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= w || id.y >= h) return;
    float4 v = tex.SampleLevel(pt, float3((id.x + 0.5) / w, (id.y + 0.5) / h, slice), mip);
    uint4 b = (uint4)round(saturate(v) * 255.0);
    outp.Store((id.y * w + id.x) * 4, b.x | (b.y << 8) | (b.z << 16) | (b.w << 24));
}
"#;

/// A compute shader that samples one level and slice of a texture into a buffer.
pub struct Sampler {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    heap: ID3D12DescriptorHeap,
    step: usize,
}

impl Sampler {
    fn new(gpu: &Gpu) -> R<Sampler> {
        let mut code: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        // SAFETY: the source and names live through the call; out pointers are ours.
        let made = unsafe {
            D3DCompile(SAMPLE.as_ptr().cast(), SAMPLE.len(), s!("sample"), None, None, s!("main"), s!("cs_5_1"), 0, 0, &mut code, Some(&mut errors))
        };
        if let Err(e) = made {
            let text = errors.map(|b| {
                // SAFETY: a blob of text.
                unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())).into_owned() }
            });
            return Err(format!("compile: {e} {}", text.unwrap_or_default()));
        }
        let code = code.ok_or("no code")?;
        // SAFETY: the blob holds the code.
        let bytes = unsafe { std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()) };
        // SAFETY: the code embeds its root signature.
        let root: ID3D12RootSignature = unsafe { gpu.dev.CreateRootSignature(0, bytes) }.map_err(err)?;
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            // SAFETY: borrowed for the call.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
            ..Default::default()
        };
        // SAFETY: a valid description.
        let pso: ID3D12PipelineState = unsafe { gpu.dev.CreateComputePipelineState(&desc) }.map_err(err)?;
        // SAFETY: plain creation.
        let heap: ID3D12DescriptorHeap = unsafe {
            gpu.dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 2,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }
        .map_err(err)?;
        // SAFETY: plain query.
        let step = unsafe { gpu.dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) } as usize;
        Ok(Sampler { root, pso, heap, step })
    }

    /// Level `mip` of slice `slice` of `t` (in shader-resource state outside the list), sampled.
    fn sample(&self, gpu: &Gpu, t: &HostTexture, mip: u32, slice: u32, w: u32, h: u32, prior: Option<&ID3D12GraphicsCommandList>) -> R<Vec<u32>> {
        let bytes = u64::from(w * h) * 4;
        let out = gpu.card_buffer(bytes.next_multiple_of(256))?;
        let rb = gpu.readback(bytes)?;
        // SAFETY: plain view creation into our heap.
        unsafe {
            let base = self.heap.GetCPUDescriptorHandleForHeapStart();
            // SAFETY: a live texture.
            let d = t.texture.GetDesc();
            let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT(RGBA8 as i32),
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                Shader4ComponentMapping: 0x1688,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_SRV { MostDetailedMip: 0, MipLevels: u32::from(d.MipLevels), FirstArraySlice: 0, ArraySize: u32::from(d.DepthOrArraySize), ..Default::default() },
                },
            };
            gpu.dev.CreateShaderResourceView(&t.texture, Some(&srv), base);
            let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV { FirstElement: 0, NumElements: (bytes / 4) as u32, Flags: D3D12_BUFFER_UAV_FLAG_RAW, ..Default::default() },
                },
            };
            gpu.dev.CreateUnorderedAccessView(&out, None, Some(&uav), D3D12_CPU_DESCRIPTOR_HANDLE { ptr: base.ptr + self.step });
        }
        let _ = prior;
        gpu.run(LIMIT, |l| {
            // SAFETY: live objects; the texture rests in shader-resource state.
            unsafe {
                l.SetDescriptorHeaps(&[Some(self.heap.clone())]);
                l.SetComputeRootSignature(&self.root);
                l.SetPipelineState(&self.pso);
                l.SetComputeRootDescriptorTable(0, self.heap.GetGPUDescriptorHandleForHeapStart());
                l.SetComputeRoot32BitConstants(1, 4, [w, h, mip, slice].as_ptr().cast(), 0);
                l.Dispatch(w.div_ceil(8), h.div_ceil(8), 1);
                l.ResourceBarrier(&[transition(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                l.CopyBufferRegion(&rb, 0, &out, 0, bytes);
            }
            Ok(())
        })?;
        gpu.read(&rb, 0, (w * h) as usize)
    }
}

/// Mismatches of `got` against `want`.
fn same(got: &[u32], want: &[u32]) -> (bool, String) {
    let (bad, detail) = super::compare(got, want);
    (bad == 0, detail)
}

/// Every level and slice of `t` sampled against the pattern (`tag`, with `other` for one
/// subresource written with another tag).
fn check_all(gpu: &Gpu, s: &Sampler, r: &mut Report, what: &str, t: &HostTexture, l: &Texture, tag: u32, other: Option<((u32, u32), u32)>) -> R<()> {
    let lay = &l.planes[0].layout;
    let mut bad = Vec::new();
    for slice in 0..lay.slices {
        for mip in 0..lay.desc.mips {
            let (w, h) = ((lay.desc.width >> mip).max(1), (lay.desc.height >> mip).max(1));
            let tg = match other {
                Some((at, tg)) if at == (mip, slice) => tg,
                _ => tag,
            };
            let got = s.sample(gpu, t, mip, slice, w, h, None)?;
            let (ok, detail) = same(&got, &texels(tg, w, h, mip, slice));
            if !ok {
                bad.push(format!("mip {mip} slice {slice}: {detail}"));
            }
        }
    }
    let n = lay.slices * lay.desc.mips;
    r.check(what, bad.is_empty(), if bad.is_empty() { format!("{n} subresources sampled right") } else { bad.join("; ") });
    Ok(())
}

// ---- Tests ----

fn filled(gpu: &Gpu, s: &Sampler, r: &mut Report) -> R<()> {
    let (w, h, slices, mips) = (256u32, 256u32, 2u32, 9u32);
    let l = layout(w, h, slices, mips)?;
    let at = watched(l.size as usize)?;
    fill(&l, at, 0x51, None)?;
    let desc = words(3, u64::from(w), h, slices as u16, mips as u16, RGBA8, 0x100 | Swizzle::SW_4KB_S.0, 0);
    let t = texture::at(at as u64, &desc, 0).ok_or("texture::at made no host texture")?;
    r.check("filled: made on first ask, not before a harvest uploads it", !t.uploaded(), format!("serial {}", t.serial));
    let again = texture::at(at as u64, &desc, 0).ok_or("second ask")?;
    r.check("filled: a second ask gives the same host texture", Arc::ptr_eq(&t, &again), "");
    let before = texture::upload::UPLOADED.load(Relaxed);
    cycle(gpu, |_| Ok(()))?;
    let first = texture::upload::UPLOADED.load(Relaxed) - before;
    r.check("filled: the first harvest uploads every subresource", first == u64::from(slices * mips), format!("{first} of {}", slices * mips));
    check_all(gpu, s, r, "filled: sampled after the first upload", &t, &l, 0x51, None)?;

    // A harvest with nothing written uploads nothing.
    let before = texture::upload::UPLOADED.load(Relaxed);
    cycle(gpu, |_| Ok(()))?;
    let idle = texture::upload::UPLOADED.load(Relaxed) - before;
    r.check("filled: nothing written, nothing uploaded", idle == 0, format!("{idle}"));

    // The CPU writes level 0 of slice 1: only the subresources in the written tiles go again.
    fill(&l, at, 0x77, Some((0, 1)))?;
    let before = texture::upload::UPLOADED.load(Relaxed);
    let bytes_before = total(Counter::TextureUploadBytes);
    cycle(gpu, |_| Ok(()))?;
    let n = texture::upload::UPLOADED.load(Relaxed) - before;
    let sent = total(Counter::TextureUploadBytes) - bytes_before;
    r.check(
        "filled: a write to one subresource uploads it and at most its tile neighbours",
        (1..=3).contains(&n),
        format!("{n} subresources, {sent} bytes"),
    );
    check_all(gpu, s, r, "filled: sampled after the write", &t, &l, 0x51, Some(((0, 1), 0x77)))?;
    Ok(())
}

fn view_memory(gpu: &Gpu, s: &Sampler, r: &mut Report) -> R<()> {
    let (w, h) = (128u32, 128u32);
    let l = layout(w, h, 1, 1)?;
    let len = (l.size as usize).next_multiple_of(64 << 10);
    // SAFETY: plain calls.
    let sec = unsafe { CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, len as u32, PCWSTR::null()) }.map_err(|e| format!("section: {e}"))?;
    // SAFETY: as above.
    let at = unsafe { MapViewOfFileEx(sec, FILE_MAP_ALL_ACCESS, 0, 0, len, None) }.Value as usize;
    if at == 0 {
        return Err("view not mapped".into());
    }
    fill(&l, at, 0x61, None)?;
    {
        let _remapping = title_memory_remapping();
        title_memory_view(at, len, sec.0 as usize, 0);
    }
    let desc = words(3, u64::from(w), h, 1, 1, RGBA8, 0x100 | Swizzle::SW_4KB_S.0, 0);
    let t = texture::at(at as u64, &desc, 0).ok_or("no host texture")?;
    cycle(gpu, |_| Ok(()))?;
    check_all(gpu, s, r, "view_memory: sampled after the first upload", &t, &l, 0x61, None)?;
    // A CPU write through the view: the guard faults, the page is dirty, the texture goes up again.
    fill(&l, at, 0x62, None)?;
    let before = texture::upload::UPLOADED.load(Relaxed);
    cycle(gpu, |_| Ok(()))?;
    let n = texture::upload::UPLOADED.load(Relaxed) - before;
    r.check("view_memory: a write through the view uploads it again", n == 1, format!("{n}"));
    check_all(gpu, s, r, "view_memory: sampled after the write", &t, &l, 0x62, None)?;
    Ok(())
}

fn target(gpu: &Gpu, _s: &Sampler, r: &mut Report) -> R<()> {
    let (w, h) = (64u32, 64u32);
    let desc = words(3, u64::from(w), h, 1, 1, RGBA8, 0, 0x1);
    let clear = [RGBA8, 0, 0, 0, 0x3f80_0000]; // (0, 0, 0, 1)
    let res = resource::make::committed(1, &desc, state::RENDER_TARGET, Some(clear)).ok_or("render target not created")?;
    let d = resource::describe(res).ok_or("not described")?;
    // C2: made at first use, not at creation. C8: a shader view does not
    // make it (its slot waits to be named); a list, present, unordered view
    // or the bench does.
    r.check("target: no host copy at creation", d.host.is_none(), format!("{:?}", d.host));
    let waits = matches!(texture::look(res, 0, texture::Ask::ShaderView), texture::Looked::Unnamed(id) if id >= 1 << 63);
    r.check("target: a shader view of it before it is named waits", waits, String::new());
    r.check("target: ... and makes nothing", resource::describe(res).is_some_and(|d| d.host.is_none()), String::new());
    let t = texture::of_resource(res, 0).ok_or("no host texture")?;
    let used = matches!(texture::look(res, 0, texture::Ask::ShaderView), texture::Looked::Ready(ref u) if u.serial == t.serial);
    r.check("target: once named, a shader view shows it", used, String::new());
    r.check("target: in the state it was created in", t.state.load(Relaxed) == state::RENDER_TARGET, format!("{:#x}", t.state.load(Relaxed)));

    // The state model: two lists recorded as the title would, each starting from "render target".
    let mut current = texture::state::Current::default();
    let key = t.serial as usize;
    current.made(key, t.state.load(Relaxed));
    let rtv_heap: ID3D12DescriptorHeap = unsafe {
        // SAFETY: plain creation.
        gpu.dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() })
    }
    .map_err(err)?;
    // SAFETY: plain calls.
    let rtv = unsafe { rtv_heap.GetCPUDescriptorHandleForHeapStart() };
    // SAFETY: a live texture and our heap.
    unsafe { gpu.dev.CreateRenderTargetView(&t.texture, None, rtv) };
    let colours = [[1.0f32, 0.0, 0.0, 1.0], [0.0, 0.0, 1.0, 1.0]];
    let mut stitched: Vec<Vec<texture::state::Stitch>> = Vec::new();
    for c in colours {
        let mut list = texture::state::ListStates::default();
        list.used(key, texture::state::ALL, state::RENDER_TARGET);
        list.barrier(key, texture::state::ALL, state::RENDER_TARGET, state::SHADER_RESOURCE);
        let stitch = current.stitch(&list, |_| 1);
        stitched.push(stitch.clone());
        cycle(gpu, |l| {
            // SAFETY: live objects; the stitch first, then the list as recorded.
            unsafe {
                for st in &stitch {
                    l.ResourceBarrier(&[transition(&t.texture, D3D12_RESOURCE_STATES(st.before as i32), D3D12_RESOURCE_STATES(st.after as i32))]);
                }
                l.ClearRenderTargetView(rtv, &c, None);
                l.ResourceBarrier(&[transition(&t.texture, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
            }
            Ok(())
        })?;
    }
    let want = vec![
        vec![],
        vec![texture::state::Stitch { texture: key, sub: texture::state::ALL, before: state::SHADER_RESOURCE, after: state::RENDER_TARGET }],
    ];
    r.check("target: no stitch for the first list, shader resource to target for the second", stitched == want, format!("{stitched:?}"));
    // Outside lists the texture rests where the last list left it.
    t.state.store(current.of(key, 0).unwrap_or(state::COMMON), Relaxed);
    let (pitch, rw, rh, bytes) = victory_gpu2::bench::read_texture(res.0, 0, 0, 0)?;
    let blue = u32::from_le_bytes([0, 0, 255, 255]);
    let px: Vec<u32> = (0..rh as usize).flat_map(|y| (0..rw as usize).map(move |x| (y, x))).map(|(y, x)| u32::from_le_bytes(bytes[y * pitch + 4 * x..][..4].try_into().unwrap())).collect();
    let (ok, detail) = same(&px, &vec![blue; (w * h) as usize]);
    r.check("target: read back after the second clear (blue)", ok && (rw, rh) == (w, h), detail);

    // The bench: a preload read back.
    let want: Vec<u32> = (0..w * h).map(|i| pattern(0x7a, i)).collect();
    let data: Vec<u8> = want.iter().flat_map(|p| p.to_le_bytes()).collect();
    victory_gpu2::bench::preload_texture(res.0, 0, 0, 0, (w * 4) as usize, h, 1, &data)?;
    let (pitch, _, _, bytes) = victory_gpu2::bench::read_texture(res.0, 0, 0, 0)?;
    let px: Vec<u32> = (0..h as usize).flat_map(|y| (0..w as usize).map(move |x| (y, x))).map(|(y, x)| u32::from_le_bytes(bytes[y * pitch + 4 * x..][..4].try_into().unwrap())).collect();
    let (ok, detail) = same(&px, &want);
    r.check("target: bench preload read back", ok, detail);
    let stats = victory_gpu2::bench::card_texture_stats(res.0);
    r.check("target: card texture stats", stats.is_some_and(|s| s.0 == RGBA8 && s.1 == w && s.2 == h), format!("{stats:?}"));
    drop(t);
    resource::make::release(res);
    Ok(())
}

fn twin(_gpu: &Gpu, _s: &Sampler, r: &mut Report) -> R<()> {
    const D32: u32 = 40;
    let desc = words(3, 64, 64, 1, 1, D32, 0, 0x2 | 0x4);
    let res = resource::make::committed(1, &desc, state::DEPTH_WRITE, Some([D32, 0x3f80_0000, 0, 0, 0])).ok_or("depth texture not created")?;
    let t = texture::of_resource(res, 0).ok_or("no host texture")?;
    // SAFETY: live textures.
    let (host, twin) = unsafe { (t.texture.GetDesc(), t.twin.as_ref().map(|tw| tw.colour.GetDesc())) };
    r.check("twin: the depth copy is typeless depth without unordered access", host.Format.0 == 39 && host.Flags.0 & 0x4 == 0, format!("format {} flags {:#x}", host.Format.0, host.Flags.0));
    r.check("twin: a colour twin with unordered access", twin.is_some_and(|d| d.Format.0 == 39 && d.Flags.0 & 0x4 != 0), format!("{:?}", twin.map(|d| (d.Format.0, d.Flags.0))));
    drop(t);
    resource::make::release(res);
    Ok(())
}

fn room(gpu: &Gpu, _s: &Sampler, r: &mut Report) -> R<()> {
    let l = layout(64, 64, 1, 1)?;
    let (a, b) = (watched(l.size as usize)?, watched(l.size as usize)?);
    let desc = words(3, 64, 64, 1, 1, RGBA8, 0x100 | Swizzle::SW_4KB_S.0, 0);
    let held = texture::at(a as u64, &desc, 0).ok_or("no host texture a")?;
    let loose = texture::at(b as u64, &desc, 0).ok_or("no host texture b")?;
    let serial = loose.serial;
    drop(loose);
    cycle(gpu, |_| Ok(()))?;
    let (_, _, _, gone_before) = texture::stats();
    let tracked_before = victory_gpu2::memory::tracked_tiles();
    texture::sweep_idle_now();
    let (_, _, _, gone_after) = texture::stats();
    let tracked_after = victory_gpu2::memory::tracked_tiles();
    // The held texture's one tile stays tracked; the let-go one's is not.
    r.check(
        "room: memory of textures let go is no longer tracked, the held one's is",
        tracked_after < tracked_before && tracked_after >= 1,
        format!("tracked tiles {tracked_before} then {tracked_after}"),
    );
    r.check("room: the texture nothing holds is let go", texture::by_serial(resource::HostResource(serial)).is_none(), format!("let go {}", gone_after - gone_before));
    r.check("room: the held one is kept", texture::by_serial(resource::HostResource(held.serial)).is_some(), "");
    // Asked again: made anew (and uploaded again).
    let again = texture::at(b as u64, &desc, 0).ok_or("no host texture b again")?;
    r.check("room: asked again, made anew", again.serial != serial, format!("{} then {}", serial, again.serial));
    let _ = (a, gpu);
    Ok(())
}


fn small(gpu: &Gpu, s: &Sampler, r: &mut Report) -> R<()> {
    let (w, h, mips) = (256u32, 256u32, 9u32);
    let l = layout(w, h, 1, mips)?;
    let at = watched(l.size as usize)?;
    fill(&l, at, 0x91, None)?;
    let desc = words(3, u64::from(w), h, 1, mips as u16, RGBA8, 0x100 | Swizzle::SW_4KB_S.0, 0);
    let big = texture::at(at as u64, &desc, 0).ok_or("no host texture")?;
    cycle(gpu, |_| Ok(()))?;
    let (serial, bytes) = (big.serial, big.bytes);
    // A slot shows it (as a host heap's book would count it).
    big.proof_shown(true);
    drop(big);
    texture::sweep_idle_now();
    let small = texture::current(at as u64, &desc).ok_or("nothing under its key after the let-go")?;
    r.check(
        "small: a texture a slot shows is let go to a small copy under its key",
        small.is_small() && small.base > 0 && small.serial != serial && small.bytes * 4 <= bytes,
        format!("serial {serial} -> {}, base {}, {} -> {} bytes", small.serial, small.base, bytes, small.bytes),
    );
    let stands = texture::stand_in(&small).map(|o| o.serial);
    r.check("small: the old copy stands in until the small one is uploaded", !small.uploaded() && stands == Some(serial), format!("{stands:?}"));
    cycle(gpu, |_| Ok(()))?;
    let stands = texture::stand_in(&small).map(|o| o.serial);
    r.check("small: uploaded at the next harvest, the old copy moved off", small.uploaded() && stands.is_none(), format!("{stands:?}"));
    // Every level of the small copy is the title's level `base + k`.
    let mut bad = Vec::new();
    // SAFETY: a live texture.
    let host_mips = u32::from(unsafe { small.texture.GetDesc() }.MipLevels);
    for k in 0..host_mips {
        let m = small.base + k;
        let (mw, mh) = ((w >> m).max(1), (h >> m).max(1));
        let got = s.sample(gpu, &small, k, 0, mw, mh, None)?;
        let (ok, detail) = same(&got, &texels(0x91, mw, mh, m, 0));
        if !ok {
            bad.push(format!("level {m}: {detail}"));
        }
    }
    r.check("small: every level of the small copy samples as the title's", bad.is_empty() && host_mips + small.base == mips, if bad.is_empty() { format!("{host_mips} levels from {}", small.base) } else { bad.join("; ") });
    // The core's own remake of a slot (forced) does not grow it.
    {
        let _forced = texture::forced(true);
        let same_copy = texture::at(at as u64, &desc, 0).ok_or("no host texture (forced)")?;
        r.check("small: a forced remake shows the small copy, not grown", same_copy.serial == small.serial, format!("{}", same_copy.serial));
    }
    // A small copy a slot shows is kept (only the registry holding it, as a slot leaves it).
    small.proof_shown(true);
    let small_serial = small.serial;
    drop(small);
    texture::sweep_idle_now();
    let small = texture::current(at as u64, &desc).filter(|c| c.serial == small_serial);
    r.check("small: a small copy a slot shows is kept", small.is_some(), String::new());
    let small = small.ok_or("the small copy went")?;
    // The title's ask for its larger levels grows it; the small copy stands in until that is uploaded.
    let grown = texture::at(at as u64, &desc, 0).ok_or("no host texture (grown)")?;
    let stands = texture::stand_in(&grown).map(|o| o.serial);
    r.check(
        "small: the title's ask grows it whole, the small copy standing in meanwhile",
        grown.base == 0 && !grown.is_small() && grown.serial != small.serial && stands == Some(small.serial),
        format!("serial {} base {} stand-in {stands:?}", grown.serial, grown.base),
    );
    cycle(gpu, |_| Ok(()))?;
    r.check("small: the grown copy uploaded, the small one moved off", grown.uploaded() && texture::stand_in(&grown).is_none(), String::new());
    check_all(gpu, s, r, "small: the grown copy samples whole", &grown, &l, 0x91, None)?;
    // Let go again with no slot showing it: whole, nothing under the key. Not before the harvest
    // after its slots moved onto it (until then it is pinned: its count of slots is not true yet).
    let (gs, ss) = (grown.serial, small.serial);
    drop((grown, small));
    texture::sweep_idle_now();
    r.check("small: a copy whose slots just moved is not let go before the next harvest", texture::current(at as u64, &desc).is_some_and(|c| c.serial == gs), String::new());
    cycle(gpu, |_| Ok(()))?;
    texture::sweep_idle_now();
    r.check(
        "small: a texture no slot shows goes whole",
        texture::current(at as u64, &desc).is_none() && texture::by_serial(resource::HostResource(gs)).is_none(),
        format!("{gs} {ss}"),
    );
    Ok(())
}
