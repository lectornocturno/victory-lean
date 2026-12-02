# Build brief: keep card writes by a merge on the card

For one build session (expect two: harness and native work first, then the game). Written 2026-12-02 after the
design session, its review and three counter runs. Owner: the PM.

## 1. What this is, and why

The new core's memory layer keeps two copies of title memory in step: the title's own, and one on the card. Its
serial work is 101 ms a frame at the house, and every submission waits on it. 61 ms of that is one thing: a
byte-by-byte comparison on the CPU of 45 MB a frame, so that sending the title's changes up does not overwrite
changes the card made. The title and the card truly meet on the same small block under twice a frame.

This slice removes that comparison. The title's changed pages go up whole, and a pass on the card keeps the card's
own bytes as they arrive. It is the first slice of the memory layer's redesign, and the one both independent
designs and the review agree carries most of the gain.

**What you are judged on is the memory layer's own numbers (section 5), not the frame.** The card paces the frame
below about 42 ms whatever this layer does, so a frame figure says nothing about this work. Do not report one as a
result.

## 2. Read first

The design documents are on branch `memory-design` (worktree `.claude/worktrees/memory-design`). That branch had
the earlier plans removed and **must never be merged or rebased onto**: it would delete `main`'s history. Work in
your own worktree cut from `main`, and bring only the documents over:
`git checkout memory-design -- docs/MEMORY-FACTS.md docs/MEMORY-DESIGN-A.md docs/MEMORY-DESIGN-B.md docs/MEMORY-DESIGN-REVIEW.md docs/MEMORY-BUILD-BRIEF-MERGE.md`

