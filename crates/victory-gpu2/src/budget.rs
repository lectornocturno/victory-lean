//! The budget line: one log line per second from the new core with the
//! design invariants and the budgets of `docs/PHASE2-PLAN.md` section 1
//! (mandate items 1 and 2). Every counter is on every line, 0 or not, so a
//! counter that never moves is seen to read 0 rather than be missing.
//!
//! The line (target `budget`, level info):
//!
//! ```text
//! new core budget: t 12 s, frames 30 (+30) | per frame: submit_ms 0.00 title_wait_ms 0.00 card_ms 0.00
//!   page_copy_mb 0.0 page_copy_ms 0.00 heap_sync_slots 0 heap_sync_ms 0.00 heap_gate_ms 0.00 texture_upload_mb 0.0 | invariants
//!   (since start): per_draw_objects 0 deferred_steps 0 submit_other_ms 0.00 find_passes 0 (the approved compare)
//!   copyback_bytes 0 sync_points 0 | missing_calls 0 pace_wait_ms 0.00 stuck_waits 0 texture_card_mb 0.0
//!   texture_remakes 0 texture_refused 0 card_budget_mb 0.0 card_used_mb 0.0
//! ```
//!
//! (one line in the log; wrapped here). Budgets are per frame over the last
//! second (the interval's total divided by the frames begun in it, as
//! frame pacing counts them (`frame::current`), or the total itself when
//! none was); invariants are totals since the start
//! and must read 0 at every session's exit.
//!
//! **One exception, said on the line itself:** `find_passes` counts the
//! dispatches of the card-side compare (`memory::compare`, one a 1 GiB
//! mirror window a harvest), the one find pass there is. The PM approved it
//! on 2026-11-30 (2.8b step 7: a narrow compare on card-written tiles,
//! inside the card budget). The counter is fed so that it never reads 0
//! while a find pass runs, and the line says what it counts
//! (`find_passes N (the approved compare)`). It reads 0 with
//! `VICTORY_COMPARE` off, and no other pass may feed it.
//!
//! Who counts what (the session that owns the code adds to its counters;
//! a counter nobody feeds yet reads 0, which is what the invariants want
//! and says nothing about the budgets):
//!
//! | Counter | Kind | Fed by |
//! |---|---|---|
//! | `SubmitNs` | budget | the submit thread, around order, gates, stitch, send (2.3) |
//! | `TitleWaitNs` | budget | title waits on fences and memory values *beyond card completion* (2.3) |
//! | `CardNs` | budget | timestamps around our own card work: the sync lists' copies and scatter pass, the readback lists' compare and copies (2.8b; stitch and passes when they come) |
//! | `PageCopyBytes`, `PageCopyNs` | budget | the dirty harvest and sync list (2.4); the time is from after the list's opening barrier (2.8b) |
//! | `ReadbackStoredBytes` | budget | bytes the readback landings really stored into title memory (2.8b) |
//! | `ReadbackCardNs` | budget | timestamps around the readback lists' copies (2.8b) |
//! | `ScatterNs`, `ScatterRecords`, `ScatterWindows` | budget | the scatter pass in the sync lists: card time from after the barrier behind the copies to the end of its closing barrier, records applied, dispatches (one a 1 GiB mirror window with records) (2.8b, `VICTORY_SCATTER`) |
//! | `CompareNs`, `CompareBytes`, `CompareBlocksFound`, `CompareBlocksOverflowed`, `CompareOverflows`, `CompareTiles`, `CompareTilesAgain` | budget | the card-side compare in the readback lists: card time of its dispatches (in `CardNs`), bytes of mirror compared, blocks found different and taken (read back; each block once), blocks found and left for a later compare because the out buffer was full (counted each time one is left), compares whose out buffer was too small (their ranges are compared again), tiles compared (once a harvest each) and those of them the harvest before compared too (2.8b step 7, `VICTORY_COMPARE`) |
//! | `Fetches`, `FetchWaitNs` | total, budget | sealed card tiles fetched (2.8d, `VICTORY_SEAL`: a title thread's first touch of a card-only tile, an unmapping of its only address, a kernel write, a track) since the start, and the card wait in them per frame: a once-a-tile wait the PM asked to see (not a sync point of the line) |
//! | `CompareFallbacks` | total | the compare was asked for and could not be made: whole ranges are read back (2.8b) |
//! | `HarvestNs` | info | the harvest worker's time in the spine's harvest and the recording of its sync list (2.8b) |
//! | `HarvestWatchNs` | info | the harvest's step 1, asking write watching of every watched region; inside `HarvestNs` once the card side is up (before it, harvests count here and not there) (2.8f) |
//! | `HarvestViewsNs`, `HarvestReadNs`, `HarvestRecordNs` | info | of `HarvestNs` (as `HarvestWatchNs`): step 2, view memory's guards taken and made again; step 4, reading, diffing and copying the dirty tiles into the ring with the scatter records; the recording of the sync list (2.8f) |
//! | `HarvestReadbackNs` | info | the harvest worker's time in a harvest's readback stage (the narrow readback list), outside `HarvestNs` (2.8f) |
//! | `HarvestBusyNs` | info | the harvest worker's whole wall in harvests (every stage, its locks and its hand-over), from leaving its idle wait with a harvest asked to the end of that harvest: every batch waits on this one thread, so this plus `HeapPreNs` (pre-rounds, not in it) over the frame is its load (2.8f) |
//! | `HarvestLabelNs` | info | of `HarvestReadbackNs`: the labels' step (seals; it must stay before step 1) (2.8g) |
//! | `HarvestCardNs`, `HarvestPlainNs` | info | step 4 split: the worker's visits of card tiles; every thread's visits of plain tiles, summed (with lanes a CPU total, more than its share of `HarvestReadNs`) (2.8g) |
//! | `HarvestJoinNs` | info | the harvest worker waiting for its helpers: step 4's lane join and the subscribers' join (2.8g) |
//! | `HarvestBesideNs` | info | the subscribers' wall on their helper beside step 4, with two or more harvest threads; what the batch pays of it is the join wait, in `HeapGateNs` (2.8g) |
//! | `HarvestThreads` | total | `VICTORY_HARVEST_THREADS`: threads that work a harvest, the worker included (default 2 since 2.8h; 1: the worker alone, as before 2.8g) |
//! | `HarvestCardWaitNs`, `HarvestPhysicalWaitNs`, `HelperLockWaitNs` | info | waits for the spine's card and physical locks: the harvest worker's, by lock; the helpers', both together (a lock found free is not timed) (2.8g). Since 2.8h only with a card-lock setting on (`CardLock` not 0) and `VICTORY_LOCK_WAITS` not 0: the default takes locks as before 2.8g, untimed |
//! | `LandCardHoldNs` | info | the landings' hold of the card lock, its waits included (`land_card_wait_ms`): per landing item since 2.8h (a whole entry's range; a compare set's whole landing, its decode included) (2.8g) |
//! | `LandNs`, `LandItems`, `LandBlocks`, `LandTakes` | info | the landing thread's wall in readback landings; the items landed (whole entries and compare sets), the compare blocks among them, and the card-lock takes they made (2.8h) |
//! | `LandPrepNs`, `LandDiffNs`, `LandStoreNs`, `LandSpanBytes`, `LandUndoRuns`, `LandDecodeNs` | info | with `VICTORY_LAND_SPLIT=1` (else 0): the landing's per-tile work under the card lock in three parts (the span copy, `undo.retain` and the undo replay; `differing`; the title-memory stores and the `sent` updates), the span bytes copied and the undo runs replayed (2.8l; the clock reads lengthen the hold slightly) |
//! | `LandFaultNs` | info | write faults taken on the landing thread while it holds the card lock (its stores into guarded title memory) (2.8h) |
//! | `LandCardWaitNs`, `TitleCardWaitNs` | info | waits for the card lock: the landing thread's; every thread that is neither a harvest thread nor the landing thread (fault handlers, fetches, translation, frees). A lock found free is not timed; only with a card-lock setting on (2.8h) |
//! | `HarvestCardWaitLandNs`, `HarvestCardWaitDeclareNs`, `HarvestCardWaitFetchNs` | info | of `HarvestCardWaitNs`: the waits whose holder, as the wait began, had taken the card lock (its shard) at a landing, at a declaration (translation's `card_writes` / `card_written`), at a fetch or a fault's look; the rest is other holders (2.8i) |
//! | `HarvestPhysicalWaitTileNs`, `HarvestPhysicalWaitViewsNs` | info | of `HarvestPhysicalWaitNs`: the worker's waits where it took the physical lock for step 4's sealed check (`HarvestTile`), for step 2's views (`HarvestViews`); the rest is its other takes (labels, fetches, unwatched ranges) (2.8j census) |
//! | `CardShards` | total | the card lock's shards, `VICTORY_CARD_SHARDS` (16 by default since 2.8i; 1: one lock, as before) (2.8i) |
//! | `CardLock` | total | the card lock's settings, as bits: 1 the small fixes (`VICTORY_CARD_LOCK`, on by default since 2.8h; `0`: off), 2 `VICTORY_CARD_SHARDS`, 4 `VICTORY_SEALED_ONCE` (P, on by default since 2.8k; `0`: off) |
//! | `PresentWaitNs` | info | title threads blocked in `PresentX` until the present before is sent (the line holds one unsent present): a wait on us that `TitleWaitNs` does not see (2.8f) |
//! | `EventLagNs` | info | title events handed to `SetEventOnCompletion`, from the asking to the set, summed: an upper bound of the title's waits on fence events, which happen in its own code and are not seen (2.8f) |
//! | `ScatterFallbacks` | total | the scatter pass was asked for and could not be made: copies are used (2.8b) |
//! | `SyncDrainNs`, `ReadbackDrainNs` | info | card time from a sync / readback list's start to the end of its opening barrier: the earlier work draining, not ours (2.8b) |
//! | `HeapSyncSlots`, `HeapSyncNs` | budget | the descriptor diff worker (2.6): the slots the harvests' syncs made and those syncs' wall. A pair: slots made by pre-rounds are not counted here (2.8b) |
//! | `HeapGateNs` | budget | the harvest worker, from the start of the descriptor sync to its end, plus what a harvest request waited behind a pre-round: what a batch pays for it (2.8b). With the subscribers beside step 4 (2.8g): the worker's wait at their join instead (the part of their wall step 4 and the recording did not cover) |
//! | `HeapPreNs`, `HeapPreRounds` | info | the harvest worker's pre-rounds between harvests (the descriptor sync's early look): their wall and their number. Off the batch path: what a request waited behind one is in `HeapGateNs` (2.8b) |
//! | `HeapPreSlots` | info | the slots the pre-rounds made, apart from `HeapSyncSlots`: with `HeapPreNs` the pre-rounds' pair (that wall includes the write-watch look and the empty rounds). Every slot made over all the time it took: (`HeapSyncSlots` + `HeapPreSlots`) over (`HeapSyncNs` + `HeapPreNs`) (2.8b) |
//! | `TextureUploadBytes` | budget | texture uploads by dirty page (2.5) |
//! | `TextureCardBytes` | gauge (total) | card bytes of host textures now (2.5) |
//! | `TextureRemakes`, `TextureRefused` | total | filled textures made again after being let go, and refused for want of room, since the start (C2) |
//! | `CardBudgetBytes`, `CardUsedBytes` | gauge (total) | the system's budget for this process in the card's own memory and our use of it, asked each second (`cardmem`, C2) |
//! | `ClampNs`, `ClampDrainNs`, `ClampPasses`, `ClampRefused` | budget, info, budget, total | the indirect argument clamps (`indirect`, C4), at their list's landing: card time of the passes (also in `CardNs`), of their opening barriers (earlier work draining), the passes, and records a list's clamp budget emptied since the start |
//! | `PerDrawObjects` | invariant | any host object or descriptor made while translating a draw (2.5-2.8) |
//! | `DeferredSteps` | invariant | a CPU step moved from a draw to submission (2.8) |
//! | `SubmitOtherNs` | invariant | submit-thread time that is not order, gates, stitch or send (2.3) |
//! | `FindPasses` | invariant | card passes that only find changes, hash or compare: the card-side compare's dispatches (`narrow::read_back`, for a compare whose list goes), the one such pass, approved by the PM (2.8b step 7); none other may exist, and it reads 0 with `VICTORY_COMPARE` off |
//! | `CopybackBytes` | invariant | shader writes copied back outside the readback list (2.4) |
//! | `SyncPoints` | invariant | waits on the card inside a frame that we added (2.3) |
//!
//! Plus three for reading the line: calls of methods not written yet
//! (`object::MISSING_CALLS`), the frame pacing's sleeps (`PaceWaitNs`, not
//! a wait on us), and waits that stood over 2 s (`StuckWaits`, a total).
//!
//! **What `title_wait_ms` cannot see (2.8f).** It counts blocking waits on
//! fences with a null event, and only their part after the card finished.
//! A title held in `PresentX`, a title waiting on an event in its own code,
//! and every millisecond an entry spends before the card (translation, its
//! gates, the harvest worker) never reach it: at speed check 1 it read 0
//! while the frame was paced on the PC side. `present_wait_ms`,
//! `event_lag_ms` and `harvest_busy_ms` + `heap_pre_ms` (over the frame:
//! the load of the one thread every batch waits on) are the line's view of that time.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Every counter of the line, in its order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Counter {
    // Budgets (per frame).
    SubmitNs,
    TitleWaitNs,
    CardNs,
    PageCopyBytes,
    PageCopyNs,
    /// Slots the harvests' descriptor syncs made (by API, from bytes,
    /// retried) and those syncs' own wall: a pair. What the pre-rounds made
    /// and took is `HeapPreSlots` and `HeapPreNs`, never here (2.8b).
    HeapSyncSlots,
    HeapSyncNs,
    /// What a batch pays for the descriptor sync: wall time on the harvest
    /// worker's clock from the point the sync starts to its end (2.8b).
    /// Today the sync runs inside the harvest from start to end, so this is
    /// `HeapSyncNs` plus the little around it; it is the number that stays
    /// the batch's when the sync's round runs beside other harvest stages.
    /// With pre-rounds: plus the time a harvest request stood behind one
    /// (`memory::PreStop`).
    HeapGateNs,
    /// Texture bytes detiled and uploaded by the harvest's trigger (2.5).
    TextureUploadBytes,
    /// Harvests done (2.8: about one a submission; the plan's "one per
    /// batch", one write-watch reset each).
    Harvests,
    /// Sync copies recorded by the harvests (exact byte runs: digest 17).
    SyncCopies,
    /// Bytes the readback list copied back into title memory (2.8: the
    /// budget that replaces the copy-back counter).
    ReadbackBytes,
    /// Of them, the bytes the landings stored (`Spine::land`: what the card
    /// changed against "last sent").
    ReadbackStoredBytes,
    /// Card time of the readback lists' copies (after their opening barrier).
    ReadbackCardNs,
    /// Card time of the scatter pass in the sync lists, the records it
    /// applied and its dispatches (one a mirror window with records).
    ScatterNs,
    ScatterRecords,
    ScatterWindows,
    /// The card-side compare in the readback lists: card time of its
    /// dispatches, bytes of mirror compared, blocks found different **and
    /// taken** (their bytes read back: a block is counted once, by the
    /// compare that takes it), and compares that found more than their out
    /// buffer took.
    CompareNs,
    CompareBytes,
    CompareBlocksFound,
    /// Blocks a compare found different and did not take (its out buffer
    /// was full): left different in the reference, found again by a later
    /// compare and counted here again each time it is left.
    CompareBlocksOverflowed,
    CompareOverflows,
    /// Tiles the compares looked at (a tile once a harvest), and of them
    /// those the harvest before had compared too (count only: what a rule
    /// cheaper than once a harvest could save).
    CompareTiles,
    CompareTilesAgain,
    /// Sealed card tiles fetched (2.8d: a title thread's first touch of a
    /// card-only tile, an unmapping, a kernel write, a track) and the time
    /// waited for the card in them: a once-a-tile wait, shown to the PM.
    Fetches,
    FetchWaitNs,
    // Invariants (since the start; must read 0).
    PerDrawObjects,
    DeferredSteps,
    SubmitOtherNs,
    /// Card passes that only find changes: the card-side compare's
    /// dispatches, the one find pass, approved by the PM (2.8b step 7). Fed
    /// so that it does not read 0 while the pass runs; 0 with the compare
    /// off. The line says what it counts ([`FIND_PASSES_ARE`]).
    FindPasses,
    CopybackBytes,
    SyncPoints,
    // For reading the line.
    PaceWaitNs,
    /// Card time between a sync list's start and the end of its opening
    /// barrier (the title's draws before it draining), and the same for a
    /// readback list. Not our passes: in no budget.
    SyncDrainNs,
    ReadbackDrainNs,
    /// The harvest worker's time in the spine's harvest and the recording
    /// of its sync list.
    HarvestNs,
    /// Of `HarvestNs`: step 1 of the spine's harvest, the write-watch look
    /// over every watched region (2.8f).
    HarvestWatchNs,
    /// Of `HarvestNs`: step 2 (view memory's guards), step 4 (read, diff,
    /// copy into the ring) and the sync list's recording (2.8f).
    HarvestViewsNs,
    HarvestReadNs,
    HarvestRecordNs,
    /// The harvest worker's time in a harvest's readback stage, outside
    /// `HarvestNs` (2.8f).
    HarvestReadbackNs,
    /// The harvest worker's whole wall in harvests (not its pre-rounds,
    /// which are `HeapPreNs`) (2.8f): with them, its load, since every
    /// batch waits on it.
    HarvestBusyNs,
    /// Of `HarvestReadbackNs`: the labels' step (seals, before step 1) (2.8g).
    HarvestLabelNs,
    /// Step 4 split (2.8g): the worker's visits of card tiles (read, diff,
    /// "last sent", records), and every thread's visits of plain tiles
    /// summed (a CPU total: with lanes, more than its share of the wall).
    HarvestCardNs,
    HarvestPlainNs,
    /// The worker waiting for helpers (2.8g): at step 4's lane join, and
    /// for the subscribers once the sync list is recorded.
    HarvestJoinNs,
    /// The subscribers' wall on their helper, beside step 4 (2.8g; 0 with
    /// one harvest thread: then they run on the worker, in `HeapGateNs`).
    HarvestBesideNs,
    /// Threads that work a harvest, the worker included
    /// (`VICTORY_HARVEST_THREADS`; added once at the worker's start) (2.8g).
    HarvestThreads,
    /// Waits for the spine's locks (2.8g): the harvest worker's for the card
    /// lock and for the physical lock, the helpers' for both; and the
    /// landing thread's hold of the card lock (its tiles' landings).
    HarvestCardWaitNs,
    /// Of `HarvestCardWaitNs`, by where the holder took the card lock as the
    /// wait began (2.8i): a landing, a declaration, a fetch or a fault.
    HarvestCardWaitLandNs,
    HarvestCardWaitDeclareNs,
    HarvestCardWaitFetchNs,
    HarvestPhysicalWaitNs,
    /// Of `HarvestPhysicalWaitNs`, by where the worker takes the physical
    /// lock (2.8j census): step 4's sealed check, step 2's views.
    HarvestPhysicalWaitTileNs,
    HarvestPhysicalWaitViewsNs,
    HelperLockWaitNs,
    LandCardHoldNs,
    /// The landing (2.8h): the landing thread's wall in readback landings,
    /// the items (whole entries and compare sets), compare blocks and
    /// card-lock takes among them, its faults under the card lock, its
    /// waits for the card lock; and every other thread's waits for it.
    LandNs,
    LandItems,
    LandBlocks,
    LandTakes,
    /// 2.8l: `store` calls of the landing; tiles pre-opened (`VICTORY_LAND_OPEN`, on unless 0 since 2.8l) and, of those,
    /// the ones where nothing was stored.
    LandStoreRuns,
    LandStoreCalls,
    LandOpen,
    LandOpenUnused,
    LandFaultNs,
    /// (2.8l, `VICTORY_LAND_SPLIT=1`) The landing's per-tile work under the card
    /// lock, cut in three (prep, diff, store), the span bytes it copied and the
    /// undo runs it replayed. 0 with the setting off.
    LandPrepNs,
    LandDiffNs,
    LandStoreNs,
    LandSpanBytes,
    LandUndoRuns,
    LandDecodeNs,
    LandCardWaitNs,
    TitleCardWaitNs,
    /// The card lock's settings, as bits (added once at the worker's start).
    CardLock,
    /// The card lock's shards (`VICTORY_CARD_SHARDS`; added once at the
    /// worker's start) (2.8i).
    CardShards,
    /// Title threads blocked in `PresentX` (the line holds one unsent
    /// present): a wait on us, before the card, that `TitleWaitNs` cannot
    /// see (2.8f).
    PresentWaitNs,
    /// Title events on fences, from `SetEventOnCompletion` to their set,
    /// summed: an upper bound of the title's own event waits (2.8f).
    EventLagNs,
    /// The harvest worker's pre-rounds between harvests (`memory`'s
    /// `pre_round`): their wall (the write-watch look and the descriptor
    /// sync's early compare and make) and how many. Not what a batch pays.
    HeapPreNs,
    HeapPreRounds,
    /// Slots the pre-rounds made (by API and from bytes): not in
    /// `HeapSyncSlots`, as their wall is not in `HeapSyncNs`.
    HeapPreSlots,
    /// The scatter pass was asked for and could not be made (copies are
    /// used instead).
    ScatterFallbacks,
    /// The card-side compare was asked for and could not be made (whole
    /// ranges are read back instead).
    CompareFallbacks,
    /// Waits that stood over 2 s: a title thread on a fence, or an entry of
    /// the line at its gates (2.3's exit: none).
    StuckWaits,
    /// Card bytes host textures take now (a gauge: added at making, taken
    /// off when one goes, `sub`) (2.5).
    TextureCardBytes,
    /// Filled textures made again after being let go, and filled textures
    /// refused for want of room, since the start (C2: "no thrash" is
    /// re-makes near 0 once the scene has settled).
    TextureRemakes,
    TextureRefused,
    /// The system's budget for this process in the card's own memory, and
    /// what the process uses of it, as the system counts them (gauges, set
    /// each second: `cardmem`) (C2).
    CardBudgetBytes,
    CardUsedBytes,
    /// Indirect argument clamps (C4): card time of the passes, from after
    /// their opening barrier to the end of their closing one (also in
    /// `CardNs`); the opening barriers (earlier work draining, in no budget);
    /// the passes landed; and records a list's clamp budget emptied, since
    /// the start.
    ClampNs,
    ClampDrainNs,
    ClampPasses,
    ClampRefused,
    /// C10, results before signals (on by default; `VICTORY_RESULTS_FIRST=0` off): signals
    /// (fence sets, values, timestamps) held until the results before them
    /// landed, and the time from their card finish to their landing, summed
    /// (the title's extra wait, at most: also in `title_wait_ms` where the
    /// title waits on them).
    ResultsHeld,
    ResultsHoldNs,
    /// C10: bytes a landing stored over a title store the harvest had not
    /// read (title memory differed there from what the harvest last sent):
    /// a title store overwritten by an older card result, or a race the
    /// title made with the card (`VICTORY_CLOBBER_COUNT=1`).
    LandClobberBytes,
    /// Merge mode (`memory::harvest::merge`, `VICTORY_MERGE`). Card time of the sync lists' merge dispatches
    /// and of their ack dispatch (both in `CardNs`); title bytes uploaded whole for the merge, base tiles
    /// visited with something to send, ack records applied; visits of card tiles that have no base slot
    /// (today's CPU path); bytes of found pairs the find wrote to PC memory; bytes landings left as the
    /// title's, and blocks found again before their ack reached the card; the audit's tiles and its bytes
    /// off (any is a protocol error).
    MergeNs,
    AckNs,
    MergeBytes,
    MergeTiles,
    AckRecords,
    MergeNoSlotVisits,
    FoundPairBytes,
    MergeKeptBytes,
    MergeRefound,
    MergeAuditTiles,
    MergeAuditBadBytes,
    FindKeyed,
    FindOutBytes,
    ClampStampedPasses,
    /// The read scope (`memory::scope`, `VICTORY_SCOPE`): harvests that looked at everything, scoped
    /// ones, the bytes of the mirror tiles the scoped ones wanted, harvests that served a wide piece;
    /// the scope check's tiles, its bytes off (any is an error), its void picks, and tiles dirty at a
    /// pick (`memory::scope::Check`).
    ScopeAllHarvests,
    ScopeHarvests,
    ScopeBytes,
    ScopeWideHarvests,
    ScopeCheckTiles,
    ScopeCheckBadBytes,
    ScopeCheckVoid,
    ScopeCheckDirty,
    /// Step 1's extent (`memory::scope`): bytes write watching was asked for, of them in tracked tiles; the
    /// bytes of the memory a scoped harvest looks at whatever its submissions read (the heaps); asks whose
    /// one call failed and went piece by piece (`VirtualQuery`), and their time.
    WatchBytes,
    WatchTrackedBytes,
    ScopeAlwaysBytes,
    WatchPieced,
    WatchPiecedNs,
    /// Each frame's longest harvest (`memory::scope::Longest`), summed: the mean a frame.
    HarvestLongestNs,
    /// The time-complexity review's instruments (2026-12-03, `docs/phase2-digest.md`): the worker's serial
    /// segments, each step's n, and the landing's per-tile split.
    RvBeginNs,
    RvMappingNs,
    RvRbRangesNs,
    RvLabelTiles,
    RvFetchSealedNs,
    RvWatchOsNs,
    RvWatchCalls,
    RvWatchFound,
    RvWatchWalkTiles,
    RvViewsDirty,
    RvViewsOut,
    RvViewsProtects,
    RvViewsProtectNs,
    RvRbJoinNs,
    RvStep3Ns,
    RvCardScanNs,
    RvCardScanTiles,
    RvCardScanHits,
    RvSnapNs,
    RvDirtyTiles,
    RvTailNs,
    RvRecordNs,
    RvBesideJoinNs,
    RvStatsNs,
    RvAfterNs,
    RvLandOpenNs,
    RvLandTileNs,
    RvWatchHotBytes,
    RvViewsProtectRuns,
    RvCardScanMiss,
    RvStep3ForcedNs,
    RvStep3BesideNs,
    RvStep3BusyNs,
    RvSealTryNs,
    RvDescWhole,
    RvDescParts,
    RvDescTouches,
    RvDescReadNs,
    RvDescCmpNs,
    RvQuietSkippedBytes,
    RvQuietMade,
    RvQuietRefused,
    RvQuietWoken,
    RvQuietMiss,
    RvQuietNs,
    RvQuietChunks,
}

