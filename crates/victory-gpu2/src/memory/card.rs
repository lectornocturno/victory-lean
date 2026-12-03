//! The card side of the spine: the mirror (one reserved buffer, 64 KiB tiles
//! bound once from card heaps and never rebound, each bound range's tiles
//! contiguous in one heap: session 2.1's decision), the upload ring in
//! mapped upload memory, the sync lists that copy a harvest up, card-side
//! copies of title buffers at list position, and readback staging.
//!
//! Made by whoever owns the host device and queue ([`init`]: the line at
//! device creation; the harness in tests). Binding is a queue call
//! (`UpdateTileMappings`) made on the caller's thread, which is never the
//! submit thread: resources bind through the bind worker
//! (`memory::bind_soon`, many ranges in one call per heap), views and
//! translation through `memory::make_resident` when they need it now.
//!
//! Barriers: every card-side copy has one before it (all earlier work →
//! copy) and one after (copy → all later work), as D3D12's enhanced buffer
//! barriers on the mirror. The sync list is one such copy group.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::Interface;

use super::asks::Asker;
use super::compare;
use super::harvest::{AckPiece, RefCopy, Ring, RingMemory, ScatterPiece, Staging, SyncCopy};
use super::scatter;
use super::TILE;

/// Tiles of a card heap (256 MiB), unless a bound range needs more.
const HEAP_TILES: u64 = 4096;
/// The upload ring's size.
const RING_BYTES: u64 = 256 << 20;

/// Readback staging's size: 1 GiB, or `VICTORY_READBACK_MB` (64 to 16384).
/// It holds every written entry from its harvest to its landing (each range
/// the card writes: digest section 17) and is PC memory (a `READBACK` heap),
/// not card memory. At 256 MiB the house's ranges of 100 MB and more did not
/// fit (run s28b-r4-scatter). A range that finds no room is carried to the
/// next harvest, never given up (`narrow::read_back`).
fn readback_bytes() -> u64 {
    let mb = std::env::var("VICTORY_READBACK_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(1024).clamp(64, 16384);
    mb << 20
}
/// Sync and readback lists kept for reuse (each with its four timestamps:
/// before its opening barrier, after it, after the barrier behind its copies
/// (where a sync list's scatter pass begins), at its end).
const LISTS: usize = 256;
/// Timestamps a list.
const STAMPS: usize = 4;
/// Two more a list, behind all the others in the heap (merge mode: after a sync list's acks, after its
/// merges).
const MORE_STAMPS: usize = 2;

pub type R<T> = Result<T, String>;

fn err(e: windows::core::Error) -> String {
    format!("{e}")
}

struct Heaps {
    list: Vec<(ID3D12Heap, u64)>,
    /// Next free tile of the last heap.
    next: u64,
    bound_bytes: u64,
}

struct Slot {
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    /// The harvest whose copies it holds (0: free); timestamps to read.
    epoch: u64,
    timed: bool,
    /// A readback list (mirror → staging), not a sync list: its card time
    /// counts `ReadbackCardNs`, not `PageCopyNs`.
    readback: bool,
    /// A readback list that begins with a compare (`instr::compare_ticks`).
    compare: bool,
    /// A sync list with acks or merges (merge mode): its two more stamps are written.
    merge: bool,
}

/// The card side. One per core ([`card`]).
pub struct Card {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    pub(crate) mirror: ID3D12Resource,
    mirror_va: u64,
    /// The mirror's size (the guards: nothing is recorded past it).
    capacity: u64,
    heaps: Mutex<Heaps>,
    /// `Heaps::bound_bytes`, readable with no lock (the log lines: one of
    /// them holds the physical lock, which a bind takes under the heaps').
    bound: AtomicU64,
    room: u64,
    ring_res: ID3D12Resource,
    ring_ptr: usize,
    pub(crate) ring: Mutex<Ring>,
    rb_res: ID3D12Resource,
    rb_ptr: usize,
    rb_bytes: u64,
    pub(crate) readback: Mutex<Staging>,
    slots: Mutex<Vec<Slot>>,
    ts_heap: ID3D12QueryHeap,
    ts_res: ID3D12Resource,
    ts_ptr: usize,
    ts_frequency: u64,
    landed: AtomicU64,
    /// The scatter pass when `VICTORY_SCATTER` asked for it and it could be
    /// made ([`init`]); whether its windows are root views (`root`).
    scatter: std::sync::OnceLock<(scatter::Pass, bool)>,
    /// A scatter pass made only for its window views, when the compare is
    /// on and the scatter pass is not.
    views: std::sync::OnceLock<scatter::Pass>,
    /// The card-side compare when `VICTORY_COMPARE` asked for it and it
    /// could be made ([`init`]).
    compare: std::sync::OnceLock<compare::Pass>,
    /// Merge mode's audits whose list is recorded and has not landed: the harvest, the staging piece
    /// (mirror tile, then base slot, a picked tile after the other) and the tiles picked.
    audits: Mutex<Vec<(u64, u64, Vec<super::harvest::AuditPick>)>>,
}

/// The size of the compare's reference: `VICTORY_REF_MB` (64 to 1024;
/// default 1024). Its card memory is bound as slots are handed out (C2:
/// `compare::Slots::grow`, 64 MiB a step), not all at init.
///
/// shortcut: at most 1 GiB (16,384 slots, never given back: `compare::Slots`),
/// and card memory bound beside the mirror's room, not counted in it
/// (ledger: `ref_bytes`; said at init).
fn ref_bytes() -> u64 {
    let mb = std::env::var("VICTORY_REF_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(1024).clamp(64, 1024);
    mb << 20
}

/// The most found blocks a compare's out buffer holds (the cap's ceiling,
/// `compare::Caps`): `VICTORY_COMPARE_CAP_BLOCKS` (64 to 1,048,576; default
/// 131,072: an out buffer of 34.6 MB of card memory, so a burst of 32 MiB
/// of changed blocks in one harvest fits).
fn cap_blocks() -> u32 {
    std::env::var("VICTORY_COMPARE_CAP_BLOCKS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(compare::CAP_MAX)
        .clamp(compare::CAP_MIN, compare::CAP_LIMIT)
}

/// What `VICTORY_SCATTER` asks for: `None` copies only (empty or `0`; unset is the pass, table windows),
/// `Some(false)` the scatter pass through the windows' table views (`1`),
/// `Some(true)` through root views (`root`).
fn scatter_asked() -> Option<bool> {
    match std::env::var("VICTORY_SCATTER").as_deref() {
        // shortcut: on by default since 2.8b (for the PM to confirm; ledger:
        // `scatter_asked`): with list translation on, one copy a run is
        // 0.5-1.8 M copy commands a frame at the house; the pass brings
        // that to hundreds (run s28b-r9-on1). `0` gives the copies back.
        Ok("1") | Err(_) => Some(false),
        Ok("root") => Some(true),
        Ok("" | "0") => None,
        Ok(other) => {
            tracing::error!(value = other, "mirror: VICTORY_SCATTER is neither 0, 1 nor root: the scatter pass stays off");
            None
        }
    }
}

// SAFETY: D3D12 objects are free-threaded; the mapped pointers are written
// only under the rings' locks.
unsafe impl Send for Card {}
unsafe impl Sync for Card {}

static CARD: std::sync::OnceLock<Card> = std::sync::OnceLock::new();

/// Tile-mapping calls made so far (one per card heap per batch of binds).
pub static BIND_CALLS: AtomicU64 = AtomicU64::new(0);

/// The card side, once [`init`] made it.
pub fn card() -> Option<&'static Card> {
    CARD.get()
}

/// Makes the card side on `device` and `queue` (once; later calls give the
/// first). `room`: card bytes the mirror may bind (the residency policy's
/// limit; 2.11 sets it from the room textures leave).
pub fn init(device: &ID3D12Device, queue: &ID3D12CommandQueue, room: u64) -> R<&'static Card> {
    if let Some(c) = CARD.get() {
        return Ok(c);
    }
    let c = Card::new(device, queue, super::spine().dir.capacity(), room)?;
    let _ = CARD.set(c);
    // Views of the mirror can be made from now on (`card()` answers): what
    // was refused for want of a card side may be located (after the set).
    super::spine().dir.locatable_moved();
    let c = CARD.get().expect("set just now");
    // The scatter pass (2.8b), behind its switch: the harvest makes records
    // only once the pass is there to apply them.
    if let Some(root) = scatter_asked() {
        match scatter::Pass::new(c) {
            Ok(pass) => {
                let _ = c.scatter.set((pass, root));
                super::spine().set_scatter(true);
                tracing::warn!(windows = if root { "root views" } else { "table views" }, "mirror: VICTORY_SCATTER: short runs of card tiles go up as scatter records");
            }
            Err(e) => {
                crate::budget::add(crate::budget::Counter::ScatterFallbacks, 1);
                tracing::error!(error = e, "mirror: the scatter pass could not be made: FALLING BACK to one copy a run (VICTORY_SCATTER has no effect)");
            }
        }
    }
    // The card-side compare (2.8b step 7), behind its switch: the harvest
    // takes slots and the readback step compares only once the pass is there.
    if Card::merge_set() && !Card::compare_asked() {
        tracing::error!("mirror: VICTORY_MERGE=1 needs VICTORY_COMPARE=1 (the base is the compare's reference): MERGE MODE IS OFF");
    }
    if !Card::merge_asked() && Card::compare_asked() {
        tracing::warn!(target: "memory", "memory: VICTORY_MERGE=0: merge mode is off (card tiles keep \"last sent\" and are compared on the CPU, as before digest 59)");
    }
    if Card::compare_asked() {
        let make = |merge: bool| match c.scatter.get() {
            Some((_, true)) => Err("VICTORY_SCATTER=root: the compare needs the windows' table views".to_string()),
            Some((pass, false)) => compare::Pass::new(c, pass, ref_bytes(), cap_blocks(), merge),
            None => scatter::Pass::new(c).and_then(|p| compare::Pass::new(c, c.views.get_or_init(|| p), ref_bytes(), cap_blocks(), merge)),
        };
        // Merge mode (`harvest::merge`), behind its switch: the compare pass with the find, the merge and
        // the ack. If those cannot be made the compare is made as before, said loudly.
        let made = if Card::merge_asked() {
            make(true).or_else(|e| {
                tracing::error!(error = e, "mirror: merge mode could not be made: FALLING BACK to the path before it (\"last sent\" and the CPU comparison)");
                make(false)
            })
        } else {
            make(false)
        };
        match made {
            Ok(pass) => {
                let (slots, cap) = (pass.slots(), pass.cap_max());
                // Its card memory, said where the card's memory is said
                // (the mirror's room, the ring): the tables and out buffer
                // committed now for the life of the process, R's first step
                // bound now and the rest as slots are handed out (C2), all
                // beside what the mirror binds.
                let [r, tables, out] = pass.card_bytes();
                tracing::warn!(
                    target: "memory",
                    "memory: card memory of the compare, beside the mirror: reference R {} MiB bound now of {} MiB ({slots} slots; VICTORY_REF_MB; grows 64 MiB a step as slots are handed out) + slot tables {} MiB + out buffer {} MiB (cap {cap} blocks; VICTORY_COMPARE_CAP_BLOCKS) = {} MiB now | the mirror may bind {} MiB (its room, which does not count these, nor the upload ring's {} MiB when that is in card memory)",
                    r >> 20,
                    (u64::from(slots) * TILE) >> 20,
                    tables >> 20,
                    out >> 20,
                    (r + tables + out) >> 20,
                    c.room >> 20,
                    RING_BYTES >> 20,
                );
                tracing::info!(shader = compare::Pass::variants()[pass.variant()], "mirror: the compare's shader (VICTORY_COMPARE_SHADER)");
                let merging = pass.merges().then(|| pass.pair_cap_max());
                if let Err(second) = c.compare.set(pass) {
                    // (Never dropped: the queue may still hold the list that set its tables.)
                    std::mem::forget(second);
                }
                super::spine().set_compare(u64::from(slots) * TILE, cap);
                // The audit (`harvest::merge::Audit`), every Nth harvest: in merge mode, and on today's
                // path (a card tile's slot of the reference in place of its base).
                if let Some(n) = std::env::var("VICTORY_MERGE_AUDIT").ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|&n| n > 0) {
                    super::spine().set_audit(n);
                    tracing::warn!(target: "memory", "memory: VICTORY_MERGE_AUDIT={n}: every {n} harvests the mirror tile and base slot of up to {} tiles with nothing unlanded are copied back and compared with title memory (merge_audit_tiles, merge_audit_bad_bytes)", super::harvest::AUDIT_TILES);
                }
                if let Some(pairs) = merging.filter(|_| c.merges()) {
                    super::spine().set_merge(true);
                    tracing::warn!(
                        target: "memory",
                        "memory: VICTORY_MERGE (on by default; VICTORY_MERGE=0 turns it off): card tiles with a slot of the reference keep no \"last sent\": their dirty parts go up whole and are merged on the card against the slot (the base); card results are found as pairs (new, old), landed against title memory and acked to the base | the find's marks {} MiB of card memory (in the out buffer's figure above); a find takes at most {pairs} pairs",
                        (u64::from(slots) * u64::from(compare::TILE_BLOCKS) * 8) >> 20,
                    );
                }
                tracing::warn!(slots, mib = u64::from(slots) * TILE >> 20, cap, "mirror: VICTORY_COMPARE: card results are found by a compare on the card (a reference of the card tiles; only changed blocks are read back)");
            }
            Err(e) => {
                crate::budget::add(crate::budget::Counter::CompareFallbacks, 1);
                tracing::error!(error = e, "mirror: the card-side compare could not be made: FALLING BACK to the whole-range readback (VICTORY_COMPARE has no effect)");
            }
        }
    }
    super::upload::bind_arena();
    Ok(c)
}

