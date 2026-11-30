//! Instruments of the memory spine (session 2.8b, lane I): counters only.
//! Nothing here changes what is sent, forced, read back or declared.
//!
//! Every counter is one relaxed atomic add where the work is. They are shown
//! on one line a second (target `memory`, [`line`], from the budget line's
//! thread through `memory::watch`): the totals of the last second, not per
//! frame (`frames +N` is on the line to divide by), and gauges (`cursor_mb`,
//! `card_tiles`, and the group after the per-source ones: the "both" set's
//! sizes `both_*_mb` and the card tiles in view memory `card_view_*`). A
//! second with nothing counted has no line.
//!
//! ```text
//! memory instr: frames +30 cursor_mb 5120.0 card_tiles 10500 | asks 31 ... | forced_asked: bind_new 0 ... |
//!   forgot: ... | forced_taken: ... | forced_diffed: ... | card_windows 0:812 3:9688
//! ```
//!
//! Field names are fixed (run logs are parsed by them): the plain counters
//! are [`N`]'s names, the four per-source groups are `forced_asked:` (tiles
//! asked forced, by who asked), `forgot:` (card tiles whose "last sent" was
//! dropped, by who asked), `forced_taken:` (forced tiles a harvest looked
//! at: bound or tracked) and `forced_diffed:` (of them, card tiles diffed
//! whole against "last sent"), each followed by every [`Src`] name and its
//! count. `card_windows` (at most every 5 s) lists the 1 GiB mirror windows
//! that hold card-written tiles as `window:tiles`.
//!
//! The "both" set (2.8b, to size a readback of only what the title wrote):
//! per card tile, which 4 KiB parts the title ever dirtied (write watching,
//! or a view guard: all 16 parts) and in which the diff ever found a changed
//! byte, and the same within the last 300 harvests. `rb_decl_bytes` is the
//! bytes of each harvest's readback ranges (unioned); `rb_dirty_ever_bytes`,
//! `rb_changed_ever_bytes`, `rb_dirty_recent_bytes`, `rb_changed_recent_bytes`
//! are the bytes of them in parts of each set; `rb_dirty_r60_bytes`,
//! `rb_dirty_r300_bytes`, `rb_dirty_r1500_bytes` in parts dirty within the
//! last 60, 300 and 1500 harvests; `rb_view_bytes` on card tiles in view
//! memory, `rb_view_alias_bytes` on those whose physical page is shown at two
//! or more bound tiles. Gauges: `both_dirty_ever_mb`, `both_changed_ever_mb`,
//! `both_dirty_recent_mb`, `both_changed_recent_mb` (the sets' sizes),
//! `card_view_tiles`, `card_view_alias_tiles`, `card_view_alias_card_tiles`
//! (two or more of the bound aliases are card tiles).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Who forced a tile, or dropped its "last sent" (one bit each in the
/// spine's forced set).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Src {
    /// `Card::bind_many`: tiles it bound in this call.
    BindNew,
    /// `Card::bind_many`: tiles of its ranges that were bound already.
    BindAgain,
    /// `Spine::track` (a texture's memory).
    Track,
    /// `Spine::put_back`: a sync list that was not recorded.
    PutBack,
    /// The harvest's own put-back: the upload ring was full.
    RingFull,
    /// `memory::abandon`: a harvest that panicked or that nobody took.
    Abandon,
    /// A written range with no readback entry left (`readback::written`).
    NoEntry,
    /// A written range whose readback copy was not recorded.
    NotOk,
    /// A recording dropped before its translation finished.
    RecorderDrop,
    /// A host list that did not close.
    ListFailed,
    /// `memory::resend` from anywhere else.
    Resend,
    /// Texture uploads not recorded (`texture::upload`).
    TextureLost,
    /// A texture subresource with no upload room.
    TextureNoRoom,
    /// `memory::force` from anywhere else.
    Force,
    /// The kernel wrote title memory (`KernelWrite` dropped).
    KernelWrite,
    /// `title_memory_allocated`.
    Allocated,
    /// `title_memory_remapped`.
    Remapped,
    /// `title_memory_written`.
    Written,
    /// `memory::writing`.
    Writing,
    /// `title_memory_freed` (drops "last sent" only).
    Freed,
    /// `title_memory_unmapping` (drops "last sent" only).
    Unmapping,
    /// A card-side copy that was not recorded (drops "last sent" only).
    CopyFailed,
    /// Tests and callers with no source of their own.
    Other,
}

