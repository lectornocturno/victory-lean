//! The scatter pass (session 2.8b, digest section 22 step 4): a harvest's
//! small byte runs on card tiles, applied to the mirror by one compute
//! dispatch of ours per 1 GiB window instead of one `CopyBufferRegion` a run.
//!
//! A **record** is 8 bytes: bits 0-27 the dword's index in its window, bits
//! 28-31 a byte mask (which of the dword's 4 bytes to replace), then the 32
//! bits of data (byte `k` of the dword in bits `8k..8k+8`). The shader loads
//! the dword, merges by mask and stores it (a full mask stores without a
//! load). **One record per dword per dispatch**: two threads storing one
//! dword would race, so the CPU side merges runs that share a dword
//! ([`tile_records`], which asserts it).
//!
//! A **window** is 1 GiB of mirror, aligned to 1 GiB of mirror offset: a raw
//! view is addressed with 32-bit byte offsets and its typed sibling holds at
//! most 2^28 elements on this stack (attack file of design C). A tile lies in
//! one window, so a tile's records all go to one dispatch.
//!
//! Order in a list ([`Pass`]): copies → barrier → dispatches → barrier.
//! Dispatches for different windows need no barrier between them (their
//! dwords differ). Timestamps around the pass are the caller's.
//!
//! The harvest makes the records and the sync list applies them when
//! `VICTORY_SCATTER` is set (`1`: the windows' table views; `root`: root
//! views) and the pass could be made (`card::init`; else copies, said
//! loudly). The harvest calls [`tile_records`] once a card tile visit with
//! its runs of at most 256 bytes (`harvest::SCATTER_RUN`), gathers the
//! records per window and puts each window's into the upload ring as one
//! piece; `Card::record_sync` records the copies, [`Pass::after_copies`], one
//! [`Pass::record_to`] a window and [`Pass::after`]. The `scatter` proof
//! (`victory-proof`) was its gate (stores through windows above 4 GiB).
//!
//! **The reference** (step 7, [`super::compare`]): once a compare pass is
//! made on this pass (`Pass::with_reference`), a dispatch through a
//! window's table view also stores each record into `R`, the compare's
//! reference: it looks the tile's slot up in the window's slot table
//! (`slot = table[index >> 14]`, one `u32` a tile; `0xFFFF_FFFF`: no slot,
//! the mirror alone is stored), loads the slot's dword, merges the record's
//! bytes by its mask and stores it. `R`'s other bytes of the dword are left
//! as they are: where the card changed them in the mirror, the dword still
//! differs and the compare finds it. Root-view and spare-view dispatches
//! store the mirror only.

use super::TILE;

/// Bytes of mirror one window covers.
pub const WINDOW: u64 = 1 << 30;
/// Dwords of a window (the index field's range).
pub const WINDOW_DWORDS: u32 = 1 << 28;
/// Bytes of a record.
pub const RECORD_BYTES: u64 = 8;
/// Threads of a group (the shader's `numthreads`).
pub const THREADS: u32 = 64;
/// Groups in x before a second row begins (65,536 records a row; a
/// dimension holds at most 65,535 groups).
const ROW_GROUPS: u32 = 1024;
/// The mask of a whole dword.
pub const FULL: u8 = 15;

/// One masked dword store.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    /// Dword index in the window (bits 0-27) and byte mask (bits 28-31).
    pub key: u32,
    pub data: u32,
}

impl Record {
    /// Dword `index` of a window, bytes `mask` of it replaced from `data`.
    pub fn new(index: u32, mask: u8, data: u32) -> Record {
        assert!(index < WINDOW_DWORDS, "dword index {index:#x} outside a window");
        assert!((1..=FULL).contains(&mask), "byte mask {mask:#x}");
        Record { key: index | u32::from(mask) << 28, data }
    }

    pub fn index(self) -> u32 {
        self.key & (WINDOW_DWORDS - 1)
    }

    pub fn mask(self) -> u8 {
        (self.key >> 28) as u8
    }
}

