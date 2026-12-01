# Phase 2 implementation plan: the new core

Owner: the PM. Approved 2026-11-29. Goals, budgets and rules are in `REWRITE-PLAN-V2.md`; facts in
`phase2-digest.md`. Each session below is started from its row here.

## Context

Gate 0, Gate 1, Phase 1 and the three V2 studies are done. `docs/REWRITE-PLAN-V2.md` sets the goal: **frame under
33 ms in a heavy city drive**. Today's core (`crates/victory-gpu`, 91k lines) cannot get there by tuning: one serial
thread (`victory-submit`) does all memory, descriptor and constant work for every submission, and a landing thread
copies every shader write back before the title hears anything. This plan builds the replacement, in sessions small
enough to finish, ordered so that nothing is built on an unproven mechanism.

The plan was checked against the code by four read-only passes (outward surface, frame flow, tooling, and an
adversarial design review). Their corrections are folded in.

## 1. The mandate (reads first in every session)

The goal comes before the plan. A session that meets its exit criteria by weakening the design has failed.

1. **Design invariants, counted from the first build.** The new core prints one **budget line** per second, and
   these counters must read as stated at every exit:
   - host objects or descriptors made per draw: **0**
   - CPU steps deferred from a draw to submission: **0**
   - work on the submit thread other than order, gates, stitch, send: **0 ms**
   - card passes that only find changes (hash, compare): **0**
   - copy-back of shader writes outside the readback list: **0 bytes**
   - sync points added (waits on the card inside a frame): **0**
2. **Budgets** (V2 section 4) appear on the same line: submit thread worked ms, title waited ms *beyond card
   completion*, our card-work ms, page-copy MB and ms, heap-sync slots and ms. A phase reports them on whatever
   content it can run, even before they can be judged at the frame.
3. **No old-core mechanism comes back without the PM.** If a session can only make something work by per-draw
   tracking, a mirror refresh on the submit thread, or copy-back-all, it stops and reports.
4. **Shortcut ledger.** Every shortcut is marked `shortcut:` in code and listed in `docs/phase2-ledger.md` with the
   session that removes it. Phase 2 is not done while the ledger has entries.
5. **Speed is judged at the frame**, at two fixed points (after first frame at the house; at "drives the city").
   Between them nobody tunes, and nobody reports a stage timing as a gain.
6. V2's rules and `CLAUDE.md` apply in full: runs through the gamelab queue, heavy jobs fenced, runner agent for
   builds and runs, no game data off the machine.

## 2. The design in one page

Decided now (from the code review); items marked **[proof]** are settled by session 2.1 before anything depends on them.

- **Crate:** `crates/victory-gpu2`, selected by features on `victory-hle` (`core-old` default, `core-new`) through a
  facade module (`victory-hle` names ~55 `victory_gpu::` items; they become `crate::gpu::`). Reusable modules are
  **forked by copy** and cut free; the old crate cannot be used as a library (its `host()` singleton creates the
  device). The old core stays frozen. Only the pure capture reader and schema (`tcapture/read.rs`, `schema.rs`) move
  to a small shared crate so the player can drive either core through a ~10-function **bench surface**.
- **Line:** five title queues onto one host queue. The submit thread does only order, gates, stitch, send. Gates:
  list translated, fence, memory value, heap synced, and **the dirty harvest as the last gate** (after value and
  fence gates, or a released list can read memory the title wrote in response).
- **Landing:** after the host fence, in order: the readback list, bottom-of-pipe values as CPU stores, fence sets.
  Nothing else. Query results don't exist on this title (stub).