pub(crate) const SOURCES: usize = Src::Other as usize + 1;

const SRC_NAMES: [&str; SOURCES] = [
    "bind_new",
    "bind_again",
    "track",
    "put_back",
    "ring_full",
    "abandon",
    "no_entry",
    "not_ok",
    "recorder_drop",
    "list_failed",
    "resend",
    "texture_lost",
    "texture_no_room",
    "force",
    "kernel_write",
    "allocated",
    "remapped",
    "written",
    "writing",
    "freed",
    "unmapping",
    "copy_failed",
    "other",
];

impl Src {
    pub(crate) const fn bit(self) -> u32 {
        1 << self as usize
    }
}

/// The per-source groups of the line.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum By {
    Asked,
    Forgot,
    Taken,
    Diffed,
}
const GROUPS: usize = By::Diffed as usize + 1;
const GROUP_NAMES: [&str; GROUPS] = ["forced_asked:", "forgot:", "forced_taken:", "forced_diffed:"];

static BY: [[AtomicU64; SOURCES]; GROUPS] = [const { [const { AtomicU64::new(0) }; SOURCES] }; GROUPS];

/// Adds `n` tiles to group `by` for `src`.
#[inline]
pub(crate) fn by(by: By, src: Src, n: u64) {
    BY[by as usize][src as usize].fetch_add(n, Relaxed);
}

/// Adds `n` tiles to group `by` for every source in `mask`.
pub(crate) fn by_mask(by: By, mask: u32, n: u64) {
    for (k, c) in BY[by as usize].iter().enumerate() {
        if mask & (1 << k) != 0 {
            c.fetch_add(n, Relaxed);
        }
    }
}

/// The plain counters, in the line's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum N {
    /// `request_harvest` calls.
    Asks,
    /// Harvests whose plan was counted here.
    Plans,
    /// Card tiles diffed against "last sent", by how they came to the
    /// harvest (forced beats view guard beats write watch), and the sync
    /// copies their diffs made.
    DiffForced,
    DiffViews,
    DiffWatched,
    DiffForcedCopies,
    DiffViewsCopies,
    DiffWatchedCopies,
    /// Card tiles sent whole because they had no "last sent".
    CardFirst,
    /// Tiles put back because the upload ring was full.
    RingFullTiles,
    /// Sync copies on card tiles by length in bytes, their bytes, and the
    /// distinct dwords the copies of at most 256 bytes touch (one scatter
    /// record each) with those copies' bytes.
    Run4,
    Run16,
    Run64,
    Run256,
    RunOver,
    CardCopyBytes,
    ScatterDwords,
    ScatterBytes,
    /// Plans of over [`BIG_PLAN`] copies.
    BigPlans,
    /// Readback, per harvest: written ranges taken from the hand-over
    /// (unioned), those not read back because no region holds them, entries
    /// made and their bytes, readback lists recorded.
    RbRanges,
    RbUnknown,
    RbEntries,
    RbEntryBytes,
    RbLists,
    /// Written ranges that got no readback (the tiles go up whole and the
    /// card's results there are lost): no entry left, or no copy recorded.
    RbNoEntry,
    RbNoEntryBytes,
    RbNotOk,
    RbNotOkBytes,
    /// Bytes landings stored into title memory.
    RbStoredBytes,
    /// `Card::bind_many` with `VICTORY_BIND_FORCE_NEW=1`: tiles bound
    /// already that were not forced again.
    BindAgainSkipped,
    /// Written ranges declared at translation, per stage of each recorded
    /// draw or dispatch (before the per-piece union), under today's rule:
    /// root unordered views, table unordered views; and card-route copies.
    DeclRoot,
    DeclRootBytes,
    DeclTable,
    DeclTableBytes,
    DeclCopy,
    DeclCopyBytes,
    /// The same if only views a program stores through were declared.
    SetRoot,
    SetRootBytes,
    SetTable,
    SetTableBytes,
    /// What each piece hands to the readback after its ranges are merged
    /// (ranges, bytes): under today's rule, and under the write-set rule
    /// (copies in both).
    DeclPieceRanges,
    DeclPieceBytes,
    SetPieceRanges,
    SetPieceBytes,
    /// Stages of recorded draws and dispatches whose program stores; of
    /// them, those whose write set is unknown (every view counted written).
    StoreStages,
    UnknownStages,
    /// The "both" set, per harvest: bytes of its readback ranges; of them,
    /// in parts of card tiles the title ever dirtied, ever changed, dirtied
    /// within 300 harvests, changed within 300; dirtied within 60, 300, 1500;
    /// on card tiles in view memory, and on those whose page has two or
    /// more bound aliases.
    RbDeclBytes,
    RbDirtyEverBytes,
    RbChangedEverBytes,
    RbDirtyRecentBytes,
    RbChangedRecentBytes,
    RbDirtyR60Bytes,
    RbDirtyR300Bytes,
    RbDirtyR1500Bytes,
    RbViewBytes,
    RbViewAliasBytes,
}
const COUNT: usize = N::RbViewAliasBytes as usize + 1;