/// The bits of the bytes a mask names.
pub fn byte_mask(mask: u8) -> u32 {
    (0..4).filter(|k| mask >> k & 1 == 1).fold(0, |m, k| m | 0xFF << (8 * k))
}

/// What the shader stores: `old` with the masked bytes taken from `data`.
pub fn merge(old: u32, mask: u8, data: u32) -> u32 {
    let m = byte_mask(mask);
    old & !m | data & m
}

/// The window (its base, a mirror offset) and the dword index in it of
/// mirror byte `offset`.
pub fn window_of(offset: u64) -> (u64, u32) {
    (offset / WINDOW * WINDOW, (offset % WINDOW / 4) as u32)
}

/// Records for the byte runs `(offset in the tile, bytes)` of the tile at
/// mirror offset `tile`, added to `out` in dword order: runs that share a
/// dword become one record. The runs must be in rising order, inside the
/// tile and not overlapping (the harvest's exact runs are); then no dword
/// gets two records, which is asserted. Every record is for the window
/// [`window_of`]`(tile).0`.
pub fn tile_records<'a>(tile: u64, runs: impl IntoIterator<Item = (u32, &'a [u8])>, out: &mut Vec<Record>) {
    assert!(tile.is_multiple_of(TILE), "not a tile: {tile:#x}");
    let first = window_of(tile).1;
    let start = out.len();
    // The record being gathered: (dword in the tile, mask, data).
    let mut open: Option<(u32, u8, u32)> = None;
    let mut end = 0u64;
    let push = |out: &mut Vec<Record>, (dword, mask, data): (u32, u8, u32)| {
        let r = Record::new(first + dword, mask, data);
        assert!(out.len() == start || out[out.len() - 1].index() < r.index(), "two records for one dword");
        out.push(r);
    };
    for (offset, bytes) in runs {
        let at = u64::from(offset);
        assert!(at >= end, "runs overlap or are out of order at {at:#x}");
        end = at + bytes.len() as u64;
        assert!(end <= TILE, "a run leaves its tile");
        let mut i = 0;
        while i < bytes.len() {
            let byte = offset as usize + i;
            let (dword, k) = ((byte / 4) as u32, byte % 4);
            if k == 0 && bytes.len() - i >= 4 {
                if let Some(o) = open.take() {
                    push(out, o);
                }
                let data = u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
                push(out, (dword, FULL, data));
                i += 4;
                continue;
            }
            if open.is_some_and(|o| o.0 != dword)
                && let Some(o) = open.take()
            {
                push(out, o);
            }
            let o = open.get_or_insert((dword, 0, 0));
            o.1 |= 1 << k;
            o.2 |= u32::from(bytes[i]) << (8 * k);
            i += 1;
        }
    }
    if let Some(o) = open {
        push(out, o);
    }
}

/// The dispatch for `count` records: groups in x and y (z is 1). The shader
/// numbers its threads `y * 64x + x` and those past `count` return.
pub fn groups(count: u32) -> (u32, u32) {
    assert!(count <= WINDOW_DWORDS, "more records than a window has dwords");
    let groups = count.div_ceil(THREADS);
    if groups <= ROW_GROUPS { (groups, groups.min(1)) } else { (ROW_GROUPS, groups.div_ceil(ROW_GROUPS)) }
}

/// Records as the bytes the shader reads (little-endian dwords).
pub fn as_bytes(records: &[Record]) -> &[u8] {
    // SAFETY: `Record` is two `u32`s with no padding; any bytes are valid `u8`s.
    unsafe { std::slice::from_raw_parts(records.as_ptr().cast::<u8>(), std::mem::size_of_val(records)) }
}

#[cfg(windows)]
pub use card_side::{Pass, Target};
#[cfg(windows)]
pub(in crate::memory) use card_side::{EXTRA_FOUND, EXTRA_FOUND_PC, EXTRA_MARKS, EXTRA_TABLES, EXTRA_TWIN, Pipeline, compile};

#[cfg(windows)]
mod card_side {
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS;
    use windows::core::s;

    use super::super::card::{self, Card, R};
    use super::{THREADS, WINDOW, groups};

