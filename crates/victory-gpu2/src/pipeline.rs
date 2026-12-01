//! Pipelines (session 2.7; forked from the old core's `pipeline.rs` and
//! `pipeline/*`, ~90 % kept). Both descriptions start as on PC: the root
//! signature, then the shader stages (five for graphics, one for compute);
//! streams carry the rest of the graphics state as subobjects of the
//! standard types.
//!
//! **Owns** the pipeline table ([`PIPELINE`]) and the device slots of
//! [`fill_device`] (10, 11, 62, 86).
//!
//! Host pipelines are made **on workers, never per draw** (`make`): the
//! title creates some 84,000 pipelines while it loads and draws with a few
//! thousand. At creation a pipeline an earlier run drew with (the library's
//! early list) is queued at once; any other is queued the first time a
//! recording binds it ([`bound`], from the recorder: one queue push per
//! pipeline, nothing made on the title's thread). List translation (2.8)
//! asks [`info`] for the host pipeline: it waits within the frame's budget
//! for passes over the screen, as the old core did, and a draw whose
//! pipeline is not made yet is dropped. Shader containers are shared by
//! content hash and translated once, on first use, through the translation
//! cache (`crate::shader_cache`).
//!
//! What changed from the old core:
//! - Root signatures come from [`root_layout`] (T2): user data as root
//!   constants, root constant buffers as root CBVs on the off-spec path
//!   (`crate::constants`, decided at host device creation), the title's root
//!   views as root descriptors (no one-view tables: no host object per
//!   draw), static samplers, heaps indexed directly. Constant buffers in
//!   tables are read through the heap. One host root signature per distinct
//!   blob, shared by every pipeline that has it.
//! - The host device is the new core's (`crate::host`, or the card side's in
//!   the harness: [`device`]); no singleton of the old core, no `draw::State`.
//! - [`tables::TablePlan`] (the old `draw::TablePlan`) moved here.
//! - The ambient stand-in's shader roles are classified when a container is
//!   first seen (`Shader::ambient`, C6), as the old core did at creation.
//! - [`from_native`]: a test-only constructor from hand-built console
//!   programs (the harness).
//!
//! shortcut: (carried over) only vertex/mesh plus pixel pipelines from
//! streams and compute pipelines get host pipelines; tessellation and
//! geometry stages, and the plain graphics description, keep their
//! containers only. The 32-byte packet after the header stays zero: titles
//! only copy it inline.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

pub mod root_layout;
pub mod tables;

use std::collections::HashMap;
use std::mem::offset_of;
use std::sync::{Arc, Mutex};
#[cfg(any(windows, feature = "diagnostics"))]
use std::sync::OnceLock;

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, PAGEABLE_IIDS, PIPELINE as K_PIPELINE, Table, This, guid};

#[cfg(windows)]
pub mod host;
#[cfg(windows)]
pub mod known;
#[cfg(windows)]
mod library;
#[cfg(windows)]
mod make;

const PIPELINE_IIDS: [Iid; 4] = [
    guid(0x765a30f3, 0xf624, 0x4c6f, [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45]),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

/// The pipeline device slots: 10, 11, 62, 86 (graphics, compute, compute X,
/// stream).
pub(crate) const fn fill_device(mut f: [*const (); 160]) -> [*const (); 160] {
    f[10] = create_graphics as *const (); // 0x50
    f[11] = create_compute as *const (); // 0x58
    f[62] = create_compute_x as *const (); // 0x1f0
    f[86] = create_stream as *const (); // 0x2b0
    f
}

#[repr(C)]
pub(crate) struct Bytecode {
    code: *const u8,
    size: usize,
}

#[repr(C)]
pub(crate) struct GraphicsHead {
    root: This,
    /// Vertex, pixel, domain, hull, geometry.
    stages: [Bytecode; 5],
}

#[repr(C)]
pub(crate) struct ComputeHead {
    root: This,
    stage: Bytecode,
}

/// A shader container a title passed, shared by every pipeline with the
/// same bytes.
pub struct Shader {
    pub(crate) stage: &'static str,
    /// The first 8 bytes of its BLAKE3, as logged.
    pub(crate) hash: String,
    /// The part a compute program plays for the ambient stand-in
    /// (`crate::ambient`), by its name in the container: found once, when
    /// the container is first seen (C6).
    pub(crate) ambient: Option<crate::ambient::Role>,
    container: Vec<u8>,
    #[cfg(windows)]
    translated: OnceLock<Option<Translated>>,
}

impl std::fmt::Debug for Shader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.stage, self.hash)
    }
}

