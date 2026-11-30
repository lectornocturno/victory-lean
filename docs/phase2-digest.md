# Phase 2 digest: what the new core needs to know

The one page a Phase 2 agent reads after `docs/REWRITE-PLAN-V2.md` (goals, budgets, rules) and `CLAUDE.md` (hard
rules). The sessions, their order and exit criteria are in `docs/PHASE2-PLAN.md`. It collects facts from the reports and says where they are; read a report only when you need its detail.
Labels: **M** measured, **I** inferred, **R** read from code. All sections FINAL as of 2026-11-29.

## 0. Decisions in force (PM, 2026-11-29)

- **Go for Phase 2.** Gate 0 measured the ceilings, Phase 1 closed with limits, and the V2 studies are done.
- **Ray tracing is out** of the "frame under 33 ms" target.
- **The title's own 30 fps pacing is not our concern.** We judge the frame time. Don't raise it.
- **Gate 1 failed; the memory design changed.** No card memory mapped at the title's addresses. Instead,
  card-resident copies kept up to date by dirty page, made off the serial thread (V2 section 3).
- **No translator efficiency project** (study B). The card-side work is residency and the narrower split (V2 section 5.3).
- Resolution is a small margin, not a fallback (study A).

## 1. Gate 0: the ceilings
Report: `/mnt/M.2/gta6/victory-lean/p0/GATE0-REPORT.md`; addendum `GATE0-ADDENDUM.md` (translator costs).
- **Card:** city frame 1 32.0-32.2 ms, frame 2 (driving, capture C) 34.5-35.3 ms, if every move were possible (I, sum
  of M parts). Those moves need more card memory than exists; what fits is in section 4. Replays measure low (pictures
  16-20 dB from the live game).
- **Title:** ≤ 19.2 ms city parked (M); low 20s driving (I).
- **Submit:** ≈ 3.5 ms city parked: stitch 1.1 + send 0.5 + line 1.9 (M).
- Our card passes that only find changes (hash, compare): 7.3 ms on capture C (M). Copies standing for CPU writes
  1.6-2.9 ms; argument clamps 0.85-1.1 ms (M).
- Translator additions on capture C: the 64-to-32 split 2.8 ms (six compute shaders carry 2.6, two of them with a
  group barrier before every shared-memory access), loop counters 0.6, clamps and address lookups ~0 (M, upper
  bounds: removing them gives a wrong picture).
- Rig facts not to relearn: telling fences at submission while the card still runs faults the card (Xid 109, then 31).
  Returning to card work after the light-translation rig phase crashes the title about 30 s later.

## 2. Gate 1: card memory at the title's addresses (FAILED; closed by V2)
Report: `/mnt/M.2/gta6/victory-lean/gate1/GATE1-REPORT.md`.
- Tested `VK_EXT_map_memory_placed` through our vkd3d-proton patch (victory-linux build `gdkcand5`, 3 runs each way, house).
  Light views 46.0 → 50.1 ms (+4.1, M), heavy no measurable change. Driver NVRM VA-mapping errors in 3/3 placement
  runs, 0/3 without (M).
- The same driver error appears without placement, late in runs and at process exit (7 of 572 runs, M): a driver fault
  that bursts of mapping changes set off (I). **For the new core: allocate once and keep. Avoid churn in mappings.**
- Standalone reproduction with synthetic heap churn: not reproduced (open, not pursued).

## 3. V2 studies (2026-11-29)
Reports: `/mnt/M.2/gta6/victory-lean/v2-studies/{A-resolution,B-shader-efficiency,C-memory-fit}/REPORT.md`.
- **A (M):** Series S (`--console series-s`: 1280x720 scene, smaller shadows, ~8 % fewer draws, smaller textures) saved
  the card 1.4 ms in light house views and 5.6 ms in heavy ones. The card was busy ~87 % (light) / 69 % (heavy) of the
  frame in both profiles. gamelab's `lean-house` preset refuses Series S: give the preset's settings by hand.
- **B (M):** the card issues instructions only ~16 % of the time on the city frame. It mostly waits on PC memory reads,
  gaps and small grids. Mesh shaders use 2.6x the console's registers (outputs held until the end of the program),
  compute 1.5x, pixel ~1x. A 20 % mesh register cut changed the frame by nothing. Constants already take the
  constant-buffer path. Capturing pipeline statistics slows compute (frame 44.5 → 56-57 ms).
