# Phase 2 shortcut ledger

Every shortcut in the new core (`crates/victory-gpu2`) is marked `shortcut:` in code and listed here with the session
that removes it (mandate item 4, `docs/PHASE2-PLAN.md` section 1). **Phase 2 is not done while this page has
entries.** A session that adds a shortcut adds its row. A session that removes one deletes the row, and the
`shortcut:` mark with it. Check with `grep -rn "shortcut:" crates/victory-gpu2/src`.

Paths: `N/` = `crates/victory-gpu2/src/`.

## Stand-ins of the scaffold (session 2.0), removed by the session that writes the part

| Where | What stands in | Removed by |
|---|---|---|
| The family tables of `N/descriptor.rs`, `N/pipeline.rs` and their `fill_device` | Every unwritten vtable slot is a stub that names itself (`object::missing`) and returns `E_NOTIMPL` (the title meets `N/standin.rs` instead, see below). Queue, fence, allocator and list slots the title does not call stay named stubs too. (Heaps and resources: written in 2.5.) | 2.6 (descriptor heaps, views), 2.7 (pipelines), 2.11 (page pools) |
| `N/memory/mod.rs` `fill_device` | Page pool slots 74/75 are 2.3's stand-ins (`N/standin.rs` registers them); a pool becomes a mirror region at its first view | 2.11 |
| `N/bench.rs` | `view_faults` is (0, 0) | 2.6 |
| `N/bench.rs`, `N/pipeline.rs`, `N/shader_cache.rs` | No pipelines, so `info` knows none. No pipeline cache, no `known` (`victory warm` does nothing on the new core), and `precompile` refuses | 2.7 |
| `N/descriptor.rs` | `synced()` is epoch 0, `slot_of` knows no handle, and the diff worker adds no work | 2.6 |
| `N/lib.rs` | `#![allow(dead_code)]` for the scaffold's parts nothing calls yet | 2.12 |

## Shortcuts of session 2.3 (line, landing, present)

