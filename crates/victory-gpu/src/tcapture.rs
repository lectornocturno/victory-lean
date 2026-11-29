//! The title-side capture (`docs/title-capture.md`, milestone 1): every call
//! that crosses the core's outward surface, written down in API form, so
//! that a player can feed the same calls to any core. On with
//! `VICTORY_TCAPTURE=<folder>` (diagnostics builds) only; without it nothing
//! here runs and no object is touched.
//!
//! How: an object handed to the title gets a table of ours in place of its
//! own ([`tap`]). Each slot of it is a small stub that names the slot and
//! jumps into one trampoline ([`STUBS`]), which saves the argument
//! registers and the stack arguments, writes the call down ([`before`]),
//! calls the core's method with exactly what came, writes down what it gave
//! back ([`after`]) and returns its result. So no method's signature is
//! needed to pass it on; [`schema`] says what each argument is, to copy it.
//!
//! What: from the first use on, a journal (`calls.bin`) of the calls that
//! make objects, write views, release objects and set things up, plus the
//! OS layer's title memory notifications ([`note`]). When a file named `go`
//! appears in the folder: `VICTORY_TCAPTURE_FRAMES` frames (default 1) of
//! every call, in one order (sequence number and thread), from the first
//! present after it. Shader containers go to `blobs/<hash>.bin` once.
//!
//! Milestone 2 ([`mem`]): view writes, descriptor copies and `Map` are not
//! journaled; at the window's start (title threads held at their next call,
//! line drained, card idle) `image-<n>.bin` takes the address space, title
//! memory, the descriptor slot table (decoded), fences and objects. At each
//! submission and CPU fence signal of the window: the pages that changed,
//! with bytes, and the slots the title changed by CPU. The window's presents
//! are read back into `reference/`. Each window ends with `window-<n>.txt`:
//! per-frame counts beside the core's own counters. Layout:
//! `docs/title-capture.md`, "Format".

mod flush;
mod mem;
pub mod read;
pub mod schema;
pub mod slot;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::mem::offset_of;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

use crate::object::{self, This};
use schema::{A, Class, Layout, Method, Nested, St};

/// Slots per table and tables at most: one stub each.
const SLOTS: usize = 160;
const TABLES: usize = 32;
const STUBS: usize = SLOTS * TABLES;

pub const MAGIC: &[u8; 8] = b"VTCAP002";
pub const VERSION: u32 = 2;
/// A window's start image, `image-<window>.bin`.
pub const IMAGE_MAGIC: &[u8; 8] = b"VTIMG001";

/// Record types.
pub const R_CALL: u8 = 1;
pub const R_RETURN: u8 = 2;
pub const R_NOTE: u8 = 3;
pub const R_MARK: u8 = 4;
pub const R_DIRTY: u8 = 5;
/// The start image was written.
pub const R_IMAGE: u8 = 6;
/// Title CPU writes before a submission or CPU fence signal.
pub const R_WRITES: u8 = 7;
/// Descriptor slots the title changed by CPU, decoded.
pub const R_SLOTS: u8 = 8;
/// Title memory the old core put card results into since the last point
/// (landings, copies back): the `R_WRITES` pages there are the card's.
pub const R_CARD: u8 = 9;
/// Upload memory (`AllocateUploadX` blocks: the core's, outside title
/// memory) the title wrote since the last point, by block.
pub const R_UPLOAD: u8 = 10;
/// At a window's start: the lists whose calls of the pre-roll the player
/// must replay first (open, or closed and not submitted yet).
pub const R_OPEN: u8 = 11;
/// Other data in the pages of descriptor heaps (title constants and
/// buffers kept between descriptors, what lies beside a heap in its edge
/// pages) that changed since the last point; after that point's `R_SLOTS`.
pub const R_HEAP_DATA: u8 = 12;

/// Outs the recorder adds to a return record: a resource's GPU address
/// (creates), a fence value's address (`CreateFence`).
pub const OUT_GPU_ADDRESS: u8 = 0xfe;
pub const OUT_FENCE_ADDRESS: u8 = 0xfd;

/// What an `R_WRITES` record comes before.
pub const WHY_SUBMIT: u8 = 1;
pub const WHY_SIGNAL: u8 = 2;

/// Marker kinds.
pub const MARK_START: u8 = 1;
pub const MARK_PRESENT: u8 = 2;
pub const MARK_END: u8 = 3;

/// Title memory notifications ([`note`]).
#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Note {
    Allocated = 1,
    Freeing,
    Freed,
    Remapped,
    Unmapping,
    Splitting,
    Section,
    SectionGone,
    View,
    KernelWriting,
    KernelWillWrite,
    /// `XMemVirtualAlloc` done: at (its result), len, the title's kind in
    /// the low 32 bits and protect in the high (bit 63: the title passed no
    /// address), flags.
    Reserved,
    /// The title's `VirtualFree`: at, len, kind.
    Released,
}
pub const NOTE_NAMES: [&str; 14] = [
    "?",
    "allocated",
    "freeing",
    "freed",
    "remapped",
    "unmapping",
    "splitting",
    "section",
    "section gone",
    "view",
    "kernel writing",
    "kernel will write",
    "reserved",
    "released",
];

pub use flush::{preload_texture, read_texture};

/// Whether the capture is on (`VICTORY_TCAPTURE`).
#[inline]
pub(crate) fn on() -> bool {
    capture().is_some()
}

fn capture() -> Option<&'static Capture> {
    static CAPTURE: OnceLock<Option<Capture>> = OnceLock::new();
    CAPTURE.get_or_init(Capture::start).as_ref()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A table of the core's and ours in its place.
struct Tapped {
    family: &'static str,
    kind: usize,
    layout: Layout,
    base: usize,
    tapped: usize,
}

/// A stub's slot.
struct Slot {
    orig: AtomicUsize,
    method: Option<&'static Method>,
    /// Its index in the capture's method list (`u16::MAX`: none).
    ix: u16,
    missing: bool,
    table: u16,
    slot: u16,
}

/// A render target or depth view as the recorder last saw it written.
#[derive(Clone, Copy)]
struct View {
    kind: u32,
    resource: u64,
    desc: Option<[u32; 6]>,
}

struct Capture {
    folder: PathBuf,
    frames: u32,
    tables: Vec<Tapped>,
    slots: Vec<Slot>,
    exports: usize,
    window: AtomicBool,
    out: Mutex<Out>,
    views: Mutex<HashMap<u64, View>>,
    shaders: Mutex<HashSet<[u8; 32]>>,
    began: std::time::Instant,
    /// The address space and objects as told ([`mem::Model`]); held only
    /// for moments. Taken after title memory's mapping lock where both are.
    model: Mutex<mem::Model>,
    /// What the last point saw; held through a point. Taken before the
    /// mapping lock and the model.
    seen: Mutex<mem::Seen>,
    /// While the start image is made: the thread making it (others wait at
    /// the entry of every call), else 0.
    gate: AtomicU32,
    gate_lock: Mutex<()>,
    gate_open: Condvar,
    /// The core's present count the window starts after (`u64::MAX`: no
    /// window yet), for the reference pictures.
    reference_base: AtomicU64,
    /// In a window: title memory the core put card results into since the
    /// last point.
    card: Mutex<Vec<(u64, u64)>>,
    /// In a window: the upload blocks handed out (list, address, bytes,
    /// the call's sequence number, the hash last written down).
    uploads: Mutex<Vec<(u64, u64, u64, u64, Option<[u8; 32]>)>>,
    /// The frame before a window: every call recorded (`FLAG_PREROLL`).
    preroll: AtomicBool,
    /// In the pre-roll: lists by object, their state (`LIST_*`) and the
    /// sequence number of their reset in it (0: begun before it).
    lists: Mutex<HashMap<u64, (u8, u64)>>,
}

/// List states in [`R_OPEN`].
pub const LIST_OPEN: u8 = 1;
pub const LIST_CLOSED: u8 = 2;
/// Calls of it came in the pre-roll but its reset came before: its calls
/// are not all there.
pub const LIST_INCOMPLETE: u8 = 3;

/// What a frame of a window counted.
#[derive(Default, Clone)]
struct FrameCount {
    calls: u64,
    list_calls: u64,
    /// List calls of the methods the core writes down (`list::thin`).
    list_written: u64,
    bytes: u64,
    submissions: u64,
    dirty_pages: u64,
    dirty_parts: u64,
    /// Per submission: pages, 4 KiB parts.
    dirty: Vec<(u64, u64)>,
    /// Points (submissions and CPU fence signals), title memory bytes
    /// written down at them, slots changed by CPU, unknown encodings among
    /// them, microseconds spent.
    points: u64,
    write_bytes: u64,
    upload_bytes: u64,
    slots: u64,
    unknown_slots: u64,
    /// Other data in heap pages written down at the points, bytes.
    heap_data_bytes: u64,
    point_us: u64,
    /// Over the points: threads held, left running, tries outside title
    /// code; microseconds held after the hashing (the call and the drain).
    frozen: [u64; 3],
    held_us: u64,
    flags: [u64; 8],
    /// The core's counters at the frame's end: list calls recorded, calls
    /// translated, and their resets.
    core: [u64; 4],
}

struct Out {
    w: BufWriter<File>,
    seq: u64,
    bytes: u64,
    window_no: u32,
    frame: u32,
    asked: u64,
    start_core: [u64; 4],
    count: FrameCount,
    done: Vec<FrameCount>,
    by_method: HashMap<u16, u64>,
    /// The window's start image: totals, stall (us), idle, rounds.
    image: Option<(mem::ImageStats, u64, bool, u32)>,
}