pub(super) fn buffer_desc(size: u64, flags: D3D12_RESOURCE_FLAGS, layout: D3D12_TEXTURE_LAYOUT) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: layout,
        Flags: flags,
        ..Default::default()
    }
}

fn committed(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, size: u64, state: D3D12_RESOURCE_STATES) -> R<ID3D12Resource> {
    let mut r: Option<ID3D12Resource> = None;
    // SAFETY: valid descriptions; out pointer.
    unsafe {
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            &buffer_desc(size, D3D12_RESOURCE_FLAG_NONE, D3D12_TEXTURE_LAYOUT_ROW_MAJOR),
            state,
            None,
            &mut r,
        )
    }
    .map_err(err)?;
    r.ok_or_else(|| "no resource".into())
}

/// A committed buffer of `size` bytes with `flags` (the compare pass's).
pub(super) fn committed_with(
    device: &ID3D12Device,
    kind: D3D12_HEAP_TYPE,
    size: u64,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
) -> R<ID3D12Resource> {
    let mut r: Option<ID3D12Resource> = None;
    // SAFETY: valid descriptions; out pointer.
    unsafe {
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            &buffer_desc(size, flags, D3D12_TEXTURE_LAYOUT_ROW_MAJOR),
            state,
            None,
            &mut r,
        )
    }
    .map_err(err)?;
    r.ok_or_else(|| "no resource".into())
}

fn map(r: &ID3D12Resource) -> R<usize> {
    let mut p = std::ptr::null_mut();
    // SAFETY: a mappable buffer, subresource 0.
    unsafe { r.Map(0, None, Some(&mut p)) }.map_err(err)?;
    Ok(p as usize)
}

/// An enhanced barrier on the whole of `res`.
pub(super) fn barrier(
    l: &ID3D12GraphicsCommandList,
    res: &ID3D12Resource,
    sync: (D3D12_BARRIER_SYNC, D3D12_BARRIER_SYNC),
    access: (D3D12_BARRIER_ACCESS, D3D12_BARRIER_ACCESS),
) -> R<()> {
    barriers(l, &[(res, sync, access)])
}

/// One buffer's part of a barrier ([`barriers`]): the buffer, its sync
/// before and after, its access before and after.
pub(super) type Step<'a> = (&'a ID3D12Resource, (D3D12_BARRIER_SYNC, D3D12_BARRIER_SYNC), (D3D12_BARRIER_ACCESS, D3D12_BARRIER_ACCESS));

/// Enhanced barriers on the whole of several buffers, as **one** barrier
/// call (one group): every buffer a step of a list reads or writes is named
/// with the access it goes to, at no more barrier calls than naming one.
///
/// vkd3d-proton turns any buffer barrier into a global memory barrier, so on
/// this stack a barrier that names only the mirror also orders the copies
/// and stores of the buffers beside it. Naming each one is what D3D12 asks
/// for, and what keeps the lists right if that ever narrows (review of
/// compare step 2).
pub(super) fn barriers(l: &ID3D12GraphicsCommandList, steps: &[Step]) -> R<()> {
    if steps.is_empty() {
        return Ok(());
    }
    let l7: ID3D12GraphicsCommandList7 = l.cast().map_err(err)?;
    let b: Vec<D3D12_BUFFER_BARRIER> = steps
        .iter()
        .map(|&(res, sync, access)| D3D12_BUFFER_BARRIER {
            SyncBefore: sync.0,
            SyncAfter: sync.1,
            AccessBefore: access.0,
            AccessAfter: access.1,
            pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
            Offset: 0,
            Size: u64::MAX,
        })
        .collect();
    let g = D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_BUFFER,
        NumBarriers: b.len() as u32,
        Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: b.as_ptr() },
    };
    // SAFETY: the barriers live through the call.
    unsafe { l7.Barrier(&[g]) };
    for b in b {
        drop(std::mem::ManuallyDrop::into_inner(b.pResource));
    }
    Ok(())
}

pub(super) const COPY_ACCESS: D3D12_BARRIER_ACCESS =
    D3D12_BARRIER_ACCESS(D3D12_BARRIER_ACCESS_COPY_SOURCE.0 | D3D12_BARRIER_ACCESS_COPY_DEST.0);

/// Before a card-side copy into the mirror: all earlier work, then the copy.
pub(super) fn before_copy(l: &ID3D12GraphicsCommandList, mirror: &ID3D12Resource) -> R<()> {
    barrier(l, mirror, (D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_SYNC_COPY), (D3D12_BARRIER_ACCESS_COMMON, COPY_ACCESS))
}

/// After it: the copy, then all later work.
pub(super) fn after_copy(l: &ID3D12GraphicsCommandList, mirror: &ID3D12Resource) -> R<()> {
    barrier(l, mirror, (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_SYNC_ALL), (COPY_ACCESS, D3D12_BARRIER_ACCESS_COMMON))
}

/// How a title copy goes ([`Card::record_copy`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyRoute {
    /// Mirror to mirror on the card, at list position; the destination is
    /// card-written, so it is read back right after the copy (its written
    /// entry: land it with the batch, release it with the translation).
    Card(super::ReadbackIndex),
    /// Mirror to mirror on the card as [`Card`](Self::Card), with no
    /// readback entry of its own (no staging room, or no entry left, when
    /// it was recorded): the destination is card-written and comes back
    /// through the harvest's readback of the piece's written ranges, which
    /// is carried while the staging is full. Nothing to land or release.
    Carried,
    /// The destination is not mirrored: the source went to readback staging
    /// at list position; the landing stores it (readback list entry).
    Readback(super::ReadbackIndex),
    /// Neither is mirrored: a CPU copy at the landing (readback list entry).
    Cpu(super::ReadbackIndex),
}

impl Card {
    fn new(device: &ID3D12Device, queue: &ID3D12CommandQueue, capacity: u64, room: u64) -> R<Card> {
        let mut mirror: Option<ID3D12Resource> = None;
        // SAFETY: valid description; out pointer.
        unsafe {
            device.CreateReservedResource(
                &buffer_desc(capacity, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_TEXTURE_LAYOUT_ROW_MAJOR),
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut mirror,
            )
        }
        .map_err(err)?;
        let mirror = mirror.ok_or("no mirror")?;
        // SAFETY: a buffer.
        let mirror_va = unsafe { mirror.GetGPUVirtualAddress() };
        // The ring lives in card memory (a `GPU_UPLOAD` heap) unless
        // `VICTORY_RING=upload`: game runs set vkd3d-proton's `no_upload_hvv`,
        // which puts ordinary upload heaps in PC memory, and copies out of
        // those ran at ~3.4 GB/s in the house (20 MB a frame = 6 ms of card
        // time; harness `scatter`: 63 GB/s from `GPU_UPLOAD` either way). If
        // the card refuses it, the ordinary upload heap serves, said loudly.
        //
        // For the PM to confirm (ledger): this is the default since 2.8b
        // with the scatter pass on or off, it takes 256 MiB of card memory,
        // and it has a **device-wide side effect** in vkd3d-proton: the
        // first `GPU_UPLOAD` allocation makes every ordinary `UPLOAD` heap
        // made after it PC memory (no promotion to card memory), for the
        // life of the device. Game runs set `no_upload_hvv`, which does the
        // same, so nothing changes there; a harness process does not, so
        // from `card::init` on its other upload buffers (texture uploads,
        // the proofs' own) sit in PC memory and their timings are not those
        // of before 2.8b. `VICTORY_RING=upload` is the way back (and the
        // only mode in which a harness process measures promoted uploads).
        let want_card = !std::env::var("VICTORY_RING").is_ok_and(|v| v == "upload");
        let in_card = want_card.then(|| committed(device, D3D12_HEAP_TYPE_GPU_UPLOAD, RING_BYTES, D3D12_RESOURCE_STATE_COMMON));
        let ring_res = match in_card {
            Some(Ok(r)) => {
                tracing::info!(mib = RING_BYTES >> 20, "mirror: the upload ring is in card memory (GPU_UPLOAD)");
                r
            }
            other => {
                if let Some(Err(e)) = other {
                    tracing::error!(error = e, "mirror: no GPU_UPLOAD ring; it stays an ordinary upload heap (page copies cross the bus)");
                } else {
                    tracing::info!("mirror: the upload ring is an ordinary upload heap (VICTORY_RING=upload)");
                }
                committed(device, D3D12_HEAP_TYPE_UPLOAD, RING_BYTES, D3D12_RESOURCE_STATE_GENERIC_READ)?
            }
        };
        let ring_ptr = map(&ring_res)?;
        let rb_bytes = readback_bytes();
        let rb_res = committed(device, D3D12_HEAP_TYPE_READBACK, rb_bytes, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let rb_ptr = map(&rb_res)?;
        tracing::info!(mib = rb_bytes >> 20, "mirror: readback staging (PC memory; VICTORY_READBACK_MB)");
        // One line of every card address range of ours (diagnostics: a
        // fault address, or a root address in a breadcrumb, is checked
        // against it).
        // SAFETY: buffers.
        let (ring_va, rb_va) = unsafe { (ring_res.GetGPUVirtualAddress(), rb_res.GetGPUVirtualAddress()) };
        tracing::info!(
            target: "memory",
            "memory: card addresses: mirror_va {mirror_va:#x} capacity {capacity:#x} (to {:#x}) | ring_va {ring_va:#x} size {RING_BYTES:#x} cpu {ring_ptr:#x} | staging_va {rb_va:#x} size {rb_bytes:#x} cpu {rb_ptr:#x}",
            mirror_va.saturating_add(capacity)
        );
        let mut ts_heap: Option<ID3D12QueryHeap> = None;
        // SAFETY: valid description; out pointer.
        unsafe {
            device.CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: ((STAMPS + MORE_STAMPS) * LISTS) as u32, NodeMask: 0 },
                &mut ts_heap,
            )
        }
        .map_err(err)?;
        let ts_res = committed(device, D3D12_HEAP_TYPE_READBACK, (8 * (STAMPS + MORE_STAMPS) * LISTS) as u64, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let ts_ptr = map(&ts_res)?;
        // SAFETY: a queue.
        let ts_frequency = unsafe { queue.GetTimestampFrequency() }.map_err(err)?.max(1);
        Ok(Card {
            device: device.clone(),
            queue: queue.clone(),
            mirror,
            mirror_va,
            capacity,
            heaps: Mutex::new(Heaps { list: Vec::new(), next: 0, bound_bytes: 0 }),
            bound: AtomicU64::new(0),
            room,
            ring_res,
            ring_ptr,
            ring: Mutex::new(Ring::new(RING_BYTES)),
            rb_res,
            rb_ptr,
            rb_bytes,
            readback: Mutex::new(Staging::new(rb_bytes)),
            slots: Mutex::new(Vec::new()),
            ts_heap: ts_heap.ok_or("no query heap")?,
            ts_res,
            ts_ptr,
            ts_frequency,
            landed: AtomicU64::new(0),
            scatter: std::sync::OnceLock::new(),
            views: std::sync::OnceLock::new(),
            compare: std::sync::OnceLock::new(),
            audits: Mutex::new(Vec::new()),
        })
    }

