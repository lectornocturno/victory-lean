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

## 3. Phase 1: the bench (owner: Phase 1 control session; IN PROGRESS)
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
- Title-side capture (feeds old and new core the same frame): design `docs/title-capture.md`; milestones M1-M4.
  *To fill per milestone: status, capture size, player usage, comparison floor (two plays of one capture).*
- Test runner + known-failure list: *to fill (M4).*
### Baselines for the new core to beat or match
- Old-core fault rate, headless house, lean-p0: 2/6 = 33% (card loss ~5 s after launch, Xid 31) (M). Too few runs;
  *to fill after the night batch.*
- *To fill: old-core output on each bench capture (reference hashes), timing per capture.*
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
