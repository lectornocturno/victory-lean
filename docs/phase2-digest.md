# Phase 2 digest: what the new core needs to know

Started 2026-11-29, filled in as Phase 1 and the gates finish. Each section has an owner; a section is final when it
says so. Labels: **M** measured, **I** inferred, **R** read from code. Numbers come from the named reports; this page
only collects them and says where they are. Phase 2 starts when every section is final (PM).

## 1. Gate 0: the ceilings (owner: Gate 0 session; FINAL as far as the report goes)
Report: `/mnt/M.2/gta6/victory-lean/p0/GATE0-REPORT.md`. PM decision: go.
- Card: city frame 1 32.0-32.2 ms, frame 2 (driving) 34.5-35.3 ms from measured parts, with all design moves (I sums of
  M parts). Ray tracing off; our translator overhead still inside.
- Title: ≤ 19.2 ms city parked (M). The title paces itself at 33.333 ms: frames under that need its interval overridden
  (PM decision).
- Submit: ≈ 3.5 ms city parked (M).
- Memory does not fit in the card with every move at once (~1.1 GB free in the valid setup).
- Rig facts Phase 2 must not relearn: early fence tells with the card running fault the card; see the report.
- *Open for the Gate 0 owner: anything decided since the report (interval override, RT in scope?).*

## 2. Gate 1: the memory mechanism (owner: Gate 1 session; RESULT IN, PM decision pending)
Report: `/mnt/M.2/gta6/victory-lean/gate1/GATE1-REPORT.md`. **Fails both pass conditions as written.**
- Mechanism tested: card memory mapped at the title's address by the driver (`VK_EXT_map_memory_placed` via our
  vkd3d-proton patch), big private write-combined title buffers only. Lean has no placement code; the test ran the
  victory-linux build `gdkcand5`, placement switch the only difference, 3 runs each, house headless (no city state
  exists: saves load by story position; city judgement needs a PM desk drive).
- Speed (M): light views 46.0 -> 50.1 ms (+4.1, spread ≤ 0.7); heavy views no measurable change. Cause not measured.
- Driver lines (M): NVRM VA-mapping errors in 3/3 placement runs, 1-4 s after the placements; 0/3 without. The same
  error kind, same driver address band, also appears without placement (late in 7/572 game runs, at exit of replays and
  runs, boots before placement existed): placement triggers an existing driver fault rather than creating one (I).
- Standalone reproduction: synthetic heap churn in its own prefix, 8 processes, 0 lines: **not reproduced** (open).
- For Phase 2 (I): "one copy of memory" cannot assume placed card memory at title addresses is free or safe on this
  driver. Alternatives already measured on the old line: in-place reads of title memory (`inplace.rs`), tiled
  reserved buffers over card heaps for the pool's page views (UpdateTileMappings, probe clean).

## 3. Phase 1: the bench (owner: Phase 1 control session; NOT COMPLETE: M3/M4 checks open, see "Open")
### Tools and how to use them
- Runs: `gamelab run ... --headless lean-house` (frozen house master `frozen-house1`, fresh copy per run).
  **No headless city state exists**: the game spawns at the house on any load (two city saves tested). City frames
  come only from desk captures (`capture` note, `VICTORY_RECORD`; `VICTORY_RECORD_FRAMES=n` for n in a row).
- Night queue: `gamelab queue add|ls|hold|resume|work`; fault tally: `gamelab tally <runs>`.
- GPU lock: every game run, build and replay goes through `/mnt/M.2/gta6/.gpu-run.lock` (gamelab, build-victory.sh,
  `p0/replay.sh`).
- Host-side frame replay (card time; measures what a core sends the card): `p0/replay.sh`. Fixed 2026-11-29
  (`f9889ec1`): in-place buffers were recorded in the wrong heaps; replay vs recorded present driveC 20.3 → 30.0 dB,
  driveA 15.7 → 20.4 dB (M). Remaining difference: tone (darker/bluer), not yet explained.
- Title-side capture (feeds old and new core the same frame): design, format and player in `docs/title-capture.md`
  (format 2 + pre-roll). Branch `phase1-bench` (local only).
  - **Record** (diag builds): `VICTORY_TCAPTURE=<Z: folder>` `VICTORY_TCAPTURE_FRAMES=K`, `go` file in the folder
    (`p1/m1/go-after.sh <folder> 70` for a house capture: go ~70 s after calls.bin). The next present starts a
    pre-roll frame, then the window: start image (title memory, mappings, sections, decoded descriptor slots, fences,
    card-written textures), then K frames of every boundary call with CPU writes, upload blocks, slot writes and card
    write tags per point. At every point the title's threads are held still (hash → submit → drain → resume).
  - **Bench capture: `/mnt/M.2/gta6/victory-lean/p1/m3/house6`** (house, K=2; 9.4 GB image, 1.69 GB textures
    flushed; stall at window start ~7.5 s; journal 2.5 MB/s outside windows (M1: 80-90 MB/s); CPU writes ~280 MB/frame;
    `house6-dry.txt`). `house7` is the same with exact card-write tags (newer recorder).
  - **Play**: `p1/tplay.sh <name> <capture>` (exe must be linked at a high base: `EXTRA_RUSTFLAGS="-C
    link-arg=/BASE:0x7ff700000000"`; one translation thread by default; `VICTORY_WAITLOG` on). Window **frame 1 only**
    by default. Output: `present-NNNN.png`, `presents.tsv` (blake3), `play.txt`. ~40 s per play.
  - **Results (M), honest reading**: house6 frame 1 plays bit-identically (floor exact) and its present 1 is 33.6 dB
    from the title run's present. **But that picture is not drawn by the play**: present 1's back buffer and HUD buffer
    come ready-made in the start image (flushed textures). With their preload skipped, present 1 is black (4.3 dB);
    with half of every draw and dispatch cut in the core, present 1 is unchanged. The lists that draw them (replayed
    from OPEN) run in the play but leave nothing visible (cause open). The first present drawn by the play's own work is
    present 2, and every play past present 1 loses the card (below). **So the bench cannot yet judge a core.**