// SAFETY: plain addresses and locked state.
unsafe impl Sync for Capture {}
// SAFETY: as above.
unsafe impl Send for Capture {}

impl Capture {
    fn start() -> Option<Capture> {
        let folder = PathBuf::from(std::env::var_os("VICTORY_TCAPTURE").filter(|v| !v.is_empty())?);
        let frames = std::env::var("VICTORY_TCAPTURE_FRAMES")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|&n: &u32| n >= 1)
            .unwrap_or(1);
        if let Err(e) = std::fs::create_dir_all(folder.join("blobs")) {
            tracing::error!(folder = %folder.display(), %e, "title capture: no folder; off");
            return None;
        }
        let file = match File::create(folder.join("calls.bin")) {
            Ok(f) => f,
            Err(e) => {
                tracing::error!(%e, "title capture: calls.bin not made; off");
                return None;
            }
        };
        let methods: Vec<&'static Method> = schema::methods().collect();
        let registry = registry();
        let mut tables = Vec::new();
        let mut slots: Vec<Slot> = (0..STUBS)
            .map(|_| Slot { orig: AtomicUsize::new(0), method: None, ix: u16::MAX, missing: true, table: 0, slot: 0 })
            .collect();
        let stubs = stubs_base();
        let mut unknown = Vec::new();
        for (t, &(family, kind, layout, base)) in registry.iter().enumerate() {
            let tapped: &'static mut [*const ()] = Vec::leak(vec![std::ptr::null(); base.len()]);
            for (s, &f) in base.iter().enumerate() {
                let id = t * SLOTS + s;
                let (fam, canon) = schema::canonical(family, layout, s);
                let missing = object::is_missing(kind, s, f);
                let method = if missing { None } else { schema::find(fam, canon) };
                if !missing && method.is_none() {
                    unknown.push(format!("{family}[{s}] ({fam}.{canon})"));
                }
                let ix = method
                    .and_then(|m| methods.iter().position(|x| std::ptr::eq(*x, m)))
                    .map_or(u16::MAX, |i| i as u16);
                slots[id] = Slot { orig: AtomicUsize::new(f as usize), method, ix, missing, table: t as u16, slot: s as u16 };
                tapped[s] = (stubs + id * 16) as *const ();
            }
            tables.push(Tapped { family, kind, layout, base: base.as_ptr() as usize, tapped: tapped.as_ptr() as usize });
        }
        // The module exports, filled in by `tap_export`.
        let exports = tables.len();
        for s in 0..8 {
            let id = exports * SLOTS + s;
            let method = schema::find("exports", s as u16);
            let ix = method
                .and_then(|m| methods.iter().position(|x| std::ptr::eq(*x, m)))
                .map_or(u16::MAX, |i| i as u16);
            slots[id] = Slot { orig: AtomicUsize::new(0), method, ix, missing: method.is_none(), table: exports as u16, slot: s as u16 };
        }
        if !unknown.is_empty() {
            tracing::warn!(slots = %unknown.join(", "), "title capture: methods without a schema (recorded raw)");
        }
        let mut w = BufWriter::with_capacity(8 << 20, file);
        let mut head = Vec::new();
        head.extend_from_slice(MAGIC);
        head.extend_from_slice(&VERSION.to_le_bytes());
        head.extend_from_slice(&(methods.len() as u32).to_le_bytes());
        for m in &methods {
            let key = m.key();
            head.extend_from_slice(&(key.len() as u16).to_le_bytes());
            head.extend_from_slice(key.as_bytes());
        }
        head.extend_from_slice(&((tables.len() + 1) as u32).to_le_bytes());
        for t in tables.iter().map(|t| (t.family, t.layout as u8, t.kind as u8)).chain([("exports", 0, 255)]) {
            head.extend_from_slice(&(t.0.len() as u16).to_le_bytes());
            head.extend_from_slice(t.0.as_bytes());
            head.push(t.1);
            head.push(t.2);
        }
        if w.write_all(&head).and_then(|()| w.flush()).is_err() {
            return None;
        }
        tracing::info!(
            folder = %folder.display(),
            frames,
            tables = tables.len(),
            "title capture on: journal from now; frames when `go` appears"
        );
        Some(Capture {
            folder,
            frames,
            tables,
            slots,
            exports,
            window: AtomicBool::new(false),
            out: Mutex::new(Out {
                w,
                seq: 0,
                bytes: head.len() as u64,
                window_no: 0,
                frame: 0,
                asked: 0,
                start_core: [0; 4],
                count: FrameCount::default(),
                done: Vec::new(),
                by_method: HashMap::new(),
                image: None,
            }),
            views: Mutex::new(HashMap::new()),
            shaders: Mutex::new(HashSet::new()),
            began: std::time::Instant::now(),
            model: Mutex::new(mem::Model::default()),
            seen: Mutex::new(mem::Seen::default()),
            gate: AtomicU32::new(0),
            gate_lock: Mutex::new(()),
            gate_open: Condvar::new(),
            reference_base: AtomicU64::new(u64::MAX),
            card: Mutex::new(Vec::new()),
            uploads: Mutex::new(Vec::new()),
            preroll: AtomicBool::new(false),
            lists: Mutex::new(HashMap::new()),
        })
    }
}

/// Every table the core hands out: family, object kind, layout, slots.
fn registry() -> Vec<(&'static str, usize, Layout, &'static [*const ()])> {
    use Layout::*;
    vec![
        ("device", object::DEVICE, Old, &crate::device::FUNCTIONS.0[..]),
        ("dxgi_device", object::DXGI_DEVICE, Old, &crate::dxgi::DEVICE_FUNCTIONS.0[..]),
        ("adapter", object::ADAPTER, Old, &crate::dxgi::ADAPTER_FUNCTIONS.0[..]),
        ("factory", object::FACTORY, Old, &crate::dxgi::FACTORY_FUNCTIONS.0[..]),
        ("output", object::OUTPUT, Old, &crate::dxgi::OUTPUT_FUNCTIONS.0[..]),
        ("heap", object::HEAP, Old, &crate::resource::HEAP_FUNCTIONS.0[..]),
        ("resource", object::RESOURCE, Old, &crate::resource::RESOURCE_FUNCTIONS.0[..]),
        ("fence", object::FENCE, Old, &crate::fence::FUNCTIONS.0[..]),
        ("queue", object::QUEUE, Old, &crate::queue::FUNCTIONS.0[..]),
        ("queue", object::QUEUE, NewerQueue, &crate::queue::NEWER_FUNCTIONS.0[..]),
        ("allocator", object::ALLOCATOR, Old, &crate::list::ALLOCATOR_FUNCTIONS.0[..]),
        ("list", object::LIST, Old, &crate::list::LIST_FUNCTIONS.0[..]),
        ("list", object::LIST, NewerList, &crate::list::NEWER_LIST_FUNCTIONS.0[..]),
        ("list", object::LIST, Old, &crate::list::THIN_FUNCTIONS.0[..]),
        ("list", object::LIST, NewerList, &crate::list::NEWER_THIN_FUNCTIONS.0[..]),
        ("descriptor_heap", object::DESCRIPTOR_HEAP, Old, &crate::descriptor::FUNCTIONS.0[..]),
        ("root_signature", object::ROOT_SIGNATURE, Old, &crate::root::FUNCTIONS.0[..]),
        ("query_heap", object::QUERY_HEAP, Old, &crate::query::FUNCTIONS.0[..]),
        ("command_signature", object::COMMAND_SIGNATURE, Old, &crate::signature::FUNCTIONS.0[..]),
        ("pipeline", object::PIPELINE, Old, &crate::pipeline::FUNCTIONS.0[..]),
    ]
}

/// Puts our table in for `object`'s, before it is handed to the title.
pub(crate) fn tap(object: This) {
    let Some(cap) = capture() else { return };
    let table = object::table_of(object) as usize;
    if cap.tables.iter().any(|t| t.tapped == table) {
        return;
    }
    match cap.tables.iter().find(|t| t.base == table) {
        Some(t) => object::set_table(object, t.tapped as *const *const ()),
        None => {
            static WARNED: Mutex<Vec<usize>> = Mutex::new(Vec::new());
            let mut w = lock(&WARNED);
            if !w.contains(&table) {
                w.push(table);
                tracing::warn!(table = format_args!("{table:#x}"), "title capture: an object with a table not known; not tapped");
            }
        }
    }
}

/// The core's table that tapped table `table` stands for.
pub(crate) fn base_table(table: usize) -> Option<usize> {
    capture()?.tables.iter().find(|t| t.tapped == table).map(|t| t.base)
}

/// The address to give the title for module export `slot` (see
/// [`schema`]'s exports), `f` itself when the capture is off.
pub(crate) fn tap_export(slot: usize, f: usize) -> usize {
    let Some(cap) = capture() else { return f };
    let id = cap.exports * SLOTS + slot;
    if slot >= 8 || cap.slots[id].method.is_none() {
        return f;
    }
    cap.slots[id].orig.store(f, Release);
    stubs_base() + id * 16
}

