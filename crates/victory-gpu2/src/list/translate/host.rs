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
//! - a dispatch of the ray-tracing structure builder (never run, the old
//!   core's rule: `memory::address`), one that reads title memory by address
//!   with no directory or run, or a root view that is not mirrored;
//! - indexed rectangle lists drawn without the pipeline's rectangle stage
//!   (direct ones are expanded at translation: [`Recorder::rectangles`]),
//!   rectangles whose vertices the card writes (refused loudly), and quads
//!   (shortcut: 2.9);
//! - copies between buffers and textures (shortcut: 2.9);
//! - indirect executions the clamps cannot take (`host/indirect.rs`, C4).
//!
//! Layout (Wave C preparation): this file holds the recorder, its counters
//! and the title's state, and routes each call ([`Sink::call`]) to the file
//! of its family: `host/state.rs` (state-setting calls), `bind.rs` (binding
//! for a draw or dispatch), `targets.rs` (targets, depth, clears),
//! `barrier.rs`, `copy.rs` (copies, resolves), `draw.rs` (direct draws and
//! dispatches) and `indirect.rs` (`ExecuteIndirect`, indirect mesh
//! dispatches).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use victory_shader::RootType;
use victory_shader::emit::{SLOT_FAULTS, SLOT_HEAP_GUARD, SLOT_MEMORY, SLOT_STRIDES, SLOT_TABLE_STRIDES};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::Interface;

use crate::memory::asks::Asker;

