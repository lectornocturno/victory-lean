//! `VICTORY_MEMORY_COUNT=1` (diagnostics builds): what is alive of the card
//! memory our code makes and no other counter names, by kind and by where
//! it lies, for one more line beside the memory summary.
//!
//! Each object counted carries a small COM object of ours as private data
//! (`SetPrivateDataInterface`): the D3D12 object releases it when it goes,
//! and its release takes the bytes off. So what holds the object (a list, a
//! pool, a clone kept until a reset) does not matter. A buffer made by one
//! of the host's makers (`uav_buffer`, `upload_buffer`, `mapped_card_buffer`)
//! is counted under that maker's "other" kind; a caller that knows more
//! calls [`tag`] again, which replaces the private data (the first notice is
//! released, its kind loses the bytes) and counts it under its own kind.
//!
//! With the switch off nothing is made and nothing is counted: every entry
//! point returns after one load of a flag set once.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::ID3D12Object;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Where a kind lies: the card's own memory (`D3D12_HEAP_TYPE_DEFAULT`),
/// upload memory, or card memory the processor maps (`GPU_UPLOAD`, and
/// shader-visible view heaps, which vkd3d-proton puts in device-local
/// host-visible memory).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    Card,
    Upload,
    Mapped,
}

/// What is counted. Each has a name for the line and a place.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Kind {
    /// Clamped indirect arguments, one buffer per host list (host.rs `indirect_scratch`).
    IndirectScratch,
    /// Batched clamps' places, kept by each host list (host.rs `batch_place`).
    BatchPlace,
    /// Bytes between copies in place, for one recording (host/place.rs `between`).
    PlaceBetween,
    /// The card-steps lists' buffers, 4 MiB per pooled list (host/card_steps.rs `own_list`).
    CardSteps,
    /// Alias copies between textures of other formats (texture.rs).
    AliasCopy,
    /// The buffer a stencil plane and its twin are copied through (resource.rs `twin_texture`).
    StencilThrough,
    /// Hashes of title buffers' pieces on the card (host.rs `card_before`).
    CardHashes,
    /// The indirect budget's words, one per host list (host.rs `make_card_budget`).
    IndirectBudget,
    /// Card copies of title buffers and of windows (shadow.rs; also in the
    /// shadow's own card counters, not in the memory summary).
    TitleCopies,
    /// Every other `uav_buffer`.
    OtherCard,
    /// Submission send memory in upload memory (host/send.rs).
    SendUpload,
    /// Lists' scratch chunks (host.rs; also in the "list scratch" figure).
    ListScratch,
    /// Every other `upload_buffer` (staging, pool staging blocks, lists'
    /// other uploads, ...).
    OtherUpload,
    /// Submission send memory in mapped card memory (host/send.rs).
    SendMapped,
    /// Card copies of windows the processor maps (shadow.rs).
    TitleCopiesMapped,
    /// Every other `mapped_card_buffer`.
    OtherMapped,
    /// Shader-visible view and sampler heaps (descriptor/host.rs
    /// `HostHeap::new`): slots times the host's slot size.
    ViewHeaps,
}

const KINDS: usize = Kind::ViewHeaps as usize + 1;

const NAMES: [(&str, Place); KINDS] = [
    ("indirect scratch", Place::Card),
    ("batch places", Place::Card),
    ("place between", Place::Card),
    ("card steps", Place::Card),
    ("alias copies", Place::Card),
    ("stencil through", Place::Card),
    ("card hashes", Place::Card),
    ("indirect budget", Place::Card),
    ("title buffer copies", Place::Card),
    ("other card buffers", Place::Card),
    ("send", Place::Upload),
    ("list scratch", Place::Upload),
    ("other upload", Place::Upload),
    ("send", Place::Mapped),
    ("title window copies", Place::Mapped),
    ("other mapped", Place::Mapped),
    ("view heaps", Place::Mapped),
];

/// Per kind: objects and bytes alive, and the most of each seen.
struct Counter {
    count: AtomicU64,
    bytes: AtomicU64,
    most_count: AtomicU64,
    most_bytes: AtomicU64,
}

static COUNTERS: [Counter; KINDS] = [const {
    Counter {
        count: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
        most_count: AtomicU64::new(0),
        most_bytes: AtomicU64::new(0),
    }
}; KINDS];

/// Command allocators alive (counted where the host makes them), their
/// resets since the start, host-list resets since the start, and the
/// period number (one per memory line).
static ALLOCATORS: AtomicU64 = AtomicU64::new(0);
static ALLOCATORS_MOST: AtomicU64 = AtomicU64::new(0);
static ALLOCATOR_RESETS: AtomicU64 = AtomicU64::new(0);
static LIST_RESETS: AtomicU64 = AtomicU64::new(0);
static LISTS_RESET_IN_PERIOD: AtomicU64 = AtomicU64::new(0);
static PERIOD: AtomicU64 = AtomicU64::new(1);

/// The swap chain's buffers (an estimate: buffers times width times height
/// times 4 bytes; the Vulkan swap chain's own images are not in it).
static SWAP_CHAIN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// `VICTORY_MEMORY_COUNT=1`, in diagnostics builds.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        cfg!(feature = "diagnostics") && !cfg!(test) && std::env::var("VICTORY_MEMORY_COUNT").is_ok_and(|v| v.trim() == "1")
    })
}

