//! The player: a title capture fed to the core through its outward surface
//! (`docs/title-capture.md`, "Player"). The title's memory at its own
//! addresses first (through the OS layer, `xmem`), then the journal and the
//! frame calls, each executed when its return record comes (so in an order
//! the title's threads could have had), objects at new addresses mapped from
//! the recorded ones.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{Result, bail};
use victory_hle::modules::xmem;
use victory_hle::tcapture::schema::{self, A, Method, Nested, St};
use victory_hle::tcapture::{MARK_END, MARK_PRESENT, MARK_START};

use victory_hle::tcapture::read::{self, Call, Record, Return, SlotView};

/// Bytes per page of the title's physical memory.
const PAGE: u64 = 64 << 10;
/// Largest array or byte run the recorder copies.
const MAX_COPY: usize = 256 << 20;
/// Seconds a title fence wait goes on with nothing moving (no job begun by
/// the core's line, the translator idle, the fence where it was) before it
/// is given up.
const FENCE_QUIET_S: u64 = 60;
/// Seconds any one wait of the play lasts at most.
const WAIT_CAP_S: u64 = 300;
/// Title fence waits given up after which the play is ended (it is out of
/// order from the first on, and each further one waits as long again).
const FENCE_GIVE_UPS: u64 = 3;

/// Test switches (environment), read once at the play's start: each turns
/// one thing the player does off, to compare two plays.
struct Switches {
    /// `TPLAY_OPEN_BEFORE_IMAGE`: the open lists replayed where the capture
    /// names them, before the start image (the old order).
    open_before_image: bool,
    /// Not `TPLAY_NO_CALL_VIEWS`: render target and depth views written
    /// from the view a list call was recorded with.
    call_views: bool,
    /// Not `TPLAY_NO_XLAT_WAIT`: descriptor state left alone until the
    /// core has translated what it was handed.
    xlat_wait: bool,
    /// Not `TPLAY_NO_POLL_HOLD`: fence polls held behind an earlier
    /// submission or queue signal that has not returned.
    poll_hold: bool,
    /// Not `TPLAY_NO_TOKEN_GUARD`: card-written tokens left out of CPU
    /// writes.
    token_guard: bool,
    /// `TPLAY_PREROLL_VIEWS` (or the old order): the pre-roll's own view
    /// writes played in the journal pass.
    preroll_views: bool,
    /// Not `TPLAY_NO_SLOTS_AHEAD`: a point's descriptor slots also
    /// written where the stretch of calls they were found after begins.
    slots_ahead: bool,
    /// `TPLAY_HEAP_DATA_AHEAD`: a point's other heap page data also
    /// written ahead, with its slots (it is read when lists run, so its
    /// own point is in time; this is for a comparison).
    heap_data_ahead: bool,
    /// `TPLAY_NO_HEAP_DATA`: the capture's other heap page data left out
    /// (as a capture from before it plays).
    no_heap_data: bool,
    /// `TPLAY_COMPARE_TEXTURES=<n>`: before the n-th present of the
    /// window, every texture of the start image (its first subresource)
    /// is read back and compared with the image's texels: which targets
    /// the play's own frame left unlike the run's frame before.
    compare_textures: u32,
    /// `TPLAY_NULL_BYTES`: slots the capture holds as no descriptor get
    /// the 16 bytes it kept of them written raw.
    null_bytes: bool,
    /// `TPLAY_SKIP_DRAWS=<a>-<b>[,...]`: draws and dispatches whose
    /// recorded sequence number lies in a range (ends included) are left
    /// out, to find the pass a wrong picture comes from.
    skip_draws: Vec<(u64, u64)>,
    /// `TPLAY_NO_PRELOAD`: title texture objects (hex) not preloaded, and
    /// `targets`: every texture a present of the window shows.
    no_preload: Vec<u64>,
    no_preload_targets: bool,
}

impl Switches {
    fn read() -> Self {
        let set = |k: &str| std::env::var_os(k).is_some();
        let preload = std::env::var("TPLAY_NO_PRELOAD").unwrap_or_default();
        let open_before_image = set("TPLAY_OPEN_BEFORE_IMAGE");
        Switches {
            open_before_image,
            call_views: !set("TPLAY_NO_CALL_VIEWS"),
            xlat_wait: !set("TPLAY_NO_XLAT_WAIT"),
            poll_hold: !set("TPLAY_NO_POLL_HOLD"),
            // (TPLAY_TOKEN_GUARD turned it on when it was off by default.)
            token_guard: !set("TPLAY_NO_TOKEN_GUARD"),
            preroll_views: open_before_image || set("TPLAY_PREROLL_VIEWS"),
            slots_ahead: !set("TPLAY_NO_SLOTS_AHEAD"),
            null_bytes: set("TPLAY_NULL_BYTES"),
            compare_textures: std::env::var("TPLAY_COMPARE_TEXTURES").ok().and_then(|v| v.parse().ok()).unwrap_or(0),
            heap_data_ahead: set("TPLAY_HEAP_DATA_AHEAD"),
            no_heap_data: set("TPLAY_NO_HEAP_DATA"),
            skip_draws: std::env::var("TPLAY_SKIP_DRAWS")
                .unwrap_or_default()
                .split(',')
                .filter_map(|r| {
                    let (a, b) = r.trim().split_once('-')?;
                    Some((a.parse().ok()?, b.parse().ok()?))
                })
                .collect(),
            no_preload: preload
                .split(',')
                .filter_map(|v| u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok())
                .collect(),
            no_preload_targets: preload.split(',').any(|v| v.trim() == "targets"),
        }
    }

    /// The switches that are not at their default, for the summary.
    fn text(&self) -> String {
        let mut on = Vec::new();
        for (name, set) in [
            ("TPLAY_OPEN_BEFORE_IMAGE", self.open_before_image),
            ("TPLAY_NO_CALL_VIEWS", !self.call_views),
            ("TPLAY_NO_XLAT_WAIT", !self.xlat_wait),
            ("TPLAY_NO_POLL_HOLD", !self.poll_hold),
            ("TPLAY_NO_TOKEN_GUARD", !self.token_guard),
            ("TPLAY_PREROLL_VIEWS", self.preroll_views),
            ("TPLAY_NO_SLOTS_AHEAD", !self.slots_ahead),
            ("TPLAY_SKIP_DRAWS", !self.skip_draws.is_empty()),
            ("TPLAY_NULL_BYTES", self.null_bytes),
            ("TPLAY_COMPARE_TEXTURES", self.compare_textures != 0),
            ("TPLAY_HEAP_DATA_AHEAD", self.heap_data_ahead),
            ("TPLAY_NO_HEAP_DATA", self.no_heap_data),
            ("TPLAY_NO_PRELOAD", self.no_preload_targets || !self.no_preload.is_empty()),
        ] {
            if set {
                on.push(name);
            }
        }
        if on.is_empty() { "none".into() } else { on.join(" ") }
    }
}

/// A fence call kept back ([`Player::returned`]).
struct HeldCall {
    fence: u64,
    /// A poll (it waits for the earlier submissions); else a later call on
    /// a fence with held calls.
    poll: bool,
    call: Call,
    ret: Return,
}

/// What to play.
pub(crate) struct Options {
    pub capture: PathBuf,
    pub out: Option<PathBuf>,
    pub frames: Option<(u32, u32)>,
    /// Stop at the window's start (the journal alone).
    pub journal_only: bool,
    pub targets: bool,
    pub keep_card_writes: bool,
    pub serial: bool,
}

// One call of the core with sixteen arguments: the first four in both the
// integer and the vector registers (a method reads one or the other), the
// rest on the stack.
std::arch::global_asm!(
    ".p2align 4",
    ".globl victory_tplay_call",
    "victory_tplay_call:",
    ".seh_proc victory_tplay_call",
    "sub rsp, 0x88",
    ".seh_stackalloc 0x88",
    ".seh_endprologue",
    "mov r10, rcx",
    "mov r11, rdx",
    "mov rax, qword ptr [r11+0x20]",
    "mov qword ptr [rsp+0x20], rax",
    "mov rax, qword ptr [r11+0x28]",
    "mov qword ptr [rsp+0x28], rax",
    "mov rax, qword ptr [r11+0x30]",
    "mov qword ptr [rsp+0x30], rax",
    "mov rax, qword ptr [r11+0x38]",
    "mov qword ptr [rsp+0x38], rax",
    "mov rax, qword ptr [r11+0x40]",
    "mov qword ptr [rsp+0x40], rax",
    "mov rax, qword ptr [r11+0x48]",
    "mov qword ptr [rsp+0x48], rax",
    "mov rax, qword ptr [r11+0x50]",
    "mov qword ptr [rsp+0x50], rax",
    "mov rax, qword ptr [r11+0x58]",
    "mov qword ptr [rsp+0x58], rax",
    "mov rax, qword ptr [r11+0x60]",
    "mov qword ptr [rsp+0x60], rax",
    "mov rax, qword ptr [r11+0x68]",
    "mov qword ptr [rsp+0x68], rax",
    "mov rax, qword ptr [r11+0x70]",
    "mov qword ptr [rsp+0x70], rax",
    "mov rax, qword ptr [r11+0x78]",
    "mov qword ptr [rsp+0x78], rax",
    "mov rcx, qword ptr [r11]",
    "mov rdx, qword ptr [r11+0x08]",
    "mov r8, qword ptr [r11+0x10]",
    "mov r9, qword ptr [r11+0x18]",
    "movq xmm0, rcx",
    "movq xmm1, rdx",
    "movq xmm2, r8",
    "movq xmm3, r9",
    "call r10",
    "add rsp, 0x88",
    "ret",
    ".seh_endproc",
);

unsafe extern "C" {
    fn victory_tplay_call(f: usize, args: *const u64) -> u64;
}

/// Method `slot` of `object` with `args` after it.
///
/// # Safety
/// A live object of the core whose table has a method at `slot` taking
/// these arguments.
unsafe fn call(object: u64, slot: usize, args: &[u64]) -> u64 {
    let mut all = [0u64; 16];
    all[0] = object;
    all[1..=args.len()].copy_from_slice(args);
    // SAFETY: as the caller says.
    unsafe { victory_tplay_call(*(*(object as *const *const usize)).add(slot), all.as_ptr()) }
}

fn word(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 8).map_or(0, |w| u64::from_le_bytes(w.try_into().unwrap()))
}

fn word32(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |w| u32::from_le_bytes(w.try_into().unwrap()))
}

fn set(b: &mut [u8], at: usize, v: u64) {
    if let Some(w) = b.get_mut(at..at + 8) {
        w.copy_from_slice(&v.to_le_bytes());
    }
}

/// A pipeline stream subobject's size and whether it is a shader (the
/// core's table, `pipeline::subobject`).
fn subobject(kind: u32) -> Option<(usize, bool)> {
    Some(match kind {
        1..=6 | 23 | 24 => (24, true),
        0 | 17 => (16, false),
        12 | 19 => (24, false),
        7 | 15 => (40, false),
        8 => (336, false),
        10 => (48, false),
        11 => (56, false),
        21 => (64, false),
        22 => (32, false),
        9 | 13 | 14 | 16 | 18 | 20 => (8, false),
        _ => return None,
    })
}

/// Memory for one call's arguments, 8-byte aligned, zero past what is
/// copied (a reader of a longer form sees zeros), alive until the call
/// returns.
#[derive(Default)]
struct Arena {
    bufs: Vec<Box<[u64]>>,
}

impl Arena {
    fn put(&mut self, bytes: &[u8], extra: usize) -> &mut [u8] {
        let words = (bytes.len() + extra).div_ceil(8).max(1);
        self.bufs.push(vec![0u64; words].into_boxed_slice());
        let last = self.bufs.last_mut().unwrap();
        // SAFETY: the box's own bytes.
        let b = unsafe { std::slice::from_raw_parts_mut(last.as_mut_ptr().cast::<u8>(), words * 8) };
        b[..bytes.len()].copy_from_slice(bytes);
        b
    }
}

/// Why a call was not played.
#[derive(Debug)]
struct Skip(String);

/// The blobs of one call, in the recorder's order.
struct Blobs<'a> {
    all: &'a [(u16, Vec<u8>)],
    next: usize,
}

impl<'a> Blobs<'a> {
    fn expect(&mut self, tag: u16) -> Result<&'a [u8], Skip> {
        let Some((t, b)) = self.all.get(self.next) else {
            return Err(Skip(format!("blob {tag:#x} missing")));
        };
        if *t != tag {
            return Err(Skip(format!("blob {tag:#x} expected, {t:#x} found")));
        }
        self.next += 1;
        Ok(b)
    }
}

#[derive(Default)]
struct Counts {
    played: BTreeMap<String, u64>,
    skipped: BTreeMap<String, u64>,
    errors: BTreeMap<String, u64>,
    first_errors: Vec<String>,
    notes_played: [u64; 16],
    notes_ignored: [u64; 16],
    slots_written: u64,
    slots_skipped: BTreeMap<String, u64>,
    writes_applied: u64,
    write_refused: u64,
    card_bytes_left: u64,
    upload_bytes: u64,
    objects_elsewhere: u64,
    placed_resources: u64,
    unsettled_presents: u64,
    unsettled_points: u64,
    fence_wait_us: u64,
    fence_timeouts: u64,
    token_bytes_left: u64,
    preroll_signals: u64,
    /// Pre-roll calls kept, replayed; lists named open.
    preroll: (u64, u64, u64),
    /// Textures, subresources preloaded, failed, bytes; flushed buffer bytes.
    preloaded: (u64, u64, u64, u64, u64),
    /// Bytes left out because they lie in a descriptor heap, by image
    /// origin (reservation, object, mapping, flush) and CPU writes.
    heap_clipped: [u64; 5],
    write_bytes: u64,
    memory_failures: u64,
    /// Target views written from the views list calls carry; views of
    /// such calls not written (not known to the recorder, or of a
    /// resource the play has not).
    call_views: (u64, u64),
    /// Waits for the core's translator: how many, their microseconds, and
    /// how many reached the cap.
    xlat_waits: (u64, u64, u64),
    /// Fence polls held for an earlier submission; later calls on those
    /// fences held behind them; held calls the play ended without.
    polls_held: (u64, u64, u64),
    /// Events asked for at a fence value no signal played so far gives:
    /// not waited on (the title set them and went on).
    events_ahead: u64,
    /// View-writing device calls of the pre-roll not played (the start
    /// image's slot table has their outcome).
    preroll_views_left: u64,
    /// Slots made empty: of the start image, of the window's records.
    slots_cleared: (u64, u64),
    /// Slots of a later point's record written ahead: written, made
    /// empty, left (their skips are counted with an "ahead: " key).
    slots_ahead: (u64, u64, u64),
    /// Other data in heap pages: bytes written of the image, at points,
    /// ahead; bytes refused (outside what the play holds).
    heap_data: [u64; 4],
    /// Lists submitted with no call recorded on them since they were last
    /// submitted.
    lists_submitted_empty: u64,
    /// Textures not preloaded (`TPLAY_NO_PRELOAD`).
    preload_skipped: u64,
}