- **Memory:** a card-resident mirror keyed by title address, **bound once and never rebound** on title remaps (a
  remap marks pages dirty; aliases of one physical page are separate tiles; dirtiness tracked physically as
  `watch.rs` does today). Dirty pages are harvested once per batch by workers into an upload ring; a sync list copies
  them up before the batch on the same queue. Title buffer copies run card-side, mirror to mirror, at list position.
  Pages the card writes (under a UAV view, a copy destination, or a storing shader's root view) keep a "last sent"
  copy so only changed byte runs go up. Mirror shape **[proof]**: reserved buffer with tiles, or committed regions.
- **Descriptors:** the old record encoding and title slot order stay (the title copies records as bytes; shaders
  index heaps directly). Slots change at `Create*View`/`CopyDescriptors` and through a dirty-page diff worker the
  submission gates on. No dynamic slots, no per-draw tables.
- **Constants [proof]:** constant buffers become **raw views at the title's own slot** read with raw loads (console
  constants sit on 16 bytes, which raw views accept; the 256-byte rule only binds CBVs). Root CBVs become root SRVs.
  ~150-300 translator lines; precedent exists (`raw_twin`, `constant_at`). The risk is card time, so it is measured
  on the capture C replay first. Fallbacks, PM only: (1) **off-spec CBVs**: on this stack, ordinary constant-buffer
  views at 16-byte offsets read correctly although D3D12 forbids them (2.1, M). That would make T2 unnecessary, but
  it can break silently with a driver or vkd3d-proton update. Held in reserve, used only if T2 costs card time and the
  PM agrees. (2) Parallel fills at the gate.
  **Decided (PM, 2026-11-29, after T2 cost 1.7 ms and changed capture C's picture): off-spec CBVs where a probe at
  device creation shows the running stack reads them right; T2's raw views otherwise** (digest sections 0 and 16).
- **Textures:** state follows the title's own barriers plus a stitch at submission; uploads are triggered by dirty
  pages of live texture memory, not by draws walking tables. Card memory used by textures must not exceed the old
  core's on the same run.
- **Kept card work:** indirect argument clamps (safety, ~1 ms), the ambient stand-in (ray tracing is off), twins,
  cast, water readback, compose. **Dropped:** hash/compare passes, dispatches standing for CPU writes, card steps.

## 3. Sessions

Each row is one session unless marked. Rows marked **∥** can run at the same time in separate worktrees; session 2.0
lays down the module skeleton and internal interfaces so they don't collide. Paths: `G/` = `crates/victory-gpu/src/`,
`S/` = `crates/victory-shader/src/`, `N/` = `crates/victory-gpu2/src/`.

### Wave A: foundations and proofs (start together)

| # | Scope | Exit criteria | Read / reuse |
|---|---|---|---|
| **2.0 Scaffold** | New crate with every vtable slot filled by a naming stub (fork `object`, `device`, `dxgi`, `console`, `native`, `clock`, `cores`, `sampler`, `primitive`, `tdr`, `root`, `signature`, `query`, `frame`). Feature switch + facade in `victory-hle`. Budget line and invariant counters. Shared crate for capture reader/schema; bench surface defined. Module skeleton + internal interfaces for 2.3-2.9. Call census from capture `house8`: methods by frequency, and what the list resubmitted without re-recording contains. `docs/phase2-ledger.md`. | Both cores build. Old-core bench (`scripts/p1/tbench.sh` on `house8`) unchanged against last good. New-core build reaches device creation in a headless house run and names its first missing calls. Census written to the digest. | `G/lib.rs`, `G/object.rs`, `G/tcapture/schema.rs`, `G/tcapture/read.rs`, `crates/victory-hle/src/lib.rs`, `modules/d3d12x.rs`, `apps/victory/src/tplay/play.rs` |
| **2.1 Mechanism proofs ∥** | A no-game-data harness on the real stack (Wine + card, `scripts/p2/selftest.sh` modelled on `scripts/p1/tplay.sh`), built from the shader crate's host harness and hand-built `NativeProgram`s. Proves, each with pass/fail and the kernel log: (a) reserved buffer with tile binds under a bind-churn soak vs committed regions; (b) raw-view constants at 16-byte offsets, and a CBV at +16 for the record; (c) buffer views off their element (raw not on 16, structured not on stride); (d) card-side buffer copies in order. The harness stays as the new core's test bed. **Timebox: one session; an unproven item takes its named fallback.** | A written decision for the mirror shape and for constants, in the digest. Driver lines 0 for the chosen mirror under the soak. | `S/emit/host.rs`, `S/emit/size_tests.rs`, `S/emit/waterfall_tests.rs`, `G/inplace.rs`, `G/descriptor/host.rs:1146-1161, 2922-2955` |
| **2.2 Old-core censuses ∥** | Diag-only counters on the old core (no behaviour change; the one exemption to "frozen"): dirty pages and write-watch resets per submission and per frame; remapped pages inside buffer extents; pages both CPU- and card-written; value-write addresses inside card-read buffers; a **read trap** (pages the card wrote made no-access to the title, faults logged) for the readback list. House headless ≥ 2 runs + one PM desk city run. This also performs V2's check 1. **Timebox: one session.** | Numbers in the digest. Go/no-go on "shader writes stay on the card": the readback list is short and known, or the PM hears otherwise. Expected page-copy MB per frame stated. | `G/watch.rs:83` (`written_since`), `G/shadow.rs`, `G/queue.rs:618-655`, `G/safecopy.rs`, `p0/scripts/g0ibs.py` |
| **T1 Narrow split ∥** (translator lane, 1-2 sessions, any time) | Barriers only where the two halves of a split wave exchange data; less shared memory in the six compute shaders the Gate 0 addendum names. | Capture C replay: picture unchanged against base, card ms over ≥ 3 runs each way. Target 1-2 ms. | `S/emit/`, `p0/GATE0-ADDENDUM.md`, `p0/replay.sh` |

**After Wave A** the lead session records the two decisions in the digest. The PM is asked only if a mechanism has
no passing option or the read trap finds wide CPU reads of card-written memory.

### Wave B: to the first frame

| # | Scope | Exit criteria | Read / reuse |
|---|---|---|---|
| **2.3 Line, landing, present** (after 2.0; ∥ with 2.1/2.2) | Queues, allocators and lists as recorders only, `ExecuteCommandLists`, the line with gates, value waits and list cuts, frame tokens, fences, landing thread, `PresentX`, compose, frame pacing. Lists execute nothing yet. | The title boots and presents black for 60 s headless with no stuck wait. Submit thread < 1 ms per frame on the budget line. | `G/queue/behind.rs`, `G/queue.rs`, `G/fence.rs`, `G/list.rs:285-342, 1930-2085`, `G/list/thin.rs`, `G/compose.rs`, `G/frame.rs` |
| **T2 Constants as raw ∥** (translator lane; after 2.1 says yes) | Kind-13 loads become raw loads at the four sites; root CBVs as root SRVs; cache version bump; root-signature builder. Measured on the old-core capture C replay through a retranslation. | Picture unchanged; card delta over ≥ 3 runs each way reported. If it costs more than 1 ms of card time, to the PM before 2.7 builds on it. | `S/emit/lower.rs:2818, 6183-6220, 6650, 7120, 7187-7212, 11589`, `G/pipeline/host.rs:505-520` |
| **2.4 Memory spine** (after 2.1, 2.2) | `title_memory_*` notifications (14 functions, same guard types), address directory (lock-free lookups), the mirror, physical dirty tracking with aliases, harvest as the last gate, upload ring + sync list, "last sent" diff for card-written pages, card-side buffer copies, upload arenas, readback list. | Harness tests pass: alias, remap, mixed page, copy order, value write seen by a later list. Page-copy MB and ms on the budget line. | `G/watch.rs`, `G/native.rs`, `G/inplace.rs` + `inplace/`, `G/upload.rs`, `G/host/place.rs`, `G/safecopy.rs`, `crates/victory-hle/src/modules/xmem.rs` |
| **2.5 Resources and textures** (after 2.4; ∥ with 2.6) | Fork formats, footprints, detile and staging (`resource.rs:1-900`, ~55 % of `texture.rs`). Heaps and placed/committed resources. Host-texture making and room policy. State model from the title's barriers + stitch. Upload trigger by dirty page. Depth/colour twins. | Harness: a title-filled texture sampled; a render target round trip. Texture card memory ≤ the old core's on the same house run once 2.9 can measure it (ledger entry until then). | `G/resource.rs`, `G/texture.rs`, `G/texture/ahead.rs`, `G/list.rs:803-812, 2045-2063`, `G/residency.rs` |
| **2.6 Descriptor heaps** (after 2.4; ∥ with 2.5) | Records as data in title slot order, view creation, diff worker and its gate, strides table, objects kept alive per slot, off-element views per 2.1's result. | 14 k byte-copied slots per frame synced in < 1 ms, off the submit thread. Dynamic slots: none exist. | `G/descriptor.rs:146, 391-586, 958-1048`, `G/descriptor/host.rs`, `G/descriptor/viewcache.rs` |
| **2.7 Pipelines** (small: roll into 2.6 or 2.8) | Fork `pipeline/*` and `shader_cache.rs` (~90 % kept), `TablePlan` moved along, root signatures per T2, test-only constructor from a `NativeProgram`. | The pipelines of capture `house8` create; the library reloads. | `G/pipeline.rs`, `G/pipeline/{host,make,library,known}.rs`, `G/shader_cache.rs`, `G/draw.rs:30-112` |
| **2.8 Lists and first frame** | Translation workers onto host lists: draw state, pipeline, root constants, table base slots, vertex/index views into the mirror, barriers, rectangle lists, the resubmitted list, value-wait cuts; bench hooks. | **First frame.** `house8` plays two presents on the new core, compared against the old core's play (`tbench`). Live headless house boot shows the title's first frame. All invariants at their stated values. | `G/list/thin.rs`, `G/draw.rs:1270-1640, 3085-3351, 3419-3600`, `G/primitive.rs`, `scripts/p1/tplay.sh`, `tbench.sh` |
| **Speed check 1** (end of 2.8) | Budget line on ≥ 2 headless house runs, beside the old core's. | All limits reported to the PM. A limit far from its V2 figure stops Wave C until the PM decides. | `gate1/ab.py`, `p0/scripts/g0parse.py` |
| **2.8f What paces the frame** (added 2026-11-30 after speed check 1, digest 26; before Wave C) | The new core's house frame is ~15 % slower than the old core's while the card is busy ~30 % and the budget line's limits read met: find where the frame's time goes. Offline from speed check 1's runs first; measurement added only where the logs cannot answer. Cap: one session, at most two card runs. | The pacer named with a measured number (or, at the cap, what was ruled out). A fix only if it is the design's own and small, confirmed by the second run; anything larger goes to the PM. Any counter added stays on the budget line, so the line sees the frame. | Digest 26, `sc1/` runs and `sc1.py`, the budget line, digest 21-25 |
|  | **Done 2026-11-30 (digest 27):** the pacer is the harvest worker, 99 % loaded (~55 ms of work a frame); the title waits ~23 ms a frame in `PresentX` behind it. It explains the whole gap to the old core and the whole distance to 33 ms (title's own frame ~31 ms). Removing it changes the worker's design (parallel harvest stages): to the PM. | | |
| **2.8g Parallel harvest** (added 2026-11-30 after 2.8f, the PM's decision; before Wave C) | The harvest worker paces the frame (digest 27): ~55 ms of work a frame on one thread. Move its work onto helper threads where the work allows (the plan's "harvested by workers"): the subscribers beside step 4, step 4's tiles on lanes, the readback stage's scheduling. A thread-count setting where 1 is today's code. Offline first (forced-tile count, a Wine microbenchmark of the OS calls). Budget: about 4 game runs. | `harvest_busy_ms` well under the frame (target <= ~25 ms) and `present_wait_ms` near 0 at the house with speed check 1's configuration, exact as today (tests, harness proofs spine / house / heaps / textures, a fresh review before the first game run). Frame p50/p90 reported against 2.8f and the old core, with no promise of a frame number. | Digest 25-27, `memory/mod.rs` `worker`, `memory/harvest.rs`, `descriptor/pool.rs`, `budget.rs`, `held.rs` |
|  | **Stopped 2026-11-30 (digest 28), on branch `parallel-harvest` (not merged, the PM's call):** helpers built (`VICTORY_HARVEST_THREADS`, default 1). Two threads (subscribers and readback list beside the worker): fps 19.8 vs 18.1, p50 47.8 vs 52.7 ms on the same build; the worker stays at ~92 % (busy ~47 ms), held by waits for the card lock (shared with the landing, which the frame waits on) and the physical lock, and by steps 1-2 (OS calls that do not parallelise under Wine). Lanes in step 4 made things worse. Exit not met (busy ~47 vs <= ~25). New: a bimodal frame-time tail in every 2.8g run, default path included, not in 2.8f's build run alongside (control): to be fixed before any merge. Next: the landing's work out from under the card lock (PM). | | |
| **2.8h Card lock** (added 2026-11-30 after 2.8g, the PM's decision; plan `docs/2.8h-card-lock-plan.md`) | The frame waits on the card lock: the landing holds it ~20 ms a frame on the frame's path, the worker waits ~8 ms for it, every title fault takes it; and 2.8g's branch has a frame-time tail. Fix the tail on the default path; small fixes at one lock first (title faults past the lock, the landing once a tile), the sharded lock only if a run shows they are not enough; everything behind settings, the default unchanged. Budget: about 4 game runs. | No tail on the default path; the worker no longer waits on the card lock (load well under 1, `present_wait_ms` near 0), exact as today (native tests, a stress test of landing, harvest and title at once, harness proofs, a fresh review before the first run of new code). Frame reported. | Digest 27-29, `memory/held.rs`, `memory/harvest.rs`, `harvest/seal.rs`, `harvest/stress.rs`, `directory.rs` |
| **2.8i Sharded card lock** (added 2026-11-30 after 2.8h, the PM's decision; brief `docs/2.8i-sharded-card-lock-brief.md`) | The worker waits 12.5 ms a frame for the card lock behind the landing and paces the frame (R2: 21.9 fps, p50 44 ms). Split the lock into shards (S) behind `VICTORY_CARD_SHARDS`, the default unchanged. Budget: about 2 game runs. | Worker card waits under 3 ms, exact as today (trace at N = 1, stress at N in {1, 4, 64}, review, proofs). Frame reported. **Done, bar not met:** S is exact and safe; R3 23.0 fps, p50 42.5 ms; card waits 7.7 ms, on the landing's own tiles (digest 30). Merged with S on by default (`VICTORY_CARD_SHARDS` 16 unless set; `1`: one lock), the PM's decision. Next lever: the harvest skipping a busy tile, or the landing's work under the tile's lock (the PM's call). | Digest 30, `harvest/cards.rs`, `memory/harvest.rs`, `harvest/seal.rs`, `harvest/stress.rs`, `memory/held.rs` |
|  | **Stopped 2026-11-30 (digest 29), on branch `parallel-harvest` (not merged, the PM's call):** the tail fixed on the default path (it was 2.8g's timed lock path; R1c: lag-1 +0.12, p90 68 ms, as 2.8f). Small fixes (`VICTORY_CARD_LOCK=1`) with 2 harvest threads: fps 21.9, p50 44.0, p90 59.0 ms (g5: 19.8 / 47.8 / 84.2), the landing 14 ms a frame (from 28), no tail. Exit not met: the worker's card waits grew to 12.5 ms and it paces again (load 0.99, `present_wait_ms` 21). Next by the plan: the sharded card lock (S), PM's call (run budget used). **PM 2026-11-30: merged to main with the small fixes and 2 harvest threads as the default (`VICTORY_CARD_LOCK=0` / `VICTORY_HARVEST_THREADS=1`: the old path); S in a new session on `parallel-harvest` (brief: `docs/2.8i-sharded-card-lock-brief.md`).** | | |
| **2.8k Fewer harvests (reuse) and one physical take (P)** (added 2026-11-30 after the 2.8j census and design, the PM's go; design `docs/2.8j-fewer-harvests-design.md`) | The worker runs 27 harvests a frame and paces it; the census found up to 91 % of them need no new harvest, and 4.2 ms of physical-lock waits at step 4's sealed check. Build P (`VICTORY_SEALED_ONCE=1`), then reuse (`VICTORY_HARVEST_REUSE=1`, `VICTORY_REUSE_RB=send\|idle`), each behind its setting with today's path when unset. Budget: at most 3 game runs. | Exact (trace, native cases, line and harvest stress, mutations, one fresh review) and the frame reported. **Done, no frame gain:** both exact and safe (`reuse_uncovered` 0). R1 (P): tile waits 4.2 -> 0.3 ms, p50 42.6 (no change). R2 (P + reuse): harvests 27 -> 12 a frame but p50 59 ms with a long/short alternation: the landing doubled (35 ms a frame) and paces (digest 31). **PM 2026-12-01: P merged to main, on by default (`VICTORY_SEALED_ONCE=0`: off); reuse stays on `fewer-harvests`; ticks + reuse (T0/T1: the landing no longer grows, but reuse alternates frames) kept on `ticks-memory-direction` as the alternate.** Next lever by the numbers: the landing's work under the tile's lock (lever "a"); for reuse, its pacing. | Digest 31, `line/order.rs`, `line/order/stress.rs`, `memory/mod.rs`, `memory/physical.rs`, `memory/harvest.rs`, `line/fence.rs` |
| **2.8l Close out 2.8: the house frame** (added 2026-12-01, overnight, unattended; branch `close-28`) | The harvest worker paces the frame and waits behind the landing; reuse alternates frames. Make the frame as low and steady as the design allows, every lever behind a setting, exact, reviewed. | **Done:** the slim landing (`VICTORY_LAND_SLIM`: word-wise diff, one guarded store call a block, byte-identical) and the pre-open (`VICTORY_LAND_OPEN`: guarded pages opened before the take): p50 35.3-36.6 ms (7 runs) against main 38.8-42.9 the same night, p90 ~45 against 51-56, p99 55-59 against 65-75, no alternation; the worker waits ~1 ms behind landings (was 7-9); present_wait ~9 ms: the worker still paces on its own serial work. Not merged (on `close-28` / own branches, off): step-4 defer, reuse take-by-epoch (reuse alternates in present delivery), ticks (slower; exactness holes), hot pages, protect batching, watch skip, watch merge. **PM 2026-12-01: merged to main after speed check 1a, slim landing and pre-open on by default.** | Digest 32, `memory/harvest/slim.rs`, `memory/safe.rs`, `memory/harvest.rs`, `src/ftrace.rs` |
| **Speed check 1a** (2026-12-01, after 2.8l; gate for its merge) | Speed check 1 rerun unchanged (4 alternated headless house runs, the same old-core binary as control). | **Done:** new core p50 35.7 / p99 53-56 against the old core's 43-46 / 94-97 (speed check 1: 52 / 100 against 45 / 99-125); submit thread and title-waited met; our card work 5.25 ms against 3 (not met); card busy ~33 %: still paced on the PC side by the harvest worker. Merged 2.8l. | Digest 33, `sc1/sc1.py`, `sc1/sc1r.jsonl` |
| **2.8 closed** (2026-12-01, the PM's decision after the review of digest 34) | Whether to keep tuning at the house: three read-only investigations, no runs. | **Closed; tuning stops until speed check 2.** The house cannot show the goal (the title's frame clock is 33.3 ms in these runs; p50 35.7 leaves ~2.4 ms to see), it runs without texture views, indirect draws, the compute chain and several readbacks, and no remaining lever is both measured and small (reuse: 0-2 ms a frame; the rest are estimates of 1-2 sessions or a redesign). Levers carried to speed check 2 / 2.12: see "Carried into Wave C". | Digest 34 |

Bench cap as in V2: more than half a day making the capture play on the new core, and the session judges by live
headless runs instead.

### Carried into 2.8 (collected 2026-11-29 from sessions 2.0-2.5, T2 and the blind-spot fix; each item names its source)

2.8 reads this list in full and says in its digest section what it did with each item. Check digest sections 8-18 and
the ledger for detail; 2.6 and 2.7 may add to it.

**Wiring 2.8 owns (ledger rows):** `card::init` at host device creation; at send, `take_harvest` and execute its card
work before the piece; `card_writes` at translation (UAVs, copy destinations, storing root views); the texture state
model (`N/texture/state.rs`) wired into lists and the stitch; harvests taken by the line (2.4, 2.5).

**The readback protocol (digest 17; the module cannot enforce it, so add checks that catch a violation):**
1. Per range a list writes: `card_writes`; if `must_read_back`, `readback::written` (split per region), and
   `card.record_readback(list, idx)` at the end of the list. `CopyRoute::Card(idx)` comes with its entry recorded.
2. Takes and sends on one thread, in the same order; keep the take's `through` with the batch.
3. Landing, after the host fence, in send order: `memory::landed(epoch)` first, then `readback::land(idx, through)` per
   entry in recording order.
4. `readback::release(idx)` only after the last batch that used the entry has landed (count submissions per entry; the
   title resets lists right after submitting). Two submissions of one list in flight must not share staging (ledger).
5. A copy-back never overwrites a title store made meanwhile (the undo log's rule: the title wins). Confirm it in the game.

**Rules from earlier sessions:**
- Constants (section 0, 16): off-spec CBVs at the title address, size `constants::view_size`, root CBVs at the title
  address; anything of ours that reads a title CBV goes through the heap (DXBC tables at +16 read wrong).
- Views not on their element (2.1): 8- or 16-byte reads through a view not on 16 bytes read wrong. Never hand a shader
  such a view; use 2.6's chosen way out.
- Card-side copies: barriers in both directions (2.1; the stack can't catch a missing copy → read barrier).
- Title copies into memory no mirrored buffer covers stay CPU copies (2.2); `CopyRoute` decides.
- The harvest is the last gate, after value and fence gates (plan section 2).
- The resubmitted list (2.0, section 8): one list is submitted every frame and never reset; its contents are unknown
  (recorded before any capture). The old core ran it empty from the second time; the new core keeps recordings, so it
  must translate and re-arm its value writes every time. Find out what it contains (a capture from the first frame).
- Rectangle-list vertices are expanded on the CPU from title memory: wrong if the card wrote them. Detect and refuse loudly.
- Translation threads: the old core's eight-thread race is not established (digest 6). Make the count a setting; the
  bench plays use one.
- Pipelines (2.7): take `pipeline::hold(this)` at record time, not the address afterwards (the title may release a
  pipeline once its list is recorded). `pipeline::info` waits only on translation workers, never the submit thread.
- Texture views (2.6, digest 19; folded in from the planned 2.6b): texture slots are null views until a policy is
  chosen (`VICTORY_TEXTURE_VIEWS=1` turns them on). A first frame needs them. Recommended: a slot does not keep its host
  texture alive; textures live under a card budget like the old core's room line and go when idle, and an evicted
  texture's slot goes null until it is made again. Exit: texture card memory at or below the old core's on the same
  house run (old core ~7.6 GB at the house, study C), right textures in the slots.

**Measure at speed check 1 (do not tune before it; mandate item 5):**
- `readback MB per frame` on the budget line, as a budget, replacing the copy-back counter (which now reads 0 by
  definition). Estimate ~19 MB at the house; whole written ranges are copied, so sparse large UAVs cost full size.
- Sync copy count (exact byte runs give more, smaller copies).
- Texture card memory against the old core on the same house run: 3.6 GB made at creation vs ~1.7 GB made at first use
  (2.5). Card memory is the tightest constraint (~1.2-1.6 GB of room for buffers, study C).
- Submit thread: 1.3 ms a frame in 2.5 against < 1 ms (present copy, harvest asks).
- Harvests a frame: the line asks ~245 a frame in the house (2.6); the plan assumed about one per batch. Every
  per-harvest cost multiplies (descriptor sync, texture tracking: issue #7). Cut the rate in 2.8; the heaps proof's
  speed cases are its check.
- The landing blocked by the `UPLOADS` lock while textures detile (2.5); the serial harvest worker; guard re-arming
  faults on title threads per batch (2.4); a loud warning if constants fell back to raw (budget line).

**Process:** a fresh-eyes review before the first game run and before closing (every session so far had bugs only the
review found, and tests that could not fail); bench cap half a day, then judge by live headless runs.

### Wave C: to the city

**Superseded 2026-12-01 by `docs/WAVE-C-PLAN.md`** (the PM's decision after 2.9a, digest 35). Kept below as the record; no session starts from these rows.

| # | Scope | Exit criteria | Read / reuse |
|---|---|---|---|
| **2.9a Textures on: measure first** (added 2026-12-01, the PM's decision, digest 34; first in Wave C, one session) | Texture views are off in every measured run (`VICTORY_TEXTURE_VIEWS` unset: every texture slot a null view). In 2.6 turning them on doubled the harvest CPU, took textures 3.6 -> 7.5 GB and the house from 30 to 22 fps; with them on, pre-rounds are off and the whole descriptor sync is on the batch path again (ledger). It is the largest known cost not in our numbers: learn its size on today's main before coverage is built on top. Speed check 1a's configuration with and without `VICTORY_TEXTURE_VIEWS=1`, headless house; pair runs by `land_blocks`; the old core's 1a runs are the control (no rerun). **A measurement, not a tuning session.** Budget: at most 3 game runs. | In the digest, on and off: frame p50/p90/p99, worker busy and load, `present_wait`, heap sync and gate, harvests, our card work, card busy, texture card memory against the old core's (the 2.5 ledger row), right textures in the picture (a screenshot check against the old core). The texture-view policy and default go to the PM with the numbers. If the house frame with views on is worse than the old core's (p50 43-46), stop and report before 2.9. Any fix larger than a setting: named with its measured cause, not built here. **Done (digest 35), stop rule fired:** views on p50 59.1 / p90 122 / p99 152 against off 34.9 / 44.0 / 55.9 and the old core's 43-46, 14 fps, frames alternate; card memory full (11.98 of 12.28 GB, textures 7.2 GB against 3.6 off and the old core's 5.1), card busy 33 -> 61 %, the worker 35 -> 57 ms (texture slots made at every sight, ~9.5k a frame: made texture views bypass the key cache; heap sync 5.6 -> 12.7 ms), the texture budget thrashes (~1.9k evictions / 1.2k re-makes per 10 s), landing blocks 2.4x. Picture: 2D (intro, loading art, HUD) right with views on, blank off; the 3D world black either way (its indirect draws are left out: 2.9). Two runs of three. **2.9 waits for the PM's texture-view policy and default.** | Digest 19, 32-35, ledger rows on texture views (2.5, 2.6), `N/descriptor/make.rs`, `N/descriptor/texture.rs`, `N/texture/mod.rs`, `sc1/sc1.py`, `s28l/bmed.py` |
| **2.9 Coverage A** (after 2.9a; held for the PM's texture-view decision, digest 35) | Indirect draws and argument clamps, the by-address memory directory for raw-address shaders, castable views, whatever the census ranks next. | Menus and house gameplay headless without missing-call lines for these. | `G/indirect.rs`, `G/indirect/batch.rs`, `G/memory.rs`, `G/cast.rs` |
| **2.10 Coverage B** | Water readback, exposure readbacks, the ambient stand-in, Series S compose plane. Stability pass. | House gameplay headless 300 s, pictures against the old core with `tcompare`. Card losses over ≥ 10 runs counted against the 7 % baseline. | `G/texback.rs`, `G/ambient.rs`, `G/compose.rs`, `G/host.rs:1983-1987` |
| **2.11 City readiness** | Streaming churn (page-mapping copies applied at once, 200-400 µs each today), residency policy in lane C's priority order, texture room, a soak. V2's check 2 (texture churn with buffers on the card). Frame recording of the new core for card-time replay. | A PM desk drive through the city without loss. Kernel log clean of driver mapping errors traced to us. | `G/queue.rs:901-906`, `xmem.rs:1030-1036`, `G/residency.rs`, `G/replay/record.rs`, `v2-studies/C-memory-fit/REPORT.md` |
| **Speed check 2** (PM desk drive) | One measured city drive each side: frame, all three limits, page-copy cost, card time from a replay of a new-core capture. No tuning before it. | Goes to the PM with the ledger. | — |

### Carried into Wave C (2026-12-01, from the close of 2.8, digest 34)

**Superseded 2026-12-01 by `docs/WAVE-C-PLAN.md`** (the PM's decision after 2.9a, digest 35). Kept below as the record; no session starts from these rows.

Not to be built before speed check 2 unless a Wave C session finds the frame blocked by one of them (then: to the PM).

- **The harvest count is ours.** ~27 harvests a frame come from asking at the front of each queue; the title needs
  perhaps 5-12 (I). Reuse (on `fewer-harvests`, exact) cuts it to 12 but buys 0-2 ms a frame: the title's threads wait
  longer on the card lock, the landing's blocks double, presents leave in pairs. The structural lever if the city shows
  the worker pacing.
- **Dirty tracking past Wine.** Step 1 through the unix helper's own page scan instead of ~4,500 write-watch calls a
  frame: 3-5 ms of worker time (I, not measured). A microbenchmark in the helper probe first. Guarded views by the same
  route: larger, and only if the bound view extent is small (not measured).
- **Our card work, 5.25 ms against 3.** Free at the house, not in the city. The alias decision of digest 25 is open;
  ticks reads 3.1 but has three exactness holes.
- **The house reads no frame under 33.3 ms** (the title's frame clock in these runs). Speed check 2 must be able to
  see below it, or judge by the budget line.
- City drivers against the house (old core, 2.2): dirty pages 1.3x, view blocks 1.7x, submissions 1.5x, remapped
  pages 5.7x.

### Wave D: to the goal

**Superseded 2026-12-01 by `docs/WAVE-C-PLAN.md`** (the PM's decision after 2.9a, digest 35). Kept below as the record; no session starts from these rows.

| # | Scope | Exit criteria |
|---|---|---|
| **2.12 Close to budgets** (1-2 sessions) | Remove every ledger entry; fix each invariant or budget the speed check found off. Card residency filled to what the room allows. T1 merged. | Ledger empty. Every budget in V2 section 4 met in a city drive, or the gap reported with its measured cause. |
| **2.13 Parity and stability** | Equal output on captured frames against the old core; ≥ 27 headless house runs for the fault tally. | Card-loss rate at or below the old core's. Bench comparison recorded. |
| **Acceptance** | V2 section 5.4: ≥ 3 PM drives each side, same route. | The PM's word. |

## 4. What each session receives and leaves

- **Receives:** `CLAUDE.md`, `docs/REWRITE-PLAN-V2.md`, `docs/phase2-digest.md`, its row of this plan, the ledger.
- **Leaves:** its exit evidence (run names, budget lines), ledger updates, a few "learned" lines in the digest, and
  its work merged through the `close-session` skill. A session that cannot meet its exit says so and stops; it does
  not redefine the exit.

## 5. Risks this plan carries (so nobody is surprised)

1. **The card has no margin** (33-34.5 ms expected on the heaviest driving frame). Raw-view constants, sync copies on
   the draw queue and the clamps all draw on a 3 ms allowance. T2's measurement and the budget line exist for this.
2. **Per-batch harvest cost.** An old run copied 120 MB a frame; today's figure is unknown until 2.2. Resetting write
   watching several times a frame can add first-write faults on the title's threads.
3. **Textures** have no natural trigger once draws stop walking tables, and the card is already full of them in the
   city. 2.5 owns this; it is the likeliest place for a redesign.
4. **Driver stability.** Binding bursts at world load are the fault class of Gate 1, and the old core's 7 % loss rate
   has no established cause. Bind once, soak in 2.1 and 2.11.
5. **Size.** About 14 sessions plus two translator lanes; first frame around session 8.

## 6. Verification, end to end

- Every session: both cores build through the runner agent; `cargo xtask policy --staged` before each commit; the
  old-core bench unchanged.
- Mechanisms: the 2.1 harness (`scripts/p2/selftest.sh`, fenced, under the card lock).
- Frames: `scripts/p1/tplay.sh` / `tbench.sh` on `house8` from 2.8; live runs
  `gamelab queue add --wait run victory-linux <run> 300 --build <name> --config LEAN3 --headless lean-house`.
- Speed: the budget line parsed beside the old core's lines; card time by `p0/replay.sh` on a new-core capture.
- Final: PM desk drives.
