//! Who asked for the mirror's bound memory, and what the title itself did
//! with its memory: counters only, no behaviour (session MG, the PM's
//! question on digest 59: with merge mode on the mirror ends 0.3-0.45 GB
//! larger at an equal count of frames, cause open).
//!
//! A mirror tile is bound once and never let go, so the bound bytes are the
//! distinct tiles ever asked for. Every ask names its asker
//! ([`Asker`]); the line shows, since the start, for each asker: calls, the
//! bytes asked for (whole tiles), the bytes that ask bound (`new`), and
//! how much of `new` lies in page pools (the rest is in watched
//! allocations). Then the title's own activity: allocations, frees, views
//! mapped, unmapped, remapped, and the directory's cursor (mirror address
//! space handed out) and orphaned bytes.
//!
//! ```text
//! mirror asks: frames 3000 t 250 s bound_mb 3583.1 cursor_mb 60112.3 orphaned_mb 0.0 | buffer calls 81234 asked_mb 9120.4 new_mb 2210.0 pool_mb 1870.2 refused 0 | ... | title: allocs 412 alloc_mb 5120.0 ...
//! ```
//!
//! One line each time the frame count passes a multiple of 1,000 (read at
//! the budget line's second, so within a second's frames of it), so that
//! two runs are compared at equal counts of frames.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Who asks for a bind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Asker {
    /// A buffer is created (`resource`, through the bind worker).
    Buffer,
    /// A buffer view is written into a descriptor (`descriptor::bind_for`).
    BufferView,
    /// Translation: a root CBV, SRV or UAV.
    Root,
    /// Translation: a vertex or index view.
    VertexIndex,
    /// Translation: indirect arguments.
    Indirect,
    /// Translation: expanded rectangles (upload memory of ours).
    Rects,
    /// Title memory by address: a page placed in the directory.
    ByAddress,
    /// Title memory by address: the directory's own entries.
    Directory,
    /// An upload arena of ours.
    Arena,
    /// A placed descriptor heap's memory (when bound, not tracked).
    DescriptorHeap,
    /// A title buffer copy: its source, the destination being mirrored.
    CopySrc,
    /// A title buffer copy: its destination, staging having no room.
    CopyDst,
    /// A copy from a texture into title buffer memory: the destination.
    TextureInto,
    /// A copy into a texture from title buffer memory: the source.
    TextureFrom,
    /// Anything else (`make_resident` from outside the core: the proofs).
    Other,
}

const ASKERS: usize = Asker::Other as usize + 1;
const NAMES: [&str; ASKERS] = [
    "buffer",
    "buffer_view",
    "root",
    "vertex_index",
    "indirect",
    "rects",
    "by_address",
    "directory",
    "arena",
    "descriptor_heap",
    "copy_src",
    "copy_dst",
    "texture_into",
    "texture_from",
    "other",
];

const CALLS: usize = 0;
const ASKED: usize = 1;
const NEW: usize = 2;
const POOL: usize = 3;
const REFUSED: usize = 4;
static ROWS: [[AtomicU64; 5]; ASKERS] = [const { [const { AtomicU64::new(0) }; 5] }; ASKERS];

/// An ask of `who` for `asked` bytes of whole tiles.
pub(crate) fn asked(who: Asker, asked: u64) {
    ROWS[who as usize][CALLS].fetch_add(1, Relaxed);
    ROWS[who as usize][ASKED].fetch_add(asked, Relaxed);
}

/// That ask bound `new` bytes (`pool`: in a page pool).
pub(crate) fn bound(who: Asker, new: u64, pool: bool) {
    ROWS[who as usize][NEW].fetch_add(new, Relaxed);
    if pool {
        ROWS[who as usize][POOL].fetch_add(new, Relaxed);
    }
}

/// An ask that was not bound (not title memory the directory knows, no
/// room, no heap), and every ask after it in its batch.
pub(crate) fn refused(who: Asker) {
    ROWS[who as usize][REFUSED].fetch_add(1, Relaxed);
}

