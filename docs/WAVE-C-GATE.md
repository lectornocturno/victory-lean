# Wave C design gate: the memory layer, rule by rule (G2)

Owner: the PM. Session G2, 2026-12-01, read-only: no code, builds or game runs. The row is in `WAVE-C-PLAN.md`
under "The design gate, brought forward". The mandate is `PHASE2-PLAN.md` section 1; the goal and budgets are in
`REWRITE-PLAN-V2.md`.

Labels: **M** measured, **R** read from code, **I** inferred. An I never stands as a fact in the recommendation.
Paths: `G/` = `crates/victory-gpu/src/` (old core), `N/` = `crates/victory-gpu2/src/` (new core).

Sources:
- Four read-only code readers, one per core for each half of the rules. They returned file and function pointers,
  which are cited below.
- Old-core release logs `sc1r-old1/2`.
- New-core logs `c5-rel1`, `c3-run1`, `c9-run1/2`, `c10-chain1`, `c10-off1`. Medians are over t >= 120 s unless a
  window is named.
- Digest sections 10, 17, 22, 25, 27-28 and 31-44.
- G1's knock-out runs (section 3).
- One adversarial review of the first draft (section 8). It changed most of section 4.

## 0. In short

- **The default (the old core's rules on the new core's threads) holds for results, memory by address and copies from
  unmirrored memory, and in part for placement.**
  - It fails for title-to-card sync: the old core's narrowness came from per-draw read ranges, which the mandate
    forbids, and they were where its time went.
  - It fails for twins: the old core tracks twin use per draw.
- **The three problems, each with a first step that costs little:**
  1. **Lost stores.** The hold's cost was never measured like-for-like. In the same window of the C10 runs,
     `present_wait` is 70.0 with the hold and 72.7 without it (M), not "55-61 against 34". So the first step is one
     paired release measurement of the existing setting, with no build. If the hold is cheap, the defect is closed by
     a default. If not, build tails: the old core's rule that results land before signals.
  2. **Card memory.** Do not place by guesswork. First measure how much of the mirror and the worker is loose memory
     against title buffers, and prove that mirror tiles can come from PC memory. Then choose between the old core's
     PC side for loose memory (with a card-time stop rule) and the ticks branch, which drops the compare reference.
     Tiles the card writes stay on the card.
  3. **The pacing thread.** This is not a memory-rule problem, but it gets a dated lever now. Step 4's card tiles are
     13.6 ms of real CPU work a frame now (M), no longer lock-bound as in 2.8g, so they can go on lanes (I: −5 to
     −9 ms). Dirty tracking past Wine gets a microbenchmark.
- **G1 changes the coverage order.**
  - On the old core, leaving out indirect dispatches alone blacks the scene, the new core's dominant state.
  - The 14 by-address readers a frame are indirect dispatches.
  - So parity depends on the parked indirect-dispatch hang, whatever the memory rows do.
  - Twins change nothing visible at the house: deferred.
- **No exception to the mandate's forbidden list is asked for.** Twins would need one only if a later counter shows
  writes with no barrier.
- **Recommendation: targeted fixes inside today's design.** About **4-6 sessions** for the three problems and the
  coverage they block. Parity also needs the indirect-dispatch hang, which is outside this gate. How sure: moderate
  about the direction, low about the sizes. Every size is I until its first step is measured.

## 1. The three problems, as measured