    /// Root parameters: 0 the constants, 1 the records (a root raw SRV at
    /// their card address), 2 the window (a table, or a root raw UAV).
    const TABLE: &str = r#"#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), DescriptorTable(UAV(u0))""#;
    const ROOT: &str = r#"#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), UAV(u0)""#;

    /// Every load and store is one dword at a 4-byte offset (wider loads read
    /// from the boundary below when a view starts off it: digest section 11).
    const SOURCE: &str = r#"
cbuffer Part : register(b0) { uint count; uint width; };
ByteAddressBuffer records : register(t0);
RWByteAddressBuffer window : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint i = id.y * width + id.x;
    if (i >= count) return;
    uint key = records.Load(i * 8u);
    uint data = records.Load(i * 8u + 4u);
    uint at = (key & 0x0FFFFFFFu) << 2;
    uint m = key >> 28;
    if (m != 15u) {
        uint bytes = (m & 1u) * 0x000000FFu + ((m >> 1) & 1u) * 0x0000FF00u
                   + ((m >> 2) & 1u) * 0x00FF0000u + ((m >> 3) & 1u) * 0xFF000000u;
        data = (window.Load(at) & ~bytes) | (data & bytes);
    }
    window.Store(at, data);
}
"#;

    /// The scatter with the reference: as [`SOURCE`], and the same masked
    /// store into the tile's slot of `R` when its window's table names one.
    /// Root parameter 3: the slot tables (a raw SRV) and `R` (a raw UAV), a
    /// table. `tables`: the byte of the slot tables where this window's
    /// begins.
    const WITH_REFERENCE: &str = r#"
