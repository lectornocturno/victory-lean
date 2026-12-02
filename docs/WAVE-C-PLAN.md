# Wave C plan: a complete frame that fits, measured honestly

Owner: the PM. Drafted 2026-12-01 after session 2.9a. Replaces Wave C and Wave D of `PHASE2-PLAN.md`. The goal and
budgets are `REWRITE-PLAN-V2.md`'s; the design is `PHASE2-PLAN.md` section 2; facts are in `phase2-digest.md`
(sections 33-35 first).

## 1. Where we are

| | Measured at the house |
|---|---|
| The design's bet | Holds: submit thread 1.3-3.6 ms against the old core's 42; every invariant 0 in every run |
| The frame we measured | Partial: 2D only. Textures off, ~4.8k indirect draws a frame left out, a compute chain switched off |
| Textures on | p50 59 ms (off 34.9; old core, full frame, 43-46); frames alternate |
| Card memory, textures on | Full: 11.98 of 12.28 GB. Ours besides textures ~5.3 GB (mirror ~3.0 and rising, compare 1.07, ring 0.26, rest ~1.3); the desktop holds 1.1 |
| The pacing thread | ~35 ms of serial work a frame on the partial frame, 57 with textures |

Two of the texture costs have plain causes: made texture views are rebuilt at every sight (~9.5k a frame), and the
texture budget is below the house's working set, so textures are evicted and re-made all run.

## 2. The mandate

`PHASE2-PLAN.md` section 1 applies in full (invariants at their stated values on the budget line, budgets on the
same line, no old-core mechanism back without the PM, the shortcut ledger, speed judged at fixed points, V2's rules
and `CLAUDE.md`). Wave C adds four rules:

1. **A speed number counts only on a parity frame**: a frame whose picture matches the old core's, with no left-out
   counts on the translate line. Until then every session reports the budget line as "cost arriving". Nobody tunes
   it and nobody reports it as a result.
2. **Card memory is a budget.** The budget line carries our process's card memory against the system's budget for
   it, texture memory, and texture re-makes. Limits: under the system's budget with margin; textures at or below
   the old core's on the same run; no thrash (re-makes near 0 once the scene has settled).
3. **Fix causes, not numbers.** A session builds what its row names. Anything it finds that is larger than a setting
   is named with its measured cause and goes to the design gate or the PM.
4. **Every row has an expected number of runs, a stop rule and a fallback** (reworded 2026-12-01, the PM's rules;
   run counts written earlier in this plan as "at most N" or "Runs: N" read as "expect about N").
   - **Queueing.** Queue what you already know you need: a run may be queued as soon as its purpose and configuration
     are settled and do not depend on a result that is not in yet; independent runs (an on/off pair, a control, the
     same test on both cores) go on together. A run that depends on an earlier result waits until that run is back
     and read. No runs "just in case": each run's purpose is written before it is queued. Results are read and
     written up in the order the runs were made.
   - **Counts.** The expected number is a planning figure, not a permission. A run lost to a mistake or to the
     machinery is noted as void and rerun; it does not count and needs no permission. If the work needs more runs
     than expected, the session carries on and says why in its report.
   - **What stops a session is the question, not the count:** the row's stop rule fires; the runs have stopped
     answering the row's question and the session is testing new ideas beyond it (a change of scope: to the PM); or,
     as a backstop, at about twice the expected runs with the question still open, it stops and reports what is known.
   - **Withdrawing.** A session may withdraw its own not-yet-started run when an earlier result has made it
     pointless. Never another session's run, and never to reorder the queue or make room.
