# The harvest, designed (P2)

Owner: the PM. Session P2, 2026-12-02: a measurement, then a read-only design. The row is in `WAVE-C-PLAN.md` under
"After the overnight". The mandate is `PHASE2-PLAN.md` section 1; the goal and budgets are in `REWRITE-PLAN-V2.md`.

Labels: **M** measured, **R** read from code, **I** inferred. An I never stands as a fact in the recommendation.
Paths: `N/` = `crates/victory-gpu2/src/`. Medians are per frame over t >= 120 s unless a window is named.

Sources:
- Two release headless house runs of `main` (3064290) on 2026-12-02, both in the heavy landing class (19.3k and 21.6k
  `land_blocks`, so they pair with each other and with speed check 1b): `20261202-064732-p2-probe1` (the probe on) and
  `20261202-065351-p2-ctl1` (the same build, probe off). Run plan and tools: `/mnt/M.2/gta6/victory-lean/p2-harvest/`.
- The probe (branch `p2-harvest-instr`, opti `910205a`; run tree `p2-harvest-run` `a896a32`; diagnostics only, not
  merged). It splits step 4's card-tile visits by phase, and classifies every changed run by where it came from.
- Speed check 1b's runs (`1b-new1`, `1b-new2`, digest 55), re-read for the asks.
- The step-4 microbenchmark (`N/memory/harvest/bench.rs`) at today's tile shape, plus a prototype of a fused diff in it
  (on the probe branch).
- Four read-only readers: step 4; the landing, the asks and the compare; digest 17, 22, 25, 27-34, 46, 47, 54 and the
  2.8j documents; the ticks branch.
- One adversarial review of the first draft. It moved H2b ahead of H2, cut H2 back to a design question, raised H1's
  figure and dropped a card-floor claim (section 8).

## 0. In short

- **The 63 ms is work, not waiting on the landing (M).**
  - **Waits:**
    - In the control run, the worker waits on the card lock 2.0 ms a frame, 1.6 of it behind a landing.
    - The probe times every card-tile shard take, waits included, at 1.5 ms.
    - One wait is inside the work and not split out: Wine's heap lock. Step 4 allocates on every visit (R).
  - **The work** is three pieces of per-byte and per-run code:

    | Piece | ms a frame | What it is |
    |---|---|---|
    | Diff against "last sent" | 29.5 | 42 MB at 1.4 GB/s |
    | Per-run apply | 16.9 | undo, "last sent", counts |
    | Scatter records | 8.8 | |

  - Lock, read, ring, compare slots and first sends together are under 4 ms.
  - The step-4 microbenchmark reproduces the cost natively at today's tile shape: 54 µs a tile against 8 µs at 2.8's
    shape.
- **The work is per changed run: 1.2 M runs a frame (M),** ~2,400 per tile visited (~230 at 2.8), ~5 bytes each. Two
  near-equal halves:
  - **49 % on view pages the title shows at two or more addresses.** Every one of these runs is a byte a landing
    stored through another address of the page, so step 4 sends it up again: an echo.
  - **48 % on view pages shown once.** No landing marked them (bounded, see 1.3): title stores into memory a
    writable view covers.
  - Private memory is 3.5 %.

  Neither half is the card writing more. The step grew (11 → 35 → 63 ms) as indirect dispatches and the chain
  brought shared pages and wide writable views.
- **The harvest count is the design's (M).**

  | Harvests a frame (of 30) | Asked by |
  |---|---|
  | 8.8 | only the after-a-writing-batch flush (results) |
  | 9.8 | only asks a begun harvest covers, or that order met |
  | 10.8 | both of those kinds |
  | 0.6 | an ask nothing else covers |
- **Recommendation, in order, none needing an exception to the mandate:**
  1. **H1, step 4 at memory speed** (1 session; the same design, the same bytes out). The bench prototype runs at 19.7
     µs a tile against 54 (M). In game (I): card tiles 67 → ~25-27 ms, frame ~111 → **~70-75**.
  2. **H2b, readback-only passes** for results-only asks (1 session). It also measures whether harvest latency or
     harvest throughput paces the frame. ~9 ms or more (I).
  3. **H2, overlapping harvests: a design question, not a build.** It survives review only with a new seal rule (your
     call, 6.2) or with a small gain. Its frame figure, ~50 ms at best (I), rests on a latency model H2b's runs test.
  4. **H3's census** (one card tile per view page) rides on H1's runs.