const NAMES: [&str; COUNT] = [
    "asks",
    "plans",
    "diff_forced",
    "diff_views",
    "diff_watched",
    "diff_forced_copies",
    "diff_views_copies",
    "diff_watched_copies",
    "card_first",
    "ring_full_tiles",
    "run_le4",
    "run_le16",
    "run_le64",
    "run_le256",
    "run_gt256",
    "card_copy_bytes",
    "scatter_dwords",
    "scatter_bytes",
    "big_plans",
    "rb_ranges",
    "rb_unknown",
    "rb_entries",
    "rb_entry_bytes",
    "rb_lists",
    "rb_no_entry",
    "rb_no_entry_bytes",
    "rb_not_ok",
    "rb_not_ok_bytes",
    "rb_stored_bytes",
    "bind_again_skipped",
    "decl_root",
    "decl_root_bytes",
    "decl_table",
    "decl_table_bytes",
    "decl_copy",
    "decl_copy_bytes",
    "set_root",
    "set_root_bytes",
    "set_table",
    "set_table_bytes",
    "decl_piece_ranges",
    "decl_piece_bytes",
    "set_piece_ranges",
    "set_piece_bytes",
    "store_stages",
    "unknown_stages",
    "rb_decl_bytes",
    "rb_dirty_ever_bytes",
    "rb_changed_ever_bytes",
    "rb_dirty_recent_bytes",
    "rb_changed_recent_bytes",
    "rb_dirty_r60_bytes",
    "rb_dirty_r300_bytes",
    "rb_dirty_r1500_bytes",
    "rb_view_bytes",
    "rb_view_alias_bytes",
];

/// Adds what a harvest's readback ranges cover to the line's counters.
pub(crate) fn readback(c: &super::harvest::ReadbackCounts) {
    add(N::RbDeclBytes, c.decl);
    add(N::RbDirtyEverBytes, c.dirty_ever);
    add(N::RbChangedEverBytes, c.changed_ever);
    add(N::RbDirtyRecentBytes, c.dirty_within[1]);
    add(N::RbChangedRecentBytes, c.changed_recent);
    add(N::RbDirtyR60Bytes, c.dirty_within[0]);
    add(N::RbDirtyR300Bytes, c.dirty_within[1]);
    add(N::RbDirtyR1500Bytes, c.dirty_within[2]);
    add(N::RbViewBytes, c.view);
    add(N::RbViewAliasBytes, c.view_alias);
}

/// The line's gauges: the mirror cursor, the card tiles, the "both" set and
/// the card tiles in view memory.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Gauges {
    pub cursor: u64,
    pub card_tiles: usize,
    pub both: super::harvest::BothGauges,
}

static TOTALS: [AtomicU64; COUNT] = [const { AtomicU64::new(0) }; COUNT];