/// Every container seen, by full content hash.
static SHADERS: Mutex<Option<HashMap<[u8; 32], Arc<Shader>>>> = Mutex::new(None);

/// For the memory lines: containers kept and their bytes, translations
/// kept and the bytes of their host code. None of them is ever let go.
static KEPT: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// What the shader table and the pipeline library keep in memory:
/// containers and their bytes, translations and their bytes, the bytes of
/// the library's file (kept whole while the library lives) and what its
/// last save wrote.
#[cfg(windows)]
pub fn kept() -> [u64; 7] {
    use std::sync::atomic::Ordering::Relaxed;
    [
        KEPT[0].load(Relaxed),
        KEPT[1].load(Relaxed),
        KEPT[2].load(Relaxed),
        KEPT[3].load(Relaxed),
        library::BLOB.load(Relaxed),
        library::SAVED.load(Relaxed),
        library::TRIMMED_BYTES.load(Relaxed),
    ]
}

/// The shared container for `bytes`.
fn shader(stage: &'static str, bytes: &[u8]) -> Arc<Shader> {
    let full = blake3::hash(bytes);
    let mut shaders = SHADERS.lock().unwrap_or_else(|e| e.into_inner());
    shaders
        .get_or_insert_with(HashMap::new)
        .entry(*full.as_bytes())
        .or_insert_with(|| {
            #[cfg(feature = "diagnostics")]
            dump(stage, &full.to_hex()[..16], bytes);
            KEPT[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            KEPT[1].fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
            Arc::new(Shader {
                stage,
                hash: full.to_hex()[..16].to_owned(),
                ambient: (stage == "compute").then(|| crate::ambient::role(bytes)).flatten(),
                container: bytes.to_vec(),
                #[cfg(windows)]
                translated: OnceLock::new(),
            })
        })
        .clone()
}

/// 2.8e (diagnostics builds): `VICTORY_DUMP_COMPUTE=<folder>` writes each
/// compute container the title passes to `<folder>/<hash>.bin` (to read a
/// program offline; the folder is local run output under
/// `/mnt/M.2/gta6/victory-lean/`, never inside the repository or committed).
#[cfg(feature = "diagnostics")]
fn dump(stage: &str, hash: &str, bytes: &[u8]) {
    static TO: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    if stage != "compute" {
        return;
    }
    let Some(dir) = TO.get_or_init(|| std::env::var_os("VICTORY_DUMP_COMPUTE").map(Into::into)) else { return };
    let _ = std::fs::create_dir_all(dir);
    if let Err(e) = std::fs::write(dir.join(format!("{hash}.bin")), bytes) {
        tracing::warn!(%e, "dump: a compute container was not written");
    }
}

/// A translated shader and the console resources its code reads.
#[cfg(windows)]
pub struct Translated {
    pub host: victory_shader::emit::HostShader,
    /// A compute program's threads in a group.
    pub threads: Option<[u32; 3]>,
    pub used: Vec<victory_shader::UsedResource>,
    pub tables: tables::TablePlan,
    /// Whether the shader's code can store to buffer memory ([`stores`]);
    /// true when its code is not known.
    pub stores: bool,
    /// Whether it can store through raw addresses ([`stores_by_address`]).
    pub stores_by_address: bool,
    /// The views it can store through (2.8b, an instrument: translation
    /// counts what it would declare by it and declares by `stores` still).
    /// Unknown ("all") unless the stage's one program traces.
    pub writes: victory_shader::writes::WriteSet,
}

#[cfg(windows)]
impl Shader {
    /// The translation, made on first use; a shader that does not
    /// translate is logged once.
    pub fn translated(&self) -> Option<&Translated> {
        self.translated
            .get_or_init(|| {
                let done = translate(&self.container);
                if let Ok(t) = &done {
                    KEPT[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    KEPT[3].fetch_add(t.host.dxil.len() as u64, std::sync::atomic::Ordering::Relaxed);
                }
                match &done {
                    Ok(t) => tracing::info!(
                        stage = self.stage,
                        hash = %self.hash,
                        user_data = t.host.user_data.len(),
                        samplers = t.host.samplers.len(),
                        stores = t.stores,
                        writes_unknown = t.writes.unknown,
                        written_tables = t.writes.tables.len(),
                        written_roots = t.writes.roots.len(),
                        write_sets_ms = WRITE_SETS_NS.load(std::sync::atomic::Ordering::Relaxed) / 1_000_000,
                        "shader translated"
                    ),
                    Err(e) => tracing::warn!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader does not translate; its pipelines' draws are dropped"
                    ),
                }
                done.ok()
            })
            .as_ref()
    }
}

/// The translation of a title container: its host shader from the
/// translation cache, and what its console programs read and store.
#[cfg(windows)]
fn translate(container: &[u8]) -> Result<Translated, String> {
    use victory_shader::{Container, FourCC};
    settle_translator();
    let c = Container::parse(container).map_err(|e| e.to_string())?;
    let programs = match c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)) {
        Some(part) => victory_shader::native_programs(part.data).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let host = crate::shader_cache::host_shader(container)?;
    Ok(translated(host, &programs))
}

