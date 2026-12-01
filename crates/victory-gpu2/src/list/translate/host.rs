//! A recording onto host command lists (2.8; behaviour ported from the old
//! core's `draw.rs` `State` and `list.rs`, read only): one host list per
//! piece, made on the translation worker from the host device and closed
//! there.
//!
//! Per draw nothing is made: the host pipeline and root signature are the
//! pipeline workers' (held since the title's call), the heaps are 2.6's,
//! root views and vertex/index views are card addresses in the mirror
//! (`memory::locate`), and render target and depth views come from a cache
//! by (host texture, view) ([`Targets`]): a view is made the first time a
//! texture is drawn to with that description, never per draw. Root views a
//! shader writes, unordered views its tables name, and copy destinations are
//! told to the spine (`memory::card_writes`) and kept as the piece's written
//! ranges: they are handed over when the piece is sent and read back once
//! by the next harvest (`memory::narrow`; no readback copy is recorded
//! here, but a card-route title copy's own: `Card::record_copy`).
//!
//! What is left out, counted on the translate line (target `translate`,
//! every 10 s while lists are translated) and said once each:
//! - a draw or dispatch whose pipeline is not made (still being made past the
//!   frame's budget, refused, or given up on: `pipeline::Held::info` waits
//!   at most the frame's budget and not at all for a pipeline given up on);
//! - one that reads title memory by address (`SLOT_MEMORY`: the structure
//!   builder, off) or a root view that is not mirrored;
//! - `ExecuteIndirect` (session 2.9: indirect argument clamps);
//! - indexed rectangle lists drawn without the pipeline's rectangle stage
//!   (direct ones are expanded at translation: [`Recorder::rectangles`]),
//!   rectangles whose vertices the card writes (refused loudly), and quads
//!   (shortcut: 2.9);
//! - copies between buffers and textures (shortcut: 2.9);
//! - `ExecuteIndirect` and indirect mesh dispatches (shortcut: 2.9).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use victory_shader::RootType;
use victory_shader::emit::{SLOT_FAULTS, SLOT_MEMORY, SLOT_STRIDES, SLOT_TABLE_STRIDES};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::Interface;

use super::super::record::{Held, NO_PIPELINE, op};
use super::super::{Recorded, Translated};
use super::rest::{ALL, Move, Rest};
use super::{Sink, checks, ranges::Ranges};
use crate::line::{HostList, Landing};
use crate::memory::{HarvestEpoch, ReadbackIndex};
use crate::pipeline::PipelineInfo;
use crate::texture::HostTexture;

// ---------------------------------------------------------------- counters

/// What translation did and left out (the translate line).
#[derive(Clone, Copy)]
#[repr(usize)]
enum C {
    Recordings,
    Pieces,
    Draws,
    Dispatches,
    NoPipeline,
    WrongKind,
    NoHeap,
    Memory,
    Unmirrored,
    Indirect,
    Rects,
    RectsExpanded,
    RectsCardWritten,
    Quads,
    NotTarget,
    NotUploaded,
    Panics,
    BufferTextureCopies,
    TargetViews,
    Written,
    WrittenBytes,
    TableUavs,
    /// A view whose mirror range would pass the mirror: left out (guard).
    Outside,
    /// Draws and dispatches prepared with a one-slot fallback heap bound.
    FallbackHeap,
    /// Draws with a topology value the host does not know (left out).
    UnknownTopology,
    /// Dispatches of the hanging compute chain left out (`VICTORY_HANG_CHAIN_OFF`).
    HangChain,
    /// Pieces whose host list starts with a global barrier ([`piece_barrier`]).
    PieceBarriers,
    Failed,
}
const COUNTERS: usize = C::Failed as usize + 1;
static COUNT: [AtomicU64; COUNTERS] = [const { AtomicU64::new(0) }; COUNTERS];

fn count(c: C, n: u64) {
    COUNT[c as usize].fetch_add(n, Relaxed);
}

/// Says `what` once per call site.
macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// The translate line, at most every 10 s (from a worker, after a recording).
fn line() {
    static LAST: Mutex<Option<(std::time::Instant, [u64; COUNTERS])>> = Mutex::new(None);
    let now = std::time::Instant::now();
    let c = COUNT.each_ref().map(|c| c.load(Relaxed));
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let Some((at, before)) = *last else {
        *last = Some((now, c));
        return;
    };
    if now.duration_since(at).as_secs() < 10 {
        return;
    }
    *last = Some((now, c));
    drop(last);
    let d = |k: C| c[k as usize] - before[k as usize];
    let v = checks::counts();
    tracing::info!(
        target: "translate",
        "translate: recordings {} pieces {} draws {} dispatches {} rects expanded {} | left out: no pipeline {} wrong kind {} no heap {} memory by address {} \
         unmirrored {} indirect {} rects {} (card-written {}) quads {} not-a-target {} not-uploaded {} buffer-texture copies {} | target views made {} | written ranges {} ({:.1} MB) table UAVs {} \
         | failed lists {} panics {} | guards: outside {} fallback-heap draws {} unknown-topology draws {} hang-chain dispatches {} | piece barriers {} | readbacks sent alone {} (harvests asked for carried ranges {}) | protocol: release-before-landing {} out-of-order {} threads {} unread-written {} shared-staging {}",
        d(C::Recordings),
        d(C::Pieces),
        d(C::Draws),
        d(C::Dispatches),
        d(C::RectsExpanded),
        d(C::NoPipeline),
        d(C::WrongKind),
        d(C::NoHeap),
        d(C::Memory),
        d(C::Unmirrored),
        d(C::Indirect),
        d(C::Rects),
        d(C::RectsCardWritten),
        d(C::Quads),
        d(C::NotTarget),
        d(C::NotUploaded),
        d(C::BufferTextureCopies),
        d(C::TargetViews),
        d(C::Written),
        d(C::WrittenBytes) as f64 / 1e6,
        d(C::TableUavs),
        d(C::Failed),
        c[C::Panics as usize],
        d(C::Outside),
        d(C::FallbackHeap),
        d(C::UnknownTopology),
        d(C::HangChain),
        d(C::PieceBarriers),
        crate::line::order::ALONE.load(Relaxed),
        crate::line::order::CARRIED_ASKS.load(Relaxed),
        v[0],
        v[1],
        v[2],
        v[3],
        v[4],
    );
}

// ---------------------------------------------------------------- settings

/// The twelve programs of the title's per-frame compute chain that hangs the
/// card with translation on (digest section 23: run s28c-d5 left them out and
/// ran 600 s clean; every card-stuck report named this chain).
const HANG_CHAIN: [&str; 12] = [
    "17af15c4015cb4b6", "24317e785c8688e3", "4fb416369fc50b6e", "55679a0547649d0b",
    "91b10a73e48b2192", "b83629b90cd2b7bc", "c1488f485ad606fb", "89d08e561897d4e5",
    "9209777e8face9dd", "42f717f1b4d18e94", "1c4b3c0547e3e6fa", "fdd56d97a806bcca",
];

/// `VICTORY_HANG_CHAIN_OFF=1` (off by default) leaves out every dispatch of
/// the twelve programs above, so translation-on runs are stable while the
/// hang is found. shortcut: the chain's work is not done at all (ledger:
/// until the hang session names the dispatch). Counted on the translate line
/// as `hang-chain dispatches`.
fn hang_chain_off() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_HANG_CHAIN_OFF").is_ok_and(|v| v == "1"))
}

/// C3 (the compute chain): every piece's host list starts with a global
/// barrier, all sync to all (`VICTORY_PIECE_BARRIER=0` turns it off, for an
/// A/B). The five title queues share one host queue, and a gate met by order
/// (a fence or value wait on work already sent) puts the producer's and the
/// waiter's pieces one after the other with nothing between them: vkd3d adds
/// no barrier between the lists of one submission, nor between submissions
/// on NVIDIA. On the console (and on the old core's separate host queues)
/// the waiter ran after the producer's flushed write, and one submission
/// after the one before it on its queue. About 240 pieces a frame at the house.
fn piece_barrier() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !std::env::var("VICTORY_PIECE_BARRIER").is_ok_and(|v| v == "0"))
}


