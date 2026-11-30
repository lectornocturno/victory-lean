# Phase 2 shortcut ledger

Every shortcut in the new core (`crates/victory-gpu2`) is marked `shortcut:` in code and listed here with the session
that removes it (mandate item 4, `docs/PHASE2-PLAN.md` section 1). **Phase 2 is not done while this page has
entries.** A session that adds a shortcut adds its row. A session that removes one deletes the row, and the
`shortcut:` mark with it. Check with `grep -rn "shortcut:" crates/victory-gpu2/src`.

Paths: `N/` = `crates/victory-gpu2/src/`.

## Stand-ins of the scaffold (session 2.0), removed by the session that writes the part

| Where | What stands in | Removed by |
|---|---|---|
| The family tables of `N/descriptor.rs`, `N/pipeline.rs` and their `fill_device` | Every unwritten vtable slot is a stub that names itself (`object::missing`) and returns `E_NOTIMPL` (the title meets `N/standin.rs` instead, see below). Queue, fence, allocator and list slots the title does not call stay named stubs too. (Heaps and resources: written in 2.5; descriptor heaps and views: written in 2.6; pipelines: written in 2.7.) | 2.11 (page pools) |
| `N/memory/mod.rs` `fill_device` | Page pool slots 74/75 are 2.3's stand-ins (`N/standin.rs` registers them); a pool becomes a mirror region at its first view | 2.11 |
| `N/lib.rs` | `#![allow(dead_code)]` for the scaffold's parts nothing calls yet | 2.12 |

## Shortcuts of session 2.8b (instruments, readback carry, review 1)