/// Before any translation: what the translator is told of the host is
/// settled, since a translation is kept in memory for the run. In a title
/// run that is the host device's creation (`crate::constants::decide`: how
/// constants are read); the harness makes its own card side and sets the
/// translator itself. The host's waves (`host::tell_translator`, also run at
/// host device creation, before the constants probe translates). Then the view heap's null slot (2.6's
/// `descriptor::start`, once; also run at title device creation).
#[cfg(windows)]
pub(crate) fn settle_translator() {
    if crate::constants::chosen().is_none() && crate::memory::card::card().is_none() {
        let _ = crate::host::host();
    }
    host::tell_translator(&device());
    crate::descriptor::start();
}

/// A host shader with what its console `programs` read and store.
#[cfg(windows)]
fn translated(host: victory_shader::emit::HostShader, programs: &[victory_shader::NativeProgram]) -> Translated {
    use victory_shader::HwStage;
    let stores = programs.is_empty() || programs.iter().any(stores);
    let threads = programs.iter().find_map(|p| match &p.io {
        victory_shader::native::StageIo::Cs(cs) if cs.threads.iter().all(|&n| n > 0) => Some(cs.threads),
        _ => None,
    });
    let stores_by_address = programs.is_empty() || programs.iter().any(stores_by_address);
    let used = programs
        .iter()
        .find(|p| matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs))
        .map(|p| p.used.clone())
        .unwrap_or_default();
    let tables = tables::TablePlan::new(&used, &host.root_indexed_views);
    let began = std::time::Instant::now();
    let writes = written(programs, stores);
    WRITE_SETS_NS.fetch_add(began.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    Translated { host, threads, used, tables, stores, stores_by_address, writes }
}

/// Time spent finding write sets so far, every shader together (on the
/// "shader translated" line: the instrument's own cost).
#[cfg(windows)]
static WRITE_SETS_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The views a stage's `programs` can store through
/// (`victory_shader::writes`). Nothing when no program stores; unknown when
/// there is no program, when one that stores is not the stage's main program
/// (the one whose declarations translation reads), or when its trace fails
/// or panics. shortcut: traced again here at each storing shader's first use
/// (the program is built, structured and tracked a second time, off the
/// translation cache; `write_sets_ms` on the "shader translated" line is the
/// cost), and from the program as the console compiled it, not the form the
/// lowering took. If translation is to declare by it, it belongs in
/// `HostShader` and the cache.
#[cfg(windows)]
fn written(programs: &[victory_shader::NativeProgram], stores_any: bool) -> victory_shader::writes::WriteSet {
    use victory_shader::HwStage;
    use victory_shader::writes::WriteSet;
    if programs.is_empty() {
        return WriteSet::all();
    }
    if !stores_any {
        return WriteSet::default();
    }
    let main = programs.iter().position(|p| matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs));
    let mut out = WriteSet::default();
    for (i, p) in programs.iter().enumerate() {
        if !stores(p) {
            continue;
        }
        if Some(i) != main {
            return WriteSet::all();
        }
        match std::panic::catch_unwind(|| victory_shader::writes::write_set(p)) {
            Ok(w) if !w.unknown => out = w,
            _ => return WriteSet::all(),
        }
    }
    out
}

