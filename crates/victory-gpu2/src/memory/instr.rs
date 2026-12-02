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
//! After the per-source groups: `rb_max_entry_bytes` and
//! `rb_max_entry_stored_bytes`, the largest single readback entry landed
//! since the last line and the most one entry stored (gauges).
//!
//! **The costly ones are behind `VICTORY_INSTR=1`** ([`on`], off by default):
//! the gauges that walk every card tile (`both_*`, `card_view_*`,
//! `card_windows`: left off the line without it), the per-harvest walk of
//! the readback ranges (`rb_decl_bytes` to `rb_view_alias_bytes`: 0 without
//! it) and translation's per-draw counts (`decl_root` to `set_table_bytes`,
//! `set_piece_*`, `store_stages`, `unknown_stages`: 0 without it).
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
    /// (Not used since 2.8b: a written range with no readback entry left is
    /// carried, not forced. The name stays on the line.)
    NoEntry,
    /// A written range that cannot be read back at all (`narrow::read_back`).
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
    /// A compare's out buffer that cannot be trusted (`narrow::land_set`):
    /// the card results it took into the reference are gone.
    CompareLost,
    /// Merge mode (`harvest::merge`): a landing left bytes to the title (it stored there while the card's
    /// write was in flight): the tile goes up again.
    MergeKept,
    /// Merge mode: title memory of a found block could not be read (drops the base; the tile goes up whole).
    MergeUnread,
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
    "compare_lost",
    "merge_kept",
    "merge_unread",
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
    /// Written ranges (pieces) with no readback entry left (carried: they
    /// are in `rb_carried` too), and those that cannot be read back at all
    /// (`rb_not_ok`: the tiles go up whole and the card's results there are
    /// lost).
    RbNoEntry,
    RbNoEntryBytes,
    RbNotOk,
    RbNotOkBytes,
    /// Written ranges (pieces) not read back by the harvest that took them
    /// and handed to the next one (`narrow::read_back`): no staging room, no
    /// entry left (those are in `rb_no_entry` too), or the list not recorded.
    /// Nothing is forced for them.
    RbCarried,
    RbCarriedBytes,
    /// Bytes landings stored into title memory.
    RbStoredBytes,
    /// Bytes of written entries a landing did **not** store, because only a
    /// whole store could have taken them (`Spine::land_as`): all of them;
    /// those on tiles with no "last sent"; those on tiles a later harvest
    /// sent whole. The card's results there are lost; title memory stays.
    RbWholeSkippedBytes,
    RbWholeSkippedNoSentBytes,
    RbWholeSkippedWholeUndoBytes,
    /// The card side's always-on guards: copies, scatter pieces and readback
    /// entries left out because their range would pass the mirror, the ring
    /// or the staging (must be 0; each one is an error line too).
    GuardRefused,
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
    /// With the card-side compare on: bytes of written ranges read back
    /// whole because their tile has no ready slot of the reference (no room
    /// in it, its whole send not yet on the card, "last sent" dropped).
    RbNorefBytes,
    /// Title copies that found no readback staging room when they were
    /// recorded (`Card::record_copy`; before 2.8b's second review they were
    /// dropped). Card-route copies made with no readback entry of their own
    /// (the harvest's readback brings the result back), and their bytes;
    /// copies whose unmirrored destination was bound so that they could go
    /// that way; copies that fell back to a CPU copy at the landing because
    /// the destination could not be bound, and their bytes.
    CopyCarried,
    CopyCarriedBytes,
    CopyBoundDest,
    CopyCpuFallback,
    CopyCpuFallbackBytes,
    /// Card tile labels (2.8d, `harvest::Label`): seal attempts on new card
    /// tiles of a harvest's readback ranges; tiles sealed (card-only); tiles
    /// not sealed this time, by why (no "last sent" yet or a whole undo
    /// entry, on a fixed readback entry, tracked, dirtied by the title within
    /// RECENT harvests, a view page shown at two or more addresses, a view
    /// page not clean (dirty, unguarded, the kernel's), a private tile dirty
    /// when sealed, write watching or protection failed).
    SealTries,
    Sealed,
    SealNoSent,
    SealListed,
    SealTracked,
    SealRecent,
    SealAlias,
    SealViewBusy,
    SealDirty,
    SealFailed,
    /// Bytes of readback ranges left out because their tile is sealed (no
    /// readback, no compare).
    SealedSkipBytes,
    /// Landings: bytes on sealed tiles not stored; bytes on tiles fetched
    /// since the landing's harvest was sent (the fetch brought them).
    LandSkipSealedBytes,
    LandSkipFetchedBytes,
    /// Harvests: sealed tiles named dirty or forced and left alone (the
    /// mirror holds everything there).
    HarvestSkipSealed,
    /// Fetches (a sealed tile unsealed: the mirror tile copied to title
    /// memory, a wait on the card), by who asked: a title thread's access,
    /// an unmapping of its only address, a kernel or DMA write, a track;
    /// the wait in ns; fetches that failed (the tile stays sealed); accesses
    /// of ours to a sealed tile (refused: a bug if not 0).
    Fetches,
    FetchFault,
    FetchUnmap,
    FetchKernel,
    FetchTrack,
    FetchNs,
    FetchFailed,
    SealedOurs,
    /// Of `sealed`: view pages shown at other addresses too (no mirror tile
    /// there), sealed at all of them.
    SealedAliased,
    /// Sealed tiles a non-faulting write (a DMA) wrote into: fetched with
    /// the written bytes kept (the title's).
    SealedOverwritten,
    /// Tiles a harvest put back because their page is sealed for another
    /// tile (fetched by the worker before the next harvest).
    SealedPutBack,
    /// DMA writes into a sealed tile whose fetch failed or could not be
    /// asked (the card's bytes will be stored over them at the next fetch).
    SealedDmaLost,
    /// The 2.8j census, per harvest: bytes of the handed readback union
    /// (before the labels) and of it the bytes the previous harvest's union
    /// covered too; the same after the labels (what is read back or
    /// compared). Harvests by the asks they served: 1, 2, 3, 4 or more.
    RbUnionBytes,
    RbUnionRepeatBytes,
    RbKeptBytes,
    RbKeptRepeatBytes,
    Served1,
    Served2,
    Served3,
    Served4,
}
const COUNT: usize = N::Served4 as usize + 1;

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
    "rb_carried",
    "rb_carried_bytes",
    "rb_stored_bytes",
    "rb_whole_skipped_bytes",
    "rb_whole_skipped_no_sent_bytes",
    "rb_whole_skipped_whole_undo_bytes",
    "guard_refused",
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
    "rb_noref_bytes",
    "copy_carried",
    "copy_carried_bytes",
    "copy_bound_dest",
    "copy_cpu_fallback",
    "copy_cpu_fallback_bytes",
    "seal_tries",
    "sealed",
    "seal_no_sent",
    "seal_listed",
    "seal_tracked",
    "seal_recent",
    "seal_alias",
    "seal_view_busy",
    "seal_dirty",
    "seal_failed",
    "sealed_skip_bytes",
    "land_skip_sealed_bytes",
    "land_skip_fetched_bytes",
    "harvest_skip_sealed",
    "fetches",
    "fetch_fault",
    "fetch_unmap",
    "fetch_kernel",
    "fetch_track",
    "fetch_ns",
    "fetch_failed",
    "sealed_ours",
    "sealed_aliased",
    "sealed_overwritten",
    "sealed_put_back",
    "sealed_dma_lost",
    "rb_union_bytes",
    "rb_union_repeat_bytes",
    "rb_kept_bytes",
    "rb_kept_repeat_bytes",
    "served_1",
    "served_2",
    "served_3",
    "served_4plus",
];

