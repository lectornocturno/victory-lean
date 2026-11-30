# Rewrite plan V2: a new core, and the card work beside it

Owner: the PM. Written 2026-11-29 after Gate 0, Gate 1 and Phase 1. Replaces `REWRITE-PLAN.md` (kept as the record
of how we got here). A session may change *how*; only the PM changes *what*, the budgets and the checkpoints.

Labels: **M** measured, **I** inferred, **R** read from code. Numbers come from the reports named in section 8; this
page only cites them.

## 1. Goal

**Frame time under 33 ms in a heavy city drive.** Series X profile (1440p output, 1080p scene), ray tracing off.

- Ray tracing is out of this target (PM, 2026-11-29). It is a separate, later goal.
- The title's own 30 fps pacing is not our concern. We judge the frame time.

## 2. Where we stand (what the gates showed)

| Limit | Today, city | What is left once our layer's cost is gone | Can the new core get it there? |
|---|---|---|---|
| Title's own threads | ~44 ms, about half of it waiting on us | **≤ 19.2 ms parked** (M), low 20s driving (I) | Yes, if the title stops waiting on us |
| Our submit thread | 46-52 ms | **≈ 3.5 ms** for ordering and submitting (M) | Yes: that is the new core's job |
| Graphics card | 44-46 ms | **frame 1 ~36 ms, driving frame ~39 ms** with the changes that are safe and fit in card memory (I from M parts) | **Not on its own** |

The card is now the limit that decides the goal. Gate 0's best card figures (32.0 and 34.5-35.3 ms) add up changes
measured one at a time. Together they need 6-9 GB more card memory than the ~1.1 GB that is free, and part of them
relied on the memory mapping Gate 1 failed. The replays also measure low (their pictures are 16-20 dB from the live
game), so the true card numbers are, if anything, higher.

**What this means for the plan (I):** the new core alone should bring a heavy city drive from today's 40-60 ms to the
**mid-to-high 30s**. That is a real gain, and every route to under 33 needs it. The last **3-6 ms** must come off the
card's own work, so V2 runs card work beside the core instead of after it.

Where those milliseconds can come from:

| Source | Size | Status |
|---|---|---|
| Buffers the card reads moved into card memory (the CPU-cached kind) | 3.6-3.8 ms on frame 1 (I from M parts) | Needs the room, and the memory design in section 3. Study lane C |
| Narrower 64-to-32 split in six compute shaders | 1-2 ms of the 2.8 ms measured (I) | Correctness design work, known shaders (Gate 0 addendum) |
| How efficiently our translated shaders run on this card overall | unknown | Never measured. Study lane B |
| Lower scene resolution (fallback) | unknown | Study lane A. Use only by PM decision |

## 3. Target design

1. **The submit thread only orders and submits:** per-queue order, gates, the state stitch between lists, submit,
   signal. ≤ 5 ms.
2. **Descriptors and constants are data:** persistent tables and offsets the shaders read. No host objects remade per
   list or per draw.
3. **Short pipeline:** the title's signals come back within about one card frame, so it stops waiting on us.
4. **No card work of ours that only finds changes** (the hash and compare passes cost 7.3 ms on the driving frame, M),
   and no new sync points.
5. **Memory: card-resident copies, kept up to date by page, off the serial thread.** This replaces V1's "one copy
   at the title's addresses":

| | Today (old core, R: `shadow.rs`, `watch.rs`) | V2 |
|---|---|---|
| Where the card's copy lives | PC memory: the card reads it across the bus | **Card memory**, for every buffer the title's CPU does not read back (nearly all of them, M: Gate 0 CPU sampling) |
| How we find what the title wrote | The kernel's dirty bits per page (write watching), already in place | Same |
| When copies are made | Before **every submission**, for the ranges each draw is worked out to read | **Once per batch**: every dirty page of a buffer the card uses, with no work per draw |
| Who copies | The serial submit thread (most of its ~30 ms copy cost) | Worker threads and the copy queue, in parallel. The submit thread only waits on a fence |
| Card writes copied back to title memory | After every submission, for every range shaders may write | Only what the title's CPU really reads: frame tokens, query results, timestamps and the few readback buffers (water maps). Known list, checked at start-up |
| Finding changes on the card | Hash and compare passes | None |

So the mechanism is one we already have and know works (dirty pages, copies). What changes is where the copy
lives, who makes it and how often. Mapping card memory at the title's addresses (`VK_EXT_map_memory_placed`) is
**not** part of the design. Gate 1 found that it costs +4.1 ms in light views and reliably triggers a driver fault.
It can come back later as an optional improvement, after the PM decides.

Stays: the loader, the OS layer, the shader translator (now with card-efficiency work, section 5), the texture code,
the native Linux memory helper, and host D3D12 on vkd3d-proton.

Shape: a **new core crate beside the old one**, behind the same outward surface (~230 entry points), chosen at build
time. The old core stays unedited as the behaviour reference, apart from fixes the bench needs.

## 4. Budgets

| Limit | Budget |
|---|---|
| Submit thread | ≤ 5 ms worked per frame |
| Title waiting on us | ≤ 3 ms per frame |
| Card work of ours (copies, stitch, passes) | ≤ 3 ms per frame |
| Card frame, capture C (driving) replay | ≤ 31 ms |
| **Frame** | **< 33 ms in a heavy city drive** |

## 5. Work