- **How sure:**
  - The measurement: sure.
  - H1's size: moderate (a bench prototype, scaled by in-game factors measured per phase).
  - Everything after H1: low.
  - This plan alone is not expected to bring the house to the old core's ~47 ms. That needs H2 with the seal rule,
    or the echo and wide-view halves removed at their source (H3, or knowing what the card writes).
- **Sessions:** 2 sure (H1, H2b), plus 2-3 if H2 is approved after its design page.
- **Your decisions** (section 6): the order; the seal rule H2 would need; a finding about stale reads on shared pages.

## 1. The measurement

### 1.1 The harvest worker, per frame (control run `p2-ctl1`, M; 1b for comparison)

| | `p2-ctl1` | 1b (digest 55) |
|---|---|---|
| Frame p50 / p90 (ms) | 111.6 / 151.6 | 104.7-105.9 |
| Harvest worker busy | 110.9 | 101-105 |
| Harvests | 30.1 | 30-31 |
| Step 4: card tiles / plain tiles | **66.7** / 2.6 | 63 / 2.5-2.7 |
| Write watch / view guards (steps 1-2) | 11.3 / 9.8 | 10 / 8.8 |
| Readback stage (labels of it) | 7.5 (4.9) | 6.4 (4.2) |
| Join (waiting for the subscribers) | 5.2 | 4.3 |
| Recording, hand-over and the rest | ~7.8 | ~8 |
| Beside it on a helper: the subscribers (texture uploads, descriptor sync) | 23.0 (descriptor sync 12.4) | 19-20 |
| The worker's card-lock waits (behind a landing) / physical-lock waits | 2.0 (1.6) / 2.7 | 1.4 (1.0) / 2.0 |
| `present_wait` (the line waiting on harvests) | 73.7 | 67-71 |
| Results held a frame / their summed hold (ms) | 134 / 1,391 | 119-136 / 1,047-1,147 |
| Card busy (nvidia-smi) / our card work `card_ms` | 34 % / 10.8 | 33-34 % / 10.4-10.9 |
| Card memory: ours / the system's budget | 10.38 / 11.14 GB (93 %) | 90-91 % |

`main` now carries N2's fold, and both P2 runs had the landing split and the frame trace on. That puts them ~6 ms
behind 1b, most of it in the landing (33.6 ms against 26-29). The class is the same.

### 1.2 Step 4's card tiles, by phase (probe run, t 120-295 s, M)

| Phase | ms a frame | Notes |
|---|---|---|
| Shard take, waits included | 1.46 | every card-tile visit |
| Undo trim | 0.20 | |
| Read of title memory | 1.29 | 42.4 MB a frame (view tiles are read whole) |
| **Diff against "last sent"** (`changed`) | **29.5** | 1.4 GB/s; includes its `Vec` growth |
| "Both" stamps | 2.78 | instruments, always on; includes the probe's own copy of the runs |
| **Scatter records** (`tile_records`) | **8.84** | 1.96 M records |
| Ring room | 0.34 | |
| **Per-run apply** (undo push, "last sent", counts, long copies) | **16.9** | 1.22 M runs |
| First whole sends, compare slots | ~0 | 0.1 a frame: every card tile already has "last sent" |
| The probe's own classification | 8.6 | |
| Window records into the ring (after the loop) | 0.79 | outside `harvest_card_ms` |

- **Visits:** 834 a frame (593 found through view guards, 240 through write watch). 336 find nothing.
- **The probe's own cost:** probe run `harvest_card_ms` 68.8 less its own 8.6 is ~60; the control reads 66.7.
  - The probe also raised the worker's physical waits (6.1 against 2.7) and the landing (42.9 against 33.6 ms).
  - Its split is read as shares of the work, not as exact milliseconds.
- **Waits inside the work (R, from the review):** with the new core the allocator is the system's, which under Wine
  is HeapAlloc behind a process-wide lock shared with the landing, the subscribers and the HLE. Step 4 allocates per
  visit: `changed`'s growing run list, `differing`'s per part run, `Undo::new`, and the frees in `retain`. That time
  is inside the diff and apply laps and is not split. H1 removes these allocations either way.