// ---- 2.8j census: why the line asks a harvest ----

/// Why the line asked for a harvest (`memory::request_harvest_why`; the
/// 2.8j census, counters only). The paths of `line/order.rs`:
/// - **A**, a submission unfolds (one ask each), by what released it last:
///   nothing (unfolded at its first look), its own translation, a fence
///   wait ahead met as the title sees it, set by our landing (`card`) or by
///   the CPU's `Signal` (`cpu`), a fence wait met by order only (its signal
///   sent, not landed), a piece ahead that stood at its harvest gate only,
///   or at a value gate. Each `_begun` when a harvest had already begun
///   since the title's call (for `cpu`: since that wait went), so a begun
///   harvest covers it.
/// - **B1**, a piece never blocked whose value gate is seen met after the
///   unfold; **B2**, a piece blocked on a gate at some time (its submission's
///   harvest was dropped), met at last by order only (`b2_order`) or seen;
///   **B3**, a piece whose gate fell after its ask. A seen gate by what
///   memory holds: what a store of ours not yet landed would store too
///   (`pending`), the last value our landing stored there (`landed`), other.
/// - **C**, `flush`: the batch wrote and every queue is empty; **D**,
///   carried ranges; `other`: callers outside the line (the harness).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum AskWhy {
    ANothing,
    ANothingBegun,
    ATranslate,
    ATranslateBegun,
    AFenceCard,
    AFenceCardBegun,
    AFenceCpu,
    AFenceCpuBegun,
    AFenceOrder,
    AFenceOrderBegun,
    APieceHarvest,
    APieceHarvestBegun,
    APieceValue,
    APieceValueBegun,
    B1Pending,
    B1Landed,
    B1Other,
    B2Order,
    B2SeenPending,
    B2SeenLanded,
    B2SeenOther,
    B3Order,
    B3Seen,
    Flush,
    Carried,
    Other,
}