const COUNT: usize = Counter::RvQuietChunks as usize + 1;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Budget,
    Invariant,
    Info,
    /// For reading the line, a total since the start.
    Total,
}

/// How a counter is shown: its name on the line, its kind and its unit.
#[derive(Clone, Copy)]
enum Unit {
    /// Nanoseconds, shown as milliseconds (`_ms`).
    Ns,
    /// Bytes, shown as megabytes (`_mb`) or as bytes.
    Mb,
    Bytes,
    /// A plain count.
    N,
}

const SHOWN: [(Counter, &str, Kind, Unit); COUNT] = [
    (Counter::SubmitNs, "submit_ms", Kind::Budget, Unit::Ns),
    (Counter::TitleWaitNs, "title_wait_ms", Kind::Budget, Unit::Ns),
    (Counter::CardNs, "card_ms", Kind::Budget, Unit::Ns),
    (Counter::PageCopyBytes, "page_copy_mb", Kind::Budget, Unit::Mb),
    (Counter::PageCopyNs, "page_copy_ms", Kind::Budget, Unit::Ns),
    (Counter::HeapSyncSlots, "heap_sync_slots", Kind::Budget, Unit::N),
    (Counter::HeapSyncNs, "heap_sync_ms", Kind::Budget, Unit::Ns),
    (Counter::HeapGateNs, "heap_gate_ms", Kind::Budget, Unit::Ns),
    (Counter::TextureUploadBytes, "texture_upload_mb", Kind::Budget, Unit::Mb),
    (Counter::Harvests, "harvests", Kind::Budget, Unit::N),
    (Counter::SyncCopies, "sync_copies", Kind::Budget, Unit::N),
    (Counter::ReadbackBytes, "readback_mb", Kind::Budget, Unit::Mb),
    (Counter::ReadbackStoredBytes, "readback_stored_mb", Kind::Budget, Unit::Mb),
    (Counter::ReadbackCardNs, "readback_card_ms", Kind::Budget, Unit::Ns),
    (Counter::ScatterNs, "scatter_ms", Kind::Budget, Unit::Ns),
    (Counter::ScatterRecords, "scatter_records", Kind::Budget, Unit::N),
    (Counter::ScatterWindows, "scatter_windows", Kind::Budget, Unit::N),
    (Counter::CompareNs, "compare_ms", Kind::Budget, Unit::Ns),
    (Counter::CompareBytes, "compare_mb", Kind::Budget, Unit::Mb),
    (Counter::CompareBlocksFound, "compare_blocks_found", Kind::Budget, Unit::N),
    (Counter::CompareBlocksOverflowed, "compare_blocks_overflowed", Kind::Budget, Unit::N),
    (Counter::CompareOverflows, "compare_overflows", Kind::Budget, Unit::N),
    (Counter::CompareTiles, "compare_tiles", Kind::Budget, Unit::N),
    (Counter::CompareTilesAgain, "compare_tiles_again", Kind::Budget, Unit::N),
    (Counter::Fetches, "first_touch_fetches", Kind::Total, Unit::N),
    (Counter::FetchWaitNs, "fetch_wait_ms", Kind::Budget, Unit::Ns),
    (Counter::PerDrawObjects, "per_draw_objects", Kind::Invariant, Unit::N),
    (Counter::DeferredSteps, "deferred_steps", Kind::Invariant, Unit::N),
    (Counter::SubmitOtherNs, "submit_other_ms", Kind::Invariant, Unit::Ns),
    (Counter::FindPasses, "find_passes", Kind::Invariant, Unit::N),
    (Counter::CopybackBytes, "copyback_bytes", Kind::Invariant, Unit::Bytes),
    (Counter::SyncPoints, "sync_points", Kind::Invariant, Unit::N),
    (Counter::PaceWaitNs, "pace_wait_ms", Kind::Info, Unit::Ns),
    (Counter::SyncDrainNs, "sync_drain_ms", Kind::Info, Unit::Ns),
    (Counter::ReadbackDrainNs, "readback_drain_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestNs, "harvest_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestWatchNs, "harvest_watch_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestViewsNs, "harvest_views_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestReadNs, "harvest_read_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestRecordNs, "harvest_record_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestReadbackNs, "harvest_readback_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestBusyNs, "harvest_busy_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestLabelNs, "harvest_label_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestCardNs, "harvest_card_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestPlainNs, "harvest_plain_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestJoinNs, "harvest_join_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestBesideNs, "harvest_beside_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestThreads, "harvest_threads", Kind::Total, Unit::N),
    (Counter::HarvestCardWaitNs, "harvest_card_wait_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestCardWaitLandNs, "harvest_card_wait_land_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestCardWaitDeclareNs, "harvest_card_wait_declare_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestCardWaitFetchNs, "harvest_card_wait_fetch_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestPhysicalWaitNs, "harvest_physical_wait_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestPhysicalWaitTileNs, "harvest_physical_wait_tile_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestPhysicalWaitViewsNs, "harvest_physical_wait_views_ms", Kind::Info, Unit::Ns),
    (Counter::HelperLockWaitNs, "helper_lock_wait_ms", Kind::Info, Unit::Ns),
    (Counter::LandCardHoldNs, "land_card_hold_ms", Kind::Info, Unit::Ns),
    (Counter::LandNs, "land_ms", Kind::Info, Unit::Ns),
    (Counter::LandItems, "land_items", Kind::Info, Unit::N),
    (Counter::LandBlocks, "land_blocks", Kind::Info, Unit::N),
    (Counter::LandTakes, "land_takes", Kind::Info, Unit::N),
    (Counter::LandStoreRuns, "land_store_runs", Kind::Info, Unit::N),
    (Counter::LandStoreCalls, "land_store_calls", Kind::Info, Unit::N),
    (Counter::LandOpen, "land_open", Kind::Info, Unit::N),
    (Counter::LandOpenUnused, "land_open_unused", Kind::Info, Unit::N),
    (Counter::LandFaultNs, "land_fault_ms", Kind::Info, Unit::Ns),
    (Counter::LandPrepNs, "land_prep_ms", Kind::Info, Unit::Ns),
    (Counter::LandDiffNs, "land_diff_ms", Kind::Info, Unit::Ns),
    (Counter::LandStoreNs, "land_store_ms", Kind::Info, Unit::Ns),
    (Counter::LandSpanBytes, "land_span_bytes", Kind::Info, Unit::Bytes),
    (Counter::LandUndoRuns, "land_undo_runs", Kind::Info, Unit::N),
    (Counter::LandDecodeNs, "land_decode_ms", Kind::Info, Unit::Ns),
    (Counter::LandCardWaitNs, "land_card_wait_ms", Kind::Info, Unit::Ns),
    (Counter::TitleCardWaitNs, "title_card_wait_ms", Kind::Info, Unit::Ns),
    (Counter::CardLock, "card_lock", Kind::Total, Unit::N),
    (Counter::CardShards, "card_shards", Kind::Total, Unit::N),
    (Counter::PresentWaitNs, "present_wait_ms", Kind::Info, Unit::Ns),
    (Counter::EventLagNs, "event_lag_ms", Kind::Info, Unit::Ns),
    (Counter::HeapPreNs, "heap_pre_ms", Kind::Info, Unit::Ns),
    (Counter::HeapPreRounds, "heap_pre_rounds", Kind::Info, Unit::N),
    (Counter::HeapPreSlots, "heap_pre_slots", Kind::Info, Unit::N),
    (Counter::ScatterFallbacks, "scatter_fallbacks", Kind::Total, Unit::N),
    (Counter::CompareFallbacks, "compare_fallbacks", Kind::Total, Unit::N),
    (Counter::StuckWaits, "stuck_waits", Kind::Total, Unit::N),
    (Counter::TextureCardBytes, "texture_card_mb", Kind::Total, Unit::Mb),
    (Counter::TextureRemakes, "texture_remakes", Kind::Total, Unit::N),
    (Counter::TextureRefused, "texture_refused", Kind::Total, Unit::N),
    (Counter::CardBudgetBytes, "card_budget_mb", Kind::Total, Unit::Mb),
    (Counter::CardUsedBytes, "card_used_mb", Kind::Total, Unit::Mb),
    (Counter::ClampNs, "clamp_ms", Kind::Budget, Unit::Ns),
    (Counter::ClampDrainNs, "clamp_drain_ms", Kind::Info, Unit::Ns),
    (Counter::ClampPasses, "clamp_passes", Kind::Budget, Unit::N),
    (Counter::ClampRefused, "clamp_refused", Kind::Total, Unit::N),
    (Counter::ResultsHeld, "results_held", Kind::Info, Unit::N),
    (Counter::ResultsHoldNs, "results_hold_ms", Kind::Info, Unit::Ns),
    (Counter::LandClobberBytes, "land_clobber_bytes", Kind::Info, Unit::Bytes),
    (Counter::MergeNs, "merge_ms", Kind::Budget, Unit::Ns),
    (Counter::AckNs, "ack_ms", Kind::Budget, Unit::Ns),
    (Counter::MergeBytes, "merge_mb", Kind::Info, Unit::Mb),
    (Counter::MergeTiles, "merge_tiles", Kind::Info, Unit::N),
    (Counter::AckRecords, "ack_records", Kind::Info, Unit::N),
    (Counter::MergeNoSlotVisits, "merge_noslot_visits", Kind::Info, Unit::N),
    (Counter::FoundPairBytes, "found_pair_mb", Kind::Info, Unit::Mb),
    (Counter::MergeKeptBytes, "merge_kept_bytes", Kind::Info, Unit::Bytes),
    (Counter::MergeRefound, "merge_refound", Kind::Info, Unit::N),
    (Counter::MergeAuditTiles, "merge_audit_tiles", Kind::Total, Unit::N),
    (Counter::MergeAuditBadBytes, "merge_audit_bad_bytes", Kind::Total, Unit::Bytes),
    (Counter::FindKeyed, "find_keyed", Kind::Info, Unit::N),
    (Counter::FindOutBytes, "find_out_mb", Kind::Info, Unit::Mb),
    (Counter::ClampStampedPasses, "clamp_stamped_passes", Kind::Info, Unit::N),
    (Counter::ScopeAllHarvests, "scope_all_harvests", Kind::Info, Unit::N),
    (Counter::ScopeHarvests, "scope_harvests", Kind::Info, Unit::N),
    (Counter::ScopeBytes, "scope_mb", Kind::Info, Unit::Mb),
    (Counter::ScopeWideHarvests, "scope_wide_harvests", Kind::Info, Unit::N),
    (Counter::ScopeCheckTiles, "scope_check_tiles", Kind::Total, Unit::N),
    (Counter::ScopeCheckBadBytes, "scope_check_bad_bytes", Kind::Total, Unit::Bytes),
    (Counter::ScopeCheckVoid, "scope_check_void", Kind::Total, Unit::N),
    (Counter::ScopeCheckDirty, "scope_check_dirty", Kind::Total, Unit::N),
    (Counter::WatchBytes, "watch_mb", Kind::Info, Unit::Mb),
    (Counter::WatchTrackedBytes, "watch_tracked_mb", Kind::Info, Unit::Mb),
    (Counter::ScopeAlwaysBytes, "scope_always_mb", Kind::Info, Unit::Mb),
    (Counter::WatchPieced, "watch_pieced", Kind::Info, Unit::N),
    (Counter::WatchPiecedNs, "watch_pieced_ms", Kind::Info, Unit::Ns),
    (Counter::HarvestLongestNs, "harvest_longest_ms", Kind::Info, Unit::Ns),
    (Counter::RvBeginNs, "rv_begin_ms", Kind::Info, Unit::Ns),
    (Counter::RvMappingNs, "rv_mapping_ms", Kind::Info, Unit::Ns),
    (Counter::RvRbRangesNs, "rv_rbranges_ms", Kind::Info, Unit::Ns),
    (Counter::RvLabelTiles, "rv_label_tiles", Kind::Info, Unit::N),
    (Counter::RvFetchSealedNs, "rv_fetch_sealed_ms", Kind::Info, Unit::Ns),
    (Counter::RvWatchOsNs, "rv_watch_os_ms", Kind::Info, Unit::Ns),
    (Counter::RvWatchCalls, "rv_watch_calls", Kind::Info, Unit::N),
    (Counter::RvWatchFound, "rv_watch_found", Kind::Info, Unit::N),
    (Counter::RvWatchWalkTiles, "rv_watch_walk_tiles", Kind::Info, Unit::N),
    (Counter::RvViewsDirty, "rv_views_dirty", Kind::Info, Unit::N),
    (Counter::RvViewsOut, "rv_views_out", Kind::Info, Unit::N),
    (Counter::RvViewsProtects, "rv_views_protects", Kind::Info, Unit::N),
    (Counter::RvViewsProtectNs, "rv_views_protect_ms", Kind::Info, Unit::Ns),
    (Counter::RvRbJoinNs, "rv_rbjoin_ms", Kind::Info, Unit::Ns),
    (Counter::RvStep3Ns, "rv_step3_ms", Kind::Info, Unit::Ns),
    (Counter::RvCardScanNs, "rv_cardscan_ms", Kind::Info, Unit::Ns),
    (Counter::RvCardScanTiles, "rv_cardscan_tiles", Kind::Info, Unit::N),
    (Counter::RvCardScanHits, "rv_cardscan_hits", Kind::Info, Unit::N),
    (Counter::RvSnapNs, "rv_snap_ms", Kind::Info, Unit::Ns),
    (Counter::RvDirtyTiles, "rv_dirty_tiles", Kind::Info, Unit::N),
    (Counter::RvTailNs, "rv_tail_ms", Kind::Info, Unit::Ns),
    (Counter::RvRecordNs, "rv_record_ms", Kind::Info, Unit::Ns),
    (Counter::RvBesideJoinNs, "rv_besidejoin_ms", Kind::Info, Unit::Ns),
    (Counter::RvStatsNs, "rv_stats_ms", Kind::Info, Unit::Ns),
    (Counter::RvAfterNs, "rv_after_ms", Kind::Info, Unit::Ns),
    (Counter::RvLandOpenNs, "rv_land_open_ms", Kind::Info, Unit::Ns),
    (Counter::RvLandTileNs, "rv_land_tile_ms", Kind::Info, Unit::Ns),
    (Counter::RvWatchHotBytes, "rv_watch_hot_mb", Kind::Info, Unit::Mb),
    (Counter::RvViewsProtectRuns, "rv_views_protect_runs", Kind::Info, Unit::N),
    (Counter::RvCardScanMiss, "rv_cardscan_miss", Kind::Info, Unit::N),
    (Counter::RvStep3ForcedNs, "rv_step3_forced_ms", Kind::Info, Unit::Ns),
    (Counter::RvStep3BesideNs, "rv_step3_beside_ms", Kind::Info, Unit::Ns),
    (Counter::RvStep3BusyNs, "rv_step3_busy_ms", Kind::Info, Unit::Ns),
    (Counter::RvSealTryNs, "rv_seal_try_ms", Kind::Info, Unit::Ns),
    (Counter::RvDescWhole, "rv_desc_whole", Kind::Info, Unit::N),
    (Counter::RvDescParts, "rv_desc_parts", Kind::Info, Unit::N),
    (Counter::RvDescTouches, "rv_desc_touches", Kind::Info, Unit::N),
    (Counter::RvDescReadNs, "rv_desc_read_ms", Kind::Info, Unit::Ns),
    (Counter::RvDescCmpNs, "rv_desc_cmp_ms", Kind::Info, Unit::Ns),
    (Counter::RvQuietSkippedBytes, "rv_quiet_skipped_mb", Kind::Info, Unit::Mb),
    (Counter::RvQuietMade, "rv_quiet_made", Kind::Info, Unit::N),
    (Counter::RvQuietRefused, "rv_quiet_refused", Kind::Info, Unit::N),
    (Counter::RvQuietWoken, "rv_quiet_woken", Kind::Info, Unit::N),
    (Counter::RvQuietMiss, "rv_quiet_miss", Kind::Info, Unit::N),
    (Counter::RvQuietNs, "rv_quiet_ms", Kind::Info, Unit::Ns),
    (Counter::RvQuietChunks, "rv_quiet_chunks", Kind::Info, Unit::N),
];
const _: () = {
    let mut i = 0;
    while i < COUNT {
        assert!(SHOWN[i].0 as usize == i, "SHOWN is in Counter order");
        i += 1;
    }
};

static TOTALS: [AtomicU64; COUNT] = [const { AtomicU64::new(0) }; COUNT];

/// Adds `n` to `counter`. Cheap (one relaxed add): call it where the work is.
#[inline]
pub fn add(counter: Counter, n: u64) {
    TOTALS[counter as usize].fetch_add(n, Relaxed);
}

/// Sets a gauge (`CardBudgetBytes`, `CardUsedBytes`).
#[inline]
pub fn set(counter: Counter, n: u64) {
    TOTALS[counter as usize].store(n, Relaxed);
}

/// Takes `n` off a gauge (`TextureCardBytes`).
#[inline]
pub fn sub(counter: Counter, n: u64) {
    TOTALS[counter as usize].fetch_sub(n, Relaxed);
}

/// Adds the time since `since` to a nanosecond counter.
#[inline]
pub fn add_since(counter: Counter, since: Instant) {
    add(counter, since.elapsed().as_nanos() as u64);
}

/// Times a scope into a nanosecond counter: `let _t = budget::timed(Counter::SubmitNs);`.
pub fn timed(counter: Counter) -> Timed {
    Timed(counter, Instant::now())
}

/// See [`timed`].
pub struct Timed(Counter, Instant);

impl Drop for Timed {
    fn drop(&mut self) {
        add_since(self.0, self.1);
    }
}

/// A frame pacing sleep (`frame::wait`): not a wait on us, shown for reading.
pub(crate) fn add_pace_wait(d: Duration) {
    add(Counter::PaceWaitNs, d.as_nanos() as u64);
}

/// The value of `counter` since the start.
pub fn total(counter: Counter) -> u64 {
    TOTALS[counter as usize].load(Relaxed)
}

/// What follows `find_passes N` on the line: what the invariant counts when
/// it is not 0 (the one find pass there is, which the PM approved).
const FIND_PASSES_ARE: &str = " (the approved compare)";

/// What the line shows for one interval, given the totals now and at the
/// interval's start, the frames in it and the seconds since the start.
fn line(
    now: &[u64; COUNT],
    before: &[u64; COUNT],
    frames: u64,
    new_frames: u64,
    secs: u64,
    missing: u64,
    constants: Option<crate::constants::Constants>,
) -> String {
    use std::fmt::Write as _;
    let mut s = format!("new core budget: t {secs} s, frames {frames} (+{new_frames}) | {}", constants_shown(constants));
    s.push_str(" | per frame:");
    let per = new_frames.max(1) as f64;
    let shown = |s: &mut String, name: &str, unit: Unit, v: f64| {
        let _ = match unit {
            Unit::Ns => write!(s, " {name} {:.2}", v / 1e6),
            Unit::Mb => write!(s, " {name} {:.1}", v / 1e6),
            Unit::Bytes | Unit::N => write!(s, " {name} {v:.0}"),
        };
    };
    for &(c, name, kind, unit) in &SHOWN {
        if kind == Kind::Budget {
            let i = c as usize;
            shown(&mut s, name, unit, now[i].saturating_sub(before[i]) as f64 / per);
        }
    }
    s.push_str(" | invariants (since start):");
    for &(c, name, kind, unit) in &SHOWN {
        if kind == Kind::Invariant {
            shown(&mut s, name, unit, now[c as usize] as f64);
            if c == Counter::FindPasses {
                s.push_str(FIND_PASSES_ARE);
            }
        }
    }
    let _ = write!(s, " | missing_calls {missing}");
    for &(c, name, kind, unit) in &SHOWN {
        if kind == Kind::Info {
            let i = c as usize;
            shown(&mut s, name, unit, now[i].saturating_sub(before[i]) as f64 / per);
        }
    }
    for &(c, name, kind, unit) in &SHOWN {
        if kind == Kind::Total {
            shown(&mut s, name, unit, now[c as usize] as f64);
        }
    }
    s
}

/// How constants are read (`crate::constants`), loud when it is the fallback.
fn constants_shown(constants: Option<crate::constants::Constants>) -> &'static str {
    use crate::constants::Constants;
    match constants {
        Some(Constants::OffSpecCbv) => "constants cbv",
        Some(Constants::Raw) => "constants RAW (FALLBACK: off-spec CBVs failed the probe; slower, picture changed on capture C)",
        None => "constants undecided",
    }
}

