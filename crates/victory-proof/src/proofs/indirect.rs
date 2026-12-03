//! The indirect argument clamps (`victory-gpu2::indirect`, session C4) on the real host stack: the
//! pass the new core records before indirect executions, its arena and command signatures, against
//! the CPU's account of it (`indirect::model`, `indirect::charge`). Synthetic records only, no title
//! data. Lines `ok`/`FAIL` are checks; `info` lines are measurements.
//!
//! Cases:
//! - `bounds`: every kind, filled and unfilled (all ones) records, past every limit, from two source
//!   windows, one record asked for twice: the scratch places hold what the model says, the budget
//!   what the charges add to.
//! - `budget`: records whose costs pass the list budget: those past it run empty, counted.
//! - `again`: one list with two passes, sent twice: the second pass goes on with the first's budget,
//!   and the second run starts from a whole budget (the list's first pass zeroes it).
//! - `executes`: `ExecuteIndirect` dispatches of a counting program read the bounded records with
//!   the arena's signature, one record shared by two executions, a run of three records read by one
//!   execution, and an unfilled record that must run nothing.
//! - `timing`: the arena's timestamps of a pass.

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::s;

use victory_gpu2::indirect::{
    Arena, BUDGET, CHUNK, DISPATCH, DRAW, INDEXED, JOBS, MESH, Notes, Pass, SLOT, STATE_INDIRECT, STATE_REST, Table, WINDOWS,
    charge, model, widest, words,
};

use super::{LIMIT, Options};
use crate::Report;
use crate::gpu::{Gpu, R, err, transition};

/// Bytes of the source buffer, and where its second window starts in it (the pass takes four card
/// addresses; the core gives it 4 GiB apart, the proof any two).
const SOURCE_BYTES: u64 = 64 << 10;
const WINDOW_1: u64 = 32 << 10;

/// One record of the cases: its kind, window and offset in it, and its words.
#[derive(Clone, Copy)]
struct Rec {
    kind: u32,
    window: u32,
    offset: u32,
    words: [u32; 5],
}

fn rec(kind: u32, window: u32, offset: u32, words: [u32; 5]) -> Rec {
    Rec { kind, window, offset, words }
}

/// The source buffer's dwords with `recs` written in.
fn source(recs: &[Rec]) -> Vec<u32> {
    let mut d = vec![0u32; (SOURCE_BYTES / 4) as usize];
    for r in recs {
        let at = ((u64::from(r.window) * WINDOW_1 + u64::from(r.offset)) / 4) as usize;
        let n = words(r.kind).unwrap_or(0) as usize;
        d[at..at + n].copy_from_slice(&r.words[..n]);
    }
    d
}

/// What the pass must leave: per job the bounded words and its cost times its executions, in job
/// order; then the budget after (from `before`) and the refused count.
fn expected(jobs: &[(Rec, u32)], before: u32, wide: u32) -> (Vec<[u32; 5]>, u32, u32) {
    let modelled: Vec<([u32; 5], u32)> = jobs.iter().map(|(r, times)| {
        let (w, cost, _) = model(r.kind, r.words, wide);
        (w, cost * times)
    }).collect();
    let costs: Vec<u32> = modelled.iter().map(|m| m.1).collect();
    let (fits, after, refused) = charge(&costs, before);
    let words = modelled
        .iter()
        .zip(&jobs[..])
        .zip(fits)
        .map(|((&(mut w, _), (r, _)), fit)| {
            if !fit {
                w[0] = 0;
                w[1] = 0;
                if r.kind > INDEXED {
                    w[2] = 0;
                }
            }
            let n = words(r.kind).unwrap_or(0) as usize;
            w[n..].fill(0);
            w
        })
        .collect();
    (words, after, refused)
}

struct Bed<'a> {
    gpu: &'a Gpu,
    pass: Pass,
    arena: Arena,
    src: ID3D12Resource,
    sources: [u64; WINDOWS],
    out: ID3D12Resource,
}