5. **Only finished work goes to `main`** (added 2026-12-01, the PM's rule). A session merges what met its exit and
   is on by default, plus tests and its docs. Anything exploratory, off by default, or diagnostic stays on its own
   branch pushed to `opti`; the digest names the branch and commit. If in doubt, it stays on the branch and the PM is
   asked. (On `main` before this rule: C9's probe, C10's `VICTORY_RESULTS_FIRST` and counter.)

## 3. Stages

Paths: `N/` = `crates/victory-gpu2/src/`, `G/` = `crates/victory-gpu/src/`. **∥** = can run at the same time in
separate worktrees. Every session: a fresh-eyes review before its first game run of new code; both cores build;
`cargo xtask policy --staged` before each commit; digest section and ledger updated at close.

### Stage 1: textures usable, the frame fits (three sessions, ∥)

| # | Scope | Exit | Read / reuse |
|---|---|---|---|
| **C1 Texture views made once** | Made texture views enter the key cache, keyed by record and the texture's serial, so a slot re-made from a record seen before is a descriptor copy (as buffer views are). Invalidation on eviction and re-make; a "waiting for first upload" result is never cached. Runs: 1. | With views on: texture slots made a frame at the count of new records (from ~9.5k), sync wall within ~1 ms of views off. Exact: native cases for evicted, re-made and waiting textures; mutations caught. **Done 2026-12-01 (digest 38), exit not met:** exact (10/10 mutations, review), cacheable views made once (73 puts, 5.8k hits a frame, 0 stale), but 4.1k uncacheable texture makes a frame remain and the sync wall stays 12.4 ms (off 6.0): to the PM | Digest 35 cause 1. `N/descriptor/fast.rs`, `round.rs` (`Cached`, `KeyTable`), `book.rs` `Session::quick`, `host.rs` `make_locked` / `evict_textures`, `N/texture/mod.rs` `sweep` |
| **C2 Fit on the card** | (a) Ask the system for our card budget; card memory, texture memory and re-makes on the budget line. (b) Written textures made at first use, not at creation (3.45 GB held against the old core's 1.9). (c) Texture room and budget follow the system's budget instead of fixed 7 GiB / 5,000 MB. (d) The compare's reference sized to its use (1,024 MiB reserved, ~491 used). (e) Offline only, no fix: why the mirror's bound memory keeps rising, why the landing's blocks are 2.4x with views on, and a paper estimate of the city's fit from study C's sizes. Runs: 2. | House, views on: under the system's budget with margin, no "filled textures refused" line, re-makes near 0 after settling, textures <= the old core's 5.1 GB. The city estimate in the digest, marked I. First use must not be found per draw (mandate): if that is the only way, stop and report. **Done 2026-12-01, exit NOT met (digest 37):** (a)-(d) built; one run of two (`c2-on1`): 98.6 % of the system's budget, written textures 3.45 GB (all asked at load: first use is creation in effect, later would be per draw, stopped), filled refused all run, re-makes 0 after t 200 s, compare 1,065 -> 580 MiB. City estimate (I): fits only with textures giving way. To the PM: written textures (policy) and the mirror's growth (design gate). | Digest 35 causes 2-3; study C report. `N/texture/mod.rs` (`room`, `for_card_written`), `N/texture/policy.rs`, `N/budget.rs`, `N/memory/card.rs`, `G/texture.rs` (`room`, `room_cut`, `let_go_idle`) for the old policy |
| **C3 The compute chain** | The 12-program chain hangs the card and is switched off (`VICTORY_HANG_CHAIN_OFF=1`); the old core runs it, so parity needs it. Follow the two open leads: heap sync rewriting slots the card still uses; cross-queue pieces in one submission with no barrier. **Timebox: one session, 3 runs.** | Two 600 s house runs clean with the chain on, the switch out of the run configuration, cause written down. At the cap: what was ruled out, to the PM; Wave C goes on with the chain off and the gap named at the parity check. | Digest 23-24. `N/list/translate/host.rs` `dispatch` (`HANG_CHAIN`), `N/descriptor/sync.rs`, `N/line/order.rs`. **Done 2026-12-01, not fixed (digest 36):** 3 runs, all hung in the chain. Lead 2 (cross-queue pieces), lead 1 (heap slots rewritten in use) and card-side ordering of any kind were ruled out. Left: the chain's inputs as data (memory layer or root-view reach). The chain stays off and is the named gap at the parity check |

After C1 and C2 merge, C2's exit run is repeated once on `main` with both in (1 run). **The PM then decides the
texture-view default.** Recommendation written into the row: on from here, whatever the frame reads, because nothing
after this can be judged without a picture. The frame is recorded, not judged.

### Stage 1b: what Stage 1 left (added 2026-12-01, the PM's go; three sessions, ∥)

Stage 1 closed with its exits mostly not met (digest 36-38): the house sits at 98.6 % of the card budget with filled
textures refused, ~4.1k texture views a frame are still made at every sight, and the chain still hangs with ordering
ruled out. A read-only study of the old core (this plan's session, no runs) found its texture policy can come over
inside the mandate. The joint run of C1 + C2 on `main` was never made: C8's first run is that run.

| # | Scope | Exit | Read / reuse |
|---|---|---|---|
| **C8 Textures the old core's way** | (a) First run, before any change: `main` as is, views on (the owed C1 + C2 run): the split of the uncacheable texture makes (`texture_not_made`), `written_first_use` split by caller (a counter, added first). (b) A written texture's host copy is made when a list names it (barrier, targets, clear, copy, resolve), a present, or a UAV slot, and **not** when an SRV view is made: SRV slots of an unmade written texture wait as null and are made when the texture is (the old core's `wait_for` / `make_waiting`). Never from a draw reading a table. (c) Filled textures under pressure: made from the first viewed level, smaller mips as the room fills (`room_cut`: 1024 / 512 / 256), refusal only at the very top, a filled floor, a separate room kept for written textures, the old core's idle times. (d) The upload ring in PC memory (`VICTORY_RING=upload`) if its sync-copy cost is small; measured. Runs: 3. | House, views on: under the system's budget with margin (target <= 90 %), `texture_refused` ~0, re-makes ~0 after settling, written textures near the old core's 1.9 GB, no slot null for want of room. Texture slots made a frame by the plan path near the count of new records, or the remaining kind named. Exact: native cases for waiting slots made at the first naming and for a UAV-first texture; mutations; one fresh review. Frame recorded, not judged. The mirror is not touched (the PM's, at the gate). **Done 2026-12-01 (digest 40), exit not met:** (b), (c) built and exact (351 native, 20/20 mutations, review, textures proof); 3 runs. Written 3.45 -> 2.77 GB (1.65 of it held only by unordered-view slots), card 95.3 -> 92.2 %, refusals 518k -> 61k a run (not ~0), filled churn at the 2 GiB floor; the 4.1k uncacheable makes are views with no resource, not room. (d) measured: +1.1 ms card work, its 256 MiB taken by textures; not made default. To the PM: unordered-view slots wait or make; the mirror. | Digest 37-38. `G/resource.rs` `hosted`, `G/descriptor.rs` `wait_for` / `make_waiting`, `G/texture.rs` `room`, `room_cut`, `let_go_idle`, `texture_floor_bytes`, `targets_room_kept`, `vram_keep`; `N/descriptor/texture.rs` `resolve`, `N/texture/mod.rs`, `N/texture/policy.rs`, `N/cardmem.rs`, `N/list/translate/host.rs` (where lists name textures), `N/memory/card.rs` (ring) |
| **C9 The compute chain, second box** | Ordering is ruled out (digest 36): what is left is what the chain is fed. (a) In a diagnostics build the card-stuck report reads the stuck dispatch's loop-count inputs (root constant buffer, per-dispatch upload words) from the mirror and from title memory and prints both. (b) One hypothesis run: the old core's 64 KiB cap on UAV root views against our `VICTORY_ROOT_VIEW_MB=1`. **Timebox: one session, 2 runs.** | As C3: two clean 600 s runs with the chain on and the cause written down; or, at the cap, the input and layer the diagnostic names (or that it names none), to the PM. The chain stays off meanwhile. | Digest 23-24, 36. `N/list/translate/host.rs` `dispatch`, the card-stuck report, `N/pipeline/root_layout.rs`, `G/` root view cap. **Done 2026-12-01, not fixed (digest 39):** 2 runs. The probe is built (`VICTORY_CHAIN_PROBE=1`, diag) but never saw a hang: run 1 ran 600 s clean with it on, and run 2 hung with it off. The 64 KiB cap is ruled out: it is the old core's root constant-buffer cap, and nothing at the house binds a root UAV. View addresses read at translation are ruled out: none are taken. Pattern (I): both clean chain-on runs ever seen added CPU work on the translation worker at the chain's dispatches, which points at a CPU-side race. To the PM; the chain stays off |
| **C4 Indirect draws** | Starts now (row below, with its preparation commit). | | |

C5-C7 wait for C8: they cannot be judged while texture slots are null.

### Stage 1c: results before signals (added 2026-12-01, the PM's go; C10 alone on the memory layer, C6 beside it)

Stage 1b closed (digest 39-41): the 3D world draws (C4), textures follow the old core's rules at 92 % of the card
budget (C8), the chain still hangs (C9), indirect dispatches hang the same way in a title program (C4), and the whole
present goes black from ~frame 1800 with indirect draws on. A read of the memory layer (this plan's session, no runs;
R, not yet reproduced) found one defect that fits both hangs:

- A batch's fence, value and timestamp stores land at that batch's landing (`line/landing.rs` `serve` / `land`), but
  its card results reach title memory and "last sent" one harvest later (`narrow.rs`, `line/order.rs`
  `batch_landing`). So the title is told "done" before the results are in its memory.
- A title store made in that window is lost in two ways: equal to "last sent", it is not sent up (step 4 of
  `Spine::harvest_beside` diffs against "last sent"; the card keeps its own value); and the late landing stores the
  card's older result over it (`write_title` is a plain store; the undo log covers only bytes a later harvest sent).
- Both hanging programs loop on counts read from memory, and both hangs go away when the piece is sent later.

| # | Scope | Exit | Read / reuse |
|---|---|---|---|
| **C10 Results before signals** | (1) **A native test first, no game run:** the title stores the old value between a card write and the next harvest (from `a_byte_both_wrote_in_one_batch_ends_as_the_titles_everywhere_in`, `harvest.rs`), and a different value after the harvest's scan and before the readback lands. If both end as the title's, the defect is not real: stop and report. (2) The fix: a batch's `FenceSet`, `Value` and `Timestamp` landings are held until the harvest readback covering that batch has landed; the line still treats them as met by order on the card side. Behind a setting, the old path when off, until the runs. (3) A counter in the landing: bytes where title memory differs from what the harvest read (a title store about to be overwritten). (4) The chain probe on in every chain-on run. (5) Riding on the runs, no extra run: of the written textures held only by unordered-view slots (1.65 GB), how many the title ever puts in a writable state (creation state or barrier), for the PM's unordered-view decision (digest 40). Runs: 3 (chain on; indirect dispatches on, `VICTORY_INDIRECT=1`; one spare). | The native test fails before the fix and passes after; mutations caught; line and harvest stress pass; one fresh review. Two 600 s house runs clean, one with the chain on and one with indirect dispatches on, or what the probe and the counter show at the hang. The cost reported, not tuned: title-waited ms, `present_wait`, frame. If the hangs remain with the defect fixed, the fix stays (it is exactness) and the hang goes back to the PM with the probe's output. | Digest 17, 36, 39, 41. `N/line/landing.rs`, `N/line/order.rs` (`batch_landing`, `Step::Signal`), `N/memory/narrow.rs`, `N/memory/harvest.rs`, `harvest/slim.rs`, `N/list/probe.rs`, `harvest/stress.rs`, `line/order/stress.rs` **Done 2026-12-01 (digest 43), hangs not fixed:** the defect is real (native test: the title's store lost in 8/8 cases; in the game the counter saw ~1 KB in 79 s with the fix off) and fixed behind `VICTORY_RESULTS_FIRST=1` (exact: 368 native, 15/15 mutations, stress, review). Both hangs remain with it on (chain ~305 s, indirect dispatches ~53 s); counter 0 with it on. Cost: ~130 signals held a frame, `present_wait_ms` ~55-60 against ~34. Texture count: written textures held by unordered views alone were all created COMMON (853, 1.6 GB), none writable, none named by a barrier. To the PM |
| **C6 Small picture items** | Starts now (row below), with one item added and put first: **the black present from ~frame 1800 with indirect draws on** (digest 41): find the cause from C4's picture run and the diag capture; fix it if it is one of C6's own items, name it otherwise. | | |

C5 and C7 wait for C10: C5 works in the landing and readback code C10 changes.

### After Stage 1c (2026-12-01, the PM's decisions; digest 42-43)

- **The hangs are parked.** C10's defect is real (a title store made after "done" and before the results land is
  lost: 8 of 8 native cases; ~1 KB a minute at the house) and its fix exact, but both hangs remain with it on, and it
  costs ~55-60 ms a frame of waiting, so `VICTORY_RESULTS_FIRST` stays off. The chain and indirect dispatches stay
  off as named gaps. No further session tests a guess at the hang. If the picture after C5 shows something missing
  that the hung work makes, one session, on a branch: a total-work cap in the hanging programs' translation
  (diagnostics only) so the dispatch ends instead of hanging and reports the count it was fed and where it loaded it.
- **Unordered-view slots keep making their textures** (C8's question): all 853-932 such textures are created COMMON
  and written with no barrier naming them. Card memory relief is the mirror's, at the design gate.
- **The design gate gains an item:** the lost-store defect closed at a cost the frame can carry (a batch's written
  ranges in its own landing, or another way).
- **Order now:** C5 (first run a picture run: does the exposure settle), then C7, then the parity check.
- **After C5 (digest 44):** the exposure does not settle with its read-backs made; the exposure's other candidate
  legs are all parked or left-out work. For the PM: merge `c5-copies` or not, memory by address (a/b/c), the water
  read back's counter run.

### The design gate, brought forward (2026-12-01, the PM's decision after C5, digest 44)

C5's read-backs run and the scene still swings; five pieces are still missing, each blocked by something hard (the
chain and indirect dispatches by the hang, memory by address and the copies from unmirrored memory by the memory
layer's rules, twins by a design). The three problems the gate exists to decide are already measured and all sit in
the memory layer: the pacing thread (35-57 ms a frame), card memory (92 %, a mirror that never shrinks), and title
stores lost after "done" (exact fix: ~55-60 ms a frame). A correct picture is not needed to decide them. So: **new
coverage work pauses** (C7, by-address, the hang; branch `c5-copies` stays unmerged), and two sessions run now, ∥.

| # | Scope | Exit |
|---|---|---|
| **G1 Knock-out on the old core** | The old core draws the house right with all five pieces running. On a branch (diagnostics-only switches, never merged; the old core on `main` stays frozen) leave out, by switch: the compute chain, indirect dispatches, memory by address, texture copies from unmirrored memory, twins kept alike. Short headless house runs with captures, compared with `picpair.py` against a baseline of the same build. **First run: all five out.** If the scene does not swing, the swing is the new core's own fault and not missing work: stop and report. If it does: one piece out a run. At most 7 runs of ~120 s. | A table: piece, what its absence does to the picture (the swing, something else visible, nothing at the house). To the PM and to G2. **Done 2026-12-01 (digest 45), 9 runs, branch `g1-knockout` (opti, `746b70f`):** indirect dispatches left out turn the scene black and keep it black (as all five out); no piece left out makes the white phase (a new-core fault, I); the chain draws the vegetation; memory by address colours the light (~10 luma); the copies from title memory are needed to load (two crashes), not at the house; twins: nothing at the house |
| **G2 The memory layer, rule by rule** (read-only: no code, no runs) | For each memory rule, the old core's way beside the new core's: what it is (R), why the old one is correct, what made it slow (the rule, or doing it serially and per draw), whether it can run on the new core's workers inside the mandate, and its cost (M / I). Rules: title-to-card sync (when, what, how often, how many threads); card-to-title results (what comes back, when against the "done" signal, how card writes are known: 29 MB a frame read back against the old core's 12); where memory lives and what is released (the mirror against in-place and capped card copies); memory by address; texture copies from unmirrored memory; twins; what each core feeds the hanging programs. **Default to argue against: the old core's rules on the new core's threads.** One independent reviewer argues against the recommendation before it goes to the PM. | `docs/WAVE-C-GATE.md`: the table; a recommendation (targeted fixes, or the card-to-title direction redone, or more) with what is measured and what is not; the rows that would follow, sized; the decisions that are the PM's, including any exception to the mandate asked for, with its cost. **Done 2026-12-01 (`docs/WAVE-C-GATE.md`, reviewed adversarially):** targeted fixes inside today's design, no exception to the forbidden list. The old rule holds for results before signals, memory by address and copies from unmirrored memory, and in part for placement (a PC side for memory the card never writes). It fails for sync (per-draw ranges) and twins (per-draw use). First steps: S0 measures the existing hold in release (the +25 ms was not like-for-like: 70.0 against 72.7 in the same window); P1 puts step 4's card tiles on lanes (13.6 ms of real CPU); M2 counts before placing. G1: missing indirect dispatches black the old core's scene, so parity waits on that parked hang. 4.5-6.5 sessions; to the PM |

### After the gate (2026-12-01, the PM's go; `docs/WAVE-C-GATE.md`, digest 45)

The gate's recommendation is taken: targeted fixes inside today's memory layer, no exception to the mandate, its
rows S0, P1, M1-M5 as written there, with three amendments:

1. **The pacing thread has a target and a tripwire.** Target at the house, `c5-rel1`'s configuration (busy 46.2 ms,
   `present_wait` 19.3): worker busy <= 30 ms. After P1's measured result and the page-scan microbenchmark's
   prediction, if the two together do not reach it, the next step is one design session on fewer or overlapping
   harvests (to the PM), not another lever.
2. **The white phase has an owner** (row W1): G1 showed no missing work makes a white frame; it is the new core's own.
3. **The gate's sizes are estimates** (Wave C's own ran about double). Nothing here is a claim on the 33 ms goal: the
   first like-for-like check still needs indirect dispatches.

Corrections the gate made to this plan's earlier text: the hold's "55-60 ms a frame" was not like-for-like (matched
window: `present_wait` 70.0 on / 72.7 off), and "29 MB read back against 12" compared a copy's size with bytes stored
(found blocks are ~3.4 MB).

**Start now, ∥:** S0 (with the split counter riding), P1, M3. **Then:** W1 when a session frees; M2 after S0's
counter (the PM's choice of form); M1 only if S0 says the hold costs; M4 with M3's merge decision on `c5-copies`; the
PM's indirect-dispatch decision after M3 (one run with M3's readers in, `VICTORY_INDIRECT=1`; the work-cap diagnostic
session only if it still hangs).

- **S0 done 2026-12-01 (digest 46), 4 runs:** in the like-for-like pair the hold costs +4.6 ms of frame p50. That is
  inside the noise floor set beforehand (5.5-7.3 ms), with the same sign in every block, plus +5 harvests and +7 ms of
  worker a frame; no title waits. The heavy pair showed ~0. Recommendation to the PM: on by default (at P1's merge), M1
  not built. The split counter (branch `s0-split`, opti `8da2ee5`, not merged):
  - declared writes and the compare are 0 % loose memory;
  - the mirror is 69 % loose (2.34 of 3.38 GB);
  - the worker's time is mostly buffer memory (step 4's card tiles 95 %).
  M2's PC side for loose memory is supported by that; the harness proof is next.
- **P1 done 2026-12-01 (digest 47), 1 run, stop rule met; nothing merged (rule 5): branch `p1-card-lanes` (opti,
  `064852b`, off).** Card tiles on lanes are exact (374 native forced on, 11/11 mutations, review, stress with no new
  failure kind). But in the run the lanes waited 10.5 ms on locks: worker 52.3 against the control's 48.6. Even
  without the waits, step 4 is bounded by the subscribers beside it (~20 ms a frame). The page-scan benchmark
  predicts 0 to ~4.3 ms for write watching (I) and a loss for view guards (14.3 GB of views to walk). **Together they
  do not reach the 30 ms target (best ~44).** By the tripwire: one design session on fewer or overlapping harvests,
  the PM's call. Found on the way: the harvest stress fails on `main` with an oracle-or-defect kind (~0.1 % of runs),
  not looked into. S0's "hold on at P1's merge" needs its own commit, since P1 merges no code.
- **M3 done 2026-12-01 (digest 48), 1 run; nothing merged (rule 5, in doubt): branch `m3-address` (opti, `5b0f4e5`,
  on by default).** The old core's rule is built and exact (21 native tests; 28/29 mutations, the one left equivalent;
  review; card proof `address` PASS). The builder and two named programs are left out (carried over). Every other
  by-address user runs through a directory in the mirror, with faults once a frame, and only small named buffers come
  back. A 4 GiB raw view reads zeros on this stack, so the windows are 512 MiB (257 heap slots). At the house with
  indirect dispatches off nothing changes: p50 46 vs 48, by-address users left out 0, builder 64-78k. One open item:
  Xid 31 at the kill at 300 s (play 0), unexplained. **Ready:** the PM's indirect-dispatch run, on `lean-m3-rel`.