- **C:** see section 4.

## 4. Card memory: what fits (study C)
Live house run, city game-run memory lines, capture C (M unless labelled). Budget ~9.5 GB of the 12 GB (desktop and
streaming take ~1.3 GB).

| City, today | GB |
|---|---|
| Host textures (render targets/UAV 2.4 + title-filled 2.6) | 5.0-5.3 |
| Card copies of committed title buffers (old core, cap 1.28, R) | ~0.6-1.1 |
| Write-combined list scratch | 0.2-0.6 |
| Ours (indirect clamp batches, copy buffers, by-address) | ~0.5 |
| **Free** | **~0.9-1.3** (~1.2-1.6 with V2's drops, I) |
| Loose title memory the card reads from PC memory: in-place buffers | 1.56 distinct (heaps overlap: 6.9 GB of heap extent) |
| Loose title memory: copied 4/8 MiB windows | ~1.0-1.3 |

- **V2 frees almost nothing on the card.** The copies it drops are in PC memory (1.1 GB staging, hashes) (R/I).
- **Textures fill the card to their line** (nine tenths of budget, R `shadow.rs`/`resource::room`) and already churn in
  the city (114-179 k re-makes, 30-38 GB let go per run, M). Room for buffers is room taken from textures.
- **Residency priority** (gain per GB copied; Gate 0 gains on frame 1, about half on capture C):
  1. in-place buffers in heaps > 1 MB: ~1.07 GB, 2.85-3.0 ms;
  2. in heaps 256 KB-1 MB: ~0.5 GB, ~0.75 ms;
  3. in heaps ≤ 256 KB: ~0.5-1.0 GB, unmeasured.
  The 174 MB descriptor buffer gains nothing on the card. The copied windows stay in PC memory.
- **Not yet checked** (V2 5.2, one run each before relying on residency): whether the title's CPU reads the in-place
  memory (Gate 0's CPU sampling covered only the 1,089 MB of committed buffers), and texture churn with buffers on
  the card.

## 5. The old core: where today's memory machinery lives (R)
The new core reuses the mechanism, not the code path. Read these to see what the title needs:
- `crates/victory-gpu/src/watch.rs`: which title pages were written. Kernel write watching on title GPU reservations
  (4 KiB dirty bits folded to 64 KiB pages). Physical-page views can't be write-watched, so they use read-only guards
  and a vectored handler. One physical page shows at several addresses: a page is clean only while every view of it is read-only.
- `crates/victory-gpu/src/shadow.rs`: host copies of title buffers, brought up to date per submission for the ranges
  draws read. Shader writes are copied back after the submission. This is the serial cost V2 removes.
- `crates/victory-gpu/src/inplace.rs`: title memory opened as host heaps (`OpenExistingHeapFromAddress1`) for in-place
  reads. This is the source of the "in-place buffers" of section 4.
- `crates/victory-gpu/src/upload.rs`: `allocate_upload` memory lives in arenas in [4 GiB, 2^37), because translated
  shaders address 40 bits.

## 6. The bench (Phase 1; closed with limits)
### What it is, and what it is not
- **A comparison tool.** A captured frame is played through a core with no game running, and two plays are compared
  picture by picture. It tells whether two builds or two cores do the same on that frame.
- **It does not say a picture is right.** An old-core play is 16-20 dB from the live game (M), because the old core
  carries warm-up state across many frames (its indirect-light stand-in above all) that a two-frame play never has.
  "Right" is judged by live headless runs and the PM's drives.
- **Cap:** more than half a day of capture or player work for the new core, and it stops. Judge by live headless runs
  instead (`gamelab queue add --wait run ... --headless lean-house`, pictures compared with `tcompare`). The capture
  boundary is not clean: title and core share live memory and each core reads it at moments of its own.
### Results that set its use (M, capture `p1/m3/house8`, build `lean-p1finish`)
- Two-frame plays draw both presents by their own work and keep the card (10 of 10).
- Play against play, same core: 49.1-53.9 dB. Floor 48.14 dB from four plays (`house8/floor.txt`).
- A broken core is caught against the last good play: every second draw dropped, or no card work, scores 15.9 dB.
  Fences told early are not caught (by design).
- Against the live reference only a loose 15 dB sanity floor. A play that draws nothing shows the preloaded picture
  and scores 30 dB.
- A new core is judged against the old core's play of the same capture. Expect a real gap; finding a threshold is
  Phase 2's job, or skip it.
### Tools
- Runs: always `gamelab queue add --wait run ... --headless lean-house` (frozen house, fresh copy per run). **No
  headless city state exists** (every save loads at the house). City frames come only from desk captures.
- Card lock `/mnt/M.2/gta6/.gpu-run.lock` for every run, build and play. Plays are fenced `scripts/heavy.sh` class
  title and peak near 20 GB.
- Capture: `docs/title-capture.md` (format 2 + pre-roll + heap data). Record with a default-base diag build
  (`VICTORY_TCAPTURE=<folder>`, `VICTORY_TCAPTURE_FRAMES=K`, a `go` file; `p1/m1/go-after.sh <folder> 70`).
- Play: `scripts/p1/tplay.sh <name> <capture> [--frames all]` (~90 s, mostly pipeline creation). Bench:
  `scripts/p1/tbench.sh <capture> --frames all --last <dir> --out <dir>` (checks `play`, `reference.presents`,
  `last.presents`; `--min-presents`).
- Test-only breaks: `VICTORY_BENCH_BREAK=draws`, `VICTORY_BENCH_EARLY_FENCES=3`; own-work probe `TPLAY_NO_PRELOAD=targets`.
  `house6`/`house7` (older format) lack heap data and play as one flat colour.
- Card-time replay of what a core sends the card: `/mnt/M.2/gta6/victory-lean/p0/replay.sh`. Option sets and the
  retranslation route are in the Gate 0 addendum's Method section. Captures A and C: `p0/cap-driveA/capture-1`,
  `p0/cap-driveC/capture-1`.
### Baselines
- Old core: **2 card losses in 27 headless house runs (≈7 %)** (M).
- Old-core plays with eight translation threads lost the card in about half of frame-1 attempts, with one thread none.
  Those plays also had the slot-order fault, so a threading race is **not established** (I). Plays use one thread.

## 7. How the title drives a core (R/M; for whoever writes the new core)
- **Outward surface:** device + objects (~230 entry points in victory-gpu), `title_memory_*` notifications from the OS
  layer, frame pacing. Lists keep their put limit at 0, so every command is a call.
- **One frame deferred, five queues**, ordered by values in memory that the card writes at the end of a list and that
  lists on other queues wait for. The title records the next frame's lists while it presents. One list is submitted
  every frame without ever being recorded again.
- **Descriptor heap:** holds the core's own encoding. The title copies descriptors with its own CPU code, and stores
  ordinary data in the same heap (more than half of buffer views point into it). A core with another encoding must
  handle both. Slots the title writes must be in place before the core reads them (the old core reads tables when it
  translates a draw, not when the list runs).
- **Card results in title memory** (frame tokens, timestamps, query results) are read by the title's CPU and waited on
  by other queues. On the console the card's writes land in title memory, and the title's CPU reads some of them (texback: water
  maps).
- The title keeps writing memory between submissions. A capture point must hold the title's threads, or the
  snapshot drifts from what the card read. A capture window starts one frame early (pre-roll) and replays the lists
  open at its start. Card results in title memory are tagged as card writes in a capture, so a player lets its own card
  produce them.
- Card-written state the old core keeps only in host copies (654 render-target textures, 1.7 GB at the house) is real
  working memory.
- Upload memory (`AllocateUploadX`) is core memory outside title reservations, ~11 KB per frame.

### What was wrong with the bench until Phase 1's end (M/R; so nobody relearns it)
- Lists open at the window start were replayed before the start image, so every render target was dropped.
- Calls ran in the order their returns were recorded, with fence waits abandoned after 10 s. Recorded card results
  released other queues early.
- Descriptor slots written by the title's CPU were applied after the core read them (83 % of frame 1's table sets;
  this lost the card in frame 2).
- Heap memory travelled only as decoded slots, so non-descriptor data in the heap never arrived (flat picture).
  Descriptor state travels as decoded slots, other data raw.
- The old core shows index-picked textures 4-8 frames after they are named (`VICTORY_BENCH_TEXTURES_NOW`, set by the player).
- Buffer host copies in PC memory go stale and must not be flushed into a start image. Card-written texture copies must be.