/// Whether `shaders` are a pipeline of the structure builder.
#[cfg(windows)]
fn of_builder(shaders: &[Arc<Shader>]) -> bool {
    use victory_shader::{Container, FourCC};
    let [shader] = shaders else { return false };
    if shader.stage != "compute" {
        return false;
    }
    let Ok(c) = Container::parse(&shader.container) else {
        return false;
    };
    c.part(FourCC::DXIL)
        .and_then(|part| victory_shader::native_programs(part.data).ok())
        .is_some_and(|programs| programs.iter().any(victory_shader::spill::is_spilled))
}

/// Whether the title's pipeline `this` is one of the structure builder's.
/// The builder never runs: the compute pipelines of the console's
/// ray-tracing structure builder (its programs are the ones with a spilled
/// user-data table) run all or none. Its stages feed each other through
/// memory: a stage that runs on what a dropped stage never wrote computes its
/// store offsets from garbage, and those stores land on the title's own
/// objects (old core, run 98).
#[cfg(windows)]
pub fn is_builder(this: This) -> bool {
    !this.is_null() && pipeline(this).builder
}

/// Whether a console program can store to buffer memory: it has a buffer,
/// typed-buffer, scalar-memory, flat or global store or atomic, or code
/// that is not all known (an instruction of those kinds outside our table,
/// an indirect jump, code that does not decode). Stores to textures
/// (image instructions) and to the program's own scratch memory do not
/// count: neither reaches a buffer.
#[cfg(windows)]
fn stores(program: &victory_shader::NativeProgram) -> bool {
    use victory_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        let name = i.name();
        match i.encoding {
            Encoding::Mubuf | Encoding::Mtbuf | Encoding::Smem | Encoding::Flat | Encoding::Global => {
                name.is_none_or(|n| (n.contains("store") || n.contains("atomic")) && !n.contains("scratch"))
            }
            Encoding::Sop1 => name.is_none_or(|n| matches!(n, "s_setpc_b64" | "s_swappc_b64")),
            _ => false,
        }
    })
}

/// Whether a console program can store to memory through raw addresses: a
/// flat or global store or atomic, or code that does not decode.
#[cfg(windows)]
fn stores_by_address(program: &victory_shader::NativeProgram) -> bool {
    use victory_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        matches!(i.encoding, Encoding::Flat | Encoding::Global)
            && i.name().is_none_or(|n| (n.contains("store") || n.contains("atomic")) && !n.contains("scratch"))
    })
}

#[repr(C)]
struct Pipeline {
    object: Object,
    packet: [u32; 8],
    /// Each used stage's container.
    shaders: Vec<Arc<Shader>>,
    /// Whether a recording has bound it yet (its shaders are logged then,
    /// and its host pipeline asked for).
    bound: std::sync::atomic::AtomicBool,
    /// What its host pipeline is made from, and the host pipeline once made
    /// (by a worker: the title may release the pipeline meanwhile).
    #[cfg(windows)]
    host: Arc<make::Pending>,
    /// One of the ray-tracing structure builder's ([`is_builder`]).
    #[cfg(windows)]
    builder: bool,
}
const _: () = assert!(offset_of!(Pipeline, packet) == 0x10);
const _: () = assert!(offset_of!(Pipeline, packet) == offset_of!(crate::families::PipelinePrefix, packet));

/// Stage names, in description order.
const GRAPHICS_STAGES: [&str; 5] = ["vertex", "pixel", "domain", "hull", "geometry"];

fn pipeline<'a>(this: This) -> &'a Pipeline {
    // SAFETY: the title passes one of our pipelines.
    unsafe { &*this.cast::<Pipeline>() }
}

/// A title pipeline object (its address).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PipelineRef(pub usize);

/// What list translation (2.8) gets of a pipeline: the host pipeline, its
/// root signature, and where each stage's bindings go
/// ([`host::HostPipeline`]; its stages' translations carry the table plans).
#[cfg(windows)]
pub type PipelineInfo = host::HostPipeline;

