//! Indirect execution's argument clamps (Wave C, session C4; from the old
//! core's `indirect.rs` and `indirect/batch.rs`, read only). Kept card work
//! of the design (`docs/PHASE2-PLAN.md` section 2: "indirect argument
//! clamps (safety, ~1 ms)").
//!
//! The title's own compute passes write most indirect arguments; a pass left
//! out or wrong leaves whatever the memory held, and a draw of four billion
//! vertices or a dispatch past the host's limits runs until the host resets
//! the driver. So every record an indirect execution reads is copied and
//! bounded on the card, by a compute pass of ours, into a scratch place of
//! ours, just before the executions that read it; the title's argument
//! memory (the mirror) is never written.
//!
//! **Batches** (the old core's `batch`): the records of every execution
//! between two points where arguments may change are bounded by one pass,
//! recorded at the first of them. The pass reads what to bound from a table
//! of jobs in upload memory, which translation goes on filling while it
//! translates the executions after the pass ([`Table`]); the list runs only
//! once its translation is done, so the pass sees the whole table. Where a
//! batch ends is [`Batching`]'s (the old core's rules: dispatches, storing
//! draws, copies, the title's waits).
//!
//! **Budget** (the old core's): each host list may run at most 2^27 vertex
//! instances or threads through records (groups as 64 threads, mesh groups
//! as 128); records past it run empty, saturating. The budget's words are in
//! the scratch place of the list's first batch, and that batch's pass zeroes
//! them, so a list sent again (the resubmitted list) starts each run with a
//! whole budget.
//!
//! **Nothing per draw is made**: the pass pipeline, the four command
//! signatures and the arena ([`Arena`]: the scratch buffer, the tables, the
//! timestamps) are made once; a batch takes one chunk of the arena (a free
//! list), held by the translation until its last run has landed.
//!
//! shortcut: (as the old core's) the bounds (below 2^23 vertices an
//! instance, 2^26 vertex instances, 65,535 groups a dimension, in x
//! 65,535 on this card ([`widest`]), 2^20 groups a dispatch, mesh dispatches
//! one-dimensional, the list budget) cut legitimate work beyond them.

use std::collections::HashMap;

/// Jobs a pass bounds: one group of 64 threads (the pass zeroes the budget
/// from its first thread, which only one group may do).
pub const JOBS: u32 = 64;
// The pass is one group of `numthreads(64)`, dispatched (1, 1, 1), reading at most 64 jobs
// ([`SOURCE`]): more jobs would never be bounded, and its budget zeroing needs one group.
const _: () = assert!(JOBS == 64);
/// Bytes of a bounded record's place in the scratch buffer.
pub const SLOT: u32 = 32;
/// Bytes of a pass's table: the count, 12 bytes of nothing, 16 a job.
pub const TABLE_BYTES: u64 = 16 + 16 * JOBS as u64;
/// Windows of 4 GiB of the mirror a pass reads (byte offsets in a shader are
/// 32 bits): records in the first 16 GiB of the mirror can be bounded.
pub const WINDOWS: usize = 4;
/// The most executions one job is charged for: the most a record costs
/// (2^26) as often still fits 32 bits.
pub const TIMES: u32 = 31;
/// The list budget: vertex instances or threads.
pub const BUDGET: u32 = 1 << 27;

/// Argument kinds (D3D12's numbering, as the title's signatures name them).
pub const DRAW: u32 = 0;
pub const INDEXED: u32 = 1;
pub const DISPATCH: u32 = 2;
pub const MESH: u32 = 10;
/// The console's single-pass dispatch (stride 12, its flags in the
/// signature): run as a plain dispatch (the old core's `execute_indirect`).
pub const DISPATCH_SINGLE: u32 = 105;

/// The words of a record of `kind`.
pub fn words(kind: u32) -> Option<u32> {
    match kind {
        DRAW => Some(4),
        INDEXED => Some(5),
        DISPATCH | MESH => Some(3),
        _ => None,
    }
}

/// A job's first word: window (bits 0-1), kind (4-7), words (8-11) and the
/// executions charged (16-31).
pub fn job(window: u32, kind: u32, times: u32) -> u32 {
    window | (kind << 4) | (words(kind).unwrap_or(0) << 8) | (times << 16)
}

// ---------------------------------------------------------------- the table

/// The jobs of one pass as translation fills them, and which record is
/// where (the old core's `batch::Table`).
pub struct Table {
    /// The table in upload memory ([`TABLE_BYTES`]), as dwords.
    at: *mut u32,
    /// The byte offset of the first bounded record in the scratch buffer.
    base: u32,
    /// How many executions each job is charged for so far.
    times: Vec<u32>,
    /// The job of a record (window, offset, kind).
    known: HashMap<(u32, u32, u32), u32>,
}

impl Table {
    /// A table at `at`, with no job yet.
    ///
    /// # Safety
    /// `at` is [`TABLE_BYTES`] bytes of writable memory, 4-byte aligned,
    /// that live and are not read by the card before the list that reads
    /// them is closed.
    pub unsafe fn new(at: *mut u32, base: u32) -> Table {
        // SAFETY: the caller's.
        unsafe { at.write_volatile(0) };
        Table { at, base, times: Vec::new(), known: HashMap::new() }
    }

    /// Jobs so far.
    pub fn len(&self) -> u32 {
        self.times.len() as u32
    }

    pub fn is_empty(&self) -> bool {
        self.times.is_empty()
    }

    fn place_of(&self, i: u32) -> u32 {
        self.base + i * SLOT
    }

    /// Writes job `i` (whose `times` is set) and the count.
    fn write(&mut self, i: u32, window: u32, offset: u32, kind: u32) {
        // SAFETY: inside the table ([`Table::new`]): `i` < [`JOBS`].
        unsafe {
            let to = self.at.add(4 + 4 * i as usize);
            to.write_volatile(job(window, kind, self.times[i as usize]));
            to.add(1).write_volatile(offset);
            to.add(2).write_volatile(self.place_of(i));
            to.add(3).write_volatile(0);
            self.at.write_volatile(self.len());
        }
    }