- **H1 done 2026-12-01 (digest 49):** no loops in the program; the one input that differs between the cores is its
  append counters, not reset on the new core at a recording's head (the title's direct reset dispatch); not shown to be
  the cause. To the PM.
- **The indirect-dispatch run, 2026-12-01 (`m3-ind1`, digest 48):** it still hangs at ~54 s in
  `3b471c122be79b3e`, with the by-address readers running beside it. The readers are not the cause; every feed
  difference of gate 2.7 is now ruled out. Next, the PM's call: the work-cap diagnostic session.

| # | Scope | Exit |
|---|---|---|
| **W1 The white phase** | With indirect dispatches out the old core's scene is steadily black; the new core's swings to blown-out white. Find what in the new core makes the white frames (from C6's and C5's picture runs and a diag capture first; candidates I: the ambient stand-in, castable views, the exposure fed by work left out). Runs: 2. | The cause named with its evidence; fixed if small and exact, else to the PM. The new core's scene steady (black, like the old core's with indirect dispatches out) until those run. |

### The indirect-dispatch hang: the one diagnostic session (2026-12-01)

S0, P1 and M3 are in (digest 46-48). The PM ran M3's build with `VICTORY_INDIRECT=1`: **hung at 53 s**, with the
by-address readers in. So the last untested feed difference (gate 2.7) is ruled out, and the plan's condition for the
one diagnostic session is met (G1: the scene is black without this work). The hang came at ~58 s (C4), ~53 s (C10)
and 53 s (M3): the same moment each time, about the first gameplay frames (I). That is not a race: the program is fed
wrong from its first real run.

