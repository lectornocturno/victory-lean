//! `VICTORY_SHOW_NULL=1` (diagnostic builds; off by default, and nothing
//! changes when off): texture slots the host would make null show an
//! opaque 1x1 stand-in of a colour per reason instead, so a surface that is
//! invisible because it reads a null slot shows which slot write left it
//! so. Also counts, per memory-count period, draws with a vertex buffer
//! bound null and draws dropped after their pipeline existed.
//!
//! What is painted: shader views (not unordered access) of 2D, 2D array,
//! cube, cube array and 3D textures whose title view is not integer typed.
//! Left null (counted): integer-typed views (an integer read of a UNORM
//! view is undefined), multisampled and 1D views, views with no
//! description (dimension unknown), slots with no view at all, and views
//! the title itself wrote null.

use std::cell::Cell;
use std::fmt::Write as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        cfg!(feature = "diagnostics") && !cfg!(test) && std::env::var("VICTORY_SHOW_NULL").is_ok_and(|v| v.trim() == "1")
    })
}

/// Why a texture slot would be null; the stand-in's colour.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Why {
    /// The host could not make the view: magenta.
    CannotMake = 0,
    /// Not made yet: waiting for the texture pass, a first use, or an
    /// upload (show-after): cyan.
    Waiting = 1,
    /// The texture pass refused it for room: yellow.
    Room = 2,
    /// Its memory is not mapped (streamed out): green.
    Away = 3,
    /// Any other null write (stale views, unmade slots): white.
    Other = 4,
}

pub(crate) const WHYS: usize = 5;
const NAMES: [&str; WHYS] = ["magenta cannot be made", "cyan waiting", "yellow refused for room", "green not mapped", "white other"];

impl Why {
    /// RGBA8, alpha 1.
    pub(crate) fn rgba(self) -> [u8; 4] {
        match self {
            Why::CannotMake => [255, 0, 255, 255],
            Why::Waiting => [0, 255, 255, 255],
            Why::Room => [255, 255, 0, 255],
            Why::Away => [0, 255, 0, 255],
            Why::Other => [255, 255, 255, 255],
        }
    }
}

/// Texture slots left null with the switch on, by why.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Left {
    /// The title wrote a null view itself.
    TitleNull = 0,
    /// An integer-typed view (reads zeros, as before).
    Integer = 1,
    /// Multisampled, 1D or another kind without a stand-in.
    Kind = 2,
    /// No description, or no view at all (dimension unknown).
    NoDesc = 3,
    /// The stand-in could not be made.
    Failed = 4,
}

const LEFTS: usize = 5;
const LEFT_NAMES: [&str; LEFTS] = ["title wrote null", "integer typed", "multisampled or 1D", "no description or no view", "stand-in failed"];

thread_local! {
    /// The reason and title slot of the null write this thread is making.
    static CONTEXT: Cell<(Why, u32)> = const { Cell::new((Why::Other, u32::MAX)) };
}

/// Runs `f` (which may write null views) with the null writes it makes
/// counted as `why`, for slot `index`.
pub(crate) fn with<R>(why: Why, index: u32, f: impl FnOnce() -> R) -> R {
    if !on() {
        return f();
    }
    let was = CONTEXT.with(|c| c.replace((why, index)));
    let r = f();
    CONTEXT.with(|c| c.set(was));
    r
}

pub(crate) fn context() -> (Why, u32) {
    CONTEXT.with(Cell::get)
}

static WRITES: [AtomicU64; WHYS] = [const { AtomicU64::new(0) }; WHYS];
static DISTINCT: [AtomicU64; WHYS] = [const { AtomicU64::new(0) }; WHYS];
static LEFT: [AtomicU64; LEFTS] = [const { AtomicU64::new(0) }; LEFTS];
/// Slots seen per reason in this period (one bit a slot; slots past the
/// end are counted as writes only).
const SLOT_BITS: usize = 1 << 21;
static SEEN: [[AtomicU64; SLOT_BITS / 64]; WHYS] = [const { [const { AtomicU64::new(0) }; SLOT_BITS / 64] }; WHYS];

/// A stand-in for `why` was written into slot `index`.
pub(crate) fn painted(why: Why, index: u32) {
    let w = why as usize;
    WRITES[w].fetch_add(1, Ordering::Relaxed);
    let i = index as usize;
    if i < SLOT_BITS {
        let bit = 1u64 << (i % 64);
        if SEEN[w][i / 64].fetch_or(bit, Ordering::Relaxed) & bit == 0 {
            DISTINCT[w].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// A texture slot left null.
pub(crate) fn left(why: Left) {
    if on() {
        LEFT[why as usize].fetch_add(1, Ordering::Relaxed);
    }
}

/// Draws whose input layout reads a vertex buffer slot bound null: the
/// title bound none (address or size 0) / not found in a host copy; by slot
/// for the latter.
static VB_DRAWS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static VB_SLOTS: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];

/// A draw read vertex slots `title_none` (bit per slot: the title bound
/// none) and `not_found` (no host copy of the memory).
pub(crate) fn vertex_null(title_none: u32, not_found: u32) {
    if title_none != 0 {
        VB_DRAWS[0].fetch_add(1, Ordering::Relaxed);
    }
    if not_found != 0 {
        VB_DRAWS[1].fetch_add(1, Ordering::Relaxed);
        let mut bits = not_found;
        while bits != 0 {
            VB_SLOTS[bits.trailing_zeros() as usize].fetch_add(1, Ordering::Relaxed);
            bits &= bits - 1;
        }
    }
}

/// Why a draw was dropped after its pipeline existed.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum DrawDrop {
    /// Its index buffer not found in a host copy.
    Index = 0,
    /// Binding failed (a root view that could not be given a view).
    Bind = 1,
    /// Another (a pipeline of another kind).
    Other = 2,
}

static DROPS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(crate) fn dropped(why: DrawDrop) {
    if on() {
        DROPS[why as usize].fetch_add(1, Ordering::Relaxed);
    }
}

/// The period's line for the memory-count block; counters start again.
pub(crate) fn line(secs: f64) -> String {
    let mut out = format!("memory count, show-null over the last {secs:.1} s: stand-ins written (writes / distinct slots):");
    for (w, name) in NAMES.iter().enumerate() {
        let writes = WRITES[w].swap(0, Ordering::Relaxed);
        let distinct = DISTINCT[w].swap(0, Ordering::Relaxed);
        let _ = write!(out, " {name} {writes}/{distinct};");
    }
    for seen in &SEEN {
        for word in seen {
            if word.load(Ordering::Relaxed) != 0 {
                word.store(0, Ordering::Relaxed);
            }
        }
    }
    out.push_str(" left null:");
    for (l, name) in LEFT_NAMES.iter().enumerate() {
        let _ = write!(out, " {name} {};", LEFT[l].swap(0, Ordering::Relaxed));
    }
    let vb = VB_DRAWS.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    let _ = write!(
        out,
        " Draws reading a vertex buffer slot bound null: title bound none {}, not found in a host copy {} (by slot:",
        vb[0], vb[1]
    );
    let mut any = false;
    for (slot, c) in VB_SLOTS.iter().enumerate() {
        let n = c.swap(0, Ordering::Relaxed);
        if n > 0 {
            let _ = write!(out, " {slot}:{n}");
            any = true;
        }
    }
    if !any {
        out.push_str(" none");
    }
    let d = DROPS.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    let _ = write!(
        out,
        "). Draws dropped after their pipeline existed: index buffer not found {}, bind failed {}, other {}.",
        d[0], d[1], d[2]
    );
    out
}
