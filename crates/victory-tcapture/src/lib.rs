//! The title-side capture's pure parts, shared by both graphics cores and the
//! player: the record format ([`MAGIC`], the `R_*` record types, markers,
//! notes), the method schema ([`schema`]), the descriptor slot form
//! ([`slot`]) and the reader ([`read`]). Nothing here touches a core, the
//! host or the title: the recorder stays in the old core
//! (`victory-gpu::tcapture`), and a player drives either core through the
//! bench surface (`victory-hle::gpu`). Layout: `docs/title-capture.md`,
//! "Format".

pub mod read;
pub mod schema;
pub mod slot;

/// The object kind of command lists, as the recorder writes it in its table
/// records (`victory-gpu::object::LIST`; the same number in the new core).
pub const KIND_LIST: u8 = 10;

/// The size of a pipeline stream subobject of type `kind` and, for a shader,
/// its stage; `None` for a type we do not know (the stream is not followed
/// past it). A copy of `victory-gpu::pipeline::subobject`, which the old core
/// keeps for itself (it is frozen).
pub fn subobject(kind: u32) -> Option<(usize, Option<&'static str>)> {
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

/// List states in [`R_OPEN`].
pub const LIST_OPEN: u8 = 1;
pub const LIST_CLOSED: u8 = 2;
/// Calls of it came in the pre-roll but its reset came before: its calls
/// are not all there.
pub const LIST_INCOMPLETE: u8 = 3;