    /// The mirror resource (the harness reads it).
    pub fn mirror(&self) -> &ID3D12Resource {
        &self.mirror
    }

    /// The card address of mirror byte `offset` (for views and root views).
    pub fn address(&self, offset: u64) -> u64 {
        self.mirror_va + offset
    }

    /// The card address of upload ring byte `at` (the scatter pass reads its
    /// records there: `scatter::Pass::record`).
    pub fn ring_address(&self, at: u64) -> u64 {
        // SAFETY: a buffer.
        let base = unsafe { self.ring_res.GetGPUVirtualAddress() };
        base + at
    }

    /// How a harvest's runs on card tiles go up: `copies`, or the scatter
    /// pass by `table` or `root` window views (`VICTORY_SCATTER`).
    pub fn sync_mode(&self) -> &'static str {
        match self.scatter.get() {
            None => "copies",
            Some((_, false)) => "scatter (table windows)",
            Some((_, true)) => "scatter (root windows)",
        }
    }

    /// Whether `VICTORY_SCATTER` asked for the scatter pass **in any
    /// spelling**: set to anything but empty or `0` (the harness fails when
    /// it then does not run: a value this core does not know, as `ROOT` or
    /// `1 ` with a space, leaves the pass off with an error line, and a proof
    /// that passed in copies mode would be read as the pass's).
    pub fn scatter_asked() -> bool {
        !matches!(std::env::var("VICTORY_SCATTER").as_deref(), Ok("" | "0"))
    }

    /// Whether `VICTORY_COMPARE` asks for the card-side compare: `1` (off
    /// by default until its harness proofs and a house run have passed).
    ///
    /// shortcut: built and off by default; on, it is a find pass the PM
    /// approved (`find_passes` counts it) and costs 13 ms of card time a
    /// frame at the house against 3 ms for all our passes (ledger:
    /// `Card::compare_asked`; the default is the PM's).
    ///
    /// On by default since 2026-12-03 (the reference configuration, `docs/BASELINE.md`: merge mode
    /// rests on it); `VICTORY_COMPARE=0` turns it off.
    pub fn compare_asked() -> bool {
        !std::env::var("VICTORY_COMPARE").is_ok_and(|v| v.trim() == "0")
    }

    /// How card results come back: `compare` (found on the card, changed
    /// blocks read back) or `whole ranges`.
    pub fn readback_mode(&self) -> &'static str {
        if self.compare.get().is_some() { "compare" } else { "whole ranges" }
    }

    /// Whether the card-side compare runs.
    pub(crate) fn compares(&self) -> bool {
        self.compare.get().is_some()
    }

    /// Binds slots `[from, to)` of the compare's reference (C2,
    /// `memory::bind_reference`): the bound mark reached (`to`, or `from`
    /// when the step could not be bound; `to` with no compare pass).
    pub(crate) fn bind_reference(&self, from: u32, to: u32) -> u32 {
        self.compare.get().map_or(to, |p| p.bind_reference(&self.device, &self.queue, from, to))
    }

    /// Card memory the compare holds beside the mirror (its reference as
    /// bound so far, slot tables and out buffer), in bytes; 0 with the
    /// compare off.
    pub fn compare_card_bytes(&self) -> u64 {
        self.compare.get().map_or(0, |p| p.card_bytes().iter().sum())
    }

    /// The pass whose window views dispatches use.
    fn window_pass(&self) -> Option<&scatter::Pass> {
        self.scatter.get().map(|p| &p.0).or(self.views.get())
    }

    /// Card bytes bound so far (no lock).
    pub fn bound_bytes(&self) -> u64 {
        self.bound.load(Ordering::Relaxed)
    }

    /// The most bytes one readback entry copies: a quarter of the staging,
    /// in whole tiles. A longer written range is split into entries of at
    /// most this (`narrow::read_back`), so any range fits the staging
    /// whatever its size, and one piece does not need all of it free at once.
    pub(crate) fn readback_piece(&self) -> u64 {
        (self.rb_bytes / 4 / TILE * TILE).max(TILE)
    }

    /// An always-on guard refused `what` over `[at, at + len)`: it would pass
    /// its buffer. Counted (`guard_refused`) and said (at most once a second).
    fn refused(&self, what: &'static str, at: u64, len: u64) {
        super::instr::add(super::instr::N::GuardRefused, 1);
        static T: Rare = Rare::new();
        if let Some(n) = T.now() {
            tracing::error!(what, at, len, mirror = self.capacity, ring = RING_BYTES, staging = self.rb_bytes, times = n, "mirror: a range outside its buffer is left out (guard)");
        }
    }

    /// The lists of harvest `epoch` are never sent (it panicked, or nobody
    /// took it): their slots are free at once, and their timestamps, which
    /// still hold an earlier use's values, are not read at a landing.
    pub(crate) fn unsent(&self, epoch: u64) {
        for s in self.slots.lock().unwrap_or_else(|e| e.into_inner()).iter_mut() {
            if s.epoch == epoch {
                s.epoch = 0;
                s.timed = false;
                s.readback = false;
                s.compare = false;
                s.merge = false;
            }
        }
        // (An audit whose list is never sent: its staging goes; its tiles are picked again in time.)
        let mut a = self.audits.lock().unwrap_or_else(|e| e.into_inner());
        a.retain(|(e, at, picks)| {
            if *e == epoch {
                self.readback.lock().unwrap_or_else(|e| e.into_inner()).free(*at, 2 * TILE * picks.len() as u64);
            }
            *e != epoch
        });
    }

    /// Binds the mirror tiles of title range `[at, at + len)` that are not
    /// bound yet (once: never rebound), each unbound run contiguous in one
    /// heap. Their contents go up at the next harvest. False if the range is
    /// not in one region, or the room is used up.
    pub fn bind(&self, at: u64, len: u64) -> bool {
        self.bind_as(at, len, Asker::Other)
    }

    /// [`bind`](Self::bind), the asker named (`asks`: counters only).
    pub(crate) fn bind_as(&self, at: u64, len: u64, who: Asker) -> bool {
        self.bind_many(&[(at, len, who)]) == 1
    }

    /// [`bind`](Self::bind) for many ranges at once, in **one** tile-mapping
    /// call per card heap the runs land in (session 2.1: each call costs
    /// ~0.5 ms on the calling thread, and a burst of calls holds up the next
    /// list). How many of the ranges are bound now (in the order given: a
    /// range past the room, and those after it, are not).
    pub(crate) fn bind_many(&self, ranges: &[(u64, u64, Asker)]) -> usize {
        let spine = super::spine();
        // The unbound runs are found and marked bound under the heaps' lock:
        // two threads binding overlapping ranges must not both bind a tile
        // (that would be a rebind).
        let mut h = self.heaps.lock().unwrap_or_else(|e| e.into_inner());
        // Per heap: (mirror tile, count, heap tile) of each run.
        let mut calls: Vec<(ID3D12Heap, Vec<(u64, u64, u64)>)> = Vec::new();
        let mut done = Vec::new();
        // The runs bound in this call, as title ranges (address, bytes).
        let mut new: Vec<(u64, u64)> = Vec::new();
        let mut claimed = std::collections::HashSet::new();
        let mut bound = 0;
        'ranges: for &(at, len, who) in ranges {
            let Some((_, r)) = spine.dir.lookup(at) else {
                super::asks::asked(who, 0);
                super::asks::refused(who);
                break;
            };
            let r = *r;
            let end = at.saturating_add(len).min(r.end());
            let (m0, m1) = (r.mirror_of(at / TILE * TILE) / TILE, r.mirror_of(end.div_ceil(TILE) * TILE) / TILE);
            super::asks::asked(who, m1.saturating_sub(m0) * TILE);
            // Tiles met already in this batch (overlapping ranges) are not
            // bound twice: the marks come after the calls.
            let mut runs: Vec<(u64, u64)> = Vec::new();
            for (f, n) in spine.dir.unbound_runs(m0, m1) {
                for t in f..f + n {
                    if !claimed.insert(t) {
                        continue;
                    }
                    match runs.last_mut() {
                        Some((g, k)) if *g + *k == t => *k += 1,
                        _ => runs.push((t, 1)),
                    }
                }
            }
            let need: u64 = runs.iter().map(|r| r.1 * TILE).sum();
            if h.bound_bytes + need > self.room {
                static T: Rare = Rare::new();
                if let Some(n) = T.now() {
                    tracing::warn!(need, bound = h.bound_bytes, room = self.room, times = n, "mirror: room used up, range not bound");
                }
                super::asks::refused(who);
                break 'ranges;
            }
            for (first, count) in runs {
                let fits = h.list.last().is_some_and(|(_, tiles)| h.next + count <= *tiles);
                if !fits {
                    let tiles = count.max(HEAP_TILES);
                    let mut heap: Option<ID3D12Heap> = None;
                    // SAFETY: valid description; out pointer.
                    let made = unsafe {
                        self.device.CreateHeap(
                            &D3D12_HEAP_DESC {
                                SizeInBytes: tiles * TILE,
                                Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                                Alignment: TILE,
                                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
                            },
                            &mut heap,
                        )
                    };
                    let Some(heap) = made.ok().and(heap) else {
                        super::asks::refused(who);
                        tracing::warn!(tiles, "mirror: card heap not made");
                        // The runs of this range met so far are bound: their
                        // contents must go up too.
                        done.push((at / TILE * TILE, end.div_ceil(TILE) * TILE));
                        break 'ranges;
                    };
                    h.list.push((heap, tiles));
                    h.next = 0;
                }
                let (heap, _) = h.list.last().expect("a heap is there").clone();
                let start = h.next;
                h.next += count;
                h.bound_bytes += count * TILE;
                super::asks::bound(who, count * TILE, r.kind == super::directory::RegionKind::Pool);
                new.push((r.start + (first * TILE - r.mirror), count * TILE));
                match calls.last_mut() {
                    Some((last, rs)) if *last == heap => rs.push((first, count, start)),
                    _ => calls.push((heap, vec![(first, count, start)])),
                }
            }
            done.push((at / TILE * TILE, end.div_ceil(TILE) * TILE));
            bound += 1;
        }
        for (heap, runs) in &calls {
            let coords: Vec<D3D12_TILED_RESOURCE_COORDINATE> =
                runs.iter().map(|&(f, _, _)| D3D12_TILED_RESOURCE_COORDINATE { X: f as u32, Y: 0, Z: 0, Subresource: 0 }).collect();
            let sizes: Vec<D3D12_TILE_REGION_SIZE> =
                runs.iter().map(|&(_, n, _)| D3D12_TILE_REGION_SIZE { NumTiles: n as u32, ..Default::default() }).collect();
            let flags = vec![D3D12_TILE_RANGE_FLAG_NONE; runs.len()];
            let starts: Vec<u32> = runs.iter().map(|&(_, _, s)| s as u32).collect();
            let counts: Vec<u32> = runs.iter().map(|&(_, n, _)| n as u32).collect();
            // SAFETY: as many regions as ranges, living through the call.
            unsafe {
                self.queue.UpdateTileMappings(
                    &self.mirror,
                    runs.len() as u32,
                    Some(coords.as_ptr()),
                    Some(sizes.as_ptr()),
                    heap,
                    runs.len() as u32,
                    Some(flags.as_ptr()),
                    Some(starts.as_ptr()),
                    Some(counts.as_ptr()),
                    D3D12_TILE_MAPPING_FLAG_NONE,
                );
            }
            for &(f, n, _) in runs {
                spine.dir.bind_mark(f, n);
            }
        }
        BIND_CALLS.fetch_add(calls.len() as u64, Ordering::Relaxed);
        self.bound.store(h.bound_bytes, Ordering::Relaxed);
        // What the title holds there goes up at the next harvest: every tile
        // of the ranges, bound before or not (today), or only the tiles bound
        // in this call (`VICTORY_BIND_FORCE_NEW=1`; 2.8b, off by default).
        // Still under the heaps' lock: with the switch, a second binder of a
        // tile forces nothing for it, so it must not be able to see the tile
        // bound and return before the first binder's force is in (a harvest
        // between the two would gate the second one's batch with the tile
        // not sent). Lock order: heaps, then the forced set or the physical
        // pages; nothing takes the heaps' lock under either (`bound_bytes`
        // takes none).
        spine.bound_now(&done, &new, force_new_only());
        drop(h);
        bound
    }

    fn slot(&self, epoch: u64) -> R<usize> {
        let landed = self.landed.load(Ordering::Acquire);
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = slots.iter().position(|s| s.epoch == 0 || (s.epoch <= landed && !s.timed)) {
            slots[i].epoch = epoch;
            return Ok(i);
        }
        if slots.len() >= LISTS {
            return Err("every sync list is in flight".into());
        }
        // SAFETY: valid arguments; out objects.
        let alloc: ID3D12CommandAllocator =
            unsafe { self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.map_err(err)?;
        // SAFETY: as above.
        let list: ID3D12GraphicsCommandList =
            unsafe { self.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }.map_err(err)?;
        // SAFETY: open after creation; closed until used.
        unsafe { list.Close() }.map_err(err)?;
        slots.push(Slot { alloc, list, epoch, timed: false, readback: false, compare: false, merge: false });
        Ok(slots.len() - 1)
    }

    /// Records harvest `epoch`'s copies (ring → mirror) and scatter records
    /// (`pieces`: one dispatch a window, reading its records from the ring)
    /// as one host list, timed. None when there is nothing. Order: the
    /// opening barrier, the copies, a barrier, the dispatches, the closing
    /// barrier (a record may store into a dword a copy wrote; dispatches for
    /// different windows share no dword). Four timestamps: before the
    /// opening barrier, after it (the card has drained the work before the
    /// list by then: the time between the two is "drain", not ours), after
    /// the barrier behind the copies (the copies' end, the scatter's start),
    /// and after the closing barrier.
    ///
    /// `refs`: the copies into the compare's reference and its slot tables
    /// (ring → `R` / tables), recorded with the mirror's copies and so ahead
    /// of the dispatches, whose records find their tile's slot in the tables.
    ///
    /// Merge mode (`harvest::merge`): `acks` (one dispatch, into `R`) and `merges` (one dispatch a window,
    /// each entry a 4 KiB part read from the ring) run behind the copies and ahead of the scatter records:
    /// the acks, a barrier on `R`, the merges. Two more timestamps: after the acks, after the merges.
    pub(crate) fn record_sync(
        &self,
        epoch: u64,
        copies: &[SyncCopy],
        pieces: &[ScatterPiece],
        refs: &[RefCopy],
        merges: &[ScatterPiece],
        acks: Option<AckPiece>,
    ) -> R<Option<ID3D12GraphicsCommandList>> {
        if copies.is_empty() && pieces.is_empty() && refs.is_empty() && merges.is_empty() && acks.is_none() {
            return Ok(None);
        }
        let merging = !merges.is_empty() || acks.is_some();
        if merging && !self.compare.get().is_some_and(|c| c.merges()) {
            // (The harvest makes them only once merge mode is set.)
            return Err("merges or acks with no merge pass".into());
        }
        let reference = match (refs.is_empty(), self.compare.get()) {
            (true, _) => None,
            (false, Some(c)) => Some(c),
            // (The harvest makes them only once the compare is set.)
            (false, None) => return Err("reference copies with no compare pass".into()),
        };
        let pass = match (pieces.is_empty(), self.scatter.get()) {
            (true, _) => None,
            (false, Some(p)) => Some(p),
            // (The harvest makes records only once the pass is set.)
            (false, None) => return Err("scatter records with no scatter pass".into()),
        };
        let mut rec = self.open(epoch)?;
        let (i, list) = (rec.i, rec.list.clone());
        // The compare's reference `R` and its slot tables are part of this
        // list whenever it copies into them (`refs`) or dispatches records
        // (with the compare made, the scatter's shader reads the tables and
        // loads and stores `R`): then every barrier of the list names them
        // beside the mirror, in the same call, each with the access it goes
        // to. Copies into both, then the shader's reads and stores, then
        // all later work (the next compare's dispatches among it).
        let beside = self.compare.get().filter(|_| !refs.is_empty() || !pieces.is_empty() || merging);
        type Access = (D3D12_BARRIER_ACCESS, D3D12_BARRIER_ACCESS);
        let group = |sync: (D3D12_BARRIER_SYNC, D3D12_BARRIER_SYNC), mirror: Access, tables: Access, twin: Access| -> R<()> {
            match beside {
                Some(c) => barriers(&list, &[(&self.mirror, sync, mirror), (c.tables(), sync, tables), (c.reference(), sync, twin)]),
                None => barrier(&list, &self.mirror, sync, mirror),
            }
        };
        const COMMON: D3D12_BARRIER_ACCESS = D3D12_BARRIER_ACCESS_COMMON;
        const DEST: D3D12_BARRIER_ACCESS = D3D12_BARRIER_ACCESS_COPY_DEST;
        const STORES: D3D12_BARRIER_ACCESS = D3D12_BARRIER_ACCESS_UNORDERED_ACCESS;
        const READS: D3D12_BARRIER_ACCESS = D3D12_BARRIER_ACCESS_SHADER_RESOURCE;
        // Merge mode: a slot filled whole by this list is a base set with no landing: its marks go.
        if let Some(cmp) = reference.filter(|c| c.merges()) {
            cmp.clear_marks(&list, refs.iter().filter(|c| !c.table && c.len == TILE && c.at.is_multiple_of(TILE)).map(|c| (c.at / TILE) as u32))?;
        }
        // All earlier work, then the copies (the mirror's: `before_copy`).
        group((D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_SYNC_COPY), (COMMON, COPY_ACCESS), (COMMON, DEST), (COMMON, DEST))?;
        // SAFETY: an open list; the heap holds the slot's stamps.
        unsafe { list.EndQuery(&self.ts_heap, D3D12_QUERY_TYPE_TIMESTAMP, (STAMPS * i) as u32 + 1) };
        for c in copies {
            // (Guard: a copy that would pass the mirror or the ring is left out.)
            if !super::inside(c.mirror, c.len, self.capacity) || !super::inside(c.ring, c.len, RING_BYTES) {
                self.refused("sync copy", c.mirror, c.len);
                continue;
            }
            // SAFETY: ranges inside both buffers (checked above).
            unsafe { list.CopyBufferRegion(&self.mirror, c.mirror, &self.ring_res, c.ring, c.len) };
        }
        if let Some(cmp) = reference {
            for c in refs {
                // (Guard: a copy that would pass the reference, its tables or the ring.)
                if !cmp.inside(c.table, c.at, c.len) || !super::inside(c.ring, c.len, RING_BYTES) {
                    self.refused("reference copy", c.at, c.len);
                    continue;
                }
                // SAFETY: ranges inside both buffers (checked above).
                unsafe { list.CopyBufferRegion(if c.table { cmp.tables() } else { cmp.reference() }, c.at, &self.ring_res, c.ring, c.len) };
            }
        }
        // Merge mode: the acks and the merges need the windows' table views (the scatter pass's, or
        // the pass made for the compare's views).
        let pass = match (pass, merging) {
            (None, true) => Some((self.window_pass().ok_or("merges with no window views")?, false)),
            (Some((p, root)), _) => Some((p, *root)),
            (None, false) => None,
        };
        match pass {
            None => {
                // The copies, then all later work (the mirror's: `after_copy`).
                group((D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_SYNC_ALL), (COPY_ACCESS, COMMON), (DEST, COMMON), (DEST, COMMON))?;
                // SAFETY: an open list; the heap holds the slot's stamps.
                unsafe { list.EndQuery(&self.ts_heap, D3D12_QUERY_TYPE_TIMESTAMP, (STAMPS * i) as u32 + 2) };
            }
            Some((pass, root)) => {
                // The copies, then the stores (the mirror's:
                // `scatter::Pass::after_copies`): the shader reads the
                // tables the copies wrote, and loads and stores `R` over
                // what the copies put there.
                group((D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_SYNC_COMPUTE_SHADING), (COPY_ACCESS, STORES), (DEST, READS), (DEST, STORES))?;
                // SAFETY: as above.
                unsafe { list.EndQuery(&self.ts_heap, D3D12_QUERY_TYPE_TIMESTAMP, (STAMPS * i) as u32 + 2) };
                if let (true, Some(cmp)) = (merging, self.compare.get()) {
                    let more = (STAMPS * LISTS + MORE_STAMPS * i) as u32;
                    // The acks first: the base is told what landed before the merges compare with it.
                    if let Some(a) = acks {
                        // (Guard: records read past the ring.)
                        if !super::inside(a.ring, u64::from(a.count) * super::harvest::ACK_BYTES, RING_BYTES) {
                            self.refused("ack piece", a.ring, u64::from(a.count) * super::harvest::ACK_BYTES);
                        } else {
                            cmp.record_acks(&list, pass, self.ring_address(a.ring), a.count)?;
                            if !merges.is_empty() {
                                cmp.between_acks_and_merges(&list)?;
                            }
                        }
                    }
                    // SAFETY: as above.
                    unsafe { list.EndQuery(&self.ts_heap, D3D12_QUERY_TYPE_TIMESTAMP, more) };
                    for m in merges {
                        // (Guard: entries read past the ring, or a window past the mirror. The entries'
                        // own ring offsets were checked by whoever made them: `merge::entry`.)
                        if !super::inside(m.ring, u64::from(m.count) * 16, RING_BYTES) || m.window >= self.capacity {
                            self.refused("merge piece", m.window, u64::from(m.count) * 16);
                            continue;
                        }
                        cmp.record_merge(&list, pass, m.window, self.ring_address(m.ring), self.ring_address(0), m.count)?;
                    }
                    // SAFETY: as above.
                    unsafe {
                        list.EndQuery(&self.ts_heap, D3D12_QUERY_TYPE_TIMESTAMP, more + 1);
                        list.ResolveQueryData(&self.ts_heap, D3D12_QUERY_TYPE_TIMESTAMP, more, MORE_STAMPS as u32, &self.ts_res, (8 * (STAMPS * LISTS + MORE_STAMPS * i)) as u64);
                    }
                }
                for p in pieces {
                    // (Guard: records read past the ring, or a window past the mirror.)
                    if !super::inside(p.ring, u64::from(p.count) * scatter::RECORD_BYTES, RING_BYTES) || p.window >= self.capacity {
                        self.refused("scatter piece", p.window, u64::from(p.count) * scatter::RECORD_BYTES);
                        continue;
                    }
                    let target = if root { scatter::Target::RootWindow(p.window) } else { scatter::Target::Window(p.window) };
                    pass.record_to(&list, target, self.ring_address(p.ring), p.count);
                }
                // The stores, then all later work (the mirror's: `scatter::Pass::after`).
                group((D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_SYNC_ALL), (STORES, COMMON), (READS, COMMON), (STORES, COMMON))?;
            }
        }
        // SAFETY: as above.
        unsafe {
            self.stamp_end(&list, i);
            list.Close().map_err(err)?;
        }
        {
            let mut s = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            s[i].timed = true;
            s[i].merge = merging;
        }
        rec.done = true;
        Ok(Some(list))
    }

    /// Takes a list slot for harvest `epoch` and opens its list, with the
    /// first timestamp recorded. Until the caller sets `done`, a drop (an
    /// error return or a panic while recording) closes the list and frees
    /// the slot ([`Recording`]).
    fn open(&self, epoch: u64) -> R<Recording<'_>> {
        let i = self.slot(epoch)?;
        let (alloc, list) = {
            let s = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            (s[i].alloc.clone(), s[i].list.clone())
        };
        let rec = Recording { card: self, i, list, done: false };
        // SAFETY: the slot's last use has landed, was never sent, or it is new.
        unsafe {
            alloc.Reset().map_err(err)?;
            rec.list.Reset(&alloc, None).map_err(err)?;
            rec.list.EndQuery(&self.ts_heap, D3D12_QUERY_TYPE_TIMESTAMP, (STAMPS * i) as u32);
        }
        Ok(rec)
    }

    /// Records the readback of written entries `entries` as one host list
    /// for harvest `epoch` (2.8's narrow readback: the first card work of
    /// the harvest): a whole copy mirror → staging for each plain entry,
    /// and for the entry that is a compare set (at most one a harvest) the
    /// compare's dispatches and the copy of its out buffer to staging,
    /// ahead of the whole copies. How each entry's copy went: one
    /// with no staging room now gets none and is carried by the caller
    /// (`NoRoom`); one whose range is not one wholly bound piece of the
    /// mirror cannot be read back at all (`Lost`). `Err`: no list (the
    /// caller releases the entries, and their staging with them).
    ///
    /// `audit`: merge mode's audit (`harvest::merge::Audit`): the mirror tile and the base slot of each
    /// picked tile are copied to staging by the same list, behind everything else in it, and handed to
    /// the spine when the harvest lands ([`landed`](Self::landed)). No staging room: no audit this time.
    pub(crate) fn record_readbacks(
        &self,
        epoch: u64,
        entries: &[super::ReadbackIndex],
        audit: &[super::harvest::AuditPick],
    ) -> R<(Option<ID3D12GraphicsCommandList>, Vec<super::narrow::Copied>)> {
        use super::narrow::Copied;
        /// The audit's staging, given back unless its list is recorded.
        struct Room<'a>(&'a Card, u64, u64, bool);
        impl Drop for Room<'_> {
            fn drop(&mut self) {
                if !self.3 {
                    self.0.readback.lock().unwrap_or_else(|e| e.into_inner()).free(self.1, self.2);
                }
            }
        }
        // (The scope check's picks have no slot: their mirror tile alone is copied.)
        let mirror_only = |p: &super::harvest::AuditPick| p.slot == super::harvest::AuditPick::MIRROR_ONLY;
        let audit: Vec<super::harvest::AuditPick> = audit
            .iter()
            .copied()
            .filter(|p| super::inside(p.mirror, TILE, self.capacity) && (mirror_only(p) || self.compare.get().is_some_and(|c| c.inside(false, u64::from(p.slot) * TILE, TILE))))
            .collect();
        let audit_len = 2 * TILE * audit.len() as u64;
        let mut audit_room = if audit.is_empty() {
            None
        } else {
            self.readback.lock().unwrap_or_else(|e| e.into_inner()).alloc(audit_len).filter(|&at| super::inside(at, audit_len, self.rb_bytes)).map(|at| Room(self, at, audit_len, false))
        };
        let mut plan = Vec::new();
        let mut got = vec![Copied::Lost; entries.len()];
        // The compare of this harvest, if an entry is its set: the set, its
        // out buffer's place in staging, its entries' place in the ring.
        let mut compared: Option<(std::sync::Arc<compare::Set>, u64, u64)> = None;
        for (k, &index) in entries.iter().enumerate() {
            let Some(e) = super::readback::entry(index) else { continue };
            if let Some(set) = super::readback::set_of(index) {
                // No room now (ring, staging), or no pass: carried.
                got[k] = Copied::NoRoom;
                if self.compare.get().is_none() || self.window_pass().is_none() || compared.is_some() || set.is_empty() {
                    continue;
                }
                let wire = compare::as_bytes(&set.entries);
                // (Ring bytes taken before this harvest's own diff: they are
                // closed with it and come back when it lands.)
                let Some(ring_at) = self.ring.lock().unwrap_or_else(|e| e.into_inner()).alloc(wire.len() as u64) else { continue };
                let Some(at) =
                    super::readback::staging_of(index, || self.readback.lock().unwrap_or_else(|e| e.into_inner()).alloc(e.len))
                else {
                    continue;
                };
                // (Guard: staging past the staging buffer, entries past the ring.)
                if !super::inside(at, e.len, self.rb_bytes) || !super::inside(ring_at, wire.len() as u64, RING_BYTES) || e.len != set.out_len() {
                    self.refused("compare staging", at, e.len);
                    continue;
                }
                // SAFETY: inside the mapped ring; the piece was handed out to this call alone.
                unsafe { std::ptr::copy_nonoverlapping(wire.as_ptr(), (self.ring_ptr + ring_at as usize) as *mut u8, wire.len()) };
                compared = Some((set, at, ring_at));
                got[k] = Copied::Yes;
                continue;
            }
            let Some((m, _)) = super::spine().dir.locate(e.address, e.len) else { continue };
            // (Guard: a mirror range past the mirror cannot be read: lost.)
            if !super::inside(m, e.len, self.capacity) {
                self.refused("readback source", m, e.len);
                continue;
            }
            let Some(at) =
                super::readback::staging_of(index, || self.readback.lock().unwrap_or_else(|e| e.into_inner()).alloc(e.len))
            else {
                got[k] = Copied::NoRoom;
                continue;
            };
            // (Guard: staging past the staging buffer: not copied, carried.)
            if !super::inside(at, e.len, self.rb_bytes) {
                self.refused("readback staging", at, e.len);
                got[k] = Copied::NoRoom;
                continue;
            }
            plan.push((at, m, e.len));
            got[k] = Copied::Yes;
        }
        if plan.is_empty() && compared.is_none() && audit_room.is_none() {
            return Ok((None, got));
        }
        let mut rec = self.open(epoch)?;
        let (i, list) = (rec.i, rec.list.clone());
        let stamp = |n: usize| {
            // SAFETY: an open list; the heap holds the slot's stamps.
            unsafe { list.EndQuery(&self.ts_heap, D3D12_QUERY_TYPE_TIMESTAMP, (STAMPS * i + n) as u32) };
        };
        // The audit's copies, where the mirror is a copy source: its tiles, then (between barriers of
        // its own: `R` is at rest in every list here by then) their base slots.
        let audit_copies = |list: &ID3D12GraphicsCommandList| -> R<()> {
            let Some(room) = &audit_room else { return Ok(()) };
            for (k, p) in audit.iter().enumerate() {
                // SAFETY: ranges inside both buffers (checked where the picks were taken in).
                unsafe { list.CopyBufferRegion(&self.rb_res, room.1 + 2 * k as u64 * TILE, &self.mirror, p.mirror, TILE) };
            }
            let Some(cmp) = self.compare.get().filter(|_| audit.iter().any(|p| !mirror_only(p))) else { return Ok(()) };
            before_copy(list, cmp.reference())?;
            for (k, p) in audit.iter().enumerate().filter(|(_, p)| !mirror_only(p)) {
                // SAFETY: as above; a slot inside `R`.
                unsafe { list.CopyBufferRegion(&self.rb_res, room.1 + (2 * k as u64 + 1) * TILE, cmp.reference(), u64::from(p.slot) * TILE, TILE) };
            }
            after_copy(list, cmp.reference())
        };
        match (&compared, self.compare.get(), self.window_pass()) {
            (Some((set, at, ring_at)), Some(cmp), Some(views)) if set.pairs => {
                // Merge mode: the find, as a compare: [stamp] its dispatches, a barrier, [stamp] its out
                // buffer (the cap's worth of pairs) and the whole ranges to staging, the closing barrier.
                cmp.find_before(&list)?;
                stamp(1);
                cmp.record_find(&list, views, self.ring_address(*ring_at), set)?;
                cmp.find_after(&list)?;
                stamp(2);
                cmp.copy_out_len(&list, &self.rb_res, *at, set.out_len());
                for (at, m, len) in plan {
                    // SAFETY: ranges inside both buffers.
                    unsafe { list.CopyBufferRegion(&self.rb_res, at, &self.mirror, m, len) };
                }
                audit_copies(&list)?;
                cmp.after(&list)?;
            }
            (Some((set, at, ring_at)), Some(cmp), Some(views)) => {
                // All earlier work, the counter zeroed, [stamp] the compares
                // (one dispatch a window), a barrier, [stamp] the out buffer
                // and the whole ranges to staging, the closing barrier. The
                // barriers name the out buffer, the mirror (read by the
                // dispatches, then by the whole ranges' copies) and `R`,
                // each as it is used (`compare::Pass::before`).
                cmp.before(&list)?;
                stamp(1);
                // shortcut: a set the pass refuses (a guard) fails the
                // whole list, so the harvest's whole-range entries are
                // carried with it, at every harvest while it lasts (ledger:
                // guards).
                cmp.record(&list, views, self.ring_address(*ring_at), set)?;
                cmp.after_compares(&list)?;
                stamp(2);
                cmp.copy_out(&list, &self.rb_res, *at, set.cap);
                for (at, m, len) in plan {
                    // SAFETY: ranges inside both buffers.
                    unsafe { list.CopyBufferRegion(&self.rb_res, at, &self.mirror, m, len) };
                }
                audit_copies(&list)?;
                cmp.after(&list)?;
            }
            _ => {
                before_copy(&list, &self.mirror)?;
                stamp(1);
                for (at, m, len) in plan {
                    // SAFETY: ranges inside both buffers.
                    unsafe { list.CopyBufferRegion(&self.rb_res, at, &self.mirror, m, len) };
                }
                audit_copies(&list)?;
                after_copy(&list, &self.mirror)?;
                stamp(2);
            }
        }
        // SAFETY: recorded above.
        unsafe {
            self.stamp_end(&list, i);
            list.Close()
        }
        .map_err(err)?;
        {
            // Timed like a sync list (2.8b): read at the landing of `epoch`.
            let mut s = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            s[i].timed = true;
            s[i].readback = true;
            s[i].compare = compared.is_some();
        }
        rec.done = true;
        if let Some(room) = audit_room.as_mut() {
            room.3 = true;
            self.audits.lock().unwrap_or_else(|e| e.into_inner()).push((epoch, room.1, audit));
        }
        Ok((Some(list), got))
    }

    /// The last timestamp of list slot `i` and the resolve of its four.
    ///
    /// # Safety
    /// `list` is the slot's open list.
    unsafe fn stamp_end(&self, list: &ID3D12GraphicsCommandList, i: usize) {
        // SAFETY: the caller's; the heap and the buffer hold the slot's stamps.
        unsafe {
            list.EndQuery(&self.ts_heap, D3D12_QUERY_TYPE_TIMESTAMP, (STAMPS * i) as u32 + 3);
            list.ResolveQueryData(
                &self.ts_heap,
                D3D12_QUERY_TYPE_TIMESTAMP,
                (STAMPS * i) as u32,
                STAMPS as u32,
                &self.ts_res,
                (8 * STAMPS * i) as u64,
            );
        }
    }

    /// Batches up to harvest `epoch` have landed (the line, after their host
    /// fence): ring space and the lists come back, and their card time is
    /// counted: a sync list's copies `PageCopyNs` and its scatter pass
    /// `ScatterNs`, a readback list's compare `CompareNs` and its copies to
    /// staging `ReadbackCardNs`, all four `CardNs` (our own passes); the
    /// time the card
    /// took to reach the end of each one's opening barrier (the work before
    /// it draining) `SyncDrainNs` / `ReadbackDrainNs`, in no budget.
    pub fn landed(&self, epoch: u64) {
        use crate::budget::{Counter, add};
        self.landed.fetch_max(epoch, Ordering::AcqRel);
        self.ring.lock().unwrap_or_else(|e| e.into_inner()).landed(epoch);
        // Merge mode's audits whose list ran: their copies go to the spine, which checks them at its
        // next harvest.
        let arrived: Vec<(u64, u64, Vec<super::harvest::AuditPick>)> = {
            let mut a = self.audits.lock().unwrap_or_else(|e| e.into_inner());
            let (done, keep) = std::mem::take(&mut *a).into_iter().partition(|(e, _, _)| *e <= epoch);
            *a = keep;
            done
        };
        for (_, at, picks) in arrived {
            let copies = picks
                .iter()
                .enumerate()
                .map(|(k, &pick)| {
                    let m = self.staging(at + 2 * k as u64 * TILE, TILE);
                    let b = self.staging(at + (2 * k as u64 + 1) * TILE, TILE);
                    super::harvest::AuditCopy { pick, mirror: m.into(), base: b.into() }
                })
                .collect();
            super::spine().audit_arrived(copies);
            self.readback.lock().unwrap_or_else(|e| e.into_inner()).free(at, 2 * TILE * picks.len() as u64);
        }
        // (sync copies, sync drain, readback, readback drain, scatter) in ticks.
        // Only lists that were sent are read: a slot is timed once its list
        // is recorded, and un-timed when its harvest is abandoned (`unsent`)
        // or its recording fails (`Recording`). With no list landed, every
        // sum is 0.
        let mut ticks = [0u64; 5];
        // (the compares) in ticks.
        let mut compare_ticks = 0u64;
        // (merge mode: the acks, the merges) in ticks.
        let mut merge_ticks = [0u64; 2];
        for (i, s) in self.slots.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().enumerate() {
            if s.timed && s.epoch != 0 && s.epoch <= epoch {
                let at = self.ts_ptr + 8 * STAMPS * i;
                // SAFETY: mapped readback memory of 32 bytes a slot, written by the card before the fence.
                let stamps =
                    unsafe { [*(at as *const u64), *((at + 8) as *const u64), *((at + 16) as *const u64), *((at + 24) as *const u64)] };
                if s.compare {
                    // A readback list with a compare: the compare, its
                    // copies to staging (readback copies), the drain.
                    let [compare, copies, drain] = super::instr::compare_ticks(stamps);
                    compare_ticks += compare;
                    ticks[2] += copies;
                    ticks[3] += drain;
                } else {
                    let mut t = super::instr::list_ticks(stamps, s.readback);
                    if s.merge {
                        // A sync list with acks or merges: from the barrier behind the copies, the acks
                        // (to the first of its two more stamps), the merges (to the second), then the
                        // scatter records.
                        let at = self.ts_ptr + 8 * (STAMPS * LISTS + MORE_STAMPS * i);
                        // SAFETY: mapped readback memory, 16 bytes a slot behind the lists' four stamps.
                        let (a, b) = unsafe { (*(at as *const u64), *((at + 8) as *const u64)) };
                        if t[4] != 0 && stamps[2] <= a && a <= b && b <= stamps[3] {
                            merge_ticks[0] += a - stamps[2];
                            merge_ticks[1] += b - a;
                            t[4] = stamps[3] - b;
                        }
                    }
                    for (sum, t) in ticks.iter_mut().zip(t) {
                        *sum += t;
                    }
                }
                s.timed = false;
                s.readback = false;
                s.compare = false;
                s.merge = false;
            }
        }
        let ns = ticks.map(|t| t.saturating_mul(1_000_000_000) / self.ts_frequency);
        add(Counter::PageCopyNs, ns[0]);
        add(Counter::SyncDrainNs, ns[1]);
        add(Counter::ReadbackCardNs, ns[2]);
        add(Counter::ReadbackDrainNs, ns[3]);
        add(Counter::ScatterNs, ns[4]);
        // `card_ms`: all of our own passes, and nothing else.
        let compare_ns = compare_ticks.saturating_mul(1_000_000_000) / self.ts_frequency;
        add(Counter::CompareNs, compare_ns);
        let [ack_ns, merge_ns] = merge_ticks.map(|t| t.saturating_mul(1_000_000_000) / self.ts_frequency);
        add(Counter::AckNs, ack_ns);
        add(Counter::MergeNs, merge_ns);
        add(Counter::CardNs, super::instr::own_card(&ns) + compare_ns + ack_ns + merge_ns);
    }

    /// A title buffer copy of `len` bytes, `src` → `dst` (title addresses),
    /// recorded at its place in `list`. Mirror to mirror when both are
    /// mirrored (the destination's tiles count as card-written from now on,
    /// and the destination is read back: digest section 17); else a readback
    /// list entry the landing finishes.
    pub fn record_copy(&self, list: &ID3D12GraphicsCommandList, dst: u64, src: u64, len: u64) -> R<CopyRoute> {
        let spine = super::spine();
        let d = spine.dir.locate(dst, len);
        let mut s = spine.dir.locate(src, len);
        if d.is_some() && s.is_none() && self.bind_as(src, len, Asker::CopySrc) {
            // Bound now: its contents go up with this batch's harvest (asked
            // after translation), ahead of the copy.
            s = spine.dir.locate(src, len);
        }
        // (Guard: a copy that would pass the mirror is refused, loudly.)
        for (m, _) in d.iter().chain(s.iter()) {
            if !super::inside(*m, len, self.capacity) {
                self.refused("title copy", *m, len);
                return Err("a title copy outside the mirror".into());
            }
        }
        match (d, s) {
            (Some((dm, _)), Some((sm, _))) => self.copy_on_card(list, dst, dm, sm, len),
            (None, Some((sm, _))) => {
                // Staging of its own for as long as the translation lives (a
                // list submitted again copies to the same place each time).
                let room = self.readback.lock().unwrap_or_else(|e| e.into_inner()).alloc(len);
                let Some(at) = room else {
                    // No staging room now (2.8b review 2: the copy was
                    // dropped here, on the card and in title memory, and
                    // with the harvests filling the staging and carrying
                    // the rest that is an ordinary state). The destination
                    // is bound instead, so that the copy runs on the card
                    // and its result comes back through the harvest's
                    // readback, which waits for room (`copy_on_card`). Its
                    // tiles go up with this batch's harvest, ahead of the
                    // copy, as a source bound above does.
                    use super::instr::{N, add};
                    if self.bind_as(dst, len, Asker::CopyDst)
                        && let Some((dm, _)) = spine.dir.locate(dst, len)
                        && super::inside(dm, len, self.capacity)
                    {
                        add(N::CopyBoundDest, 1);
                        return self.copy_on_card(list, dst, dm, sm, len);
                    }
                    // The destination cannot be bound (no region there, or
                    // the mirror's room is used up): a CPU copy at the
                    // landing, from title memory, as when neither side is
                    // mirrored. shortcut: exact unless the card wrote the
                    // source and those results have not landed by then
                    // (ledger: `record_copy`); said loudly.
                    add(N::CopyCpuFallback, 1);
                    add(N::CopyCpuFallbackBytes, len);
                    static T: Rare = Rare::new();
                    if let Some(n) = T.now() {
                        let card_written = spine.card_written(src, len);
                        tracing::error!(
                            len,
                            card_written,
                            times = n,
                            "readback staging full and the destination cannot be bound: a title copy from mirrored memory is made by the CPU at the landing (card results in its source that have not landed by then are missed)"
                        );
                    }
                    return super::readback::copy_entry(dst, len, super::readback::From::Title(src)).map(CopyRoute::Cpu).ok_or_else(|| "readback list full".into());
                };
                if !super::inside(at, len, self.rb_bytes) {
                    self.refused("title copy staging", at, len);
                    return Err("a title copy outside the staging".into());
                }
                before_copy(list, &self.mirror)?;
                // SAFETY: ranges inside both buffers.
                unsafe { list.CopyBufferRegion(&self.rb_res, at, &self.mirror, sm, len) };
                after_copy(list, &self.mirror)?;
                match super::readback::copy_entry(dst, len, super::readback::From::Staging(at)) {
                    Some(i) => Ok(CopyRoute::Readback(i)),
                    None => {
                        // (The copy into staging is recorded but nothing lands it.)
                        self.readback.lock().unwrap_or_else(|e| e.into_inner()).free(at, len);
                        Err("readback list full".into())
                    }
                }
            }
            (_, None) => super::readback::copy_entry(dst, len, super::readback::From::Title(src))
                .map(CopyRoute::Cpu)
                .ok_or_else(|| "readback list full".into()),
        }
    }

    /// A title copy with both sides mirrored: mirror to mirror at its place
    /// in `list` (`dm`, `sm`: the mirror offsets). The destination is told
    /// card-written, and read back right after the copy by an entry of its
    /// own when there is one to be had ([`CopyRoute::Card`]).
    ///
    /// **No staging room, or no entry left, for that readback: the copy is
    /// made all the same** ([`CopyRoute::Carried`]; before 2.8b's second
    /// review it was refused, and the title's copy then happened neither on
    /// the card nor in title memory). Its destination is one of the piece's
    /// written ranges like any card write (the translation adds every
    /// card-route copy's), so the next harvest's readback reads it back and
    /// carries it for as long as the staging is full (`narrow::read_back`):
    /// the result reaches title memory that much later, and is not lost.
    fn copy_on_card(&self, list: &ID3D12GraphicsCommandList, dst: u64, dm: u64, sm: u64, len: u64) -> R<CopyRoute> {
        self.onto_mirror(list, dst, len, || {
            // SAFETY: ranges inside the mirror (located).
            unsafe { list.CopyBufferRegion(&self.mirror, dm, &self.mirror, sm, len) };
        })
    }

    /// A card write into the mirror's `[dst, dst + len)` (title addresses)
    /// that `copy` records between the mirror's copy barriers, taken as a
    /// card-route title copy is ([`Self::copy_on_card`]): the range is told
    /// card-written and read back right after the write by a written entry
    /// of its own when there is one to be had ([`CopyRoute::Card`]), else
    /// it comes back with the harvest's readback ([`CopyRoute::Carried`]).
    fn onto_mirror(&self, list: &ID3D12GraphicsCommandList, dst: u64, len: u64, copy: impl FnOnce()) -> R<CopyRoute> {
        let spine = super::spine();
        // Merge mode (`harvest::merge`): no readback of its own. A whole entry lands against "last
        // sent", which a base tile does not keep; the destination is one of the piece's written ranges,
        // so the harvest's find brings the result (before the batch's signals: the landing's hold).
        let merging = spine.merges();
        let index = (!merging).then(|| super::readback::written(dst, len)).flatten().and_then(|index| {
            let room = super::readback::staging_of(index, || self.readback.lock().unwrap_or_else(|e| e.into_inner()).alloc(len));
            if room.is_none() {
                super::readback::release(index);
            }
            room.map(|_| index)
        });
        if index.is_none() && !merging {
            use super::instr::{N, add};
            add(N::CopyCarried, 1);
            add(N::CopyCarriedBytes, len);
            static T: Rare = Rare::new();
            if let Some(n) = T.now() {
                tracing::warn!(len, times = n, "readback staging full (or no entry left): a card-side copy goes without a readback of its own; the harvest's readback brings its result back when there is room");
            }
        }
        spine.card_writes(dst, len);
        let recorded = (|| {
            before_copy(list, &self.mirror)?;
            copy();
            after_copy(list, &self.mirror)?;
            match index {
                Some(index) => self.record_readback(list, index),
                None => Ok(()),
            }
        })();
        if let Err(e) = recorded {
            // Nothing of this copy reaches the card in a usable list:
            // the entry goes, and the destination is not left marked
            // card-written with no readback ("last sent" taken again).
            if let Some(index) = index {
                super::readback::release(index);
            }
            // forget_sent: the caller's list may hold the copy into
            // these tiles (the failure can come after it) with no
            // readback behind it, and still run. Its results would
            // never reach "last sent": unknowable, so the tiles go
            // up whole from title memory at their next harvest (a
            // card tile with no "last sent" does) and it is taken
            // again.
            spine.forget_sent(dst, len, super::instr::Src::CopyFailed);
            return Err(e);
        }
        Ok(index.map_or(CopyRoute::Carried, CopyRoute::Card))
    }

    /// C5: a copy from a texture into title buffer memory `[dst, dst + len)`
    /// (the placed footprint's span), recorded by `copy` at its place in
    /// `list` with the buffer to copy into and the footprint's offset there.
    ///
    /// - Mirrored (or bound now: its contents go up with this batch's
    ///   harvest, ahead of the copy): into the mirror, then as a card-route
    ///   title copy ([`Self::onto_mirror`]): told card-written, read back
    ///   right after it, landed against "last sent", so bytes of the span the
    ///   copy does not write (row ends) are not stored.
    /// - Not mirrored and not bindable (memory no region covers: the title's
    ///   CPU-side read-back buffers): into readback staging, landed as a
    ///   title copy into unmirrored memory is ([`CopyRoute::Readback`], a copy
    ///   entry stored whole at the batch's landing, as the old core did). Only
    ///   when the bytes the copy writes are one run, `written` (title address,
    ///   length): the staging holds those alone, so the landing stores no
    ///   other byte. Its footprint is placed so that run falls on the staging
    ///   the entry owns; the footprint's bytes before it are never written.
    pub fn record_texture_into(
        &self,
        list: &ID3D12GraphicsCommandList,
        dst: u64,
        len: u64,
        written: Option<(u64, u64)>,
        align: u64,
        copy: impl FnOnce(&ID3D12Resource, u64),
    ) -> R<CopyRoute> {
        let spine = super::spine();
        let d = spine.dir.locate(dst, len).or_else(|| self.bind_as(dst, len, Asker::TextureInto).then(|| spine.dir.locate(dst, len)).flatten());
        let Some((dm, _)) = d else {
            let Some((w, wlen)) = written.filter(|&(w, n)| w >= dst && n != 0 && w + n <= dst + len) else {
                return Err("the destination is not mirrored, and the copy writes rows with gaps".into());
            };
            let before = w - dst;
            // The footprint's offset in staging must meet the host's
            // placement (`align`); the entry's own staging is a 16-byte
            // piece. A piece with room to slide is taken, and what is not the
            // entry's is given back at once.
            let at = {
                let mut st = self.readback.lock().unwrap_or_else(|e| e.into_inner());
                let whole = (wlen + align).next_multiple_of(16);
                let a = st.alloc(whole).ok_or("readback staging full")?;
                let own = wlen.next_multiple_of(16);
                let Some(at) = crate::list::translate::footprint::staged_place(a, whole, own, before, align) else {
                    st.free(a, whole);
                    return Err("no staging place for the footprint".into());
                };
                if at > a {
                    st.free(a, at - a);
                }
                if a + whole > at + own {
                    st.free(at + own, a + whole - (at + own));
                }
                at
            };
            let free = || self.readback.lock().unwrap_or_else(|e| e.into_inner()).free(at, wlen);
            if !super::inside(at - before, before + wlen, self.rb_bytes) {
                free();
                return Err("no staging place for the footprint".into());
            }
            copy(&self.rb_res, at - before);
            return match super::readback::copy_entry(w, wlen, super::readback::From::Staging(at)) {
                Some(i) => Ok(CopyRoute::Readback(i)),
                None => {
                    // (The copy into staging is recorded but nothing lands it.)
                    free();
                    Err("readback list full".into())
                }
            };
        };
        if !super::inside(dm, len, self.capacity) {
            self.refused("texture copy into a buffer", dm, len);
            return Err("a texture copy outside the mirror".into());
        }
        self.onto_mirror(list, dst, len, || copy(&self.mirror, dm))
    }

    /// C5: a water texture's read back (`texback`): every subresource of
    /// `texture` (in the copy-source state) copied into readback staging at
    /// its place in `list`, at the target's footprints from a base on 512
    /// bytes; a copy entry lands it ([`super::readback::texture_entry`]).
    pub(crate) fn record_texture_back(
        &self,
        list: &ID3D12GraphicsCommandList,
        texture: &ID3D12Resource,
        target: &std::sync::Arc<crate::texback::Target>,
    ) -> R<super::ReadbackIndex> {
        let own = target.total.next_multiple_of(16);
        let at = {
            let mut st = self.readback.lock().unwrap_or_else(|e| e.into_inner());
            let whole = own + 512;
            let a = st.alloc(whole).ok_or("readback staging full")?;
            let Some(at) = crate::list::translate::footprint::staged_place(a, whole, own, 0, 512) else {
                st.free(a, whole);
                return Err("no staging place for the texture".into());
            };
            if at > a {
                st.free(a, at - a);
            }
            if a + whole > at + own {
                st.free(at + own, a + whole - (at + own));
            }
            at
        };
        if !super::inside(at, own, self.rb_bytes) {
            self.readback.lock().unwrap_or_else(|e| e.into_inner()).free(at, own);
            return Err("a texture read back outside the staging".into());
        }
        // The entry first: with none to be had, nothing is recorded into a
        // staging piece given back (review of C5).
        let Some(index) = super::readback::texture_entry(target.clone(), at, target.total) else {
            self.readback.lock().unwrap_or_else(|e| e.into_inner()).free(at, own);
            return Err("readback list full".into());
        };
        for (i, (fp, _)) in target.footprints.iter().enumerate() {
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: a borrowed pointer the location never releases.
                pResource: unsafe { std::mem::transmute_copy(&self.rb_res) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT { Offset: at + fp.Offset, Footprint: fp.Footprint } },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i as u32 },
            };
            // SAFETY: an open list; the texture kept with the translation; the
            // footprints inside the staging piece (`total` spans them).
            unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
        }
        Ok(index)
    }

    /// C5: a copy into a texture from title buffer memory `[src, src + len)`
    /// (the placed footprint's span), recorded by `copy` at its place in
    /// `list` with the mirror and the footprint's mirror offset, between the
    /// mirror's copy barriers (earlier work, the sync list's page copies
    /// among it, before it). The source is bound if it is not mirrored yet:
    /// its contents go up with this batch's harvest, ahead of the copy.
    pub fn record_texture_from(
        &self,
        list: &ID3D12GraphicsCommandList,
        src: u64,
        len: u64,
        copy: impl FnOnce(&ID3D12Resource, u64),
    ) -> R<()> {
        let spine = super::spine();
        let s = spine.dir.locate(src, len).or_else(|| self.bind_as(src, len, Asker::TextureFrom).then(|| spine.dir.locate(src, len)).flatten());
        let Some((sm, _)) = s else { return Err("the source is not mirrored and cannot be bound".into()) };
        if !super::inside(sm, len, self.capacity) {
            self.refused("buffer copy into a texture", sm, len);
            return Err("a buffer copy outside the mirror".into());
        }
        before_copy(list, &self.mirror)?;
        copy(&self.mirror, sm);
        after_copy(list, &self.mirror)?;
        Ok(())
    }

    /// Records the card-side part of a fixed or written readback entry (a
    /// shader-result buffer, a range the card writes): mirror → staging at
    /// the end of the list that writes it.
    pub fn record_readback(&self, list: &ID3D12GraphicsCommandList, index: super::ReadbackIndex) -> R<()> {
        let e = super::readback::entry(index).ok_or("no such readback entry")?;
        let (m, _) = super::spine().dir.locate(e.address, e.len).ok_or("readback buffer not mirrored")?;
        let Some(at) = super::readback::staging_of(index, || self.readback.lock().unwrap_or_else(|e| e.into_inner()).alloc(e.len))
        else {
            // Loud: without this readback, "last sent" of the range goes stale.
            static T: Rare = Rare::new();
            if let Some(n) = T.now() {
                tracing::error!(len = e.len, times = n, "readback staging full: card results of a written range will not land");
            }
            return Err("readback staging full".into());
        };
        if !super::inside(m, e.len, self.capacity) || !super::inside(at, e.len, self.rb_bytes) {
            self.refused("readback", m, e.len);
            return Err("a readback outside its buffers".into());
        }
        before_copy(list, &self.mirror)?;
        // SAFETY: ranges inside both buffers (checked above).
        unsafe { list.CopyBufferRegion(&self.rb_res, at, &self.mirror, m, e.len) };
        after_copy(list, &self.mirror)?;
        Ok(())
    }

    /// Whether merge mode is asked for (`harvest::merge`): **on by default** (the PM's, 2026-12-02,
    /// digest 59), wherever the compare runs (`VICTORY_COMPARE=1`: the base is the compare's
    /// reference). `VICTORY_MERGE=0` turns it off (the path before it: "last sent" and the CPU comparison).
    pub fn merge_asked() -> bool {
        !std::env::var("VICTORY_MERGE").is_ok_and(|v| v.trim() == "0")
    }

    /// `VICTORY_MERGE=1` was set by hand (said loudly when the compare is off: nothing to merge against).
    fn merge_set() -> bool {
        std::env::var("VICTORY_MERGE").is_ok_and(|v| v.trim() == "1")
    }

    /// Whether merge mode runs.
    pub fn merges(&self) -> bool {
        self.compare.get().is_some_and(|c| c.merges())
    }

    /// Readback staging bytes (mapped), for the landing.
    pub(crate) fn staging(&self, at: u64, len: u64) -> &[u8] {
        // SAFETY: inside the mapped readback buffer; the card wrote it before the fence.
        unsafe { std::slice::from_raw_parts((self.rb_ptr + at as usize) as *const u8, len as usize) }
    }

    /// Whether the card side's locks are taken right now, by name (a look
    /// by the watch; nothing waits).
    pub(crate) fn busy_locks(&self) -> [(&'static str, bool); 4] {
        use super::held::busy;
        [("ring", busy(&self.ring)), ("staging", busy(&self.readback)), ("slots", busy(&self.slots)), ("heaps", busy(&self.heaps))]
    }

    /// The upload ring's memory, for the harvest.
    pub(crate) fn ring_memory(&self) -> CardRing {
        CardRing { ptr: self.ring_ptr }
    }

    pub(crate) fn queue(&self) -> &ID3D12CommandQueue {
        &self.queue
    }

    pub(crate) fn device(&self) -> &ID3D12Device {
        &self.device
    }
}