| Where | What stands in | Removed by |
|---|---|---|
| `N/pipeline.rs` `written` | The per-program write set (`victory_shader::writes`: the table entries and root views a program stores through) is an instrument: translation counts what it would declare by it (`set_*` on the `memory instr:` line) and still declares by one bool a stage. It is traced again at each storing shader's first use (off the translation cache; cost on the "shader translated" line, `write_sets_ms`), from the program as compiled, not the form the lowering took; anything it cannot place (computed heap index, per-lane or built descriptor, store by address, a second program that stores) makes the whole stage "unknown: all" | the 2.8b step that declares by it (then it moves into `HostShader` and the cache), or 2.9 |
| `N/memory/narrow.rs` `read_back` (2.8b, readback carry) | A written range that finds no staging room, no entry or no readback list now is carried to the next harvest and read then (nothing forced, "last sent" untouched). Its card results reach title memory that much later than the one batch of the row below, with no bound on how long: a range that never finds room is carried for ever (`rb_carried` on the `memory instr:` line shows it every second). A range over a quarter of the staging (`VICTORY_READBACK_MB`, default 1024) is split into entries of at most that | with the tails (2.8b step 5: a batch's readback sent behind its own pieces, room fixed before the send) |
| `N/memory/card.rs` `Card::new`, the upload ring (2.8b; **for the PM to confirm**) | The ring is a `GPU_UPLOAD` heap (256 MiB of card memory) by default, with the scatter pass on or off; `VICTORY_RING=upload` is the way back. Side effect, device-wide in vkd3d-proton: after the first `GPU_UPLOAD` allocation every ordinary `UPLOAD` heap made later is PC memory (no promotion), for the life of the device. Game runs set `no_upload_hvv` (the same effect), so nothing changes there; a harness process does not, so its texture-upload and upload-heap timings since 2.8b are of PC memory unless `VICTORY_RING=upload` is set | PM ruling; then the switch goes |
| `N/memory/card.rs` `force_new_only` (2.8b; **for the PM to confirm**) | `VICTORY_BIND_FORCE_NEW=1` (default off): a bind forces only the tiles it newly bound. Kept as a switch though the house run named `not_ok` readbacks, not binds, as the source of forced card tiles; its race (a second binder returning before the first one's force) is closed by forcing under the heaps' lock | a house run with it on showing `bind_again` matters or not: then default or removed |
| `N/memory/card.rs` `Card::landed`, `N/budget.rs` (2.8b; **for the PM to confirm**) | `page_copy_ms` is stamped from after the sync list's opening barrier since 2.8b (before: around the whole list). The span before it is `sync_drain_ms` (info, in no budget, not in `card_ms`): the card reaching the list, taken as earlier work draining. `card_ms` = page copies + scatter pass + readback copies. If the card charges cost of ours to that barrier, it is outside the 3 ms verdict: read `card_ms + sync_drain_ms` for the old measure (the house proof prints both) | PM ruling |
| `N/memory/instr.rs` `on` (2.8b) | The costly instruments (card-tile walks once a second and per harvest, per-draw counts in translation) run only with `VICTORY_INSTR=1`; without it their fields read 0 or are left off the line | when the write-set and "both set" questions are answered: the instruments go |

## Shortcuts of session 2.8 (translation lane; added overnight 2026-11-30, for the PM to confirm)

| Where | What stands in | Removed by |
|---|---|---|
| `N/list/translate/host.rs` `root_view_cap`, `root_write_cap` | A root view has no size: it is bound to its region's end, capped at `VICTORY_ROOT_VIEW_MB` (default 16 MiB); when a shader writes it, only the first `VICTORY_ROOT_WRITE_MB` (default 1 MiB, overnight decision) is told to the spine and read back: a write past that leaves "last sent" stale there | 2.11 (residency), measured at speed check 1 |
| `N/list/translate/host.rs` `copy_texture`, `copy_resource` | Copies between a buffer and a texture (uploads through a placed footprint, texture to buffer) are left out, counted (`buffer-texture copies` on the translate line) | 2.9 |
| `N/list/translate/host.rs` `graphics` | Rectangle lists drawn with a pipeline that has no rectangle stage, and quad lists, are left out, counted | 2.9 |
| `N/list/translate/host.rs` `EXECUTE_INDIRECT`, `DISPATCH_MESH_X` | `ExecuteIndirect` and indirect mesh dispatches are left out, counted (said every 1000) | 2.9 (indirect argument clamps) |
| `N/list/translate/rest.rs` | Texture states between lists: the resting convention (every host texture leaves each host list in `HostTexture::state`), not `texture/state.rs`'s stitch. A title barrier recorded in one list (render target to shader resource) does not carry into the next list: there the texture is at rest again (its creation state) | the PM's choice of convention; then 2.9 |
| `N/list/translate/checks.rs` (rule 4b), `N/memory/card.rs` `record_copy` | Written ranges are read back once per harvest with entries of their own (`N/memory/narrow.rs`), so they no longer share staging. Card-route copies (`CopyRoute::Card`) still record their readback in the list, one staging place per entry: two batches of one list in flight share it (detected, counted `shared-staging`) | 2.9 |
| `N/memory/narrow.rs`, `N/line/order.rs` | The narrow readback: card results reach title memory at the landing of the batch that takes the next harvest, or of that harvest's card work sent alone when nothing else goes; a batch's own value and fence landings are NOT held for its readback, so a title that waits on its fence and then reads a buffer the batch's shaders wrote can read stale bytes (held landings need the line's fence ordering reworked). Card tiles with a write in flight keep exact sync runs (824k copies in one harvest at a scene load). Joining runs of tiles with nothing in flight is off by default (`VICTORY_SYNC_JOIN=1`): "in flight" knows only translation's writes, and the spine proof's mixed page (a card write told to the spine directly) fails with it on | 2.9 |
| `N/list/translate/host.rs` `info` | A recording asks for each pipeline once: a draw whose pipeline was not made then is left out of that translation for its whole life, also when the recording is submitted again every frame (the resubmitted list loses those draws for good). Fix: translate again (once) a recording with such draws when its pipeline is made, before its next submission | 2.9 |
| `N/list/translate.rs` `translating` | **List translation is off by default** (`VICTORY_TRANSLATE=1` turns it on; taken overnight in 2.8, for the PM to confirm). On, the title's picture reaches the screen (account picker), but from the house load the sync lists carry 500k-1M copies a frame (exact byte runs on ~10.5k card-written tiles; vkd3d-proton puts a barrier between copy writes into the mirror), readback 300-500 MB a frame, Xid 109 seen, and the line stalls at a harvest recording its sync list within 50-150 s (digest section 21, issue #8). Off, lists execute nothing (as after 2.3) | the PM's choice among digest 21's options, then 2.9 |
| `N/list/translate/host.rs` `list` | A command allocator and list are made per piece of every recording (per list, not per draw); not pooled | speed check 1 (pool them if it shows) |

## Shortcuts of session 2.3 (line, landing, present)

| Where | What stands in | Removed by |
|---|---|---|
| `N/standin.rs` | Page pools are registered and nothing more (`AllocateUploadX` now comes from `memory::allocate_upload`; the stand-in arena is its fallback only) | 2.11 |
| `N/line.rs` `copy_page_mappings` | Page mappings are applied at the call (as in the old core), not at their place in the queue's order | 2.11 |
| `N/list/translate.rs` `resolved` | Query results are plausible values written at landing (timestamps the CPU's clock, occlusion "all passed"), as in the old core; no query runs on the card | 2.12 |
| `N/line.rs` `compares`, `N/line/order.rs` `read_value` | Value-wait comparison codes are inferred. An unknown code, or a value that cannot be read, counts as met (the old core's rules) | 2.12 |

## Memory spine (session 2.4)

| Where | What stands in | Removed by |
|---|---|---|
| `N/memory/mod.rs` `make_resident` | Every range asked for is bound, in the order asked, up to a fixed room (`card::init`'s `room`). No priority order, no texture room | 2.11 (residency policy, lane C order) |
| `N/memory/mod.rs` `worker` | The harvest is one worker thread: write-watch askings, guards and the copy into the ring are serial (the plan says workers). Its time is not on the budget line (only the sync lists' card time is, `page_copy_ms`) | 2.12, or earlier if speed check 1 shows the harvest gate waiting |
| `N/memory/mod.rs` `title_memory_allocated` | The capture player's raw pools (`player_pool(raw)`) arrive as allocations without write watching, so their bound tiles go up whole at every harvest | 2.9 (bench hooks: tell them as pools; not done in 2.8: it changes spine and victory-hle behaviour that could not be tested overnight) |
| `N/memory/harvest.rs` `Spine::land_as` (rewritten in 2.8b; **for the PM to confirm**) | A **written** entry never stores whole. On a tile with no "last sent" (first whole send pending, forgotten, put back, never told card-written), or one a later harvest sent whole (a remap, a resend), nothing is stored: the card's results there are lost, title memory stays the truth and the tile goes up from it; the bytes are counted (`rb_whole_skipped_bytes`, `_no_sent_bytes`, `_whole_undo_bytes` on the `memory instr:` line). Before 2.8b such a chunk was stored whole, which rolled back every title store made since the mirror snapshot (run r4: a whole 185 MiB region, the title crashed). A **copy destination** entry (a title copy into unmirrored memory) still stores whole in those cases, as before. A remap during an in-flight batch still lands at the address (digest section 17). The two native tests that pinned the whole store are split: the copy-destination halves unchanged, the written halves re-pointed (`a_written_landing_after_a_whole_resend_stores_nothing`, `a_written_landing_where_no_last_sent_is_kept_stores_nothing`) | 2.12 (a whole-tile undo copy and a per-tile generation, if 2.11's soak shows the lost results matter) |
| `N/memory/readback.rs` `buffer` | No fixed readback entry is named: the city's three 128 KiB shader-result buffers (digest section 10) must be named at their creation. 2.5 did not find what tells them apart at creation (no city run; the trap named them by address) | 2.10 (water readback, which they most likely are) |
| `N/memory/scatter.rs` `Pass` | Two ways to reach a 1 GiB window are compiled and kept (the window's table view, a root view at its card address). The harvest is wired to the pass behind `VICTORY_SCATTER` (`1` table views, `root` root views; off by default until the house-shaped proof and a house run have passed with it): then the default flips, the switch and the way not used go | the session that flips the default, after a house run with the pass on (2.9 at the latest; not the session that added it) |
| `N/memory/harvest.rs` `Spine::harvest` (scatter) | A card tile whose records or long runs find no ring room is put back whole; the ring pieces already taken for its long runs stay taken until the harvest lands (not given back). The room promised for records keeps twice their bytes free (a piece never wraps) | when the ring is seen full in a run with the pass on |
| `crates/victory-proof` `house` | The house-shaped load's share of runs over 256 bytes is 200 per million (`VICTORY_HOUSE_LONG`), set so that its 20-fold run volume gives about 4,000 copies a frame; the house run's share was about 4,000 per million at a twentieth of the volume. Card stores are the proof's own two-byte copies to bytes the title never stores to, submitted without a wait ahead of three harvests a frame (in flight when those sync lists are recorded and sent); they never land, and no readback or landing runs in it | a house run with the pass on |

## Resources and textures (session 2.5)

| Where | What stands in | Removed by |
|---|---|---|
| exit of 2.5 | Texture card memory is not yet compared with the old core's on the same house run (the plan's exit: a ledger entry until 2.9 can measure it). `texture_card_mb` is on the budget line | 2.9 |
| `N/texture/mod.rs` `room` | A hard room for host textures (`VICTORY_TEXTURE_ROOM_MB`, 7 GiB): past it a filled texture is refused (its views stay empty until `descriptor::retexture`, called when eviction frees room) and a written one is made all the same. Under it, `budget` (`VICTORY_TEXTURE_BUDGET_MB`, 5,000: the old core's ~5.1 GB total on the house run, written textures counted) lets idle filled textures go, least recently used first (`texture/policy.rs`); the idle time (`VICTORY_TEXTURE_IDLE_S`, 120) and the tiers are the old core's `vram_keep` shape, not tuned. Written textures are never evicted by it (a written one goes only when its resource is gone, after 10 s) | 2.11 (residency policy sharing the card with the mirror) |
| `N/descriptor/host.rs` `make` (touch) | A slot shows a texture without holding it: the only thing that keeps a texture off the budget policy is a view asked for again (the title re-creates most views each frame) or a list that asks. A view the title wrote once, never re-creates and never copies into a dirty tile (a persistent descriptor) is not asked again: after the idle floor (5 s over the budget, 10 s from 95 %, 15 s from 88 %, else 120 s) its texture goes when over the line, and the slot stays null | 2.9 (lists name textures; touch from them. Not in 2.8: texture views stay off, exit not met) |
| `N/descriptor/host.rs` `evict_textures` | A texture let go is re-made when its view is asked for again, uploaded at the next harvest; its slot stays null until that first upload is recorded (`ever_uploaded`; the slots that waited are made when their texture's first upload is recorded, or given up when it cannot happen: counted `gave_up` on the texture line), so the title may see one frame of the null view | 2.9 (list names; upload before the batch. Not in 2.8: texture views stay off) |
| `N/texture/mod.rs` `Twin` | Colour twins of depth textures shaders write are made at creation, but nothing keeps the two sides alike (the old core's copies and plane pass happen in lists) | 2.9 (not done in 2.8: with texture views off no shader writes a twin) |
| `N/texture/mod.rs` `at` | A view placed in another format over a written texture's memory gets a host texture of its own, filled from title memory the card never wrote (the old core's `alias_of`) | 2.9 (castable views) |
| `N/texture/mod.rs` `filled_parts` | Filled textures: plane 0 only, and none in the XOR swizzle modes (no addressing here); both are said once in the log | 2.9 |
| `N/host.rs` `same_shape` | A scene plane that is not the swap chain's size and format family is presented black (no scaled single-plane present) | 2.10 |

## Descriptor heaps (session 2.6)

| Where | What stands in | Removed by |
|---|---|---|
| `N/descriptor/plan.rs` `buffer` | A raw (or structured, made raw) view whose address is off 16 bytes is made at its exact start: dword loads read right, **8/16-byte loads read from the 16-byte boundary below** (2.1). Counted on the descriptor line (`raw off 16`) | the PM's choice: the translator splits wide loads through heap views, or slots carry a byte bias (digest section 17) |
| `N/descriptor/make.rs` `make` | A typed buffer view of 12-byte elements whose mirror place is off 12 (the mirror keeps addresses modulo 64 KiB) is null; counted (`typed off element`) | 2.12, if the count is not 0 |
| `N/descriptor/make.rs` `make` | **Texture views are off by default** (PM, 2026-11-30): texture slots are null views of their dimension; `VICTORY_TEXTURE_VIEWS=1` makes them under the budget policy (slots hold no texture). The default is the PM's after measuring | the PM's default, after a live run |
| `N/descriptor/texture.rs` `make` | With texture views on: an unordered view of a depth texture with no colour twin is null (counted, `texture::NOT_MADE`) | 2.9 (twins kept alike in lists) |
| `N/descriptor/sync.rs`, harness proof `heaps` (speed cases) | **Known failure (issue #7), not met at speed check 1:** the line now asks ~25 harvests a frame in the house (from ~245; 2.8), but with the heap bound into the mirror the title's byte copies are seen: 75-100k slots made a frame (the old core sees ~60k new records a frame), 12-17 ms a frame of sync on the harvest gate (~0.18 us a slot). 2.6's 14k-slot case undercounted the title ~5x | the PM (options in digest section 21) |
| `N/descriptor/book.rs` `Session::quick`, `N/descriptor/host.rs` `Maker::make_locked` (2.8b, lane D; the cached-view half is 2.6's) | A record key found in the key cache (`fast`; its memo, `round::KeyTable::peek`, holds no longer than the shard's entry), or known unmirrored (`round::UnmirroredKeys`), is not looked up in the view table again: if its resource object was released after the key was cached, slots the title copies that stale record into later still get the cached result (a mirror view of the freed buffer's place, or the null of the view's kind in place of the null view) until a region leaves the mirror, or something becomes locatable. Reads zeros or freed title memory either way; a first sight of a stale key is the null view and is cached as such | 2.12 (a generation check at the hit, if a count of stale hits is not 0) |
| `N/descriptor/heap.rs` `Watch` (2.8b, lane D; **for the PM to confirm**) | `VICTORY_HEAP_TRACKED=1` (default off): a placed descriptor heap is tracked by the spine and not bound into the mirror. Nothing on the card is known to read the heap's own bytes; a view, root view or copy over heap memory binds the tiles it needs when it is made (counted: `views_over_heap` on the descriptor line). Not yet proven by an A/B house pair | the PM, after the A/B pair (then the switch becomes the default, or goes) |

## Pipelines (session 2.7)

| Where | What stands in | Removed by |
|---|---|---|
| `N/pipeline/make.rs` `start` | (carried over) When no worker thread can be started, a pipeline is made on the thread that asked for it | 2.12 |
| `N/pipeline/root_layout.rs` (T2, used from 2.7) | The title's root SRVs and UAVs are root descriptors, not the old core's one-view tables: their reads and writes are not bounded by the view's size (a root UAV can write past its view into other mirror memory). Design, not a stand-in, but the PM has not ruled on it | the PM, at speed check 1 |
| `N/pipeline/make.rs` `workers` | The worker count does not shrink when host RAM is short (the old core asked its residency module) | 2.11 |
| `N/pipeline/library.rs` `trim` | Nothing lets the library's mapped file go from memory (the old core's host sweep did), and its quiet time is fixed | 2.12 |
| `N/pipeline.rs` | The ambient stand-in's shader roles are not classified (the old core did it at container creation) | 2.10 |

## Carried over from the old core with the forked modules (behaviour unchanged)

| Where | Shortcut | Removed by |
|---|---|---|
| `N/device.rs` `NEWER` | Creation as `ID3D12Device11` is the only sign of the newer queue and list layouts | 2.12 (or keep, with the PM's word, if no title breaks it) |
| `N/device.rs` feature query 3 | Every use of every format answered yes, not from the host device (as the old core does). 2.5 left it: an honest "no" changes what the title does, and that wants a run that compares | 2.12 |
| `N/device.rs` `unknown_pipeline` | Device slots 0x1c8 and 0x218 fail, so the title goes without those pipelines (as on the old core). The first calls log the description's 16 words (2.7), not what its first word points at | 2.12 |
| `N/dxgi.rs` | Memory sizes are the title's split. The display size and mode are fixed, not the host display's | 2.10 |
| `N/frame.rs` | Event offsets are ignored (every event is at the tick) | 2.10 |
| `N/primitive.rs` | The fourth vertex of rectangle lists is computed from vertex inputs, for pipelines without the rectangle stage only (2.8 expands direct draws at translation, refuses vertices the card writes, and leaves indexed ones out, counted) | 2.9 |
| `N/console.rs` | Series S memory amount is from the first release | 2.10 |
| `N/resource/sizes.rs` `resource_attributes` (forked in 2.3) | The page size and memory type of committed resources' memory are guessed, not the console runtime's (2.5 has nothing to read the runtime's choice from) | 2.12 |
| `N/pipeline/make.rs` workers (forked in 2.7) | A worker whose driver compile never ends is lost for the run, its pipeline given up on after 20 s (house: 4 compute pipelines, on the old core too; 4 of 10 workers) | 2.12 |
| `N/pipeline.rs` (forked in 2.7) | Only vertex/mesh + pixel pipelines from streams and compute pipelines get host pipelines (tessellation, geometry stages and the plain graphics description keep their containers); `CreateComputePipelineStateX`'s console extensions are ignored | 2.12 |
| `N/descriptor/heap.rs` `create_heap` (forked) | A heap placed in the title's memory is recognised by its size matching the count | 2.12 (or keep, with the PM's word, if no title breaks it) |
| `N/descriptor/host.rs` `HostHeap::new` (forked) | Title view slots past the host's cap read the null slot: the title's view heap has 1,245,184 slots, the host's (NVIDIA) 1,000,000, the last one the null slot | 2.12, or the PM (see digest section on 2.6) |

## Outside the new core

| Where | What | Owner |
|---|---|---|
| `~/Projects/gamelab/build-victory.sh` | No way to pass cargo features, so a new-core build for a run needs a tree whose app defaults to `core-new` (session 2.0 used a throwaway worktree, branch `s20-corenew-run`, never merged). Wanted: a features passthrough (`CARGO_FEATURES` or a fourth argument) | a gamelab session |
| gamelab digest | The budget line (`new core budget: ...`, target `budget`) is not parsed by `counters.py` yet | a gamelab session, before speed check 1 |
