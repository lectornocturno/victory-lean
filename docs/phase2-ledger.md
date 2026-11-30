# Phase 2 shortcut ledger

Every shortcut in the new core (`crates/victory-gpu2`) is marked `shortcut:` in code and listed here with the session
that removes it (mandate item 4, `docs/PHASE2-PLAN.md` section 1). **Phase 2 is not done while this page has
entries.** A session that adds a shortcut adds its row. A session that removes one deletes the row, and the
`shortcut:` mark with it. Check with `grep -rn "shortcut:" crates/victory-gpu2/src`.

Paths: `N/` = `crates/victory-gpu2/src/`.

## Stand-ins of the scaffold (session 2.0), removed by the session that writes the part

| Where | What stands in | Removed by |
|---|---|---|
| The family tables of `N/resource.rs`, `N/descriptor.rs`, `N/pipeline.rs` and their `fill_device` | Every unwritten vtable slot is a stub that names itself (`object::missing`) and returns `E_NOTIMPL` (the title meets `N/standin.rs` instead, see below). Queue, fence, allocator and list slots the title does not call stay named stubs too | 2.4/2.5 (heaps, resources, page pools), 2.6 (descriptor heaps, views), 2.7 (pipelines) |
| `N/memory.rs` | All `title_memory_*` notifications and `kernel_writing`/`writing` are dropped. Only the remap/read lock is real. `locate` and `allocate_upload` answer nothing. Every harvest is empty and done at once. The readback list is empty | 2.4 (the readback list's contents from 2.2's read trap) |
| `N/bench.rs` | `view_faults` is (0, 0) | 2.6 |
| `N/bench.rs`, `N/texture.rs`, `N/resource.rs` | `preload_texture`, `read_texture` and `card_texture_stats` refuse. The upload trigger adds no work. `describe` knows no resource | 2.5 |
| `N/bench.rs`, `N/pipeline.rs`, `N/shader_cache.rs` | No pipelines, so `info` knows none. No pipeline cache, no `known` (`victory warm` does nothing on the new core), and `precompile` refuses | 2.7 |
| `N/descriptor.rs` | `synced()` is epoch 0, `slot_of` knows no handle, and the diff worker adds no work | 2.6 |
| `N/lib.rs` | `#![allow(dead_code)]` for the scaffold's parts nothing calls yet | 2.12 |

## Shortcuts of session 2.3 (line, landing, present)

| Where | What stands in | Removed by |
|---|---|---|
| `N/standin.rs` (whole file) | Resources and heaps are title objects only, with no host copy | 2.5 |
| `N/standin.rs` | Descriptor heaps are title memory. View creation writes nothing, and copies are byte copies of the old record size | 2.6 |
| `N/standin.rs` | Pipelines are title objects only: nothing is made on the host | 2.7 |
| `N/standin.rs`, `N/list/record.rs` `allocate_upload` | Page pools are registered and nothing more. `AllocateUploadX` comes from one wrapping 64 MiB arena | 2.4 |
| `N/list/skeleton.rs`, `N/line/order.rs` (unfold), `N/host.rs` `send` | Translation only cuts recordings at value waits and lists their bottom-of-pipe writes. There are no host lists, so lists execute nothing | 2.8 |
| `N/texture.rs` `presentable` | No host textures, so presents show black (the copy and compose paths are written and never taken) | 2.5 |
| `N/bench.rs` `take_presents` | The hook is kept, but presents are not read back | 2.8 |
| `N/line.rs` `copy_page_mappings` | Page mappings are applied at the call (as in the old core), not at their place in the queue's order | 2.11 |
| `N/list/skeleton.rs` `resolved` | Query results are plausible values written at landing (timestamps the CPU's clock, occlusion "all passed"), as in the old core; no query runs on the card | 2.12 |
| `N/line.rs` `compares`, `N/line/order.rs` `read_value` | Value-wait comparison codes are inferred. An unknown code, or a value that cannot be read, counts as met (the old core's rules) | 2.12 |

## Carried over from the old core with the forked modules (behaviour unchanged)

| Where | Shortcut | Removed by |
|---|---|---|
| `N/device.rs` `NEWER` | Creation as `ID3D12Device11` is the only sign of the newer queue and list layouts | 2.12 (or keep, with the PM's word, if no title breaks it) |
| `N/device.rs` feature query 3 | Every use of every format answered yes, not from the host device | 2.5 |
| `N/device.rs` `unknown_pipeline` | Device slots 0x1c8 and 0x218 fail, so the title goes without those pipelines (as on the old core). The new core does not log their descriptions | 2.7 |
| `N/dxgi.rs` | Memory sizes are the title's split. The display size and mode are fixed, not the host display's | 2.10 |
| `N/frame.rs` | Event offsets are ignored (every event is at the tick) | 2.10 |
| `N/primitive.rs` | The fourth vertex of rectangle lists is computed from vertex inputs | 2.8 |
| `N/console.rs` | Series S memory amount is from the first release | 2.10 |
| `N/resource/sizes.rs` `resource_attributes` (forked in 2.3) | The page size and memory type of committed resources' memory are guessed, not the console runtime's | 2.5 |
| `N/standin.rs` `create_descriptor_heap` (forked in 2.3) | A heap placed in the title's memory is recognised by its size matching the count | 2.6 |

## Outside the new core

| Where | What | Owner |
|---|---|---|
| `~/Projects/gamelab/build-victory.sh` | No way to pass cargo features, so a new-core build for a run needs a tree whose app defaults to `core-new` (session 2.0 used a throwaway worktree, branch `s20-corenew-run`, never merged). Wanted: a features passthrough (`CARGO_FEATURES` or a fourth argument) | a gamelab session |
| gamelab digest | The budget line (`new core budget: ...`, target `budget`) is not parsed by `counters.py` yet | a gamelab session, before speed check 1 |
