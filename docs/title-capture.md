# Title-side capture (Phase 1 bench): design

Goal (REWRITE-PLAN, Phase 1): record what the core *reads* from the title, so the old core and a new core can be fed
the same real frame with no game running, and their outputs compared.

The frame recorder in `victory-gpu::replay` sits on the host D3D12 side, **after** the core: it shows what the old
core sends the card, and is the tool for card-time questions. It cannot feed a new core. This capture sits on the
other side of the core, at its outward surface.

## The boundary

Everything that crosses between the title (with `victory-hle`) and the core (`victory-gpu`):

1. **Object calls**: the device and every object reached from it (dxgi, resources, heaps, descriptor heaps, root
   signatures, pipelines, command signatures, query heaps, fences, queues, allocators, lists). ~230 entry points, many
   trivial. Lists keep their put limit at zero, so every list command arrives as a call (`list.rs`).
2. **Notifications from the OS layer**: title memory allocated / freed / remapped, sections and views
   (`title_memory_*`), kernel writes (`kernel_writing`), frame pacing.
3. **Title memory**: what the card reads lies in title memory (buffers, textures, descriptor heaps, indirect
   arguments, constants), at the title's own addresses (GPU address = CPU address).

## Capture contents

| Part | When | Form |
|---|---|---|
| Journal | from device creation on (only when the capture is on) | every object-creating / view-writing / releasing call, in order, with its arguments in API form (structures and arrays copied; shader blobs once by hash); the memory map notifications |
| Start image | at the first present after `go`, with the line drained and the card idle | the title memory the card can read (committed regions from the map), sections and views; descriptor heaps as slot → view description (decoded, not the old core's bytes); state the card produced in earlier frames, *flushed* (below) |
| Frame calls | K frames from that present | every boundary call in one global order (sequence number + thread), arguments in API form |
| CPU writes | at each submission and each CPU fence signal | pages the title wrote since the last point (`watch.rs`'s write journal), with bytes |
| Reference | each present of the window | the presented picture, from the old core |

### Why a flush
On the console the card writes title memory, so title memory holds what earlier frames' shaders wrote (history
buffers, GPU-built data). The old core keeps those results in its host copies. At the start point the capture takes
them from the old core: buffers written by shaders → their bytes into the image (linear, as in title memory);
textures written by shaders → their texels per subresource, stored linear with the resource's identity (the player
hands them to the core through a bench-only preload call, so no core needs a tiler for this). This is a fix the
bench needs, allowed on the frozen old core.

### Descriptors
The old core writes its own encoding into descriptor heap memory, and the title sometimes copies descriptors with
its own CPU code. A new core may encode differently. So descriptor heap memory is carried as view descriptions: the
recorder keeps an encoding → description table for every descriptor it wrote, and title CPU copies into descriptor
heaps are stored decoded. The player writes each slot through the core under test (create-view calls at the handle).

## Player

`victory tplay <capture> [--frames a..b] [--out <dir>]` (core chosen at build time, as the core itself):

1. Reserve the captured title address ranges first (fresh process, same layout); recreate sections and views
   through the OS layer's own paths.
2. Create the device through the outward surface; run the journal (objects at their recorded addresses, released
   ones released). Calls whose objects are gone before the start point are skipped as a block.
3. Load the start image; preload flushed texture contents; write descriptor slots.
4. Run the frame calls in sequence order on one thread, applying the CPU writes before each submission / signal.
   Title fences are waited on as the title did (the capture holds the values).
5. Output: each present's picture (PNG + hash), optional resource checksums at points, the core's own timing lines.

## Bench tools on top

- **Compare** `victory tcompare <a> <b>`: per present exact hash and PSNR; per checkpoint resource checksums;
  first difference named (submission, list, call).
- **Test runner** `victory tbench <captures...>`: every capture through the core of the build, compared with the
  capture's reference and with the last good run; a known-failure list (`bench/known-failures.toml`: capture, check,
  reason) turns expected differences into "known", anything else is a failure.
- Built (crate `victory-bench`, host-tested; the app's commands are thin front ends):
  `victory tcompare <a> <b> [--floor <dB>]`, `victory tcompare --floor-from <c> <d> [--set-floor <capture>]`
  (floor = lowest PSNR of two plays minus 1 dB, written to `<capture>/floor.txt`; no file = exact), and
  `victory tbench <captures...> --out <dir> [--player "<cmd> {capture} {out}"] [--known <toml>] [--last <dir>]`
  (checks: play, reference.presents/.checksums, last.presents/.checksums; writes `bench-result.tsv` and
  `bench-report.txt`; exit 1 on any unknown failure).

## Milestones (each with its check)

1. **Journal and frame calls recorded**; `tplay --dry` parses everything and names any call it cannot read.
   Check: zero unread calls on a city capture; per-frame call counts equal the core's own counters.
2. **Player on the old core, no flush**: first picture. Check: runs to the end with no device error; picture
   recognisably the scene (history-dependent effects may differ).
3. **Flush**: check: the picture matches the reference present within the temporal noise found by playing the
   same capture twice (the comparison's own floor).
4. **Compare + test runner + known failures**: check: two plays of one capture compare equal (or within the floor);
   a deliberately broken build is caught.

## Risks to settle early (cheap measurements first)
- Same address layout in a fresh process under Wine (reserve before anything else maps there).
- Size: start image plus K frames of CPU writes (frame recorder: 4.7-5.1 GB card contents, 2.1-2.9 GB CPU changes per
  frame; disk has room, load time matters for a test runner).
- Calls whose meaning depends on time (frame pacing waits, fence polls): the player answers them from the capture.