use super::super::record::{Held, NO_PIPELINE, op};
use super::super::{Recorded, Translated};
use super::rest::{ALL, Move, Rest};
use super::{Sink, checks, ranges::Ranges};
use crate::line::{HostList, Landing};
use crate::memory::{HarvestEpoch, ReadbackIndex};
use crate::pipeline::PipelineInfo;
use crate::texture::{Ask, HostTexture};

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
    /// By-address users left out: with no directory or run (M3), and the
    /// structure builder's dispatches (never run, the old core's rule).
    Memory,
    Builder,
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
    Failed,
    /// Indirect executions run (C4; also in `Draws` / `Dispatches`), and of
    /// them the indirect mesh dispatches (`DispatchMeshX`) asked for.
    IndirectRan,
    IndirectMeshX,
    /// Indirect executions left out (all also in `Indirect`), by reason
    /// (`host/indirect.rs`).
    IndirectOff,
    IndirectLayout,
    IndirectNoClamp,
    IndirectUnmirrored,
    /// Passes that found no free chunk (their executions in `IndirectNoClamp`).
    ArenaFull,
    /// Clamp passes recorded, and executions placed in them.
    ClampPasses,
    ClampJobs,
    /// Indirect executions placed in a pass and then not run, for the
    /// reasons a direct one would not run (no pipeline, no heap, the hang
    /// chain, ...: counted there too). Their records are still charged.
    IndirectNotRun,
    /// C5: copies between a buffer's placed footprint and a texture made,
    /// into the texture (up) and out of it (back); and left out (all also in
    /// `BufferTextureCopies`) by reason.
    BtUp,
    BtBack,
    BtUnaligned,
    BtFormat,
    BtUnmirrored,
    BtResource,
    BtOther,
    /// C5: of `BtBack`, those staged into memory no mirror region covers;
    /// left out: copies into a texture from such memory.
    BtBackStaged,
    BtUnmirroredUp,
    /// C5: water-kind textures copied back at a piece's end, and left out.
    WaterBack,
    WaterOff,
}
const COUNTERS: usize = C::WaterOff as usize + 1;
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
    let a = crate::memory::address::counts();
    tracing::info!(
        target: "translate",
        "translate: recordings {} pieces {} draws {} dispatches {} rects expanded {} | left out: no pipeline {} wrong kind {} no heap {} memory by address {} builder {} \
         unmirrored {} indirect {} rects {} (card-written {}) quads {} not-a-target {} not-uploaded {} buffer-texture copies {} (unaligned {} format {} unmirrored {} unmirrored up {} resource {} other {}) | buffer-texture made: up {} back {} (staged {}) | water read backs {} (left out {}) | target views made {} | written ranges {} ({:.1} MB) table UAVs {} \
         | indirect ran {} (mesh-x asked {}) clamp passes {} placed {} not run {} | indirect left out: off {} layout {} no-clamp {} (arena full {}) unmirrored {} | failed lists {} panics {} | guards: outside {} fallback-heap draws {} unknown-topology draws {} hang-chain dispatches {} | readbacks sent alone {} (harvests asked for carried ranges {}) | protocol: release-before-landing {} out-of-order {} threads {} unread-written {} shared-staging {} | ambient stand-in (since the start): resolve {} radiance {} air {} not followed {} | translated again (since the start) {} | by address (since the start): reads {} builds {} faults {} made {} refused {} back {} pages {}",
        d(C::Recordings),
        d(C::Pieces),
        d(C::Draws),
        d(C::Dispatches),
        d(C::RectsExpanded),
        d(C::NoPipeline),
        d(C::WrongKind),
        d(C::NoHeap),
        d(C::Memory),
        d(C::Builder),
        d(C::Unmirrored),
        d(C::Indirect),
        d(C::Rects),
        d(C::RectsCardWritten),
        d(C::Quads),
        d(C::NotTarget),
        d(C::NotUploaded),
        d(C::BufferTextureCopies),
        d(C::BtUnaligned),
        d(C::BtFormat),
        d(C::BtUnmirrored),
        d(C::BtUnmirroredUp),
        d(C::BtResource),
        d(C::BtOther),
        d(C::BtUp),
        d(C::BtBack),
        d(C::BtBackStaged),
        d(C::WaterBack),
        d(C::WaterOff),
        d(C::TargetViews),
        d(C::Written),
        d(C::WrittenBytes) as f64 / 1e6,
        d(C::TableUavs),
        d(C::IndirectRan),
        d(C::IndirectMeshX),
        d(C::ClampPasses),
        d(C::ClampJobs),
        d(C::IndirectNotRun),
        d(C::IndirectOff),
        d(C::IndirectLayout),
        d(C::IndirectNoClamp),
        d(C::ArenaFull),
        d(C::IndirectUnmirrored),
        d(C::Failed),
        c[C::Panics as usize],
        d(C::Outside),
        d(C::FallbackHeap),
        d(C::UnknownTopology),
        d(C::HangChain),
        crate::line::order::ALONE.load(Relaxed),
        crate::line::order::CARRIED_ASKS.load(Relaxed),
        v[0],
        v[1],
        v[2],
        v[3],
        v[4],
        crate::ambient::COUNTS[0].load(Relaxed),
        crate::ambient::COUNTS[1].load(Relaxed),
        crate::ambient::COUNTS[2].load(Relaxed),
        crate::ambient::COUNTS[3].load(Relaxed),
        super::again_made(),
        a[0],
        a[1],
        a[2],
        a[3],
        a[4],
        a[5],
        a[6],
    );
}

// ---------------------------------------------------------------- the families

