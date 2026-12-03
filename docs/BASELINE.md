# The new core's reference: how to start an investigation

Every measurement of the new core starts here: build the reference, run it, read the same numbers the same way.
A result is a difference from this page's numbers, taken the way this page says.

## The reference configuration

- **The code's defaults are the reference.** A run needs no `VICTORY_` switch. Since 2026-12-03 translation, the
  card-side compare (and with it merge mode), sealing and texture views are on by default; the read scope is
  `wide-all`; the fold's hole alarms are off.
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

The house, release build of `main` at 2026-12-03 with the new core, after the switches review (section 62 of
`docs/phase2-digest.md`), no switches, per frame, medians over t >= 120 s. Two runs (`sw1-a`, `sw1-b`), the range is
the two. The card's total is from `base-ref-b` (`VICTORY_CARD_STAMPS=1`, before the review, which changed nothing on
the card). The column "before" is the reference before the review (`base-ref-a/b/c`, `sw-ref-a/b`, build of `9b2290b`).

| The memory layer's worker (one thread; every submission waits on it) | ms a frame | before |
|---|---|---|
| **serial work in all** | **51.3 - 51.6** | 55.1 - 58.2 |
| waiting on descriptor and texture work | 13.6 - 14.2 | 14.1 - 15.9 |
| scan: which pages were written | 8.6 | 8.4 - 8.8 |
| scan: shared-page protection | 8.5 - 8.6 | 8.0 - 9.1 |
| reading and copying: card-writable tiles | 5.4 | 5.1 - 5.5 |
| reading and copying: other tiles | 2.8 - 3.1 | 2.5 - 2.8 |
| queueing the fetch of results | 8.3 - 8.4 | 8.0 - 8.9 |
| passes a frame | 33 | 32 |
| the longest pass of a frame | 15.2 - 15.3 | 14.3 - 16.2 |

| The memory layer on other threads | ms a frame | before |
|---|---|---|
| descriptor and texture work, alongside the worker | 19.0 - 19.7 | 19.7 - 21.6 |
| storing the card's results into title memory | 29.7 - 30.6 | 27.6 - 30.5 |
| title threads waiting on the layer's locks | 15.3 - 16.5 | 13.8 - 15.6 |

| The card | ms a frame |
|---|---|
| **card time in all** (one run, with stamps, before the review) | **32.8** |
| the title's own lists | 24.4 |
| the layer's passes, with the indirect clamps | 8.1 - 8.4 |
| of them: finding what the card wrote / copying results out / page copies / merge / ack | 2.7 - 2.8 / 1.5 - 1.8 / 0.7 / 0.35 / 0.12 |
| of them: indirect clamps (not the memory layer's) | 2.4 - 2.5 |

| Other | |
|---|---|
| submit thread | 1.5 ms |
| result blocks found a frame | 22.3k - 22.9k (before: 20.8k - 22.0k) |
| MB sent to the card a frame | 86.5 - 87.1 |
| card memory used at the end, of the system's budget | 10.5 - 10.6 of 10.73 GB (before: 10.0 - 10.3) |
| the frame (not a layer's number) | 60.5 - 60.7 ms |

The landing's cost a result block did not move (1.32 - 1.37 ms a thousand blocks against 1.29 - 1.31): it stores
more blocks because the worker now makes 33 passes a frame, and the title's waits on the card lock follow the
landing's hold.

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
