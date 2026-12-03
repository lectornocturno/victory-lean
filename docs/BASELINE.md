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

The house, release build of `main` at 2026-12-03 with the new core, no switches, per frame, medians over
t >= 120 s. Three runs (`base-ref-a`, `-b`, `-c`; `-b` with `VICTORY_CARD_STAMPS=1` for the card's time; `-a`
crashed at 172 s, see below, so its figures cover 47 s). The range is the three runs.

| The memory layer's worker (one thread; every submission waits on it) | ms a frame |
|---|---|
| **serial work in all** | **55.6 - 58.2** |
| waiting on descriptor and texture work | 14.4 - 15.9 |
| scan: which pages were written | 8.4 - 8.8 |
| scan: shared-page protection | 8.3 - 9.1 |
| reading and copying: card-writable tiles | 5.1 - 5.5 |
| reading and copying: other tiles | 2.7 - 2.8 |
| queueing the fetch of results | 8.1 - 8.9 |
| passes a frame | 32 |
| the longest pass of a frame | 14.4 - 16.2 |

| The memory layer on other threads | ms a frame |
|---|---|
| descriptor and texture work, alongside the worker | 20.1 - 21.6 |
| storing the card's results into title memory | 28.0 - 30.5 |
| title threads waiting on the layer's locks | 14.2 - 15.6 |

| The card | ms a frame |
|---|---|
| **card time in all** (one run, with stamps) | **32.8** |
| the title's own lists | 24.4 |
| the layer's passes, with the indirect clamps | 7.9 - 8.3 |
| of them: finding what the card wrote / copying results out / page copies / merge / ack | 2.8 / 1.3 - 1.8 / 0.7 / 0.35 / 0.12 |
| of them: indirect clamps (not the memory layer's) | 2.2 - 2.4 |

| Other | |
|---|---|
| submit thread | 1.5 - 2.0 ms |
| result blocks found a frame | 21.3k - 22.0k |
| MB sent to the card a frame | 86 - 87 |
| card memory used at the end, of the system's budget | 10.0 - 10.3 of 10.75 GB |
| the frame (not a layer's number) | 61.5 - 64.0 ms |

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

Not settings any more (earlier run lines carried them; this tree does not read them): `VICTORY_NO_WATCHDOG`,
`VICTORY_SHADER_LOOP_LIMIT`. `VICTORY_ROOT_VIEW_MB=1` is the default.

Known to hang the card at the house, kept as settings for study only: `VICTORY_SCOPE=heap`.
