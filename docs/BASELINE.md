# The new core's reference: how to start an investigation

Every measurement of the new core starts here: build the reference, run it, read the same numbers the same way.
A result is a difference from this page's numbers, taken the way this page says.

## The reference configuration

- **The code's defaults are the reference.** A run needs no `VICTORY_` switch. Since 2026-12-03 translation, the
  card-side compare (and with it merge mode), sealing and texture views are on by default; the read scope is
  `wide-all`; the fold's hole alarms are off. The time-complexity review's levers (guard runs, the word walk, the card
  candidates, the label back-off) are on by default since the same day's evening.
- The card proofs (`scripts/p2/selftest.sh`) and the native tests read the same defaults: with no switch they run
  the reference configuration. The paths from before need their switch set to 0.
- **A switch on the run line is the one thing under test.** If a run needs two, it is two experiments.
- The scene: the house, headless (`--headless lean-house`), fresh state `frozen-house1`, config `LEAN3`, the
  Series X profile, 300 s. Numbers are medians over t >= 120 s.
- `main` builds the old core unless told otherwise (it is still the best build). `scripts/newcore.sh build` selects
  the new core for one build without touching `main`.

## Start here

```
scripts/newcore.sh build <out-name> release          # this worktree's HEAD, with the new core
scripts/newcore.sh run <run-name> <out-name>         # the reference house run, through the queue
scripts/newcore.sh numbers <run-name>                # each layer's own numbers
```

- Commit before building: the build is of a commit, not of the working files.
- A change under test: `scripts/newcore.sh run <run-name> <out-name> VICTORY_SOMETHING=1`.
- Pictures need a diag build (`build <out-name> diag`): release builds capture no frames.
- Builds and runs still go through the runner agent (`CLAUDE.md`); these are the commands it is given.

## The numbers

The house, release build of `main` at 2026-12-03 with the new core, after the time-complexity review (section 63 of
`docs/phase2-digest.md`: guard runs, the word walk, the card candidates and the label back-off on by default), no
switches, per frame, medians over t >= 120 s. Two runs (`tc-lb-on-a`, `-on-b`, run with `VICTORY_LABEL_BACKOFF=1` on
the build before that default changed: the same code). The column "before" is the same build without the back-off
(`tc-lb-off-a/b`), and "earlier" the reference before the review's levers (`tc-rv3-off-a/b`). The card's total is
from `base-ref-b` (`VICTORY_CARD_STAMPS=1`; neither review changed anything on the card).

| The memory layer's worker (one thread; every submission waits on it) | ms a frame | before | earlier |
|---|---|---|---|
| **serial work in all** | **42.6 - 43.5** | 45.2 - 45.9 | 53.7 - 54.4 |
| waiting on descriptor and texture work | 14.4 - 14.7 | 14.1 - 15.6 | 14.7 - 15.4 |
| scan: which pages were written | 7.2 - 7.3 | 7.0 | 8.7 |
| scan: shared-page protection | 5.4 - 5.5 | 5.2 - 5.5 | 9.4 - 9.5 |
| reading and copying: card-writable tiles | 5.3 - 5.5 | 5.2 - 5.4 | 5.3 - 5.5 |
| reading and copying: other tiles | 2.9 - 3.0 | 2.7 - 2.8 | 3.0 - 3.1 |
| queueing the fetch of results | 6.0 - 6.1 | 9.2 - 9.8 | 8.2 - 8.5 |
| passes a frame | 35 - 36 | 35 | 33 - 34 |
| the longest pass of a frame | 14.0 - 14.3 | 14.4 - 15.1 | 16.4 - 16.8 |

| The memory layer on other threads | ms a frame | before | earlier |
|---|---|---|---|
| descriptor and texture work, alongside the worker | 18.9 - 19.5 | 18.6 - 20.5 | 20.6 - 21.1 |
| storing the card's results into title memory | 26.3 - 27.7 | 25.9 - 26.5 | 30.7 - 32.0 |
| title threads waiting on the layer's locks | 15.5 - 16.1 | 15.8 - 16.4 | 15.5 - 16.9 |