/// A title memory notification from the OS layer.
pub(crate) fn note(kind: Note, a: u64, b: u64, c: u64, d: u64) {
    let Some(cap) = capture() else { return };
    lock(&cap.model).note(kind as u8, a, b, c, d);
    let mut r = Vec::with_capacity(64);
    r.extend_from_slice(&[0; 4]);
    r.push(R_NOTE);
    r.extend_from_slice(&[0; 8]);
    r.extend_from_slice(&thread().to_le_bytes());
    r.push(kind as u8);
    for v in [a, b, c, d] {
        r.extend_from_slice(&v.to_le_bytes());
    }
    let mut out = lock(&cap.out);
    out.put(&mut r);
}

impl Out {
    /// Numbers record `r` (its sequence number at byte 5, its length at 0)
    /// and writes it; returns the number.
    fn put(&mut self, r: &mut [u8]) -> u64 {
        self.seq += 1;
        let len = (r.len() - 4) as u32;
        r[..4].copy_from_slice(&len.to_le_bytes());
        if r.len() >= 13 && matches!(r[4], R_CALL | R_NOTE | R_MARK | R_DIRTY | R_IMAGE | R_WRITES | R_SLOTS | R_CARD | R_UPLOAD | R_OPEN | R_HEAP_DATA) {
            r[5..13].copy_from_slice(&self.seq.to_le_bytes());
        }
        self.bytes += r.len() as u64;
        self.count.bytes += r.len() as u64;
        if let Err(e) = self.w.write_all(r) {
            static FAILED: AtomicBool = AtomicBool::new(false);
            if !FAILED.swap(true, Relaxed) {
                tracing::error!(%e, "title capture: write failed");
            }
        }
        self.seq
    }
}

