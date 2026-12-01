//! The ambient stand-in (Wave C, C6; forked from the old core's
//! `victory-gpu/src/ambient.rs`, shader source and constants unchanged).
//! Kept card work by the design (`PHASE2-PLAN.md` section 2: ray tracing is
//! off). Its pipelines and its two buffers are made once, at the first
//! program of a role; after a dispatch of such a program translation records
//! a few dispatches of its own on the same host list, reading and writing
//! the title's images through the title's own heap slots (nothing made per
//! dispatch, nothing on the submit thread). The rest of this header is the
//! old core's.
//!
//! A stand-in for the indirect light the title traces rays for.
//!
//! With the ray-tracing structure builder off (it never runs)
//! the title's rays find nothing. Its program that resolves the diffuse light
//! of its screen probes (`CS_ScreenProbes_TemporalResolve_*`) then leaves the
//! sky's light outdoors, nothing indoors (walls are black where no lamp or
//! sun reaches) and, in blocks of the picture's tiles, what the probes'
//! memory held. Right after that program the light is raised to an estimate
//! and bounded by a multiple of it.
//!
//! That a stand-in can be put there, and in which of the program's images,
//! is beloooo's find (VIctory-Belobug-AMD, 06031237, 4f45ab88, cd9f78ce,
//! GPL-3.0-or-later), which puts a constant there, shaded in creases from the
//! scene's depth. The estimate here is worked out from the frame instead, so
//! it follows the hour, the room and its lamps by itself: the light the
//! visible surfaces send out (the title keeps it for its own screen traces:
//! `CS_CacheScreenSpaceRadiance`, the frame before) is averaged in 64x36
//! cells, and every point gets the mean of the cells weighted by the share of
//! its surroundings they cover, as a directional value (first-order harmonics
//! at 160x90 points, taken between them by depth).
//!
//! What it assumes: what is not on screen sends out what is (with a slow
//! mean of the last seconds, so that turning into a dark corner is not black
//! at once). No occlusion but the creases'.
//!
//! The estimate is raised to [`LEVEL`] of itself. The air of a room is lit
//! by the same probes: without rays they hold the sky's light indoors too, a
//! brown veil at sunset; what the air scatters is bounded by [`AIR_MOST`]
//! times the light around.


#[cfg(windows)]
pub(crate) use card::{COUNTS, Views, after};

/// Programs of the title the stand-in follows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Role {
    /// Resolves the diffuse light.
    Resolve,
    /// Keeps the light visible surfaces send out.
    Radiance,
    /// Adds the lamps' light to what the air scatters (the last program
    /// that writes that volume before it is summed up along the view).
    Air,
}

/// The program's part in this, by its name in the container.
pub(crate) fn role(container: &[u8]) -> Option<Role> {
    let has = |name: &[u8]| container.windows(name.len()).any(|w| w == name);
    if has(b"CS_ScreenProbes_TemporalResolve") {
        Some(Role::Resolve)
    } else if has(b"CS_CacheScreenSpaceRadiance") {
        Some(Role::Radiance)
    } else if has(b"CS_AccumulateLocalLightInscatteringVolume") {
        Some(Role::Air)
    } else {
        None
    }
}

/// Where the resolve writes the diffuse light (R9G9B9E5 as 32-bit integers)
/// and reads the scene's depth, and where the other writes the light of
/// visible surfaces: root parameter and place in its table, in dwords.
pub(crate) const LIGHT: (u8, u32) = (1, 176);
pub(crate) const DEPTH: (u8, u32) = (0, 464);
pub(crate) const RADIANCE: (u8, u32) = (1, 16);
/// Where the light the air scatters is.
pub(crate) const AIR: (u8, u32) = (1, 32);

/// The share of the estimate the light is raised to.
const LEVEL: f32 = 0.8;
/// The most the air scatters, as a multiple of the light around.
const AIR_MOST: f32 = 1.5;