/// The most of a root view that is bound and, when written, read back:
/// `VICTORY_ROOT_VIEW_MB`, default 16 MiB. shortcut: a root view has no
/// size (the console's has none either); it reaches to the end of its
/// region, capped here (taken overnight, for the PM to confirm).
fn root_view_cap() -> u64 {
    static CAP: OnceLock<u64> = OnceLock::new();
    *CAP.get_or_init(|| std::env::var("VICTORY_ROOT_VIEW_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(16u64) << 20)
}

/// The most of a root UAV taken as written (told to the spine and read
/// back): `VICTORY_ROOT_WRITE_MB`, default 1 MiB (taken overnight, for the
/// PM to confirm; the view is still bound to its region's end, capped by
/// [`root_view_cap`]). shortcut: a shader that writes past it through a root
/// view leaves "last sent" stale there.
fn root_write_cap() -> u64 {
    static CAP: OnceLock<u64> = OnceLock::new();
    *CAP.get_or_init(|| std::env::var("VICTORY_ROOT_WRITE_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(1u64) << 20)
}

/// Bytes of a root constant buffer that are bound (D3D12's limit).
const ROOT_CBV_BYTES: u64 = 64 << 10;

// ---------------------------------------------------------------- the title's state

#[derive(Clone, Debug, Default)]
enum Root {
    #[default]
    None,
    Table(u64),
    Constants(Vec<u32>),
    View(u64),
}

#[derive(Clone, Copy, Default)]
struct VertexView {
    address: u64,
    size: u32,
    stride: u32,
}

#[derive(Clone, Copy, Default)]
struct IndexView {
    address: u64,
    size: u32,
    format: u32,
}

/// A render target or depth view's record as the recording copied it
/// (`descriptor::RtvRecord`: tag, described, resource, description).
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct TargetRecord {
    described: bool,
    resource: u64,
    desc: [u32; 6],
}

impl TargetRecord {
    fn parse(w: &[u64]) -> TargetRecord {
        let word = |i: usize| w.get(i).copied().unwrap_or(0);
        let mut desc = [0u32; 6];
        for (i, d) in desc.iter_mut().enumerate() {
            let x = word(2 + i / 2);
            *d = if i % 2 == 0 { x as u32 } else { (x >> 32) as u32 };
        }
        TargetRecord { described: (word(0) >> 32) as u32 != 0, resource: word(1), desc }
    }
}

/// Host resource flags: render target, depth.
const ALLOW_TARGET: u32 = 0x1;
const ALLOW_DEPTH: u32 = 0x2;

/// The console's own draw topologies (`IASetPrimitiveTopology`; the old
/// core's `draw.rs`). Not the pipeline topology TYPES of the same names
/// (rectangles 19, quads 32: `pipeline/host.rs`): 2.8c found translation
/// testing draws against those, so every rectangle list (17) went to the
/// host as an unknown topology (vkd3d-proton: "Unhandled primitive topology
/// 0x11") on a pipeline made for triangles, the card hang's lead.
const RECTANGLES: u32 = 17;
const LINE_LOOP: u32 = 18;
const QUADS: u32 = 19;
const QUAD_STRIP: u32 = 20;
/// `DispatchX` counted in threads.
const THREAD_DIMENSIONS: u32 = 0x20;

#[derive(Default)]
struct Title {
    /// The held pipeline's index, and its host pipeline once asked.
    pipeline: u64,
    roots: [Vec<Root>; 2],
    signatures: [u64; 2],
    heaps: Vec<u64>,
    vertex: [VertexView; 32],
    index: IndexView,
    topology: u32,
    viewports: Vec<D3D12_VIEWPORT>,
    scissors: Vec<RECT>,
    blend: Option<[f32; 4]>,
    stencil: Option<u32>,
    depth_bounds: Option<(f32, f32)>,
    targets: Vec<TargetRecord>,
    depth: Option<TargetRecord>,
}

impl Title {
    fn set(&mut self, compute: bool, slot: u32, root: Root) {
        // (A root signature holds 64 dwords: no more parameters than that.)
        if slot >= 64 {
            return;
        }
        let roots = &mut self.roots[usize::from(compute)];
        let slot = slot as usize;
        if roots.len() <= slot {
            roots.resize(slot + 1, Root::None);
        }
        roots[slot] = root;
    }

    fn root(&self, compute: bool, slot: u8) -> &Root {
        self.roots[usize::from(compute)].get(usize::from(slot)).unwrap_or(&Root::None)
    }
}

/// What is set on the open host list (all of it again for every new list).
#[derive(Default)]
struct Set {
    heaps: Option<(usize, usize)>,
    signatures: [usize; 2],
    pso: usize,
    fixed: bool,
    targets: bool,
    topology: Option<u32>,
}

// ---------------------------------------------------------------- target views

/// Render target and depth views by (host texture, description), made once
/// each on worker threads, in two rings of CPU slots. A ring slot is taken
/// again only after `RING` other views: the host copies a target's
/// descriptor when the list records it (`OMSetRenderTargets`,
/// `Clear*View`), which happens under this lock.
struct Targets {
    rtv: ID3D12DescriptorHeap,
    dsv: ID3D12DescriptorHeap,
    rtv_step: usize,
    dsv_step: usize,
    by_key: HashMap<(u32, bool, [u32; 6]), u32>,
    in_slot: [Vec<Option<(u32, bool, [u32; 6])>>; 2],
    next: [u32; 2],
    null_made: bool,
}

/// Slots of each ring (the render target heap has one more: the null view).
const RING: u32 = 4096;

// SAFETY: descriptor heaps are free-threaded; the maps are under the lock.
unsafe impl Send for Targets {}

fn targets() -> Option<&'static Mutex<Targets>> {
    static T: OnceLock<Option<Mutex<Targets>>> = OnceLock::new();
    T.get_or_init(|| {
        let device = &crate::host::host().device;
        let heap = |kind| -> Option<ID3D12DescriptorHeap> {
            // SAFETY: plain creation.
            unsafe {
                device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: kind, NumDescriptors: RING + 1, ..Default::default() })
                    .ok()
            }
        };
        let (rtv, dsv) = (heap(D3D12_DESCRIPTOR_HEAP_TYPE_RTV)?, heap(D3D12_DESCRIPTOR_HEAP_TYPE_DSV)?);
        // SAFETY: plain queries.
        let (rtv_step, dsv_step) = unsafe {
            (
                device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize,
                device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_DSV) as usize,
            )
        };
        Some(Mutex::new(Targets {
            rtv,
            dsv,
            rtv_step,
            dsv_step,
            by_key: HashMap::new(),
            in_slot: [vec![None; RING as usize], vec![None; RING as usize]],
            next: [0; 2],
            null_made: false,
        }))
    })
    .as_ref()
}

impl Targets {
    /// The null render target view (the last slot, made once).
    fn null(&mut self) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        // SAFETY: a plain query.
        let mut at = unsafe { self.rtv.GetCPUDescriptorHandleForHeapStart() };
        at.ptr += RING as usize * self.rtv_step;
        if !self.null_made {
            self.null_made = true;
            let d = D3D12_RENDER_TARGET_VIEW_DESC {
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
                ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            // SAFETY: our slot; a null view with a description.
            unsafe { crate::host::host().device.CreateRenderTargetView(None, Some(&d), at) };
        }
        at
    }

    /// The view of `texture` described by `desc` (`depth`: a depth view).
    fn view(&mut self, texture: &HostTexture, depth: bool, desc: [u32; 6]) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let key = (texture.serial, depth, desc);
        let k = usize::from(depth);
        let (heap, step) = if depth { (&self.dsv, self.dsv_step) } else { (&self.rtv, self.rtv_step) };
        // SAFETY: a plain query.
        let start = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
        let at = |slot: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + slot as usize * step };
        if let Some(&slot) = self.by_key.get(&key) {
            return at(slot);
        }
        let slot = self.next[k];
        self.next[k] = (slot + 1) % RING;
        if let Some(old) = self.in_slot[k][slot as usize].take() {
            self.by_key.remove(&old);
        }
        self.in_slot[k][slot as usize] = Some(key);
        self.by_key.insert(key, slot);
        count(C::TargetViews, 1);
        let device = &crate::host::host().device;
        // SAFETY: a slot of our heap; the description words are the host
        // view description's layout (24 bytes); a live texture.
        unsafe {
            if depth {
                let d = (&raw const desc).cast::<D3D12_DEPTH_STENCIL_VIEW_DESC>().read_unaligned();
                device.CreateDepthStencilView(&texture.texture, Some(&d), at(slot));
            } else {
                let d = (&raw const desc).cast::<D3D12_RENDER_TARGET_VIEW_DESC>().read_unaligned();
                device.CreateRenderTargetView(&texture.texture, Some(&d), at(slot));
            }
        }
        at(slot)
    }
}

/// The host view description words of a target record on `texture`.
fn target_desc(record: &TargetRecord, texture: &HostTexture, depth: bool) -> [u32; 6] {
    // Texture2D: RTV 4, DSV 3.
    let mut words = if record.described { record.desc } else { [texture.title_desc().format, if depth { 3 } else { 4 }, 0, 0, 0, 0] };
    let format = crate::texture::desc::pc_format(words[0]);
    words[0] = if depth { format } else { crate::texture::desc::target_format(format, crate::texture::host_refuses) };
    words
}

/// The subresource a target view names (Texture2D views; else all).
fn target_sub(desc: &[u32; 6], depth: bool) -> u32 {
    match (depth, desc[1]) {
        (false, 4) => desc[2],
        // Depth: every subresource (a stencil plane is a subresource of its own).
        _ => ALL,
    }
}

// ---------------------------------------------------------------- fallback heaps

/// One-slot heaps bound when the title's heap is not there yet (a root
/// signature that indexes heaps directly needs both set).
fn fallback(sampler: bool) -> Option<ID3D12DescriptorHeap> {
    static F: OnceLock<[Option<ID3D12DescriptorHeap>; 2]> = OnceLock::new();
    F.get_or_init(|| {
        let device = &crate::host::host().device;
        let make = |kind| -> Option<ID3D12DescriptorHeap> {
            // SAFETY: plain creation; the slot is left as the runtime makes it.
            unsafe {
                device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: kind,
                        NumDescriptors: 1,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
                    .ok()
            }
        };
        [make(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV), make(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER)]
    })[usize::from(sampler)]
        .clone()
}

// ---------------------------------------------------------------- the recorder

struct Open {
    list: ID3D12GraphicsCommandList,
    allocator: ID3D12CommandAllocator,
}

pub(crate) struct Recorder {
    device: ID3D12Device,
    card: Option<&'static crate::memory::card::Card>,
    held: Held,
    infos: HashMap<u64, Option<Arc<PipelineInfo>>>,
    open: Option<Open>,
    failed: bool,
    set: Set,
    t: Title,
    rest: Rest,
    textures: HashMap<u32, Arc<HostTexture>>,
    /// The bound targets: texture, subresource, the state a draw needs.
    bound: Vec<(Arc<HostTexture>, u32, u32)>,
    written: Ranges,
    /// Writes of the draw being prepared (told once it is recorded).
    pending: Vec<(u64, u64)>,
    /// Instruments (2.8b), counted only: for each pending write, whether it
    /// is a table view (else a root view) and whether its program's write
    /// set holds it; the stages of the draw being prepared whose program
    /// stores, and those of them with an unknown write set; and what the
    /// piece would declare by the write sets alone.
    pending_how: Vec<(bool, bool)>,
    pending_stages: (u64, u64),
    written_by_set: Ranges,
    /// Whether those instruments run (`VICTORY_INSTR=1`, read when the
    /// recorder is made). Off: nothing of them is done per draw (no vector,
    /// no write-set lookup, no shared counter).
    instr: bool,
    /// Ranges told to `card_writes` (by draws, and by card-route copies of
    /// the open piece): forced up whole if their readback never lands.
    told: Vec<(u64, u64)>,
    copied: Vec<(u64, u64)>,
    /// The recording's translation was handed over ([`Sink::finish`]).
    finished: bool,
    /// Readback entries of the open piece, in recording order (landings).
    piece: Vec<ReadbackIndex>,
    /// Every entry of the recording (released with it).
    entries: Vec<ReadbackIndex>,
    kept: Vec<Box<dyn std::any::Any + Send + Sync>>,
    /// Dispatch marks (2.8e, diagnostics): the recording's number and its
    /// dispatches so far.
    #[cfg(feature = "diagnostics")]
    marks: (u64, u32),
}