| Problem | House (M) | Where |
|---|---|---|
| **The pacing thread** (the harvest worker every batch waits on) | `c5-rel1`, views and indirect draws on: busy 46.2 ms a frame, 27 harvests. Step 1 (write watch) 8.1, step 2 (view guards) 6.55, step 4 17.8 (card tiles 13.6, plain 4.0; the worker's lock waits are 3.5 in all: card lock 1.56, physical 1.98), readback stage 4.4 (labels 3.0 of it), join 5.3; subscribers 17.2 on a helper. `present_wait` 19.3, frame p50 47.7 (cost arriving). Views off (1a): busy 30.5-36.4, p50 35.7. Under Wine, write watch and `VirtualProtect` get slower with more threads (2.8g) | `c5-rel1`; digest 27-28, 32-35 |
| **Card memory** | 92.2 % of the system's budget (C8, views on). Ours besides textures ~4.9-5.4 GB: mirror 3.2-3.35 GB and rising ~1 MB/s, compare reference `R` 0.58, ring 0.26. Written textures 2.77 GB. Filled textures are held at the 2.05 GB floor against a ~3.1 GB working set: 60k refusals a run, ~100 re-makes a second. To fit with filled textures whole and the card at 90 %: ~1.3 GB to free (I). Old core: textures 5.1 GB (written 1.9 + filled 3.2), title-buffer copies 1.19 GB | digest 37, 40 |
| **Title stores lost after "done"** | Real: 8 of 8 native cases; ~1.15 KB in 79 s at the house with the fix off. The fix (`VICTORY_RESULTS_FIRST`) holds ~130 signals a frame for ~8 ms each. Its frame cost is **not measured like-for-like**: same window t 53-79 s (diag, chain on), `present_wait` 70.0 on / 72.7 off, harvests 29 / 24 a frame, worker busy 109 / 100 ms. Digest 43's "55-61 against 34" compares other runs | digest 43; `c10-chain1`, `c10-off1` |
| Coverage the memory layer blocks | By-address users ~280 a frame are left out, as are ~25 copies a frame into textures from unmirrored memory. Twins are a stand-in. The chain (~24 dispatches a frame) and indirect dispatches (~1.5k a frame) are off because they hang | digest 41, 44 |

## 2. Rule by rule

### 2.0 The table

| Rule | Old core (R) | Why the old rule is correct | What made it slow | New core today (R) | The old rule on the new core's threads? | Cost |
|---|---|---|---|---|---|---|
| **1. Title-to-card sync** | Once per prepared submission (~42 a frame, sent as ~17 flights, M) on the one submit thread, for the ranges each binding reads. Those ranges are recorded per binding at translation; write watch is asked over clusters of them (264 askings a frame, M) | Every byte a submission reads equals title memory as of its preparation, which is after the title's submit call | The bookkeeping: 14,114 spans walked a frame, 93 % finding nothing; preparing 30-31 ms plus 7.8 ms planning, serial (M). Bytes only ~37 MB / 8-9.5 ms (M). The rule itself is per-draw tracking | Once per harvest (27 a frame): every dirty page of every bound tile, the last gate before the batch, on one worker plus a helper. Busy 46.2 ms (M) | **No.** Draw ranges are forbidden and were the cost. The new rule is right. What it lacks is the design's "workers": steps 1-2 are Wine calls that do not scale (M); step 4's card tiles never got lanes | Section 2.8 |
| **2. Card-to-title results** | Written ranges are declared per binding. Hash passes run before and after the lists, in the same submission. The relay fetches flagged 64 KiB pieces and merges them on 4 land threads, and **only then** lands read-backs, values and fences | Every card result is in title memory before the title is told anything | The relay thread and the card, not the submit thread: relay landing 22 ms a frame of its own thread, hash passes 7.26 ms on a city replay (M). Hash passes are on the forbidden list; the compare is their approved successor | Declared at translation, compared and read back by the **next** harvest, landed at the following send's fence. The batch's own signals land at its own fence: results one harvest and one batch late (the C10 defect) | **Yes**, in two ways. (a) The existing hold, measured first. (b) Tails, the design's step 5 (digest 22), never built: compare and readback per ask, recorded behind its pieces and landed before their signals | (a) unmeasured in release (I: the extra harvests, +5 a frame in C10's window). (b) 2-2.5 sessions; compare bytes may rise with the finer unit (reuse moved them +27 %, M); overflows (~0.6 a second, M) still fall back to the hold |
| **3. Placement and release** | Title buffer objects get a card copy under a 1,280 MiB cap and 97 % of budget (1.19 GB on the card, M), else a PC-memory copy. Loose memory is in place in PC memory, read live, not tracked: ~1.4 GB at the house, 1.7-2.0 GB in the city (M). Released with the buffer, after 30 s idle, or at a remap | Copies follow the title's buffers. In place is the title's own bytes. The card has never written in-place memory, at the house or in the city (M) | Card time (bus reads: Gate 0 per move, M) and host memory (staging doubles it: RSS 30 vs 15 GB, M). Not CPU | One card-memory buffer of 64 KiB tiles keyed by title address. Everything named is bound and never unbound. There is no PC side. 3.2-3.35 GB and rising, about two thirds loose memory (I) | **Partly.** A cap and a PC side for memory the card never writes: yes, but placement at first bind cannot see later writes, and the split is unmeasured, so measure first. In place for loose memory (no tracking at all): the larger option, the PM's | GB freed and card time both unknown until the split is counted. Study C ranks in-place heaps as wanting the card (~4-5 ms on a city frame 1, I from M parts), so a card-time stop rule is needed |
| **4. Memory by address** | The structure builder **never runs** (`is_builder`), and two ray-tracing programs are left out by name. Other programs that store by address run as builds; their stores into named title buffers ≤ 256 KiB are read back. Readers go through a 16 MiB directory; unmapped pages read 0. House: 14 readers a frame, 0 builds, 0.04-0.12 ms (M) | Readers read copies of title memory. The only stores brought back are into small named buffers, which have a write set | Nothing measurable | Every by-address user is left out: ~280 a frame, 11-12k per 10 s storing (M). `is_builder` exists and is unused | **Yes**, inside the mandate: the named small buffers are declared ranges | 16 MiB directory, a faults readback per batch (I). **Its readers at the house are indirect dispatches (G1)**, so it does nothing visible until indirect dispatches run |
| **5. Copies into textures from unmirrored memory** | One mapped PC buffer per copy at translation, filled from title memory at submission on the submit thread, after flights writing the source have landed | As rule 1 | A per-copy CPU fill on the serial thread (small, not logged) | Left out, counted `unmirrored up` (branch `c5-copies`): ~25 a frame (M). No dirty tracking outside regions | **Yes**, at the gating harvest on a worker. Or: register the source buffers as watched regions and copy on the card | Span bytes × harvests, unmeasured. G1: without them the old core's title does not load (I), but from frame 1000 on nothing is visible at the house (M); the new core loads, so its copies are another set (I) |
| **6. Twins** | Per use at translation; the `prelude` decides at submission on the submit thread; whole-texture copies and a plane pass, 7-10 copies a frame each way (M) | Right for every use translation sees | Per-draw use tracking and a submission-order decision on the serial thread | Made at creation, never kept alike | **No** (per draw). Per barrier may work; one counter first | **G1: nothing visible at the house.** Deferred to the city |
| **7. What the hanging programs are fed** | Table views refreshed at preparation; loose memory live; results before signals; value waits polled on the CPU, an unmet one forced through at a present; heap-indexed views swept once a frame; by-address readers run | n/a | n/a | Table views from the mirror as of the harvest walk; results one harvest late; value waits polled, met by value or by order; heaps synced every harvest; by-address readers dropped | One difference is untested: the by-address readers that sit inside indirect dispatches run on the old core and are dropped on the new core (I). Everything else is ruled out by earlier runs or is the same | n/a |