struct Player {
    methods: Vec<(String, Option<&'static Method>)>,
    /// The device the player made.
    device: u64,
    /// The capture names every reservation (format 2): allocations are
    /// played from those.
    reserved_notes: bool,
    /// The window's slot records to write ahead (`First::slots_ahead`).
    slots_ahead: HashMap<u64, Vec<read::Slot>>,
    /// The window's heap page data records, as `slots_ahead`.
    heap_ahead: HashMap<u64, Vec<(u64, Vec<u8>)>>,
    /// The capture carries the other data of heap pages: a slot made
    /// empty keeps what lies behind its record's place.
    heap_data: bool,
    /// Slots are being written ahead (for the counters).
    ahead_now: bool,
    /// The summary file is to be written again (a point was applied).
    snapshot: bool,
    /// CPU writes and descriptor slots to apply before a call (by its
    /// sequence number).
    before: HashMap<u64, Vec<Record>>,
    /// The ranges the run's card wrote before the next CPU-write point.
    card: Vec<(u64, u64)>,
    keep_card_writes: bool,
    serial: bool,
    /// Releases recorded during the pre-roll, played after its replay,
    /// with the object as it was when the release was read.
    preroll_releases: Vec<(Call, Return, u64)>,
    /// Descriptor heaps: where the run had them and where the play has them.
    heap_ranges: Vec<(u64, u64)>,
    /// Card-written tokens (see [`First::value_targets`]): CPU writes leave
    /// them to this play's card.
    value_targets: Vec<(u64, u64)>,
    /// Signal calls of the pre-roll kept for after the start image, and the
    /// image's fence values (by recorded fence).
    preroll_signals: Vec<(Call, Return)>,
    fence_values: Option<HashMap<u64, u64>>,
    /// Memory waits played: address, comparison, reference, 64-bit, frame.
    value_waits: Vec<(u64, u32, u64, bool, u32)>,
    /// References the play took for an object beyond its making.
    extra_refs: HashMap<u64, u32>,
    /// Calls of the pre-roll frame (with their returns), in return order.
    preroll: Vec<(Call, Return)>,
    /// Upload memory this play's core handed out, by the AllocateUploadX
    /// call's sequence number.
    uploads: HashMap<u64, u64>,
    folder: PathBuf,
    objs: HashMap<u64, u64>,
    /// Recorded address ranges the core chose (descriptor heaps it
    /// allocated, fence addresses, committed and upload memory): start →
    /// (length, new start).
    ranges: BTreeMap<u64, (u64, u64)>,
    pending: HashMap<u64, Call>,
    in_call: HashMap<u32, u32>,
    sections: HashMap<u64, Vec<usize>>,
    /// Title memory: allocations and pools (start, end).
    title: Vec<(u64, u64)>,
    /// What the player did reserve of it (start, end).
    held: Vec<(u64, u64)>,
    /// From the first pass: a descriptor heap's start, by its creating
    /// call's sequence number.
    heap_start: HashMap<u64, u64>,
    res_size: HashMap<u64, u64>,
    heap_size: HashMap<u64, u64>,
    shader_cache: HashMap<[u8; 32], std::sync::Arc<Vec<u8>>>,
    counts: Counts,
    window: bool,
    frame: u32,
    calls_played: u64,
    last_call: String,
    sw: Switches,
    /// The play's descriptor heaps the start image names: start, end, D3D12
    /// heap type.
    slot_heaps: Vec<(u64, u64, u32)>,
    /// Submissions and queue signals read whose return is still to come
    /// (by sequence number).
    pending_subs: BTreeSet<u64>,
    /// Fence calls kept back, in the order their returns came.
    held_calls: Vec<HeldCall>,
    /// The highest value given to each fence (the run's object) so far: the
    /// start image's, and every signal played.
    announced: HashMap<u64, u64>,
    /// Lists (the run's objects) with a call recorded since they were last
    /// submitted.
    list_calls: HashSet<u64>,
    /// What the window's presents name as their planes' resources.
    present_planes: Vec<u64>,
    /// The first pre-roll call's sequence number.
    preroll_from: Option<u64>,
    /// Why the play is ended before the capture's end.
    stop: Option<String>,
}

/// Whether an `XMemVirtualAlloc` kind is a pool placeholder (64 KiB pages,
/// not committed), as `xmem` decides.
fn placeholder(kind: u32) -> bool {
    const PAGES_64K: u32 = 0x2000_0000 | 0x40_0000;
    const MEM_RESERVE_PLACEHOLDER: u32 = 0x4_0000;
    (kind & PAGES_64K == PAGES_64K || kind & MEM_RESERVE_PLACEHOLDER != 0) && kind & 0x1000 == 0
}

/// The first pass: the pools (from the views mapped in them), the title's
/// allocations, the descriptor heaps' starts.
struct First {
    pools: Vec<(u64, u64)>,
    allocated: Vec<(u64, u64)>,
    heap_start: HashMap<u64, u64>,
    reserved_notes: bool,
    /// Where list commands write values from the card (fence-like
    /// tokens other work waits on).
    value_targets: Vec<(u64, u64)>,
    /// The resources (objects or addresses, as recorded) the window's
    /// presents name as their planes'.
    present_planes: Vec<u64>,
    /// The window's slot records by the point before theirs (the call it
    /// comes before; 0 for the window's first stretch).
    slots_ahead: HashMap<u64, Vec<read::Slot>>,
    /// As `slots_ahead`, the heap page data records.
    heap_ahead: HashMap<u64, Vec<(u64, Vec<u8>)>>,
}

/// The resources a present's planes name (the recorder's copies: the planes
/// as argument 2, then each plane's resource array).
fn plane_resources(c: &Call) -> Vec<u64> {
    let mut out = Vec::new();
    let mut blobs = c.blobs.iter();
    let Some((_, planes)) = blobs.find(|(t, _)| *t == 2) else { return out };
    for plane in planes.chunks_exact(schema::PLANE.size) {
        if word(plane, 16) == 0 || word32(plane, 8) == 0 {
            continue;
        }
        match blobs.next() {
            Some((schema::TAG_BYTES, b)) => {
                out.extend(b.chunks_exact(8).map(|w| u64::from_le_bytes(w.try_into().unwrap())));
            }
            _ => break,
        }
    }
    out
}

fn first_pass(path: &Path) -> Result<First> {
    let mut rd = read::open(path).map_err(anyhow::Error::msg)?;
    let ix = |key: &str| rd.methods.iter().position(|m| m.0 == key).map(|i| i as u16);
    let create = ix("device.14 CreateDescriptorHeap");
    let value32 = ix("list.69 WriteValueBottomOfPipe32X");
    let value64 = ix("list.70 WriteValueBottomOfPipe64X");
    let mut value_targets: Vec<(u64, u64)> = Vec::new();
    let presents: Vec<u16> = (0..rd.methods.len())
        .filter(|&i| rd.methods[i].1.is_some_and(|m| m.class == schema::Class::Present))
        .map(|i| i as u16)
        .collect();
    let mut present_planes: Vec<u64> = Vec::new();
    let mut in_window = false;
    let start = ix("descriptor_heap.9 GetCPUDescriptorHandleForHeapStart");
    let mut views: Vec<(u64, u64)> = Vec::new();
    let mut allocated = Vec::new();
    let mut heap_start = HashMap::new();
    // Calls waiting for their return: (method index, this).
    let mut waiting: HashMap<u64, (u16, u64)> = HashMap::new();
    let mut made: HashMap<u64, u64> = HashMap::new();
    let mut reserved: Vec<(u64, u64, bool, bool)> = Vec::new();
    let mut slots_ahead: HashMap<u64, Vec<read::Slot>> = HashMap::new();
    let mut heap_ahead: HashMap<u64, Vec<(u64, Vec<u8>)>> = HashMap::new();
    // The point whose records are being read, and the one before it.
    let (mut point, mut point_before) = (0u64, 0u64);
    while let Some((_, r)) = rd.next() {
        let Ok(r) = r else { continue };
        let at = match &r {
            Record::Writes(w) => Some(w.call_seq),
            Record::Uploads(u) => Some(u.call_seq),
            Record::CardWrote(c) => Some(c.call_seq),
            Record::Slots(s) => Some(s.call_seq),
            Record::HeapData(d) => Some(d.call_seq),
            _ => None,
        };
        if let Some(at) = at
            && at != point
        {
            point_before = point;
            point = at;
        }
        match r {
            Record::Slots(s) => slots_ahead.entry(point_before).or_default().extend(s.slots),
            Record::HeapData(d) => heap_ahead.entry(point_before).or_default().extend(d.runs),
            Record::Note(n) if n.kind == 9 => views.push((n.a, n.b)),
            Record::Note(n) if n.kind == 1 => allocated.push((n.a, n.a + n.b)),
            Record::Note(n) if n.kind == 12 && n.c as u32 & 0x4000 == 0 => reserved.push((n.a, n.b, placeholder(n.c as u32), n.c >> 63 != 0)),
            Record::Call(c) if (Some(c.ix) == value32 || Some(c.ix) == value64) && c.args.len() > 1 => {
                let len = if Some(c.ix) == value64 { 8 } else { 4 };
                if !value_targets.contains(&(c.args[1], len)) {
                    value_targets.push((c.args[1], len));
                }
            }
            Record::Call(c) if in_window && presents.contains(&c.ix) => {
                for r in plane_resources(&c) {
                    if r != 0 && !present_planes.contains(&r) {
                        present_planes.push(r);
                    }
                }
            }
            Record::Call(c) if Some(c.ix) == create || Some(c.ix) == start => {
                waiting.insert(c.seq, (c.ix, c.args.first().copied().unwrap_or(0)));
            }
            Record::Return(r) => {
                if let Some((ix, this)) = waiting.remove(&r.seq) {
                    if Some(ix) == create {
                        if let Some(heap) = r.out(3) {
                            made.insert(heap, r.seq);
                        }
                    } else if let Some(&seq) = made.get(&this) {
                        heap_start.entry(seq).or_insert(r.rax);
                    }
                }
            }
            Record::Mark(m) if m.kind == MARK_START => in_window = true,
            _ => {}
        }
    }
    if !reserved.is_empty() {
        // Format 2: every reservation named.
        let pools = reserved.iter().filter(|r| r.2 && r.3).map(|r| (r.0, r.0 + r.1)).collect();
        let allocated = reserved.iter().filter(|r| !r.2).map(|r| (r.0, r.0 + r.1)).collect();
        return Ok(First { pools, allocated, heap_start, reserved_notes: true, value_targets, present_planes, slots_ahead, heap_ahead });
    }
    // Pools: runs of views no more than 1 GiB apart, on 2 MiB bounds.
    views.sort_unstable();
    let mut pools: Vec<(u64, u64)> = Vec::new();
    for (at, len) in views {
        let (s, e) = (at & !(2 * 1024 * 1024 - 1), (at + len).next_multiple_of(2 * 1024 * 1024));
        match pools.last_mut() {
            Some(p) if s <= p.1 + (1 << 30) => p.1 = p.1.max(e),
            _ => pools.push((s, e)),
        }
    }
    // Not over an allocation.
    for p in &mut pools {
        for &(a, b) in &allocated {
            if a < p.1 && b > p.0 {
                println!("player: an inferred pool meets an allocation; cut");
                if a > p.0 { p.1 = a } else { p.0 = b }
            }
        }
    }
    pools.retain(|p| p.1 > p.0);
    Ok(First { pools, allocated, heap_start, reserved_notes: false, value_targets, present_planes, slots_ahead, heap_ahead })
}

impl Player {
    fn tr(&self, v: u64) -> u64 {
        match self.ranges.range(..=v).next_back() {
            Some((&s, &(len, new))) if v < s + len => new + (v - s),
            _ => v,
        }
    }

    fn obj(&self, v: u64) -> Option<u64> {
        if v == 0 { Some(0) } else { self.objs.get(&v).copied() }
    }

    /// Recorded object pointers and core-chosen addresses in `b` (every
    /// aligned word) made the player's.
    fn words(&self, b: &mut [u8]) {
        for w in b.chunks_exact_mut(8) {
            let v = u64::from_le_bytes((&*w).try_into().unwrap());
            if v == 0 {
                continue;
            }
            let n = self.objs.get(&v).copied().unwrap_or_else(|| self.tr(v));
            if n != v {
                w.copy_from_slice(&n.to_le_bytes());
            }
        }
    }

    fn range(&mut self, rec: u64, new: u64, len: u64) {
        if rec != 0 && new != 0 && rec != new {
            self.ranges.insert(rec, (len.max(1), new));
        }
    }

    fn in_title(&self, at: u64, len: u64) -> bool {
        self.title.iter().any(|&(s, e)| at >= s && at + len <= e)
    }

    fn shader(&mut self, hash: &[u8]) -> Result<std::sync::Arc<Vec<u8>>, Skip> {
        let key: [u8; 32] = hash[..32].try_into().unwrap();
        if let Some(s) = self.shader_cache.get(&key) {
            return Ok(s.clone());
        }
        let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
        let p = self.folder.join("blobs").join(format!("{hex}.bin"));
        let b = std::fs::read(&p).map_err(|e| Skip(format!("shader blob {hex}: {e}")))?;
        let b = std::sync::Arc::new(b);
        if self.shader_cache.len() < 4096 {
            self.shader_cache.insert(key, b.clone());
        }
        Ok(b)
    }
}

/// Rebuilds what a structure points at (the recorder's `Enc::nested`
/// backwards): each pointer now at a copy in `arena`.
struct Nest<'p, 'b> {
    p: &'p mut Player,
    blobs: Blobs<'b>,
    arena: &'p mut Arena,
}

impl Nest<'_, '_> {
    fn shader(&mut self, b: &mut [u8], at_ptr: usize, at_len: usize) -> Result<(), Skip> {
        let (p, len) = (word(b, at_ptr), word(b, at_len));
        if p == 0 || len == 0 || len as usize > MAX_COPY {
            return Ok(());
        }
        let blob = self.blobs.expect(schema::TAG_SHADER)?;
        let code = self.p.shader(blob)?;
        if code.len() as u64 != len {
            return Err(Skip("shader blob of another length".into()));
        }
        let at = self.arena.put(&code, 0).as_ptr() as u64;
        set(b, at_ptr, at);
        Ok(())
    }

    fn string(&mut self, p: u64) -> Result<u64, Skip> {
        if p == 0 {
            return Ok(0);
        }
        let s = self.blobs.expect(schema::TAG_STRING)?;
        Ok(self.arena.put(s, 1).as_ptr() as u64)
    }