/// A sync or readback list being recorded in slot `i`. Dropped before
/// `done` (an error return or a panic while recording): the list is closed
/// and the slot freed. A list left open would make every later use of its
/// slot fail (an allocator cannot be reset under a recording list), and the
/// slot would be handed out again and again.
struct Recording<'a> {
    card: &'a Card,
    i: usize,
    list: ID3D12GraphicsCommandList,
    done: bool,
}

impl Drop for Recording<'_> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        // SAFETY: the slot's own list, never sent. (Closing a list that was
        // not opened, or holds a bad command, fails: it is closed either way.)
        let _ = unsafe { self.list.Close() };
        let mut s = self.card.slots.lock().unwrap_or_else(|e| e.into_inner());
        s[self.i].epoch = 0;
        s[self.i].timed = false;
        s[self.i].readback = false;
        s[self.i].compare = false;
    }
}

/// Whether a bind forces only the tiles it newly bound
/// (`VICTORY_BIND_FORCE_NEW=1`; default off: every tile of its ranges, as
/// before 2.8b). Read once.
fn force_new_only() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_BIND_FORCE_NEW").is_ok_and(|v| v == "1");
        if on {
            tracing::warn!("mirror: VICTORY_BIND_FORCE_NEW=1: a bind forces only the tiles it newly bound");
        }
        on
    })
}