pub(crate) const WHYS: usize = AskWhy::Other as usize + 1;

const WHY_NAMES: [&str; WHYS] = [
    "a_nothing",
    "a_nothing_begun",
    "a_translate",
    "a_translate_begun",
    "a_fence_card",
    "a_fence_card_begun",
    "a_fence_cpu",
    "a_fence_cpu_begun",
    "a_fence_order",
    "a_fence_order_begun",
    "a_piece_harvest",
    "a_piece_harvest_begun",
    "a_piece_value",
    "a_piece_value_begun",
    "b1_pending",
    "b1_landed",
    "b1_other",
    "b2_order",
    "b2_seen_pending",
    "b2_seen_landed",
    "b2_seen_other",
    "b3_order",
    "b3_seen",
    "c_flush",
    "d_carried",
    "other",
];

impl AskWhy {
    /// Its bit in a harvest's mask.
    pub(crate) const fn bit(self) -> u32 {
        1 << self as usize
    }

    /// An A reason: `class` 0 nothing, 1 translation, 2 fence (card), 3 fence
    /// (CPU), 4 fence (order), 5 piece at its harvest, 6 piece at a value.
    pub(crate) const fn unfold(class: usize, begun: bool) -> AskWhy {
        const A: [AskWhy; 14] = [
            AskWhy::ANothing,
            AskWhy::ANothingBegun,
            AskWhy::ATranslate,
            AskWhy::ATranslateBegun,
            AskWhy::AFenceCard,
            AskWhy::AFenceCardBegun,
            AskWhy::AFenceCpu,
            AskWhy::AFenceCpuBegun,
            AskWhy::AFenceOrder,
            AskWhy::AFenceOrderBegun,
            AskWhy::APieceHarvest,
            AskWhy::APieceHarvestBegun,
            AskWhy::APieceValue,
            AskWhy::APieceValueBegun,
        ];
        A[(class % 7) * 2 + begun as usize]
    }
}

static WHY: [AtomicU64; WHYS] = [const { AtomicU64::new(0) }; WHYS];