    /// An array the recorder copied: its copy, words made the player's when
    /// its items are 8 bytes or more.
    fn array(&mut self, b: &mut [u8], at_ptr: usize, count: usize, size: usize) -> Result<Option<*mut u8>, Skip> {
        let p = word(b, at_ptr);
        if p == 0 || count == 0 || count * size > MAX_COPY {
            return Ok(None);
        }
        let bytes = self.blobs.expect(schema::TAG_BYTES)?;
        let copy = self.arena.put(bytes, 0);
        if size >= 8 {
            self.p.words(copy);
        }
        let at = copy.as_mut_ptr();
        set(b, at_ptr, at as u64);
        Ok(Some(at))
    }

    fn stream_output(&mut self, so: &mut [u8]) -> Result<(), Skip> {
        let n = word32(so, 8) as usize;
        if let Some(e) = self.array(so, 0, n, schema::SO_ENTRY)? {
            // SAFETY: the copy just made, `n` entries.
            let entries = unsafe { std::slice::from_raw_parts_mut(e, n * schema::SO_ENTRY) };
            for e in entries.chunks_mut(schema::SO_ENTRY) {
                let s = self.string(word(e, 8))?;
                set(e, 8, s);
            }
        }
        let n = word32(so, 24) as usize;
        self.array(so, 16, n, 4)?;
        Ok(())
    }

    fn input_layout(&mut self, il: &mut [u8]) -> Result<(), Skip> {
        let n = word32(il, 8) as usize;
        if let Some(e) = self.array(il, 0, n, schema::INPUT_ELEMENT)? {
            // SAFETY: the copy just made.
            let elements = unsafe { std::slice::from_raw_parts_mut(e, n * schema::INPUT_ELEMENT) };
            for e in elements.chunks_mut(schema::INPUT_ELEMENT) {
                let s = self.string(word(e, 0))?;
                set(e, 0, s);
            }
        }
        Ok(())
    }

    fn nested(&mut self, st: &St, b: &mut [u8]) -> Result<(), Skip> {
        match st.nested {
            Nested::No => {}
            Nested::Graphics => {
                for k in 0..5 {
                    self.shader(b, 8 + 16 * k, 16 + 16 * k)?;
                }
                self.stream_output(&mut b[88..120])?;
                self.input_layout(&mut b[552..568])?;
                let n = word(b, 640) as usize;
                self.array(b, 632, n, 1)?;
            }
            Nested::Compute => {
                self.shader(b, 8, 16)?;
                let n = word(b, 48) as usize;
                self.array(b, 40, n, 1)?;
            }
            Nested::Stream => {
                let size = word(b, 0) as usize;
                let Some(s) = self.array(b, 8, size, 1)? else { return Ok(()) };
                // SAFETY: the copy just made, `size` bytes.
                let stream = unsafe { std::slice::from_raw_parts_mut(s, size) };
                let mut at = 0;
                while at + 8 <= size {
                    let kind = word32(stream, at);
                    let Some((len, shader)) = subobject(kind) else { break };
                    let end = (at + len).min(size);
                    let sub = &mut stream[at..end];
                    if shader {
                        self.shader(sub, 8, 16)?;
                    }
                    match kind {
                        0 => {
                            let r = word(sub, 8);
                            let n = self.p.obj(r).ok_or_else(|| Skip("root signature not made".into()))?;
                            set(sub, 8, n);
                        }
                        7 if sub.len() >= 40 => self.stream_output(&mut sub[8..40])?,
                        12 if sub.len() >= 24 => self.input_layout(&mut sub[8..24])?,
                        19 => {
                            let n = word(sub, 16) as usize;
                            self.array(sub, 8, n, 1)?;
                        }
                        22 => {
                            let n = word32(sub, 8) as usize;
                            self.array(sub, 16, n, 8)?;
                        }
                        _ => {}
                    }
                    at += len;
                }
            }
            Nested::Signature => {
                let n = word32(b, 4) as usize;
                self.array(b, 8, n, schema::SIGNATURE_ARG)?;
            }
            Nested::Plane => {
                let n = word32(b, 8) as usize;
                self.array(b, 16, n, 8)?;
            }
            Nested::PageBatch => {
                let n = word32(b, 8) as usize;
                self.array(b, 16, n, schema::PAGE_RANGE)?;
            }
            Nested::BarrierGroup => {
                if let Some(&size) = schema::GROUP_BARRIER.get(word32(b, 0) as usize) {
                    let n = word32(b, 4) as usize;
                    self.array(b, 8, n, size)?;
                }
            }
        }
        Ok(())
    }
}

/// The method an export slot names in `d3d12_xs.dll`.
fn export(slot: u16) -> Option<usize> {
    let name = match slot {
        0 => "D3D12ConfigureVirtualMemoryX",
        1 => "D3D12XboxCreateDevice",
        _ => return None,
    };
    victory_hle::registry()
        .iter()
        .filter(|m| m.serves("d3d12_xs.dll"))
        .flat_map(|m| m.exports.iter())
        .find(|e| e.name == name)
        .map(|e| e.address)
}

/// Families whose objects a freeing `Release` is played until they are
/// gone (references the journal does not show are taken back too).
const OWNED: [&str; 11] = [
    "resource", "heap", "pipeline", "allocator", "list", "descriptor_heap", "root_signature", "query_heap",
    "command_signature", "fence", "queue",
];

impl Player {
    fn skip(&mut self, key: &str, why: &str) {
        *self.counts.skipped.entry(format!("{key}: {why}")).or_default() += 1;
    }

    /// Applies the records of the point taken before call `seq`, if it has
    /// any left (title memory, slots, uploads, what the card wrote).
    fn apply_point(&mut self, seq: u64) {
        let Some(list) = self.before.remove(&seq) else { return };
        // What the core was handed read first: it reads descriptor
        // tables when it translates a draw, some time after the call,
        // and the title leaves them alone until the list has run.
        self.wait_translated("before a point's records");
        // The card done with what it was given before the title's
        // memory changes under it (`--serial`).
        if self.serial && !victory_hle::settle() {
            self.counts.unsettled_points += 1;
        }
        for rec in list {
            self.apply(rec);
        }
        self.snapshot = true;
    }

    /// Writes the slots the title's own code changed between the point
    /// before call `point` (0: the window's start) and the next one, now,
    /// before the calls of that stretch are played: where the call of
    /// `point` is read, not where it is played (it is played when it
    /// returns, and other threads' list calls of the stretch return before
    /// a submission does). The capture finds such
    /// changes only at the next point, but the title made them before the
    /// list calls that name the slots (as tables), and the core reads a
    /// table when it translates the draw: written at their point only, the
    /// draws of the stretch read what the slots held before. The record is
    /// still applied at its own point (a slot a device call of the stretch
    /// wrote in between ends as the title left it).
    fn apply_slots_ahead(&mut self, point: u64) {
        let data = self.heap_ahead.remove(&point);
        let slots = self.slots_ahead.remove(&point).unwrap_or_default();
        if !self.sw.slots_ahead {
            return;
        }
        let before = (self.counts.slots_written, self.counts.slots_cleared.1);
        self.ahead_now = true;
        for slot in &slots {
            self.write_slot(slot, false);
        }
        self.ahead_now = false;
        let (w, c) = (self.counts.slots_written - before.0, self.counts.slots_cleared.1 - before.1);
        self.counts.slots_written = before.0;
        self.counts.slots_cleared.1 = before.1;
        self.counts.slots_ahead.0 += w;
        self.counts.slots_ahead.1 += c;
        self.counts.slots_ahead.2 += slots.len() as u64 - w - c;
        if let Some(runs) = data.filter(|_| self.sw.heap_data_ahead) {
            self.write_heap_data(&runs, 2);
        }
    }