#[cfg(windows)]
const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=12, b0), DescriptorTable(SRV(t0)), DescriptorTable(UAV(u0)), UAV(u1), UAV(u2)"
#define CX 64
#define CY 36
#define CELLS (CX * CY)
#define PX 160
#define PY 90
cbuffer Set : register(b0) {
    float level; float constant; float strength; float radius;
    float near; float tan_y; uint width; uint height;
    float follow; float most; float air; float unused;
};
Texture2D<float> depth : register(t0);
// Cells: the light they send out (then, at CELLS, the slow mean), from
// CELLS + 1 on where they are.
RWStructuredBuffer<float4> cells : register(u1);
// Three a point: red, green and blue, each a mean and a direction.
RWStructuredBuffer<float4> points : register(u2);
static const float3 LUMA = float3(0.2126, 0.7152, 0.0722);

// The point seen at a texel, in metres from the eye (x right, y up, z away).
float3 seen(int2 p, float2 size) {
    float d = depth.Load(int3(clamp(p, int2(0, 0), int2(size) - 1), 0));
    float z = min(near / max(d, 1e-7), 1000.0);
    float2 ndc = (float2(p) + 0.5) / size * 2.0 - 1.0;
    return float3(ndc.x * tan_y * size.x / size.y * z, -ndc.y * tan_y * z, z);
}

#ifdef KEEP
RWTexture2D<float3> radiance : register(u0);
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void keep(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    radiance.GetDimensions(w, h);
    float3 sum = 0;
    for (uint y = 0; y < 5; y++) for (uint x = 0; x < 5; x++) {
        uint2 p = uint2((float2(at.xy) + (float2(x, y) + 0.5) / 5.0) * float2(w, h) / float2(CX, CY));
        float3 c = max(radiance[p], 0.0);
        c = any(isnan(c)) || any(isinf(c)) ? 0.0 : c;
        // Lamps and glints count, but not for everything.
        sum += c / max(1.0, dot(c, LUMA) / 20.0);
    }
    cells[at.y * CX + at.x] = float4(sum / 25.0, 1.0);
}
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void mean() {
    float3 sum = 0;
    for (uint i = 0; i < CELLS; i++) sum += cells[i].rgb;
    float4 was = cells[CELLS];
    float3 now = sum / CELLS;
    cells[CELLS] = float4(was.a > 0.0 ? lerp(was.rgb, now, follow) : now, 1.0);
}
#endif

#ifdef PLACE
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void place(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    float3 p = seen(int2((float2(at.xy) + 0.5) * size / float2(CX, CY)), size);
    cells[CELLS + 1 + at.y * CX + at.x] = float4(p, p.z * p.z);
}
#endif

#ifdef GATHER
[RootSignature(RS)]
[numthreads(8, 2, 1)]
void gather(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    float3 p = seen(int2((float2(at.xy) + 0.5) * size / float2(PX, PY)), size);
    float r2 = 0.25 + 0.0025 * p.z * p.z;
    float whole = 0;
    float3 toward = 0, light = 0, red = 0, green = 0, blue = 0;
    for (uint i = 0; i < CELLS; i++) {
        float4 c = cells[CELLS + 1 + i];
        float3 L = cells[i].rgb;
        float3 d = c.xyz - p;
        float dd = dot(d, d);
        float w = c.w / (dd + r2);
        float3 dir = d / sqrt(dd + 0.25 * r2);
        whole += w;
        toward += w * dir;
        light += w * L;
        red += w * L.r * dir;
        green += w * L.g * dir;
        blue += w * L.b * dir;
    }
    whole = max(whole, 1e-6);
    light /= whole;
    toward /= whole;
    uint at0 = (at.y * PX + at.x) * 3;
    points[at0] = float4(red / whole - light.r * toward, light.r);
    points[at0 + 1] = float4(green / whole - light.g * toward, light.g);
    points[at0 + 2] = float4(blue / whole - light.b * toward, light.b);
}
#endif