// SAFETY: D3D12 objects are free-threaded; the recorder is used by one
// worker at a time.
unsafe impl Send for Recorder {}

impl Recorder {
    pub(crate) fn new(recorded: &Recorded) -> Box<Recorder> {
        count(C::Recordings, 1);
        Box::new(Recorder {
            device: crate::host::host().device.clone(),
            card: crate::memory::card::card(),
            held: recorded.held.clone(),
            infos: HashMap::new(),
            open: None,
            failed: false,
            set: Set::default(),
            t: Title { pipeline: NO_PIPELINE, topology: u32::MAX, ..Title::default() },
            rest: Rest::default(),
            textures: HashMap::new(),
            bound: Vec::new(),
            written: Ranges::default(),
            pending: Vec::new(),
            pending_how: Vec::new(),
            pending_stages: (0, 0),
            written_by_set: Ranges::default(),
            instr: crate::memory::instr::on(),
            told: Vec::new(),
            copied: Vec::new(),
            finished: false,
            piece: Vec::new(),
            entries: Vec::new(),
            kept: Vec::new(),
            #[cfg(feature = "diagnostics")]
            marks: (recorded.number, 0),
        })
    }

    /// The open host list, made now if there is none (shortcut: a new
    /// allocator and list per piece; not pooled).
    fn list(&mut self) -> Option<ID3D12GraphicsCommandList> {
        if let Some(o) = &self.open {
            return Some(o.list.clone());
        }
        if self.failed {
            return None;
        }
        // SAFETY: plain creation on the host device.
        let made = unsafe {
            self.device.CreateCommandAllocator::<ID3D12CommandAllocator>(D3D12_COMMAND_LIST_TYPE_DIRECT).and_then(|allocator| {
                let list: ID3D12GraphicsCommandList =
                    self.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                Ok(Open { list, allocator })
            })
        };
        match made {
            Ok(o) => {
                let l = o.list.clone();
                self.open = Some(o);
                self.set = Set::default();
                if piece_barrier() {
                    Self::wait_for_all(&l);
                }
                Some(l)
            }
            Err(e) => {
                self.failed = true;
                count(C::Failed, 1);
                once!(%e, "translate: no host list could be made: the recording runs nothing");
                None
            }
        }
    }

    /// The host pipeline of held pipeline `index` (shortcut: asked once per
    /// recording, a miss is kept for the recording's life; `Held::info` waits at most the frame's budget, never for
    /// one given up on).
    fn info(&mut self, index: u64) -> Option<Arc<PipelineInfo>> {
        if let Some(i) = self.infos.get(&index) {
            return i.clone();
        }
        let info = self.held.get(index).and_then(|h| h.info());
        if let Some(i) = &info {
            self.kept.push(Box::new(i.clone()));
        }
        self.infos.insert(index, info.clone());
        info
    }

    /// The host texture of title resource `resource`, kept with the
    /// translation.
    fn texture(&mut self, resource: u64) -> Option<Arc<HostTexture>> {
        let t = crate::texture::of_resource(crate::resource::ResourceRef(resource as usize), 0)?;
        self.textures.entry(t.serial).or_insert_with(|| t.clone());
        Some(t)
    }

    /// Moves `texture`'s subresource `sub` into host state `state` in the
    /// open list (from its rest at first use).
    fn need(&mut self, l: &ID3D12GraphicsCommandList, texture: &HostTexture, sub: u32, state: u32) {
        let state = crate::texture::desc::legal_for(texture.host.flags, state);
        let rest = rest_of(texture);
        let moves = self.rest.need(texture.serial, rest, sub, state);
        self.barriers(l, &moves);
    }

    fn barriers(&self, l: &ID3D12GraphicsCommandList, moves: &[Move]) {
        let barriers: Vec<D3D12_RESOURCE_BARRIER> = moves
            .iter()
            .filter_map(|m| {
                let t = self.textures.get(&m.texture)?;
                let mut b = crate::host::transition(
                    &t.texture,
                    D3D12_RESOURCE_STATES(m.before as i32),
                    D3D12_RESOURCE_STATES(m.after as i32),
                );
                // SAFETY: a transition barrier (just made); its union field.
                unsafe { (*b.Anonymous.Transition).Subresource = if m.sub == ALL { D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES } else { m.sub } };
                Some(b)
            })
            .collect();
        if !barriers.is_empty() {
            // SAFETY: an open list; the textures are kept with the translation.
            unsafe { l.ResourceBarrier(&barriers) };
        }
    }