### 5.1 Short studies (first; parallel; hard timebox)

Three lanes, **one agent each, all started together**. Every lane puts its GPU jobs through
`gamelab queue add --wait ...` and fences everything else with `scripts/heavy.sh`, so the lanes don't collide.
**Timebox: 4 hours of wall time per lane.** At the limit the lane stops and reports what it has, labelled. A lane
that cannot get its measurement working within its first hour stops and says why. Nobody builds tooling for a lane
beyond that hour. Each lane delivers one page in `/mnt/M.2/gta6/victory-lean/v2-studies/<lane>/REPORT.md` that
answers its question in its first line.

| Lane | Question | Method | Changes the plan how |
|---|---|---|---|
| **A. Resolution** | How much of the card's frame scales with resolution? | Live headless house runs, Series X profile against `--console series-s`, ≥ 2 runs each way, card clock per frame by view. Cheap: no code | Tells whether a lower scene resolution is a real fallback for the last ms, and how big |
| **B. Shader efficiency** | Do our translated shaders run far below this card's ability? | Top ~30 pipelines by card time on capture C (existing `--timing detailed`). For each: the driver's own statistics (registers, spills, occupancy) through Vulkan pipeline executable properties or Nsight, whichever works within the first hour | A clear "registers/occupancy wreck the top pipelines" opens a translator work item with a measured size. "Nothing stands out" closes the question |
| **C. Memory fit** | With the V2 memory design, do the GPU-read buffers fit in card memory beside what is there today? | Card memory used and budget in a live headless run (house) and on capture C. Sum the GPU-read buffers by kind (sizes from Gate 0), minus the copies V2 no longer keeps. City share inferred from capture C | Decides whether the 3.6-3.8 ms of cached-buffer moves is reachable, wholly or in part (and which buffers get priority) |

The PM reads the three reports together. No lane result starts work on its own (rule 1).

### 5.2 Phase 2: the new core (starts with the studies; does not wait for them)

Milestones are functional: **boots → first frame → menus → drives the city → equal output on captured frames**.

- **Speed check at "drives the city":** one measured desk drive reporting all three limits and the frame. No tuning.
  It exists so we know before the long tail whether the limits are moving as section 2 says. A limit far off its
  section 2 figure goes to the PM.
- Judged against the old core on the bench (comparison only: `phase2-digest.md` section 3) and by live headless runs.
  Bench cap: more than half a day of capture or player work for the new core, and it stops in favour of live runs.
- Stability baseline to match: old core ~7 % card losses in headless house runs (M, 2 in 27).

### 5.3 Card work (beside Phase 2)

- The **narrower 64-to-32 split** in the six compute shaders the Gate 0 addendum names: barriers only where the two
  halves exchange data. Correctness first: a shader that changes the picture is a failure, whatever it saves.
- Anything study lanes B and C size and the PM approves.
- Measured on the capture C replay: per-pipeline time before and after, frame card time, ≥ 3 runs each way.

### 5.4 Acceptance

At least three PM drives each way, same route, against the best build of the day. The PM judges the picture by eye.
The new core becomes the best build only by the PM's word.

## 6. Rules for every session and agent

1. **No work item without a measured ceiling.** "Saves N ms" names the limit and says what the frame does when that
   limit reaches zero.
2. **Judge at the frame.** Report the frame, all three limits and the noise floor. A result inside the noise is "no
   measurable change".
3. **Measured, inferred, read from code: always labelled.** An inference never goes to the PM as a result.
4. **Old core frozen** apart from fixes the bench needs. No switch tuning, no single-limit cuts on it.
5. **Not doing:** a direct Vulkan backend, async compute or queue mapping for speed, barrier tweaks, hand-written
   shaders, per-switch tuning runs, mapping card memory at title addresses (until the PM says otherwise), ray tracing.
6. **Timebox and name the fallback.** Tooling and studies are means. Any of it past its box stops and reports.
7. **A checkpoint result goes to the PM before anything builds on it.**
8. Hard rules unchanged (`CLAUDE.md`): no game data off the machine, every GPU job through the gamelab queue, every
   heavy job fenced, the PM drives and judges the picture, headless results are not drive results.

## 7. What changed from V1

| V1 | V2 | Why |
|---|---|---|
| One copy of memory at the title's addresses | Card-resident copies, page-tracked, made in parallel | Gate 1 failed placement (speed, driver fault) |
| Speed judged only at the end | Plus one speed check at "drives the city" | Don't learn the outcome at the end |
| Card work = remove our passes | Plus the translator's split, residency, and studies B and C | The card is the limit that decides the goal (Gate 0) |
| Frame < 33, aim for the low 20s | Frame < 33 | The low 20s are not in reach of any measured part |
| Ray tracing: open | Out | PM, 2026-11-29 |
| Gates 0 and 1, Phase 1 | Done (with limits) | Reports below |

## 8. Evidence

- Gate 0: `/mnt/M.2/gta6/victory-lean/p0/GATE0-REPORT.md`, `GATE0-ADDENDUM.md` (translator costs, split shaders).
- Gate 1: `/mnt/M.2/gta6/victory-lean/gate1/GATE1-REPORT.md`.
- Phase 1 and everything a new-core agent needs: `docs/phase2-digest.md`.
- Research of 2026-11-28: `/mnt/M.2/gta6/rewrite-research/research-2026-11-28.json`, `verify-2026-11-28.json`.