#ifdef AIR
RWTexture3D<float3> scattered : register(u0);
// No more than a multiple of the light around: of the room as the last
// seconds showed it, and of the surface seen in this direction (towards a
// window the air outside may be as bright as the sky is).
[RootSignature(RS)]
[numthreads(8, 8, 2)]
void clear_air(uint3 at : SV_DispatchThreadID) {
    // (C6: no light kept yet, nothing to bound by: the gate is here, on the
    // card, not at translation.)
    if (cells[CELLS].a <= 0.0) return;
    uint w, h, d;
    scattered.GetDimensions(w, h, d);
    if (at.x >= w || at.y >= h || at.z >= d) return;
    uint2 q = min(uint2((float2(at.xy) + 0.5) / float2(w, h) * float2(PX, PY)), uint2(PX - 1, PY - 1));
    uint at0 = (q.y * PX + q.x) * 3;
    float3 seen_there = float3(points[at0].w, points[at0 + 1].w, points[at0 + 2].w);
    float far = float(at.z) / float(d);
    float cap = air * lerp(dot(cells[CELLS].rgb, LUMA), dot(seen_there, LUMA), far);
    float3 c = scattered[at];
    float has = dot(c, LUMA);
    if (has > cap) scattered[at] = c * (cap / has);
}
#endif

#ifdef RAISE
RWTexture2D<uint> light : register(u0);
float3 unpack(uint v) {
    return float3(v & 511, (v >> 9) & 511, (v >> 18) & 511) * exp2(float(v >> 27) - 24.0);
}
uint pack(float3 c) {
    c = clamp(c, 0.0, 65408.0);
    float top = max(c.r, max(c.g, c.b));
    int e = clamp(int(floor(log2(max(top, 1e-9)))) + 16, 0, 31);
    float scale = exp2(float(24 - e));
    if (top * scale >= 511.5) { e = min(e + 1, 31); scale = exp2(float(24 - e)); }
    uint3 m = min(uint3(c * scale + 0.5), 511u);
    return m.r | (m.g << 9) | (m.b << 18) | (uint(e) << 27);
}
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void raise(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    if (at.x >= width || at.y >= height) return;
    // (C6: no light kept yet: the program's light stays as it is.)
    if (cells[CELLS].a <= 0.0) return;
    int2 p = int2(at.xy);
    float3 c = seen(p, size);
    float3 l = seen(p + int2(-1, 0), size), r = seen(p + int2(1, 0), size);
    float3 u = seen(p + int2(0, -1), size), d = seen(p + int2(0, 1), size);
    float3 dx = abs(l.z - c.z) < abs(r.z - c.z) ? c - l : r - c;
    float3 dy = abs(u.z - c.z) < abs(d.z - c.z) ? c - u : d - c;
    float3 n = normalize(cross(dy, dx) + float3(0, 0, -1e-9));
    if (dot(n, c) > 0.0) n = -n;
    // How open it is (as in beloooo's cd9f78ce).
    float open = 1.0;
    float px = min(radius * size.y / (2.0 * tan_y * c.z), 128.0);
    float noise = frac(52.9829189 * frac(dot(float2(p), float2(0.06711056, 0.00583715))));
    if (strength > 0.0 && px >= 1.5 && c.z < 400.0) {
        float sum = 0.0;
        const int N = 12;
        for (int i = 0; i < N; i++) {
            float a = i * 2.399963 + noise * 6.2831853;
            float2 o = float2(cos(a), sin(a)) * (sqrt((i + 0.5) / N) * px);
            float3 v = seen(p + int2(round(o)), size) - c;
            float vv = dot(v, v);
            float over = dot(v, n) - 0.004 * c.z - 0.005;
            sum += max(over, 0.0) / sqrt(vv + 1e-6) * saturate(1.0 - vv / (radius * radius));
        }
        open = saturate(1.0 - strength * 2.0 * sum / N);
    }
    float3 found;
    if (constant > 0.0) {
        found = float3(1.0, 0.98, 0.94) * constant * open;
        light[p] = pack(found);
        return;
    }
    // Between the four points around, those at its own depth first; which
    // four is dithered a little.
    float2 g = (float2(p) + 0.5) / size * float2(PX, PY) - 0.5 + (noise - 0.5) * 0.5;
    int2 g0 = int2(floor(g));
    float2 f = g - float2(g0);
    float4 sr = 0, sg = 0, sb = 0;
    float sum = 0;
    for (int k = 0; k < 4; k++) {
        int2 q = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
        float z = seen(int2((float2(q) + 0.5) * size / float2(PX, PY)), size).z;
        float2 b = float2(k & 1 ? f.x : 1 - f.x, k >> 1 ? f.y : 1 - f.y);
        float w = (b.x * b.y + 1e-3) / (0.02 + abs(z - c.z) / c.z);
        uint at0 = (q.y * PX + q.x) * 3;
        sr += w * points[at0];
        sg += w * points[at0 + 1];
        sb += w * points[at0 + 2];
        sum += w;
    }
    float3 all = float3(sr.w, sg.w, sb.w) / sum;
    found = all + 1.2 * float3(dot(sr.xyz, n), dot(sg.xyz, n), dot(sb.xyz, n)) / sum;
    found = clamp(found, 0.2 * all, 2.5 * all);
    found = lerp(found, cells[CELLS].rgb, 0.2) * level * open;
    float3 was = unpack(light[p]);
    // What the program left counts as far as it can be true: the sky's light
    // outdoors, not the blocks of other memory.
    float top = max(dot(found, LUMA) * most, 1e-6);
    float has = dot(was, LUMA);
    was *= min(1.0, top / max(has, 1e-6));
    light[p] = pack(max(was, found));
}
#endif
"#;