fn snapshot() -> [u64; COUNT] {
    std::array::from_fn(|i| TOTALS[i].load(Relaxed))
}

/// Starts the line (once; device creation calls it): a thread that logs it
/// every second for the life of the process.
pub(crate) fn start() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let began = Instant::now();
        let spawned = std::thread::Builder::new().name("victory-budget".into()).spawn(move || {
            let mut before = snapshot();
            let mut frames_before = crate::frame::current();
            crate::ftrace::init();
            loop {
                std::thread::sleep(Duration::from_secs(1));
                crate::line::watch();
                // The system's budget and our use of it, fresh for the line.
                crate::cardmem::refresh();
                let now = snapshot();
                let frames = crate::frame::current();
                let missing = crate::object::MISSING_CALLS.load(Relaxed);
                tracing::info!(
                    target: "budget",
                    "{}",
                    line(
                        &now,
                        &before,
                        frames,
                        frames.saturating_sub(frames_before),
                        began.elapsed().as_secs(),
                        missing,
                        crate::constants::chosen()
                    )
                );
                tracing::info!(target: "budget", "{}", crate::gauges::line(frames));
                // (Session MG) Who asked for the mirror's bound memory: once per 1,000 frames.
                if let Some(l) = crate::memory::asks::tick(frames, frames_before, began.elapsed().as_secs()) {
                    tracing::info!(target: "budget", "{l}");
                }
                // (2.8l, `VICTORY_FRAME_TRACE=1`) One line a present since the last second.
                crate::ftrace::flush(|l| tracing::info!(target: "budget", "{l}"));
                (before, frames_before) = (now, frames);
            }
        });
        if let Err(e) = spawned {
            tracing::warn!(%e, "new core: no budget line (thread not started)");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every counter is on the line, zero or not, under its name.
    #[test]
    fn every_counter_is_on_the_line() {
        let zero = [0; COUNT];
        let l = line(&zero, &zero, 0, 0, 0, 0, None);
        for (_, name, _, _) in SHOWN {
            assert!(l.contains(&format!(" {name} ")), "{name} missing from {l}");
        }
        assert!(l.contains("missing_calls 0"));
    }

    /// The constants path is on every line, and the fallback says so loudly.
    #[test]
    fn the_constants_path_is_on_the_line() {
        use crate::constants::Constants;
        let zero = [0; COUNT];
        assert!(line(&zero, &zero, 0, 0, 0, 0, Some(Constants::OffSpecCbv)).contains("| constants cbv |"));
        assert!(line(&zero, &zero, 0, 0, 0, 0, Some(Constants::Raw)).contains("constants RAW (FALLBACK"));
        assert!(line(&zero, &zero, 0, 0, 0, 0, None).contains("constants undecided"));
    }

    /// Budgets are per frame over the interval; invariants are totals.
    #[test]
    fn budgets_per_frame_invariants_total() {
        let mut now = [0; COUNT];
        let mut before = [0; COUNT];
        now[Counter::SubmitNs as usize] = 30_000_000;
        before[Counter::SubmitNs as usize] = 0;
        now[Counter::SyncPoints as usize] = 5;
        before[Counter::SyncPoints as usize] = 4;
        let l = line(&now, &before, 60, 10, 2, 0, None);
        assert!(l.contains("submit_ms 3.00"), "{l}");
        assert!(l.contains("sync_points 5"), "{l}");
        assert!(l.contains("frames 60 (+10)"), "{l}");
    }

    /// The find-pass invariant says on the line what it counts: the
    /// compare the PM approved (a total since the start, like the others).
    #[test]
    fn find_passes_says_what_it_counts() {
        let mut now = [0; COUNT];
        let before = [0; COUNT];
        assert!(line(&now, &before, 0, 0, 0, 0, None).contains(" find_passes 0 (the approved compare) copyback_bytes 0"));
        now[Counter::FindPasses as usize] = 81;
        let l = line(&now, &before, 60, 3, 2, 0, None);
        assert!(l.contains(" find_passes 81 (the approved compare) copyback_bytes 0"), "{l}");
    }
}