/// Recorder: a recording binds `this` (`SetPipelineState`, a list's reset
/// or creation with a pipeline). The first time, its shaders are logged and
/// its host pipeline is queued on the workers (no wait, nothing made here).
pub(crate) fn bound(this: This) {
    if this.is_null() {
        return;
    }
    let p = pipeline(this);
    if p.bound.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let frame = crate::frame::current();
    for shader in &p.shaders {
        tracing::info!(pipeline = ?this, frame, stage = shader.stage, size = shader.container.len(), hash = %shader.hash, "first bind");
    }
    #[cfg(windows)]
    make::request(&p.host);
}

/// The host pipeline of `pipeline`, for list translation: made by now, or
/// within the frame's budget (passes over the screen; every pipeline when
/// the player asked, [`wait_for_every_pipeline`]). `None` if one of its
/// shaders does not translate, the host refuses it, it is left out, or it is
/// still being made (it is queued then). Never made on the calling thread,
/// but it **waits** (up to 10 s for a pass over the screen, 20 s in the
/// player): translation workers only, never the submit thread.
///
/// For 2.8: the title may release a pipeline once its list is recorded, so
/// a recording must keep what it binds alive: take [`hold`] at
/// `SetPipelineState`/reset time and ask the [`Held`], not the address,
/// after the title's call returns.
#[cfg(windows)]
pub fn info(pipeline_ref: PipelineRef) -> Option<Arc<PipelineInfo>> {
    if pipeline_ref.0 == 0 {
        return None;
    }
    make::ready(&pipeline(pipeline_ref.0 as This).host)
}

/// A title pipeline's host side, kept alive past the title's release (see
/// [`info`]).
#[cfg(windows)]
#[derive(Clone)]
pub struct Held(Arc<make::Pending>);

/// The host side of the title pipeline `this`, held (at record time).
#[cfg(windows)]
pub fn hold(this: This) -> Option<Held> {
    (!this.is_null()).then(|| Held(pipeline(this).host.clone()))
}

#[cfg(windows)]
impl Held {
    /// As [`info`].
    pub fn info(&self) -> Option<Arc<PipelineInfo>> {
        make::ready(&self.0)
    }
    /// As [`made`].
    pub fn made(&self) -> Option<Arc<PipelineInfo>> {
        make::made(&self.0)
    }
    /// One of the ray-tracing structure builder's ([`is_builder`]).
    pub fn builder(&self) -> bool {
        self.0.builder
    }
    /// Made, refused, left out or given up on: no longer being made (C6:
    /// a recording that missed it can be translated again).
    pub fn settled(&self) -> bool {
        make::settled(&self.0)
    }
}

/// The host pipeline of `pipeline` if it is made; never waits or queues.
#[cfg(windows)]
pub fn made(pipeline_ref: PipelineRef) -> Option<Arc<PipelineInfo>> {
    if pipeline_ref.0 == 0 {
        return None;
    }
    make::made(&pipeline(pipeline_ref.0 as This).host)
}

/// Host pipelines queued and not made yet.
#[cfg(windows)]
pub fn making() -> u64 {
    make::waiting()
}

/// Draws and dispatches dropped since the last [`take_drops`], by reason
/// (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
static DROPS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// Counts a draw or dispatch of `this` dropped for want of a host pipeline
/// (diagnostics; for list translation, 2.8).
#[cfg(all(windows, feature = "diagnostics"))]
pub fn note_drop(this: This) {
    let why = if this.is_null() { Some("no pipeline set".to_owned()) } else { make::missing(&pipeline(this).host) };
    if let Some(why) = why {
        note_why(why);
    }
}

/// Counts a draw or dispatch dropped for `why` (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub fn note_why(why: String) {
    let mut drops = DROPS.lock().unwrap_or_else(|e| e.into_inner());
    *drops.get_or_insert_with(HashMap::new).entry(why).or_default() += 1;
}

/// The drops counted since the last call, most first (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub fn take_drops() -> Vec<(String, u64)> {
    let drops = DROPS.lock().unwrap_or_else(|e| e.into_inner()).take();
    let mut drops: Vec<(String, u64)> = drops.into_iter().flatten().collect();
    drops.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    drops
}

/// The stage's container, if it has one.
fn copy(stage: &'static str, code: &Bytecode) -> Option<Arc<Shader>> {
    if code.code.is_null() || code.size == 0 {
        return None;
    }
    // SAFETY: the title passes `size` bytes of shader code.
    Some(shader(stage, unsafe { std::slice::from_raw_parts(code.code, code.size) }))
}