fn add(kind: usize, bytes: u64) {
    let c = &COUNTERS[kind];
    let n = c.count.fetch_add(1, Ordering::Relaxed) + 1;
    c.most_count.fetch_max(n, Ordering::Relaxed);
    let b = c.bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
    c.most_bytes.fetch_max(b, Ordering::Relaxed);
}

fn sub(kind: usize, bytes: u64) {
    let c = &COUNTERS[kind];
    c.count.fetch_sub(1, Ordering::Relaxed);
    c.bytes.fetch_sub(bytes, Ordering::Relaxed);
}

/// What a notice takes off when it goes: a kind's bytes, or (kind
/// `usize::MAX`) one command allocator.
#[repr(C)]
struct Notice {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    kind: usize,
    bytes: u64,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}
static NOTICE: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

const ALLOCATOR: usize = usize::MAX;
/// A host texture's notice ([`host_texture_made`]), under a key of its own.
const HOST_TEXTURE: usize = usize::MAX - 1;

/// Host textures alive as D3D12 objects (count, bytes): their notice goes
/// with the object's last reference, which may be after our record of it
/// (`resource.rs` `HostTexture`) has been dropped.
static HOST_ALIVE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    HRESULT(0x8000_4002_u32 as i32)
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Notice>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Notice>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Notice>());
            if gone.kind == ALLOCATOR {
                ALLOCATORS.fetch_sub(1, Ordering::Relaxed);
            } else if gone.kind == HOST_TEXTURE {
                HOST_ALIVE[0].fetch_sub(1, Ordering::Relaxed);
                HOST_ALIVE[1].fetch_sub(gone.bytes, Ordering::Relaxed);
            } else {
                sub(gone.kind, gone.bytes);
            }
        }
        left
    }
}

/// One key for every notice: a second [`tag`] replaces the first.
const KEY: GUID = GUID::from_u128(0x6b1f3c2e_47d9_4a8e_b05c_d2e19a7c3f41);

fn watch(object: &ID3D12Object, kind: usize, bytes: u64) {
    watch_under(object, kind, bytes, &KEY);
}

fn watch_under(object: &ID3D12Object, kind: usize, bytes: u64, key: &GUID) {
    if kind == ALLOCATOR {
        let n = ALLOCATORS.fetch_add(1, Ordering::Relaxed) + 1;
        ALLOCATORS_MOST.fetch_max(n, Ordering::Relaxed);
    } else if kind == HOST_TEXTURE {
        HOST_ALIVE[0].fetch_add(1, Ordering::Relaxed);
        HOST_ALIVE[1].fetch_add(bytes, Ordering::Relaxed);
    } else {
        add(kind, bytes);
    }
    let notice = Box::into_raw(Box::new(Notice { methods: &NOTICE.0, references: AtomicU32::new(1), kind, bytes }));
    // SAFETY: a COM object of ours with one reference, which this drops; the
    // object takes its own (and releases an earlier notice under the key).
    unsafe {
        let notice = IUnknown::from_raw(notice.cast());
        if object.SetPrivateDataInterface(key, &notice).is_err() {
            // Not held: count it as gone again.
            drop(notice);
            if kind == ALLOCATOR {
                ALLOCATORS.fetch_sub(1, Ordering::Relaxed);
            } else if kind == HOST_TEXTURE {
                HOST_ALIVE[0].fetch_sub(1, Ordering::Relaxed);
                HOST_ALIVE[1].fetch_sub(bytes, Ordering::Relaxed);
            } else {
                sub(kind, bytes);
            }
        }
    }
}

/// `object` (a resource or heap of `bytes`) is counted as `kind` while it
/// lives; counted before under another kind, it leaves that one.
pub(crate) fn tag(object: &impl Interface, kind: Kind, bytes: u64) {
    if !on() {
        return;
    }
    if let Ok(object) = object.cast::<ID3D12Object>() {
        watch(&object, kind as usize, bytes);
    }
}

/// A host texture of `bytes` was made (`resource.rs` `HostTexture`): counted
/// while the D3D12 object lives (a key of its own, so a [`tag`] does not
/// replace it).
pub(crate) fn host_texture_made(object: &impl Interface, bytes: u64) {
    const HOST_KEY: GUID = GUID::from_u128(0x2d8a61f4_93c7_4e05_8b1a_5c7e0f9d2a63);
    if !on() {
        return;
    }
    if let Ok(object) = object.cast::<ID3D12Object>() {
        watch_under(&object, HOST_TEXTURE, bytes, &HOST_KEY);
    }
}

/// A command allocator the host made: counted while it lives.
pub(crate) fn allocator(object: &impl Interface) {
    if !on() {
        return;
    }
    if let Ok(object) = object.cast::<ID3D12Object>() {
        watch(&object, ALLOCATOR, 0);
    }
}

/// A command allocator of the host's was reset.
pub(crate) fn allocator_reset() {
    if on() {
        ALLOCATOR_RESETS.fetch_add(1, Ordering::Relaxed);
    }
}

/// A host list was reset; `last` is the list's own record of the period it
/// was last reset in (for the lists reset in this period, each once).
pub(crate) fn list_reset(last: &AtomicU64) {
    if !on() {
        return;
    }
    LIST_RESETS.fetch_add(1, Ordering::Relaxed);
    let period = PERIOD.load(Ordering::Relaxed);
    if last.swap(period, Ordering::Relaxed) != period {
        LISTS_RESET_IN_PERIOD.fetch_add(1, Ordering::Relaxed);
    }
}

