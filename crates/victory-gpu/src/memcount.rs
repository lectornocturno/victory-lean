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
    /// Lists' scratch chunks in mapped card memory (host.rs `wc_card`).
    ListScratchMapped,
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
    ("list scratch", Place::Mapped),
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
    /// The texture pass dropped the slot without making anything: a view
    /// of a texture object the host renders to or writes (render target,
    /// depth, unordered access), whose copy and slots are made when
    /// something first uses it (`descriptor::make_waiting`).
    Dropped = 4,
}

const WAIT_WHYS: usize = 5;
const WAIT_WHY_NAMES: [&str; WAIT_WHYS] = [
    "waiting for the texture pass",
    "memory not mapped",
    "refused for room",
    "upload pending (show-after)",
    "dropped by the pass, made on first use",
];
const PRESENT: u64 = 1 << 63;

/// One lateness histogram: slots that got a texture again in the period,
/// count and bytes (of the host copy they hold, when it is one of ours),
/// by frames and by ms, by what the wait was last spent on (with its ms
/// summed), by history; and waits ended by the title (the slot written
/// with a view that is not of a texture it fills, or released).
struct Lateness {
    done: Pair,
    frames: [AtomicU64; 5],
    ms: [AtomicU64; 5],
    why: [Pair; WAIT_WHYS],
    why_ms: [AtomicU64; WAIT_WHYS],
    history: [Pair; 3],
    dropped: AtomicU64,
}

impl Lateness {
    const fn new() -> Lateness {
        Lateness {
            done: Pair::new(),
            frames: [const { AtomicU64::new(0) }; 5],
            ms: [const { AtomicU64::new(0) }; 5],
            why: [const { Pair::new() }; WAIT_WHYS],
            why_ms: [const { AtomicU64::new(0) }; WAIT_WHYS],
            history: [const { Pair::new() }; 3],
            dropped: AtomicU64::new(0),
        }
    }
}

/// The first histogram: waits started where a slot is found showing
/// nothing (a texture object's view written before its copy exists, the
/// texture pass's refusals and unmapped memory, show-after).
static LATE_OBJECT: Lateness = Lateness::new();
/// The second: waits of slots written with a placed texture's view while
/// that texture had no card copy, from the write ([`placed_wait_start`]).
static LATE_PLACED: Lateness = Lateness::new();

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

/// The wait under way in slot word `cell`, if any, now says `why` (none
/// begins). Returns whether one was under way.
pub(crate) fn wait_relabel(cell: &AtomicU64, why: WaitWhy) -> bool {
    if !on() {
        return false;
    }
    let mut v = cell.load(Ordering::Relaxed);
    loop {
        if v & PRESENT == 0 {
            return false;
        }
        let new = (v & !(0xf << 56)) | (why as u64) << 56;
        if new == v {
            return true;
        }
        match cell.compare_exchange_weak(v, new, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(now) => v = now,
        }
    }
}

/// The slot of word `cell` holds the resource at `raw` now: a wait under
/// way ends (not for the gray stand-in).
pub(crate) fn wait_end(cell: &AtomicU64, raw: usize) {
    wait_end_in(&LATE_OBJECT, cell, raw);
}

/// [`wait_end`] of a placed slot's word ([`placed_wait_start`]).
pub(crate) fn placed_wait_end(cell: &AtomicU64, raw: usize) {
    wait_end_in(&LATE_PLACED, cell, raw);
}

fn wait_end_in(to: &Lateness, cell: &AtomicU64, raw: usize) {
    if !on() || cell.load(Ordering::Relaxed) == 0 || raw == GRAY.load(Ordering::Relaxed) as usize {
        return;
    }
    let v = cell.swap(0, Ordering::Relaxed);
    if v & PRESENT == 0 {
        return;
    }
    let ms = (crate::host::now_ms() as u32).wrapping_sub(v as u32) as u64;
    let frames = (frame() & 0xff_ffff).wrapping_sub((v >> 32) & 0xff_ffff) & 0xff_ffff;
    let why = ((v >> 56) & 0x7) as usize;
    let history = ((v >> 60) & 0x3) as usize;
    let bytes = SIZES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|s| s.get(&raw).copied())
        .unwrap_or(0);
    to.done.add(bytes);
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
    to.frames[f].fetch_add(1, Ordering::Relaxed);
    to.ms[m].fetch_add(1, Ordering::Relaxed);
    if let Some(p) = to.why.get(why) {
        p.add(bytes);
        to.why_ms[why].fetch_add(ms, Ordering::Relaxed);
    }
    if let Some(p) = to.history.get(history) {
        p.add(bytes);
    }
}