### 2.1 Title-to-card sync

**Old (R).**
- Bindings record their reads at translation. `G/draw.rs` `root_view`, vertex and index views, `root_uav` and
  `readable` call `Shadow::refresh` → `HostList::defer_refresh`.
- At submission, `G/host.rs` `submit`, `run_deferred`, `Batch::refresh_front` and `card_before` walk every step
  several times.
- Dirty tracking: `G/watch.rs` `ask_once` joins spans across gaps of up to 8 MiB, one `GetWriteWatch` per cluster
  (264 a frame over 1,563 MB, 4.4 ms, M). View pages are guarded read-only: 5.3 ms of protection changes (M).
- Copies: `G/shadow.rs` `update` → `copy_stale` copies dirty 4 KiB parts to a PC-memory CPU side, then to send
  memory, then to the card. `merge_under_writes` sends only the dwords the title changed under ranges in flight
  (5.6 ms, M).
- In-place memory is `NOT_WATCHED` (`Shadow::placed`): no asking, guard or copy.

**New (R).**
- `N/line/order.rs` `State::step` asks at a submission's queue front; asks are merged.
- `N/memory/mod.rs` `worker` → `harvest_staged` → `N/memory/harvest.rs` `Spine::harvest_beside`:
  - step 1: one `GetWriteWatch` per run of bound tiles per watched region (`N/memory/win.rs`, ~166 a harvest);
  - step 2: `Physical::take_dirty`, one `VirtualProtect` per address showing a dirty view page;
  - step 4: card tiles diffed against "last sent", scatter records, plain tiles into the ring;
  - `Card::record_sync`.
- `Gate::Harvest` ranks last (`N/line.rs`).

**Against the default.** The old rule was narrower: it scanned ~1.56 GB a frame in 264 calls, where the new core
makes ~4,100-4,500 calls (M). But the narrowness came from draw ranges, and walking them cost more than the copying it
saved. Keep the new rule.

The old core teaches one thing: memory the card only reads, left in place, needs no tracking at all (rule 3).

### 2.2 Card-to-title results, and the lost store

**Old (R).**
- Declared writes come from `readable` when the pipeline stores and from `root_uav`, joined per submission
  (`declared_writes`).
- Hash passes run before and after the lists and write flag dwords into a CPU-mapped buffer (`card_pass`,
  `differs`).
- `G/host.rs` `relay_worker` → `relay_land` → `relay_card_back` fetches flagged pieces on the copy queue (a second
  card wait) and merges them on the land pool (`G/land.rs` `piece` → `G/safecopy.rs` `merge`) against `held`.
- Only then come read-backs, `Late::Write` values and `Late::Signal` fences.
- M, per frame: ~19,250 pieces hashed, ~800 fetched (41.5-42 MB), 11.5-12.4 MB stored; relay landing 22 ms; title
  waited ~8 ms at presents.
- Its blind spot is a title store, made during the flight, of the value `held` already has. That is a race on the
  console too (I).

**New (R).**
- `N/list/translate/host.rs` `commit` → `Spine::card_writes`. `flush` hands batch N's ranges over at its send.
- The first harvest after N compares them and reads them back (`N/memory/narrow.rs`, `compare.rs`), and that list
  lands at the next send's fence.
- N's `Value`, `FenceSet` and `Timestamp` land at N's own fence (`N/line/landing.rs` `serve`). `narrow.rs`: "the
  title sees card results one batch later".