/// The mapped upload ring.
pub(crate) struct CardRing {
    ptr: usize,
}

impl RingMemory for CardRing {
    fn bytes(&mut self, at: u64, len: u64) -> &mut [u8] {
        // SAFETY: inside the mapped ring; the piece was handed out by the
        // ring's allocator to this harvest alone.
        unsafe { std::slice::from_raw_parts_mut((self.ptr + at as usize) as *mut u8, len as usize) }
    }
    unsafe fn shared(&mut self) -> Option<super::harvest::SharedRing> {
        Some(super::harvest::SharedRing { ptr: self.ptr, len: RING_BYTES })
    }
}

/// A log line at most once a second (`memory::Rare`; it lives there so that
/// the platform-free parts can use it too).
pub(crate) use super::Rare;

/// The fetch of a sealed card tile (2.8d, `harvest::seal`): its own list,
/// staging and fence on the host queue, one fetch at a time.
struct FetchCtx {
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    staging: ID3D12Resource,
    ptr: usize,
    fence: ID3D12Fence,
    value: u64,
    event: windows::Win32::Foundation::HANDLE,
}

// SAFETY: used only under its mutex; the event handle is a plain handle.
unsafe impl Send for FetchCtx {}

static FETCH: Mutex<Option<FetchCtx>> = Mutex::new(None);