/// One ask, for `why` (one relaxed add).
#[inline]
pub(crate) fn asked(why: AskWhy) {
    WHY[why as usize].fetch_add(1, Relaxed);
}

/// Harvests by the mask of the reasons of the asks they served, since the
/// last line (once a harvest, on the worker; a short list).
static MASKS: std::sync::Mutex<Vec<(u32, u64)>> = std::sync::Mutex::new(Vec::new());

/// A harvest began that serves `served` asks whose reasons are `mask`.
pub(crate) fn harvest_mask(mask: u32, served: u64) {
    add(
        match served {
            0 | 1 => N::Served1,
            2 => N::Served2,
            3 => N::Served3,
            _ => N::Served4,
        },
        1,
    );
    count_mask(&mut MASKS.lock().unwrap_or_else(|e| e.into_inner()), mask);
}

fn count_mask(m: &mut Vec<(u32, u64)>, mask: u32) {
    match m.iter_mut().find(|(k, _)| *k == mask) {
        Some((_, n)) => *n += 1,
        None => m.push((mask, 1)),
    }
}

/// Bytes of `a` that `b` covers too (both by address, overlapping ranges
/// merged: `narrow::union`'s shape). O(len a + len b).
pub(crate) fn overlap(a: &[(u64, u64)], b: &[(u64, u64)]) -> u64 {
    let (mut i, mut j, mut n) = (0, 0, 0u64);
    while i < a.len() && j < b.len() {
        let (a0, a1) = (a[i].0, a[i].0.saturating_add(a[i].1));
        let (b0, b1) = (b[j].0, b[j].0.saturating_add(b[j].1));
        let (lo, hi) = (a0.max(b0), a1.min(b1));
        if lo < hi {
            n += hi - lo;
        }
        if a1 <= b1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    n
}

/// A harvest's readback ranges (`kept`: after the labels, else the handed
/// union before them): their bytes, and those the previous harvest's ranges
/// of the same kind covered too.
pub(crate) fn readback_union(ranges: &[(u64, u64)], kept: bool) {
    static PREV: [std::sync::Mutex<Vec<(u64, u64)>>; 2] = [const { std::sync::Mutex::new(Vec::new()) }; 2];
    let mut prev = PREV[kept as usize].lock().unwrap_or_else(|e| e.into_inner());
    let bytes: u64 = ranges.iter().map(|r| r.1).sum();
    let repeat = overlap(ranges, &prev);
    let (b, r) = if kept { (N::RbKeptBytes, N::RbKeptRepeatBytes) } else { (N::RbUnionBytes, N::RbUnionRepeatBytes) };
    add(b, bytes);
    add(r, repeat);
    prev.clear();
    prev.extend_from_slice(ranges);
}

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

/// The line's gauges: the mirror cursor, the card tiles, and (only with
/// [`on`]) the "both" set and the card tiles in view memory.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Gauges {
    pub cursor: u64,
    pub card_tiles: usize,
    pub both: Option<super::harvest::BothGauges>,
    /// The largest single readback entry landed since the last line, and
    /// the most one entry stored into title memory (bytes).
    pub max_entry: u64,
    pub max_entry_stored: u64,
    /// Sealed card tiles now; sealed view pages lost without a fetch, and
    /// dirty marks on sealed pages the harvest dropped, since the start
    /// (2.8d; the physical counts when the lock was free).
    pub sealed: u64,
    pub sealed_lost: u64,
    pub sealed_dropped: u64,
}

static MAX_ENTRY: AtomicU64 = AtomicU64::new(0);
static MAX_ENTRY_STORED: AtomicU64 = AtomicU64::new(0);

/// A readback entry of `len` bytes landed and stored `stored` of them (for
/// `rb_max_entry_bytes` and `rb_max_entry_stored_bytes`: the largest of each
/// since the last line. A written entry stores only what differs from "last
/// sent": one that stores most of a large range is worth a look).
pub(crate) fn landed_entry(len: u64, stored: u64) {
    MAX_ENTRY.fetch_max(len, Relaxed);
    MAX_ENTRY_STORED.fetch_max(stored, Relaxed);
}