fn hand_out(
    shaders: Vec<Arc<Shader>>,
    #[cfg(windows)] graphics: Option<Box<host::GraphicsState>>,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    tracing::trace!(?shaders, "pipeline state");
    #[cfg(windows)]
    let host = Arc::new(make::Pending::new(shaders.clone(), graphics));
    #[cfg(windows)]
    make::early(&host);
    #[cfg(windows)]
    let builder = of_builder(&shaders);
    let pipeline = Box::new(Pipeline {
        object: Object::new(&PIPELINE),
        packet: [0; 8],
        #[cfg(windows)]
        host,
        #[cfg(windows)]
        builder,
        shaders,
        bound: std::sync::atomic::AtomicBool::new(false),
    });
    object::hand_out(K_PIPELINE, pipeline, iid, &PIPELINE_IIDS, out)
}

/// Device method.
pub(crate) extern "system" fn create_graphics(_: This, desc: *const GraphicsHead, iid: *const Iid, out: *mut This) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let stages = GRAPHICS_STAGES.iter().zip(&desc.stages);
    let shaders = stages.filter_map(|(s, c)| copy(s, c)).collect();
    hand_out(
        shaders,
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}

/// Device method.
pub(crate) extern "system" fn create_compute(_: This, desc: *const ComputeHead, iid: *const Iid, out: *mut This) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    hand_out(
        copy("compute", &desc.stage).into_iter().collect(),
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}

/// Device method 0x1f0: the plain compute description plus console
/// extensions `(desc, extension count, extensions, iid, out)`.
/// shortcut: (carried over) the extensions (console shader settings) are
/// ignored, as is the rest of the description.
pub(crate) extern "system" fn create_compute_x(
    this: This,
    desc: *const ComputeHead,
    _extensions: u32,
    _extended: *const u8,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    create_compute(this, desc, iid, out)
}

/// A pipeline described as a stream: its size and the subobjects, each a
/// type then its data, padded to 8 bytes.
#[repr(C)]
pub(crate) struct StreamDesc {
    size: usize,
    stream: *const u8,
}

/// A subobject type's size (type included), and the stage it is if it is a
/// shader. The console numbers amplification and mesh shaders 23 and 24
/// (PC: 24 and 25); its own types from 25 on are not sized yet.
pub(crate) fn subobject(kind: u32) -> Option<(usize, Option<&'static str>)> {
    let stage = |name| Some((24, Some(name)));
    match kind {
        1 => stage("vertex"),
        2 => stage("pixel"),
        3 => stage("domain"),
        4 => stage("hull"),
        5 => stage("geometry"),
        6 => stage("compute"),
        23 => stage("amplification"),
        24 => stage("mesh"),
        0 => Some((16, None)),
        12 | 19 => Some((24, None)),
        7 | 15 => Some((40, None)),
        8 => Some((336, None)),
        10 => Some((48, None)),
        11 => Some((56, None)),
        17 => Some((16, None)),
        21 => Some((64, None)),
        22 => Some((32, None)),
        9 | 13 | 14 | 16 | 18 | 20 => Some((8, None)),
        _ => None,
    }
}

/// Device method: a pipeline from a stream; the shaders are kept, and the
/// graphics state for the host pipeline.
pub(crate) extern "system" fn create_stream(_: This, desc: *const StreamDesc, iid: *const Iid, out: *mut This) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if desc.stream.is_null() {
        return E_INVALIDARG;
    }
    let mut shaders = Vec::new();
    #[cfg(windows)]
    let mut graphics = host::GraphicsState::default();
    let mut at = 0;
    while at + 8 <= desc.size {
        // SAFETY: inside the stream the title passes.
        let kind = unsafe { desc.stream.add(at).cast::<u32>().read_unaligned() };
        let Some((size, stage)) = subobject(kind) else {
            tracing::warn!(kind, at, "pipeline subobject of unknown size; the rest is ignored");
            break;
        };
        if let Some(stage) = stage {
            // SAFETY: a shader subobject has its bytecode at +8.
            let code = unsafe { &*desc.stream.add(at + 8).cast::<Bytecode>() };
            shaders.extend(copy(stage, code));
        }
        #[cfg(windows)]
        // SAFETY: a whole subobject of this kind lies at `at`.
        unsafe {
            graphics.read(kind, desc.stream.add(at))
        };
        at += size;
    }
    hand_out(
        shaders,
        #[cfg(windows)]
        Some(Box::new(graphics)),
        iid,
        out,
    )
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &PIPELINE_IIDS).then_some(this);
    object::answer(K_PIPELINE, iid, found, out)
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Pipeline>(this)
}