#define RS "RootConstants(num32BitConstants=3, b0), SRV(t0), DescriptorTable(UAV(u0)), DescriptorTable(SRV(t1), UAV(u1))"
cbuffer Part : register(b0) { uint count; uint width; uint tables; };
ByteAddressBuffer records : register(t0);
ByteAddressBuffer slots : register(t1);
RWByteAddressBuffer window : register(u0);
RWByteAddressBuffer twin : register(u1);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint i = id.y * width + id.x;
    if (i >= count) return;
    uint key = records.Load(i * 8u);
    uint data = records.Load(i * 8u + 4u);
    uint index = key & 0x0FFFFFFFu;
    uint at = index << 2;
    uint m = key >> 28;
    uint bytes = (m & 1u) * 0x000000FFu + ((m >> 1) & 1u) * 0x0000FF00u
               + ((m >> 2) & 1u) * 0x00FF0000u + ((m >> 3) & 1u) * 0xFF000000u;
    uint slot = slots.Load(tables + ((index >> 14) << 2));
    uint mine = data;
    if (m != 15u) {
        mine = (window.Load(at) & ~bytes) | (data & bytes);
    }
    window.Store(at, mine);
    if (slot != 0xFFFFFFFFu) {
        uint r = (slot << 16) + ((index & 0x3FFFu) << 2);
        uint theirs = data;
        if (m != 15u) {
            theirs = (twin.Load(r) & ~bytes) | (data & bytes);
        }
        twin.Store(r, theirs);
    }
}
"#;

    /// Views beyond the windows', for the harness's variants ([`Pass::view`]).
    const SPARE: u32 = 16;
    /// Views beyond those, the compare pass's (`memory::compare`), in this
    /// order (the scatter's table is the first two, the compare's the last
    /// two): the slot tables, `R`, the compare's out buffer.
    /// (Merge mode adds two behind them: the find's marks and its out buffer in PC memory, so that a table
    /// from `EXTRA_TWIN` on holds `R`, the compare's out buffer, the marks and the find's out buffer.)
    const EXTRA: u32 = 5;
    pub(in crate::memory) const EXTRA_TABLES: u32 = 0;
    pub(in crate::memory) const EXTRA_TWIN: u32 = 1;
    pub(in crate::memory) const EXTRA_FOUND: u32 = 2;
    pub(in crate::memory) const EXTRA_MARKS: u32 = 3;
    pub(in crate::memory) const EXTRA_FOUND_PC: u32 = 4;

    /// Where a dispatch stores.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Target {
        /// The window at this mirror offset (a multiple of 1 GiB), through its
        /// table view. Record indices count from the window's base.
        Window(u64),
        /// The same window through a root view at its card address.
        RootWindow(u64),
        /// A root view at any card address: indices count from it.
        Address(u64),
        /// A spare table view made with [`Pass::view`]: indices count from its
        /// first byte.
        Spare(u32),
    }

    pub(in crate::memory) struct Pipeline {
        pub(in crate::memory) root: ID3D12RootSignature,
        pub(in crate::memory) pso: ID3D12PipelineState,
    }

    /// The pass on one mirror. Made once; recording is free-threaded as far
    /// as D3D12 lists are (one thread a list).
    pub struct Pass {
        device: ID3D12Device,
        mirror: ID3D12Resource,
        mirror_va: u64,
        table: Pipeline,
        // shortcut: both ways to reach a window (table view, root view) are
        // kept until the harness gate (proof `scatter`, `above_4g`) says which
        // one the harvest uses; then the other goes.
        root: Pipeline,
        /// The scatter with the reference, once a compare pass is made on
        /// this pass ([`Pass::with_reference`]): what a dispatch through a
        /// window's table view runs from then on.
        reference: std::sync::OnceLock<Pipeline>,
        heap: ID3D12DescriptorHeap,
        step: u32,
        /// Per window: its view is made (at the window's first use; a view
        /// is a few bytes written into the heap, never rewritten after).
        windows: Vec<AtomicBool>,
        capacity: u64,
    }

    // SAFETY: D3D12 objects are free-threaded.
    unsafe impl Send for Pass {}
    // SAFETY: as above.
    unsafe impl Sync for Pass {}

    fn err(e: windows::core::Error) -> String {
        format!("{e}")
    }

    fn pipeline(device: &ID3D12Device, rs: &str) -> R<Pipeline> {
        compile(device, &format!("{rs}\n{SOURCE}"), "scatter")
    }

    /// Compiles `source` (HLSL, `cs_5_1`, entry `main`, its root signature
    /// in the code) into a compute pipeline; `what` names it in an error.
    pub(in crate::memory) fn compile(device: &ID3D12Device, source: &str, what: &str) -> R<Pipeline> {
        let mut code: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        // SAFETY: the source and names live through the call; out pointers are ours.
        let made = unsafe {
            D3DCompile(
                source.as_ptr().cast(),
                source.len(),
                s!("scatter"),
                None,
                None,
                s!("main"),
                s!("cs_5_1"),
                0,
                0,
                &mut code,
                Some(&mut errors),
            )
        };
        if let Err(e) = made {
            let text = errors.map(|b| {
                // SAFETY: a blob of text.
                unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())).into_owned() }
            });
            return Err(format!("{what} shader: {e} {}", text.unwrap_or_default()));
        }
        let code = code.ok_or_else(|| format!("{what} shader: no code"))?;
        // SAFETY: the blob holds the code for as long as `code` lives.
        let bytes = unsafe { std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()) };
        // SAFETY: the code embeds its root signature.
        let root: ID3D12RootSignature = unsafe { device.CreateRootSignature(0, bytes) }.map_err(|e| format!("{what} root signature: {e}"))?;
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            // SAFETY: borrowed for the call.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
            ..Default::default()
        };
        // SAFETY: a valid description.
        let pso: ID3D12PipelineState = unsafe { device.CreateComputePipelineState(&desc) }.map_err(|e| format!("{what} pipeline: {e}"))?;
        Ok(Pipeline { root, pso })
    }

    impl Pass {
        /// Compiles the shader (both ways to reach a window) and makes the
        /// heap that holds one table view per 1 GiB window of `card`'s
        /// mirror. An error leaves the caller with plain copies.
        pub fn new(card: &Card) -> R<Pass> {
            let device = card.device();
            let capacity = super::super::spine().dir.capacity();
            let windows = capacity.div_ceil(WINDOW) as u32;
            let device = device.clone();
            let device = &device;
            // SAFETY: plain creation.
            let heap: ID3D12DescriptorHeap = unsafe {
                device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: windows + SPARE + EXTRA,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
            }
            .map_err(err)?;
            // SAFETY: plain query.
            let step = unsafe { device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) };
            Ok(Pass {
                device: device.clone(),
                mirror: card.mirror().clone(),
                mirror_va: card.address(0),
                table: pipeline(device, TABLE)?,
                root: pipeline(device, ROOT)?,
                reference: std::sync::OnceLock::new(),
                heap,
                step,
                windows: (0..windows).map(|_| AtomicBool::new(false)).collect(),
                capacity,
            })
        }

        pub(in crate::memory) fn window_count(&self) -> u32 {
            self.windows.len() as u32
        }

        /// The heap every dispatch of this pass (and of a compare pass made
        /// on it) sets.
        pub(in crate::memory) fn heap(&self) -> &ID3D12DescriptorHeap {
            &self.heap
        }

        fn gpu(&self, slot: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
            // SAFETY: plain query.
            let mut h = unsafe { self.heap.GetGPUDescriptorHandleForHeapStart() };
            h.ptr += u64::from(slot * self.step);
            h
        }

        /// Where the compare pass writes its view `extra` (below 3).
        pub(in crate::memory) fn extra_cpu(&self, extra: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
            assert!(extra < EXTRA);
            // SAFETY: plain query.
            let mut h = unsafe { self.heap.GetCPUDescriptorHandleForHeapStart() };
            h.ptr += ((self.window_count() + SPARE + extra) * self.step) as usize;
            h
        }

        /// The table that begins at the compare pass's view `extra`.
        pub(in crate::memory) fn extra_gpu(&self, extra: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
            assert!(extra < EXTRA);
            self.gpu(self.window_count() + SPARE + extra)
        }

        /// The table view of the window at mirror offset `base` (made at its
        /// first use).
        pub(in crate::memory) fn window_gpu(&self, base: u64) -> D3D12_GPU_DESCRIPTOR_HANDLE {
            assert!(base.is_multiple_of(WINDOW) && base / WINDOW < u64::from(self.window_count()), "not a window: {base:#x}");
            let w = (base / WINDOW) as u32;
            // Made before the first list that uses it is closed. The flag is
            // set only after the view is written: a second recorder at the
            // same moment writes it too (the same bytes) rather than go on
            // with a slot the first has not written yet.
            if !self.windows[w as usize].load(Ordering::Acquire) {
                self.make(w, base, WINDOW.min(self.capacity - base));
                self.windows[w as usize].store(true, Ordering::Release);
            }
            self.gpu(w)
        }

        /// A compare pass was made on this pass (its views of the slot
        /// tables and of `R` are in the heap's extra slots, and every table
        /// entry says "no slot" until a sync list writes it): from now on a
        /// dispatch through a window's table view stores into `R` too.
        ///
        /// In two steps, so that the caller can do everything that may fail
        /// before it sends the list that sets the tables: the pipeline is
        /// made first ([`reference_pipeline`](Self::reference_pipeline)),
        /// and put in place here, which cannot fail.
        pub(in crate::memory) fn with_reference(&self, pipeline: Option<Pipeline>) {
            if let Some(p) = pipeline {
                let _ = self.reference.set(p);
            }
        }

        /// The pipeline of the scatter with the reference, for
        /// [`with_reference`](Self::with_reference); None: this pass has it
        /// already.
        pub(in crate::memory) fn reference_pipeline(&self, device: &ID3D12Device) -> R<Option<Pipeline>> {
            if self.reference.get().is_some() {
                return Ok(None);
            }
            compile(device, WITH_REFERENCE, "scatter (with the reference)").map(Some)
        }

        /// Whether dispatches through the windows' table views store into
        /// the compare's reference too.
        pub fn stores_reference(&self) -> bool {
            self.reference.get().is_some()
        }

        /// A raw view of `bytes` from mirror byte `first` at heap slot `slot`.
        fn make(&self, slot: u32, first: u64, bytes: u64) {
            let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV {
                        FirstElement: first / 4,
                        NumElements: (bytes / 4) as u32,
                        Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                        ..Default::default()
                    },
                },
            };
            // SAFETY: a valid description; the slot is inside the heap.
            unsafe {
                let mut h = self.heap.GetCPUDescriptorHandleForHeapStart();
                h.ptr += (slot * self.step) as usize;
                self.device.CreateUnorderedAccessView(&self.mirror, None, Some(&desc), h);
            }
        }

        /// Makes spare view `slot` (below 16): `bytes` (at most 4 GiB - 4) of
        /// the mirror from byte `first`, for [`Target::Spare`]. The harness's
        /// variants; never while a list that uses the slot is on the card.
        pub fn view(&self, slot: u32, first: u64, bytes: u64) {
            assert!(slot < SPARE && first.is_multiple_of(4) && bytes / 4 <= u64::from(u32::MAX));
            self.make(self.window_count() + slot, first, bytes);
        }

        /// Opens the pass in a list whose earlier card work on the mirror was
        /// anything but our copies (or nothing): all earlier work, then the
        /// stores.
        pub fn before(&self, l: &ID3D12GraphicsCommandList) -> R<()> {
            card::barrier(
                l,
                &self.mirror,
                (D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_SYNC_COMPUTE_SHADING),
                (D3D12_BARRIER_ACCESS_COMMON, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS),
            )
        }

        /// Opens the pass after the sync list's copies, in place of their
        /// closing barrier: the copies, then the stores.
        pub fn after_copies(&self, l: &ID3D12GraphicsCommandList) -> R<()> {
            card::barrier(
                l,
                &self.mirror,
                (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_SYNC_COMPUTE_SHADING),
                (card::COPY_ACCESS, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS),
            )
        }

        /// Closes the pass: the stores, then all later work.
        pub fn after(&self, l: &ID3D12GraphicsCommandList) -> R<()> {
            card::barrier(
                l,
                &self.mirror,
                (D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_SYNC_ALL),
                (D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, D3D12_BARRIER_ACCESS_COMMON),
            )
        }

        /// The opening barrier of a group of copies into the mirror, and its
        /// closing one (the sync list's own, for callers outside the card
        /// module: the harness times copies between them).
        pub fn before_plain_copies(&self, l: &ID3D12GraphicsCommandList) -> R<()> {
            card::before_copy(l, &self.mirror)
        }

        /// See [`before_plain_copies`](Self::before_plain_copies).
        pub fn after_plain_copies(&self, l: &ID3D12GraphicsCommandList) -> R<()> {
            card::after_copy(l, &self.mirror)
        }

        /// Records the dispatch that applies `count` records, read at card
        /// address `records_location` (a multiple of 4; the upload ring's
        /// pieces are on 16), to the window at mirror offset `window_base`.
        /// Sets the list's descriptor heap, compute root signature, pipeline
        /// and root arguments. Between [`before`](Self::before) (or
        /// [`after_copies`](Self::after_copies)) and [`after`](Self::after);
        /// one record a dword.
        pub fn record(&self, l: &ID3D12GraphicsCommandList, window_base: u64, records_location: u64, count: u32) {
            self.record_to(l, Target::Window(window_base), records_location, count);
        }

        /// [`record`](Self::record) to any [`Target`].
        pub fn record_to(&self, l: &ID3D12GraphicsCommandList, target: Target, records_location: u64, count: u32) {
            if count == 0 {
                return;
            }
            assert!(records_location.is_multiple_of(4), "records off a dword");
            let (x, y) = groups(count);
            let window = |base: u64| {
                assert!(base.is_multiple_of(WINDOW) && base / WINDOW < u64::from(self.window_count()), "not a window: {base:#x}");
                (base / WINDOW) as u32
            };
            // With the reference, a window's table view goes with the slot
            // tables and `R` (the third constant: where the window's table
            // begins).
            if let (Target::Window(base), Some(p)) = (target, self.reference.get()) {
                let constants = [count, x * THREADS, window(base) * super::super::compare::TABLE_BYTES as u32];
                let view = self.window_gpu(base);
                // SAFETY: as below.
                unsafe {
                    l.SetDescriptorHeaps(&[Some(self.heap.clone())]);
                    l.SetComputeRootSignature(&p.root);
                    l.SetPipelineState(&p.pso);
                    l.SetComputeRoot32BitConstants(0, 3, constants.as_ptr().cast(), 0);
                    l.SetComputeRootShaderResourceView(1, records_location);
                    l.SetComputeRootDescriptorTable(2, view);
                    l.SetComputeRootDescriptorTable(3, self.extra_gpu(EXTRA_TABLES));
                    l.Dispatch(x, y, 1);
                }
                return;
            }
            let constants = [count, x * THREADS];
            let (pipeline, table, address) = match target {
                Target::Window(base) => (&self.table, Some(self.window_gpu(base)), 0),
                Target::Spare(s) => {
                    assert!(s < SPARE);
                    (&self.table, Some(self.gpu(self.window_count() + s)), 0)
                }
                Target::RootWindow(base) => (&self.root, None, self.mirror_va + u64::from(window(base)) * WINDOW),
                Target::Address(a) => (&self.root, None, a),
            };
            // SAFETY: live objects; the constants are copied at record time;
            // the records lie in a buffer the caller keeps until the list ran
            // (`count` records of 8 bytes from the address).
            unsafe {
                if table.is_some() {
                    l.SetDescriptorHeaps(&[Some(self.heap.clone())]);
                }
                l.SetComputeRootSignature(&pipeline.root);
                l.SetPipelineState(&pipeline.pso);
                l.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
                l.SetComputeRootShaderResourceView(1, records_location);
                match table {
                    Some(h) => l.SetComputeRootDescriptorTable(2, h),
                    None => l.SetComputeRootUnorderedAccessView(2, address),
                }
                l.Dispatch(x, y, 1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(index: u32, mask: u8, data: u32) -> Record {
        Record::new(index, mask, data)
    }

    #[test]
    fn whole_dwords_store_without_a_mask() {
        let mut out = Vec::new();
        tile_records(0, [(8, &[1u8, 2, 3, 4, 5, 6, 7, 8][..])], &mut out);
        assert_eq!(out, [rec(2, FULL, 0x0403_0201), rec(3, FULL, 0x0807_0605)]);
    }

    #[test]
    fn a_run_inside_a_dword_masks_its_bytes() {
        let mut out = Vec::new();
        tile_records(0, [(5, &[0xAA, 0xBB][..])], &mut out);
        assert_eq!(out, [rec(1, 0b0110, 0x00BB_AA00)]);
        assert_eq!(merge(0x1122_3344, 0b0110, 0x00BB_AA00), 0x11BB_AA44);
    }

    #[test]
    fn a_run_across_dwords_masks_its_ends() {
        let mut out = Vec::new();
        tile_records(0, [(3, &[1u8, 2, 3, 4, 5, 6][..])], &mut out);
        assert_eq!(out, [rec(0, 0b1000, 0x0100_0000), rec(1, FULL, 0x0504_0302), rec(2, 0b0001, 6)]);
    }

    #[test]
    fn runs_sharing_a_dword_become_one_record() {
        let mut out = Vec::new();
        tile_records(0, [(0, &[9u8][..]), (2, &[7, 8, 1][..]), (7, &[2][..])], &mut out);
        assert_eq!(out, [rec(0, 0b1101, 0x0807_0009), rec(1, 0b1001, 0x0200_0001)]);
    }

    #[test]
    fn indices_count_from_the_window_of_the_tile() {
        let mut out = Vec::new();
        let tile = 5 * WINDOW + 3 * TILE;
        assert_eq!(window_of(tile), (5 * WINDOW, (3 * TILE / 4) as u32));
        tile_records(tile, [(TILE as u32 - 4, &[1u8, 0, 0, 0][..])], &mut out);
        assert_eq!(out, [rec((4 * TILE / 4) as u32 - 1, FULL, 1)]);
        // The last tile of a window ends at the last index.
        out.clear();
        tile_records(WINDOW - TILE, [(TILE as u32 - 1, &[0x80u8][..])], &mut out);
        assert_eq!(out, [rec(WINDOW_DWORDS - 1, 0b1000, 0x8000_0000)]);
    }

    #[test]
    #[should_panic(expected = "overlap")]
    fn overlapping_runs_are_refused() {
        tile_records(0, [(0, &[1u8, 2][..]), (1, &[3][..])], &mut Vec::new());
    }

    #[test]
    #[should_panic(expected = "leaves its tile")]
    fn a_run_past_the_tile_is_refused() {
        tile_records(0, [(TILE as u32 - 1, &[1u8, 2][..])], &mut Vec::new());
    }

    /// Random exact runs: the records, merged into a copy of the tile, give
    /// the bytes the runs give, with one record a dword.
    #[test]
    fn records_store_exactly_the_runs_bytes() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for round in 0..50 {
            let mut old = vec![0u8; TILE as usize];
            old.iter_mut().for_each(|b| *b = next(256) as u8);
            let mut want = old.clone();
            let mut runs: Vec<(u32, Vec<u8>)> = Vec::new();
            let mut at = next(64);
            while at < TILE {
                // Mostly short runs (the harvest's are ~9 bytes), some long.
                let len = (1 + if next(8) == 0 { next(300) } else { next(12) }).min(TILE - at);
                let bytes: Vec<u8> = (0..len).map(|_| next(256) as u8).collect();
                want[at as usize..(at + len) as usize].copy_from_slice(&bytes);
                runs.push((at as u32, bytes));
                // Gaps from none (touching runs) up, so that dwords are shared.
                at += len + next(if round % 2 == 0 { 6 } else { 400 });
            }
            let mut out = Vec::new();
            let tile = 2 * WINDOW + 7 * TILE;
            tile_records(tile, runs.iter().map(|(o, b)| (*o, &b[..])), &mut out);
            assert!(out.windows(2).all(|p| p[0].index() < p[1].index()));
            let first = window_of(tile).1;
            let mut got = old.clone();
            for r in &out {
                let i = ((r.index() - first) * 4) as usize;
                let dword = u32::from_le_bytes(got[i..i + 4].try_into().unwrap());
                got[i..i + 4].copy_from_slice(&merge(dword, r.mask(), r.data).to_le_bytes());
            }
            assert!(got == want, "round {round}");
        }
    }

    #[test]
    fn dispatches_stay_under_the_group_limit() {
        assert_eq!(groups(0), (0, 0));
        assert_eq!(groups(1), (1, 1));
        assert_eq!(groups(64), (1, 1));
        assert_eq!(groups(65), (2, 1));
        assert_eq!(groups(65_536), (1024, 1));
        assert_eq!(groups(65_537), (1024, 2));
        assert_eq!(groups(1_600_000), (1024, 25));
        assert_eq!(groups(WINDOW_DWORDS), (1024, 4096));
        for count in [1u32, 63, 64, 65, 4095, 65_535, 65_536, 65_537, 1 << 20, (1 << 28) - 1] {
            let (x, y) = groups(count);
            assert!(x <= 65_535 && y <= 65_535);
            assert!(u64::from(x) * u64::from(y) * 64 >= u64::from(count));
            // No whole row of threads past the count.
            assert!(u64::from(x) * u64::from(y - 1) * 64 < u64::from(count));
        }
    }

    #[test]
    fn records_are_eight_little_endian_bytes() {
        let r = [rec(0x0ABC_DEF0, 0b0101, 0x1122_3344)];
        assert_eq!(as_bytes(&r), [0xF0, 0xDE, 0xBC, 0x5A, 0x44, 0x33, 0x22, 0x11]);
        assert_eq!((r[0].index(), r[0].mask()), (0x0ABC_DEF0, 0b0101));
        assert_eq!(byte_mask(0b0101), 0x00FF_00FF);
    }
}
