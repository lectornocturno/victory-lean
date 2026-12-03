# The memory layer's time complexity: a review for the PM (2026-12-03)

The question: "Review of our memory layer for any big time complexity levers. Can we get O(n) time and O(n) space
to O(1) time and O(n) space?"

Every figure is per frame at the house, in the memory layer's own numbers (`scripts/newcore.sh numbers`, MEMORY
LAYER rows). M = measured, I = inferred. Six house runs; the detail is in `docs/phase2-digest.md` section 63.

## Outcome (added after the confirming pair)

- **Confirmed:** with the three changes the worker does **46.1-46.7 ms** of serial work a frame, against 53.7-54.4
  without them, on today's `main`. That is **−7.6 ms**, two runs a side, all four in the usual content class (M).
- Storing the card's results also fell 2-3 ms (M).
- **Your decision:** on by default, merged to `main`. `VICTORY_REVIEW_LEVERS=0` turns all three off, and each also has
  its own `=0` setting.
- **Round 2 (the three you picked):**
  - **Skip settled labels:** built as a back-off for seal tries that keep failing. **−2.5 ms** (M, two runs a side),
    on by default. The worker is at **42.6-43.5 ms**.
  - **Descriptor sync on written parts:** measured first: **no lever**. The written parts give exactly the same
    records as whole tiles (349k a frame each), because dirty descriptor pages always come whole. Not built.
  - **Hot-memory scan:** built and run in three forms. **Exact, but no gain at the house.** Only ~28 % of the scan
    ever goes quiet, because the title's writes come back round to the rest within a fraction of a frame, or the
    memory holds card-written tiles. It stays off by default. Finding which reason dominates would take one more
    diagnostic run; getting past card tiles would need a finer-grained version.

## The short answer

- **Yes, in several places, and none of them costs memory.** The worker does about 51.5 ms of serial work a frame on
  today's `main` (target 33). A lot of that work grows with the size of what the layer watches, not with what changed. Those parts
  can be made to grow with what changed, which at the house is about a hundred times smaller.
- **Not everywhere.** Copying the bytes the title wrote, storing the card's results back, and making the
  descriptors the title rewrote already grow only with what changed. There the floor is the changes themselves, and
  the lever is the price of each item, not its growth.
- **Built this session:** three exact changes, each behind a setting and off by default (`VICTORY_REVIEW_LEVERS=1`
  turns all three on).
  - Measured on the house: **−8 ms of the worker's serial work** (M, two runs a side).
  - On today's `main` that is about −7.7 ms (I): the worker from 51.3-51.6 to about **44 ms**.
- **A fourth was found twice.** The worker built a 5.2 ms set every pass that nothing reads at default settings. The
  other session found the same thing at the same time and its fix is already on `main` (−4.0 ms measured there), so
  this branch drops its copy.
- **The largest growth lever left changes how the layer catches the title's writes.** It is a proposal, not a build:
  your decision.

## What the worker does each pass, and what it grows with

The layer runs about 32 passes a frame. Each pass finds what the title wrote and sends it to the card.