    /// A barrier on every unordered access before it (buffers: the mirror).
    fn uav_barrier(l: &ID3D12GraphicsCommandList) {
        let b = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }),
            },
        };
        // SAFETY: an open list; a barrier naming no resource.
        unsafe { l.ResourceBarrier(&[b]) };
    }

    /// Everything sent before is done, and seen, before what follows: a
    /// global barrier, all sync and all access (the old core's
    /// `place::wait_for_all`), at the head of every piece ([`piece_barrier`]).
    fn wait_for_all(l: &ID3D12GraphicsCommandList) {
        static ENHANCED: OnceLock<bool> = OnceLock::new();
        let enhanced = *ENHANCED.get_or_init(|| {
            let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
            // SAFETY: a feature structure of its size.
            let known = unsafe {
                crate::host::host().device.CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS12,
                    (&raw mut o).cast(),
                    size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
                )
            };
            known.is_ok() && o.EnhancedBarriersSupported.as_bool()
        });
        let l7 = if enhanced { l.cast::<ID3D12GraphicsCommandList7>().ok() } else { None };
        let Some(l7) = l7 else {
            // (The old core's fallback: an aliasing barrier naming nothing,
            // every access before it, and a UAV barrier.)
            once!("translate: the host list takes no enhanced barrier: a piece starts after a null aliasing and UAV barrier");
            let alias = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                        pResourceBefore: std::mem::ManuallyDrop::new(None),
                        pResourceAfter: std::mem::ManuallyDrop::new(None),
                    }),
                },
            };
            // SAFETY: an open list; a barrier naming no resource.
            unsafe { l.ResourceBarrier(&[alias]) };
            Self::uav_barrier(l);
            count(C::PieceBarriers, 1);
            return;
        };
        let all = [D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_ALL,
            SyncAfter: D3D12_BARRIER_SYNC_ALL,
            AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
            AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
        }];
        let g = D3D12_BARRIER_GROUP { Type: D3D12_BARRIER_TYPE_GLOBAL, NumBarriers: 1, Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: all.as_ptr() } };
        // SAFETY: an open list; the barrier lives through the call.
        unsafe { l7.Barrier(&[g]) };
        count(C::PieceBarriers, 1);
    }

    /// The card address and length of `[address, address + want)` cut at
    /// its region's end, bound now if it is not (its contents go up with the
    /// batch's harvest, asked after translation). None if not mirrored.
    fn mirror(&self, address: u64, want: u64) -> Option<(u64, u64)> {
        let card = self.card?;
        if address == 0 || want == 0 {
            return None;
        }
        let len = want.min(crate::memory::region_rest(address)?);
        // (A reader of a descriptor heap's own bytes on the card, if this is
        // heap memory: counted. One load while no placed heap is noted,
        // three for memory outside every heap's span.)
        crate::descriptor::count_over_heap_root(address, len);
        let r = crate::memory::locate(address, len)
            .or_else(|| crate::memory::make_resident(address, len).then(|| crate::memory::locate(address, len)).flatten())?;
        // Guard (always on): a view that would pass the mirror is never
        // handed to the host (every root CBV, SRV and UAV, vertex and index
        // view comes through here). Left out as unmirrored, and counted.
        if !crate::memory::inside(r.offset, r.len, crate::memory::mirror_capacity()) {
            count(C::Outside, 1);
            once!(offset = r.offset, len = r.len, "translate: a view outside the mirror is refused (guard; counted as outside)");
            return None;
        }
        Some((card.address(r.offset), r.len))
    }

    /// The card writes `[address, address + len)` in this piece. `table`:
    /// through a table view (else a root view); `in_set`: the program's
    /// write set holds the view (both counted only).
    fn writes(&mut self, address: u64, len: u64, table: bool, in_set: bool) {
        self.pending.push((address, len));
        if self.instr {
            self.pending_how.push((table, in_set));
        }
    }

    /// The draw or dispatch just prepared is recorded: what it writes is
    /// told to the spine and added to the piece's written ranges, which the
    /// next harvest after the piece is sent reads back. (A draw left out
    /// after its writes were found tells nothing.)
    fn commit(&mut self) {
        // (The vectors keep their room: no allocation a draw.)
        let mut pending = std::mem::take(&mut self.pending);
        for (k, (address, len)) in pending.drain(..).enumerate() {
            crate::memory::card_writes(address, len);
            crate::memory::writes_alive(address, len, true);
            self.told.push((address, len));
            self.written.add(address, len);
            if self.instr {
                // (Counted: today's rule, and the write-set rule beside it.)
                use crate::memory::instr::{N, add};
                let (table, in_set) = self.pending_how.get(k).copied().unwrap_or((false, true));
                let (n, bytes, set_n, set_bytes) =
                    if table { (N::DeclTable, N::DeclTableBytes, N::SetTable, N::SetTableBytes) } else { (N::DeclRoot, N::DeclRootBytes, N::SetRoot, N::SetRootBytes) };
                add(n, 1);
                add(bytes, len);
                if in_set {
                    add(set_n, 1);
                    add(set_bytes, len);
                    self.written_by_set.add(address, len);
                }
            }
        }
        self.pending = pending;
        if self.instr {
            use crate::memory::instr::{N, add};
            self.pending_how.clear();
            let (stores, unknown) = std::mem::take(&mut self.pending_stages);
            if stores != 0 {
                add(N::StoreStages, stores);
                add(N::UnknownStages, unknown);
            }
        }
    }

    // ------------------------------------------------------------ binding

    /// Brings the open list up to date for a draw (`compute` false) or
    /// dispatch; the host pipeline, or None if it must not run (counted).
    fn prepare(&mut self, compute: bool, mesh: bool, threads_x: Option<u32>) -> Option<(ID3D12GraphicsCommandList, Arc<PipelineInfo>)> {
        self.pending.clear();
        self.pending_how.clear();
        self.pending_stages = (0, 0);
        let Some(p) = self.info(self.t.pipeline) else {
            count(C::NoPipeline, 1);
            once!("translate: a draw or dispatch without a host pipeline is left out (counted)");
            return None;
        };
        if p.compute != compute || (!compute && p.mesh != mesh) {
            count(C::WrongKind, 1);
            once!(compute, mesh, "translate: a draw or dispatch with another kind of pipeline is left out");
            return None;
        }
        let l = self.list()?;
        // Title memory by address (the structure builder): off.
        if p.stages.iter().any(|s| s.root_srvs.iter().any(|&(slot, _)| slot == SLOT_MEMORY) || s.root_uavs.iter().any(|&(slot, _)| slot == SLOT_FAULTS)) {
            count(C::Memory, 1);
            once!(pipeline = p.name, "translate: a shader that reads title memory by address is left out (the structure builder is off)");
            return None;
        }
        // Heaps first: a root signature that indexes heaps directly is set
        // after them.
        let mut view_heap = None;
        let mut sampler_heap = None;
        let mut strides = None;
        let mut missing = false;
        for &start in &self.t.heaps {
            // A heap the title set that shaders cannot read (or that is gone):
            // its tables would index a heap of one slot.
            let Some((_, _, sampler)) = crate::descriptor::heap_of(start) else {
                missing = true;
                continue;
            };
            match crate::descriptor::host_heap(start as usize) {
                Some((heap, _)) if sampler => sampler_heap = Some(heap),
                Some((heap, s)) => {
                    view_heap = Some(heap);
                    strides = s;
                }
                // Not made yet (2.6 makes it at its first sync): shaders
                // would index a heap of one slot.
                None => missing = true,
            }
        }
        // A one-slot heap only where the title set none of that kind.
        // (Counted: its one slot is as the runtime makes it, so a shader
        // that indexes it reads an unwritten descriptor.)
        if view_heap.is_none() || sampler_heap.is_none() {
            count(C::FallbackHeap, 1);
        }
        let view_heap = view_heap.or_else(|| fallback(false));
        let sampler_heap = sampler_heap.or_else(|| fallback(true));
        let (false, Some(view_heap), Some(sampler_heap)) = (missing, view_heap, sampler_heap) else {
            count(C::NoHeap, 1);
            once!("translate: no host heap to bind: the draw is left out");
            return None;
        };
        // Every table a stage reads must lie in a heap the list set (its
        // offset is taken against that heap).
        for stage in &p.stages {
            for u in stage.translated().host.user_data.iter().filter(|u| u.root == RootType::Table) {
                if let Root::Table(handle) = self.t.root(compute, u.slot)
                    && !crate::descriptor::heap_of(*handle).is_some_and(|(start, _, _)| self.t.heaps.contains(&start))
                {
                    count(C::NoHeap, 1);
                    once!("translate: a descriptor table outside the heaps the list set: the draw is left out");
                    return None;
                }
            }
        }
        let key = (view_heap.as_raw() as usize, sampler_heap.as_raw() as usize);
        if self.set.heaps != Some(key) {
            // SAFETY: an open list and shader-visible heaps, kept below.
            unsafe { l.SetDescriptorHeaps(&[Some(view_heap.clone()), Some(sampler_heap.clone())]) };
            self.set.heaps = Some(key);
            self.set.signatures = [0; 2];
            self.kept.push(Box::new(Keep(view_heap.clone())));
            self.kept.push(Box::new(Keep(sampler_heap.clone())));
        }
        let k = usize::from(compute);
        let root = p.root.as_raw() as usize;
        if self.set.signatures[k] != root {
            // SAFETY: an open list and a live root signature (the info is kept).
            unsafe {
                if compute {
                    l.SetComputeRootSignature(&p.root);
                } else {
                    l.SetGraphicsRootSignature(&p.root);
                }
            }
            self.set.signatures[k] = root;
        }
        if self.set.pso != p.pso.as_raw() as usize {
            // SAFETY: an open list and a live pipeline (the info is kept).
            unsafe { l.SetPipelineState(&p.pso) };
            self.set.pso = p.pso.as_raw() as usize;
        }
        for stage in &p.stages {
            let tr = stage.translated();
            let stores = tr.stores;
            if stores && self.instr {
                self.pending_stages.0 += 1;
                self.pending_stages.1 += u64::from(tr.writes.unknown);
            }
            if let Some((param, dwords)) = stage.user_data {
                let mut values = vec![0u32; dwords as usize];
                for u in &tr.host.user_data {
                    let Some(v) = values.get_mut(u.index as usize) else { continue };
                    *v = self.user_word(compute, u, threads_x);
                }
                // SAFETY: an open list; `values` covers the parameter.
                unsafe {
                    if compute {
                        l.SetComputeRoot32BitConstants(param, dwords, values.as_ptr().cast(), 0);
                    } else {
                        l.SetGraphicsRoot32BitConstants(param, dwords, values.as_ptr().cast(), 0);
                    }
                }
            }
            for &(slot, param) in &stage.root_cbvs {
                let gpu = match self.t.root(compute, slot) {
                    Root::View(address) => self.mirror(*address, ROOT_CBV_BYTES).map(|(g, _)| g),
                    _ => None,
                };
                let Some(gpu) = gpu else {
                    count(C::Unmirrored, 1);
                    once!(slot, "translate: a root constant buffer that is not set or not mirrored: the draw is left out");
                    return None;
                };
                // SAFETY: an open list; the mirror lives as long as the process.
                unsafe {
                    if compute {
                        l.SetComputeRootConstantBufferView(param, gpu);
                    } else {
                        l.SetGraphicsRootConstantBufferView(param, gpu);
                    }
                }
            }
            for &(slot, param) in &stage.root_srvs {
                let gpu = if slot == SLOT_STRIDES || slot == SLOT_TABLE_STRIDES {
                    strides
                } else {
                    match self.t.root(compute, slot) {
                        Root::View(address) => {
                            let bias = if biased(tr, slot) { address & 15 } else { 0 };
                            self.mirror(address - bias, root_view_cap()).map(|(g, _)| g)
                        }
                        _ => None,
                    }
                };
                let Some(gpu) = gpu else {
                    count(C::Unmirrored, 1);
                    once!(slot, "translate: a root SRV that is not set or not mirrored: the draw is left out");
                    return None;
                };
                // SAFETY: an open list; the mirror lives as long as the process.
                unsafe {
                    if compute {
                        l.SetComputeRootShaderResourceView(param, gpu);
                    } else {
                        l.SetGraphicsRootShaderResourceView(param, gpu);
                    }
                }
            }
            for &(slot, param) in &stage.root_uavs {
                let found = match self.t.root(compute, slot) {
                    Root::View(address) => {
                        let address = *address;
                        let bias = if biased(tr, slot) { address & 15 } else { 0 };
                        self.mirror(address - bias, root_view_cap()).map(|(g, len)| (g, address - bias, len))
                    }
                    _ => None,
                };
                let Some((gpu, at, len)) = found else {
                    count(C::Unmirrored, 1);
                    once!(slot, "translate: a root UAV that is not set or not mirrored: the draw is left out");
                    return None;
                };
                if stores {
                    let in_set = self.instr && tr.writes.root(slot);
                    self.writes(at, len.min(root_write_cap()), false, in_set);
                }
                // SAFETY: an open list; the mirror lives as long as the process.
                unsafe {
                    if compute {
                        l.SetComputeRootUnorderedAccessView(param, gpu);
                    } else {
                        l.SetGraphicsRootUnorderedAccessView(param, gpu);
                    }
                }
            }
            // Unordered buffer views its tables name: written ranges.
            if stores {
                for group in tr.tables.groups.iter().filter(|g| g.has_uav) {
                    let Root::Table(table) = self.t.root(compute, group.slot) else { continue };
                    let table = *table;
                    for u in group.entries.iter().filter(|u| u.kind == victory_shader::ResourceType::Uav) {
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        // (A view of memory the mirror does not hold is null:
                        // nothing is written there.)
                        if let Some((address, bytes, true)) = crate::descriptor::buffer_view(handle)
                            && let Some(r) = crate::memory::locate_clipped(address, bytes)
                        {
                            count(C::TableUavs, 1);
                            let in_set = self.instr && tr.writes.table(group.slot, u.table_offset_dwords);
                            self.writes(address, r.len, true, in_set);
                        }
                    }
                }
            }
        }
        Some((l, p))
    }

    /// A user-data dword (`draw.rs` `user_value` and `host_word`).
    fn user_word(&self, compute: bool, u: &victory_shader::emit::UserData, threads_x: Option<u32>) -> u32 {
        use victory_shader::emit::{USER_DISPATCH_THREADS_X, USER_MEMORY_BASE, USER_ROOT_ADDRESS, USER_VIEW_ADDRESS, USER_VIEW_BIAS};
        let root = self.t.root(compute, u.slot);
        match u.root {
            RootType::Table => match root {
                // The byte offset of its first descriptor in its heap.
                Root::Table(handle) => crate::descriptor::heap_of(*handle).map_or_else(
                    || {
                        once!("translate: a descriptor table outside the heaps shaders read: it reads offset 0");
                        0
                    },
                    |(start, _, _)| (handle - start) as u32,
                ),
                _ => 0,
            },
            RootType::Constants => match root {
                Root::Constants(c) => c.get(u.dword as usize).copied().unwrap_or(0),
                _ => 0,
            },
            RootType::Other(kind) if kind == USER_DISPATCH_THREADS_X => threads_x.unwrap_or(0),
            RootType::Other(kind) if kind == USER_MEMORY_BASE => 0,
            RootType::Other(kind) if kind == USER_ROOT_ADDRESS || kind == USER_ROOT_ADDRESS + 1 => match root {
                Root::View(a) if kind == USER_ROOT_ADDRESS => *a as u32,
                Root::View(a) => (*a >> 32) as u32,
                _ => 0,
            },
            RootType::Other(kind) if kind == USER_VIEW_BIAS => match root {
                Root::View(a) => (*a & 15) as u32,
                _ => 0,
            },
            RootType::Other(kind) if kind == USER_VIEW_ADDRESS || kind == USER_VIEW_ADDRESS + 1 => {
                let address = match root {
                    Root::Table(table) => {
                        crate::descriptor::buffer_view(table + u64::from(u.dword) * 4).map_or(0, |(a, _, _)| a)
                    }
                    _ => 0,
                };
                if kind == USER_VIEW_ADDRESS { address as u32 } else { (address >> 32) as u32 }
            }
            _ => 0,
        }
    }

    /// Draw state the draw needs besides the pipeline's: vertex and index
    /// views, topology, targets, viewports and the rest.
    fn graphics(&mut self, l: &ID3D12GraphicsCommandList, p: &PipelineInfo, indexed: bool, expanded: bool) -> bool {
        let mut views = [D3D12_VERTEX_BUFFER_VIEW::default(); 32];
        let mut n = 0;
        for (slot, view) in views.iter_mut().enumerate() {
            if p.slots & 1 << slot == 0 {
                continue;
            }
            n = slot + 1;
            let v = self.t.vertex[slot];
            if let Some((gpu, len)) = self.mirror(v.address, u64::from(v.size)) {
                *view = D3D12_VERTEX_BUFFER_VIEW { BufferLocation: gpu, SizeInBytes: len as u32, StrideInBytes: v.stride };
            }
        }
        // SAFETY: an open list; the views are in the mirror.
        unsafe {
            if n > 0 {
                l.IASetVertexBuffers(0, Some(&views[..n]));
            }
        }
        if indexed {
            let v = self.t.index;
            let Some((gpu, len)) = self.mirror(v.address, u64::from(v.size)) else {
                count(C::Unmirrored, 1);
                once!("translate: an index buffer that is not mirrored: the draw is left out");
                return false;
            };
            let view = D3D12_INDEX_BUFFER_VIEW { BufferLocation: gpu, SizeInBytes: len as u32, Format: DXGI_FORMAT(v.format as i32) };
            // SAFETY: an open list; the view is in the mirror.
            unsafe { l.IASetIndexBuffer(Some(&view)) };
        }
        // A mesh pipeline has no input assembly: the topology the list last
        // set is not its (2.8c review: a rectangle topology left over from an
        // earlier draw must not leave a mesh dispatch out).
        if !p.mesh {
            let topology = match self.t.topology {
                RECTANGLES if p.rects || expanded => 4,
                RECTANGLES => {
                    count(C::Rects, 1);
                    once!(pipeline = p.name, "translate: an indexed rectangle list without the rectangle stage is left out (counted)");
                    return false;
                }
                LINE_LOOP | QUADS | QUAD_STRIP => {
                    count(C::Quads, 1);
                    once!(topology = self.t.topology, "translate: a console topology with no host form (line loop, quads, quad strip) is left out (counted on `quads`)");
                    return false;
                }
                // Not set (D3D12's default is undefined): triangles.
                u32::MAX => 4,
                // D3D's: points, lines, strips, fans, the adjacency ones, patches.
                t @ (1..=6 | 10..=13 | 33..=64) => t,
                t => {
                    // A value the host does not know is never sent (the host
                    // layer would draw something else on a pipeline made for
                    // another kind: 2.8c).
                    count(C::UnknownTopology, 1);
                    once!(topology = t, "translate: a draw with a topology the host does not know is left out (counted)");
                    return false;
                }
            };
            if self.set.topology != Some(topology) {
                // SAFETY: an open list.
                unsafe { l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(topology as i32)) };
                self.set.topology = Some(topology);
            }
        }
        if !self.set.fixed {
            self.fixed(l);
        }
        if !self.set.targets && !self.bind_targets(l) {
            return false;
        }
        // States: what a barrier or copy since moved comes back for the draw
        // (a lookup per bound target).
        self.target_states(l);
        true
    }

    /// Viewports, scissors, blend factor, stencil reference, depth bounds.
    fn fixed(&mut self, l: &ID3D12GraphicsCommandList) {
        // SAFETY: an open list.
        unsafe {
            if !self.t.viewports.is_empty() {
                l.RSSetViewports(&self.t.viewports);
            }
            if !self.t.scissors.is_empty() {
                l.RSSetScissorRects(&self.t.scissors);
            }
            l.OMSetBlendFactor(self.t.blend.as_ref());
            if let Some(s) = self.t.stencil {
                l.OMSetStencilRef(s);
            }
            if let Some((min, max)) = self.t.depth_bounds
                && let Ok(l1) = l.cast::<ID3D12GraphicsCommandList1>()
            {
                l1.OMSetDepthBounds(min, max);
            }
        }
        self.set.fixed = true;
    }

    /// The title's targets onto host textures (views from the cache).
    fn bind_targets(&mut self, l: &ID3D12GraphicsCommandList) -> bool {
        let Some(cache) = targets() else {
            once!("translate: no target view heaps: draws go without targets");
            return false;
        };
        let records = self.t.targets.clone();
        let depth = self.t.depth;
        // A target slot without a texture keeps its place with a null
        // view (left out, the next target would move into it).
        let mut found: Vec<Option<(Arc<HostTexture>, [u32; 6])>> = Vec::new();
        for r in &records {
            let t = (r.resource != 0).then(|| self.texture(r.resource)).flatten();
            found.push(t.map(|t| {
                let d = target_desc(r, &t, false);
                (t, d)
            }));
        }
        while matches!(found.last(), Some(None)) {
            found.pop();
        }
        let depth = depth.and_then(|r| {
            let t = (r.resource != 0).then(|| self.texture(r.resource)).flatten()?;
            let d = target_desc(&r, &t, true);
            Some((t, d))
        });
        // The host refuses a view of a texture made without the flag.
        if found.iter().flatten().any(|(t, _)| t.host.flags & ALLOW_TARGET == 0)
            || depth.as_ref().is_some_and(|(t, _)| t.host.flags & ALLOW_DEPTH == 0)
        {
            count(C::NotTarget, 1);
            once!("translate: a target or depth view of a texture made without that use: the draw is left out");
            return false;
        }
        use crate::texture::state::host::{DEPTH_READ, DEPTH_WRITE, RENDER_TARGET};
        self.bound = found.iter().flatten().map(|(t, d)| (t.clone(), target_sub(d, false), RENDER_TARGET)).collect();
        if let Some((t, d)) = &depth {
            // A view that writes neither plane only tests.
            let state = if d[2] & 3 == 3 { DEPTH_READ } else { DEPTH_WRITE };
            self.bound.push((t.clone(), target_sub(d, true), state));
        }
        self.target_states(l);
        let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
        let rtvs: Vec<D3D12_CPU_DESCRIPTOR_HANDLE> =
            found.iter().map(|f| match f {
                Some((t, d)) => c.view(t, false, *d),
                None => c.null(),
            }).collect();
        let dsv = depth.as_ref().map(|(t, d)| c.view(t, true, *d));
        // SAFETY: an open list; the views were made under the lock, which is
        // held while the list copies them.
        unsafe {
            l.OMSetRenderTargets(
                rtvs.len() as u32,
                (!rtvs.is_empty()).then_some(rtvs.as_ptr()),
                false,
                dsv.as_ref().map(std::ptr::from_ref),
            )
        };
        drop(c);
        self.set.targets = true;
        true
    }

    /// The bound targets into target and depth states.
    fn target_states(&mut self, l: &ID3D12GraphicsCommandList) {
        use crate::texture::state::host::DEPTH_READ;
        for (t, sub, state) in self.bound.clone() {
            // A depth view that only tests keeps a state that also lets
            // shaders read the texture (the title's barrier put it there).
            if state == DEPTH_READ && self.rest.state(t.serial, rest_of(&t), sub) & DEPTH_READ != 0 {
                continue;
            }
            self.need(l, &t, sub, state);
        }
    }

    // ------------------------------------------------------------ calls

    fn barrier(&mut self, w: &[u64]) {
        let Some(l) = self.list() else { return };
        let n = w.first().copied().unwrap_or(0) as usize;
        let mut uav = false;
        for i in 0..n {
            let at = 1 + i * 4;
            let Some(b) = w.get(at..at + 4) else { break };
            let kind = b[0] as u32;
            let resource = b[1];
            match kind {
                // Transition: the texture into "after" (our model knows "before").
                0 => {
                    let sub = b[2] as u32;
                    let after = b[3] as u32;
                    match crate::resource::describe(crate::resource::ResourceRef(resource as usize)).map(|d| d.kind) {
                        Some(crate::resource::ResourceKind::Texture) => {
                            // (Filled textures rest in shader resource for our
                            // lists; their copies move them themselves.)
                            if let Some(t) = self.texture(resource)
                                && sub_ok(&t, sub)
                                && !t.filled
                            {
                                let state = crate::texture::desc::texture_state(after);
                                self.need(&l, &t, if sub == u32::MAX { ALL } else { sub }, state);
                            }
                        }
                        // Buffers live in the mirror: order shader writes.
                        _ => uav = true,
                    }
                }
                // Unordered access: every shader write before it.
                2 => uav = true,
                _ => {}
            }
        }
        if uav {
            Self::uav_barrier(&l);
        }
    }

    fn copy_buffer(&mut self, dst: u64, src: u64, len: u64) {
        let Some(card) = self.card else { return };
        if len == 0 || dst == 0 || src == 0 {
            return;
        }
        let Some(l) = self.list() else { return };
        // (A copy from or to a descriptor heap's own memory: counted.)
        crate::descriptor::count_over_heap_copy(dst, src, len);
        match card.record_copy(&l, dst, src, len) {
            Ok(route) => {
                use crate::memory::card::CopyRoute;
                let index = match route {
                    // (Card: the copy told the spine and recorded its own
                    // readback; its entry covers the destination. Carried:
                    // the same copy with no entry of its own, for want of
                    // staging room. Either way the destination is one of
                    // the piece's written ranges (`copied`, `end_piece`), so
                    // the next harvest's readback reads it back, and carries
                    // it while the staging is full.)
                    CopyRoute::Card(_) | CopyRoute::Carried => {
                        if self.instr {
                            crate::memory::instr::add(crate::memory::instr::N::DeclCopy, 1);
                            crate::memory::instr::add(crate::memory::instr::N::DeclCopyBytes, len);
                        }
                        crate::memory::writes_alive(dst, len, true);
                        self.told.push((dst, len));
                        self.copied.push((dst, len));
                        match route {
                            CopyRoute::Card(i) => Some(i),
                            _ => None,
                        }
                    }
                    CopyRoute::Readback(i) | CopyRoute::Cpu(i) => Some(i),
                };
                if let Some(index) = index {
                    self.piece.push(index);
                    self.entries.push(index);
                }
            }
            Err(e) => once!(%e, "translate: a title copy could not be recorded"),
        }
    }

    fn buffer_address(resource: u64) -> Option<(u64, u64)> {
        match crate::resource::describe(crate::resource::ResourceRef(resource as usize))?.kind {
            crate::resource::ResourceKind::Buffer { address, len } => Some((address, len)),
            crate::resource::ResourceKind::Texture => None,
        }
    }

    fn copy_resource(&mut self, dst: u64, src: u64) {
        use crate::texture::state::host::{COPY_DEST, COPY_SOURCE};
        match (Self::buffer_address(dst), Self::buffer_address(src)) {
            (Some((d, dl)), Some((s, sl))) => self.copy_buffer(d, s, dl.min(sl)),
            (None, None) => {
                let (Some(d), Some(s)) = (self.texture(dst), self.texture(src)) else { return };
                if !usable(&d) || !usable(&s) {
                    count(C::NotUploaded, 1);
                    return;
                }
                let Some(l) = self.list() else { return };
                self.need(&l, &d, ALL, COPY_DEST);
                self.need(&l, &s, ALL, COPY_SOURCE);
                // SAFETY: an open list; textures kept with the translation.
                unsafe { l.CopyResource(&d.texture, &s.texture) };
            }
            _ => {
                count(C::BufferTextureCopies, 1);
                once!("translate: a copy between a buffer and a texture is left out (counted)");
            }
        }
    }

    fn copy_texture(&mut self, w: &[u64]) {
        use crate::texture::state::host::{COPY_DEST, COPY_SOURCE};
        let word = |i: usize| w.get(i).copied().unwrap_or(0);
        let (x, y) = (word(0) as u32, (word(0) >> 32) as u32);
        let (z, boxed) = (word(1) as u32, (word(1) >> 32) != 0);
        // Locations: resource, kind, then four words.
        let loc = |at: usize| (word(at), word(at + 1) as u32, word(at + 2) as u32);
        let (dst, dst_kind, dst_sub) = loc(2);
        let (src, src_kind, src_sub) = loc(8);
        if dst_kind != 0 || src_kind != 0 {
            count(C::BufferTextureCopies, 1);
            once!("translate: a copy between a buffer and a texture is left out (counted)");
            return;
        }
        let (Some(d), Some(s)) = (self.texture(dst), self.texture(src)) else { return };
        if !usable(&d) || !usable(&s) {
            count(C::NotUploaded, 1);
            return;
        }
        if !sub_ok(&d, dst_sub) || !sub_ok(&s, src_sub) || (d.serial == s.serial && dst_sub == src_sub) {
            once!("translate: a texture copy naming a subresource the host texture lacks, or onto itself, is left out");
            return;
        }
        let Some(l) = self.list() else { return };
        self.need(&l, &d, dst_sub, COPY_DEST);
        self.need(&l, &s, src_sub, COPY_SOURCE);
        let location = |t: &HostTexture, sub: u32| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed interface pointer, not released (ManuallyDrop).
            pResource: unsafe { std::mem::transmute_copy(&t.texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
        };
        let (dl, sl) = (location(&d, dst_sub), location(&s, src_sub));
        let b = D3D12_BOX {
            left: word(14) as u32,
            top: (word(14) >> 32) as u32,
            front: word(15) as u32,
            right: (word(15) >> 32) as u32,
            bottom: word(16) as u32,
            back: (word(16) >> 32) as u32,
        };
        // SAFETY: an open list; textures kept with the translation.
        unsafe { l.CopyTextureRegion(&dl, x, y, z, &sl, boxed.then_some(&raw const b)) };
    }

    fn clear_rtv(&mut self, w: &[u64]) {
        use crate::texture::state::host::RENDER_TARGET;
        let n = w.first().copied().unwrap_or(0) as usize;
        let record = TargetRecord::parse(w.get(1..6).unwrap_or(&[]));
        let color: [f32; 4] = {
            let a = w.get(6).copied().unwrap_or(0);
            let b = w.get(7).copied().unwrap_or(0);
            [f32::from_bits(a as u32), f32::from_bits((a >> 32) as u32), f32::from_bits(b as u32), f32::from_bits((b >> 32) as u32)]
        };
        let rects = rects(w.get(8..).unwrap_or(&[]), n);
        let Some(t) = (record.resource != 0).then(|| self.texture(record.resource)).flatten() else { return };
        if t.host.flags & ALLOW_TARGET == 0 {
            count(C::NotTarget, 1);
            return;
        }
        let Some(cache) = targets() else { return };
        let Some(l) = self.list() else { return };
        let d = target_desc(&record, &t, false);
        self.need(&l, &t, target_sub(&d, false), RENDER_TARGET);
        let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
        let view = c.view(&t, false, d);
        // SAFETY: an open list; the view was made under the lock.
        unsafe { l.ClearRenderTargetView(view, &color, (!rects.is_empty()).then_some(&rects[..])) };
    }

    fn clear_dsv(&mut self, w: &[u64]) {
        use crate::texture::state::host::DEPTH_WRITE;
        let n = w.first().copied().unwrap_or(0) as usize;
        let flags = w.get(1).copied().unwrap_or(0);
        let depth = f32::from_bits(w.get(2).copied().unwrap_or(0) as u32);
        let record = TargetRecord::parse(w.get(3..8).unwrap_or(&[]));
        let rects = rects(w.get(8..).unwrap_or(&[]), n);
        let Some(t) = (record.resource != 0).then(|| self.texture(record.resource)).flatten() else { return };
        if t.host.flags & ALLOW_DEPTH == 0 {
            count(C::NotTarget, 1);
            return;
        }
        let Some(cache) = targets() else { return };
        let Some(l) = self.list() else { return };
        let mut d = target_desc(&record, &t, true);
        // A clear writes: no read-only flags.
        d[2] = 0;
        self.need(&l, &t, target_sub(&d, true), DEPTH_WRITE);
        let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
        let view = c.view(&t, true, d);
        // SAFETY: an open list; the view was made under the lock.
        unsafe {
            l.ClearDepthStencilView(
                view,
                D3D12_CLEAR_FLAGS(flags as u32 as i32 & 3),
                depth,
                (flags >> 32) as u8,
                (!rects.is_empty()).then_some(&rects[..]),
            )
        };
    }

    fn resolve(&mut self, w: &[u64]) {
        use crate::texture::state::host::{COPY_DEST, COPY_SOURCE};
        // (Resolve states are the copy states' neighbours; the host takes
        // RESOLVE_DEST 0x1000, RESOLVE_SOURCE 0x2000.)
        let _ = (COPY_DEST, COPY_SOURCE);
        let word = |i: usize| w.get(i).copied().unwrap_or(0);
        let (Some(d), Some(s)) = (self.texture(word(0)), self.texture(word(2))) else { return };
        if !sub_ok(&d, word(1) as u32) || !sub_ok(&s, word(3) as u32) || !usable(&d) || !usable(&s) {
            return;
        }
        let Some(l) = self.list() else { return };
        self.need(&l, &d, word(1) as u32, 0x1000);
        self.need(&l, &s, word(3) as u32, 0x2000);
        let format = crate::texture::desc::pc_format(word(4) as u32);
        // SAFETY: an open list; textures kept with the translation.
        unsafe { l.ResolveSubresource(&d.texture, word(1) as u32, &s.texture, word(3) as u32, DXGI_FORMAT(format as i32)) };
    }

    fn draw(&mut self, indexed: bool, w: &[u64]) {
        let word = |i: usize| w.get(i).copied().unwrap_or(0);
        let Some((l, p)) = self.prepare(false, false, None) else { return };
        // Rectangles without the pipeline's rectangle stage. shortcut: left
        // out, counted on `rects` (ledger, 2.8c): the CPU expansion
        // ([`Self::rectangles`]) reads the vertices when the list is closed,
        // not when it is submitted, so a list sent again with new vertices
        // would draw old ones; it moves to submission before it is used.
        if !p.mesh && !indexed && self.t.topology == RECTANGLES && !p.rects {
            count(C::Rects, 1);
            once!(pipeline = p.name, "translate: a rectangle list without the rectangle stage is left out (counted; CPU expansion is off until it reads at submission)");
            return;
        }
        let expand = false;
        if !self.graphics(&l, &p, indexed, expand) {
            return;
        }
        let (mut n, mut first) = (word(0) as u32, word(2) as u32);
        if expand {
            if !self.rectangles(&l, &p, first, n) {
                return;
            }
            (n, first) = (n / 3 * 6, 0);
        }
        // SAFETY: an open list with everything set.
        unsafe {
            if indexed {
                l.DrawIndexedInstanced(n, word(1) as u32, first, word(3) as i64 as i32, word(4) as u32);
            } else {
                l.DrawInstanced(n, word(1) as u32, first, word(3) as u32);
            }
        }
        self.commit();
        count(C::Draws, 1);
    }

    /// Binds vertex buffers holding the rectangles of the `n` vertices from
    /// `first` on as triangles (`primitive::expand_rects`), expanded now from
    /// title memory into upload memory (mirrored; it goes up with the
    /// batch's harvest). Refused, loudly, where a list writes the vertices
    /// on the card: title memory may not hold the card's bytes yet.
    fn rectangles(&mut self, l: &ID3D12GraphicsCommandList, p: &PipelineInfo, first: u32, n: u32) -> bool {
        let rects = u64::from(n / 3);
        if rects == 0 {
            return false;
        }
        for slot in 0..32u32 {
            let elements: Vec<(u32, u32)> =
                p.inputs.iter().filter(|e| e.slot == slot && !e.per_instance).map(|e| (e.offset, e.format)).collect();
            if elements.is_empty() {
                continue;
            }
            let v = self.t.vertex[slot as usize];
            let stride = u64::from(v.stride);
            let from = v.address + u64::from(first) * stride;
            let bytes = rects * 3 * stride;
            if v.address == 0 || stride == 0 || u64::from(first) * stride + bytes > u64::from(v.size) {
                count(C::Rects, 1);
                once!(slot, "translate: rectangle vertices outside their buffer: the draw is left out");
                return false;
            }
            if crate::memory::card_written(from, bytes) {
                count(C::RectsCardWritten, 1);
                static SAID: AtomicU64 = AtomicU64::new(0);
                if SAID.fetch_add(1, Relaxed) < 8 {
                    tracing::error!(
                        pipeline = p.name,
                        "translate: rectangle vertices the card writes cannot be expanded on the CPU: the draw is left out (first 8 said, all counted)"
                    );
                }
                return false;
            }
            let mut src = vec![0u8; bytes as usize];
            crate::memory::read_title(from, &mut src);
            let out = rects * 6 * stride;
            let Some(at) = crate::memory::allocate_upload(out, 256) else {
                count(C::Rects, 1);
                once!("translate: no upload memory for expanded rectangles: the draw is left out");
                return false;
            };
            self.kept.push(Box::new(Upload(at, out)));
            // SAFETY: upload memory of ours, `out` bytes, written only here.
            let dst = unsafe { std::slice::from_raw_parts_mut(at as *mut u8, out as usize) };
            crate::primitive::expand_rects(&src, dst, stride as usize, &elements);
            let Some((gpu, len)) = self.mirror(at, out) else {
                count(C::Unmirrored, 1);
                once!("translate: upload memory is not mirrored: expanded rectangles are left out");
                return false;
            };
            let view = D3D12_VERTEX_BUFFER_VIEW { BufferLocation: gpu, SizeInBytes: len as u32, StrideInBytes: v.stride };
            // SAFETY: an open list; the view is in the mirror.
            unsafe { l.IASetVertexBuffers(slot, Some(&[view])) };
        }
        count(C::RectsExpanded, 1);
        true
    }

    fn dispatch(&mut self, x: u32, y: u32, z: u32, flags: u32) {
        let threads = flags & THREAD_DIMENSIONS != 0;
        let Some((l, p)) = self.prepare(true, false, threads.then_some(x)) else { return };
        if hang_chain_off() && HANG_CHAIN.iter().any(|h| p.name.contains(h)) {
            count(C::HangChain, 1);
            once!(pipeline = p.name, "translate: VICTORY_HANG_CHAIN_OFF: a dispatch of the hanging compute chain is left out");
            return;
        }
        let size = threads.then(|| p.stages.first().and_then(|s| s.translated().threads)).flatten();
        if threads && size.is_none() {
            count(C::WrongKind, 1);
            once!(pipeline = p.name, "translate: a dispatch counted in threads of a program whose group size is unknown is left out");
            return;
        }
        let [x, y, z] = size.map_or([x, y, z], |s| [x.div_ceil(s[0].max(1)), y.div_ceil(s[1].max(1)), z.div_ceil(s[2].max(1))]);
        if x > 65_535 || y > 65_535 || z > 65_535 {
            once!(x, y, z, "translate: a dispatch of more groups than the host takes: cut to 65,535");
        }
        #[cfg(feature = "diagnostics")]
        let mark = {
            self.marks.1 += 1;
            crate::list::marks::before(&self.device, &l, self.marks.0, self.marks.1, &p.name, [x, y, z])
        };
        // SAFETY: an open list with everything set (the host takes 65,535).
        unsafe { l.Dispatch(x.min(65_535), y.min(65_535), z.min(65_535)) };
        #[cfg(feature = "diagnostics")]
        crate::list::marks::after(&l, mark);
        self.commit();
        count(C::Dispatches, 1);
    }

    fn dispatch_mesh(&mut self, x: u32, y: u32, z: u32) {
        let Some((l, p)) = self.prepare(false, true, None) else { return };
        if !self.graphics(&l, &p, false, false) {
            return;
        }
        let Ok(l6) = l.cast::<ID3D12GraphicsCommandList6>() else { return };
        // SAFETY: an open list with everything set (the host takes 65,535).
        // (The host takes 65,535 groups a dimension and 2^22 in all.)
        let (x, y, z) = (x.clamp(1, 65_535), y.clamp(1, 65_535), z.clamp(1, 65_535));
        let x = x.min(((1u64 << 22) / (u64::from(y) * u64::from(z))).max(1) as u32);
        let y = if u64::from(x) * u64::from(y) * u64::from(z) > 1 << 22 { ((1u64 << 22) / u64::from(z)).max(1) as u32 } else { y };
        let z = if u64::from(x) * u64::from(y) * u64::from(z) > 1 << 22 { 1 } else { z };
        unsafe { l6.DispatchMesh(x, y, z) };
        self.commit();
        count(C::Draws, 1);
    }
}