impl Bed<'_> {
    /// Fills a table of `chunk` with `recs` (each placed as `place` says) and returns the places.
    fn fill(&self, table: &mut Table, recs: &[Rec]) -> Vec<u32> {
        recs.iter().map(|r| table.place(r.window, r.offset, r.kind).expect("room in the table")).collect()
    }

    /// Copies chunk `chunk`'s places (all [`JOBS`]) and budget words into `out` at `at`.
    fn copy_out(&self, l: &ID3D12GraphicsCommandList, chunk: u32, at: u64) {
        // SAFETY: an open list; buffers of ours; the scratch buffer is readable as arguments here.
        unsafe {
            l.ResourceBarrier(&[transition(self.arena.scratch(), STATE_INDIRECT, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            l.CopyBufferRegion(&self.out, at, self.arena.scratch(), u64::from(chunk) * CHUNK, CHUNK);
            l.ResourceBarrier(&[transition(self.arena.scratch(), D3D12_RESOURCE_STATE_COPY_SOURCE, STATE_INDIRECT)]);
        }
    }

    /// The places of `places` (bytes into the scratch buffer) as read back from a copy of `chunk` at
    /// `at`, and its budget's words.
    fn read(&self, chunk: u32, at: u64, places: &[u32]) -> R<(Vec<[u32; 5]>, [u32; 5])> {
        let d = self.gpu.read(&self.out, at, (CHUNK / 4) as usize)?;
        let base = u64::from(chunk) * CHUNK;
        let words = places
            .iter()
            .map(|&p| {
                let i = ((u64::from(p) - base) / 4) as usize;
                [d[i], d[i + 1], d[i + 2], d[i + 3], d[i + 4]]
            })
            .collect();
        let b = (u64::from(JOBS * SLOT) / 4) as usize;
        Ok((words, [d[b], d[b + 1], d[b + 2], d[b + 3], d[b + 4]]))
    }
}

/// Compares bounded words, masked to each kind's words.
fn same(got: &[[u32; 5]], want: &[[u32; 5]], kinds: &[u32]) -> (bool, String) {
    for (i, ((g, w), k)) in got.iter().zip(want).zip(kinds).enumerate() {
        let n = words(*k).unwrap_or(0) as usize;
        if g[..n] != w[..n] {
            return (false, format!("job {i} (kind {k}): got {:?}, want {:?}", &g[..n], &w[..n]));
        }
    }
    (got.len() == want.len(), format!("{} jobs as modelled", got.len()))
}

/// A compute program that adds 1 to dword 0 of its root UAV per group (`numthreads(1, 1, 1)`).
fn counter(gpu: &Gpu) -> R<(ID3D12RootSignature, ID3D12PipelineState)> {
    let source = "#define RS \"UAV(u0)\"\nRWByteAddressBuffer hits : register(u0);\n[RootSignature(RS)]\n[numthreads(1, 1, 1)]\nvoid main() { uint was; hits.InterlockedAdd(0, 1, was); }\n";
    let mut code: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; out pointer ours.
    unsafe { D3DCompile(source.as_ptr().cast(), source.len(), s!("counter"), None, None, s!("main"), s!("cs_5_1"), 0, 0, &mut code, None) }
        .map_err(err)?;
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

pub fn run(gpu: &Gpu, _o: &Options) -> Report {
    let mut r = Report::new("indirect");
    if let Err(e) = cases(gpu, &mut r) {
        r.check("ran", false, e);
    }
    r
}

fn cases(gpu: &Gpu, r: &mut Report) -> R<()> {
    let wide = widest(false);
    let pass = Pass::new(&gpu.dev, wide)?;
    let arena = Arena::new(&gpu.dev, 16, gpu.ts_frequency)?;
    let src = gpu.card_buffer(SOURCE_BYTES)?;
    // SAFETY: a buffer.
    let src_va = unsafe { src.GetGPUVirtualAddress() };
    let mut sources = [src_va; WINDOWS];
    sources[1] = src_va + WINDOW_1;
    let out = gpu.readback(8 * CHUNK)?;
    let bed = Bed { gpu, pass, arena, src, sources, out };
    let upload = |recs: &[Rec]| -> R<()> {
        let up = gpu.upload(&source(recs))?;
        gpu.run(LIMIT, |l| {
            // SAFETY: an open list; buffers of ours.
            unsafe {
                l.ResourceBarrier(&[transition(&bed.src, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
                l.CopyBufferRegion(&bed.src, 0, &up, 0, SOURCE_BYTES);
                l.ResourceBarrier(&[transition(&bed.src, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
            }
            Ok(())
        })
    };

    // ---- bounds
    let ones = [u32::MAX; 5];
    let recs = [
        rec(DRAW, 0, 0, [3, 2, 7, 9, 0]),
        rec(DRAW, 0, 16, ones),
        rec(DRAW, 0, 32, [1 << 22, 1000, 0, 0, 0]),
        rec(INDEXED, 0, 64, [36, 4, 100, 5, 1]),
        rec(INDEXED, 0, 96, ones),
        rec(DISPATCH, 0, 128, [70_000, 1, 1, 0, 0]),
        rec(DISPATCH, 0, 144, [4096, 512, 1, 0, 0]),
        rec(DISPATCH, 0, 160, [8, 8, 8, 0, 0]),
        rec(MESH, 0, 176, ones),
        rec(MESH, 0, 192, [100, 9, 9, 0, 0]),
        rec(MESH, 1, 0, [77, 1, 1, 0, 0]),
        rec(DRAW, 1, 16, [5, 1, 0, 0, 0]),
        // Asked again: one job, charged twice.
        rec(MESH, 1, 0, [77, 1, 1, 0, 0]),
    ];
    upload(&recs)?;
    let chunk = bed.arena.take().ok_or("no chunk")?;
    // SAFETY: our chunk; nothing has read its table.
    let mut table = unsafe { bed.arena.table(chunk) };
    let places = bed.fill(&mut table, &recs);
    r.check("bounds: the record asked again shares its job", places[12] == places[10] && table.len() == 12, format!("{} jobs", table.len()));
    let jobs: Vec<(Rec, u32)> = recs[..12].iter().enumerate().map(|(i, x)| (*x, if i == 10 { 2 } else { 1 })).collect();
    gpu.run(LIMIT, |l| {
        // SAFETY: an open list; our chunk.
        unsafe { bed.arena.record_pass(&bed.pass, l, (chunk, chunk, true), STATE_REST, bed.sources, true) };
        bed.copy_out(l, chunk, 0);
        // SAFETY: as above.
        unsafe { bed.arena.end(l, &[chunk], chunk, true) };
        Ok(())
    })?;
    let (got, budget) = bed.read(chunk, 0, &places[..12])?;
    let (want, used, refused) = expected(&jobs, 0, wide);
    let kinds: Vec<u32> = jobs.iter().map(|j| j.0.kind).collect();
    let (ok, detail) = same(&got, &want, &kinds);
    r.check("bounds: every record bounded as modelled", ok, detail);
    r.check("bounds: the budget holds the charges", budget[0] == used && budget[3] == refused, format!("used {} (want {used}), refused {} (want {refused})", budget[0], budget[3]));
    r.check("bounds: the mesh notes", budget[1] == 100 && budget[2] == 100 + 77, format!("largest asked {}, all asked {}", budget[1], budget[2]));
    let (pass_ns, drain_ns, notes) = bed.arena.read(&[chunk], chunk);
    r.check("bounds: the landing's notes are the budget's words", notes == Notes { used: budget[0], largest_asked: budget[1], all_asked: budget[2], refused: budget[3], biggest: budget[4] }, format!("{notes:?}"));
    r.check("timing: the pass was stamped", pass_ns > 0 && pass_ns < 50_000_000, format!("pass {:.3} ms, opening barrier {:.3} ms", pass_ns as f64 / 1e6, drain_ns as f64 / 1e6));
    bed.arena.give(&[chunk]);

    // ---- budget
    // 65,535 x 16 groups (64 threads each) cost 67,107,840: two fit in 2^27, a third does not, and a
    // small one after it still does.
    let big = [65_535, 16, 1, 0, 0];
    let recs = [rec(DISPATCH, 0, 0, big), rec(DISPATCH, 0, 16, big), rec(DISPATCH, 0, 32, big), rec(DRAW, 0, 48, [3, 1, 0, 0, 0])];
    upload(&recs)?;
    let chunk = bed.arena.take().ok_or("no chunk")?;
    // SAFETY: as above.
    let mut table = unsafe { bed.arena.table(chunk) };
    let places = bed.fill(&mut table, &recs);
    gpu.run(LIMIT, |l| {
        // SAFETY: as above.
        unsafe { bed.arena.record_pass(&bed.pass, l, (chunk, chunk, true), STATE_REST, bed.sources, true) };
        bed.copy_out(l, chunk, 0);
        // SAFETY: as above.
        unsafe { bed.arena.end(l, &[chunk], chunk, true) };
        Ok(())
    })?;
    let (got, budget) = bed.read(chunk, 0, &places)?;
    let jobs: Vec<(Rec, u32)> = recs.iter().map(|x| (*x, 1)).collect();
    let (want, used, refused) = expected(&jobs, 0, wide);
    let (ok, detail) = same(&got, &want, &jobs.iter().map(|j| j.0.kind).collect::<Vec<_>>());
    r.check("budget: records past the budget run empty", ok && got[2][..3] == [0, 0, 0] && got[3][0] == 3, detail);
    r.check("budget: saturated, one refused", refused == 1 && budget[0] == used && budget[3] == 1 && used <= BUDGET, format!("used {} of {BUDGET}, refused {}", budget[0], budget[3]));
    bed.arena.give(&[chunk]);

    // ---- again: one list, two passes, sent twice.
    let a = [65_535, 8, 1, 0, 0];
    let recs = [rec(DISPATCH, 0, 0, a), rec(DISPATCH, 0, 16, a)];
    upload(&recs)?;
    let (c1, c2) = (bed.arena.take().ok_or("no chunk")?, bed.arena.take().ok_or("no chunk")?);
    // SAFETY: as above.
    let (mut t1, mut t2) = unsafe { (bed.arena.table(c1), bed.arena.table(c2)) };
    let p1 = bed.fill(&mut t1, &recs[..1]);
    let p2 = bed.fill(&mut t2, &recs[1..]);
    // SAFETY: plain creation.
    let alloc: ID3D12CommandAllocator = unsafe { gpu.dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.map_err(err)?;
    // SAFETY: plain creation.
    let list: ID3D12GraphicsCommandList = unsafe { gpu.dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }.map_err(err)?;
    // SAFETY: an open list; our chunks.
    unsafe {
        bed.arena.record_pass(&bed.pass, &list, (c1, c1, true), STATE_REST, bed.sources, true);
        bed.arena.record_pass(&bed.pass, &list, (c2, c1, false), STATE_INDIRECT, bed.sources, true);
    }
    bed.copy_out(&list, c1, 0);
    bed.copy_out(&list, c2, CHUNK);
    // SAFETY: as above.
    unsafe {
        bed.arena.end(&list, &[c1, c2], c1, true);
        list.Close().map_err(err)?;
    }
    let cost = a[0] * a[1] * 64;
    let mut runs = Vec::new();
    for _ in 0..2 {
        // SAFETY: a closed list of ours.
        unsafe { gpu.queue.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&list).map_err(err)?)]) };
        gpu.wait(LIMIT)?;
        let (g1, b1) = bed.read(c1, 0, &p1)?;
        let (g2, _) = bed.read(c2, CHUNK, &p2)?;
        runs.push((g1[0], g2[0], b1[0]));
    }
    r.check("again: the second pass goes on with the first's budget", runs[0].2 == 2 * cost && runs[0].1[..3] == a[..3], format!("used {} (want {})", runs[0].2, 2 * cost));
    r.check("again: the list sent again starts from a whole budget", runs[1] == runs[0], format!("second run used {}", runs[1].2));
    bed.arena.give(&[c1, c2]);

    // ---- executes
    let (root, pso) = counter(gpu)?;
    let hits = gpu.card_buffer(256)?;
    // SAFETY: a buffer.
    let hits_va = unsafe { hits.GetGPUVirtualAddress() };
    let recs = [rec(DISPATCH, 0, 0, [7, 3, 1, 0, 0]), rec(DISPATCH, 0, 16, ones), rec(DISPATCH, 0, 32, [2, 1, 1, 0, 0]), rec(DISPATCH, 0, 48, [5, 1, 1, 0, 0]), rec(DISPATCH, 0, 64, [1, 1, 4, 0, 0])];
    upload(&recs)?;
    let chunk = bed.arena.take().ok_or("no chunk")?;
    // SAFETY: as above.
    let mut table = unsafe { bed.arena.table(chunk) };
    let shared = table.place(0, 0, DISPATCH).ok_or("place")?;
    let again = table.place(0, 0, DISPATCH).ok_or("place")?;
    let unfilled = table.place(0, 16, DISPATCH).ok_or("place")?;
    let run3 = table.place_run(0, 32, 16, DISPATCH, 3).ok_or("place run")?;
    let sig = bed.arena.signature(DISPATCH).ok_or("no dispatch signature")?;
    let rb = gpu.readback(256)?;
    gpu.run(LIMIT, |l| {
        // SAFETY: an open list; our chunk, programs and buffers.
        unsafe {
            bed.arena.record_pass(&bed.pass, l, (chunk, chunk, true), STATE_REST, bed.sources, true);
            l.SetComputeRootSignature(&root);
            l.SetPipelineState(&pso);
            l.SetComputeRootUnorderedAccessView(0, hits_va);
            for place in [shared, again, unfilled] {
                l.ExecuteIndirect(&sig, 1, bed.arena.scratch(), u64::from(place), None, 0);
            }
            l.ExecuteIndirect(&sig, 3, bed.arena.scratch(), u64::from(run3), None, 0);
            bed.arena.end(l, &[chunk], chunk, true);
            l.ResourceBarrier(&[transition(&hits, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            l.CopyBufferRegion(&rb, 0, &hits, 0, 4);
            l.ResourceBarrier(&[transition(&hits, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
        }
        Ok(())
    })?;
    let n = gpu.read(&rb, 0, 1)?[0];
    let want = 2 * 21 + 2 + 5 + 4;
    r.check("executes: dispatches read their bounded records (shared, unfilled, a run of three)", n == want, format!("{n} groups ran (want {want})"));
    let (.., notes) = bed.arena.read(&[chunk], chunk);
    r.check("executes: charged as run", notes.used == (2 * 21 + 2 + 5 + 4) * 64 && notes.refused == 0, format!("{notes:?}"));
    bed.arena.give(&[chunk]);
    r.check("arena: every chunk given back", bed.arena.free() == bed.arena.chunks() as usize, format!("{} of {} free", bed.arena.free(), bed.arena.chunks()));
    for kind in [DRAW, INDEXED, MESH] {
        r.check(&format!("signature of kind {kind} made"), bed.arena.signature(kind).is_some(), "");
    }
    drop(alloc);
    Ok(())
}
