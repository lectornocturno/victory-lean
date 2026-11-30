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

## 3. Phase 1: the bench (owner: Phase 1 close-out session; CLOSED 2026-11-29, with limits: read "What the bench is")
### What the bench is, and what it is not (read first)
- **It is a comparison tool.** A captured frame is played through a core with no game running; two plays are compared
  picture by picture. It tells whether two builds, or two cores, do the same on that frame.
- **It does not say a picture is right.** A play of the old core is 16-20 dB from the live game's picture (M), because
  the old core carries warm-up state of its own across many frames that a two-frame play never has. "Right" is judged
  by live headless runs and by the PM's drives.
- **The bench is a means, not a deliverable.** Phase 2 is not blocked on it and must not be turned into "make the
  captures work". Cap: if a capture or the player needs more than half a day of work for the new core, stop and judge
  by live headless runs (`gamelab queue add --wait run ... --headless lean-house`, pictures compared with `tcompare`).
  The capture boundary is not clean: title and core share live memory, and each core reads it at moments of its own.
  Most of Phase 1's player work reproduced the old core's moments; a new core will have others.
### Result of the closing checks (M, capture `p1/m3/house8`, build `lean-p1finish`)
- A two-frame play draws both presents by its own work (present targets not preloaded) and keeps the card: 10 of 10
  plays; the control with the slot-order fix off lost the card in frame 2.
- Play against play, same core: 49.1-53.9 dB, not exact (cause not looked for). Floor set to 48.14 dB from four plays
  (`house8/floor.txt`); the first floor, from two plays, was too tight and failed both good bench runs. Not re-run at
  the new floor.
- **M4, a broken core is caught: yes**, by the last-good comparison. Every second draw dropped: 15.9 dB against last
  good. No card work: 15.9 dB. Good plays: 49-54 dB. Fences told early (level 1) is not caught, by design (the card
  still runs everything in order).
- **M3 as planned (30 dB against the live reference): not met**, 16.0 / 20.6 dB, and dropped as a pass condition. The
  reference check is kept only as a loose sanity floor (15 dB). It cannot catch a core that draws nothing: such a play
  shows the preloaded picture and scores 30 dB, higher than a working play.
- A new core is judged on the bench against the old core's play of the same capture. Expect a real gap there too
  (the new core has no stand-in state of the old one); what threshold fits is for Phase 2 to find, or to skip.
### Tools and how to use them
- Runs: always through the queue, `gamelab queue add --wait run ... --headless lean-house` (frozen house master, fresh
  copy per run). **No headless city state exists**: the game spawns at the house on any load. City frames come only
  from desk captures.
- Card lock: every game run, build and play goes through `/mnt/M.2/gta6/.gpu-run.lock`. Plays are fenced by
  `scripts/heavy.sh` (class title); a play peaks near 20 GB.
- Capture format and player: `docs/title-capture.md` (format 2 + pre-roll + heap data). Record with a default-base
  diag build (`VICTORY_TCAPTURE=<folder>`, `VICTORY_TCAPTURE_FRAMES=K`, a `go` file; `p1/m1/go-after.sh <folder> 70`).
- Play: `scripts/p1/tplay.sh <name> <capture> [--frames all]` (player build linked at a high base; ~90 s, most of it
  pipelines being made). Bench: `scripts/p1/tbench.sh <capture> --frames all --last <dir> --out <dir>`; checks `play`,
  `reference.presents`, `last.presents`; `--min-presents` fails a play that shows fewer presents than asked.
- Test-only breaks to prove the bench still catches a broken core: `VICTORY_BENCH_BREAK=draws`,
  `VICTORY_BENCH_EARLY_FENCES=3`. Own-work probe: `TPLAY_NO_PRELOAD=targets`.
- `house6` / `house7` (older format) still play but lack the heap data: their pictures are one flat colour.
- Host-side frame replay (card time; what a core sends the card): `p0/replay.sh`, unchanged.
### Baselines for the new core to beat or match
- Old-core fault rate, headless house title runs: **2 card losses in 27 runs (≈7 %)** (M): 26 earlier runs plus the
  `house8` capture run (no loss).
- Old core on the bench: with eight translation threads frame-1 plays lost the card in about half of the attempts;
  with one thread none. Those plays also had the slot-order fault below, so whether the old core has a threading race
  is **not established** (I). Plays use one thread.
### What was wrong with the bench until today (M/R; so nobody relearns it)
- Lists open at the window start were replayed before the start image, when no views existed: every render target
  was dropped and present 1 was only the preloaded picture.
- The player ran calls in the order their returns were recorded and gave up on fence waits after 10 s; recorded card
  results released other queues early. Frame 1 ran out of the title's order.
- Descriptor slots the title writes with its own CPU code were applied after the core had read them (83 % of frame
  1's table sets). This is what lost the card in frame 2.
- The title keeps ordinary data inside its large descriptor heap, and more than half of the buffer views point into
  it. The format carried heap memory only as decoded slots, so that data never reached a play (flat picture).
- The old core shows textures picked by index only 4-8 frames after they are named; a play has two frames
  (`VICTORY_BENCH_TEXTURES_NOW`, set by the player).
- Left as found: the old core's indirect-light stand-in keeps earlier frames in its own buffers; a play starts
  without them. This is most of the gap to the live picture.
### What the capture taught us (M/R, for the new core and for later captures)
- The title records the next frame's lists while it presents: a window must start one frame early (pre-roll) and
  replay the lists open at the start, or frame 1 lacks most of its work.
- The title keeps writing memory between submissions; a capture point must hold the title's threads or the snapshot
  drifts from what the card read.
- Card-written state the core keeps only in its host copies (654 textures, 1.7 GB in the house) must be flushed into
  the start image. Buffer host copies in PC memory go stale and must **not** be flushed.
- Card results written into title memory (frame tokens, timestamps, query results) must be tagged as card writes, so
  a player lets its own card produce them; other queues wait on them.
- Descriptor state travels as decoded slots, never as raw heap pages; data that is no descriptor travels raw.
- A core must have a slot's content when it reads it, and the old core reads tables when it translates a draw, not
  when the list runs: a player has to write a stretch's slots before that stretch's list calls.
- Upload memory (AllocateUploadX) is core memory outside title reservations: capture it per block (~11 KB/frame).
### Interface facts learned (R, for whoever writes the new core)
- The outward surface: device + objects (~230 entry points in victory-gpu), title_memory_* notifications from the OS
  layer, frame pacing. Lists keep their put limit at 0 so every command is a call.
- Descriptor heap memory holds the core's own encoding, the title copies descriptors with its own CPU code, and it
  stores other data in the same heap: a new core with another encoding must handle both.
- The title runs one frame deferred and orders its five queues by values in memory that the card writes at the end of
  a list and that lists on other queues wait for. One list is submitted every frame without ever being recorded anew.
- On the console the card's writes land in title memory; the title's CPU reads some (texback: water maps). Gate 0 IBS:
  the title's CPU loads from 175 MB of 1,089 MB of GPU-read buffers (8 buffers).

## 4. Open decisions for the PM before Phase 2
- Frame interval override (title paces at 30 fps).
- Ray tracing in or out of the "under 33 ms" target.
- Gate 1 result (above).