impl Drop for Recorder {
    /// A recording whose translation never finished (a panic on the worker):
    /// its readback entries are released and every range it told the spine
    /// goes up whole again (no readback of it will land).
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        for i in self.entries.drain(..) {
            #[cfg(windows)]
            crate::memory::readback::release(i);
        }
        for &(address, len) in self.told.iter().chain(&self.copied) {
            // resend: the recorder died half way (a panic). Which of its
            // pieces were sent, and whether their ranges reached the
            // hand-over for a readback, is not known here: the card may have
            // written these ranges with nothing to read them back.
            crate::memory::resend_from(crate::memory::instr::Src::RecorderDrop, address, len);
        }
        for &(address, len) in &self.told {
            crate::memory::writes_alive(address, len, false);
        }
    }
}

/// Ranges a translation writes, alive with it (`memory::writes_alive`).
struct Alive(Vec<(u64, u64)>);

impl Drop for Alive {
    fn drop(&mut self) {
        for &(a, len) in &self.0 {
            crate::memory::writes_alive(a, len, false);
        }
    }
}

/// Upload memory of expanded rectangles, given back with the translation
/// (after the last batch that read it has landed).
struct Upload(u64, u64);

impl Drop for Upload {
    fn drop(&mut self) {
        crate::memory::free_upload(self.0, self.1);
    }
}