/// Adds `n` to `counter` (one relaxed add).
#[inline]
pub(crate) fn add(counter: N, n: u64) {
    TOTALS[counter as usize].fetch_add(n, Relaxed);
}

/// A plan of more copies than this is said before its sync list is recorded.
pub(crate) const BIG_PLAN: usize = 50_000;

/// The run-length classes of sync copies on card tiles: at most 4, 16, 64,
/// 256 bytes, and longer.
pub(crate) const RUN_CLASSES: usize = 5;

/// The class of a copy of `len` bytes.
pub(crate) fn run_class(len: u64) -> usize {
    match len {
        0..=4 => 0,
        5..=16 => 1,
        17..=64 => 2,
        65..=256 => 3,
        _ => 4,
    }
}

/// What a harvest counted of its plan (carried on `harvest::Plan`, so the
/// native tests read it; [`plan`] adds it to the line's counters).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PlanCounts {
    /// Card tiles diffed and the copies of their diffs: forced, view guard,
    /// write watch.
    pub diffed: [u64; 3],
    pub diffed_copies: [u64; 3],
    /// Card tiles sent whole for want of "last sent".
    pub card_first: u64,
    /// Tiles put back for want of ring room.
    pub ring_full: u64,
    /// Copies on card tiles by [`run_class`], and their bytes.
    pub runs: [u64; RUN_CLASSES],
    pub card_copy_bytes: u64,
    /// Distinct dwords touched by card-tile copies of at most 256 bytes, and
    /// those copies' bytes.
    pub scatter_dwords: u64,
    pub scatter_bytes: u64,
    /// Forced tiles the harvest looked at, and those of them diffed as card
    /// tiles, by source.
    pub forced_taken: [u64; SOURCES],
    pub forced_diffed: [u64; SOURCES],
}

impl PlanCounts {
    /// Counts one sync copy of bytes `[a, b)` of a card tile. `last_dword`:
    /// the last dword of the tile counted so far (copies come in rising
    /// order within a tile; `None` at each tile's start).
    pub(crate) fn card_copy(&mut self, a: usize, b: usize, last_dword: &mut Option<usize>) {
        let len = (b - a) as u64;
        self.runs[run_class(len)] += 1;
        self.card_copy_bytes += len;
        if len <= 256 && b > a {
            let (lo, hi) = (a / 4, (b - 1) / 4);
            let lo = last_dword.map_or(lo, |l| lo.max(l + 1));
            if hi >= lo {
                self.scatter_dwords += (hi - lo + 1) as u64;
            }
            *last_dword = Some(last_dword.map_or(hi, |l| l.max(hi)));
            self.scatter_bytes += len;
        }
    }

    /// The plan's size for a log line: `run_le4 .. run_gt256`, the scatter
    /// dwords.
    pub(crate) fn shown(&self) -> String {
        format!(
            "run_le4 {} run_le16 {} run_le64 {} run_le256 {} run_gt256 {} card_copy_bytes {} scatter_dwords {} scatter_bytes {}",
            self.runs[0], self.runs[1], self.runs[2], self.runs[3], self.runs[4], self.card_copy_bytes, self.scatter_dwords, self.scatter_bytes
        )
    }
}

/// Adds a finished plan's counts to the line's counters.
pub(crate) fn plan(c: &PlanCounts, copies: usize) {
    add(N::Plans, 1);
    add(N::DiffForced, c.diffed[0]);
    add(N::DiffViews, c.diffed[1]);
    add(N::DiffWatched, c.diffed[2]);
    add(N::DiffForcedCopies, c.diffed_copies[0]);
    add(N::DiffViewsCopies, c.diffed_copies[1]);
    add(N::DiffWatchedCopies, c.diffed_copies[2]);
    add(N::CardFirst, c.card_first);
    add(N::RingFullTiles, c.ring_full);
    add(N::Run4, c.runs[0]);
    add(N::Run16, c.runs[1]);
    add(N::Run64, c.runs[2]);
    add(N::Run256, c.runs[3]);
    add(N::RunOver, c.runs[4]);
    add(N::CardCopyBytes, c.card_copy_bytes);
    add(N::ScatterDwords, c.scatter_dwords);
    add(N::ScatterBytes, c.scatter_bytes);
    if copies > BIG_PLAN {
        add(N::BigPlans, 1);
    }
    for k in 0..SOURCES {
        if c.forced_taken[k] != 0 {
            BY[By::Taken as usize][k].fetch_add(c.forced_taken[k], Relaxed);
        }
        if c.forced_diffed[k] != 0 {
            BY[By::Diffed as usize][k].fetch_add(c.forced_diffed[k], Relaxed);
        }
    }
}