// One file per family of calls (after the counters and `once!`, which they use).
mod barrier;
mod bind;
mod copy;
mod draw;
mod indirect;
mod state;
mod targets;
mod water;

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
    /// C5: water-kind textures the piece's shaders write (resource objects).
    water: Vec<usize>,
    /// C5: unordered-view resources found not of a water kind (this recording).
    not_water: std::collections::HashSet<usize>,
    /// The recording's translation was handed over ([`Sink::finish`]).
    finished: bool,
    /// Readback entries of the open piece, in recording order (landings).
    piece: Vec<ReadbackIndex>,
    /// Every entry of the recording (released with it).
    entries: Vec<ReadbackIndex>,
    kept: Vec<Box<dyn std::any::Any + Send + Sync>>,
    /// Indirect executions' clamps (C4, `host/indirect.rs`).
    ind: indirect::Ind,
    /// Title memory by address (M3): what this recording made ready, once
    /// each (kind, page or address: the old core's `first_use`), and the
    /// run's slot for the stage being bound.
    named: std::collections::HashSet<(u8, u64)>,
    memory_base: u32,
    /// Pipelines asked for and still being made (their draws left out): the
    /// recording may be translated again once they settle (C6, `Waits`).
    waits: Vec<crate::pipeline::Held>,
    /// Card profile (a measurement branch, `VICTORY_CARD_PROFILE`): the open
    /// piece's stamps, and the kind and pipeline of the call being recorded.
    prof: Option<crate::list::profile::Piece>,
    prof_key: (u8, u64),
    /// The read scope (`memory::scope`; on unless `VICTORY_SCOPE` is `all`):
    /// the title memory the open piece names (`mirror` takes `&self`), and
    /// whether it holds a program whose reads cannot be named.
    scope_on: bool,
    scope_reads: std::sync::Mutex<Vec<(u64, u64)>>,
    scope_wide: bool,
    /// Dispatch marks (2.8e, diagnostics): the recording's number and its
    /// dispatches so far.
    #[cfg(feature = "diagnostics")]
    marks: (u64, u32),
    /// The recording's list (chain probe and view check: numbers count per list).
    #[cfg(feature = "diagnostics")]
    list_id: usize,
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
            water: Vec::new(),
            not_water: std::collections::HashSet::new(),
            finished: false,
            piece: Vec::new(),
            entries: Vec::new(),
            kept: Vec::new(),
            ind: indirect::Ind::default(),
            named: Default::default(),
            memory_base: 0,
            waits: Vec::new(),
            prof: None,
            prof_key: (crate::list::profile::SETUP, crate::list::profile::NONE),
            scope_on: crate::memory::scope::recording(),
            scope_reads: std::sync::Mutex::new(Vec::new()),
            scope_wide: false,
            #[cfg(feature = "diagnostics")]
            marks: (recorded.number, 0),
            #[cfg(feature = "diagnostics")]
            list_id: {
                if crate::list::probe::view_check_on() {
                    crate::list::probe::views_begin(recorded.list, recorded.number);
                }
                recorded.list
            },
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
                // (Card profile: the list's first stamp, for the call that made it.)
                self.prof = crate::list::profile::Piece::begin();
                if let Some(p) = &mut self.prof {
                    p.mark(&l, self.prof_key);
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

    /// The host pipeline of held pipeline `index`, asked once per
    /// translation (`Held::info` waits at most the frame's budget, never for
    /// one given up on). A miss for a pipeline still being made is noted
    /// (`waits`): the recording is translated again once it has settled, if
    /// the title submits it again by then (C6, `translate::again`).
    fn info(&mut self, index: u64) -> Option<Arc<PipelineInfo>> {
        if let Some(i) = self.infos.get(&index) {
            return i.clone();
        }
        let held = self.held.get(index);
        let info = held.and_then(|h| h.info());
        match (&info, held) {
            (Some(i), _) => self.kept.push(Box::new(i.clone())),
            (None, Some(h)) if !h.settled() => self.waits.push(h.clone()),
            (None, _) => {}
        }
        self.infos.insert(index, info.clone());
        info
    }

    /// The host texture of title resource `resource`, kept with the
    /// translation.
    fn texture(&mut self, resource: u64, ask: crate::texture::Ask) -> Option<Arc<HostTexture>> {
        let t = crate::texture::of_resource_by(crate::resource::ResourceRef(resource as usize), 0, ask)?;
        self.textures.entry(t.serial).or_insert_with(|| t.clone());
        Some(t)
    }

    /// The card address and length of `[address, address + want)` cut at
    /// its region's end, bound now if it is not (its contents go up with the
    /// batch's harvest, asked after translation). None if not mirrored.
    fn mirror(&self, address: u64, want: u64, who: Asker) -> Option<(u64, u64)> {
        let card = self.card?;
        if address == 0 || want == 0 {
            return None;
        }
        let len = want.min(crate::memory::region_rest(address)?);
        // (The read scope: every root, vertex and index view, indirect
        // argument and rect comes through here.)
        self.scope_read(address, len);
        // (A reader of a descriptor heap's own bytes on the card, if this is
        // heap memory: counted. One load while no placed heap is noted,
        // three for memory outside every heap's span.)
        crate::descriptor::count_over_heap_root(address, len);
        let r = crate::memory::locate(address, len)
            .or_else(|| crate::memory::make_resident_as(address, len, who).then(|| crate::memory::locate(address, len)).flatten())?;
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
        // Arguments the open clamp batch bounded may be written from here on.
        self.ind.batching.work(self.ind.compute, self.ind.stores);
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
/// A filled copy made from a later level than the title's level 0 (C8): its
/// subresources are not the title's, so a copy or resolve naming it is left
/// out (counted, `smaller_left_out` on the texture line). Lists ask for
/// textures from level 0, so this is one the room kept smaller.
///
/// shortcut: copies and resolves of a smaller copy are left out (ledger).
fn smaller(t: &HostTexture) -> bool {
    let s = t.base != 0;
    if s {
        crate::texture::SMALLER_LEFT_OUT.fetch_add(1, Relaxed);
        once!("translate: a copy or resolve of a texture made smaller for room is left out (counted)");
    }
    s
}

fn usable(t: &HostTexture) -> bool {
    !t.filled || t.state.load(Relaxed) == crate::texture::desc::legal_for(t.host.flags, crate::texture::state::host::SHADER_RESOURCE)
}

/// Whether `sub` names a subresource of `t` (both planes of a depth texture
/// with stencil counted).
fn sub_ok(t: &HostTexture, sub: u32) -> bool {
    // (A smaller copy's subresources are not the title's: C8, `smaller`.)
    t.base == 0 && (sub == ALL || sub < t.subresources().saturating_mul(2))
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
        if crate::list::profile::every() != 0 {
            // (Card profile: a stamp where the kind of call or the pipeline changes.)
            use crate::list::profile as pf;
            let kind = match o {
                op::DRAW | op::DRAW_INDEXED => pf::DRAW,
                op::DISPATCH | op::DISPATCH_X => pf::DISPATCH,
                op::DISPATCH_MESH | op::DISPATCH_MESH_X => pf::MESH,
                op::EXECUTE_INDIRECT => pf::INDIRECT,
                op::COPY_BUFFER | op::COPY_MEMORY | op::COPY_RESOURCE | op::COPY_RESOURCE_X | op::COPY_TEXTURE => pf::COPY,
                op::CLEAR_RTV | op::CLEAR_DSV => pf::CLEAR,
                op::RESOLVE => pf::RESOLVE,
                op::BARRIER | op::BARRIER_GROUPS | op::SYNC => pf::BARRIER,
                _ => u8::MAX,
            };
            if kind != u8::MAX {
                let uses = matches!(kind, pf::DRAW | pf::DISPATCH | pf::MESH | pf::INDIRECT);
                self.prof_key = (kind, if uses { self.t.pipeline } else { pf::NONE });
                if let (Some(p), Some(open)) = (&mut self.prof, &self.open) {
                    p.mark(&open.list, self.prof_key);
                }
            }
        }
        match o {
            op::CLEAR_RTV => self.clear_rtv(w),
            op::CLEAR_DSV => self.clear_dsv(w),
            op::DRAW => self.draw(false, w),
            op::DRAW_INDEXED => self.draw(true, w),
            op::DISPATCH => self.dispatch(word(0) as u32, word(1) as u32, word(2) as u32, 0),
            op::DISPATCH_X => self.dispatch(word(0) as u32, word(1) as u32, word(2) as u32, word(3) as u32),
            op::DISPATCH_MESH => self.dispatch_mesh(word(0) as u32, word(1) as u32, word(2) as u32),
            op::DISPATCH_MESH_X => self.dispatch_mesh_x(w),
            op::EXECUTE_INDIRECT => self.execute_indirect(w),
            op::COPY_BUFFER => self.copy_buffer_region(w),
            op::COPY_MEMORY => self.copy_buffer(word(0), word(1), word(2)),
            op::COPY_RESOURCE | op::COPY_RESOURCE_X => self.copy_resource(word(0), word(1)),
            op::COPY_TEXTURE => self.copy_texture(w),
            op::RESOLVE => self.resolve(w),
            op::BARRIER => self.barrier(w),
            op::BARRIER_GROUPS | op::SYNC => {
                self.ind.batching.synced();
                if let Some(l) = self.list() {
                    Self::uav_barrier(&l);
                }
            }
            // Title state, and calls the list does not record.
            _ => self.state(o, w),
        }
    }

    fn end_piece(&mut self) -> super::PieceEnd {
        count(C::Pieces, 1);
        // What the piece names (`memory::scope`), for the harvest it waits for.
        let reads = if self.scope_on {
            let ranges = std::mem::take(&mut *self.scope_reads.lock().unwrap_or_else(|e| e.into_inner()));
            Arc::new(crate::memory::scope::Reads::new(ranges, std::mem::take(&mut self.scope_wide)))
        } else {
            Arc::default()
        };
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
        // C5: the water textures the piece wrote, into staging, before the
        // textures go back to rest.
        self.water_back();
        let mut prof = self.prof.take();
        self.prof_key = (crate::list::profile::SETUP, crate::list::profile::NONE);
        let Some(o) = self.open.take() else {
            // Nothing was recorded: nothing written, nothing to read back
            // but the copies' own entries (CPU copies).
            let landing = self.piece.drain(..).map(|i| Landing::Readback(i, HarvestEpoch(0))).collect();
            return super::PieceEnd { host: None, landing, written: Arc::new(written), reads };
        };
        let l = o.list.clone();
        // (Card profile: what follows is the piece's end.)
        if let Some(p) = &mut prof {
            p.mark(&l, (crate::list::profile::END, crate::list::profile::NONE));
        }
        // Textures back to their rest.
        let back = self.rest.end();
        self.barriers(&l, &back);
        // The clamps' scratch buffer back to rest, their notes for the landing.
        let clamps = self.indirect_end(&l);
        if let Some(p) = prof.take() {
            let infos = &self.infos;
            p.end(&l, |index| infos.get(&index).and_then(|i| i.as_ref()).map(|i| i.name.clone()));
        }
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
                return super::PieceEnd { host: None, landing: Vec::new(), written: Arc::default(), reads };
            }
        };
        self.set = Set::default();
        let mut landing: Vec<Landing> = self.piece.drain(..).map(|i| Landing::Readback(i, HarvestEpoch(0))).collect();
        landing.extend(clamps);
        super::PieceEnd { host, landing, written: Arc::new(written), reads }
    }

    fn finish(self: Box<Self>, t: &mut Translated) {
        let mut me = *self;
        me.finished = true;
        t.readbacks.0.append(&mut me.entries);
        t.waits.0 = std::mem::take(&mut me.waits);
        // While the translation lives, its tiles' sync copies stay exact.
        me.kept.push(Box::new(Alive(std::mem::take(&mut me.told))));
        me.kept.extend(me.textures.drain().map(|(_, t)| Box::new(t) as Box<dyn std::any::Any + Send + Sync>));
        t.kept.0.append(&mut me.kept);
        line();
    }
}

impl Recorder {
    /// The read scope (`memory::scope`): the open piece reads title memory
    /// `[address, address + len)`.
    pub(super) fn scope_read(&self, address: u64, len: u64) {
        if self.scope_on && len != 0 {
            self.scope_reads.lock().unwrap_or_else(|e| e.into_inner()).push((address, len));
        }
    }
}

/// A translation panicked (counted on the translate line).
pub(crate) fn note_panic() {
    count(C::Panics, 1);
}