    /// The place in the scratch buffer of the record of `kind` at `offset` of
    /// mirror window `window`, once the pass has run: the job of that record
    /// if there is one (charged once more), else a new one. None if the table
    /// is full, or the record does not fit the window or is not on 4 bytes.
    pub fn place(&mut self, window: u32, offset: u32, kind: u32) -> Option<u32> {
        if window as usize >= WINDOWS || !offset.is_multiple_of(4) {
            return None;
        }
        offset.checked_add(words(kind)? * 4)?;
        let key = (window, offset, kind);
        if let Some(&i) = self.known.get(&key)
            && self.times[i as usize] < TIMES
        {
            self.times[i as usize] += 1;
            // SAFETY: the job's own first word ([`Table::new`]).
            unsafe { self.at.add(4 + 4 * i as usize).write_volatile(job(window, kind, self.times[i as usize])) };
            return Some(self.place_of(i));
        }
        let i = self.len();
        if i == JOBS {
            return None;
        }
        self.times.push(1);
        self.known.insert(key, i);
        self.write(i, window, offset, kind);
        Some(self.place_of(i))
    }

    /// The place of the first of `n` records of `kind`, `stride` bytes apart
    /// from `offset` of window `window`, given `n` new jobs side by side (an
    /// execution of more than one record reads them `SLOT` apart). None if
    /// the table has not `n` jobs left, or a record does not fit.
    pub fn place_run(&mut self, window: u32, offset: u32, stride: u32, kind: u32, n: u32) -> Option<u32> {
        let w = words(kind)?;
        if n == 0 || window as usize >= WINDOWS || !offset.is_multiple_of(4) || !stride.is_multiple_of(4) || stride < w * 4 {
            return None;
        }
        let last = offset.checked_add(stride.checked_mul(n - 1)?)?;
        last.checked_add(w * 4)?;
        if self.len() + n > JOBS {
            return None;
        }
        let first = self.len();
        for k in 0..n {
            let i = self.len();
            self.times.push(1);
            // (Not known: a later single record may not share a run's job,
            // whose place the run's execution reads side by side.)
            self.write(i, window, offset + k * stride, kind);
        }
        Some(self.place_of(first))
    }
}

// ---------------------------------------------------------------- batches

/// Where a batch ends (the old core's `State::batch` rules, `draw.rs`): an
/// execution may read its record from the open batch only if nothing that
/// may have written arguments came between the batch's pass and it.
///
/// - A draw (direct or indirect) whose shaders store to buffers, and a copy,
///   end the batch at once.
/// - A dispatch (direct or indirect) marks it written: it ends at the
///   title's next wait (a barrier, a sync) or at the next indirect draw;
///   indirect dispatches side by side (the title's tile classes) share it,
///   as on the console they would race their arguments' writers without a
///   wait.
/// - A new host list (a piece) or a reset starts with none.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Batching {
    open: bool,
    wrote: bool,
}

impl Batching {
    /// A draw or dispatch was recorded; `stores`: its shaders may store to
    /// buffers.
    pub fn work(&mut self, compute: bool, stores: bool) {
        if compute {
            self.wrote |= self.open;
        } else if stores {
            self.close();
        }
    }

    /// The title waits for earlier work (a barrier, a sync).
    pub fn synced(&mut self) {
        if self.wrote {
            self.close();
        }
    }

    /// A buffer was copied to.
    pub fn copied(&mut self) {
        self.close();
    }

    /// An indirect execution of `kind` comes: whether it may read its
    /// record from the open batch (else a pass is opened for it).
    pub fn execution(&mut self, kind: u32) -> bool {
        // A draw after dispatches waits for them.
        if kind != DISPATCH {
            self.synced();
        }
        self.open
    }

    /// A pass was recorded.
    pub fn opened(&mut self) {
        self.open = true;
        self.wrote = false;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.wrote = false;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }
}

// ---------------------------------------------------------------- the model

/// The most groups in x an indirect dispatch runs as asked: 2^20 on an AMD
/// card (its dispatch packets are the console's), 65,535 elsewhere (the old
/// core's `widest`, with its reasons).
pub fn widest(amd: bool) -> u32 {
    if amd { 1 << 20 } else { 65_535 }
}

/// What the pass makes of one record (the CPU's account of [`SOURCE`], for
/// tests and the proof): the record bounded, its cost (before the times it
/// is charged), and for a mesh record the groups it asked for.
pub fn model(kind: u32, mut r: [u32; 5], widest: u32) -> ([u32; 5], u32, u32) {
    const GROUPS: u32 = 1 << 20;
    match kind {
        DRAW | INDEXED => {
            if r[0] >= 1 << 23 {
                r[0] = 0;
                r[1] = 0;
            }
            r[1] = r[1].min((1 << 26) / r[0].max(1));
            (r, r[0] * r[1], 0)
        }
        DISPATCH => {
            let mut g = [r[0].min(if r[0] <= widest { widest } else { 65_535 }), r[1].min(65_535), r[2].min(65_535)];
            if (g[1] != 0 && g[0] > GROUPS / g[1]) || (g[2] != 0 && g[0].wrapping_mul(g[1]) > GROUPS / g[2]) {
                g = [0; 3];
            }
            r[..3].copy_from_slice(&g);
            (r, g[0] * g[1] * g[2] * 64, 0)
        }
        _ => {
            if r[0] > 65_535 {
                r[..3].fill(0);
            }
            let asked = r[0];
            r[1] = r[1].min(1);
            r[2] = r[2].min(1);
            (r, r[0] * r[1] * r[2] * 128, asked)
        }
    }
}