| Work each pass | It grows with | At the house | ms a frame (M) | Could grow with | Status |
|---|---|---|---|---|---|
| Wait for descriptor and texture work | records in written descriptor pages (340k looked at, 112k remade) | | 13-14 | only the written parts of those pages | not built (another subsystem) |
| Copy written pages to the card | the bytes written | 85-93 MB | 9-12 | (already right) | |
| Re-protect shared pages | one protect call per address (2.8k) | | 8.8-9.3 | one call per run of neighbours (1.16k) | **built: 9 → 5.7** |
| Ask the kernel which pages were written | the memory watched: about 13 GB scanned to find ~1,800 pages | | 5.9-6.0 | the "hot" memory only: about 125 MB, 1 % | **proposed** |
| Walk our own map of what to ask about | every tile of every watched region, one at a time | 2.5 M | 2.8-2.9 | 64 tiles a step | **built: 2.9 → 1.0** |
| Label tiles the card writes | tiles the card wrote | 16.5k | 6-8 | tiles whose label can still change | not built (I 2-4 ms) |
| Build the set of tiles with a card write in flight | everything in flight | | 5.1-5.2 | nothing: no default path reads it | **on `main` now** (the other session's fix) |
| Find card tiles that need a visit | every card tile, every pass (430k looks to find ~190) | 13.7k tiles | 3.1-3.5 | the tiles that changed state | **built: 3.4 → 0.8** |
| Storing the card's results (its own thread) | the blocks the card changed | 21-37k blocks | 27-41 | (already right) | partly helped by the faster re-protect (I) |

On space: none of the built changes adds memory worth counting (a list of addresses per pass, a set of about 20
tiles). The proposal would add a few KB of per-chunk state.

## The three changes built (exact, each behind a setting, off by default)

1. **Re-protect in runs** (`VICTORY_GUARD_RUNS`): one protect call for each run of neighbouring addresses, not one
   per address. Shared-page protection goes from 8.8-9.3 to 5.7 ms (M).
2. **Walk the map 64 tiles at a time** (`VICTORY_WATCH_WORDS`): the same answer, read a machine word at a time. The
   page scan goes from 8.9-9.0 to 6.9-7.0 ms (M). The kernel's own share (5.9) does not move. About 0.3 ms of that is
   already on `main` (the other session's change to one counter).
3. **Keep a short list of card tiles that need a visit** (`VICTORY_CARD_CANDIDATES`): the list is kept up to date as
   tiles change, so each pass stops walking all 13.7k. Once a frame it is checked against the full walk, and any
   tile it missed is counted: 0 missed in every run. Goes from 3.4 to 0.8 ms (M). The 0.8 includes that once-a-frame
   check.
**Are the results still exact?** Every check says yes:
- the native tests: 464 pass with the changes off and with them on (before the rebase onto today's `main`; rerun after
  it, see the digest);
- the stress test: no new failure (the one failure kind seen is already on `main`, at the same rate on both sides);
- the house check run: 0 bytes off in 21,245 audited tiles and in 3,585 scope-checked tiles.

## What the runs say, and one surprise

(These runs were of builds made before the other session's fixes landed; their worker numbers are about 4-5 ms higher
than today's `main` for that reason.)

- **The three measured changes, counted on their own steps:** −8.0 ms of worker (M, two runs a side). These steps do
  not depend on the scene's content.
- **The worker as a whole** went from 64.9 / 63.7 to 52.5 / 50.8 ms. That pair is not clean. Both runs without the
  changes landed in the "heavy" content class: 33-37k result blocks a frame against the usual ~21k. The baseline's
  rule says such runs are not paired.
- **At the same content, against this morning's `main`:** 55.7-57.7 → 50.8-52.7 ms, about −5 ms (M). This is two
  builds of the same day, and my counters themselves cost about 1 ms (I).
- **The surprise:** all three runs of my build without the changes were heavy, and all three with them were usual.
  The baseline expects one heavy run in twenty. So the "content class" may partly follow how fast the layer runs,
  not only the scene. If so, the changes also shorten the landing (27 against 40 ms) and the title's waits on our
  locks (15 against 21 ms). This is not proven: it would take more runs to settle.

## The proposal (not built): scan only the memory the title is writing

- **What's wrong now:** each pass asks the kernel about every watched page, about 13 GB a frame, to find ~1,800
  written pages. 99 % of that memory sits in 2 MB chunks where nothing was written that frame.
- **The idea:** a chunk left untouched for a while is protected read-only and taken out of the scan. The title's
  first write into it trips a fault, which puts the chunk back into the scan. The kernel's work then grows with the
  busy memory (~125 MB) instead of everything (~13 GB).
- **Worth:** up to ~5.5 of the 5.9 ms (I), less the cost of the faults when quiet chunks wake up (each costs the
  title a few microseconds).
- **Why it is your call:** it changes how the layer catches the title's writes.
  - A new kind of fault on the title's private memory.
  - Writes the kernel makes on the title's behalf must open a quiet chunk first.
  - So must our own stores of the card's results, or they would be dropped.
  - It is a medium-to-large build with its own tests.

## Other levers named, not built

- **Descriptor sync on the written parts only** (I: 0-5 ms of the 13-14 ms wait). The descriptor sync re-reads whole
  64 KB pages where only a few 4 KB parts changed. For records that hold a texture it also takes a lock and a lookup
  per record, where once per texture would do.
- **Skip tiles whose label is settled** (I: 2-4 ms). The labelling step walks 16.5k tiles a frame and takes a lock
  for each.
- **Texture uploads** read a whole texture when one part of it changed, and one lookup scans a window as wide as
  the largest texture ever made. Its time is not split out yet.

## Your decisions

1. ~~Turn the three changes on by default?~~ Done: confirmed −7.6 ms and merged on by default.
2. **Build "scan only the hot memory"?** It is the largest growth lever left (up to ~5.5 ms, I). It changes how
   writes are caught.
3. **The descriptor-sync and label levers** are mid-size, exact, and inferred at 2-5 ms each.