/// The card side: the passes, made once, and what is recorded after a
/// title dispatch (host only).
#[cfg(windows)]
mod card {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::{PCSTR, s};

    use super::{AIR_MOST, LEVEL, Role};

    use super::SOURCE;

    /// Bytes of the cells' buffer and of the points'.
    const CELLS: u64 = 64 * 36;
    const CELL_BYTES: u64 = (2 * CELLS + 1) * 16;
    const POINT_BYTES: u64 = 160 * 90 * 48;

    struct Pass {
        root: ID3D12RootSignature,
        keep: ID3D12PipelineState,
        mean: ID3D12PipelineState,
        place: ID3D12PipelineState,
        gather: ID3D12PipelineState,
        raise: ID3D12PipelineState,
        air: ID3D12PipelineState,
        cells: ID3D12Resource,
        points: ID3D12Resource,
    }
    // SAFETY: D3D12 objects are free-threaded.
    unsafe impl Send for Pass {}
    // SAFETY: as above.
    unsafe impl Sync for Pass {}

    pub(super) fn compile(part: &str, entry: PCSTR) -> windows::core::Result<ID3DBlob> {
        let source = format!("#define {part}\n{SOURCE}");
        let mut code: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        // SAFETY: the source and names live through the call; out pointers are ours.
        let made = unsafe {
            D3DCompile(source.as_ptr().cast(), source.len(), s!("ambient"), None, None, entry, s!("cs_5_1"), 0, 0, &mut code, Some(&mut errors))
        };
        if let Err(e) = made {
            let text = errors.map(|b| {
                // SAFETY: a blob of text.
                unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())).into_owned() }
            });
            tracing::warn!(error = %e, text = text.unwrap_or_default(), "ambient stand-in: a pass does not compile");
            return Err(e);
        }
        code.ok_or_else(windows::core::Error::empty)
    }

    /// A buffer of `bytes` in the card's memory, for unordered access (it stays
    /// in that state).
    fn uav_buffer(device: &ID3D12Device, bytes: u64) -> windows::core::Result<ID3D12Resource> {
        let mut made: Option<ID3D12Resource> = None;
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        // SAFETY: valid descriptions; an out pointer of ours.
        unsafe {
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                None,
                &mut made,
            )?;
        }
        made.ok_or_else(windows::core::Error::empty)
    }

    fn make(device: &ID3D12Device) -> windows::core::Result<Pass> {
        let mut root: Option<ID3D12RootSignature> = None;
        let mut pipeline = |part: &str, entry| -> windows::core::Result<ID3D12PipelineState> {
            let code = compile(part, entry)?;
            // SAFETY: the blob holds the code while `code` lives.
            let bytes = unsafe { std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()) };
            // SAFETY: the root signature is inside the shader; plain creations.
            unsafe {
                if root.is_none() {
                    root = Some(device.CreateRootSignature(0, bytes)?);
                }
                let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
                    ..Default::default()
                };
                device.CreateComputePipelineState(&desc)
            }
        };
        let keep = pipeline("KEEP", s!("keep"))?;
        let mean = pipeline("KEEP", s!("mean"))?;
        let place = pipeline("PLACE", s!("place"))?;
        let gather = pipeline("GATHER", s!("gather"))?;
        let raise = pipeline("RAISE", s!("raise"))?;
        let air = pipeline("AIR", s!("clear_air"))?;
        Ok(Pass {
            root: root.ok_or_else(windows::core::Error::empty)?,
            keep,
            mean,
            place,
            gather,
            raise,
            air,
            cells: uav_buffer(device, CELL_BYTES)?,
            points: uav_buffer(device, POINT_BYTES)?,
        })
    }

    /// The passes, made once (on the translation worker that first meets a
    /// program of a role; never per dispatch).
    fn pass() -> Option<&'static Pass> {
        static PASS: OnceLock<Option<Pass>> = OnceLock::new();
        PASS.get_or_init(|| {
            make(&crate::host::host().device)
                .inspect(|_| tracing::info!(level = LEVEL, air_most = AIR_MOST, "ambient stand-in: passes made"))
                .inspect_err(|e| tracing::warn!(error = %e, "no stand-in for the indirect light"))
                .ok()
        })
        .as_ref()
    }

    fn uav_barrier(list: &ID3D12GraphicsCommandList) {
        let barrier = D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() };
        // SAFETY: an open list; the barrier names no resource.
        unsafe { list.ResourceBarrier(&[barrier]) };
    }

    // (The old core gated the resolve and air passes on a flag set when a
    // radiance pass was recorded. Translation runs on several workers, so
    // the gate is on the card here: `raise` and `clear_air` do nothing
    // while the cells' slow mean has no light kept (its fourth word 0, as
    // the buffer is made).)

    /// Stand-in passes recorded, by role (resolve, radiance, air), and title
    /// dispatches of a role it did not follow (other tables, another image, no
    /// passes), since the start: the texture line's `ambient` field.
    pub(crate) static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

    /// What the passes read and write, as host views of the title's own slots
    /// in the heap the list has set.
    pub(crate) struct Views {
        /// The image the title's program just wrote.
        pub(crate) image: D3D12_GPU_DESCRIPTOR_HANDLE,
        /// The scene's depth, for [`Role::Resolve`].
        pub(crate) depth: D3D12_GPU_DESCRIPTOR_HANDLE,
        /// The size of the image, and how many slices it has.
        pub(crate) size: [u32; 2],
        pub(crate) slices: u32,
    }

    /// After the title's program of that role, in `l` with the program's view
    /// heap set. Replaces the list's compute root signature and pipeline (the
    /// caller sets the title's again for its next dispatch); false if it
    /// recorded nothing.
    pub(crate) fn after(l: &ID3D12GraphicsCommandList, role: Role, views: &Views) -> bool {
        let Some(pass) = pass() else {
            COUNTS[3].fetch_add(1, Ordering::Relaxed);
            return false;
        };
        let [strength, radius] = [1.0f32, 0.6];
        // The shader's constant level stays 0: the estimate is used.
        let floats = [LEVEL, 0.0, strength, radius, 0.1, 0.45];
        let mut words = [0u32; 12];
        for (to, v) in words.iter_mut().zip(floats) {
            *to = v.to_bits();
        }
        words[6] = views.size[0];
        words[7] = views.size[1];
        words[8] = 0.04f32.to_bits();
        words[9] = 4.0f32.to_bits();
        words[10] = AIR_MOST.to_bits();
        // SAFETY: an open list with the heap of the views set; the title's
        // program has just used both views, so their textures are in the states
        // these views need; the passes' buffers live as long as the process.
        unsafe {
            uav_barrier(l);
            l.SetComputeRootSignature(&pass.root);
            l.SetComputeRoot32BitConstants(0, 12, words.as_ptr().cast(), 0);
            l.SetComputeRootDescriptorTable(1, views.depth);
            l.SetComputeRootDescriptorTable(2, views.image);
            l.SetComputeRootUnorderedAccessView(3, pass.cells.GetGPUVirtualAddress());
            l.SetComputeRootUnorderedAccessView(4, pass.points.GetGPUVirtualAddress());
            let run = |pso: &ID3D12PipelineState, x, y, z| {
                l.SetPipelineState(pso);
                l.Dispatch(x, y, z);
                uav_barrier(l);
            };
            match role {
                Role::Radiance => {
                    run(&pass.keep, 8, 9, 1);
                    run(&pass.mean, 1, 1, 1);
                }
                Role::Air => run(&pass.air, views.size[0].div_ceil(8), views.size[1].div_ceil(8), views.slices.div_ceil(2)),
                Role::Resolve => {
                    run(&pass.place, 8, 9, 1);
                    run(&pass.gather, 20, 45, 1);
                    run(&pass.raise, views.size[0].div_ceil(8), views.size[1].div_ceil(8), 1);
                }
            }
        }
        let i = match role {
            Role::Resolve => 0,
            Role::Radiance => 1,
            Role::Air => 2,
        };
        COUNTS[i].fetch_add(1, Ordering::Relaxed);
        true
    }

}