**The step-4 bench reproduces the cost natively (M).**

| Shape | Current path, a tile | Diff / records / undo and "last sent" |
|---|---|---|
| 2.8 (230 runs of 7 bytes) | 8 µs | |
| Today's (2,000 runs of 3 bytes) | 54 µs | 33.8 / 14.5 / 5.7 |

In-game against the bench, per run (M):

| Phase | In game against the bench |
|---|---|
| Records | 1.0× |
| Diff | 1.4× |
| Apply | 4.9× |

The apply's excess is the writes into ~53 MB of cold "last sent" per harvest, where the bench cycles 1 MiB (I). The
cost is the per-run code and its memory traffic, not Wine's calls or the locks.

### 1.3 Where the changed runs come from (probe run, M)

The landing marks the dwords it stores in title memory, per address. Both of its store paths are marked: compare sets
and whole entries. A step-4 visit then classifies each run:
- **own**: the landing stored one of its dwords at this address within the tile's last two visits;
- **alias**: a landing stored one at another address of the same view page;
- **fresh**: neither.

| Tile kind | Visits | Runs | own / alias / fresh | Visit time (ms) |
|---|---|---|---|---|
| View page shown at 2+ addresses (7.1 addresses a visit on average) | 305 | 591 k | 0 / **591 k** / 0 | 24.4 |
| View page shown once | 288 | 581 k | 2 k / 0 / **579 k** | 34.3 |
| Private memory (write-watched) | 241 | 43 k | 3 k / 0 / 40 k | 3.0 |
| **All** | 834 | **1.22 M** | 5 k / 591 k / 619 k | ~62 |

