//! Card time of small runs on this stack (diagnostics; session "card time", 2026-12-02). Synthetic
//! programs only, no title data. Every line `info` is a measurement: one list of N operations
//! between two timestamps, five lists a case, the median a case (us per operation).
//!
//! Part A, the fixed cost of one run: a near-empty dispatch (one group of 64 threads storing a
//! dword) back to back, with a UAV barrier between, with the pipeline changed between, through
//! `ExecuteIndirect`, a wider near-empty dispatch, a barrier alone, a timestamp alone.
//!
//! Part B, the argument clamp pass (`victory-gpu2::indirect`): 256 passes in a list as the core
//! records them (its arena and stamps), then the same sequence recorded here without the per-pass
//! stamps, with the job table in card memory, with the shader's job load moved ahead of the count,
//! with a trivial shader, and the barriers alone. Each pass with 1 or 16 jobs. Checks: the variants'
//! scratch places equal the core pass's (so a variant measured is a variant that does the same work).
//!
//! Runs only when named (`--only overhead`).

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::s;

use victory_gpu2::indirect::{Arena, CHUNK, DISPATCH, JOBS, Pass, SLOT, SOURCE, STATE_INDIRECT, STATE_REST, TABLE_BYTES, WINDOWS, widest};

use super::{LIMIT, Options, median};
use crate::Report;
use crate::gpu::{Gpu, R, err, transition};

const N: u32 = 1000;
const REPS: usize = 5;
const PASSES: u32 = 256;

fn null_uav() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 { UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }) },
    }
}

fn compile(gpu: &Gpu, source: &str) -> R<(ID3D12RootSignature, ID3D12PipelineState)> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; out pointers ours.
    let made = unsafe { D3DCompile(source.as_ptr().cast(), source.len(), s!("overhead"), None, None, s!("main"), s!("cs_5_1"), 0, 0, &mut code, Some(&mut errors)) };
    if let Err(e) = made {
        let text = errors.map(|b| {
            // SAFETY: a blob of text.
            unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())).into_owned() }
        });
        return Err(format!("compile: {e} {}", text.unwrap_or_default()));
    }
    let code = code.ok_or("no code")?;
    // SAFETY: the blob's bytes, while `code` lives.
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
    let pso = unsafe { gpu.dev.CreateComputePipelineState(&desc) }.map_err(err)?;
    Ok((root, pso))
}

fn tiny(tag: u32) -> String {
    format!(
        "#define RS \"RootConstants(num32BitConstants=1, b0), UAV(u0)\"\ncbuffer C : register(b0) {{ uint tag; }};\nRWByteAddressBuffer o : register(u0);\n[RootSignature(RS)]\n[numthreads(64, 1, 1)]\nvoid main(uint3 id : SV_DispatchThreadID) {{ o.Store((id.x & 1023u) * 4, id.x ^ tag ^ {tag}u); }}\n"
    )
}

/// Times `f` (recording `n` operations into a list) REPS times: the median card time per
/// operation, in microseconds.
fn time(gpu: &Gpu, n: u32, mut f: impl FnMut(&ID3D12GraphicsCommandList) -> R<()>) -> R<f64> {
    let rb = gpu.readback(16)?;
    let mut v = Vec::new();
    for _ in 0..REPS {
        gpu.run(LIMIT, |l| {
            gpu.timestamp(l, 0);
            f(l)?;
            gpu.timestamp(l, 1);
            gpu.resolve_timestamps(l, 2, &rb);
            Ok(())
        })?;
        let t = gpu.read(&rb, 0, 4)?;
        let (a, b) = (u64::from(t[0]) | u64::from(t[1]) << 32, u64::from(t[2]) | u64::from(t[3]) << 32);
        v.push(gpu.ms(b.saturating_sub(a)) * 1000.0 / f64::from(n));
    }
    Ok(median(&mut v))
}

pub fn run(gpu: &Gpu, _o: &Options) -> Report {
    let mut r = Report::new("overhead");
    if let Err(e) = fixed(gpu, &mut r) {
        r.check("fixed costs ran", false, e);
    }
    if let Err(e) = clamps(gpu, &mut r) {
        r.check("clamp passes ran", false, e);
    }
    r
}