impl Card {
    /// Copies the mirror tile at mirror offset `mirror` to PC memory and
    /// waits for the card (a sync point of the title thread that touched a
    /// sealed tile, once a tile: counted by the caller). Behind everything
    /// sent on the host queue so far. Holds no spine lock.
    pub(crate) fn fetch_tile(&self, prepare: &mut dyn FnMut() -> Option<(u64, Option<u32>)>) -> R<Option<Vec<u8>>> {
        use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
        let mut g = FETCH.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            // SAFETY: plain object creation on our device.
            let alloc: ID3D12CommandAllocator = unsafe { self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.map_err(err)?;
            // SAFETY: as above.
            let list: ID3D12GraphicsCommandList =
                unsafe { self.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }.map_err(err)?;
            // SAFETY: a list just made, open.
            unsafe { list.Close() }.map_err(err)?;
            let staging = committed(&self.device, D3D12_HEAP_TYPE_READBACK, TILE, D3D12_RESOURCE_STATE_COPY_DEST)?;
            let ptr = map(&staging)?;
            // SAFETY: plain object creation.
            let fence: ID3D12Fence = unsafe { self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.map_err(err)?;
            // SAFETY: an auto-reset event.
            let event = unsafe { CreateEventW(None, false, false, None) }.map_err(err)?;
            *g = Some(FetchCtx { alloc, list, staging, ptr, fence, value: 0, event });
        }
        let f = g.as_mut().expect("made above");
        // SAFETY: the last fetch's list finished (waited for below) before this one resets it.
        unsafe { f.alloc.Reset() }.map_err(err)?;
        // SAFETY: as above.
        unsafe { f.list.Reset(&f.alloc, None) }.map_err(err)?;
        {
            // The tile's place is read, and the copy sent, with no send of
            // the line in between (`memory::SEND`).
            let _send = super::SEND.lock().unwrap_or_else(|e| e.into_inner());
            let Some((mirror, slot)) = prepare() else {
                // SAFETY: an open list of ours (nothing recorded).
                unsafe { f.list.Close() }.map_err(err)?;
                return Ok(None);
            };
            if !super::inside(mirror, TILE, self.capacity) {
                // SAFETY: as above.
                unsafe { f.list.Close() }.map_err(err)?;
                return Err("fetch outside the mirror".into());
            }
            before_copy(&f.list, &self.mirror)?;
            // SAFETY: ranges inside both buffers (checked above).
            unsafe { f.list.CopyBufferRegion(&f.staging, 0, &self.mirror, mirror, TILE) };
            // The compare's reference takes the same bytes: "last sent" will
            // hold them, and `R` must equal what the next compare diffs from
            // (2.8d review: `R` went stale across a fetch).
            if let (Some(slot), Some(pass)) = (slot, self.compare.get()) {
                let r = pass.reference();
                before_copy(&f.list, r)?;
                // SAFETY: a live slot of `R` (inside it) and the mirror tile.
                unsafe { f.list.CopyBufferRegion(r, u64::from(slot) * TILE, &self.mirror, mirror, TILE) };
                after_copy(&f.list, r)?;
                // (Merge mode: the slot is the tile's base, set here with no landing: its marks go.)
                pass.clear_marks(&f.list, std::iter::once(slot))?;
            }
            after_copy(&f.list, &self.mirror)?;
            // SAFETY: an open list of ours.
            unsafe { f.list.Close() }.map_err(err)?;
            let l: ID3D12CommandList = f.list.cast().map_err(err)?;
            f.value += 1;
            // SAFETY: a closed list of this device on its queue; our fence.
            unsafe {
                self.queue.ExecuteCommandLists(&[Some(l)]);
                self.queue.Signal(&f.fence, f.value).map_err(err)?;
                f.fence.SetEventOnCompletion(f.value, f.event).map_err(err)?;
            }
        }
        let started = std::time::Instant::now();
        // SAFETY: a fence of ours.
        while unsafe { f.fence.GetCompletedValue() } < f.value {
            // SAFETY: our event.
            unsafe { WaitForSingleObject(f.event, 1000) };
            if started.elapsed().as_secs() >= 30 {
                // A card that does not get there (a hang, a lost device): the
                // tile stays sealed and the caller fails, rather than a
                // title thread waiting for ever under its locks.
                // SAFETY: a plain query.
                let removed = unsafe { self.device.GetDeviceRemovedReason() };
                // Its list may still be on the card: never reset or freed.
                std::mem::forget(g.take());
                return Err(format!("the card did not reach the fetch in 30 s (device: {removed:?})"));
            }
        }
        let mut out = vec![0u8; TILE as usize];
        // SAFETY: the mapped staging holds TILE bytes the card wrote (fence passed).
        unsafe { std::ptr::copy_nonoverlapping(f.ptr as *const u8, out.as_mut_ptr(), TILE as usize) };
        Ok(Some(out))
    }
}