    /// Other data of heap pages (title constants and buffers between the
    /// descriptors, what lies beside a heap in its edge pages), written
    /// raw at its place in the play: a heap's bytes where the play's heap
    /// is, the rest only into title memory the player holds. `which`: the
    /// counter (0 image, 1 point, 2 ahead).
    fn write_heap_data(&mut self, runs: &[(u64, Vec<u8>)], which: usize) {
        if self.sw.no_heap_data {
            return;
        }
        for (at, b) in runs {
            let to = self.tr(*at);
            let len = b.len() as u64;
            let in_heap = self.slot_heaps.iter().any(|h| to >= h.0 && to + len <= h.1);
            let held = to == *at && self.held.iter().any(|&(s, e)| to >= s && to + len <= e);
            if !in_heap && !held {
                self.counts.heap_data[3] += len;
                continue;
            }
            // SAFETY: a live heap of the play's core, or title memory the
            // player holds; the run lies in it.
            unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), to as *mut u8, b.len()) };
            self.counts.heap_data[which] += len;
        }
    }

    fn exec(&mut self, c: Call, r: Return) {
        PROGRESS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.apply_point(c.seq);
        let entry = self.methods.get(c.ix as usize);
        let Some(m) = entry.and_then(|e| e.1) else {
            let key = entry.map_or_else(|| format!("table {} slot {}", c.table, c.slot), |e| e.0.clone());
            self.skip(&key, "no schema");
            return;
        };
        let key = m.key();
        // Lists with calls since they were last submitted.
        if m.family.starts_with("list") && m.slot >= 8 {
            self.list_calls.insert(c.args.first().copied().unwrap_or(0));
        }
        if m.class == schema::Class::Submit
            && let Some((_, lists)) = c.blobs.iter().find(|(t, _)| *t == 2)
        {
            for l in lists.chunks_exact(8) {
                let l = u64::from_le_bytes(l.try_into().unwrap());
                if l != 0 && !self.list_calls.remove(&l) {
                    self.counts.lists_submitted_empty += 1;
                }
            }
        }
        if matches!(m.class, schema::Class::Submit | schema::Class::Present)
            || matches!((m.family, m.name), ("queue", "Signal" | "Wait" | "SignalX") | ("fence", "Signal"))
        {
            victory_hle::waitlog_note(&format!("call\tseq {}\t{key}\tthis {:#x}\targs {:x?}", c.seq, c.args.first().copied().unwrap_or(0), &c.args[1..c.args.len().min(4)]));
        }
        if m.name.starts_with("WaitOnMemory") && c.args.len() >= 4 {
            let wide = m.name.contains("64");
            self.value_waits.push((self.tr(c.args[1]), c.args[2] as u32, c.args[3], wide, self.frame + 1));
        }
        self.last_call = format!("seq {} {key} (window frame {})", c.seq, self.frame + 1);
        if c.flags & (schema::FLAG_MISSING | schema::FLAG_NO_SCHEMA) != 0 {
            self.skip(&key, "a slot the core has not written");
            return;
        }
        if !self.sw.skip_draws.is_empty()
            && m.family.starts_with("list")
            && (m.name.starts_with("Draw") || m.name.starts_with("Dispatch") || m.name == "ExecuteIndirect")
            && self.sw.skip_draws.iter().any(|&(a, b)| c.seq >= a && c.seq <= b)
        {
            return self.skip(&key, "left out (TPLAY_SKIP_DRAWS)");
        }
        match (m.family, m.name) {
            ("exports", _) if c.slot >= 2 => return self.skip(&key, "a root signature blob (CreateRootSignature carries the bytes)"),
            ("device", "WaitFrameEventX" | "GetFrameStatisticsX" | "ScheduleFrameEventX") => {
                return self.skip(&key, "frame pacing (answered from the capture)");
            }
            ("allocator", "SetAllocationCallbackX") => return self.skip(&key, "a title callback"),
            // The title waited here (an event, or polling) until the card
            // reached a value: the play waits the same, so that what it
            // does next (a CPU signal another queue waits on, memory it
            // writes) does not run ahead of the card.
            // An event only asks: the title may set one for a value whose
            // signal it gives later (from another thread). The play has one
            // thread, so such a wait could never end: it waits only for a
            // value some signal played so far gives.
            ("fence", "SetEventOnCompletion") => {
                let value = c.args.get(1).copied().unwrap_or(0);
                return self.wait_fence(&key, c.args.first().copied().unwrap_or(0), value, true);
            }
            ("fence", "GetCompletedValue") => {
                return self.wait_fence(&key, c.args.first().copied().unwrap_or(0), r.rax, false);
            }
            ("fence", "Signal") => self.announce(c.args.first().copied().unwrap_or(0), c.args.get(1).copied().unwrap_or(0)),
            ("queue", "Signal" | "SignalX") => {
                self.announce(c.args.get(1).copied().unwrap_or(0), c.args.get(2).copied().unwrap_or(0));
            }
            (_, "Release") => return self.release(&key, m, &c, &r),
            _ => {}
        }
        if let Err(Skip(why)) = self.generic(&key, m, &c, &r) {
            self.skip(&key, &why);
        }
    }

    /// A signal played: `fence` (the run's object) is to reach `value`.
    fn announce(&mut self, fence: u64, value: u64) {
        let v = self.announced.entry(fence).or_default();
        *v = (*v).max(value);
    }

    /// The memory waits the play gave the core whose value is not there now.
    fn unmet_value_waits(&self, when: &str) {
        let mut n = 0;
        for &(at, cmp, reference, wide, frame) in &self.value_waits {
            // SAFETY: title memory the play holds (the waits name it).
            let v = unsafe { if wide { (at as *const u64).read_volatile() } else { u64::from((at as *const u32).read_volatile()) } };
            let (v2, r2) = if wide { (v, reference) } else { (v & 0xffff_ffff, reference & 0xffff_ffff) };
            let met = match cmp {
                2 => v2 < r2,
                3 => v2 == r2,
                4 => v2 <= r2,
                5 => v2 > r2,
                6 => v2 != r2,
                7 => v2 >= r2,
                1 => false,
                _ => true,
            };
            if !met {
                n += 1;
                if n <= 10 {
                    println!("  memory wait not met {when}: frame {frame}, comparison {cmp}, wants {reference}, memory holds {v}");
                }
            }
        }
        println!("memory waits not met {when}: {n} of {}", self.value_waits.len());
    }

    /// A call whose return was read: played now, or kept back. A fence poll
    /// (the title asked for a fence's value, or for an event at one) is not
    /// played while a submission or a queue signal the title began before
    /// it has not returned: the capture has calls in the order they
    /// returned, a submission takes long in a recorded run, and a poll
    /// played before the work that produces its value waits for nothing.
    /// Later calls on a fence with a held poll wait behind it.
    fn returned(&mut self, c: Call, r: Return) {
        let blocker = self.pending_subs.remove(&c.seq);
        let m = self.methods.get(c.ix as usize).and_then(|e| e.1);
        if self.sw.poll_hold
            && let Some(m) = m
            && m.family == "fence"
        {
            let fence = c.args.first().copied().unwrap_or(0);
            let poll = matches!(m.name, "GetCompletedValue" | "SetEventOnCompletion");
            let earlier = poll && self.pending_subs.first().is_some_and(|&s| s < c.seq);
            // (A call the title began before every held call on its fence
            // is not behind them: a signal that took long to return gives
            // the value a held poll may wait for.)
            if earlier || self.held_calls.iter().any(|h| h.fence == fence && h.call.seq < c.seq) {
                if earlier {
                    self.counts.polls_held.0 += 1;
                } else {
                    self.counts.polls_held.1 += 1;
                }
                // Its point's records are not held with it: they are the
                // title's memory at this place in the order, and the calls
                // played meanwhile need them (and must not have them put
                // back over later points' records).
                self.apply_point(c.seq);
                self.held_calls.push(HeldCall { fence, poll, call: c, ret: r });
                // (A fence signal held behind a poll no longer holds the
                // polls of other fences.)
                if blocker {
                    self.release_held();
                }
                return;
            }
        }
        self.exec(c, r);
        if blocker {
            self.release_held();
        }
    }

    /// Whether a call holds fence polls begun after it back until it has
    /// returned: a submission, a queue's signal or a fence's CPU signal (the
    /// recorder takes a point before it, so it is long too). Not a present,
    /// not a pre-roll call, which is not played at its return.
    fn holds_polls(&self, c: &Call) -> bool {
        c.flags & schema::FLAG_PREROLL == 0
            && self.methods.get(c.ix as usize).and_then(|e| e.1).is_some_and(|m| {
                m.class == schema::Class::Submit
                    || (m.family.starts_with("queue") && matches!(m.name, "Signal" | "SignalX"))
                    || (m.family == "fence" && m.name == "Signal")
            })
    }

    /// Plays the held fence calls nothing holds any more, in their order.
    fn release_held(&mut self) {
        let first = self.pending_subs.first().copied().unwrap_or(u64::MAX);
        let mut blocked: Vec<u64> = Vec::new();
        let mut keep = Vec::new();
        for h in std::mem::take(&mut self.held_calls) {
            if blocked.contains(&h.fence) || (h.poll && first < h.call.seq) {
                blocked.push(h.fence);
                keep.push(h);
            } else {
                self.exec(h.call, h.ret);
            }
        }
        self.held_calls = keep;
    }

    /// Waits until the core has translated every list call it was handed
    /// (`what`: where the play is, for the message). The watchdog is kept
    /// quiet meanwhile: first binds and cold pipelines take minutes. At the
    /// cap the play is ended as failed.
    fn wait_translated(&mut self, what: &str) {
        if !self.sw.xlat_wait || self.stop.is_some() || victory_hle::translator_idle() {
            return;
        }
        let began = Instant::now();
        self.counts.xlat_waits.0 += 1;
        while !victory_hle::translator_idle() {
            PROGRESS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if began.elapsed().as_secs() >= WAIT_CAP_S {
                self.counts.xlat_waits.2 += 1;
                println!("the core's translator not idle after {WAIT_CAP_S} s ({what}; {})", self.last_call);
                self.stop = Some(format!("a wait for the translator reached {WAIT_CAP_S} s ({what})"));
                break;
            }
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
        self.counts.xlat_waits.1 += began.elapsed().as_micros() as u64;
    }

    /// Waits until the play's fence for `rec` has reached `value`, as long
    /// as the core moves (a job begun by its line, its translator at work,
    /// the fence's value changed): given up after [`FENCE_QUIET_S`] with
    /// nothing moving, or [`WAIT_CAP_S`] in all. A wait given up is an
    /// error of the play: what comes after is out of order.
    /// `event`: the title asked for an event at the value, which is no
    /// wait when nothing played so far gives the fence that value.
    fn wait_fence(&mut self, key: &str, rec: u64, value: u64, event: bool) {
        let Some(fence) = self.obj(rec).filter(|&f| f != 0) else {
            return self.skip(key, "object not made");
        };
        // SAFETY: a fence of the core; slot 8 is GetCompletedValue.
        if event && value > self.announced.get(&rec).copied().unwrap_or(0) && unsafe { call(fence, 8, &[]) } < value {
            self.counts.events_ahead += 1;
            *self.counts.played.entry(key.to_owned()).or_default() += 1;
            self.calls_played += 1;
            return;
        }
        self.wait_translated("before a fence wait");
        let began = Instant::now();
        let mut moved = Instant::now();
        let mut seen = (u64::MAX, u64::MAX);
        loop {
            // SAFETY: a fence of the core; slot 8 is GetCompletedValue.
            let done = unsafe { call(fence, 8, &[]) };
            if done >= value {
                break;
            }
            let now = (victory_hle::submit_progress().1, done);
            if now != seen || !victory_hle::translator_idle() {
                seen = now;
                moved = Instant::now();
                // (A wait the core is working on is no lost card.)
                PROGRESS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if moved.elapsed().as_secs() >= FENCE_QUIET_S || began.elapsed().as_secs() >= WAIT_CAP_S {
                self.counts.fence_timeouts += 1;
                println!(
                    "a title fence wait given up after {} s ({} s with nothing moving): {key} wants {value}, the fence is at {done} ({})",
                    began.elapsed().as_secs(),
                    moved.elapsed().as_secs(),
                    self.last_call
                );
                self.unmet_value_waits("at the fence wait");
                if self.counts.fence_timeouts >= FENCE_GIVE_UPS {
                    self.stop = Some(format!("{FENCE_GIVE_UPS} title fence waits given up"));
                }
                break;
            }
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
        self.counts.fence_wait_us += began.elapsed().as_micros() as u64;
        *self.counts.played.entry(key.to_owned()).or_default() += 1;
        self.calls_played += 1;
    }

    /// The render target and depth views a list call was recorded with
    /// (`schema::TAG_VIEW` items), written at their handles through the
    /// device before the call: the core copies a target's view at the call,
    /// so the call has its targets whatever order the slots were written in.
    fn write_call_views(&mut self, views: &[u8]) {
        let dev = self.device;
        for v in views.chunks_exact(schema::VIEW_BYTES) {
            let (handle, found, kind) = (word(v, 0), word32(v, 8), word32(v, 12));
            if handle == 0 {
                continue;
            }
            let described = word32(v, 24) != 0;
            // (No resource and no description is no view the device makes.)
            let resource = self.obj(word(v, 16)).filter(|&r| r != 0 || described);
            let (Some(resource), true) = (resource, found != 0 && dev != 0 && matches!(kind, 2 | 3)) else {
                self.counts.call_views.1 += 1;
                continue;
            };
            let mut desc = [0u64; 3];
            // SAFETY: 24 bytes of the item into 24 bytes of ours.
            unsafe { std::ptr::copy_nonoverlapping(v[28..52].as_ptr(), desc.as_mut_ptr().cast::<u8>(), 24) };
            let d = if described { desc.as_ptr() as u64 } else { 0 };
            // SAFETY: the device's create-view methods (20 render target,
            // 21 depth) with a description in the API's layout (or none)
            // and a handle in a live heap.
            unsafe { call(dev, if kind == 2 { 20 } else { 21 }, &[resource, d, self.tr(handle)]) };
            self.counts.call_views.0 += 1;
        }
    }

    fn release(&mut self, key: &str, m: &Method, c: &Call, r: &Return) {
        let rec = c.args.first().copied().unwrap_or(0);
        let Some(this) = self.obj(rec).filter(|&t| t != 0) else {
            return self.skip(key, "object not made");
        };
        self.release_object(key, m, rec, this, r.rax as u32 == 0);
    }

    /// A release of the play's object `this` (`rec` in the run).
    fn release_object(&mut self, key: &str, m: &Method, rec: u64, this: u64, freeing: bool) {
        // A release that did not free it in the run: one reference, as the
        // title gave back. One that freed it: the references the play took
        // for it (made, and handed out again by the journal's calls), never
        // more: the core's own references keep what its work still uses.
        let times = if !freeing || !OWNED.contains(&m.family) { 1 } else { 1 + self.extra_refs.remove(&this).unwrap_or(0) };
        for _ in 0..times {
            let args = [this; 16];
            // SAFETY: a live object of the core; slot 2 is its Release.
            let left = unsafe { victory_tplay_call(*(*(this as *const *const usize)).add(2), args.as_ptr()) } as u32;
            if left == 0 {
                break;
            }
        }
        if freeing && self.objs.get(&rec) == Some(&this) {
            self.objs.remove(&rec);
            self.announced.remove(&rec);
        }
        *self.counts.played.entry(key.to_owned()).or_default() += 1;
        self.calls_played += 1;
    }

    fn generic(&mut self, key: &str, m: &'static Method, c: &Call, r: &Return) -> Result<(), Skip> {
        let mut arena = Arena::default();
        let mut args = [0u64; 16];
        let mut outs = [0u64; 16];
        let mut this = 0u64;
        // The views its target handles were recorded with.
        let mut views: Vec<u8> = Vec::new();
        let all = &c.blobs;
        // A committed resource in title memory: at its address again.
        let placed_at = r.out(read::OUT_GPU_ADDRESS).filter(|&a| {
            m.name.starts_with("CreateCommittedResource") && a != 0
        });
        let mut nest = Nest { p: self, blobs: Blobs { all, next: 0 }, arena: &mut arena };
        if m.args.len() > 16 || c.args.len() != m.args.len() {
            return Err(Skip("argument count".into()));
        }
        for (i, a) in m.args.iter().enumerate() {
            let v = c.args[i];
            let tag = i as u16;
            args[i] = match *a {
                A::This => {
                    this = nest.p.obj(v).filter(|&t| t != 0).ok_or_else(|| Skip("object not made".into()))?;
                    this
                }
                A::Obj => nest.p.obj(v).ok_or_else(|| Skip("an argument object not made".into()))?,
                A::W => nest.p.tr(v),
                A::F => v,
                A::Ign => nest.arena.put(&[], 4096).as_ptr() as u64,
                A::Iid if v != 0 => nest.arena.put(nest.blobs.expect(tag)?, 0).as_ptr() as u64,
                A::Name if v != 0 => nest.arena.put(nest.blobs.expect(tag)?, 2).as_ptr() as u64,
                A::Out | A::Out4 if v != 0 => (&raw mut outs[i]) as u64,
                A::S(st) if v != 0 => {
                    let blob = nest.blobs.expect(tag)?;
                    let b = {
                        let t = nest.arena.put(blob, 256);
                        // SAFETY: the arena's box outlives the call; the
                        // slice is used apart from `nest`.
                        unsafe { std::slice::from_raw_parts_mut(t.as_mut_ptr(), t.len()) }
                    };
                    nest.p.words(&mut b[..blob.len()]);
                    // A descriptor heap the title placed in its memory.
                    if std::ptr::eq(st, &schema::DH_DESC) && blob.len() == 16 {
                        let (kind, count) = (word32(b, 0), word32(b, 4).max(1));
                        let size = u64::from([32u32, 16, 128, 128].get(kind as usize).copied().unwrap_or(0)) * u64::from(count);
                        if let Some(&start) = nest.p.heap_start.get(&c.seq)
                            && nest.p.in_title(start, size)
                        {
                            set(b, 16, start);
                            set(b, 24, size);
                        }
                    }
                    nest.nested(st, b)?;
                    b.as_ptr() as u64
                }
                A::N(st, n) => {
                    let count = c.args[n as usize] as u32 as usize;
                    if v != 0 && count > 0 && count * st.size <= MAX_COPY {
                        let blob = nest.blobs.expect(tag)?;
                        let b = {
                            let t = nest.arena.put(blob, 64);
                            // SAFETY: as above.
                            unsafe { std::slice::from_raw_parts_mut(t.as_mut_ptr(), t.len()) }
                        };
                        if st.size >= 8 {
                            nest.p.words(&mut b[..blob.len()]);
                        }
                        if st.nested != Nested::No {
                            for item in b[..blob.len()].chunks_mut(st.size) {
                                nest.nested(st, item)?;
                            }
                        }
                        b.as_ptr() as u64
                    } else {
                        v
                    }
                }
                A::Bytes(n) | A::InOut(n) => {
                    let len = c.args[n as usize] as usize;
                    if v != 0 && len > 0 && len <= MAX_COPY {
                        nest.arena.put(nest.blobs.expect(tag)?, 0).as_ptr() as u64
                    } else if v != 0 {
                        nest.arena.put(&[], 64).as_ptr() as u64
                    } else {
                        0
                    }
                }
                A::Rtv | A::Dsv => {
                    views.extend_from_slice(nest.blobs.expect(schema::TAG_VIEW)?);
                    nest.p.tr(v)
                }
                A::RtvArray => {
                    let count = c.args[1] as u32 as usize;
                    if v != 0 && count > 0 && count <= 8 {
                        let blob = nest.blobs.expect(tag)?;
                        let b = nest.arena.put(blob, 0);
                        for h in b.chunks_exact_mut(8) {
                            let n = nest.p.tr(u64::from_le_bytes((&*h).try_into().unwrap()));
                            h.copy_from_slice(&n.to_le_bytes());
                        }
                        let at = b.as_ptr() as u64;
                        views.extend_from_slice(nest.blobs.expect(schema::TAG_VIEW)?);
                        at
                    } else {
                        v
                    }
                }
                A::DsvPtr if v != 0 => {
                    let blob = nest.blobs.expect(tag)?;
                    let h = nest.p.tr(word(blob, 0));
                    let at = nest.arena.put(&h.to_le_bytes(), 0).as_ptr() as u64;
                    views.extend_from_slice(nest.blobs.expect(schema::TAG_VIEW)?);
                    at
                }
                _ => v,
            };
        }
        let f = if m.family == "exports" {
            export(c.slot).ok_or_else(|| Skip("export not found".into()))?
        } else {
            // SAFETY: a live object of the core; its table has the slot the
            // title called (same layout: same device interface).
            unsafe { *(*(this as *const *const usize)).add(c.slot as usize) }
        };
        if let Some(a) = placed_at {
            NEXT_RESOURCE_AT.store(a, std::sync::atomic::Ordering::Relaxed);
        }
        if nest.p.sw.call_views && !views.is_empty() {
            nest.p.write_call_views(&views);
        }
        // A present shows the frame's work: the core's line drained first
        // (and before that, what it was handed translated: the drain waits
        // for that too, and this wait is counted and capped).
        if m.class == schema::Class::Present {
            nest.p.wait_translated("before a present");
            if nest.p.sw.compare_textures == nest.p.frame + 1 {
                nest.p.compare_textures();
            }
        }
        let unsettled = m.class == schema::Class::Present && !victory_hle::settle();
        // SAFETY: the method with arguments built as the title passed them.
        let rax = unsafe { victory_tplay_call(f, args.as_ptr()) };
        drop(nest);
        if unsettled {
            self.counts.unsettled_presents += 1;
        }
        if placed_at.is_some() {
            self.counts.placed_resources += 1;
            NEXT_RESOURCE_AT.store(0, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(a) = placed_at
            && let Some(&(at, size)) = PLACED.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|p| p.0 == a)
        {
            self.held.push((at, at + size));
            self.title.push((at, at + size));
        }
        self.calls_played += 1;
        *self.counts.played.entry(key.to_owned()).or_default() += 1;
        // An error the run did not have.
        let creates = m.args.iter().any(|a| matches!(a, A::Out));
        if creates && (r.rax as i32) >= 0 && (rax as i32) < 0 {
            *self.counts.errors.entry(key.to_owned()).or_default() += 1;
            if self.counts.first_errors.len() < 20 {
                self.counts.first_errors.push(format!("seq {}: {key} returned {:#010x} (run: {:#010x})", c.seq, rax as u32, r.rax as u32));
            }
        }
        if m.name == "D3D12XboxCreateDevice" {
            self.device = outs[3];
        }
        // The addresses the core chose for what it made.
        if let (Some(rec), Some(&new_obj)) = (r.out(read::OUT_GPU_ADDRESS), r.outs.iter().find(|o| (o.0 as usize) < 16 && matches!(m.args.get(o.0 as usize), Some(A::Out))).map(|o| &outs[o.0 as usize])) {
            if new_obj != 0 {
                // SAFETY: a resource the core just made; slot 11 is its GPU address.
                let new = unsafe { call(new_obj, 11, &[]) };
                let len = m.args.iter().position(|a| matches!(a, A::S(s) if s.name.starts_with("D3D12_RESOURCE_DESC")))
                    .and_then(|at| c.blobs.iter().find(|(t, _)| *t == at as u16))
                    .map_or(1, |(_, b)| word(b, 16));
                self.range(rec, new, len);
            }
        }
        if let (Some(rec), Some(new_obj)) = (r.out(read::OUT_FENCE_ADDRESS), r.out(4).map(|_| outs[4])) {
            if new_obj != 0 {
                // SAFETY: a fence the core just made; slot 12 is its value's address.
                let new = unsafe { call(new_obj, 12, &[]) };
                self.range(rec, new, 8);
            }
        }
        for &(i, rec) in &r.outs {
            let i = i as usize;
            if i >= 16 || !matches!(m.args.get(i), Some(A::Out)) {
                continue;
            }
            let new = outs[i];
            if rec == 0 || new == 0 {
                continue;
            }
            if m.name == "Map" {
                let len = self.res_size.get(&c.args[0]).copied().unwrap_or(1);
                self.range(rec, new, len);
            } else {
                // Handed out again (an interface asked for): one more
                // reference the title gives back unrecorded.
                if self.objs.get(&rec) == Some(&new) {
                    *self.extra_refs.entry(new).or_default() += 1;
                }
                self.objs.insert(rec, new);
                // Sizes the player maps addresses with.
                match m.name {
                    "CreateCommittedResource" | "CreateCommittedResourceX" | "CreatePlacedResource"
                    | "CreateResourceAtAddressX" | "CreateCommittedResource3" => {
                        let at = m.args.iter().position(|a| matches!(a, A::S(s) if s.name.starts_with("D3D12_RESOURCE_DESC")));
                        if let Some((_, b)) = at.and_then(|at| c.blobs.iter().find(|(t, _)| *t == at as u16)) {
                            self.res_size.insert(rec, word(b, 16));
                        }
                    }
                    "CreateDescriptorHeap" => {
                        if let Some((_, b)) = c.blobs.iter().find(|(t, _)| *t == 1) {
                            let (kind, count) = (word32(b, 0), word32(b, 4).max(1));
                            let size = u64::from([32u32, 16, 128, 128].get(kind as usize).copied().unwrap_or(0)) * u64::from(count);
                            self.heap_size.insert(rec, size);
                        }
                    }
                    _ => {}
                }
            }
        }
        match (m.family, m.name) {
            ("descriptor_heap", "GetCPUDescriptorHandleForHeapStart" | "GetGPUDescriptorHandleForHeapStart") => {
                let len = self.heap_size.get(&c.args[0]).copied().unwrap_or(1);
                self.range(r.rax, rax, len);
            }
            ("fence", "GetGPUAddressX") => self.range(r.rax, rax, 8),
            ("resource", "GetGPUVirtualAddress") => {
                let len = self.res_size.get(&c.args[0]).copied().unwrap_or(1);
                self.range(r.rax, rax, len);
            }
            ("list+", "AllocateUploadX") => {
                self.range(r.rax, rax, c.args[1]);
                self.uploads.insert(c.seq, rax);
            }
            _ => {}
        }
        Ok(())
    }

    /// A title memory notification outside the core's calls: the same
    /// change made through the OS layer.
    fn note(&mut self, thread: u32, kind: u8, v: [u64; 4]) {
        let k = (kind as usize).min(15);
        if self.in_call.get(&thread).copied().unwrap_or(0) > 0 {
            // The core's own doing (a page-mapping copy): it does it again.
            self.counts.notes_ignored[k] += 1;
            return;
        }
        let ok = match kind {
            1 if !self.reserved_notes => {
                let ok = xmem::player_reserve(v[0] as usize, v[1] as usize);
                if ok {
                    self.held.push((v[0], v[0] + v[1]));
                }
                ok
            }
            // Every reservation (format 2): pools as placeholders, the rest
            // committed (a commit in a reservation commits again).
            12 if v[2] as u32 & 0x4000 == 0 => {
                release_guard(v[0]);
                let ok = if placeholder(v[2] as u32) {
                    const PAGES_64K: u32 = 0x2000_0000 | 0x40_0000;
                    let raw = v[2] as u32 & PAGES_64K != PAGES_64K;
                    v[2] >> 63 == 0 || xmem::player_pool(v[0] as usize, v[1] as usize, raw)
                } else {
                    xmem::player_reserve(v[0] as usize, v[1] as usize)
                };
                if ok {
                    self.held.push((v[0], v[0] + v[1]));
                }
                ok
            }
            7 => {
                let mut n = (v[1] / PAGE) as usize;
                let mut pages = vec![0usize; n];
                let ok = xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()) != 0;
                self.sections.insert(v[0], pages);
                ok
            }
            9 => {
                let n = (v[1] / PAGE) as usize;
                let first = (v[3] / PAGE) as usize;
                match self.sections.get(&v[2]).and_then(|p| p.get(first..first + n)) {
                    Some(pages) => !xmem::XMemMapPhysicalPages(v[0] as *mut _, n, pages.as_ptr()).is_null(),
                    None => false,
                }
            }
            5 => !xmem::XMemMapPhysicalPages(v[0] as *mut _, (v[1] / PAGE) as usize, std::ptr::null()).is_null(),
            _ => {
                self.counts.notes_ignored[k] += 1;
                return;
            }
        };
        self.counts.notes_played[k] += 1;
        if !ok {
            self.counts.memory_failures += 1;
        }
    }
}

impl Player {
    /// Copies the run's bytes recorded at `at` to `to`, leaving out what
    /// lies in a descriptor heap (the run's place or the play's): bytes
    /// copied, bytes left out.
    fn copy_clipped(&self, at: u64, to: u64, b: &[u8]) -> (u64, u64) {
        let len = b.len() as u64;
        // Cuts, as offsets into `b`, from both the recorded and the play's
        // heap ranges.
        let mut cuts: Vec<(u64, u64)> = Vec::new();
        for &(s, e) in &self.heap_ranges {
            for base in [at, to] {
                if s < base + len && e > base {
                    cuts.push((s.max(base) - base, e.min(base + len) - base));
                }
            }
        }
        if cuts.is_empty() {
            // SAFETY: memory the caller checked the player holds.
            unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), to as *mut u8, b.len()) };
            return (len, 0);
        }
        cuts.sort_unstable();
        let (mut from, mut copied) = (0u64, 0u64);
        for (a, e) in cuts.into_iter().chain([(len, len)]) {
            if a > from {
                // SAFETY: as above, a part of the run.
                unsafe { std::ptr::copy_nonoverlapping(b.as_ptr().add(from as usize), (to + from) as *mut u8, (a - from) as usize) };
                copied += a - from;
            }
            from = from.max(e);
        }
        (copied, len - copied)
    }

    /// The lists the window found open (or closed and not yet submitted):
    /// their pre-roll calls from their reset on, in order, before the
    /// window's own calls; the rest of the pre-roll is left out.
    fn replay_preroll(&mut self, lists: &[(u64, u8, u64)]) {
        let mut all = std::mem::take(&mut self.preroll);
        let total = all.len();
        all.sort_by_key(|(c, _)| c.seq);
        let mut played = 0u64;
        for (c, r) in all {
            let this = c.args.first().copied().unwrap_or(0);
            if lists.iter().any(|&(list, _, from)| list == this && c.seq >= from) {
                self.exec(c, r);
                played += 1;
            } else if self.methods.get(c.ix as usize).and_then(|e| e.1).is_some_and(|m| {
                matches!((m.family, m.name), ("queue", "Signal" | "SignalX") | ("fence", "Signal"))
            }) {
                // Signals of the pre-roll the run reached only after the
                // start image: given once the image's fence values are in.
                self.preroll_signals.push((c, r));
            }
        }
        if self.fence_values.is_some() {
            self.give_preroll_signals();
        }
        self.counts.preroll = (total as u64, played, lists.len() as u64);
        // The lists read (as far as they were handed over) before what they
        // name is released and before descriptor state changes under them.
        self.wait_translated("after the pre-roll's lists");
        // (The window's first stretch: what the title wrote before its
        // first point.)
        self.apply_slots_ahead(0);
        for (c, r, then) in std::mem::take(&mut self.preroll_releases) {
            let rec = c.args.first().copied().unwrap_or(0);
            let key = self.methods.get(c.ix as usize).map_or_else(String::new, |e| e.0.clone());
            match self.methods.get(c.ix as usize).and_then(|e| e.1) {
                Some(m) if then != 0 => self.release_object(&key, m, rec, then, r.rax as u32 == 0),
                _ => self.skip(&key, "object not made"),
            }
        }
    }

    /// The pre-roll's signals above the start image's fence values, in order.
    fn give_preroll_signals(&mut self) {
        let Some(values) = self.fence_values.clone() else { return };
        for (c, r) in std::mem::take(&mut self.preroll_signals) {
            let Some(m) = self.methods.get(c.ix as usize).and_then(|e| e.1) else { continue };
            let (fence, value) = if m.family == "fence" {
                (c.args.first().copied().unwrap_or(0), c.args.get(1).copied().unwrap_or(0))
            } else {
                (c.args.get(1).copied().unwrap_or(0), c.args.get(2).copied().unwrap_or(0))
            };
            if values.get(&fence).is_some_and(|&v| value > v) {
                self.counts.preroll_signals += 1;
                self.exec(c, r);
            }
        }
    }

    /// The start image of window `w`: title memory as it was, the fences'
    /// values, the descriptor heaps' and resources' places, every
    /// descriptor slot written through the core.
    fn load_image(&mut self, w: u32) -> Result<()> {
        let img = read::image(&self.folder, w).map_err(anyhow::Error::msg)?;
        // Where the core put what it made (the recorded addresses map to
        // these): descriptor heaps it allocated, resource memory.
        for h in &img.heaps {
            if let Some(new) = self.obj(h.object).filter(|&n| n != 0) {
                // SAFETY: a descriptor heap of the core; slot 9 is its start.
                let start = unsafe { call(new, 9, &[]) };
                let len = u64::from(h.count) * u64::from(h.increment);
                self.range(h.start, start, len);
                self.heap_ranges.push((start, start + len));
                self.slot_heaps.push((start, start + len, h.kind));
            }
            let len = u64::from(h.count) * u64::from(h.increment);
            self.heap_ranges.push((h.start, h.start + len));
        }
        for o in &img.objects {
            if o.kind == read::OBJ_RESOURCE
                && let Some(new) = self.obj(o.object).filter(|&n| n != 0)
            {
                // SAFETY: a resource of the core; slot 11 is its GPU address.
                let at = unsafe { call(new, 11, &[]) };
                if at != o.address {
                    self.counts.objects_elsewhere += 1;
                    self.range(o.address, at, o.bytes);
                }
            }
            if let Some(&(len, new)) = self.ranges.get(&o.address) {
                if len < o.bytes {
                    self.ranges.insert(o.address, (o.bytes, new));
                }
            }
        }
        let mut bytes = 0u64;
        let mut refused = 0u64;
        // The card's own writes (flush) after the rest.
        let mut order: Vec<usize> = (0..img.chunks.len()).filter(|&i| img.chunks[i].origin != read::ORIGIN_FLUSH).collect();
        order.extend((0..img.chunks.len()).filter(|&i| img.chunks[i].origin == read::ORIGIN_FLUSH));
        let mut flushed = 0u64;
        for i in order {
            let origin = img.chunks[i].origin;
            for (at, b) in img.chunk_runs(i).map_err(anyhow::Error::msg)? {
                let to = if origin == read::ORIGIN_OBJECT { self.tr(at) } else { at };
                let len = b.len() as u64;
                let held = self.held.iter().any(|&(s, e)| to >= s && to + len <= e);
                if (origin == read::ORIGIN_OBJECT && to == at && !self.in_title(at, len)) || (to == at && !held) {
                    refused += 1;
                    continue;
                }
                // Descriptor memory reaches the core only through its own
                // create calls (`write_slot`): the run's bytes there are the
                // recording core's records.
                let (copied, clipped) = self.copy_clipped(at, to, &b);
                self.counts.heap_clipped[usize::from(origin).min(3)] += clipped;
                bytes += copied;
                if origin == read::ORIGIN_FLUSH {
                    flushed += copied;
                }
            }
        }
        let mut fences = 0;
        self.fence_values = Some(img.fences.iter().map(|f| (f.object, f.value)).collect());
        for f in &img.fences {
            self.announce(f.object, f.value);
        }
        for f in &img.fences {
            if let Some(new) = self.obj(f.object).filter(|&n| n != 0) {
                // SAFETY: a fence of the core; slot 10 is its CPU signal.
                unsafe { call(new, 10, &[f.value]) };
                fences += 1;
            }
        }
        self.give_preroll_signals();
        let slots = img.slots.len();
        self.heap_data = img.heap_data.is_some() && !self.sw.no_heap_data;
        for slot in &img.slots {
            self.write_slot(slot, true);
        }
        // What else the heaps' pages held, over what the slot writes left.
        if let Some(runs) = &img.heap_data {
            self.write_heap_data(runs, 0);
        }
        // Textures the card wrote: their texels into the core's host copies.
        let (mut subs, mut sub_failed, mut tex_bytes) = (0u64, 0u64, 0u64);
        let mut first_failures: Vec<String> = Vec::new();
        // TPLAY_NO_PRELOAD=<title object>[,...] (hex): test-only, those
        // textures keep what the player's card has (to see whether a
        // picture is the play's own work or the start image's). `targets`
        // in the list: every texture a present of the window shows (a
        // plane names its resource by object, or by an address in one).
        let mut skip = self.sw.no_preload.clone();
        if self.sw.no_preload_targets {
            for &v in &self.present_planes {
                let object = if img.textures.iter().any(|t| t.object == v) {
                    Some(v)
                } else {
                    img.objects
                        .iter()
                        .find(|o| o.kind == read::OBJ_RESOURCE && v >= o.address && v < o.address + o.bytes.max(1))
                        .map(|o| o.object)
                };
                match object {
                    Some(o) if !skip.contains(&o) => skip.push(o),
                    Some(_) => {}
                    None => println!("a present plane's resource is no object of the start image"),
                }
            }
        }
        for (t, tex) in img.textures.iter().enumerate() {
            if skip.contains(&tex.object) {
                self.counts.preload_skipped += 1;
                println!("preload skipped (TPLAY_NO_PRELOAD): one texture, {} subresources", tex.subs.len());
                continue;
            }
            let Some(new) = self.obj(tex.object).filter(|&n| n != 0) else {
                sub_failed += tex.subs.len() as u64;
                continue;
            };
            for (k, sub) in tex.subs.iter().enumerate() {
                let r = img.texture_sub(t, k).and_then(|data| {
                    tex_bytes += data.len() as u64;
                    victory_hle::tcapture::preload_texture(new as usize, sub.level, sub.slice, sub.plane, sub.row_bytes as usize, sub.rows, sub.depth, &data)
                });
                match r {
                    Ok(()) => subs += 1,
                    Err(e) => {
                        sub_failed += 1;
                        if first_failures.len() < 5 {
                            first_failures.push(e);
                        }
                    }
                }
            }
        }
        self.counts.preloaded = (img.textures.len() as u64, subs, sub_failed, tex_bytes, flushed);
        if self.sw.no_preload_targets || !self.sw.no_preload.is_empty() {
            println!(
                "preload skipped (TPLAY_NO_PRELOAD): {} textures ({} resources named by the window's presents)",
                self.counts.preload_skipped,
                self.present_planes.len()
            );
        }
        for e in first_failures {
            println!("preload failed: {e}");
        }
        println!(
            "start image {w}: {:.1} MB of memory ({refused} runs not written: not held by the player), {fences} fences, {} heaps, {slots} slots ({} written), {} skipped ranges",
            bytes as f64 / 1e6,
            img.heaps.len(),
            self.counts.slots_written,
            img.skipped.len()
        );
        Ok(())
    }

    /// CPU writes or descriptor slots recorded before a call.
    fn apply(&mut self, r: Record) {
        match r {
            Record::CardWrote(c) => self.card = c.ranges,
            Record::Uploads(u) => {
                if std::env::var_os("TPLAY_NO_UPLOADS").is_some() {
                    return;
                }
                for (alloc, at, b) in u.blocks {
                    let to = self.uploads.get(&alloc).copied().unwrap_or_else(|| self.tr(at));
                    if to == 0 {
                        continue;
                    }
                    // SAFETY: upload memory of this core the play's
                    // AllocateUploadX handed out, `b.len()` bytes.
                    unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), to as *mut u8, b.len()) };
                    self.counts.upload_bytes += b.len() as u64;
                }
            }
            Record::Writes(w) => {
                let card = std::mem::take(&mut self.card);
                for (at, b) in w.runs {
                    let to = self.tr(at);
                    let len = b.len() as u64;
                    if to == at && !self.held.iter().any(|&(s, e)| to >= s && to + len <= e) {
                        self.counts.write_refused += 1;
                        continue;
                    }
                    // The parts the run's card wrote are left to this
                    // play's card (unless asked to keep them).
                    let mut from = 0u64;
                    let mut parts: Vec<(u64, u64)> = Vec::new();
                    if self.keep_card_writes {
                        parts.push((0, len));
                    } else {
                        for &(cs, cl) in card.iter().filter(|&&(cs, cl)| cs < at + len && cs + cl > at) {
                            let (a, e) = (cs.max(at) - at, (cs + cl).min(at + len) - at);
                            if a > from {
                                parts.push((from, a));
                            }
                            self.counts.card_bytes_left += e - a;
                            from = from.max(e);
                        }
                        if from < len {
                            parts.push((from, len));
                        }
                    }
                    // Tokens the card writes (memory waits watch them): this
                    // play's card writes them; the run's values would undo
                    // or run ahead of it.
                    let parts: Vec<(u64, u64)> = parts
                        .into_iter()
                        .flat_map(|(a, e)| {
                            let mut out = Vec::new();
                            let mut from = a;
                            let mut cuts: Vec<(u64, u64)> = self
                                .value_targets
                                .iter()
                                .filter(|&&(t, l)| t < at + e && t + l > at + a)
                                .map(|&(t, l)| (t.max(at + a) - at, (t + l).min(at + e) - at))
                                .collect();
                            cuts.sort_unstable();
                            for (cs, ce) in cuts {
                                if cs > from {
                                    out.push((from, cs));
                                }
                                self.counts.token_bytes_left += ce - cs;
                                from = from.max(ce);
                            }
                            if from < e {
                                out.push((from, e));
                            }
                            out
                        })
                        .collect();
                    for (a, e) in parts {
                        let (copied, clipped) = self.copy_clipped(at + a, to + a, &b[a as usize..e as usize]);
                        self.counts.write_bytes += copied;
                        self.counts.heap_clipped[4] += clipped;
                    }
                }
                self.counts.writes_applied += 1;
            }
            Record::Slots(sl) => {
                for slot in &sl.slots {
                    self.write_slot(slot, false);
                }
            }
            Record::HeapData(d) => self.write_heap_data(&d.runs, 1),
            _ => {}
        }
    }

    /// `TPLAY_COMPARE_TEXTURES`: one line per texture of the start image:
    /// how its first subresource in the play now differs from the image's
    /// (bytes that differ, mean byte difference, zero bytes in each).
    fn compare_textures(&mut self) {
        let Ok(img) = read::image(&self.folder, 1) else { return };
        victory_hle::settle();
        println!("texcmp\tobject\tformat\tsize\tmips\tdiffer %\tmean diff\tzero % play\tzero % image");
        for (t, tex) in img.textures.iter().enumerate() {
            let Some(new) = self.obj(tex.object).filter(|&n| n != 0) else { continue };
            let Some(sub) = tex.subs.first() else { continue };
            let Ok(theirs) = img.texture_sub(t, 0) else { continue };
            let ours = match victory_hle::tcapture::read_texture(new as usize, sub.level, sub.slice, sub.plane) {
                Ok(o) => o.3,
                Err(e) => {
                    println!("texcmp\t{:#x}\t{}\t{}x{}\t{}\tnot read: {e}", tex.object, tex.format, tex.width, tex.height, tex.mips);
                    continue;
                }
            };
            let n = ours.len().min(theirs.len()).max(1);
            let (mut differ, mut sum, mut z0, mut z1) = (0u64, 0u64, 0u64, 0u64);
            for (a, b) in ours.iter().zip(&theirs) {
                differ += u64::from(a != b);
                sum += u64::from(a.abs_diff(*b));
                z0 += u64::from(*a == 0);
                z1 += u64::from(*b == 0);
            }
            println!(
                "texcmp\t{:#x}\t{}\t{}x{}\t{}\t{:.1}\t{:.1}\t{:.1}\t{:.1}",
                tex.object,
                tex.format,
                tex.width,
                tex.height,
                tex.mips,
                differ as f64 * 100.0 / n as f64,
                sum as f64 / n as f64,
                z0 as f64 * 100.0 / n as f64,
                z1 as f64 * 100.0 / n as f64
            );
        }
    }

    fn slot_skip(&mut self, why: &str) {
        let why = if self.ahead_now { format!("ahead: {why}") } else { why.to_owned() };
        *self.counts.slots_skipped.entry(why).or_default() += 1;
    }

    /// Makes the play's slot at `handle` (`recorded` in the run) hold
    /// nothing, so that the core reads no descriptor there as the run's
    /// core did: a copy of an empty slot over it through the device (the
    /// core's own way to change a slot, which tells its host heap too), or
    /// zero bytes where the play does not know the heap's type.
    fn clear_slot(&mut self, handle: u64, recorded: u64, image: bool) {
        let zeros = [0u64; 32];
        if let Some(&(_, end, kind)) = self.slot_heaps.iter().find(|h| handle >= h.0 && handle < h.1) {
            // What lies behind the record's place in the slot is the
            // title's other data (the run's core left it alone; the copy
            // of an empty slot writes the whole slot): kept.
            let (record, step) = match kind {
                0 => (16usize, 32usize),
                2 | 3 => (48, 128),
                _ => (16, 16),
            };
            let mut tail = [0u8; 128];
            let keep = self.heap_data && step > record && handle + step as u64 <= end;
            if keep {
                // SAFETY: the slot, `step` bytes of a live heap.
                unsafe { std::ptr::copy_nonoverlapping((handle as usize + record) as *const u8, tail.as_mut_ptr(), step - record) };
            }
            // SAFETY: the device's CopyDescriptorsSimple (slot 24): one
            // slot of the heap's type from 256 zero bytes of ours to a
            // slot of a live heap.
            unsafe { call(self.device, 24, &[1, handle, zeros.as_ptr() as u64, u64::from(kind)]) };
            if keep && tail[..step - record].iter().any(|&x| x != 0) {
                // SAFETY: as above.
                unsafe { std::ptr::copy_nonoverlapping(tail.as_ptr(), (handle as usize + record) as *mut u8, step - record) };
            }
        } else if handle != recorded || self.in_title(handle, 16) {
            // SAFETY: a slot (16 bytes at least) of a heap the core put
            // elsewhere than the run's, or one in title memory.
            unsafe {
                let s = std::slice::from_raw_parts_mut(handle as *mut u8, 16);
                if s.iter().any(|&b| b != 0) {
                    s.fill(0);
                }
            }
        } else {
            return self.slot_skip("to be emptied, in no heap the play knows");
        }
        if image {
            self.counts.slots_cleared.0 += 1;
        } else {
            self.counts.slots_cleared.1 += 1;
        }
    }

    /// One descriptor slot, through the core's create call for its kind
    /// (`image`: of the start image, else a record of the window).
    fn write_slot(&mut self, slot: &read::Slot, image: bool) {
        let handle = self.tr(slot.handle);
        let dev = self.device;
        if dev == 0 {
            return self.slot_skip("no device");
        }
        let mut arena = Arena::default();
        let mut words = |w: &[u32], _extra: usize| -> u64 {
            let b: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
            arena.put(&b, 64).as_mut_ptr() as u64
        };
        let res = |p: &Player, r: u64| p.obj(r);
        // SAFETY (each call): the device's own create-view methods with
        // descriptions in the API's layout and a handle in a live heap.
        match &slot.view {
            // Nothing the run's core could read (zero bytes, a view of a
            // resource released since, other data): nothing here either,
            // whatever the slot held before.
            SlotView::Null(b) if self.sw.null_bytes => {
                // Test only: the 16 bytes the capture kept of a slot that
                // held no descriptor (title data lying in heap memory),
                // put back where they were. Half of the slot: evidence,
                // not a repair.
                self.clear_slot(handle, slot.handle, image);
                if self.slot_heaps.iter().any(|h| handle >= h.0 && handle < h.1) {
                    // SAFETY: 16 bytes of a slot of a live heap of the play.
                    unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), handle as *mut u8, 16) };
                }
                return;
            }
            SlotView::Empty | SlotView::Stale { .. } | SlotView::Null(_) => {
                return self.clear_slot(handle, slot.handle, image);
            }
            SlotView::Unknown(_) => return self.slot_skip("unknown encoding"),
            SlotView::Constant { address, size } => {
                let a = self.tr(*address);
                let p = words(&[a as u32, (a >> 32) as u32, *size, 0], 0);
                unsafe { call(dev, 17, &[p, handle]) };
            }
            SlotView::Shader { resource, desc } => {
                let Some(r) = res(self, *resource) else { return self.slot_skip("resource not made") };
                let d = desc.as_ref().map_or(0, |d| words(d, 0));
                unsafe { call(dev, 18, &[r, d, handle]) };
            }
            SlotView::Unordered { resource, counter, desc } => {
                let (Some(r), Some(c)) = (res(self, *resource), res(self, *counter)) else {
                    return self.slot_skip("resource not made");
                };
                let d = desc.as_ref().map_or(0, |d| words(d, 0));
                unsafe { call(dev, 19, &[r, c, d, handle]) };
            }
            SlotView::Sampler(d) => {
                let d = words(d, 0);
                unsafe { call(dev, 22, &[d, handle]) };
            }
            SlotView::ConsoleSampler(d) => {
                let d = words(d, 0);
                unsafe { call(dev, 61, &[d, handle]) };
            }
            SlotView::Placed { unordered, resource, desc } => {
                let r = words(resource, 0);
                // SAFETY: the copy just made, 56 bytes.
                self.words(unsafe { std::slice::from_raw_parts_mut(r as *mut u8, 56) });
                let d = words(desc, 0);
                unsafe { call(dev, if *unordered { 71 } else { 70 }, &[r, d, handle]) };
            }
            SlotView::RenderTarget { resource, desc } | SlotView::DepthStencil { resource, desc } => {
                let Some(r) = res(self, *resource) else { return self.slot_skip("resource not made") };
                let d = desc.as_ref().map_or(0, |d| words(d, 0));
                let slot_no = if matches!(slot.view, SlotView::RenderTarget { .. }) { 20 } else { 21 };
                unsafe { call(dev, slot_no, &[r, d, handle]) };
            }
        }
        self.counts.slots_written += 1;
    }
}