type Snapshot = ([u64; COUNT], [[u64; SOURCES]; GROUPS]);

fn snapshot() -> Snapshot {
    (std::array::from_fn(|i| TOTALS[i].load(Relaxed)), std::array::from_fn(|g| std::array::from_fn(|k| BY[g][k].load(Relaxed))))
}

/// The line for one interval; None when nothing was counted in it.
fn shown(now: &Snapshot, before: &Snapshot, new_frames: u64, gauges: &Gauges, windows: Option<&[(u64, u64)]>) -> Option<String> {
    use std::fmt::Write as _;
    let moved = (0..COUNT).any(|i| now.0[i] != before.0[i]) || (0..GROUPS).any(|g| now.1[g] != before.1[g]);
    if !moved {
        return None;
    }
    let mut s = format!("memory instr: frames +{new_frames} cursor_mb {:.1} card_tiles {} |", gauges.cursor as f64 / 1e6, gauges.card_tiles);
    for i in 0..COUNT {
        let _ = write!(s, " {} {}", NAMES[i], now.0[i].saturating_sub(before.0[i]));
    }
    for g in 0..GROUPS {
        let _ = write!(s, " | {}", GROUP_NAMES[g]);
        for k in 0..SOURCES {
            let _ = write!(s, " {} {}", SRC_NAMES[k], now.1[g][k].saturating_sub(before.1[g][k]));
        }
    }
    let b = &gauges.both;
    let _ = write!(
        s,
        " | both_dirty_ever_mb {:.1} both_changed_ever_mb {:.1} both_dirty_recent_mb {:.1} both_changed_recent_mb {:.1} card_view_tiles {} card_view_alias_tiles {} card_view_alias_card_tiles {}",
        b.sets[0] as f64 / 1e6,
        b.sets[1] as f64 / 1e6,
        b.sets[2] as f64 / 1e6,
        b.sets[3] as f64 / 1e6,
        b.view_tiles,
        b.view_alias_tiles,
        b.view_alias_card_tiles
    );
    if let Some(w) = windows {
        s.push_str(" | card_windows");
        if w.is_empty() {
            s.push_str(" none");
        }
        for (window, tiles) in w {
            let _ = write!(s, " {window}:{tiles}");
        }
    }
    Some(s)
}

/// Card-written tiles per 1 GiB mirror window, the non-empty ones in order
/// (`mirror_offsets`: each card tile's mirror byte offset).
pub(crate) fn windows(mirror_offsets: impl Iterator<Item = u64>) -> Vec<(u64, u64)> {
    let mut w = std::collections::BTreeMap::new();
    for m in mirror_offsets {
        *w.entry(m >> 30).or_insert(0u64) += 1;
    }
    w.into_iter().collect()
}