fn fixed(gpu: &Gpu, r: &mut Report) -> R<()> {
    let (root, a) = compile(gpu, &tiny(1))?;
    let (_, b) = compile(gpu, &tiny(2))?;
    let (root2, c) = compile(gpu, &tiny(3).replace("RootConstants(num32BitConstants=1, b0), UAV(u0)", "UAV(u0), RootConstants(num32BitConstants=1, b0)"))?;
    let out = gpu.card_buffer(64 << 10)?;
    // SAFETY: a buffer.
    let va = unsafe { out.GetGPUVirtualAddress() };
    let args = gpu.card_buffer(256)?;
    super::fill(gpu, &args, 0, &[1, 1, 1, 64, 1, 1])?;
    let argument = D3D12_INDIRECT_ARGUMENT_DESC { Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, ..Default::default() };
    let mut sig: Option<ID3D12CommandSignature> = None;
    // SAFETY: one argument, no root arguments.
    unsafe { gpu.dev.CreateCommandSignature(&D3D12_COMMAND_SIGNATURE_DESC { ByteStride: 12, NumArgumentDescs: 1, pArgumentDescs: &argument, NodeMask: 0 }, None::<&ID3D12RootSignature>, &mut sig) }
        .map_err(err)?;
    let sig = sig.ok_or("no signature")?;
    let set = |l: &ID3D12GraphicsCommandList, root: &ID3D12RootSignature, pso: &ID3D12PipelineState, swapped: bool| {
        // SAFETY: an open list; our objects.
        unsafe {
            l.SetComputeRootSignature(root);
            l.SetPipelineState(pso);
            let k = [7u32];
            l.SetComputeRoot32BitConstants(u32::from(swapped), 1, k.as_ptr().cast(), 0);
            l.SetComputeRootUnorderedAccessView(u32::from(!swapped), va);
        }
    };
    type Case<'a> = (&'a str, Box<dyn FnMut(&ID3D12GraphicsCommandList) -> R<()> + 'a>);
    let cases: Vec<Case> = vec![
        ("A1 dispatch(1), same pipeline, no barrier", Box::new(|l| {
            set(l, &root, &a, false);
            for _ in 0..N {
                unsafe { l.Dispatch(1, 1, 1) };
            }
            Ok(())
        })),
        ("A2 dispatch(1), same pipeline, UAV barrier between", Box::new(|l| {
            set(l, &root, &a, false);
            for _ in 0..N {
                unsafe {
                    l.Dispatch(1, 1, 1);
                    l.ResourceBarrier(&[null_uav()]);
                }
            }
            Ok(())
        })),
        ("A3 dispatch(1), pipeline changed each time, no barrier", Box::new(|l| {
            set(l, &root, &a, false);
            for i in 0..N {
                unsafe {
                    l.SetPipelineState(if i % 2 == 0 { &a } else { &b });
                    l.Dispatch(1, 1, 1);
                }
            }
            Ok(())
        })),
        ("A4 dispatch(1), pipeline changed each time, UAV barrier between", Box::new(|l| {
            set(l, &root, &a, false);
            for i in 0..N {
                unsafe {
                    l.SetPipelineState(if i % 2 == 0 { &a } else { &b });
                    l.Dispatch(1, 1, 1);
                    l.ResourceBarrier(&[null_uav()]);
                }
            }
            Ok(())
        })),
        ("A5 dispatch(1), root signature and pipeline changed each time, UAV barrier between", Box::new(|l| {
            for i in 0..N {
                if i % 2 == 0 {
                    set(l, &root, &a, false);
                } else {
                    set(l, &root2, &c, true);
                }
                unsafe {
                    l.Dispatch(1, 1, 1);
                    l.ResourceBarrier(&[null_uav()]);
                }
            }
            Ok(())
        })),
        ("A6 ExecuteIndirect of one dispatch(1), same pipeline, UAV barrier between", Box::new(|l| {
            unsafe { l.ResourceBarrier(&[transition(&args, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT)]) };
            set(l, &root, &a, false);
            for _ in 0..N {
                unsafe {
                    l.ExecuteIndirect(&sig, 1, &args, 0, None, 0);
                    l.ResourceBarrier(&[null_uav()]);
                }
            }
            unsafe { l.ResourceBarrier(&[transition(&args, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_COMMON)]) };
            Ok(())
        })),
        ("A7 ExecuteIndirect of one dispatch(1), same pipeline, no barrier", Box::new(|l| {
            unsafe { l.ResourceBarrier(&[transition(&args, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT)]) };
            set(l, &root, &a, false);
            for _ in 0..N {
                unsafe { l.ExecuteIndirect(&sig, 1, &args, 0, None, 0) };
            }
            unsafe { l.ResourceBarrier(&[transition(&args, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_COMMON)]) };
            Ok(())
        })),
        ("A8 dispatch(64) (4,096 threads), same pipeline, UAV barrier between", Box::new(|l| {
            set(l, &root, &a, false);
            for _ in 0..N {
                unsafe {
                    l.Dispatch(64, 1, 1);
                    l.ResourceBarrier(&[null_uav()]);
                }
            }
            Ok(())
        })),
        ("A9 dispatch(1024) (65,536 threads), same pipeline, UAV barrier between", Box::new(|l| {
            set(l, &root, &a, false);
            for _ in 0..N {
                unsafe {
                    l.Dispatch(1024, 1, 1);
                    l.ResourceBarrier(&[null_uav()]);
                }
            }
            Ok(())
        })),
        ("A10 UAV barrier alone", Box::new(|l| {
            for _ in 0..N {
                unsafe { l.ResourceBarrier(&[null_uav()]) };
            }
            Ok(())
        })),
        ("A11 dispatch(1) with a timestamp after each, no barrier", Box::new(|l| {
            set(l, &root, &a, false);
            for i in 0..N {
                unsafe { l.Dispatch(1, 1, 1) };
                gpu.timestamp(l, 2 + (i % 512));
            }
            Ok(())
        })),
    ];
    for (name, mut f) in cases {
        let us = time(gpu, N, &mut f)?;
        r.say(format!("info {name}: {us:.2} us each"));
    }
    Ok(())
}