| # | Scope | Exit |
|---|---|---|
| **H1 The hang, read instead of guessed** (branch only, rule 5; one session, 3 runs) | (1) **Make it survivable** (diagnostics only): a total-work cap per invocation in the translation of the hanging program and the one before it (the per-loop limit of 256 does not bound nested loops), so the dispatch ends; when the cap is hit it records the program, the loop, and the counts it read with where it loaded them. (2) **Read what it was fed:** at that dispatch, on the new core, the bytes of every buffer and constant it binds, from the card's copy (now readable: the card survives) and from title memory. (3) **The same on the old core** at the same dispatch of the same program (diagnostics switch on a branch, as G1's; the old core on `main` stays frozen), and the two set side by side. No guess is tested: the runs only read. | The input that differs between the cores at the hanging dispatch, and the layer that fed it, named with the bytes; or, if nothing differs, that fact with the evidence, to the PM. A fix only if it is small, exact and inside the mandate; otherwise named and brought to the PM. No further hang session without the PM. **Done 2026-12-01 (digest 49), 3 runs, not fixed; branch `h1-hang` (opti, not merged).** The program has no loops: step 1 had nothing to cap, and the PM chose a snapshot instead. Textures cleared (it hangs with every texture slot null). The snapshot on both cores at the stuck dispatch (stamps name it: `fc5e66f8f873d3bb`, 434 groups): every view and byte the same on both cores, title = card, **except u8, the append counters: the title's own reset (a direct dispatch of `9146291b38ea9ce1` at a recording's head) is missing on the new core before the first append of 21 of 97 recordings** (old core: 0 of 640). 20 of those 21 dispatches finished, so it is not shown to be the cause. To the PM. **Second round (digest 49), 1 run of 3, stopped at the cause:** the reset runs but its table lies past the host heap's cap (title slots 1.0-1.245 M of 1,245,184; host 1,000,000; this card takes at most ~1,045,000): it reads the null slot and writes nothing; the stuck dispatch's own table is past the cap too. The ledger's heap-cap shortcut; no setting fixes it; per-draw copies (mandate exception) or a heap fold (design). To the PM |

