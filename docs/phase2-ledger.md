# Phase 2 shortcut ledger

Every shortcut in the new core (`crates/victory-gpu2`) is marked `shortcut:` in code and listed here with the session
that removes it (mandate item 4, `docs/PHASE2-PLAN.md` section 1). **Phase 2 is not done while this page has
entries.** A session that adds a shortcut adds its row. A session that removes one deletes the row, and the
`shortcut:` mark with it. Check with `grep -rn "shortcut:" crates/victory-gpu2/src`.

Paths: `N/` = `crates/victory-gpu2/src/`.

## Stand-ins of the scaffold (session 2.0), removed by the session that writes the part

| Where | What stands in | Removed by |
|---|---|---|
| Every family table (`N/line.rs`, `N/list.rs`, `N/resource.rs`, `N/descriptor.rs`, `N/pipeline.rs`), `N/device.rs` `FUNCTIONS` and each module's `fill_device` | Every unwritten vtable slot is a stub that names itself (`object::missing`) and returns `E_NOTIMPL`. Device slots 8-12, 14-15, 17-29, 36, 38, 48, 61-62, 70-76, 86, 108, 127, 133; all queue, fence, allocator, list, heap, resource, descriptor heap and pipeline slots past 7 | 2.3 (queues, fences, allocators, list recording), 2.4/2.5 (heaps, resources, page pools), 2.6 (descriptor heaps, views), 2.7 (pipelines), 2.8 (list translation) |
| `N/memory.rs` | All `title_memory_*` notifications and `kernel_writing`/`writing` are dropped. Only the remap/read lock is real. `locate` and `allocate_upload` answer nothing. Every harvest is empty and done at once. The readback list is empty | 2.4 (the readback list's contents from 2.2's read trap) |
| `N/bench.rs` | `settle`, `translator_idle` and `submit_progress` report "nothing pending". `waitlog_note` goes to the debug log | 2.3 (line, wait log), 2.8 (translation) |
| `N/bench.rs` | `view_faults` is (0, 0) | 2.6 |
| `N/bench.rs`, `N/texture.rs`, `N/resource.rs` | `preload_texture`, `read_texture` and `card_texture_stats` refuse. The upload trigger adds no work. `describe` knows no resource | 2.5 |
| `N/bench.rs`, `N/pipeline.rs`, `N/shader_cache.rs` | No pipelines, so `info` knows none. No pipeline cache, no `known` (`victory warm` does nothing on the new core), and `precompile` refuses | 2.7 |
| `N/descriptor.rs` | `synced()` is epoch 0, `slot_of` knows no handle, and the diff worker adds no work | 2.6 |
| `N/device.rs` `removed_reason` | Always `S_OK`: no host device yet | 2.3 |
| `N/lib.rs` `frame_phase` | Always 0 | 2.3 |
| `N/lib.rs` | `#![allow(dead_code)]` for the scaffold's parts nothing calls yet | 2.12 |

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

## Outside the new core

| Where | What | Owner |
|---|---|---|
| `~/Projects/gamelab/build-victory.sh` | No way to pass cargo features, so a new-core build for a run needs a tree whose app defaults to `core-new` (session 2.0 used a throwaway worktree, branch `s20-corenew-run`, never merged). Wanted: a features passthrough (`CARGO_FEATURES` or a fourth argument) | a gamelab session |
| gamelab digest | The budget line (`new core budget: ...`, target `budget`) is not parsed by `counters.py` yet | a gamelab session, before speed check 1 |