/// Holds a host object with the translation.
struct Keep<T>(T);
// SAFETY: D3D12 objects are free-threaded.
unsafe impl<T> Send for Keep<T> {}
// SAFETY: as above.
unsafe impl<T> Sync for Keep<T> {}

/// The state a host texture rests in when a host list of ours runs. A
/// filled texture: shader resource (its uploads leave it there, and its first
/// upload is card work of the harvest sent before any batch that names it;
/// its `state` field changes at that upload, after a list may have been
/// translated). A written texture: `HostTexture::state`, which only uploads,
/// presents and the bench move, and put back.
fn rest_of(t: &HostTexture) -> u32 {
    t.state.load(Relaxed)
}

/// Whether a list of ours may use `t` by its state now: a texture the card
/// writes always; a filled one only once an upload has put it in shader
/// resource (its `state` then; a texture never uploaded, or given up on,
/// still rests where it was made, and its first upload, recorded by a later
/// harvest, would move it under the list).
fn usable(t: &HostTexture) -> bool {
    !t.filled || t.state.load(Relaxed) == crate::texture::desc::legal_for(t.host.flags, crate::texture::state::host::SHADER_RESOURCE)
}

/// Whether `sub` names a subresource of `t` (both planes of a depth texture
/// with stencil counted).
fn sub_ok(t: &HostTexture, sub: u32) -> bool {
    sub == ALL || sub < t.subresources().saturating_mul(2)
}

