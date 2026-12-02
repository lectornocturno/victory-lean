# Review of memory designs A and B

Written 2026-12-02 by a reviewer with the full history, read-only. Labels: **M** measured, **R** read from code,
**I** my inference. Sources: D§n = `docs/phase2-digest.md` section n; HD = `docs/HARVEST-DESIGN.md`; WG =
`docs/WAVE-C-GATE.md`; `s28b/` = `/mnt/M.2/gta6/victory-lean/s28b/designs/`; `rv-base` = the run log
`20261202-075728-rv-base/run.out` (its last `budget`, `memory` and `memory instr` lines). N/ = `crates/victory-gpu2/src/`.
Where the history turned an idea down I say whether that was the old **rule** (no objection now) or **evidence**.

## 0. In short

- **Both survive, with named changes. Neither meets the two targets as written.** A combination is better than either.
- **Memory path at the house, my estimate:** own serial work A ~27 ms (21-34), B ~21 ms (16-27). What a submission
  really waits on is ~36 ms for both (30-42), because each pass joins the descriptor sync and texture uploads that
  run beside it (20 ms a frame, M) and that floor was measured, not inferred (D§47, HD 2.4). Claimed: A 19, B 15-23.
- **Our card passes, my estimate:** A ~8.3 ms for the layer (~14 if it drops the seals, as written), B ~10 ms as
  written and ~5.5 with two changes. Add 2.5 ms of argument clamps that are in today's 10.4 and in neither table.
  Claimed: A 7.1 then 4.0, B 3.5. The first lever both name for the compare was already counted: ~1 % (D§22).
- **The objections that decide:**
  1. Read sets are not knowable for programs that pick views by a computed heap index, and the title's hanging
     compute program is one of them (D§49). A handles it exactly ("wide") and may then gain nothing; B calls the case
     empty "by construction" and sends such memory late, which is the failure of facts 3.1. How many passes would be
     wide has never been measured; the one earlier estimate was "nearly all" (`s28b/desc-A-fewer.attack-budget-stack.md`).
  2. The subscribers' join (above). It caps both balances at ~35 ms unless the descriptor sync is scoped or started
     earlier.
  3. A's whole sends of "cold" parts are a mechanism the harness already showed losing card bytes (D§17 option b,
     HD H6). B's merge on the card has no such gap for ~1-2 ms of card time.
- **The frame would still fall a lot.** At ~36 ms the path is under the card's 41.6 ms (M), so the house frame would
  go from 102 to about the old core's 42-47 with either design. The city is where the path paces again.
- **Measure first:** the wide share and the scope's size, in one house run of today's core (section 6).

## 1. Design A