fn thread() -> u32 {
    // SAFETY: no arguments.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

// ---- The trampoline ----

/// What the trampoline saved, and what the hooks give back.
#[repr(C)]
struct Ctx {
    id: u64,
    regs: [u64; 4],
    xmm: [[u64; 2]; 4],
    stack: *const u64,
    orig: usize,
    rax: u64,
    xmm0: [u64; 2],
    seq: u64,
}
const _: () = {
    assert!(offset_of!(Ctx, regs) == 0x08);
    assert!(offset_of!(Ctx, xmm) == 0x28);
    assert!(offset_of!(Ctx, stack) == 0x68);
    assert!(offset_of!(Ctx, orig) == 0x70);
    assert!(offset_of!(Ctx, rax) == 0x78);
    assert!(offset_of!(Ctx, xmm0) == 0x80);
    assert!(offset_of!(Ctx, seq) == 0x90);
    assert!(size_of::<Ctx>() == 0x98);
};

/// A `Release` whose record waits for its result (it is written only if it
/// frees the object, outside a window).
const DEFERRED: u64 = u64::MAX;
/// A present outside a window: only looked at for `go`.
const PRESENT_ONLY: u64 = u64::MAX - 1;

// Stubs: 16 bytes each, `mov eax, <id>; jmp victory_tcap_common`. The
// trampoline: arguments 1-4 and the vector registers saved into a `Ctx` at
// rsp+0x80, stack arguments 5-16 copied to the callee's place, the method
// called between the hooks. 0x128 bytes of frame keep rsp 16-aligned.
std::arch::global_asm!(
    ".p2align 4",
    ".globl victory_tcap_stubs",
    "victory_tcap_stubs:",
    ".set victory_tcap_i, 0",
    ".rept {stubs}",
    ".p2align 4",
    ".byte 0xb8",
    ".long victory_tcap_i",
    ".byte 0xe9",
    ".long victory_tcap_common - . - 4",
    ".set victory_tcap_i, victory_tcap_i + 1",
    ".endr",
    ".p2align 4",
    "victory_tcap_common:",
    ".seh_proc victory_tcap_common",
    "sub rsp, 0x128",
    ".seh_stackalloc 0x128",
    ".seh_endprologue",
    "mov qword ptr [rsp+0x80], rax",
    "mov qword ptr [rsp+0x88], rcx",
    "mov qword ptr [rsp+0x90], rdx",
    "mov qword ptr [rsp+0x98], r8",
    "mov qword ptr [rsp+0xa0], r9",
    "movdqu xmmword ptr [rsp+0xa8], xmm0",
    "movdqu xmmword ptr [rsp+0xb8], xmm1",
    "movdqu xmmword ptr [rsp+0xc8], xmm2",
    "movdqu xmmword ptr [rsp+0xd8], xmm3",
    "lea rax, [rsp+0x150]",
    "mov qword ptr [rsp+0xe8], rax",
    "lea rcx, [rsp+0x80]",
    "call {before}",
    "mov qword ptr [rsp+0xf0], rax",
    "mov r10, qword ptr [rsp+0xe8]",
    "mov r11, qword ptr [r10+0x00]",
    "mov qword ptr [rsp+0x20], r11",
    "mov r11, qword ptr [r10+0x08]",
    "mov qword ptr [rsp+0x28], r11",
    "mov r11, qword ptr [r10+0x10]",
    "mov qword ptr [rsp+0x30], r11",
    "mov r11, qword ptr [r10+0x18]",
    "mov qword ptr [rsp+0x38], r11",
    "mov r11, qword ptr [r10+0x20]",
    "mov qword ptr [rsp+0x40], r11",
    "mov r11, qword ptr [r10+0x28]",
    "mov qword ptr [rsp+0x48], r11",
    "mov r11, qword ptr [r10+0x30]",
    "mov qword ptr [rsp+0x50], r11",
    "mov r11, qword ptr [r10+0x38]",
    "mov qword ptr [rsp+0x58], r11",
    "mov r11, qword ptr [r10+0x40]",
    "mov qword ptr [rsp+0x60], r11",
    "mov r11, qword ptr [r10+0x48]",
    "mov qword ptr [rsp+0x68], r11",
    "mov r11, qword ptr [r10+0x50]",
    "mov qword ptr [rsp+0x70], r11",
    "mov r11, qword ptr [r10+0x58]",
    "mov qword ptr [rsp+0x78], r11",
    "mov rcx, qword ptr [rsp+0x88]",
    "mov rdx, qword ptr [rsp+0x90]",
    "mov r8, qword ptr [rsp+0x98]",
    "mov r9, qword ptr [rsp+0xa0]",
    "movdqu xmm0, xmmword ptr [rsp+0xa8]",
    "movdqu xmm1, xmmword ptr [rsp+0xb8]",
    "movdqu xmm2, xmmword ptr [rsp+0xc8]",
    "movdqu xmm3, xmmword ptr [rsp+0xd8]",
    "call qword ptr [rsp+0xf0]",
    "mov qword ptr [rsp+0xf8], rax",
    "movdqu xmmword ptr [rsp+0x100], xmm0",
    "lea rcx, [rsp+0x80]",
    "call {after}",
    "mov rax, qword ptr [rsp+0xf8]",
    "movdqu xmm0, xmmword ptr [rsp+0x100]",
    "add rsp, 0x128",
    "ret",
    ".seh_endproc",
    stubs = const STUBS,
    before = sym before,
    after = sym after,
);

unsafe extern "C" {
    static victory_tcap_stubs: u8;
}

fn stubs_base() -> usize {
    (&raw const victory_tcap_stubs) as usize
}

impl Ctx {
    fn arg(&self, i: usize) -> u64 {
        if i < 4 {
            self.regs[i]
        } else {
            // SAFETY: the caller's stack arguments (twelve are copied anyway).
            unsafe { self.stack.add(i - 4).read() }
        }
    }

    fn float(&self, i: usize) -> u64 {
        if i < 4 { self.xmm[i][0] } else { self.arg(i) }
    }
}

thread_local!(static BUF: RefCell<Vec<u8>> = RefCell::new(Vec::with_capacity(1 << 16)));

/// The title held still by this thread's point, until its call is done
/// (and, for a submission, the card has read what it reads).
type Held = (Box<dyn std::any::Any + Send>, std::time::Instant);
thread_local!(static HELD: RefCell<Option<Held>> = const { RefCell::new(None) });

extern "system" fn before(ctx: &mut Ctx) -> usize {
    let cap = capture().expect("a stub runs only with the capture on");
    let gate = cap.gate.load(Acquire);
    if gate != 0 && gate != thread() {
        wait_at_gate(cap);
    }
    let slot = &cap.slots[ctx.id as usize];
    let orig = slot.orig.load(Acquire);
    ctx.seq = 0;
    let in_window = cap.window.load(Acquire);
    // The pre-roll records like a window, without its points.
    let window = in_window || cap.preroll.load(Acquire);
    let class = slot.method.map_or(Class::Frame, |m| m.class);
    if let Some(m) = slot.method {
        keep_views(cap, m, ctx);
        if !window && class == Class::Journal && !journaled(cap, m, ctx) {
            return orig;
        }
    }
    // (Releases stay journal calls in the pre-roll: written when they free.)
    if class == Class::Release && !in_window {
        ctx.seq = DEFERRED;
        return orig;
    }
    if !window && class == Class::Present {
        // Not written down, but it may begin a window.
        ctx.seq = PRESENT_ONLY;
        return orig;
    }
    if !window && class != Class::Journal {
        return orig;
    }
    let mut pre = Vec::new();
    if in_window && class == Class::Submit {
        dirty(cap);
        pre = at_point(cap, WHY_SUBMIT);
    } else if in_window && slot.method.is_some_and(|m| m.family == "fence" && m.slot == 10) {
        pre = at_point(cap, WHY_SIGNAL);
    }
    ctx.seq = record_call(cap, slot, ctx, in_window, pre);
    if !in_window && window {
        preroll_list(cap, slot, ctx);
    }
    orig
}

/// In the pre-roll: what a call does to its list's state.
fn preroll_list(cap: &Capture, slot: &Slot, ctx: &Ctx) {
    let Some(m) = slot.method else { return };
    let mut lists = lock(&cap.lists);
    match (m.family, m.slot) {
        ("list", 10 | 137) => {
            lists.insert(ctx.arg(0), (LIST_OPEN, ctx.seq));
        }
        ("list", 9) => {
            lists.entry(ctx.arg(0)).or_insert((LIST_INCOMPLETE, 0)).0 =
                if lists.get(&ctx.arg(0)).is_some_and(|l| l.0 == LIST_INCOMPLETE) { LIST_INCOMPLETE } else { LIST_CLOSED };
        }
        (f, _) if f.starts_with("list") => {
            lists.entry(ctx.arg(0)).or_insert((LIST_INCOMPLETE, 0));
        }
        ("queue", 10 | 33) => {
            let (n, p) = (ctx.arg(1) as u32 as usize, ctx.arg(2));
            if p != 0 && n <= 4096 {
                for k in 0..n {
                    lists.remove(&word(bytes(p, n * 8), k * 8));
                }
            }
        }
        _ => {}
    }
}

/// The core put card results into title memory `[at, at + len)` (a landing,
/// a copy back): noted in a window for the next point's `R_CARD`.
pub(crate) fn card_wrote(at: usize, len: usize) {
    let Some(cap) = capture() else { return };
    if len == 0 || !cap.window.load(Relaxed) {
        return;
    }
    lock(&cap.card).push((at as u64, (at + len) as u64));
}

/// Waits while the start image is made (with a bound, in case the thread
/// making it waits for this one).
fn wait_at_gate(cap: &Capture) {
    let mut g = lock(&cap.gate_lock);
    let began = std::time::Instant::now();
    while cap.gate.load(Acquire) != 0 {
        let (next, timeout) = cap
            .gate_open
            .wait_timeout(g, std::time::Duration::from_millis(100))
            .unwrap_or_else(|e| e.into_inner());
        g = next;
        if timeout.timed_out() && began.elapsed().as_secs() >= 20 {
            tracing::warn!("title capture: a call waited 20 s for the start image; let through");
            return;
        }
    }
}

/// Whether a journal call outside a window is written down: not the calls
/// whose effect the start image carries (descriptor writes and copies: its
/// slot table; `Map`: nothing to keep), nor a fence's address asked again.
fn journaled(cap: &Capture, m: &Method, ctx: &Ctx) -> bool {
    match (m.family, m.slot) {
        ("device", 17..=24 | 61 | 70 | 71) | ("resource", 8) => false,
        ("fence", 12) => lock(&cap.model).fence_addresses.insert(ctx.arg(0)),
        _ => true,
    }
}

/// A point of the window (before a submission or a CPU fence signal): the
/// records of title memory and descriptor slots changed since the last one,
/// to be written right before the call.
fn at_point(cap: &Capture, why: u8) -> Vec<Vec<u8>> {
    let began = std::time::Instant::now();
    // Every other title thread held still from here until the call is done
    // and the card has read what it reads (`after`): what is written down
    // is what the card reads.
    // The locks the hashing needs are taken before the title is held (a
    // held thread could be waiting to take one).
    mem::warm();
    let mut seen = lock(&cap.seen);
    let reading = crate::watch::title_memory_reading();
    // (A point's hashing and drain take well under this; past it a held
    // thread is what the drain waits for, and the watchdog lets them go.)
    let frozen = crate::freeze_title(4_000);
    let counts = frozen.as_ref().map_or([0; 3], |f| f.1);
    if let Some((f, _)) = frozen {
        HELD.with(|h| *h.borrow_mut() = Some((f, began)));
    }
    let p = {
        let lay = mem::layout(&lock(&cap.model));
        mem::point(lay, &mut seen)
    };
    drop(reading);
    drop(seen);
    let (window, frame) = {
        let out = lock(&cap.out);
        (out.window_no, out.frame)
    };
    let head = |kind: u8| {
        let mut r = Vec::with_capacity(64);
        r.extend_from_slice(&[0; 4]);
        r.push(kind);
        r.extend_from_slice(&[0; 8]); // seq
        r.extend_from_slice(&[0; 8]); // call_seq
        r.extend_from_slice(&thread().to_le_bytes());
        r.extend_from_slice(&window.to_le_bytes());
        r.extend_from_slice(&frame.to_le_bytes());
        r
    };
    let mut records = Vec::new();
    let mut card = std::mem::take(&mut *lock(&cap.card));
    if !card.is_empty() {
        card.sort_unstable();
        let mut joined: Vec<(u64, u64)> = Vec::new();
        for (at, end) in card {
            match joined.last_mut() {
                Some(last) if at <= last.1 => last.1 = last.1.max(end),
                _ => joined.push((at, end)),
            }
        }
        let mut r = head(R_CARD);
        r.extend_from_slice(&(joined.len() as u32).to_le_bytes());
        for (at, end) in joined {
            r.extend_from_slice(&at.to_le_bytes());
            r.extend_from_slice(&(end - at).to_le_bytes());
        }
        records.push(r);
    }
    {
        // Upload blocks: whole, when they changed since the last point.
        let mut uploads = lock(&cap.uploads);
        let mut r = head(R_UPLOAD);
        let at_n = r.len();
        r.extend_from_slice(&0u32.to_le_bytes());
        let mut n = 0u32;
        let mut buf = Vec::new();
        for u in uploads.iter_mut() {
            buf.resize(u.2 as usize, 0);
            // SAFETY: a copy that fails instead of faulting.
            if !unsafe { crate::safecopy::copy(buf.as_mut_ptr(), u.1 as *const u8, buf.len()) } {
                continue;
            }
            let hash = *blake3::hash(&buf).as_bytes();
            if u.4 == Some(hash) {
                continue;
            }
            u.4 = Some(hash);
            r.extend_from_slice(&u.3.to_le_bytes());
            r.extend_from_slice(&u.1.to_le_bytes());
            r.extend_from_slice(&(buf.len() as u32).to_le_bytes());
            r.extend_from_slice(&buf);
            n += 1;
        }
        if n > 0 {
            r[at_n..at_n + 4].copy_from_slice(&n.to_le_bytes());
            let mut out = lock(&cap.out);
            out.count.upload_bytes += (r.len() - at_n) as u64;
            drop(out);
            records.push(r);
        }
    }
    let bytes: u64 = p.runs.iter().map(|r| r.1.len() as u64).sum();
    if !p.runs.is_empty() {
        let mut r = head(R_WRITES);
        r.push(why);
        r.extend_from_slice(&(p.runs.len() as u32).to_le_bytes());
        r.reserve(bytes as usize + p.runs.len() * 12);
        for (at, b) in &p.runs {
            r.extend_from_slice(&at.to_le_bytes());
            r.extend_from_slice(&(b.len() as u32).to_le_bytes());
            r.extend_from_slice(b);
        }
        records.push(r);
    }
    if !p.slots.is_empty() {
        let mut r = head(R_SLOTS);
        r.extend_from_slice(&(p.slots.len() as u32).to_le_bytes());
        for s in &p.slots {
            s.encode(&mut r);
        }
        records.push(r);
    }
    let heap_data_bytes: u64 = p.heap_data.iter().map(|r| r.1.len() as u64).sum();
    if !p.heap_data.is_empty() {
        let mut r = head(R_HEAP_DATA);
        r.extend_from_slice(&(p.heap_data.len() as u32).to_le_bytes());
        for (at, b) in &p.heap_data {
            r.extend_from_slice(&at.to_le_bytes());
            r.extend_from_slice(&(b.len() as u32).to_le_bytes());
            r.extend_from_slice(b);
        }
        records.push(r);
    }
    let mut out = lock(&cap.out);
    let c = &mut out.count;
    c.heap_data_bytes += heap_data_bytes;
    c.points += 1;
    c.write_bytes += bytes;
    c.slots += p.slots.len() as u64;
    c.unknown_slots += p.unknown_slots;
    c.point_us += began.elapsed().as_micros() as u64;
    c.frozen[0] += u64::from(counts[0]);
    c.frozen[1] += u64::from(counts[1]);
    c.frozen[2] += u64::from(counts[2]);
    let _ = p.us;
    records
}

extern "system" fn after(ctx: &mut Ctx) {
    let held = HELD.with(|h| h.borrow_mut().take());
    if let Some((frozen, _)) = held {
        let cap = capture().expect("a stub runs only with the capture on");
        let submit = cap.slots[ctx.id as usize].method.is_some_and(|m| m.class == Class::Submit);
        let t = std::time::Instant::now();
        if submit {
            // Until the card has read what the submission reads.
            crate::queue::before_sync();
            crate::host::settle_now(crate::host::WHY_SYNC);
        }
        drop(frozen);
        lock(&cap.out).count.held_us += t.elapsed().as_micros() as u64;
    }
    if ctx.seq == 0 {
        return;
    }
    let cap = capture().expect("a stub runs only with the capture on");
    let slot = &cap.slots[ctx.id as usize];
    if ctx.seq == PRESENT_ONLY {
        let go = cap.folder.join("go");
        if go.exists() {
            // The frame from here is recorded whole; the window begins at
            // its present.
            let _ = std::fs::remove_file(&go);
            lock(&cap.lists).clear();
            lock(&cap.uploads).clear();
            cap.preroll.store(true, Release);
            tracing::info!("title capture: pre-roll frame begins (go found)");
        } else {
            let _ = lock(&cap.out).w.flush();
        }
        return;
    }
    if ctx.seq == DEFERRED {
        // Written only when it frees the object.
        if ctx.rax as u32 != 0 {
            return;
        }
        ctx.seq = record_call(cap, slot, ctx, false, Vec::new());
    }
    let mut r = Vec::with_capacity(64);
    r.extend_from_slice(&[0; 4]);
    r.push(R_RETURN);
    r.extend_from_slice(&ctx.seq.to_le_bytes());
    r.extend_from_slice(&ctx.rax.to_le_bytes());
    let mut outs: Vec<(u8, u64)> = Vec::new();
    let mut blobs: Vec<(u16, &[u8])> = Vec::new();
    if let Some(m) = slot.method {
        for (i, a) in m.args.iter().enumerate() {
            let p = ctx.arg(i);
            match a {
                A::Out if p != 0 => {
                    // SAFETY: the core just wrote it.
                    outs.push((i as u8, unsafe { (p as *const u64).read_unaligned() }));
                }
                A::Out4 if p != 0 => {
                    // SAFETY: as above.
                    outs.push((i as u8, u64::from(unsafe { (p as *const u32).read_unaligned() })));
                }
                A::InOut(n) if p != 0 => {
                    let len = ctx.arg(*n as usize) as usize;
                    if len > 0 && len < 1 << 20 {
                        // SAFETY: the title's buffer of `len` bytes.
                        blobs.push((schema::TAG_AFTER, unsafe { std::slice::from_raw_parts(p as *const u8, len) }));
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(m) = slot.method {
        if m.class == Class::Release && ctx.rax as u32 == 0 {
            forget(cap, ctx.arg(0));
        }
        if let Some(extra) = made(cap, m, ctx) {
            outs.push(extra);
        }
        if cap.window.load(Acquire) && m.family == "device" {
            api_wrote(cap, m, ctx);
        }
        // From the pre-roll on: its replayed lists' blocks are written at the
        // window's first point.
        if cap.window.load(Acquire) || cap.preroll.load(Acquire) {
            match (m.family, m.slot) {
                ("list+", 148) if ctx.rax != 0 => {
                    lock(&cap.uploads).push((ctx.arg(0), ctx.rax, ctx.arg(1), ctx.seq, None));
                }
                // A list reset lets its upload blocks go.
                ("list", 10 | 137) => lock(&cap.uploads).retain(|u| u.0 != ctx.arg(0)),
                _ => {}
            }
        }
    }
    r.push(outs.len() as u8);
    for (i, v) in outs {
        r.push(i);
        r.extend_from_slice(&v.to_le_bytes());
    }
    r.extend_from_slice(&(blobs.len() as u16).to_le_bytes());
    for (tag, b) in blobs {
        r.extend_from_slice(&tag.to_le_bytes());
        r.extend_from_slice(&(b.len() as u32).to_le_bytes());
        r.extend_from_slice(b);
    }
    let present = slot.method.is_some_and(|m| m.class == Class::Present);
    let mut out = lock(&cap.out);
    out.put(&mut r);
    if present {
        presented(cap, &mut out);
        if cap.preroll.load(Acquire) && !cap.window.load(Acquire) {
            drop(out);
            begin_window(cap);
        }
    }
}

/// The object a create made, kept in the model; what the return record
/// gets beside the outs: a resource's GPU address, a fence value's address.
fn made(cap: &Capture, m: &Method, ctx: &Ctx) -> Option<(u8, u64)> {
    let kind = match (m.family, m.slot) {
        ("device", 36) => mem::O_FENCE,
        ("device", 14) => mem::O_DESCRIPTOR_HEAP,
        ("device", 27 | 29 | 76 | 127 | 133) => mem::O_RESOURCE,
        ("device", 28) => mem::O_HEAP,
        _ => return None,
    };
    if (ctx.rax as u32 as i32) < 0 {
        return None;
    }
    let at = m.args.iter().rposition(|a| matches!(a, A::Out))?;
    let p = ctx.arg(at);
    if p == 0 {
        return None;
    }
    // SAFETY: the core just wrote the object there.
    let object = unsafe { (p as *const u64).read_unaligned() };
    if object == 0 {
        return None;
    }
    lock(&cap.model).objects.insert(object, kind);
    match kind {
        mem::O_RESOURCE => Some((OUT_GPU_ADDRESS, crate::resource::tcapture_resource(object as This).0)),
        mem::O_FENCE => Some((OUT_FENCE_ADDRESS, crate::fence::value_address(object as This))),
        _ => None,
    }
}

/// An object freed: out of the model.
fn forget(cap: &Capture, object: u64) {
    let mut model = lock(&cap.model);
    model.objects.remove(&object);
    model.fence_addresses.remove(&object);
}

/// A descriptor write or copy through the core in a window: the next point
/// leaves those slots out (the call is in the stream).
fn api_wrote(cap: &Capture, m: &Method, ctx: &Ctx) {
    let one = |i: usize| vec![ctx.arg(i)];
    let handles = match m.slot {
        17 | 22 | 61 => one(2),
        18 | 20 | 21 | 70 | 71 => one(3),
        19 => one(4),
        24 => {
            let step = u64::from(crate::descriptor::increment_size(std::ptr::null(), ctx.arg(4) as u32));
            (0..ctx.arg(1) as u32 as u64).map(|k| ctx.arg(2) + k * step).collect()
        }
        23 => {
            let step = u64::from(crate::descriptor::increment_size(std::ptr::null(), ctx.arg(7) as u32));
            let (n, starts, sizes) = (ctx.arg(1) as u32 as usize, ctx.arg(2), ctx.arg(3));
            if starts == 0 {
                return;
            }
            let mut all = Vec::new();
            for r in 0..n {
                let start = word(bytes(starts, (r + 1) * 8), r * 8);
                let count = if sizes == 0 { 1 } else { word32(bytes(sizes, (r + 1) * 4), r * 4) };
                all.extend((0..u64::from(count)).map(|k| start + k * step));
            }
            all
        }
        _ => return,
    };
    lock(&cap.seen).api_wrote(&handles);
}

/// Writes down a call; its sequence number.
fn record_call(cap: &Capture, slot: &Slot, ctx: &Ctx, window: bool, pre: Vec<Vec<u8>>) -> u64 {
    BUF.with(|b| {
        let mut b = b.borrow_mut();
        b.clear();
        let flags = if window {
            schema::FLAG_WINDOW
        } else if cap.preroll.load(Relaxed)
            && slot.method.is_none_or(|m| !matches!(m.class, Class::Journal | Class::Release))
        {
            // (Journal calls stay journal calls: what they make is made.)
            schema::FLAG_PREROLL
        } else {
            0
        };
        let mut e = Enc { b: &mut *b, blobs: 0, flags };
        e.b.extend_from_slice(&[0; 4]);
        e.b.push(R_CALL);
        e.b.extend_from_slice(&[0; 8]);
        e.b.extend_from_slice(&thread().to_le_bytes());
        e.b.extend_from_slice(&slot.table.to_le_bytes());
        e.b.extend_from_slice(&slot.slot.to_le_bytes());
        e.b.extend_from_slice(&slot.ix.to_le_bytes());
        let flags_at = e.b.len();
        e.b.push(0);
        match slot.method {
            Some(m) => {
                e.b.push(m.args.len() as u8);
                for (i, a) in m.args.iter().enumerate() {
                    let v = if matches!(a, A::F) { ctx.float(i) } else { ctx.arg(i) };
                    e.b.extend_from_slice(&v.to_le_bytes());
                }
                let blobs_at = e.b.len();
                e.b.extend_from_slice(&[0; 2]);
                for (i, a) in m.args.iter().enumerate() {
                    e.arg(cap, ctx, i, a);
                }
                let n = e.blobs;
                e.b[blobs_at..blobs_at + 2].copy_from_slice(&n.to_le_bytes());
            }
            None => {
                // Not a method the core has (or one without a schema): the
                // register arguments as they came.
                e.flags |= if slot.missing { schema::FLAG_MISSING } else { schema::FLAG_NO_SCHEMA };
                e.b.push(4);
                for i in 0..4 {
                    e.b.extend_from_slice(&ctx.arg(i).to_le_bytes());
                }
                e.b.extend_from_slice(&[0; 2]);
            }
        }
        let flags = e.flags;
        b[flags_at] = flags;
        let mut out = lock(&cap.out);
        if window {
            let c = &mut out.count;
            c.calls += 1;
            for bit in 0..8 {
                if flags >> bit & 1 != 0 {
                    c.flags[bit] += 1;
                }
            }
            if let Some(m) = slot.method {
                if m.family.starts_with("list") {
                    c.list_calls += 1;
                    if written_down(m) {
                        c.list_written += 1;
                    }
                }
            } else if cap.tables.get(slot.table as usize).is_some_and(|t| t.kind == object::LIST) {
                c.list_calls += 1;
            }
            *out.by_method.entry(slot.ix).or_default() += 1;
        }
        // Records that go right before the call: they name it.
        let call_seq = out.seq + pre.len() as u64 + 1;
        for mut r in pre {
            r[13..21].copy_from_slice(&call_seq.to_le_bytes());
            out.put(&mut r);
        }
        out.put(&mut b)
    })
}

/// Whether the core writes calls of `m` down (`list::thin`): all list
/// methods but those that record nothing.
fn written_down(m: &Method) -> bool {
    const NOTHING: [u16; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 28, 29, 33, 34, 73, 99, 124];
    match m.family {
        "list" => !NOTHING.contains(&m.slot),
        "list+" => m.slot != 142,
        _ => false,
    }
}

/// The encoder of one call's blobs.
struct Enc<'a> {
    b: &'a mut Vec<u8>,
    blobs: u16,
    flags: u8,
}

/// The bytes at `p` (the title's, `len` of them).
fn bytes<'a>(p: u64, len: usize) -> &'a [u8] {
    // SAFETY: the title passes `len` bytes at `p` (the core reads them too).
    unsafe { std::slice::from_raw_parts(p as *const u8, len) }
}

fn word(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 8).map_or(0, |w| u64::from_le_bytes(w.try_into().unwrap()))
}

fn word32(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |w| u32::from_le_bytes(w.try_into().unwrap()))
}

/// Largest array or byte run copied (a guard against a count gone wrong).
const MAX_COPY: usize = 256 << 20;

impl Enc<'_> {
    fn blob(&mut self, tag: u16, b: &[u8]) {
        self.b.extend_from_slice(&tag.to_le_bytes());
        self.b.extend_from_slice(&(b.len() as u32).to_le_bytes());
        self.b.extend_from_slice(b);
        self.blobs += 1;
    }

    fn arg(&mut self, cap: &Capture, ctx: &Ctx, i: usize, a: &A) {
        let p = ctx.arg(i);
        let tag = i as u16;
        match *a {
            A::Iid if p != 0 => self.blob(tag, bytes(p, 16)),
            A::Name if p != 0 => {
                // SAFETY: a NUL-terminated name (at most 4096 units read).
                let len = (0..4096).take_while(|&k| unsafe { (p as *const u16).add(k).read_unaligned() } != 0).count();
                self.blob(tag, bytes(p, len * 2));
            }
            A::S(st) if p != 0 => {
                let b = bytes(p, st.size);
                self.blob(tag, b);
                self.nested(cap, st, b);
            }
            A::N(st, n) => {
                let count = ctx.arg(n as usize) as u32 as usize;
                if p != 0 && count > 0 && count * st.size <= MAX_COPY {
                    let all = bytes(p, count * st.size);
                    self.blob(tag, all);
                    if st.nested != Nested::No {
                        for item in all.chunks(st.size) {
                            self.nested(cap, st, item);
                        }
                    }
                }
            }
            A::Bytes(n) | A::InOut(n) => {
                let len = ctx.arg(n as usize) as usize;
                if p != 0 && len > 0 && len <= MAX_COPY {
                    self.blob(tag, bytes(p, len));
                }
            }
            A::Rtv => self.views(cap, &[p], 2),
            A::Dsv => self.views(cap, &[p], 3),
            A::RtvArray => {
                let count = ctx.arg(1) as u32 as usize;
                let one = ctx.arg(3) as u32 != 0;
                if p != 0 && count > 0 && count <= 8 {
                    let n = if one { 1 } else { count };
                    let handles = bytes(p, n * 8);
                    self.blob(tag, handles);
                    let step = u64::from(crate::descriptor::increment_size(std::ptr::null(), 2));
                    let all: Vec<u64> = (0..count)
                        .map(|k| if one { word(handles, 0) + k as u64 * step } else { word(handles, k * 8) })
                        .collect();
                    self.views(cap, &all, 2);
                }
            }
            A::DsvPtr if p != 0 => {
                let handle = bytes(p, 8);
                self.blob(tag, handle);
                self.views(cap, &[word(handle, 0)], 3);
            }
            _ => {}
        }
    }

    /// The views behind render target or depth handles.
    fn views(&mut self, cap: &Capture, handles: &[u64], kind: u32) {
        let views = lock(&cap.views);
        let mut b = Vec::with_capacity(handles.len() * schema::VIEW_BYTES);
        for &h in handles {
            b.extend_from_slice(&h.to_le_bytes());
            match views.get(&h).filter(|v| v.kind == kind) {
                Some(v) => {
                    b.extend_from_slice(&1u32.to_le_bytes());
                    b.extend_from_slice(&v.kind.to_le_bytes());
                    b.extend_from_slice(&v.resource.to_le_bytes());
                    b.extend_from_slice(&u32::from(v.desc.is_some()).to_le_bytes());
                    for d in v.desc.unwrap_or_default() {
                        b.extend_from_slice(&d.to_le_bytes());
                    }
                }
                None => {
                    self.flags |= schema::FLAG_VIEW_UNKNOWN;
                    b.extend_from_slice(&0u32.to_le_bytes());
                    b.extend_from_slice(&kind.to_le_bytes());
                    b.extend_from_slice(&[0; 8 + 4 + 24]);
                }
            }
        }
        drop(views);
        self.blob(schema::TAG_VIEW, &b);
    }

    /// A shader container: its hash and length here, its bytes in `blobs/`
    /// once.
    fn shader(&mut self, cap: &Capture, p: u64, len: u64) {
        if p == 0 || len == 0 || len as usize > MAX_COPY {
            return;
        }
        let code = bytes(p, len as usize);
        let hash = *blake3::hash(code).as_bytes();
        if lock(&cap.shaders).insert(hash) {
            let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
            if let Err(e) = std::fs::write(cap.folder.join("blobs").join(format!("{hex}.bin")), code) {
                tracing::error!(%e, "title capture: shader not written");
            }
        }
        let mut b = [0u8; 40];
        b[..32].copy_from_slice(&hash);
        b[32..].copy_from_slice(&len.to_le_bytes());
        self.blob(schema::TAG_SHADER, &b);
    }

    fn string(&mut self, p: u64) {
        if p == 0 {
            return;
        }
        // SAFETY: a NUL-terminated name (at most 256 bytes read).
        let len = (0..256).take_while(|&k| unsafe { (p as *const u8).add(k).read() } != 0).count();
        self.blob(schema::TAG_STRING, bytes(p, len));
    }

    fn array(&mut self, p: u64, count: usize, size: usize) -> Option<&'static [u8]> {
        if p == 0 || count == 0 || count * size > MAX_COPY {
            return None;
        }
        let b = bytes(p, count * size);
        self.blob(schema::TAG_BYTES, b);
        Some(b)
    }

    /// Stream output (`D3D12_STREAM_OUTPUT_DESC` at `so`).
    fn stream_output(&mut self, so: &[u8]) {
        if let Some(entries) = self.array(word(so, 0), word32(so, 8) as usize, schema::SO_ENTRY) {
            for e in entries.chunks(schema::SO_ENTRY) {
                self.string(word(e, 8));
            }
        }
        self.array(word(so, 16), word32(so, 24) as usize, 4);
    }

    /// An input layout (`D3D12_INPUT_LAYOUT_DESC` at `il`).
    fn input_layout(&mut self, il: &[u8]) {
        if let Some(elements) = self.array(word(il, 0), word32(il, 8) as usize, schema::INPUT_ELEMENT) {
            for e in elements.chunks(schema::INPUT_ELEMENT) {
                self.string(word(e, 0));
            }
        }
    }

    fn nested(&mut self, cap: &Capture, st: &St, b: &[u8]) {
        match st.nested {
            Nested::No => {}
            Nested::Graphics => {
                for k in 0..5 {
                    self.shader(cap, word(b, 8 + 16 * k), word(b, 16 + 16 * k));
                }
                self.stream_output(&b[88..120]);
                self.input_layout(&b[552..568]);
                self.array(word(b, 632), word(b, 640) as usize, 1);
            }
            Nested::Compute => {
                self.shader(cap, word(b, 8), word(b, 16));
                self.array(word(b, 40), word(b, 48) as usize, 1);
            }
            Nested::Stream => {
                let size = word(b, 0) as usize;
                let Some(stream) = self.array(word(b, 8), size, 1) else { return };
                let mut at = 0;
                while at + 8 <= size {
                    let kind = word32(stream, at);
                    let Some((len, stage)) = crate::pipeline::subobject(kind) else {
                        self.flags |= schema::FLAG_STREAM_UNKNOWN;
                        break;
                    };
                    let sub = &stream[at..(at + len).min(size)];
                    if stage.is_some() {
                        self.shader(cap, word(sub, 8), word(sub, 16));
                    }
                    match kind {
                        7 if sub.len() >= 40 => self.stream_output(&sub[8..40]),
                        12 if sub.len() >= 24 => self.input_layout(&sub[8..24]),
                        19 => {
                            self.array(word(sub, 8), word(sub, 16) as usize, 1);
                        }
                        22 => {
                            self.array(word(sub, 16), word32(sub, 8) as usize, 8);
                        }
                        _ => {}
                    }
                    at += len;
                }
            }
            Nested::Signature => {
                self.array(word(b, 8), word32(b, 4) as usize, schema::SIGNATURE_ARG);
            }
            Nested::Plane => {
                self.array(word(b, 16), word32(b, 8) as usize, 8);
            }
            Nested::PageBatch => {
                self.array(word(b, 16), word32(b, 8) as usize, schema::PAGE_RANGE);
            }
            Nested::BarrierGroup => match schema::GROUP_BARRIER.get(word32(b, 0) as usize) {
                Some(&size) => {
                    self.array(word(b, 8), word32(b, 4) as usize, size);
                }
                None => self.flags |= schema::FLAG_STREAM_UNKNOWN,
            },
        }
    }
}

/// Keeps the render target and depth views written, so that a handle in a
/// list call can be written down as its view.
fn keep_views(cap: &Capture, m: &Method, ctx: &Ctx) {
    if m.family != "device" {
        return;
    }
    let desc = |p: u64| {
        (p != 0).then(|| {
            let b = bytes(p, 24);
            std::array::from_fn(|k| word32(b, k * 4))
        })
    };
    match m.slot {
        20 | 21 => {
            let kind = if m.slot == 20 { 2 } else { 3 };
            let view = View { kind, resource: ctx.arg(1), desc: desc(ctx.arg(2)) };
            lock(&cap.views).insert(ctx.arg(3), view);
        }
        24 => {
            let kind = ctx.arg(4) as u32;
            if kind == 2 || kind == 3 {
                let step = u64::from(crate::descriptor::increment_size(std::ptr::null(), kind));
                let (count, dst, src) = (ctx.arg(1) as u32 as u64, ctx.arg(2), ctx.arg(3));
                let mut views = lock(&cap.views);
                for k in 0..count {
                    copy_view(&mut views, dst + k * step, src + k * step);
                }
            }
        }
        23 => {
            let kind = ctx.arg(7) as u32;
            if kind == 2 || kind == 3 {
                let step = u64::from(crate::descriptor::increment_size(std::ptr::null(), kind));
                let expand = |ranges: u64, starts: u64, sizes: u64| -> Vec<u64> {
                    let mut all = Vec::new();
                    for r in 0..ranges as u32 as usize {
                        let start = word(bytes(starts, (r + 1) * 8), r * 8);
                        let n = if sizes == 0 { 1 } else { word32(bytes(sizes, (r + 1) * 4), r * 4) };
                        all.extend((0..u64::from(n)).map(|k| start + k * step));
                    }
                    all
                };
                if ctx.arg(2) == 0 || ctx.arg(5) == 0 {
                    return;
                }
                let dst = expand(ctx.arg(1), ctx.arg(2), ctx.arg(3));
                let src = expand(ctx.arg(4), ctx.arg(5), ctx.arg(6));
                let mut views = lock(&cap.views);
                for (d, s) in dst.into_iter().zip(src) {
                    copy_view(&mut views, d, s);
                }
            }
        }
        _ => {}
    }
}

fn copy_view(views: &mut HashMap<u64, View>, dst: u64, src: u64) {
    match views.get(&src).copied() {
        Some(v) => {
            views.insert(dst, v);
        }
        None => {
            views.remove(&dst);
        }
    }
}

/// The core's own counters: list calls recorded, calls translated, and how
/// often each went back to 0.
fn core_counters() -> [u64; 4] {
    let (translated, lines) = crate::list::thin::translated();
    [
        crate::copystat::peek(crate::copystat::C::RecordCalls),
        translated,
        crate::copystat::RESETS.load(Relaxed),
        lines,
    ]
}

/// Before a submission in a window: the pages the core found written since
/// the last one.
fn dirty(cap: &Capture) {
    let mut out = lock(&cap.out);
    let (pages, parts, now) = crate::watch::written_since(out.asked);
    out.asked = now;
    let c = &mut out.count;
    c.submissions += 1;
    c.dirty_pages += pages;
    c.dirty_parts += parts;
    c.dirty.push((pages, parts));
    let (window, frame) = (out.window_no, out.frame);
    let mut r = Vec::with_capacity(48);
    r.extend_from_slice(&[0; 4]);
    r.push(R_DIRTY);
    r.extend_from_slice(&[0; 8]);
    r.extend_from_slice(&window.to_le_bytes());
    r.extend_from_slice(&frame.to_le_bytes());
    r.extend_from_slice(&pages.to_le_bytes());
    r.extend_from_slice(&parts.to_le_bytes());
    out.put(&mut r);
}

fn mark(cap: &Capture, out: &mut Out, kind: u8, core: [u64; 4]) {
    let mut r = Vec::with_capacity(80);
    r.extend_from_slice(&[0; 4]);
    r.push(R_MARK);
    r.extend_from_slice(&[0; 8]);
    r.push(kind);
    r.extend_from_slice(&out.window_no.to_le_bytes());
    r.extend_from_slice(&out.frame.to_le_bytes());
    for v in core {
        r.extend_from_slice(&v.to_le_bytes());
    }
    r.extend_from_slice(&(cap.began.elapsed().as_nanos() as u64).to_le_bytes());
    r.extend_from_slice(&crate::queue::presented().to_le_bytes());
    out.put(&mut r);
}

/// A present of a window has returned: a frame done, and the window's end
/// after the last.
fn presented(cap: &Capture, out: &mut Out) {
    let core = core_counters();
    if cap.window.load(Acquire) {
        out.frame += 1;
        out.count.core = core;
        let done = std::mem::take(&mut out.count);
        out.done.push(done);
        mark(cap, out, MARK_PRESENT, core);
        if out.frame >= cap.frames {
            cap.window.store(false, Release);
            mark(cap, out, MARK_END, core);
            summary(cap, out);
        }
    }
    let _ = out.w.flush();
}

/// `go` was found at a present: the window begins after it, with the start
/// image. Every other thread of the title is held at the entry of its next
/// call meanwhile; what was submitted is drained and the card let finish
/// first.
fn begin_window(cap: &Capture) {
    let began = std::time::Instant::now();
    crate::queue::before_sync();
    crate::host::settle_now(crate::host::WHY_SYNC);
    cap.gate.store(thread(), Release);
    let (mut rounds, mut idle) = (0u32, false);
    while rounds < 8 {
        rounds += 1;
        crate::queue::before_sync();
        crate::host::settle_now(crate::host::WHY_SYNC);
        if crate::queue::queued() == 0 && crate::host::card_idle() {
            idle = true;
            break;
        }
    }
    let queued = crate::queue::queued();
    let core = core_counters();
    let core_frame = crate::queue::presented();
    let window_no = {
        let mut out = lock(&cap.out);
        out.window_no += 1;
        out.frame = 0;
        out.done.clear();
        out.by_method.clear();
        out.count = FrameCount::default();
        out.start_core = core;
        out.asked = crate::watch::asking_now();
        mark(cap, &mut out, MARK_START, core);
        // The lists whose pre-roll calls come first.
        let lists = std::mem::take(&mut *lock(&cap.lists));
        cap.preroll.store(false, Release);
        let mut r = Vec::with_capacity(32 + lists.len() * 17);
        r.extend_from_slice(&[0; 4]);
        r.push(R_OPEN);
        r.extend_from_slice(&[0; 8]);
        r.extend_from_slice(&out.window_no.to_le_bytes());
        r.extend_from_slice(&(lists.len() as u32).to_le_bytes());
        let mut incomplete = 0;
        for (list, (state, seq)) in &lists {
            r.extend_from_slice(&list.to_le_bytes());
            r.push(*state);
            r.extend_from_slice(&seq.to_le_bytes());
            incomplete += u32::from(*state == LIST_INCOMPLETE);
        }
        out.put(&mut r);
        tracing::info!(lists = lists.len(), incomplete, "title capture: lists open at the window's start");
        lock(&cap.card).clear();
        out.window_no
    };
    let path = cap.folder.join(format!("image-{window_no}.bin"));
    let info = mem::StartInfo {
        window: window_no,
        core_frame,
        time_ns: cap.began.elapsed().as_nanos() as u64,
        idle,
        rounds,
        queued,
    };
    mem::warm();
    let image = {
        let mut seen = lock(&cap.seen);
        let _reading = crate::watch::title_memory_reading();
        let model = lock(&cap.model).clone();
        // (Writing the image takes several seconds.)
        let frozen = crate::freeze_title(60_000);
        let image = mem::write_image(&path, &model, &mut seen, &info, began);
        (image, frozen.as_ref().map_or([0; 3], |f| f.1))
    };
    let (image, image_frozen) = image;
    let stats = match image {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(%e, "title capture: start image not written");
            mem::ImageStats::default()
        }
    };
    start_references(cap, core_frame);
    let stall = began.elapsed();
    {
        let mut out = lock(&cap.out);
        let mut r = Vec::with_capacity(48);
        r.extend_from_slice(&[0; 4]);
        r.push(R_IMAGE);
        r.extend_from_slice(&[0; 8]);
        r.extend_from_slice(&window_no.to_le_bytes());
        r.extend_from_slice(&stats.bytes.to_le_bytes());
        r.extend_from_slice(&(stall.as_micros() as u64).to_le_bytes());
        out.put(&mut r);
        out.image = Some((stats, stall.as_micros() as u64, idle, rounds));
        cap.window.store(true, Release);
        let _ = out.w.flush();
    }
    {
        let _g = lock(&cap.gate_lock);
        cap.gate.store(0, Release);
        cap.gate_open.notify_all();
    }
    tracing::info!(
        window = window_no,
        frames = cap.frames,
        image_mb = format_args!("{:.1}", stats.bytes as f64 / 1e6),
        stored_mb = format_args!("{:.1}", stats.stored as f64 / 1e6),
        slots = stats.slots,
        unknown_slots = stats.unknown_slots,
        unread_pages = stats.unread_pages,
        flush_buffers = stats.flush.buffers,
        flush_buffer_mb = format_args!("{:.1}", stats.flush.buffer_pages as f64 * 4096.0 / 1e6),
        flush_textures = stats.flush.textures,
        flush_texture_mb = format_args!("{:.1}", stats.flush.texture_bytes as f64 / 1e6),
        flush_skipped = stats.flush.skipped,
        flush_stale_pages = stats.flush.stale_pages,
        flush_heap_card_dwords = stats.flush.heap_card_dwords,
        flush_ms = format_args!("{:.1}", stats.flush.us as f64 / 1e3),
        idle,
        rounds,
        stall_ms = format_args!("{:.1}", stall.as_secs_f64() * 1e3),
        held = ?image_frozen,
        "title capture: start image written; frame window begins"
    );
}