In this order:
1. `CLAUDE.md` (hard rules: worktree, `scripts/heavy.sh`, the runner agent, the policy check before each commit).
2. `docs/MEMORY-FACTS.md`: section 3 (the six requirements, each with the failure that showed it), sections 10-13.
3. `docs/MEMORY-DESIGN-B.md`: section 1 "Card to title: one base, three passes", section 2, section 7.
4. `docs/MEMORY-DESIGN-REVIEW.md`: section 2 (objections B4, B5, B9, B10, B11), section 3 ("B's base, merge and
   ack": the sequences the reviewer tried).

`main` also holds the earlier plans (`PHASE2-PLAN.md`, `WAVE-C-PLAN.md`, the digest, the ledger). They are the
record, and the digest and ledger are still where work is written up. Their "mandate" (no card pass that finds
changes, nothing rebound, no old-core mechanism) **does not apply to this work**: the PM lifted it for the memory
layer. Comments in `crates/victory-gpu2/src/memory/` that state those rules are history.

## 3. What to build

The mechanism is design B's, for tiles a list has declared writable. Paths: `N/` = `crates/victory-gpu2/src/`.

- **The base.** Today's compare reference (`N/memory/compare.rs`, ~0.98 GB on the card) changes meaning. It holds
  the bytes title memory held when we last looked: at the last upload, or the last landed card result. Then two
  things are always true: title memory equals the base except where the title stored since; the card's copy equals
  the base except where the card wrote and the result has not landed.
- **Merge** (in the sync list, before the pieces): for each uploaded part of such a tile, per byte, where the
  uploaded byte differs from the base, store it to the card's copy and to the base. Bytes the title did not change
  are not touched, whatever the card wrote there. This replaces, for these tiles, the CPU diff against "last sent",
  the undo log and the masked records (`N/memory/harvest.rs` step 4, `scatter.rs`).
- **Find** (today's compare): reports 256-byte blocks where the card's copy differs from the base, and copies out
  both (new and old). It no longer writes the base. A block copied out and unchanged since is not copied again.
- **Landing:** for each found block, the old core's rule (`crates/victory-gpu/src/safecopy.rs` `merge`): where new
  differs from old and title memory still equals old, store new; where the title stored meanwhile, the title's
  byte stays and its part goes up again. A block found a second time before its ack reached the card takes as
  "old" what the landing stored the first time.
- **Ack:** the bytes the landing stored go to the base, as masked records, first thing in the next sync list.

Keep this slice to what protects card writes. **Not in it:** syncing only what a submission reads; finding a
piece's results right behind that piece (keep when the find runs today, and the hold of results before signals);
one tile per shared page; where loose memory lives; the descriptor sync. Each is a later slice with its own test.

**From the review, required in this slice:**
- **A tile with no base slot.** The base is at 83 % of its 1 GiB cap at the house. A tile without a slot has no
  merge, so it is a correctness case. Say what such a tile does (today's CPU path kept for it is acceptable),
  and count it on the budget line.
- **Size the copy of found blocks to their count.** Today the out buffer is copied whole once a pass (1.65 ms of
  card time), and new-and-old doubles it.
- **Walk through and test what design B did not:** a card-side title copy into a tile with a base; the first fill
  of a base slot; a find whose out buffer overflows (~1.5k blocks a frame are left for a later compare today);
  sealed tiles (rule: page clean and base equals title memory; a fetch copies the card's bytes to title memory and
  to the base). Keep the seals: they halve the compared volume.
- **Locks.** The pass's copies and the landing must not share one coarse lock: earlier work lost 7-21 ms a frame
  that way. Per tile, short holds.
- **Do not use** "tiles quiet for N frames are found once a frame". It lets a result land after the title was
  told "done", which loses title stores (facts 3.2).

## 4. Order of work

1. **Harness and native tests before any game run.** The card proofs in `crates/victory-proof/src/proofs/spine.rs`
   (`mixed_page`, `same_value_rewrite`, `alias`) through `scripts/p2/selftest.sh`, extended with a case per
   sequence: a title store while a card write is in flight; a store of the old value after the landing; a landing
   between the pass's copy and its list; a block the card writes twice; a piece sent behind a later sync list; a
   tile with no slot; an overflow; a card-side copy into a base tile; a seal and a fetch. Native cases for the
   CPU side, one mutation round, one fresh-eyes review.
2. **The harvest stress** (`N/memory/harvest/stress.rs`) fails 3-4 times in 3,600 on `main`, unexplained. Before
   using it as a gate, either explain that failure or state the gate as "same rate and kind as `main`".
3. **Behind a setting**, the present path when it is off, off by default until the exit is met.
4. **An audit setting:** every Nth frame, on tiles with nothing unlanded, compare the card's copy, the base and
   title memory. Any byte off is a protocol error.
5. **Game runs through the runner agent.** Expect about 4: a release house pair, on and off, paired by
   `land_blocks` class; one diag picture run against a same-day run of `main`; one 600 s run with the audit on.
   New-core runs need the run-only core commit and the seven run switches (the latest run's manifest shows them).

Diagnostics that may help are on the local branch `worktree-bridge-cse_01BSwhdXXsTxsFoixdcwKdMz` (not for merge):
card timestamps (`VICTORY_CARD_STAMPS`), the merge census (`VICTORY_MERGE_CENSUS`). Analysis scripts:
`/mnt/M.2/gta6/victory-lean/rv/`.

## 5. Numbers to hit (house, release, medians over t >= 120 s)

| The memory layer's own numbers | Today | Exit |
|---|---|---|
| CPU time on tiles the card may write (`harvest_card_ms`) | 61 ms | <= 5 ms |
| The sync worker, serial (`harvest_busy_ms`) | 101 ms | <= 50 ms |
| Storing card results (`land_ms`) | 27 ms | no worse; 10-14 expected |
| The layer's card passes (compare or find, merge, ack, results out, page copies) | ~8 ms | <= 9 ms, each part reported |
| Card memory the layer holds | 3.5 + 0.98 + 0.26 GB | no more |
| Process memory | "last sent", ~0.85 GB | freed |
| Audit | - | 0 bytes off |
| Card hang, device loss | - | none in the 600 s run |
| Picture | - | as the same-day `main` run (`tools/picpair.py`) |

The worker figure is an estimate (101 less 61, plus whole-part copies and a longer wait for the helpers beside
it). Report its parts as the budget line splits them.

## 6. Stop rules and the fallback

- The harness cannot be made exact for one of the sequences: stop and report the sequence. **Fallback:** design
  A's rule inside today's protocol (parts with no card write found lately go up whole, the rest are still
  compared on the CPU). It is measured to leave 13.5-15 MB a frame to compare and to overwrite a card write 25-65
  times in three minutes (facts 13), so it is a fallback and not an equal choice.
- The merge pass costs more than 3 ms of card time, or the layer's card passes rise by more than 3 ms: report
  before it becomes the default.
- `harvest_card_ms` is at its exit and the worker is still above 65 ms: the comparison was not the cost we think
  it is. Stop and report the worker's split.
- At about twice the expected runs with the exit still open: stop and report what is known.

## 7. What to leave

- The work merged through the `close-session` skill only if the exit is met and the setting is on by default;
  otherwise the branch pushed, named in the write-up.
- A digest section and ledger rows for every shortcut, as the project does.
- A report to the PM in the memory layer's own numbers: the table of section 5, before and after, with what was
  measured and what was inferred. No frame figure as a result.