| # | Objection | Evidence | Severity |
|---|---|---|---|
| A1 | **Dropping the seals doubles the compare.** A lists `harvest/seal.rs` as replaced and removes seals in slice 3, but its 498 MB is what is left *after* the labels | `rv-base` (M): labels skip 543-555 MB a frame of 1,032 MB handed over; 477-486 MB compared. D§25 (M): 543 -> 278 MB when labels came. Without them: ~1.03 GB, ~10.7 ms at A's own 10.4 us/MB | changes a number (card 7.1 -> ~14); fix: keep the labels, rule "page clean and held = title memory" |
| A2 | **The 4 ms card figure has no path.** Lever 1 (compare only views a program stores through) was counted in 2.8b: ~1 %. The table leaves out the fixed-size copy of the compare's out buffer (1.65 ms) and the clamps (2.5 ms), both inside today's 10.4 | D§22 results, "narrowing the declarations by program gains ~1 %" (M; chain off then, so re-read it, the counters exist). Facts §10 (M) for 1.65 and 2.5. Lever 2 (one compare a submission): only 5-7 % of compared bytes repeat from one pass to the next (`rv-base`, `rb_kept_repeat_bytes`) | changes a number: layer ~8.3, "ours" ~10.8 |
| A3 | **The join floor is missing.** Each turn joins texture uploads and descriptor sync, which run beside the copies. When step 4 gets short the join grows | D§47 (M): lanes cut step 4, the join rose 7.6 -> 11.7, worker +3.7 ms; "the step-4 window cannot end before the subscribers". HD 2.4. `rv-base`: beside 19.8, join 3.8 only because step 4 is 65 | changes a number: path as waited ~36, not 19 |
| A4 | **"/ 4 on helpers" is not supported.** Copies and merge are divided by 4 | D§28 g1 (M): three lanes moved no more bytes (17 ms wall for 37 ms of lane CPU), descriptor sync doubled, the title's own frame 31 -> 44 ms. D§47 (M): card lanes +3.7 ms of worker. Both lost on per-tile locks, which A removes, so some gain is possible; none is shown | changes a number: take the serial figures |
| A5 | **Write watch 2.6-4.4 "same rule" does not transfer.** The cost goes by extent walked, not calls. The old core asked 1.56 GB a frame of buffer memory only; A also asks loose memory (2.34 GB), heaps and tracked textures. Joining spans under 8 MiB adds extent | D§47 bench (M): 137 calls or one, same cost; ~0.15-0.2 us a MiB, in game ~0.5 (9.1-9.9 ms for 17.3 GB asked). D§32 `s28l-wmerge` (M): calls 4,100 -> 117, step 1 8.8 -> 57 ms. D§46 (M): a third of step 1 is loose | changes a number: 3-8, by scope size |
| A6 | **Guards 5.3 is the old core's buffers only.** Loose addresses show pool pages too | D§46 (M): 55 % of step-2 tiles are loose. `rv-base`: 8.2 ms for ~590 view visits a frame | changes a number: 5.3-9 |
| A7 | **How many turns are wide is unknown, and likely many.** A's rule is right; its gain depends on it | D§49 (R): the hanging program reads two buffers through heap entries, one index a root constant, one read from the other buffer. D§50/54 (M): ~133k slots in the shader-indexed pool. `s28b/desc-A-fewer.md` §7 and its budget attack: "W near 25 is the default expectation"; never counted. That design was turned down by rule *and* by this evidence | blocks slices 2-3 until slice 0 (c) is read; A names this gate itself |
| A8 | **Turn numbers do not order sends, so "`through` goes away" is wrong.** Counterexample: Pa (queue 1, turn 5, writes X) and Pb (queue 2, turn 6). Between the turns the title stores T at L in X; turn 6 sends it as a run. Pb goes first and takes both sync lists. Card order: sync 5, sync 6, Pb, Pa. Pa then writes L. Landing of Pa skips L ("a run sent in a later turn"). End: title and held have T, mirror and reference have Pa's value, for good | R: N/memory/mod.rs `take` hands a batch every untaken harvest up to its epoch (`through` = taken). `s28b/mem-A-shadow.attack-exact.md` finding 2: "the first batch to take a harvest gets everything" | changes the design, cheap: stamp a piece at send with the last sync list ahead of it |
| A9 | **Dword runs are not exact.** Title changes byte 0 of a dword, the card byte 1, unlanded. A sends the dword: the card's byte 1 is overwritten on the card, and the landing skips it as "inside a later run" | HD §8 point 3 (review, accepted): dword-granular undo "would not be exact". The scatter records already carry a byte mask (R: N/memory/scatter.rs) | minor: keep byte masks and byte-exact runs |
| A10 | **The accepted gap of requirement 3 is the one the harness refused.** A cold part sent whole over an unlanded card write loses the card's bytes on the card until the landing and the next reader. The part turns hot only at the *landing*, so every piece sent in between can do it again | D§17 option (b): "a page that both write in one batch loses the card's bytes (2.4's mixed page)" (harness evidence; the PM then chose the other option). HD H6: the gap join is off for the same reason. D§49: the readers that matter are counter-driven compute chains | tolerable only at a counted zero; else take B's merge for cold parts |
| A11 | `Physical::take_dirty`'s `want` is not a scope filter: a dirty page no wanted address shows is dropped from the dirty set | R: N/memory/physical.rs 343-347 ("not dirty: binding a tile marks its pages dirty again") | minor (B names the needed change; A does not) |
| A12 | Read ranges at translation are more than 14,114 spans: the title's tables reference 57-96k slots a frame | D§50 (M) | minor, off the path: 6-15 ms of worker CPU, not 1.4-2.8 |
| A13 | **Slice 1 is not small and misses its number.** Today's landing stores nothing on a tile a later harvest sent whole, so "send cold parts whole" needs part-level whole marks in the undo log, the slim landing and the seal test. The worker lands at 55-60, not <= 50 (A3) | Ledger row `Spine::land_as`; HD 1.2 for the parts of 61.75 | changes a number and the size (1-2 sessions) |
| A14 | Requirement 2 is not "exact" when the compare's out buffer overflows: those blocks land a pass later | `rv-base`: ~1.5k blocks a frame left for a later compare | minor: hold the fence for the re-find |
| A15 | "Rest" for hot view pages was tried: worse | D§32 `s28l-hot` (M): only ~15 pages fault at every harvest; whole reads cost more than the faults saved | minor (the city lever is weaker than said) |

## 2. Design B

| # | Objection | Evidence | Severity |
|---|---|---|---|
| B1 | **"By construction none" is false: a computed heap index is a fourth door.** Views in the shader-indexed pool are made by the descriptor sync, not by a piece's translation; table picks with a dynamic offset are not in `tables.groups` either. Their memory would arrive with the idle sweep, late | D§49 items 7-8 (R). D§50/54 (M). The old core's shortcut ("buffers read through directly indexed heaps keep what their first use copied", R: `victory-gpu/src/shadow.rs` header) covers buffer copies only; loose memory is live there, so B's gap is wider than the old core's. Late memory is facts 3.1 | blocks slice 3 as written; take A's wide rule, then A7 applies |
| B2 | **Scope needs staleness per address for loose aliases.** Page P is shown at buffer address A1 and loose address A2. The title writes P. Submission 1 reads A1: P is taken, guarded and clean. Submission 2 reads A2: nothing is dirty, A2's tile never gets the write | R: dirt is per page (N/memory/physical.rs). A has the stale bit per address; B only marks other addresses at a landing | changes the design, small |
| B3 | The join floor, as A3. B's shorter copies make the join longer, not the pass shorter | D§47, HD 2.4 | changes a number: ~36 as waited |
| B4 | **Card passes: 3.5 is ~10 as written.** Find lever 1 is the ~1 % one. The out buffer is copied whole once a pass, and B doubles its entries (new and old): 1.65 -> ~3.3 ms, not 0.3. The merge was put at +1.2-2 ms when it was last sized. Clamps 2.5 on top | D§22; facts §10; HD H4 (I) | changes a number |
| B5 | **The base is 0.9-1.0 GB, not 0.6, and 83 % of its 1 GiB cap at the house.** In B a tile with no slot has no merge, so a full base is a correctness case, not a slower path | `rv-base` (M): `compare: card_mb 982.6 ref_slots 13604/16384` | changes a number; the city needs a rule for tiles with no slot |
| B6 | **Slice 1 (one tile a page) is the largest stack question, not the smallest slice.** Static aliases are proven; rebinding is soaked in the harness only. "Bound once" was a rule plus a caution (Gate 1's fault under mapping bursts, an inference). Remaps at buffer addresses are 0-0.1 a frame by the old core's census, but the new core forces 41-52 remapped bound tiles a frame, not split by class, and B does not say what happens when a loose address comes under a buffer | D§11 r3/r8, D§56 (M, harness). D§2 (I). `rv-base` `forced_asked remapped` 448-569 a second; HD H3: "a harness proof under remap churn, then 2-3 sessions" | changes the order: census and harness first |
| B7 | Copies: the rate is pessimistic and the volume optimistic; they cancel. The CPU writes the ring at 20-22 GB/s on 1-4 threads; in game plain copies run at ~12 GB/s. But the old core's census never counted loose memory, which is 26-34 MB a frame of what the new core sends | D§28 `ringcopy` (M), so B's "measure the copy rate" is already answered. `rv-base` (I): ~26 MB plain in 2.2 ms. D§46 (M): loose is 60 % of page bytes sent | minor: 2.5-6 ms |
| B8 | Write watch and guards: as A5 and A6 | | changes a number |
| B9 | **A new protocol with a stress gate that is not clean.** The sequences I tried hold (section 3). Not walked through by B: card-side title copies into tiles with a base, the first fill of a base slot, find overflow (A14), seals with a base (B says so) | D§47 (M): the harvest stress fails 3-4 in 3,600 on `main`, unexplained. HD H4: "re-derives digest 17's and C10's arguments" | minor to medium: explain or retire that failure first |
| B10 | "Tiles quiet for N frames found once a frame" breaks requirement 2, whose loss is measured | Facts 3.2 (8 of 8). D§22 turned the same idea down by rule; the evidence is the lost store | minor (B marks it a last lever): do not use |
| B11 | One lock between the harvest's copies and the landing is the wait the history spent four sessions on | D§28-32 (M): the worker waited 7-21 ms behind landings until the slim landing | minor: per tile, short holds |
| B12 | Scattered heap tiles read 3.3 times slower at random over 2 GiB | D§11 r14/r16 (M); none at 1 GiB or less | minor: keep shared tiles in <= 1 GiB of heaps |
| B13 | "Rest" lever: as A15 | D§32 | minor |

## 3. What holds

- **Scope by what a submission reads** is the old core's rule and it draws a right picture (WG 2.1). The history turned
  it down by rule ("per-draw tracking") and because the walk ran on the submit thread (13.5 + 7.8 ms, M). Recording
  on translation workers answers the second. The three doors exist as both say (R: N/list/translate/host.rs `mirror`,
  "every root CBV, SRV and UAV, vertex and index view comes through here"; `bind.rs` walks `tables.groups` for
  unordered views only; `address.rs` `plan` / `ready`). Root views are bounded by the 1 MiB cap, so they are knowable.
- **Most of the 61 ms is spent on memory the card does not write.** HD 1.3 (M): 49 % echoes on shared pages, 48 %
  title stores in tiles the card never writes. Both designs remove both halves. Declared card writes are all inside
  buffer objects (D§46, M), so the echoes are at buffer addresses and B's shared tile reaches them.
- **Results behind the piece and landed before its fence** ("tails") was designed in 2.8b and never built; the hold
  that stands in for it costs +5 passes a frame (D§46, M). Nothing refused it. Open items are in WG 2.2 (b).
- **B's base, merge and ack.** I tried: a title store in flight (the title wins on both sides); a store of the old
  value after the landing (goes up, given the ack runs before the merge in the same list); a landing between the
  harvest's copy and its list (deferred ack, nothing lost); a block written twice by the card; a piece sent behind a
  later sync list (A8's case: consistent, because the base is on the card and follows card order). All hold. The
  in-flight same-value gap is the old core's, as stated. This is the old Memory A's reference with the merge added;
  Memory A fell on card time for the compare, which B shares (B4), not on exactness.
- **A's merge** is the old core's `merge_piece` and `safecopy::merge`, which exist with tests (R). Landing through a
  view of our own exists in both cores (`inplace::beside`, `native::map_mirror`).
- **Named code exists** (R): `Piece::written`, `request_harvest_why`, `harvested`, `take_harvest`, `Gate::Harvest`,
  `Ring::reserve`, `bind_many`, `Flights`, `SentRuns`, `word_runs_avx2`, `watch::ask_ahead`, `Guards::rests`,
  `land::piece`, proofs `spine` (`mixed_page`, `same_value_rewrite`, `alias`), `mirror` (`mapping`), `pcmem`,
  `ringcopy`. `VICTORY_SCOPE` and `Piece::reads` are new.
- **Landing time** is fair in both: ~10-14 ms on one thread without "last sent", undo and the pre-open (I, from D§32's
  split). It stays under the frame.

## 4. The facts sheet

| Statement | What the record says | Matters for |
|---|---|---|
| §7, brief: the layer holds 3.4 + 0.6 + 0.3 GB | `rv-base` (M): mirror 3.48-3.64 GB bound, compare memory 0.98 GB (13,604 of 16,384 slots), ring 0.26. 0.58 GB was C8's figure, before the chain and indirect dispatches | A's held, B's base, the city |
| §2: dirty pages 620-650, 42 / 31 MB, 25 a submission | Old core, **buffer extents only**: its loose memory is in place and unwatched (D§10). The new core also syncs loose memory: 60 % of page bytes sent, 55 % of guard tiles (D§46). Today it reads ~70 MB of title memory a frame (I: 42 for card tiles, M; ~26-33 plain) | every volume and both designs' watch and guard rows |
| §8: "15-25 ms from measured parts" | Sums buffer-only watch and guards with the new core's copies, and leaves out the join floor (D§47) and lists. My sum of the same parts on the new core: ~21 own, ~36 waited | the target itself |
| §10: plain copies move nearly all of 45 MB at ~18 GB/s | The counter also holds ~6 MB of long-run copies and ~6 MB of scatter bytes (R: N/memory/harvest.rs counts "the bytes sent"); plain is ~26-33 MB: ~12-14 GB/s (I) | minor |
| §6: the compare reads ~65 GB/s in the game | That is 2.8b's rate. Today 486 MB in 5.16 ms is ~94 GB/s (`rv-base`); §7's own 5.2 ms over 498 MB says the same | minor |
| Brief: "our own card passes <= 4 ms" against 10.4 | 2.5 ms of the 10.4 is argument clamps (§10), outside the memory layer: the layer's share of the target is <= 1.5 ms | both card balances |
| §6: page scan "0-4.3 ms saved" | Correct, and the same bench shows calls do not matter and extent does (D§47) | A5 |

Not checked: the three programs of facts 3.1 against the heap-indexed set; the `rig-*` logs name them, the record
does not class them.

## 5. Corrected balances (house, per frame, ms)

| Memory path | A claims | A, mine | B claims | B, mine | Basis |
|---|---|---|---|---|---|
| Plan, scope | 1.0 | 1-2 | 1 | 1-2 | fair |
| Write watch | 4.4 | 5 (3-8) | 2.6-4.4 | 5 (3-8) | A5 |
| Guards | 5.3 | 6.5 (5.3-9) | 5.3 | 6.5 (5.3-9) | A6 |
| Merge on the CPU | 1.8 | 4 (3-6) | 0 | 0 | A4; serial |
| Copies | 2.6 | 7 (5-12): held, then ring | 4.4-8.9 | 4 (2.5-6) | A4, B7 |
| Lists, hand-offs, lock | 4.0 | 4 | 2-3 | 4 | fair |
| **Own serial work** | **19** | **~27 (21-34)** | **15-23** | **~21 (16-27)** | |
| Join with the subscribers | 0 | +9 | 0 | +15 | A3: watch + guards + max(merge and copies, 20) + lists |
| **What a submission waits on** | **19** | **~36 (30-42)** | **15-23** | **~36 (30-42)** | |

| Our card passes | A claims | A, mine | B claims | B, mine |
|---|---|---|---|---|
| Ring to mirror, reference copies, scatter or acks | 1.6 | 1.4 | 0.7 | 0.6 |
| Merge on the card | - | - | 0.8 | 1.2 (0.8-2) |
| Compare / find | 5.2, then 2.1 | 5.2 with seals kept (10.7 without) | 2.0 | 5.2; ~3 with shared tiles sealed (I, D§25 option a) |
| Results out | 0.3 | 1.7 | 0.3 | 3.3; 0.6 if the copy is sized to the count |
| **The layer** | **7.1 -> 4.0** | **~8.3** | **3.5** | **~10.3 as written, ~5.5 with both changes** |
| Clamps (not the layer's) | - | 2.5 | - | 2.5 |

- **City (I).** Scale by the designs' own factors (x1.3-1.8) and add remapped loose pages (up to 43 MB a frame): own
  work A ~45-50, B ~38-42; as waited >= 50 for both. The compare grows with declared volume (old core's passes
  5.6 -> 7.3). The base or reference passes its 1 GiB cap. Nothing about the new core is measured in the city.
- **Card memory.** Neither frees any before its last slices. B saves the alias duplicates (uncounted) and ~0.85 GB
  of process memory; A keeps held (~0.85 GB of PC memory, not 0.6).

## 6. Verdict

**Design A: survives with changes.** Keep the seals (A1). Stamp pieces at send (A8). Byte masks (A9). Count the gap
of requirement 3 and replace the hot bit by B's merge if it is not zero (A10). Its card figure of 4.0 does not
survive (A2). Its path figure survives as "under the card's 41.6", not as 19.

**Design B: survives with changes.** Take A's wide rule in place of "none by construction" (B1) and a stale mark per
address (B2). Size the out copy and say what a tile with no base slot does (B4, B5). Move the shared tile from
slice 1 to after a census and a harness proof (B6). Its card figure of 3.5 does not survive as written.

**How they compare.**
- They agree, independently, on: scope from translation; no CPU diff of memory the card does not write; results
  behind the piece and before its fence, with `narrow.rs` retired; landing through a view of our own; guards only for
  pages taken; mirror, directory, line and ring kept; loose memory on the card with PC tiles as a valve; counters
  before any build; guards as the worst city term. The history supports each of these or never tested it. They also
  agree on the write-set lever for the compare, and there the history says no.
- They differ on three things. Card writes: A reconciles on the CPU with a guess (hot) and a gap; B on the card with
  no gap, for ~1-2 ms of card time and a new protocol. Aliases: B fixes them at the source, A lives with today's
  gap. Unknown reads: A is exact, B is late.
- **A combination is better:** B's base, merge and ack (no gap, no "last sent", order follows the card); A's scope
  rules (wide pieces, stale bit per address, the view check); the seals kept; shared tiles later, as the lever that
  lets shared pages be sealed and so cuts the compare (D§25 option a), which is the only route to the card target
  either design has. Neither design, nor the combination, reaches 4 ms of card passes; the ticks branch reached 3.2
  (D§31, M) with three known ways to miss a write and 2.6 times the landing blocks, and is the alternative to weigh.

**Measure before building** (one house run of today's core with counters, no behaviour change; a desk drive if one
is to be had):
1. Turns that hold a wide piece (a program with a heap parameter, a dynamic table pick, or by-address reads), and per
   turn the scope's private extent and view pages against today's ~640 MB asked. Stop the scope if more than half
   the turns are wide or the extent is over a third of today's (B's own rule, and it matches A5's rate).
2. Dirty volume in parts with a found card write within K = 1, 60, 600 frames (A's b), and the number of gap events:
   a card write found on a part that went up from title memory while the writing batch was in flight.
3. HD H3's census: addresses of a shared page that are card tiles, and remaps of shared pages at buffer addresses.
4. Descriptor slots a turn's own tables reference against slots synced (is the 20 ms scopable?).
5. The write-set counters again, with the chain on (`VICTORY_INSTR`, existing).
6. Harness, no game: one heap tile at two offsets under remap churn with a compare running (`mirror`, `pcmem`).
Not needed: the ring's copy rate (D§28).

**First build slice.** After those counters: A's slice 1. Parts of declared tiles with no found card write go up
whole, behind a switch, inside today's protocol, with the gap counter live. If count 2 already shows gap events,
build B's merge for those parts instead. It tests the bet both designs share at the least cost. **Numbers to hit at
the house:**
`harvest_card_ms` 62 -> <= 10; worker busy 101 -> <= 60 (not 50: the join rises, A3); gap events 0 and no card hang in
10 minutes; picture as before. If the worker stays above 65, the diff was not the cost and both designs are wrong
about the largest term. The second slice is the scope, and its number is steps 1-2 from 18 to <= 12 ms; whether it is
worth building is decided by count 1, not by either design's arithmetic.
