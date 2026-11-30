# Rewrite plan: a new graphics core for our VIctory line

Owner: the PM. This plan sets goals, gates and rules. It leaves design and implementation detail to the sessions
that do the work. A session may change *how*; only the PM changes *what* and the gates.

## Mission

Take the game from today's 40-60 ms frames (city, best build) to **under 33 ms, aiming for the low 20s**, by
replacing the design assumptions that inflate every limit of the frame. Not by tuning the current design.

Mode: Series X profile, 1440p output, 1080p scene (today's best-build mode). 4K output is a later check, not the
target.

## Why incremental work stopped paying (the one fact every session must know)

The frame waits on three limits that sit within a few ms of each other, each about 45 ms in a city drive:

| Limit | Today | Inflated by our layer through |
|---|---|---|
| Our serial submit thread | 46-52 ms | keeping two copies of memory in step (~30 ms), remaking constant descriptors (~10 ms) |
| The title's own threads | ~44 ms | ~21-25 ms spent waiting on a signal from us; its own code is ~15 ms |
| The graphics card | 44-46 ms | our extra passes, shaders waiting on buffers in PC memory, our sync points |

Cutting one limit lands the frame on the next. That is why cuts sized at 5-15 ms showed 0-1 ms in eight sessions.
**A gain only appears when all three come down together.** Every piece of work in this plan is judged against that.

## Target design (goals, not a specification)

1. **One copy of memory for what the card reads.** No mirrors kept in step on a serial thread. Memory the card reads
   lives in card memory, memory the title's CPU reads lives in PC memory, and address translation where the title
   remaps.
2. **Descriptors and constants are data.** No host objects remade per list or per draw. Persistent tables, offsets
   the shaders read.
3. **The submit thread only orders and submits.** Per-queue order, gates, state stitch between lists, submit, signal.
4. **Short pipeline.** The title's signals come back within about one card frame, so the title stops waiting on us.
5. **No card work of ours that exists only to find changes** (compare and hash passes), and no new sync points.

Stays: the loader, the OS layer, the shader translator, texture code, the native Linux memory helper, host D3D12 on
vkd3d-proton (a measured benchmark gave no reason to move to Vulkan directly).

Shape: a **new core crate beside the old one**, behind the same outward surface, chosen at build time. The old core
stays unedited as the behaviour reference. The new crate keeps a clean history (no title data), so it can be pushed
to our private origin.

## Budgets (what "done" means for each limit)

| Limit | Budget |
|---|---|
| Submit thread | ≤ 5 ms worked per frame |
| Title waiting on us | ≤ 3 ms per frame |
| Our layer's total CPU | ≤ 150 ms per frame summed over threads (today ~590 ms for the whole process) |
| Card work of ours | ≤ 3 ms per frame |
| Frame | < 33 ms in a heavy city drive; aim for the low 20s |

Gate 0 may move these numbers. Nothing else does.

## Phases and gates

### Gate 0: measure the ceiling (first; tonight's session)
Rig the current best build so our layer costs nothing on each limit (a wrong picture is allowed), and time what
remains:
- **Title:** release the signal the title spins on right away. Result: the title's frame time with no waiting on us.
- **Card:** replay a heavy city frame captured from the best build, with every pass of ours removed, all buffers in
  card memory and one submission. Result: the card's floor for that frame.
- **Submit:** the ordered minimum (known, about 5 ms; confirm).

Decision (PM):
- Title and card ceilings both **≤ 25 ms**: go. The prize is real and measured.
- Card ceiling **25-33 ms**: go, with the target held at under 33 ms. A card study runs alongside.
- Either ceiling **> 33 ms**: stop. No rewrite of ours reaches the goal. Re-plan around the card or the title's own
  work.

Status (2026-11-29): Gate 0 measured; card ceiling 32.0-32.2 ms (frame 1), 34.5-35.3 ms (driving frame). Report and
addendum in `/mnt/M.2/gta6/victory-lean/p0/` (`GATE0-REPORT.md`, `GATE0-ADDENDUM.md`). Addendum: our shader
translation's own additions cost the driving frame **~3.4 ms at most** (64-to-32 split 2.8, loop counters 0.6,
clamps and address lookups ~0), under the 5 ms needed to put a locked 30 while driving back in the goal. Ray tracing
would add ~25-30 ms (inferred from another fork's public figure, not this stack). Decision with the PM.

### Gate 1: the memory mechanism is safe
"One copy of memory" depends on placing card memory at the title's addresses. Measured so far: driver error lines in
20 of 22 placement runs, one machine freeze (cause not established), and no fair speed result on the current route.
- A same-build A/B with placement as the only change: at least two headless runs each way, parked city.
- A standalone reproduction of the driver error lines, with no game data and its own Wine prefix.

Pass: no driver errors traced to our placement, and no speed loss. Fail: the memory goal is redesigned around another
mechanism *before* phase 2 builds on it. The rest of the plan stands.

### Phase 1: the test bench (can start alongside Gate 0)
*Closed 2026-11-29 with limits: `docs/phase2-digest.md` section 3. The capture bench compares cores with each other; it
does not judge the picture, and Phase 2 is not to be spent on making captures work.*
The bench lets us judge a new core without guessing. Each item comes with its own pass condition.
- Recorder and replay working on the best-build source; the replay picture comparison fixed.
- A frozen parked-city state, launched from a fresh copy per run; a headless preset and a night queue for card jobs.
- **A title-side capture**: what the core reads (command streams, submission order, memory pages), so the old and new
  cores can be fed the same real frame with no game running.
- A capture comparison tool, and one test runner with a known-failure list.
- A fault tally for the old core on the same states (the card fault hits about 8% of headless runs on every build),
  so the new core's stability has a baseline.

### Phase 2: the new core
Built against the bench, old core as the reference. Milestones are **functional** (boots, first frame, menus, drives
the city, equal output on captured frames), not speed steps. Speed is judged at the end against the budgets. No
half-new core is tuned for speed.

### Phase 3: acceptance
At least three PM drives each side, same route, against the best build of the day. The PM judges the picture by eye.
The new core becomes the best build only by the PM's word.

## Rules for every session and agent

1. **No work item without a measured ceiling.** "This saves N ms" must say which limit, and what the frame does
   when that limit reaches zero. A claim that stops at one limit does not start work.
2. **Judge at the frame, not at the stage.** Report the frame, all three limits, and the noise floor. A result inside
   the noise is reported as "no measurable change", never as a gain.
3. **Measured or inferred, always labelled.** Inference never goes to the PM as a result, and never sizes work
   without a cheap measurement first.
4. **No switch tuning, no single-limit cuts on the old core.** The old core is frozen apart from fixes the bench
   needs.
5. **Not doing:** a direct Vulkan backend, async compute or queue-mapping work for speed, barrier tweaks, hand-written
   shaders, per-switch tuning runs. Each was measured at 0-2 ms.
6. **A gate result goes to the PM before anything builds on it.** A failed gate is reported plainly, with the
   numbers, and the plan stops at that gate until the PM decides.
7. **Hard rules unchanged:** no game data off the machine, one GPU job at a time, the PM drives and judges the
   picture, headless results are not drive results.

## Evidence base
Research reports and skeptic checks of 2026-11-28: `/mnt/M.2/gta6/rewrite-research/research-2026-11-28.json`,
`verify-2026-11-28.json`. Read them for numbers; do not re-derive them.