/// `window-<n>.txt`: what each frame counted, beside the core's counters.
fn summary(cap: &Capture, out: &mut Out) {
    let mut s = String::new();
    use std::fmt::Write as _;
    let _ = writeln!(s, "title capture window {} ({} frames)", out.window_no, out.done.len());
    if let Some((i, stall, idle, rounds)) = out.image {
        let _ = writeln!(
            s,
            "start image: {:.1} MB file, {:.1} MB stored of {:.1} MB spanned, slots {} (unknown {}), other data in heap pages {} runs {:.1} KB, unread pages {}, stall {:.1} ms, idle {idle} after {rounds} rounds",
            i.bytes as f64 / 1e6,
            i.stored as f64 / 1e6,
            i.spanned as f64 / 1e6,
            i.slots,
            i.unknown_slots,
            i.heap_data.0,
            i.heap_data.1 as f64 / 1e3,
            i.unread_pages,
            stall as f64 / 1e3
        );
        let fl = i.flush;
        let _ = writeln!(
            s,
            "flush: {} copies looked at ({:.1} MB), {} pages the card wrote ({:.1} MB); {} pages of PC-memory copies differ (stale or written, not stored); {} card-written dwords in descriptor heaps (not stored); {} textures ({:.1} MB); {} not read; {:.1} ms",
            fl.buffers,
            fl.buffer_bytes as f64 / 1e6,
            fl.buffer_pages,
            fl.buffer_pages as f64 * 4096.0 / 1e6,
            fl.stale_pages,
            fl.heap_card_dwords,
            fl.textures,
            fl.texture_bytes as f64 / 1e6,
            fl.skipped,
            fl.us as f64 / 1e3
        );
    }
    let _ = writeln!(
        s,
        "frame  calls  list-calls  list-written  core-recorded  core-translated  MB  submissions  dirty-pages(64K)  dirty-4K  flags(missing,stream,view)"
    );
    let mut last = out.start_core;
    for (k, f) in out.done.iter().enumerate() {
        let reset = |i: usize, g: usize| f.core[g] != last[g] || f.core[i] < last[i];
        let delta = |i: usize, g: usize| {
            if reset(i, g) { "reset".to_owned() } else { (f.core[i] - last[i]).to_string() }
        };
        let _ = writeln!(
            s,
            "{:5}  {:5}  {:10}  {:12}  {:>13}  {:>15}  {:.1}  {:11}  {:16}  {:8}  {},{},{}",
            k + 1,
            f.calls,
            f.list_calls,
            f.list_written,
            delta(0, 2),
            delta(1, 3),
            f.bytes as f64 / 1e6,
            f.submissions,
            f.dirty_pages,
            f.dirty_parts,
            f.flags[1],
            f.flags[2],
            f.flags[3],
        );
        let per: Vec<String> = f.dirty.iter().map(|(p, q)| format!("{p}/{q}")).collect();
        let _ = writeln!(s, "       dirty per submission (pages/4K parts): {}", per.join(" "));
        let _ = writeln!(
            s,
            "       points {}: CPU writes {:.1} MB, upload memory {:.3} MB, slots changed by CPU {} (unknown {}), other data in heap pages {:.1} KB, {:.1} ms spent",
            f.points,
            f.write_bytes as f64 / 1e6,
            f.upload_bytes as f64 / 1e6,
            f.slots,
            f.unknown_slots,
            f.heap_data_bytes as f64 / 1e3,
            f.point_us as f64 / 1e3
        );
        let _ = writeln!(
            s,
            "       title held at points: {} thread-holds, {} left running, {} retries; {:.1} ms held through the calls and drains",
            f.frozen[0],
            f.frozen[1],
            f.frozen[2],
            f.held_us as f64 / 1e3
        );
        last = f.core;
    }
    let methods: Vec<&Method> = schema::methods().collect();
    let mut by: Vec<(u16, u64)> = out.by_method.iter().map(|(&k, &v)| (k, v)).collect();
    by.sort_by(|a, b| b.1.cmp(&a.1));
    let _ = writeln!(s, "calls by method (whole window):");
    for (ix, n) in by {
        let name = methods.get(ix as usize).map_or("(no schema)".to_owned(), |m| m.key());
        let _ = writeln!(s, "  {n:8}  {name}");
    }
    let _ = writeln!(s, "file so far: {:.1} MB", out.bytes as f64 / 1e6);
    let path = cap.folder.join(format!("window-{}.txt", out.window_no));
    if let Err(e) = std::fs::write(&path, &s) {
        tracing::error!(%e, "title capture: summary not written");
    }
    tracing::info!(window = out.window_no, path = %path.display(), "title capture: frame window written");
}