/// The pipeline table: IUnknown 3, object 4, device child 1, pipeline 3.
pub(crate) static PIPELINE: Table<24> = {
    let mut f = object::d3d12_object(crate::families::child::<K_PIPELINE, { object::OLD }, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};

/// Every draw waits for its pipeline to be made (the title-capture player:
/// frames played do not depend on how fast pipelines compile).
pub fn wait_for_every_pipeline() {
    #[cfg(windows)]
    make::wait_for_every_pipeline();
}

/// Keeps compiled host pipelines, and the list of title pipelines to start
/// early, in `dir` (a folder of the cache) across runs.
pub fn use_pipeline_cache(dir: std::path::PathBuf) {
    #[cfg(windows)]
    library::use_pipeline_cache(dir);
    #[cfg(not(windows))]
    let _ = dir;
}

/// Saves the pipeline cache now if anything was added (at the end of a run).
/// The player first lets the workers finish what is queued
/// ([`wait_for_every_pipeline`]), so its library holds every pipeline it
/// asked for; the summary is logged either way.
pub fn save_pipeline_cache() {
    #[cfg(windows)]
    {
        make::drain_for_player();
        make::summary();
        library::save(true);
    }
}

/// Host pipelines the library compiled and loaded since the start.
#[cfg(windows)]
pub fn library_counts() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (library::MADE.load(Relaxed), library::LOADED.load(Relaxed))
}

/// The pipeline library's part of the report when the host device is
/// removed.
#[cfg(windows)]
pub fn library_removal_note() -> String {
    library::removal_note()
}

/// The host device pipelines and root signatures are made on: the card
/// side's when it is made (the harness makes its own), else the line's (in
/// the game both are one from 2.8).
#[cfg(windows)]
pub(crate) fn device() -> windows::Win32::Graphics::Direct3D12::ID3D12Device {
    match crate::memory::card::card() {
        Some(c) => c.device().clone(),
        None => crate::host::host().device.clone(),
    }
}

/// Milliseconds since the clock's start (for the library's and the
/// workers' times).
pub(crate) fn now_ms() -> u64 {
    crate::clock::since_start().as_millis() as u64
}

/// Microseconds since the clock's start.
pub(crate) fn now_us() -> u64 {
    crate::clock::since_start().as_micros() as u64
}

/// The calling thread's id.
pub(crate) fn thread_id() -> u32 {
    #[cfg(windows)]
    // SAFETY: a plain query.
    return unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    #[cfg(not(windows))]
    0
}