| The card | ms a frame |
|---|---|
| **card time in all** (one run, with stamps, before both reviews) | **32.8** |
| the title's own lists | 24.4 |
| the layer's passes, with the indirect clamps | 8.0 - 8.4 |
| of them: finding what the card wrote / copying results out / page copies / merge / ack | 2.7 - 2.8 / 1.4 - 1.8 / 0.7 / 0.36 / 0.11 |
| of them: indirect clamps (not the memory layer's) | 2.4 - 2.6 |

| Other | |
|---|---|
| submit thread | 1.7 - 2.0 ms |
| result blocks found a frame | 21.8k - 23.0k |
| MB sent to the card a frame | 86 - 88 |
| card memory used at the end, of the system's budget | 10.1 - 10.4 of 10.68 GB |
| the frame (not a layer's number) | 58.0 - 59.4 ms |

The worker's step 1 still asks the kernel about ~13 GB of watched memory a frame (`watch_mb`) to find ~1,800 written
pages; only ~125 MB of it (`rv_watch_hot_mb`) lies in 2 MiB chunks that held one. The `rv_*` rows of the budget line
cut the worker's serial time into its segments (section 63).

The target is 33 ms for each layer. The old core's memory path does the same job in 42-45 ms.

**A known rare crash.** About one reference run in forty ends in a title crash (an access violation on a store
to an address that was reserved and never committed; `crashes.log`). It was seen on 2026-12-02 and 2026-12-03,
with and without other switches, and is not explained. A run that ends that way is void: run it again, and say so.

To take these again: `scripts/newcore.sh numbers <run> [<run> ...]` prints the same rows, a column a run.

## Rules for a comparison

1. **Like with like.** The same build for both sides where the change is a switch; else builds of the same day.
2. **Two runs a side.** Runs of one build differ by 3-4 ms on the worker and by several hundred MB of card
   memory. One run a side is a direction, not a result.
3. **The content class.** `result blocks found a frame` is usually 19-23k at the house. About one run in twenty
   lands near 36-45k with everything on the landing side doubled (cause not known). Do not pair such a run with a
   usual one; run again.
4. **Alone on the card.** `scripts/heavy.sh` and the build script hold the run lock, so this is automatic for
   everything that goes through them. Nothing goes round them.
5. **Each layer by its own number.** The frame follows the largest of: the memory worker, the card, the title's own
   threads. A change to one layer is judged on that layer's rows, not on the frame.
6. **Say what was measured, what was inferred, and how many runs.**

## Switches that matter

Turn a part of the reference off (for an A/B):

| Switch | Effect |
|---|---|
| `VICTORY_TRANSLATE=0` | lists are not translated: nothing is drawn |
| `VICTORY_COMPARE=0` | card results by whole-range readback; merge mode goes off with it |
| `VICTORY_MERGE=0` | the CPU-side comparison of card-writable tiles, as before 2026-12-02 |
| `VICTORY_SEAL=0` | no sealing: about twice the memory compared on the card |
| `VICTORY_TEXTURE_VIEWS=0` | every texture slot a null view (a 2D-only picture) |
| `VICTORY_SCOPE=all` | every pass looks at everything bound |
| `VICTORY_RESULTS_FIRST=0` | signals are not held for their results (loses title stores) |
| `VICTORY_HOLE_ALARMS=1` | the fold's hole alarms back in translated shaders (~6 ms of card time) |
| `VICTORY_GUARD_RUNS=0` | shared pages re-protected one call per address, not per run of neighbours (~+3.7 ms worker) |
| `VICTORY_WATCH_WORDS=0` | step 1's walk of the watch map a tile at a time, not 64 a step (~+1.7 ms worker) |
| `VICTORY_CARD_CANDIDATES=0` | every card tile looked at every pass (~+2.6 ms worker) |
| `VICTORY_REVIEW_LEVERS=0` | the three above at once (a lever's own setting wins) |
| `VICTORY_LABEL_BACKOFF=0` | seal tries that fail on an alias come every frame again, not backing off (~+2.5 ms worker) |

Checks and instruments, off by default:

| Switch | What it gives |
|---|---|
| `VICTORY_MERGE_AUDIT=30` | every 30 passes, card copy, base and title memory compared on tiles at rest: must read 0 bytes off |
| `VICTORY_SCOPE_CHECK=30` | memory a pass named is current when its batch is sent: must read 0 bytes off |
| `VICTORY_CARD_STAMPS=1` | the card's own time over every send (`card time in all`); costs ~0.5 ms of submit thread |
| `VICTORY_CARD_PROFILE=8` | card time by kind of call and by pipeline, on every 8th frame |

Instruments on as shipped (priced 2026-12-03, digest section 62; "I" = estimated from the code, not measured):

| Instrument | What it costs a frame | Why it stays |
|---|---|---|
| Timestamps on every list of ours (~316 and ~95 resolves a frame) | card ~0.3 - 0.6 ms (I) | every card row of `numbers`; sampling 1 in N lists (as the clamps' stamps are) is the way to remove it |
| A clock read on every take of a watched lock (~15 - 25k takes) | ~0.3 - 0.5 ms over all threads (I) | the stall watch ("held at X for N ms") |
| Timed lock waits (`VICTORY_LOCK_WAITS=0` turns them off) | contended takes only; the free take is cheaper than untimed | `title_card_wait_ms` and the worker's wait rows |
| The landing's store trace (the last 4096 stores) | ~0.1 - 0.2 ms of landing threads (I) | the rare title crash is not explained yet |
| Budget counters, the per-second lines, step 4's per-tile clock | under 0.1 ms each (I) | the numbers |

`VICTORY_SYNC_JOIN=1` (the gap join, not exact) also brings back the snapshot of in-flight tiles each harvest
(about 4 ms of the worker, measured; off by default since the review).

Not settings any more (earlier run lines carried them; this tree does not read them): `VICTORY_NO_WATCHDOG`,
`VICTORY_SHADER_LOOP_LIMIT`. `VICTORY_ROOT_VIEW_MB=1` is the default.

Known to hang the card at the house, kept as settings for study only: `VICTORY_SCOPE=heap`.