/// The swap chain's buffers now: `buffers` of `width` by `height`.
pub(crate) fn swap_chain(buffers: u32, width: u32, height: u32) {
    if on() {
        SWAP_CHAIN[0].store(u64::from(buffers), Ordering::Relaxed);
        SWAP_CHAIN[1].store(u64::from(buffers) * u64::from(width) * u64::from(height) * 4, Ordering::Relaxed);
    }
}

/// The lines for the memory summary (`None` with the switch off): what is
/// counted here, by place, and the card's own memory summed over every
/// counter of ours. `lists` are host lists alive and never reset; `old`
/// the card figures counted elsewhere: host textures, free room in texture
/// blocks, tile heaps.
#[cfg(feature = "diagnostics")]
pub(crate) fn lines(lists: [u64; 2], old: [u64; 3]) -> Option<[String; 2]> {
    use std::fmt::Write;
    if !on() {
        return None;
    }
    let mb = |v: u64| v as f64 / (1 << 20) as f64;
    let mut sums = [0u64; 3];
    let mut out = String::new();
    for place in [Place::Card, Place::Upload, Place::Mapped] {
        let label = match place {
            Place::Card => "card",
            Place::Upload => "upload",
            Place::Mapped => "card mapped",
        };
        let _ = write!(out, "{label}:");
        for (i, (name, p)) in NAMES.iter().enumerate() {
            if *p != place {
                continue;
            }
            let c = &COUNTERS[i];
            let bytes = c.bytes.load(Ordering::Relaxed);
            sums[place as usize] += bytes;
            let _ = write!(
                out,
                " {name} {} {:.0} MB (most {} {:.0} MB);",
                c.count.load(Ordering::Relaxed),
                mb(bytes),
                c.most_count.load(Ordering::Relaxed),
                mb(c.most_bytes.load(Ordering::Relaxed)),
            );
        }
        if place == Place::Card {
            let swap = [0, 1].map(|i| SWAP_CHAIN[i].load(Ordering::Relaxed));
            sums[0] += swap[1];
            let _ = write!(out, " swap chain {} {:.0} MB (estimate); tile heaps {:.0} MB;", swap[0], mb(swap[1]), mb(old[2]));
        }
        let _ = write!(out, " sum {:.0} MB. ", mb(sums[place as usize]));
    }
    let first = format!(
        "memory count (VICTORY_MEMORY_COUNT=1): {out}command allocators {} alive (most {}), {} resets since the start; \
         host lists {} alive, {} never reset, {} reset in this period ({} resets since the start)",
        ALLOCATORS.load(Ordering::Relaxed),
        ALLOCATORS_MOST.load(Ordering::Relaxed),
        ALLOCATOR_RESETS.load(Ordering::Relaxed),
        lists[0],
        lists[1],
        LISTS_RESET_IN_PERIOD.swap(0, Ordering::Relaxed),
        LIST_RESETS.load(Ordering::Relaxed),
    );
    PERIOD.fetch_add(1, Ordering::Relaxed);
    let card = sums[0] + old[0] + old[1] + old[2];
    let second = format!(
        "memory count, the card's own memory by our counters: {:.0} MB = host textures {:.0} MB + free room in texture blocks {:.0} MB \
         + tile heaps {:.0} MB + the card kinds above {:.0} MB (compare with vkd3d's device-local type total from log_memory_budget); \
         card mapped by our counters {:.0} MB, upload {:.0} MB",
        mb(card),
        mb(old[0]),
        mb(old[1]),
        mb(old[2]),
        mb(sums[0]),
        mb(sums[2]),
        mb(sums[1]),
    );
    Some([first, second])
}

// ---------------------------------------------------------------------------
// The working set, churn and blank texture slots (the same switch). Every
// entry point returns after the switch's flag with it off; with it on, the
// paths textures and slots take add atomics only (the sizes table below is
// touched where host textures are made and dropped, not per use).

fn frame() -> u64 {
    crate::frame::current()
}

/// A figure per frame and the most of it in one frame of the period.
struct PerFrame {
    frame: AtomicU64,
    now: [AtomicU64; 2],
    most: [AtomicU64; 2],
}

impl PerFrame {
    const fn new() -> PerFrame {
        PerFrame {
            frame: AtomicU64::new(u64::MAX),
            now: [const { AtomicU64::new(0) }; 2],
            most: [const { AtomicU64::new(0) }; 2],
        }
    }

    /// `count` things of `bytes` more in this frame. (At a frame's turn two
    /// threads may each start it: the most is then a little low.)
    fn add(&self, count: u64, bytes: u64) {
        let f = frame();
        if self.frame.load(Ordering::Relaxed) != f && self.frame.swap(f, Ordering::Relaxed) != f {
            self.now[0].store(0, Ordering::Relaxed);
            self.now[1].store(0, Ordering::Relaxed);
        }
        for (i, v) in [count, bytes].into_iter().enumerate() {
            let n = self.now[i].fetch_add(v, Ordering::Relaxed) + v;
            self.most[i].fetch_max(n, Ordering::Relaxed);
        }
    }