- **Readback 28.7 MB a frame** (M): ~3.4 MB of found blocks plus ~25 MB of out-buffer copied at a fixed size
  (`N/memory/card.rs` `record_readbacks` → `copy_out`). Stored: 1.9 MB.
- So "29 MB against the old core's 12" compares a copy's size with bytes stored.

**(a) The hold, measured first.** `VICTORY_RESULTS_FIRST` exists on `main`, is exact (digest 43) and keeps "met by
order", so most signals do not reach the frame: `title_wait_ms` and `event_lag_ms` are 0 (M). What it adds that does
reach the frame is harvests: `flush` asks behind every batch that wrote (R), 29 against 24 a frame in the matched
window (M).

Its release cost at the house is unknown. One paired run each way decides it. If the frame moves less than the
pairing noise, turning it on closes the defect at no build cost.

**(b) Tails (the old rule), if the hold costs.**
- The unit is the ask or the piece, not the batch: batches are formed on the submit thread (`order.rs` `pass`) from
  pieces of five queues, and the worker never sees one (review).
- The worker records a compare and readback list per ask, behind that ask's pieces; its `ReadbackOnce` lands before
  their `Value`, `FenceSet` and `Timestamp`.
- `through` and the undo log already cover it (the 2.8b attack's own check).
- To be solved, from the attack (`s28b/designs/mem-C-narrow.attack-exact.md`) and the code reader:
  - slot and staging lifetime past the harvest;
  - pieces that re-ask, or whose gate falls, orphaning their tail;
  - `TileRef::ready` (`<` becomes `<=`);
  - an overflow (~0.6 a second, M), which stays on the hold;
  - a first-touch `fetch` between the harvest and the send.
- Cost: compare bytes per ask may exceed today's per-harvest union (I; reuse moved them +27 %, M); ~36 lists a
  frame instead of ~16.

**Found blocks into CPU-mapped memory (I, separate from tails).** The old core's card passes write flag dwords into
CPU-mapped memory (R). Appending 256-byte blocks that way is unproven: a harness proof first. If it holds, the
~25 MB fixed copy goes (`readback_card_ms` 1.25, M), and a large cap costs nothing, so overflows become rarer.

### 2.3 Placement and release

**Old (R/M).**
- `G/shadow.rs` `card_for` (`CARD_MOST` 1,280 MiB, ≤ 97 % of budget): 3,424 copies, 1,189 MB on the card at the
  house. Released with the title's buffer.
- Loose memory (`G/shadow.rs` `loose`):
  - in place by section offset (`G/inplace/place.rs` `place_run`): slabs via `OpenExistingHeapFromAddress1` over our
    own mapping of the section, so aliases read one page;
  - private windows (`place_for`);
  - copied 4 MiB windows in PC memory otherwise.
- In place (M): house ~940-960 MB section runs + 376-388 MB private + 18-63 MB own mirrors; city 1.7-2.0 GB.
- Slabs open ~0.5 a second at the house (4.2 ms each), 193 in the city and then flat. No driver fault (M).
- A remap drops the run; recorded lists keep the pages they were recorded against (`G/inplace.rs` header).
- "0 written by the card" in every in-place class, house and city (M). Nothing routes a write away from in place
  (R), so that path is untested.

**New (R/M).**
- `N/memory/card.rs` `bind_many` (DEFAULT heaps, `UpdateTileMappings`) is reached from buffer creation, buffer views,
  translation's root, vertex and index views, title copies, the placed descriptor heap and the upload arenas.
- The heap cursor only grows. `directory.rs`: "Regions are never moved or freed".
- `locate` always returns `MirrorBuffer(0)`; ~10 consumers use `card.address(offset)`.
- 15 regions, constant after load. The ~1 MB/s rise is new addresses inside live regions (digest 37). Release of
  freed memory would free ~0 at the house (`orphaned_mb` 0, review).

**On the new core.**
- First bind (creation, views) comes before `card_writes` (translation), so placement cannot see that the card will
  write a tile (review). View memory carries 77 % of declared writes (digest 22). Declared is not written, and the
  old core's loose memory got 0 card writes (M), but the new core's split by class is unmeasured.
- So: **count first, then place.** The counter splits mirror bytes, declared writes and compare bytes by "inside a
  title buffer object" against "loose", plus the worker's steps 1, 2 and 4.
- Then place only what the old core showed the card never writes (loose memory) on the PC side, chosen once at first
  bind, under a card cap, with a card-time stop rule on the capture C replay.
- The one technical unknown: whether a reserved buffer's tiles can come from a PC-memory heap on this stack (harness
  proof). If not, a second buffer per region, which is coarse with 15 regions.
- **In place** for loose memory is the old core's full rule. It removes that memory's harvest work too. Its costs:
  - every remap must re-make the slots over it (persistent descriptors cannot follow a remap; 30 a frame in the city,
    M);
  - `locate` threading;
  - card time.

  The PM's, after the counter.