/// The images a role's passes need, and their checks (the old core's
/// `draw.rs` `ambient`): the image a resolve writes is R32_UINT (holding
/// R9G9B9E5) the size of the depth it reads; the radiance and the air are
/// R11G11B10_FLOAT, the air a volume.
pub(crate) fn image_ok(role: Role, image: &crate::resource::sizes::ResourceDesc, depth: &crate::resource::sizes::ResourceDesc) -> bool {
    const TEXTURE_3D: u32 = 4;
    let format = if role == Role::Resolve { 42 } else { 26 };
    let volume = image.dimension == TEXTURE_3D;
    image.format == format && (depth.width, depth.height) == (image.width, image.height) && volume == (role == Role::Air)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use super::card::compile;
    #[cfg(windows)]
    use windows::core::s;

    #[test]
    fn roles_by_name() {
        assert_eq!(role(b"..CS_ScreenProbes_TemporalResolve_a911b49c_Wrapped.."), Some(Role::Resolve));
        assert_eq!(role(b"..CS_CacheScreenSpaceRadiance_eed2fc35.."), Some(Role::Radiance));
        assert_eq!(role(b"CS_AccumulateLocalLightInscatteringVolume_7e2f5eef"), Some(Role::Air));
        assert_eq!(role(b"CS_TemporalResolve"), None);
    }

    fn tex(dimension: u32, w: u64, h: u32, depth: u16, format: u32) -> crate::resource::sizes::ResourceDesc {
        crate::resource::sizes::ResourceDesc {
            dimension,
            alignment: 0,
            width: w,
            height: h,
            depth_or_array_size: depth,
            mip_levels: 1,
            format,
            sample_count: 1,
            sample_quality: 0,
            layout: 0,
            flags: 0,
        }
    }

    #[test]
    fn images_by_role() {
        let depth = tex(3, 1920, 1080, 1, 40);
        assert!(image_ok(Role::Resolve, &tex(3, 1920, 1080, 1, 42), &depth));
        assert!(!image_ok(Role::Resolve, &tex(3, 960, 540, 1, 42), &depth), "another size");
        assert!(!image_ok(Role::Resolve, &tex(3, 1920, 1080, 1, 26), &depth), "another format");
        let radiance = tex(3, 640, 360, 1, 26);
        assert!(image_ok(Role::Radiance, &radiance, &radiance));
        assert!(!image_ok(Role::Radiance, &tex(4, 640, 360, 64, 26), &tex(4, 640, 360, 64, 26)), "a volume");
        let air = tex(4, 160, 90, 64, 26);
        assert!(image_ok(Role::Air, &air, &air));
        assert!(!image_ok(Role::Air, &radiance, &radiance), "not a volume");
    }

    /// The passes compile with the system's compiler.
    #[cfg(windows)]
    #[test]
    fn the_passes_compile() {
        for (part, entry) in [("KEEP", s!("keep")), ("KEEP", s!("mean")), ("PLACE", s!("place")), ("GATHER", s!("gather")), ("RAISE", s!("raise")), ("AIR", s!("clear_air"))] {
            compile(part, entry).expect("the pass compiles");
        }
    }
}