/// Test-only (public for the harness crate; nothing in the title's path
/// calls it): a host pipeline made at once, on the calling thread, from
/// hand-built console programs (the harness, `victory-proof`; never the
/// title's path). `programs` are (stage, program): one `"compute"`, or a
/// `"vertex"` or `"mesh"` program with an optional `"pixel"` one and the
/// graphics state `graphics`. Each is translated as the title's are (with
/// the translator's current settings) and bound under the root layout of
/// the constants path in force.
#[cfg(windows)]
pub fn from_native(
    programs: &[(&'static str, victory_shader::NativeProgram)],
    graphics: Option<host::GraphicsState>,
) -> Result<Arc<PipelineInfo>, String> {
    settle_translator();
    let mut shaders = Vec::new();
    for (stage, native) in programs {
        let host = translate_native(native)?;
        let hash = blake3::hash(&native.code);
        let t = translated(host, std::slice::from_ref(native));
        shaders.push(Arc::new(Shader {
            stage,
            hash: hash.to_hex()[..16].to_owned(),
            ambient: None,
            container: Vec::new(),
            translated: OnceLock::from(Some(t)),
        }));
    }
    host::HostPipeline::new(&shaders, graphics.as_ref()).map(Arc::new).ok_or_else(|| {
        format!("no host pipeline for {shaders:?} (the log says why)")
    })
}

/// A console program translated as the title's are (as `emit::translate`
/// does for a container's programs).
#[cfg(windows)]
fn translate_native(native: &victory_shader::NativeProgram) -> Result<victory_shader::emit::HostShader, String> {
    use victory_shader::{emit, io, resource, spill, structure};
    let c = victory_shader::Container { digest: [0; 16], version: (1, 0), parts: Vec::new() };
    let p = spill::build(native).map_err(|e| e.to_string())?;
    let st = structure::structure(&p).map_err(|e| e.to_string())?;
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).map_err(|e| e.to_string())?;
    let io = io::raise(&p, native).map_err(|e| e.to_string())?;
    emit::emit(&c, native, &p, &st, &io, &res).map_err(|e| format!("does not translate: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{S_OK, slot};

    fn shaders(p: This) -> Vec<(&'static str, Vec<u8>)> {
        pipeline(p).shaders.iter().map(|s| (s.stage, s.container.clone())).collect()
    }

    #[test]
    fn pipelines_keep_their_shaders() {
        let (vs, ps) = ([1u8, 2, 3], [4u8; 5]);
        let none = || Bytecode { code: std::ptr::null(), size: 0 };
        let desc = GraphicsHead {
            root: std::ptr::null(),
            stages: [
                Bytecode { code: vs.as_ptr(), size: vs.len() },
                Bytecode { code: ps.as_ptr(), size: ps.len() },
                none(),
                none(),
                none(),
            ],
        };
        let mut p = std::ptr::null();
        assert_eq!(create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p), S_OK);
        assert_eq!(shaders(p), [("vertex", vs.to_vec()), ("pixel", ps.to_vec())]);
        // A second pipeline with the same pixel shader shares its container.
        let mut q = std::ptr::null();
        create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut q);
        assert!(Arc::ptr_eq(&pipeline(p).shaders[1], &pipeline(q).shaders[1]));
        assert_eq!(slot::<extern "system" fn(This) -> u32>(p, 0x10)(p), 0);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(q, 0x10)(q), 0);
    }

    /// The stream layout the title builds: root signature, five shader
    /// slots (the first a mesh shader), blend, sample mask, rasterizer,
    /// depth-stencil 1, sample description, input layout, topology, render
    /// target and depth formats: 0x2b0 bytes.
    #[test]
    fn streams_yield_their_shaders() {
        let (ms, ps) = ([9u8; 7], [4u8; 5]);
        let mut stream = vec![0u8; 0x2b0];
        let mut put = |at: usize, v: u64| stream[at..at + 8].copy_from_slice(&v.to_le_bytes());
        for (at, kind) in [
            (0x10, 24),
            (0x28, 2),
            (0x40, 3),
            (0x58, 4),
            (0x70, 5),
            (0x88, 8),
            (0x1d8, 9),
            (0x1e0, 10),
            (0x210, 21),
            (0x250, 17),
            (0x260, 12),
            (0x278, 14),
            (0x280, 15),
            (0x2a8, 16),
        ] {
            put(at, kind);
        }
        put(0x18, ms.as_ptr() as u64);
        put(0x20, ms.len() as u64);
        put(0x30, ps.as_ptr() as u64);
        put(0x38, ps.len() as u64);
        // Topology type 3 (triangles), one render target of format 28.
        put(0x278, 14 | 3 << 32);
        put(0x280, 15 | 28 << 32);
        put(0x2a0, 1 << 32);
        let desc = StreamDesc { size: stream.len(), stream: stream.as_ptr() };
        let mut p = std::ptr::null();
        let hr = create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p);
        assert_eq!(hr, S_OK);
        assert_eq!(shaders(p), [("mesh", ms.to_vec()), ("pixel", ps.to_vec())]);
        #[cfg(windows)]
        {
            let g = pipeline(p).host.graphics.as_deref().unwrap();
            assert_eq!(g.topology.0, 3);
            assert_eq!((g.targets.NumRenderTargets, g.targets.RTFormats[0].0), (1, 28));
        }
    }

    #[test]
    fn subobject_sizes_cover_the_title_stream() {
        assert_eq!(subobject(24), Some((24, Some("mesh"))));
        assert_eq!(subobject(8), Some((336, None)));
        assert_eq!(subobject(25), None);
    }
}