    /// The most in one frame (count, bytes), each on its own, since the last take.
    fn take(&self) -> [u64; 2] {
        [0, 1].map(|i| self.most[i].swap(0, Ordering::Relaxed))
    }
}

/// Count and bytes, taken per period.
struct Pair([AtomicU64; 2]);

impl Pair {
    const fn new() -> Pair {
        Pair([const { AtomicU64::new(0) }; 2])
    }
    fn add(&self, bytes: u64) {
        self.0[0].fetch_add(1, Ordering::Relaxed);
        self.0[1].fetch_add(bytes, Ordering::Relaxed);
    }
    fn take(&self) -> [u64; 2] {
        [0, 1].map(|i| self.0[i].swap(0, Ordering::Relaxed))
    }
}

/// The period, as [`crate::host::moment`]'s tenths of a second: what was
/// last used from then on was used in this period.
static PERIOD_FROM: AtomicU64 = AtomicU64::new(0);

/// When the period began (ms), for its length on the line.
static PERIOD_MS: AtomicU64 = AtomicU64::new(0);

/// The period's number ([`PERIOD`]): a texture counted once per period
/// keeps the number it was last counted in.
pub(crate) fn period() -> u64 {
    PERIOD.load(Ordering::Relaxed)
}

/// Host copies used in one frame, title-filled (0) and the others (1).
static FRAME_USE: [PerFrame; 2] = [const { PerFrame::new() }; 2];

/// A title texture's host copy of `bytes` was asked for for the first time in
/// this frame (`resource.rs` `hosted`); `filled`: a texture the title fills.
pub(crate) fn frame_use(filled: bool, bytes: u64) {
    if on() {
        FRAME_USE[usize::from(!filled)].add(1, bytes);
    }
}

/// Why a texture wanted has no card copy.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Want {
    /// The host refused to make it (or did before): never tried again.
    CannotMake,
    /// The texture pass found the card at its room line and made none.
    Room,
    /// The texture pass found none of its title memory mapped.
    Away,
    /// The texture pass found it partly mapped, no more than before.
    Partly,
}

const WANTS: usize = 4;

/// By reason, by history (never had a copy, had one let go, no texture
/// object yet: a placed view of memory the title never used otherwise),
/// count and bytes of distinct textures (those without an object: per slot).
static WANTED: [[Pair; 3]; WANTS] = [const { [const { Pair::new() }; 3] }; WANTS];
/// Slots behind them, by reason (a slot looked at twice counts twice).
static WANTED_SLOTS: [AtomicU64; WANTS] = [const { AtomicU64::new(0) }; WANTS];
/// Due slots the texture pass did not reach before it stopped.
static NOT_REACHED: AtomicU64 = AtomicU64::new(0);

/// A texture of `bytes` wanted without a card copy, for `why`; `history`
/// 0 never had one, 1 had one let go, 2 has no object yet; `first`: the
/// first time it is counted in this period (the caller keeps that).
pub(crate) fn wanted(why: Want, history: u8, bytes: u64, first: bool) {
    if !on() {
        return;
    }
    WANTED_SLOTS[why as usize].fetch_add(1, Ordering::Relaxed);
    if first {
        WANTED[why as usize][usize::from(history.min(2))].add(bytes);
    }
}

/// `n` due slots the texture pass did not reach.
pub(crate) fn not_reached(n: u64) {
    if on() && n > 0 {
        NOT_REACHED.fetch_add(n, Ordering::Relaxed);
    }
}

/// Copies let go, and made again after: within 5 s, 5 to 30 s, later.
static LET_GO: Pair = Pair::new();
static MADE_AGAIN: [Pair; 3] = [const { Pair::new() }; 3];

/// A host copy of `bytes` was let go as idle.
pub(crate) fn let_go(bytes: u64) {
    if on() {
        LET_GO.add(bytes);
        SWEPT_ALIVE[0].fetch_add(1, Ordering::Relaxed);
        SWEPT_ALIVE[1].fetch_add(bytes, Ordering::Relaxed);
    }
}

/// A host copy of `bytes` was made again, `ms` after its last one was let go.
pub(crate) fn made_again(ms: u64, bytes: u64) {
    if on() {
        MADE_AGAIN[match ms {
            0..5000 => 0,
            5000..30000 => 1,
            _ => 2,
        }]
        .add(bytes);
    }
}

/// A texture slot's kind, by the title's view dimension.
pub(crate) fn slot_kind(dimension: u32) -> usize {
    match dimension {
        4 => 0,
        5 => 1,
        9 | 10 => 2,
        8 => 3,
        _ => 4,
    }
}

/// Why a texture slot shows the gray stand-in or a null view.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Blank {
    /// Written with a view of a texture that has no card copy yet: null until it is made.
    NotMade,
    /// The show-after stand-in until the upload of what it shows has run
    /// (gray for 2D and 2D arrays, null for the others).
    ShowAfter,
    /// Looked at by the texture pass while null, and refused for room (not a write: the slot stays null).
    Room,
    /// Its texture's memory unmapped for longer than the wait: made null.
    StreamedOut,
    /// A view of other memory in the same place was written: made null.
    Stale,
    /// The host could not make the view (its texture refused): null.
    CannotMake,
}

const BLANKS: usize = 6;
const BLANK_NAMES: [&str; BLANKS] =
    ["not made yet", "show-after pending", "refused for room (left null)", "streamed out", "stale", "cannot be made"];