/// Whether the shader adds a bias to the root view of `slot` (it begins on
/// 16 bytes of the mirror then).
fn biased(t: &crate::pipeline::Translated, slot: u8) -> bool {
    t.host.user_data.iter().any(|u| u.slot == slot && u.root == RootType::Other(victory_shader::emit::USER_VIEW_BIAS))
}

/// `n` rectangles from words (16 bytes each).
fn rects(w: &[u64], n: usize) -> Vec<RECT> {
    (0..n)
        .filter_map(|i| {
            let a = *w.get(i * 2)?;
            let b = *w.get(i * 2 + 1)?;
            Some(RECT { left: a as u32 as i32, top: (a >> 32) as u32 as i32, right: b as u32 as i32, bottom: (b >> 32) as u32 as i32 })
        })
        .collect()
}

/// The f32s of words.
fn floats(w: &[u64], n: usize) -> Vec<f32> {
    (0..n).map(|i| f32::from_bits((w.get(i / 2).copied().unwrap_or(0) >> (32 * (i % 2))) as u32)).collect()
}

impl Sink for Recorder {
    fn call(&mut self, o: u64, w: &[u64]) {
        let word = |i: usize| w.get(i).copied().unwrap_or(0);
        match o {
            op::RESET | op::SET_PIPELINE => {
                self.t.pipeline = word(1);
                if o == op::RESET {
                    // A reset starts the title's state afresh (D3D12).
                    let pipeline = self.t.pipeline;
                    self.t = Title { pipeline, topology: u32::MAX, ..Title::default() };
                    self.set = Set::default();
                }
            }
            op::TOPOLOGY => self.t.topology = word(0) as u32,
            op::STENCIL_REF => {
                self.t.stencil = Some(word(0) as u32);
                self.set.fixed = false;
            }
            op::DEPTH_BOUNDS => {
                self.t.depth_bounds = Some((f32::from_bits(word(0) as u32), f32::from_bits(word(1) as u32)));
                self.set.fixed = false;
            }
            op::COMPUTE_ROOT | op::GRAPHICS_ROOT => {
                let k = usize::from(o == op::COMPUTE_ROOT);
                if self.t.signatures[k] != word(0) {
                    self.t.signatures[k] = word(0);
                    self.t.roots[k].clear();
                }
            }
            op::COMPUTE_TABLE | op::GRAPHICS_TABLE => self.t.set(o == op::COMPUTE_TABLE, word(0) as u32, Root::Table(word(1))),
            op::COMPUTE_CONSTANT | op::GRAPHICS_CONSTANT => {
                let compute = o == op::COMPUTE_CONSTANT;
                let (slot, value, offset) = (word(0) as u32, word(1) as u32, word(2) as usize);
                // (A root signature holds 64 dwords.)
                if offset >= 64 {
                    return;
                }
                let mut c = match self.t.root(compute, slot as u8) {
                    Root::Constants(c) => c.clone(),
                    _ => Vec::new(),
                };
                if c.len() <= offset {
                    c.resize(offset + 1, 0);
                }
                c[offset] = value;
                self.t.set(compute, slot, Root::Constants(c));
            }
            op::COMPUTE_CONSTANTS | op::GRAPHICS_CONSTANTS => {
                let compute = o == op::COMPUTE_CONSTANTS;
                let (slot, offset, n) = (word(0) as u32, (word(0) >> 32) as usize, word(1) as usize);
                if offset + n > 64 {
                    return;
                }
                let values: Vec<u32> = (0..n).map(|i| (word(2 + i / 2) >> (32 * (i % 2))) as u32).collect();
                let mut c = match self.t.root(compute, slot as u8) {
                    Root::Constants(c) => c.clone(),
                    _ => Vec::new(),
                };
                if c.len() < offset + n {
                    c.resize(offset + n, 0);
                }
                c[offset..offset + n].copy_from_slice(&values);
                self.t.set(compute, slot, Root::Constants(c));
            }
            op::COMPUTE_CBV | op::COMPUTE_SRV | op::COMPUTE_UAV => self.t.set(true, word(0) as u32, Root::View(word(1))),
            op::GRAPHICS_CBV | op::GRAPHICS_SRV | op::GRAPHICS_UAV => self.t.set(false, word(0) as u32, Root::View(word(1))),
            op::HEAPS => self.t.heaps = w.iter().copied().filter(|&s| s != 0).collect(),
            op::VIEWPORTS => {
                let n = (word(0) as usize).min(16);
                let f = floats(w.get(1..).unwrap_or(&[]), n * 6);
                self.t.viewports = f
                    .chunks_exact(6)
                    .map(|v| D3D12_VIEWPORT { TopLeftX: v[0], TopLeftY: v[1], Width: v[2], Height: v[3], MinDepth: v[4], MaxDepth: v[5] })
                    .collect();
                self.set.fixed = false;
            }
            op::SCISSORS => {
                self.t.scissors = rects(w.get(1..).unwrap_or(&[]), (word(0) as usize).min(16));
                self.set.fixed = false;
            }
            op::BLEND_FACTOR => {
                self.t.blend = (word(0) != 0).then(|| {
                    let f = floats(w.get(1..).unwrap_or(&[]), 4);
                    [f[0], f[1], f[2], f[3]]
                });
                self.set.fixed = false;
            }
            op::INDEX_BUFFER => {
                self.t.index = if word(0) != 0 {
                    IndexView { address: word(1), size: word(2) as u32, format: (word(2) >> 32) as u32 }
                } else {
                    IndexView::default()
                };
            }
            op::VERTEX_BUFFERS => {
                let (start, n, given) = (word(0) as u32 as usize, (word(0) >> 32) as usize, word(1) != 0);
                for i in 0..n {
                    let Some(v) = self.t.vertex.get_mut(start + i) else { break };
                    *v = if given {
                        VertexView { address: word(2 + i * 2), size: word(3 + i * 2) as u32, stride: (word(3 + i * 2) >> 32) as u32 }
                    } else {
                        VertexView::default()
                    };
                }
            }
            op::TARGETS => {
                let (n, present, has_depth) = (word(0) as usize, word(1), word(2) != 0);
                let records = w.get(3..).unwrap_or(&[]);
                self.t.targets = (0..n)
                    .map(|i| if present & 1 << i != 0 { TargetRecord::parse(records.get(i * 5..).unwrap_or(&[])) } else { TargetRecord::default() })
                    .collect();
                self.t.depth = has_depth.then(|| TargetRecord::parse(records.get(n * 5..).unwrap_or(&[])));
                self.set.targets = false;
                self.bound.clear();
            }
            op::CLEAR_RTV => self.clear_rtv(w),
            op::CLEAR_DSV => self.clear_dsv(w),
            op::DRAW => self.draw(false, w),
            op::DRAW_INDEXED => self.draw(true, w),
            op::DISPATCH => self.dispatch(word(0) as u32, word(1) as u32, word(2) as u32, 0),
            op::DISPATCH_X => self.dispatch(word(0) as u32, word(1) as u32, word(2) as u32, word(3) as u32),
            op::DISPATCH_MESH => self.dispatch_mesh(word(0) as u32, word(1) as u32, word(2) as u32),
            op::DISPATCH_MESH_X => {
                if word(2) != 0 {
                    count(C::Indirect, 1);
                    once!("translate: an indirect mesh dispatch is left out (2.9)");
                } else {
                    self.dispatch_mesh(word(0) as u32, 1, 1);
                }
            }
            op::EXECUTE_INDIRECT => {
                count(C::Indirect, 1);
                let n = COUNT[C::Indirect as usize].load(Relaxed);
                if n == 1 || n.is_multiple_of(1000) {
                    tracing::info!(n, "translate: ExecuteIndirect is left out (session 2.9's), counted");
                }
            }
            op::COPY_BUFFER => {
                let (dst, src) = (Self::buffer_address(word(0)), Self::buffer_address(word(2)));
                if let (Some((d, dl)), Some((s, sl))) = (dst, src) {
                    let len = word(4).min(dl.saturating_sub(word(1))).min(sl.saturating_sub(word(3)));
                    self.copy_buffer(d + word(1), s + word(3), len);
                }
            }
            op::COPY_MEMORY => self.copy_buffer(word(0), word(1), word(2)),
            op::COPY_RESOURCE | op::COPY_RESOURCE_X => self.copy_resource(word(0), word(1)),
            op::COPY_TEXTURE => self.copy_texture(w),
            op::RESOLVE => self.resolve(w),
            op::BARRIER => self.barrier(w),
            op::BARRIER_GROUPS | op::SYNC => {
                if let Some(l) = self.list() {
                    Self::uav_barrier(&l);
                }
            }
            // Queries are answered at the landing; upload memory is mirrored.
            _ => {}
        }
    }