// ---- Reference pictures ----

/// The window starts after present `core_frame`: its presents' pictures
/// go to `reference/`.
fn start_references(cap: &Capture, core_frame: u64) {
    let dir = cap.folder.join("reference");
    let _ = std::fs::create_dir_all(&dir);
    let head = format!("# hash={}\nn\tframe\tw\th\tformat\thash\n", read::REFERENCE_HASH);
    if let Err(e) = std::fs::write(dir.join("presents.tsv"), head) {
        tracing::error!(%e, "title capture: presents.tsv not written");
    }
    cap.reference_base.store(core_frame, Release);
}

/// The window's present number (1-based) of the core's present `frame`, if
/// the capture wants its picture.
pub(crate) fn reference_index(frame: u64) -> Option<u32> {
    let cap = capture()?;
    let base = cap.reference_base.load(Acquire);
    if base == u64::MAX || frame <= base || frame - base > u64::from(cap.frames) {
        return None;
    }
    Some((frame - base) as u32)
}

/// Bytes per pixel of the formats a present can have (4 when not known).
fn pixel_bytes(format: u32) -> usize {
    match format {
        2..=4 => 16,
        6..=8 => 12,
        10..=22 => 8,
        _ => 4,
    }
}

fn half(h: u16) -> f32 {
    let (s, e, m) = (h >> 15, (h >> 10) & 0x1f, h & 0x3ff);
    let v = match e {
        0 => f32::from(m) / 1024.0 / 16384.0,
        31 => f32::INFINITY,
        _ => (1.0 + f32::from(m) / 1024.0) * 2f32.powi(i32::from(e) - 15),
    };
    if s != 0 { -v } else { v }
}