/// The clamp pass's shader with the job's load moved ahead of the count's (two loads from upload
/// memory at once, not one after the other). Same results: a thread past the count loads a job
/// it does not use (the table holds all 64).
fn parallel_source() -> String {
    SOURCE
        .replace("    uint count = min(jobs.Load(0), 64u);\n", "    uint4 job_early = jobs.Load4(16 + id.x * 16);\n    uint count = min(jobs.Load(0), 64u);\n")
        .replace("        job = jobs.Load4(16 + id.x * 16);\n", "        job = job_early;\n")
}

/// A shader with the pass's root signature that copies each job's record unbounded.
const TRIVIAL: &str = r#"
#define RS "RootConstants(num32BitConstants=1, b0), SRV(t0), SRV(t1), SRV(t2), SRV(t3), SRV(t4), UAV(u0), UAV(u1)"
cbuffer Constants : register(b0) { uint flags; };
ByteAddressBuffer src0 : register(t0);
ByteAddressBuffer src1 : register(t1);
ByteAddressBuffer src2 : register(t2);
ByteAddressBuffer src3 : register(t3);
ByteAddressBuffer jobs : register(t4);
RWByteAddressBuffer dst_args : register(u0);
RWByteAddressBuffer budget : register(u1);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint count = min(jobs.Load(0), 64u);
    if (id.x >= count) return;
    uint4 job = jobs.Load4(16 + id.x * 16);
    dst_args.Store3(job.z, src0.Load3(job.y));
}
"#;