/// Whether the costly instruments run (`VICTORY_INSTR=1`; off by default,
/// read once): the once-a-second gauges that walk every card tile under the
/// spine's locks (`both_*`, `card_view_*`, `card_windows`), the per-harvest
/// walk of the readback ranges (`rb_decl_bytes` to `rb_view_alias_bytes`),
/// and translation's per-draw counts (`decl_root` to `set_table_bytes`,
/// `set_piece_*`, `store_stages`, `unknown_stages`). Without it those read 0
/// (the gauges are left off the line) and nothing of them runs: no walk, and
/// nothing per draw. Every other counter is one add where the work is, per
/// harvest, per piece or per landing, and stays on.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_INSTR").is_ok_and(|v| v == "1");
        if on {
            tracing::warn!(target: "memory", "memory: VICTORY_INSTR=1: the costly instruments run (card-tile walks once a second and per harvest, per-draw counts in translation)");
        }
        on
    })
}

static TOTALS: [AtomicU64; COUNT] = [const { AtomicU64::new(0) }; COUNT];

/// The total of `counter` since start.
pub(crate) fn total(counter: N) -> u64 {
    TOTALS[counter as usize].load(Relaxed)
}

/// (2.8l frame trace) Asks so far for the reason `i` (an `AskWhy` as usize), and its name.
pub(crate) fn why_total(i: usize) -> u64 {
    WHY[i].load(Relaxed)
}

pub(crate) fn why_name(i: usize) -> &'static str {
    WHY_NAMES[i]
}

/// Adds `n` to `counter` (one relaxed add).
#[inline]
pub(crate) fn add(counter: N, n: u64) {
    TOTALS[counter as usize].fetch_add(n, Relaxed);
}

/// The card time of one landed list of ours from its four timestamps
/// (before its opening barrier, after it, after the barrier behind its
/// copies, at its end), in the timestamps' unit: (sync copies, sync drain,
/// readback copies, readback drain, scatter pass).
/// - A sync list: copies from stamp 1 to 2, the scatter pass from 2 to 3.
/// - A readback list: its copies and closing barrier from stamp 1 to 3.
/// - Either: stamp 0 to 1 is the work sent before the list draining at its
///   opening barrier, which is not ours ("drain").
///
/// Stamps out of order (never written) count nothing.
pub(crate) fn list_ticks(stamps: [u64; 4], readback: bool) -> [u64; 5] {
    let [a, b, c, d] = stamps;
    if !(a <= b && b <= c && c <= d) {
        return [0; 5];
    }
    if readback { [0, 0, d - b, b - a, 0] } else { [c - b, b - a, 0, 0, d - c] }
}

/// The card time of a landed readback list that carries a compare, from its
/// four timestamps (before its opening barrier; after the counter is zeroed
/// and the barrier behind that; after the barrier behind the dispatches; at
/// its end): (the compare, the copies to staging, the drain). The compare
/// and the copies are our own passes (`compare_ms`, `readback_card_ms`, both
/// in `card_ms`); the drain is the earlier work, in no budget. Stamps out of
/// order (never written) count nothing.
pub(crate) fn compare_ticks(stamps: [u64; 4]) -> [u64; 3] {
    let [a, b, c, d] = stamps;
    if !(a <= b && b <= c && c <= d) {
        return [0; 3];
    }
    [c - b, d - c, b - a]
}