/// The title wrote the slot of word `cell` with a view that is not of a
/// texture it fills (or released it): a wait under way is dropped.
pub(crate) fn wait_clear(cell: &AtomicU64) {
    if on() && cell.load(Ordering::Relaxed) != 0 && cell.swap(0, Ordering::Relaxed) & PRESENT != 0 {
        LATE_OBJECT.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

/// [`wait_clear`] of a placed slot's word.
pub(crate) fn placed_wait_clear(cell: &AtomicU64) {
    if on() && cell.load(Ordering::Relaxed) != 0 && cell.swap(0, Ordering::Relaxed) & PRESENT != 0 {
        LATE_PLACED.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

/// A slot was written with a placed texture's view while that texture had
/// no card copy (`history` as for [`wait_start`]): its placed wait begins
/// (`HostHeap::mirror`), and lasts until the slot holds a texture again,
/// as the first histogram's.
pub(crate) fn placed_wait_start(cell: &AtomicU64, history: u8) {
    if on() {
        PLACED_WRITES.fetch_add(1, Ordering::Relaxed);
        wait_start(cell, WaitWhy::Pass, history);
    }
}

/// Placed-texture writes into a slot while the texture had no card copy.
static PLACED_WRITES: AtomicU64 = AtomicU64::new(0);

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
        by[(((v >> 56) & 0x7) as usize).min(WAIT_WHYS - 1)] += 1;
        oldest = oldest.max(now.wrapping_sub(v as u32) as u64);
        oldest_frames = oldest_frames.max(f.wrapping_sub((v >> 32) & 0xff_ffff) & 0xff_ffff);
    }
    (by, oldest, oldest_frames)
}

/// Whether slot word `v` holds a wait last spent waiting for the pass, and
/// its age (ms).
pub(crate) fn wait_for_pass(v: u64) -> Option<u64> {
    (v & PRESENT != 0 && (v >> 56) & 0x7 == WaitWhy::Pass as u64)
        .then(|| (crate::host::now_ms() as u32).wrapping_sub(v as u32) as u64)
}

/// Slots the texture pass dropped while their wait said "waiting for the
/// pass" (relabelled [`WaitWhy::Dropped`]), in the period.
static PASS_DROPPED: AtomicU64 = AtomicU64::new(0);

/// The texture pass dropped a slot whose wait was under way.
pub(crate) fn pass_dropped() {
    if on() {
        PASS_DROPPED.fetch_add(1, Ordering::Relaxed);
    }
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

/// The histogram part of a lateness line: got one, by frames and ms, by
/// what the wait was last spent on, by history (each taken).
fn lateness_part(from: &Lateness, out: &mut String) {
    use std::fmt::Write;
    let mb = |v: u64| v as f64 / (1 << 20) as f64;
    let done = from.done.take();
    let frames = from.frames.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    let ms = from.ms.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    let _ = write!(
        out,
        "got one {} ({:.0} MB of our copies); frames under 2 / 2-8 / 8-30 / 30-120 / over 120: \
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
        let p = from.why[i].take();
        let sum = from.why_ms[i].swap(0, Ordering::Relaxed);
        let _ = write!(out, " {name} {} {:.0} MB {:.0} ms;", p[0], mb(p[1]), sum as f64 / p[0].max(1) as f64);
    }
    let h = from.history.each_ref().map(Pair::take);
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
}

/// "still waiting now" from a walk of wait words.
fn still_waiting(out: &mut String, by: [u64; WAIT_WHYS], oldest: u64, oldest_frames: u64) {
    use std::fmt::Write;
    let _ = write!(out, " still waiting now {} (", by.iter().sum::<u64>());
    for (i, name) in WAIT_WHY_NAMES.iter().enumerate() {
        let _ = write!(out, "{}{name} {}", if i == 0 { "" } else { " / " }, by[i]);
    }
    let _ = write!(out, "), the oldest {:.1} s ({oldest_frames} frames);", oldest as f64 / 1e3);
}

/// The lateness line (a third line beside the two of [`more_lines`]).
fn lateness_line(secs: f64) -> String {
    use std::fmt::Write;
    let mut out = format!(
        "memory count, lateness over the last {secs:.1} s (texture slots that showed nothing for want of a card copy, to the moment \
         they hold a texture again): "
    );
    let mb = |v: u64| v as f64 / (1 << 20) as f64;
    lateness_part(&LATE_OBJECT, &mut out);
    match crate::descriptor::with_view_heap(|heap| heap.memwait_walk()) {
        Some((by, oldest, oldest_frames)) => {
            still_waiting(&mut out, by, oldest, oldest_frames);
        }
        None => out.push_str(" still waiting now: no view heap;"),
    }
    let _ = write!(
        out,
        " waits the title ended {}; waiting for the pass relabelled dropped by the pass {}. Texture passes stopped by:",
        LATE_OBJECT.dropped.swap(0, Ordering::Relaxed),
        PASS_DROPPED.swap(0, Ordering::Relaxed)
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
pub(crate) fn more_lines(used: [[u64; 2]; 3], alive_other: u64, idle: [[u64; 2]; 3]) -> Option<Vec<String>> {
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
    let mut lines = vec![out, blank, lateness_line(secs), placed_line(secs), pass_line(secs), legs_line(secs)];
    if crate::shownull::on() {
        lines.push(crate::shownull::line(secs));
    }
    Some(lines)
}

/// Where the current period began ([`crate::host::moment`]'s tenths).
pub(crate) fn period_from() -> u64 {
    PERIOD_FROM.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Time inside the texture pass by stage, per pass kind (the same switch).
// The pass's own thread reads the processor's cycle counter between its
// stages (`PassTimer::lap`, two reads a stage at most); the counter is
// turned into ms against the system clock at each line. What the host
// copy's creation (`resource.rs` `hosted`) and the staging buffer's making
// (`texture.rs` `staging`) cost is taken out of the stage they ran in
// (`inner_begin` / `inner_end`, a thread-local, only while a pass of this
// thread is timed).

/// The pass kinds: the main pass (with the heap pass of a draw), the early
/// pass (`VICTORY_EARLY_TEXTURES_MS`) and the bake pass.
pub(crate) const PASS_KINDS: usize = 3;
const PASS_KIND_NAMES: [&str; PASS_KINDS] = ["main", "early", "bake"];

/// The stages.
pub(crate) mod stage {
    /// The queue's upkeep before the walk (room, remapped, short, remade, flips, waiting).
    pub(crate) const UPKEEP: usize = 0;
    /// `due()`: the queue's walk and sort.
    pub(crate) const DUE: usize = 1;
    /// View and handle lookups, the slot's queue entry, making the slot (`mirror`).
    pub(crate) const LOOKUP: usize = 2;
    /// The look at a slot uploaded before: its memory's fingerprint.
    pub(crate) const RECHECK: usize = 3;
    /// The mapped-memory query.
    pub(crate) const MAPPED: usize = 4;
    /// The card-full branch (room cuts, holds, refusals).
    pub(crate) const ROOM: usize = 5;
    /// Creating a card copy never made before (vkd3d).
    pub(crate) const CREATE_FIRST: usize = 6;
    /// Creating a card copy again after one was let go.
    pub(crate) const CREATE_AGAIN: usize = 7;
    /// Whether the copy holds these bytes already (a digest of title memory).
    pub(crate) const SAME: usize = 8;
    /// Making the staging buffer (layout, footprints, pool or vkd3d upload buffer).
    pub(crate) const STAGING: usize = 9;
    /// Recording the upload (the rest of `readable`: the prelude upload, states).
    pub(crate) const RECORD: usize = 10;
    /// The fingerprint after the upload (for the later looks).
    pub(crate) const PRINT: usize = 11;
    /// Show-after bookkeeping (stand-in, flips, the upload-ahead hand-off).
    pub(crate) const SHOW_AFTER: usize = 12;
    /// Everything else.
    pub(crate) const OTHER: usize = 13;
}
const PASS_STAGES: usize = 14;
const PASS_STAGE_NAMES: [&str; PASS_STAGES] = [
    "queue upkeep",
    "due walk and sort",
    "view and handle lookups",
    "recheck fingerprint",
    "mapped-memory query",
    "card-full branch",
    "card copy created (first)",
    "card copy created (again)",
    "same-bytes digest",
    "staging buffer made",
    "upload recorded",
    "fingerprint after upload",
    "show-after bookkeeping",
    "everything else",
];

/// Per kind: ticks by stage; passes, slots handed, slots looked at, slots
/// uploaded, bytes uploaded, clock reads; stops by reason.
static PASS_TICKS: [[AtomicU64; PASS_STAGES]; PASS_KINDS] =
    [const { [const { AtomicU64::new(0) }; PASS_STAGES] }; PASS_KINDS];
static PASS_COUNTS: [[AtomicU64; 6]; PASS_KINDS] = [const { [const { AtomicU64::new(0) }; 6] }; PASS_KINDS];
static PASS_STOPS: [[AtomicU64; STOPS]; PASS_KINDS] = [const { [const { AtomicU64::new(0) }; STOPS] }; PASS_KINDS];
/// The longest pass of each kind in the period (ticks).
static PASS_LONGEST: [AtomicU64; PASS_KINDS] = [const { AtomicU64::new(0) }; PASS_KINDS];
/// Detiling at submission of staging buffers the texture pass made
/// (another thread: not in the pass's time): refreshes, µs, bytes read.
static PASS_DETILE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

#[inline]
fn ticks() -> u64 {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: reads the time-stamp counter; no memory is touched.
    unsafe {
        core::arch::x86_64::_rdtsc()
    }
    #[cfg(not(target_arch = "x86_64"))]
    0
}

thread_local! {
    /// While a pass of this thread is timed: ticks spent creating card
    /// copies (first, again) and making staging buffers, since its last lap.
    static INNER: std::cell::Cell<(bool, [u64; 3])> = const { std::cell::Cell::new((false, [0; 3])) };
}

/// What [`inner_end`] counts: a first card copy, one made again, a staging buffer.
pub(crate) const INNER_FIRST: usize = 0;
pub(crate) const INNER_AGAIN: usize = 1;
pub(crate) const INNER_STAGING: usize = 2;

/// Start of a timed piece inside a timed pass (0: none is timed).
#[inline]
pub(crate) fn inner_begin() -> u64 {
    if !on() || !INNER.with(|c| c.get().0) {
        return 0;
    }
    ticks().max(1)
}

/// End of a timed piece begun at `began` ([`inner_begin`]), as `which`.
#[inline]
pub(crate) fn inner_end(began: u64, which: usize) {
    if began == 0 {
        return;
    }
    let spent = ticks().saturating_sub(began);
    INNER.with(|c| {
        let (on, mut sums) = c.get();
        if on && which < 3 {
            sums[which] += spent;
            c.set((on, sums));
        }
    });
}

/// The timer of one texture pass (inert with the switch off).
pub(crate) struct PassTimer {
    on: bool,
    kind: usize,
    began: u64,
    last: u64,
    reads: u64,
    sums: [u64; PASS_STAGES],
    counts: [u64; 5],
}

impl PassTimer {
    /// A pass of `kind` (0 main, 1 early, 2 bake) begins.
    #[inline]
    pub(crate) fn new(kind: usize) -> PassTimer {
        let on = on();
        let now = if on { ticks() } else { 0 };
        if on {
            INNER.with(|c| c.set((true, [0; 3])));
        }
        PassTimer { on, kind: kind.min(PASS_KINDS - 1), began: now, last: now, reads: 1, sums: [0; PASS_STAGES], counts: [0; 5] }
    }

    /// The time since the last lap was spent on `stage` (less what was
    /// spent creating copies or staging buffers inside it).
    #[inline]
    pub(crate) fn lap(&mut self, stage: usize) {
        if !self.on {
            return;
        }
        let now = ticks();
        self.reads += 1;
        let mut spent = now.saturating_sub(self.last);
        self.last = now;
        let inner = INNER.with(|c| {
            let (on, sums) = c.get();
            if sums != [0; 3] {
                c.set((on, [0; 3]));
            }
            sums
        });
        for (i, s) in [stage::CREATE_FIRST, stage::CREATE_AGAIN, stage::STAGING].into_iter().zip(inner) {
            let s_ = s.min(spent);
            spent -= s_;
            self.sums[i] += s_;
        }
        if let Some(s) = self.sums.get_mut(stage) {
            *s += spent;
        }
    }

    /// Slots handed to the pass.
    #[inline]
    pub(crate) fn handed(&mut self, n: usize) {
        self.counts[0] += n as u64;
    }

    /// A slot looked at.
    #[inline]
    pub(crate) fn looked(&mut self) {
        self.counts[1] += 1;
    }

    /// A slot uploaded, of `bytes`.
    #[inline]
    pub(crate) fn uploaded(&mut self, bytes: u64) {
        self.counts[2] += 1;
        self.counts[3] += bytes;
    }

    /// The pass ended for `why`.
    pub(crate) fn finish(mut self, why: Stop) {
        if !self.on {
            return;
        }
        self.lap(stage::OTHER);
        INNER.with(|c| c.set((false, [0; 3])));
        let k = self.kind;
        for (to, v) in PASS_TICKS[k].iter().zip(self.sums) {
            to.fetch_add(v, Ordering::Relaxed);
        }
        PASS_COUNTS[k][0].fetch_add(1, Ordering::Relaxed);
        for i in 0..4 {
            PASS_COUNTS[k][i + 1].fetch_add(self.counts[i], Ordering::Relaxed);
        }
        PASS_COUNTS[k][5].fetch_add(self.reads, Ordering::Relaxed);
        PASS_STOPS[k][why as usize].fetch_add(1, Ordering::Relaxed);
        PASS_LONGEST[k].fetch_max(self.last.saturating_sub(self.began), Ordering::Relaxed);
    }
}

/// A staging buffer the texture pass made was detiled at submission: `us`
/// µs, `read` bytes of title memory read.
pub(crate) fn pass_detiled(us: u64, read: u64) {
    if on() {
        PASS_DETILE[0].fetch_add(1, Ordering::Relaxed);
        PASS_DETILE[1].fetch_add(us, Ordering::Relaxed);
        PASS_DETILE[2].fetch_add(read, Ordering::Relaxed);
    }
}

/// The cycle counter and the system clock at the last line (to turn ticks
/// into ms), and the cost of one counter read (ns, measured once).
static CALIBRATION: std::sync::Mutex<Option<(u64, std::time::Instant)>> = std::sync::Mutex::new(None);

/// Ticks per ms over the period now ending (0 at the first line).
fn ticks_per_ms() -> f64 {
    let mut c = CALIBRATION.lock().unwrap_or_else(|e| e.into_inner());
    let (t, i) = (ticks(), std::time::Instant::now());
    let rate = match *c {
        Some((t0, i0)) => {
            let ms = i.duration_since(i0).as_secs_f64() * 1e3;
            if ms > 0.0 { t.saturating_sub(t0) as f64 / ms } else { 0.0 }
        }
        None => 0.0,
    };
    *c = Some((t, i));
    rate
}

/// The ns one counter read takes on this thread (1,000 reads timed).
fn read_cost_ns(per_ms: f64) -> f64 {
    if per_ms <= 0.0 {
        return 0.0;
    }
    let t0 = ticks();
    let mut x = 0u64;
    for _ in 0..1000 {
        x = x.wrapping_add(ticks());
    }
    std::hint::black_box(x);
    ticks().saturating_sub(t0) as f64 / per_ms * 1e6 / 1000.0
}

/// The texture pass line.
fn pass_line(secs: f64) -> String {
    use std::fmt::Write;
    let per_ms = ticks_per_ms();
    let cost = read_cost_ns(per_ms);
    let ms = |t: u64| if per_ms > 0.0 { t as f64 / per_ms } else { 0.0 };
    let mb = |v: u64| v as f64 / (1 << 20) as f64;
    let mut out = format!(
        "memory count, texture pass time over the last {secs:.1} s by pass kind (ms summed over the period, on the recording thread):"
    );
    let mut reads_all = 0u64;
    for (k, kind) in PASS_KIND_NAMES.iter().enumerate() {
        let t = PASS_TICKS[k].each_ref().map(|c| c.swap(0, Ordering::Relaxed));
        let c = PASS_COUNTS[k].each_ref().map(|c| c.swap(0, Ordering::Relaxed));
        let stops = PASS_STOPS[k].each_ref().map(|c| c.swap(0, Ordering::Relaxed));
        let longest = PASS_LONGEST[k].swap(0, Ordering::Relaxed);
        reads_all += c[5];
        let total: u64 = t.iter().sum();
        let _ = write!(
            out,
            " [{kind}] passes {}, total {:.1} ms (longest pass {:.1} ms), slots handed {}, looked at {}, uploaded {} ({:.0} MB);",
            c[0],
            ms(total),
            ms(longest),
            c[1],
            c[2],
            c[3],
            mb(c[4]),
        );
        for (name, v) in PASS_STAGE_NAMES.iter().zip(t) {
            let _ = write!(out, " {name} {:.1};", ms(v));
        }
        let _ = write!(out, " stops:");
        for (name, n) in STOP_NAMES.iter().zip(stops) {
            if n > 0 {
                let _ = write!(out, " {name} {n};");
            }
        }
    }
    let d = PASS_DETILE.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    let _ = write!(
        out,
        " Detiling at submission of the pass's staging buffers (submitting threads, not in the pass time): {} refreshes, {:.1} ms, \
         {:.0} MB read. Timer: {} clock reads, {:.1} ns each, about {:.2} ms in all.",
        d[0],
        d[1] as f64 / 1e3,
        mb(d[2]),
        reads_all,
        cost,
        reads_all as f64 * cost / 1e6,
    );
    out
}

// ---------------------------------------------------------------------------
// The upload-pending wait's legs (the same switch): a slot shown after its
// texture's upload (show-after) is stamped when the upload is recorded
// (`HostHeap::flip`), when its list is submitted (the list's host step),
// and flipped when the pass after the submission's end finds it ready
// (`HostHeap::texture_slots_flip`). The submission's end is the moment the
// host noted it finished (`host.rs` `FINISHED`), kept per submission in a
// ring of 4,096.

/// Microseconds since the first stamp, as 32 bits (wraps in 71 minutes;
/// legs are differences); never 0 with the switch on.
pub(crate) fn stamp() -> u32 {
    if !on() {
        return 0;
    }
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    (EPOCH.get_or_init(std::time::Instant::now).elapsed().as_micros() as u32).max(1)
}

static FINISHED_AT: [AtomicU64; 4096] = [const { AtomicU64::new(0) }; 4096];
static FINISHED_LAST: AtomicU64 = AtomicU64::new(0);

/// The host noted submissions up to `last` finished.
pub(crate) fn finished(last: u64) {
    if !on() {
        return;
    }
    let now = u64::from(stamp());
    let before = FINISHED_LAST.swap(last, Ordering::Relaxed);
    let from = before.saturating_add(1).max(last.saturating_sub(4095));
    for n in from..=last {
        FINISHED_AT[(n & 4095) as usize].store((n & 0xffff_ffff) << 32 | now, Ordering::Relaxed);
    }
}

/// Count and µs summed: record to submit, submit to finished, finished to
/// flip; for slots shown after an upload on the upload-ahead queue: record
/// to its job's end, then to the flip; flips whose submission's end was not
/// in the ring.
static LEGS: [[AtomicU64; 2]; 5] = [const { [const { AtomicU64::new(0) }; 2] }; 5];
static LEGS_UNKNOWN: AtomicU64 = AtomicU64::new(0);

/// A slot shown after its upload was flipped: stamps (record, submit or
/// job end, ahead), the submission it went in (`after`).
pub(crate) fn upload_flipped(stamps: (u32, u32, bool), after: u64) {
    if !on() || stamps.0 == 0 || stamps.1 == 0 {
        return;
    }
    let now = stamp();
    let leg = |i: usize, us: u32| {
        LEGS[i][0].fetch_add(1, Ordering::Relaxed);
        LEGS[i][1].fetch_add(u64::from(us), Ordering::Relaxed);
    };
    if stamps.2 {
        leg(3, stamps.1.wrapping_sub(stamps.0));
        leg(4, now.wrapping_sub(stamps.1));
        return;
    }
    let v = FINISHED_AT[(after & 4095) as usize].load(Ordering::Relaxed);
    if v >> 32 != after & 0xffff_ffff || v as u32 == 0 {
        LEGS_UNKNOWN.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let done = v as u32;
    leg(0, stamps.1.wrapping_sub(stamps.0));
    leg(1, done.wrapping_sub(stamps.1));
    leg(2, now.wrapping_sub(done));
}

fn legs_line(secs: f64) -> String {
    use std::fmt::Write;
    let mut out = format!("memory count, upload pending (show-after) legs over the last {secs:.1} s (count, mean ms):");
    for (i, name) in [
        "recorded to submitted",
        "submitted to the host noting the card finished",
        "finished to the slot flip",
        "upload-ahead queue: recorded to its job's end",
        "upload-ahead queue: job's end to the slot flip",
    ]
    .iter()
    .enumerate()
    {
        let [n, us] = [0, 1].map(|j| LEGS[i][j].swap(0, Ordering::Relaxed));
        let _ = write!(out, " {name} {n} {:.1};", us as f64 / 1e3 / n.max(1) as f64);
    }
    let _ = write!(out, " flips whose submission's end was not known {}", LEGS_UNKNOWN.swap(0, Ordering::Relaxed));
    out
}

// ---------------------------------------------------------------------------
// The second lateness histogram (placed slots from the write) and the
// census of the slots labelled "waiting for the pass".

/// The census, by a walk on a thread of its own (one at a time), printed
/// at the next line: [`PassCensus`] and when it was made.
static CENSUS: std::sync::Mutex<Option<(PassCensus, u64, u64)>> = std::sync::Mutex::new(None);
static CENSUS_WALKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Slots whose wait says "waiting for the pass", walked.
#[derive(Default, Clone, Copy)]
pub(crate) struct PassCensus {
    pub(crate) all: u64,
    /// In the queue and due now, in the queue due later, not in the queue.
    pub(crate) queue: [u64; 3],
    /// The slot's view now: texture object the title fills, render target,
    /// depth, unordered access only, a placed texture, other (or none).
    pub(crate) kind: [u64; 6],
    /// Of the texture objects: with the unordered-access flag; with an
    /// unordered-access view in some slot of the heap.
    pub(crate) uav_flag: u64,
    pub(crate) uav_view: u64,
    /// Age under 1 s, 1-10 s, over 10 s.
    pub(crate) age: [u64; 3],
    /// Slots walked for unordered-access views.
    pub(crate) walked: u64,
}

fn census_walk() {
    if CENSUS_WALKING.swap(true, Ordering::Relaxed) {
        return;
    }
    let spawned = std::thread::Builder::new().name("victory-memcount-census".into()).spawn(|| {
        let began = crate::host::now_ms();
        if let Some(c) = crate::descriptor::with_view_heap_and_title(|title, host| host.memwait_census(title)) {
            *CENSUS.lock().unwrap_or_else(|e| e.into_inner()) = Some((c, crate::host::now_ms() - began, crate::host::now_ms()));
        }
        CENSUS_WALKING.store(false, Ordering::Relaxed);
    });
    if spawned.is_err() {
        CENSUS_WALKING.store(false, Ordering::Relaxed);
    }
}

fn placed_line(secs: f64) -> String {
    use std::fmt::Write;
    let mut out = format!(
        "memory count, placed-slot lateness over the last {secs:.1} s (slots written with a placed texture's view while it had no \
         card copy, from the write to the moment they hold a texture again; such writes {}): ",
        PLACED_WRITES.swap(0, Ordering::Relaxed)
    );
    lateness_part(&LATE_PLACED, &mut out);
    match crate::descriptor::with_view_heap(|heap| heap.memwait_placed_walk()) {
        Some((by, oldest, oldest_frames)) => still_waiting(&mut out, by, oldest, oldest_frames),
        None => out.push_str(" still waiting now: no view heap;"),
    }
    let _ = write!(out, " waits the title ended {}.", LATE_PLACED.dropped.swap(0, Ordering::Relaxed));
    // The census of the first histogram's "waiting for the pass".
    let census = *CENSUS.lock().unwrap_or_else(|e| e.into_inner());
    match census {
        Some((c, took, at)) => {
            let _ = write!(
                out,
                " Slots labelled waiting for the texture pass (first histogram; walk {:.0} s ago, {took} ms, {} slots looked through \
                 for unordered-access views): {}; in the queue due now {}, due later {}, not in the queue {}; their view now: \
                 texture object the title fills {}, render target {}, depth {}, unordered access only {}, placed texture {}, \
                 other or none {}; of the texture objects with the unordered-access flag {}, with an unordered-access view in a slot \
                 {}; age under 1 s {}, 1-10 s {}, over 10 s {}.",
                crate::host::now_ms().saturating_sub(at) as f64 / 1e3,
                c.walked,
                c.all,
                c.queue[0],
                c.queue[1],
                c.queue[2],
                c.kind[0],
                c.kind[1],
                c.kind[2],
                c.kind[3],
                c.kind[4],
                c.kind[5],
                c.uav_flag,
                c.uav_view,
                c.age[0],
                c.age[1],
                c.age[2],
            );
        }
        None => out.push_str(" Slots labelled waiting for the texture pass: no walk yet."),
    }
    census_walk();
    out
}