### The cause of the indirect-dispatch fault: the host heap's cap (2026-12-01, digest 49 second round)

H1 read it: the title's view heap has 1,245,184 slots, the host's 1,000,000 (this card's most ~1,045,000), and every
table past the cap reads the null slot (the ledger's 2.6 shortcut, never counted per frame). The missing reset is one
case (65 of 65 affected heads past the cap; 229 of 229 under it reset), the stuck dispatch another. Its reach is
every draw and dispatch whose table lies in title slots 1.0-1.245 M. The old core's way (tables copied into slots of
its own at each draw) is forbidden by the mandate and is not taken.

| # | Scope | Exit |
|---|---|---|
| **D1 The heap fold** (H1's session continues: census and design; the build in a session after the PM's word) | (1) **Census, offline first, at most 2 runs:** how the title uses its 1,245,184 slots: ranges ever written, slots live at once, where table bases fall and how the title hands out table chunks (and reuses them), the range of indices shaders compute into the heap, how many draws and dispatches a frame have a table past the cap. (2) **A one-page design** from it, simplest first: a fixed fold if a hole of >= ~200-245k slots is never used; else title chunks mapped onto host chunks as they come into use, table bases translated where a list binds them (per command, never per draw), the descriptor sync writing through the map, a host chunk reused only when no unlanded list names its title chunk; shader-computed indices kept identical, or the design says what they need. Two live title slots never share a host slot. | The census table and the design, with what is measured, to the PM. Until built: tables past the cap counted per frame on the descriptor line (a shortcut that drops work is counted). **Done 2026-12-01 (digest 50, `docs/D1-HEAP-FOLD.md`), 1 run of 2:** two never-written holes (192,512 + 18,432 slots), a 432-chunk table ring turning in ~3 frames, shader-indexed slots all below 0x21000 (A beyond the measured ones); past the cap a frame 2,150-3,530 draws and 350-410 dispatches (counted on the descriptor line, branch `h1-hang`). A fixed fold fits at the card's largest heap (~1,041,450, I) with ~7k spare; at 1,000,000 it does not. Recommended: option 1 (fixed fold, ~1 session), option 2 (chunk map, 2-3 sessions) only if its guards fire. To the PM |

Also from this: the chain's hangs showed faults near address zero ("a zeroed view", digest 23-24); its tables may fall
past the cap too (I, untested). No chain work until the fold is in.

### D2: build the fixed fold (2026-12-01, approved by the PM; design `docs/D1-HEAP-FOLD.md` option 1, digest 50)

The census found two never-written holes in the title's heap (210,944 slots) against ~204k slots to fold at the
card's largest heap: a fixed fold fits, with ~7k slots spare (I). At the house 2,150-3,530 draws and 350-410
dispatches a frame have tables past the cap today and run on null views.

| # | Scope | Exit |
|---|---|---|
| **D2 The fixed fold** (one session, on `main`; 3 runs) | **First, before anything else: the card's real largest heap** (the probe as a search; a harness check, no game run). The spare is thin and rests on an inferred figure: if the holes do not cover what is past the real cap, stop and report. Then option 1 as designed: the piecewise map; table bases folded where a list binds them; the descriptor sync through the map; shader-computed indices folded in the translation; the three guards counted on the descriptor line (a write into a hole, a table crossing a piece, a computed index into a hole). Nothing made per draw. | Native tests (map, crossing, guards), mutations, the `heaps` harness proof with a folded heap, a card proof that a folded slot and a computed index read right, one fresh review. Run 1, indirect dispatches off: tables past the cap that read null 0, guards 0, cost recorded. Run 2, a run tree of this + `m3-address`, `VICTORY_INDIRECT=1`: the reset present before every append; whether the hang is gone. Run 3: a picture run of whichever configuration runs clean, against the old core with `picpair.py`. Merges if exact and its guards read 0 (rule 5); the hang's outcome does not hold the merge. **Done 2026-12-01 (digest 51), held on branch `d2-fold` (the PM's call):** the card's largest heap is 1,041,451 views; the fold fits with 6,144 slots spare. Built and exact (native, 15/15 + 6/6 mutations, the `heaps` proof's `folded` case, review). House, indirect dispatches off (`d2-fold-run1b`): tables reading null 0 (were 2,150-3,530 draws and 350-410 dispatches a frame), alarms 0. Indirect dispatches on: the reset in place in all 566 recordings; no hang in two 300 s runs (`d2-run3`, `d2-run3b`) and a 70 s one ended by H1's snapshot; alarm 1 fired once (slot 0x21000, run 2). Picture: a steady 3D house, no swing; vegetation (the chain), glass and lighting, rail patches still off. Two runs wasted by my briefings. To the PM: the merge, the hole (census, option 2 or a narrower hole A) |

Later, not in D2: a census of the title's heap in the city (the title's use of its heap does not depend on the core,
so a diagnostics build of the old core on a PM drive can take it) to learn whether the holes stay free there; option
2 only if a guard fires.

### The first steady picture; consolidation (2026-12-01, approved by the PM; digest 51 on branch `d2-fold`)

D2 built the fixed fold: it fits (the card's largest heap is 1,041,451 views; 6,144 slots spare), it is exact, no
table reads null at the house, the append counters' reset is in place in all 566 recordings checked, and the
indirect-dispatch hang did not come in two 300 s runs. With indirect dispatches on the new core shows a steady 3D
house for the first time. Alarm 1 fired once in one run of four (a title view written into hole A's first slot,
0x21000), so D2 held its merge. The picture exists only in a run tree of three unmerged branches.

| # | Scope | Exit |
|---|---|---|
| **I1 Consolidate** (one session; expect about 3 runs) | Bring to `main`, in this order, each exact as its own session left it: (1) `d2-fold`, with hole A started one chunk later (the slot the title wrote, 0x21000, is then outside it; 4,096 slots spare; the three alarms stay); (2) `m3-address`; (3) indirect dispatches on by default (`VICTORY_INDIRECT`: draw, mesh, dispatch); (4) `c5-copies` (copies and the water read back); (5) `VICTORY_RESULTS_FIRST` on by default (S0, digest 46). Diagnostics stay on their branches (`h1-hang`, `s0-split`, `g1-knockout`, `p1-card-lanes`). The run line loses the switches that are now defaults. | Both cores build; native suites and the mutation sets of the merged work pass; the harvest stress with the hold on (digest 47 reported it failing on `main` with the hold off: say what it reads now). Runs on `main` + the core-new commit: a diag picture run (steady house, as D2's run 3b; alarms 0 / 0 / 0; `null_tables` 0; no hang), and a release run for the record (cost arriving, not judged). If alarm 1 fires again, the fold is not merged and the session reports where. **Done 2026-12-01 (digest 52), on `main`:** all five merged, exact (native 400 / 228 / 3, card proofs, a review of the joins; harvest stress 3 of 3,600, the kind already on `main`, with the hold on). Hole A started a chunk later made tables cross the new seam (alarm 2, 122-181 a run), so by the PM's option (a) the holes stay D2's and the one hole write seen is a counted shortcut; `D1-HEAP-FOLD.md` records that tables cross chunk edges. Final run `i1-pic2`: steady house, alarms 0 / 0 / 0, `null_tables` 0, no hang. Indirect dispatches default on only while the fold is on |
| **I2 The chain, and the PM's desk look** (one session, after I1; expect about 2 runs) | (1) One headless diag picture run of `main` with the compute chain on (`VICTORY_HANG_CHAIN_OFF` dropped): its old hang showed a zeroed view (digest 23-24), which tables past the cap would give (I). If it hangs: the chain stays off, reported, not investigated. If it runs: does the vegetation draw; the chain goes on in the run line. (2) A desk run of `main` for the PM to look at the house (the desktop's display variables; `--fresh frozen-house1`). | The chain's answer with the picture; the PM's word on the house, or the list of what is wrong, as input to the picture triage. **Done 2026-12-01 (digest 53), 2 runs:** the chain runs 600 s clean on `main` and draws the vegetation (in the wrong colour); it goes on in the run line. But its views lie in hole A: fold alarms 1 and 3 fire (~900k / ~2.3 M a run; the census was taken with the chain off), to the PM. Desk look (PM): black and magenta / cyan surfaces, foliage colour, hair missing, stale N x N screen tiles worse while moving. The triage list is in digest 53 |

Then: a picture triage session (the differences against the old core, each with its cause: the ~107k draws per 10 s
left out for want of a pipeline first; glass and interior glowing; patches on the rail; flatter light), the parity
check, speed check 1b, and the pacing-thread design session.

### Overnight 2026-12-01/02 (approved by the PM; unattended, nothing to `main` but docs)

I2's chain run: the compute chain runs 600 s with no hang and the vegetation draws, so both hangs were the heap cap.
But with the chain on the fold's alarms fire (hole writes ~900k, computed indices into a hole ~2.3M, crossings 0):
the chain keeps views at the start of hole A, which D1's census (chain off) saw as never written. The chain stays on
in the run line; the fold is known inexact until redone.

| # | Scope | Exit |
|---|---|---|
| **N1 Speed check 1b, then the picture triage** (the card; expect about 14 runs) | (1) Speed check 1b first: release, headless house, new core (`main`, chain on) against the frozen old-core binary, alternated, 2 each, with the breakdown: frame, worker busy and its steps, what runs beside it, landing, `present_wait`, card busy and `card_ms`, card memory against budget. It names which limit sets the frame now: the worker, the card, or card memory. Caveat: the chain runs partly on empty views until N2. (2) Then the triage: the draws left out for want of a pipeline (~107k per 10 s); each visible difference against the old core, worst first, with its cause. Small exact fixes on branches. | The 1b table and what paces, to the PM. The table of differences (cause, fixed or not, branch, size of what is left), a before-and-after sheet. **Done 2026-12-02 (digest 55), 13 runs:** 1b: new core ~105 ms (heavy class) against the old core's ~47; the harvest worker paces (busy = frame; step 4's card tiles 63 ms, growing with what the card writes), card 33 % busy, card memory 90-91 % of budget. Triage: the black surfaces, magenta glass, square blocks and flat light are texture room (refused filled textures leave slots null; with room they go), the late pink-white is residency (let-go textures leave slots null for good); both are card memory / a design, not small. No-pipeline draws and the black cut frame match the old core. Beard / hair and foliage open (hole A, root views, off-place views, cast views, slow frames ruled out); no-pipeline draws and the cut's black frame match the old core. Nothing visible fixed; `n1-root-buffer` (root SRVs to their buffer's end) exact, invisible, not merged; instruments `n1-triage`, knock-outs `n1-knockout` (opti). To the PM |
| **N2 The fold, redone** (beside N1; expect about 3 runs) | A census of the title's heap with everything on (chain, indirect dispatches), from `i2-chain1` where it serves: what the chain writes and indexes in hole A, which chunk edges tables cross. Then: if a fixed fold can be re-laid to fit (holes where nothing is written or indexed, seams only where no table crosses or made safe to cross by a short second copy behind the seam), build it on a branch with D2's tests, mutations and proofs extended; if not, option 2's design brought up to date and sized, not built. | Alarms 0 / 0 / 0 at the house with the chain and indirect dispatches on, on the branch; or the design with the census, to the PM. **Done 2026-12-02 (digest 54), exit met on branch `n2-fold` (opti, not merged):** the census with everything on (`n2-census2`) saw both holes unused; I2's hole use is the shader-indexed pool's varying high-water, not the chain's views. Tables cross 216 of the ring's 431 chunk edges (longest 258 slots), so the fold now keeps twins (257 slots) behind its seams, and puts the moved slots at the pool's top (6,438 slots of margin). Two 600 s runs: alarms 0 / 0 / 0, `null_tables` 0, no hang; exact (native, mutations, `heaps` proof, review). City risk: the pool's high-water. Larger design sized (option 3, two heaps, ~2 sessions). **Merged to `main` 2026-12-02 (the PM's word).** |