**Other levers for card memory** (~1.3 GB wanted, I):
- `R` 0.58 GB, gone on the ticks branch (section 4.3).
- The ring 0.26 GB to PC memory: +1.1 ms card work (M).
- Alias sharing (digest 25 option a), which also cuts the compare.
- None alone reaches 1.3 GB (I).

### 2.4 Memory by address

**Old (R).**
- `G/draw.rs` `dispatch` and `execute_indirect` return early for `pipeline::is_builder`.
- `G/pipeline/make.rs` `left_out` drops the ray-resolve and probe-activation programs, and `G/ambient.rs` stands in
  for their light.
- Any other program that stores by address runs as `Use::Builds { back: writes }` (`G/draw.rs` ~1466). Its stores
  into title buffers of ≤ 256 KiB are declared and read back (`G/memory.rs` `small`). Arenas never come back.
- Directory: `G/memory.rs` `Memory::new`, `map`, `ready`, `take_faults`. Unmapped pages hit a null view; faults are
  mapped one frame late.
- House: "14 dispatches that read, 0 that build" (M).

**New (R).** `N/list/translate/host/bind.rs` `prepare` drops any user of `SLOT_MEMORY` / `SLOT_FAULTS`.

**On the new core.**
- The same rule: the builder and two named programs left out (a carried-over ledger row). Directory entries go into
  the mirror's 4 GiB windows (as `N/indirect.rs` `WINDOWS`). Faults become a fixed readback entry; faulted pages are
  bound by `make_resident` at the next harvest. Named small buffers are declared like any written range.
- No write set is missing.
- **G1:** the house's 14 readers are indirect dispatches, so this changes nothing until indirect dispatches run. Those
  hang on the new core, and are parked.

### 2.5 Copies into textures from unmirrored memory

**Old (R).**
- `G/list.rs` `copy_texture_region` → `HostList::upload` (a mapped PC buffer per copy) → `Step::Fill`.
- At submission `Batch::fill` → `copy_mapped`, on the submit thread or on workers at 96 or more.
- It waits first for flights that write the source.

**New (R).** `c5-copies` `N/memory/card.rs` `record_texture_from` fails `locate` and counts `C::BtUnmirroredUp`.
`memory::track` returns None outside regions.

**On the new core (I).** Either:
- translation registers (address, span, staging place) and the gating harvest copies them, as a subscriber step, from
  title memory to the ring to staging, before the batch; or
- the source buffers become watched regions and the copy runs on the card.

The second costs nothing per harvest when nothing changed. The first costs span bytes × harvests.

**G1:** without footprint copies the old core's title does not load (two crashes, I). Left out from frame 1000 on,
nothing is visible at the house (M). The old core counts ~3 a frame at the house against the new core's ~25
"unmirrored up", so the populations differ (I). So M4 is not urgent at the house.

### 2.6 Twins

**Old (R).**
- `HostList::twin_use` per use (`G/draw.rs` `prepare_for`, `readable`; copies, clears, resolves).
- `prelude` at submission from `Twin::behind`.
- `twins_to_depth` and `record_plane_pass` at list close.

**New (R).** `N/texture/mod.rs` `Twin` is made at creation; `N/descriptor/texture.rs` sends unordered views to the
colour twin; nothing keeps the two alike.

**Per barrier (I).** Under the rest convention (`rest.rs`), copy at the title's barriers into and out of unordered
access. This fails if the title writes a twinned depth with no barrier; C10 found such COMMON textures (M).

**G1: nothing visible at the house with twins left out** (PSNR at run-to-run level). The city decides whether it is
needed.

### 2.7 What each core feeds the hanging programs

Measured:
- The chain binds **table views only**, each tens of bytes to ~1 KB (M, `c10-chain1` probe), bounded in both cores.
  So the root-view bounds difference (ledger) does not reach it.
- The chain's own dispatches are not dropped as by-address users: the share dropped that way is 0.23-0.25 with the
  chain on and 0.24 with it off (M).

Read from code:
- Results: before signals in the old core, one harvest late in the new. C10 closed that behind a setting and the
  hangs stayed (M).
- Value waits: both cores poll on the CPU and meet by order behind a write in flight.
  - The old core forces an unmet wait through at a present (`G/host.rs` `late_met`, `G/queue/behind.rs`).
  - The new core counts an unreadable word as met; that fired 0 times in six hang runs (M).
- Heap-indexed views: swept once a frame in the old core, synced every harvest in the new.
- Loop limit: 256 iterations in both.
- **By-address readers inside indirect dispatches** (G1: the 14 a frame): the old core runs them, the new core drops
  them while the rest of the indirect work runs (I). This is the one feed difference no run has tested, for the
  indirect-dispatch hang. M3 (section 5) builds what that test needs.

### 2.8 The pacing thread

