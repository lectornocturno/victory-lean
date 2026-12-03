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
- **Constants: off-spec CBVs, conditional on the stack** (after T2, section 16). Constant buffer views at the title's
  16-byte offsets (size rounded up to 256), and root CBVs at its addresses, where a probe at device creation reads
  them right on the running vkd3d-proton and driver; T2's raw views otherwise, with a warning
  (`crates/victory-gpu2/src/constants.rs`).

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

## 8. Session 2.0 (scaffold): census and what was learned (2026-11-29)
### Exit evidence
- Both cores build: `lean-s20-oldplayer` (old core, player base) and `lean-s20-new` (new core, from the run-only
  branch `s20-corenew-run`, whose app defaults to `core-new`; never merged).
- Old-core bench unchanged: `scripts/p1/tbench.sh` on `house8` against `p1/m3/last8`: play, reference.presents and
  last.presents pass (floor 48.14 dB), 0 card losses (`/mnt/M.2/gta6/victory-lean/s20/bench-old`).
- New core, headless house run `20261129-195814-s20-new-house`: the title creates the new core's device, then calls
  two methods that are not written yet: `device.26 GetCustomHeapProperties` first, then `device.8 CreateCommandQueue`.
  It ends 4 s in (exit 3, a crash report; no device loss, Xid 0). No budget line was printed: the process ended
  within the line's first second.
### Census of `p1/m3/house8` (M; `cargo run --release -p victory-tcapture --example census -- <capture>`, output
`/mnt/M.2/gta6/victory-lean/s20/census-house8.txt`)
- Whole file: 388,033 calls of 102 methods. 183,483 are journal calls outside the windows (42 methods), 106,707 are
  pre-roll calls and 97,843 are window calls (2 frames, 65 methods).
- Journal (start-up and streaming): `CreatePipelineState` 81.5 k, `CreatePlacedShaderResourceViewX` 29.3 k,
  `UnknownPipeline1c8` 25.5 k (fails on both cores), `CreateConstantBufferView` 14.2 k, `CreateResourceAtAddressX`
  10.4 k, `CopyDescriptorsSimple` 9.7 k, `CreateComputePipelineStateX` 2.7 k, `UnknownPipeline218` 2.7 k,
  `CopyPageMappingsBatchX` 1.7 k, `CreateCommandListX` 625, `CreateCommandAllocator` 450. Five each of
  `CreateFence`, `CreateQueryHeap` and `CreateCommandSignature`; four of `CreateCommandQueueX`.
- Per frame in the windows (two frames): `CreatePlacedShaderResourceViewX` 17.8 k, `SetGraphicsRootDescriptorTable`
  15.5 k, `CreateConstantBufferView` 8.8 k, `ExecuteIndirect` 8.0 k, `CopyDescriptorsSimple` 7.5 k,
  `SetGraphicsRoot32BitConstants` 6.4 k, `SetGraphicsRootShaderResourceView` 6.4 k, `SetPipelineState` 5.5 k,
  `SetComputeRootDescriptorTable` 4.8 k, `SetGraphicsRootSignature` 3.2 k, `SetComputeRoot32BitConstants` 2.6 k,
  `Dispatch` 2.2 k, `Barrier` (enhanced) 1.2 k, `SetComputeRootUnorderedAccessView` 1.0 k, `Map`/`Unmap` 744 each,
  `DispatchMesh` 674. Draws are few (`DrawInstanced` 239, `DrawIndexedInstanced` 48): the frame is
  `ExecuteIndirect`, dispatches and mesh dispatches. The full ranking is also in `house8/window-1.txt`.
- View writes dominate the per-frame call count: about 34 k view creations and copies across the two frames. 2.6's
  "off the submit thread" target is about this traffic.
- **The resubmitted list.** 249 lists are submitted in the windows. Exactly one is submitted more than once without a
  reset. It goes in both frames, alone in its `ExecuteCommandListsX`, first on the same queue. It has **no** recorded
  call in the capture: it was recorded before the capture began (list calls are only recorded inside windows), so
  **its contents cannot be read from house8.** A capture whose window opens at the title's first frame would show
  them.
- **The old core runs that list empty from its second submission on** (R): `list.rs` `detach` replaces the list's
  host list with a fresh, closed, empty one at each submission. Only `reset` records into it again, and the title
  never resets this list. Nothing logs or counts it. Any value writes or signals in it reach the card once. The new
  core runs it every time (`line`, `list` docs). This is a behaviour difference to watch at first frame (2.8): if
  pictures differ there, check this list first.
### Learned
- The device's `GetCustomHeapProperties` (slot 26) is called before any queue exists. It returns a structure through a
  hidden pointer, so a stand-in leaves that structure unwritten. The rule in `families.rs` (fill value-returning
  slots before handing out the object) applies to the device too. 2.3 or 2.5 should fill it first.
- gamelab's `build-victory.sh` cannot pass cargo features. Until it can (ledger, "outside the new core"), a
  new-core run needs a tree whose app defaults to `core-new`.
- The old core does not build for the Linux host (`cargo check -p victory-gpu` fails natively; this predates 2.0).
  The new core, the shared capture crate and their tests do build natively (`cargo test -p victory-gpu2`), so 2.x
  unit tests can run without Wine.
- The independent review moved the interfaces before anything builds on them:
  - The harvest is asynchronous (request, then done) and has a single owner of write watching. The heap diff and
    the texture trigger subscribe to it, so the heap's dirty-page sync sits behind the last gate.
  - The readback list is fixed and named by index.
  - Each family's table and device slots live in the module that owns them.

## 9. T1 narrow split: barriers are not where the split costs (2026-11-29)
Session T1 (translator lane). Files: `/mnt/M.2/gta6/victory-lean/t1/` (scripts, replays in `out/`, `HANDOVER.md`).
- **Result: no measurable change at the frame (M).** Capture C replay, addendum option set, shaders swapped with
  `--shaders`: base 42.85 ms (5 runs, range 0.49), narrow split 42.80 (3 runs, range 0.32), −0.06 = inside the noise.
  Detailed timing: the six heavy split shaders 2.60 → 2.54 ms (3 runs each way). Picture held (below).
- **What went in (R):** `emit/split.rs` `lds_plan`: a group barrier before an LDS access only if a conflicting access
  (a write against anything, a read against a write) may still be pending from another thread since the last group
  barrier. "One thread" is proved only by a `thread id x == k` lane condition in a `[x,1,1]` group, from a block's
  reach (any access) or a guard (writes only, which the lowering predicates). Applied only in blocks every thread runs
  exactly once (barrier counts must change alike for every console wave). 52 programs of capture C change, all console
  wave64 compute; barriers in the two 1024-thread shaders 418 → 18 and 428 → 16 (M, SPIR-V counts). Reviewed for
  soundness by a fresh agent; 22 tests in `emit/split_tests.rs`.
- **The barriers were cheap (M):** removing ~800 of them saved ~0.05 ms. The split's 2.6 ms (addendum, split knocked
  out) sits elsewhere: the four costliest shaders' barriers are exchange barriers, not per-access ones, and their
  translation has ~1.6x the instructions of the knocked-out one (addendum). Where exactly is not measured (I: thread
  relabelling, exchanges through LDS, the wave-wide branch form, register use; the 1.14 ms shader runs at 128
  registers against the console's 81).
- **Tried and dropped (M):** the second barrier of exchanges that run once (own LDS dwords, no rewrite hazard), and
  fusing back-to-back exchanges. No measurable time, and the replay picture changed in the same five or six places on
  every run (base vs base 39.0-40.1 dB PSNR, this vs base ~36.4). Cause not found.
- **The 35.9 KB of shared memory** (study B) is not declared by our translation: that shader declares 36 bytes
  (R, SPIR-V). It is the driver's figure; nothing to shrink on our side.
- **Picture check that works (M):** the replay is not bit-exact (every loop's picture differs, ~40 dB between base runs),
  so compare against several base runs, per 8x8 screen region: a real change repeats in the same regions on every run.
- **Native route (M):** `emit::translate` runs on Linux; a small out-of-tree probe (`t1/probe`) gives the same bytes as
  the Wine `--retranslate` for all 1,498 programs of capture C, in seconds. Use it to iterate on translator changes.

## 10. Session 2.2: old-core memory censuses and the read trap (2026-11-29)

Diagnostics only, on the old core: `VICTORY_CENSUS=1` (a `census:` line about every 5 s,
`crates/victory-gpu/src/census.rs`) and `VICTORY_READTRAP=1` (`readtrap.rs`: pages where card results landed are
made no-access; the first touch is logged with its code and thread, then let through). Nothing changes with the
variables unset. Parser: `/mnt/M.2/gta6/victory-lean/p22/census.py <run> --skip <lines>` (a line is ~5 s).
Runs: house `p22-cen1`, `p22-cen2` (headless, 300 s, first minute skipped); city `p22-cen-city2` (PM desk drive,
from the `in city` mark, ~7 min, 13 fps); trap `p22-trap1`, `p22-trap2` (house, build `lean-p22b`), `p22-trap4` (house, `lean-p22d`, clean) and
`p22-trap-city` (PM desk drive, `lean-p22d`, ~6 min in the city at 11 fps under the trap, no event lost).

### Numbers (M, per frame unless said)

| | House | City |
|---|---|---|
| Submissions | 17 | 26 |
| Write-watch resets (askings) | 258-263 (max ~500) | 255 (max 580) |
| Distinct 64 KiB pages the CPU wrote, in memory the card reads (askings + view blocks) | 620-650 | 825 (max 1,160) |
| of which view blocks (guard faults; views can't be write-watched) | ~287 | ~493 |
| 4 KiB parts per written 64 KiB page (watched memory) | 6.4 | 7.3 |
| Distinct pages per submission, mean / max | 25 / ~400 | 22 / ~520 |
| Remapped 64 KiB pages / inside buffer extents | 117 / 0 | 664 / 0.1 |
| Value writes / distinct pages / inside card-read buffers or in-place views | 105 / 7 / 0 | 171 / 7 / 0 |
| Card results landed in title memory (census / old core's own counter) | 29 MB / 46-64 MB | 38 MB / 78-90 MB |
| Card-written 64 KiB pages also CPU-written within the same ~5 s | 44 % (495 of 1,140) | 49 % (746 of 1,525) |
| Old core's "checked-changed" (independent check of the CPU-dirty volume) | 36 MB | 47 MB |
| Bus traffic into the card today (nvidia-smi) | | 250 MB |

- Title buffer extents: 1.14 GB, of which 0.84 GB is view memory (covered by guard faults, not write watching).
  Dirty pages in watched extents that no asking reached: ~4-5 MB standing, 6-11 new 4 KiB pages a frame. **The old
  core's askings already see nearly every CPU write to buffers**, so its counts are the harvest V2 will make (M).
- No card result lands in in-place memory (shader write-back into in-place buffers: 0 MB, house and city) (M).

### Expected page-copy volume for V2 (I)

Every CPU-dirty page of the buffers the card uses, once per batch:
- **64 KiB unit: ~42 MB a frame at the house, ~54 MB in the city.**
- **4 KiB unit where memory is write-watched (views stay 64 KiB): at most ~31 MB (house) and ~48 MB (city).**
- Against the ≤ 3 ms budget for our card work: at 20-25 GB/s, 48-54 MB is 1.9-2.7 ms. That fits, but leaves under
  a millisecond for the clamps and the stitch. Copies on the copy queue overlap the frame, so the card-time cost is
  lower than the transfer time. **Copy in 4 KiB units where watched; batch per frame, not per submission.** Resets:
  one per batch instead of ~260 a frame.
- Per-frame figures assume one batch per frame. Per submission the same page is often dirty again (about 1.3
  findings per distinct page a frame).

### The readback list (M: two house trap runs that agree, and one city drive; I where said)

What the title's CPU touches of memory where card results landed:
1. **Bottom-of-pipe value pages** (7 pages, the frame tokens): read and written by the title. Known, as expected.
2. **Results of the title's own copy commands into loose memory** (no title buffer covers it; the old core runs
   these copies on the CPU): **read heavily by eight title worker threads**, ~35 regions of 64 KiB in the top 40
   alone, every 4 KiB page of each read. About 4 MB a frame of copy results land there.
3. **Shader results** (merged pieces of card copies): the title's CPU **writes** into most of them (the "both"
   pages above) and does not read them. **Exception, city only: three 128 KiB buffers** whose shader results the
   title's worker threads copy out whole with the C runtime's `memcpy`, ~13,000 reads each over the drive, never
   written by the title. Short and fixed: most likely the water-map readback the digest already names (section 7).
4. **In-place buffers (V2 check 1):** no card result lands there, so there is nothing card-written for the title to
   read. Moving those buffers to the card is safe on this count.
5. Volume: in the city the title touches ~14 trapped 4 KiB pages a frame for reads and ~6 for writes (its own code
   and `memcpy`, on its worker threads). Our own copies account for ~700 a frame (they go away in V2).

Limits: **card results that land in view memory are not trapped** (one physical
page at several addresses): ~12 of the ~19 MB a frame that landed in the trap runs, so the list covers ~40 % of the
card-result bytes (the private, write-watched part; ~36 % in the city); the who-split is a sample (the fault ring dropped events);
1 of 5 trap runs crashed at a trapped page (a trap race in the build before `lean-p22d`'s fault-handling fix;
none since).

### Go / no-go: "shader writes stay on the card"

**Go: the readback list is short and known (I, moderate confidence: house and city, ~40 % of card-result bytes
covered).** Copy-back is needed only for (a) the 7 value pages, (b) three 128 KiB shader-result buffers (city), and
(c) **the destinations of title copy commands that land in memory no card buffer reads**. Those copies must stay CPU copies, as today, or have their
destinations on the readback list. They are recognisable at the copy: the destination is not inside a mirrored
buffer. V2's "title buffer copies run card-side" applies only to copies between mirrored buffers.

**Still open before the go is relied on:** card results in view memory (most of the bytes) were not trapped. A
trap there needs every alias of the physical page closed at once (the guards' `cover`/`open` already do this for
writes). Until that check is done, the new core keeps card results that land in view memory on the readback side,
or a session adds the view trap. Identify the three 128 KiB buffers at start-up (by their creation, not by address)
for the readback list.

## 11. Session 2.1: mechanism proofs, and the two decisions (2026-11-29)

Harness: crate `victory-proof` (the new core's test bed, kept), `victory selftest`, `scripts/p2/selftest.sh <name> [options]`
(card lock, 4070 only, `heavy.sh` class test, own prefix `victory-selftest-4070`, kernel log from launch to exit + 25 s).
Hand-built console programs translated by our translator, run on Wine + vkd3d-proton (build 2576c0b4) + 4070 Ti,
driver 615.78. No title data. Outputs: `/mnt/M.2/gta6/victory-lean/p2/selftest/<run>.txt` and `<run>.kernel.txt`. Each
pass was put to a fresh reviewer agent with the code and output. Their findings were fixed and rerun before being recorded here.

### Decision 1: mirror shape = one reserved buffer, 64 KiB tiles bound once from card heaps

| What | Result | Runs |
|---|---|---|
| Driver lines, bind-churn soak: 30 rounds × ~4.5 GiB in bursts of 128 mapping calls (16 regions of 64 KiB-4 MiB each), fresh mirror per round, beside committed-region soaks of the same shape | **0** in 3 processes | `r5a/b/c-soak` (M) |
| Driver lines, session soak: one 64 GiB mirror for the process, 3-6 GiB bound in small paced bursts (1-4 calls, ~190 calls in all) over 4-12 min while shaders stream a hot range of the same mirror, 2-4 GiB of other card buffers, exit with the mirror live / killed / released | **0** in 4 processes | `r9-session-live`, `r10-session-kill`, `r11-session-clean`, `r13-session-kill` (M) |
| Data: a stamp in every tile naming its mirror tile and heap tile, checked through the mirror and directly through each heap (placed buffer over it); shader probes during the session | all right (98-99 k tiles per session) | same (M) |
| Aliases (two mirror tiles on one heap tile), reads of tiles never bound (zeros, device stays) | right | `r3-mirror`, `r8-mirror` (M) |
| Streaming shader reads, 128 MiB: reserved/committed | 1.000 (in order), 1.017 (shuffled tiles) | `r8-mirror` (M) |
| **Random reads**, one dependent load per thread, reserved/committed | over 2 GiB: **3.3 only when a region's tiles are scattered** over heaps; 0.99-1.01 for tiles in order, in order but off the 2 MiB grid, packed 1-64-tile regions (aligned or not), one 2 GiB heap, a placed buffer. Over 1 GiB, 512 MiB and 256 MiB every shape is 1.00-1.04 | `r14-randread`, `r16-randread` (M) |
| Largest reserved buffer | 256 GiB made (38 ms); the card's range is 0x4000000-0xdfffffffff (~896 GiB), 40 VA bits per resource | `r3-mirror` (M) |
| Bind cost (CPU, in the calling thread) | ~0.47 ms per mapping call of 16 regions; the next list waited up to 45 ms behind a burst of 128 calls (vkd3d-proton sends a burst's binds as one sparse submission before the next list) | `r5a-soak` (M) |

Rules for 2.4 that come with it:
- **Keep each region's tiles contiguous in its heap** (a cursor allocator does this anyway). No 2 MiB alignment rule is
  needed: off-grid and unaligned packed layouts read like committed (M). Only scattered tiles (one tile here, the next
  there) cost more, 3.3× on random reads over 2 GiB and nothing at 1 GiB or less (M). The cause is not measured. The
  loads measure throughput with many reads in flight, so pure latency may differ (I).
- **Never ask for a reserved buffer beyond the card's range.** A 1 TiB request is refused, and it logs 3 NVRM lines
  plus 2 more at process exit ("virtmemDestruct ... memmgrFree failed", a `gpu_vaspace` assert), reproduced alone in
  `r6-cap1t` (M). It is a different signature from Gate 1's ("Failed to insert new mapping node") and the only
  source of driver lines in this session. A mirror of 64-256 GiB is fine.
- Bind from a worker before the gate, not from the submit thread: a burst of mapping calls costs tens of ms (M).

How sure: high for correctness and for zero driver lines under these loads. Low as evidence that Gate 1's fault class
stays away in the game. That fault came in 7 of 572 real runs (M), late in the run or at exit, and Gate 1's own churn
repro never produced it. Seven clean soak processes with one fixed bind pattern are **"no regression seen"**, not
proof that it is absent (I). The soaks only add mappings. They never unmap, remap or free a heap while it is mapped,
because the design never rebinds; teardown at exit is the only unmapping, and it was clean (live, killed, released).
2.11's city soak is the real test. Fallback if that soak shows driver lines traced to binds: committed regions
(soaked here too, 0 lines, `r5a/b/c`).

### Decision 2: constants = raw views at the title's 16-byte offsets, read with raw loads (as planned; needs T2)

| What | Result | Runs |
|---|---|---|
| Raw SRV at +0/16/32/48/272/4112/65648, scalar buffer loads (x4, x4, x1) translated to raw loads | right on committed, on a reserved buffer (tile 9000) and at 4.27 GiB in a 64 GiB reserved buffer; views made in place and copied in from a CPU-only heap at slot 60000 | `r12-quick` (M) |
| Raw view at +4 (off 16), same loads | right (the translator reads constants a dword at a time) | `r12-quick` (M, on record) |
| CBV at +16 and +64 (D3D12 forbids: 256-byte rule) | **reads right** on this stack: vkd3d-proton passes the address through, and the card accepts it | `r12-quick` (M, on record) |
| CBV whose size is not a multiple of 256 | the new view does not take: the slot reads as before or null (the test cannot tell which; vkd3d-proton refuses such a view, R) | `r12-quick` (M) |

What it rests on: today's translator reads a CBV-kind descriptor with constant-buffer loads (R, `lower.rs`
~6170-6215). The proof used SRV-kind descriptors, which the translator reads raw. So the raw-view design needs **T2**
(constant loads become raw loads) as planned. The fact the PM may want: **CBVs at the title's 16-byte offsets work on
this stack** (size rounded up to 256). That would avoid T2's card-time risk. But it is outside D3D12's rules and depends
on vkd3d-proton and the NVIDIA card both letting it through, so it is a fallback for the PM only, not the plan.

### (c) Buffer views off their element

- The translator reads **indexed (structured) loads as raw loads at index × stride**, with a raw handle (R,
  `lower.rs` ~11574). The host view's stride is ignored: a structured view with a wrong stride read the same (M,
  `r12-quick`). So a structured view whose start is not a multiple of its stride needs no structured view at all:
  **a raw view at the title's byte address** serves it (M).
- **Raw views at any 4-byte start work for dword loads and stores** (+4, +8, +12, +20, +36, +4100; to the buffer's
  last byte; at 4.27 GiB; made or copied) (M). This holds only because vkd3d-proton sets NVIDIA's storage-buffer
  alignment to 4 (R). D3D12 itself asks for 16.
- **Wide loads do not**: an 8-byte load through a view not on 8 bytes, or a 16-byte load through a view not on 16, reads
  from the boundary below the view's start (exactly; M, `r12-quick`). The title's code uses x2/x4 loads, so **the new
  core must not hand a translated shader a raw view that is off 16 bytes**. The options for 2.6/T2:
  (1) the translator splits x2/x4 raw loads from heap views into dword loads (cost of splitting: 0.99 of 16-byte loads
  on streaming reads, M; not measured on the replay); (2) views made at the 16-byte boundary below, plus a per-slot
  byte bias the shader adds (the old core already does this for root UAVs, `USER_VIEW_BIAS`); (3) per-view copies
  (the old core's way, not allowed without the PM). How many of the title's views are off 16 is not counted yet.
  Session 2.2's tooling could count it, or 2.6 can count it when it makes views.
- Alias windows (a second reserved buffer on the same heap tiles, shifted by whole tiles) work, but give nothing
  beyond a raw view (M, on record).

### (d) Card-side copies at list position: yes, with barriers

- Per iteration: upload → mirror A, A → B (same buffer), dispatch reads B, dispatch writes C (UAV into the mirror),
  C → D (same buffer), dispatch reads D. 4 lists × 16 iterations of 1 MiB and 4 × 4 of 8 MiB, committed and reserved.
  With enhanced (buffer) barriers: **all reads right** (M, `r12-quick`).
- Controls: with no barriers at all, 116-119 of 128 reads were wrong (1 MiB; M). Those errors are the next iteration
  overwriting data before it was read (write after read), so the test sees a missing barrier in that direction. A
  read recorded before its copy sees exactly the previous iteration's data (M).
- **Limit: copy → read order held on this stack even without a barrier**: 0 of 12 reads of a 64 MiB copy's last
  1 MiB saw old data (M, `r15-copies`). Removing only the copy barriers also changed nothing. vkd3d-proton inserts
  barriers between copy writes itself (R, `command.c` `mark_copy_buffer_write`: any write to a reserved buffer counts as
  overlapping) and turns every buffer barrier into a global one (R). So the harness cannot show that a missing or
  misplaced copy→read barrier in the core would be caught. The core places D3D12's barriers anyway. The 8 MiB rows see
  nothing even without barriers, so they are not sensitive. Legacy transitions on a single buffer (which D3D12 cannot
  legally express for a same-buffer copy) also read right here (on record). Only the direct queue was tested.

### Learned (for whoever uses the harness)
- GFX10 numbers x4 before x3: `buffer_store_dwordx4` is 0x1E and `buffer_load_dwordx4` 0x0E (0x1F/0x0F are x3).
- `selftest.sh` exits 3 when the run window has kernel lines. Run `--only session` (paced, minutes long) through
  the gamelab queue: it holds the card while it looks idle (~4 % card use).
- A dispatch can have at most 65535 groups: views of 16 MiB read by 64-thread groups at 4 bytes per thread are too big for one dispatch.

## 12. T1 second session: the cost was the translation form, not the split's machinery (2026-11-29)
Files: `/mnt/M.2/gta6/victory-lean/t1/m2/` (knob patch, variants), replays `t1/out/m2-*`.
- **Result: frame −0.88 ms on capture C (M).** Base 42.85, 42.84; new 42.01, 41.93 (plain runs, median of 10 loops).
  Detailed timing: the six heavy split shaders 2.57 → 1.68 ms (4 runs); the two costliest 1.15 → 0.50 and 0.47 → 0.23.
  Picture held: per 8x8 region against two groups of base runs, 0 regions differ repeatably (base-vs-base control: 6).
- **What went in (R):** a selective form before the deep one in `emit` (`ir::without_skips_around`): leave out only
  the skips whose region holds a block where the lowering needed every lane (`lower::take_needs`), one round at a
  time, instead of every skip the code after it cannot see. The deep form made every lane walk every skipped body.
  Exact on the same grounds as the deep form (a subset of the same skips). 20 programs change on capture C, 20 on A;
  no program newly fails (C, A).
- **Ruled out first, one knob and one replay each (M):**
  - Exchanges between the halves: replaced by each wave's own value in one shader alone, −0.02 / −0.03 ms in the two
    costliest. Doubling every exchange barrier: +0.00 there, +0.05 ms each in the two 1024-thread shaders (their only
    real barrier cost, ~0.1 ms together).
  - Thread relabelling (LDS counter + atomic): replaced by the flat id, no change.
  - Registers: unchanged by any knob (128 in the costliest); the driver's ~31 KB of shared memory there stays too.
- **Trap (M):** the two costliest shaders are indirect dispatches whose size comes from an earlier 1024-thread shader.
  A knob that breaks that shader's output (exchanges knocked out in all six at once) "halved" them by giving them less
  work. Change one shader at a time; read a wrong picture as wrong timing too.
- **What is left (M):** the approximate per-wave form (the split off) runs the two costliest at 0.19 / 0.10 ms, so
  ~0.45 ms more sits in the same two programs: the skips the selective form still has to leave out, and the code
  every lane then walks. The 1024-thread pair's exchange barriers are worth ~0.1 ms at most.

## 13. Session 2.3: line, landing, present (2026-11-29)

### Exit evidence (M)
- Build `lean-s23-d` (branch head e2d2a81 plus the run-only "app default core-new" commit, never merged), headless house,
  two runs: `20261129-214120-s23-d-house1`, `20261129-214358-s23-d-house2`. Both ran their 150 s to the end and
  presented the whole time (title frame 4096 at about 138 s; budget line 30 frames a second from t 3 s on). Black
  pictures, as lists execute nothing yet. Device loss none, Xid 0.
- **No stuck wait:** `stuck_waits 0` on every budget line, and no stall-watch line (title events on fences, title
  blocking waits, `PresentX` waits, line entries at their gates, the submit thread in a host call, hard-polled fences).
- **Submit thread 0.27-0.29 ms a frame** (target < 1 ms). The other budgets read 0. All invariants read 0, including
  `sync_points` and `submit_other_ms`. `missing_calls 0`: the title calls no method the new core lacks through 150 s
  of house boot (the old core's two refused pipeline slots, 0x1c8 and 0x218, are refused here too).
- Process: RSS max 7.5 GB, VRAM max 1.35 GB, CPU 2.8-2.9 cores (digest of both runs).
- Old core: not touched by this session (only `crates/victory-gpu2` and docs changed), and it builds. Its bench was not rerun.

### What was built (R)
- **Line** (`N/line/order.rs`): one line of entries per title queue (submission, fence wait, signal, present). One
  submit thread sends the first entry of each queue, in the order of the title's calls. Gates are met **by order**:
  a fence or value gate also counts as met when something already sent will set it on landing, because the one host
  queue runs in order. A signal with nothing of its queue on the card lands at once. Everything taken in one pass goes
  out under one host fence signal. Presents bound the line: a `PresentX` returns once the present before it is sent.
- **Landing** (`N/line/landing.rs`): host fence order, then values, timestamps, query results and fence sets as CPU
  stores. A store into a fence's value sets that fence's events.
- **Lists**: recorders only (`N/list/record.rs`, the old core's `thin` word stream forked, plus copies of enhanced
  barrier groups, root signatures and queries). Recordings stay with the list until reset, so the resubmitted list runs
  every time. The 2.3 translation (`N/list/skeleton.rs`, two workers) only cuts at value waits and lists landing.
  2.8 replaces it.
- **Host** (`N/host.rs`): device, one queue, fence, swap chain at the reported display size (2560x1440), and black
  presents. The copy and compose paths (`N/compose.rs` forked) wait for 2.5's `texture::presentable`.
- **Stand-ins** (`N/standin.rs`, all ledgered): resources, heaps, descriptor heaps, views, pipelines, page pools and an
  upload arena. They let the title boot, and each owner's `fill_device` overrides them. The pure size code
  (`N/resource/sizes.rs`: footprints, allocation info, the console texture layouts) is forked for real. It is 2.5's
  from here.

### Learned
- **Query results exist on this title** (the plan said they do not): the census counts 36 Begin/EndQuery and 4
  `ResolveQueryData` in two frames. The old core writes plausible values, and so does landing now.
- **The title makes six queues** (four `CreateCommandQueueX`, two `CreateCommandQueue`), not five. The line takes any
  number.
- **Nothing on the present path may send the title's window a message.** The first four runs stalled at frame 32 and
  were then killed by a title watchdog. The cause was a caption update (`SetWindowTextW`) on the title's window, whose
  thread was waiting in `PresentX` for the submit thread. The stall watch found it.
- **The title's watchdog** (`victory-image+0x2215c35`, a deliberate null write) fires when a title thread holds a
  guarded scope too long. It is not ours alone: the old core trips it at boot in 4 of the last 52 house runs (3-16 s
  in). A run that ends there with exit 5 is a stall, and the stall watch's lines say where.
- Builds through the runner needed `TMPDIR` set (`env -u TMP -u TEMP TMPDIR=/mnt/M.2/gta6/victory-lean/s23/tmp`):
  with all three empty in its shell, `blake3`'s assembly step failed (cc1as could not read its intermediate).
- gamelab's digest does not parse the budget line yet (ledger, "outside the new core"). Read it from run.out.

## 14. T1 third session: widen first in groups of several console waves (2026-11-29)
Files: `/mnt/M.2/gta6/victory-lean/t1/m3/` (knob patch, sets, `regions.py`), replays `t1/out/m3-*`.
- **Result: the six heavy split shaders 1.68 → 1.46 ms on capture C (M),** both detailed runs alike; the two
  costliest 0.50 → 0.35 and 0.23 → 0.16. Frame (plain runs, median of 10 loops): base 41.75, 41.74, 42.23; new 41.36,
  41.44, 41.56 (−0.3 ms, noise ±0.25). Picture held: 5 base against 5 new runs, 1 region of 57,600 differs repeatably
  (`m3/regions.py`: every new-vs-base region difference above every within-group one; splits of the base runs alone
  give 109-176). PSNR new-vs-base 39.2-40.5 dB, base-vs-base 39.4.
- **What went in (R):** in `emit`, before the selective form, `widen` for a compute program whose group holds several
  console waves and that has no LDS access or barrier of its own (`several_waves_alone`). The per-lane branches around
  the places the halves exchange are taken as the console takes them, one decision per console wave, so a console
  wave walks a skipped body only when one of its lanes has work there. `widen` was refused for such groups ("a barrier
  would wait for threads that never come"). With no LDS of its own every barrier belongs to one console wave's
  exchange, in its own slots, and the host matches barriers by count and lets ended waves pass. ab54 already relied on
  that before this change: a first-lane store at its end sits behind a branch each console wave takes alone, with
  exchanges inside. 18 programs change on C and 18 on A. No program newly fails (A: 1471 of 1471).
- **Traced first (M):** the selective form's needs in ab54 are 5 blocks, all "a lane mask exchanged" (two
  `vccz` on a uniform compare masked by EXEC, two `s_bcnt1`/`scc0` "some lane" tests, one at entry). They sit inside
  nested skips, so the outer skips go too: one covers ~5,700 of the program's instructions.
- **Ruled out (M):** widen first for every program reaching that point (36 on C, the 64-thread groups too): the
  picture moved (36.8 dB against base in both runs), and one of the two runs did different work in the whole frame
  (55.7 ms; ab54/191e got empty dispatches). Outside ab54/191e it bought 0.06 ms (7188). Not followed up. Doubling
  every exchange barrier in the widened two: +0.03 ms, so barriers are not what is left.
- **What is left (M):** the approximate per-wave form runs the two at 0.19 / 0.10 ms, now ~0.22 ms below. That is the
  console's own granularity (a wave of 64 walks a body when any lane needs it) against 32. Only an approximate form
  removes it, so the T1 lane stops here. The lane total is 2.57 → 1.46 ms in the six shaders, ~1.2 ms of frame.

## 15. Session 2.4: memory spine, and the view trap (2026-11-29)

### First task: the read trap over view memory (M; not safe, fallback taken)
- Built into the old core's diag trap (`readtrap.rs`): a card result landing in view memory closes every address of its
  physical 64 KiB page at once, and the first touch at any of them opens all. All guard protection changes pass through
  `native::VirtualProtect`, which keeps a trapped block closed and remembers what the guards asked. Reviewed by a fresh
  agent before the first run (3 crash paths and 1 medium fixed, then confirmed by a re-review).
- **4 of 4 headless house runs crashed the title** (`s24-trap1`, `s24-trap2` on `lean-s24trap3`; `s24-trap3`,
  `s24-trap4` on `lean-s24trap4`; 38-127 s in). Each was an access violation on a title write into a view block, at a
  different place each time. The block's real protection disagreed with what the guards or the native table held for it.
  Each fix closed one path and the next run found another. No card loss (Xid 0). Timebox spent: stopped there.
- What the runs did show before they crashed (M, `s24-trap2`, house, in the scene): ~170 card-written view pages a
  frame were trapped, at ~1,090 addresses: **each such physical page is shown at ~6.4 addresses on average**. Of 64 KiB
  view pages with card results, ~5 % could not be trapped (shown in more than 64 places, or a remap under way).
- The view part is now behind its own switch (`VICTORY_READTRAP_VIEWS=1`, not safe). `VICTORY_READTRAP=1` alone is 2.2's
  clean private-memory trap again.
- **Readback list: unchanged from section 10**, plus a rule: card results written into view memory stay on the readback
  side (`memory::must_read_back`, ledger), as in the old core. 2.2 measured ~12 of ~19 MB a frame of card results landing
  in views at the house. No PM desk run was asked for: the trap was not safe headless.

### What was built (R; `crates/victory-gpu2/src/memory/`)
- `directory.rs`: title address → mirror place, lock-free lookups (a two-level table over 64 KiB tiles, regions
  published once, never freed). A region (allocation, pool, upload arena) gets a contiguous mirror range when it is
  added and keeps it. A freed region stops answering and comes back with its bound tiles if the same range is allocated
  again. Bound bits per mirror tile.
- `physical.rs`: views, physical pages and their aliases; view guards (all addresses of a page read-only, one fault
  opens all, the page is dirty); kernel writes keep pages open until done. Only pages some bound tile holds are guarded.
- `harvest.rs`: one harvest = kernel write watching (asked and reset per bound run) + guarded view pages + forced tiles,
  read into the upload ring as copies. Tiles the card writes keep "last sent" (only differing byte runs go up). The ring's
  space comes back at landing. A first-fit staging allocator for readback.
- `win.rs`/`safe.rs`: write watching, protection (native helper in pools), and every read or store of title memory by a
  copy that fails instead of faulting (forked from the old core's `safecopy`). One vectored handler takes guard writes and
  sends a failing copy to its exit.
- `card.rs`: one reserved buffer (`VICTORY_MIRROR_GIB`, default 128, at most 256), 64 KiB tiles bound once from 256 MiB
  card heaps, each bound run contiguous in one heap, found and marked under one lock (never rebound). A 256 MiB upload
  ring. Sync lists with an enhanced buffer barrier before and after, timed (two timestamps: `page_copy_ms`). Card-side
  title copies (mirror → mirror at list position, barriers both ways; a copy into memory nothing mirrors goes to readback
  staging, or is a CPU copy at landing when neither side is mirrored). Readback staging.
- `readback.rs`: fixed entries (buffers named at creation) and copy entries (live with their translation).
- `upload.rs`: `AllocateUploadX` from one 64 MiB write-watched, mirrored arena in [4 GiB, 2^37) that wraps.
- `mod.rs`: the 14 notifications with the same guard types, the harvest worker (asynchronous; requests made before a
  harvest begins share it; a batch takes every untaken harvest up to its epoch, oldest first, so batches of different
  queues may go in any order), `locate`, `make_resident`, `card_writes`, `must_read_back`, `landed`.

### Exit evidence
- Harness (`scripts/p2/selftest.sh <run> --only spine`, real stack, synthetic memory, `crates/victory-proof/src/proofs/spine.rs`):
  `s24-spine1` (before the closing review): alias, remap, mixed page, copy order (16 iterations, 32 reads), value write
  seen by the next list (100 rounds, plain and card-written tile): all PASS, 0 driver lines.
  After the review's fixes, `s24-spine4` and `s24-spine5` (build `lean-s24spine4`): the same checks plus alias
  sending exactly the written page at both addresses (131,072 bytes), harvests handed out of order (the later batch
  brings both, the earlier gets nothing), and a decommit of half a bound allocation during harvests (no fault, the
  rest goes up). All PASS in both runs, 0 driver lines.
- Native unit tests: `cargo test -p victory-gpu2` (directory, aliases and guards, harvest with a fake OS, last-sent diff,
  ring, staging, harvest hand-over order).
- **Budget line:** `page_copy_mb` and `page_copy_ms` are fed by the harvest (bytes into the ring; card time of the sync
  lists from timestamps). In the harness they read 37.5 MB and 1.26-1.27 ms of card time over 228 harvests (synthetic load, not a frame). **In the game they read 0:**
  nothing binds mirror tiles there yet, and the line does not take harvests (ledger, 2.8). Expected in the game, from 2.2:
  31-54 MB a frame.

### Risks and open questions (for the PM and the sessions after)
- **Same-value rewrites on card-written tiles are invisible to "last sent"** (design, I): if the card changed a value
  and the title then stores the value last sent (a counter reset to 0 each frame, a memset of an append buffer), the diff
  sees no change and the mirror keeps the card's value. Needs a decision before 2.8 calls `card_writes`, or a count of
  4 KiB pages both the title and the card write (2.2: 44-49 % of card-written 64 KiB pages are also CPU-written within ~5 s).
- **Faults on title threads:** guards are re-armed at every harvest (per batch, 17-26 a frame), against the old core's
  3 ms rest after a write fault. A hot view page can fault once per batch. Not measured.
- **The harvest is one serial worker** at the last gate (ledger). The view-memory readback rule adds ~12 MB a frame of
  card → PC copies at the house.
- Barriers: `COPY_SOURCE|COPY_DEST` in one access mask and `AccessBefore=COMMON` after UAV writes were not checked
  under the debug layer. As in 2.1, vkd3d-proton makes every buffer barrier global, so the harness cannot catch a missing
  copy → read barrier.

### Learned
- Session 2.3's line already asks `request_harvest`/`harvested` on the submit thread. It does not take harvests yet, so
  finished harvests are dropped after 4,096 epochs. With the spine merged, 2.3's `allocate_upload` gets the spine's arena.
- The title never gives `AllocateUploadX` memory back: a block allocator leaks. Use a wrapping arena.
- Harness tests passed on the first run before the review found six blocking bugs: hand-over order, the first "last
  sent", concurrent binds, reads during a free, an unsent sync list, readback staging. None of the first tests could fail on
  them. Tests for hand-over order and a decommit during a harvest were added after.

## 16. T2 constants as raw: costs 1.7 ms and changes the picture on capture C; to the PM (2026-11-29)

Session T2 (translator lane). Files: `/mnt/M.2/gta6/victory-lean/t2/` (`HANDOVER.md`, scripts, shader sets, `out/`).
Build `lean-t2` (739e8ba + counters), on the translator of 63aa52f: T1's later forms (sections 12, 14) were not in
the measured sets, and they change `ab5455fc`/`191ecaed`, the two shaders that carry most of the cost. **Exit not met: the PM decides before 2.7 builds on it.**
- **Card (M):** capture C replay, T1's option set, both sets retranslated by the same build: base 44.35/44.29/44.24 ms
  (mean 44.29, range 0.11), raw 46.11/45.84/46.08/45.89 (mean 45.98, range 0.27): **+1.69 ms**, far outside the noise.
  Detailed timing (2 runs each): +1.6 ms over the listed pipelines, of it +0.81 in `ab5455fc` and +0.38 in `191ecaed`
  (T1's two indirect dispatches, sized by `eae3498e`'s output), +0.13 and +0.10 in two other compute shaders, the rest
  small and spread.
- **Picture (M): changed.** Base vs base ~40 dB, raw vs raw ~39-40, raw vs base ~35.5-36.8; the change repeats in the
  same places (~5 % of 16x16 regions, a few patches in the lower half). Same without the barrier edits (no
  `--merge-barriers`/`--one-submit`/`join-lists`: raw vs base 36.2). The descriptors are exact: 0 views refused or cut
  (the 29,784 "nulled" are the capture's own null CBVs). Capture C has no root CBVs (0 in all root signatures).
- **Not the cause (M):** the optimizer treating raw constant loads as pure (off: same picture as raw); barrier merging.
  **A pointer:** reading fixed-offset constants a dword at a time instead of 16 bytes at a time changed the picture
  again (34.9 dB vs base, 36.6 vs raw), though both read the same bytes by construction. So raw-view reads on this stack
  (vkd3d-proton with `VK_EXT_descriptor_heap`, NVIDIA 615.78) do not behave as the 2.1 proofs suggest for these
  programs, in a way not found here (I). The 1.7 ms may partly be the picture change (indirect sizes), not only load cost (I).
- **Mixing base and raw shaders in one replay is not possible on this capture (M):** a second copy of each slot needs
  2× the heap, and heap 163 already has 1,000,000 slots (the host's cap), used up to the last one.
- **What went in** (switch off by default; nothing changes for the old core or a title run): translator
  `set_raw_constants` (rows of 16 bytes on 16 for fixed offsets, dwords for computed ones, root CBVs as root SRVs, refused
  with raw twins; 7 tests), `victory replay --raw-constants` and `--retranslate ... --raw-constants` (bench only),
  `victory-gpu2` `pipeline::root_layout` (root views as root descriptors, no CBVs; 3 tests). Reviewed by a fresh agent:
  no wrong-byte read found in the lowering; root SRVs lose the root CBV's 64 KiB read bound (a new-core design point).
- **For the PM:** T2 as built costs 1.7 ms of the 3 ms card allowance on capture C and does not hold the picture. The
  held fallback (off-spec 16-byte CBVs, 2.1 M) avoids both but rests on vkd3d-proton and the driver. A next T2 step, if
  wanted, is to find why dword and row raw reads differ (a 2.1 harness case with these access shapes) before anything else.
- **PM decision (2026-11-29, after this section): off-spec CBVs, conditional on vkd3d-proton and the driver.** In
  (`victory-gpu2` `constants`): at host device creation a probe makes a CBV at +16 bytes in a table and a root CBV at +16,
  reads rows 0 and 15 of each with a compute shader, and compares; it logs the adapter, the driver version DXGI reports
  and the `d3d12.dll` loaded. Pass: off-spec CBVs, the translator as before (`set_raw_constants(false)`), root CBVs kept
  (`root_layout` takes them). Fail, or `VICTORY_CONSTANTS=raw`: T2's raw views, with a warning. For 2.6: views at the
  title address, size `constants::view_size` (up to 256). For 2.8: root CBVs bound at the title address. What it costs:
  reads past the title's size up to the next 256 bytes see memory there, where the console reads 0 (I: none known).
- **Probe on this stack (M):** headless new-core run `t2-probe2` (build `lean-t2-new`, the app defaulting to the new
  core): "constant buffer views at 16-byte offsets (the probe read right)", no device loss, Xid 0. So this stack takes
  off-spec CBVs. A first probe written as an SM 5.1 shader with a descriptor table (`t2-probe1`) read the root CBV at
  +16 right but the **table** CBV at +16 wrong: views reached through descriptor tables in DXBC shaders are not safe off
  256 here, only heap-picked ones as our translated shaders take them. Anything of ours that reads a title CBV must go
  through the heap.

## 17. The "last sent" blind spot: in-place for pages both write is refuted; to the PM (2026-11-29)

Session "last sent" (short, memory spine follow-up). Question: can pages written by both the title and the card stay as one in-place copy in PC
memory (the old core's `inplace.rs`) instead of being mirrored, to close 2.4's same-value-rewrite risk (section 15)?
**Answer: no, not as proposed (R/I, confirmed by an independent review). Nothing was built in the memory module; the
blind spot stays open and needs a PM decision before 2.8 calls `card_writes`.**

### Size (M, house only; `s29-cen1`, build `lean-s29cen`, old core, headless 300 s, ~20 fps, first minute skipped)
New `VICTORY_CENSUS` fields (`crates/victory-gpu/src/census.rs`, diagnostics only): `both_kp_frame`, `both_kp_win`,
`ever_both_kp`, `ever_both_view_pg`, `ever_both_mb`, `ever_held_mb`.

| 4 KiB pages written by both the title's CPU and the card | House |
|---|---|
| within one frame | ~1,170 a frame (window means 1,050-1,590): **~4.8 MB a frame** |
| distinct within a ~5 s window | ~3,900 (~16 MB); of 6,100 CPU-written and 13,000 card-written 4 KiB pages |
| view memory (64 KiB only: guard faults) | ~80 blocks a window |
| collected since the start (what "move once" would gather) | ~16,700 × 4 KiB + ~146 × 64 KiB = **~78 MB, flat after the first minute** |
| title buffer extents holding at least one such page | **~460 MB** of 1,142 MB of all title buffer extents |

- **Upper bounds (R, found by the review):** the old core's own landing stores of card results go straight into title
  memory (`land.rs`, ~22-27 MB a frame in this run) and the next write-watch asking reports those pages as CPU writes.
  So "both" counts our stores too. 2.2's 44-49 % "both" 64 KiB figure has the same flaw. A tight count needs the census
  to drop pages our own stores touched since the last asking (a lower bound) or the private read trap's title-thread
  faults. Not done: the verdict below does not rest on the size. Also small: `ever_held_mb` tests view blocks with a 4 KiB
  width (slightly low).
- City: no 4 KiB data (needs a PM desk drive). 2.2's 64 KiB counts are ~1.5× the house's (746 against 495 a window) (I).

### Why in-place does not work here (R/I)
1. **Not at page or tile granularity.** Tile mappings into a heap opened on PC memory removed the device on the
   software adapter (`inplace.rs` header). That is untested on vkd3d-proton, and it would be a rebind of tiles bound once
   in any case (section 11, decision 1). So in-place bytes need their own placed buffer (another `MirrorBuffer`). `locate`'s
   contract (one region, one mirror buffer) then makes the unit a **whole directory region**: an allocation, or a whole
   page pool for views. That is at least the ~460 MB above (buffer extents; regions are larger, not measured). View memory
   cannot be in place by title address under Wine at all: a remap leaves the card on the old pages, and pools remap
   117-664 pages a frame (section 10).
2. **The move is not exact and needs a card wait.** A page is recognised at the harvest that sees the title's store, after
   the store. Merging the mirror (card bytes) with title memory (title bytes) needs to know whose byte is whose, which is
   the same blind spot, once per page. Bringing the card's bytes over needs the in-flight lists to finish (a sync point) or
   a card-side copy that would overwrite title stores made in between. Every descriptor, root view and resubmitted list made
   from the old `locate` answer goes stale.
3. **The card has never written PC memory in place on this stack.** Old-core in-place memory gets 0 MB of card results
   (section 10; every old-core log reads "0 written by the card"). UAV writes and atomics into imported host memory would
   need a harness proof first.
4. **Cost.** V2's lever is the opposite move: the card mostly waits on PC memory, and ~1.07 GB of in-place buffers moved to
   the card is worth ~2.9 ms. At ~2.8 ms per GB, ≥ 460 MB of hot, card-written buffers in PC memory is ≥ ~1.3 ms of card
   time (I), against a card budget of ≤ 33 ms that is already expected at 33-34.5.

### Where the blind spot is (R)
- **View memory is already exact:** `must_read_back` reads card results in page pools back after every batch, and the
  landing sets "last sent" to them (`landed_bytes`), so a later store of the old value differs and goes up. Fixed readback
  entries likewise.
- **Open: card-written, write-watched private memory that is not on the readback list.** It is latent until 2.8 calls
  `card_writes`.

### Proof (M)
- Harness `same_value_rewrite` (`crates/victory-proof/src/proofs/spine.rs`): the card writes a counter, a 1 KiB run and a
  lone dword into a card-written tile, and the title stores back exactly what it held. **`s29-spine1`: FAIL, 8 of 8 rounds
  read the card's bytes (258 dwords each), as expected on today's spine**; every other spine check PASS, 0 driver lines.
  The case stays in the suite as the bug's test: a FAIL there alone is not a regression. Native `harvest.rs`
  `a_same_value_rewrite_reaches_the_mirror` is the same, `#[ignore]` while open.

### For the PM (options, none built)
- (a) **Read back card-written watched tiles after each batch, as views already are.** Exact by the existing landing
  mechanism. About +7 MB a frame card → PC at the house (19 − 12 MB, section 10) (I). It brings the views' landing race
  (a title store during the batch is overwritten), and it is copy-back outside the readback list, so it is the PM's call
  under mandate item 1.
- (b) **Send card-written tiles' dirty 4 KiB parts whole (no diff).** Then a same-value store is exact, but a page that
  both write in one batch loses the card's bytes (2.4's mixed page).
- (c) Leave it open and add a tight census first (above) if the size matters to the choice.
- The memory module's outward functions are unchanged by this session (2.5, 2.6).

### PM decision (2026-11-29): (a), built (R; `crates/victory-gpu2/src/memory/`)
- **Every range the card writes is read back after its batch**, private memory and page pools alike:
  `must_read_back` is true for any range of title memory the spine knows. These are readback-list entries, so the mandate
  counter "copy-back outside the readback list" stays 0. The view-memory row of the ledger is gone: reading views back is
  now the design, not a stand-in.
- **New readback kind `Written`:** `readback::written(address, len) -> ReadbackIndex`, per range (within one region) at
  translation, beside `card_writes`. Its staging is made at the first `Card::record_readback` (now for fixed and written
  entries) and lives with the entry. Readback staging 32 → 256 MiB; a full staging is logged as an error. Card-side copies
  do this themselves: `CopyRoute::Card(index)`, read back right after the copy.
- **The landing stores exactly the bytes the card changed** (`Spine::land`, replaces `landed_bytes`). Each card tile
  keeps an undo log of what harvests changed in "last sent", stamped with the harvest epoch. A landing gets
  `Harvest::through` of its batch's own take (every harvest up to it ran before the batch), rebuilds "last sent" as it was
  then, and stores only bytes where the card's result differs from it. "Last sent" takes them under the same lock.
  - Bytes a later harvest sent (a title store during the batch, harvested for the next batch before this landing) are
    left alone everywhere. If the card wrote the same byte, that is a race and the title's store wins in title memory,
    "last sent" and the mirror alike.
  - A title store during the batch to bytes the card did not change is kept.
  - A later title store of the old value differs and goes up. That is the fix.
  - Entries go once a later landing or `memory::landed` passes their epoch, or when the tile's "last sent" is dropped
    (remap, free).
  - A sync list that could not be recorded (`put_back`) undoes its own changes to "last sent" from the log, so the next
    harvest resends exactly those bytes, not the tile whole.
  - Landings into memory the spine no longer knows (freed) store nothing.
  - Limit (ledger): a tile with no "last sent", or one a later harvest sent whole (a remap), lands whole. "Last sent" is
    left as it is, so the next harvest brings the card's bytes back to the mirror, but a title store made during the
    batch to other bytes of that chunk is lost. A remap during an in-flight batch still lands at the address (as before).
- **Harvest runs are exact bytes now** (no joining of gaps under 64 bytes, no 4-byte steps). A sent byte the title had not
  changed could overwrite a card result in the mirror that had not landed yet. There are more, shorter sync copies;
  watch `copies` on the `memory:` line.
- **For 2.8 (protocol; the module cannot enforce it):**
  - For each range a list writes: `card_writes`; if `must_read_back`, `readback::written` (split per region), then
    `card.record_readback(list, idx)` at the end of the list. `CopyRoute::Card(idx)` comes with its entry already
    recorded (right after the copy).
  - Takes and sends on one thread, in the same order. Keep the take's `through` with the batch.
  - At the landing, after the host fence, in send order: `memory::landed(take epoch)` first (the ring), then
    `readback::land(idx, through)` for each of the batch's entries **in the order they were recorded** (a copy
    destination's entry captures the mirror mid-list, a written entry at the list's end).
  - `readback::release(idx)` **only after the last batch that used the entry has landed**, not when the title resets
    the list (titles reset right after `ExecuteCommandLists`). Otherwise another entry reuses the staging under the card's
    copy. Count submissions per entry.
- **Cost to watch:** exact byte runs mean more, smaller sync copies (a tile of counters each changing one byte is
  thousands of copies). If the `memory:` line's `copies` shows it, join gaps again for tiles with no batch in flight (a
  per-tile epoch of the last batch that wrote it).
- **Cost (I, to measure when 2.8 wires it):** ~19 MB a frame of card results at the house (section 10), ~7 MB of it new
  (private memory). Readback copies whole written ranges, so a large UAV that a shader writes sparsely costs its full
  size. `ReadbackBytes` counts what is copied back. If the speed check shows it, narrow the ranges (2.8), not the rule.
- Outward changes:
  - `ReadbackKind::Written`, `readback::written`.
  - `readback::land(index, after)`, `Harvest::through`.
  - `CopyRoute::Card(ReadbackIndex)`.
  - `must_read_back`'s answer (true for all known memory).
  - Everything else is unchanged.
- **Reviewed twice by fresh agents.**
  - First version: the landing-after-a-later-harvest loss (also found here), copy destinations without entries, and 4-byte
    steps. All fixed.
  - Second: nothing blocking under the stated assumptions. It found the whole/no-"last sent" mirror disagreement and
    `put_back`'s whole resend (fixed as above), landings into freed memory (skipped now), the staging check after a
    recorded copy (staging is taken first now), and the protocol points listed for 2.8.
- **Evidence:**
  - Native tests pass: same-value rewrite (no longer ignored), title store kept across a landing, landing after a later
    harvest, a byte both wrote, undo entries let go, whole-resend limit, exact byte runs.
  - Harness `same_value_rewrite` goes through a written entry and the landing. In odd rounds a harvest runs between the
    batch and its landing. It checks the card's results in title memory and the title's stores kept.
  - `s29-spine2` (first version), `s29-spine3` (undo log) and `s29-spine4` (final): all PASS, 0 driver lines; page copies unchanged (37.65 MB,
    1.30-1.34 ms over ~250 harvests).

## 18. Session 2.5: resources and textures (2026-11-29)

### Exit evidence (M)
- **Harness** (`scripts/p2/selftest.sh <run> --only textures`, `crates/victory-proof/src/proofs/textures.rs`, synthetic
  textures, real stack), run `s25-tex2` on build `lean-s25b` (2e5ce59): **PASS**, 0 driver lines.
  - *A title-filled texture sampled:* RGBA8 256x256, 9 levels, 2 slices, the console's 4 KiB S layout, in
    write-watched memory: made on first ask (`texture::at`), all 18 subresources uploaded at the next harvest, then
    **sampled by a compute shader** (point sampling at texel centres, a distinct pattern per level and slice): 18 of 18
    right. A harvest with nothing written uploads 0. A CPU write into level 0 of slice 1 uploads 2 subresources (it and
    the neighbour sharing its first 64 KiB tile, 327,680 bytes), and all 18 sample right after.
  - The same through a section view (view guards instead of write watching): uploaded, rewritten through the view,
    uploaded again (1), sampled right both times.
  - *A render target round trip:* made at its resource's creation with its clear value and state; two lists recorded
    alike, stitched by the state model (none for the first, shader resource → target for the second); read back blue
    (4,096 of 4,096). A bench preload read back (4,096 of 4,096); `card_texture_stats` right.
  - Twin: a D32 depth texture with unordered access is made typeless depth without unordered access, with an R32
    typeless colour twin with unordered access. Room: textures nothing holds are let go and stop being tracked
    (14 tracked tiles → 1), a held one stays, one asked for again is made anew.
- Spine regression, `s25-spine2` (same build): PASS, 0 driver lines, 37.5 MB / 1.29 ms over 228 harvests as in 2.4.
- Native tests: `cargo test -p victory-gpu2` 87 pass (descriptions, spans, state model and stitch, tracked tiles).
- **Texture card memory against the old core's on the same house run:** not measured (the plan allows a ledger entry
  until 2.9). `texture_card_mb` is on the budget line (below for the house boot).
- **House boot on the new core** (build `lean-s25d-new`: 5b8692c plus the run-only "app default core-new" commit, never
  merged), two headless runs of 150 s, `20261129-233437-s25d-new-house1` and `20261129-233820-s25d-new-house2`: both ran
  to the end at **29.8 and 29.1 fps** (4,351 and 4,254 frames by t 146 s), no PresentX wait over 2 s, `stuck_waits` 0,
  `missing_calls` 0, every invariant 0, Xid 0. `texture_card_mb` 3,621.5 at the end of both (host copies of the
  textures the card writes; lists draw nothing yet, so presents copy an undrawn back buffer). RSS max 7.4-7.5 GB, VRAM
  max 5.4-5.5 GB. **Submit thread 1.28-1.31 ms a frame at the end (max 3.5-4.4 ms on a line), against 0.27-0.29 in 2.3
  and the < 1 ms target.** Not tuned (mandate item 5). Not measured where it goes. The new work on that thread is the
  present's copy of the scene texture (2.3 cleared to black) and the harvest asks; for speed check 1.

### What was built (R)
- `resource.rs`: heaps and resources moved here from the stand-in (committed, placed, at an address; the device slots
  25-29, 38, 76, 108, 127, 133). Textures the card writes (render target, depth, unordered access) get their host copy
  at creation; buffers ask the bind worker for their mirror tiles (`memory::bind_soon`). `describe` answers.
  `resource::make` creates as the title's device would, for the harness and bench.
- `texture/`: **one host texture per (title address, description)** (filler words left out), whoever asks (a resource,
  or a view placed in memory: `texture::at` is what 2.6 calls when it makes a view; `of_resource` for lists). A filled
  texture is made on first ask, and its memory from its first shown level is **tracked** by the spine. The harvest
  hands the dirty runs of tracked tiles to the upload trigger, which re-detiles only the subresources in dirty tiles
  into its own 128 MiB ring and records one copy list per harvest, sent before the batch. Upload lists hold their
  textures until they land. Room: a fixed 7 GiB (ledger), idle filled textures nothing holds go after 10 s.
  `desc.rs` (pure): host descriptions (stand-in target formats asked of the host once per format, typeless depth and
  sRGB as the old core), twins, state legalisation, subresource spans. `state.rs` (pure): per-list entry and exit states
  from the title's barriers and the stitch at submission (2.8 wires it in).
- `memory/`: tracked tiles (harvest steps 1-3 look at bound *or* tracked tiles; only bound ones are copied); counted per
  mirror tile, with a token per ask. `Card::bind_many`: many ranges in one `UpdateTileMappings` call per card heap,
  from the bind worker.
- `bench.rs`: `preload_texture`, `read_texture`, `card_texture_stats` work (own queue, run to completion).
- `host.rs`: presents copy the scene's host texture when it has the swap chain's shape, else stay black (ledger).
- Budget line: `texture_upload_mb` (per frame) and `texture_card_mb` (now) at the end.

### Found and fixed (M; older than 2.5)
- **Write watching past an allocation's end.** A region holds whole 64 KiB tiles, a title allocation need not. One
  `GetWriteWatch` for a range that runs past the allocation fails, and the harvest then took the whole range dirty at
  **every** harvest (first harness run `s25-tex1`: 18 subresources uploaded with nothing written). Each committed piece
  is now asked alone (`memory/win.rs`). In the game this would have resent the tail tiles of every such buffer at every
  batch once binds are live (2.8).
- **The line slept through finished harvests.** An entry at its harvest gate does not poll, and nothing woke the
  submit thread when the harvest finished: it waited for the next title call. The new core's house boot ran at one frame
  in ~3 s with every 2.5 path switched off (`VICTORY_S25_OFF=textures,present`, run `s25c-off-both`), against 30 fps for
  2.3's build on the same day (`s25c-s23-control`). 2.4 never booted the game on the new core. The harvest worker now wakes
  the line (`memory::worker`).
- `victory-hle` did not build with `core-new` alone (2.4's read-trap opener named the old core ungated); fixed the same way on `main` meanwhile by another session (9d8832d).
- Review by a fresh agent (before the second harness run): textures let go while an upload list was in flight,
  tracked counts keyed by title tile but bits by mirror tile, the state model losing entries for "all subresources"
  after one subresource, a race shrinking the tracked range, binds not forced after a heap failure, an oversized
  subresource retried for ever, a bench index wrong for full mip chains, and three harness checks that could not fail.
  All fixed before `s25-tex2`, except the line's `landed` waiting behind a detile (`UPLOADS` lock held while detiling),
  left for the speed check.

### Learned
- Placed and committed textures the card writes: 3.6 GB of host textures at the house within ~85 s of boot on this
  build (`texture_card_mb`, run `s25b-new-house2`), 1.4 GB of it in the first 2 s. The old core made them at first use
  (1.7 GB of render-target textures at the house, section 7). 2.9's comparison should look at this first: making at
  creation may cost card memory the old core never spent.
- The host refuses render target / typed UAV for B5G5R5A1 (86) and B4G4R4A4 (115): the stand-ins are used (logged once).
- `GetWriteWatch` and harness sizes: harness allocations of whole tiles hide range-end bugs. The texture proof uses odd sizes.
- Bench and harness texture access run on a queue of their own (`texture::run`), never the game's line.

## 19. Session 2.6: descriptor heaps (2026-11-30). Exit not met in full; one design question to the PM

### What was built (R; `crates/victory-gpu2/src/descriptor/`)
- `record.rs`: the old core's records byte for byte (views 32 bytes, samplers 16, targets 128; tag + two words; constant
  and placed views carry their address). The title copies them as bytes and the capture player decodes them, so the
  encoding is outward. A record's 64-bit key is what a host slot was made from (0: no view).
- `heap.rs`: title heaps (placed in title memory, recognised by size as before) and the view methods. A method writes
  the record, binds the memory the view shows into the mirror (so the harvest that carries the slot carries the
  memory), and marks the slot. **No host descriptor is made on the title's thread or the submit thread** (title thread
  264-286 ns a view call, harness).
- `sync.rs` + `pool.rs`: the diff worker, a harvest subscriber. Per harvest: records in the heap's dirty tiles whose key
  differs from their slot's are made (compare and make in one pass of a pool of 8 threads), then the API-marked slots.
  The harvest is the last gate, so a batch never goes before its slots. `synced()` is that point.
- `host.rs`: one host heap per title heap shaders read, same order, every slot null at the start, view indices clamped
  to the null slot at the end (the translator is told at device creation). **No dynamic slots.** Strides table
  (`SLOT_STRIDES`) per slot. Objects kept per slot (texture slots hold 2.5's `Arc<HostTexture>`).
- `plan.rs` + `make.rs` + `fast.rs`: buffer and constant views are views of the **mirror at the title's own address**
  (no per-view copy). Structured views are made raw. Constant buffer views follow the PM's decision (`constants.rs`:
  off-spec 16-byte CBVs where the probe passes, T2 raw views otherwise). Descriptors come through a cache keyed by the
  final host description, and records seen before through a cache keyed by record key (one descriptor copy).
- `texture.rs`: texture views on 2.5's host copies (`texture::at`, `texture::of_resource`).
- Memory spine fix (found here, fixed the same way by 2.5 on main): a bound run reaching past its allocation's end
  made `GetWriteWatch` fail, and the whole run went up at every harvest (the 32 MB heap, 489 tiles, every harvest).

### Exit evidence (M)
Harness `scripts/p2/selftest.sh <run> --only heaps` (`crates/victory-proof/src/proofs/heaps.rs`): a 1,000,000-slot heap
in write-watched synthetic title memory, the real harvest, translated console programs reading through the host heap.
Runs `s26-heaps1`-`9`. Correctness, every run since `s26-heaps5`, 0 kernel lines: API views (raw views off 16 read
right with dword loads), byte-copied records found and made, a record copied over again, API write over a byte copy in
one batch (API wins), data over a record (slot null), off-spec CBVs and T2 raw views at 16-byte offsets, strides, and
all 14,000 slots of the last speed frame made from the record they hold.

**Speed, "14 k byte-copied slots a frame synced in < 1 ms" (`s26-heaps8`, `s26-heaps9`):**

| Shape (copies clustered as the title's: the old core's counter over 164 k lines of past runs, a median of 250 changed heap tiles a frame, p90 427, p99 619) | Sync ms a frame |
|---|---|
| 14 k in 250 tiles, 1 harvest a frame | **0.77-0.83 (met)** |
| 14 k in 250 tiles, 20 harvests a frame | 1.24-1.45 (not met) |
| 14 k in 620 tiles (p99), 20 harvests a frame | 1.26-1.77 (not met) |
| worst case, 14 k spread over the whole heap, 1 / 20 harvests | 0.85-1.13 / 3.5-6.4 (not met) |
| title-like, + 8.8 k CBVs, 17.8 k placed views, 7.5 k copies by API, 20 harvests | 9.6-12.2 |

Where it goes: making a slot costs about 0.4 us of thread time (a cached descriptor copy); comparing about 2 ns per
record looked at. All of it runs on the harvest worker and the pool, never the submit thread.

**Live, headless house, 150 s each (`s26-new-house3` with 2.6, `s26-ctl-house1` = main without 2.6):** both ran to the
end, no device loss, Xid 0, no stall, `missing_calls 0`, all invariants 0.

| | with 2.6 | main |
|---|---|---|
| Frames, p50 frame | 3,152, 40 ms (~22 fps at the end) | 3,874, 33 ms (~30 fps) |
| heap_sync_ms a frame (steady) | 2.5-4.6 (syncs ~245 a frame, ~500 slots by API a frame) | 0 |
| texture_card_mb, VRAM max | 7,516 (plateau), 8,946 MB | 3,622, 5,384 MB |
| victory-harvest CPU | 106 s | 50 s |

- Slots made a frame in the house (steady): structured views ~250 (all raw, all off their stride: right), buffers ~90,
  textures ~160, raw views off 16: **0**, constants: 0 by API after boot. Byte copies: 0, because in the game the
  heap is not bound (no card side until 2.8), so they are not seen yet.
- The title's view heap has **1,245,184 slots**; the host's holds 1,000,000 (NVIDIA's cap), so slots from 999,999 on
  read null. The old core had the same cap and saw slots up to ~720,000 used.

### For the PM
**Decided (PM, 2026-11-30): merged with texture views off** (texture slots null views; `VICTORY_TEXTURE_VIEWS=1` turns
them on) until the texture-view policy below is chosen.
Live check of the merged state (`s26-new-house4`, headless house 150 s, M): 3,885 frames, p50 33 ms, ~30 fps at the end,
textures 3,622 MB, VRAM max 5,416 MB, victory-harvest 48 s: the same as main (`s26-ctl-house1`). Descriptor sync
0.42-0.44 ms a frame (1.7-1.8 us a sync, ~246 syncs and ~515 slots by API a frame), no stall, Xid 0, invariants 0.

1. **Texture views make every texture's host copy (design question, plan risk 3).** A texture view asks 2.5 for the
   host copy and the slot holds it, so 2.5 cannot let it go: house textures 7.5 GB against 3.6 GB, the harvest
   tracking all of them (its CPU doubled). This is most of the 30 → 22 fps gap. The old core avoided it by making
   texture slots only when a draw or a pass read them (per-draw machinery the mandate forbids). Options: (a) slots of
   textures 2.8's lists have not named stay null until a list names them, at the cost of index-picked textures; (b)
   2.5 may let go of a texture a slot holds, and the slot goes null until the next ask; (c) keep it, and let 2.11's
   room policy decide. Until decided, the city would fill the room with textures nothing reads.
2. **The exit is met for one harvest a frame, not for the line's harvest rate.** The line asks ~245 harvests a frame
   in the house (6 at boot); the sync's fixed cost per harvest and the compare across harvests put the clustered
   shape at 1.2-1.8 ms. Next step if wanted: dirty pages at 4 KiB from the spine (it knows them; `PageRun` hands
   64 KiB tiles), and fewer harvests a frame (a line question for 2.8).
3. Raw views off 16 bytes (wrong for 8/16-byte loads): **0 in the house**. The translator change can wait for a count
   in the city.

### Learned
- The old core's descriptor line holds the title's real heap shape: changed tiles and records a frame (`descriptor
  records the title copied into its heap as bytes`, in every old run.out). Use it to shape synthetic tests: uniform
  scatter was 16-28 times the title's tile count.
- A thread pool woken per harvest costs ~30 us under Wine. At hundreds of harvests a frame, every per-harvest walk or
  wake shows (a walk of a million-slot set was 10-16 us).
- Keep the run-only "app default core-new" commit in its own worktree (`/mnt/M.2/gta6/victory-lean/s26/run-tree`), and
  run a control on main beside every new-core run: the first two runs here stalled on a main bug (fixed by 2.5,
  `1464694`), not on 2.6.

## 20. Session 2.7: pipelines (2026-11-30)

### Exit evidence (M)
- **The pipelines of `house8` create on the new core.** `scripts/p1/tplay.sh` with the new core (build `lean-s27-new3`,
  05ae6ff + the run-only "app default core-new" commit, own state folder `TPLAY_STATE=/mnt/M.2/gta6/victory-lean/s27/state3`
  seeded with the old core's translations and early list, no library), run `s27-h8-c1`: rc 0, no loss. **84,242 title
  pipelines created; 3,599 host pipelines made** (3,588 started at creation from the early list, the rest at first bind;
  2,222 first binds in the frame), **0 refused by the host**, 2 refused because their shader does not translate (a
  translator limit: "no wave32 lowering for this wave64 program"), 1,005 left out (the ray-tracing resolve and ray
  activation shaders, as on the old core). Drained in 104 s at the play's end, library 602 KB.
- **The library saves and reloads.** Second play on the same folder (`s27-h8-c2`): **3,599 loaded, 0 compiled.**
  Harness proof `scripts/p2/selftest.sh <run> --only pipelines` with `PROOF_PIPELINE_CACHE`: `s27-pipe1/2` and
  `s27-pipe5/6` PASS, 0 driver lines; the first run of a folder compiles and saves, the second loads (0 compiled).
- **The test-only constructor works on the real stack.** `pipeline::from_native` made the constants probe's console
  program into a host pipeline under the new core's root layout; run with the probe's data (CBV at +16 in a table,
  root CBV at +16) it stored the right rows; a second pipeline shared the root signature object.
- House boot on the new core, headless 150 s (`20261130-005555-s27-new3-house1`): ran to the end, ~30 fps, Xid 0,
  `missing_calls` 0, `stuck_waits` 0, every invariant 0; 0 host refusals, 3,013 first binds, 1,913 made / 2,057 loaded.
- Native tests: `cargo test -p victory-gpu2` 120 pass.

### What was built (R)
- Forked `pipeline.rs`, `pipeline/{host,make,library,known}.rs`, `shader_cache.rs` (~90 % kept); `draw::TablePlan`
  moved to `pipeline/tables.rs` (without `needs_snapshot`: no per-draw tables).
- Root signatures from `root_layout` for the constants path decided at device creation: user data as root constants,
  root CBVs on the off-spec path, the title's root SRVs/UAVs as **root descriptors** (the old core's one-view tables are
  gone: no host object per draw; ledger row for the PM), static samplers, heaps indexed directly. One host root
  signature per distinct blob.
- Host pipelines are queued **at first bind from the recorder** (`list/record.rs` `set_pipeline`, reset, list
  creation: one queue push, no wait) or at creation from the early list, and made on workers. List translation (2.8)
  asks `pipeline::info` (waits within the frame's budget: translation workers only, never the submit thread). For 2.8:
  take `pipeline::hold(this)` at record time, not the address afterwards (the title may release a pipeline once its
  list is recorded).
- Before any translation (`settle_translator`): the host is made (constants decided), the translator is told the
  host's waves, and 2.6's view-heap null slot is set.
- `from_native` (harness), `constants::run_probe_as`, proof `pipelines`; tplay saves the new core's library at the
  play's end after draining the workers (the watchdog stands down for it); `TPLAY_STATE` in `tplay.sh`.
- Unknown pipeline slots 0x1c8/0x218 log the description's 16 words (when readable).

### Found and fixed (M)
- **The new core never told the translator the host's wave width** (the old core did at host creation). Wave64 compute
  programs were translated asking for waves of 64; NVIDIA runs 32 only, so the host refused 197 pipelines
  (`d3d12_device_validate_shader_meta: Required WaveSize range [64, 64]`, seen with `VKD3D_DEBUG=warn`). Now told at
  host device creation, before the constants probe translates.
- A shader translated before the constants decision kept the wrong translation for the run (fresh review): translation
  now settles the translator first.
- tplay "stalls" on the new core were the end-of-play drain under the player's 120 s no-call watchdog.
- Four compute pipelines of the house never finish compiling on this driver (old core: "given up on" for the same four,
  run `s29-cen1`); each holds a worker for the rest of the run. The drain now gives up on them past the give-up time
  instead of waiting 40 s for progress.
  Warm play with it (`s27-h8-c4`, build `lean-s27-new5`): 3,599 loaded, 0 compiled, 0 waiting, 140 s wall; the drain
  still takes 58 s on a warm library (not looked into; the player only).

### Learned
- A host refusal that returns at once (no compile) is vkd3d-proton's validation: run with `VKD3D_DEBUG=warn` and read
  its `err:` line before guessing at root signatures.
- Translations are kept in memory for the run and on disk by `host_settings`; anything that changes what the
  translator is told (waves, constants, view limit) must happen before the first translation, not just before the key.

## 21. Session 2.8: lists and first frame (2026-11-30, overnight, unattended). Exit NOT met; speed check 1 not run

**In short.** The wiring is in and works: the mirror is live in the game, harvests are taken and sent, and the harvest
rate is down from ~245 to ~25 a frame. Lists are translated onto host lists, and the title's own picture reaches the
screen: its account-picker screen. But from the house load, translation overloads the card side and the line stalls
within 50-150 s. So translation is merged **off by default** (`VICTORY_TRANSLATE=1` turns it on). Texture views stay
off (their exit is not met). Speed check 1 needs a first frame with the line healthy, so it was not run. The old core's
half was run (below), and the new core's budget figures before the stall are reported, but not as the official result.

### Runs (M; headless house, `lean-house`, run names under `/mnt/M.2/gta6/victory-linux/runs/`)
- **Old core on main a81ab47** (`lean-s28-main`, 300 s): `s28-sc1-old1` / `old2`.
  - Frame median 46.8 / 45.8 ms (p90 63.9 / 66.5).
  - Submit thread worked 44.8 / 42.5 ms a frame (CPU 29.5 / 28.7).
  - Title waited at presents 8.7 / 8.0 ms.
  - ~40 MB up and ~12.5 MB copied back a frame. VRAM max 11.0 / 10.9 GB. Xid 0.
  - Texture memory at the house (`s29-cen1`): written 1.9 + filled 3.2 = **5.1 GB**.
- **Wiring only, before translation** (`s28b`, `s28c`, `s28d`): from boot, every harvest sent ~2,960 whole tiles (a
  194 MB **mapped** range that write watching cannot see: `GetWriteWatch` fails on section views), 4-6 GB a frame, ~3 fps.
  - Fixed: such ranges leave their view tiles to the guards (`fb288da`, with a test that fails without it).
  - After the fix (`s28d-new-house1`): page copies ~48 MB a frame, against 2.2's estimate of 31-54 MB.
  - Harvests 2 a frame at boot, ~25 in the scene. ~28-30 fps (no draws). Invariants 0, stuck 0, Xid 0.
- **Descriptor sync with the heap mirrored** (`s28d`): 75-100k byte-copied slots made a frame (of 265-320k looked
  at), at 12-17 ms a frame of wall time on the harvest gate.
  - The old core counts ~60k new records a frame at 17 ms. So 2.6's 14k-slot exit case undercounts the title ~5x.
  - Raw views off 16 bytes are now seen: ~500-860 a frame (2.6 counted 0, because byte copies were not seen then).
  - Issue #7, comment 84.
- **Translation on** (`s28e`, `s28e-root1`, `s28g`, `s28i`, `s28j`):
  - Frames 128-150 show the title's **account picker** (its own text). Frames 750-900 show untextured geometry.
    Texture views are off.
  - From the house load (~45-50 s): readback 135-510 MB a frame, and sync copies 0.5-1.6 M a frame.
  - Xid 109 twice in `root1`.
  - The line stalls. In `s28j` the harvest stood at stage 3, recording a sync list of hundreds of thousands of
    `CopyBufferRegion`s (vkd3d-proton puts a barrier between copy writes into the mirror: section 11). Stuck_waits
    6-7. In two runs the title's watchdog then crashed it.
  - Issue #8.
- **Bench** (`scripts/p1/tbench.sh` house8, player `lean-s28e-player`, `TPLAY_STATE=s28/state`, against
  `p1/m3/last8`): play PASS (two presents, 0 card losses). reference.presents and last.presents FAIL (15.7 / 4.6 dB).
  - Present 1 looks like the preloaded start picture.
  - Present 2 is black: the known shape mismatch (ledger, 2.10).
  - It cannot judge the picture yet. ~10 minutes of the 2 h bench cap used.
- **Texture views** (`s28f-views-on/off`, pre-translation build, 180 s).
  - On: 7.1-7.5 GB of textures (filled 3.65 + written 3.45, over a 5,000 MB budget), VRAM 11.95 GB, heavy churn.
  - Off: 3.6 GB. p50 33 ms both ways (no draws).
  - **Exit not met: default stays off.** The gap is the written textures made at creation: 3.45 GB against the old
    core's 1.9 GB (2.5's finding). The filled working set (~3.65 GB) is the old core's size.

### Why translation overloads (R/I), and the options for the PM
1. **Sync copies.** About 10.5k mirror tiles are card-written, and the title rewrites many of them each frame.
   - Exact byte runs against "last sent" (section 17) give thousands of runs a tile, and one `CopyBufferRegion` each.
     vkd3d-proton serialises them with a barrier between copy writes into the mirror.
   - Joining gaps is only safe for tiles with no write in flight. Per-frame recordings keep most tiles in flight.
   - Options: (a) one scatter pass a harvest (a compute shader copies the runs from the ring: one dispatch). This is
     card work of ours, so it counts against the 3 ms budget. (b) Coarser "last sent" units with a CPU merge at landing.
2. **Readback volume.** Written ranges are whole views: UAVs reached through tables, and root UAVs to their region's
   end, capped. They come to ~2.7 MB a range and tens of GB per 10 s, even read back once per harvest. The old core
   copies back ~12.5 MB a frame.
   - Options: (a) narrower ranges from the shaders' own bounds (the translator knows which views a program writes, not
     how far). (b) Readback only for the readback list's known kinds plus a card-side compare of "last sent". The
     compare is a find pass, so it needs the PM under mandate item 1.
3. **Descriptor sync volume** (75-100k slots a frame), above.

### What was done with every "Carried into 2.8" item and every ledger row naming 2.8
- **`card::init` at host device creation: done** (`host.rs`; room `VICTORY_MIRROR_ROOM_MB`, default 4096). Row removed.
- **Mirror tiles bound from the bind worker, before the gate: done.** Resources bind through `bind_soon`; translation
  calls `make_resident` on its worker; nothing is bound on the submit thread.
- **The heap bound into the mirror: done.** Row removed. The cost is above.
- **The line takes harvests and sends their card work before each piece: done.** Take order is send order.
- **Landing calls `memory::landed`, then `readback::land`: done.** Readbacks are now `ReadbackOnce`, landed before
  `Harvested` (through = H-1).
- **`put_back`: done.** It was already in `harvest_now`. Lost readbacks now resend their tiles whole (`memory::resend`).
- **RETIRED until landing: done.** Held until the host value sent at retirement has landed. Row removed.
- **Cut the harvest rate: done.** One harvest per submission, plus a fresh one only when a title-visible gate was seen
  met after the asking. ~25 a frame against ~245.
  - heap_sync_ms is not under 1 ms (12-17 ms), for the volume reason above. The heaps proof's speed cases were not
    rerun: they are synthetic, and the live number answers the question.
  - 4 KiB dirty pages from the spine: not done, because the volume is in slots, not pages.
- **B (translation): done, behind a switch.** Covered: draw state, pipelines held at record time (a pipeline that
  never arrives is skipped and counted), root constants, tables, root views at mirror addresses, vertex/index views,
  targets from a view cache (0 per draw), clears, copies, title barriers, value-wait cuts, queries (landing values as
  before), `settle_translator`, and the thread count (`VICTORY_TRANSLATE_THREADS`).
  - **Barriers.** The resting convention is used instead of state.rs's stitch (taken overnight, for the PM to confirm;
    ledger row).
  - **Depth/colour twins kept alike: not done.** With views off no shader writes a twin. Row moved to 2.9.
  - **Rectangle lists: done for direct draws.** They are expanded at translation, refused loudly where the card wrote
    the vertices, and indexed ones are left out. Row narrowed to 2.9.
  - **The resubmitted list.** It is translated once and sent every time, with its value writes re-armed (landings
    cloned per submission). It loses draws whose pipeline was not made at translation (ledger, 2.9).
  - **`card_writes` and the readback protocol: done**, with checks in `translate/checks.rs` that each fail once on an
    injected violation. Rule 4b is fixed for written ranges, since entries now belong to a harvest; card-route copies
    still share staging (detected, ledger).
  - **One protocol point is open** (ledger): a batch's fence and value landings are not held for its readback, so the
    title can read card results one batch late.
  - **Bench hooks.** `take_presents` reads presents back: done, row removed. The player's raw pools told as pools: not
    done, row moved to 2.9.
- **C (texture views): done and reviewed three times.** Slots hold no texture; idle filled textures go least recently
  used under `VICTORY_TEXTURE_BUDGET_MB` (default 5000, written counted); evicted slots are nulled on the harvest worker
  and remade when asked; `VICTORY_TEXTURE_VIEWS` is kept. **Default not flipped** (exit not met, above).
- **Rules carried over.**
  - Constants: off-spec CBVs are used where the probe passes ("constants cbv" on every line).
  - Views off 16 bytes: counted, ~500-860 a frame now (PM ruling open).
  - Card-side copies: barriers both ways (2.4's `before_copy`/`after_copy`).
  - Copies into memory no mirror covers stay CPU copies (`CopyRoute::Cpu`).
  - The harvest is the last gate.
- **Measure at speed check 1:** not run as such (exit D not met). Old-core half done; new-core figures above,
  pre-stall.
- **Process.** A fresh-eyes review ran before the first game run and before each merge step. Ten review rounds found
  real bugs every time, including a line ordering bug: a fence wait met by order did not tie its queue's later signal,
  and the line test caught it 2 times in 5.

### Also found and fixed (M/R)
- A harvest with the ring full slept 1 ms per tile that did not fit: at a scene load one harvest took minutes (stage 2).
- The submit thread could miss a wakeup (now a flag, with idle waits bounded at 20 ms).
- The new core had no frame capture: `VICTORY_CAPTURE` (diagnostics builds) now saves presents through the present
  hook. Every present then waits for the card, so it is for picture runs only.
- `tbench.sh` takes `TPLAY_STATE`, like `tplay.sh`.
- gamelab sets `VICTORY_CAPTURE` for every diag run, so on the new core every diag run's presents wait for the card
  (frame p50 47 ms, submit 17.5 ms in `s28m-new-house1`): take speed figures from release builds only.
- Gap joining broke the spine proof's mixed page (`s28-spine1`: 256 bytes of the card's result overwritten), because "in
  flight" knows only translation's writes. Joining is now opt-in (`VICTORY_SYNC_JOIN=1`), so card tiles always send
  exact runs, as in 2.4.

### Decisions taken overnight, for the PM to confirm
- Translation and texture views both off by default.
- The resting-state convention for textures between lists.
- Root views bound to their region's end, capped at 16 MB (`VICTORY_ROOT_VIEW_MB`).
- A root UAV's written range is capped at 1 MB (`VICTORY_ROOT_WRITE_MB`).
- Readback once per harvest, so card results land one batch later.
- The texture budget is 5,000 MB in total, with a 120 s idle time.
- The mirror room is 4 GiB.
- The player's present read-back waits for the card.

## 22. Session 2.8b: memory consistency redesign (2026-11-30). Design chosen before building

Maps of the code and the 2.8 logs, the seven designs, their attacks and the judges' verdicts are under
`/mnt/M.2/gta6/victory-lean/s28b/` (`maps/`, `designs/`, `FACTS.md`). Nothing here is measured by this session yet.

### What the maps changed about section 21 (R/M, from 2.8's own logs and vkd3d-proton's source)
- **Runs per diffed tile are ~90-165, not thousands**, ~9 bytes each; the whole diff payload is ~5 MB a frame. The cost
  of 0.5-1.6 M copies is the call count (one `vkCmdCopyBuffer2` each, never batched) on the harvest worker. vkd3d-proton
  barriers come about once a tile, not once a copy.
- **~200 card tiles a harvest arrive forced** (diffed whole), not write-watched. Source unknown: with translation off it
  is ~1. `bind_many` forces every range it is given, bound or not (`memory/card.rs`), which is a candidate, not a finding.
- **The 14.6 ms of page copies with translation off is the ring's place.** Game runs set `no_upload_hvv` (the ring is
  in PC memory, 3.4 GB/s); the selftest does not (37.5 MB in 1.26 ms).
- **Declared written ranges are one bool per shader stage**: if a program stores anything, every table UAV whole and
  every root UAV to its region's end (1 MiB cap) are "written", read-only ones too. The harvest reads the union back
  every time: 12-15 MB a harvest, 160-510 MB a frame.
- **The old core fetches 41-45 MB a frame** (about 800 flagged 64 KiB pieces) and stores 12.5 MB of it. The new core's
  readback is to be compared with the 41-45.
- **Descriptor sync:** a descriptor copy on this stack is one 32-byte store with no lock and no driver call
  (`VK_EXT_descriptor_heap`), so the 12-17 ms is our own bookkeeping (locks, two hashes, the plan path for ~27k nulls a
  frame, unmirrored slots retried at every sync: 138k a frame once the mirror room is full). The old core made ~10k
  slots a frame, because per-draw tables took the rest.
- **`card_ms` and the six invariants have no feeder.** They read 0 because nothing can raise them.
- **The s28j stall** is the harvest worker blocked in one call while recording the sync list, with the card idle. Which
  call is not known. Run root1 had one Xid 109 and one Xid 31, not two Xid 109.
- **Stores by a shader of ours into the mirror above 4 GiB have never run.** The house's mirror cursor is past 4 GiB.

### Chosen: memory ("narrow first, exact throughout"; panel design C with grafts from A and D)
The exact machinery of sections 15 and 17 stays as it is: the CPU "last sent", the undo log and `Spine::land`.
In build order, each step behind a switch until its proof passes:
1. **Instruments, then one house run**: a counter per force source, the mirror cursor and card tiles per 1 GiB window,
   plan size before the sync list is recorded, bytes the landing really stores, readback-list card time, declared
   bytes under today's rule and under a per-program write set, `card_ms` fed by our passes.
2. **Harness gates before core code**: a masked store by an HLSL shader of ours into the real mirror through a 1 GiB
   window, below and above 4 GiB; the ring in card memory (`GPU_UPLOAD`) as a copy source, with `no_upload_hvv` set.
3. **Cuts**: the ring to card memory with a card-memory check and a counted fallback; `bind_many` forces only what it
   bound (if the counter names it); the descriptor heap tracked, not bound into the mirror.
4. **Scatter pass**: the harvest's byte runs on card tiles become 8-byte records (dword index in its window, byte mask,
   data), one record a dword, applied by one dispatch per 1 GiB window that has records (read, merge by mask, store).
   Runs over 256 bytes and first whole sends stay copies; order is copies, barrier, dispatch. Exact to the byte.
5. **Tails**: a batch's readback is recorded by the harvest worker for the batch's own written ranges and sent behind
   its pieces in the same send. It lands before the batch's values and fences. A tail owns its list, staging and
   stamps until its own batch lands; a piece whose tail is missing does not go. This closes the one-batch-late row.
   Any result that would land late counts as a failed exit, because a late result can overwrite a later same-value
   store.
6. **Narrower declarations**: written views per program from the translator (whole views only, root cap kept).
7. **A card-side compare only if the declared volume after step 6 still needs it**: a byte reference packed by slot
   under 4 GiB (exact), its output room fixed before the send. A hash in its place is the PM's choice, not ours.

### Chosen: descriptor sync (panel design C, narrowed)
Nothing goes on the host queue or the submit thread. In order: counters; unmirrored slots retried only when something
became locatable; typed null blocks, with no write when the slot already shows that null; nulls and views-off
textures cacheable, one hash, no second make; then the round started by the harvest worker beside its own later stages
and joined before the harvest is done; a pre-maker at view creation only if the unit costs call for it.

### Rejected (one line each)
- **Memory A, byte twin of every card tile compared after each batch:** reads every declared byte twice, which cannot
  fit 3 ms at any rate the card reaches, and costs ~1 GB of card memory.
- **Memory B, hashes with flag-then-fetch:** not exact, its overflow repair is a wait on the card, and seven shaders
  and a predictor cannot be proven in a session.
- **Memory D, sum table with output into PC memory:** sound core, but its find is a hash the PM has not approved and
  it misses 3 ms at the measured volume; its per-batch tail and fixed room are taken into the chosen design.
- **Descriptor A, make only what lists can reach:** per-draw tracking under another name, and any batch with a
  computed index falls back to today's sync.
- **Descriptor B, own write watch and early rounds:** old-core mechanisms, a second owner of the heap's write watch,
  and a deferred null that opens a use-after-free on the card.

### What no design shows yet (said before building)
- Readback near the old core's and the 3 ms together. Tails read back the declared volume; whether step 6 cuts it
  enough is not known until step 1 counts it. A compare costs by declared bytes.
- The 3 ms depends on the ring's rate in card memory in a game run, never measured.
- Descriptor sync under 1 ms on the batch path: the estimate after the cheap makes is ~5 ms, less whatever hides
  beside the harvest's later stages.

### Results (2.8b, end of session; M unless said). Exit NOT met; translation stays off by default
Runs are in `/mnt/M.2/gta6/victory-linux/runs/` (names `s28b-*`), proofs in `/mnt/M.2/gta6/victory-lean/p2/selftest/s28b-*.txt`;
the run table with builds is in `/mnt/M.2/gta6/victory-lean/s28b/HANDOVER.md`.

**What was built (all on main; switches in brackets)**
- **Instruments** (`VICTORY_INSTR=1` for the costly ones): a `memory instr:` line, force sources, plan sizes, bytes the
  landing stores, card time of each list of ours, `card_ms` fed at last. They found everything below.
- **The ring in card memory** (default; `VICTORY_RING=upload` gives the old place): page copies with translation off
  14.9 -> 2.75-3.0 ms a frame (40-48 MB).
- **The scatter pass** (default; `VICTORY_SCATTER=0` gives one copy a run): 8-byte records (dword index in a 1 GiB
  window, byte mask, data), one dispatch a window. Proven exact above 4 and 8 GiB by table and root views. House, per
  frame: sync copies 0.5-1.8 M -> 450-1,200; ~1 M records in 0.09-0.17 ms.
- **Readback that cannot destroy** : a refused entry is carried to the next harvest, not resent; staging 1 GiB; a
  landing of a card-written range never stores whole (two native tests re-pointed, for the PM to confirm). This
  removed the title crash (a landing stored a 185 MiB region whole from an old snapshot over live title memory:
  `s28b/xid31-verdict.md`) and the resend spiral (11k tiles a second sent whole).
- **A lock-order deadlock fixed** (the 300-harvest log line held the physical lock and asked for the card lock; a
  landing does the reverse through the guard handler). Stalls now name the lock holders (`memory/held.rs`).
- **The card-side compare** (`VICTORY_COMPARE=1`, off by default): a reference `R` of every card tile (64 KiB slots, 1 GiB
  at most), kept equal to the mirror by every write of ours (whole sends, long copies, scatter records through a slot
  table); a pass per harvest over the declared ranges reports 256-byte blocks where mirror != `R`, copies them out,
  sets `R := mirror`; the blocks land through `Spine::land_as`. Exact in every harness case (found once, nothing twice,
  overflow loses nothing, mixed dword reported, scatter records not reported).
- **Descriptor sync**: retries only when something became locatable, typed nulls not rewritten, one lock a stripe of
  1,024 slots instead of one a slot, a lock-free memo over the key cache, 4 KiB dirty parts, one pool round a sync.
  House: 13.9 -> 4.1-4.5 ms a frame (78k slots; hit 100 ns, first-seen buffers 1.4 us). Pre-rounds (`VICTORY_HEAP_PRE_US`,
  off): 4.66 -> 1.27 ms in the harness house shape, nothing to do in the game (harvests under 1 ms apart).

**House, translation on, per frame (medians, 300 s runs)**

| | 2.8 | 2.8b, whole readback (`r9-on1`, `r10-on1`, `r10-crumbs`) | 2.8b, compare (`c2-on1`, `c2-on2`) | Exit |
|---|---|---|---|---|
| Frames a second | ~3, then stall | 6 | 9 | |
| Sync copies | 0.5-1.6 M | 585-683 | 760-790 | thousands: met |
| Scatter | - | 0.09-0.11 ms | 0.16 ms | |
| Page copies | - | 30-37 MB, 0.6-0.7 ms | 43 MB, 0.9 ms | |
| Readback to PC memory | 135-510 MB | 726-750 MB, 37-38 ms | 51 MB, 2.2 ms | ~12.5-45 MB: not met |
| Stored at landing | - | 5.6-6.3 MB | 5.3-6.4 MB | |
| Compare | - | - | 13.1-13.5 ms for ~850 MB (13.2k tiles) | |
| Our card time (`card_ms`) | - | 38-39 ms | 16.5 ms | 3 ms: not met |
| Harvest worker | - | 157 ms | 57 ms | |
| Submit thread / title waiting | - | 1.5 ms / 0 | 1.0 ms / 0 | |
| Descriptor sync | 12-17 ms | 2.0 ms at this frame rate (64k slots) | 2.1 ms | < 1 ms: not met |
| Stuck waits, invariants | stall | 0, 0 | 0, 0 | 0 |
| Card hang | Xid 109 seen | 1 run of 4 (frame 2298) | 3 runs of 3 (frames 2355, 2889, 2904) | Xid 0: not met |

With translation off (the default) the new core runs the house 150 s clean at 24 fps: page copies 48 MB / 3.0 ms,
descriptor sync 4.2 ms, invariants 0.

**What the numbers say (I)**
- Declared written ranges are ~700-850 MB a frame and only ~6 MB of card results are real. Narrowing the declarations
  by program gains ~1 % (counted: `set_*` against `decl_*`). So finding changes costs by what is DECLARED: the compare
  reads at ~105 GB/s of mirror in the harness (five shader shapes tried, none faster) and ~65 GB/s in the game:
  6.6 ms for 700 MB, 13 ms for 850 MB. Inside 3 ms it could compare ~230 MB.
- The 51 MB of readback with the compare is mostly the fixed-size copy of the output buffer (twice the recent peak,
  27 times a frame); ~10 MB is found blocks. The compare overflowed its cap about once a frame.
- 77 % of the declared bytes are view memory and a third sit on pages shown at two or more bound addresses, whose card
  results must travel through title memory to reach the other mirror tiles.

**What is open**
1. **The card hang** (its own Forgejo issue): frames stop, Xid 109 ten seconds later, Xid 31, the title's watchdog.
   Frames 2298, 2355, 2889, 2904; with and without the compare; nothing carried, no stall line, `stuck_waits` 0 (the
   wait is on the card). The clean 300 s runs ended at frames 2595-2814. A breadcrumb run hung too but printed no
   breadcrumb report.
2. **The compared volume.** Options, cheapest first: bounds from the dispatch (exact where provable); compare hot
   blocks every harvest and sweep the rest (a first write to a cold block lands late: the PM's rule); dirty bits set
   by the translated stores, so the pass reads a map instead of the memory (exact; changes the translation form of
   every storing shader: the PM's to approve).
3. **Compare findings not yet merged**: a fix lane (branch `worktree-agent-aaab110ee1f72c93f`, unrun) answers the
   review's should-fix items (overflow fairness and a higher cap ceiling, a release race on compare sets, a tile left
   with no ready slot after an unsent sync list, barriers naming `R` and the tables, `find_passes` fed). Until it is
   run and merged the compare stays off and must not be made the default. Reviews: `s28b/review1.txt`, `review2.txt`,
   `review-compare.txt`.
4. Descriptor sync 4.1-4.5 ms against < 1 ms; the one-batch-late landing (the row stays); the house proof's card
   times growing ~20x over a run in the proof only (unexplained); the heaps proof's three 20-harvest speed cases.

## 23. Session 2.8c: the card hang (2026-11-30). Cause narrowed to one compute chain, not fixed

Runs and the handover are in `/mnt/M.2/gta6/victory-lean/s28c/` (`HANDOVER.md`). House, headless, `VICTORY_TRANSLATE=1
VICTORY_ROOT_VIEW_MB=1 VICTORY_COMPARE=1` unless said. M unless said.

**Where the card stops.** The new core sends everything on one host queue, so the oldest batch not done is where the
card is. A card-stuck report (once the completed value stands 3 s with work waiting) names its recordings, programs
and calls. In all 5 reports (d1, x1, d2, d4, y1) it is the same title work: a compute-queue list run once a frame,
WAIT_VALUE64 on a counter whose reference is the frame number, a chain of ~7-12 direct dispatches (1 to ~3,800 groups,
sizes from the CPU), in one variant an ExecuteIndirect, then WRITE64 of the counter. In d1 and x1 the stuck batch held
that list's host list and nothing of ours. Xid 109 (context-switch timeout) follows ~10 s later: a dispatch that does
not finish, not a fault.

**Settled by runs.**
| Question | Run | Answer |
|---|---|---|
| Upload ring wraps over memory in use? | g1n-on1 (old ring, gauges); f1 (new ring) | No: hung at frame 2,175 with the ring 9.4 MB of 64 and 0 wraps; the title uses ~11 KB a frame from frame ~1,300 (wraps near frame 7,500, seen with translation off). f1 never reuses memory in use and hung at 4,642 |
| Something fills up over time? | gauges, gpu.csv, harvest counts | No: mirror regions 15 (of 65,536), refused 0, room flat, VRAM peak 10.2 of 12.3 GB (same in clean runs), card load flat ~33 % to the stop; hang frames 1,428-5,706 and harvest counts 24k-47k overlap clean runs |
| Translation off past frame 3,000? | g1n-off1 | Yes: 600 s, 15,009 frames, Xid 0 |
| Inside a dispatch of the chain, or its barriers / our lists? | d5 (all 12 programs left out by a run-only switch) | A dispatch: 600 s clean, 8,224 frames, the furthest any translation run has gone |
| One program alone? | d4 (only the last one left out) | No single obvious one: still hung (d3, early ones left out, hung in later ones fed by them) |
| The chain's left-out ExecuteIndirect? | y1 (compute lists with a left-out indirect run no dispatches) | No: hung at 2,520; the stuck copy of the chain had no ExecuteIndirect |
| The topology bug (below)? | x1 | No: hung at 1,428 with it fixed |

**Not settled: which dispatch and why.** Each translated loop is capped at 256 iterations per entry (same translator
as the old core), dispatch sizes are small, so a run past ~10 s needs nested data-bound loops or a lane leaving at the
loop cap while its group waits at a barrier. What differs from the old core is the chain's inputs (work translation
leaves out elsewhere, or a value the memory layer lands late). Next: a marker written before and after each dispatch,
read by the stuck report (one run names the dispatch), then that program's translated loops and inputs.

**Fixed on the way (merged).**
- Draw topologies: translation tested draws against the pipeline topology TYPES (rectangles 19, quads 32); the console's
  draw topologies are rectangles 17, line loop 18, quads 19, quad strip 20 (old core `draw.rs`). Every rectangle list
  went to the host as 0x11 ("Unhandled primitive topology", ~25k log lines a run). Now: rectangles take the rectangle
  stage; without it they are left out (shortcut, ledger: the CPU expansion reads at close, not at submission); line
  loops, quads, quad strips and values D3D does not define are left out, counted; mesh dispatches skip the topology.
- `AllocateUploadX` memory: 16 KiB chunks from write-watched, mirrored 64 MiB arenas, owned by the list's allocator
  (D3D12) and held by every recording made from it; reused only after the allocator is reset and every batch that sent
  those recordings has landed. The wrapping arena and the stand-in's are gone (ledger row of `standin.rs` updated).
- `gauges:` line a second (upload memory, mirror regions and room); the card-stuck report.

**Reviews.** Three fresh reviews (upload ownership; topology and report; the reverted rule): every must-fix and
should-fix answered in code (allocator ownership, refused arena released, arena made outside the lock, mesh topology,
no pipeline wait under the landing lock, rectangle expansion off); nits left: first-fit chunk search, a whole chunk
per small upload, triangle fans sent as D3D's.

## 24. Session 2.8e: name the dispatch (2026-11-30). Cause not found; an ordering problem, narrowed by four runs

Runs and the handover are in `/mnt/M.2/gta6/victory-lean/s28e/` (`HANDOVER.md`). House, headless, `VICTORY_TRANSLATE=1
VICTORY_ROOT_VIEW_MB=1 VICTORY_COMPARE=1`, 600 s, unless said.

**The chain's programs, read.** The 11 programs of the stuck reports, disassembled offline from the game's shader
archive (found by their run-log hash; local only): all wave64 (two 32-lane host waves here), none has `s_barrier`.
Five are tiny with no loop. Six are large with 23-78 loops each, nested up to 6 deep: counted loops whose counts come
from title memory (`i++` then `s_cmp_eq_u32 i, n`). The translator caps each loop at 256 iterations per entry and per
lane (`emit/lower.rs` `LOOP_LIMIT`), so nesting gives no practical bound: one garbage count runs for minutes. A garbage
count would hang the console too, so the chain reads data the console never gives it. The barrier-at-cap mechanism
of 2.8c is ruled out (no barriers). Three hung runs also reported a read fault at a near-zero card address (0x20000,
0x40000), consistent with a view or descriptor that is zero.

**Dispatch marks** (diagnostics builds, `VICTORY_MARKS=1`, merged): "started"/"finished" words around every translated
dispatch, each between buffer transitions that vkd3d turns into global barriers (shader -> copy -> shader), read by
the card-stuck report. They serialize every translated dispatch. `VICTORY_DUMP_COMPUTE=<folder>` (diagnostics) writes
the title's compute containers out (folder under `/mnt/M.2/gta6/victory-lean/`).

| Run | Change (run-only unless said) | Result |
|---|---|---|
| m1-on1 | marks on (diag build) | **600 s clean**, 6,297 frames, Xid 0 (no stuck report to read) |
| c1-nomarks | same binary, marks off | HUNG frame 2,901 in the chain |
| h1-on1 | title barriers (legacy buffer/UAV, enhanced groups, SYNC) as a global barrier ALL->ALL | HUNG frame 1,255 in the chain |
| f1-on1 | h1 + a full barrier at the start of every host list a recording opens | crashed at 50 s (frame 1,148): title CPU read of -1, no Xid; inconclusive |
| h2-on1 | a UAV barrier before every translated dispatch (on main) | HUNG frame 1,436 in the chain |

**What that settles.** It is an ordering (or timing) problem, not a program that loops on good data: serializing every
dispatch with shader<->copy barriers removed the hang where the same binary without them hung. Not enough: a full
barrier at the title's own barrier points (which include one right before the chain's first dispatch, so all earlier
work is ordered before the chain), nor a shader-only barrier before every dispatch. Left: the copy side of the marks'
barriers before and after each dispatch, the time they add, or ordering against work sent after the chain. The title's
barrier groups in the chain are buffer barriers shader->shader (and indirect around the left-out ExecuteIndirect), so a
UAV barrier already covers what the title asks inside the chain.

**Leads, not tested.** (1) The per-frame descriptor sync into the host heap (~90k slots a frame): CPU writes into a
shader-visible heap; if a slot the chain's tables use is rewritten while the card still runs an earlier frame's chain,
a view goes to zero or elsewhere (fits the near-zero read faults and garbage counts). (2) A fresh review found that a
gate met by order puts producer and consumer pieces of different title queues in one host `ExecuteCommandLists` with
nothing between them (vkd3d adds no barrier between the lists of one submission, nor between submissions on NVIDIA:
`vkd3d_driver_implicitly_syncs_host_readback`); h1 covers this for work before the chain but not for work after it.
f1 was meant to test it and crashed early. (3) Run marks on with the barrier only on the copy side, or a marks run
that hangs anyway, to read the named dispatch.

**Not merged:** the barrier candidates (h1, f1: backed out on the branch), the run-only trees.
## 25. Session 2.8d: shrink readback (2026-11-30). Card tile labels; readback near the old core's, compare not yet in 3 ms

Runs under `/mnt/M.2/gta6/victory-linux/runs/` (names `s28d-*`), proofs in `/mnt/M.2/gta6/victory-lean/p2/selftest/s28d-*`,
design and handover in `/mnt/M.2/gta6/victory-lean/s28d/` (`DESIGN.md`, `HANDOVER.md`). House, headless, M unless said.

**Step 0: 2.8b's compare fixes merged** (branch `s28b-review-fixes`, A-G). A fresh review found nothing to revert; one
part of A was pulled back: the cap's history term reached the new 131,072-block ceiling, so one burst made every harvest
copy a ~21 MB out buffer (~580 MB a frame). The history term stops at 16,384 now; only an overflow's count goes above.
The house proof also fails now when any byte of a handed-over range is read back whole for want of a slot.

**Step 1: `VICTORY_HANG_CHAIN_OFF=1`** (off by default) leaves out the twelve programs of 2.8c's hanging compute chain
(ledger row, "until the hang session names the dispatch"); counted as `hang-chain dispatches`. On in every
translation-on run here: none hung (eight 300 s runs).

**Step 2: labels** (`VICTORY_SEAL=1`, off by default; `memory/harvest/seal.rs`). Each card tile is New, Sealed
(card-only), Shared or Listed (fixed readback entries). At a harvest's readback step a new card tile is sealed when the
title has left it alone (no unharvested store, nothing still to land, not dirtied within 300 harvests, not tracked) and
no other mirror tile shows its page: its title memory becomes no-access at every address that shows it, and it is
neither read back nor compared; landings skip it; harvests leave it. The title's first touch faults and fetches it (a
copy behind everything sent on the host queue, a wait, then title memory and "last sent" take the mirror's bytes except
what a later harvest sent; the compare's reference takes them too). Shared from then on. Hooks fetch before an
unmapping, a second view, a kernel write, a track, and our own reads; a DMA into a sealed tile is fetched keeping its
bytes. Exactness argument and limits: `DESIGN.md` and the module notes. Four fresh reviews; every must-fix and
should-fix answered in code (send lock between a fetch and the line's sends; the reference across a fetch; aliases;
DMA; unmap reopen).

| House, per frame (medians, t >= 120 s) | labels off (`m0-on1`) | labels, single-address pages (`m1-seal1`) | labels incl. pages also shown at non-mirror addresses (`m2-seal1`) |
|---|---|---|---|
| Frames a second | 12 | 12 | 18 |
| Readback to PC memory | 88 MB / 3.7 ms | 35 MB / 1.5 ms | 28 MB / 1.25 ms |
| Compared | 543 MB / 8.0 ms | 464 MB / 7.45 ms | 278 MB / 4.3 ms |
| Page copies | 55 MB / 1.15 ms | 54 MB / 1.2 ms | 65 MB / 1.4 ms |
| Our card time (`card_ms`) | 12.9 ms | 10.3 ms | 7.0 ms |
| Harvest worker | 37 ms | 37 ms | 35 ms |
| First-touch fetches (run) | - | 98 (224 ms waited) | 140 (638 ms waited) |
| Sealed tiles at the end | - | 2.5k | 4.2k |

All: Xid 0, stuck_waits 0, invariants 0 but `find_passes` (the approved compare), sealed_ours / sealed_lost /
fetch_failed 0. (2.8b's compare runs read 51 MB / 850 MB; those ran the hang chain.)

**What is left (I).** Nearly every refused seal is a page shown at two or more **mirror tiles**: card results there
must travel through title memory to the other tiles, so no exact label skips them, and they are most of the ~280 MB
still compared (~4.3 ms at ~65 GB/s). Options for the PM: (a) back such aliases by the same card memory (tile mappings
of one heap tile at both mirror addresses: changes "bound once, never rebound", since a remap must remap the mirror
tile); (b) dirty bits from the translated stores (exact, cost follows real writes; changes the translation of every
storing shader: the shader crate); (c) accept ~4.3 ms of compare.

**Final code** (`c6ae856`: `s28d-f-seal1`, `-seal2`; `18a876f`: `s28d-m5-seal1`; all 300 s, clean, Xid 0): 18-19 fps,
readback 28 MB / 1.2 ms, compare ~276 MB / 4.3-4.4 ms, page copies ~57 MB / 1.2-1.3 ms, scatter 0.06 ms, card_ms
6.8-7.0, harvest worker 36-38 ms, 124-150 fetches a run (~0.6 s waited in all), every safety counter 0. Two earlier runs
of the same shape (`m3-on1`, `-on2`) show the spread by the title's own work: compare 268 / 331 MB.

**Exit.** 300 s twice with the line healthy: met (three times on the final code). Readback ~28 MB a frame against
the old core's ~12.5 MB: near, not at. Compare + page copies + scatter ~5.8 ms against ~3 ms: not met. Harvest worker
~35 ms a frame at ~55 ms frames: under a frame, not "well under". First-touch fetches counted: met. Translation stays off
by default (the exit is not met in full).

## 26. Speed check 1 (end of 2.8, 2026-11-30). Two limits met, our card work 2.3x over, frame slower than the old core

Builds from main `17e8cc1`, release: `lean-sc1-new` (+ run-only `5be1362`, core-new default) and `lean-sc1-old`. Four
headless house runs, 300 s, `--headless lean-house`, fresh `frozen-house1`, alternated: `20261130-150231-sc1-new1`,
`-150745-sc1-old1`, `-151259-sc1-new2`, `-151816-sc1-old2`. New core with `VICTORY_TRANSLATE=1 VICTORY_ROOT_VIEW_MB=1
VICTORY_COMPARE=1 VICTORY_HANG_CHAIN_OFF=1 VICTORY_SEAL=1`. All four ran to time, Xid 0, no device loss. Medians over
t >= 120 s by `/mnt/M.2/gta6/victory-lean/sc1/sc1.py` (frame times from MangoHud's per-frame CSV for both cores; the
cores' own 1 s lines; output `sc1/sc1.jsonl`). All (M) unless marked.

| House, per frame | New 1 | New 2 | Old 1 | Old 2 | Budget (V2 s.4) |
|---|---|---|---|---|---|
| Frame p50 / p90 / p99 (ms) | 53.4 / 69.1 / 103 | 51.7 / 67.1 / 100 | 46.0 / 74.1 / 98.5 | 44.8 / 78.2 / 125 | < 33 in a city drive |
| Frames a second | 18.1 | 18.6 | 19.4 | 19.1 | |
| Card busy (digest, whole run) | 30 % | 30 % | 93 % | 92 % | |
| Submit thread worked (ms) | 1.24 | 1.27 | 43.6 | 42.0 | <= 5: **met** |
| Title waited on us (ms) | 0.00 | 0.00 | 8.7 at presents | 8.0 at presents | <= 3: reads met, see below |
| Our card work `card_ms` | 6.85 | 6.80 | not on one line (passes 5.5, copy-back 13.8 CPU) | same | <= 3: **not met, 2.3x** |
| of it: compare | 275 MB / 4.28 | 276 MB / 4.35 | | | |
| of it: readback | 28.4 MB / 1.22 | 28.0 MB / 1.22 | copied back 12.0 MB | 11.9 MB | |
| of it: page copies | 61 MB / 1.31 | 55 MB / 1.18 | sent up 28 MB (copies 38 MB / 8.9 ms) | 28 MB | |
| Heap sync | 66.8k slots / 7.1 | 68.1k / 7.3 | | | |
| Harvests / sync copies | 26 / 1016 | 26 / 944 | | | |
| Harvest worker (ms) | 36.6 | 34.8 | | | |
| Texture card memory | 3.62 GB | 3.63 GB | ~7.6 GB (study C) | | <= old: **met** |
| Card memory in use (MangoHud) | 10.24 GB | 10.25 GB | 10.82 GB | 10.85 GB | |
| Process memory (RSS max) | 15.0 GB | 14.9 GB | 30.8 GB | 30.5 GB | |

Invariants at the end of both new runs: per-draw objects, deferred steps, submit other, copy-back bytes, sync points,
missing calls, stuck waits, scatter / compare fallbacks all 0; `find_passes` counts the approved compare. First-touch
fetches 145 / 186 a run. Card frame on a capture-C replay: not part of this check (speed check 2).

**What it says.**
- The line did what V2 set out to do: the submit thread went from ~43 ms a frame to ~1.25 ms, and the title no
  longer waits at presents (8-9 ms on the old core). Texture and process memory are about half the old core's.
- **Our card work is 6.8 ms against 3 ms**: far off its figure (mandate: stops Wave C until the PM decides). Two thirds
  is the compare (~4.3 ms), the open alias decision of section 25; readback 1.2 and page copies 1.2-1.3 follow.
- **The frame is ~15 % slower than the old core at p50** (52 vs 45 ms) though steadier at p90 (68 vs 76), and the card
  is busy only ~30 % of the time (old core ~92 %). So the frame is paced on the PC side, by something the budget line
  does not count: `title_wait_ms` reads 0 while the card idles. The line's limits are met and the frame is not.
  Candidates, none measured as the cause (I): write-watch first-write faults on the title's threads (~10-12k a second,
  ~600 a frame, plan risk 2); the serial harvest worker (~36 ms a frame) behind the last gate; the heap gate (~7 ms a
  frame, 67k slots synced). The title's own threads used about the same CPU per frame on both cores (whole run, M).
- Measured as asked at this check: readback 28 MB a frame (estimate ~19); ~1,000 sync copies a frame; harvests 26 a
  frame (2.6 asked ~245: cut); submit thread 1.25 ms (2.5: 1.3).

**To the PM:** (1) the alias decision of section 25 (it is most of the card-work overrun); (2) whether to name what paces
the frame before Wave C, since the frame is the goal and the line's counters do not see it.

**PM decision (2026-11-30):** find what paces the frame first: session **2.8f** added to the plan ahead of Wave C. The
alias decision waits behind it (the card is mostly idle, so its overrun does not cost frame time at the house today).

## 27. Session 2.8f: what paces the frame (2026-11-30). The harvest worker, at 99 % load; the title waits ~23 ms a frame in PresentX behind it

Branch commits `7dbdd34`, `6eef6ec`, `b8fe552` (counters only, no behaviour change; two fresh reviews, no bugs). Two
release headless house runs, 300 s, fresh `frozen-house1`, speed check 1's configuration (`VICTORY_TRANSLATE=1
VICTORY_ROOT_VIEW_MB=1 VICTORY_COMPARE=1 VICTORY_HANG_CHAIN_OFF=1 VICTORY_SEAL=1`), tree = branch + run-only core-new
default: `20261130-155431-f28-new1`, `20261130-160524-f28-new2`. Both ran to time, Xid 0, no device loss. Medians over
t >= 120 s by `/mnt/M.2/gta6/victory-lean/f28/pace.py` (sc1.py plus the new fields and the worker's load; output
`f28/pace.jsonl`). M unless marked.

**Offline, before any run** (speed check 1's runs and the code).
- *The lead: could the line see the frame at all?* No, by its definition. `title_wait_ms` (`line/fence.rs`) counts
  only blocking `SetEventOnCompletion` calls with a null event, and only their part after landing saw the card
  finish. Not seen: a title held in `PresentX` (`order::present` blocks while the line holds more than one unsent
  present; never counted), a title waiting on an event in its own code (its waits go straight to the host kernel),
  and every millisecond an entry spends before the card (translation, gates, the harvest worker). The worker's time
  was on the line as cost (`harvest_ms`, `heap_gate_ms`), never as a wait, and its readback stage not at all.
- *Logs.* The old core's frame is set by its one serial thread: the submit thread worked 42.0-43.6 ms of a 44.8-46.0 ms
  frame (~95 %), the title waited 8.0-8.7 ms at presents. The new core moved the serial work onto the one **harvest
  worker** every batch waits on (the last gate): `harvest_ms` + `heap_gate_ms` alone were 42-44 ms a frame, ~790-800 ms
  of every second, steady to 3 % while the frame went 50-63 ms: the signature of a saturated thread.
- *Not the gap (I, digest 26):* the title's threads use the same CPU a frame on both cores, so the ~655 write-watch
  faults a frame (11.8k a second) are paid on both; the card is busy ~30 % and clocks down (P3, ~1.8 GHz vs 2.8).
- *Hypothesis H1:* the harvest worker paces the frame and the title is held at `PresentX` behind it. Wrong if the
  worker's wall is ≤ 80 % of the frame and the `PresentX` wait is ~0.

**Counters added (on the budget line, staying; Info kind, per frame):** `present_wait_ms` (title held in `PresentX`),
`event_lag_ms` (title fence events, asked to set: an upper bound of its own event waits), `harvest_busy_ms` (the
worker's whole wall in harvests; with `heap_pre_ms`, its load), and the worker's parts: `harvest_watch_ms` (step 1,
write watching asked over every watched region), `harvest_views_ms` (step 2, view guards), `harvest_read_ms` (step 4,
read, diff and copy into the ring, scatter records; includes ring-room waits: none after boot in these runs),
`harvest_record_ms` (sync list recording), `harvest_readback_ms` (the readback stage, outside `harvest_ms`). Run 1 had
the first five; run 2 all.

| House, per frame (medians, t >= 120 s) | f28-new1 | f28-new2 |
|---|---|---|
| Frame p50 / p90 / p99 (ms) | 54.9 / 70.9 / 104 | 53.0 / 67.4 / 96.5 |
| **Harvest worker load** (wall in harvests a second / 1000; p10-p90) | **0.99** (0.97-1.00) | **0.99** (0.98-1.01) |
| `harvest_busy_ms` | 55.7 | 54.8 |
| of it: write watch (step 1) | 7.9 | 7.6 |
| of it: view guards (step 2) | | 6.0 |
| of it: read, diff, copy into the ring (step 4) | | 19.0 |
| of it: sync list recording | | 0.5 |
| of it: rest of `harvest_ms` (steps 1b/3, scans, sealed fetches) | | 3.5 |
| of it: readback stage | 10.9 | 9.4 |
| of it: descriptor sync (`heap_gate_ms`) | 7.4 | 7.6 |
| of it: hand-over and locks (busy minus the parts) | ~0 | ~1.2 |
| **Title held in `PresentX`** | **23.2** | **22.5** |
| Title's own frame (frame p50 minus `PresentX` wait) | 31.7 | 30.5 |
| `event_lag_ms` / `title_wait_ms` / `pace_wait_ms` | 0 / 0 / 0 | 0 / 0 / 0 |
| Harvests | 26 | 26 |

**What it says.**
- **The pacer is the harvest worker** (M): loaded 99 % in both runs, ~55 ms of work a frame against a 53-55 ms frame.
  The title spends ~23 ms a frame held in `PresentX` behind it (the line keeps one unsent present, and a present goes
  only once every batch before it has passed its harvest gate). Fence events lag 0: the title does not wait on them.
- **The gap to the old core (~7-9 ms) is all of it** (M/I): the old core's serial thread did ~42-44 ms a frame (95 %
  load), the new core's does ~55 ms (99 %); the frame follows the serial thread in both.
- **The distance to 33 ms (~20-22 ms) is all of it too** (I from M): the title's own frame is ~31 ms on this core
  (frame minus its `PresentX` wait), so with the worker under ~30 ms a frame the house frame would be set by the title,
  near 31 ms. Whether something else (the card, clocked down today) then shows is not measured.
- **Where the worker's 55 ms goes** (run 2): reading, diffing and copying dirty tiles into the ring 19.0; the
  readback stage 9.4; write watching asked 26 times a frame 7.6; descriptor sync 7.6; view guards 6.0; rest ~5.
- **What would remove it** (none small; the PM's): the plan's design says dirty pages are "harvested once per batch by
  **workers**"; today one thread does every harvest's every stage in series. (a) Step 4 is per-tile and independent:
  split across worker threads (19 ms). (b) The descriptor sync beside the spine's harvest instead of after it (7.6 ms;
  `budget.rs` already anticipates it). (c) The readback stage (9.4 ms) off the worker's path, or cut by the alias
  decision of section 25 (it records the compare). (d) Fewer harvests a frame, or one write-watch look for several
  (step 1 is ~0.3 ms paid per harvest whatever it finds). (a) + (b) alone would bring the worker to ~30 ms on this
  content if they parallelise cleanly (I); they change the worker's design, so they go to the PM. No fix made in 2.8f.
- **The budget line now sees the frame:** `harvest_busy_ms` against the frame time, and `present_wait_ms`, read 0
  when the worker keeps up.

## 28. Session 2.8g: parallel harvest (2026-11-30). Helpers work; the worker is held by the card and physical locks, not by its own work

Branch `parallel-harvest` on opti (not merged to main, the PM's call). Commits `25e5464` (helpers: subscribers beside
step 4, step 4's plain tiles on lanes), `a07d23d` (the readback list beside steps 1-2), `4489309` / `aab9b36` / `5de2f56`
(three fresh reviews' fixes), `fc7a9da` (labels hold the card lock over 64 tiles; lock-wait counters), `6bbc2cb`
(landings back to one hold a range), `1a09115` (proof `ringcopy`). Setting `VICTORY_HARVEST_THREADS` (default 1: the
harvest on the worker alone; 2: subscribers and readback list on helpers; more: also step-4 lanes). Native tests 301
pass, at 1 and at 4 threads and with lanes forced into every test. Harness proofs spine / textures pass at 1 and 4,
house and heaps fail exactly as on main at 1 (card time over 3 ms; issue #7's speed cases); at 4 the heaps speed
cases pass (the batch pays only the join wait). Runs: release, headless house, 300 s, fresh `frozen-house1`, speed check
1's switches; under `/mnt/M.2/gta6/victory-linux/runs/` (`*-s28g-g1` .. `-g5`, `-s28g-ctl-f28`), numbers by
`/mnt/M.2/gta6/victory-lean/s28g/pace.py` (medians, t >= 120 s; all in `s28g/pace.jsonl`). M unless marked.

**Offline, before any game run.**
- Forced card tiles: 0.4 a frame in 2.8f's runs (digest 22 had ~200). `VICTORY_BIND_FORCE_NEW` cannot help: closed.
- Card-tile CPU work (native bench `memory::harvest::bench`, house-shaped tiles): read 0.6, diff 5.2, records 1.4, undo
  0.8 us a tile: ~2.6 ms a frame.
- Under Wine, `GetWriteWatch` (reset) and `VirtualProtect` slow down with threads (write watch over 1 GiB: 0.50 ms on 1
  thread, 1.13 on 8; 2000 protects x2: 1.8 ms on 1, 5.2-5.7 on 2-8; write watch beside a protecting thread 1.5x).
  Steps 1-2 stay on one thread. Plain copies scale (64 MiB: 12.4 ms on 1 thread, 5.5 on 4).
- After g1: proof `ringcopy`: the CPU writes the card-memory ring (`GPU_UPLOAD`) at 20-22 GB/s on 1-4 threads (rep
  movsb, memcpy and 32-byte streaming stores alike; PC-memory upload heap 28-29). 62 MB a frame is ~3 ms: the ring is
  not what step 4 waits on.

| House, per frame (medians) | 2.8f (f28-new1 / -new2) | g1: 4 thr | g2: 2 thr, landing per tile | g3: 2 thr | g4: 1 thr | g5: 2 thr |
|---|---|---|---|---|---|---|
| fps / frame p50 / p90 (ms) | 17.6 / 54.9 / 70.9; 18.3 / 53.0 / 67.4 | 16.5 / 57.9 / 93.6 | 13.2 / 80.0 / 110 | 19.1 / 50.2 / 88.4 | 18.1 / 52.7 / 93.5 | 19.8 / 47.8 / 84.2 |
| frame mean (ms); frames < 25 / > 80 ms | 56.7, 54.7; 0 / 2-4 % | | | 52.4; 20 / 15 % | 55.3; 19 / 18 % | 50.5; 16 / 12 % |
| worker load; `harvest_busy_ms` | 0.99; 55.7, 54.8 | 0.95; 56.8 | 0.68; 50.8 | 0.90; 47.1 | 0.94; 51.5 | 0.92; 47.0 |
| `present_wait_ms` | 23.2, 22.5 | 13.6 | 3.2 | 9.3 | 14.3 | 12.1 |
| step 1 watch / step 2 views | 7.9 / -, 7.6 / 6.0 | 8.4 / 6.7 | 8.2 / 6.8 | 7.8 / 6.2 | 7.9 / 6.3 | 8.4 / 6.1 |
| step 4 wall (card / plain CPU) | -, 19.0 | 17.0 (10.0 / 37.3) | 23.1 (7.9 / 14.2) | 21.3 (6.8 / 13.7) | 20.2 (6.9 / 12.6) | 21.0 (6.8 / 14.1) |
| readback stage (of it labels) | 10.9, 9.4 (not split) | 16.5 (14.8) | 6.4 (4.6) | 5.1 (3.5) | 4.5 (3.3) | 5.1 (3.6) |
| descriptor sync wall / what the batch paid | 7.4 / 7.4, 7.6 / 7.6 | 15.1 / 4.1 | 15.3 / 2.7 | 13.4 / 2.3 | 7.6 / 7.6 | 13.7 / 1.9 |
| worker's waits: card lock / physical lock | | | 11.0 / 4.3 | 8.4 / 5.1 | 8.5 / 5.6 | 8.1 / 6.1 |
| landings' card-lock hold | | | 44.4 | 20.6 | 20.9 | 18.0 |
| landing thread (CPU s, run) | 91 (new2) | 121 | 157 | 113 | 108 | 106 |

Control, 2.8f's build after the 2.8g runs (`s28g-ctl-f28`): fps 18.2, p50 52.7, p90 69.9, mean 55.1 ms (0 % of frames under
25 ms, 4 % over 80), `harvest_busy_ms` 54.9, load 0.99, `present_wait_ms` 22.6, readback stage 10.8, step 4 18.5.

All runs to time, Xid 0, no device loss, stuck_waits / fallbacks / invariants 0, no stall or helper lines.

**What it says.**
- **More threads in step 4 is the wrong lever** (g1): three lanes moved no more bytes (17 ms wall for 37 ms of lane
  CPU), and everything beside them slowed: the descriptor sync doubled (its time followed the lanes' copy volume,
  correlation 0.83 second by second), the title's own frame went from ~31 to ~44 ms. The ring is not the limit
  (`ringcopy`); the per-tile locks are (below).
- **The labels were a lock walk** (I from M): ~4,500 tiles a frame, one card-lock take each, ~3 us a take in g1 (waits).
  Holding the lock over 64 tiles (let go after any seal attempt) took them from 14.8 to 3.3-3.6 ms. Same labels.
- **The landing is on the frame's path and shares the card lock** (g2): a landing taking the lock per tile instead of
  per range made the landing thread take ~1.7x its time and the frame 80 ms (fence sets come after landings), while the
  worker went to 68 % load. Back to one hold a range in g3-g5.
- **Subscribers and readback list beside the worker** (g5 vs g4, same build): fps 19.8 vs 18.1, p50 47.8 vs 52.7, mean
  50.5 vs 55.3 ms, `harvest_busy_ms` 47.0 vs 51.5, the descriptor gate the batch pays 1.9 vs 7.6. A real but small gain:
  on its helper the sync takes 13.7 ms instead of 7.6 (it waits ~4.5 ms for the locks), so the join and the worker's own
  lock waits stay.
- **What still holds the worker** (g5): step 4 ~21 ms on one thread, of which ~14 ms are waits for the card lock (8.1)
  and the physical lock (6.1): the landing holds the card lock ~18-21 ms a frame, the title's write faults hold the
  physical lock across protection calls. Steps 1-2 (~14.5 ms) are OS calls that do not parallelise under Wine.
- **The tail is 2.8g's** (M): every 2.8g run, the default path included (g4), has a bimodal frame time (15-20 % of frames
  under 25 ms, 12-18 % over 80 ms; mean unchanged at one thread: 55.3 ms). The control, 2.8f's build run after them
  (`20261130-180626-s28g-ctl-f28`: fps 18.2, p50 52.7, p90 69.9, mean 55.1, 0 % under 25, 4 % over 80, busy 54.9,
  load 0.99), is as 2.8f was: the machine did not change. On the default path the code differs from 2.8f by the labels'
  64-tile card-lock holds, `try_lock` first in the watched lock, and counters. Suspect (I, not tested): the labels'
  longer holds delay landings, so fence sets and presents bunch. The test: one run of g4's shape with the labels back
  to one tile a hold.

**Not done, and why.** Lanes for card tiles (sharding the card lock): the card tiles are ~7 ms of the worker and their
lock is the one the landing needs; the brief said design and review first, and g2 showed the landing pays for every
card-lock hand-off: a design question for the PM, not built. Pipelining harvests: not in scope. The readback's
internals: untouched except the labels' lock granularity (the PM allowed it).

**What would remove the rest (for the PM).** (a) Take the landing's work out from under the card lock (copy "last sent"
and the undo replay for the range under the lock, diff and store outside it, re-check under the lock per tile only
where it changed): the landing's ~20 ms of hold is what step 4, the labels and the helpers wait on. (b) A step-4 pass
that takes the physical lock once for all plain tiles' sealed checks (today once a tile). (c) Fewer harvests a frame (26;
steps 1-2 cost ~0.55 ms each whatever they find). (a) is the large one; none is small.

## 29. Session 2.8h: card lock (2026-11-30). The tail fixed on the default path; the small fixes give 21.9 fps / p50 44 ms; the worker paces again on card-lock waits

Branch `parallel-harvest` on opti (not merged, the PM's call). Plan: `docs/2.8h-card-lock-plan.md`. Commits `2f50000`
(step 0: labels one tile a hold again by default; the landing's hold timed per item; counters), `d395eb5`, `b2e7566`
(A1 sealed bit, A2 landing per tile, both behind `VICTORY_CARD_LOCK=1`), `41cf475` (default lock path back to 2.8f's),
`1f9ce0f` (stress test), `1a679c9` (review fixes). Settings: `VICTORY_CARD_LOCK=1` (A1 + A2 + the labels' 64-tile hold;
lock waits timed), `VICTORY_LOCK_WAITS=0` (the settings without timed waits). Runs: release, headless house, 300 s,
fresh `frozen-house1`, speed check 1's switches, `*-s28h-r1`, `-r1b`, `-r1c`, `-r2` under
`/mnt/M.2/gta6/victory-linux/runs/`; numbers by `/mnt/M.2/gta6/victory-lean/s28h/pace.py` (medians t >= 120 s, plus
pairing: lag-1 autocorrelation of frame times, shares under 25 / over 80 ms); per-second by `s28h/persec.py`; the
reasoning before each run in `s28h/runs-plan.md`. M unless marked.

| | control (2.8f) | g4 (2.8g, 1 thr) | R1 (step 0) | R1b (`1a09115`) | R1c (branch default) | g5 (2.8g, 2 thr) | R2 (2 thr + small fixes) |
|---|---|---|---|---|---|---|---|
| fps | 18.2 | 18.1 | 17.3 | 18.7 | 17.9 | 19.8 | **21.9** |
| frame p50 / p90 (ms) | 52.7 / 69.9 | 52.7 / 93.5 | 54.2 / 90.9 | 51.5 / 66.9 | 54.2 / 68.4 | 47.8 / 84.2 | **44.0 / 59.0** |
| lag-1 / under 25 ms / over 80 ms | -0.05 / 0.5 % / 4.5 % | -0.43 / 19.1 % / 18.1 % | -0.23 / 8.1 % / 15.0 % | -0.05 / 0.4 % / 3.3 % | +0.12 / 0.2 % / 2.2 % | -0.31 / 16.7 % / 12.2 % | -0.04 / 1.5 % / 1.3 % |
| `harvest_busy_ms` / load | 54.9 / 0.99 | 51.5 / 0.94 | 54.5 / 0.97 | 52.4 / 0.99 | 55.1 / 0.99 | 47.0 / 0.92 | 44.7 / 0.99 |
| `present_wait_ms` | 22.6 | 14.3 | 18.0 | 22.1 | 23.8 | 12.1 | 21.0 |
| worker's waits: card / physical | | | 10.6 / 5.6 | | (untimed) | 8.1 / 6.1 | 12.5 / 4.4 |
| `land_ms` / card-lock takes a frame | | | 35.5 / 9443 | | 28.0 / 7954 | | **14.3 / 108** |
| title threads' card waits (summed) | | | 77.7 | | (untimed) | | 30.8 |

All runs to time, Xid 0, no device loss, stuck_waits / fallbacks / invariants 0. Stored landing bytes a frame as before
(R2 1.5 MB, g5 1.3); no written-entry bytes skipped (`no_sent`, `whole_undo` 0); sealed skips as g5's.

**The tail (paired presents).** One late frame, then one early one: lag-1 autocorrelation -0.43 in g4, two-frame sums as
the control's. R1 (labels back to one tile a hold, no per-block timer) halved it; R1b (`1a09115`, everything before
`fc7a9da`) had none; so it was `fc7a9da`'s timed lock path (`Watched::lock` trying first, then timing every contended
wait with an extra clock read under the lock). R1c (the branch's default with that path back to 2.8f's) has none: the
merge bar for the default path is met. Second by second, the pairing tracked the landing's lock time (r ~0.3-0.4), not
worker slack: at the same load R1 had 7.9 % short frames, the control 0.7 %. Since `1a679c9` a timed wait reads no
clock under the lock beyond the one every take makes; R2 (timed) has no pairing.

**A, the small fixes (`VICTORY_CARD_LOCK=1`).**
- A1: a lock-free sealed bit per mirror tile (set before a seal protects, cleared when the label leaves sealed, under
  the card lock); title faults and `sealed_in` take the card lock only to confirm a set bit. The fault decision moved
  out of `win.rs` into `Spine::on_fault` (platform-free). Still taken on a miss: the physical lock (the alias look).
- A2: a compare set's blocks land tile by tile, one take a tile (from ~8,000 to ~100 takes a frame), one undo replay over
  the tile's blocks; a tile named twice for one block lands block by block.
- Result (R2 vs g5): fps 21.9 vs 19.8, p50 44.0 vs 47.8, p90 59.0 vs 84.2; the landing 14.3 ms a frame (default 28.0).
  But the worker's waits for the card lock grew (12.5 vs 8.1 ms) and it paces again (load 0.99, `present_wait_ms` 21):
  with the landing faster, the frame comes round sooner and the worker's own ~45 ms is the limit again.
- The title-side counter (30.8 ms, summed) includes our translation thread's card-lock takes (`card_written`,
  `card_writes`), not only faults: what is left there is not faults.

**Exactness.** Default path: the labels, the landing and `Watched::lock` take and let go where `7451a8d` did (a trace
test for the labels; the rest by reading, confirmed by a fresh review). A2: a native test lands random tiles and blocks
both ways and compares bytes, "last sent" and undo logs (fails with the replay skipped). Stress test
(`memory/harvest/stress.rs`): a harvest worker, a landing thread two or more batches behind, one or two title threads
on real threads; title memory behind a lock a tile; faults through `Spine::on_fault`; in-flight checks (no sync list moves
a card-owned mirror byte off the card's value; landings store card-owned bytes only; card dwords handed over to the
title keep the title's value) and an exact check after a drain; settings off/on x harvest threads 1/2/4 x compare x
labels; random yields and short sleeps at every lock take and release. 1,200 runs pass; it fails with the landing's
stores moved outside the card lock and with A2 skipping the undo replay. Not covered by it: view memory (guards,
aliases), DMA writes, frees and remaps of live tiles. It found the known window where a fetch's store overwrites a
title store made after the tile opened (ledger: labels), on the default path too; the test waits it out. Harness proofs
spine / textures pass off and on; house fails only its card-time case, off and on alike (as on main).

**The PM's decision (2026-11-30).** Merged to main with the small fixes and 2 harvest threads as the default (R2's
configuration, one run): `VICTORY_CARD_LOCK` is on unless `0`, `VICTORY_HARVEST_THREADS` is 2 unless set (1: the harvest on
the worker alone). S follows in a new session on `parallel-harvest`.

**Next.** By the plan, card waits >= 3 ms means S: the card lock in shards (one shard a thread at most,
landings walking tiles descending, a take/release trace test at N = 1, stress cases at N in {1, 4, 64}). The worker's
own work beside the waits is ~32 ms (watch 7.4, views 5.1, step 4 without waits ~5, labels 3.6, the rest), so S would
put the frame near ~35-40 ms with the worker close to pacing again; below that needs fewer harvests a frame (26, ~0.55
ms of OS calls each). Also open: R4 (the final set at one thread) and P (one physical take for step 4's sealed checks;
physical waits 4.4 ms).

## 30. Session 2.8i: sharded card lock (2026-11-30). S works and is safe; 23.0 fps / p50 42.5 ms; the worker still waits 7.7 ms, on the same tiles as the landing

Branch `parallel-harvest` on opti (not merged, the PM's call). Brief: `docs/2.8i-sharded-card-lock-brief.md`. Commits
`f378c3e` (the card lock's take/release trace of every main path, written against the code before S), `da0124c` (S:
`harvest/cards.rs`, `VICTORY_CARD_SHARDS=N`), `7ecaff1` / `895e003` (stress test: shards), `4369895` (review fixes).
Runs: release, headless house, 300 s, fresh `frozen-house1`, speed check 1's switches, the merged default (small fixes,
2 harvest threads): `*-s28i-r3` (S, N = 16), `*-s28i-r4` (R3 at 1 harvest thread) under `/mnt/M.2/gta6/victory-linux/runs/`;
numbers by `s28i/pace.py` (medians t >= 120 s); reasoning before each run in `s28i/runs-plan.md`. M unless marked.

**Offline, before building** (R2's counters per second, `s28i/offline.py`): the worker's card waits track the landing's
hold (r 0.97) and its compare blocks (0.94), not the number of items (0.01) nor the busy-ness of the second (watch 0.06):
the holder is the landing's compare sets. New counters split the worker's card waits by where the holder took the
lock as the wait began (read before the wait, contended path only).

**What S is.** N watched maps, shard = (tile / TILE / 16) % N; at N = 1 one map, every take and release where it was
(the trace test, written first and unchanged). One shard a thread at most, checked always (a thread-local count kept
outside the lock, an error log, a debug assert); `held_by_this_thread` reads that count; `fetch_range` and
`title_memory_written` check it before taking any lock (only when anything is sealed: no new work on the default hooks).
Walks let go of a shard before they take the next (a cursor that lives across ranges: the labels); whole-map work goes
shard by shard; landings walk tiles descending at N > 1 (step 4 ascending). Each shard on cache lines of its own. The
stall line names the longest-held shard.

**Exactness.** Native tests 310 pass at N 1 / 4 / 16 / 64, a shard a tile or 16, settings off, lanes. Stress test
(`harvest/stress.rs`) with N in {1, 4, 64} a shard a tile and N = 4 of groups of 4 tiles: 48,000 runs pass (500 rounds,
optimized build with debug assertions; 1 round runs in the default suite). It fails under five mutations: the landing's
stores outside its shard, A2 without the undo replay, a cursor that takes the next shard before letting go, a
descending walk that keeps its first tile's shard, step 4 taking another shard than its tile's. A fresh review found no
deadlock, no second shard, no exactness gap; its points fixed (`4369895`). One behaviour change at N > 1, stated: a
whole entry's tiles reach title memory high tiles first (the card gives no order either). Not covered by the stress
test: view memory, frees and remaps, `sync_unsent`, the Windows-only hooks. Harness proofs at `43a73c3`: spine and
textures pass, house fails only its card-time case, with S off and on alike. Windows type check clean.

| | R2 (2.8h, the merged default) | R3 (S, N = 16) | R4 (S, 1 thread) |
|---|---|---|---|
| fps | 21.9 | **23.0** | 22.6 |
| frame p50 / p90 / p99 (ms) | 44.0 / 59.0 / 87.4 | **42.5 / 54.3 / 68.8** | 42.1 / 55.8 / 71.1 |
| lag-1 / under 25 ms / over 80 ms | -0.04 / 1.5 % / 1.3 % | -0.01 / 0.6 % / 0.6 % | +0.04 / 0.5 % / 0.7 % |
| `harvest_busy_ms` / load | 44.7 / 0.99 | 42.5 / 0.99 | 43.5 / 0.99 |
| `present_wait_ms` | 21.0 | 18.4 | 20.5 |
| worker's waits: card (of it behind a landing) / physical | 12.5 (-) / 4.4 | 7.7 (7.5) / 5.6 | 7.7 (7.6) / 5.4 |
| `land_ms` / takes a frame | 14.3 / 108 | 13.5 / 109 | 12.8 / 100 |
| title threads' card waits (summed) | 30.8 | 24.8 | 19.5 |

All runs to time, Xid 0, no device loss, stuck_waits 0, no "second shard" line; stored landing bytes as R2's.

**What it says.**
- **S works, but not to the bar** (M): the worker's card waits went from 12.5 to 7.7 ms (bar: under 3), the frame from
  44.0 to 42.5 ms p50 and 59 to 54 ms p90, with frame times even (lag-1 -0.01). The worker still paces (load 0.99).
- **The rest is not chance** (I from M): 98 % of what is left is behind a landing. Meeting by chance over 16 shards would
  leave ~1/16 of the wait; ~60 % is left. `land_takes` did not grow, so the landing's holds are the same tiles'
  compare landings as before. Likely: a landing's own stores dirty its tiles, so the next step 4 visits exactly the
  tiles the landings are on (same tile, same shard): sharding cannot split that. Not tested.
- **R4 (helpers off on the final set):** 22.6 fps, p50 42.1, p90 55.8 against R3's 23.0 / 42.5 / 54.3: about the same (the p50 within noise; R3 a little better at p90 and in fps). The helpers' gain of 2.8g (~5 ms) is gone on this set: the worker's waits, not its own work, set its pace, and they are the same with and without helpers (7.7 / 5.4-5.6). Keeping 2 threads costs nothing measurable.
- **What would remove the rest (for the PM).** (a) The landing does less under the tile's lock: copy "last sent" and
  the undo span under it, diff outside, re-check and store under it only where something changed (digest 28 (a)); this
  is the same-tile overlap S cannot reach. (b) P (one physical take for step 4's sealed checks): physical waits 5.6 ms.
  (c) Fewer harvests a frame (26). None is small.

**The PM's decision (2026-11-30).** Merged to main with S on by default: `VICTORY_CARD_SHARDS` is 16 unless set (`1`:
one lock, as before; R3's configuration, one run). Next levers as above; also offered: step 4 skipping a tile whose
shard is held and coming back to it (a try-lock and a deferred visit; exact by the same per-tile argument).

## 31. Session 2.8k: fewer harvests (reuse) and one physical take (P) (2026-11-30). Both exact and safe; neither helps the frame: the landing paces

Branch `fewer-harvests` on opti (not merged, the PM's call). Design: `docs/2.8j-fewer-harvests-design.md` (2.8j,
the census and the review). Commits `460fc48` (P), `3e3a988` (sequence numbers, reuse, the review's fixes). Runs:
release, headless house, 300 s, fresh `frozen-house1`, speed check 1's switches, the merged default (2 harvest
threads, 16 card shards): `*-s28k-r1` (P), `*-s28k-r2` (P + reuse, readback rule `send`) under
`/mnt/M.2/gta6/victory-linux/runs/`; reasoning before each run and results in `s28k/runs-plan.md`; numbers by
`s28k/pace.py` (medians t >= 120 s) and `s28k/census.py` (sums t >= 120 s). M unless marked.

**What was built.**
- **P** (`VICTORY_SEALED_ONCE=1`): `Physical` keeps the addresses showing a page sealed for another tile
  incrementally (checked against the per-address test after every change in debug builds); step 4 clones it under
  one physical take after the card scan (none when nothing is aliased), and the worker's and lanes' check is a
  lookup. Always-on check: no view seal created during step 4. Off: one take a tile, as before (trace test).
- **Sequence numbers** (always on, no behaviour change): harvests numbered under the HARVESTS lock (`seq_now`), the
  recent ones kept with how they ended; `call_seq` inside the line lock; `done_seq` per translation; the fence's last
  CPU signal value; a queue's CPU-met wait seq. The unfold counts the census's missing splits.
- **Reuse** (`VICTORY_HARVEST_REUSE=1`, `VICTORY_REUSE_RB=send|idle`): as designed (section 3.2) with every section-5
  answer, take to done with labels by `through`, the `send` / `idle` readback rules, the counters and the always-on
  `reuse_uncovered` check. Settings off: every ask, take, label, gate and flush as before.
- **Review** (fresh agent, the reuse code only, not given the verdict): 10 findings. One broke correctness and is
  fixed: a piece whose gate was seen met at a later look and then fell (or seen met while another gate stood unmet)
  could be met again by order and take its submission's older epoch (stale memory). Now a piece that ever saw a gate
  met since its unfold, or whose gate fell, asks as before; so **B3-order does not reuse** (the design said it would;
  0 asks a frame in the census). Also fixed: a harvest whose sync list failed, or whose texture uploads were put off,
  or that was let go as stale, counts as incomplete; `recent` searched by binary search; the `idle` wait yields to a
  due pre-round. Test gaps closed: the pass's take wiring, the incomplete flag's producer, the `send` rule, the
  hand-over's bookkeeping. Stated, not closed: the line stress has no falling gates (native cases pin them); the
  review-2 yield cannot fail (the queue's CPU seq is always in the need).

**Exactness.** Native 335 pass at harvest threads 1/2 x card shards 1/16; Windows type check clean. 15 native line
cases on a model worker (each puts a title write at the wrong moment). Line stress (new: title, CPU, model worker,
in-order card, oracle from the title's write clock): 300 rounds, 2,400 runs, 63,508 pieces on reused harvests,
pass. Harvest stress with P's aliases and a batch carrying two harvests: P 100 rounds (14,400 runs), with take to
done 200 rounds (28,800 runs), pass. Mutations, each run once, each caught: P's snapshot missing an alias; reuse on a
seen gate; with a gate seen at the unfold; the CPU record replaced by `set_by_card`; `Harvested(epoch)`; need without
the translation; without the CPU wait; incomplete harvests covering; the whole check removed; covering by the newest
begun; B2 reuse after a fall; after a gate seen.

| | census C1 | R1 (P) | R2 (P + reuse) |
|---|---|---|---|
| fps / p50 / p90 (ms) | 23.3 / 41.0 / 54.4 | 22.8 / 42.6 / 56.1 | **17.7 / 59.4 / 107.5** |
| lag-1 / two-frame p50 | +0.07 / - | -0.00 / 85.8 | **-0.66 / 113.3** |
| harvests a frame | 26.6 | 26.6 | **12.3** |
| worker busy / load | 41.1 / 0.99 | 43.0 / 0.99 | 45.6 / 0.82 |
| physical waits (step-4 tile) | 5.63 (4.23) | 2.34 (**0.30**) | 0.80 |
| worker card waits | 7.2 | 9.1 | **20.9** |
| land_ms / land_blocks | 13.0 / 7,612 | 14.9 / 8,886 | **34.7 / 19,219** |
| title threads' card waits | 23.1 | 26.5 | **64.4** |

All runs to time, Xid 0, no device loss, stuck_waits 0, no stall / second-shard / safety lines; `reuse_uncovered` 0.
Harness proofs (diag `lean-s28k-proof`, settings off and P + reuse on): spine and textures pass; house fails only
its card-time case, off and on alike (median 94.8 / 94.6 ms, as 2.8i's ~94), no driver lines.

**What it says.**
- **P removes what it targets and gives nothing at the frame** (M): step-4 tile waits 4.23 -> 0.30 ms, no put-back;
  the worker's freed ~3 ms reappear as card waits behind the landing and a longer landing. p50 inside noise.
- **Reuse removes most harvests** (M): 27 -> 12 a frame (reuse_a 14.7, reuse_b2 10.7; refused: translation 5.0,
  seen at the unfold 2.0, call 1.4, CPU wait 0, incomplete 0). The two requirements the census could not see cost
  ~7 hits a frame, as the review expected.
- **And makes the frame much worse** (M): p50 59 ms with a long/short alternation. The landing went from 15 to 35 ms
  a frame under the card lock (compare blocks 2.2x, each readback list ~2.3x bigger, compared bytes +27 %, 7-8 % of
  ranges read twice); the worker waits 21 ms behind it and the title's threads 64 ms.
- **I:** with S, P and the helpers, what paces the frame is the landing's hold of its tiles (digest 30's lever "a").
  Every lever that frees the worker or batches its work makes the worker meet the landing harder; fewer, larger
  harvests make each landing larger. The 2.8j estimate assumed the landing's cost scales with ranges, not harvests.
  Why the total of landing blocks doubled (not only per landing) is not measured.
- R3 (`idle` readback) not run: its condition (harvests >= 20) did not hold, and it would make landings larger still.

**After the session: ticks under P and reuse (the PM's question; 2 more runs, `s28k/runs-plan.md`).** A throwaway
merge of this branch with opti `ticks-memory-direction` (shaders mark the blocks they write; no compare), one conflict
in `compare_split`, native suite 337 pass. `*-s28k-t0` (ticks + P) and `*-s28k-t1` (ticks + P + reuse), both clean:

| | R1 compare + P | T0 ticks + P | T1 ticks + P + reuse |
|---|---|---|---|
| fps / p50 / two-frame p50 | 22.8 / 42.6 / 85.8 | 20.7 / 46.7 / 94.1 | 21.6 / 50.6 / 90.7 |
| lag-1 / short frames | -0.00 / 1 % | -0.16 / 3 % | -0.53 / 27 % |
| harvests / landing ms (blocks) | 27 / 14.9 (8.9k) | 27 / 18.2 (23.5k) | 11.5 / 18.5 (23.1k) |
| worker busy / load / present_wait | 43.0 / 0.99 / 17.1 | 47.2 / 0.99 / 20.2 | 40.3 / 0.89 / 11.8 |
| our card work / descriptor sync | 5.5 / 5.4 | 3.2 / 6.7 | 2.5 / 7.5 |

- Under ticks, reuse does not grow the landing (18.2 -> 18.5 ms at 27 -> 11.5 harvests; M): R2's doubling is the
  compare's. Reuse then gives throughput (worker -7 ms, load 0.89, present_wait -8 ms) but alternates frames
  (short 3 -> 27 %): its own pacing, not the landing's (T0 does not alternate).
- Ticks alone on this base is slower than R1 (landing +3 ms on 2.6x the blocks, worker +4, descriptor sync +1.3).

**The PM's decision (2026-12-01).** R1's configuration goes to main as the new baseline: P on by default
(`VICTORY_SEALED_ONCE` on unless `0`); reuse stays on opti `fewer-harvests`, not merged. Opti
`ticks-memory-direction` moves to the throwaway merge (ticks + this branch, reuse included, all off by default) and is
kept up to date as the alternate.

## 32. Session 2.8l: close out 2.8, the house frame (2026-12-01, overnight, unattended). The slim landing: p50 ~36 ms (7 runs) against main's 39-43, the worker no longer waits behind the landing; it still paces on its own work

Branch `close-28` on opti (from `ticks-memory-direction` 097a52c = main d97f00d + reuse + ticks; NOTHING merged to
main). Journal: `/mnt/M.2/gta6/victory-lean/s28l/JOURNAL.md` (every hypothesis, expectation, result, decision);
handover `s28l/HANDOVER.md`. Runs: release, headless house, 300 s, fresh `frozen-house1`, LEAN3, run-only 61d58ec,
speed check 1's switches + `VICTORY_HANG_CHAIN_OFF=1`; numbers by `s28k/pace.py` (medians t >= 120 s), `s28l/bmed.py`
(budget-line medians), `s28k/census.py`, `s28l/ftrace.py` (per-frame trace). M unless marked.

**What the counters showed first (D-B0, `VICTORY_LAND_SPLIT=1`).** The landing's 15.9 ms a frame under the tile's
lock was: diff 6.5 ms (a byte loop over ~9k blocks), store 8.4 ms (271k store calls a frame, ~29 a 256-byte block:
the changed bytes are very fragmented; of it 3.2 ms page faults on guarded view pages), prep 0.24 ms (the span copy
the lever-"a" design suspected is not the cost), decode 0.3 ms outside. So moving work outside the lock (lever "a")
had almost nothing to move once the diff is fast: not built.

**What was built (all behind settings; reviews by fresh Opus agents, each read-only, not given the verdict).**
- **Slim landing** (`VICTORY_LAND_SLIM`, on by default on close-28 since its last commit): only the blocks' slices of
  "last sent" copied, `later` as a bitmask, the undo replay clipped to the blocks, diff and store selection a word at
  a time (`memory/harvest/slim.rs`); each block's runs stored by ONE guarded call (`victory_gpu2_safe_runs`, asm in
  `memory/safe.rs`, its own fault range and failing exit). Byte-identical to the old landing (2 x 3000 random cases
  compare stores, order, last sent, undo, counters; mutations: ignore `later`, replay oldest first, high-bit-only
  bytes, merge across a gap: each caught; the asm by 20,000 random patterns and a SIGSEGV-into-PROT_NONE test).
  Review: no differing input found; `push rbx` broke the routine's stack-walk invariant -> fixed (rsi as temporary),
  zero-length runs made no-ops.
- **Pre-open** (`VICTORY_LAND_OPEN`, on by default on close-28): before a tile's take, with no shard held,
  `Physical::written` opens the tile's guarded aliases and marks the page dirty (the fault's own work, no fault), so
  the store does not fault under the shard. Sealed pages skipped. Review: exact; perf-only risks (one physical take a
  landed tile; ~10-15 % of opens store nothing).
- **Step-4 defer** (`VICTORY_STEP4_DEFER=1`, off): step 4 try-locks a tile; if the peeked holder is a landing, the
  tile is visited later in the same harvest (try, then block), before the plan closes. Deferring on any holder broke
  the lanes test (compare slots are first-come); narrowed to landings only. Counters split the worker's card waits by
  where it waited (step 4 / labels / other). Review: exact; not a default (no gain; join-gaps doubt if both on).
- **Take by epoch** (`VICTORY_REUSE_TAKE=epoch`, off): under reuse a batch takes like a non-reusing one, not every
  finished harvest (take-to-done). Review: exact (take-to-done was for liveness/labels, not exactness).
- **Diagnostics** (off): `VICTORY_FRAME_TRACE=1` (a per-present ring of counter deltas, flushed once a second as
  `frame trace:` lines; `s28l/ftrace.py`), `VICTORY_LAND_SPLIT=1` (the landing's prep/diff/store/decode).
- **Ticks in the harvest stress** (`harvest/stress.rs`: ticks mode, 72 runs a round; mutations caught).
- Not merged, on their own opti branches: `s28l-hot` (hot view pages), `s28l-views` (one protect a run of adjacent
  pages), `s28l-watch` (skip a failing write watch); `s28l-g` = both of the last two.

**Exactness gates on close-28 (74abd41 + the defaults commit).** Native 349 pass at defaults, SLIM+OPEN at shards
1/16 and threads 1/2, with defer, with reuse + epoch, with the diagnostics; Windows check clean; harvest stress 100
rounds x shards 1/4/64/104 (7,200 runs each, ticks and defer cases included) pass; line stress 50-200 rounds pass;
harness proofs (diag) spine and textures pass off and on; house fails only its card-time case (95.0 / 94.7 ms),
heaps only its descriptor-sync speed case (3.66 / 3.71 ms): known, identical off and on; no driver lines.

Light runs (the landing ~7-10k blocks a frame); "best" = compare + SLIM + OPEN (s2, s2b on the slim branch; f1 on
close-28 74abd41 with explicit settings; g0 on close-28 + the off levers; d1, d3 on close-28 add7b32 by default; w0 on close-28 + the off watch merge):

| | main1 | main2 | main4 | s2 | s2b | f1 | g0 | d1 | d3 | w0 |
|---|---|---|---|---|---|---|---|---|---|---|
| fps | 24.5 | 22.7 | 23.6 | 26.9 | 27.0 | 27.4 | 26.5 | 26.4 | 26.4 | 27.0 |
| p50 | 38.8 | 42.9 | 41.5 | 35.9 | 35.9 | 35.3 | 36.3 | 36.6 | 36.6 | 35.8 |
| p90 | 51.4 | 55.9 | 53.9 | 45.3 | 44.5 | 44.1 | 45.3 | 45.3 | 45.5 | 44.7 |
| p99 | 64.9 | 73.4 | 75.5 | 57.9 | 55.7 | 55.9 | 59.4 | 56.4 | 56.6 | 55.4 |
| two-frame p50 | 80.1 | 86.6 | 83.6 | 72.5 | 72.4 | 71.4 | 73.4 | 73.8 | 73.8 | 72.3 |
| lag-1 | +0.01 | -0.06 | -0.11 | +0.07 | +0.10 | +0.03 | +0.08 | +0.18 | +0.03 | -0.04 |
| land blocks (k) | 7.1 | 9.5 | 9.3 | 9.5 | 10.5 | 9.2 | - | 10.0 | 8.6 | 8.2 |
| landing ms / faults in it | 12.2 / 2.95 | 14.8 / 3.41 | 14.4 / 3.17 | 12.7 / 0.07 | 13.0 / 0.09 | 12.6 / 0.06 | 10.5 / - | 13.1 / 0.07 | 11.8 / 0.06 | 11.7 / - |
| worker busy (load ~0.99) | 39.9 | 42.7 | 41.0 | 36.5 | 36.6 | 35.5 | 36.6 | 37.9 | 36.7 | 36.6 |
| worker waits behind a landing | 7.3 | 9.3 | 8.8 | 1.05 | 1.28 | 0.99 | 0.78 | 1.04 | 1.0 | 0.91 |
| title threads' card waits | 22.2 | 28.0 | 26.5 | 10.5 | 10.7 | 10.0 | 8.4 | 10.2 | 9.5 | 9.2 |
| present_wait | 14.6 | 18.1 | 17.0 | 9.3 | 9.9 | 8.3 | 9.5 | 9.9 | 9.9 | 8.8 |
| our card work | 5.2 | 5.5 | 5.4 | 5.3 | 5.3 | 5.2 | 5.1 | 5.3 | 5.3 | 5.2 |

Heavy runs (~17-18k blocks: the compare finds twice the changed blocks in some runs; not explained): main3 p50/p90/p99
61.6/93.8/126.8, two-frame 120.6, lag-1 -0.36, landing 29.6 ms, worker 22 ms behind it; d2 (defaults) 40.5/49.2/61.7,
two-frame 81.6, lag-1 +0.11, landing 17.6 ms, worker 2.9 ms behind it. Old core sc1-old1/2: p50 46.0/44.8, p90 74/78,
p99 98/125.

**What it says.**
- **The slim landing removes the landing as the pacer** (M): per-block landing cost halves (SLIM), the faults leave
  the shard (OPEN: 3.3 -> 0.07 ms), the worker's waits behind a landing fall from 7-9 to ~1 ms, the title's threads'
  card waits from 22-28 to ~10 ms, present_wait from 15-18 to 8-10. Frame p50 35.3-36.6 (7 runs) against main's
  38.8-42.9 (3 runs) tonight; p90 44-45.5 against 51-56; p99 56-59 against 65-75; two frames 71-74 against 80-87; no
  alternation. On a heavy run (2x the changed blocks) the old landing collapses into alternation (main3 p50 61.6) and
  the slim one does not (d2 40.5).
- **The worker still paces on its own serial work** (M, load 0.99, busy ~36 ms at 27 harvests: watch ~8.5, read ~10,
  views ~5.3, readback ~5, label ~3.6). Four harvest threads: no change (lanes wait on locks, 8.3 ms). The title's
  own frame is ~31 ms; present_wait ~9 ms is the worker's excess.
- **Reuse does not close the gap: its alternation is in present delivery** (M): with the slim landing, reuse still
  alternates (s3 lag-1 -0.76, take-by-epoch f4 -0.61) though the landing no longer amplifies it. The per-frame trace
  shows the title's PresentX cadence is even (present-to-present lag-1 +0.19) while MangoHud's host presents
  alternate (-0.61): our line hands presents to the host in pairs. A fix would pace presents on the line (work on the
  submit thread: the PM's call). `VICTORY_REUSE_RB=idle` stalled frames at 42 s and the title crashed at 77 s in its
  only run (s4; not reproduced).
- **One write watch a region (`s28l-wmerge`): much worse** (w1 p50 85): calls 4,100 -> 117 a frame but step 1 went
  8.8 -> 57 ms: Wine's scan of the spanned gaps costs, not the call count.
- **Hot view pages: worse** (s6, p50 38.8): ~425 title faults a frame on guarded view pages, but only ~15 pages fault
  at every harvest; keeping them open cost whole reads and saved no faults.
- **Ticks on the final branch** (f5, + SLIM + OPEN): p50 39.1, card work 3.1 (vs 5.2), landing 2.3x the blocks,
  lag-1 -0.16. A fresh review found three ways ticks can miss a write (root UAV bias, card-route copies, the PLACES
  cache across remaps): ticks numbers count for speed only.
- **Two runs stalled and then the title aborted** (both with experimental settings; none of 20+ runs of the default
  or best configurations): s4 (`VICTORY_REUSE_RB=idle`) a CPU-side stall with the card idle and nothing in flight;
  g1b (`VICTORY_PROTECT_BATCH=1`) a card hang ("card stuck": a compute batch never completed, then device lost). Both
  began at the end of the seal/first-touch fetch burst ~40-55 s in; the title's own null write ~30 s later ends the
  run. No counter ties either to its setting; no holder line is printed for a CPU stall (a watchdog line would be
  the next step).

**Defaults on `close-28` since `add7b32`:** `VICTORY_LAND_SLIM` and `VICTORY_LAND_OPEN` on unless `0` (a test pins
it); `=0` both gives the old landing exactly. Everything else built tonight is off.

**Next (for the PM).** The worker's serial work at 27 harvests (write watch ~166 calls a harvest, guarded views
~1,550 protect calls a frame, ~425 title faults a frame on view pages); fewer harvests only once presents reach the
host evenly (pacing presents on the line: the PM's call).

**The PM's decision (2026-12-01, after speed check 1a, section 33).** The slim landing and the pre-open go to main, on
by default (`VICTORY_LAND_SLIM` / `VICTORY_LAND_OPEN` on unless `0`), with the diagnostics (`VICTORY_FRAME_TRACE`,
`VICTORY_LAND_SPLIT`, off): cherry-picked from `close-28` (`ced1128`, `1c7b2c8`, `413c82b`, `add7b32`). Everything else
built in 2.8l stays on its opti branch, off: step-4 defer and reuse take-by-epoch and the ticks stress mode on
`close-28`; `s28l-hot`, `s28l-views`, `s28l-watch`, `s28l-wmerge`.

## 33. Speed check 1a (2026-12-01, after 2.8l). The new core beats the old core at the house: p50 35.7 vs 43-46, p99 53-56 vs 94-97

Speed check 1 (section 26) rerun unchanged on the new core of 2.8l, to gate the merge to main. Builds: `lean-sc1r-new`
(release, `close-28` abf4149 = code add7b32 + run-only 61d58ec: the slim landing and the pre-open on by default, P on
by default) and the original `lean-sc1-old` binary (the old core, frozen: the same control). Four headless house
runs, 300 s, `--headless lean-house`, fresh `frozen-house1`, config LEAN3, alternated: `20261201-062645-sc1r-new1`,
`-063157-sc1r-old1`, `-063707-sc1r-new2`, `-064219-sc1r-old2`. New core with speed check 1's five switches only
(`VICTORY_TRANSLATE=1 VICTORY_ROOT_VIEW_MB=1 VICTORY_COMPARE=1 VICTORY_HANG_CHAIN_OFF=1 VICTORY_SEAL=1`); no new
setting given. All four ran to time, Xid 0, no device loss; the card held only the desktop. Medians over t >= 120 s by
`/mnt/M.2/gta6/victory-lean/sc1/sc1.py` (output `sc1/sc1r.jsonl`; the original runs recomputed with the same script:
`sc1/sc1r-orig-recomputed.jsonl`); card busy and RSS from the digest (whole run). All (M) unless marked.

| House, per frame | SC1 new 1 | SC1 new 2 | **1a new 1** | **1a new 2** | SC1 old 1 | SC1 old 2 | 1a old 1 | 1a old 2 | Budget (V2 s.4) |
|---|---|---|---|---|---|---|---|---|---|
| Frame p50 / p90 / p99 (ms) | 53.4 / 69.1 / 103 | 51.7 / 67.1 / 99.9 | **35.7 / 44.6 / 56.3** | **35.6 / 44.0 / 52.8** | 46.0 / 74.1 / 98.5 | 44.8 / 78.2 / 125 | 46.4 / 74.0 / 96.9 | 43.0 / 68.9 / 93.5 | < 33 in a city drive |
| Frames a second | 18.1 | 18.6 | **27.0** | **27.2** | 19.4 | 19.1 | 19.4 | 21.1 | |
| Card busy (digest, whole run) | 30 % | 30 % | 33 % | 34 % | 93 % | 92 % | 92 % | 93 % | |
| Submit thread worked (ms) | 1.24 | 1.27 | 1.26 | 1.29 | 43.6 | 42.0 | 43.2 | 41.5 | <= 5: **met** |
| Title waited on us (ms) | 0.00 | 0.00 | 0.00 | 0.00 | 8.7 at presents | 8.0 | 8.5 | 7.3 | <= 3: met |
| Our card work `card_ms` | 6.85 | 6.80 | **5.25** | **5.24** | passes 5.5, copy-back 13.8 CPU | 5.5 / 14.4 | 5.3 / 14.0 | 6.1 / 13.9 | <= 3: **not met, 1.75x** |
| of it: compare (MB / ms) | 275 / 4.28 | 276 / 4.35 | 278 / 3.01 | 278 / 2.96 | | | | | |
| of it: readback (MB / ms) | 28.4 / 1.22 | 28.0 / 1.22 | 28.8 / 1.25 | 28.8 / 1.24 | copied back 12.0 MB | 11.9 | 12.1 | 12.2 | |
| of it: page copies (MB / ms) | 60.9 / 1.31 | 54.5 / 1.18 | 53.0 / 0.97 | 55.1 / 0.99 | sent up 28.3 MB (38.0 / 8.9 ms) | 27.9 (37.1 / 8.8) | 28.4 (38.5 / 9.5) | 27.3 (35.8 / 8.1) | |
| Heap sync (slots / ms) | 66.8k / 7.1 | 68.1k / 7.3 | 66.6k / 5.67 | 66.2k / 5.89 | | | | | |
| Heap gate (ms) | 7.12 | 7.35 | 1.35 | 1.31 | | | | | |
| Harvests / sync copies | 26 / 1016 | 26 / 944 | 27 / 921 | 27 / 955 | | | | | |
| Harvest worker (ms) | 36.6 | 34.8 | 30.5 | 30.6 | | | | | |
| Texture card memory | 3.62 GB | 3.63 GB | 3.63 GB | 3.63 GB | ~7.6 GB (study C) | | | | <= old: **met** |
| Card memory in use (MangoHud) | 10.24 GB | 10.25 GB | 10.31 GB | 10.06 GB | 10.82 GB | 10.85 GB | 10.84 GB | 10.87 GB | |
| Process memory (RSS max) | 15.0 GB | 14.9 GB | 14.8 GB | 14.8 GB | 30.8 GB | 30.5 GB | 30.3 GB | 30.1 GB | |

New core, 1a only (`s28k/pace.py`, `s28l/bmed.py`): lag-1 +0.005 / +0.046 (no alternation), two-frame p50 72.1 / 72.0,
short / long frames 0.7 / 0.3 % and 0.3 / 0.3 %; worker load 0.99, its waits behind a landing 1.06 / 1.02 ms;
present_wait 9.3 / 10.3 ms; title threads' card waits 10.6 / 10.7 ms; landing 12.2 / 11.7 ms on 9.5k / 9.1k blocks
(both "light" runs: the landing's block count is ~bimodal run to run, digest 32), faults in it 0.06 / 0.07 ms;
`land_open` 85 / 83 (the new defaults active). Invariants at the end of both new runs: per-draw objects, deferred
steps, submit other, copy-back bytes, sync points, missing calls, stuck waits, scatter / compare fallbacks all 0;
first-touch fetches 135 / 132 a run. No stall, second-shard, sealed-during-step-4, card-stuck or store-dropped line.

**What it says.**
- **The frame: the new core is now faster than the old core at the house** (M): p50 35.7 vs 43.0-46.4 (-20 %), p90
  44 vs 69-74, p99 53-56 vs 94-97, 27 fps vs 19-21, with even frame times. At speed check 1 it was 15 % slower (p50
  52 vs 45). The old core's control reproduced its speed check 1 numbers, so the change is the new core's.
- Where it came from (I, from sessions 2.8f-2.8l): the harvest worker no longer waits on the card lock (S, P, and
  2.8l's slim landing + pre-open: ~1 ms behind a landing, was ~7-12), helper threads, and the heap gate (7.1 -> 1.3
  ms). About 5 ms of the 17 ms is 2.8l's (main the same night: p50 38.8-42.9).
- **Limits:** submit thread and title-waited met as before; texture memory met; **our card work 5.25 ms against 3:
  still over** (the compare is 3.0 of it; the alias decision of section 25 still open). Process memory half the old
  core's.
- **Still paced on the PC side** (M): the card is busy ~33 %; the harvest worker paces at load 0.99 (~30.5 ms of
  harvest a frame) and the title waits ~9-10 ms a frame in PresentX for it; the title's own frame is ~31 ms. Below
  that needs fewer harvests (reuse, which alternates frames until presents reach the host evenly: digest 32) or
  cheaper per-harvest OS work.

**The PM's decision (2026-12-01):** merge 2.8l's slim landing and pre-open to main as the new default (section 32).

## 34. Close of 2.8 (2026-12-01). Tuning at the house stops; Wave C starts with texture views measured

Three read-only investigations (no builds, no runs) on whether to keep tuning at the house. M / I as elsewhere.

- **The house cannot show the goal.** The title sets a 33.333 ms interval in these runs and `frame.rs` waits for each
  tick before a present; today it does not bind (`pace_wait` median 0.01 ms; 1a new1: 23 % of frames under 33, no pile
  at 33.3, mean 37.1) (M). "The title's own frame ~31 ms" is 2.8f's subtraction (54.9 - 23.2), stale: today's runs
  give 25-27 by the same subtraction, and medians do not subtract (s3: present_wait 2.65, p50 34.2). Expected house
  p50 with the worker gone: ~33.3 (I). Gate 0 put the title at <= 17.1 / 20.7 ms at the house (M).
- **The measured configuration is light.** `VICTORY_TEXTURE_VIEWS` unset (null texture slots; on, in 2.6: harvest CPU
  2x, textures 3.6 -> 7.5 GB, 30 -> 22 fps), no indirect draws, buffer/texture copies, rectangle lists, the 12-program
  chain, twins, water readback, residency moves. Card busy ~33 % against the old core's ~92 %.
- **City against house** (old core, 2.2, per frame): submissions 26 / 17, dirty 64K pages 825 / ~635, view blocks
  ~493 / ~287, remapped pages 664 / 117, write-watch resets level. Old core in the city: card 44-46 ms.
- **Reuse is not a hidden win.** s3 against s2/s2b: mean 35.0 / 37.1, two-frame p50 67.6 / 72.4, worker 30.6 / 36.5;
  f4 against f1: 37.7 / 36.5, 73.2 / 71.4. Title threads' card waits 16-17.6 against 10; landing blocks 1.9-2.2x;
  worker cost a harvest 1.37 -> 2.74 ms. Pairing (I): pieces of two frames bind to one late harvest and one pass sends
  both presents (`line/order.rs` `pass`); title waits in PresentX alternate (0.66 / 0.32) (M). A time gate on the
  present would even delivery, not add capacity: predicted p50 35-38.
- **The worker, per frame** (M): write watch 8.6 ms (4,487 calls, 1.9 us), views 5.25 (~1,549 protects, 659 pages),
  read 10.4 (card 6.0, plain 3.9, waits 1.7), readback 5.1 (labels 3.7), rest ~5.7; busy 36.4 at 27 harvests. The
  count is the design's (asks at the queue front: 23.0 a frame; b2-order 11.4), not the title's.
- **Levers left, none both measured and small:** step 1 through the helper's own scan (3-5 ms, I); views by the same
  route (M-L, only if the bound extent is small); card tiles on lanes (<= 3, I); pipelining the harvest (redesign).

**The PM's decision (2026-12-01):** 2.8 closed, tuning stops until speed check 2; Wave C starts with 2.9a (texture
views measured at the house on today's main) before 2.9. Levers: PHASE2-PLAN "Carried into Wave C".

## 35. Session 2.9a: textures on, measured (2026-12-01). Views on: p50 59 ms, worse than the old core; stopped before 2.9, to the PM

Speed check 1a's configuration on today's main (code f5b4a2a = 07804a0; run tree `s28l/run-main-new` 74e769e, release
build `lean-main-f5b4a2a`, the same exe both ways), headless house 300 s, `--headless lean-house`, fresh
`frozen-house1`, LEAN3, speed check 1's five switches. **Off** = `20261201-070831-main-f5b4a2a-sc1a` (made at the close
of 2.8 on this build; reused, not rerun). **On** = `20261201-074027-s29a-on1` (+ `VICTORY_TEXTURE_VIEWS=1`). Picture:
`20261201-074728-s29a-pic-on1` (diag build `lean-s29a-diag` of the same tree, frame capture on: not a speed run). The
old core's 1a runs are the control (section 33, not rerun). Medians t >= 120 s by `sc1/sc1.py`, `s28k/pace.py`,
`s28l/bmed.py` (output `/mnt/M.2/gta6/victory-lean/s29a/s29a.jsonl`); card busy from the digest (whole run). Two game
runs of the three allowed; the third was not spent (below). M unless marked.

| House, per frame | Off | **On** | Old core 1a (old1 / old2) |
|---|---|---|---|
| Frame p50 / p90 / p99 (ms) | 34.9 / 44.0 / 55.9 | **59.1 / 121.6 / 151.8** | 46.4 / 74.0 / 96.9; 43.0 / 68.9 / 93.5 |
| Frames a second; two-frame p50; lag-1; long frames | 27.6; 70.5; +0.03; 0.2 % | **14.0; 141.6; -0.52 (alternates); 36.9 %** | 19.4 / 21.1 |
| Landing blocks (k) / landing ms | 9.8 (light) / 12.3 | **23.6** (every 30 s window 22.8-24.5) / 26.1 | |
| Harvest worker busy / load | 35.3 / 0.99 | 57.5 / 0.80 | |
| of it: watch / views / read (card, plain) / join / readback | 8.3 / 5.1 / 10.5 (6.3, 3.9) / 1.2 / 4.9 | 9.7 / 10.2 / 21.5 (11.2, 9.8) / 6.7 / 4.8 | |
| Helper lock waits; title threads' card waits | 1.5; 10.6 | 6.8; 15.3 | |
| present_wait | 9.0 | 15.3 | 8.5 / 7.3 (title waited at presents) |
| Heap sync (slots / ms) ; heap gate (ms) | 65.4k / 5.6 ; 1.2 | 81.4k / 12.7 ; 4.9 | |
| Harvests | 26 | 26 | |
| Submit thread worked | 1.27 | 3.64 | 43.2 / 41.5 |
| Our card work `card_ms` (compare MB / ms) | 5.20 (277 / 2.97) | 6.17 (348 / 3.78) | |
| Card busy (digest, whole run) | 33 % | **61 %** (65-81 % in the 30 s windows after 120 s) | 92 / 93 % |
| Texture card memory (`texture_card_mb`) | 3.63 GB | **7.19 GB** (room 7 GiB reached from t 30 s: "filled textures are refused") | 5.1 GB at the house (written 1.9 + filled 3.2, `s29-cen1`); ~7.6 GB (study C) |
| Card memory in use (MangoHud) | 10.07 GB | **11.98 of 12.28 GB, from t 30 s on** | 10.84 / 10.87 GB |
| Texture uploads | 0 | 11.6 MB a frame | |
| Process memory (RSS max) | 14.7 GB | 17.4 GB | 30.3 / 30.1 GB |

Both runs ran to time, Xid 0, no device loss, no stall or card-stuck line; invariants 0 (per-draw objects, deferred
steps, submit other, copy-back bytes, sync points, missing calls, stuck waits).

**Where the cost comes from (M, from the texture and descriptor lines, last 10 s windows).**
- **Every texture slot is made at every sight.** Texture views that are made are never put in the key cache
  (`descriptor/fast.rs`, R). On: 9,499 texture slots made a frame (off: 2, and 8,998 texture-null cache hits), at
  2.6 us each; the pool's make time 26 -> 73 ms of thread time a frame, compare 5.8 -> 14.3; sync 4.6 -> 14.1 ms of
  wall a frame (176 -> 543 us a sync). Slots made by byte copies 64k -> 78k a frame.
- **The textures thrash the budget.** 9,264 textures alive (off: 1,188), 6.6 GB at the end (filled 3.15 + written
  3.45) against the 5,000 MB budget: in 10 s 1,556 made, 1,878 evicted, 1,240 made again; over the run 87k made, 79k
  evicted, 38k re-made; 8,626 slots null from eviction at the end. So the picture also loses textures to eviction
  (slots null until re-made), and ~11 MB a frame goes up again.
- **The card is full.** The core's own card memory besides textures is ~6.4 GB (off: 10.07 - 3.63); with 7.2 GB of
  textures that is past the 12 GB card, and MangoHud reads 11.98 GB from t 30 s on. Card busy doubles (33 -> 61 %,
  up to 81 % late in the run). How much of that is real texture sampling and how much is memory pushed off the card
  is not separated (I: both).
- **The landing doubles.** 23.6k blocks a frame in every window, from the first scene second. That is above both
  classes seen so far (light 7-10k, heavy 17-18k), so the views probably cause it (I, one run: more shader output
  changes once textures are real). Even against the heaviest views-off run on record (2.8l d2, p50 40.5), on is +18 ms.
- The worker still paces (busy 57 ms against a 59 ms frame), with the card now close behind it. Translation's submit
  thread goes 1.3 -> 3.6 ms (still within 5).
- Written textures: the new core holds 3.45 GB of them with views on or off, against the old core's 1.9 GB (2.5's
  policy never evicts written ones).

**The picture (M, by eye; grid `/mnt/M.2/gta6/victory-lean/s29a/pic-grid.png`, against the old core's `v2a-X1`).**
With views on, everything 2D draws with the right textures: the intro art (the same art as the old core's frame 512),
the loading-screen art, and in gameplay the HUD bars, icons and money font. With views off (2.8e's picture run) those
frames are blank or grey. **The 3D world is black with views on too** (only a few highlights), so the textures of the
3D scene cannot be judged yet. The cause is coverage, not textures: the translate line leaves out the scene's
indirect draws (off run: 1.33 M indirect draws left out against 198k direct draws drawn; on: 870k against 139k), plus
~44k "memory by address" and ~680 buffer-texture copies (2.9's scope, R/M).

**What it says.**
- **Texture views on cost ~24 ms a frame at the house** (p50 34.9 -> 59.1, +69 %), and the frame alternates. That is
  worse than the old core (43-46): **the stop rule fires; 2.9 does not start before the PM decides.**
- The third run was not spent: a second views-on speed run could not bring p50 under 43 (on is +18 ms even against a
  heavy views-off run), and the picture run answered the one open question that could change the decision.
- **The 1a frame is lighter than "the house" suggests.** It draws almost none of the 3D world: no textures and no
  indirect draws, which are ~6 in 7 of the scene's draws. 2.9 adds them on top of today's views-on cost, and they
  will name more textures. The new core's 35.7 against the old core's 43-46 compares a frame without the 3D world
  against one with it.
- **Named causes, each larger than a setting (not built here):**
  1. Made texture views bypass the key cache: ~9.5k makes a frame, ~46 ms of pool time and ~9.5 ms of sync wall
     a frame more (M). Fix shape: cache made texture views by record key with the texture's generation, so a slot
     re-made from a record seen before is a descriptor copy (as buffer views are).
  2. Texture room against the card: the 7 GiB room plus the core's ~6.4 GB other card memory is past 12 GB, and
     the 5 GB budget is under the house's working set (~6.6-7.2 GB), so it thrashes (M). This is 2.11's residency
     policy (lane C order, texture room sharing the card with the mirror), needed now rather than at the city.
  3. Written textures held at 3.45 GB against the old core's 1.9 GB (M): 2.5's policy never evicts them.
  4. The landing's 2.4x blocks with views on (M, cause I): the landing and the compare grow with real textures.
- Settings that exist (`VICTORY_TEXTURE_BUDGET_MB`, `VICTORY_TEXTURE_ROOM_MB`) trade card fullness against churn; they
  were not tried (a measurement session, stop rule fired).

**For the PM.** The texture-view policy and default: (a) keep views off as the speed baseline and fix 1-3 first, in a
session before 2.9 (my recommendation: views are needed for any picture, and indirect draws will multiply what they
cost); (b) let 2.9 build coverage with views off and take textures after; (c) views on by default now (59 ms, card full).

Ledger: the 2.5 exit row "texture card memory not yet compared with the old core's" is removed (compared above); the
texture-view default row and the room row carry the numbers.

## 36. Session C3: the compute chain (2026-12-01). Not fixed; both open leads ruled out, and card-side ordering with them; the box is spent

Wave C row C3, timeboxed to one session and three game runs. Run trees and the check script are in
`/mnt/M.2/gta6/victory-lean/c3/` (`run1-tree`, `run2-tree`, `run3-tree`; run-only, never merged). All three runs:
`--headless lean-house`, fresh `frozen-house1`, LEAN3, `VICTORY_TRANSLATE=1 VICTORY_ROOT_VIEW_MB=1 VICTORY_COMPARE=1
VICTORY_SEAL=1`, **`VICTORY_HANG_CHAIN_OFF` not set**, texture views off (as in 2.8c/2.8e), 600 s asked. M unless marked.

| Run | Hypothesis tested | Change (only this) | Result |
|---|---|---|---|
| `20261201-082657-c3-run1-on` | Lead 2: a gate met by order puts producer and waiter pieces of different title queues back to back on the one host queue with nothing between them | A global barrier (SYNC_ALL -> SYNC_ALL, ACCESS_COMMON, the old core's `place::wait_for_all`) at the head of every piece's host list (~240 a frame; 32k counted in the last 10 s window) | **HUNG** frame 4,772 (~260 s), card-stuck in the chain (11 programs, batch 101 behind), Xid 109 then 31 |
| `20261201-083455-c3-run2-on` | Lead 1: the heap sync's CPU stores into the shader-visible host heap (VK_EXT_descriptor_heap) rewrite slots a sent, unfinished batch still reads | Before every harvest's descriptor sync the harvest worker waits until the card has run everything sent (waited at 35k of 66k syncs, 64 s in all); piece barrier off | **HUNG** frame 3,715, card-stuck in the chain with only 4 batches waiting, Xid 109 then 31 |
| `20261201-084550-c3-run3-on` | A hazard between dispatches inside a piece that the title's barriers do not cover (the dispatch marks' ordering without their copies or their time) | Run 1's piece barrier + a global barrier before and after every translated dispatch | **HUNG** frame 1,277 (~60 s), card-stuck in the chain, Xid 109, 31, device loss |

**What that rules out** (added to sections 23-24):
- **Lead 2, cross-queue pieces with no barrier: ruled out** (run 1). Every piece ran after everything sent before it
  was done and visible; our own lists (harvest copies, readbacks, compare) already sit between SYNC_ALL barriers.
- **Lead 1, heap slots rewritten while the card reads them: ruled out** (run 2). No sync wrote a slot while any sent
  batch was unfinished. The title running far ahead of the card is ruled out with it (4 batches waiting at the hang).
- **Card-side ordering of any kind: ruled out** (run 3, with 2.8e's h1 and h2). Every translated dispatch ran alone,
  after all earlier work and before all later work, at all access. The chain still hung, earlier than in any run.
- So the dispatch marks' clean run (2.8e `m1-on1`, one run, 6,297 frames at ~10.5 fps) cannot have worked by
  ordering. Left: the time they added (the card ran at about half speed), their extra card writes, or luck (one
  run; hang frames seen so far are 1,255-5,706). Not separable without more runs.

**What is left (I, for whoever takes it up; not tested here).** The chain reads data the console never gives it, and
the cause is not when the card runs it. That points at *what* the chain is fed:
1. **Its inputs as data.** The loop counts come from title memory (constant buffers, per-dispatch upload memory, and
   buffers earlier dispatches fill by atomic appends). The memory layer may hand the chain a value the console would
   not: a card result that has not landed yet when the title's CPU reads or rewrites around it, a CPU upload of a page
   over card-written bytes (the "last sent" path, section 17), or a root view that reaches memory the old core's 64 KiB
   cap never let it reach (`VICTORY_ROOT_VIEW_MB=1` here; the old core caps UAV root views at 64 KiB).
2. **The time the card takes** (only if 1 is clean): a race between the title's CPU and a card result, which the
   marks' half speed would hide.
The cheapest next step costs no extra run of its own: in a diagnostics build, have the card-stuck report read the
chain's loop-count inputs (the root constant buffer and the per-dispatch upload words of the stuck dispatch) from the
mirror and from title memory, and print both. A garbage or differing count names the input and the layer that fed it.

**Not merged.** The piece barrier (commits fa07aad, 34e7592, reverted on the branch) fixed nothing and costs a global
barrier per piece; the run-2 and run-3 changes were run-only. Code on `main` is unchanged by C3.

**Consequence for Wave C.** The chain stays off (`VICTORY_HANG_CHAIN_OFF=1` stays in the run line) and is a named
gap at the parity check: the title's per-frame chain of 12 compute programs (~24 dispatches a frame at the house) is
not run, so whatever it produces for the frame is missing on the new core.
## 37. Session C2: fit on the card (2026-12-01). Built (a)-(d); the house does not fit with margin; two causes larger than a setting, to the PM

Code 8d7a829 + review fixes 32dccd8; run tree `/mnt/M.2/gta6/victory-lean/c2/run-tree` (1a1d8a0 = 32dccd8 + run-only core-new),
release build `lean-c2a`. One game run of the two allowed: `20261201-083952-c2-on1`, headless house 300 s, fresh
`frozen-house1`, LEAN3, speed check 1's five switches + `VICTORY_TEXTURE_VIEWS=1` (2.9a's on run, `074027-s29a-on1`,
is the before). Ran to time, Xid 0, no loss or stall; invariants 0. Old core still builds (`lean-c2-old`, diag). Native
tests 333 pass. One fresh-eyes review before the run (no bugs; two fixes taken: `R` committed whole if it cannot be
reserved, a failing memory query not repeated at every texture made). M unless marked.

### What was built (R)
- **(a) The system's budget.** `cardmem.rs` asks DXGI (`QueryVideoMemoryInfo`, local segment, the card side's adapter
  by LUID) for the process's budget and use, at most every 250 ms and each second for the line. The budget line ends
  with `texture_remakes`, `texture_refused`, `card_budget_mb`, `card_used_mb` (beside `texture_card_mb`); the
  `texture` 10 s line adds `room_mb` and `written_first_use`.
- **(b) Written textures at first use.** A render-target / depth / UAV texture's host copy is made at the first
  `texture::of_resource` for it (a `OnceLock` on the resource), the lookup that view making, list translation and
  presents already did. Nothing new is looked at per draw.
- **(c) Texture budget and room follow the system.** `cardmem::texture_lines`: textures get what the rest of our card
  memory leaves of 90 % (budget) and 95 % (room) of the system's budget, floor 512 MiB; the env settings still fix them
  when set; the fixed 5,000 MB / 7 GiB only when the system does not answer.
- **(d) The compare's `R` sized to use.** `R` is a reserved buffer; 64 MiB steps of card memory are mapped as slots are
  handed out (`compare::Slots::grow`, at least 256 slots ahead, on the harvest thread, queue-ordered before the sync
  list that fills the slot).

### The run (M)
| House, views on | 2.9a on (before) | **C2 on1** | Old core 1a |
|---|---|---|---|
| System's budget for the process / our use (DXGI) | not asked | **11,040 / 10,887 MB at t 295 (98.6 %)**; 10,951 at t 120 | budget 10.3-10.5 GB (study C) |
| MangoHud card memory | 11.98 GB from t 30 s | avg 11.1, peak 12.0 GB | 10.84-10.87 GB |
| Host textures (`texture_card_mb`) | 7.19 GB | 5.25 GB (filled 1.55, **written 3.45**) | 5.1 GB (written 1.9 + filled 3.2) |
| Texture budget / room (followed) | 5,000 / 7,168 MB fixed | ~4,100 / ~4,630 MB | |
| Re-makes | 38k a run; ~1.2k / 10 s | 4,843 total, **0 a 10 s window after t 200** (bursts at t 120 and 180-190) | |
| Filled refused | refused from t 30 s | **~10-27k refusals a 10 s window all run, 1.02 M total**; ~7.8k slots null | |
| Compare card memory | ~1,065 MiB | **580 MiB** (`R` 512 of 1,024 MiB; 7,877 slots; grew 7 steps at t 47-48 s; `ref_no_room` 0) | |
| Mirror bound | ~3.0 GB, rising | 3.2-3.35 GB, rising (~1 MB/s, as views off) | |
| Frame (recorded only, not judged; cost arriving) | p50 59.1 | p50 44.4, p90 53.4, p99 69.7; land_blocks 11.5k | 43-46 |

### What it says
- **Under the system's budget, but without margin** (98.6 %). The 4 % saved is the compare (-0.5 GB) and the filled
  textures the policy now refuses; the textures give way, not the rest.
- **Churn stopped as re-makes, came back as refusals.** Filled textures are 1.55 GB against a working set of ~3.15
  (2.9a): the policy cannot evict below the written 3.45 GB, so the room is full of written textures and filled ones
  are refused at every ask. Mandate's "no thrash" is not met in spirit; slots stay null (picture loses textures).
- **(b) saved nothing.** `written_first_use` 1,196 by t 100 s: every written texture is asked for within load, so
  first use as this core can find it (a view made over it, a list naming it, a present) is creation in effect. The
  old core's 1.9 GB comes from its own `hosted()` asks (`victory-gpu` `resource.rs`); which of its callers delay
  them was not traced (I: draw-time recording among them). **Delaying further would need first use found per draw,
  which the mandate forbids: stopped here and reported (C2 row).**
- Textures 5.25 GB: just over the old core's 5.1, with the filled side starved.
- Accounting check (I): `card_used_mb` 10,887 = textures 5,247 + mirror ~3,200-3,350 + compare 580 + ring 256 + rest
  ~1.5 GB: the parts add up. Not reconciled: MangoHud's whole-card average (11.1 GB, desktop included) is below
  DXGI's 10.9 GB for us plus ~1.1 for the desktop (averages over the whole run against late values). The lines did not
  rise as use rose (no sign of the feedback the review warned of).

### Named causes, larger than a setting (to the PM / design gate)
1. **Written textures 3.45 GB, never evicted, all asked at load (M).** Options are design-level: let idle written
   textures go (their contents are card-only: going means losing them, unless written back or re-made cleared when
   the title's next use rewrites them whole), or make view slots of written textures without a host copy until a list
   names the texture (a null view until then: a picture risk). Either is the PM's.
2. **The mirror binds every address ever named, never releases (R + M; part (e) below).** 3.2-3.35 GB at the house and
   rising ~1 MB/s with views on or off.

### Part (e), offline (no fix)
- **Mirror rise (R/M).** Tiles are bound by buffer creation (`bind_soon`), buffer views (`make_resident`),
  translation's root / vertex / index views, title copies, the placed descriptor heap and the upload arena; nothing
  unbinds (`Card::bind_many` only adds; `Resource::drop` does not unbind; heap tiles are a cursor, never reused).
  Regions (15) stay constant after load: the rise is the title's sub-allocators reaching new addresses inside the same
  regions. Slope after t 120 s: 0.83 MiB/s views on, 0.99 views off (2.9a runs). Make-up (I): ~a third title buffers,
  two thirds memory reached only through views (the loose memory the old core left in PC memory).
- **Landing 2.4x with views on (M, cause I).** A landing block is a 256-byte block the compare finds changed
  (`land_blocks` = `compare_blocks_found`). On / off: blocks 23.6k / 9.8k, compared MB 348 / 277, tiles 5.4k / 4.3k,
  card tiles told 7.8k both, declared written bytes +5 %, `ref_no_room` 0, overflows ~250 blocks. Blocks per compared
  MB 68 / 35 and store runs 5.5x: **more bytes really change** once shaders sample real textures (with null textures
  outputs were constant frame to frame). Not `R` filling, not more declared tiles. In C2's run the blocks were 11.5k
  (refused textures sample null again: I).
- **City estimate (all I).** Budget 9.2-10.5 GB (11.0 in this run). Before filled textures: written 2.4-3.5, mirror
  3.7-4.6 (house 3.2 scaled by the city's dirty pages 825/635, or study C's sizes summed, plus drift), compare 0.55-0.75,
  ring 0.27, rest 0.4-0.6 = **7.3-9.7 GB, leaving 2.9 to -0.5 GB for filled textures** (old core in the city: 2.6 and
  churning). **The city fits only with textures giving way; at the high end, or if the mirror keeps creeping through a
  drive, it does not fit.** Largest unknown: the mirror's city size (±0.9 GB); next, written textures.

**For the PM.** C2's exit is not met: the house is under the system's budget at 98.6 % with filled textures starved.
What is left is not settings: written textures (cause 1, a policy decision with picture risk) and the mirror's growth
(cause 2, release or priority order at the design gate). Run 2 was not spent: no setting could close a gap of
~2-3 GB, and the decision is the PM's.
## 38. Session C1: texture views made once (2026-12-01). Rebuilds of cacheable views gone; exit not met: ~4.1k uncacheable texture makes a frame remain and the sync wall did not move; to the PM

**Built (R; `N/descriptor/`).** Made texture views enter the record-key cache, keyed by record key **and the host
texture's serial** (`round::TextureMark`; `KeyTable::put_texture`, `forget_texture`). A slot made from a record seen
before is one descriptor copy (`book::Session::quick`, `HostWrite::show_texture`): under the cache shard's lock the
hit asks 2.5 for the texture by serial (`texture::by_serial`; a texture let go leaves the registry, one made again has
a new serial), checks the record was not released (`record::gone_for_good`, review 1), copies, keeps the texture in the
slot (`host.rs` `keep`, so `evict_textures` nulls it when it goes) and touches it, with the texture held across copy
and keep (2.5's sweep lets go only what nothing else holds). A stale entry is forgotten and the plan path makes the
slot. The plan path (`Session::texture_view`) makes a ready texture's view once into the cache; waiting, missing or
unmade views (no host copy, no twin) are the null and **never cached**. Texture entries are never in the lock-free memo.
`texture.rs` `make` split into `resolve` + `write`. Views off: unchanged (the new branch is gated on `views_on`).
Descriptor line: `texture_view_hits / _puts / _stale / _hit_ns`, and (after the run) `texture_not_made: no_host_copy
no_twin waiting` per frame.

**Exactness (M).** Native: 331 pass (3 new: key-table cases; hit / evicted / re-made / waiting / no copy / no twin /
not keyed / released record; an 8-thread churn stress with textures let go and made again under it). Mutations: 10 of
10 caught (no liveness check, waiting cached, memo hands out texture views as plain views, put ignores the serial,
stale entry not forgotten, hit as a plain copy, hit leaves the slot evicted, unmade view cached, forget drops another
texture's entry, freed slots not reused); one equivalent mutant (noting texture entries in the memo: its encoding
already reads as empty). Windows type check clean. Harness proofs (`c1-all`, `c1-ht-off`, `c1-ht-on`): views,
constants, copies, mirror, textures pass; heaps passes every exactness case, fails its speed cases as before (`house`:
issue #7, at 2.8l's numbers; `house_pre` only with views on, where pre-rounds are off by design). The harness has no
real texture views through heaps: the hit path on the real stack is shown by the game run only. Fresh review: no
defect in the six properties asked (no let-go or older texture on a hit, keep with no gap, waiting never cached, memo,
slot bookkeeping, lock order); one behaviour change found and fixed (a released record would have shown, and through
the touch kept alive, a texture the old path left null).

**The run (one; plan written before: `/mnt/M.2/gta6/victory-lean/c1/runs-plan.md`).** `20261201-085842-c1-on1`, build
`lean-c1-c5c9014` (release, c5c9014 + run-only core-new), 2.9a's on configuration exactly. Ran to time, Xid 0, no device
loss, no stall, invariants 0. Medians of the 10 s descriptor lines over t >= 120 s (`c1/dline.py`; digest 35 used last
windows, so its 4.6 / 14.1 read here as 6.0 / 12.4):

| House, per frame | Off (sc1a) | 2.9a on | **C1 on** |
|---|---|---|---|
| Texture slots made by the plan path (`textures`) | 7.5 | 9,718 | **4,134** |
| Texture view hits / puts / stale | - | - | **5,821 / 73 / 0** |
| ns a texture hit / a plan-path texture make | - | - / 2,362 | 1,026 / 2,377 |
| Slots made from byte copies | 68.9k | 80.2k | 84.1k |
| Sync wall a frame (ms), us a sync | 6.0, 230 | 12.4, 474 | **12.4, 473** |
| Thread ms a frame: compare / make | 8.3 / 31.9 | 13.0 / 66.4 | 15.3 / 61.4 |
| Budget line: heap_sync_ms / heap_gate_ms | | 12.7 / 4.9 | 12.1 / 5.8 |
| Textures (10 s): made / evicted / refused; alive; card MB | | 1.6-2.3k / 1.8k / 0-1.8k; 9.3-9.6k; 6.6 GB | 1.4-2.0k / 1.0-1.6k / 0.7-3.6k; 10.4k; 7.0-7.2 GB |
| Frame p50 / card memory (cost arriving, not judged) | 34.9 / 10.1 GB | 59.1 / 11.98 GB | 70.3 / 11.99 GB |

**What it says.**
- **Cacheable views are no longer rebuilt** (M): 73 puts and 5.8k one-copy hits a frame, 0 stale hits. A hit costs
  ~1.0 us of thread time against ~2.4 us for a make.
- **Exit not met** (M): 4,134 texture slots a frame still take the plan path, ~4.06k of them not puts, so their results
  are the uncacheable kind (no host copy, waiting for upload, no twin), repeated at every sight. Which of the three was
  not counted per frame in this run (counters added after it, commit 2729d0c; C2's exit run on main will print them).
  Not refusals by room alone: those were 5-26 a frame (I). And the sync wall did not move (12.4 ms against off 6.0):
  make thread time fell only 66 -> 61 ms, compare rose 13.0 -> 15.3 ms, and byte-copy slots rose by 4k a frame. While
  any slot keeps a texture, every record of a dirty tile is compared (`sync.rs`, the `keeping / evicted` branch: what
  tells a texture it is still wanted). Where the wall goes past thread time on the pool is not separated (I).
- The frame read 70 ms against 2.9a's 59 on the same configuration. It is recorded, not judged (Wave C rule 1). One run
  each, card full in both, textures still thrashing (C2's scope).
- **Named, larger than a setting (to the PM, not built here):** (1) the ~4k uncacheable texture makes a frame: the split
  first (no extra run needed: C2's exit run prints it), then the fix depends on which. "No host copy" under the room is
  C2's; "waiting" is 2.5's upload timing. A negative cache would be wrong, because `retexture` and uploads must make
  those slots again. (2) The compare on the texture path, which walks every record of every dirty tile while textures are
  kept (2.6's `seen_again` design). Its share of the 6.4 ms wall gap is unmeasured.

## 39. Session C9: the compute chain, second box (2026-12-01). Not fixed; the diagnostic is built but named nothing; two leads refuted; the box is spent

Wave C row C9, timeboxed to one session and two game runs. Run trees: `/mnt/M.2/gta6/victory-lean/c9/` (`run1-tree`,
`run2-tree`; run-only, never merged). Both runs: diag builds, `--headless lean-house`, fresh `frozen-house1`, LEAN3,
`VICTORY_TRANSLATE=1 VICTORY_ROOT_VIEW_MB=1 VICTORY_COMPARE=1 VICTORY_SEAL=1`, chain on (`VICTORY_HANG_CHAIN_OFF` not
set), texture views off (as C3), 600 s asked. M unless marked.

**Built (merged, diagnostics builds only, off unless asked; two fresh reviews, every finding fixed):**
- **Chain probe** (`VICTORY_CHAIN_PROBE=1`, `N/list/probe.rs`): every chain dispatch keeps its root constants and, for
  each buffer it reads or writes (root CBV/SRV/UAV, buffer views of its tables), the address, mirror place, reach to its
  region's end and the title's first 1 KiB at translation. The card-stuck report prints, per view, the title's bytes at
  translation, the title's bytes now and the card's bytes now, read through a copy queue of its own, because the host
  queue is the stuck one. It adds no card work.
- **View check** (`VICTORY_VIEW_CHECK=1`): every view address a shader takes out of a descriptor (`USER_VIEW_ADDRESS`,
  a root word read from the heap at translation) is read again at every send of its recording, and the ones that differ
  are counted and logged.

**Offline, before the runs (R, from the code):** the brief's 64 KiB cap is a misreading (digest 36 carried it). The old
core caps **root constant buffers** at 64 KiB (`G/draw.rs` `root_view`, the non-SRV path). The new core already does the
same (`ROOT_CBV_BYTES`). The old core binds root **UAVs and SRVs** as one-view tables reaching to the title buffer's end,
with no 64 KiB cap. What does differ: the old core's tables are **bounded** (a read past the end gives 0, a write past
it is dropped). The new core's root descriptors are not (ledger, `N/pipeline/root_layout.rs`). `VICTORY_ROOT_VIEW_MB`
only sets how much is located, made resident and told written. It does not bound what a shader reaches.

| Run | Hypothesis (stated before) | Change | Result |
|---|---|---|---|
| `20261201-102341-c9-run1-on` | The PM's: a root UAV reaches past 64 KiB into memory the old core never let it reach. Wrong if it hangs with root UAVs capped at 64 KiB | Root UAVs capped at 64 KiB (run-only `VICTORY_ROOT_UAV_KB`) + chain probe on | **600 s clean**, 8,074 frames, Xid 0. **The cap never ran**: no dispatch at the house binds a root UAV (its once-line never printed). So the run was in effect the probe alone, and the probe had nothing to print |
| `20261201-103910-c9-run2-on` | The chain is fed view addresses read from the descriptor heap at translation (the list's close) that the slots no longer, or not yet, hold at send (the old core read them at submission). Wrong if no chain view address differs | View check on, probe off (normal translation timing, so a hang can come) | **HUNG** ~196 s (frame ~2,939), card-stuck in the chain (both stuck batches: chain programs only), Xid 109 then 31, then a null write in the title. **The view check found no view address taken at all**: no program at the house uses `USER_VIEW_ADDRESS`. Refuted |

**What that settles:**
- **The 64 KiB root-UAV cap: ruled out**, first by the code and then by run 1. Nothing at the house binds a root UAV,
  and the old core has no such cap.
- **View addresses resolved at translation: ruled out** (run 2). The chain takes none.
- **The diagnostic named nothing.** The probe was on only in the run that did not hang. Run 2 was meant to bring the
  hang back, so the probe was off there. In hindsight the probe should have ridden on run 2 too. Its cost is CPU work at
  translation, not card work.

**One pattern, for whoever takes it up (I, small numbers).** The chain has run 600 s clean in two runs: 2.8e `m1-on1`
(marks) and C9 run 1 (probe). Both were diag builds that added **CPU work on the translation worker at the chain's
dispatches**. Marks add a lock and a name per dispatch; the probe adds descriptor lookups and a 1 KiB title read per
view. Without that, diag builds hang: 2.8e `c1-nomarks` at ~263 s, C9 run 2 at ~196 s. So do release builds: C3's three
runs, 2.8c, 2.8e. Card-side ordering was ruled out in C3, and this points the same way: at a race on the CPU side between
translating the chain's recording and the title writing what that translation reads. Two clean runs out of about
fifteen with the chain on is still compatible with luck. The probe's title reads could also touch the memory layer's
guards. Next, at no run cost: the probe on in every chain-on run, so the next hang prints its inputs. Then one run with
the probe's CPU work kept and its reads removed (a sleep of the same length), which would tell timing from
memory-touching.

**Consequence for Wave C.** The chain stays off (`VICTORY_HANG_CHAIN_OFF=1` in the run line) and stays the named gap at
the parity check. No wider fault in the memory layer was found. None was cleared either: the probe never saw the card's
copy of the chain's inputs at a hang.

## 40. Session C8: textures the old core's way (2026-12-01). Built (b) and (c); the house is at 92 % of the card budget, not <= 90; refusals down 9x but not ~0; filled textures churn at the floor; one cause larger than a setting, to the PM

Code 43069cd (counter) + 984efbc, 02b7466, a087114 (review), d4efdaa (proof); run trees `/mnt/M.2/gta6/victory-lean/c8/run1-tree`
(aebbafb) and `run2-tree` (50ea7e6), each + run-only core-new. Builds `lean-c8-main1`, `lean-c8-new1` (release),
`lean-c8-diag`. Three game runs of three, each 300 s headless house, fresh `frozen-house1`, LEAN3, c2-on1's switches
+ `VICTORY_TEXTURE_VIEWS=1`; plans written before each (`c8/runs-plan.md`). All ran to time, Xid 0, no loss or stall;
invariants 0. M unless marked.

### Run 1, the owed C1 + C2 run (`20261201-101809-c8-main1`, main + the asker counter)
- **The uncacheable texture makes are not room refusals.** Plan-path texture makes 4,171 a frame (t >= 120 median):
  `no_host_copy` 4,118, waiting 3, no_twin 0 (puts 51, hits 5,728; sync 10.7 ms). Room refusals were ~50 a frame, and
  no host creation failed. The lookup finds no resource object: I, the title's null views (resource 0), steady across
  C1, C8 run 1 and run 2 (~4.0-4.1k) whatever the room. Those slots are rightly null; they are only never cached (ledger).
- **Written textures by first asker:** shader views 1,009 (3,054 MB), unordered views 176 (386), targets / clears 3
  (109). Alive and never named by a list, present or unordered view: 79 (685 MB). So (b) as the row has it could save
  at most ~0.69 GB (3.45 -> ~2.77 GB), not reach the old core's 1.9.
- Card 10,514 / 11,035 MB (95.3 %); textures 4.9 GB (filled 1.26); 518k refusals a run; 8.3k re-makes.

### What was built (R)
- **(b) Written textures made when named** (`texture::Ask::makes_written`, `look`, `at_by`): a list op (barrier,
  targets, clear, copy, resolve), a present, an unordered view or the bench makes the host copy; a shader view (resource
  or placed) of one not made gets `Looked::Unnamed(wait_id)`: the slot is written null and waits in the heap's
  `policy::Waits` (beside upload waits, by serial); the first maker's ask signals `textures_ready(wait_id)` after the
  texture can be found, and the next sync makes the slot (the sync takes its ready list once at its start; the review
  checked there is no lost wakeup). A shader view takes a written texture a placed view made, never makes one. Nothing
  is asked per draw. Barriers no longer ask for filled textures (they neither make nor grow them).
- **(c) Filled textures by the old core's room rules** (`policy::admit`, `keep`, `desc::base_level`, `reducible`):
  made from the first level their views show (the old core's `base_level`: whole blocks, tail); whole under a 2 GiB floor
  or under 90 % of the system's budget with 1.5 GiB kept for written textures counted as used; past that smaller
  (largest side 1,024 / 512 / 256 under 95 / 98 % / above), refused only at 99 % of the budget really in use; textures
  that cannot be smaller (not 2D one-slice block-compressed with levels) are refused past 90 %. Smaller copies carry
  `HostTexture::base`: views shift their levels (`desc::shift_levels`), uploads and spans use host indexes, list copies
  and resolves of them are left out (counted). A view of larger levels grows the copy (replaced under its key; old slots
  nulled into `redo`, retired after landing) when the room admits it. Idle times the old core's (600 s / 5 s / 1.5 s by
  88 / 95 %, down to 85 %, near the budget never below the floor). `cardmem::Sample` carries the textures at the
  system's answer, so "others" is not skewed by textures made since.
- **(d) measured, not built** (run 3).
- Exactness: native 351 pass (new: the policy tiers and edges, the cut, base levels, the view shift, `written_ask`,
  `Waits`, wait ids, the asker table with a UAV-first texture); mutations 20 of 20 caught (`c8/mut/run.py`); Windows
  type check clean; harness: views, constants, copies, mirror PASS, textures PASS with views off and on (its target
  case was stale since C2 and now checks C8's rule), heaps fails its speed cases as before (#7). One fresh review before
  the first run of new code: no lost wakeup, no deadlock; taken: a growth admitted once and a failed one keeps the copy
  (its key was being refused), a shader view could still make a written texture through a race with the sweep (now it
  only takes one there is), smaller copies refused by `sub_ok`, the card sample read whole. Not taken: the floor under
  88 % (the old core's floor is for making only), pruning waits for never-named textures (ledger).

### Runs 2 and 3 (`20261201-105819-c8-new1`; `20261201-110840-c8-ring1` = run 2's build + `VICTORY_RING=upload`)
Medians t >= 120 s (`sc1/sc1.py`), last values where marked.

| House, views on | Run 1 (main) | **Run 2 (C8)** | Run 3 (C8, ring in PC memory) | Old core 1a |
|---|---|---|---|---|
| Card used / system budget (DXGI, MB) | 10,514 / 11,035 at end (95.3 %) | **9,943 median, 10,159 at end (92.2 %)** | 9,993 median, 9,979 at end (90.6 %) | budget 10.3-10.5 GB |
| MangoHud card memory, median / max (GB) | 11.70 / 11.99 | **10.99 / 11.21** | - / 11.07 | 10.84-10.87 |
| Written textures (MB) | 3,452 | **2,768** (listed 1,118, only unordered views 1,649, neither 0) | 2,785 | 1.9 GB |
| Filled textures (MB, end) | 1,255 | **2,048** (= the floor from t ~200) | 2,244 | 3.2 GB |
| Filled refused, a run; a 10 s window late | 518k; 13.9k | **60.6k; 0.2-2.1k** (top 0, not reducible 59.4k) | 60.2k; 1.8k | |
| Re-makes, a run; a 10 s window late | 8.3k; 0 | 59.9k; ~1.0k | 67.0k; 2.2k | |
| Smaller for room (saved MB); from first shown level; grown | - | 10.2k (1,338); 107.7k; 14.9k | | |
| Slots null from eviction (end) | 7.8k | 9.5k | 9.2k | |
| Descriptor: plan-path texture makes; no_host_copy; unnamed waits; sync ms | 4,171; 4,118; -; 10.7 | 4,100; 3,981; 11; 10.4 | | |
| card_ms; page_copy_ms | 5.78; 1.18 | 5.85; 1.21 | **6.97; 2.28** | |
| Frame p50 / p90 (recorded, not judged) | 46.3 / 59.5 | 47.3 / 59.4 | 48.6 / 61.6 | 43-46 |

### What it says
- **Written textures 3.45 -> 2.77 GB**, as run 1 predicted; shader views now make none. **1.65 GB of them are held by
  unordered-view slots alone** (never named by a list or present). The old core's unordered-view slots waited too; with
  them waiting the written side would be ~1.1 GB (I, from the split), under the old core's 1.9. The row has unordered
  slots make (a texture written only through tables, with no barrier naming it, would otherwise never be made): the
  choice is the PM's (below).
- **The card: 95.3 -> 92.2 %, not <= 90 %.** Our card memory besides textures is ~4.9-5.4 GB (mirror ~3.3, compare 0.58,
  ring 0.26, rest); with written 2.77 and the 2 GiB filled floor that is ~92 %. The old core's rules then do what they
  say: filled textures stay at the floor and the rest is made smaller (10k copies, 1.3 GB saved) or refused when it
  cannot be (59k, ~200 a second late). **Refusals 9x fewer, not ~0; re-makes not ~0**: textures are made whole under the
  floor and let go back to it (~100 re-makes a second): churn at the floor against a ~3.1 GB filled working set.
- **(d) The ring in PC memory is cheap but buys no margin by itself:** +1.1 ms of our card work a frame (card_ms 5.85 ->
  6.97) and page_copy_ms 1.21 -> 2.28, far under my estimate from 2.8b's copy rate (~25 ms, I, wrong). Card use did not
  fall: the texture policy gave the 256 MiB to filled textures (2,048 -> 2,244 MB) as its rules say. Not made default
  (the ledger's ring row is the PM's).
- The ~4k `no_host_copy` a frame is not texture memory (above); the sync wall (10.4 ms) is unchanged by C8.
- Picture: not looked at (Wave C rule 1: frame recorded). Expected effect (I): fewer null slots for want of room, smaller
  mips on ~10k textures, a frame of null on growth and eviction re-makes (9.5k slots null from eviction at the end).

**For the PM.** (1) Unordered-view slots: wait as the old core's did (written ~1.1 GB, I; risk: a texture written only
through a table never made) or make as now (2.77 GB). (2) The card stays near 92 % until our other card memory gives
way: the mirror (~3.3 GB, the design gate) is what is left once written textures are settled. (3) The ring in PC memory:
+1.1 ms card work for 256 MiB; worth taking only together with a cap on what textures may take of what it frees.

## 41. Session C4: indirect draws (2026-12-01). The 3D world draws; indirect dispatches hang the card in a title program and stay out; the frame goes black past ~frame 1800 for another cause

**In short.** `ExecuteIndirect` and indirect mesh dispatches run, each record bounded first by the old core's batched
clamp, ported (`N/indirect.rs`, `N/list/translate/host/indirect.rs`). At the house ~1.1 M indirect draws and mesh
dispatches run per 10 s with none left out, and the clamps cost ~1.1 ms of card time a frame (`clamp_ms`, in
`card_ms`). The first gameplay frame shows the 3D world's shapes. Two things are left, both larger than this row:
(1) **indirect dispatches** hang the card in one of the title's own programs (not in our pass), so they are left out by
default (~1.5k a frame, counted `off`); (2) from ~frame 1800 on the **whole present is black** (HUD included) with
indirect draws on. Not judged here: the cause is not in the clamps (the run stays live, records are bounded and none
refused).

**Built (M: code, tests, proof).**
- **Preparation commit** (merged alone first, `16f352a`): `N/list/translate/host.rs`'s calls in one file per family
  (`host/{state,bind,targets,barrier,copy,draw,indirect}.rs`), every line checked moved unchanged.
- **The pass:** the old core's `batch::SOURCE`, with one source (the mirror, read through four 4 GiB windows: records in
  the first 16 GiB), jobs of one group (64, tied by a compile-time assert), and a list's first pass zeroing its budget,
  so the resubmitted list starts each run whole. The bounds, the budget (2^27 a host list), and the batch-end rules are
  the old core's (`Batching`: dispatches mark a batch written, storing draws and copies end it, the title's waits end a
  written one, a draw after dispatches waits).
- **Made once:** the pass pipeline, four command signatures (one argument, 32-byte records), and an arena of 8,192
  chunks (scratch 18 MiB of card memory, tables 8.1 MiB of upload memory, timestamps). A batch takes a chunk from a free
  list, held with the translation until it goes. Nothing per draw (`per_draw_objects` 0), nothing on the submit thread.
- **Card time:** stamps around each pass, read at the list's landing (`Landing::Clamps`): `clamp_ms` (also in
  `card_ms`), `clamp_drain_ms`, `clamp_passes`, `clamp_refused` on the budget line; the translate line counts `indirect
  ran`, passes, placed, `not run`, and the left-out reasons.
- **Exactness:** 8 native tests (table, batch rules, the CPU model of the pass, budget); 15 mutations of them, all
  killed (one survived the first round: a case at 2^23 vertices was added). Proof `indirect` on the card
  (`scripts/p2/selftest.sh … --only indirect`): 16/16 checks, driver lines 0. It checks every kind bounded as modelled
  from two windows, budget saturation (one refused), a list with two passes sent twice (second pass continues the
  budget, the second run starts whole), and real `ExecuteIndirect` dispatches reading shared, unfilled and run records
  (53 of 53 groups). The proof's first run caught a real bug (the constant buffer named `Pass`, an HLSL keyword: the
  shader did not compile). One fresh review before the first game run: nothing serious; its three low findings fixed
  (executions placed and not run counted, `JOBS` tied to the one group, zeroing with no jobs).

**Runs** (M; headless house 300 s, fresh `frozen-house1`, LEAN3 with `c8-main1`'s eight switches; 4 game runs + 1 void):
- `c4-pic1`: **void** (my brief: LEAN3 does not carry the switches, so translation was off).
- `c4-pic2` (diag, all kinds): the clamps came up and ran (300-500 passes a second, `clamp_ms` ~3); the card stopped at
  t ~61 s, Xid 109, then 31; the run crashed at 95 s.
- `c4-pic3` (diag, + `VICTORY_MARKS=1`): the same hang at t ~58 s. The marks name it: an **indirect dispatch of the
  title's program `3b471c122be79b3e`** has started and not finished (recording 21, dispatch 8; the one before it,
  `9146291b38ea9ce1`, finished). The mark is written after our pass has finished, so the pass is not what hangs; the
  dispatch's group counts are bounded. So the program loops on its inputs (I), the same kind as the compute chain's hang
  (digest 36). The recordings holding it also hold mesh pipelines (I: the mesh path's culling work).
- `c4-pic4` (diag, `VICTORY_INDIRECT=draw,mesh`): **300 s, no hang, Xid 0.** Indirect ran 0.9-1.3 M per 10 s, `not
  run` 0-2, layout / no-clamp / arena full / unmirrored 0, `clamp_refused` 0. Frame 1500 (gameplay, HUD on) shows the
  3D world's shapes: a lit building face, wall panels, furniture against a night sky (grid
  `/mnt/M.2/gta6/victory-linux/runs/20261201-110330-c4-pic4/frames/`). **Frames 1800 to the end are black, HUD
  included** (max pixel 0 from 2048 on).
- `c4-rel1` (release, the final default: draw and mesh), the cost run, against `c8-main1` (main with views on, release,
  C8's first run), medians t >= 120 s by `sc1/sc1.py`:

| House, per frame (cost arriving, not judged) | `c8-main1` (before) | **`c4-rel1` (after)** |
|---|---|---|
| Frame p50 / p90 / p99 (ms); fps | 46.3 / 59.5 / 148.0; 19.7 | 48.1 / 57.3 / 86.7; 20.3 |
| Card memory (MangoHud) median / max (GB) | 11.70 / 11.99 | 11.77 / 11.78 |
| `card_used_mb` / `card_budget_mb` (last line) | 10,514 / 11,035 | 10,760 / 11,020 |
| `texture_card_mb`; `texture_refused` (since start) | 4,908; 518k | 4,300; **11.8 M** |
| `card_ms`; of it `clamp_ms` (median); `clamp_passes` a frame | 5.78; - | 6.74; **1.08**; 115 |
| `heap_sync_ms` / `heap_gate_ms` | 10.1 / 4.3 | 17.7 / 9.5 |
| `texture_upload_mb` | 10.2 | 0.0 |
| Indirect a 10 s: ran / left out | 0 / 1.46-1.85 M | 1.07-1.14 M / 0.30-0.32 M (dispatches, `off`) |
| `stuck_waits` (since start); invariants | 0; 0 | 1; 0 |

Both runs predate C8's texture policy (merged after them, digest 40): the texture rows and card memory will read
differently on today's `main`; the clamp rows do not depend on it.

**What it says.**
- **The clamps are cheap and safe:** ~1.1 ms of card time a frame for ~115 passes (the design's estimate: ~1 ms), no
  record emptied by the budget, no hang from them in three live runs.
- **Indirect draws name many more textures**, and the room is full: filled textures refused 23x (C8's scope), and
  uploads stop. The heap sync wall grows ~7.5 ms (more texture slots). As the plan said, the frame gets worse before
  the gate; here p50 is about even and the tail is better, which is not judged.
- **Left, to the PM, each larger than a setting:**
  1. Indirect dispatches (`VICTORY_INDIRECT=1`) hang the card in `3b471c122be79b3e`. The program, not the clamps, loops
     on its inputs (I). Its inputs likely come from work still left out (the compute chain, memory by address). This is
     C9's question; until then they stay out (ledger), and the mesh records they would write are not written (I).
  2. The black frame from ~1800: the whole present, so not a 3D-only coverage gap. Candidates (I, not tested): the
     exposure readbacks among the buffer-texture copies left out (C5's row), a twin read (C7), or textures refused at a
     full room (C8). The first look belongs in C5 or C6's picture tooling.
  3. Not done: indirect executions with a count buffer (none seen: `layout` 0), records past the mirror's first 16 GiB
     (none seen: `unmirrored` 0; the mirror's capacity is 128 GiB), indirect `DispatchMeshX` (none asked: `mesh-x` 0).
- Exit of the row: the 3D world draws (frame 1500), but not held; indirect left out is 0 for draws and mesh, not for
  dispatches; the clamps' card ms are on the budget line; the resubmitted list's budget is re-zeroed (proof `again`).

## 42. Session C6: small picture items (2026-12-01). The black present is the exposure swinging, not C6's: castable views bring the daylight back, the exposure readbacks (C5) are what is left; four items built, one moved to the carried-over list

Code b5e0864, 60b4f1d (review 1), d67c09b, 684a1ae, 75989c3, bf9ea0b (review 2). Run trees `c6/run1-tree` (60b4f1d) and
`c6/run2-tree` (bf9ea0b), each + run-only core-new. Builds `lean-c6-diag1`, `lean-c6-diag2`. Two game runs, each 300 s
headless house, fresh `frozen-house1`, LEAN3, c4-pic4's eight switches with `VICTORY_INDIRECT` at its default (draw,
mesh), frame captures; plans written before each (`/mnt/M.2/gta6/victory-lean/c6/runs-plan.md`). Both ran to time,
Xid 0, no loss, stall or card-stuck line. M unless marked.

### The black present: cause found offline, then two runs, one hypothesis each
- **Offline (C4's `c4-pic4`).** The present is not wholly black: the interface plane (money) still draws at 1800+, only
  the scene is black. Frame 1500 is wrong before it goes black: a night sky with stars and a blown-out beige veil where
  the old core (`v2a-X1`, same save) shows a sunlit afternoon at 1200-2100. Two of C6's items fit: the ambient
  stand-in (without rays the probe resolve leaves the sky's light and other memory in its image, and a brown veil in the
  air; I) and castable views (the title samples its sky, sky-probe and bounced light through R9G9B9E5 views placed over
  R32_UINT textures its compute shaders write; in the new core those views had textures of their own filled from title
  memory, R). The irradiance cache's shading is issued through indirect dispatches (off): named as the fallback.
- **Run 1 `20261201-114809-c6-pic1` (stand-in only).** The passes ran (~2.3k of each role over the run, none failed to
  compile; 2.8k role dispatches not followed, all "other tables" on the air program). Still black (1500-2220 luma <= 2);
  the frames that draw are night-like. **The stand-in alone is not the cause.**
- **Run 2 `20261201-120037-c6-pic2` (+ castable views, re-translation, scaled present).** The cast probe passed
  (1.0 / 0.5 / 0.25 read back as written); 122 textures made castable, ~6k placed views shown on the written texture,
  20 not cast, 0 refused. **The daylight is back**: the lit frames are day-coloured sky and fog, not night. But the
  scene now swings between all-black (luma 0-1, 33 of 52 captures) and flat blown-out white (luma 218-249, clip 56-86 %,
  at 1680, 2160, 2850, 3450, 3750, 4096), never settling (sheet `/mnt/M.2/gta6/victory-lean/c6/pic-c6p2/pairs.png`).
- **What is left is the auto-exposure, and it belongs to C5 (I, strong).** A swing of the whole scene between black and
  white while the interface plane is steady is the exposure, not light or coverage. Its feedback runs through the
  exposure readbacks, which are among the buffer-texture copies the new core leaves out (710 in the last 10 s of run 2;
  C4 named them). C5's row (copies, readbacks) removes that gap; its first picture run will show whether the exposure
  settles. Not tested here: fixing it is C5's work in code C10 is changing, and a third run would only restate it.

### Items (R: code; M: runs)
- **The ambient stand-in** (`N/ambient.rs`, forked; `host/draw.rs` `ambient`): roles classified when a container is
  first seen (`Shader::ambient`); after a direct dispatch of a role's program its passes are recorded on the same host
  list through the title's own heap slots (the host heap keeps the title's slot order: the GPU handle is the slot's,
  nothing made); passes and two buffers made once. The old core's "light kept" gate, set at recording, became a card-side
  check (`cells[CELLS].a`), as translation runs on several workers (review 1). Counted on the translate line. Ledger row
  removed. M: runs in both runs.
- **Draws lost from the resubmitted list** (`translate.rs` `again`, `Recorded::again`): a translation that missed
  pipelines still being made notes them; once they have settled, the recording still lives 2 s on and the line has
  unfolded it twice, a worker translates it once more and later submissions run that one (an atomic count at unfold is
  the only submit-thread addition; review 2 made it the condition, as a kept recording not submitted again may name
  freed objects). **Not seen to trigger: "translated again" 0 in run 2**: the resubmitted list's first translation
  missed no pipeline that was still being made (the house's pipelines are prewarmed by the library), or it was left
  out for another reason. Ledger row removed (the mechanism is there and counted; the PM may want it kept as a
  ledger watch instead).
- **The scaled compose plane** (`host.rs` `show`, `compose.rs`): a scene presented alone in another shape is drawn
  scaled by the composer with a null interface view, black only when no view of its format can be sampled (said once).
  Not seen at the house (the title presents two planes there). Ledger row removed.
- **Castable views** (`N/cast.rs`, forked; `texture` `committed`, `at_by`; `resource` create and drop): written R32_UINT
  textures of unordered access made castable to R9G9B9E5 after the old core's probe; a view placed in R9G9B9E5 over one
  of the same shape (dimension, size, levels, layers) shows it by its own rules (C8: waits until named), the source held
  by a reference across the lookup (review 2). Other pairs keep their own texture (the old core copied for them, card
  work per read: not brought back). Ledger row narrowed to that, for the PM if a run shows other pairs mattering.
- **Filled textures with plane != 0 or in the XOR swizzle modes**: neither once-line appears in any December house run,
  and the old core uploaded neither. Not a gap against the old core: the row moved to "carried over from the old core".
- Exactness: native 363 pass (new: roles, images by role, cast pairs and the address index); Windows type checks clean
  with and without diagnostics. Two fresh reviews before the runs. Review 1: the KEPT gate (taken), slot bounds (taken),
  the heaps' device (taken), static tables in the stand-in's root signature (inherited from the old core, not legal
  D3D12 but fine on vkd3d-proton: noted). Review 2: two use-after-free races (taken), a panicked second translation
  replacing the first (taken); not taken: a placed view made before its source exists keeps its own texture until the
  title makes the view again, the cast texture's starting layout against the legacy state 0x40 (vkd3d tolerates it),
  an sRGB lone scene drawn darker (none at the house).

### Picture tooling (about 30 minutes; works, with one caveat)
`/mnt/M.2/gta6/victory-lean/tools/picpair.py <reference run> <run> --out <dir> [--anchor A,B] [--step N] [--count K]`
(outside the repository: the asset policy refuses Python files there; kept beside `sc1.py`). Pairs two runs' captures by
presents since each run's first gameplay capture, writes a side-by-side sheet and a table of luma, PSNR and mean
difference. Runs to capture with: `VICTORY_CAPTURE_FRAMES` every 60 frames over 900-2400 and every 150-300 after.
Caveat: the automatic anchor (first capture at or after frame 1000 with luma >= 40) can take a bright loading-art frame
(run 2: 1080); give `--anchor` when it does. `tcompare` is for capture replays (presents and checksums) and was not
used. Reference: the old core's `v2a-X1` (frozen-house1, captures every 300); a denser old-core capture run would line
the moments up better (not spent).

### Cost arriving (recorded, not judged)
card_ms median 8.47 (run 1), 8.28 (run 2; C4's release run 6.74, diag builds here); MangoHud card memory median 10.9 /
11.1 GB (peak 11.3).

**For the PM.** (1) The black scene is the auto-exposure swinging: C5's exposure readbacks are next, and C5's first run
should be a picture run. (2) Castable views are on (122 textures, probe-gated): the sky and probe light now reach the
lighting. (3) Re-translation never triggered at the house: keep it (cheap, counted) or drop it.
## 43. Session C10: results before signals (2026-12-01). The defect is real and fixed behind a setting; both hangs remain with it fixed; the fix makes the title wait ~55-60 ms a frame; to the PM

Wave C row C10. Branch commits `1d918d8` (fix, test, counter, texture split) and `46251cc` (review fixes). Run tree
`/mnt/M.2/gta6/victory-lean/c10/run-tree` (+ the run-only "app default core-new" commit; never merged). Runs: diag build
`lean-c10-diag`, `--headless lean-house`, fresh `frozen-house1`, LEAN3 with C8's switches (`VICTORY_COMPARE`,
`NO_WATCHDOG`, `ROOT_VIEW_MB`, `SEAL`, `SHADER_LOOP_LIMIT=256`, `TRANSLATE`, `TEXTURE_VIEWS`), 600 s asked. M unless marked.

**The defect (R, then M natively).** A batch's fence sets, values and timestamps landed with the batch, but its card
results reach title memory with the readback of the *next* harvest (`narrow`). Told "done" in that window, the title
loses a store two ways: a store of the old value equals "last sent", is not sent up, and the late landing stores the
card's value back; any other store is overwritten by the late landing.
- **Native test first** (`harvest.rs` `c10_a_title_store_after_its_batch_is_told_done_ends_as_the_titles`): the title
  stores the old value before the next scan, or another value after it and before the readback lands, in the four
  spine modes. **On today's order the title's store was lost in all 8 cases** (title memory and mirror end as the card's
  older value). With the fix: kept in all 8. The test runs the real `Hold` and `Results`, and asserts the old path still
  loses all 8.
- **In the game (M, run 3, fix off):** the new counter fired, 20 times, 1,150 bytes in 79 s (one second had 1,089): title
  stores no harvest had read, overwritten by an older card result. So it happens at the house, but it is small.

**Built.**
- `VICTORY_RESULTS_FIRST=1` (off by default; ledger). `narrow::Results`: a ticket per batch that wrote, held once per
  handed set, moved to the harvest that takes it, held again at the lowest open ticket by a carry (no room, a compare
  overflow), let go at `Landing::Harvested` for takes up to its epoch, or at once when a harvest made no readback entry.
  `line::landing::Hold`: signals wait (in order) until the tickets issued when they were put have landed; the landed
  value stays below the first held one, so the line still meets them by order. With it on, a harvest is asked behind
  every batch that wrote, and for carried ranges while a signal is held.
- **The counter** `land_clobber_bytes` (`VICTORY_CLOBBER_COUNT=1`): bytes a landing stores where title memory differs
  from what the harvests had read ("last sent" at the landing's `through`), via `Store::over` in all three landing
  paths. Also in the card-stuck report, with the hold's state.
- **The probe** (C9's) on in the chain-on run.
- **The texture split**, on the texture line: written textures held by unordered-view slots alone, by the state the title
  created them in.
- Exactness: 368 native tests. 15/15 mutations killed; the tracker's own test found a real bug first (several sets of one
  batch shared one hold). The harvest stress gained hand-overs on a signal: 1,200 exact with the hold, and the old path
  fails it. One fresh review: nothing blocking; two should-fix holes fixed before the runs (a queue's signal put at an
  already-landed value lost "met by order" while held; carried ranges with no landing to come were never asked for
  while a signal waited), plus five low items. Not covered natively: the line's own wiring (`flush` → `put_keeping`,
  the worker's resolve, the landing's wake-ups); there is no line stress on `main` (it lives on the reuse branches).

**Runs.**

| Run | Stated before | Result |
|---|---|---|
| `20261201-121613-c10-chain1` | Chain on, fix on, probe and counter on. Wrong if it hangs in the chain | **Hung** ~305 s (frame 3,813), both stuck batches chain programs only, Xid 109 then 31. Counter 0 bytes all run. The probe: 18 chain dispatches; their title inputs mostly unchanged from translation (6 views differ: title-written inputs and landed results); the card's copy could not be read (the copy queue did not finish in 5 s) |
| `20261201-122807-c10-ind1` | Indirect dispatches on (`VICTORY_INDIRECT=1`), chain off, fix on, marks on. Wrong if it hangs in the title program | **Hung** ~53 s: an indirect dispatch of `fc5e66f8f873d3bb` started and not finished (the one before it, `9146291b38ea9ce1`, finished, as in C4). Counter 20 small events (1-2 bytes, one area) with the fix on: title stores racing a batch still on the card |
| `20261201-123106-c10-off1` (spare) | Chain on, fix **off**, counter on: does the defect fire at the house, and the cost pair | Counter **1,150 bytes** (above). The run ended at 83 s in a title access violation (no card stuck, Xid 0), so no window past 120 s |

**What it says.**
- **The defect is real and the fix is exact, but it is not what hangs the card.** Both hangs came back with it on: the
  chain at ~305 s (within the 196-263 s seen before for comparable builds, I), indirect dispatches at ~53 s (C4: ~58 s).
  The counter shows the title barely writes into card results in flight at the house (0 with the fix, ~1 KB a minute
  without it).
- **The cost is large (cost arriving, not judged, not tuned).** With the fix: ~130 signals held a frame, ~1,050 ms of
  hold summed a frame (~8 ms each), `present_wait_ms` median 55-61 against 34 with it off (different windows: off1 ended
  at 79 s), `title_wait_ms` 0 in both (the title waits in `PresentX`, not on fences). Frame p50 97 ms with the fix (diag,
  chain on, t 120-305 s); no like-for-like frame without it (off1 crashed early). One readback later is about one batch
  later: each signal waits for a harvest and a batch to pass.
- **Texture count for the PM (C8's unordered-view question):** written textures held by unordered-view slots alone,
  by the state the title created them in: **writable 0, common 853 (1,619 MB), read only 0** (chain1); 932 (1,840 MB) all
  common in ind1. No barrier ever names them (one would count them as "named by a list"). So the title writes them only
  from the COMMON state (implicit promotion), never after a transition: making them wait would leave real unordered
  writes with no host texture (I).

**For the PM.** (1) The fix stays on the branch behind its setting: exact, but ~55-60 ms a frame of waiting at the house
is too much to turn on by default unchanged; options: on as is (correctness first), or bring a batch's written ranges into
its own landing (a readback per batch, the cost 2.8 removed), the design gate. (2) Both hangs, with the probe: the chain's
title inputs do not change under it; the card's copy of them was not readable at the hang. Next cheapest look (I): read
the probe's card copy before the hang (a snapshot at send) rather than after it. (3) The unordered-view textures: all
created COMMON; wait or make stays your choice, with that fact.
## 44. Session C5: copies, readbacks, memory by address (2026-12-01). The exposure read-backs run and the scene still swings: the exposure theory as stated is refuted; the water read back built; memory by address stopped at the PM's condition (its stores have no known write set)

Wave C row C5. **Not merged (rule 5):** branch `c5-copies` on opti, head `aa5f968` (copies `7c44035`,
`43e292e`, `3db9352`, `cd7e58c`, `11f037c`; water `c64e05d`, `24d3b87`; ledger rows of both `aa5f968`). Run trees `/mnt/M.2/gta6/victory-lean/c5/run{1,2,3}-tree`
(+ the run-only core-new commit). Run plan with each run's statement written before it: `c5/runs-plan.md`. M unless marked.

### Item 1: copies between a buffer's placed footprint and a texture
- **Built.** `CopyTextureRegion` with one side a placed footprint runs on the card at list position (`host/copy.rs`,
  `list/translate/footprint.rs`, `memory/card.rs` `record_texture_into` / `record_texture_from`), at the title's own
  offset and pitch, nothing repacked:
  - texture -> buffer, buffer mirrored: straight into the mirror, then the footprint's span goes as a card-route title
    copy's destination (`onto_mirror`, shared with `copy_on_card`: told card-written, read back right after, landed
    against "last sent", so row ends the copy does not write are not stored);
  - texture -> buffer, buffer in **no mirror region** (all of them at the house: the title's CPU-side buffers): into
    readback staging at a place meeting the host's footprint placement, landed whole as a title copy into unmirrored
    memory is (the old core's semantics), only when the bytes the copy writes are one run (`Footprint::written`);
  - buffer -> texture from the mirror. **From memory no region covers: left out, counted (`unmirrored up`)**: the old
    core uploaded it from title memory at submission, a CPU step the mandate forbids there.
  - Placement: D3D12's 512 / 256, or the element where the host copies with unrestricted pitch (`D3D12_OPTIONS13`:
    true on this stack); power-of-two elements only (the mirror keeps addresses modulo 64 KiB); a one-row footprint
    takes any pitch (the exposure's are one row each). Depth textures, element or block-shape mismatches, smaller
    copies: left out, counted by reason on the translate line.
- **Exactness.** Native 378 (footprint words, span, placement, written run, staging place); mutations 20/20 killed (one
  survivor in round 1 gave a test); card proof `footprints` (new): 16/16 byte-exact both ways on a tile-bound reserved
  buffer with sentinels, aligned and not, a box, a corner, across a 64 KiB tile, driver lines 0. Two fresh reviews:
  nothing serious; taken: 12-byte elements and pitch on the element, block shape, the title's own format sizing the
  span (3-byte console depth), the live mip count. Not taken (ledger): a staged copy whose entry cannot be made leaves
  its copy in a freed staging piece (as `record_copy`).

### The picture runs (one hypothesis: the exposure settles once its read-backs run)
| Run | Result |
|---|---|
| `20261201-130839-c5-pic1` | **Did not test it**: every buffer-texture copy (730-785 / 10 s) found its buffer in no mirror region and was left out. Fix: the staging route above |
| `20261201-132223-c5-pic2` | Read-backs made: `back` 324-350 / 10 s, all staged (~2 a frame: the 5x1 and 1x1 RGBA32F); left out 486-525 / 10 s, all `unmirrored up`. **The scene still swings**: black (luma 0-4, most captures) and blown-out white (224-254, clip 54-99 %) from the anchor on; picpair vs v2a-X1 mean difference 86-134 at every moment (`c5/pic-c5p2/`), as C6's run |

**What it says.** The exposure does not settle with its CPU read-backs made, so the theory as C6 stated it is refuted
(the read-backs were real and are now done exactly). Other legs of the exposure's feedback, each left-out work, named
and not chased: the per-frame compute chain (`HANG_CHAIN_OFF`, parked), indirect dispatches (parked), memory by
address (below), and the copies into textures from unmirrored memory (~25 a frame).

### Item 2: the water read back
- **Built** (`texback.rs`, forked; `host/water.rs`; `card.rs` `record_texture_back`; `readback.rs` `texture_entry`):
  textures of the old core's four water kinds made with unordered access are noted where translation already looks
  up a program's declared unordered entries for buffer writes (one record look-up, non-water resources skipped for
  the rest of the recording); at a piece's end every subresource goes into readback staging in the piece's own list;
  the landing tiles them into the texture's title memory in the console layout (`Layout::tile`, the uploads'
  `detile` inverted), keeping bytes the subresources do not cover. Layout and footprints made once per host copy.
  A target dies with its resource and when other memory comes over its range (made, freed, remapped).
- At the house (run 1, counted at creation): 32 water-kind textures, 8.36 MB.
- **Run `20261201-133403-c5-rel1` (release): it did not fire.** 32 water-kind textures made, 0 read backs noted
  or left out all run, no water landing; ran to time, Xid 0, no crash. Their writes never reached the look-up (I,
  not tested): the ocean's unordered views are views placed on memory without a resource object (common at the house:
  C6 counted ~6k placed views), which the look-up does not match, or the programs that write them are among the
  left-out work. Telling the two apart takes a counter and a run: the PM's call (no picture effect at the house).
- Exactness: native (no Windows-free test reaches the landing: `tile` is the inverse of the uploads' proven `detile`);
  one fresh review: nothing serious, four low findings taken (release and aliasing kill the target, entry before the
  copies, non-water look-ups once a recording); not taken: a release racing the landing itself (as the old core).

### Item 3: memory by address: stopped at the PM's condition
- Run 1 counted the by-address users translation leaves out: **50.5-55.8k draws and dispatches per 10 s, of which
  11.0-12.4k can store by address** (`stores_by_address`; ~60 a frame at ~19 fps).
- The readers alone are of no use: the structures they walk are shipped packed and unpacked in place by the
  structure builder's own stores (old core, `G/memory.rs` header), so without the stores the readers read packed data.
- The stores go through pointers taken from memory at run time: no write set exists before the dispatch. Under the
  readback rule (every card write is read back, digest 17) that is "everything the directory maps might have
  changed". **Stopped and reported, not built.** The old core avoided it by keeping structure pages card-only (never
  read back; only the builder's stores into small named title buffers came back): an old-core mechanism, the PM's.
- Options for the PM (I): (a) the old core's rule: structure pages card-only, the builder's named small buffers read
  back; (b) the programs log the pages they store to (as they log faults) and the next harvest reads those back, one
  batch late like the narrow readback (a new mechanism, no find pass); (c) stay left out (the scene's ray-traced
  structures stay unbuilt; the ambient stand-in covers the light).

### Cost arriving (recorded, not judged)
| | `c5-pic2` (diag, captures) | `c5-rel1` (release) |
|---|---|---|
| readback_mb a frame | 29.6 | 28.7 |
| land_ms | 11.46 | 16.7 |
| card_ms | 7.15 | 6.55 |
| card_used_mb | 9,953 | 9,924 (MangoHud median 10.97 GB) |
| frame p50 / p90 (ms) | - (captures) | 47.7 / 61.0 (20.2 fps) |

For orientation only (other tree): C4's release run `c4-rel1`: readback 29.1, card_ms 6.74, frame 48.1 / 57.3. The
read-backs add no measurable volume (under 100 bytes each). Invariants 0 in every run (per-draw objects, deferred
steps, submit-thread work, copy-back, sync points).

**For the PM.** (1) The exposure does not settle with its read-backs: the next candidates are parked work (chain,
indirect dispatches, by-address) or the ~25 a frame copies into textures from unmirrored memory (the old core's CPU
upload at submission). (2) Memory by address: a/b/c above. (3) Merge: the copies and the water read back are exact,
reviewed and on by default, but the row's exit (left-out 0) is not met (`unmirrored up`, by-address) and the water
read back never fired at the house: both stay on `c5-copies` (with their ledger rows) until you say. (4) The water
read back: a counter run, or leave it for the city.

## 45. Session G1: knock-out on the old core (2026-12-01). The scene's black is indirect dispatches: the old core leaving them out goes black and stays black; no piece left out makes the white phase

Wave C, the design gate, row G1. **Not merged (rule 5):** branch `g1-knockout` on opti, head `746b70f` (switches
`b4abe8e`, review fixes `b4b10cd`, `VICTORY_KNOCKOUT_FROM` `746b70f`); builds `lean-g1b` (b4b10cd) and `lean-g1c`
(746b70f), diag, old core. Run plan with each run's statement written before it, and the reads:
`/mnt/M.2/gta6/victory-lean/g1/runs-plan.md`; picture pairs `g1/pic-*`. M unless marked.

**The switches** (`crates/victory-gpu/src/knockout.rs`, diagnostics only; `VICTORY_KNOCKOUT=chain,indirect,address,
upload,twins|all`, `VICTORY_KNOCKOUT_FROM=<frame>`; counted per frame on a `knockout:` line). Each leaves out what
the new core leaves out, by the new core's own rule: the chain's twelve programs, direct and indirect (`HANG_CHAIN`);
indirect dispatches, kinds 2 and 105 (indirect draws and mesh run, as `VICTORY_INDIRECT`'s default); draws and
dispatches of programs with `SLOT_MEMORY` / `SLOT_FAULTS` (new core `bind`); every copy from a buffer's placed
footprint into a texture (main leaves them all out; C5's branch, all of them at the house), the destination's
bookkeeping kept; twins: kept with their bookkeeping and end states, every copy between the sides and every plane pass
left out. One fresh review before the knock-out runs: chain, indirect, address sound; upload (first written as "no
card copy at that place", the wrong set, and skipping the destination's bookkeeping) and twins (skipping the depth
texture's end state at a list's close) fixed as above. With the switches off the fixes change nothing, so the
baseline (built before them) stands.

**Runs** (9, the PM lifted the cap; 120 s headless house, fresh `frozen-house1`, LEAN3, captures every 60 frames
900-3000, compared with `picpair.py` against `g1-base`, anchor 1140 both):

| Run | Left out (a frame, t >= 60 s) | Picture at the house |
|---|---|---|
| `141119-g1-base` | nothing | Lit afternoon, steady: luma 133-134 from 1140, a step to 91-101 near 2300 (as the old reference run) |
| `141512-g1-all` | chain 27, indirect 473-624, address 0 (caught first by chain / indirect), upload 3, twins 16-20 | **Black at every capture 900-3000** (luma 0-2), HUD drawn (icons lose their colour); no white phase |
| `141842-g1-chain` | chain 26-28 | Lit, steady (137-139); **the islands' trees and the plants by the rail are gone** |
| `142055-g1-indirect` | indirect 482-566 | **Black, the same as all five** (luma 0-1 at every capture); no white phase |
| `142353-g1-address` | address 13-15 | Lit, steady, ~10 darker (122-124): the glow on the blinds gone, the water a darker teal, foliage lit differently (I: the ray-traced light) |
| `142307-g1-upload`, `143141-g1-upload2` | upload, from the start | **The title does not load:** crashed in its own code at 38 s (access violation) and at 7 s (an assert); no other run crashed (I: it needs the copies at load) |
| `143325-g1-upload3` | upload 2.9-3.1, from frame 1000 | Nothing visible (PSNR 19-21 dB vs base, as run to run; luma 133-137) |
| `142605-g1-twins` | twins 16-24 copies and passes | Nothing visible (PSNR 20-24 dB vs base; luma 133) |

**What it says.**
- **The scene's black is indirect dispatches** (M on the old core). Left out alone, they turn the scene black from the
  first gameplay frame and it stays black; nothing else left out comes near. The old core's 14 by-address reads a frame
  are indirect dispatches too (with them out, the by-address line is gone). The new core leaves them out because they
  hang the card in a title program (C4, digest 41): the picture needs exactly the work the hang blocks.
- **The white phase is not missing work** (M: no knock-out, alone or all together, made a white frame on the old core).
  The new core's swing is black (explained above) plus a white phase of its own (I: a new-core fault, not named here).
- Other pieces, each visible but not the swing: the chain draws the vegetation; memory by address gives the light its
  colour (~10 luma); the copies from title memory are needed to load, not at the house; twins kept alike change nothing
  at the house.
- Not measured: anything past 120 s, the city. Indirect draws and mesh were never left out (they run on both cores).

**For the PM and G2.** (1) Parity at the house needs indirect dispatches, so the hang (parked) is on the picture's
path; the chain and memory by address are next by visible effect. (2) The white phase belongs to the new core: a
picture session on the new core with indirect dispatches still out should find why it goes white instead of staying
black. (3) The upload copies are needed at load: the new core loads without them, so it differs from the old core
there (I).

## 46. Session S0: the hold, measured (2026-12-01). In a like-for-like pair the hold costs +4.6 ms of frame p50, inside the noise floor set before the runs but the same sign in every block; +5 harvests and +7 ms of worker a frame. The split: the card writes only inside buffer objects, and two thirds of the mirror is loose memory

Wave C row S0 (`WAVE-C-GATE.md` section 5). No change to the core. Build `lean-s0-rel`: release, `main` f9a1c0b + the
run-only "app default core-new" commit. Headless house, 300 s, fresh `frozen-house1`, LEAN3 + c5-rel1's eight switches
(`COMPARE`, `HANG_CHAIN_OFF`, `NO_WATCHDOG`, `ROOT_VIEW_MB=1`, `SEAL`, `SHADER_LOOP_LIMIT=256`, `TRANSLATE`,
`TEXTURE_VIEWS`). Medians over t >= 120 s by `/mnt/M.2/gta6/victory-lean/s0/s0.py`. Each run's purpose was stated
before it ran (`s0/runs-plan.md`). 4 runs of 4, all ran to time, Xid 0, no device loss. M unless marked.

**The noise floor, defined before the runs:** the larger of (a) two same-setting runs in the same `land_blocks` class
and (b) the spread of p50 over the three 60 s blocks of t 120-300 s in each run. (a) never came: R4 was needed for the
pairing. (b) is 5.5-7.3 ms. Most of it is a downward drift over the window, not scatter. For scale, 1a's two
same-setting runs (digest 33) differed by 0.1 ms.

| Run | Setting | `land_blocks` | Frame p50 / p90 / p99 | p50 by 60 s block | fps | `present_wait` | Harvests | Worker busy | Held a frame / hold ms summed |
|---|---|---|---|---|---|---|---|---|---|
| R1 `162432-s0-off1` | off | 11.9k (light) | 50.2 / 73.9 / 192 | 52.5 / 50.8 / 47.1 | 17.6 | 18.6 | 26 | 48.6 | 0 |
| R4 `164108-s0-on2` | **on** | 12.3k (light) | **54.8** / 72.2 / 133 | 54.9 / 57.5 / 51.2 | 17.0 | 20.3 | 31 | 55.4 | 118 / 578 |
| R3 `163520-s0-split1` | off, split counter on (worker +work) | 23.6k (heavy) | 61.9 / 95.5 / 192 | 65.6 / 59.9 / 58.4 | 14.4 | 23.2 | 26 | 61.6 | 0 |
| R2 `162944-s0-on1` | **on** | 23.3k (heavy) | **61.7** / 94.9 / 172 | 65.3 / 60.7 / 58.9 | 14.8 | 21.6 | 30 | 61.8 | 121 / 1,357 |

The light pair, R1 against R4 (both clean timing runs), by worker step in ms a frame: watch 8.8 -> 10.4, views
7.2 -> 7.8, card tiles 10.8 -> 11.5, plain 4.5 -> 4.6, join 7.6 -> 10.3, readback stage 4.9 -> 5.3, landing 17.2 ->
19.2, `card_ms` 6.9 -> 7.2, compare 278 -> 278 MB. `title_wait_ms` and `event_lag_ms` were 0 in all four runs, and
`land_clobber_bytes` 0 (the counter is off in release).

**What it says.**
- **The hold's frame cost is 0-5 ms.** In the light pair p50 is +4.6 ms (+9 %). That is inside the noise floor stated
  before the runs, but each 60 s block moves the same way: +2.4 / +6.7 / +4.2. p90 and p99 do not get worse. In the
  heavy pair it is -0.2 ms, but the "off" run there carries the counter, so that pair is weaker evidence. Read
  honestly: probably a few ms in light runs, not separable from noise with these runs.
- **The cost is worker time, not title waits.** +5 harvests a frame (the gate's inference from C10's window, now
  measured in release) and +6.8 ms of worker busy, most of it in the write watch and the join. `present_wait` +1.7 ms.
  No signal reached the title as a wait (`title_wait_ms` 0). C10's "55-60 ms a frame" was the diag build and other
  windows; it does not hold in release.
- **R2's doubled landing is not the hold's.** R3, with the hold off, landed the same 23.6k blocks and 333 MB of
  compare. The classes are the bimodality already known (digest 32), here ~12k / ~23k.
- Seen, not judged: both hold-on runs had one PresentX wait over 2 s at load (frame ~1,540-1,578, t ~65 s, before the
  window; on1's queue front was behind a harvest gate). The two hold-off runs had none.

### The split (R3, `VICTORY_SPLIT=1`, diagnostics)

The counter is on branch **`s0-split`** (opti, `8da2ee5`; `2b1a7e3` + review fix). It is not on `main` (rule 5).
- **Unit:** the mirror tile. A tile counts as a buffer tile while any live title buffer object overlaps it; every other
  mirrored tile is loose. Buffer objects are noted at creation and release, and the tile bits are rebuilt once a second.
- **Fresh review:** nothing that changes behaviour. Two caveats are documented: `s4p_tiles` counts tiles handed back
  late twice, and `sent_mb` leaves out scatter records.
- **Per frame, medians over t >= 120 s** (`s0/split.py`).
- **Cross-checks against the budget line:** compare 333 = 333 MB; card-tile time 13.7 vs `harvest_card_ms` 13.6; plain
  time 4.7 vs 4.8; sent 55.8 vs `page_copy_mb` 57.6 (the scatter records).

| | Buffer objects | Loose | Loose share |
|---|---|---|---|
| Our card copy (the mirror, bound now) | 1,036 MB (3,921 buffers, 1,028 MB of them) | 2,343 MB (2,402 at the end, still rising) | **69 %** |
| Declared card writes (summed over declarations) | all | **0** | **0 %** |
| Compare bytes | 333 MB | **0** | **0 %** |
| Page bytes sent up (sync copies) | 22.2 MB | 33.6 MB | 60 % |
| Step 1, write watch: tiles scanned / time / dirty parts | 199k / 5.65 ms / 998 | 63k / 2.74 ms / 755 | 24 / 33 / 43 % |
| Step 2, view guards: tiles named | 477 | 591 | 55 % (I: ~5 of the 9.25 ms by that share) |
| Step 4, card tiles: visits / time | 313 / 13.0 ms | 83 / 0.66 ms | 21 / **5 %** |
| Step 4, plain tiles: tiles / worker's own time | 353 / 2.0 ms | 660 / 2.7 ms | 65 / 58 % |

**What the split says.**
- **The card writes only inside buffer objects at the house.** Declared writes and the compare are 0 % loose (M). The
  old core showed the same: 0 card writes to loose memory, house and city. So the gate's condition for M2 holds: loose
  memory can leave the card without touching anything the card writes or compares.
- **Two thirds of our card copy is loose memory** (2.34 of 3.38 GB, M; the gate had "two thirds" as I). It is also
  where the mirror's growth is. Moving it off the card would free more than the ~1.3 GB the gate wants (I: a PC-side
  copy still needs its harvest work, and only "in place" removes that).
- **The pacing thread's time is mostly buffer memory.**
  - Step 4's card tiles are 13.0 of 13.7 ms on buffer tiles, which is P1's target.
  - Step 1 is two thirds buffer.
  - Loose memory accounts for ~6 ms of the ~27 ms the counter splits directly (I: ~11 of ~36 with step 2 by its tile
    share).
  - So moving loose memory off the card saves the pacing thread a third at most, and only with in-place memory.

**For the PM.**
1. **The hold.** Its cost is inside the noise floor set beforehand: +4.6 ms of p50 in the like-for-like pair, the
   same sign in every block, and +7 ms of worker. Recommendation: turn it on, and do not build M1 (tails, 2-2.5
   sessions) for at most ~5 ms. Time the switch with P1's merge so that P1 compares like with like. The worker
   target (<= 30 ms) then carries +5 harvests.
2. **M2.** The counter answers the gate's question: loose memory is the PC side's candidate, and the card-written
   classes are all buffer objects. Next is the harness proof for PC-memory tiles.
3. Not measured: a same-setting, same-class pair (noise floor (a)), the city, and the hold with the chain or indirect
   dispatches on.

## 47. Session P1: card tiles on lanes (2026-12-01). Exact, slower: the lanes' lock waits ate the gain (stop rule); the page scan predicts 0-4 ms; the two together do not reach the 30 ms target

Row P1 of `WAVE-C-GATE.md` section 5, under the target and tripwire of `WAVE-C-PLAN.md` "After the gate". **Nothing
merged to `main` but these docs** (rule 5): the lever is branch `p1-card-lanes` (opti, `064852b`, off by default). The
benchmark's source `linux/helper/scanbench.c` is not committed: `cargo xtask policy` refuses any `.c` file (the helper's
own `.c` files are in history from 249d88a); it sits at `/mnt/M.2/gta6/victory-lean/p1/scanbench.c` with its
`build.sh` line, for the PM's word on the allowlist. M unless marked.

**What was built** (`p1-card-lanes`):
- Step 4's card-tile visit moved verbatim into `card_visit`, shared by the worker and the lanes (the off path is the
  same code).
- `VICTORY_CARD_LANES=1` (with `VICTORY_HARVEST_THREADS` > 2): every tile goes off the one lane cursor, ordered by
  place in a shard group first so that neighbouring chunks fall in different shards (the review's convoy point). A
  lane visits card tiles under the tile's shard into its own plan, scatter windows and put-backs; the worker merges
  them after the join (records concatenated per window, reservations summed).
- Counters: `harvest_lane_wait_ms`, `harvest_lane_card_ms`; for the scan estimate `harvest_watch_calls`,
  `harvest_watch_mb`, `view_extent_mb`, `view_guarded`.

**Exactness.**
- Native: 374 pass at defaults and with card lanes forced into every test (`VICTORY_TEST_CARD_LANES=4` and `=8`).
- New tests: card lanes against one thread (3, 4 and 8 threads, three seeds, all modes; plans' shape and counts, the
  mirror, the compare's reference tile by tile, a helper lane must have visited card tiles); a full ring with card
  lanes.
- Mutations: 11 of 11 killed (merge and lane-visit faults).
- Fresh review: no exactness bug. Points kept as known:
  - slots go out first come, so once `R` is full, which tiles get the last slots depends on timing (coverage, not
    correctness);
  - reservations round per lane (bytes);
  - with card lanes `harvest_card_ms` / `harvest_plain_ms` are CPU totals.
- **Harvest stress** (optimized, debug assertions; `VICTORY_STRESS_KEEP_GOING=1` counts failures by kind, 25 rounds):
  - card lanes (4 and 6 threads): 3 of 2,400 runs failed;
  - default path (1, 2, 4 threads): 4 of 3,600 failed;
  - every failure of **one kind that is already on `main`**: a card-owned byte where title and mirror agree and the
    oracle expects another value. Untouched `main` (f9a1c0b) fails the stress in its first round with it.
  - Not caused here; not looked into (outside the row). **For the PM: the harvest stress is not a clean gate on `main`
    today.**
- There is no line stress on `main` (digest 43).

**Before the run, offline (R + M from `s0-off1`).** The subscribers (texture uploads, then the descriptor sync) run on
a helper beside step 4, and the worker joins them after it. In `s0-off1` they take 19.9 ms a frame and the worker
already waits 7.6 ms at that join. So a shorter step 4 turns largely into join wait. The gate's −5 to −9 ms (I) did
not weigh this. Prediction written before run 1: worker −0 to −4 ms.

**Run 1, `p1-lanes1`** (release `lean-p1-rel2`, LEAN3, house 300 s headless, fresh `frozen-house1`, `s0-off1`'s
switches and captures, plus `VICTORY_CARD_LANES=1 VICTORY_HARVEST_THREADS=4`). Control: `s0-off1` (today's `main`,
same switches). Both light, `land_blocks` 12.3k / 11.9k. Had to show: lane card ms > 0, step 4's wall well down, lane
waits small. Medians t >= 120 s:

| | `s0-off1` (control) | `p1-lanes1` |
|---|---|---|
| worker busy (load) | 48.6 (0.96) | **52.3** (0.98) |
| step 4 wall (`harvest_read_ms`) | 15.5 | 14.1 |
| card visits, CPU (of it on helper lanes) | 10.8 | 20.0 (13.3) |
| plain visits, CPU | 4.5 | 16.2 |
| lanes' lock waits / worker's card waits | – / 1.8 | **10.5** / 6.3 |
| join / subscribers (`harvest_beside_ms`) | 7.6 / 19.9 | 11.7 / 21.6 |
| `present_wait` / frame p50 / p90 / lag-1 | 18.6 / 50.2 / 73.9 / +0.32 | 19.9 / 53.6 / 70.0 / +0.51 |
| landing's card hold | 17.2 | 19.0 |

The run went to time, with no Xid, device loss or stuck waits, invariants 0, no stall or "second shard" line.

**What it says.**
- **The stop rule's signature (2.8g's):** the visits' CPU doubled and the lanes waited 10.5 ms on locks. The step-4
  wall moved 1.4 ms, and the worker got 3.7 ms busier, as did the frame.
- Plain visits on lanes pay too. Each takes its tile's shard to ask whether it is a card tile, and the lanes now meet
  card visits and landings there.
- The holder is not split by thread for lanes. I: the landing (19 ms of card hold a frame on the same tiles, digest
  30) and the lanes themselves.
- Not tuned (rule 3). Run 2 not made: the stop rule ends the lever.
- **Even a perfect step 4 is bounded:** the step-4 window cannot end before the subscribers (~20 ms a frame), so any
  step-4 lever buys at most what step 4 + record exceed them by. In `s0-off1` that margin is already negative on
  average.

**The page-scan benchmark** (`scanbench.exe`, Proton under Wine, one thread, no title; 270 harvests, ×27 a frame;
quiet queue slot). It compares Wine's `GetWriteWatch` (reset) and the guards' helper `mprotect` + title faults through
a vectored handler, today's calls, against uffd async write-protect plus `PAGEMAP_SCAN` (re-protect) through the
helper. The written set was exact every harvest. Shapes from run 1's counters: 3,692 write-watch calls and 17.3 GB asked a
frame (~137 calls and ~640 MB a harvest); views shown at addresses 14.3 GB, guarded pages 86.6k.

| A frame (ms) | today | scan |
|---|---|---|
| Step 1, 1,280 MiB, 137 runs, 150 pages written a harvest | 4.8 | 4.8 (137 calls), 4.9-5.1 (one call) |
| Step 1, 400 pages written a harvest | 5.7 | 5.6-5.7 |
| Title's writes into watched memory (150 a harvest) | 1.34 | 1.22 |
| Step 2, 24 pages a harvest: re-guard / scan of 256 MiB / of 1 GiB views | 0.5 | 0.96 / 3.6 |
| Title's writes into guarded views (24 a harvest) | 1.55 | 0.24 |

- **Step 1:** the scan costs as much as write watch, both by extent walked (~0.15-0.2 us a MiB). In the game, write
  watch measures 9.1 ms against the bench's 4.8. I: Wine's calls slow with threads (digest 28), and the kernel scan
  takes no Wine lock. **Predicted saving 0 to ~4.3 ms of worker (I)**, the upper end only if the scan keeps its
  one-thread cost in the game.
- **Step 2:** a scan walks the views' extent: 14.3 GB is ~49 ms a frame against today's 7-9. **Keep the guards.** The
  title's own faults on guarded views would be ~6x cheaper by uffd, but only with a scan restricted to guarded runs
  (not measured).

**Against the target** (worker <= 30 ms at the house; `c5-rel1` 46.2, `s0-off1` 48.6):
- the lever, measured: 0 (off) or +3.7 (on);
- the scan, predicted: −0 to −4.3 (I);
- together, at best ~44. **They do not reach 30.**
- The plan's tripwire applies: next is one design session on fewer or overlapping harvests, the PM's decision. No
  further lever started.
- Input for it (M): the worker's frame is ~27 harvests × (watch ~0.33 + views ~0.27-0.33 + step 4 ~0.57 + readback
  ~0.19 + join ~0.29) ms. Its parallel side (the subscribers, ~20 ms) is already as long as step 4. Overlapping
  harvests, or fewer of them, are the only levers on this list that touch every part.

## 48. Session M3: memory by address, the old way (2026-12-01). The old core's rule is built on the new core and exact (native, mutations, review, card proof); at the house it changes nothing with indirect dispatches off; a 4 GiB raw view reads zeros on this stack, so windows are 512 MiB; the indirect-dispatch test is ready

Wave C, row M3 (`WAVE-C-GATE.md` 2.4, 5). **Not merged (rule 5, in doubt): branch `m3-address` on opti, head
`5b0f4e5`** (rule `dd8f4a2`, review fixes `924dcd8`, ledger and tests `d2cc734`, windows `5b0f4e5`). Builds
`lean-m3-diag`, `lean-m3-rel` (run tree `/mnt/M.2/gta6/victory-lean/m3/run1-tree` = branch + the run-only core-new
commit). M unless marked.

**What is built (`N/memory/address.rs`, hooks in `bind.rs`, `descriptor/host.rs`, `resource.rs`, `upload.rs`).** The old
core's rule (`G/memory.rs`, `G/draw.rs` `memory_ready`), with its copies replaced by the mirror:
- The structure builder never runs (left out before its pipeline is asked, counted `builder`); the two named programs
  stay left out by name (`no pipeline`). Both carried over (ledger).
- Every other by-address user runs. At translation, what its root arguments name is made ready, in the old core's
  order and once a list (`address::plan`, portable): constant pairs that are title addresses, the views whose
  addresses it takes (a structure view's address from its description, as the old core; it was 0), one page of each
  or, in a buffer, the page and the first page of each structure its upload memory names; a storing program's root
  views (256 KiB outside buffers, 4 MiB from a written one).
- A page's entry is its mirror tile: the window number and the offset in it. A page wholly inside a title buffer
  brings the buffer's whole pages, closed to stores unless a storing program was given the buffer as a root unordered
  view. Upload arenas are title buffers here, as in the old core.
- Faults: a mapped buffer the card writes (the old core's), read once a frame on a translation worker; up to 128 pages a
  frame and 2,048 in all get entries.
- What comes back: only small title buffers (<= 256 KiB) a storing program writes, declared written at every draw
  and read back by the readback list. Every other store by address stays on the card.
- Directory: 16 MiB of our own write-watched memory, a mirror region, so the harvest brings its entries up before the
  batch like any title memory. The run of views (a null view, one raw view per mirror window: 257 slots) is written into
  every host view heap at its making, just below the null slot.
- Mandate: nothing per draw is made, nothing at submission, nothing on the submit thread, no copy-back outside the
  readback list. No item needed an exception.

**Left out against the old core (ledger rows, branch):** packed structures (the old core's submission step; only ever
the builder's); card-only stores land in the shared mirror and a later title write to the same 4 KiB part goes up whole
over them (the old core merged dwords); open buffers known by their start; no 512-window cap for small buffers.

**Exactness.**
- Native: 21 new tests (entries, run, faults, upload structures, buffers, `plan` against the old `ready` case by case,
  pages, open, refusals, caps, upload blocks).
- Mutations: 28 of 29 caught (`m3/mut/run.py`). The two misses found in round 1 gave tests. The one left
  ("open rewrites open entries") writes the same value, so no test can catch it.
- One fresh review: no mandate issue. Taken:
  - upload arenas were not buffers, so the upload scan never ran (old core: registered);
  - a structure view's address was read as 0;
  - small-buffer declarations were once a recording against per-piece written ranges;
  - the directory's own memory could be a by-address page;
  - the upload scan is capped at the old core's 4 MiB.
  Named in the ledger rather than changed: the review's smaller differences.
- Card proof `address` (new; a synthetic program loads and stores through `global_*`, translated as the title's;
  the core's directory entries and run views on a reserved buffer of two windows and a part, tiles at both ends of
  each): **PASS at 512 MiB windows, driver lines 0** (`p2/selftest/m3-address3.txt`). It covers:
  - reads through every window and the part window;
  - a page with no entry reads 0, and the pages with no entry are noted and only they;
  - stores land on open pages and are dropped on a closed page and on a page with no entry;
  - other pages are untouched.
- **Found by the proof:** a raw view of exactly 4 GiB reads zeros on this stack (the first build's windows: every read
  in a full window was 0, and the store landed nowhere). 4 GiB less a tile, 2 GiB and 1 GiB all pass (record).

**The run** (one, release, `20261201-170648-m3-rel1`, s0-off1's eight switches, 300 s, house). Statement before it:
with indirect dispatches off, nothing regresses. Built with the 4 GiB windows; the 512 MiB change does not touch what
the house runs (no by-address reader ran).
| | m3-rel1 | s0-off1 (main, same switches) |
|---|---|---|
| outcome | ran to time, no device loss, no fault lines | ran to time |
| frame p50 (whole run) | 46 ms | 48 ms |
| VRAM max | 11,451 MiB | 11,187 MiB |
| translate: memory by address left out | 0 | ~6.7k / 10 s (all by-address users) |
| translate: builder left out | 64-78k (cumulative over the run's lines) | – |
| by address: reads / builds / faults / pages | 0 / 0 / 0 / 0 | – |
- With indirect dispatches off, every by-address user at the house is the builder. The readers sit inside indirect
  dispatches (G1), so the directory was never made in this run.
- **Open:** three kernel Xid 31 lines (a card read fault, GCC client, PDE) at 300 s. That is when the harness killed
  the game at its time limit; play itself had 0. None of today's other 13 house runs had one, except G1's crash
  run. Not explained (I): a teardown race, or the 4 GiB views this build put in every heap (invalid by the proof, and
  gone at 512 MiB). One run cannot tell, and the second run was not taken (the PM's cap). The next run of this branch
  should show whether it repeats.

**For the PM.**
1. The old core's rule is in and exact on branch `m3-address`. It is not merged because of the shutdown Xid (rule 5,
   in doubt). Your call: merge now, or after the indirect-dispatch run shows no Xid.
2. Left out: the builder and two named programs (carried over); the four named differences above.
3. **The indirect-dispatch test is ready.** On this branch the readers run with the rest of the indirect work, so the
   one untested difference (gate 2.7) is closed. Run `lean-m3-rel` with `VICTORY_INDIRECT=1` added to s0-off1's
   switches. The by-address segment of the translate line then shows reads, faults, made and pages for the first time.
4. M4 (copies from unmirrored memory) can start on top of this branch, with your `c5-copies` decision.

### The indirect-dispatch run (the PM's, after the close)

`20261201-174933-m3-ind1`: `lean-m3-rel` (512 MiB windows), s0-off1's eight switches plus `VICTORY_INDIRECT=1`, 600 s,
house. Statement before it: with the by-address readers running inside indirect dispatches, the indirect-dispatch
hang is gone; if it still hangs, the readers were not its cause.
- **It hung, as before.**
  - Last frame at 51 s (frame 1,273).
  - "Card stuck" at 54 s: completed 4,706, 25 waiting. Batch 4,707 holds title program `3b471c122be79b3e`, as in C4
    and C10 (~53 s).
  - Xid 109 (context switch timeout) at 63 s; two Xid 31 at 86 s, when the game died (exit 5). All during play.
- **The readers ran before it.**
  - `3b471c122be79b3e` first bound at 45.0 s.
  - The by-address directory was made at 46.0 s, the first time a reader was prepared (256 windows).
  - The first builder dispatch left out followed at 46.2 s.
  - So readers were in the indirect work during the seconds before the hang. No translate line came after 41 s, so
    their counts were never printed.
- **What it says (M, one run): the by-address readers are not the hang's cause.** With this, every feed difference
  the gate listed (2.7) has been ruled out by a run. By the plan, the next step is the PM's: the work-cap diagnostic
  session (a total-work cap in the hanging program's translation, diagnostics only, so the dispatch ends and reports
  the count it was fed and where it loaded it).
- m3-rel1's shutdown Xid stays open: this run crashed, so it had no clean shutdown to compare.

## 49. Session H1: the indirect-dispatch hang, read instead of guessed (2026-12-01). The hanging program has no loops (the loop-count theory does not apply); everything it reads is the same on both cores and title = card, except one thing: the title's own reset of its append counters is missing on the new core at the head of 21 of 97 recordings. That difference does not by itself stall the card; to the PM

Wave C, row H1. Branch `h1-hang` (from `m3-address` `5b0f4e5`). Scratch and disassemblies:
`/mnt/M.2/gta6/victory-lean/h1/` (`dis/`, and the two throwaway tools `h1dis.rs`, `h1tr.rs`, never committed). M unless
marked.

**Offline findings, before any run (the PM stopped the session here once, then gave the go for the snapshot).**
- **The hanging program has no loops.** `3b471c122be79b3e` (C4, M3) and `fc5e66f8f873d3bb` (C10) are the same code:
  wave64, 64 threads a group, 2,031 IR instructions, and not one branch goes backwards. No group barrier, no call or
  indirect jump, no wait, no wave operation; scratch is set up and never used. Today's translation (this card's settings:
  32-lane waves) through dxil-spirv has 0 loop merges, 0 control barriers, 0 subgroup operations. Both cores run the same
  translation (`victory_shader::emit::translate`, keyed alike).
- **Its work is bounded by its group count alone:** ~2,000 instructions and 16 texture gathers a lane. The indirect
  clamp (`N/indirect.rs`, the old core's, ported) holds a dispatch to 2^20 groups and a host list to 2^27 lanes of cost.
  At that ceiling the dispatch is tens of milliseconds of card work, not seconds (I, from rates).
- **So nothing the program is fed as a count can make it run for ever.** The per-loop limit and nested loops (the row's
  premise) do not apply, and neither does the loop-count theory carried since digest 36: a dispatch that never ends here
  is stuck on something (a read that never completes, I), not doing too much.
- **The program before it**, `9146291b38ea9ce1`, is 14 instructions: it writes the record (0, 1, 1, 0), "no groups", at
  index `root constant x thread` into its UAV (table register u8). `3b471c122be79b3e` adds to that same register (u8) with
  an atomic and writes four-dword records into u9: it fills indirect-dispatch records for later work.
- **What the program reads** (from its disassembly; table = user data 4, constants = user data 5-6, heap = user data 7):
  1. Root constants: dword 0 (an index base for its writes, masked to 26 bits); dword 1 (the heap index of buffer A).
  2. Table dword 0, SRV t16 (buffer): 8 bytes at 0x44.
  3. Table dword 8, SRV t77 (buffer): scalar reads 0x00-0xf8 (dword 0 = base of the per-group records in A, dword 1 = a
     second base in A, plus constants at 0x0c-0xe8).
  4. Table dword 16, SRV t78: a 2D texture, the 16 gathers (with level), two static samplers (literals in the code).
  5. Table dword 24, UAV u9 (typed buffer): stored, four dwords a thread.
  6. Table dword 32, UAV u8 (raw buffer): atomic add.
  7. Heap entry A (index = root constant 1): per group a 24-byte record at `t77[0] + 24 x group`, and 48-byte entries
     at `t77[4] + ...` and at offsets the record computes.
  8. Heap entry B (index = A's record dword 0 & 0xffffff, per group): dword 0 & 0x1ffff = the thread count for the
     group (lanes past it end at once), 16 bytes a thread at 0x08 and 0x0c.
  9. Its own indirect record (the three group counts), read by the card after the clamp.
- **Probably a different fault from the compute chain's** (I): the chain's twelve programs hang at random times (196-305 s
  and more); this one at the same moment in every build (~51-58 s), in a program that cannot loop. The device-fault
  records vkd3d logs (`VKD3D_CONFIG=fault`) do **not** tell them apart: C4, C10 and M3's indirect hangs report a read at
  `...58d249000` / `...58d7ff000` (also the shutdown fault of ~40 old-core runs in November: it marks the kill), but
  run 1 below reported a read at 0x40000, like the chain hangs' 0x20000 / 0x60000. The faulting instruction address
  differs each run and cannot be mapped to a program from the log.
- Every indirect-dispatch hang so far ran with texture views on (C4 pic2/pic3, C10 ind1, M3 ind1); no run has had
  indirect dispatches on and texture views off.

**Run 1 (`20261201-181748-h1-tex0`, the PM's): textures cleared.** Stated before it: `lean-m3-rel` with `m3-ind1`'s
switches less `VICTORY_TEXTURE_VIEWS` (every texture slot null, so the program's 16 gathers read no texture memory);
clean past ~120 s = the fault is in a texture it reads; a hang at the same moment = textures cleared.
- **Hung at the same moment:** last frame 1,249 at ~48 s, card stuck at ~51 s (completed 4,873, 72 waiting), Xid 109 at
  61 s, the game dead at 83 s (exit 5). vkd3d's fault record: a read at 0x40000.
- **Textures are cleared**: the snapshot covers the program's buffers, views and indirect record.
- `3b471c122be79b3e` and `fc5e66f8f873d3bb` were first bound at ~42 s (frame 1,210), so the hang came ~40 frames
  later, right after the scripted Enter at 48 s (I).
- In a release build the card-stuck report cannot name the program: the first unfinished batch (4,874) holds 13
  recordings and dozens of programs, and `3b471c122be79b3e` is listed two batches later. The program's identity rests
  on C4's and C10's marked runs (dispatches serialized and marked), which named `3b471c122be79b3e` /
  `fc5e66f8f873d3bb`. The snapshot's stamps name the stuck dispatch without marks.

**The snapshot (the PM's option 1).** `VICTORY_H1_SNAP=1` (diagnostics builds, both cores; `N/list/h1snap.rs`,
`N/list/translate/host/draw.rs` `h1_snap`, `G/h1snap.rs`, `G/draw.rs` `h1_snap`; branch `h1-hang`, opti `791dcd1`, not
merged, rule 5). At every dispatch of `3b471c122be79b3e` / `fc5e66f8f873d3bb`: the root constants, the five table views
and heap entries A and B0-B3 (the core's own lookups: address and size), the title's bytes of each range at translation,
and the card's copy of the same ranges copied in the list right before the dispatch (new core: the mirror; old core: the
host copy, `shadow::peek`) into a readback ring, with stamps before and after the dispatch (each dispatch stamps its own
serial). A slot stamped before and not after is the dispatch the card is stuck in, named without marks. Compared by
`/mnt/M.2/gta6/victory-lean/h1/compare.py`. One fresh review before the runs; its four serious findings fixed (the
script read offsets as decimal and cut view sizes off, the writer could quit at start, the ring could fill before the
hang). Card work added: two global barriers and a few copies at these dispatches only.

**Run 2 (`20261201-184241-h1-snap-new`, new core, `m3-ind1`'s switches + the snapshot).** Stated before it: a stuck
slot of the program confirms it and holds its inputs; all slots finished = the card stops elsewhere (stop); no hang =
the barriers hide an ordering race. **Hung at ~59 s** (frame 1,230, Xid 109 then 31, exit 5 at 86 s), the snapshot's
barriers did not hide it. **Serial 180 is stuck: `fc5e66f8f873d3bb`, frame 1,229, indirect record (434, 1, 1).** 230
dispatches were snapshotted in 9 frames (~22 a frame); 178 finished before it.
- **Every input the program reads matches between title and card:** the record, t16, t77, heap entry A and its two record
  areas (all 434 group records), B0-B3. Only its two outputs differ, u9 (the append slots) and u8 (the append counters).
- Decoded with the program's own arithmetic, the 434 group records stay in range: B indices 0x6ce3-0x1a2a2, offsets in
  A inside its 174 MiB view, the counter offset into u8 at most 411 bytes of 32 KiB. Serials 73, 98 and 154 (the same
  dispatch in earlier frames, 434 groups, all finished) decode the same. The stuck dispatch differs from them only in
  per-frame data (t77's record offsets, t16's floats), title = card in each.

**Run 3 (`20261201-184900-h1-snap-old`, old core, G1's base + the snapshot, 120 s).** Stated before it: the old core's
matching dispatch (by position: the program's first frames; the scenes are not byte-identical) beside serial 180; any
view or byte that differs is the cause; all identical = stop. Ran clean (p50 43 ms); 1,500 dispatches snapshotted from the
program's first frame (old frames 911-965). The old core's frames show `fc5e66f8f873d3bb` with 409 groups where the new
core's show 433-434 (scene data). Matched: old serial 209 (frame 918, the 8th frame).
- **The same structure on both cores:** every view the same size (t16 0x120, t77 0x1c8, u9 0x200000, u8 0x8000, A
  0xae00000, B0-B3 0x5c00 / 0x30 / 0xea00 / 0x38b0), the same root constants (0x20, 0x11), the same record layout and
  flags; title = card on the old core too (its B copies were not found by `peek`: no card bytes for them).
- **One input differs: u8, the append counters.** Each lane adds 1 to record `s43` of u8 and writes its entry into u9 at
  the bucket's base plus the old count; `9146291b38ea9ce1` resets u8's records to (0, 1, 1, 0). The card's u8 just
  before the dispatch:
  - old core: every x count 0 before all **640 of 640** dispatches with work;
  - new core: x counts **not reset** before **20 of 104** (serial 180: 1, 1, 1, 2, 1, 1, ... in the first records;
    others 2, 2, 2, 1, 4, 1 and 32, 0, 86, 11, 1, 6); title memory holds neither (the title never writes u8).
- **Where:** the recording held by the first unfinished batch decodes as: the reset as a direct `Dispatch(16, 1, 1)`
  (1,024 threads x 0x20 = all of u8), a title barrier, then per bucket set a triple of indirect dispatches (the append
  program, a second program, pipeline `31292f00`, and the reset `9146291b38ea9ce1`, records side by side in one
  CPU-written chunk at +0x00 / +0x20 / +0x40), a title barrier before each triple. In all **21 of 97** recordings with
  a missing reset, the affected dispatch is **the first append of the recording**, the one that depends on the direct
  reset at its head; every later append in a recording (after an indirect reset) sees zero. The snapshot's copy comes
  after a global barrier, so ordering on the card cannot explain it: the direct reset was not recorded before it, or did
  not write this u8 (I; not separable without another run).
- **Layer:** the new core's translation of the title's direct dispatch of `9146291b38ea9ce1` at a recording's head (no
  "left out" count names it; the title's call stream holds it). Not the memory layer (title = card wherever the title
  writes), not the descriptors (same views, same sizes), not the textures (run 1), not the counts (bounded, no loops).
- **It does not by itself stall the card:** 20 of the 21 such dispatches finished (19 of `3b471c122be79b3e`). The stuck
  one is the only `fc5e66f8f873d3bb` among them (1 of 1, against 7 finished with u8 reset). How a non-reset counter could
  stall a loop-free program is not shown: the counts are small, and the store it feeds is bounded by its view (I).

**What it says.** The two cores hand this program the same views and the same bytes, title = card, except u8: on the new
core the title's own reset is missing before the first append of about one recording in five. That is a real new-core
fault (the old core never shows it) and the only difference found; whether it is the hang's cause is open (20 of 21
survived it). No fix: its cause in the new core's direct-dispatch path is not found, so nothing small and exact is
ready. Diagnostics stay on the branch.

**For the PM.** (1) The loop-count theory is retired for this hang (no loops; bounded counts). (2) Next, if you choose:
one run of the snapshot extended to the reset dispatch itself (the direct `9146291b38ea9ce1`: was it translated and
recorded, which u8 its table names, its group count) would say why the reset is missing; fixing that and seeing whether
the hang goes is the test of cause. (3) Otherwise the hang stays parked with this named. 3 runs used of 3.

### H1, second round (2026-12-01, the PM's go: find why the reset is missing, fix it, then see whether the hang goes)

Offline first, then one run of three; **stopped at the cause, which is larger than a small fix** (the PM's rule). Branch
`h1-hang` (opti `0b79191`, not merged). M unless marked.

**From the code and the call stream, before the run.**
- (1) **The chain-off switch does not touch the reset:** `9146291b38ea9ce1` is not one of the twelve names, and the switch
  matches only those, in the direct and the indirect path.
- (2) **A pipeline not ready does not explain it:** the reset's host pipeline was made ~8 s into the run, long before its
  first bind (~52 s), and a pipeline not ready is counted (`no pipeline`). One uncounted exit exists (`list()` failing).
- (3) **The order of binding is right:** decoded heads (`h1/calls.py`, the card-stuck reports of five runs) all set the
  reset's root signature, then its table, then its constant, then `Dispatch(16, 1, 1)`, then a title barrier, then the
  first append. What comes before varies (a list reset, a depth clear, a value write or wait, graphics). The one thing
  every head reset shares: its table is the first descriptor of a fresh 64 KiB chunk of the title's heap (`...ffc0`,
  `...ff80`). The stuck reports cover only recordings that had not run, so affected and clean heads could not be told
  apart from them.

**Run 4 (`20261201-190848-h1-reset-new`, new core, run 2's configuration, the snapshot extended to the reset program;
each view's title record key against the key its host slot was made from; unordered views copied again after the
dispatch).** Stated before it: (A) no head-reset snapshot = never recorded; (B) the reset ran and zeroed the append's
counters, so something between wrote them; (C) the reset ran and its target is unchanged, with its host slot not made
from the title's record = descriptor layer; (D) it reset another address. The run ended at 57 s in a crash (Xid 31, no
card-stuck line, not a hang) after 1,271 frames; the snapshot had what it needed.
- **(C), sharpened:** in **all 65** recordings whose first append found its counters not reset, the head reset **ran**
  (both stamps), named **the same counters** as the append (same address), and left them **unchanged** (the copy after
  it equals the copy before). Its table slot had **no host slot**: title slots 0xf4e5a-0x12fffe (1.003-1.245 M) against
  a host heap of 1,000,000, so the shader read the null slot and its stores went nowhere. Every head reset with a host
  slot (slots up to 0xf3ffe) reset its counters: 229 of 229. The 12 "clean" recordings past the cap had nothing to reset.
- **The stuck dispatch of run 2 is one of these too:** its table is title slot 0xf54e6, past the cap, so on the card all
  its table views (t16, t77, the texture, u8, u9) were the null slot. (The snapshot read the title's buffers directly,
  which is why its bytes looked right.) 29 other dispatches with work and tables past the cap finished.

**The cause: the ledger's "title view slots past the host's cap read the null slot" (2.6).** The title's view heap has
1,245,184 slots; its per-list tables run up to its top. This card cannot hold it: vkd3d-proton 3.2 with
`VK_EXT_descriptor_heap` sizes a shader-visible view heap from the driver's `maxResourceHeapSize`, 32 MiB on the 4070 Ti,
about 1,045,000 32-byte views (the probe's 2^21 is refused; the 1,000,000 fallback is ~45,000 below the most). Raising the
host heap to the card's most would reach title slot ~1.045 M, not 1.245 M: no setting fixes it. The old core reaches such
tables by copying them into slots of its own at each draw (`G/draw.rs` `needs_snapshot`, "fresh tables"), the per-draw
descriptor work the mandate forbids (item 1, rule 3).

**For the PM (no fix made; 1 run of 3 used).**
1. The missing reset, and with it every draw or dispatch whose table lands in title slots 1.0-1.245 M, is the heap-cap
   shortcut. Its reach is wider than the reset: on this card those draws and dispatches run on null views.
2. Fixing it needs one of: (a) the old core's per-draw table copies for tables past the cap (an exception to mandate
   item 1, with its cost to be measured); (b) a fold of the title's heap into the host's (a design: table offsets and
   heap-computed indices both, and the descriptor sync, so two title slots never share a host slot while both are live);
   (c) something else at the design gate. Each is larger than this session's bar.
3. Whether the hang goes with the reset fixed stays untested until one of those is built.
4. Run 4 crashed at 57 s instead of hanging (Xid 31, no card stuck): one run, not explained.

## 50. Session D1: the view heap, census and fold design (2026-12-01). The title's heap has two never-written holes (210,944 slots); a fixed fold fits at the card's largest heap; design in `docs/D1-HEAP-FOLD.md`; to the PM

Wave C row D1 (H1's session continues). Branch `h1-hang` (opti `895ae3d`, not merged): the per-frame count of tables
past the cap on the descriptor line (`past_cap: draws N dispatches N`, every build), and the heap census
(`VICTORY_HEAP_CENSUS=1`, diagnostics; `N/descriptor/census.rs`: tables bound by slot and chunk at translation, and the
title's 1,245,184 records scanned from title memory once a second). One run of two: `20261201-194119-d1-census1`
(diag, `s0-off1`'s switches, indirect dispatches off so it lasts, 300 s, ran to time; Xid 31 only at the kill).
Statement before it: a never-written stretch of ~245k slots = a fixed fold; none = a chunk map, sized from the live
unions and the reuse gaps.

**Offline first** (the card-stuck reports of 12 runs, `h1/tables.py`): 1,474 table bases, all at title slot 0x50000 or
above, 28-70 % of a stuck report's tables past the cap.

**The census (M, the house):**
- Chunks 0-65 (slots 0-0x20c82) written and never in a bound table (135,921 slots): the shader-indexed region; the H1
  program's computed indices (0x11, 0x6ce3-0x1b755) fall in it.
- **Hole A, chunks 66-159 (0x21000-0x4ffff): never written, 192,512 slots. Hole B, chunks 167-175 (0x53800-0x57fff):
  never written, 18,432 slots.** Chunks 160-166: a small table block used every frame.
- The table ring: chunks 176-607 (0x58000-0x12ffff), 432 chunks, all written and bound. It turns in about 3 frames:
  gaps between uses of a chunk 2 frames for 55 %, 1 for 8 %, 3-8 for 32 %, longer 5 %.
- A frame (p50): 25-48k tables (4.5-8.5k past the cap), 115-150 chunks, 57-96k slots referenced; live unions 2 frames
  114-192k slots, 4 frames 208-330k, 8 frames 371-555k.
- **Past the cap a frame, on the descriptor line: 2,150-3,530 draws and 350-410 dispatches** (their tables read null).
- Slots holding a view at a time ~756k; ever written 1,028,649; past the cap 245,382 (all of them).
- The host takes 999,742 title slots; the card's heap at most ~1,041,450 views (I: `maxResourceHeapSize` 32 MiB less
  vkd3d's reserve). At 1,000,000 a fold needs 245,442 slots and the holes have 210,944: short. At the card's most it
  needs ~204k: it fits with ~7k spare (I).

**The design (`docs/D1-HEAP-FOLD.md`, one page):** option 1, a fixed piecewise fold at the card's largest heap (table
bases folded in the user word already computed at bind, the descriptor sync through the map, computed indices folded in
the shader by a compare and select, guards counted for writes into the holes, tables across a piece and computed indices
past the shader region), about one session. Option 2, title chunks mapped onto a host pool as they come into use, freed
after the last naming list lands, two to three sessions, and it runs dry with more than ~2.9 frames in flight. Neither
copies descriptors per draw. Risk: the census is one scene; the shader region ends inside chunk 65, so the city may grow
it into hole A, which option 1's guards would show.

**For the PM:** build option 1 (one session), with a city or desk-drive census as its first check; option 2 only if its
guards fire. 1 run of 2 used.


## 51. Session D2: the fixed fold (2026-12-01). The card's largest heap is 1,041,451 views and the holes take what lies past it (6,144 slots spare); the fold is built and exact; at the house no table reads null and the alarms read 0 with indirect dispatches off; with them on the reset is in place, the hang did not come in two 300 s runs, and alarm 1 fired once in one of three runs; held on its branch (the PM's call)

Wave C row D2, design `docs/D1-HEAP-FOLD.md` option 1. Branch `d2-fold` (not merged: the PM's hold, below); run tree
`d2-run-m3` (the fold + `m3-address` + `h1-hang` + the one-line `core-new` default; runs only). Scratch:
`/mnt/M.2/gta6/victory-lean/d2/`. M unless marked.

**Step 1, the card's real largest heap (harness, no game run).** Proof `heaplimit` (`victory-proof`, run only when
named): a binary search on shader-visible view heap creation between 1,000,000 and 2^21, then a translated shader reads
the next-to-last slot and writes the last of a heap of that size. **1,041,451 views** (the design's inferred ~1,041,450),
created again, one more refused, a second heap of that size beside the first created, the top slots read and written
right, 0 driver lines. The identity piece ends on a chunk at 1,040,384; past it 204,800 slots (100 chunks) against the
holes' 210,944 (103): **it fits, 6,144 spare** (the same with M3's 257 views below the null slot).

**What is built** (`victory_shader::emit::HeapFold`, `N/descriptor/fold.rs`; on by default, `VICTORY_HEAP_FOLD=0` off):
- The host view heap sized by the search (was two tries: 2^21 or 1,000,000). The fold is made once at device
  creation, before any translation, and is in the shader cache's key.
- The map: title slots below 1,040,384 keep their number; 1,040,384-1,232,895 go into hole A (0x21000-), the rest
  into hole B (0x53800-). Title slots in a hole have no host slot; past the top none.
- Table bases folded where a list binds them (`descriptor::table_word`, the user word `bind.rs` computes already); a
  table starting in a hole or past the top binds at the null slot.
- The descriptor sync through the map: the books stay by title slot, every host write (makes, key-cache copies,
  typed nulls, texture views and their eviction, strides) goes to `HostHeap::host_slot`. The ambient stand-in too (a
  miss the review found).
- Heap indices shaders compute (root type `ResourceHeap`) folded in the translator (`lower.rs` `fold_computed`: a
  compare and select per stretch and per hole); an index into a hole reads the **sink** (host slot 1,040,384: no title
  slot's, null from the start), past the top the null slot.
- Three alarms on the descriptor line (`fold ... alarms: hole_writes crossing_tables computed_into_hole`) and
  `null_tables: draws dispatches` (tables with slots that read null; D1's `past_cap`): (1) a title view written into a
  hole: not made, counted, an error line once; (2) a table whose slots cross a piece; (3) lanes whose computed index
  fell into a hole: an atomic add in a branch, placed at the next instruction boundary, into a CPU-readable buffer
  bound as root UAV `u251` (one parameter for all stages).
- Nothing made or copied per draw; nothing on the submit thread (the table checks are arithmetic in `prepare`).
- Limits (ledger): alarm 3 is not placed in pixel shaders that store nothing (it would cost them early depth testing;
  their hole reads still read null); it can count lanes the console masked off; alarm 2 sees a table's declared
  entries only. A second view heap as large as the title's would be misread by the shader fold (an error line; the
  census and every run show one view heap).

**Exactness.** Native: 7 map tests (every title slot outside the holes its own host slot below the null slot; pieces,
tables, no fold when short), the translator test (folds and alarms emitted only for computed indices), the layout test
(one alarm parameter); suites 373 (`victory-gpu2`), 228 (`victory-shader`), all pass. Mutations: native 15/15 caught,
card 6/6 caught (table base not folded, host writes or strides not through the map, a hole write not counted or made,
crossing not counted). Card proof `heaps`, new case `folded` (a title heap of 1,245,184 slots through the real sync):
tables in each piece, a record copied as bytes into a moved slot, computed indices into each piece, into a hole (reads
null, not the slot folded there) and past the top, strides at the host slot, and the three alarms (alarm 3 counts each
lane once per site: 512 = 256 x 2) all pass, 0 driver lines (`d2-heaps4`). The proof's `house` 1 ms gate fails as in
every earlier session's run (not this change). One fresh review: no fault in the map, the host writes or the emitted
IR; five findings fixed (the ambient stand-in, early depth in pixel shaders, the root signature's 64 dwords, the sink
below the host's own slots, a second heap's error line), the rest are the limits above.

**Runs.** Two were wasted by my briefings and are not results: `d2-fold-run1` ran the old core (a plain-branch build
defaults to `core-old`), and `d2-run3` was a release build (no captures). The PM approved the re-runs.

| Run | Configuration | Result |
|---|---|---|
| `20261201-205250-d2-fold-run1b` | release, `d2-fold` + `core-new`, `s0-off1`'s switches, indirect dispatches off | 300 s clean. `null_tables` 0 / 0 on every line (D1: 2,150-3,530 draws, 350-410 dispatches a frame), alarms 0 / 0 / 0, left-out counts as `s0-off1`, no pipeline refused |
| `20261201-210004-d2-run2` | diag run tree, H1 run 4's switches (`VICTORY_INDIRECT=1`, snapshot on) | No hang through 66 s / ~1,426 frames (every earlier run hung at 51-59 s, ~1,230-1,250 frames). The snapshot: 4,000 dispatches, all finished; `reset.py`: **all 566 recordings clean** (H1: 65 with the head reset reading the null slot). **Alarm 1 fired once** at ~68 s: the title wrote a view into slot 0x21000, hole A's first. Crashed at 70 s in H1's snapshot (`draw.rs` `h1_snap`, a title read of unmapped memory; diagnostics only, not the fold; H1's run 4 crash at 57 s was probably the same) |
| `20261201-210546-d2-run3` | release run tree, `m3-ind1`'s switches (`VICTORY_INDIRECT=1`), no snapshot | **300 s, no hang**, no Xid, no crash; `null_tables` 0, alarms 0 / 0 / 0 all run. No captures (release) |
| `20261201-211513-d2-run3b` | diag run tree (the same exe as run 2), run 3's switches, no snapshot, `c6-pic2`'s capture list | **300 s, no hang** (3,750 frames), no Xid, no crash; `null_tables` 0, alarms 0 / 0 / 0. 47 captures. Pictures below |

**The picture** (`picpair.py` against the old core's `g1-base`, anchors 1320 / 1620, the first balcony frames;
`/mnt/M.2/gta6/victory-lean/d2/pic3b-anchored/pairs.png`, `pairs.md`): with indirect dispatches on, the new core's house
is **a steady 3D picture: no black/white swing** (luma 94-146 against the old core's 92-134; every earlier new-core
picture run swung). Missing or wrong against the old core: the vegetation (the palms; the compute chain draws it, G1,
and it is still off), the windows and interior glowing magenta/white, blocky patches and noise along the rail, brighter
and flatter light. The camera's moments line up poorly after the first rows (the old core's captures end at 2580), so
PSNR (8-15 dB) is a guide only. Translate line, per 10 s at the end: indirect dispatches run 836k, left out 0; left out
for want of a pipeline ~107k (393k in one window after load) and the structure builder ~41k (memory by address, off).

**Cost arriving** (not judged): run 1b against `s0-off1` (heavy landing against light, not a like-for-like pair):
p50 54.3 / 50.2, p90 69.4 / 73.9, present_wait 20.8 / 18.6 ms, worker busy 52.1 / 48.6, heap sync 12.1 / 11.0 ms with
138k / 85k slots a window (the folded tables' views are now made), card 92.8 / 92.3 % of the budget, textures 5.07 /
5.03 GB. With indirect dispatches on (run 3b, diag, captures): p50 83 ms, present_wait 67 ms, card up to 93.5 %.

**What it says.**
1. The fold fits on this card with 6,144 slots spare and is exact: every folded read on the card right, both mutation
   sets caught, the review's findings fixed.
2. At the house the heap-cap shortcut's reach is gone: 0 tables read null (were 2,150-3,530 draws and 350-410
   dispatches a frame).
3. The missing reset of the append counters was the cap (H1's finding): with the fold all 566 snapshotted recordings
   reset. The indirect-dispatch hang did not come in two 300 s runs and one 70 s run with indirect dispatches on;
   every earlier run hung at 51-59 s. The cause named in digest 49 (tables past the cap read the null slot, the stuck
   dispatch's included) is consistent with that (I: not proven by a fix-and-remove pair).
4. Alarm 1 fired once in run 2 (slot 0x21000, hole A's first, at ~68 s) and not in runs 1b, 3 or 3b: the holes are
   free only nearly. That slot's view is not made and reads null where it read right before the fold.

**For the PM.** (1) Merge: held on `d2-fold` at the PM's word after run 2's alarm (rule 5's in-doubt case). (2) The
hole: one write into hole A's first slot in one of four runs. Options: option 2 (`docs/D1-HEAP-FOLD.md`); or start
hole A a chunk later, if the census in the city or a desk drive shows the shader-indexed region ends there (6,144
spare slots cover one chunk of 2,048); either needs the census first. (3) The picture is the first steady 3D house
on the new core; what is left visible is the chain's vegetation, glass and interior lighting, and patches on the rail.
(4) With indirect dispatches on, ~107k draws a window wait for pipelines: not looked into. (5) Two of my runs were
wasted by briefing errors (old core, then release without captures); rules added to my notes.


## 52. Session I1: consolidate (2026-12-01). The fold, memory by address, indirect dispatches, the copies and the hold are on `main`, exact; the house is steady on it, with no hang, nothing reading null and all three alarms at 0. Hole A stays D2's: moving it a chunk made tables cross the new seam (alarm 2, 122-181 a run), so the fold design's assumption that tables never cross a chunk edge is overturned

Wave C row I1. Branch `worktree-bridge-cse_01BSwhda7DjRLyUKvkau661Q` (opti), head after this section; run tree `i1-run-new`
(+ the run-only core-new commit, 52e6e89). Scratch: `/mnt/M.2/gta6/victory-lean/i1/`. M unless marked.

**What is merged on the branch, in the row's order.**
1. `d2-fold` (78b8b66), then hole A started a chunk later: `(0x21800, 190,464)`, 4,096 slots spare; native tests follow.
2. `m3-address` (aca8494). Join with the fold as D2's run tree resolved it (read and checked against `d2-run-m3`): M3's
   257-slot run stays just below the null slot. The fold holds while its identity piece ends below the run.
   Silent join: the proof table's length (the compiler would have caught it).
3. Indirect dispatches on by default (`VICTORY_INDIRECT` unset). After the review, only while the fold is on: with
   it off the cap returns, and so does the hang.
4. `c5-copies` (6f2aafe). Joins: the translate line carries M3's and C5's fields. C5's count of by-address users that
   can store goes (M3 runs them). Dropping a resource tells both M3 and the water read back. The proof table
   holds `heaplimit`, `address` and `footprints`.
5. `VICTORY_RESULTS_FIRST` on by default (`=0` gives the old path).
6. From the review (04c2185): the fold's room leaves out M3's run (mirror size read without making the spine); the
   fold is kept only while its sink is strictly below the run.

Not merged (rule 5): `h1-hang`, `s0-split`, `g1-knockout`, `p1-card-lanes`. The run line loses `VICTORY_INDIRECT=1`
and `VICTORY_RESULTS_FIRST=1`; the eight other switches stay.

**Exactness.**
- Native suites: `victory-gpu2` 400 (373 + M3's 21 + C5's 6), `victory-shader` 228, `victory-proof` 3. All pass. Windows
  check of the old core clean.
- Mutation sets: see the end of this section.
- Card proofs (diag, run tree): default set 7/7 (views, constants, copies, mirror, indirect, address, footprints).
  `heaplimit` PASS. `heaps`: every check ok as in D2's `d2-heaps4` (the `folded` record: identity to 1,040,384, moves
  to 0x21800 and 0x53800, sink 1,040,384, null 1,041,450). It fails only the known `house` 1 ms gate, and in one run
  two `speed` timing gates, beside a compile job (0.002 ms in the two quiet runs). Driver lines 0 in all.
- One fresh review of the joins: no fault on the default path. Taken: indirect dispatches tied to the fold; the
  fold's room and the strict bound. Not taken: with the fold off, title slots at M3's run read it (the ledger's
  carried-over row).

**Harvest stress with the hold on.** 25 rounds, optimized with debug assertions, P1's keep-going count (scratch only):
**3 of 3,600 runs fail, all the one kind already on `main`** (a card-owned byte where title and mirror agree and the
oracle expects another), none new. P1 read 4 of 3,600. The stress has always modelled the hold as on (`run` passes
`first = true`), so the failure P1 found was with the hold on in the model. The merge neither causes nor fixes it.

**Runs** (2 of about 3; headless house 300 s, LEAN3, fresh `frozen-house1`, the eight switches, nothing else).

| | `20261201-215457-i1-pic1` (diag, captures) | `20261201-220008-i1-rel1` (release) |
|---|---|---|
| Outcome | 300 s, no hang, no crash; Xid 31 x3 only at the kill | the same |
| Alarms: hole writes / crossing tables / computed into a hole | 0 / **122** / 0 (since the start; first at ~60 s) | 0 / **181** / 0 |
| `null_tables` | 0 / 0 on every line | 0 / 0 |
| Indirect ran / left out | 581k / 0 | 1.12 M / 0 |
| Left out: no pipeline, builder, memory by address | 105k, 36k, 0 | 110k, 40k, 0 |
| Buffer-texture copies: back made, up left out (unmirrored) | 210, 315 | 232, 348 |
| Frame p50 / p90 (t >= 120 s) | 96.2 / 126.8 ms | 80.0 / 112.7 ms |
| `present_wait`, worker busy (last line) | 69 ms, 81 ms | 40 ms, 81 ms |
| Card memory, textures | 92 % of budget, 5.06 GB | 96 %, 5.07 GB |

Cost arriving, not judged.

**Alarm 2.** The error line names the table: title slots 1,230,843-1,230,859 (in the release run 1,230,845-1,230,850).
That is across 1,230,848, the boundary between the two moved stretches. Moving hole A a chunk shorter moved that
boundary from 1,232,896, which no table crossed in D2's four runs, onto the edge of chunk 601, which the title's
tables do cross. The design's assumption (A) that tables never cross a chunk is false at this edge. Such a table's
slots past the boundary read the wrong views (not null).

**The picture** (`picpair.py`, `i1/pic1/vs-d2`, `vs-old`): a steady 3D house, as in D2's run 3b (luma 89-160, no
black/white swing). Glass and interior still magenta. Palms show in several frames with the chain off (not looked into).

**For the PM.** The fold as briefed (hole A a chunk later) does not hold: alarm 2 fires in both runs. Per the row,
nothing went to `main`. Options, each needing one run:
(a) D2's holes as they were (alarm 2 at 0 in five runs; alarm 1 once in four: one slot reads null);
(b) hole A a chunk later and the moved range split in three, so the moves keep D2's boundary 1,232,896. This adds one
untested boundary at another chunk edge; the first extra chunk goes into hole B;
(c) `main` without the fold: M3, C5 and the hold, with indirect dispatches off by default (no steady house);
(d) option 2, the chunk map (2-3 sessions).

**Mutation sets** (native, on the merged tree):
- D2: 15/15 caught. One pattern was stale after D2's review and was applied to the current line.
- M3: 24/29 with `m3/mut/run.py`. On `m3-address` alone the same five behave identically: three patterns no longer
  match that branch's code, and two survive (`open: twice`, `open: only closed`). The merge changed none of them;
  the script on disk is not the one behind M3's 28/29.
- C5: its 20/20 set was not saved as a script; it was not re-run. C5's native tests and card proof `footprints` pass.
- D2's card mutation set (6) not re-run: the card proofs above cover the same paths on the merged build.

**The PM's decision (option a) and what was done.**
- Hole A is back to D2's `(0x21000, 192,512)`; 6,144 slots spare; seams at 1,040,384 and 1,232,896.
- The title's one write into 0x21000 is a counted shortcut on the ledger (`N/descriptor/fold.rs` `HOLES`). When it
  happens, that slot reads null, and alarm 1 counts it on the descriptor line.
- `docs/D1-HEAP-FOLD.md` records that assumption A (tables never cross a chunk) is overturned.
- Kept from the review: indirect dispatches default on only while the fold is on.

**For later sessions (noted, not acted on).**
- The harvest stress fails about 3 in 3,600 runs with the lost-writes fix on (the stress always models it on), all
  of one kind. So the fix is not the cause of that failure; the cause is still unknown.
- M3's saved mutation script (`m3/mut/run.py`) does not reproduce the 28/29 M3 reported: 24/29 on M3's own branch.
- C5's mutation set (20/20) was never saved.
- Palms appear in some frames with the compute chain off (`i1-pic1`), though G1 tied the vegetation to the chain.

**The run on `main` (the merged build + the run-only core-new commit, 5102ef0).** `20261201-221452-i1-pic2`: diag,
captures, the eight switches only.
- 300 s, no hang, no crash, Xid 0 in play. Alarms 0 / 0 / 0 on all 29 descriptor lines (`spare=6144`); `null_tables`
  0 / 0.
- Indirect ran 1.25 M, left out 0. Left out: no pipeline 113k, builder 36k.
- Picture (`i1/pic2/vs-d2`): **a steady 3D house** as in D2's run 3b. Gameplay luma 96-137. One black frame at the
  cut into gameplay, as in every run (1440 here, 1500 in the others).
- Cost arriving, not judged: p50 / p90 88.1 / 104.2 ms (t >= 120 s); `present_wait` 37 ms; worker 85 ms; card 94 %
  of budget; textures 5.1 GB.
Runs in all: 3 (`i1-pic1`, `i1-rel1` on the shorter hole; `i1-pic2` on the final build). The release record is
`i1-rel1`'s: same code except the hole and the fold's room, which changes no slot. A release run of the final build
was not made: the PM asked for one picture run.

## 53. Session I2: the chain, and the PM's desk look (2026-12-01). The compute chain runs 600 s clean on `main` and draws the vegetation, but with it on the title uses hole A (alarm 1: ~900k writes a run; alarm 3: ~2.3 M lanes): the census was taken with the chain off, and the fixed fold does not hold for the chain's own views

Wave C row I2. No code changed. Run tree `/mnt/M.2/gta6/victory-lean/i2/runtree` (`main` 4abbdf2 + the run-only
core-new commit, head 017300a; never pushed). Run plan, with each outcome written before the run:
`/mnt/M.2/gta6/victory-lean/i2/runs-plan.md`. Pictures: `i2/vs-old`, `i2/vs-i1` (`picpair.py`). M unless marked.

**Run 1, `20261201-223251-i2-chain1`** (diag `lean-i2-diag`, headless house, fresh `frozen-house1`, 600 s, I1's
switches minus `VICTORY_HANG_CHAIN_OFF`, chain probe off; 600 s because chain hangs came at ~60-305 s before).

| | `i2-chain1` (chain on) | `i1-pic2` (same code, chain off, 300 s) |
|---|---|---|
| Outcome | **600 s, no hang**, no card-stuck report, no Xid, no crash | 300 s, no hang |
| `hang-chain dispatches` (last line) | **0** (the chain ran) | 3,240 |
| Alarms: hole writes / crossing tables / computed into a hole (since the start) | **903,866 / 0 / 2,280,226** | 0 / 0 / 0 |
| `null_tables` | 0 / 0 | 0 / 0 |
| Left out per 10 s: no pipeline, builder, indirect | 88k, 32k, 0 | 113k, 36k, 0 |
| Compute pipelines given up (making did not end in 20 s) | 4 | 4 |

**The alarms.** Alarm 1 (a title view written into a hole) first at ~65 s, slot 135,181 (0x2100D, 13 slots into hole A),
then about 1,500 a second to the end; alarm 3 (shader lanes whose computed heap index fell into a hole) from ~130 s,
in steps, 2.28 M by the end. Same code as `i1-pic2`, where both read 0; the one difference is the chain. D1's census
(`d1-census1`) ran with the chain off (and indirect dispatches off): its shader-indexed region ended at 0x20c82, and
the chain's views lie just past it, in what the census saw as never written. So with the chain on, hole A is not a
hole (M, one run pair). What it does: those views are not made, and the computed reads into the hole read the sink
(null). The chain runs, in part on null views. Nothing else is touched: a hole write is never made, so it cannot
overwrite the moved slots living there. Alarm 2 stays 0.

**The picture** (`vs-i1`, anchors 1620 / 1620; `vs-old` against the old core's `g1-base`, anchors 1320 / 1620).
- **The vegetation draws:** the islands' trees, the palms beside the house, the plants by the rail, the large tree
  by the yard. With the chain off (`i1-pic2`) none of it is there (G1's finding stands).
- But the island foliage is lilac / white, not green as on the old core (the yard's tree reads close to natural).
  I: the chain's views that fell in the hole read null.
- The rail and deck are darker than in `i1-pic2` (its pink-white glow on the rail is gone) and much darker than the
  old core's sunlit wood.
- Unchanged from I1: glass and window frames glow white / magenta; blocky blue-grey squares on the glass door and
  the deck edges; the water grey-blue where the old core's is teal near the islands; one black frame at the cut
  into gameplay (1440).

**Cost arriving, not judged** (diag, captures, t >= 120 s): p50 ~111 ms, p90 ~125 ms, `present_wait` ~72 ms mean,
harvest worker busy 90-104 ms a frame; card 11.6 of 12.3 GB peak; textures 4.8 GB on the card (109 % of the
texture budget), refused ~1.9k per 10 s.

**Decision taken (the PM's rule for a clean run):** the chain goes on in the run line; `VICTORY_HANG_CHAIN_OFF` leaves
it. With the chain on, alarms 1 and 3 read above 0 by cause (the chain's views in hole A) until the fold is redone;
alarm 2 must still read 0. The ledger row of `HANG_CHAIN` and the fold's `HOLES` row say so.

**Run 2, `20261201-224825-i2-desk`** (release `lean-i2-rel`, desk, fresh `frozen-house1`, chain on, the run line
above): the PM drove it for 4 min 35 s and asked for it to be stopped (interrupted cleanly; no device loss, Xid 0).
**The PM's word on the house** (R, the PM's eyes):
- black surfaces;
- magenta / cyan surfaces;
- foliage in the wrong colour;
- character hair missing;
- **tiles**: square blocks of N x N pixels on the screen that hold an earlier frame's picture and do not change, or
  change only after many seconds. Less noticeable before play started, more noticeable while moving. (Not seen in
  the headless captures, where the camera is near-still; the blue-grey squares on the glass in `i2-chain1` may be
  the same thing, I.)

**What is still wrong in the picture: the input to the picture triage** (the PM's and this session's together; no
cause shown for any of them):

| # | What | Seen by | Notes |
|---|---|---|---|
| 1 | Stale screen tiles: N x N blocks keep an earlier frame, worse while moving | PM (desk) | New; the most visible fault in motion. Headless: square patches on glass / deck edges (I: same) |
| 2 | Black surfaces | PM | Deck and rail much darker than the old core's sunlit wood (captures) |
| 3 | Magenta / cyan surfaces | PM, captures | Glass, window frames and interiors glow white / magenta since D2 |
| 4 | Foliage colour wrong | PM, captures | Islands lilac / white. I: the chain's views in hole A read null (alarms 1 and 3) |
| 5 | Character hair missing | PM | New |
| 6 | Flatter, darker light; water grey-blue where the old core's is teal | captures | Memory by address gave the light its colour on the old core (G1) |
| 7 | One black frame at the cut into gameplay | captures | Every run since D2 |
| 8 | ~88-113k draws per 10 s left out with no pipeline yet; 4 compute pipelines given up (20 s) | counters | Any of 2-5 could be these |
| 9 | The fold does not hold for the chain's views (alarm 1 ~900k, alarm 3 ~2.3 M a run) | counters | To the PM: option 2 (chunk map) or a census with the chain on |

Runs: 2 of about 2 (`i2-chain1`, `i2-desk`). Cost arriving, not judged.

## 54. Session N2: the fold, redone (2026-12-02, overnight). With everything on, the holes are free in the census run; what I2 saw was the shader-indexed pool reaching past its usual top, not the chain's views. Tables cross half the ring's chunk edges, so the fold gets twins behind its seams; the moved slots go to the top of the pool. Built on branch `n2-fold`: alarms 0 / 0 / 0 in two 600 s house runs with the chain and indirect dispatches on

Wave C row N2 (overnight, unattended). Branches (opti, not merged): `n2-fold` (2b3579f, the fold), `n2-census`
(2412a19, the census, diagnostics only). Journal and scratch: `/mnt/M.2/gta6/victory-lean/n2/` (`journal.md`,
`tools/census.py`, `census2/`, `pic-fold2-vs-i2/`). Design: `docs/D1-HEAP-FOLD.md`, section "N2". M = measured at
the house, I = inferred, A = assumed.

**Step 1, the census with everything on.** `VICTORY_HEAP_CENSUS=1` (branch `n2-census`): per title slot, written
(records scanned from title memory each second, and every hole write exactly), covered by a draw's or a dispatch's
table, inside a table (a seam there splits it), and computed into a hole by graphics, compute or the chain's programs
(an atomic `or` into a bitmap in the alarm buffer, by lanes whose index falls into a hole, in a branch); every chunk
edge a table crosses, with how far it reaches; table lengths.
- `n2-census1` (20261201-233441): **void.** The first census noted every lane's computed index, pixel shaders
  included; same-address atomics made the card crawl from frame 1,316 (~37 batches per 3.7 s, no hang). Only its table
  data to frame 1,421 is kept.
- `n2-census2` (20261202-000150, diag, 600 s, I2's seven switches): 3,087 frames (the census slows it to p50 258 ms),
  no card stuck, the chain ran.
  - **Both D2 holes unused all run:** 0 hole writes, 0 lanes computing into them (any kind), no table there; alarms
    0 / 0 / 0 on all 59 lines.
  - The shader-indexed pool's used part ends at 0x20806 (D1: 0x20c82; `i2-chain1`: at least 0x2100d; D2's `d2-run2`:
    0x21000). `i2-chain1`'s first hole write came at ~66 s (frame ~1,420), D2's at ~68 s; census2 passed frame 3,000
    with none. **Reading (I):** chunks 0-159 are the title's shader-indexed pool; hole A is its unused top; its
    high-water varies by run. N1's `t5-keep` (chain on, `main`) also read alarms 0 / 0 / 0. So I2's "the chain's views
    lie in hole A" was one run where the pool grew further.
  - **Tables:** 57.6 M (p50 28k a frame, max 50k); **the longest 258 slots**; 2.62 M cross a chunk edge; 219 edges
    crossed, 216 of the ring's 431; a crossing table reaches at most 226 past the edge. Slots no table ever spans: 432
    of the ring's 884,736. D2's seams were never crossed; 1,230,848 was (162 tables, as in I1).

**Step 2, the decision: a fixed fold fits; built.**
- **Twins:** behind each piece that another follows, a second copy of the first 257 title slots past the seam, written
  by every host write of those slots (the key cache's copies, nulls, texture views, makes in place, eviction, strides;
  ~514 slots). A table reaching up to 257 past its piece's end reads on into the twin, so a seam no longer needs an
  edge tables never cross. Nothing per draw, nothing on the submit thread.
- **Layout** (this card, room 1,041,193): identity to 1,040,935 (off a chunk); title 1,040,935 + 18,175 into hole B,
  its twin behind it; the other 186,074 slots into **the top of the pool** (0x22926 - 0x4ffff). The pool keeps
  0x0 - 0x22925 as its own slots: 6,438 past D2's hole A start, 8,479 past census2's top. Growth into that margin reads
  right; past it, alarm 1 (now with distinct slots, lowest and highest on the descriptor line) and alarm 3.
- Alarm 2 now means a table reaching past a twin, or running from a piece into a hole inside it.
- Exactness: native `victory-gpu2` 402, `victory-shader` 230, `victory-proof` 3; native mutations 11 / 13 (two
  equivalent); card mutations 2 / 2 (twin writes dropped; the twin's strides word dropped); card proof `heaps` (`n2-heaps1`): all 39 `folded` checks pass, among them
  tables across each seam read through the twin and a byte-copied record read through the identity twin (the one fail
  is the known `house` 1 ms gate). One fresh review before the runs: no missed twin write; five findings fixed (a
  double make that could disagree, a table running into a hole inside its piece, single-move guards, two proof gaps,
  a comment).

**Runs** (diag, headless house, fresh `frozen-house1`, 600 s, chain and indirect dispatches on):

| Run | Switches | Frames | Alarms | `null_tables` | Hole slots | Hang |
|---|---|---|---|---|---|---|
| `20261202-002728-n2-fold1` | I2's seven + N1's texture room (10,240 / 9,216 MB) | 5,045 | 0 / 0 / 0 on every line | 0 / 0 | 0 | none |
| `20261202-003739-n2-fold2` | I2's seven (as `i2-chain1`) | 5,866 | 0 / 0 / 0 on every line | 0 / 0 | 0 | none |

Picture (`picpair.py`, `n2-fold2` against `i2-chain1`): the same steady house; the foliage still lilac / white. With
census2 and N1's `t5-keep` (alarms 0, foliage lilac), **the foliage colour is not the hole** (to N1's triage). Cost
arriving, not judged: whole-run p50 127 / 109 ms (diag, captures).

**Measured and assumed.** M: the census (one run), the two runs' alarms, the proof, the tests. I: that 0x0-0x4ffff is
one pool growing from the bottom, and that the high-water varies with something other than frame count. A: that no
table longer than 258 slots exists (none in 57.6 M).

**What must hold in the city** (I): (1) the pool's high-water stays below 0x22926 (the house: ~133-137k slots
against a limit of 141,606, a 3-6 % margin; the weak point); (2) no table over 258 slots crosses a seam; (3) the
heap's size and the ring's place stay as at the house. Failing (1) shows as alarm 1 with its slots, and alarm 3; those
views read null, nothing else. (2) shows as alarm 2.

**The larger design, brought up to date and sized** (`D1-HEAP-FOLD.md`): option 2 (chunk map) needs twins per host
chunk too (295 host chunks for the ring's 432) and runs dry with two frames in flight (I); option 3 (new: two host
heaps, the draw picks the one holding its tables; the pool whole in both, no epochs, no shader fold), ~2 sessions.
Recommended: option 3, and only if a city census says the pool outgrows the fixed layout.

**For the PM.**
1. Merge `n2-fold` (it replaces D2's fold on `main`: twins instead of luck at the seams, the pool's margin where it
   grows, identity to the room). Recommended: yes. It met the row's exit at the house in two runs; the hole-A write
   ledger row and I2's chain reading are superseded.
2. Next check for the fold: a census in the city (the pool's high-water). The census build is on `n2-census`; the old
   core's diagnostics build on a PM drive also serves (the title's use does not depend on the core).
3. Runs: 3 counted (census2, fold1, fold2) of about 3, plus one void (census1) and the card proof and mutations.
4. My mistake: a compile check at 23:07 ran without the build lock, beside the last ~40 s of N1's `1b-new1` speed run
   (N1 kept the run and reports the clean blocks beside it).

**Merged (2026-12-02, the PM's word):** `n2-fold`'s four commits on `main` after digest 55, code identical to the
tested branch (`main` had moved by docs only); no new build or test run at the merge (the PM's call: tested on the
branch). The census stays on `n2-census`.

## 55. Session N1: speed check 1b, then the picture triage (2026-12-01/02, overnight)

Wave C row N1. Run plan with each run's purpose written before it was queued, and the session journal:
`/mnt/M.2/gta6/victory-lean/n1/runs-plan.md`, `journal.md`. M unless marked.

### Part 1: speed check 1b. The new core on `main` (chain on) runs the house at ~105 ms against the old core's ~47; the harvest worker sets the frame

**Builds.** `main`'s code is I2's run tree (docs only since 4abbdf2), so I2's builds were reused: `lean-i2-rel`
(release, `main` + the run-only core-new commit, 017300a) and the frozen old-core binary `lean-sc1-old` (speed
checks 1 and 1a). Four headless house runs, 300 s, fresh `frozen-house1`, LEAN3, queued together and alternated:
`20261201-230307-1b-new1`, `-230816-1b-old1`, `-231358-1b-new2`, `-231907-1b-old2`. New core with the run line's
seven switches (chain on: `COMPARE`, `NO_WATCHDOG`, `ROOT_VIEW_MB=1`, `SEAL`, `SHADER_LOOP_LIMIT=256`, `TRANSLATE`,
`TEXTURE_VIEWS`); old core with none, as in 1a. All four ran to time, Xid 0, no device loss. Medians over t >= 120 s
(`sc1/sc1.py`, `s0/s0.py`); card busy, VRAM and RSS from the digest (whole run).

| House, per frame | 1b new 1 | 1b new 2 | 1b old 1 | 1b old 2 | 1a new (digest 33) | Budget (V2 s.4) |
|---|---|---|---|---|---|---|
| Frame p50 / p90 / p99 (ms) | **105.9** / 126.0 / 191 | **104.7** / 121.5 / 157 | **47.8** / 72.0 / 99.7 | **46.3** / 73.5 / 97.8 | 35.7 / 44.6 / 56 | < 33 in a city drive |
| p50 by 60 s block (120-180 / 180-240 / 240-300) | 106.4 / 101.7 / 110.6 (*) | 105.4 / 106.2 / 100.1 | | | | |
| Frames a second | 9.3 | 9.5 | 19.4 | 19.5 | 27.0 | |
| `land_blocks` (class) | 20.0k (heavy) | 21.3k (heavy) | | | 9.5k (light) | |
| Harvest worker busy (ms) | **105.4** | **101.3** | (submit thread worked 44.8) | (42.1) | 30.5 | |
| of it: watch / views / step 4 (card tiles; plain) / readback / label / join | 10.1 / 8.8 / 67.6 (63.4; 2.7) / 6.5 / 4.3 / 4.3 | 9.9 / 8.8 / 66.5 (62.7; 2.5) / 6.4 / 4.2 / 4.3 | | | | |
| Beside it: the subscribers (texture uploads, descriptor sync) | 19.9 | 19.0 | | | | |
| Landing (ms) / results held a frame | 26.0 / 136 | 29.4 / 119 | | | 12.2 / 0 | |
| Title waits: `present_wait` / beyond card completion (`title_wait_ms`) | 67.4 / 0.00 | 71.1 / 0.00 | at presents 8.2 | 7.6 | 9.3 / 0.00 | <= 3: met |
| Submit thread (ms) | 1.57 | 1.55 | 44.8 | 42.1 | 1.26 | <= 5: met |
| Card busy (digest) / our card work `card_ms` | 33 % / 10.9 | 34 % / 10.4 | 92 % / passes 5.6 + copy-back 13.9 CPU | 93 % / 5.2 + 13.3 | 33 % / 5.25 | <= 3: **not met, 3.5x** |
| of it: compare MB / ms; readback MB; page copies MB | 495 / 5.2; 37.5; 49.0 | 491 / 5.1; 38.7; 45.8 | | | 278 / 3.0; 28.8; 53 | |
| Heap sync slots / ms; harvests | 149k / 10.9; 31 | 114k / 9.7; 30 | | | 66.6k / 5.7; 27 | |
| Card memory: ours / the system's budget | 10.20 / 11.21 GB (91 %) | 10.03 / 11.10 GB (90 %) | | | | under, margin thin |
| Textures on the card | 5.07 GB | 5.06 GB | | | 3.63 GB (views off) | |
| VRAM max (digest) / RSS max | 11.08 GB / 17.2 GB | 11.03 / 16.4 | 10.86 / 30.7 | 10.84 / 30.0 | | |

(*) Run 1's last block overlapped a 16-core compile of another session (N2's report: ~35-50 s before its end, no
build lock). That block reads ~5-9 ms slower than the first two; the run is kept, run 2 is clean and agrees within
1.2 ms. Host pipelines were still being made to t ~182 s in both new runs (3,416 made, 565 loaded from the library);
block 1 against block 2 shows no visible cost of it.

Invariants at the end of both new runs: per-draw objects, deferred steps, submit other, copy-back bytes, sync points,
missing calls, stuck waits, scatter and compare fallbacks all 0; `find_passes` 116-120k (the compare, on by switch,
as since 2.8b); first-touch fetches ~1,000 a run.

**What paces the frame: the harvest worker** (M; sure). Its busy time a frame (101-105 ms) equals the frame
(105-106 ms); the card is busy a third of the time (33-34 %); our card memory is at 90-91 % of the system's budget,
under it, and nothing waits on card memory (the texture policy refuses filled textures instead: part 2). The title's
wait sits in `present_wait` (67-71 ms), which is the line waiting on harvests; `title_wait_ms` beyond card completion
is 0. Inside the worker, **step 4's card tiles are 63 ms of the 105** (60 %), and they grew with the memory the card
writes:

| Release, house | Frame p50 | Step 4 card tiles | Compare MB a frame | Worker busy |
|---|---|---|---|---|
| `s0-off1` (indirect dispatches off, no fold) | 50.2 | 10.8 | 278 | 48.6 |
| `i1-rel1` (+ fold, indirect dispatches, by address, copies, hold; chain off) | 80.0 | 35.5 | 373 | 82.1 |
| **1b** (+ the chain) | **105** | **63** | **491-495** | **101-105** |

Not split by these runs (I): how much of step 4's card-tile time is visiting tiles and how much is waiting on the
landing's card lock (26-29 ms of landing a frame on the same tiles; digest 30-31, P1's lock waits). The old core
(card 92-93 % busy, submit thread 42-45 ms) paces on its submit thread and the card, as in speed checks 1 and 1a.

**Caveats, stated with the numbers.**
- Not a parity frame (Wave C rule 1): the picture still differs (part 2), so this is "cost arriving", not a result.
- The chain runs partly on blank views: its views in hole A are not made (fold alarms 1 and 3, digest 53) until N2.
  Its card work and its written memory may grow when they are.
- Both new runs fell in the heavy landing class (20-21k blocks); 1a's were light (9-10k). No light pair exists for
  1b; the classes are content (digest 32), and the 1a -> 1b gap (35.7 -> 105) is far beyond the class effect.
- Since 1a the frame carries: textures on (C1/C8), indirect draws and dispatches, memory by address, the copies, the
  hold, the fold (its 6,144 spare slots; heap sync 66k -> 114-149k slots), and the chain.

**For the PM (part 1).** The like-for-like frame is ~105 ms against the old core's ~47 (2.2x slower), where 1a's
partial frame was 35.7 (faster). The limit is the PC side, not the card: the pacing thread's harvests, and inside
them the card tiles, which scale with what the card writes. This is the input the plan names for the pacing-thread
design session (fewer or overlapping harvests); no lever was tried (no tuning).

### Part 2: the picture triage. Two texture-memory mechanisms cause most of what is wrong; no small exact fix exists for them; nothing merged

**Method.** Each difference was found by comparing what the two cores do before guessing: the new core's counters
against the old core's lines; diagnostics-only instruments on the new core (branch `n1-triage`, opti `fb82e23`, run
tree `a247a46`: no-pipeline draws by reason, cast views shown on their own texture, typed views off their element);
and knock-outs on the old core that give it one new-core rule at a time (branch `n1-knockout` = `g1-knockout` +
`dfe5c74` `views` + `b108566` `alias`). Pictures by `tools/picpair.py` and a four-column sheet
(`n1/tools/sheet.py`), each core anchored at its first frame after its black cut (old 1140 / 1080, new 1500 /
1560). Reference: `20261201-232417-t2-old300`, the old core (`lean-g1`, knock-outs off) over 300 s with I2's capture
list, so the new core's later shots have partners. All runs headless house 300 s, fresh `frozen-house1`, LEAN3,
diag; every run's purpose was written before it was queued (`n1/runs-plan.md`).

| Run | Build / setting | Statement (before) | Result |
|---|---|---|---|
| `232930-t3-room` | `main` (`lean-i2-diag`) + `TEXTURE_ROOM_MB=10240 TEXTURE_BUDGET_MB=9216` | the faults come from filled textures refused or evicted for room | refused 0; **black deck, magenta-white glass, square blocks, silhouette gone** |
| `234525-t4-instr` | `main` + instruments (`lean-n1-diag`) | name the no-pipeline draws, cast misses, typed views left null | below; also the "before" picture of `main`'s code |
| `235054-t5-keep` | `main` + room, no budget, idle 100,000 s | the late pink-white surfaces are slots left null by textures let go | evicted 0, null 0; **late pink-white gone** |
| `235637-t6-oldviews` | old core, `views`: off-place buffer views on the shared copy (the new core's rule) | the missing beard comes from those views | beard present: ruled out |
| `001202-t7-oldalias` | old core, `alias`: no copy for non-castable placed views (as the new core) | those views make a visible difference | none visible (19-21 dB, as run to run): ruled out |
| `002009-t8-oldslow` | old core, captures every frame 900-2400 (frames ~95-101 ms in t 40-180 s) | the title drops the beard when frames are slow | beard present: ruled out |
| `004824-t9-root16` | `main` + t5's line, `ROOT_VIEW_MB=16` (run line: 1) | foliage colour or beard come from root views bound only 1 MiB into the mirror | **worse**: island foliage largely gone, character dark with broken shapes (reads reaching past their buffer) |
| `005935-t10-rootbuf` | branch `n1-root-buffer` (`e9b640e`): a root SRV inside a title buffer reaches the buffer's end (the old core's rule), t5's line | the beard / foliage come from root SRVs cut at 1 MiB inside their buffer | character whole, **beard still missing, foliage still lilac**: ruled out |
| `002728-n2-fold1` (N2's run) | N2's redone fold, room switches; fold alarms 0 / 0 / 0 | – | foliage still lilac, beard missing: the foliage is not hole A |

**The differences, worst first** (digest 53's list, with the PM's desk items):

| # | What | Cause (evidence) | Kind | Fixed? | Size of what is left |
|---|---|---|---|---|---|
| 1 | Stale square tiles (desk) / blue-grey 64-px squares on glass and deck (headless) | Filled textures refused at the room: their slots stay empty (null) (t3: gone with room; old core refuses none). Desk tiles: I, the same squares | texture room | no | card memory (below) |
| 2 | Black / dark surfaces: deck, rail, walls | as 1 (t3: sunlit wood) | texture room | no | as 1 |
| 3 | Magenta / white glowing glass, frames, interiors | as 1 (t3: gone) | texture room | no | as 1 |
| 6 | Flatter light, character in silhouette; water grey-blue | as 1 (t3: lit character, teal water by eye) | texture room | no | as 1 |
| 10 | (new) Pink-white rail and furniture in later shots, with room | Textures let go (budget or idle) leave their slots null; nothing makes them again because the title never rewrites those views (t5: gone with nothing let go; ledger `evict_textures`). The old core re-makes at the draw that reads the slot (per draw: forbidden) | texture residency | no | a design: below |
| 5 | Beard and hair missing | **Not found.** Ruled out (M): texture room and eviction (t3, t5), off-place buffer views (t6), the five cast views (t7), slow frames (t8), root SRVs cut inside their buffer (t10), the fold (n2-fold1), and by G1's knock-outs (beard present with the chain, by-address, twins or uploads left out on the old core); not a pipeline left out (same set as the old core); the title binds nearly the same shaders on both cores (2,361 vs 2,413) | fault (new core), cause open | no | needs a draw-level comparison (the face draws on both cores); 1 session to build, the PM's call |
| 4 | Foliage lilac / white | **Not found.** Not hole A (`t5-keep` and N2's `n2-fold1`: alarms 0 / 0 / 0, foliage lilac); not root SRVs cut at 1 MiB (t10); not the old core's off-place views or cast copies (t6, t7: green on the old core with them out). G1: the chain draws the vegetation, so its colour is in the chain's inputs or outputs | fault (new core), cause open | no | as 5: a draw-level comparison of the chain's dispatches and the foliage draws |
| 7 | One black frame at the cut into gameplay | The title's: the old core has it too (frame 1080, luma 0) | none | – | – |
| 8 | ~88-113k draws per 10 s left out with no pipeline | The old core's four named leave-outs (t4, per 10 s): ray-tracing hit shading without BVH 86-89k, the four given-up compute pipelines ~440 (same hashes on both cores), the one compute shader that does not translate ~87 (old core too), ray activation ~87; the old core drops ~970-1,010 a frame by the same rules | none (ray tracing is off on both) | – | – |
| 11 | (found) 5 R9G9B9E5 views (1920x1080, 960x540, 720x408, 192x108, 2048x2048) shown on their own texture (title memory) | Their written R32_UINT texture is not castable (I: a render target); the old core copies it before each read; the new core left those copies out (ledger, C6) | missing work | no (invisible: t7) | castable render targets + a render-target write in the device probe: ~0.5 session |
| 12 | (found) Typed float3 views at a mirror place off 12 left null (~17 a second); raw views off 16 read wide loads from the boundary below (~670 slots a frame) | The mirror keeps addresses modulo 64 KiB; the old core gives them copies of their own | fault | no (invisible at the house: t6) | design (a mirror alias shifted by one tile, or the translator splitting wide loads: the PM's choice in the ledger) |

**Texture memory, the cause of items 1, 2, 3, 6 and 10.** Two mechanisms, both measured:
- **Room** (items 1-3, 6). On `main` filled textures sit at the 2 GiB floor (`filled_mb` 2,048) and 1-6k are refused
  per 10 s: what the mirror (3.4 GB, 69 % loose), the compare (0.58 GB) and written textures (2.8 GB) leave of 95 %
  of the system's budget. With room (t3) the house settles at 5.2-5.3 GB of filled textures; the old core holds
  ~3.2 GB filled (5.1 GB of textures, 1.9 written). Short: ~1.2 GB to match the old core, ~3.2 GB to hold t3's set
  (I, from the two runs). Where it can come from (M, digest 46 and C10): loose memory leaving the card (M2's PC
  side, 2.34 GB); the written textures held only by unordered-view slots (857 textures, 1.6 GB, the PM kept them
  made, C10); the compare's reference (0.58 GB).
- **Residency** (item 10). A filled texture let go writes its slots null, and a slot the title never rewrites
  stays null for good. With nothing let go (t5) the filled set grew 4.8 -> 6.4 GB in 300 s at the house, so "never
  let go" does not fit either: the core needs a way to know a let-go texture is wanted again, which the old core
  learns per draw. Option (I, ~1 session): let go to a small copy (the C8 smaller-copy path, a mip tail of a few
  KB), never to null, and grow it again when the title re-creates the view or a list names it. Option (I, 2-3
  sessions): a card-side use bit per heap slot written by the translated texture reads, read once a frame.

**Root views (t9, t10).** The run line's `VICTORY_ROOT_VIEW_MB=1` cuts root SRVs at 1 MiB; the code's default (16)
lets them reach past their buffer and breaks the character (t9). Branch **`n1-root-buffer`** (opti, `e9b640e`; run
tree `b9fa8ca` with the core-new commit) binds a root SRV inside a title buffer to the buffer's end, the old core's
rule (native 401 pass, new test, 3 of 3 mutations caught; one fresh review: no bug in the new `Buffers::reach`; two
risks: once the mirror's room is full a whole-buffer extent can leave the draw out and retry per draw, and the extent
can be smaller than the old cap, suggested `max(reach, cap)`). It changes nothing visible at the house (t10). **Not
merged (rule 5)**: no visible gain, and the review's first risk would need its own answer. For the PM: keep the run
line's 1 MiB; the code default of 16 MiB is harmful (t9).

**What was fixed tonight: nothing visible.** No cause found is small and exact: the two texture mechanisms are card memory
and a residency design; the cast and off-place view items are exact but invisible at the house and each needs a
probe or a design; the beard is open. The instruments and knock-outs stay on their branches (rule 5).

**Before-and-after sheet:** `/mnt/M.2/gta6/victory-lean/n1/before-after.png` (old core | `main` | room | room and
nothing let go, six moments); late shots `n1/sheet-late.png`; pairs `n1/pic-*`.

**Runs:** 13 of about 14, none void: 1b x4 (part 1); `t2-old300`, `t3-room`, `t4-instr`, `t5-keep`, `t6-oldviews`,
`t7-oldalias`, `t8-oldslow`, `t9-root16`, `t10-rootbuf`; plus N2's `n2-fold1`, read here. Builds: `lean-n1-diag`
(instruments), `lean-n1-ko`, `lean-n1-ko2` (old-core knock-outs), `lean-n1-root` (the root-view branch).

### For the PM (N1)

1. **The pacing thread (part 1).** The like-for-like frame is ~105 ms against the old core's ~47, set by the harvest
   worker; its card-tile step grows with what the card writes (11 -> 35 -> 63 ms as indirect dispatches, then the
   chain, came in). Recommendation: start the pacing-thread design session (fewer or overlapping harvests) now, with
   these numbers; the card (33 % busy) and card memory are not the limit.
2. **Texture card memory (items 1-3, 6).** The four worst picture faults are filled textures refused for room.
   Recommendation: take M2 (loose memory, 2.34 GB, to a PC side) first, the largest measured source; then look at the
   1.6 GB of written textures held only by unordered-view slots (your C10 decision kept them made). ~1.2 GB matches the
   old core's filled set, ~3.2 GB holds t3's (I).
3. **Texture residency (item 10).** A let-go texture's slot stays null for good. Recommendation: one session to let
   go to a small copy (a mip tail) instead of null, grown back when the title re-creates the view or a list names it
   (I, ~1 session); the card-side use bit (2-3 sessions) only if that leaves faults.
4. **Beard / hair and foliage (items 4, 5): cause not found**, with twelve candidates ruled out between them. The next
   step is a tool, not another guess: a draw-level comparison of the face draws and the chain's dispatches on both
   cores (~1 session to build). Recommendation: after 2 and 3, since their faults hide everything else on `main`.
5. **Root views.** Keep the run line's `VICTORY_ROOT_VIEW_MB=1`; the code default (16) breaks the character (t9).
   `n1-root-buffer` (the old core's whole-buffer rule) is exact for what it covers but invisible at the house; not
   merged. Your call whether it waits for the review's room-full risk to be answered or is dropped.
6. **Picture runs from now on.** Judge non-texture faults with the room switches on in diag picture runs
   (`VICTORY_TEXTURE_ROOM_MB=10240 VICTORY_TEXTURE_BUDGET_MB=0 VICTORY_TEXTURE_IDLE_S=100000`); never in speed runs.

## 56. Session M2a: PC-memory tiles under the mirror (2026-12-02). It works: one reserved buffer takes tiles from PC-memory heaps beside card heaps, bound, rebound and soaked with 0 driver lines; the card reads PC tiles at ~27 GB/s (x16 card tiles streaming, x23 random), so the move's cost is the bytes the card reads from them a frame

Wave C row M2a. Harness only, no game run. Harness case **`pcmem`** (`crates/victory-proof/src/proofs/pcmem.rs`, runs
only when named: `scripts/p2/selftest.sh <run> --only pcmem [--soak-rounds N --soak-gib G --burst-calls C]`). Build
`lean-m2a` (diag, `f33f8ff`). Real stack: Wine + vkd3d-proton (the selftest prefix's) + RTX 4070 Ti, tiled resources
tier 4. Synthetic data only. Runs (`/mnt/M.2/gta6/victory-lean/p2/selftest/`): `m2a-pcmem1` (basics + cost),
`m2a-soak1` (4 rounds x 3 GiB, bursts of 64 calls), `m2a-soak2` (30 x 4 GiB, bursts of 16), `m2a-soak3` (30 x 4 GiB,
bursts of 128). **All PASS, driver lines 0 in all four.** M unless marked.

**The answer: yes.** A reserved buffer's 64 KiB tiles can come from a heap in PC memory and from card heaps in the
same buffer, on this stack, in every property asked. The form the earlier attempt broke on (tiles into heaps opened over
the title's own memory, `OpenExistingHeapFromAddress`, on the software adapter) was not tested and is not this one.

### Where each heap kind lives (the system's count, DXGI local / non-local, 256 MiB heap made and written)

| Kind | Card memory | PC memory | CPU writes / reads into it |
|---|---|---|---|
| default (card) | +256 MiB | 0 | - |
| custom, pool L0, write-combine | 0 | +256 MiB | 19.3 GB/s / 0.16 GB/s |
| custom, pool L0, write-back | 0 | +256 MiB | 21.9-22.8 / 6.95 GB/s |
| readback | 0 | +256 MiB | 19.5-23.2 / 6.67 GB/s |
| **upload** | **+256 MiB** | 0 | 15.3 / 0.03 GB/s |

- **An upload heap is card memory here**: vkd3d-proton puts it in card memory the CPU can write (ReBAR) on cards of
  9 GB or more, up to 1/16 of the card (R, `resource.c` `vkd3d_memory_info_upload_hvv_memory_properties`), unless
  `VKD3D_CONFIG=no_upload_hvv` (which game runs set, digest 21; the selftest prefix does not). Custom pool-L0 heaps
  are PC memory either way (R: device-local types are filtered out when not asked for). **So the PC side must be a
  custom pool-L0 heap (or readback), never an upload heap.** The same holds for anything else the core wants out of
  card memory.
- vkd3d-proton binds a tile to whatever memory the heap holds and does not check its kind (R, `command.c`
  `UpdateTileMappings`); the driver accepted all four.

### Basics, each kind (all four pass every check)

A 64 GiB mirror with tiles in runs of 8: card / PC / card / PC, plus an alias.
- CPU stores into the PC heap (through a buffer placed over it, mapped once and kept mapped) are read right by the
  card through the mirror, by copy and by a shader view across the seams, including a view off the tile grid across
  two card/PC seams. The alias reads the same bytes.
- **CPU writes seen at the next submission:** 32 rounds, card work queued ahead each time, a 4 KiB run and lone dwords
  changed per round. In half of the rounds the list was recorded before the CPU wrote, then submitted. Every round
  read the new bytes, with no flush, no unmap and no copy.
- **Card writes:** shader stores into PC tiles through the mirror are read right by the CPU (mapped pointer) and by a
  copy. Plain stores only; atomics into PC tiles are not tested. Loose memory is not card-written (digest 46).
- **Rebinding:** PC -> card tiles, card -> the same PC tiles (their bytes kept), to a second PC heap, to null (copies
  out zeros, device stays) and back. All right.

### Soak (like 2.1's r5)

64 rounds, each a fresh 64 GiB mirror. Each round binds ~4 GiB in 2,048 regions of 1-64 tiles, 16 regions a call,
calls alternating PC heaps (64 MiB each, stamped by CPU stores) and card heaps (stamped by copies), in bursts behind
running card work. Then ~25 % of the regions (~500) are rebound to the other kind and stamped again. Every stamp is
checked after its burst, after each rebind burst and at the end; shader probes run each burst. Rounds take
write-combine, write-back and readback in turn.
- **~260 GiB bound in all (~160 GiB of PC tiles, rebinds included) and ~32k region rebinds. Every stamp right, device never lost,
  0 driver lines in four processes.**
- 2.1's soaks never unmapped or rebound. This one does, so rebinding a mirror tile, card <-> PC, is now soaked too (a
  harness bar, not the city).
- Bind times: a burst of 16 calls took 22-41 ms. This includes making the heaps and is not split out.

### Card-time cost (identical for the three PC kinds, in all four processes)

| 128 MiB streamed (`sum`, 16-byte loads) / 2.1 M dependent random dword loads over 256 MiB | Streaming | Random |
|---|---|---|
| Card tiles | 0.307 ms (437 GB/s) | 0.481 ms |
| **PC tiles** | **4.99 ms (26.9 GB/s), x16.2** | **11.04 ms, x22.9** |
| Half card / half PC, 1 MiB runs | 2.49 ms, x8.1 | 5.44 ms, x11.3 |
| **Fallback: a second buffer** (placed over the same PC heap) | 4.99 ms, x16.2 | 11.04 ms, x22.9 |

- **The card reads PC memory at the PCIe link's speed (~27 GB/s): +35 ms for each GB it reads** (2.3 ms on card
  tiles, 37.2 on PC tiles). Scattered reads cost about 23x.
- A mixed buffer costs exactly in proportion to the share of the reads that land on PC tiles. Card tiles beside PC
  tiles lose nothing.
- **Tiles and a second buffer cost the same card time to the microsecond**, so card time does not choose the form.
- The upload heap rows (card memory) read at card speed. In the upload kind's pass the card's own tiles also read at
  half the speed of the other kinds' passes (0.63 against 0.31 ms streaming), in 4 of 4 processes. The cause was not
  looked at; it has no bearing on the PC side. The ratios within a kind stand.
- What it means for the frame (I): the cost is **(bytes the card reads from loose memory a frame) x ~35 ms/GB**, not
  the 2.34 GB moved. 1 ms of card time buys ~29 MB a frame of streamed reads, less if they are scattered. **Nobody has
  measured how much of loose memory the card reads a frame**: S0's split counted writes and compares, not reads. For
  scale only, the old core's ~1.07 GB of in-place buffers moved to the card was worth ~2.9 ms (digest 17). By this
  rate that is ~80 MB read a frame from them, but those were buffer objects, not loose memory.

### Which form the loose-memory move can take (for the PM; the move waits for P2)

1. **PC tiles under the one mirror (recommended).** `locate` keeps one buffer (`MirrorBuffer(0)`, `card.address`), and
   every view, root view and copy stays as it is. The choice is per tile (64 KiB) at first bind, by the S0 split
   (loose = no live title buffer over it). Heap kind: **custom, pool L0, write-back**. It reads at the same card speed
   as write-combine, writes as fast, and CPU reads are 40x faster (6.9 against 0.16 GB/s), which matters if the
   harvest or "last sent" reads those pages. Readback heaps are the same memory in vkd3d-proton; the custom heap is the
   honest name. Never an upload heap (card memory).
2. **Reversible per tile.** Rebinding works and is soaked. A loose tile the card turns out to read hard can go back to
   card tiles: copy its bytes to a card heap tile, then rebind it, ordered on the queue. That is a way to meet the
   gate's card-time stop rule without moving whole regions back. It is a rebind, which decision 1 avoided until now.
   The harness now covers it; the city does not.
3. **Fallback, a second buffer in PC memory beside the mirror.** It works too (the placed buffer above) and costs the
   same card time. It is coarser (whole regions, 15 of them; `locate` must name two buffers) and gains nothing.
   **Not needed.**
4. **For P2 (I, not tested):** with loose pages in PC tiles, the harvest could write a dirty loose page straight into
   its tile (CPU stores at ~22 GB/s, seen at the next submission, as proved). That page would skip the ring and the
   sync copy. The hazard: a list already submitted may still read the old bytes. The proof covers only writes made
   before the submission that reads them, so writing in place needs the same ordering the harvest has today.
   This is the harvest design's question.

**Costs beside card time (I):** the PC side is pinned PC memory (~2.3-2.4 GB at the house, more in the city) in the
title's process, inside the run's memory fence. Atomics into PC tiles and the city's bind pattern are not tested.
## 57. Session P2: the harvest, designed (2026-12-02). Step 4's 63 ms is byte work, not waiting; half of its runs are echoes of landings on shared view pages, half title stores into tiles the card does not write; design in `docs/HARVEST-DESIGN.md`

Wave C row P2. Run plan: `/mnt/M.2/gta6/victory-lean/p2-harvest/runs-plan.md`; per-run numbers and tools beside it.
M unless marked.

**Instruments (diagnostics, not merged, rule 5):** branch `p2-harvest-instr` (opti, `910205a`): `VICTORY_P2_PROBE=1`
splits step 4's card-tile visits by phase and classifies each changed run by where it came from (the landing marks
the dwords it stores per address; a run is own / alias / fresh); the step-4 bench takes `STEP4_SHAPE` and carries a
fused word-at-a-time prototype. Run tree `p2-harvest-run` (`a896a32`, + core-new). Build `lean-p2-probe` (release).

**Runs:** 2 of about 2, none void, both heavy class (`land_blocks` 19.3k / 21.6k): `20261202-064732-p2-probe1`
(probe on) and `20261202-065351-p2-ctl1` (probe off), headless house 300 s, the seven run-line switches plus
`VICTORY_LAND_SPLIT=1 VICTORY_FRAME_TRACE=1`. Frame p50 112.5 / 111.6 (1b: 105; `main` now has N2's fold, and the
landing split and trace were on).

**Findings.**
- Step 4's card tiles (control 66.7 ms a frame): shard takes with their waits 1.5 ms; the worker's card-lock waits
  2.0 (1.6 behind a landing). The rest is byte work: diff against "last sent" 29.5 (42 MB at 1.4 GB/s), per-run apply
  16.9, scatter records 8.8, stamps 2.8, read 1.3. Compare slots and first sends ~0 (every card tile has "last sent").
- 1.22 M changed runs a frame (~2,400 per tile visited; ~230 at 2.8): 49 % on view pages shown at 2+ addresses, every
  one a byte a landing stored through another address (0.59 M alias runs; 0.58 M landed runs, so not "at every other
  address": landed runs by tile kind are not split); 48 % on view pages shown once, unmarked by any landing (title
  stores into memory a writable view covers; unmarked writers bound at <= 0.16 MB of 3.66); private 3.5 %.
- The step-4 bench at today's shape reproduces it natively: 54 µs a tile (diff 33.8, records 14.5, undo 5.7); a fused
  word-at-a-time prototype: 19.7 µs.
- Harvests 30 a frame: results-only (flush) 8.8, covered/order-only 9.8, both 10.8, an uncovered ask 0.6.
- Landing 33.6 ms (21.6k blocks, 0.68 M store runs): slim take 13.4, card waits 5.4, decode 0.7, ~14 not split (I:
  the pre-open under Wine).
- Card 34 % busy (flat at 33-34 % across 36-111 ms frames, so not a card time); card memory 93 % of the budget.
- (R; I that it matters) A card read through one address of a shared view page does not see a card write through
  another until that write is found, landed and sent up again (later in the same batch, or one-two batches on). The
  ledger's labels row has the route, not the stale read. To the PM.
- Step 4 allocates per visit; under Wine that is HeapAlloc behind a shared lock, inside the diff and apply time (R).

**Recommendation (HARVEST-DESIGN section 4, after one adversarial review):** H1 step 4 at memory speed, keeping
today's `Undo` encoding (1 session, byte-identical, no exception; card tiles ~25-27 ms, frame ~111 -> ~70-75, I);
then H2b readback-only passes for results-only asks (1 session, ~9 ms or more, I; also measures whether latency or
throughput paces); then a page on H2 (overlapping harvests): its labels cannot run in the look stage without a new
seal rule (the review's concrete lost store), so either labels behind the send stage (~5-8 ms) or the rule, the PM's
call (~50 ms frame at best, I). H3 (one card tile per view page) census rides on H1's runs. H4 (diff on the card)
needs a mandate exception, not asked; H5 (ticks) is a card-memory lever; reuse and the gap join ruled out.
The review changed: H2's form and figure (40-45 -> ~50 at best), H1's figure (65-70 -> 70-75) and its undo, the order
(H2b before H2), the source split's claims, and dropped a ~38 ms "card floor".

## 58. Session T3: textures let go to a small copy (2026-12-02). No slot goes null from eviction at the house (0 all run, `main` 9.2k); the late pink-white surfaces are gone, and so are the black deck, square blocks and magenta glass N1 put down to room; it costs ~0.4 GB of card memory (93.4 % of the system's budget against 90.5 %) and ~60 % more refusals; merged

Wave C row T3. Code 17d0373 + review fixes 3baad77 + proof de73e09; run tree `/mnt/M.2/gta6/victory-lean/t3/run-tree`
(+ run-only core-new); builds `lean-t3-diag`, `lean-t3-rel` (eb0211a, the code of 3baad77). Run plan written before
queueing: `t3/runs-plan.md`. M unless marked.

### What was built (R)
- **Let go by whether a slot shows it** (`policy::let_go`). Each texture counts the slots that show it
  (`HostTexture::shown`, kept by the host heaps' books through `policy::Shows`; a released heap's book uncounts its
  slots). A filled texture only the registry holds, uploaded and not pinned, is let go **whole** when no slot shows it
  (nothing goes null), to a **small copy** when one is shown and a small copy frees at least three quarters of it, and
  is **kept** otherwise (an array, cube, 3D, one level, no console layout, or already small).
- **The small copy** (`desc::small_ok`, `small_level`, `make_small`): its smallest levels, the largest tail whose
  card bytes fit 64 KiB (one committed allocation's least size), else the smallest tail there can be; the reducible
  shape in any format (C8's cut stays block-compressed only). Made outside the registry's lock; then in one step the
  old copy leaves its key and the small copy takes it, if nothing took the old one meanwhile (else the let-go is
  dropped). Tracked from its first level, uploaded at the next harvest like any filled texture.
- **Slots move when the new copy is uploaded** (`settle`, `policy::swap`). The old copy is held with its slots still
  showing it. In the upload trigger, after the harvest's first uploads are recorded and before the descriptor sync
  (the subscribers run in that order on one thread), each held copy whose key now has an uploaded copy has its slots
  written null and put in `redo`; that harvest's sync makes them again from the new copy. C8's larger copies (growth)
  go the same way. A slot made while a new copy waits for its upload shows the copy it replaced (a stand-in). A copy
  entered in place of another is pinned (not let go) until the harvest after its slots moved. Copies being replaced
  count as freed for the room's rules.
- **Growth only at the title's asks** (`policy::grows`): a small copy grows when a view made by the plan path or a
  list asks for its larger levels, under the room's rules; never in the sync's forced slot jobs (redo, uploaded,
  retexture, mirror retries: a thread-local guard), or the remake that moves its slots would grow it back.
- `VICTORY_ROOT_VIEW_MB` defaults to 1 (N1's t9; every run line has used 1).
- Nothing is made or looked up per draw; nothing runs on the submit thread.
- Counters, texture line: `small_let_go`, `whole_let_go`, `small_grown`, `small_failed`, `stand_ins` (per make),
  `moved_late` (must be 0), small copies alive and MB, shown textures kept whole and MB, `swaps_waiting`.

### Exactness
Native 409 pass (new: small copies' shape and level, let-go rule, the threshold, swap, growth, slot counts over a
20,000-step mix of shows, clears, evictions and a released book). Mutations 20 of 20 caught (`t3/mut.py`). Windows type
check clean. Harness (diag, real stack): `textures` PASS with a new case `small` (11 checks: a shown texture let go
384 -> 64 KiB under its key, the old copy standing in until the upload, every level of the small copy sampled as the
title's, no growth at a forced remake, growth at the title's ask with the small copy standing in, a shown small copy
kept, a just-moved copy pinned until the next harvest, an unshown one going whole); `views` PASS; `heaps` exactness
PASS, its `house` speed case fails as before (#7). One fresh review before the first game run: 7 findings, 6 fixed
(a new small copy could go whole before its slots reached it: pinned; a released heap left counts behind: book drop;
the room counted replaced copies twice; a key re-made between the old copy's removal and the small copy's entry: one
step; counters; a proof check that held whatever the rule), 1 named (a batch already on the card can read the
transient null; ledger).

### The runs (2 of about 3; two earlier queue entries were refused before running: my brief named the recipe `house`,
not `lean-house`)
`20261202-070850-t3-pic1` (diag, I2's capture list) and `20261202-071401-t3-rel1` (release); 300 s headless house,
fresh `frozen-house1`, LEAN3, the seven switches, **no texture-room switches**. Both ran to time, Xid 0, no device
loss; invariants 0. Medians over t >= 120 s unless marked.

| House | **T3 rel1** | `main` 1b-new2 (N1) | T3 pic1 (diag) | `main` t4-instr (diag) |
|---|---|---|---|---|
| Slots null from eviction (t 120 / 180 / 240 / end) | **0 / 0 / 0 / 0** | 9,197 at end | **0 / 0 / 0 / 0** | 7,842 at end (max 9.6k) |
| Let go: to a small copy / whole; small grown; small not made | 958 / 47,226; 422; 0 | 71,860 (all to null) | 1,063 / 48,144; 384; 0 | 69,665 |
| Stand-ins (per make) / slots booked late | 8,906 / 0 | - | 8,430 / 0 | - |
| Small copies alive (MB); shown, kept whole (MB) | 494 (30); 31,398 (2,367) | - | 565 (35); 32,029 (2,398) | - |
| Re-makes, total; per 10 s late | **8,529**; 354 | 27,095; 294 | 6,620; 288 | 17,205; 148 |
| Refused per 10 s late | 909 | 567 | 926 | 952 |
| Textures alive; on the card (filled / written) MB | 33.7k; 5,392 (2,615 / 2,776) | 24.3k; 4,825 (2,048 / 2,776) | 34.0k; 5,272 | 23.8k; 4,833 |
| Card used / system budget (DXGI) | **10,412 / 11,147 MB (93.4 %)** | 10,036 / 11,096 (90.5 %) | 10,535 / 11,147 (94.5 %) | 10,464 / 11,096 (94.3 %) |
| VRAM max (digest) | 11.33 GB | 11.08 | 11.39 | |
| `land_blocks` (class) | 21.0k (heavy) | 21.3k (heavy) | 36.4k (diag) | 21.4k |
| heap_sync_ms / heap_gate_ms | 11.8 / 3.2 | 9.7 / 1.9 | | |
| Frame p50 / p90 / p99 (cost arriving, not judged) | 103.8 / 120.9 / 185.5 | 104.7 / 121.5 / 156.9 | | |

### What it says
- **The exit is met (M).** No slot is null from eviction at any point of either run (`main`: 7.8-9.2k at the end);
  no small copy failed; no slot was booked on a copy already moved off.
- **The picture (M, by eye; sheets `t3/sheet-late.png`, `t3/sheet-early.png`, pair `t3/pair-3000.png`: old core |
  `main` before (t4-instr) | T3 | everything kept (t5-keep, the room switches)).** The late pink-white rail and
  furniture are gone. So are, from the first gameplay frames, the black deck, the blue-grey square blocks and the
  magenta glass, which N1 attributed to filled textures refused for room. T3 still refuses ~900 a 10 s, so those
  faults were mostly slots nulled by let-go (I: the picture and the counters, not a separate test). By eye T3 is close
  to the keep-everything run in every shot compared, and to the old core except for the faults N1 left open: lilac
  foliage, the missing beard. Picture runs may no longer need the room switches (I: one run).
- **The cost (M).** Card memory +0.38 GB (93.4 % of the system's budget against 90.5 %; past C8's 92 % and the 90 %
  target), because shown textures with no small copy are kept (31k, 2.4 GB; most are small or one-level). Refusals
  are up ~60 % a 10 s (909 against 567), with no visible effect at the house. The descriptor sync is +2.1 ms of wall
  (11.8 against 9.7) and +1.3 ms of gate. Re-makes are 3.2x fewer a run. The frame is unchanged (103.8 against 104.7;
  same landing class).
- **Named, larger than this row:** the shown-and-kept set (arrays, cubes, one-level textures) is the next residency
  item if card memory needs it back. Small copies grow only at a plan-path make or a list (a key-cache hit asks
  nothing), so a texture shown only by persistent slots stays small when room returns (ledger).

**Merged to `main` (rule 5):** exact, and the blank-slot count reads 0. On by default (no setting).

## 59. Session MG: card writes kept by a merge on the card (2026-12-02). **Merged, on by default wherever the compare runs (the PM's decision; `VICTORY_MERGE=0` turns it off):** the CPU comparison of card-writable tiles falls from 61-65 ms to 5 ms a frame and the worker from 100-106 to about 60; the audit reads 0 bytes off after one fix; the exit is not met in full (the worker is 59 against 50, 33.5 MB more card memory, and the one 600 s picture run lost textures after 400 s where `main` did not), and the PM merged it with those open (the last subsection)

The brief is `docs/MEMORY-BUILD-BRIEF-MERGE.md`; the designs and the review it rests on are `docs/MEMORY-DESIGN-B.md`
and `docs/MEMORY-DESIGN-REVIEW.md`, the facts `docs/MEMORY-FACTS.md` (all brought over from branch `memory-design`).
Labels: **M** measured, **R** read from code, **I** inferred. Runs: `/mnt/M.2/gta6/victory-linux/runs/`; scratch
`/mnt/M.2/gta6/victory-lean/mg/` (scripts `mgmed.py`, `mutate.py`; picture sheets `pic1/`, `pic2/`).

### What was built (R)

With the setting on, a card tile that has a slot of the compare's reference keeps no "last sent". Its slot is its
**base**: the bytes title memory held when we last looked.

- **Upload and merge.** The tile's dirty 4 KiB parts are read once, straight into the ring, whole. A card pass in the
  sync list stores, per byte, only where the uploaded byte differs from the base (to the mirror and to the base). No
  CPU diff, no undo log, no masked records for these tiles.
- **Find.** The compare's pass, where it runs today, with a new shader: a 256-byte block whose mirror bytes differ from
  the base's is copied out as a pair (new, old); the base is not written. A per-block mark (a 64-bit hash of the pair,
  8 bytes a block on the card; 0 for an equal pair) keeps a pair from being copied again while neither side has
  changed, and brings a block back once more when its two sides have become equal again (the audit's fix, below).
- **Landing.** Per byte where new differs from old: where title memory still holds old, new is stored; where the title
  stored meanwhile, its byte stays and the tile is forced up again.
- **Ack.** Every differing byte, stored or not, becomes an ack record; the records ride the next sync list that visits
  the tile, ahead of its merges.
- **A tile with no slot** (the reference full) keeps today's path whole, beside the others (counted).
- **The audit** (`VICTORY_MERGE_AUDIT=N`): every N harvests, 32 tiles at rest have their mirror tile and base slot
  copied back and compared with each other and with title memory.

Code: `N/memory/harvest/merge.rs` (new: protocol notes, ack log, landing, audit, native tests), `N/memory/harvest.rs`
(step 4's arm for base tiles, first fill, put-back paths, landing branch), `N/memory/compare.rs` (find, merge and ack
shaders, marks), `N/memory/card.rs` (the two lists, timestamps for the merge and the ack), `harvest/seal.rs` (seal rule
and fetch for base tiles), `crates/victory-proof/src/proofs/spine.rs` (12 card cases `merge_*`).

### Where the protocol departs from design B, and why (found while building and by the review)

1. **The ack compares** (design B's stored without a look). A harvest can read a part while it holds a title store Y;
   the title then puts the old value back; the landing sees the old value and stores the card's C. Y's merge runs first
   on the card and sets mirror and base to Y. A plain ack would then set the base to C, the following upload (title
   memory holds C) would find nothing to send, and the mirror would keep Y for good. So an ack stores only where the
   base still holds what the landing knew, and the visit that takes a tile's acks also uploads the parts they touch.
   Native case `an_ack_leaves_a_base_that_a_merge_moved`.
2. **Every differing byte is acked**, also one left to the title (design B: only stored bytes). Then the base equals
   the mirror there, the title's byte differs from the base and goes up with the forced tile, and it wins on the card
   whatever it holds by then, the old value put back included.
3. **Marks are taken back by the ack** (and by a whole fill of a slot, and by a fetch). As first built they were never
   cleared; the review showed a flag the card sets and the title clears is hidden for good the second time (the same
   pair, byte for byte). Card case `merge_pair_again`.
4. **An ack to come is laid over `old` only where its premise held when the find ran.** A block found again before an
   earlier landing's ack reached the card comes back with the old base; the earlier ack's bytes are laid over it only
   where the found byte is the one the ack expects. Where a merge moved the base in between, the found byte stands, and
   title memory counts as untouched if it holds either that byte or what the earlier landing stored. The review found
   that the unconditional overlay took a card write after such a merge for a title store and never landed it (two
   native cases).
5. **The find's output goes to the card's out buffer and is copied to staging, sized by what the last finds found on
   its tiles.** Tried first: the shader storing its pairs straight into PC memory (no copy, exactly the found bytes
   crossing the bus). It worked and cost ~0.35 us of card time a block: the find went from 5.1 to 12.7 ms a frame (M,
   `mg-on1`). Moving its counter to card memory did not help (M, `mg-on2`, `mg-audit600`): the cost is the stores.
6. **Ack records are made on the landing thread** as the dwords the card reads; the worker only copies them. Made on the
   worker (first build) they kept its merge work at 10.8 ms a frame (1.0 M records a frame); now 5.2-5.6 (M).

Kept from the brief as written: when the find runs, the hold of results before signals, the seals, per-tile short lock
holds (the tile's shard, as today), no "quiet tiles found once a frame".

### What the audit found, and the fix (M)

- `mg-audit600` (the second build, 600 s, audit every 30 harvests): 67,988 tile audits, **128 bytes off in 12 findings**
  on two tiles within 53 s of each other, all of one shape: the mirror holds 0xff where the base and title memory hold
  0x00, at offsets that change from audit to audit.
- To tell a fault of merge mode from one both paths share, the audit was made to run on today's path too (a tile's
  slot of the reference in place of its base): `mg-auditoff600`, 50,581 tile audits, **0 bytes off**. So it is merge
  mode's.
- **Cause (R, then reproduced natively and on the card):** the base lags title memory by the acks on their way. The
  card writes a value (found, landed, its ack not yet on the card), then writes the old value back. Mirror and base are
  equal again, so the find sees nothing; when the ack arrives the base takes the first value and the mirror differs
  from it, with no find due to look. Title memory keeps the first value. Today's compare does not have this: it sets
  its reference to the mirror on the card, at once.
- **Fix:** the find copies a block whenever its pair is not the one last copied out for it, also when the two sides
  are equal again (the mark of an equal pair is 0; an equal block is copied only while a copy of it is still marked).
  That costs one 8-byte load a compared block. The second write then comes back with its own batch's find and lands
  against the ack to come. Native case `a_card_write_that_puts_the_old_value_back_before_the_ack_lands`, card case
  `merge_put_back`.
- `mg-audit600e` (the fixed build, diag, 600 s): 50,128 tile audits, **0 bytes off**; ran to time, Xid 0, no device
  loss.

### Tests

- **Native** (`cargo test -p victory-gpu2 --lib`: 438 pass, 4 ignored as on `main`): 27 cases in `harvest/merge.rs`,
  one a sequence of the brief and of the review, the audit's finding and the audit's own cases, and random rounds (one thread, every order the
  line allows of title stores, card pieces, harvests whose lists reach the card late, and late landings; 3,000 rounds
  pass). The native card (`FakeCard`) runs the same ack, merge and find rules as the shaders, from the bytes the card
  reads.
- **The harvest stress** (`harvest/stress.rs`), with a merge-mode half added (some seeds with fewer slots than card
  tiles), optimized with debug assertions, 25 rounds (1,800 runs a half), run twice (before and after the find's fix): **merge
  mode 0 failures in 3,600 runs; today's path 1 in 3,600**, and three more of the same kind in a full-suite run on a
  loaded machine that was cut short (merge mode none there either).
  **The gate, as the brief asks it to be stated:** merge mode shows none of the failure that today's path shows at
  the rate known from `main` (a card-owned byte where title and mirror agree and the oracle expects another value;
  not explained here either).
- **Mutations:** 32 on the merge code and its native card. 30 killed by a named test. Two survive and are equivalent in practice: a seal
  refused while an ack waits (the visit-not-landed rule covers every case the tests can make), and a mark that leaves
  out the base's side (a base moves only with an ack or a merge, and both clear or follow the mark). Three survivors
  of the first round were real gaps in the tests (the audit's dirty check, a seal while a visit has not landed, the
  put-back case): a test each, killed since. Script `mg/mutate.py`.
- **One fresh-eyes review** (read-only, given the code and the brief, not my conclusions). Exactness: three findings,
  all fixed with a case each (the unconditional overlay; marks never taken back; an abandoned harvest under a later
  visit). The audit's schedule could miss every harvest (it needed an exact multiple and a readback list): fixed.
  Four comments that said more than the code did: corrected. Shaders against the native rules, ring and staging
  bookkeeping, lock order, audit false alarms: nothing found.
- **Card proofs** (`scripts/p2/selftest.sh ... --only spine`, real stack; outputs `p2/selftest/mg*-*.txt`): merge off
  passes as before; merge on passes with 12 new cases (`merge_store_in_flight`, `merge_old_value`,
  `merge_landing_between`, `merge_written_twice`, `merge_behind_a_later_list`, `merge_pair_again`, `merge_put_back`,
  `merge_overflow`, `merge_card_copy`, `merge_seal_fetch`, `merge_no_slot` with a 64 MiB reference, `merge_audit`),
  each checked to go through the find (block counts exact, no fetch) where that is the point; 0 driver lines in every
  run. The shaders ran right the first time on the card; the first round's two failures were the proof's own (its
  tiles were sealed at once, so results came by a fetch).
- **Found on the way, not from this work:** the `compare` proof fails 43 checks on a plain `main` build too
  (`mg3-compare-main`): it drives a pass of its own and writes reference slots nothing binds since the reference
  became a grow-as-needed buffer (C2). For whoever owns that proof.

### The runs (9; the brief expected about 4)

All headless house, fresh `frozen-house1`, LEAN3, the seven switches, 300 s unless marked; every one ran to time, Xid 0,
no device loss. Why 9: the first pair measured a build whose find stored into PC memory (slow) and whose worker still
made the ack records; the second build's speed run fell in another content class (44.5k blocks a frame, unexplained,
not paired); the audit needed a control on today's path and a rerun on the fixed build.

| Run | Build | What | Read |
|---|---|---|---|
| `20261202-123931-mg-on1` | first build, release | merge on | worker's merge work 10.8, find 12.7 ms: two things to fix |
| `20261202-124510-mg-off1` | same | merge off | **the reference** (20.8k blocks a frame) |
| `20261202-130139-mg-on2` | second build (review fixes, records made at the landing), release | merge on | 44.5k blocks a frame: another class, not paired; worker's merge work 5.6 even so |
| `20261202-130648-mg-audit600` | same | merge on, audit, 600 s | 128 bytes off (above) |
| `20261202-131722-mg-pic-on` | same, diag | the picture, merge on | below |
| `20261202-132304-mg-pic-main` | `main` + run-only commit, diag | the same-day picture of `main` | |
| `20261202-132845-mg-auditoff600` | third build, release | merge **off**, audit, 600 s | 0 bytes off |
| `20261202-134124-mg-on3` | fourth build (find's output on the card, copy sized), release | merge on | **the measured run** (19.4k blocks a frame: the reference's class) |
| `20261202-134837-mg-audit600e` | fifth build (the find's fix), diag | merge on, audit, 600 s | 0 bytes off; the picture after 400 s: below |

(`mg-on3` shared the machine for about a minute with a compile check and a low-priority test job of mine: a small
disturbance, in the direction of making it slower.)

### The numbers (M; medians over t >= 120 s; `mg/mgmed.py`)

| The memory layer's own numbers | Today (`mg-off1`; the brief's figure) | Merge on (`mg-on3`) | Exit | Met |
|---|---|---|---|---|
| CPU time on tiles the card may write (`harvest_card_ms`) | 65.2 (61) | **4.5** | <= 5 | yes |
| The sync worker, serial (`harvest_busy_ms`) | 105.7 (101) | **59.3** | <= 50 | **no** |
| Storing card results (`land_ms`) | 28.3 (27) | **24.5** | no worse; 10-14 expected | yes; the 10-14 not |
| The layer's card passes | 7.74: compare 5.12, results out 1.66, page copies 0.78, records 0.18 | **7.96**: find 3.53, merge 0.37, ack 0.10, results out 3.02, page copies 0.75, records (tiles with no base: none here) 0.19 | <= 9, each part | yes |
| Card memory the layer holds | mirror 3.62 GB bound, compare 0.983, ring 0.26 | mirror 3.94 (run to run it varies by more than this: below), compare 1.016, ring 0.26: **+33.5 MB**, the find's marks | no more | **no** (+0.03 GB) |
| Process memory (the run's anonymous memory) | 6.18 GB | 5.42 GB: **-0.76 GB** | "last sent" freed | yes |
| Audit | 0 bytes in 50.6k tile audits (today's path) | 128 bytes in 68.0k before the fix; **0 bytes in 50.1k** after it | 0 bytes off | yes, after the fix |
| Card hang, device loss | none (600 s, today's path with the audit) | none in either 600 s run | none | yes |
| Picture | - | as the same-day `main` run by eye (`mg/pic1/pairs.png`: same geometry, textures and light at 9 paired moments; the known lilac foliage in both). **After 400 s, in the one long picture run, not as `main`: below** | as `main` | to 300 s yes; at 600 s **no** in that run |

Beside the table (M, not exit items): title threads' waits on the layer's locks 102 -> 11 ms a frame
(`title_card_wait_ms`); bytes uploaded for the merge 45 MB a frame (`merge_mb`); 0.87 M ack records a frame; 5 bytes
a frame left to the title (`merge_kept_bytes`); 38 blocks a frame found again before their ack (`merge_refound`);
blocks left by an overflow 2 a frame (742 on today's path). The frame is not a result of this work and is not given.

**The worker's 59 ms, split** (the brief's stop rule asks for it above 65; it is given anyway, the exit being
missed): write watch 11.3, view guards 7.8, step 4's reads 8.4 (base tiles 4.5, plain tiles 3.0), **waiting for the
subscribers 17.7**, the readback step 6.7 (labels 4.0 of it), recording 0.7, the rest ~6.7. The subscribers (the
descriptor sync and texture uploads, beside step 4) take 25.2 ms (`harvest_beside_ms`; 20.1 on today's path), and the
step-4 window cannot end before them: 8.4 + 17.7 is their 25. So the 61 ms of comparison is gone, and 13 ms of it came
back as waiting. This is the review's A3 ("worker <= 60, not 50"), now measured. Under about 59 the worker needs the
subscribers shorter or started earlier, and the scoped write watch and guards: the later slices.

**The landing** is 24.5 ms for 19.4k blocks in 252 tiles: per block the work is small (twice the blocks cost +4 ms in
`mg-on2`); the rest is per tile, about 0.1 ms each, which is the opening of the tile's pages before the stores (I: 250
opens a frame). The 10-14 ms the designs expected assumed landing through a view of our own, which is not in this
slice.

**Results out is 7 times what is found** (70 MB a frame copied to staging for 9.9 MB of pairs): a find is sized by
what the last finds found on its tiles, and a tile is compared in about five harvests for each one in which the card
wrote it, so it is counted in each. It never under-sizes for that (2 blocks a frame overflow), and the layer's passes
are inside the exit with it, but it is not "sized to the count". The fix is to size by the set, keyed by its ranges
(the same pieces hand the same ranges every frame), with the per-tile sum as the fallback: about -2.4 ms of card time
(I). Not built: the run count was past twice the expected.

**The picture after 400 s, and the mirror (M; rewritten after a review, 2026-12-02).** The fixed build's 600 s run
(`mg-audit600e`) shows the house as the 300 s pairs do until about 350 s (`mg/pic2/pairs.png`), and at 540 s and 590 s
the same view has black objects (umbrella, towels, chairs, a window, the dish) and two pale squares
(`mg/pic2/late2.jpg`). It is the texture room, not bytes: the card's use reaches its budget at about 400 s (11.02 of
11.07 GB), from then on no texture is remade (`texture_remakes` stands at 23,395) and every filled one is refused
(`texture_refused` 44k at 361 s, 219k at 595 s); the audit reads 0 bytes off through it. What fills the card in that
run is the mirror: 3,860 MiB bound at frame 6,000 (the gauge `mirror_bound_mb`), about 400 above the runs with the
setting off.

*What this paragraph said first, and does not hold:* that the mirror grows with the frames rendered, that the
setting's runs only get further in the same seconds, and that `main` would show the same at the same frame. The
review's run `20261202-141243-mg-main-long` (`main`, diag, 850 s) is past frame 7,500 with a clean picture
(`rv/pic/main-vs-on-late.jpg`), its mirror at 3,465 MiB at frame 6,000 and its card flat near 10.4 GB. So `main` does
not show it at the same frame: **in `mg-audit600e` the picture is not as `main` after 400 s.**

*The measurement asked for.* Counters only (`N/memory/asks.rs`, commit 70ba7e9; line `mirror asks`, once per 1,000
frames): the mirror's bound bytes by who asked for the bind, and the title's own allocations, frees and views mapped.
One pair on that build, release, 600 s, no audit: `20261202-145536-mg-asks-off`, `20261202-150546-mg-asks-on`
(script `mg/asks.py`). Both ran to time, Xid 0.

| At frame 6,000 (MiB bound, since the start) | Setting off | Setting on | On - off |
|---|---|---|---|
| The mirror, all | 3,634 | 3,314 | **-320** |
| Buffer views (the title's view calls over memory not bound yet) | 2,130 | 1,931 | -199 |
| Root views at translation (about 1 MiB an ask: the run's `VICTORY_ROOT_VIEW_MB=1`) | 718 | 599 | -119 |
| Buffer creation | 666 | 664 | -2 |
| Upload arena 64, by-address directory 16, descriptor heap 38, vertex and index views 2, by-address pages 0.3 | 120 | 120 | 0 |
| Card copies (four paths: buffer copy source and destination, texture to buffer, buffer to texture) | 0 | 0 | 0 |
| Growth from frame 2,000 to 6,000 | +405: buffer views +220, root views +183, creation +2 | +271: buffer views +134, root views +134, creation +2 | |
| The title: allocations | 10, 4,791 MiB, none freed | the same | 0 |
| The title: views mapped | 490k, 38.8 GB | 459k, 36.8 GB | -31k |
| The title: buffers created; view calls over unbound memory | 10,584; 16,931 | 9,003; 15,361 | |
| Seconds to reach the frame | 549 | 356 | |

- **The pair does not show the gap: with the setting on the mirror is 320 MiB smaller, not larger.** That run went
  on to frame 10,011 in 594 s with the mirror at 3,402 MiB and the card at 10.41 of 11.06 GB, textures still being
  remade; the off run ended at 10.66 GB. So neither "the setting makes the mirror larger" nor "a faster run asks for
  more" holds as a rule: the faster run asked for less at an equal frame, and bound less at equal seconds too.
- **Ruled out (M):** every asker inside the memory layer and everything merge mode owns. Card copies bind nothing
  (their asks are at addresses the directory does not know); by-address pages 0.3 MiB; arenas, the directory and the
  descriptor heap are fixed at the start; buffer creation binds 2 MiB after frame 2,000. A copy that binds its
  destination for want of staging room reads 0 in every long run. The title's allocations are identical in all
  runs (the directory's cursor and its 16 regions too).
- **Where runs differ (M):** only in buffer views and root views into the page pools, both asked by the title (its
  view calls, its lists' root arguments). All of the mirror's growth after frame 2,000 is those two, in both runs.
- **Not named:** why those two vary by several hundred MiB between runs. At frame 6,000 the six long runs read
  3,446 / 3,465 / 3,634 off and 3,732 / 3,860 / 3,314 on; at frame 4,000, 3,289 / 3,381 / 3,504 off and 3,214 / 3,337 /
  3,494 / 3,598 / 3,695 on. The setting's runs reach higher and spread wider, the two highest at frame 6,000 are the two that
  also had the audit on, and the one run with the counters is the lowest of all: three runs a side do not say whether the
  setting moves the odds, and for the earlier runs the asker is inferred (the same two, every other being constant),
  not measured. I stopped at the two runs asked for.
- **Nothing fixed:** the cause is not inside merge mode. Named for whoever owns the mirror's room: a tile once bound
  is never let go, so the mirror is the sum of every pool address the title ever viewed (the ledger's residency
  row), and a root view binds 1 MiB at an ask whatever the program reads (a fifth of the mirror, nearly half of
  its growth after frame 2,000). When a run lands high, the card fills and the textures pay.

### What it says

- **The bet both designs and the review share holds (M):** the CPU never diffs, title parts go up whole, and the card
  keeps its own bytes. The comparison is 4.5 ms where it was 61-65, with the card's passes unchanged in sum, and the
  protocol is exact in every sequence tried natively, on the card and in 600 s at the house with the audit on
  (0 bytes off in 50.1k tile audits).
- **The base on the card needed four things design B did not have** (an ack that compares, every byte acked, marks
  taken back, a find that copies a pair made equal again), two found by the review and one by the audit. The audit
  was worth building: its finding was 128 bytes in ten minutes and invisible to every test written before it.
- **The exit is not met in full** (as first left, the setting stayed off and the branch was pushed, brief section 7;
  the PM then merged it with the setting on: the last subsection): the worker is
  59 against 50 (the subscribers' floor), card memory is 33.5 MB up (the marks), and the one long picture run with
  the setting on lost textures after 400 s where `main` did not (its mirror was 400 MiB larger; not shown to be the
  setting's, not shown not to be). The landing is better than today but not the 10-14 expected (not an exit item).

### Left open, named

- The find's copy sized by the set (above). The marks' 33.5 MB (8 bytes a block of the reference; a 4-byte mark
  would halve it at a chance of a hidden block a 2^-32 a find, not taken).
- The reference is 83 % full at the house (13.6k of 16,384 slots); tiles without a slot keep today's path (proved
  natively and on the card with a 64 MiB reference, never met at the house). The city will have them.
- The known gap, the old core's: a title store of the value the base holds, made while a card write to that byte is in
  flight (ledger).
- One speed run (`mg-on2`) landed 44.5k blocks a frame with twice the stored bytes, from its first gameplay second,
  where every other run of the day landed 19-22k: a content class not seen before (the house runs' two known classes
  are ~8k and ~17-21k). The same build's audit run was in the usual class. Not explained.
- Why the mirror's size at a frame varies by several hundred MiB between runs (buffer views and root views into the
  pools), and whether the setting moves the odds of a large one (above). A 600 s diag picture run with the setting on
  and the counters would show whether the black objects come back.
- The ledger's rows for merge mode (14, with the row for the default). gamelab's digest does not parse the budget line yet: the numbers here are
  from `mg/mgmed.py`.

### Merged, on by default (the PM's decision, 2026-12-02)

After the report and the review's measurement the PM said: merge to `main`, on as the default. The exit's misses go to
`main` with it, named on the ledger: the worker at 59 ms against 50, 33.5 MB more card memory, and the late picture
of one long run (above).

- **The setting (R):** merge mode runs wherever the compare runs (`VICTORY_COMPARE=1`, itself still a switch the runs
  pass); `VICTORY_MERGE=0` turns it off and gives the path before it ("last sent" and the CPU comparison), which stays
  in the code for tiles with no slot anyway. The start-up line says which it is. `VICTORY_MERGE=1` without the compare
  is still said loudly.
- **Checked on the card with no merge switch set (M; sixth build's code plus the default, `p2/selftest/mg8-*`,
  `mg9-*`, 0 driver lines in all):** `spine` passes with merge mode on (all 12 `merge_*` cases; with a 64 MiB
  reference; with the audit), passes with `VICTORY_MERGE=0` (mode off) and with no compare (mode off). `scatter`
  passes with either setting. The seven proofs a plain selftest runs make no card side and read the same with either.
- **One house run on the default (M):** `20261202-153041-mg-default`, release, 300 s, the seven switches and nothing
  else: ran to time, Xid 0, merge mode on by its start-up line, no fallback. It is also the first release run of the
  find's fix: `harvest_card_ms` 4.9, `harvest_busy_ms` 59.2, `land_ms` 28.2 at 21.8k blocks a frame (today's path
  28.3 at 20.8k), card passes 7.87 (find 3.59, merge 0.38, ack 0.11, results out 2.82, page copies 0.77, records
  0.20), compare's card memory 1,016 MB, 0 blocks left by an overflow. As `mg-on3` within a run's spread; the find's
  extra 8-byte load does not show.
- **Found on the way, not from this work (M, with either setting; not checked on a build of `main`):** the `house`
  proof fails its "own passes within 3 ms" check (median 201 ms with merge mode, 358 ms without; a diag build) and,
  without merge mode only, its "every tile handed over is compared" check (721,317 of 723,022); the `heaps` proof
  fails its descriptor-sync gate (3.46 ms against 1); the `address` proof prints three `record: FAIL` lines under a
  PASS result. With the `compare` proof's 43 (above): for whoever owns those proofs.
- **Runs of the whole session: 12** (9, the review's pair, this one); the brief expected about 4.


## 60. Session KT: card time (2026-12-02). Ours ~11 -> 8.1-8.9 by the counters (~7.5 with the clamp stamps' own cost taken out); three exact changes built; the fold's hole alarms cost the title's lists ~6 ms: with them off the house is at 32.6-33.8 ms of card time. **Merged, the alarms off by default (the PM's decision)**

Labels: **M** measured, **R** read from code, **I** inferred. Runs: `/mnt/M.2/gta6/victory-linux/runs/20261202-2*-kt-*`;
scratch `/mnt/M.2/gta6/victory-lean/kt/` (check and mutation scripts, the static study `s3/`, picture pairs
`noalarm-sbs/`); scripts `rv/rv2.py`, `rv/prof.py`. Card time is the card's own number (send stamps,
`VICTORY_CARD_STAMPS=1`), not a frame time. "Ours" is the budget line's `card_ms`; the title's lists are the rest.

### What was built (on branch `worktree-bridge-cse_01BSwhdc31XhGZVVgha7u25q`)

1. **Instruments brought over** (diagnostics, off unless set): `VICTORY_CARD_STAMPS=1`, `VICTORY_CARD_PROFILE=N`
   (`N/list/profile.rs`), and the proof **`overhead`** (`crates/victory-proof/src/proofs/overhead.rs`, synthetic;
   `--only overhead`): card time of near-empty runs and of the clamp pass in variants.
2. **The find's copy sized by key** (`compare::ranges_key`, `Spine::compare_set`, `found_for_key`): a find is sized by
   the larger of the last two finds of the same written ranges; ranges not seen yet by the tiles' counts as before.
   Only the copy's size moves: a find over its size overflows and is carried as ever (R, review).
3. **The clamp passes' timestamps in one list of 16** (`VICTORY_CLAMP_STAMPS`, default 16, 1 = as before; lists
   picked by a hash): `clamp_ms` is scaled from the stamped lists and still holds their stamps' own cost, so it
   overstates the clamps now (by ~0.9 ms, below).
4. **The find coalesced** (`compare::FIND16`, `VICTORY_FIND_SHADER=0` for the first form): 16 threads a block, one
   16-byte load each from the mirror and the base, a group-memory flag; the block's first thread then does exactly what
   the first form's thread did (the same hash text, read again only for a block that differs or holds a mark). The
   first form loaded a whole block a thread, 256 bytes from its neighbours', and kept 32 values in registers.
5. **`VICTORY_HOLE_ALARMS`** (a translator setting, in the translation cache's key): the fold's hole alarms left
   out of translations. **Off by default since the PM's decision** (`=1` places them): see "the alarms" below.

Gates: Windows type check and native tests before each game run (`cargo test -p victory-gpu2 -p victory-shader --lib`:
442 and 230 pass); card proofs `overhead` (PASS, 0 driver lines) and `spine` with merge mode and the audit on the
coalesced find (`p2/selftest/kt-new3-spine.txt`, PASS, 0 driver lines); every game run with `VICTORY_MERGE_AUDIT=30`:
**0 bytes off** in 28k-43k tile audits a run, every run to time, Xid 0, no hang.

### Step 2: the fixed cost of a run (M, proof `overhead`, medians of 5 lists of 1,000)

| One operation | Card time |
|---|---|
| Near-empty dispatch (1 group of 64), back to back | 0.10 us |
| The same with a UAV barrier between (serialized) | 0.66 us |
| Pipeline changed every dispatch (with or without a barrier) | as above: 0.10 / 0.66 |
| Root signature and pipeline changed, barrier between | 0.66 us |
| `ExecuteIndirect` of one dispatch, without / with a barrier | 0.11 / 0.68 us |
| 64 groups (4,096 threads) / 1,024 groups, barrier between | 0.75 / 1.22 us |
| A barrier alone (nothing to wait for) | 0.00 us |
| **A timestamp after each near-empty dispatch** | **1.81 us** (a stamp ~1.7 us) |
| The clamp pass as recorded (3 stamps) / without stamps / trivial shader / the barriers alone | 6.96 / 3.76 / 2.61 / 1.59 us |
| Clamp variants: job table in card memory; job load ahead of the count | -0.02; -0.15 us (not worth building) |

**What it says about the title's 31 ms (I, arithmetic):** ~6,400 runs a frame in 191 lists, 929 barriers. If every
run were serialized: 6,400 x 0.66 = 4.2 ms (the bound). As the lists are (a serialized run per barrier, the rest
pipelined): 929 x 0.66 + 5,470 x 0.10 = 1.2 ms. Pipeline changes cost nothing measurable. So **the overhead of many
small runs is ~1-2 ms of the 31; the rest (~29) is the programs' own work as translated.** The card is not starved by
launches; it is busy in the programs.

### Step 3: the eight largest compute programs (static study, `kt/s3/`; translations by this worktree's crate)

| Program | ms a frame, runs | Console: threads, wave, LDS, barriers, VGPR | Console insts | Our form; DXIL insts; barriers | Hole alarms: every lane / branched | Host regs (capture C) |
|---|---|---|---|---|---|---|
| 3b471c12 | 1.34, 21.5 (indirect) | 64, w64, -, 0, 33 | 2,031 | plain; 6,568; 0 | 24 / 9 | 40 |
| 764ca63d | 1.21, 16.8 (indirect) | 64, w64, -, 0, 68 | 7,139 | plain; 23,020; 0 | 24 / 9 | 80 |
| 5cf00dc3 | 1.07, 1 | 32, w32, 512 B, 0, 87 | 5,746 | plain w32; 13,015; 0 | 0 / 111 | **168** |
| 776d835d | 0.94, 1 (indirect) | 32, w32, -, 0, 141 | 2,959 | plain; 7,550; 0 | - | **168** |
| 87bf9e3f | 0.65, 16.8 (indirect) | 128, w64, 3.5 KB, 15, 24 | 785 | plain; 2,653; 15 | 14 / 10 | 64 |
| fc5e66f8 | 0.64, 2.1 (indirect) | as 3b471c12 (same code) | 2,031 | as 3b471c12 | 24 / 9 | 40 |
| 34fb51b8 | 0.48, 1 | 32, w32, -, 0, 63 | 1,319 | plain; 3,188; 0 | - | 70 |
| 82a2ad6d | 0.48, 0.8 | 32, w32, -, 0, 77 | 9,240 | plain w32; 17,630; 0 | 13 / 216 | 95 |

- **The 64-to-32 split costs nothing here (R/M, native):** all eight take the plain first form; knocking the split
  out gives byte-identical DXIL; 0 exchanges, no relabelling, no added barriers, no work doubled for 32 lanes. The
  T1 lane's ratios (sections 12, 14) do not apply to these eight.
- **What the translation adds, by instruction counts (I, upper bounds that overlap):** the fold's hole alarms (an
  atomic add of 0 or 1 on one dword by every lane, up to 24 a thread, in five of the eight: 4.3 ms of the 6.8);
  exact float forms on NVIDIA (signed-zero min/max, the legacy multiply: the AMD forms would cut 21-24 % of the
  instructions in 3b47/fc5e/764c, at most ~1.0 ms, picture risk: zero signs); guards for partly active lanes
  (knock-out: 25-29 % in the same three, at most ~0.8 ms, needs a proof they can go); 168 registers in 5cf0 and 776d
  (cause not found). Per-run time at the house is far above the old core's capture C for the alarmed programs
  (fc5e 7 -> 307 us), which pointed at the alarms; the scenes differ, so only the switch could price them.

### Runs and numbers (M; release, house, fresh `frozen-house1`, LEAN3, the seven switches, stamps, audit; medians t >= 120 s)

| Run | Build | Card total | Ours (`card_ms`) | find | results out | clamps (`clamp_ms`) | page copies | `land_blocks` |
|---|---|---|---|---|---|---|---|---|
| `kt-base1` | main + instruments | (58.5: outlier, first run after the builds) | 11.07 | 3.50 | 3.17 | 3.02 | 0.8 | 18.1k |
| `kt-base2` | main + instruments | **42.1** | **10.48** | 3.47 | 2.85 | 2.63 | 0.8 | 20.8k |
| `kt-new1` | + sizing by key, clamp stamps 1 in 16 | 45.4 | 9.63 | 3.55 | 1.93 | 2.71 | 0.8 | 19.0k |
| `kt-new2` | the same | 40.5 | 9.76 | 3.58 | 1.95 | 2.77 | 0.8 | 21.2k |
| `kt-new3a` | + the coalesced find | 39.7 | 8.75 | **2.76** | 1.63 | 2.82 | 0.82 | 21.1k |
| `kt-new3b` | the same | 38.7 | 8.33 | **2.76** | 1.37 | 2.68 | 0.75 | 20.9k |
| `kt-noalarm-a` | + `VICTORY_HOLE_ALARMS=0` | **33.8** | 8.93 | 2.79 | 2.18 | 2.52 | 0.78 | 22.1k |
| `kt-noalarm-b` | the same | **32.6** | 8.10 | 2.73 | 1.41 | 2.40 | 0.74 | 21.4k |
| `kt-noalarm-pic` | the same, diag | picture (below) | | | | | | |

- **Results out:** 2.85-3.17 -> 1.37-1.95 ms (readback 63-77 -> 28-33 MB a frame for 9-10 MB of pairs). Less than
  section 59's -2.4: 13 of 31 finds a frame have no key yet and keep the tiles' sizing, and each readback list has a
  fixed part (~0.5 ms a frame in all, I). Cost: a key whose last two finds found nothing sizes at the floor, so
  `compare_blocks_overflowed` is ~400-750 a frame (0-5 before); those results land a harvest later; `land_ms`,
  `title_card_wait_ms` and the audit show nothing from it.
- **Clamps:** `clamp_ms` cannot show the removed stamps (it is scaled from the stamped lists, stamps and all). In the
  clean pair the card total fell 1.6 ms where ours by counters fell 0.7, so the stamps removed are ~0.9 ms (I), as
  the proof says (3.2 us a pass x 260-380 passes = 0.8-1.2). Clamp passes vary by content: 255-386 a frame.
- **The find:** 3.5 -> 2.76 ms (M, both runs alike; 490 MB compared a frame, so ~355 GB/s of reads against ~270).
- **Ours now:** 8.1-8.9 by the counters; ~7.5 with the stamps' share of `clamp_ms` taken out (I). **The goal "at
  most 8" is met on the corrected figure and within a run's spread on the raw one.**
- **The title's lists:** 31.6 (base2) -> ~30.7 with our changes (part of the clamps' saving sits inside the title's
  lists) -> **~24.7 with the alarms off** (33.2 - 8.5).

### The alarms (M)

The fold's alarms (I1, N2) count a title index that falls into a hole. Where the translator can no longer branch
(the instruction that read the descriptor has ended its block), every lane does an atomic add of 0 or 1 on one dword
(`Lower::place_alarms`). With them left out (`VICTORY_HOLE_ALARMS=0`) the card total is **33.8 / 32.6 ms against
39.7 / 38.7** with the same build and them on: **-6 ms, all in the title's lists**. Same-address atomics from every
lane of every wave serialize at the card; that is the cost, not the compares. The picture run (`kt-noalarm-pic`,
diag, 300 s) against `main`'s `mg-main-long`: identical where the timeline is the same (menus, loading art); later
frames show other camera positions, as runs at other speeds do; geometry, textures and light look as in `main`, the
known lilac foliage in both (`kt/noalarm-sbs/`). Not a same-camera check.

**Decided (the PM, 2026-12-02): off by default, merged.** `VICTORY_HOLE_ALARMS=1` places them (diag runs that
watch the fold); alarms 1 and 2, the host's, stay on. The `heaps` proof turns them on for its own program. Ledger row
added. What follows was the question as put:

The alarms are the fold's only shader-side instrument (alarm 3 read 0 since I1; alarms 1 and 3
fired with the chain on before N2). Three ways: off by default (`VICTORY_HOLE_ALARMS=1`-style switch for diag runs,
the instrument then gone from timing runs); keep them but branch every one (carry the hit bit to the next place the
translator can branch: exact, the instrument kept, a translator change of a few hundred lines with a picture check;
gain not measured, I: most of the 6 ms, since a branch nobody takes costs ~nothing); or as today.

### Step 4: the ranked table

| Lever | Gain (card ms a frame) | Size | Picture risk |
|---|---|---|---|
| Hole alarms off, or all branched | **-6.0 (M, off)**; branched: most of it (I) | off: built (a switch); branched: medium | off: none seen (one picture run); branched: needs one |
| Find coalesced | **-0.8 (M)** | built | none (exact; card proof) |
| Find's copy sized by key | **-1.0 to -1.5 (M)** | built | none (exact; overflows land a harvest later) |
| Clamp stamps 1 list in 16 | **~-0.9 (I from the pair; proof: 0.8-1.2)** | built | none |
| Exact float forms -> AMD forms on NVIDIA (one line in `tell_translator`) | <= 1.0 (I, instruction counts in 3b47/fc5e/764c) | small switch, picture run | **medium** (zero signs) |
| Guards for partly active lanes | <= 0.8 (I, knock-out counts) | large (a proof they can go) | medium |
| 168 registers in 5cf0 / 776d | <= ~1 (I: half occupancy in 2.0 ms) | unknown (cause not found) | low |
| Our layer's own stamps (~300 a frame) | <= 0.3 (I, ~1 us a stamp) | small (sample as the clamps) | none |
| Find's copy for ranges with no key (13 of 31) | ~-0.4 (I) | small | none |
| Bytes the find compares (490 MB a frame, a tile ~5 times for each card write) | up to ~-1.5 (I, if write sets narrowed the ranges) | large | none |
| Fewer runs (launch overhead) | <= 1-2 exists (M x I); not removable without merging the title's runs | - | - |
| Clamp pass internals (table on the card, loads reordered) | <= 0.05 (M) | small | none |

**Is under 33 ms of card time reachable at the house? Yes.** With the three built changes and the alarms off it is
32.6-33.8 today (two runs). Below 33 with margin it takes the alarms off or branched, plus any of the next rows:
our layer's stamps (0.3), the find's copy for unkeyed ranges (0.4), the float forms (<= 1.0, picture risk). Without
the alarms row it is not reachable this way: the built rows give ~39, and the rest of the table bounds ~4-5 more at
best, with overlap.

### Runs: 9 game runs (expected ~6) and 2 proofs

Four for the first pair (one outlier), two for the coalesced find, three for the alarms (a pair and a picture run).
A mutation round on the sizing (script `kt/mutate.py`): 8 mutations, all killed by a named test; one ("empty the
map at every new key") survived the first round and a test was added for it (`finds_of_different_ranges_keep_their_own_counts`).
A fresh-eyes review of items 2-4: no correctness finding (the coalesced find equals the first form as a set, marks and
counter included; no stale stamps reported; nothing a size can lose); two bookkeeping fixes made: the stamped lists
picked by a hash (a fixed modulo could stamp the same list every frame), the find counters counted once a set has its
staging. Not reviewed or mutated: the instruments and the alarm switch (diagnostics, defaults unchanged).

## 61. Session SC: the read scope (2026-12-02/03). **Merged, on by default as `wide-all` (the PM's decision: "it merges if it is exact and it gains"; the target was not met and that was accepted):** a harvest looks only at the memory its submissions name, and at everything when one of them holds a program whose reads cannot be named; write watch falls from 11.2 to 8.5 ms a frame, the guards do not fall (8.1 to 8.5-9.0); 0 bytes off in the scope check and the merge audit; the old core's once-a-frame rule for such programs (`heap`) hung the card in the title's compute chain and is not the default

The brief (in the session's prompt): make the memory layer's scan cheaper by looking only at what each batch can read;
target write watch plus guards from ~20 to at most 10 ms a frame and the worker (`harvest_busy_ms`) from 59 to at most
50; stop and report if not met. Read first: `docs/MEMORY-FACTS.md` sections 3 and 12, `MEMORY-DESIGN-A.md` section 1,
`MEMORY-DESIGN-B.md` "the scoped harvest", `MEMORY-DESIGN-REVIEW.md` A5-A7, A11, B1-B2. Labels: **M** measured, **R**
read from code, **I** inferred. Runs: `/mnt/M.2/gta6/victory-linux/runs/`; scratch `/mnt/M.2/gta6/victory-lean/sc/`
(scripts `scmed.py` (medians over t >= 120 s), `asks.py` (asks by why), `mutate.py`; run trees `run-sc1`, `run-sc2`).

### What was built (R)

- **The setting** `VICTORY_SCOPE` (`N/memory/scope.rs`): `wide-all` (default), `all` (`0`, `off`: the path before),
  `heap` (the old core's rule; hung the card, below). The start-up line says which.
- **Recording at translation.** Each piece keeps the title ranges it names (`list::Piece::reads`): everything through
  `Recorder::mirror` (root views, vertex and index views, indirect arguments, rects), the buffer and constant views at
  its programs' table entries and the views whose address a program takes as a word (`bind.rs` `scope_stage`), copy
  sources and buffer-to-texture footprints (`copy.rs`). A piece is **wide** when a program picks buffer views from the
  heap by a computed index (the strides table, `SLOT_STRIDES`), reads title memory by address, or picks a table view by
  a root constant. Off under `all`.
- **Asks.** The line's ask at unfold carries every piece's reads; a piece's own re-ask carries its own
  (`line/order.rs`, `step`). Asks behind a batch that wrote and for carried ranges read nothing (by their reason, in
  `memory::request_harvest_why`; the flush code itself is untouched). Any other ask that says nothing brings everything.
- **The want.** The worker takes the asks since the last harvest began, under the harvests' lock with `asked`, and
  makes a `Want`: everything (`all`; any ask for everything; under `wide-all` any wide piece; under `heap` the first
  wide harvest of a frame, or 100 ms after the last full one), else a bitmap of the named mirror tiles plus every
  descriptor heap (`DirtySubscriber::always_ranges`); tracked (texture) tiles are always wanted.
- **The scoped harvest** (`harvest.rs` `harvest_beside`). Step 1 asks write watch only over wanted tiles: bits outside
  stay in the kernel. Step 1b keeps pre-round parts outside the want for a later harvest. Step 2
  (`Physical::take_dirty_in`) looks only at dirty pages one of whose addresses is wanted; the rest stay dirty and
  unguarded (no fault for nothing). A page taken goes up at every bound address that shows it, so no address of a
  taken page is left stale. Forced, put-back and card tiles with acks are taken whatever the want.
- **The merge audit** voids a tile the checking harvest did not look at (it may be dirty unseen).
- **The scope check** (`VICTORY_SCOPE_CHECK=N` frames, release builds too; `harvest/check.rs`): on sampled frames each
  scoped harvest picks up to 4 named plain tiles after its reads, keeps their title bytes, and the next readback list
  copies their mirror tiles back (mirror-only audit picks); counters `scope_check_tiles`, `_bad_bytes` (any is an
  error), `_void`, `_dirty`. What it cannot see is in the module text: a read that was never named.
- **Counters** on the budget line: `scope_all_harvests`, `scope_harvests`, `scope_mb`, `scope_wide_harvests`,
  `scope_always_mb`, `watch_mb`, `watch_tracked_mb`, `watch_pieced(_ms)`, `harvest_longest_ms` (each frame's longest
  harvest, mean a frame), and a `memory: longest pass a frame` line every 10 s (p50/p90/p99/max, whole run and since
  120 s).
- **The view check** (`VICTORY_VIEW_CHECK=1`, diagnostics builds) now also keeps every table view the scope names and
  reads its slot again at each send.

### The numbers (M; house, release, medians over t >= 120 s; same build, `sc3-*` and `sc4-*`)

| | `all` (2 runs) | `heap` (2) | `wide-all` (`sc4-wide2`) |
|---|---|---|---|
| harvest_watch_ms | 11.5 / 11.0 | 6.4 / 6.4 | 8.5 |
| harvest_views_ms | 8.3 / 8.0 | 9.1 / 8.9 | 8.5 |
| harvest_ms (the spine's own work) | 39.8 / 38.7 | 35.8 / 35.7 | 37.8 |
| harvest_busy_ms | 58.3 / 57.5 | 54.7 / 54.8 | 54.5 |
| harvests a frame (full of them) | 31 (31) | 34 (1) | 33 (15) |
| page_copy_mb (merge parts in it: `merge_mb`) | 89.1 / 87.1 (47) | 83 (51) | 86.6 (48) |
| watch_mb a frame (tracked) | 22,242 (1,939) | 7,468 (2,115) | 13,011 (2,083) |
| longest pass, mean a frame / p99 since 120 s | 15.9, 15.0 / 39.0, 35.6 | 17.1, 17.0 / 34.9, 34.2 | 15.3 / 33.8 |
| land_blocks | 20.5k / 20.8k | 22.3k / 22.4k | 22.1k |

- `sc4-wide1` landed 36.2k blocks a frame (land_ms 37.6, busy 62.1): a heavier content class than every other run of
  the day, like MG's `mg-on2`; its watch (8.48) and guards (8.96) read as `sc4-wide2`'s, its busy is not comparable.
  So `wide-all`'s busy figure is one run; its watch and guards are two.
- No timing run overlapped another job on the queue (the runner's minute samples for `sc4-wide*`; queue logs for
  `sc3-*`). An earlier pair (`sc-heap1`, `sc-heap2`, older commits) read as `sc3-heap*`; `sc-heap2` overlapped
  another session's mutation round.
- **Why the target is out of reach for this mechanism:** guards follow title writes, not looks. Guard operations a
  frame were the same scoped and not (763 against 760, `sc-heap1` against `mr-off1`, the `memory:` line's `guards`
  over frames): a dirty view page is guarded again about once a frame whoever takes it. Write watch has a floor in
  what is always looked at (2.1 GB of tracked texture memory and 0.7-1.3 GB of heaps a frame) and, under `wide-all`,
  in the full harvests (15 of 33).
- **Why harvests rise (31 to 33-34):** the asks are the same (58 a frame, the same mix); scoped harvests are shorter, so
  fewer asks queue behind each (1.73 against 1.86 a harvest).
- **page_copy_mb** is lower scoped (83-87 against 87-89): a page the title writes several times a frame goes up once
  per reader, not once per harvest. (The facts sheet's 45 MB predates merge mode, whose merged parts it now counts.)

### Exactness (M)

- `scope_check_bad_bytes` 0 in every scoped run (8.4k-16.1k tiles a run); `merge_audit_bad_bytes` 0 in every run
  (the audit covers fewer tiles when scoped: 12-52k against 79k, since a tile the harvest did not look at is void).
- **`heap` hung the card** (`sc4-pic-heap`, diag, 600 s with the view check): at t ~75-78 s, the house's load, when the
  first wide harvests of the run came (`scope_wide_harvests` 0 until then), the card stopped (Xid 109, then a crash
  at 114 s). The card-stuck report named 7 of the 12 programs of the title's compute chain (`HANG_CHAIN`:
  17af15c4015cb4b6, 24317e785c8688e3, 55679a0547649d0b, 89d08e561897d4e5, 91b10a73e48b2192, 9209777e8face9dd,
  c1488f485ad606fb) and one more (26b28a692f100627): the chain the `rig-*` runs hung with memory one pass late
  (facts 3.1). Four release runs of `heap` on earlier commits did not hang; the diag build's timing exposed it. The
  `all` run of the same build ran clean. By the brief's stop rule the fallback, `wide-all`, was built (it was there
  as a setting) and measured: 3 runs (two release, one diag picture), no hang, no device loss.
- **The view check** (`sc4-pic-wide`): 1 named view of 190 M sends had changed its slot between translation and send,
  in the chain's program 17af15c4015cb4b6 (frame 2637): a wide piece, whose harvest looks at everything under
  `wide-all`. Among pieces that are not wide: 0.
- **Picture** (`sc4-pic-wide` against `sc4-pic-all`, both diag 600 s on the same build): the same scenes, no
  difference seen in the frames both reached. The scoped run ran at 4 fps (the view check keeps 515 M views) and
  reached frame 4,200; the reference reached 7,800. Its last 400 s, where MG's run lost textures, are not compared.

### Review (one fresh-eyes pass) and what came of it

- **Fixed:** the check took a card shard under the physical lock (the order is card, then physical): a possible
  deadlock with the check on. Sealed pages left the dirty set as before (a scoped take had kept them). `heap`'s full
  pass also comes 100 ms after the last one (frames that stall).
- **Measured, not fixed:** table views are resolved at translation, and a recording sent again keeps them (the view
  check above: once in 190 M sends, in a wide piece).
- **Shown by the hang:** wide pieces' memory a frame late (`heap`); hence the default.
- **Test gaps named:** native cases added for pre-round parts outside the want, the audit outside the want, a sealed
  page in a scoped take, `heap`'s time bound, the longest-pass counter. Still without a native case: the line's asks
  carrying reads (`order.rs`), the worker's accumulation under its lock, the recorder's doors and the wide flag
  (Windows-only), card-side mirror-only picks. The mutation round (`sc/mutate.py`, 21 mutations of the new logic: the
  rule, the asks' accumulation, the want, steps 1, 1b and 2, the audit, the check, the counter): all 21 killed, by the
  native cases named in `sc/mutate.log`.

### Left open, named

- **The target:** write watch plus guards 17.0 against 10; the worker 54.5 against 50 (one run). The guards are the
  larger part and do not depend on the scope; the next lever is their cost: about 7 protect calls per shared page
  (one per address), so one call over a run of adjacent dirty pages would cut them (I; the call's cost not measured).
- **One long harvest at the load** (the PM's caveat): whole-run longest pass 349-358 ms scoped (`heap` and
  `wide-all`) against 153-155 at `all`, at t 70-87 s, the house's load; after 120 s the p99 is no worse (33.8 against
  35.6-39.0). Memory no scoped harvest wanted waits for the next full one, and at the load no wide piece came for
  ~75 s. It grows with what is written between full harvests, so the city will show it more. A full harvest at least
  every second whatever the asks would bound it (I; not built).
- `heap` stays a setting; it is not safe for this title (above). Whether the chain's late input is a buffer the title
  writes after the frame's full pass or loose memory a heap view shows was not found.
- Guards scoped read 0.4-0.9 ms above `all` (the walk of pages left dirty, cut once by `take_dirty_in`'s filter).
- The picture's last 400 s with the scope on.
- Runs of the session: 11 game runs (4 `heap` timing, two of them on older commits; 2 `all` timing; 2 `wide-all`
  timing; 3 diag picture), 0 void.

## 62. Session SW: the memory layer's switches and instruments (2026-12-03). One instrument cost the worker ~4 ms a frame (a snapshot built every harvest for a setting that is off); it and four smaller ones are off the path, exact; the worker 55.1-55.7 -> 51.3-51.6 ms; nothing else on as shipped costs more than ~0.6 ms

Labels: **M** measured, **R** read from code, **I** estimated from the code (not measured). Runs (release, house,
fresh `frozen-house1`, LEAN3, 300 s, no switches): `sw-ref-a`, `sw-ref-b` (build `base-ref`, `main` `9b2290b`),
`sw1-a`, `sw1-b` (build `sw1`, this branch), interleaved ref/new; `sw1-audit` (`VICTORY_MERGE_AUDIT=30`,
`VICTORY_SCOPE_CHECK=30`). 5 runs, 0 void. Inventory read by slice (harvest; card lists; spine, locks, descriptor and
texture work).

### What changed (exact; `cargo test -p victory-gpu2 --lib` 463 pass; audit 0 bytes off in 22,718 tile audits, scope check 0 bytes off in 4,142)

1. **The in-flight snapshot** (`harvest.rs`, before step 4): every harvest put every tile of every live translation
   and every handed range into a hashed set, under the in-flight lock (which translation and landings take). Its one
   reader is the gap join, `VICTORY_SYNC_JOIN=1`, off by default (not exact). Now taken only with the join on. **M:
   `harvest_ms` 36.6 / 35.6 -> 32.9 / 31.9, `harvest_busy_ms` 55.7 / 55.1 -> 51.6 / 51.3**; the named sub-steps did
   not fall (the snapshot was in none of them).
2. `compared_tiles` (count only: `compare_tiles`, `compare_tiles_again`): a sorted, deduplicated list, not a hashed
   set; the same counts. ~7.6k tiles a frame (I: 0.2-0.4 ms, inside item 1's total).
3. `compare_split`: one map look-up a tile, the merge audit's `moved` count in the same look (was two; I: ~0.1-0.2 ms).
4. `watch_tracked_mb`: counted word by word (popcount) instead of a second walk of the ~220k watched tiles a frame
   (I: 0.2-0.3 ms). Native test against the tile-by-tile count.
5. The readback coverage check (every harvest, a protocol check, kept on): a binary search over the joined pieces
   instead of ranges x pieces; native test that both forms give the same verdict.

The old behaviour of 1 is reachable by `VICTORY_SYNC_JOIN=1` (where its reader is); 2-5 change no number and no
result, so no setting.

### The layer's own numbers, two runs a side (M)

| | sw-ref-a | sw-ref-b | sw1-a | sw1-b |
|---|---|---|---|---|
| worker: serial work in all | 55.7 | 55.1 | **51.6** | **51.3** |
| of it: the harvest's steps (`harvest_ms`) | 36.6 | 35.6 | 32.9 | 31.9 |
| waiting on descriptor and texture work | 14.1 | 14.6 | 13.6 | 14.2 |
| scans: written / shared-page protection | 8.5 / 8.4 | 8.5 / 8.0 | 8.6 / 8.6 | 8.6 / 8.5 |
| reading and copying: card / other tiles | 5.1 / 2.8 | 5.1 / 2.5 | 5.4 / 3.1 | 5.4 / 2.8 |
| queueing the fetch of results | 8.0 | 8.1 | 8.4 | 8.3 |
| passes a frame | 32 | 32 | 33 | 33 |
| other threads: storing the card's results | 27.6 | 27.7 | 30.6 | 29.7 |
| title threads waiting on the layer's locks | 14.0 | 13.8 | 16.5 | 15.3 |
| descriptor and texture work, alongside | 19.7 | 20.0 | 19.0 | 19.7 |
| card passes (with clamps) / find / results out | 8.4 / 2.7 / 1.8 | 8.2 / 2.8 / 1.6 | 8.1 / 2.7 / 1.5 | 8.4 / 2.8 / 1.8 |
| result blocks found a frame | 20.8k | 21.4k | 22.9k | 22.3k |
| card memory at the end (GB) | 10.16 | 10.16 | 10.51 | 10.61 |

- **The worker: -4.0 ms (M, both pairs, no overlap).** The card passes did not move (M).
- **The landing and the title's waits rose 2-3 and 1.5-2.5 ms.** The landing's cost a block did not move (1.29-1.31
  ms a thousand blocks before, 1.32-1.37 after, M): it stores ~1.5k more blocks a frame. With the worker faster it
  makes 33 passes a frame, and blocks the card writes again between passes are found once a pass (I). The title's
  waits follow the landing's hold of the card lock (`land_card_hold_ms` = `land_ms`, M). Not a cost of the
  instruments; a consequence of more passes (I, two runs a side). All runs are in the usual content class.
- Card memory at the end 0.35-0.45 GB higher in both new runs (10.4 in the audit run); within BASELINE's
  run-to-run spread (several hundred MB) but on one side only: watch it in the next pairs. Not explained.

### The inventory (R unless marked)

Shipped: no `diagnostics` gate in the layer; every `debug_assert!` is compiled out; tests and the stress harness are
`cfg(test)`. Counts a frame from the reference runs' lines (~33 passes, ~7.6k compared tiles, ~1.8k step-4 tile
visits, ~220k watched tiles, ~22k result blocks, ~25k landing store calls).

| Item | Default | How often | Where | Cost a frame | For / who needs it | Done |
|---|---|---|---|---|---|---|
| In-flight snapshot | on (read only with `SYNC_JOIN=1`) | a pass, every in-flight tile | worker, in-flight lock | **~4 ms (M)** | the gap join | built only for the join |
| `compared_tiles` hashed set | on | ~7.6k tiles | worker | 0.2-0.4 (I) | two counters | sorted list |
| Second look-up for the audit's `moved` | on | ~7.6k tiles | worker | 0.1-0.2 (I) | merge audit, scope check | one look-up |
| `watch_tracked_mb` walk | on | ~220k tiles | worker | 0.2-0.3 (I) | a counter | popcount |
| Readback coverage check | on | a pass, ranges x pieces | worker | 0.1-1 (I) | the readback protocol (must stay) | binary search |
| Timestamps on our lists: readback 4, sync 4 (6 in merge mode), 1-2 resolves | on, no setting | ~316 stamps, ~95 resolves | card | ~0.3-0.6 (I) | every card row of `numbers` | **left**; see below |
| Clock read on every watched-lock take (`held.rs`) | on | ~15-25k takes | all threads | 0.3-0.5 summed (I) | the stall watch | left |
| Timed lock waits (`VICTORY_LOCK_WAITS`) | on | contended takes | all | small; the free take skips the untimed path's two atomics | wait rows | left (2.8h priced the earlier form) |
| Step 4's per-tile clock (card / plain split) | on | ~1.8k visits x 2 | worker | < 0.1 (I) | two rows | left |
| Landing store trace (ring of 4096) | on | ~25k stores | landing | 0.1-0.2 (I) | the rare title crash | left |
| Merge counting (`kept`, `stored`) | on | per differing word | landing | 0.1-0.4 (I) | `merge_kept_bytes` | left |
| Budget counters, `instr` counters | on | per pass, entry, landed tile | all | < 0.05 (I) | the lines | left |
| Lines: `memory:` ~2.5 a second, errors rate-limited, 1 Hz `instr` line | on | | budget thread | nil | | left |
| `VICTORY_MERGE_AUDIT`, `SCOPE_CHECK`, `INSTR`, `CLOBBER_COUNT`, `LAND_SPLIT`, `CARD_STAMPS`, `CARD_PROFILE` | off | a cached flag, or 1-2 mutex takes a pass | | ~0 off | checks | left |
| Configuration: `COMPARE`, `MERGE`, `SEAL`, `SCOPE=wide-all`, `CARD_LOCK`, `SEALED_ONCE`, `CARD_SHARDS=16`, `HARVEST_THREADS=2`, `LAND_SLIM`, `LAND_OPEN`, `FIND_SHADER` (coalesced), `RESULTS_FIRST`, sizes | the measured faster or exact path | | | | the job | left: none has a faster exact form behind a setting (`SYNC_JOIN` is faster and not exact; lanes measured slower) |

**The card's stamps (left, recommended).** Every stamp but one sits beside a barrier that already drains, so the cost
is the stamps' own writes, not lost overlap (R). The one exception: merge mode's stamp after the merges and its
mid-list resolve, which sit between the merges and the scatter (~0.05 ms, I). Sampling 1 list in N, as the clamps'
stamps are since section 60, keeps the rows and takes ~0.3-0.5 ms off the card (I). It was not built: the gain is
below a pair's card-total spread (~1 ms), so two runs a side could not show it. Build it when the card is the
frame's limit.

### Seen in passing, outside the layer (not chased)

- **Texture refusals, retried on every make**: `texture_refused` 23-44k a frame, `texture_remakes` 5-15k (M, budget
  line). Each refusal takes the card-memory and registry locks and two shared counters on the descriptor sync
  helpers (R). These helpers are what the worker's 14 ms "waiting on descriptor and texture work" waits on. It is the
  largest lead seen; it is the job's (T3's design), not an instrument.
- The descriptor work's per-draw `table_reads` (the fold's alarm 2, kept by decision) and `VIEW_CALLS` (one counter a
  view call): small next to the calls (I).
- A UAV barrier between window dispatches of each find (`compare.rs`), which looks unneeded for the atomic counter it
  guards (R, needs a review): 0.02-0.2 ms of card (I). It is the algorithms session's.

**Merged** (see the report): the five changes and the docs.

## 63. Session TC: the memory layer's time complexity (2026-12-03). A review with measurements: where the work grows with what is watched rather than with what changed. Three exact levers; **confirmed −7.6 ms of the worker on today's `main` (46.1-46.7 against 53.7-54.4, two runs a side) and merged on by default (the PM's decision; `VICTORY_REVIEW_LEVERS=0` for the path before)**. Built first behind settings, off by default: −8.0 ms of the worker's serial work on their own steps (M, 2 runs a side, before section 62's changes; about −7.7 on top of today's `main`, I); a fourth, the in-flight set, is section 62's, on `main`; the largest growth lever left, the kernel scan, changes how writes are caught and is proposed, not built

The PM's question: "DSA and algorithm time complexity. Review of our memory layer for any big time complexity
levers. Can we get O(n) time and O(n) space to O(1) time and O(n) space?" Branch `tc-review` (opti). M measured, I
inferred, R read from the code. House, release, LEAN3, `frozen-house1`, 300 s, medians over t >= 120 s.

**Ran beside section 62 (session SW), on `9b2290b`; rebased onto its changes at the close.** Its in-flight snapshot
(5.1-5.2 ms in these runs, `rv_step3_busy_ms`) is the fourth lever this session found and built; SW's form is on
`main` (unconditional), so this branch drops its own. SW's popcount of `watch_tracked_mb` is part of what the word
walk below took off (SW: 0.2-0.3 ms, I). The figures below are of builds without SW's changes.

**Runs (6).** `tc-rv1-a` (counters only, the reference configuration); `tc-rv2-off-a`, `-off-b` (counters, no
switch); `tc-rv2-on-a`, `-on-b` (`VICTORY_REVIEW_LEVERS=1`); `tc-rv2-check` (the levers with `VICTORY_MERGE_AUDIT=30`
and `VICTORY_SCOPE_CHECK=30`). All ran to time; none void.

### Instruments (on the budget line, `rv_*`, info only; in `main` if merged)

The worker's serial wall cut into every segment (they sum to `harvest_busy_ms` within 0.3 ms in `tc-rv1-a`):
`rv_begin`, `rv_mapping`, `rv_rbranges` (the readback step's worker part, labels in it), `rv_fetch_sealed`, step 1
(`harvest_watch_ms`) with `rv_watch_os_ms` (inside `GetWriteWatch`), `rv_watch_calls`, `rv_watch_found` (pages found
written), `rv_watch_walk_tiles` (mirror tiles the walk visits), `rv_watch_hot_mb` (bytes of the 2 MiB chunks holding
a page found written: the extent a scan of hot memory alone would walk); step 2 with `rv_views_dirty`, `rv_views_out`,
`rv_views_protects` (addresses), `rv_views_protect_ms`, `rv_views_protect_runs` (runs of adjacent addresses; with
the guard runs on, the calls made); `rv_rbjoin`, step 3 (`rv_step3_ms`, split `_forced`, `_beside`, `_busy`), the
card scan (`rv_cardscan_ms`, `_tiles` looked at, `_hits`, `_miss`), `rv_snap`, `rv_dirty_tiles`, `rv_tail`,
`rv_besidejoin` (the wait for the descriptor and texture subscribers), `rv_stats`, `rv_after`; the landing's
`rv_land_open_ms` (the pre-open of a tile) and `rv_land_tile_ms` (its blocks under the shard).

### The layer's work, by growth (M, `tc-rv1-a` and `tc-rv2-off-*`, per frame; 31-33 passes)

| Work | n (what it counts) | Grows with | n at the house | ms | Best growth | What it takes |
|---|---|---|---|---|---|---|
| Wait for descriptor + texture subscribers | records in dirty heap tiles; descriptors made | records looked (whole 64 KiB tiles) + made | 340k looked, 112k made | 13-14 | O(records in dirty 4 KiB parts) for the compare; made is real change | descriptor sync on dirty parts always (R: whole tiles when slots keep textures) and a texture touched once a pass, not once a record |
| Step 4: reading + copying dirty tiles | dirty tiles (and their parts) | O(dirty bytes) | 1.6-1.7k tiles, 85-93 MB | 9-12 (of it waiting on the landing's shards 3.4-8) | already O(changes) | the shard wait follows the landing |
| Step 2: shared-page guards | dirty view pages × addresses | O(pages × aliases) protect calls, ~2.9 us each | 920-980 pages, 2.8k addresses, 1.16k runs | 8.8-9.3 (calls 7.7-8.0) | O(runs) calls | **built: guard runs** |
| Step 1: kernel write-watch scan | watched extent | O(extent) | 12.6-13.1 GB scanned, 1.7-1.9k pages found, hot extent 121-133 MB (~1 %) | 5.9-6.0 | O(hot extent) | the quiet 99 % guarded instead of scanned (proposed, below) |
| Step 1: our walk of the region bitmaps | mirror tiles of watched regions | O(tiles), ~1.2 ns a tile | 2.4-2.6 M tiles | 2.8-2.9 | O(tiles / 64) | **built: word walk** |
| Labels (readback step, worker) | tiles of the written ranges | O(written tiles), a shard take + hash + seal try a tile | 16.5k tiles | 6.0-8.4 | O(tiles whose label can change) | settled tiles skipped by a lock-free bit (not built; I 2-4 ms) |
| Step 3: the in-flight set | tiles of every live translation's and handed range | O(in-flight tiles), a HashSet built a pass | (not counted) | 5.1-5.2 | O(1) | made only when read: section 62's, on `main` |
| The card scan | every card tile | O(card tiles) a pass | 13.7k tiles × 32 = 430k looks, 180-200 hits | 3.1-3.5 | O(tiles that changed state) | **built: card candidates** |
| Readback join, record, snapshot, the rest | | | | ~3 | | |
| Landing (other thread) | found blocks | O(blocks) + a pre-open a tile (protect + physical lock) | 21-37k blocks, 313 tiles | 27-41 (open 10-13.6, blocks 15-26) | already O(changes) | the open waits on the worker's guard step (guard runs cut it, I) |
| Title threads on the layer's locks | | | | 14-22 | | follows the landing's holds |

### The levers (built: exact, behind settings, off by default)

- **Guard runs** (`VICTORY_GUARD_RUNS`, `physical::guard_in_runs`): the pages to guard are collected and their
  addresses protected one call per run of adjacent addresses; a run whose call fails is done address by address, and
  a page any of whose addresses failed gets all of them read-write again, as before. Same end state (native test
  against the per-page walk, both failure models). Memory: one Vec of addresses a pass.
- **Word walk** (`VICTORY_WATCH_WORDS`, `harvest::set_runs`): step 1's runs found 64 tiles a step over the same
  bitmaps. Same runs (native test, 2,000 random bitmaps). Each word is read once per run boundary (the tile walk read
  each bit once): both race with a bind the same way, and a bind forces its tiles.
- **Card candidates** (`VICTORY_CARD_CANDIDATES`, `Spine::visit_soon`): the tiles that may need a visit whatever the
  title wrote, added with their shard held at every place a tile can come to that (made by `card_writes`, a landing's
  acks, forgotten, an unsent harvest's undo, a base given up in step 4); the scan looks only at those. With lanes the
  full scan stays. Once a frame (every 32nd pass) every card tile is looked at too: a tile that needs a visit the
  candidates did not name is counted (`rv_cardscan_miss`) and taken. In native tests the cross-check runs every pass
  and a miss fails the test. Memory: a HashSet of ~20 tiles.
- **The in-flight set** made only when read: built here as a fourth lever after the runs; dropped at the rebase for
  section 62's form, which is on `main` (SW measured −4.0 ms of worker).

**Exactness (M).** After the rebase onto section 62: 466 pass with the levers off and 466 with them on (the Windows
build of the rebased tree was not made here; the measured build was `35a4a4a`). Before it: 464 pass with the levers off and 464 with them on (`VICTORY_REVIEW_LEVERS=1` for the whole
suite, the card candidates' cross-check at every pass). Counted stress, 8 rounds (576 runs a mode), optimized with
debug assertions: merge mode (the default) 0 failed off and 0 on; with merge mode off 1 failed off and 1 on, both of
the kind already on `main` (digest 47; different seeds). Two lock-pattern tests now pin the levers off (they describe
today's lock takes); four test fakes protect whole ranges, as Wine and the helper do. House check run
(`tc-rv2-check`): merge audit 0 bytes off in 21,245 tile audits, scope check 0 bytes off in 3,585 tiles (267 void),
`rv_cardscan_miss` 0 in every lever run.

### The numbers (M, one build `tc-rv2`, per frame)

| | off-a | off-b | on-a | on-b | check (on) |
|---|---|---|---|---|---|
| serial work in all | 64.9 | 63.7 | 52.5 | 50.8 | 52.7 |
| scan: which pages were written | 8.9 | 9.0 | 6.9 | 7.0 | 6.9 |
| ... of it inside `GetWriteWatch` | 6.03 | 6.02 | 5.88 | 5.93 | 5.80 |
| scan: shared-page protection | 8.8 | 9.3 | 5.7 | 5.7 | 5.6 |
| ... protect calls | 7.70 | 7.99 | 4.73 | 4.76 | 4.67 |
| card scan (`rv_cardscan_ms`) | 3.45 | 3.41 | 0.83 | 0.82 | 0.81 |
| in-flight set (`rv_step3_busy_ms`; lever not in this build) | 5.16 | 5.14 | 5.24 | 5.23 | 5.81 |
| waiting on descriptor and texture work | 14.8 | 14.5 | 15.3 | 14.4 | 15.6 |
| storing the card's results | 41.4 | 39.6 | 27.3 | 26.6 | 26.9 |
| result blocks found a frame | **37,277** | **32,855** | 21,377 | 21,182 | 20,937 |

- **The levers' own segments, content aside:** −2.0 (the walk; the kernel's part does not move; ~0.3 of it is SW's
  popcount, on `main`), −3.4 (guards), −2.6 (card scan): **−8.0 ms** of worker, two runs a side.
- **The whole worker is not paired cleanly.** Both off runs landed in the heavy content class (33-37k blocks), all
  three lever runs in the usual one (21k), and BASELINE rule 3 says not to pair them: their −12.6 ms mixes the
  levers with the landing's content (the worker's wait on the landing's shards was 6.9-8.1 off, 3.4 on). Against
  `main`'s reference runs of the morning in the usual class (`base-ref-b`, `-c`, 21-22k blocks, another build of the
  same day): 55.7-57.7 → 50.8-52.7, **about −5 ms**; the counter build's labels read ~1 ms above `main`'s (5.0-5.1
  against 6.0-6.2 at the same content), so the instruments themselves cost about that (I).
- **An open question for BASELINE rule 3** (section 62 reads the other way: there more passes found more blocks): today 3 of 3 runs of the counter build without the levers were heavier
  than usual (27.8k, 37.3k, 32.9k) and 3 of 3 with them were usual, while `main`'s three reference runs were usual.
  At one run in twenty, three heavy runs in a row is unlikely by chance. Found blocks may follow how fast the layer
  runs (the landing, the frame) rather than the scene alone. Not resolved here (it would take more runs).
- **On today's `main`** (worker 51.3-51.6, section 62): the three levers' segments less what SW's popcount already
  took (~0.3): about −7.7 ms, the worker at about **44 ms** at the house, usual content (I; not run on the rebased tree).

### Proposed, not built (it changes how CPU writes are caught)

**Scan only the hot memory.** 121-133 MB a frame of the ~13 GB step 1 scans lies in 2 MiB chunks that held a written
page (~1 %). A chunk with nothing written for K passes would be protected read-only and dropped from the scan; the
title's first write to it faults, the handler opens it and puts it back in the scan (its write-watch bit still set,
so the next pass finds the page). The kernel scan goes from O(watched extent) to O(hot extent): up to ~5.5 of the 5.9
ms (I), against one fault a chunk that wakes (~2.4 us of the title's time, digest 47's measure for guarded views) and
the protect calls of the changes. What it puts at risk: a new fault path for private memory (the guards today cover
view memory only); kernel writes into a quiet chunk (they fail instead of faulting: the `kernel_writing` notes must
open it first, as they do for view pages); our own stores (landings, CPU copies) must open a quiet chunk before they
store, or `safe::store` drops them; a seal of a quiet tile. Size: medium-large (physical-style state for private
memory, the fault handler, the landing's opener, tests); the stress harness would need quiet chunks in its fake.

### Not built, named

- **Descriptor compare on dirty parts** (R, the subscribers' map): with slots that keep textures the sync compares
  every record of a dirty 64 KiB tile (340k looked at a frame, 41 ns each, 14 thread-ms), and each unchanged record
  that keeps a texture takes a shard lock and a hash lookup. On dirty 4 KiB parts and one touch a texture a pass the
  compare would fall by roughly the share of clean parts (6.4 dirty parts of 16, MEMORY-FACTS 2): I 0-5 ms of the
  worker's 13-14 ms wait, which also holds the subscribers' make (112k descriptors, ~70 thread-ms over ~8 jobs).
- **Labels:** 16.5k tiles a frame at ~360-500 ns (a shard take every 16 tiles, a hash, a seal try a frame for each
  new tile); a lock-free settled bit (as the sealed bit) would skip most: I 2-4 ms.
- Texture subscriber (R): `filled_in` scans every texture in a window as wide as the largest texture ever made; a
  touched texture is read whole (`scratch` zero-filled to its layout) whatever part is dirty; `unshow_textures` walks
  every slot on a texture's change. Their time is not split from `harvest_beside_ms` (20 ms of a helper).
- `native::query` walks block by block to the next protection change to fill `old`, which the guards ignore (R): short
  at the house (views average ~83 KB), not a lever there.

### For the PM

The three levers are exact by every check run here and wait for the PM's word to go on by default (a setting each,
`VICTORY_REVIEW_LEVERS=1` for all). A confirmation pair on today's `main` (two runs a side, usual content) would make
the whole-worker figure a clean result.

### The confirming pair, and the PM's decision (M)

On the rebased tree (`2121fe8`: today's `main` with section 62, plus the levers off by default), build `tc-rv3`, four
runs interleaved, all in the usual content class (22.2-24.5k blocks), all to time:

| | off-a | off-b | on-a | on-b |
|---|---|---|---|---|
| serial work in all | 54.4 | 53.7 | **46.7** | **46.1** |
| scan: which pages were written | 8.7 | 8.7 | 7.1 | 7.0 |
| scan: shared-page protection (protect calls) | 9.4 (8.19) | 9.5 (8.25) | 5.7 (4.87) | 5.8 (4.94) |
| card scan (`rv_cardscan_ms`) | 2.97 | 2.74 | 0.88 | 0.79 |
| storing the card's results | 32.0 | 30.7 | 29.0 | 28.2 |
| the landing's tile opens (`rv_land_open_ms`) | 13.3 | 13.4 | 10.4 | 10.8 |
| result blocks found a frame | 24.2k | 22.2k | 24.5k | 23.0k |

- **The worker: −7.6 ms, two runs a side, no overlap** (the inferred −7.7 above). `rv_cardscan_miss` 0 in both lever
  runs; `rv_step3_busy_ms` 0.01 (section 62's change).
- The landing falls 2-3 ms with them: its tile opens wait less on the worker's guard step (10.4-10.8 against 13.3-13.4).
- Passes rise 33-34 → 35 (the worker is faster); the title's waits on our locks do not move beyond the spread.
- The off side reads 2-3 ms above section 62's runs of the same code (51.3-51.6): the `rv_*` counters and run-to-run
  spread, not separated.

**The PM's decision (2026-12-03): on by default** (`VICTORY_REVIEW_LEVERS=0`, or each lever's own setting `=0`, for
the path before). BASELINE's numbers are the two lever runs. Native: 466 pass at the new defaults and 466 with
`VICTORY_REVIEW_LEVERS=0`. Merged to `main`.

### Round 2 (the PM's word: the hot-memory scan, the descriptor sync on written parts, the labels)

**The label back-off (built, measured, on by default).** The labels' cost was seal tries, not the walk: 81k tries a
second, 90 % failing because the tile's page is shown at another mirror tile (a fact of the mapping), each retried
every 32 passes (about once a frame) forever, each through the physical lock, a sealed-bit set and undo, and a
release and retake of the shard (M, `memory instr` line; `rv_seal_try_ms` 2.8-3.0). With `VICTORY_LABEL_BACKOFF` a
tile that fails on an alias waits twice as long after each such failure, up to 32x (1,024 passes, ~30 frames); any
other outcome starts again at 32. Sealing only saves work, so a later seal is exact. Native test: the tries' spacing
with and without (64, 128, ... 1,024). Runs (build `tc-lb`, interleaved, all usual content):

| | off-a | off-b | on-a | on-b |
|---|---|---|---|---|
| serial work in all | 45.9 | 45.2 | **43.5** | **42.6** |
| queueing the fetch of results (the labels in it) | 9.8 | 9.2 | 6.1 | 6.0 |
| `harvest_label_ms` / `rv_seal_try_ms` | 6.68 / 3.04 | 6.28 / 2.77 | 3.04 / 0.29 | 2.97 / 0.28 |
| seal tries a second / of them on an alias | 81k / 73k | 81k / 73k | 12.4k / 2.9k | 12.0k / 3.0k |
| sealed bytes skipped a second; compare MB a frame | 10.1 G; 490 | 9.2 G; 482 | 9.2 G; 485 | 10.4 G; 491 |

**Worker −2.5 ms (M, two runs a side, no overlap); sealing unchanged** (the skipped bytes and the compare read the
same). Check run (`tc-lb-check`): merge audit 0 bytes off in 23,757 tile audits, scope check 0 in 4,727. **On by
default** (`VICTORY_LABEL_BACKOFF=0` for the path before; the PM's word for the round). The lock-free skip of settled
labels was not built: ~3.8k shard look-ups a frame (I ~0.4 ms) against a new bitmap kept exact across tile removal.

**The descriptor sync on written parts: no lever (M).** Counters on one reference run (`tc-ds0-a`): the records the
dirty parts give and those whole tiles give are the same, 348,900 a frame each (`rv_desc_parts`, `rv_desc_whole`):
every dirty heap tile comes whole. Of the compare's time, 3.9 ms a frame is reading the records and 11.3 ms comparing
them (~32 ns a record, thread time over the pool); touches are 26k a frame, so not its cost. Not built. What is left
there (I): a compare that tests 64 records' "unchanged and keeps nothing" a word at a time, ~1 ms of the worker's wait
(the compare is ~1/7 of the sync's thread time and the sync runs on ~7 threads).

**Quiet chunks: exact, but no gain at the house; stays off (`VICTORY_QUIET=1`; `harvest/quiet.rs`).** The hot-memory
scan of the proposal above, built and run in three forms (7 runs, none void, every one to time, `rv_quiet_miss` 0 on
every line of every run):

| Form | Runs | Scan quiet | Made / woken / refused a frame | Step 1 (`harvest_watch_ms`) | Worker |
|---|---|---|---|---|---|
| clean = one call covers the chunk whole, after 64 passes | `tc-qc-*` (2+2 and a check) | ~25 % | 0 / 0 / 0 | 5.9-6.7 on, 7.3 off | 42.6, 43.1 on; 43.2, 43.7 off |
| clean = a pass's looks together, after 64 | `tc-qc2-on-a` | 28 % | 0 / 0 / 1-2 | 7.1 | 44.6 |
| the same after 8 (`VICTORY_QUIET_AFTER`) | `tc-qc3-on-a` | 29 % | 9 / 9 / 92 | 8.8 (1.9 of it the refusals) | 45.0 |

- **Exact (M):** check run `tc-qc-check`: merge audit 0 bytes off in 26,224 tile audits, scope check 0 in 4,228; the
  safety net never found a write.
- **No gain (M):** the quiet extent settles at ~28 % of what step 1 asks (~3.5-4 GB of ~13.5 GB a frame) whatever the
  rule. The kernel's part falls ~0.7 ms with it (5.9 to 5.1-5.3), the first form's worker ~0.6 ms within the pair's
  spread, and the 8-pass form costs more in refusals than it saves.
- **Why (I, not split):** the other ~70 % never qualifies. After the house's load the title's writes come round to the
  remaining chunks within a quarter frame, or a chunk holds a card tile (13.6k of them over ~5 GB of watched memory), or
  the platform refuses it (`rv_quiet_refused` lumps the card-tile rule and `quiet_private` failing). Which share is
  which is not measured: counters for the reasons and one run would tell, and only a tile-grained form (quiet runs of
  tiles around card tiles) could get past the card-tile rule.
- Native: 470 pass with it off and on (with tests at 8 and 64 passes, with gaps in what is bound); Windows type check
  clean. The code is on `main`, off by default; the handler, the hooks and step 1 cost nothing with it off.

Section 62 hands this session a card-side lead: a UAV barrier between the find's window dispatches (`compare.rs`)
that looks unneeded for the counter it guards (0.02-0.2 ms of card, I). Not looked at here.