/// Where presents go, for the core's hook.
struct Sink {
    out: Option<PathBuf>,
    n: u32,
    tsv: String,
}

static SINK: std::sync::Mutex<Option<Sink>> = std::sync::Mutex::new(None);

fn presented(frame: u64, w: u32, h: u32, format: u32, pitch: usize, rows: &[u8]) {
    let mut sink = SINK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = sink.as_mut() else { return };
    s.n += 1;
    let bpp = match format {
        2 => 16,
        10 => 8,
        _ => 4,
    };
    let row = w as usize * bpp;
    let mut hasher = blake3::Hasher::new();
    for y in 0..h as usize {
        hasher.update(&rows[y * pitch..y * pitch + row]);
    }
    let hash = hasher.finalize().to_hex();
    let _ = writeln!(s.tsv, "{}\t{frame}\t{w}\t{h}\t{format}\t{hash}", s.n);
    println!("present {} (core frame {frame}): {w}x{h} format {format} hash {}", s.n, &hash[..16]);
    if let Some(out) = &s.out {
        if let Some(rgb) = to_rgb(w, h, format, pitch, rows) {
            let _ = std::fs::write(out.join(format!("present-{:04}.png", s.n)), png(w, h, &rgb));
        }
        let _ = std::fs::write(out.join("presents.tsv"), format!("# hash=blake3\nn\tframe\tw\th\tformat\thash\n{}", s.tsv));
    }
}