/// The budget charged by a pass's `costs` (each times its executions) from
/// `before`, in job order: whether each fits (a record that does not fit
/// whole runs empty and takes nothing), the budget after, and how many did
/// not fit.
pub fn charge(costs: &[u32], before: u32) -> (Vec<bool>, u32, u32) {
    let mut at = before;
    let mut refused = 0;
    let fits = costs
        .iter()
        .map(|&c| {
            if c == 0 {
                return true;
            }
            let fit = at < BUDGET && BUDGET - at >= c;
            if fit {
                at += c;
            } else {
                refused += 1;
            }
            fit
        })
        .collect();
    (fits, at, refused)
}

// ---------------------------------------------------------------- the pass

/// The pass (the old core's `batch::SOURCE` with one source, the mirror, in
/// four windows, and the budget zeroed by a list's first pass). `WIDEST` is
/// defined before it ([`widest`]).
pub const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=1, b0), SRV(t0), SRV(t1), SRV(t2), SRV(t3), SRV(t4), UAV(u0), UAV(u1)"
// Bit 0: the list's first pass, which zeroes the budget's words first.
cbuffer Constants : register(b0) { uint flags; };
ByteAddressBuffer src0 : register(t0);
ByteAddressBuffer src1 : register(t1);
ByteAddressBuffer src2 : register(t2);
ByteAddressBuffer src3 : register(t3);
// The count, 12 bytes of nothing, then per job: window (bits 0-1), kind
// (4-7), words (8-11) and the executions that read it (16-31); the record's
// offset in its window; its place in the scratch buffer; nothing.
ByteAddressBuffer jobs : register(t4);
RWByteAddressBuffer dst_args : register(u0);
// The list's work so far (vertex instances, threads), then notes: the
// largest group count a mesh record asked for, the groups asked in all, the
// records that ran empty for want of budget, the largest cost there was.
RWByteAddressBuffer budget : register(u1);
static const uint BUDGET = 1u << 27;
static const uint GROUPS = 1u << 20;
groupshared uint costs[64];
groupshared uint fits[64];
groupshared uint largest_asked;
groupshared uint all_asked;
uint load(uint source, uint at) {
    if (source == 0) return src0.Load(at);
    if (source == 1) return src1.Load(at);
    if (source == 2) return src2.Load(at);
    return src3.Load(at);
}
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    uint count = min(jobs.Load(0), 64u);
    bool active = id.x < count;
    uint4 job = uint4(0, 0, 0, 0);
    uint record[5] = {0, 0, 0, 0, 0};
    uint cost = 0;
    uint asked = 0;
    uint kind = 0;
    uint words = 0;
    if (gi == 0) {
        largest_asked = 0;
        all_asked = 0;
        if ((flags & 1u) != 0) {
            // The list's first pass: a whole budget for this run of it
            // (before this thread's charge below; one group only).
            budget.Store4(0, uint4(0, 0, 0, 0));
            budget.Store(16, 0);
        }
    }
    if (active) {
        job = jobs.Load4(16 + id.x * 16);
        kind = (job.x >> 4) & 15;
        words = min((job.x >> 8) & 15, 5);
        for (uint w = 0; w < words; w++) {
            record[w] = load(job.x & 3, job.y + w * 4);
        }
        if (kind <= 1) {
            // A record of 2^23 vertices or indices an instance, or more, is
            // no draw of the title's (a slot it has not filled).
            if (record[0] >= 1u << 23) {
                record[0] = 0;
                record[1] = 0;
            }
            record[1] = min(record[1], (1u << 26) / max(record[0], 1u));
            cost = record[0] * record[1];
        } else if (kind == 2) {
            uint3 g = uint3(record[0], record[1], record[2]);
            g = min(g, uint3(g.x <= WIDEST ? WIDEST : 65535u, 65535u, 65535u));
            if ((g.y != 0 && g.x > GROUPS / g.y) || (g.z != 0 && g.x * g.y > GROUPS / g.z)) {
                g = uint3(0, 0, 0);
            }
            cost = g.x * g.y * g.z * 64u;
            record[0] = g.x;
            record[1] = g.y;
            record[2] = g.z;
        } else {
            // Mesh dispatches: the console's are one-dimensional; a record
            // over the most a dispatch runs is a slot not filled (all ones).
            if (record[0] > 65535u) {
                record[0] = 0;
                record[1] = 0;
                record[2] = 0;
            }
            asked = record[0];
            record[1] = min(record[1], 1u);
            record[2] = min(record[2], 1u);
            cost = record[0] * record[1] * record[2] * 128u;
        }
        cost *= job.x >> 16;
    }
    costs[gi] = cost;
    GroupMemoryBarrierWithGroupSync();
    if (active && kind > 2) {
        uint was;
        InterlockedMax(largest_asked, asked, was);
        InterlockedAdd(all_asked, min(asked, 1u << 24), was);
    }
    uint first = id.x - gi;
    uint n = count > first ? min(64u, count - first) : 0u;
    if (gi == 0 && n > 0) {
        uint before;
        budget.InterlockedOr(0, 0, before);
        [allow_uav_condition]
        while (before < BUDGET) {
            uint next = before;
            for (uint j = 0; j < n; j++) {
                uint c = costs[j];
                if (c > 0 && next < BUDGET) {
                    next = (BUDGET - next < c) ? next : (next + c);
                }
            }
            if (next == before) break;
            uint prev;
            budget.InterlockedCompareExchange(0, before, next, prev);
            if (prev == before) break;
            before = prev;
        }
        uint at = before;
        uint refused = 0;
        uint biggest = 0;
        for (uint k = 0; k < n; k++) {
            uint c = costs[k];
            uint fit = 1;
            if (c > 0) {
                fit = (at < BUDGET && BUDGET - at >= c) ? 1u : 0u;
                at = (at >= BUDGET || BUDGET - at < c) ? at : (at + c);
                refused += 1 - fit;
                biggest = max(biggest, c);
            }
            fits[k] = fit;
        }
        uint told;
        if (refused > 0) {
            budget.InterlockedAdd(12, refused, told);
        }
        if (biggest >= (1u << 22)) {
            budget.InterlockedMax(16, biggest, told);
        }
    }
    GroupMemoryBarrierWithGroupSync();
    if (gi == 0 && n > 0 && all_asked > 0) {
        uint was;
        budget.InterlockedMax(4, largest_asked, was);
        budget.InterlockedAdd(8, all_asked, was);
    }
    if (!active) {
        return;
    }
    if (fits[gi] == 0) {
        record[0] = 0;
        record[1] = 0;
        if (kind > 1) {
            record[2] = 0;
        }
    }
    for (uint s = 0; s < words; s++) {
        dst_args.Store(job.z + s * 4, record[s]);
    }
}
"#;