/// The budget line's `card_ms` of [`list_ticks`]' sums: the card time of all
/// our own passes (page copies from after the opening barrier, the scatter
/// pass, readback copies). `Card::landed` adds the compare's card time
/// (`compare_ms`, [`compare_ticks`]) to it, so `card_ms` holds that too. The
/// drains are in no budget (`sync_drain_ms` and `readback_drain_ms` are
/// printed beside it).
pub(crate) fn own_card(sums: &[u64; 5]) -> u64 {
    sums[0] + sums[2] + sums[4]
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
    /// Of `ring_full`: tiles put back because they show a page sealed for
    /// another tile (2.8k: not ring room; the harvest is still whole).
    pub sealed_put_back: u64,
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

type Snapshot = ([u64; COUNT], [[u64; SOURCES]; GROUPS], [u64; WHYS]);

const ZERO: Snapshot = ([0; COUNT], [[0; SOURCES]; GROUPS], [0; WHYS]);

fn snapshot() -> Snapshot {
    (
        std::array::from_fn(|i| TOTALS[i].load(Relaxed)),
        std::array::from_fn(|g| std::array::from_fn(|k| BY[g][k].load(Relaxed))),
        std::array::from_fn(|i| WHY[i].load(Relaxed)),
    )
}

/// The line for one interval; None when nothing was counted in it.
/// `masks`: harvests begun in it by the mask of their asks' reasons
/// ([`harvest_mask`]).
fn shown(now: &Snapshot, before: &Snapshot, new_frames: u64, gauges: &Gauges, windows: Option<&[(u64, u64)]>, masks: &[(u32, u64)]) -> Option<String> {
    use std::fmt::Write as _;
    let moved = (0..COUNT).any(|i| now.0[i] != before.0[i]) || (0..GROUPS).any(|g| now.1[g] != before.1[g]) || now.2 != before.2 || !masks.is_empty();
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
    // (2.8j census) Asks by why, every name; harvests by their asks' mask
    // (hex bits of `AskWhy`), the masks seen only.
    s.push_str(" | asks_why:");
    for k in 0..WHYS {
        let _ = write!(s, " {} {}", WHY_NAMES[k], now.2[k].saturating_sub(before.2[k]));
    }
    if !masks.is_empty() {
        s.push_str(" | harvest_masks:");
        let mut m = masks.to_vec();
        m.sort_unstable();
        for (mask, n) in m {
            let _ = write!(s, " {mask:x}:{n}");
        }
    }
    let _ = write!(s, " | rb_max_entry_bytes {} rb_max_entry_stored_bytes {}", gauges.max_entry, gauges.max_entry_stored);
    if gauges.sealed != 0 || gauges.sealed_lost != 0 {
        let _ = write!(s, " | sealed_now {} sealed_lost {} sealed_dropped {}", gauges.sealed, gauges.sealed_lost, gauges.sealed_dropped);
    }
    if let Some(b) = &gauges.both {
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
    }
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
/// gauges; `card_windows` the windows, asked at most every 5 s and only
/// with [`on`] (it walks every card tile).
pub(crate) fn line(gauges: impl FnOnce() -> Gauges, card_windows: impl FnOnce() -> Vec<(u64, u64)>) {
    static LAST: std::sync::Mutex<Option<(Snapshot, u64, u64)>> = std::sync::Mutex::new(None);
    let now = snapshot();
    let frames = crate::frame::current();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let (before, frames_before, ticks) = last.take().unwrap_or((ZERO, frames, 0));
    let masks = std::mem::take(&mut *MASKS.lock().unwrap_or_else(|e| e.into_inner()));
    let moved = now != before || !masks.is_empty();
    // (The gauges walk the card tiles: only for a line that will be shown.)
    let mut g = if moved { gauges() } else { Gauges::default() };
    (g.max_entry, g.max_entry_stored) = (MAX_ENTRY.swap(0, Relaxed), MAX_ENTRY_STORED.swap(0, Relaxed));
    let w = (ticks % 5 == 4 && on()).then(card_windows);
    if let Some(l) = shown(&now, &before, frames.saturating_sub(frames_before), &g, w.as_deref(), &masks) {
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

    /// Task 3 of 2.8b: `card_ms` is page copies (from after the opening
    /// barrier), the scatter pass and readback copies; the drains are beside
    /// it; no list, or a list whose stamps were never written, is 0.
    #[test]
    fn card_time_is_our_own_passes_and_nothing_else() {
        // A sync list: drain 10, copies 30, scatter 5.
        let sync = list_ticks([100, 110, 140, 145], false);
        assert_eq!(sync, [30, 10, 0, 0, 5]);
        // A readback list: drain 7, copies (to its end) 20.
        let rb = list_ticks([200, 207, 220, 227], true);
        assert_eq!(rb, [0, 0, 20, 7, 0]);
        let sums: [u64; 5] = std::array::from_fn(|i| sync[i] + rb[i]);
        assert_eq!(own_card(&sums), 30 + 5 + 20, "copies + scatter + readback, no drain");
        assert_eq!((sums[1], sums[3]), (10, 7), "the drains, beside it");
        // A frame with no lists.
        assert_eq!(own_card(&[0; 5]), 0);
        // Stamps never written (zeros) or out of order count nothing.
        assert_eq!(list_ticks([0; 4], false), [0; 5]);
        assert_eq!(list_ticks([500, 400, 600, 700], false), [0; 5]);
        assert_eq!(list_ticks([500, 600, 550, 700], true), [0; 5]);
    }

    /// Step 7 of 2.8b: a readback list with a compare splits into the
    /// compare (stamps 1 to 2), its copies to staging (2 to 3) and the drain.
    #[test]
    fn a_compare_lists_time_is_the_compare_the_copies_and_the_drain() {
        assert_eq!(compare_ticks([100, 104, 150, 170]), [46, 20, 4]);
        assert_eq!(compare_ticks([0; 4]), [0; 3]);
        assert_eq!(compare_ticks([500, 400, 600, 700]), [0; 3]);
        assert_eq!(compare_ticks([500, 600, 550, 700]), [0; 3]);
        assert_eq!(NAMES[N::RbNorefBytes as usize], "rb_noref_bytes");
        assert_eq!(NAMES[N::CopyCarried as usize], "copy_carried");
        assert_eq!(NAMES[N::CopyCpuFallbackBytes as usize], "copy_cpu_fallback_bytes");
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
        let zero: Snapshot = ZERO;
        assert!(shown(&zero, &zero, 3, &Gauges::default(), None, &[]).is_none());
        let mut now = zero;
        now.0[N::Asks as usize] = 7;
        now.1[By::Taken as usize][Src::BindAgain as usize] = 200;
        let mut g = Gauges { cursor: 5 << 30, card_tiles: 12, ..Gauges::default() };
        // Without the switch: no "both" gauges on the line (not zeros).
        let l = shown(&now, &zero, 30, &g, None, &[]).unwrap();
        assert!(!l.contains("both_dirty_ever_mb") && !l.contains("card_windows"), "{l}");
        assert!(l.contains(" rb_carried 0 rb_carried_bytes 0 "), "{l}");
        g.max_entry = 4096;
        g.max_entry_stored = 12;
        let l = shown(&now, &zero, 30, &g, None, &[]).unwrap();
        assert!(l.ends_with("| rb_max_entry_bytes 4096 rb_max_entry_stored_bytes 12"), "{l}");
        let mut both = super::super::harvest::BothGauges { sets: [8_000_000, 4_000_000, 2_000_000, 1_000_000], ..Default::default() };
        (both.view_tiles, both.view_alias_tiles, both.view_alias_card_tiles) = (9, 5, 2);
        g.both = Some(both);
        let l = shown(&now, &zero, 30, &g, Some(&[(0, 3), (4, 9)]), &[]).unwrap();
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

    /// 2.8j census: every reason is on the line under its name, after the
    /// per-source groups; the harvest masks only when a harvest began; a
    /// line with only an ask or only a mask is shown.
    #[test]
    fn the_census_groups_are_on_the_line() {
        assert_eq!(WHY_NAMES[AskWhy::Other as usize], "other");
        assert_eq!(WHY_NAMES[AskWhy::B2Order as usize], "b2_order");
        assert_eq!(WHY_NAMES[AskWhy::APieceValueBegun as usize], "a_piece_value_begun");
        assert!(WHYS <= 32, "a reason is one bit of a u32");
        for c in 0..7 {
            for b in [false, true] {
                let w = AskWhy::unfold(c, b);
                assert!(WHY_NAMES[w as usize].starts_with("a_") && WHY_NAMES[w as usize].ends_with("_begun") == b, "{w:?}");
            }
        }
        assert_eq!(AskWhy::unfold(3, true), AskWhy::AFenceCpuBegun);
        let mut now = ZERO;
        now.2[AskWhy::B2Order as usize] = 5;
        now.2[AskWhy::Flush as usize] = 2;
        let l = shown(&now, &ZERO, 30, &Gauges::default(), None, &[]).unwrap();
        for name in WHY_NAMES {
            assert!(l.contains(&format!(" {name} ")), "{name} missing from {l}");
        }
        assert!(l.contains("| asks_why: a_nothing 0 ") && l.contains(" b2_order 5 ") && l.contains(" c_flush 2 "), "{l}");
        assert!(!l.contains("harvest_masks"), "{l}");
        assert!(l.ends_with("| rb_max_entry_bytes 0 rb_max_entry_stored_bytes 0"), "{l}");
        let masks = [(AskWhy::B2Order.bit() | AskWhy::Flush.bit(), 3), (AskWhy::ANothing.bit(), 7)];
        let l = shown(&ZERO, &ZERO, 30, &Gauges::default(), None, &masks).unwrap();
        assert!(l.contains(" | harvest_masks: 1:7 820000:3 | rb_max_entry_bytes"), "{l}");
        assert!(l.contains(" served_1 0 served_2 0 served_3 0 served_4plus 0 "), "{l}");
    }

    /// The readback union's repeat: bytes of a harvest's ranges the last
    /// one's covered too, two sorted lists walked once.
    #[test]
    fn overlap_counts_the_bytes_both_cover() {
        assert_eq!(overlap(&[], &[(0, 10)]), 0);
        assert_eq!(overlap(&[(0, 10)], &[(0, 10)]), 10);
        assert_eq!(overlap(&[(0, 10), (20, 10)], &[(5, 20)]), 5 + 5);
        assert_eq!(overlap(&[(5, 20)], &[(0, 10), (20, 10)]), 5 + 5);
        assert_eq!(overlap(&[(0, 4), (8, 4), (16, 4)], &[(2, 16)]), 2 + 4 + 2);
        assert_eq!(overlap(&[(0, 4)], &[(4, 4)]), 0, "touching is no overlap");
        assert_eq!(overlap(&[(u64::MAX - 4, 4)], &[(u64::MAX - 2, 2)]), 2);
    }

    /// Harvests are counted by mask and by the asks they served.
    #[test]
    fn harvest_masks_are_counted_and_taken_by_the_line() {
        let served = [total(N::Served1), total(N::Served2), total(N::Served3), total(N::Served4)];
        harvest_mask(1 << 30, 1);
        harvest_mask(1 << 30, 2);
        harvest_mask(1 << 30, 9);
        // (The line may take the shared list at any time: only counts here.)
        assert!(total(N::Served1) > served[0] && total(N::Served2) > served[1] && total(N::Served4) > served[3]);
        let mut m = Vec::new();
        for k in [4, 1, 4, 4] {
            count_mask(&mut m, k);
        }
        assert_eq!(m, vec![(4, 3), (1, 1)]);
    }

    #[test]
    fn windows_are_one_gib_of_mirror() {
        assert_eq!(windows([0, 65536, (1 << 30) - 65536, 5 << 30].into_iter()), vec![(0, 3), (5, 1)]);
    }
}