| Where | What stands in | Removed by |
|---|---|---|
| `N/standin.rs` | Descriptor heaps are title memory. View creation writes nothing, and copies are byte copies of the old record size | 2.6 |
| `N/standin.rs` | Pipelines are title objects only: nothing is made on the host | 2.7 |
| `N/standin.rs` | Page pools are registered and nothing more (`AllocateUploadX` now comes from `memory::allocate_upload`; the stand-in arena is its fallback only) | 2.11 |
| `N/list/skeleton.rs`, `N/line/order.rs` (unfold), `N/host.rs` `send` | Translation only cuts recordings at value waits and lists their bottom-of-pipe writes. There are no host lists, so lists execute nothing | 2.8 |
| `N/bench.rs` `take_presents` | The hook is kept, but presents are not read back | 2.8 |
| `N/line.rs` `copy_page_mappings` | Page mappings are applied at the call (as in the old core), not at their place in the queue's order | 2.11 |
| `N/list/skeleton.rs` `resolved` | Query results are plausible values written at landing (timestamps the CPU's clock, occlusion "all passed"), as in the old core; no query runs on the card | 2.12 |
| `N/line.rs` `compares`, `N/line/order.rs` `read_value` | Value-wait comparison codes are inferred. An unknown code, or a value that cannot be read, counts as met (the old core's rules) | 2.12 |

## Memory spine (session 2.4)

| Where | What stands in | Removed by |
|---|---|---|
| `N/memory/mod.rs` header, `N/memory/card.rs` `init`, `N/line/order.rs`, `N/texture/upload.rs` header | In the game the card side is not made, and the line asks for harvests and waits on them but never takes them: nothing is mirrored, no texture is uploaded and no harvest's card work is sent (the harness makes the card side and sends it). Nothing binds mirror tiles in the game yet either (the bind worker waits for the card side) | 2.8 (call `card::init(device, queue, room)` at host device creation; at send, `take_harvest` and execute `work.host` before the piece; `memory::landed(epoch)` after its host fence; `readback::land` for `Landing::Readback`) |
| `N/memory/mod.rs` `make_resident` | Every range asked for is bound, in the order asked, up to a fixed room (`card::init`'s `room`). No priority order, no texture room | 2.11 (residency policy, lane C order) |
| `N/memory/mod.rs` `card_writes` | Nobody tells which mirror ranges the card writes, so no tile keeps "last sent" yet (a card-written tile the title also writes would be overwritten whole by the next harvest) | 2.8 (at translation: UAVs, copy destinations, storing root views). Before then the PM decides the "last sent" blind spot (digest section 17: in-place refuted; harness `same_value_rewrite` FAILS until it is fixed) |
| `N/memory/mod.rs` `must_read_back` | Card results written into view memory (page pools) are read back after every batch, as the old core does: 2.4's view trap crashed the title in 3 of 3 headless runs, so what the title's CPU reads of them is unknown. 2.2 measured ~12 of ~19 MB a frame of card results landing in views (house) | a session that makes a view trap safe (or 2.11, which soaks the city), then readback by entry only |
| `N/memory/mod.rs` `worker` | The harvest is one worker thread: write-watch askings, guards and the copy into the ring are serial (the plan says workers). Its time is not on the budget line (only the sync lists' card time is, `page_copy_ms`) | 2.12, or earlier if speed check 1 shows the harvest gate waiting |
| `N/memory/mod.rs` `title_memory_allocated` | The capture player's raw pools (`player_pool(raw)`) arrive as allocations without write watching, so their bound tiles go up whole at every harvest | 2.8 (bench hooks: tell them as pools) |
| `N/memory/readback.rs` `land` | One staging place per readback entry: two submissions of one list in flight share it (the second's card copy may land before the first's landing reads) | 2.8 |
| `N/memory/readback.rs` `buffer` | No fixed readback entry is named: the city's three 128 KiB shader-result buffers (digest section 10) must be named at their creation. 2.5 did not find what tells them apart at creation (no city run; the trap named them by address) | 2.10 (water readback, which they most likely are) |

## Resources and textures (session 2.5)

| Where | What stands in | Removed by |
|---|---|---|
| exit of 2.5 | Texture card memory is not yet compared with the old core's on the same house run (the plan's exit: a ledger entry until 2.9 can measure it). `texture_card_mb` is on the budget line | 2.9 |
| `N/texture/mod.rs` `room` | A fixed room for host textures (`VICTORY_TEXTURE_ROOM_MB`, 7 GiB). Past it a filled texture is refused (its views stay empty) and a written one is made all the same. Idle filled textures nothing holds go after 10 s | 2.11 (residency policy sharing the card with the mirror) |
| `N/texture/mod.rs` `Twin` | Colour twins of depth textures shaders write are made at creation, but nothing keeps the two sides alike (the old core's copies and plane pass happen in lists) | 2.8 |
| `N/texture/mod.rs` `HostTexture::state` | Presents, uploads and the bench move a texture from the state it rests in; lists change written textures' states and nothing keeps that field up with them yet. The stitch model (`N/texture/state.rs`) is written and tested, not yet used by the line | 2.8 |
| `N/texture/mod.rs` `at` | A view placed in another format over a written texture's memory gets a host texture of its own, filled from title memory the card never wrote (the old core's `alias_of`) | 2.9 (castable views) |
| `N/texture/mod.rs` `filled_parts` | Filled textures: plane 0 only, and none in the XOR swizzle modes (no addressing here); both are said once in the log | 2.9 |
| `N/host.rs` `same_shape` | A scene plane that is not the swap chain's size and format family is presented black (no scaled single-plane present) | 2.10 |

## Carried over from the old core with the forked modules (behaviour unchanged)

| Where | Shortcut | Removed by |
|---|---|---|
| `N/device.rs` `NEWER` | Creation as `ID3D12Device11` is the only sign of the newer queue and list layouts | 2.12 (or keep, with the PM's word, if no title breaks it) |
| `N/device.rs` feature query 3 | Every use of every format answered yes, not from the host device (as the old core does). 2.5 left it: an honest "no" changes what the title does, and that wants a run that compares | 2.12 |
| `N/device.rs` `unknown_pipeline` | Device slots 0x1c8 and 0x218 fail, so the title goes without those pipelines (as on the old core). The new core does not log their descriptions | 2.7 |
| `N/dxgi.rs` | Memory sizes are the title's split. The display size and mode are fixed, not the host display's | 2.10 |
| `N/frame.rs` | Event offsets are ignored (every event is at the tick) | 2.10 |
| `N/primitive.rs` | The fourth vertex of rectangle lists is computed from vertex inputs | 2.8 |
| `N/console.rs` | Series S memory amount is from the first release | 2.10 |
| `N/resource/sizes.rs` `resource_attributes` (forked in 2.3) | The page size and memory type of committed resources' memory are guessed, not the console runtime's (2.5 has nothing to read the runtime's choice from) | 2.12 |
| `N/standin.rs` `create_descriptor_heap` (forked in 2.3) | A heap placed in the title's memory is recognised by its size matching the count | 2.6 |

## Outside the new core

| Where | What | Owner |
|---|---|---|
| `~/Projects/gamelab/build-victory.sh` | No way to pass cargo features, so a new-core build for a run needs a tree whose app defaults to `core-new` (session 2.0 used a throwaway worktree, branch `s20-corenew-run`, never merged). Wanted: a features passthrough (`CARGO_FEATURES` or a fourth argument) | a gamelab session |
| gamelab digest | The budget line (`new core budget: ...`, target `budget`) is not parsed by `counters.py` yet | a gamelab session, before speed check 1 |