**What this shows, and what it does not:**
- **Shown at 2+ addresses (M):** every run is the echo of a landing through another address of the same page.
  - **How (R):** the design keeps one mirror tile per address (`N/memory/directory.rs`: "every title address has its
    own mirror tile"). The landing updates "last sent" only at the address it landed through. Its stores dirty the
    page at every address.
  - The ledger already notes that results reach a page's other mirror tiles through title memory (labels row, "View
    pages shown at two or more addresses are never sealed"). What it costs is new.
- **The landing stored 0.58 M runs (2.54 MB) a frame; the alias runs are 0.59 M (2.75 MB) (M).** If every landed byte
  echoed at each of a page's other ~6 addresses, alias runs would be several times the landed runs.
  - **So either** many landings fall on pages shown once or on private memory, **or** most of a shared page's
    addresses are not card tiles.
  - **The second shrinks H3's prize.**
  - Not split by these runs. The census counters in H3 settle it.
- **"Own" is near 0 by construction (R):** the landing updates "last sent" at its own address, so a later run there
  needs a title store over the landed byte. "No landing touches pages shown once" is therefore **not** measured by
  "own".
- **"Fresh" is bounded (M):** the only title-memory writers the probe does not mark are CPU copies and the water read
  back. Together they store at most ~0.16 MB a frame (2.70 MB stored against 2.54 marked), against 3.66 MB of fresh
  bytes. So "fresh" is title stores (or the kernel's writes for the title), in tiles a writable view declares
  card-written. Declared ranges have been ~100× what the card writes since 2.8b (digest 22).

### 1.4 What the landing does (control run, M)

- **Work:** 51 items a frame (about 30 compare sets, one per harvest, plus ~21 whole entries). 21.6k blocks found;
  308 tile takes; 0.68 M store runs; 3.2 MB stored.
- **Time:** 33.6 ms a frame on the landing thread, of which:
  - the per-tile slim take 13.4 (`VICTORY_LAND_SPLIT=1`);
  - decode 0.7; faults 0.1; card-lock waits 5.4;
  - **~14 ms not split.** I: the pre-open of 275 tiles a frame, each a physical-lock take and a protection change
    under Wine, plus sorting and whole entries.
- **The hold:** 134 results a frame wait for their landing (`VICTORY_RESULTS_FIRST`, on), 1,391 ms summed.
- **Contention:** the title's other threads wait on card shards 103 ms a frame, summed over threads, mostly
  translation's per-draw declarations (R).
- **Not the pacing thread.** But it gates every held result, and its stores are the source of step 4's echo half.

### 1.5 Harvests a frame and what asks for each (control run; the same in 1b, M)

Each harvest is classed by the mask of the asks it served (`harvest_masks`, `asks_why`):

| Class | Harvests a frame |
|---|---|
| Only results asks (`c_flush`, behind every batch that wrote, because the hold is on; `d_carried`) | 8.8 |
| Only asks already covered: a harvest begun after the call (`*_begun`), or gates met by order (`b2_order`) | 9.8 |
| Results plus covered/order asks | 10.8 |
| At least one ask nothing else covers (an unfold with no begun harvest, `b1`, `b2_seen`) | 0.6 |
| **All** | **30.1** |

- Of single-reason harvests: flush 8.7, `b2_order` 3.6, `a_piece_harvest_begun` 3.2, `a_piece_value_begun` 1.1.
- **"Covered" is an upper bound (R, 2.8j):** a begun harvest covers an ask only if it also began after the
  submission's translation was done. 2.8k's reuse saw ~5 a frame refused for that.
- **The count is elastic (M, 1a against 1b):** 27 harvests at 35.7 ms frames, 30-31 at 105. The worker serves
  whatever was asked while the last one ran.

## 2. What the measurement says

1. **The frame is the worker,** which is busy all frame. Of it, ~60 % is step 4's byte work, and ~38 ms is
   per-harvest cost paid ~30 times a frame whatever is found: watch 11, views 10, readback 7.5, join 5, rest 8.
2. **Step 4 grew because the work per tile grew, not the tiles.** There are ten times the runs per tile of 2.8. Half
   are echoes of card results on shared pages, half title stores into wide writable views.
3. **No earlier lever made the per-run work cheaper:** lanes, shards, P and defer all moved or split it. It runs at
   1.4 GB/s where a word compare runs at 10+ GB/s. So H1 is not a repeat of the exhausted levers (the review agrees).
4. **Below step 4 there is a floor,** the subscribers (23 ms a frame), which run beside step 4 and are joined. The
   join is per harvest, so it rises before step 4 reaches the subscribers' total (digest 47).
5. **What the frame does once the worker stops pacing is not known:** the card, the landing, or the gates' latency.
   - nvidia-smi's busy share stayed at 33-34 % across frames of 36, 105 and 111 ms, so busy × frame is not a card
     time.
   - The card's own time per frame is not measured (section 7).

## 3. The options

Each option gives: what changes; why it stays exact; the frame, with arithmetic; card memory; build size; how we would
know early that it is not working; the city. While the worker paces, frame ≈ worker busy (M: 110.9 ≈ 111.6).

### H1. Step 4 at memory speed (a slim step 4)

- **What changes.** One pass over a tile's dirty parts, a word at a time, makes what four passes make today:
  1. one XOR per 8 bytes, the byte mask of each changed dword;
  2. the 8-byte scatter record, data masked as `tile_records` masks it;
  3. "last sent" updated where bytes changed;
  4. **the undo entry in today's exact encoding**: maximal byte runs, offset, length and old bytes, epoch-stamped,
     one `Undo` per visit;
  5. the run boundaries the counters need.

  Further:
  - Runs over 256 bytes still go as copies. This needs lookahead or a retraction, including a dword shared by a long
    run's tail and a short run (`N/memory/scatter.rs`).
  - Only dirty parts are diffed (scratch is stale elsewhere), and runs join only across adjacent dirty parts, as
    today.
  - No allocation per visit (reused buffers).
  - The "both" stamps become a mask OR per part.
  - Lock, read, ring and labels are unchanged.
- **Why exact.** It produces the same bytes:
  - the same records, the same long-run copies and the same "last sent";
  - **the same undo entries**, so the landing's byte-exact `later` and its replay (`slim.rs`), the seals' empty-undo
    check, `undo_epoch` and the epoch trim are untouched.

  A dword-granular undo, as the bench prototype keeps, would **not** be exact. A title change to byte 0 of a dword
  would mark bytes 1-3 "later" and drop a card result there (review).

  Checked as 2.8l checked the slim landing:
  - a native test running both paths over random tiles (runs at word and part edges, long runs and the shared dword,
    first sends, alias tiles), requiring byte-identical records, ring bytes, "last sent" and undo entries;
  - mutations; one review;
  - the harvest stress at **the same failure rate and kind as `main`'s** (~3 in 3,600, unexplained, digest 47 on).
- **The frame (I, from M parts).**
  - Bench: the fused prototype costs 19.7 µs a tile against 54 at 2,000 runs of 3 bytes. The game has ~2,440 runs of
    ~5 bytes per non-empty visit, and the in-game excess sits in the writes to cold "last sent" and undo, which the
    fused path keeps.
  - 19.7 µs × 1.22 (shape) × 1.7 (game) ≈ 41 µs × 498 non-empty visits ≈ 20 ms, plus lock, read, trim, stamps and
    empty visits ≈ 5-6 ms. **Card tiles ~25-27 ms** (from 66.7).
  - The join rises as step 4 nears the subscribers' 23 ms, per harvest (+3-8 ms).
  - **Worker ≈ 36.4 + 26 + 2.6 + join ≈ 70-75. Frame ~70-75**, if the worker still paces.
- **Card memory:** none taken or freed. PC memory: the same.
- **Build:** 1 session. One function in `N/memory/harvest.rs` beside today's (~400-600 lines with tests).
- **Early signs it is not working:**
  1. **The bench gate, before any game run.** The bench, made fair, must show the fused path at ≤ 45 % of the
     current path's time. Fair means: in-game shape, "last sent" rotated over ≥ 256 MB so it is cold, masked
     records, long runs, the real `Undo`.
  2. The first run's `harvest_card_ms` is over 35.
  3. The byte-identical test cannot pass without changing what the landing replays. That would be a design change,
     not H1.
- **The city:** the cost scales with runs. The city has more card writes on shared pages (echoes) and more title
  stores into wide views (I). At H1's rate a doubling costs ~25 ms more instead of ~65. H1 does not change what is
  sent.

### H2b. Readback-only passes (moved ahead of H2 by the review)

- **What changes.** An ask that only wants results (`c_flush`, `d_carried`) is served by a pass that:
  1. records the compare and readback list for the handed-over ranges, then the labels for them;
  2. sends it ahead of the next batch.

  It has no write watch, view guards or step 4.
- **Why exact.** It takes no title memory, so title stores wait for the next real harvest, as they wait for a
  harvest now. The design must state its epochs, as the review asks:
  - it never counts as a harvest for the line's gates;
  - it never advances `landed_after` or the undo trim past the last real harvest: its `through` is the last real
    harvest's epoch, or a landing trims entries it still needs and stores stale card bytes over later title stores;
  - it gives no new `SENT_THROUGH` for fetches;
  - the compare slots' `ready(epoch)` reads real harvests only;
  - it keeps the compare ahead of the next sync list;
  - it follows the ring's `close` / `landed` per pass.
- **The frame (I):**
  - 8.8 results-only harvests × ~1.0 ms of look and send each ≈ **~9 ms**.
  - More if results latency is on the critical path: 134 results are held a frame, 1,391 ms summed.
  - The mixed 10.8 stay full harvests.
- **What it also tells us:** whether the frame follows harvest throughput or the latency from ask to hand-over. Add
  that latency as a counter (a timestamp per ask and per hand-over).
- **Card memory:** none. **Build:** 1 session.
- **Early signs:** results-only passes under ~6 a frame; `results_hold_ms` growing; any stress failure of a new kind.

### H2. Overlapping harvests: a design question, not a build

- **What was proposed.** Split each harvest into two stages on two threads:
  - **stage A**, the look: labels and steps 1-3 of harvest k+1;
  - **stage B**, the send: step 4, record and hand-over of harvest k.
- **Why it does not survive as written (review, R).**
  - **The labels cannot run in stage A.**
    - They must precede the same harvest's write-watch resets (`N/memory/mod.rs`).
    - The seal test relies on three things: an empty undo log, `both.dirty` (stamped only in step 4), and a clean
      guard or write watch.
    - **A concrete loss:** a tile idle for 300 harvests is dirtied. A(k) takes it, which resets its watch. A(k+1)'s
      labels then seal it. B(k) skips the sealed tile, and the title's store never reaches the mirror. A seal during
      B(k)'s step 4 also trips P's check.
  - **The readback list** is built from the labels' output at a harvest's start and recorded beside steps 1-2. Moving
    it needs its own argument.
  - **The gain is bounded by latency, not throughput.** A batch waits for a harvest begun after its call and for that
    harvest's hand-over. Overlap shortens the wait from ~1.5 × T to ~A/2 + A + B. After H1 that is ~3.4 → ~2.5 ms a
    gate: ~25 %, a frame of **~50 ms at best** (I), not 40-45.
- **The two ways it could go on:**
  1. **Labels behind stage B.** Then A(k+1)'s step 1 waits too, and only record and hand-over overlap: ~5-8 ms (I).
     H2b gives more for less.
  2. **A new seal rule:** a tile in any harvest's taken-but-unsent dirty set is not sealable. That changes the labels'
     rule, so it is **your call (6.2)**, then 2-3 sessions. With it, ~50 ms at best (I).
- **Prerequisite either way:** the harvest stress is not clean on `main` (~3 in 3,600, unexplained). A protocol
  redesign should not be judged by it until that failure is explained.
- **The city:** stage B grows with card writes, stage A with title memory (watch cost goes by extent walked).
  Overlap helps while the two stay balanced. Steps 1-2 through the page scan (gate 2.8, 0-4 ms, I) would matter then.

### H3. One card tile per view page (echoes at the source), census first

- **What changes.** All addresses that show one view page are bound to the same card tiles instead of one mirror tile
  each. A card write through one address is then in the mirror at all of them.
- **What it removes:**
  - the echo half of step 4 (0.59 M runs a frame; ~10-12 ms after H1, I);
  - the shared pages' extra compare and `R` slots;
  - the stale-read window of 6.4.

  It also makes those tiles sealable: `seal_alias` refusals are 2,485 a frame (M).
- **Why exact:** it is the console's model, one page and one copy. Session 2.1 proved two mirror tiles on one heap
  tile (digest 11, r3/r8). The open risk is binding churn at remaps.
- **What it costs:**
  - binding changes at every remap of a shown page (75 forced remap tiles a frame, M; not split by shared or not);
  - the design rule "bound once, never rebound" (`PHASE2-PLAN.md` section 2) gives way;
  - sparse binding on the queue.
- **Card memory (I):** frees the extra mirror tiles and `R` slots of shared pages. Size unknown: the census measures
  it.
- **Build:** a harness proof under remap churn, then 2-3 sessions.
- **Now: only the census, riding on H1's runs:**
  - landed runs by tile kind;
  - card-tile addresses per shared page;
  - shared pages' mirror bytes;
  - remaps of shared pages a frame.

  Then decided with card memory (M2a, the city estimate).
- **Early signs:** bind time per remap over ~0.1 ms, or any driver line in the proof.
- **The city:** echoes scale with card writes on shared pages, likely the part of step 4 that grows most there (I).

### H4. The diff on the card (a merge on upload): not recommended

- **What changes.** Step 4 sends a card tile's dirty parts whole into the ring. A card pass writes the mirror only
  where the uploaded byte differs from `R`. The CPU's "last sent" (~0.9 GB of RAM) and undo log go. The landing takes
  "what we had sent" from an `R` block read back beside the mirror block.
- **It also answers the wide-view half:** tiles the card never writes become plain copies on the CPU side.
- **Exactness:** plausible, but it re-derives digest 17's and C10's arguments. The pass must run before the compare
  in the same list, and the landing's `later` rule changes form.
- **The frame (I):** step 4 card tiles ~3-5 ms instead of H1's ~25-27. The subscribers' floor absorbs much of the
  difference.
- **Costs:**
  - **Card time (I):** +1.2-2 ms a frame, against a card-work budget of 3 that is already at 10.8.
  - **The mandate:** it is a second card pass that compares bytes. It needs **an exception** to "card passes that
    only find changes: 0", or your ruling that a masked copy is not a find pass.
- **When:** only if H1 + H2b leave the worker pacing and the card shows room.

### H5. Ticks (card writes found from the translated stores): not for this problem

- **What it does (R, the ticks reader):** it replaces the compare and its 0.58 GB `R` with bits the translated stores
  set. **Step 4 is untouched.**
- **Measured (digest 31-32):**
  - card work 3.1 against 5.2 ms;
  - the landing handled 2.3-2.6× the blocks, and the frame was 39.1 against ~36;
  - three known ways to miss a write.
- **Bringing it level with `main`:** ~1 session of merging plus 300-500 lines for what `main` gained (by-address
  windows, the fold, C5's copies), then review, stress and runs.
- **The frame:** no gain on the pacing thread. The landing grows, and it gates the held results.
- **Card memory:** frees ~0.5-0.95 GB. That makes it a card-memory lever, to weigh at M2 against loose memory.

### H6. Ruled out: fewer harvests by covering (2.8j's reuse) and the gap join

- **Reuse (digest 31, 34):** p50 59 against 43; landing blocks ×2.2 with the compare; presents in pairs. H2b takes the
  safe part without changing what a gate harvest is.
- **The gap join** (`VICTORY_SYNC_JOIN`, send parts with many runs whole): it is off because of the in-flight blind
  spot (ledger: the narrow readback row). Sending title bytes whole over a card tile can clobber an unlanded card
  write.

## 4. Recommendation

1. **H1 now** (1 session).
   - Gate it on the bench made fair (1, early signs) before any game run.
   - Then 1-2 release house runs, paired by class, with the probe's H3 census counters riding on them, plus two
     counters:
     - ask-to-hand-over latency;
     - card reads through one address of a shared page while a card write through another is unlanded, in the same
       batch or a later one (6.4).
   - Exit: `harvest_card_ms` ≤ 35; byte-identical native test; mutations; the harvest stress at `main`'s rate and
     kind; one review.
   - It merges if exact (rule 5).
2. **H2b next** (1 session), with its epoch rules written first.
3. **Then one page on H2**, on H2b's latency numbers: labels behind B (small) or the seal rule (your call).
4. **H3:** decided later from its census, together with card memory.
5. **Off the pacing problem:** H4 and H5; H5 is a card-memory candidate. H6 is not repeated.

**Expected frame (I):** ~111 → ~70-75 after H1 → ~60-65 after H2b → ~50 at best with H2 and the seal rule. None of
this is a claim on the 33 ms goal: the house is not a parity frame yet (Wave C rule 1).

**How sure:** sure of the measurement. Moderately sure of H1's figure. Low on everything after it: the review cut H2's
figure from 40-45 to ~50, and what paces the frame once the worker stops is not measured.

## 5. Card memory, by option

| Option | Card memory | PC memory |
|---|---|---|
| H1, H2b, H2 | none | none |
| H3 | frees shared pages' extra mirror tiles and `R` slots (census) | none |
| H4 | `R` stays (it becomes "last sent") | frees ~0.9 GB |
| H5 | frees ~0.5-0.95 GB | none |

The recommended steps do nothing for card memory (93 % of the budget in the control run). That stays with M2a/M2 and
T3; the harvest work does not block them. M2a (digest 56, merged while this was written) found PC-memory tiles under
the one mirror work on this stack; none of the options here depends on where a tile lives.

## 6. Decisions that are the PM's

1. **Order:** H1, then H2b, then a page on H2. No exception to the mandate is asked for.
2. **H2's seal rule:** H2 is worth building only if a tile in a taken-but-unsent dirty set may not be sealed. Without
   that rule, the labels serialize and overlap gains ~5-8 ms. The rule makes fewer tiles sealable; its effect on
   card memory and readback is not measured. Decide after H2b.
3. **H4, if it ever comes:** it needs an exception to "card passes that only find changes: 0", or your ruling that a
   masked upload is a copy. It costs ~1.2-2 ms of card time against a card-work budget already at 10.8. Not asked
   for now.
4. **A finding: stale card reads on shared pages (R; I that it matters).**
   - A card write through one address of a shared view page reaches another address's mirror tile only after it is
     found, read back, landed, and sent up by a harvest.
   - A card read through the other address in that window reads the old bytes: later in the same batch or list, or
     in the next one or two batches. On the console both addresses are one memory.
   - The ledger has the propagation route (the labels row) but not the stale read.
   - Whether the title reads through one address what the card wrote through another within that window is not
     measured.
   - Recommended: the ledger row extended to say so, the counter of 4.1 on H1's runs, and H3 as the cure if it
     fires.
5. **For the record: the landing's unsplit ~14 ms** (1.4). One timer riding on H1's runs names it.

## 7. Not measured, and the cheapest way to each

| Missing | Cheapest way |
|---|---|
| H1 in game | H1's own first run |
| The card's own time a frame (the title's lists) | card timestamps around the title's submissions, on H1's runs |
| Ask-to-hand-over latency (does throughput or latency pace?) | a counter on H1's runs; H2b's runs |
| Landed runs by tile kind; card-tile addresses per shared page; shared pages' bytes and remaps | H3's census on H1's runs |
| Card reads of a shared page while a write through another address is unlanded | a counter on H1's runs |
| The landing's unsplit ~14 ms | the pre-open timed under `VICTORY_LAND_SPLIT` |
| Wine heap-lock time inside step 4 | H1 removes the allocations; the difference shows it |
| The city's runs per frame | a PM drive with the probe on (diagnostics build), after H1 |

## 8. The review

One fresh reviewer had the draft, the probe's code and numbers, and the code paths, and argued against the
recommendation. What it raised and what was done:

| # | Objection | Severity | Outcome |
|---|---|---|---|
| 1 | H2's labels cannot run in stage A: a tile dirtied after 300 idle harvests is sealed by A(k+1) while B(k) has not sent it, and the store is lost; a seal during B's step 4 trips P's check; the readback list's placement was misstated | blocks H2 | **Accepted.** H2 is now a design question with two forms (labels behind B, or a new seal rule for the PM) |
| 2 | H2's gain is bounded by gate latency, not throughput: ~3.4 → ~2.5 ms a gate, frame ~50, not 40-45 | changes a number | **Accepted.** Latency counter added; H2b first measures it |
| 3 | H1's prototype keeps dword-granular undo, which breaks the landing's byte-exact `later` (a card result in byte 1 lost when the title changes byte 0) and the per-epoch trim | changes the design | **Accepted.** H1 keeps today's `Undo` run encoding; the prototype's undo is not the design |
| 4 | The prototype omits masked record data, long runs and the shared dword, dirty-part limits and counters; it resets "last sent" by a 64 KiB copy | minor | **Accepted** into H1's bench gate |
| 5 | H1's figure is low: the game has 2,440 runs of 5.3 bytes per visit; the in-game factors are 1.0× (records), 1.4× (diff), 4.9× (apply); the join rises per harvest. Card tiles ~25-27, frame ~70-75; sections 0 and 4 disagreed | changes a number | **Accepted** |
| 6 | "Work, not waiting" leaves out Wine's heap lock inside step 4's allocations; the stamps' figure includes the probe's own copy; the probe perturbs physical waits and the landing | minor | **Accepted** as stated limits (1.2). The headline stands: the card-lock waits are 1.5-2.0 ms |
| 7 | "Own ≈ 0" is by construction and does not show that no landing touches pages shown once; alias ≈ landed with ~7 addresses a page means the echo is not "at every address"; fresh is bounded (unmarked writers ≤ 0.16 MB of 3.66) | changes 1.3 and H3's size | **Accepted.** 1.3 rewritten; census counters added |
| 8 | The ~38 ms card floor is busy × frame, and busy stayed 33-34 % across 36-111 ms frames | changes a claim | **Accepted.** Dropped; card time added to section 7 |
| 9 | H2b's exactness needs its epoch mapping (`landed_after`, undo trim, `SENT_THROUGH`, `ready`, ring, compare order); H2b should come before H2 and tests the latency model | changes the order | **Accepted** |
| 10 | Finding 6.4: the mechanism is right, partly on the ledger (labels row); the window includes later reads in the same batch, which the proposed counter could not see; static shared tiles were proven in 2.1 | changes the finding | **Accepted.** 6.4 and the counter widened; H3 cites 2.1 |
| 11 | The harvest stress is not clean on `main`: gates must say "same rate and kind", and H2 needs the failure explained | minor for H1, significant for H2 | **Accepted** |
| 12 | Left out: the gap join (ruled out, in-flight blind spot) and the page scan for stage A; the PM's "levers exhausted" framing does not rule out H1 (P1 split the per-run code, never made it cheaper) | minor | **Accepted.** H6 names the gap join; H2 names the page scan |

**The reviewer's verdict:**
- H1 survives as the first step, with the figure and the undo encoding corrected.
- H2 as first written does not survive.
- H2b moves ahead of it.
- The H3 census is fine with two more counters.
- The card-floor claim goes.

All of it is folded in above.