static BLANK: [[AtomicU64; 5]; BLANKS] = [const { [const { AtomicU64::new(0) }; 5] }; BLANKS];
static BLANK_FRAME: PerFrame = PerFrame::new();

/// A texture slot of title view dimension `dimension` shows null or the
/// stand-in, for `why`.
pub(crate) fn blank(why: Blank, dimension: u32) {
    if on() {
        BLANK[why as usize][slot_kind(dimension)].fetch_add(1, Ordering::Relaxed);
        BLANK_FRAME.add(1, 0);
    }
}

/// The gray stand-in's resource (its address), once made, and the slots
/// that hold it now.
static GRAY: AtomicU64 = AtomicU64::new(0);
static GRAY_NOW: AtomicU64 = AtomicU64::new(0);
static GRAY_MOST: AtomicU64 = AtomicU64::new(0);

/// The gray stand-in is the resource at `raw`.
pub(crate) fn gray_is(raw: usize) {
    GRAY.store(raw as u64, Ordering::Relaxed);
}

/// A slot that held the resource at `old` holds the one at `new` (0: none).
pub(crate) fn slot_holds(old: usize, new: usize) {
    if !on() {
        return;
    }
    let gray = GRAY.load(Ordering::Relaxed) as usize;
    if gray == 0 || old == new {
        return;
    }
    if new == gray {
        let n = GRAY_NOW.fetch_add(1, Ordering::Relaxed) + 1;
        GRAY_MOST.fetch_max(n, Ordering::Relaxed);
    } else if old == gray {
        GRAY_NOW.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Host textures' bytes by their resource's address, for what slots hold.
static SIZES: std::sync::Mutex<Option<std::collections::HashMap<usize, u64>>> = std::sync::Mutex::new(None);

/// A host texture of `bytes` (0: made level by level) at `raw` was made.
pub(crate) fn texture_made(raw: usize, bytes: u64) {
    if on() {
        SIZES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(raw, bytes);
    }
}

/// The host texture at `raw` was dropped.
pub(crate) fn texture_dropped(raw: usize) {
    if on()
        && let Some(sizes) = SIZES.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
    {
        sizes.remove(&raw);
    }
}

/// What the view heap's slots hold, as of the last walk: distinct
/// resources, their bytes, those of unknown size (not a host texture of
/// ours, or one dropped while a slot holds it), slots holding one, the
/// walk's ms, when it ended (ms), and slots walked.
static HELD: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
static WALKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Walks the slots of the largest view heap on a thread of its own (no
/// more than one at a time): each slot's resource under that slot's lock.
fn walk_slots() {
    if WALKING.swap(true, Ordering::Relaxed) {
        return;
    }
    let spawned = std::thread::Builder::new().name("victory-memcount-slots".into()).spawn(|| {
        let began = crate::host::now_ms();
        let held = crate::descriptor::with_view_heap(|heap| heap.held_resources());
        if let Some((set, slots, walked)) = held {
            let (mut bytes, mut unknown) = (0u64, 0u64);
            {
                let sizes = SIZES.lock().unwrap_or_else(|e| e.into_inner());
                for raw in &set {
                    match sizes.as_ref().and_then(|s| s.get(raw)) {
                        Some(&b) => bytes += b,
                        None => unknown += 1,
                    }
                }
            }
            let now = crate::host::now_ms();
            for (i, v) in [set.len() as u64, bytes, unknown, slots, now - began, now, walked].into_iter().enumerate() {
                HELD[i].store(v, Ordering::Relaxed);
            }
        }
        WALKING.store(false, Ordering::Relaxed);
    });
    if spawned.is_err() {
        WALKING.store(false, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Lateness of texture slots (the same switch): from the first moment a slot
// the title wrote with a view of a texture it fills is found showing nothing
// (null, or the gray stand-in) for want of a card copy, to the moment the
// slot holds a texture again (`HostHeap::keep`: after show-after's flip when
// that applies). One word per title slot of the view heap
// (`HostHeap::memwait`), made only with the switch on.

/// What a slot's wait was last spent on.
#[derive(Clone, Copy)]
#[repr(u64)]
pub(crate) enum WaitWhy {
    /// Written, not yet looked at by the texture pass (not due yet, not
    /// reached, or past the pass's slot cap).
    Pass = 0,
    /// The texture pass found its memory not mapped.
    Away = 1,
    /// The texture pass found the card at its room line.
    Room = 2,
    /// Its copy is made and uploaded; the slot shows it when that
    /// submission has finished (show-after).
    Upload = 3,
}

const WAIT_WHYS: usize = 4;
const WAIT_WHY_NAMES: [&str; WAIT_WHYS] = [
    "waiting for the texture pass",
    "memory not mapped",
    "refused for room",
    "upload pending (show-after)",
];
const PRESENT: u64 = 1 << 63;

/// Slots that got a texture again in the period: count and bytes (of the
/// host copy they hold, when it is one of ours), by frames and by ms, by
/// what the wait was last spent on (with its ms summed), by history.
static DONE: Pair = Pair::new();
static DONE_FRAMES: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
static DONE_MS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
static DONE_WHY: [Pair; WAIT_WHYS] = [const { Pair::new() }; WAIT_WHYS];
static DONE_WHY_MS: [AtomicU64; WAIT_WHYS] = [const { AtomicU64::new(0) }; WAIT_WHYS];
static DONE_HISTORY: [Pair; 3] = [const { Pair::new() }; 3];
/// Waits ended by the title (the slot written with a view that is not of a
/// texture it fills, or released).
static WAIT_DROPPED: AtomicU64 = AtomicU64::new(0);

/// Slot word `cell` shows nothing for want of a card copy, for `why`; a
/// wait begins (`history`: 0 never had a copy, 1 had one let go, 2 no
/// texture object yet), or the one under way now says `why`.
pub(crate) fn wait_start(cell: &AtomicU64, why: WaitWhy, history: u8) {
    if !on() {
        return;
    }
    let mut v = cell.load(Ordering::Relaxed);
    loop {
        let new = if v & PRESENT == 0 {
            PRESENT
                | u64::from(history.min(2)) << 60
                | (why as u64) << 56
                | (frame() & 0xff_ffff) << 32
                | (crate::host::now_ms() & 0xffff_ffff)
        } else {
            (v & !(0xf << 56)) | (why as u64) << 56
        };
        if new == v {
            return;
        }
        match cell.compare_exchange_weak(v, new, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return,
            Err(now) => v = now,
        }
    }
}

/// The slot of word `cell` holds the resource at `raw` now: a wait under
/// way ends (not for the gray stand-in).
pub(crate) fn wait_end(cell: &AtomicU64, raw: usize) {
    if !on() || cell.load(Ordering::Relaxed) == 0 || raw == GRAY.load(Ordering::Relaxed) as usize {
        return;
    }
    let v = cell.swap(0, Ordering::Relaxed);
    if v & PRESENT == 0 {
        return;
    }
    let ms = (crate::host::now_ms() as u32).wrapping_sub(v as u32) as u64;
    let frames = (frame() & 0xff_ffff).wrapping_sub((v >> 32) & 0xff_ffff) & 0xff_ffff;
    let why = ((v >> 56) & 0xf) as usize;
    let history = ((v >> 60) & 0x3) as usize;
    let bytes = SIZES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|s| s.get(&raw).copied())
        .unwrap_or(0);
    DONE.add(bytes);
    let f = match frames {
        0..2 => 0,
        2..8 => 1,
        8..30 => 2,
        30..120 => 3,
        _ => 4,
    };
    let m = match ms {
        0..100 => 0,
        100..500 => 1,
        500..2000 => 2,
        2000..8000 => 3,
        _ => 4,
    };
    DONE_FRAMES[f].fetch_add(1, Ordering::Relaxed);
    DONE_MS[m].fetch_add(1, Ordering::Relaxed);
    if let Some(p) = DONE_WHY.get(why) {
        p.add(bytes);
        DONE_WHY_MS[why].fetch_add(ms, Ordering::Relaxed);
    }
    if let Some(p) = DONE_HISTORY.get(history) {
        p.add(bytes);
    }
}

/// The title wrote the slot of word `cell` with a view that is not of a
/// texture it fills (or released it): a wait under way is dropped.
pub(crate) fn wait_clear(cell: &AtomicU64) {
    if on() && cell.load(Ordering::Relaxed) != 0 && cell.swap(0, Ordering::Relaxed) & PRESENT != 0 {
        WAIT_DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Waits under way in `cells`: how many, by what they were last spent on,
/// and the oldest (ms, frames).
pub(crate) fn wait_walk(cells: &[AtomicU64]) -> ([u64; WAIT_WHYS], u64, u64) {
    let (now, f) = (crate::host::now_ms() as u32, frame() & 0xff_ffff);
    let (mut by, mut oldest, mut oldest_frames) = ([0u64; WAIT_WHYS], 0u64, 0u64);
    for c in cells {
        let v = c.load(Ordering::Relaxed);
        if v & PRESENT == 0 {
            continue;
        }
        by[((v >> 56) & 0x3) as usize] += 1;
        oldest = oldest.max(now.wrapping_sub(v as u32) as u64);
        oldest_frames = oldest_frames.max(f.wrapping_sub((v >> 32) & 0xff_ffff) & 0xff_ffff);
    }
    (by, oldest, oldest_frames)
}

/// Whether slot stamp `cell` is stamped for the first time in this period.
pub(crate) fn first_in_period(cell: &std::sync::atomic::AtomicU32) -> bool {
    let p = PERIOD.load(Ordering::Relaxed) as u32;
    cell.swap(p, Ordering::Relaxed) != p
}

/// Why a texture pass stopped.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Stop {
    /// Its bytes for the frame were spent.
    Bytes,
    /// Its time (`VICTORY_TEXTURE_STAGE_MS`, 250 ms; three times that in a backlog).
    Time,
    /// The commit reserve turned it away (`residency::admit_texture_pass`).
    Reserve,
    /// An upload or its staging was refused or deferred.
    Upload,
    /// Too many slots refused for room in one pass (1,024; 256 without
    /// `VICTORY_FULL_CARD_PASS`).
    RefusalCap,
    /// It went through every slot it was handed, and more were due than it
    /// is handed (4,096 a pass).
    SlotCap,
    /// It went through every slot that was due.
    Nothing,
}

const STOPS: usize = 7;
const STOP_NAMES: [&str; STOPS] = [
    "byte budget",
    "time limit",
    "commit reserve",
    "upload or staging refused",
    "refusal cap",
    "all handed, more due than the slot cap",
    "nothing left",
];
static STOPPED: [AtomicU64; STOPS] = [const { AtomicU64::new(0) }; STOPS];
/// The most slots due beyond what one pass is handed, in the period.
static BEYOND_CAP: AtomicU64 = AtomicU64::new(0);

/// A texture pass ended for `why`, with `beyond` due slots it was not handed.
pub(crate) fn pass_stopped(why: Stop, beyond: u64) {
    if on() {
        STOPPED[why as usize].fetch_add(1, Ordering::Relaxed);
        BEYOND_CAP.fetch_max(beyond, Ordering::Relaxed);
    }
}

/// Host copies let go by the sweep whose record is not dropped yet (they
/// wait in the retire queue for the card to finish): count, bytes.
static SWEPT_ALIVE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A host copy of `bytes` let go by the sweep was dropped (`resource.rs`).
pub(crate) fn swept_dropped(bytes: u64) {
    if on() {
        SWEPT_ALIVE[0].fetch_sub(1, Ordering::Relaxed);
        SWEPT_ALIVE[1].fetch_sub(bytes, Ordering::Relaxed);
    }
}

/// The lateness line (a third line beside the two of [`more_lines`]).
fn lateness_line(secs: f64) -> String {
    use std::fmt::Write;
    let mb = |v: u64| v as f64 / (1 << 20) as f64;
    let done = DONE.take();
    let frames = DONE_FRAMES.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    let ms = DONE_MS.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    let mut out = format!(
        "memory count, lateness over the last {secs:.1} s (texture slots that showed nothing for want of a card copy, to the moment \
         they hold a texture again): got one {} ({:.0} MB of our copies); frames under 2 / 2-8 / 8-30 / 30-120 / over 120: \
         {}/{}/{}/{}/{}; ms under 100 / 100-500 / 500-2000 / 2000-8000 / over 8000: {}/{}/{}/{}/{}; by what the wait was last \
         spent on (count, MB, mean ms):",
        done[0],
        mb(done[1]),
        frames[0],
        frames[1],
        frames[2],
        frames[3],
        frames[4],
        ms[0],
        ms[1],
        ms[2],
        ms[3],
        ms[4],
    );
    for (i, name) in WAIT_WHY_NAMES.iter().enumerate() {
        let p = DONE_WHY[i].take();
        let sum = DONE_WHY_MS[i].swap(0, Ordering::Relaxed);
        let _ = write!(
            out,
            " {name} {} {:.0} MB {:.0} ms;",
            p[0],
            mb(p[1]),
            sum as f64 / p[0].max(1) as f64
        );
    }
    let h = DONE_HISTORY.each_ref().map(Pair::take);
    let _ = write!(
        out,
        " by history: never had a copy {} ({:.0} MB), had one let go {} ({:.0} MB), no texture object yet {} ({:.0} MB);",
        h[0][0],
        mb(h[0][1]),
        h[1][0],
        mb(h[1][1]),
        h[2][0],
        mb(h[2][1]),
    );
    match crate::descriptor::with_view_heap(|heap| heap.memwait_walk()) {
        Some((by, oldest, oldest_frames)) => {
            let _ = write!(
                out,
                " still waiting now {} ({} {} / {} {} / {} {} / {} {}), the oldest {:.1} s ({oldest_frames} frames);",
                by.iter().sum::<u64>(),
                WAIT_WHY_NAMES[0],
                by[0],
                WAIT_WHY_NAMES[1],
                by[1],
                WAIT_WHY_NAMES[2],
                by[2],
                WAIT_WHY_NAMES[3],
                by[3],
                oldest as f64 / 1e3,
            );
        }
        None => out.push_str(" still waiting now: no view heap;"),
    }
    let _ = write!(
        out,
        " waits the title ended {}. Texture passes stopped by:",
        WAIT_DROPPED.swap(0, Ordering::Relaxed)
    );
    let stops = STOPPED.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    let _ = write!(out, " {} passes:", stops.iter().sum::<u64>());
    for (name, n) in STOP_NAMES.iter().zip(stops) {
        let _ = write!(out, " {name} {n};");
    }
    let _ = write!(
        out,
        " most due slots beyond what one pass is handed {}.",
        BEYOND_CAP.swap(0, Ordering::Relaxed)
    );
    // Host textures our records hold against those alive as D3D12 objects.
    let ours = [0, 1].map(|i| crate::resource::HOST_TEXTURES[i].load(Ordering::Relaxed));
    let alive = [0, 1].map(|i| HOST_ALIVE[i].load(Ordering::Relaxed));
    let swept = [0, 1].map(|i| SWEPT_ALIVE[i].load(Ordering::Relaxed));
    let _ = write!(
        out,
        " Host textures: in our records {} ({:.0} MB), alive as D3D12 objects {} ({:.0} MB): dropped from our records and still \
         held (slots, lists, the retire queue) {} ({:.0} MB, uncounted by the memory count); of those in our records, let go by \
         the sweep and waiting for the card to finish {} ({:.0} MB)",
        ours[0],
        mb(ours[1]),
        alive[0],
        mb(alive[1]),
        alive[0] as i64 - ours[0] as i64,
        (alive[1] as f64 - ours[1] as f64) / (1 << 20) as f64,
        swept[0],
        mb(swept[1]),
    );
    out
}

/// The two more lines: working set, wants, churn and what slots hold; and
/// blank texture slots. `used` is the walk of the title's textures over
/// this period (`resource::memcount_used`): title-filled with a copy now,
/// title-filled used and without one by now, the others with a copy now,
/// each count and bytes; `alive_other` the bytes of host copies alive of
/// textures the title does not fill.
#[cfg(feature = "diagnostics")]
pub(crate) fn more_lines(used: [[u64; 2]; 3], alive_other: u64, idle: [[u64; 2]; 3]) -> Option<[String; 3]> {
    use std::fmt::Write;
    if !on() {
        return None;
    }
    let mb = |v: u64| v as f64 / (1 << 20) as f64;
    let now = crate::host::now_ms();
    let secs = now.saturating_sub(PERIOD_MS.swap(now, Ordering::Relaxed)) as f64 / 1e3;
    PERIOD_FROM.store(crate::host::moment() & 0xffff_ffff, Ordering::Relaxed);
    let frames = FRAME_USE.each_ref().map(PerFrame::take);
    let mut out = format!(
        "memory count, working set over the last {secs:.1} s: textures the title fills used with a card copy alive now {} ({:.0} MB), \
         used and without a copy by now {} ({:.0} MB); render targets, depth and unordered-access textures used {} ({:.0} MB; \
         all alive {:.0} MB); most in one frame: filled {} / {:.0} MB, others {} / {:.0} MB (count and bytes each their own most). \
         Wanted without a card copy (distinct textures never had one / had one let go / distinct slots of views with no texture \
         object yet, then looks):",
        used[0][0],
        mb(used[0][1]),
        used[1][0],
        mb(used[1][1]),
        used[2][0],
        mb(used[2][1]),
        mb(alive_other),
        frames[0][0],
        mb(frames[0][1]),
        frames[1][0],
        mb(frames[1][1]),
    );
    for (i, name) in ["cannot be made", "refused for room", "memory not mapped", "partly mapped, nothing new"].iter().enumerate() {
        let h = WANTED[i].each_ref().map(Pair::take);
        let _ = write!(
            out,
            " {name} {} ({:.0} MB) / {} ({:.0} MB) / {} ({:.0} MB), {} slots;",
            h[0][0],
            mb(h[0][1]),
            h[1][0],
            mb(h[1][1]),
            h[2][0],
            mb(h[2][1]),
            WANTED_SLOTS[i].swap(0, Ordering::Relaxed),
        );
    }
    let _ = write!(out, " distinct due slots the texture pass was handed and did not reach {}.", NOT_REACHED.swap(0, Ordering::Relaxed));
    let _ = write!(
        out,
        " Copies of filled textures alive and not used in the period {} ({:.0} MB), of them held by their record alone (no slot, \
         no list: what the sweep may take) {} ({:.0} MB), of those idle for the sweep's 5 s and 4 frames now {} ({:.0} MB).",
        idle[0][0],
        mb(idle[0][1]),
        idle[1][0],
        mb(idle[1][1]),
        idle[2][0],
        mb(idle[2][1]),
    );
    let gone = LET_GO.take();
    let again = MADE_AGAIN.each_ref().map(Pair::take);
    let _ = write!(
        out,
        " Churn: let go {} ({:.0} MB); made again after being let go: within 5 s {} ({:.0} MB), 5-30 s {} ({:.0} MB), later {} ({:.0} MB).",
        gone[0],
        mb(gone[1]),
        again[0][0],
        mb(again[0][1]),
        again[1][0],
        mb(again[1][1]),
        again[2][0],
        mb(again[2][1]),
    );
    // What slots hold: walked every fifth period.
    if PERIOD.load(Ordering::Relaxed) % 5 == 0 {
        walk_slots();
    }
    let held = HELD.each_ref().map(|h| h.load(Ordering::Relaxed));
    if held[5] > 0 {
        let _ = write!(
            out,
            " Held by the view heap's slots (upper bound of what index-picked reads can reach; walk of {} slots, {} ms, {:.0} s ago): \
             {} distinct resources, {:.0} MB of those of known size, {} of unknown size; {} slots hold one.",
            held[6],
            held[4],
            now.saturating_sub(held[5]) as f64 / 1e3,
            held[0],
            mb(held[1]),
            held[2],
            held[3],
        );
    }
    let mut blank = format!(
        "memory count, blank texture slots in the period of {secs:.1} s (null reads zeros; the gray stand-in is only for 2D and 2D arrays in \
         show-after), by kind 2D/2D array/cube/3D/other:",
    );
    for (i, name) in BLANK_NAMES.iter().enumerate() {
        let k = BLANK[i].each_ref().map(|c| c.swap(0, Ordering::Relaxed));
        let _ = write!(blank, " {name} {}/{}/{}/{}/{};", k[0], k[1], k[2], k[3], k[4]);
    }
    let _ = write!(
        blank,
        " most in one frame {}; slots showing the gray stand-in now {} (most {})",
        BLANK_FRAME.take()[0],
        GRAY_NOW.load(Ordering::Relaxed),
        GRAY_MOST.swap(GRAY_NOW.load(Ordering::Relaxed), Ordering::Relaxed),
    );
    Some([out, blank, lateness_line(secs)])
}

/// Where the current period began ([`crate::host::moment`]'s tenths).
pub(crate) fn period_from() -> u64 {
    PERIOD_FROM.load(Ordering::Relaxed)
}