- **The old core did the same class of work, serially, and its frame followed it:**
  - preparing 30-31 ms (asking 2.6, under-flights 5.6, list steps 13.5, card copies 10.3);
  - plus 7.8 ms of planning;
  - 43 ms worked a frame (M).

  No old rule makes the worker cheaper, except in-place loose memory (2.3).
- **The new core's worker** (`c5-rel1`, M): busy 46.2 ms; Wine calls 14.7 (steps 1-2); step 4 card tiles 13.6, while
  all the worker's lock waits together are 3.5 (2.8g's lock-bound picture is gone); plain 4.0; readback 4.4; join 5.3 (waiting
  for the helper's subscribers, 17.2).
- **Levers**, in order of cost:
  1. **Step 4's card tiles on lanes.** They are per tile and independent within a harvest (R). The card lock has
     been sharded since 2.8i, and plain copies scaled 2.3x on 4 threads (M, 2.8g). Estimated −5 to −9 ms of worker
     (I). One session.
  2. **Steps 1-2 past Wine**, through the helper's own page scan: estimated 3-5 ms (I). A microbenchmark first, with
     no game run.
  3. **Fewer harvests.** Up to 91 % are asked too late or needlessly (M, upper bound). Reuse halved them (M), but
     presents then leave in pairs. Pacing presents on the line is submit-thread work, the PM's. Predicted p50 35-38 on
     the partial frame (I, digest 34).
  4. **Overlapping harvests**: a redesign. Only if 1-3 fall short.

## 3. G1: what the old core's picture needs at the house

Old core, knock-out by switch, 120 s headless house runs, `picpair.py` against `g1-base`. M unless marked. Source:
digest section 45 and `/mnt/M.2/gta6/victory-lean/g1/runs-plan.md`.

| Left out | Count a frame | Picture |
|---|---|---|
| Nothing (`g1-base`) | – | Steady lit afternoon, luma 133-134 |
| All five | chain 27, indirect 473-624, upload 3, twins 16-20 | **Scene black** at every capture, HUD drawn; no white phase |
| The compute chain | 26-28 | Lit and steady; the islands' trees and the plants by the rail are gone |
| Indirect dispatches | 482-566 | **Scene black, as with all five.** The 14 by-address readers a frame are among them |
| Memory by address | 13-15 | Lit and steady, a little darker (122-124); the purple glow on the blinds gone, the water darker (I: ray-traced light) |
| Twins | 16-24 | Nothing visible at the house |
| Uploads into textures from title memory | ~3 | From the start: the title does not load (two crashes, I). From frame 1000 (`g1-upload3`): nothing visible |

What it says for this gate:
- **The new core's black scene is what missing indirect dispatches do on the old core.** Indirect dispatches hang on
  the new core and are parked, so parity is blocked by that hang whatever the memory rows do.
- The white phase of the new core's swing is not reproduced by leaving anything out. It is the new core's own (I).
- Twins can wait. The chain is foliage. By address is a lighting detail and lives inside indirect dispatches. The
  copies from title memory matter at load, not at the house.

## 4. Recommendation

### 4.1 Do, in this order

1. **The hold, measured.** Release, house, `VICTORY_RESULTS_FIRST` on and off, paired by `land_blocks`, 2-4 runs, no
   build.
   - If p50 moves less than the pairing noise, the PM turns it on, and the lost-store defect is closed.
   - Otherwise tails (M1) are built.
2. **The pacing thread's dated lever.** Card tiles on lanes (P1), and the Wine microbenchmark beside it.
3. **Card memory, counted before placed.** The split counter rides on 1's runs; the harness proof for PC-memory tiles
   follows. Then the PM chooses: the PC side for loose memory (M2), in place (larger), or the ticks branch plus the
   ring.
4. **Coverage in G1's order.**
   - Memory by address the old core's way (M3): the prerequisite for any indirect-dispatch test.
   - Then the PM decides whether one indirect-dispatch run, with M3's readers in, is worth the parked hang's single
     diagnostic session. The plan's condition for that session ("the picture shows something missing that the hung
     work makes") is met by G1.
   - Copies from unmirrored memory (M4) beside M3.
   - Twins wait for the city.

### 4.2 What is measured and what is not

| Claim | Status |
|---|---|
| The lost store is real | M (native 8/8; ~1 KB a minute at the house) |
| The hold's frame cost | **Unknown in release.** Matched diag window: `present_wait` 70.0 on / 72.7 off; harvests 29 / 24 (M) |
| Tails' cost | **I**: more, smaller compare lists; bytes may rise |
| Found blocks are 3.4 MB of the 28.7 MB read back | M |
| Mapped out-buffer drops the 25 MB copy | **I**, harness proof needed (the old core writes flag dwords, not blocks) |
| Step 4's card tiles are 13.6 ms; all the worker's lock waits are 3.5 ms | M |
| Lanes save 5-9 ms | **I** (plain copies scaled 2.3x on 4 threads, M; card tiles never tried) |
| The mirror is two thirds loose memory | **I** (digest 37 slopes) |
| The card never writes loose memory | M on the old core (0 bytes, house and city); **unknown** on the new core |
| Mirror tiles can come from a PC-memory heap | **Unknown**: harness proof |
| Card time of a PC side | **I** from M parts; capture C replay at the end of M2 |
| The new core's black scene is missing indirect work | M on the old core (G1); I for the new core |

### 4.3 Not recommended now, and why

- **Tails before the hold is measured.** They may be unnecessary, and they are the largest build here.
- **Placing by class before counting.** It could move card-written or card-hot memory over PCIe and spend the card
  time V2 was built on.
- **The ticks branch as the default** (`ticks-memory-direction`, kept level with main).
  - It is the card-to-title direction redone, and it is built. Our card work is 3.2 ms against the compare's 5.5,
    and `R` (0.58 GB) is gone (M, digest 31).
  - But it is slower at the frame: p50 46.7 against 42.6, with the worker +4 ms and the landing at 2.6x the blocks.
    Reuse on top cuts the worker by 7 ms but alternates frames (p50 50.6) (M, digest 31).
  - A review found three ways it can miss a write (2.8l).
  - It is an option for the card-memory choice (4.1 item 3) once those holes are closed, not a default today.
- **Overlapping harvests now.** It is a redesign, while levers 1-2 of 2.8 are cheaper and not yet tried.
- **Twins now.** G1 shows nothing at the house.

## 5. The work that would follow

Each row has a run budget, a stop rule and a fallback (Wave C rule 4).

| # | Row | Scope | Exit / stop rule | Runs | Size |
|---|---|---|---|---|---|
| **S0** | The hold, measured | No build: today's `main`. Release house runs, `VICTORY_RESULTS_FIRST` on/off, paired by `land_blocks`; frame, `present_wait`, harvests, worker. The split counter rides if built in time (diag only) | Frame difference with its noise floor, to the PM. Fallback: M1 | 2-4 | **0.5 session** |
| **P1** | Card tiles on lanes | Step 4's card tiles across the helper lanes under the sharded card lock; the "last sent" chain stays per tile. Plus the Wine page-scan microbenchmark in the helper probe | Worker busy and `present_wait` against `c5-rel1`; harvest and line stress, mutations, review. Stop if the lanes' lock waits eat the gain (the 2.8g signature). Fallback: lever 3 (PM) | 2 | **1 session** |
| **M2** | Card memory | (0) The split counter (rides on S0 or P1) and the harness proof for PC-memory tiles. (1) By the PM's choice: loose memory to the PC side at first bind under a card cap (card-written classes stay on the card), or ticks + ring | House ≤ 90 % with filled textures whole (refusals and re-makes ~0 after settling). **Stop rule:** card work or card busy past the capture C replay's figure + 1 ms, then report. Fallback: textures give way (the old core's smaller mips) | 2 | **1.5 sessions** |
| **M1** | Tails (only if S0 says the hold costs) | Per ask: the worker records compare and readback behind the ask's pieces; `ReadbackOnce` ahead of their signals; lifetime, orphans, `TileRef::ready`, the fetch rule; overflow stays on the hold. The mapped out-buffer as a harness proof first | C10's native test passes with the hold off; the attack's holes each a native case; stress, mutations, review. Frame and readback against S0. Stop if compare bytes rise > 30 %. Fallback: the hold on | 2-3 | **2-2.5 sessions** |
| **M3** | Memory by address, the old way | The builder and the two named programs left out (carried-over row); readers and `Builds { back }` through a directory into the mirror's windows; faults as a fixed entry; named small buffers declared | By-address left out = the builder and named programs only; native and card proofs. Its readers only run with indirect dispatches, so the picture check waits for the PM's indirect decision | 0-1 | **1 session** |
| **M4** | Copies from unmirrored memory | Source buffers as watched regions (copy on the card), or harvest-staged registrations; on `c5-copies` | `unmirrored up` 0; span bytes on the budget line | rides on M3 | **0.5 session** |
| **M5** | Twins | Deferred to the city. Then the barrier counter first | – | – | – |

**Total: 4.5-6.5 sessions**, depending on whether M1 is needed (S0) and on the PM's M2 choice. The parity check
also needs indirect dispatches (G1), which is outside these rows. Coverage work beyond M3-M4 stays paused until S0, P1
and M2 report.

## 6. Decisions that are the PM's

1. **The lost store:** run S0. If the hold is cheap, turn it on. Recommended.
2. **The pacing thread:** P1 now, rather than waiting for Stage 4 (whose speed check 1b needs the parked hangs).
   Recommended. Separately, whether presents may be paced on the line (submit-thread work), which would let fewer
   harvests stop pairing presents.
3. **Card memory, after M2's step 0:**
   - the PC side for loose memory (recommended if the counter shows the card does not write it);
   - in place for loose memory (an old-core mechanism, mandate item 3);
   - or ticks plus the ring in PC memory, once ticks' three holes are closed.
4. **Memory by address:** adopt the old core's rule (builder and two ray-tracing programs never run, the rest as the
   old core runs it) as a carried-over row. Recommended.
5. **Indirect dispatches:** G1 shows the scene needs them. Decide whether the parked hang gets its one diagnostic
   session now, after M3, with the readers in. This is the one feed difference left untested.
6. **Copies from unmirrored memory:** merge `c5-copies` for M4. Choose its form: watched regions, or harvest-staged
   copies, which need your word that a CPU copy at the gate on a worker is not "a CPU step deferred from a draw".
7. **Twins:** deferred to the city. If they then need per-draw use tracking, that is an exception to the mandate, and
   yours.
8. **Exceptions to the forbidden list asked for now:** none.

## 7. Missing numbers that matter, and the cheapest way to get each

| Number | Why | Cheapest way |
|---|---|---|
| The hold's release frame cost | Lost-store fix: free or M1 | S0: 2-4 runs of the existing setting, no build |
| Mirror bytes, declared writes, compare bytes and worker steps 1/2/4 by title buffer object against loose memory | Card memory choice, in place or not | Counter in a diag build, riding on S0 or P1 |
| PC-memory heap tiles in the mirror | M2's shape | Harness proof |
| Compare bytes per ask against per harvest | M1's cost | Counter, riding on S0 |
| Appended blocks into CPU-mapped memory | The mapped out-buffer | Harness proof |
| Card-tile lanes' lock waits | P1's gain | P1's first run |
| Wine write watch against a page-table scan | Lever 2 | Microbenchmark in the helper probe |
| Card time of the PC side in the city | The goal's card budget | Capture C replay with the PC side on (M2's end) |

