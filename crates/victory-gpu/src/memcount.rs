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
    if kind == ALLOCATOR {
        let n = ALLOCATORS.fetch_add(1, Ordering::Relaxed) + 1;
        ALLOCATORS_MOST.fetch_max(n, Ordering::Relaxed);
    } else {
        add(kind, bytes);
    }
    let notice = Box::into_raw(Box::new(Notice { methods: &NOTICE.0, references: AtomicU32::new(1), kind, bytes }));
    // SAFETY: a COM object of ours with one reference, which this drops; the
    // object takes its own (and releases an earlier notice under the key).
    unsafe {
        let notice = IUnknown::from_raw(notice.cast());
        if object.SetPrivateDataInterface(&KEY, &notice).is_err() {
            // Not held: count it as gone again.
            drop(notice);
            if kind == ALLOCATOR {
                ALLOCATORS.fetch_sub(1, Ordering::Relaxed);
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