/// Logs the line (every second, from `memory::watch`). `gauges` gives the
/// gauges; `card_windows` the windows, asked at most every 5 s.
pub(crate) fn line(gauges: impl FnOnce() -> Gauges, card_windows: impl FnOnce() -> Vec<(u64, u64)>) {
    static LAST: std::sync::Mutex<Option<(Snapshot, u64, u64)>> = std::sync::Mutex::new(None);
    let now = snapshot();
    let frames = crate::frame::current();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let (before, frames_before, ticks) = last.take().unwrap_or((([0; COUNT], [[0; SOURCES]; GROUPS]), frames, 0));
    let moved = now != before;
    // (The gauges walk the card tiles: only for a line that will be shown.)
    let g = if moved { gauges() } else { Gauges::default() };
    let w = (ticks % 5 == 4).then(card_windows);
    if let Some(l) = shown(&now, &before, frames.saturating_sub(frames_before), &g, w.as_deref()) {
        tracing::info!(target: "memory", "{l}");
    }
    *last = Some((now, frames, ticks + 1));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cover_every_counter_and_source() {
        // (The arrays' lengths are the enums' by type; the names are distinct.)
        let mut names: Vec<&str> = NAMES.iter().chain(&SRC_NAMES).copied().collect();
        names.sort_unstable();
        let n = names.len();
        names.dedup();
        assert_eq!(names.len(), n, "a name is used twice");
        assert_eq!(NAMES[N::UnknownStages as usize], "unknown_stages");
        assert_eq!(NAMES[N::RbStoredBytes as usize], "rb_stored_bytes");
        assert_eq!(SRC_NAMES[Src::Other as usize], "other");
        assert_eq!(SRC_NAMES[Src::BindAgain as usize], "bind_again");
        assert!(SOURCES <= 32, "a source is one bit of a u32");
    }

    #[test]
    fn run_classes_are_the_asked_limits() {
        assert_eq!([1, 4, 5, 16, 17, 64, 65, 256, 257, 65536].map(run_class), [0, 0, 1, 1, 2, 2, 3, 3, 4, 4]);
    }

    #[test]
    fn scatter_dwords_are_counted_once_each() {
        let mut c = PlanCounts::default();
        let mut last = None;
        // Bytes 1..3 (dword 0), 3..9 (dwords 0-2: 0 counted already), 12..13 (dword 3).
        c.card_copy(1, 3, &mut last);
        c.card_copy(3, 9, &mut last);
        c.card_copy(12, 13, &mut last);
        assert_eq!(c.scatter_dwords, 4);
        assert_eq!(c.scatter_bytes, 9);
        // A long copy is no scatter record.
        c.card_copy(1024, 1024 + 257, &mut last);
        assert_eq!((c.scatter_dwords, c.runs), (4, [2, 1, 0, 0, 1]));
        assert_eq!(c.card_copy_bytes, 9 + 257);
    }

    #[test]
    fn the_line_shows_every_counter_and_is_silent_when_nothing_moved() {
        let zero: Snapshot = ([0; COUNT], [[0; SOURCES]; GROUPS]);
        assert!(shown(&zero, &zero, 3, &Gauges::default(), None).is_none());
        let mut now = zero;
        now.0[N::Asks as usize] = 7;
        now.1[By::Taken as usize][Src::BindAgain as usize] = 200;
        let mut g = Gauges { cursor: 5 << 30, card_tiles: 12, ..Gauges::default() };
        g.both.sets = [8_000_000, 4_000_000, 2_000_000, 1_000_000];
        (g.both.view_tiles, g.both.view_alias_tiles, g.both.view_alias_card_tiles) = (9, 5, 2);
        let l = shown(&now, &zero, 30, &g, Some(&[(0, 3), (4, 9)])).unwrap();
        for name in NAMES {
            assert!(l.contains(&format!(" {name} ")), "{name} missing from {l}");
        }
        assert!(l.starts_with("memory instr: frames +30 cursor_mb 5368.7 card_tiles 12 | asks 7 "), "{l}");
        assert!(l.contains("| forced_taken: bind_new 0 bind_again 200 track 0"), "{l}");
        assert!(l.ends_with("| card_windows 0:3 4:9"), "{l}");
        assert!(
            l.contains("| both_dirty_ever_mb 8.0 both_changed_ever_mb 4.0 both_dirty_recent_mb 2.0 both_changed_recent_mb 1.0 card_view_tiles 9 card_view_alias_tiles 5 card_view_alias_card_tiles 2 |"),
            "{l}"
        );
        assert_eq!(NAMES[N::RbViewAliasBytes as usize], "rb_view_alias_bytes");
        assert_eq!(NAMES[N::RbDeclBytes as usize], "rb_decl_bytes");
    }

    #[test]
    fn windows_are_one_gib_of_mirror() {
        assert_eq!(windows([0, 65536, (1 << 30) - 65536, 5 << 30].into_iter()), vec![(0, 3), (5, 1)]);
    }
}