## 8. The review

One fresh reviewer was given the first draft and told to argue against its recommendation. It checked code and logs.
Its points, ranked as it ranked them, and what became of each:

| # | Objection | Verdict | What changed |
|---|---|---|---|
| 1 | The hold's "+25 ms" is not like-for-like: same window, `present_wait` 70.0 on / 72.7 off | **Accepted, re-measured here from the logs** (M) | S0 (measure the hold) comes before any tails build; M1 is conditional |
| 2 | Tails "per batch" does not match the code: batches form on the submit thread; the unit is the ask or piece; compare bytes may rise; overflows ~0.6 a second; the old core's mapped flags are dwords, not blocks | **Accepted** | M1 re-scoped per ask, re-sized to 2-2.5 sessions, harness proof first, stop rule on compare bytes |
| 3 | M2 places at first bind, before card writes are known; view memory carries 77 % of declared writes; it can spend V2's card time; no stop rule; release frees ~0 at the house; cheaper levers unweighed | **Accepted** | Count first, place only what the card never writes, card-time stop rule, release dropped from the row, `R`/ring/alias levers weighed |
| 4 | The ticks branch is missing | **Accepted in part.** Its figures were re-read here: the worker −7 / `present_wait` −8 is ticks with reuse against ticks alone; ticks alone is slower at the frame than the compare (p50 46.7 against 42.6, M) | Added to 4.3 and to decision 3 as a card-memory option (`R` gone), not a default: three exactness holes and a slower frame |
| 5 | Deferring the pacing thread to Stage 4 has no reachable date. §2.8's numbers were stale (step 4 is real CPU now; labels sit inside readback) | **Accepted, numbers re-read from `c5-rel1`** (M) | P1 (card tiles on lanes) added now; §1 and §2.8 corrected |
| 6 | M3 misstated the old rule (non-builder storers run as builds; small buffers read back); its readers are indirect dispatches (G1), so M3 shows nothing until those run | **Accepted** (pointers checked: `G/draw.rs` ~1466, `G/memory.rs` `small`) | Rule 4 corrected; M3 ordered as the prerequisite for the indirect decision |
| 7 | Parity is blocked by the parked hangs whatever M1-M6 do; twins show nothing at the house; uploads are ~3 a frame on the old core and the title does not load without them; I stated as fact in §4.1 | **Accepted** | Section 3 added, decision 5 added, M5 deferred, §4.1 rewritten with labels |
| 8 | Wrong pointer (`place_run` is in `G/inplace/place.rs`); worker busy 46.2, not 43.9 | **Accepted** | Fixed |

**What survived:**
- The direction: targeted fixes inside today's design, with no exception to the forbidden list.
- The rule-by-rule verdicts: sync stays new, results before signals is the old core's right rule, by-address and
  copies follow the old core, twins wait.
- **What fell:** tails as the first build, M2 as written, and deferring the pacing thread.
- Not taken from the review: its suggestion that the hold's release cost is "likely the extra harvests, ~+14 % worker
  load". That is also an inference; S0 measures it.