struct Mimic {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

fn clamps(gpu: &Gpu, r: &mut Report) -> R<()> {
    let wide = widest(false);
    let pass = Pass::new(&gpu.dev, wide)?;
    let arena = Arena::new(&gpu.dev, PASSES, gpu.ts_frequency)?;
    // Sources: dispatch records [g, 1, 1] in a card buffer.
    let src_dwords: Vec<u32> = (0..4096u32).map(|i| if i % 4 == 0 { 1 + (i / 4) % 50 } else if i % 4 == 3 { 0 } else { 1 }).collect();
    let src = gpu.card_buffer(16 << 10)?;
    super::fill(gpu, &src, 0, &src_dwords)?;
    // SAFETY: a buffer.
    let src_va = unsafe { src.GetGPUVirtualAddress() };
    let sources = [src_va; WINDOWS];
    let mimics = [
        ("as built", compile(gpu, &format!("#define WIDEST {wide}u\n{SOURCE}"))?),
        ("job load ahead of the count", compile(gpu, &format!("#define WIDEST {wide}u\n{}", parallel_source()))?),
        ("trivial shader", compile(gpu, TRIVIAL)?),
    ];
    let mimics: Vec<(&str, Mimic)> = mimics.into_iter().map(|(n, (root, pso))| (n, Mimic { root, pso })).collect();
    // Our own scratch, tables (upload and card) for the mimics.
    let scratch = gpu.card_buffer(u64::from(PASSES) * CHUNK)?;
    // SAFETY: a buffer.
    let scratch_va = unsafe { scratch.GetGPUVirtualAddress() };
    let tables_bytes = u64::from(PASSES) * TABLE_BYTES;
    let card_tables = gpu.card_buffer(tables_bytes.next_multiple_of(256))?;
    // SAFETY: a buffer.
    let card_tables_va = unsafe { card_tables.GetGPUVirtualAddress() };
    let rb = gpu.readback(u64::from(PASSES) * CHUNK)?;
    for jobs in [1u32, 16] {
        // The arena's tables: pass p's jobs are records (p * 16 + j) % 1024, all dispatches.
        let chunks: Vec<u32> = (0..PASSES).map(|_| arena.take().ok_or_else(|| "no chunk".to_string())).collect::<R<_>>()?;
        let mut words = Vec::new();
        for (p, &c) in chunks.iter().enumerate() {
            // SAFETY: our chunk; nothing reads it yet.
            let mut t = unsafe { arena.table(c) };
            for j in 0..jobs {
                t.place(0, ((p as u32 * 16 + j) % 1024) * 16, DISPATCH).ok_or("place")?;
            }
        }
        // The same tables as dwords, by chunk (read back from what Table wrote: rebuild here).
        for p in 0..PASSES {
            let c = chunks[p as usize];
            let mut tw = vec![0u32; (TABLE_BYTES / 4) as usize];
            // SAFETY: a vector of ours, outliving the table.
            let mut t = unsafe { victory_gpu2::indirect::Table::new(tw.as_mut_ptr(), (u64::from(c) * CHUNK) as u32) };
            for j in 0..jobs {
                t.place(0, ((p * 16 + j) % 1024) * 16, DISPATCH).ok_or("place")?;
            }
            words.extend_from_slice(&tw);
        }
        let up_tables = gpu.upload(&words)?;
        // SAFETY: a buffer.
        let up_tables_va = unsafe { up_tables.GetGPUVirtualAddress() };
        super::fill(gpu, &card_tables, 0, &words)?;
        // The core's pass, as recorded by the core (stamps per pass).
        let us = time(gpu, PASSES, |l| {
            for (i, &c) in chunks.iter().enumerate() {
                // SAFETY: an open list; our chunks.
                unsafe { arena.record_pass(&pass, l, (c, chunks[0], i == 0), if i == 0 { STATE_REST } else { STATE_INDIRECT }, sources, true) };
            }
            // SAFETY: as above.
            unsafe { arena.end(l, &chunks, chunks[0], true) };
            Ok(())
        })?;
        let (pass_ns, drain_ns, _) = arena.read(&chunks, chunks[0]);
        r.say(format!(
            "info B {jobs} job(s): the core's pass, as recorded (stamps per pass): {us:.2} us a pass; its own stamps say pass {:.2} us, opening barrier {:.2} us",
            pass_ns as f64 / 1e3 / f64::from(PASSES),
            drain_ns as f64 / 1e3 / f64::from(PASSES)
        ));
        // The core's results, as the reference for the mimics.
        gpu.run(LIMIT, |l| {
            unsafe {
                l.ResourceBarrier(&[transition(arena.scratch(), STATE_REST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                l.CopyBufferRegion(&rb, 0, arena.scratch(), 0, u64::from(PASSES) * CHUNK);
                l.ResourceBarrier(&[transition(arena.scratch(), D3D12_RESOURCE_STATE_COPY_SOURCE, STATE_REST)]);
            }
            Ok(())
        })?;
        let places = |d: &[u32], base_chunk: &dyn Fn(u32) -> u32| -> Vec<u32> {
            let mut v = Vec::new();
            for p in 0..PASSES {
                let at = (u64::from(base_chunk(p)) * CHUNK / 4) as usize;
                v.extend_from_slice(&d[at..at + (jobs * SLOT / 4) as usize]);
            }
            v
        };
        let reference = places(&gpu.read(&rb, 0, (u64::from(PASSES) * CHUNK / 4) as usize)?, &|p| chunks[p as usize]);
        for (name, m) in &mimics {
            for (table_name, tva) in [("table in upload memory", up_tables_va), ("table in card memory", card_tables_va)] {
                if *name == "trivial shader" && tva == card_tables_va {
                    continue;
                }
                let rec = |l: &ID3D12GraphicsCommandList, dispatch: bool| {
                    for p in 0..PASSES {
                        let c = chunks[p as usize];
                        let before = if p == 0 { STATE_REST } else { STATE_INDIRECT };
                        let flags = [u32::from(p == 0)];
                        // SAFETY: an open list; our objects.
                        unsafe {
                            l.ResourceBarrier(&[null_uav(), transition(&scratch, before, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                            if dispatch {
                                l.SetComputeRootSignature(&m.root);
                                l.SetPipelineState(&m.pso);
                                l.SetComputeRoot32BitConstants(0, 1, flags.as_ptr().cast(), 0);
                                for i in 0..WINDOWS as u32 {
                                    l.SetComputeRootShaderResourceView(1 + i, src_va);
                                }
                                l.SetComputeRootShaderResourceView(1 + WINDOWS as u32, tva + u64::from(p) * TABLE_BYTES);
                                l.SetComputeRootUnorderedAccessView(2 + WINDOWS as u32, scratch_va);
                                l.SetComputeRootUnorderedAccessView(3 + WINDOWS as u32, scratch_va + u64::from(chunks[0]) * CHUNK + u64::from(JOBS * SLOT));
                                l.Dispatch(1, 1, 1);
                            }
                            l.ResourceBarrier(&[null_uav(), transition(&scratch, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, STATE_INDIRECT)]);
                        }
                        let _ = c;
                    }
                    unsafe { l.ResourceBarrier(&[transition(&scratch, STATE_INDIRECT, STATE_REST)]) };
                };
                let us = time(gpu, PASSES, |l| {
                    rec(l, true);
                    Ok(())
                })?;
                r.say(format!("info B {jobs} job(s): {name}, {table_name}, no stamps: {us:.2} us a pass"));
                if *name != "trivial shader" {
                    gpu.run(LIMIT, |l| {
                        unsafe {
                            l.ResourceBarrier(&[transition(&scratch, STATE_REST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                            l.CopyBufferRegion(&rb, 0, &scratch, 0, u64::from(PASSES) * CHUNK);
                            l.ResourceBarrier(&[transition(&scratch, D3D12_RESOURCE_STATE_COPY_SOURCE, STATE_REST)]);
                        }
                        Ok(())
                    })?;
                    let got = places(&gpu.read(&rb, 0, (u64::from(PASSES) * CHUNK / 4) as usize)?, &|p| chunks[p as usize]);
                    r.check(&format!("B {jobs} job(s): {name}, {table_name}: places as the core's pass"), got == reference, format!("{} dwords", got.len()));
                }
            }
        }
        let us = time(gpu, PASSES, |l| {
            for p in 0..PASSES {
                let before = if p == 0 { STATE_REST } else { STATE_INDIRECT };
                unsafe {
                    l.ResourceBarrier(&[null_uav(), transition(&scratch, before, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                    l.ResourceBarrier(&[null_uav(), transition(&scratch, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, STATE_INDIRECT)]);
                }
            }
            unsafe { l.ResourceBarrier(&[transition(&scratch, STATE_INDIRECT, STATE_REST)]) };
            Ok(())
        })?;
        r.say(format!("info B {jobs} job(s): the barriers alone: {us:.2} us a pass"));
        arena.give(&chunks);
    }
    Ok(())
}