/// 8-bit RGB of the formats a present has.
fn to_rgb(w: u32, h: u32, format: u32, pitch: usize, rows: &[u8]) -> Option<Vec<u8>> {
    let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
    for y in 0..h as usize {
        let row = &rows[y * pitch..];
        for x in 0..w as usize {
            let p = &row[x * 4..x * 4 + 4];
            match format {
                27..=29 => rgb.extend_from_slice(&p[..3]),
                87 | 88 | 90 | 91 => rgb.extend([p[2], p[1], p[0]]),
                24 | 25 => {
                    let v = u32::from_le_bytes(p.try_into().unwrap());
                    rgb.extend([(v >> 2) as u8, (v >> 12) as u8, (v >> 22) as u8]);
                }
                _ => return None,
            }
        }
    }
    Some(rgb)
}

fn png(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let row = w as usize * 3;
    let mut raw = Vec::with_capacity((row + 1) * h as usize);
    for line in rgb.chunks_exact(row.max(1)) {
        raw.push(0);
        raw.extend_from_slice(line);
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend(w.to_be_bytes());
    header.extend(h.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    chunk(&mut png, b"IHDR", &header);
    let mut compressed = vec![0u8; zlib_rs::compress_bound(raw.len())];
    let (idat, _) = zlib_rs::compress_slice(&mut compressed, &raw, zlib_rs::DeflateConfig::new(3));
    chunk(&mut png, b"IDAT", idat);
    chunk(&mut png, b"IEND", &[]);
    png
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend((data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend(kind);
    png.extend(data);
    let mut crc = !0u32;
    for &b in &png[start..] {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    png.extend((!crc).to_be_bytes());
}

/// Plain reservations standing for the title's until the play makes them.
static GUARDS: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// Reserves every reservation the capture names (notes `reserved` before the
/// window) as plain reserved memory: how many.
fn guard_reservations(capture: &Path) -> usize {
    use windows_sys::Win32::System::Memory::{MEM_RESERVE, PAGE_NOACCESS, VirtualAlloc};
    let Ok(mut rd) = read::open(capture) else { return 0 };
    let mut n = 0;
    while let Some((_, r)) = rd.next() {
        match r {
            Ok(Record::Note(note)) if note.kind == 12 && note.c >> 63 != 0 && note.c as u32 & 0x4000 == 0 => {
                // SAFETY: a reservation at a fixed address of our own process.
                let got = unsafe { VirtualAlloc(note.a as *const _, note.b as usize, MEM_RESERVE, PAGE_NOACCESS) };
                if got as u64 == note.a {
                    GUARDS.lock().unwrap_or_else(|e| e.into_inner()).push((note.a, note.b));
                    n += 1;
                }
            }
            Ok(Record::Mark(m)) if m.kind == MARK_START => break,
            _ => {}
        }
    }
    n
}

/// Lets go of the guard at `at`, if there is one.
fn release_guard(at: u64) {
    use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
    let mut g = GUARDS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = g.iter().position(|&(a, _)| a == at) {
        g.swap_remove(i);
        // SAFETY: our own plain reservation.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }
}

/// Calls begun by the play, for the watchdog.
static PROGRESS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Seconds without a call begun before the play is taken for one whose card
/// was lost (a hung card holds the player in a wait for it).
const STUCK_S: u64 = 120;

/// Ends the play when it makes no progress for [`STUCK_S`]: `card-lost.txt`
/// in `out`, exit code `DXGI_ERROR_DEVICE_HUNG` (the bench counts it as an
/// old-core card loss).
/// Set once the play is over and the core is finishing its own work
/// (the new core's pipeline workers, drained before its library is saved):
/// no call is expected then, so the watchdog stands down.
static PLAY_OVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn watchdog(out: Option<PathBuf>) {
    std::thread::spawn(move || {
        let (mut last, mut since) = (u64::MAX, Instant::now());
        loop {
            std::thread::sleep(std::time::Duration::from_secs(5));
            if PLAY_OVER.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let now = PROGRESS.load(std::sync::atomic::Ordering::Relaxed);
            if now != last {
                (last, since) = (now, Instant::now());
                continue;
            }
            if since.elapsed().as_secs() >= STUCK_S {
                let text = format!("card lost: no call begun for {STUCK_S} s (after {now} calls)\n");
                print!("{text}");
                if let Some(out) = &out {
                    let _ = std::fs::write(out.join("card-lost.txt"), &text);
                }
                std::process::exit(0x887A_0006_u32 as i32);
            }
        }
    });
}

/// Reserves the run's committed resource memory (the start image's
/// resources below the title's own reservations, by their recorded address
/// and size) before the play allocates anything: the player's own heap
/// took some of those addresses otherwise. How many were reserved.
fn hold_resource_memory(capture: &Path) -> (usize, usize) {
    use windows_sys::Win32::System::Memory::{MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    let folder = if capture.is_dir() { capture.to_owned() } else { capture.parent().unwrap_or(Path::new(".")).to_owned() };
    let Ok(img) = read::image(&folder, 1) else { return (0, 0) };
    let (mut ok, mut all) = (0, 0);
    for o in img.objects.iter().filter(|o| o.kind == read::OBJ_RESOURCE && o.bytes > 0 && o.address < 1 << 32) {
        all += 1;
        let (at, end) = (o.address & !0xffff, (o.address + o.bytes).next_multiple_of(64 << 10));
        // SAFETY: a reservation at a fixed address of our own process.
        let got = unsafe { VirtualAlloc(at as *const _, (end - at) as usize, MEM_RESERVE, PAGE_READWRITE) };
        if got as u64 == at {
            ok += 1;
        }
    }
    (ok, all)
}

/// The address the next resource the core makes had in the run (title
/// memory from the title's own allocator), 0 for none.
static NEXT_RESOURCE_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Resource memory the player placed at the run's address (not freed: it is
/// the title's).
static PLACED: std::sync::Mutex<Vec<(u64, u64)>> = std::sync::Mutex::new(Vec::new());
static PLACED_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The core's allocator for committed resources: at the run's address when
/// the player knows it, else the OS layer's (`XMemAlloc`). In the run the
/// title's hooks placed these in its own memory, and title data holds their
/// addresses.
extern "system" fn resource_alloc(size: usize, attributes: u64) -> *mut std::ffi::c_void {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    let at = NEXT_RESOURCE_AT.swap(0, std::sync::atomic::Ordering::Relaxed);
    if at != 0 && at.is_multiple_of(64 << 10) {
        // SAFETY: a reservation at a fixed address of our own process
        // (refused if anything is there).
        let mut got = unsafe { VirtualAlloc(at as *const _, size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        if got.is_null() {
            // Reserved for it at the play's start ([`hold_resource_memory`]).
            // SAFETY: a commit in our own reservation.
            got = unsafe { VirtualAlloc(at as *const _, size, MEM_COMMIT, PAGE_READWRITE) };
        }
        if got as u64 != at {
            println!(
                "a committed resource not at the run's address ({size} bytes): {}",
                std::io::Error::last_os_error()
            );
        }
        if got as u64 == at {
            PLACED.lock().unwrap_or_else(|e| e.into_inner()).push((at, size as u64));
            PLACED_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return got;
        }
    }
    xmem::XMemAlloc(size, attributes)
}

extern "system" fn resource_free(at: *mut std::ffi::c_void, attributes: u64) {
    let mut placed = PLACED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = placed.iter().position(|&p| p.0 == at as u64) {
        placed.swap_remove(i);
        return;
    }
    drop(placed);
    xmem::XMemFree(at, attributes);
}

/// The play's summary (`play.txt`): written as the play goes and at its end.
#[allow(clippy::too_many_arguments)]
fn summary(
    p: &Player,
    o: &Options,
    (lo, hi): (u32, u32),
    reached_end: bool,
    t_image: u128,
    t_play: std::time::Duration,
    t_first: std::time::Duration,
    t_window_ms: u128,
    targets: &str,
) -> String {
    let (peak_commit, peak_ws) = peak_memory();
    let presents = SINK.lock().unwrap().as_ref().map_or(0, |s| s.n);
    let errors: u64 = p.counts.errors.values().sum();
    let mut s = String::new();
    let _ = writeln!(s, "capture\t{}", o.capture.display());
    let _ = writeln!(s, "build\t{}", std::env::current_exe().map(|e| e.display().to_string()).unwrap_or_default());
    let _ = writeln!(s, "frames\t{} played (window frames {lo}..{})", p.frame.min(hi), if hi == u32::MAX { "end".into() } else { hi.to_string() });
    let _ = writeln!(s, "reached end\t{reached_end}");
    let _ = writeln!(s, "calls played\t{}", p.calls_played);
    let _ = writeln!(s, "presents\t{presents} ({} played before the card went idle)", p.counts.unsettled_presents);
    let _ = writeln!(s, "objects live\t{}", p.objs.len());
    let _ = writeln!(s, "device errors\t{errors}");
    let _ = writeln!(s, "memory failures\t{}", p.counts.memory_failures);
    let _ = writeln!(s, "start image ms\t{t_image}");
    let _ = writeln!(s, "CPU writes applied\t{} ({:.1} MB; {} runs outside memory the player holds; {:.1} MB the run's card wrote left to this card)", p.counts.writes_applied, p.counts.write_bytes as f64 / 1e6, p.counts.write_refused, p.counts.card_bytes_left as f64 / 1e6);
    let _ = writeln!(s, "test switches set\t{}", p.sw.text());
    if let Some(why) = &p.stop {
        let _ = writeln!(s, "ended early\t{why}");
    }
    let _ = writeln!(s, "title fence waits\t{} ms waited, {} given up (an error: {FENCE_QUIET_S} s with nothing moving, or {WAIT_CAP_S} s)", p.counts.fence_wait_us / 1000, p.counts.fence_timeouts);
    let (xn, xus, xcap) = p.counts.xlat_waits;
    let _ = writeln!(s, "translation waits ms\t{} ({xn} waits, {xcap} at the {WAIT_CAP_S} s cap: an error)", xus / 1000);
    let (held, behind, left) = p.counts.polls_held;
    let _ = writeln!(s, "fence polls held for an earlier submission\t{held} ({behind} later calls on those fences held behind them; {left} never played)");
    let _ = writeln!(s, "events asked for at a value not yet signalled\t{} (not waited on)", p.counts.events_ahead);
    let (written, unknown) = p.counts.call_views;
    let _ = writeln!(s, "target views written from calls\t{written} ({unknown} not written: no view recorded, or its resource not made or null without a description; a view whose resource the title freed and whose pointer was used again is written over the new object)");
    let _ = writeln!(s, "pre-roll view writes left to the image\t{}", p.counts.preroll_views_left);
    let _ = writeln!(s, "slots made empty\t{} of the start image, {} of the window's records", p.counts.slots_cleared.0, p.counts.slots_cleared.1);
    let (no_view, refused) = victory_hle::view_faults();
    let _ = writeln!(s, "table entries used without a view\t{no_view}");
    let _ = writeln!(s, "constant buffer views refused\t{refused}");
    let _ = writeln!(s, "submitted lists with no recorded calls\t{}", p.counts.lists_submitted_empty);
    let _ = writeln!(s, "textures not preloaded (TPLAY_NO_PRELOAD)\t{}", p.counts.preload_skipped);
    let _ = writeln!(s, "card-written tokens left to this card\t{} bytes of CPU writes ({} token places; guard {})", p.counts.token_bytes_left, p.value_targets.len(), if p.sw.token_guard { "on" } else { "off" });
    let _ = writeln!(s, "serial\t{} ({} points applied before the card went idle)", o.serial, p.counts.unsettled_points);
    let (pt, pp, pl) = p.counts.preroll;
    let _ = writeln!(s, "pre-roll\t{pt} calls kept, {pp} replayed for {pl} lists open at the window's start; {} signals above the image's fence values given", p.counts.preroll_signals);
    let _ = writeln!(s, "upload memory written\t{:.1} KB", p.counts.upload_bytes as f64 / 1e3);
    let _ = writeln!(s, "resources not at their recorded GPU address\t{} (mapped by range)", p.counts.objects_elsewhere);
    let _ = writeln!(s, "descriptor slots written\t{}", p.counts.slots_written);
    let hd = p.counts.heap_data;
    let _ = writeln!(
        s,
        "other data in heap pages written\t{:.1} KB of the start image, {:.1} KB at points, {:.1} KB ahead; {:.1} KB refused (in no heap, not in memory the player holds){}",
        hd[0] as f64 / 1e3,
        hd[1] as f64 / 1e3,
        hd[2] as f64 / 1e3,
        hd[3] as f64 / 1e3,
        if p.heap_data { "" } else { "; none in this capture (or left out)" }
    );
    let _ = writeln!(
        s,
        "slots of the next point written ahead\t{} written, {} made empty, {} left",
        p.counts.slots_ahead.0, p.counts.slots_ahead.1, p.counts.slots_ahead.2
    );
    let h = p.counts.heap_clipped;
    let _ = writeln!(s, "descriptor heap bytes left out\treservation {} object {} mapping {} flush {} CPU writes {}", h[0], h[1], h[2], h[3], h[4]);
    let (t, ok, bad, tb, fb) = p.counts.preloaded;
    let _ = writeln!(s, "flush\t{:.1} MB of card-written buffers; {t} textures, {ok} subresources preloaded ({:.1} MB), {bad} failed", fb as f64 / 1e6, tb as f64 / 1e6);
    let _ = writeln!(s, "committed resources at the run's address\t{} of {}", PLACED_COUNT.load(std::sync::atomic::Ordering::Relaxed), p.counts.placed_resources);
    for (k, n) in &p.counts.slots_skipped {
        let _ = writeln!(s, "  slots skipped {n:10}  {k}");
    }
    let _ = writeln!(s, "play ms\t{} (first pass {}, window {})", t_play.as_millis(), t_first.as_millis(), t_window_ms);
    let _ = writeln!(s, "peak memory\tcommit {:.2} GB, working set {:.2} GB", peak_commit as f64 / 1e9, peak_ws as f64 / 1e9);
    let names = victory_hle::tcapture::NOTE_NAMES;
    let names = |k: usize| names.get(k).copied().unwrap_or("?");
    let _ = writeln!(s, "notes played\t{}", (1..16).filter(|&k| p.counts.notes_played[k] > 0).map(|k| format!("{} {}", names(k), p.counts.notes_played[k])).collect::<Vec<_>>().join(", "));
    let _ = writeln!(s, "notes left\t{}", (1..16).filter(|&k| p.counts.notes_ignored[k] > 0).map(|k| format!("{} {}", names(k), p.counts.notes_ignored[k])).collect::<Vec<_>>().join(", "));
    s.push_str(targets);
    let _ = writeln!(s, "calls by method:");
    for (k, n) in &p.counts.played {
        let _ = writeln!(s, "  {n:10}  {k}");
    }
    let _ = writeln!(s, "skipped calls by method:");
    for (k, n) in &p.counts.skipped {
        let _ = writeln!(s, "  {n:10}  {k}");
    }
    let _ = writeln!(s, "device errors by method:");
    for (k, n) in &p.counts.errors {
        let _ = writeln!(s, "  {n:10}  {k}");
    }
    for e in &p.counts.first_errors {
        let _ = writeln!(s, "  {e}");
    }
    let _ = writeln!(s, "last call played\t{}", p.last_call);
    s
}

/// Where this program's image lies: base and size.
fn own_image() -> (u64, u64) {
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *const u8;
    }
    // SAFETY: our own module's mapped headers.
    unsafe {
        let base = GetModuleHandleW(std::ptr::null());
        let pe = base.add((base.add(0x3c) as *const u32).read_unaligned() as usize);
        let size = (pe.add(24 + 56) as *const u32).read_unaligned();
        (base as u64, u64::from(size))
    }
}

fn peak_memory() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    (c.PeakPagefileUsage as u64, c.PeakWorkingSetSize as u64)
}

pub(crate) fn play(o: Options) -> Result<bool> {
    let t0 = Instant::now();
    if let Some(out) = &o.out {
        std::fs::create_dir_all(out)?;
    }
    *SINK.lock().unwrap() = Some(Sink { out: o.out.clone(), n: 0, tsv: String::new() });
    victory_hle::take_presents(presented);
    watchdog(o.out.clone());
    victory_hle::wait_for_every_pipeline();
    victory_hle::use_resource_allocator(resource_alloc, resource_free);
    // The title's reservations held first (a plain reservation each, let go
    // right before the play makes the real one), then committed resources'
    // memory: the play's own allocations took those addresses otherwise.
    let guards = guard_reservations(&o.capture);
    let held_early = hold_resource_memory(&o.capture);
    let mut first = first_pass(&o.capture)?;
    let t_first = t0.elapsed();
    let sw = Switches::read();
    println!("test switches set: {}", sw.text());
    // The player's own image must not lie where the run had title memory
    // (a game run has victory.exe at its default base, title memory right
    // after it).
    let (base, size) = own_image();
    if let Some(&(s, e)) = first.allocated.iter().chain(&first.pools).find(|&&(s, e)| s < base + size && e > base) {
        bail!(
            "this victory.exe lies at {base:#x}..{:#x}, where the captured run had title memory ({s:#x}..{e:#x}): \
             play with a build linked at a high base (EXTRA_RUSTFLAGS=\"-C link-arg=/BASE:0x7ff700000000\" build-victory.sh ...)",
            base + size
        );
    }
    let folder = if o.capture.is_dir() { o.capture.clone() } else { o.capture.parent().unwrap_or(Path::new(".")).to_owned() };
    let mut rd = read::open(&o.capture).map_err(anyhow::Error::msg)?;
    let mut p = Player {
        methods: std::mem::take(&mut rd.methods),
        held: Vec::new(),
        device: 0,
        reserved_notes: first.reserved_notes,
        before: HashMap::new(),
        card: Vec::new(),
        uploads: HashMap::new(),
        preroll: Vec::new(),
        preroll_releases: Vec::new(),
        heap_ranges: Vec::new(),
        // A point's pages repeat the run's card's token values (the card
        // ranges name them at one point only): left to this play's card, or
        // waits on them pass before its own card wrote them.
        value_targets: if sw.token_guard { first.value_targets.clone() } else { Vec::new() },
        sw,
        slots_ahead: std::mem::take(&mut first.slots_ahead),
        heap_ahead: std::mem::take(&mut first.heap_ahead),
        heap_data: false,
        ahead_now: false,
        snapshot: false,
        slot_heaps: Vec::new(),
        pending_subs: BTreeSet::new(),
        held_calls: Vec::new(),
        announced: HashMap::new(),
        list_calls: HashSet::new(),
        present_planes: first.present_planes.clone(),
        preroll_from: None,
        stop: None,
        extra_refs: HashMap::new(),
        value_waits: Vec::new(),
        preroll_signals: Vec::new(),
        fence_values: None,
        keep_card_writes: o.keep_card_writes,
        serial: o.serial,
        folder,
        objs: HashMap::new(),
        ranges: BTreeMap::new(),
        pending: HashMap::new(),
        in_call: HashMap::new(),
        sections: HashMap::new(),
        title: first.allocated.iter().chain(&first.pools).copied().collect(),
        heap_start: first.heap_start,
        res_size: HashMap::new(),
        heap_size: HashMap::new(),
        shader_cache: HashMap::new(),
        counts: Counts::default(),
        window: false,
        frame: 0,
        calls_played: 0,
        last_call: String::new(),
    };
    let mut pools_ok = 0;
    // Format 2 reserves them in order with the rest (notes `reserved`).
    for &(s, e) in first.pools.iter().filter(|_| !first.reserved_notes) {
        if xmem::player_pool(s as usize, (e - s) as usize, false) {
            pools_ok += 1;
            p.held.push((s, e));
        }
    }
    println!("title reservations held early: {guards}; resource memory held early: {} of {} low resources", held_early.0, held_early.1);
    println!(
        "first pass {:.1} s: {} pools ({pools_ok} reserved, {:.1} GiB), {} allocations, {} descriptor heap starts",
        t_first.as_secs_f64(),
        first.pools.len(),
        first.pools.iter().map(|p| p.1 - p.0).sum::<u64>() as f64 / (1u64 << 30) as f64,
        first.allocated.len(),
        p.heap_start.len()
    );
    // Frames before `a` are played too (their state is the next one's);
    // the play stops after `b`.
    let (lo, hi) = o.frames.unwrap_or((1, u32::MAX));
    let mut t_window = None;
    let mut reached_end = false;
    let mut last_report = Instant::now();
    let mut last_progress = Instant::now();
    let mut t_image = 0u128;
    let mut image_loaded = false;
    let mut open_lists: Option<Vec<(u64, u8, u64)>> = None;
    while let Some((_, r)) = rd.next() {
        let Ok(r) = r else {
            p.counts.memory_failures += 0;
            continue;
        };
        match r {
            Record::Call(c) => {
                if p.slots_ahead.contains_key(&c.seq) || p.heap_ahead.contains_key(&c.seq) {
                    // (What was handed over so far read first.)
                    p.wait_translated("before slots written ahead");
                    p.apply_slots_ahead(c.seq);
                }
                *p.in_call.entry(c.thread).or_default() += 1;
                if p.sw.poll_hold && p.holds_polls(&c) {
                    p.pending_subs.insert(c.seq);
                }
                p.pending.insert(c.seq, c);
            }
            Record::Return(r) => {
                let Some(c) = p.pending.remove(&r.seq) else { continue };
                if let Some(n) = p.in_call.get_mut(&c.thread) {
                    *n = n.saturating_sub(1);
                }
                // The pre-roll frame: kept until the window names the lists
                // to replay from it (R_OPEN).
                if c.flags & schema::FLAG_PREROLL != 0 {
                    p.preroll_from = Some(p.preroll_from.map_or(c.seq, |f| f.min(c.seq)));
                    p.preroll.push((c, r));
                    continue;
                }
                // The pre-roll's own view writes (unflagged journal calls):
                // the start image's slot table has every slot as the window
                // found it, and is written whole; these would leave older
                // views in slots the image has empty.
                if !p.sw.preroll_views
                    && !p.window
                    && p.preroll_from.is_some_and(|f| c.seq > f)
                    && p.methods.get(c.ix as usize).and_then(|e| e.1).is_some_and(|m| {
                        m.family == "device" && matches!(m.slot, 17..=24 | 61 | 70 | 71)
                    })
                {
                    p.counts.preroll_views_left += 1;
                    continue;
                }
                // Releases during the pre-roll wait for its lists' replay:
                // in the run those lists named the objects before they went.
                if std::env::var_os("TPLAY_NO_DEFER").is_none() && p.preroll.first().is_some_and(|f| c.seq > f.0.seq)
                    && p.methods.get(c.ix as usize).and_then(|e| e.1).is_some_and(|m| m.name == "Release")
                {
                    // Its object now: the recorded pointer may name a new
                    // object by the time the release is played.
                    let now = p.obj(c.args.first().copied().unwrap_or(0)).unwrap_or(0);
                    p.preroll_releases.push((c, r, now));
                    continue;
                }
                p.returned(c, r);
            }
            Record::Note(n) => p.note(n.thread, n.kind, [n.a, n.b, n.c, n.d]),
            Record::Image(i) => {
                let t = Instant::now();
                p.load_image(i.window)?;
                t_image = t.elapsed().as_millis();
                image_loaded = true;
                if let Some(lists) = open_lists.take() {
                    p.replay_preroll(&lists);
                }
            }
            Record::Writes(ref w) => {
                let seq = w.call_seq;
                p.before.entry(seq).or_default().push(r);
            }
            Record::Open(ref open) => {
                // After the start image (whichever comes first in the
                // capture): the core copies a list call's target views at
                // the call and reads its tables when it translates, and the
                // slots the open lists name are the image's. Before it, the
                // heaps are empty and the lists draw nothing.
                // TPLAY_OPEN_BEFORE_IMAGE: at once, as the player did.
                if image_loaded || p.sw.open_before_image {
                    let lists = open.lists.clone();
                    p.replay_preroll(&lists);
                } else {
                    open_lists = Some(open.lists.clone());
                }
            }
            Record::Uploads(ref u) => {
                let seq = u.call_seq;
                p.before.entry(seq).or_default().push(r);
            }
            Record::CardWrote(ref cw) => {
                let seq = cw.call_seq;
                p.before.entry(seq).or_default().push(r);
            }
            Record::Slots(ref sl) => {
                let seq = sl.call_seq;
                p.before.entry(seq).or_default().push(r);
            }
            Record::HeapData(ref d) => {
                let seq = d.call_seq;
                p.before.entry(seq).or_default().push(r);
            }
            Record::Mark(read::Mark { kind, window, .. }) => match kind {
                MARK_START if !p.window => {
                    println!(
                        "window {window} starts after {:.1} s: {} calls played, {} objects live",
                        t0.elapsed().as_secs_f64(),
                        p.calls_played,
                        p.objs.len()
                    );
                    if o.journal_only {
                        reached_end = true;
                        break;
                    }
                    p.window = true;
                    t_window = Some(Instant::now());
                }
                MARK_PRESENT if p.window => {
                    p.frame += 1;
                    if p.frame >= hi {
                        reached_end = true;
                        break;
                    }
                }
                MARK_END if p.window => {
                    reached_end = true;
                    break;
                }
                _ => {}
            },
            _ => {}
        }
        if let Some(why) = &p.stop {
            println!("the play is ended here: {why}");
            break;
        }
        // (Also after every point: a play that loses the card leaves its
        // counters as of the last submission.)
        if last_progress.elapsed().as_secs() >= 5 || std::mem::take(&mut p.snapshot) {
            last_progress = Instant::now();
            if let Some(out) = &o.out {
                let mut text = String::from("# in progress (the play has not ended)\n");
                text.push_str(&summary(&p, &o, (lo, hi), false, t_image, t0.elapsed(), t_first, t_window.map_or(0, |t| t.elapsed().as_millis()), ""));
                let _ = std::fs::write(out.join("play.txt"), text);
            }
        }
        if last_report.elapsed().as_secs() >= 30 {
            last_report = Instant::now();
            println!(
                "... {:.0} s: {:.1} of {:.1} GB read, {} calls played",
                t0.elapsed().as_secs_f64(),
                rd.pos as f64 / 1e9,
                rd.total_bytes as f64 / 1e9,
                p.calls_played
            );
        }
    }
    // Held fence calls whose submission never returned in what was played.
    p.counts.polls_held.2 = p.held_calls.len() as u64;
    // TPLAY_HOLD=<s>: stay that long after the last call (to see whether
    // the card is still at work on what the play gave it).
    if let Some(h) = std::env::var("TPLAY_HOLD").ok().and_then(|v| v.parse::<u64>().ok()) {
        println!("holding {h} s after the last call");
        p.unmet_value_waits("at the end");
        std::thread::sleep(std::time::Duration::from_secs(h));
        println!("held {h} s: the card {}", if victory_hle::settle() { "is idle" } else { "is not idle" });
    }
    // Let the core finish what it was given: every present played read
    // back (the core presents from its own thread).
    let presents_played = p.counts.played.get("queue.30 PresentX").copied().unwrap_or(0) as u32;
    let wait_from = Instant::now();
    while SINK.lock().unwrap().as_ref().map_or(0, |s| s.n) < presents_played && wait_from.elapsed().as_secs() < 60 {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    let t_play = t0.elapsed();
    let mut targets = String::new();
    if o.targets {
        let mut all: Vec<(u32, u32, u32, u64, u64)> = p.objs.values().filter_map(|&new| victory_hle::card_texture_stats(new as usize)).collect();
        all.sort_by(|a, b| (u64::from(b.1) * u64::from(b.2)).cmp(&(u64::from(a.1) * u64::from(a.2))));
        let empty = all.iter().filter(|t| t.3 == 0).count();
        let _ = writeln!(targets, "card-written textures\t{} ({empty} all zero); the 40 largest: format w x h, % of bytes not zero", all.len());
        for t in all.iter().take(40) {
            let _ = writeln!(targets, "  {:3} {:5} x {:5}  {:6.2} %", t.0, t.1, t.2, 100.0 * t.3 as f64 / t.4.max(1) as f64);
        }
    }
    let s = summary(&p, &o, (lo, hi), reached_end, t_image, t_play, t_first, t_window.map_or(0, |t| t.elapsed().as_millis()), &targets);
    print!("{s}");
    if let Some(out) = &o.out {
        std::fs::write(out.join("play.txt"), &s)?;
    }
    // The new core: let its pipeline workers finish what the play queued,
    // log the pipelines line and save the library (the old core's runs keep
    // their cache folder as it was).
    #[cfg(feature = "core-new")]
    {
        PLAY_OVER.store(true, std::sync::atomic::Ordering::Relaxed);
        let drain = Instant::now();
        victory_hle::gpu::pipeline::save_pipeline_cache();
        println!("pipeline library saved after {:.1} s of draining", drain.elapsed().as_secs_f64());
    }
    if p.pending.len() > 64 {
        bail!("{} calls without a return", p.pending.len());
    }
    // A fence wait given up or a translator wait at its cap: the play was
    // not the title's order to its end.
    Ok(reached_end
        && p.counts.errors.values().sum::<u64>() == 0
        && p.counts.fence_timeouts == 0
        && p.counts.xlat_waits.2 == 0)
}