/// Saves present `n` of the window (core present `frame`), read back into
/// `rows` (`pitch` bytes apart): its hash over the packed rows into
/// `presents.tsv`, and a PNG where the format allows.
pub(crate) fn save_reference(n: u32, frame: u64, width: u32, height: u32, pitch: usize, format: u32, rows: &[u8]) {
    let Some(cap) = capture() else { return };
    let bpp = pixel_bytes(format);
    let row = width as usize * bpp;
    let mut hasher = blake3::Hasher::new();
    for y in 0..height as usize {
        hasher.update(&rows[y * pitch..y * pitch + row]);
    }
    let hash = hasher.finalize().to_hex().to_string();
    let rgb: Option<Vec<u8>> = match format {
        27..=29 | 87 | 90 | 91 => {
            let bgra = matches!(format, 87 | 90 | 91);
            let mut out = Vec::with_capacity(width as usize * height as usize * 3);
            for y in 0..height as usize {
                for p in rows[y * pitch..y * pitch + row].chunks_exact(4) {
                    out.extend(if bgra { [p[2], p[1], p[0]] } else { [p[0], p[1], p[2]] });
                }
            }
            Some(out)
        }
        23..=25 => {
            let mut out = Vec::with_capacity(width as usize * height as usize * 3);
            for y in 0..height as usize {
                for p in rows[y * pitch..y * pitch + row].chunks_exact(4) {
                    let v = u32::from_le_bytes(p.try_into().unwrap());
                    out.extend([(v >> 2 & 0xff) as u8, (v >> 12 & 0xff) as u8, (v >> 22 & 0xff) as u8]);
                }
            }
            Some(out)
        }
        10 => {
            let mut out = Vec::with_capacity(width as usize * height as usize * 3);
            for y in 0..height as usize {
                for p in rows[y * pitch..y * pitch + row].chunks_exact(8) {
                    for c in 0..3 {
                        let h = u16::from_le_bytes([p[c * 2], p[c * 2 + 1]]);
                        out.push((half(h).clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
                    }
                }
            }
            Some(out)
        }
        _ => None,
    };
    let dir = cap.folder.join("reference");
    if let Some(rgb) = rgb {
        let png = crate::capture::png(width, height, &rgb);
        if let Err(e) = std::fs::write(dir.join(format!("present-{n:04}.png")), png) {
            tracing::error!(%e, "title capture: reference picture not written");
        }
    }
    use std::io::Write as _;
    let line = format!("{n}\t{frame}\t{width}\t{height}\t{format}\t{hash}\n");
    match std::fs::OpenOptions::new().append(true).open(dir.join("presents.tsv")) {
        Ok(mut f) => {
            let _ = f.write_all(line.as_bytes());
        }
        Err(e) => tracing::error!(%e, "title capture: presents.tsv not appended"),
    }
    tracing::info!(n, frame, width, height, format, "title capture: reference present saved");
}