    fn end_piece(&mut self) -> super::PieceEnd {
        count(C::Pieces, 1);
        // What the piece writes, merged (card-route copy destinations too):
        // read back once per harvest after the piece is sent
        // (`memory::narrow`), not here.
        let copied = std::mem::take(&mut self.copied);
        for &(a, len) in &copied {
            self.written.add(a, len);
            if self.instr {
                self.written_by_set.add(a, len);
            }
        }
        let written = self.written.take();
        count(C::Written, written.len() as u64);
        count(C::WrittenBytes, written.iter().map(|w| w.1).sum());
        {
            // Instruments (2.8b), once a piece: what the piece declares, and
            // (only with `VICTORY_INSTR=1`: it is gathered per draw) what it
            // would by the programs' write sets alone (counted, not declared).
            use crate::memory::instr::{N, add};
            add(N::DeclPieceRanges, written.len() as u64);
            add(N::DeclPieceBytes, written.iter().map(|w| w.1).sum());
            if self.instr {
                let by_set = self.written_by_set.take();
                add(N::SetPieceRanges, by_set.len() as u64);
                add(N::SetPieceBytes, by_set.iter().map(|w| w.1).sum());
            }
        }
        let Some(o) = self.open.take() else {
            // Nothing was recorded: nothing written, nothing to read back
            // but the copies' own entries (CPU copies).
            let landing = self.piece.drain(..).map(|i| Landing::Readback(i, HarvestEpoch(0))).collect();
            return super::PieceEnd { host: None, landing, written: Arc::new(written) };
        };
        let l = o.list.clone();
        // Textures back to their rest.
        let back = self.rest.end();
        self.barriers(&l, &back);
        // SAFETY: our open list.
        let host = match unsafe { l.Close() } {
            Ok(()) => Some(Arc::new(HostList { list: o.list, allocator: Some(o.allocator) })),
            Err(e) => {
                count(C::Failed, 1);
                once!(%e, "translate: a host list did not close (a command in it was invalid): the piece runs nothing");
                // Its card copies never run: nothing of them may land, and
                // what it would have written goes up whole again.
                self.piece.clear();
                for &(address, len) in &written {
                    // resend: the piece's list never runs and hands no range
                    // over (`written` is returned empty), but its ranges were
                    // told card-written, and its card-route copies made
                    // readback entries that are dropped above: no readback
                    // will come for them. Whole, so that mirror, "last sent"
                    // and title memory agree again.
                    crate::memory::resend_from(crate::memory::instr::Src::ListFailed, address, len);
                }
                self.set = Set::default();
                return super::PieceEnd { host: None, landing: Vec::new(), written: Arc::default() };
            }
        };
        self.set = Set::default();
        let landing = self.piece.drain(..).map(|i| Landing::Readback(i, HarvestEpoch(0))).collect();
        super::PieceEnd { host, landing, written: Arc::new(written) }
    }

    fn finish(self: Box<Self>, t: &mut Translated) {
        let mut me = *self;
        me.finished = true;
        t.readbacks.0.append(&mut me.entries);
        // While the translation lives, its tiles' sync copies stay exact.
        me.kept.push(Box::new(Alive(std::mem::take(&mut me.told))));
        me.kept.extend(me.textures.drain().map(|(_, t)| Box::new(t) as Box<dyn std::any::Any + Send + Sync>));
        t.kept.0.append(&mut me.kept);
        line();
    }
}

/// A translation panicked (counted on the translate line).
pub(crate) fn note_panic() {
    count(C::Panics, 1);
}