#[cfg(windows)]
pub use card::{Arena, CHUNK, Notes, Pass, STATE_INDIRECT, STATE_REST};
#[cfg(windows)]
pub(crate) use card::{Core, core, land, register, stamp_list};

#[cfg(windows)]
mod card {
    use std::sync::{Mutex, OnceLock};

    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::s;

    use super::{JOBS, SLOT, SOURCE, TABLE_BYTES, Table, WINDOWS, widest};

    type R<T> = Result<T, String>;

    /// Bytes of a chunk of the scratch buffer: [`JOBS`] places, then the
    /// budget's five words (used in a list's first chunk), padded.
    pub const CHUNK: u64 = (JOBS * SLOT) as u64 + 256;
    /// The budget's words in a chunk.
    const BUDGET_AT: u64 = (JOBS * SLOT) as u64;
    /// Readback bytes a chunk: three timestamps, then the budget's five words.
    const READ: u64 = 64;
    /// Timestamps a chunk: before the pass's opening barrier, after it, after
    /// its closing barrier.
    const STAMPS: u32 = 3;

    /// The scratch buffer's state between a list's passes, as a list leaves
    /// it: at rest (common) or readable as arguments.
    pub const STATE_REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_COMMON;
    pub const STATE_INDIRECT: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT;

    /// The pass's pipeline (made once).
    pub struct Pass {
        root: ID3D12RootSignature,
        pso: ID3D12PipelineState,
    }

    // SAFETY: D3D12 objects are free-threaded.
    unsafe impl Send for Pass {}
    // SAFETY: as above.
    unsafe impl Sync for Pass {}

