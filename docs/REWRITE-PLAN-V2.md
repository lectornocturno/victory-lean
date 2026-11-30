# Rewrite plan V2: a new core, and the card work beside it

Owner: the PM. Written 2026-11-29 after Gate 0, Gate 1 and Phase 1; study results folded in the same evening. Replaces `REWRITE-PLAN.md` (kept as the record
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

Where those milliseconds come from, after the three studies (section 5.1):

| Source | Size | Status |
|---|---|---|
| In-place title buffers moved into card memory (heaps > 256 KB first) | ~3.6 ms on frame 1, about half that on the driving frame (I from M parts) | **In the plan.** Fits: ~1.2-1.6 GB of room in the city, enough for these (lane C) |
| Narrower 64-to-32 split in six compute shaders | 1-2 ms of the 2.8 ms measured (I) | **In the plan.** Correctness design work, known shaders (Gate 0 addendum) |
| Mesh outputs written as computed (fewer registers) | ≤ 0.5 ms (M+I, lane B) | Later, if at all. Shader quality is not the card's problem: it does useful work ~16 % of the time and mostly waits on PC memory |
| Copied 4-8 MiB windows into card memory | unmeasured, ~1.0-1.3 GB | Does not fit unless textures give up room. Not planned |
| Lower scene resolution | 1080p→900p ≤ 1-3 ms (I, lane A) | A small margin at most, not a fallback. Only by PM decision |

**Expectation (I):** card ~33-34.5 ms on the heaviest driving frame, ~30-31 on the lighter city frame. So the likely
result is the low 30s in typical city play, with the heaviest driving moments at the line. Every risk points the
same way: the replays measure low, the per-frame page copies are not costed yet, and texture pressure in 12 GB can
take the buffers' room. **The 12 GB of card memory is the tightest constraint** (lane C): textures already fill the
card to their line in the city.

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
| Where the card's copy lives | Committed buffers: card memory already. Loose title memory (in-place heaps, copied windows): PC memory, read across the bus | **Card memory** for the in-place buffers, in the priority order of 5.3, as far as the 12 GB allows (lane C). The copied windows stay in PC memory. Only memory the title's CPU does not read back (check 1 in 5.2) |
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
| Card frame, capture C (driving) replay | ≤ 33 ms (expected 33-34.5, section 2: this is the tightest budget) |
| **Frame** | **< 33 ms in a heavy city drive** |

## 5. Work

### 5.1 Short studies (DONE 2026-11-29)

Three lanes ran in parallel, one agent each, 4 hours each. Reports: `/mnt/M.2/gta6/victory-lean/v2-studies/<lane>/REPORT.md`.

| Lane | Answer | Consequence |
|---|---|---|
| **A. Resolution** | Series S (56 % fewer scene pixels, plus lighter shadows, textures and ~8 % fewer draws) saved the card 1.4 ms in light house views and 5.6 ms in heavy ones (M). Resolution alone: less (I) | Resolution is a small margin, not a fallback |
| **B. Shader efficiency** | Our mesh shaders use 2.6x the console's registers, compute 1.5x (M), but a 20 % register cut changed the frame by nothing (M). At most 0.5-2 ms (I). The card issues instructions ~16 % of the time; it mostly waits on PC memory (M, card sampling of 11-28) | No translator work item. Memory placement is the card's lever |
| **C. Memory fit** | Fits in part: ~1.2-1.6 GB of ~3.0 GB wanted in the city (I). The in-place buffers carrying nearly all of the measured gain fit; the copied windows do not. V2 frees almost nothing on the card: the copies it drops are in PC memory (R/I) | Move in-place buffers in the priority order of 5.3; leave the copied windows in PC memory |

### 5.2 Phase 2: the new core (starts with the studies; does not wait for them)

Milestones are functional: **boots → first frame → menus → drives the city → equal output on captured frames**.

- **Speed check at "drives the city":** one measured desk drive reporting all three limits and the frame. No tuning.
  It exists so we know before the long tail whether the limits are moving as section 2 says. A limit far off its
  section 2 figure goes to the PM.
- Judged against the old core on the bench (comparison only: `phase2-digest.md` section 3) and by live headless runs.
  Bench cap: more than half a day of capture or player work for the new core, and it stops in favour of live runs.
- Stability baseline to match: old core ~7 % card losses in headless house runs (M, 2 in 27).
- **Two one-run checks before the memory move is relied on** (from lane C; checks, not studies):
  1. The title's CPU does not read the in-place title memory that moves to the card. Gate 0's CPU sampling covered
     only the committed buffers, never this memory. One sampled live run.
  2. Texture churn with the buffers in card memory: re-makes and memory let go per run, against today's (city today:
     114-179 k re-makes, 30-38 GB let go per run, M). If textures suffer, move fewer buffers.
- The per-frame cost of the page copies counts against the ≤ 3 ms budget for our card work: measure it at the speed
  check.

### 5.3 Card work (beside Phase 2)

- **Card residency, in this order** (lane C, gain per GB copied; city sizes from capture C):
  1. In-place buffers in heaps > 1 MB: ~1.07 GB, ~2.85-3.0 ms on frame 1 (I).
  2. In-place buffers in heaps 256 KB-1 MB: ~0.5 GB, ~0.75 ms (I).
  3. In-place buffers in heaps ≤ 256 KB: ~0.5-1.0 GB, unmeasured, as room allows.
  The 174 MB descriptor buffer goes back to PC memory (gains nothing on the card, M). The copied 4-8 MiB windows stay
  in PC memory.
- The **narrower 64-to-32 split** in the six compute shaders the Gate 0 addendum names: barriers only where the two
  halves exchange data, and less shared memory where possible (one of them is limited to 2 groups per SM by it).
  Correctness first: a shader that changes the picture is a failure, whatever it saves.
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
| — | Studies A-C done: no translator item, resolution only a margin, residency in a priority order | Section 5.1 |

## 8. Evidence

- Gate 0: `/mnt/M.2/gta6/victory-lean/p0/GATE0-REPORT.md`, `GATE0-ADDENDUM.md` (translator costs, split shaders).
- Gate 1: `/mnt/M.2/gta6/victory-lean/gate1/GATE1-REPORT.md`.
- V2 studies: `/mnt/M.2/gta6/victory-lean/v2-studies/{A-resolution,B-shader-efficiency,C-memory-fit}/REPORT.md`.
- Phase 1 and everything a new-core agent needs: `docs/phase2-digest.md`.
- Research of 2026-11-28: `/mnt/M.2/gta6/rewrite-research/research-2026-11-28.json`, `verify-2026-11-28.json`.