- **Compare / test runner** (M4): `victory tcompare <a> <b>` (per present hash, PSNR, first difference),
  `victory tbench <captures...>` (plays each capture, compares with reference and last good play, retries a play whose
  card was lost and counts the loss apart, known failures in `bench/known-failures.toml`).
- **Pass conditions as used** (PM, 2026-11-29; to be confirmed elsewhere): play vs play of the same core: exact;
  play vs the title-run reference: ≥ 30 dB PSNR (the reference comes from the live run with other timing, so exact is
  not reachable); a new core is judged against the old core's play of the same capture.
- **Known failure: two-frame plays.** Every play past window frame 1 loses the card right after present 1 (Xid 109 =
  the card waited forever). Inferred cause: the player feeds the core's line one submission after another, while in the
  run the queues ran side by side; frame-2 work waits on tokens other queues write in later submissions (36 of 38 line
  waits unmet when the title's fence polls ran out). Fixing it means changing the old core's queue handling; left open.
  So the bench does not yet test frame-to-frame carry-over (temporal effects produced and read by the core itself).
### Baselines for the new core to beat or match
- Old-core fault rate, headless house title runs: **2 card losses in 26 runs (≈8 %)** (M): lean-tally-1..10 (2/10,
  both Xid 31 ~5 s after launch) plus 16 Phase 1 capture runs (0 losses; one title crash at 53 s, attributed to the
  recorder of that build and fixed). Matches the plan's ~8 %.
- Old core on the bench (player): with the default eight translation threads, frame-1 plays lost the card in about half
  of the attempts (Xid 31, same faulting address across captures); with one translation thread 0 losses in all plays
  since. *Inferred*: the old core has a race in its multithreaded translation; it may be the same card fault the title
  runs show. Player tally: `p1/play/plays.tsv`.
- Reference output: none usable yet (present 1 is the preloaded picture).
### Open (Phase 1 is not complete)
1. Replayed OPEN-list draws leave nothing visible in present 1's buffers (frame 1). Leads: those lists' draws or
   pipelines dropped in the play; order of barriers vs the texture preload.
2. Plays past present 1 lose the card (Xid 109): frame-2 queue waits on tokens other queues write later; the player
   feeds the core's line serially. May share a cause with 1.
3. M3 check (picture drawn by the play vs reference ≥ 30 dB, two plays exact) and M4 check (a deliberately broken
   core is caught; tried: draws/dispatches halved, fences early, uploads removed: all passed unnoticed) wait on 1-2.
### What the capture taught us (M/R, for the new core and for later captures)
- The title records the next frame's lists while it presents: a window must start one frame early (pre-roll) and
  replay the lists open at the start, or frame 1 lacks most of its work.
- The title keeps writing memory between submissions (~1.3k pages between points even when held); a capture point
  must hold the title's threads or the snapshot drifts from what the card read (pose of animated characters).
- Card-written state the core keeps only in its host copies (654 textures, 1.7 GB in the house) must be flushed into
  the start image, or frames come out black. Buffer host copies in PC memory go stale outside the ranges draws ask
  for and must **not** be flushed (17-48 MB of stale bytes broke every capture before house6).
- Card results the core writes into title memory (bottom-of-pipe values: frame tokens, timestamps, query results) must
  be tagged as card writes, so a player lets its own card produce them.
- Descriptor state travels only as decoded slots, never as raw heap pages (raw pages hold one core's encoding).
- Upload memory (AllocateUploadX) is core memory outside title reservations: capture it per block (~11 KB/frame).
### Interface facts learned (R, for whoever writes the new core)
- The outward surface: device + objects (~230 entry points in victory-gpu), title_memory_* notifications from the OS
  layer, frame pacing. Lists keep their put limit at 0 so every command is a call.
- Descriptor heap memory holds the core's own encoding, and the title copies descriptors with its own CPU code: a new
  core with another encoding must handle those copies (the capture stores slots as view descriptions).
- On the console the card's writes land in title memory; the title's CPU reads some (texback: water maps). Gate 0 IBS:
  the title's CPU loads from 175 MB of 1,089 MB of GPU-read buffers (8 buffers).

## 4. Open decisions for the PM before Phase 2
- Frame interval override (title paces at 30 fps).
- Ray tracing in or out of the "under 33 ms" target.
- Gate 1 result (above).