    impl Pass {
        /// Compiles [`SOURCE`] for a card that runs `widest` groups in x.
        pub fn new(device: &ID3D12Device, widest: u32) -> R<Pass> {
            let source = format!("#define WIDEST {widest}u\n{SOURCE}");
            let mut code: Option<ID3DBlob> = None;
            let mut errors: Option<ID3DBlob> = None;
            // SAFETY: the source and names live through the call; out pointers are ours.
            let made = unsafe {
                D3DCompile(source.as_ptr().cast(), source.len(), s!("clamp"), None, None, s!("main"), s!("cs_5_1"), 0, 0, &mut code, Some(&mut errors))
            };
            if let Err(e) = made {
                let text = errors.map(|b| {
                    // SAFETY: a blob of text.
                    unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())).into_owned() }
                });
                return Err(format!("clamp shader: {e} {}", text.unwrap_or_default()));
            }
            let code = code.ok_or("clamp shader: no code")?;
            // SAFETY: the blob holds the code while `code` lives.
            let bytes = unsafe { std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()) };
            // SAFETY: the code embeds its root signature.
            let root: ID3D12RootSignature = unsafe { device.CreateRootSignature(0, bytes) }.map_err(|e| format!("clamp root signature: {e}"))?;
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                // SAFETY: borrowed for the call.
                pRootSignature: unsafe { std::mem::transmute_copy(&root) },
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
                ..Default::default()
            };
            // SAFETY: a valid description.
            let pso: ID3D12PipelineState = unsafe { device.CreateComputePipelineState(&desc) }.map_err(|e| format!("clamp pipeline: {e}"))?;
            Ok(Pass { root, pso })
        }
    }

    /// What a list's clamps noted (the budget's words after its run).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Notes {
        pub used: u32,
        pub largest_asked: u32,
        pub all_asked: u32,
        pub refused: u32,
        pub biggest: u32,
    }

    /// Where passes bound records: a scratch buffer in the card's memory, the
    /// tables in upload memory, and the timestamps, in chunks (one a pass).
    pub struct Arena {
        scratch: ID3D12Resource,
        scratch_va: u64,
        tables: ID3D12Resource,
        tables_ptr: usize,
        tables_va: u64,
        stamps: ID3D12QueryHeap,
        read: ID3D12Resource,
        read_ptr: usize,
        frequency: u64,
        chunks: u32,
        free: Mutex<Vec<u32>>,
        signatures: [OnceLock<Option<ID3D12CommandSignature>>; 4],
        device: ID3D12Device,
    }

    // SAFETY: D3D12 objects are free-threaded; the mapped pointers are
    // written only by the chunk's holder.
    unsafe impl Send for Arena {}
    // SAFETY: as above.
    unsafe impl Sync for Arena {}

    fn buffer(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, bytes: u64, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES) -> R<ID3D12Resource> {
        let mut made: Option<ID3D12Resource> = None;
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: flags,
            ..Default::default()
        };
        // SAFETY: valid descriptions; an out pointer of ours.
        unsafe {
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                state,
                None,
                &mut made,
            )
        }
        .map_err(|e| format!("indirect arena: {e}"))?;
        made.ok_or_else(|| "indirect arena: no buffer".to_owned())
    }

    fn map(r: &ID3D12Resource) -> R<usize> {
        let mut at = std::ptr::null_mut();
        // SAFETY: a mappable buffer; subresource 0.
        unsafe { r.Map(0, None, Some(&mut at)) }.map_err(|e| format!("indirect arena map: {e}"))?;
        Ok(at as usize)
    }

    fn uav_barrier() -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }),
            },
        }
    }

    fn transition(r: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    // SAFETY: a borrowed interface pointer, not released (ManuallyDrop).
                    pResource: unsafe { std::mem::transmute_copy(r) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        }
    }

    impl Arena {
        /// An arena of `chunks` chunks; `frequency`: the queue's timestamp
        /// ticks a second.
        pub fn new(device: &ID3D12Device, chunks: u32, frequency: u64) -> R<Arena> {
            let n = u64::from(chunks);
            let scratch = buffer(device, D3D12_HEAP_TYPE_DEFAULT, n * CHUNK, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, STATE_REST)?;
            let tables = buffer(device, D3D12_HEAP_TYPE_UPLOAD, n * TABLE_BYTES, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ)?;
            let read = buffer(device, D3D12_HEAP_TYPE_READBACK, n * READ, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)?;
            let mut stamps: Option<ID3D12QueryHeap> = None;
            // SAFETY: a valid description; an out pointer of ours.
            unsafe {
                device.CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: chunks * STAMPS, NodeMask: 0 },
                    &mut stamps,
                )
            }
            .map_err(|e| format!("indirect arena stamps: {e}"))?;
            let (tables_ptr, read_ptr) = (map(&tables)?, map(&read)?);
            // SAFETY: buffers.
            let (scratch_va, tables_va) = unsafe { (scratch.GetGPUVirtualAddress(), tables.GetGPUVirtualAddress()) };
            Ok(Arena {
                scratch,
                scratch_va,
                tables,
                tables_ptr,
                tables_va,
                stamps: stamps.ok_or("indirect arena: no query heap")?,
                read,
                read_ptr,
                frequency: frequency.max(1),
                chunks,
                free: Mutex::new((0..chunks).rev().collect()),
                signatures: Default::default(),
                device: device.clone(),
            })
        }

        pub fn chunks(&self) -> u32 {
            self.chunks
        }

        /// Chunks free now.
        pub fn free(&self) -> usize {
            self.free.lock().unwrap_or_else(|e| e.into_inner()).len()
        }

        /// A free chunk (None: all are held).
        pub fn take(&self) -> Option<u32> {
            self.free.lock().unwrap_or_else(|e| e.into_inner()).pop()
        }

        /// Gives chunks back (their lists have landed, or never run).
        pub fn give(&self, chunks: &[u32]) {
            self.free.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(chunks);
        }

        /// The scratch buffer (executions read their records there).
        pub fn scratch(&self) -> &ID3D12Resource {
            &self.scratch
        }

        /// The table of `chunk`, empty.
        ///
        /// # Safety
        /// The caller holds `chunk` (from [`Arena::take`]), and the lists that
        /// read its table before have landed.
        pub unsafe fn table(&self, chunk: u32) -> Table {
            let at = self.tables_ptr + (u64::from(chunk) * TABLE_BYTES) as usize;
            // SAFETY: the chunk's own table, mapped; the caller's.
            unsafe { Table::new(at as *mut u32, (u64::from(chunk) * CHUNK) as u32) }
        }

        /// The command signature of one argument of `kind` (records [`SLOT`]
        /// bytes apart), made once.
        pub fn signature(&self, kind: u32) -> Option<ID3D12CommandSignature> {
            let i = match kind {
                super::DRAW => 0,
                super::INDEXED => 1,
                super::DISPATCH => 2,
                super::MESH => 3,
                _ => return None,
            };
            self.signatures[i]
                .get_or_init(|| {
                    let argument = D3D12_INDIRECT_ARGUMENT_DESC { Type: D3D12_INDIRECT_ARGUMENT_TYPE(kind as i32), ..Default::default() };
                    let desc = D3D12_COMMAND_SIGNATURE_DESC { ByteStride: SLOT, NumArgumentDescs: 1, pArgumentDescs: &argument, NodeMask: 0 };
                    let mut made: Option<ID3D12CommandSignature> = None;
                    // SAFETY: a description of one argument; no root arguments.
                    match unsafe { self.device.CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut made) } {
                        Ok(()) => made,
                        Err(e) => {
                            tracing::warn!(%e, kind, "indirect: the host refused a command signature: those executions are left out");
                            None
                        }
                    }
                })
                .clone()
        }

        /// Records the pass of `chunk` in `l`: after every earlier shader
        /// write, it bounds the records its table names (read from the mirror
        /// windows at `sources`) into its places, charging the budget in
        /// `budget_chunk` (zeroed first when `first`), and leaves the scratch
        /// buffer readable as arguments. `before`: the scratch buffer's state
        /// in `l` now ([`STATE_REST`] or [`STATE_INDIRECT`]). Replaces the
        /// list's compute root signature and pipeline. `stamped`: its three
        /// timestamps are written (a timestamp costs the card ~1.7 us, about
        /// as much as the pass: [`stamp_list`]).
        ///
        /// # Safety
        /// `l` is open; the caller holds both chunks.
        pub unsafe fn record_pass(
            &self,
            pass: &Pass,
            l: &ID3D12GraphicsCommandList,
            (chunk, budget_chunk, first): (u32, u32, bool),
            before: D3D12_RESOURCE_STATES,
            sources: [u64; WINDOWS],
            stamped: bool,
        ) {
            let stamp = chunk * STAMPS;
            let table = self.tables_va + u64::from(chunk) * TABLE_BYTES;
            let budget = self.scratch_va + u64::from(budget_chunk) * CHUNK + BUDGET_AT;
            let flags = [u32::from(first)];
            // SAFETY: an open list (the caller's); our pipeline, heap and
            // buffers; the sources are mirror addresses, read in the common
            // state (promoted), as the title's root views read them.
            unsafe {
                if stamped {
                    l.EndQuery(&self.stamps, D3D12_QUERY_TYPE_TIMESTAMP, stamp);
                }
                // Earlier shader writes (the title's argument passes) first;
                // the move out of "arguments" orders this pass's writes after
                // every earlier execution's reads of the scratch buffer.
                l.ResourceBarrier(&[uav_barrier(), transition(&self.scratch, before, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                if stamped {
                    l.EndQuery(&self.stamps, D3D12_QUERY_TYPE_TIMESTAMP, stamp + 1);
                }
                l.SetComputeRootSignature(&pass.root);
                l.SetPipelineState(&pass.pso);
                l.SetComputeRoot32BitConstants(0, 1, flags.as_ptr().cast(), 0);
                for (i, s) in sources.into_iter().enumerate() {
                    l.SetComputeRootShaderResourceView(1 + i as u32, s);
                }
                l.SetComputeRootShaderResourceView(1 + WINDOWS as u32, table);
                l.SetComputeRootUnorderedAccessView(2 + WINDOWS as u32, self.scratch_va);
                l.SetComputeRootUnorderedAccessView(3 + WINDOWS as u32, budget);
                l.Dispatch(1, 1, 1);
                l.ResourceBarrier(&[uav_barrier(), transition(&self.scratch, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, STATE_INDIRECT)]);
                if stamped {
                    l.EndQuery(&self.stamps, D3D12_QUERY_TYPE_TIMESTAMP, stamp + 2);
                }
            }
        }

        /// Records, at the end of a list whose passes used `chunks` (the
        /// budget in `budget_chunk`; the scratch buffer readable as
        /// arguments), the copy of the budget's words and the resolve of the
        /// passes' timestamps for [`Arena::read`] (when `stamped`: the passes
        /// were recorded so), and puts the scratch buffer back at rest.
        ///
        /// # Safety
        /// `l` is open; the caller holds the chunks.
        pub unsafe fn end(&self, l: &ID3D12GraphicsCommandList, chunks: &[u32], budget_chunk: u32, stamped: bool) {
            // SAFETY: an open list (the caller's); our buffers and heap.
            unsafe {
                l.ResourceBarrier(&[transition(&self.scratch, STATE_INDIRECT, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                l.CopyBufferRegion(&self.read, u64::from(budget_chunk) * READ + 24, &self.scratch, u64::from(budget_chunk) * CHUNK + BUDGET_AT, 20);
                l.ResourceBarrier(&[transition(&self.scratch, D3D12_RESOURCE_STATE_COPY_SOURCE, STATE_REST)]);
                for &c in chunks.iter().filter(|_| stamped) {
                    l.ResolveQueryData(&self.stamps, D3D12_QUERY_TYPE_TIMESTAMP, c * STAMPS, STAMPS, &self.read, u64::from(c) * READ);
                }
            }
        }

        /// After the list has run (its landing): the card time of its passes
        /// and of their opening barriers (ns), and its budget's notes.
        pub fn read(&self, chunks: &[u32], budget_chunk: u32) -> (u64, u64, Notes) {
            let (mut pass, mut drain) = (0u64, 0u64);
            for &c in chunks {
                let at = self.read_ptr + (u64::from(c) * READ) as usize;
                // SAFETY: mapped readback memory of the chunk, written by the
                // card before the list's fence.
                let s = unsafe { [(at as *const u64).read_volatile(), ((at + 8) as *const u64).read_volatile(), ((at + 16) as *const u64).read_volatile()] };
                drain += s[1].saturating_sub(s[0]);
                pass += s[2].saturating_sub(s[1]);
            }
            let at = self.read_ptr + (u64::from(budget_chunk) * READ) as usize + 24;
            // SAFETY: as above.
            let w = |k: usize| unsafe { ((at + 4 * k) as *const u32).read_volatile() };
            let notes = Notes { used: w(0), largest_asked: w(1), all_asked: w(2), refused: w(3), biggest: w(4) };
            let ns = |t: u64| t.saturating_mul(1_000_000_000) / self.frequency;
            (ns(pass), ns(drain), notes)
        }
    }

    // ------------------------------------------------------------ the core's

    /// The core's pass and arena (made at first use on the host device).
    pub(crate) struct Core {
        pub pass: Pass,
        pub arena: Arena,
        /// The card addresses the pass reads the mirror's windows at.
        pub sources: [u64; WINDOWS],
        /// The mirror's start (job offsets are taken from it).
        pub mirror: u64,
        pub capacity: u64,
    }

    /// Chunks in the core's arena: `VICTORY_INDIRECT_CHUNKS`, default 8192
    /// (the scratch buffer 8192 x 2,304 bytes = 18 MiB of card memory, the
    /// tables 8.1 MiB of upload memory).
    fn chunks() -> u32 {
        std::env::var("VICTORY_INDIRECT_CHUNKS").ok().and_then(|v| v.parse().ok()).filter(|&n: &u32| n > 0).unwrap_or(8192)
    }

    /// Every how many lists with passes one has its passes stamped:
    /// `VICTORY_CLAMP_STAMPS`, default 16 (1: every list, as before). A
    /// timestamp costs the card about 1.7 us (`overhead` proof: 1.81 us for a
    /// dispatch and a stamp against 0.10 for the dispatch alone), and three a
    /// pass made a pass of 3.8 us cost 7.0.
    pub(crate) fn stamp_every() -> u64 {
        static N: OnceLock<u64> = OnceLock::new();
        *N.get_or_init(|| std::env::var("VICTORY_CLAMP_STAMPS").ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|&n| n > 0).unwrap_or(16))
    }

    /// Whether the next list with passes is stamped (about one in [`stamp_every`]). Picked by a
    /// hash of the lists' count, not the count itself, so the pick does not line up with the
    /// frame's own period of lists (a frame of 16 or 32 would stamp the same list every frame).
    pub(crate) fn stamp_list() -> bool {
        static AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut x = AT.fetch_add(1, std::sync::atomic::Ordering::Relaxed).wrapping_add(0x9E37_79B9_7F4A_7C15);
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (x ^ (x >> 31)).is_multiple_of(stamp_every())
    }

    pub(crate) fn core() -> Option<&'static Core> {
        static CORE: OnceLock<Option<Core>> = OnceLock::new();
        CORE.get_or_init(|| {
            let made = (|| -> R<Core> {
                let card = crate::memory::card::card().ok_or("no mirror")?;
                let device = card.device();
                // SAFETY: a queue.
                let frequency = unsafe { card.queue().GetTimestampFrequency() }.map_err(|e| format!("{e}"))?;
                let wide = widest(amd(device));
                let pass = Pass::new(device, wide)?;
                let arena = Arena::new(device, chunks(), frequency)?;
                let mirror = card.address(0);
                let capacity = crate::memory::mirror_capacity();
                // A window past the mirror is bound to its start (no job names it).
                let sources = std::array::from_fn(|i| {
                    let at = (i as u64) << 32;
                    if at < capacity { mirror + at } else { mirror }
                });
                tracing::info!(
                    chunks = arena.chunks(),
                    scratch_mib = (u64::from(arena.chunks()) * CHUNK) >> 20,
                    widest = wide,
                    capacity_gib = capacity >> 30,
                    "indirect: argument clamps ready"
                );
                Ok(Core { pass, arena, sources, mirror, capacity })
            })();
            made.map_err(|e| tracing::warn!(%e, "indirect: no argument clamp: indirect executions are left out (counted)")).ok()
        })
        .as_ref()
    }

    /// Whether `device` is an AMD card's (the old core's `amd`).
    fn amd(device: &ID3D12Device) -> bool {
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4};
        // SAFETY: plain queries.
        unsafe {
            CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
                .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(device.GetAdapterLuid()))
                .and_then(|a| a.GetDesc1())
                .is_ok_and(|d| d.VendorId == 0x1002)
        }
    }

    // ------------------------------------------------------------ landings

    /// The chunks of host lists that ran passes, by landing id (`Landing::Clamps`).
    struct Lists {
        by_id: Vec<Option<(Vec<u32>, u32, bool)>>,
        free: Vec<u32>,
    }

    static LISTS: Mutex<Lists> = Mutex::new(Lists { by_id: Vec::new(), free: Vec::new() });

    /// A list's chunks, held with its translation: given back to the arena
    /// when the translation goes (after the last batch that sent it has
    /// landed).
    pub(crate) struct Lease(u32);

    impl Drop for Lease {
        fn drop(&mut self) {
            let mut lists = LISTS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((chunks, ..)) = lists.by_id.get_mut(self.0 as usize).and_then(Option::take) {
                lists.free.push(self.0);
                drop(lists);
                if let Some(c) = core() {
                    c.arena.give(&chunks);
                }
            }
        }
    }

    /// Registers a closed list's `chunks` (its budget in `budget_chunk`;
    /// `stamped`: its passes were stamped): the id its landing names, and the
    /// lease that keeps them.
    pub(crate) fn register(chunks: Vec<u32>, budget_chunk: u32, stamped: bool) -> (u32, Lease) {
        let mut lists = LISTS.lock().unwrap_or_else(|e| e.into_inner());
        let id = match lists.free.pop() {
            Some(id) => {
                lists.by_id[id as usize] = Some((chunks, budget_chunk, stamped));
                id
            }
            None => {
                lists.by_id.push(Some((chunks, budget_chunk, stamped)));
                (lists.by_id.len() - 1) as u32
            }
        };
        (id, Lease(id))
    }

    /// A list with passes has run (`Landing::Clamps`): their card time on the
    /// budget line (`clamp_ms`, in `card_ms`; the opening barriers'
    /// `clamp_drain_ms`; from the stamped lists only, times the sampling
    /// rate [`stamp_every`]: an estimate), the passes counted, and records
    /// its budget emptied.
    /// (A list sent again before this landing ran may have stamped its
    /// passes anew; a run is then read twice or not at all: timing only.)
    pub(crate) fn land(id: u32) {
        use crate::budget::{Counter, add};
        let Some(c) = core() else { return };
        let lists = LISTS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(Some((chunks, budget_chunk, stamped))) = lists.by_id.get(id as usize) else { return };
        let (pass, drain, notes) = c.arena.read(chunks, *budget_chunk);
        let (passes, stamped) = (chunks.len() as u64, *stamped);
        drop(lists);
        if stamped {
            let k = stamp_every();
            add(Counter::ClampNs, pass * k);
            add(Counter::CardNs, pass * k);
            add(Counter::ClampDrainNs, drain * k);
            add(Counter::ClampStampedPasses, passes);
        }
        add(Counter::ClampPasses, passes);
        add(Counter::ClampRefused, u64::from(notes.refused));
        if notes.refused > 0 {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                tracing::warn!(?notes, "indirect: a list's clamp budget ran out: its later records ran empty (counted as clamp_refused)")
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> (Vec<u32>, Table) {
        let mut mem = vec![0xdead_beefu32; (TABLE_BYTES / 4) as usize];
        // SAFETY: the vector's own memory, which outlives the table here.
        let t = unsafe { Table::new(mem.as_mut_ptr(), 4096) };
        (mem, t)
    }

    #[test]
    fn a_record_asked_again_shares_its_job_and_is_charged_again() {
        let (mem, mut t) = table();
        assert_eq!(t.place(1, 64, MESH), Some(4096));
        assert_eq!(t.place(1, 96, MESH), Some(4096 + SLOT));
        assert_eq!(t.place(1, 64, MESH), Some(4096), "the same record, the same place");
        assert_eq!(t.place(1, 64, DRAW), Some(4096 + 2 * SLOT), "another kind is another job");
        assert_eq!(t.place(2, 64, MESH), Some(4096 + 3 * SLOT), "another window is another job");
        assert_eq!(mem[0], 4, "the count");
        assert_eq!(mem[4], job(1, MESH, 2), "charged twice");
        assert_eq!(&mem[5..8], &[64, 4096, 0]);
        assert_eq!(mem[8], job(1, MESH, 1));
        assert_eq!(mem[12] & 0xf, 1);
        assert_eq!(mem[16], job(2, MESH, 1));
    }

    #[test]
    fn a_job_charged_the_most_times_gives_way_to_a_new_one() {
        let (mem, mut t) = table();
        for _ in 0..TIMES {
            assert_eq!(t.place(0, 0, INDEXED), Some(4096));
        }
        assert_eq!(mem[4] >> 16, TIMES);
        assert_eq!(t.place(0, 0, INDEXED), Some(4096 + SLOT), "past TIMES: a job of its own");
        assert_eq!(t.place(0, 0, INDEXED), Some(4096 + SLOT), "and later ones share that");
        assert_eq!(mem[8] >> 16, 2);
    }

    #[test]
    fn a_full_table_or_a_bad_record_takes_nothing() {
        let (mem, mut t) = table();
        for k in 0..JOBS {
            assert!(t.place(0, k * 4, DISPATCH).is_some());
        }
        assert_eq!(t.place(0, 9999 * 4, DISPATCH), None, "full");
        assert_eq!(t.place(0, 0, DISPATCH), Some(4096), "a known record still has its place");
        let (_, mut t) = table();
        assert_eq!(t.place(0, 2, DRAW), None, "not on 4 bytes");
        assert_eq!(t.place(WINDOWS as u32, 0, DRAW), None, "no such window");
        assert_eq!(t.place(0, u32::MAX - 8, INDEXED), None, "past the window's end");
        assert_eq!(t.place(0, 0, 7), None, "no such kind");
        assert!(t.is_empty());
        drop(mem);
    }

    #[test]
    fn a_run_takes_new_jobs_side_by_side() {
        let (mem, mut t) = table();
        assert_eq!(t.place(0, 0, DRAW), Some(4096));
        assert_eq!(t.place_run(0, 100 * 4, 24, DRAW, 3), Some(4096 + SLOT));
        assert_eq!(t.len(), 4);
        assert_eq!([mem[9], mem[13], mem[17]], [400, 424, 448], "records a stride apart");
        assert_eq!([mem[10], mem[14], mem[18]], [4096 + SLOT, 4096 + 2 * SLOT, 4096 + 3 * SLOT], "places a slot apart");
        assert_eq!(t.place(0, 400, DRAW), Some(4096 + 4 * SLOT), "a run's record is not shared");
        assert_eq!(t.place_run(0, 0, 8, DRAW, 2), None, "a stride under the record");
        assert_eq!(t.place_run(0, 0, 16, DRAW, JOBS), None, "no room");
        assert_eq!(t.place_run(0, 0, 16, DRAW, 0), None);
    }

    #[test]
    fn batches_end_where_arguments_may_change() {
        let mut b = Batching::default();
        assert!(!b.execution(DRAW), "none open");
        b.opened();
        assert!(b.execution(MESH));
        b.work(false, false);
        assert!(b.execution(MESH), "a draw that stores nothing");
        b.work(true, true);
        assert!(b.execution(DISPATCH), "dispatches side by side share it");
        b.synced();
        assert!(!b.execution(DISPATCH), "the title's wait after a dispatch ends it");
        b.opened();
        b.work(true, false);
        assert!(!b.execution(DRAW), "a draw after a dispatch waits for it");
        b.opened();
        b.synced();
        assert!(b.execution(DRAW), "a wait with nothing written changes nothing");
        b.work(false, true);
        assert!(!b.execution(DRAW), "a storing draw ends it at once");
        b.opened();
        b.copied();
        assert!(!b.execution(DISPATCH), "a copy ends it");
        b.opened();
        b.close();
        assert!(!b.is_open());
    }

    #[test]
    fn the_model_bounds_as_the_old_core() {
        let w = widest(false);
        assert_eq!(model(DRAW, [3, 2, 7, 9, 0], w), ([3, 2, 7, 9, 0], 6, 0));
        assert_eq!(model(INDEXED, [u32::MAX, 5, 1, 2, 3], w).0, [0, 0, 1, 2, 3], "a slot of all ones runs empty");
        assert_eq!(model(DRAW, [1 << 22, 1000, 0, 0, 0], w).0[1], 16, "instances cut to 2^26 vertex instances");
        assert_eq!(model(DRAW, [1 << 23, 1, 0, 0, 0], w).0[..2], [0, 0], "2^23 vertices an instance: no draw of the title's");
        assert_eq!(model(DRAW, [(1 << 23) - 1, 1, 0, 0, 0], w).0[..2], [(1 << 23) - 1, 1], "one under it runs");
        assert_eq!(model(DISPATCH, [70_000, 1, 1, 0, 0], w).0[..3], [65_535, 1, 1]);
        assert_eq!(model(DISPATCH, [70_000, 1, 1, 0, 0], widest(true)).0[..3], [70_000, 1, 1]);
        assert_eq!(model(DISPATCH, [4096, 512, 1, 0, 0], w).0[..3], [0, 0, 0], "past 2^20 groups: empty");
        assert_eq!(model(DISPATCH, [8, 8, 8, 0, 0], w).1, 512 * 64);
        assert_eq!(model(MESH, [u32::MAX, 1, 1, 0, 0], w), ([0, 0, 0, 0, 0], 0, 0));
        assert_eq!(model(MESH, [100, 9, 9, 0, 0], w), ([100, 1, 1, 0, 0], 12_800, 100));
    }

    #[test]
    fn the_budget_saturates_without_wrapping() {
        let (fits, at, refused) = charge(&[BUDGET - 10, 0, 20, 10, 5], 0);
        assert_eq!(fits, vec![true, true, false, true, false]);
        assert_eq!((at, refused), (BUDGET, 2));
        let (fits, at, _) = charge(&[1, 1], BUDGET);
        assert_eq!((fits, at), (vec![false, false], BUDGET));
    }

    #[test]
    fn signatures_and_words() {
        assert_eq!(words(DRAW), Some(4));
        assert_eq!(words(INDEXED), Some(5));
        assert_eq!(words(DISPATCH), Some(3));
        assert_eq!(words(MESH), Some(3));
        assert_eq!(words(DISPATCH_SINGLE), None, "translation turns it into a dispatch first");
        assert_eq!(job(3, MESH, 31), 3 | (10 << 4) | (3 << 8) | (31 << 16));
    }
}