/// What the title did with its memory.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Title {
    Allocs,
    AllocBytes,
    AllocRefused,
    Frees,
    FreedBytes,
    Views,
    ViewBytes,
    Unmaps,
    UnmapBytes,
    Remaps,
    RemapBytes,
}

const TITLE: usize = Title::RemapBytes as usize + 1;
const TITLE_NAMES: [(&str, bool); TITLE] = [
    ("allocs", false),
    ("alloc_mb", true),
    ("alloc_refused", false),
    ("frees", false),
    ("freed_mb", true),
    ("views", false),
    ("view_mb", true),
    ("unmaps", false),
    ("unmap_mb", true),
    ("remaps", false),
    ("remap_mb", true),
];
static TITLE_ROWS: [AtomicU64; TITLE] = [const { AtomicU64::new(0) }; TITLE];

pub(crate) fn title(what: Title, n: u64) {
    TITLE_ROWS[what as usize].fetch_add(n, Relaxed);
}

/// The line at `frames`: totals since the start.
pub(crate) fn line(frames: u64, secs: u64, bound: u64, cursor: u64, orphaned: u64) -> String {
    use std::fmt::Write as _;
    let mb = |v: u64| v as f64 / 1e6;
    let mut s = format!("mirror asks: frames {frames} t {secs} s bound_mb {:.1} cursor_mb {:.1} orphaned_mb {:.1}", mb(bound), mb(cursor), mb(orphaned));
    for (name, row) in NAMES.iter().zip(&ROWS) {
        let v = |i: usize| row[i].load(Relaxed);
        if v(CALLS) == 0 {
            continue;
        }
        let _ = write!(
            s,
            " | {name} calls {} asked_mb {:.1} new_mb {:.1} pool_mb {:.1} refused {}",
            v(CALLS),
            mb(v(ASKED)),
            mb(v(NEW)),
            mb(v(POOL)),
            v(REFUSED)
        );
    }
    s.push_str(" | title:");
    for ((name, bytes), row) in TITLE_NAMES.iter().zip(&TITLE_ROWS) {
        let v = row.load(Relaxed);
        let _ = if *bytes { write!(s, " {name} {:.1}", mb(v)) } else { write!(s, " {name} {v}") };
    }
    s
}

/// Called once a second with the frame count now and a second ago: the line,
/// if a multiple of 1,000 frames was passed.
pub(crate) fn tick(frames: u64, before: u64, secs: u64) -> Option<String> {
    if frames / 1000 == before / 1000 {
        return None;
    }
    let dir = &super::spine().dir;
    #[cfg(windows)]
    let bound = super::card::card().map_or(0, |c| c.bound_bytes());
    #[cfg(not(windows))]
    let bound = 0;
    Some(line(frames, secs, bound, dir.cursor(), dir.losses().0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The line names each asker that asked, with what it bound, and the
    /// title's own activity; once per 1,000 frames.
    #[test]
    fn the_line_splits_the_bound_bytes_by_asker() {
        asked(Asker::TextureFrom, 3 << 16);
        bound(Asker::TextureFrom, 2 << 16, true);
        refused(Asker::TextureFrom);
        title(Title::Views, 2);
        title(Title::ViewBytes, 4_000_000);
        let l = line(3001, 250, 5_000_000, 7_000_000, 0);
        assert!(l.starts_with("mirror asks: frames 3001 t 250 s bound_mb 5.0 cursor_mb 7.0 orphaned_mb 0.0 | "), "{l}");
        assert!(l.contains(" | texture_from calls 1 asked_mb 0.2 new_mb 0.1 pool_mb 0.1 refused 1 | "), "{l}");
        assert!(!l.contains("copy_dst"), "an asker that never asked is left out: {l}");
        assert!(l.contains(" views 2 view_mb 4.0 "), "{l}");
        assert!(tick(2999, 2990, 1).is_none() && tick(999, 0, 1).is_none());
    }
}