### After the overnight (2026-12-02, approved by the PM; digest 54-55)

Speed check 1b: the new core runs the house at ~105 ms against the old core's ~47, paced by the harvest worker (busy
= the frame; card 33 % busy). Step 4's card tiles are 63 ms of it and grew with what the card writes (11 -> 35 -> 63
ms as indirect dispatches and the chain came in; compare 278 -> 495 MB a frame). The picture's four worst faults are
filled textures refused for room; a fifth is a let-go texture's slots left null for good. Beard and foliage are open.
N2's fold is merged. The two largest items are the harvest design and card memory; they interact (the compare's
reference is card memory; loose memory off the card changes the harvest), so the loose-memory move waits for the
design.

| # | Scope | Exit |
|---|---|---|
| **P2 The harvest, designed** (read-only design after a measurement; expect about 2 runs) | First measure, on `main`, release: step 4's card-tile time split into the work itself and waits on the landing's card lock for the same tiles, and the work by kind (diff against "last sent", compare slots, labels, scatter); what the landing does a frame; harvests a frame and what asks for each. Then design, free to change how card writes are found and brought back (the compare, "last sent", the readback, the ticks branch's way), as well as fewer or overlapping harvests. Each option: what changes, why it stays exact, the frame arithmetic, card memory it frees or takes, build size, early signs it is not working. One adversarial reviewer. Mandate as section 1; any exception named with its cost, for the PM. | `docs/HARVEST-DESIGN.md` with the measurement and a recommendation, to the PM. Diagnostics on a branch. **Done 2026-12-02 (digest 57, `docs/HARVEST-DESIGN.md`), 2 runs; probe on branch `p2-harvest-instr` (opti, not merged).** Step 4's card tiles are byte work, not waits (card-lock waits 1.5-2 ms of 67): diff 29.5, per-run apply 16.9, records 8.8. 1.2 M changed runs a frame: half echoes of landings on view pages shown at 2+ addresses, half title stores into tiles under wide writable views. Harvests 30: 8.8 results-only, 9.8 covered/order-only, 10.8 both, 0.6 uncovered. Recommended (reviewed): H1 slim step 4 (1 session, frame ~70-75, I), H2b readback-only passes (1 session), then a page on overlapping harvests (needs a seal rule, the PM's); H3 census on H1's runs. To the PM |
| **T3 Textures let go to a small copy** (one session; expect about 3 runs) | A filled texture let go for room keeps a small copy (the C8 smaller-copy path, a mip tail) instead of nulling its slots; it grows back when the title re-creates a view of it or a list names it, under the room's rules. Also: the code's default `VICTORY_ROOT_VIEW_MB` from 16 to 1 (N1's t9: 16 breaks the character; the run line has used 1). | No slot null from eviction at the house (`null` from eviction 0 after settling); the late pink-white surfaces gone in a diag picture run without the room switches; refusals and re-makes reported; exact (native, mutations, one review). Merges if exact (rule 5). **Done 2026-12-02 (digest 58), exit met, merged:** a shown texture is let go only to a small copy (its smallest levels, <= 64 KiB), one no slot shows goes whole, one with no small copy is kept; slots move to the new copy in the harvest that uploads it. 2 runs: slots null from eviction 0 all run (`main` 9.2k); the late pink-white gone, and with it the black deck, square blocks and magenta glass N1 put down to room (by eye, close to the keep-everything run). Cost: card 93.4 % of the system's budget (`main` 90.5 %; +0.38 GB, shown textures with no small copy kept: 31k, 2.4 GB), refusals 909 against 567 a 10 s, heap sync +2.1 ms; re-makes 3.2x fewer; frame unchanged (103.8, cost arriving). Exact: native 409, 20/20 mutations, harness `textures` (new case `small`), one review (6 fixed, 1 named). Root-view default 1 MiB. |
| **M2a PC-memory tiles under the mirror** (harness only, no game run) | Can a reserved buffer's tiles be backed by a heap in PC memory (custom heap, pool L0, or upload/readback types) on this stack, mixed with card-memory tiles in the same buffer: bind, rebind, card reads and writes, CPU writes seen by the card, under a bind-churn soak; driver lines 0. If not: the cost and shape of a second, PC-memory mirror buffer. | A written answer in the digest, with the proof kept as a harness case; it decides the loose-memory move's form (after P2). **Done 2026-12-02 (digest 56), harness only: it works.** Custom pool-L0 heaps (and readback) are PC memory and their tiles sit in the mirror beside card tiles: CPU writes seen at the next submission, card reads and stores, seams, aliases, rebinding card <-> PC; soak 64 rounds (~260 GiB bound, ~32k rebinds), driver lines 0. Upload heaps are card memory here (ReBAR). Card time: PC tiles read at ~27 GB/s (x16 streaming, x23 random): ~+35 ms per GB the card reads from them a frame (that read volume is not measured yet); the second-buffer fallback costs the same and is not needed. Form: PC tiles under the one mirror, custom L0 write-back, per tile at first bind, reversible by rebind. Harness case `pcmem` (only when named) |

### Stage 2: complete the frame (four to six sessions)

Opens with a one-commit preparation by the C4 session, merged before the others start: the per-op arms of
`N/list/translate/host.rs` `apply` (1,902 lines, every item below hooks into it) moved into one file per family, no
behaviour change.

| # | Scope | Exit | Read / reuse |
|---|---|---|---|
| **C4 Indirect draws** (1-2 sessions) | `ExecuteIndirect` and indirect mesh dispatch with the argument clamps (kept card work, design page). ~4.8k a frame at the house. | The 3D world draws. Indirect left-out count 0. The clamps' card ms on the budget line; the resubmitted list's budget re-zeroed. **Session 1 done 2026-12-01 (digest 41), exit partly met:** draws and mesh dispatches run clamped (~1.1 M per 10 s, none left out, `clamp_ms` ~1.1, budget re-zeroed: proof); the 3D world's shapes draw at frame 1500 but the whole present is black from ~1800 (cause not in the clamps; C5/C6/C8 candidates). Indirect dispatches hang the card in the title program `3b471c122be79b3e` and are left out by default (`VICTORY_INDIRECT=1`): with C9's question, to the PM | `G/indirect.rs`, `G/indirect/batch.rs`, `G/draw.rs` (`execute_indirect`) |
| **C5 Memory by address, copies, readbacks ∥** | The by-address directory for raw-address shaders; buffer<->texture copies (the exposure readbacks are two of them); the water readback. | Their left-out counts 0. Readback MB a frame and landing ms reported. By-address stores must not turn write sets into "all": if they do, stop and report. **Done 2026-12-01 (digest 44), exit not met; nothing merged (rule 5): branch `c5-copies` (opti, `aa5f968`).** Buffer <-> texture copies run on the card, exact (native, 20/20 mutations, card proof `footprints`, two reviews); the exposure read-backs are made (~2 a frame, staged: their buffers are in no mirror region) and **the scene still swings black / white: the exposure theory is refuted**. Left out: ~25 copies a frame into textures from unmirrored memory (the old core's CPU upload at submission). Water read back built and reviewed, did not fire at the house (placed views or left-out writers, I). Memory by address **stopped at the PM's condition**: 11-12k of ~53k left-out users per 10 s store through run-time pointers, no write set; options a/b/c in the digest. Readback ~29 MB a frame (unchanged), land 16.7 ms, release frame p50 47.7: cost arriving | `G/memory.rs`, `G/texback.rs`, `G/host.rs` (`backs`, `read_backs`), `N/memory/readback.rs` |
| **C6 Small picture items ∥** | Ambient stand-in, the scaled compose plane, castable views, textures with plane != 0 or in the swizzle modes, draws lost from the resubmitted list. **Picture tooling, half a day at most:** new-core frames captured at fixed moments of the frozen house and compared with `tcompare`; fallback: the by-eye grid 2.9a used. | Each item's stand-in line gone from the log and its ledger row removed. **Done 2026-12-01 (digest 42), 2 runs:** the black present is the auto-exposure swinging between black and white once castable views brought the daylight back; its feedback goes through the exposure readbacks (C5's buffer-texture copies): named, to C5. Built: the ambient stand-in, castable views (probe-gated, R9G9B9E5 over R32_UINT), the scaled lone plane, re-translation of a kept recording (never triggered at the house); plane/XOR moved to carried-over (the old core lacks it too). Picture tool `tools/picpair.py` works (give `--anchor` when the automatic one takes loading art) | `G/ambient.rs`, `G/compose.rs`, `G/cast.rs`, `N/host.rs` `same_shape`, `N/texture/mod.rs` (`at`, `filled_parts`), `apps/victory/src/tplay/` |
| **C7 Twins kept alike** (after C4) | Depth/colour twins kept in step where shaders write them. The old core does it by tracking use per draw, which the mandate forbids: design first (from the title's barriers and the list's write set), one page, to the PM if only per-draw tracking works. | Twin stand-in gone; unordered views of depth textures no longer null. | `G/host.rs` ~900-1373, `N/texture/mod.rs` `Twin`, `N/descriptor/texture.rs` |

Each session reports the budget line and card memory before and after its item, as cost arriving.

### Stage 3: the honest check (one session)

| # | Scope | Exit |
|---|---|---|
| **Parity check** | House gameplay headless 300 s on `main`: no missing-call or left-out lines; picture against the old core (C6's tool or the grid); then one PM desk look at the house. | The PM's word that the house looks right, or the list of what does not. |
| **Speed check 1b** | Four alternated headless house runs, new core against the frozen old-core binary, the full frame: views on, chain on, nothing left out. Frame, all budgets, card memory, card busy, the pacing thread's breakdown, card losses. No tuning before it. | To the PM. This is the first like-for-like number. |

### Stage 4: the design gate (one session, read-only, with the PM)

With 1b's numbers, decide what stands between the full frame and the goal, and write the rows for the rest. On the
table, each with its measured size by then:

- **The pacing thread**: the harvest count (ours: ~27 a frame where the title needs perhaps 5-12), dirty tracking
  past Wine (3-5 ms estimated), overlapping its stages (a redesign). Digest 34.
- **Card memory in the city**: the mirror binds every title buffer at creation and has no PC-memory side; V2 planned
  for only ~1.2-1.6 GB of buffers on the card in the city. Bind at first use, or bring back V2's priority order.
- **Our card work** (5.25 ms against 3 before the clamps): the alias decision of digest 25.
- **The landing** under real textures.
- **The open decisions** on the ledger (about 18, from texture states to root-view bounds): one sheet, cleared in
  one sitting.

### Stage 5: to the city and the goal (rows written at the gate)

In outline, as before: city readiness (page mappings in queue order, streaming churn, residency against the city's
textures, a soak), speed check 2 on a PM desk drive (it must be able to read below the title's 33.3 ms clock, or be
judged on the budget line), the ledger emptied and budgets closed, parity and stability against the old core,
acceptance by PM drives.

## 4. Size and risks

- **Size:** about 10 sessions to speed check 1b (3 + 4-6 + 1), then the gate. Stage 5 is sized at the gate.
- **Card memory is the largest risk to the goal.** The house fills 12 GB before the 3D world is drawn. C2 gives the
  first city estimate; if it says the city cannot fit, that goes to the PM at once, not at the gate.
- **The pacing thread will probably need a structural change.** Wave C does not start it before 1b, so that the
  redesign is sized against the real frame.
- **The compute chain** may not yield in its box. Then parity carries a named gap.
- **Indirect draws name more textures and add card work.** The frame will get worse before the gate. That is
  expected and is not a reason to tune early.
- **Twins** may have no design inside the mandate. Then it is the PM's choice.

## 5. Verification

- Exactness per session: native tests, mutations, the harness proofs (`scripts/p2/selftest.sh`), one fresh review.
- Live runs: `gamelab queue add --wait run victory-linux <run> 300 --build <name> --config LEAN3 --headless
  lean-house`, fresh `frozen-house1`, through the runner agent; pair house runs by `land_blocks`.
- Numbers: `sc1/sc1.py`, `s28k/pace.py`, `s28l/bmed.py` under `/mnt/M.2/gta6/victory-lean/`.
- Picture: `tcompare` where frames line up, the by-eye grid otherwise, the PM's desk look at the parity check.
