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

## Format (milestone 2, format 2)

Files in the capture folder: `calls.bin` (record stream), `image-<w>.bin` (start image of window `w`), `blobs/<blake3>.bin`
(shader containers), `reference/present-<nnnn>.png` + `reference/presents.tsv`, `window-<w>.txt` (recorder's counts).
Reader: `victory_gpu::tcapture::read` (`victory_hle::tcapture::read`): `open(dir)` → `Reader` (`methods`, `tables`,
`next()` → `Record`), `image(dir, w)` → `Image` (`chunk_runs(i)` for bytes), `references(dir)`, `dry(dir)`.

`calls.bin`: header (`VTCAP002`, version, method keys, tables), then records `u32 len | u8 type | u64 seq | ...`
(little endian; `seq` is one global order):

| type | body after seq | meaning |
|---|---|---|
| 1 CALL | thread u32, table u16, slot u16, method u16, flags u8, nargs u8, args u64[], nblobs u16, (tag u16, len u32, bytes)[] | as M1 (`schema.rs`); `CreateDescriptorHeap` copies 32 B (description + placement); `PresentX` planes 72 B each (retail layout) |
| 2 RETURN | (no seq: the call's) rax u64, nouts u8, (arg u8, value u64)[], blobs | out `0xfe` = GPU address of a resource made, `0xfd` = fence value address |
| 3 NOTE | thread u32, kind u8, a..d u64 | `Note` in `tcapture.rs`; 12 `reserved` = every `XMemVirtualAlloc` (pool placeholders too): at, len, kind / protect (bit 63: no address passed), flags; 13 `released` = the title's `VirtualFree` |
| 4 MARK | kind u8, window u32, frame u32, core u64[4], time_ns u64, core_frame u64 | start / present / end of a window |
| 5 DIRTY | window u32, frame u32, pages u64, parts u64 | the core's own count (M1), before each submission |
| 6 IMAGE | window u32, bytes u64, stall_us u64 | `image-<w>.bin` written; comes right after MARK start |
| 7 WRITES | call_seq u64, thread u32, window u32, frame u32, why u8 (1 submit, 2 CPU fence signal), n u32, (address u64, len u32, bytes)[] | title memory that changed since the last point, whole 4 KiB pages; apply before call `call_seq` |
| 9 CARD | call_seq u64, thread u32, window u32, frame u32, n u32, (address u64, len u64)[] | title memory the old core put card results into since the last point (landings, copies back), before that point's WRITES: WRITES pages overlapping it hold the recorded card's results |
| 10 UPLOAD | call_seq u64, thread u32, window u32, frame u32, n u32, (alloc_seq u64, address u64, len u32, bytes)[] | upload blocks (`AllocateUploadX`: core memory outside title memory; from the pre-roll on, so the first point carries the replayed lists' blocks) the title wrote since the last point, each whole; `alloc_seq` = the `AllocateUploadX` call, `address` = its recorded result; write into the player's block before `call_seq` |
| 11 OPEN | window u32, n u32, (list u64, state u8 (1 open, 2 closed, 3 incomplete), reset_seq u64)[] | right after MARK start: lists whose pre-roll calls the player replays first, from `reset_seq` on |
| 12 HEAP DATA | call_seq u64, thread u32, window u32, frame u32, n u32, (address u64, len u32, bytes)[] | other data in the pages of descriptor heaps that changed since the last point (below), in 16-byte pieces joined into runs, each run in one heap or in none; write raw after that point's SLOTS |
| 8 SLOTS | call_seq u64, thread u32, window u32, frame u32, n u32, slot records | descriptor slots changed by title CPU code, decoded; write before `call_seq` |

Slot record (`slot.rs`): handle u64, kind u8, payload: 1 CBV (address u64, size u32), 2 SRV (resource u64, has u8, desc
u32[10]), 3 UAV (resource, counter u64, has, desc u32[10]), 4 sampler u32[13], 5 console sampler u32[27], 6 placed view
(unordered u8, resource desc u32[14], view desc u32[16]), 7 RTV / 8 DSV (resource u64, has u8, desc u32[6]), 0 empty,
9 null (bytes that are no old-core record: the old core reads a null descriptor; first 16 B), 0xfe stale (named a released resource), 0xff unknown (an old-core record not decoded; must not occur).

Cost (house, M, `p1/m2/house1`): start image 7.8 GB (12.1 GB spanned, zero pages skipped), 3.6 s stall; each point
hashes all of it (~0.57 s, 13-17 s per frame), so windows are slow but complete; CPU writes ~320-365 MB per frame.
Pre-roll: `go` starts a pre-roll at the next present; the frame after it is recorded whole (calls flagged
`FLAG_PREROLL` = 32, journal-class calls and freeing releases stay unflagged journal calls), and the window (image,
MARK start, OPEN) begins at the pre-roll's present. Lists begun in that frame and not submitted by then are named in
OPEN; replay their pre-roll calls before the window's. Each window point holds every other title thread still
(suspended where it runs title code or ntdll) from before the hashing until the submission is drained, so a point's
WRITES are what the card reads; a watchdog lets them go after 4 s (60 s for the image).
Outside windows the journal no longer has view writes (`Create*View`, samplers, `CopyDescriptors*`), `Map`, nor
repeated `GetGPUAddressX` of one fence: the start image's slot table and fence table carry their state.

`image-<w>.bin`: `VTIMG001`, u32 version, then chunks `tag u32 | len u64 | body`, ending with tag 0. 1 info (window,
core_frame, time_ns, stall_us, idle u8, rounds u32, queued u64); 2 reservations (at, len, kind u32, protect u32, flags
u64, placeholder u8); 6 committed ranges (at, len, protect u32); 3 sections (id, bytes); 4 page mappings (at, len,
section, offset); 5 memory (at u64, pages u32 of 4 KiB, origin u8 (0 reservation, 1 resource/heap memory, 2 page
mapping), bitmap, the bytes of the pages set in it; a section page shown at several addresses is stored once, at
one of them); 7 descriptor heaps (object, kind u32, count u32, flags u32, increment u32, start u64); 8 slot table
(n u32, slot records); 9 fences (object, address, value); 10 resources/heaps (object, kind u8, GPU address, core
memory bytes); 11 unreadable ranges (at, len, reason u32); 12 texture (milestone 3, below); 13 other data in heap
pages (n u32, (address u64, len u32, bytes)[]: every 16-byte piece that is not zero and no record; right after the
slot table). Unknown tags: skip.

Descriptor heap memory travels as slots only: no memory chunk (any origin) and no WRITES run covers a 4 KiB page
that holds any of a descriptor heap (edge pages included). What those pages hold besides the old core's records
travels as "other data in heap pages" (image chunk 13, record 12; captures from house8 on): the title keeps constants
and small buffers in the memory of its large view heap (in house7's image 79,071 of 134,982 constant buffer views
and 156,321 placed buffer views point into it), a record takes 16 bytes of a 32-byte slot (48 of 128 for target
views) and the title's bytes may lie behind it, and a heap's edge pages hold whatever lies beside the heap. The
recorder zeroes the records (slots that begin with a record tag) in a copy of the pages and compares the rest piece
by piece with the last point. A "null" slot record still carries the first 16 bytes only, as before; older captures
(no chunk 13) read and play as they did, with nothing in heap memory but descriptors. Cost: one copy and compare of
the heaps' pages per point (about 40 MB on the house). Milestone 3 (flush), in the image after the memory chunks: memory chunks of origin 3 = title pages with the dwords the card wrote and title memory
does not have yet, overlaid (from copies in the card's memory: card side against CPU side, minus what the CPU side has
newer; copies in the PC's memory cannot tell stale from written and are not used); apply after the others. Chunk 12, one per texture the old core never fills from title memory
(render target, depth, unordered access) that has a host copy: object u64, title format u32, host format u32,
dimension u32, width u64, height u32, depth/array u32, mips u32, base u32 (title level of host level 0), nsub u32;
nsub × (level (title's), slice, plane, width, height, depth, row_bytes, rows per slice, 0, bytes u64); then each
subresource's texels, rows packed. Cost (house, `p1/m3/house2`): 1348 copies compared (1.06 GB), 22.4 MB of pages differ; 654 textures, 988
subresources, 1.69 GB; 3.4 s, start stall 7.1 s (3.6 s without). Reader: `Image::textures`, `Image::texture_sub(t, s)`. Player: write them with
`victory_gpu::tcapture::preload_texture(resource, level, slice, plane, row_bytes, rows, depth, &texels)`.

`reference/presents.tsv`: `# hash=blake3`, header `n frame w h format hash`; one line per present of the window
(n 1-based, frame = core present count, format = DXGI number); hash over the read-back pixels with rows packed
(`w * bytes per pixel`, no pitch padding). PNG: 8-bit RGB, full size (8-bit and 10:10:10:2 formats).

## Player

`victory tplay <capture> [--frames a..b] [--out <dir>]` (core chosen at build time, as the core itself):

1. Reserve the captured title address ranges first (fresh process, same layout); recreate sections and views
   through the OS layer's own paths.
2. Create the device through the outward surface; run the journal (objects at their recorded addresses, released
   ones released). Calls whose objects are gone before the start point are skipped as a block.
3. Load the start image; preload flushed texture contents; write descriptor slots (a slot the run's core read as
   nothing, kinds empty / null / stale, is made empty through the device, not left as it was). The pre-roll's own
   view-writing device calls are not played: the image's slot table is their outcome.
4. Replay the open lists' pre-roll calls (OPEN) **after** the image, then wait until the core has translated them,
   then play the releases recorded during the pre-roll.
5. Run the frame calls on one thread, each when its return record comes, applying the CPU writes before each
   submission / signal. Title fences are waited on as the title did (the capture holds the values).
6. Output: each present's picture (PNG + hash), optional resource checksums at points, the core's own timing lines.

Order rules of the play (each counted in `play.txt`; the switch in brackets turns one off for a comparison play; all
are read once at the start, and `play.txt` lists the ones set):

- Open lists after the image (`TPLAY_OPEN_BEFORE_IMAGE`: where the capture names them, the old order, which also
  plays the pre-roll's view writes). The old core copies target views at the list call; with empty heaps every
  target was dropped.
- Target views from the call (`TPLAY_NO_CALL_VIEWS`): a list call that names a render target or depth handle carries
  the view the handle held; the player writes it at the handle (`CreateRenderTargetView` / `CreateDepthStencilView`)
  right before the call.
- Translator idle before descriptor state changes (`TPLAY_NO_XLAT_WAIT`): the old core reads table entries when its
  thread translates a draw, after the call. The player waits for `victory_gpu::translator_idle()` (nothing handed
  over waits or runs; an open list's last piece does not count) after the pre-roll replay, before a point's records
  (WRITES, SLOTS, UPLOAD, CARD), before a fence wait and before a present. 300 s cap: the play ends, failed.
- Fence polls behind earlier submissions (`TPLAY_NO_POLL_HOLD`): a fence `GetCompletedValue` /
  `SetEventOnCompletion` is held while an `ExecuteCommandLists*`, a queue `Signal*` or a fence `Signal` with a
  smaller sequence number has not returned, and later calls on that fence behind it; played right after that call.
  Not behind a present. A held call's point records (WRITES, SLOTS, ...) are applied where its return was read, not
  where it is played.
- `SetEventOnCompletion` is waited on only for a value the start image or a signal played so far gives the fence;
  an event for a later value is counted ("events asked for at a value not yet signalled") and not waited on.
- Fence waits go on while the core moves (a job begun by its line, the translator at work, the fence's value
  changed); given up after 60 s with nothing moving or 300 s in all. A wait given up is an error (the play goes on,
  ends after the third, and fails).
- Token guard (`TPLAY_NO_TOKEN_GUARD`): places lists write bottom-of-pipe values to are left out of WRITES pages,
  for this play's card to write.
- `TPLAY_PREROLL_VIEWS`: play the pre-roll's view writes in the journal pass as before.
- Slots ahead (`TPLAY_NO_SLOTS_AHEAD`): a point's SLOTS record holds what the title's own code wrote since the point
  before, and the title wrote it before the list calls that name those slots as tables. The player writes the record
  where the call of the point before it is read (calls are played when they return, and other threads' list calls
  return before a submission does), after a translator wait, and again at its own point. Without it most table sets
  of a window frame read the slots as they were before.
- `TPLAY_SKIP_DRAWS=<a>-<b>[,...]` (test only): draws and dispatches with a recorded sequence number in a range are
  left out, to find the pass a wrong picture comes from. `TPLAY_NULL_BYTES` (test only): slots held as "null" get the
  16 bytes the capture kept of them written raw.
- Textures picked by index at once (`TPLAY_NO_TEXTURES_NOW`): `tplay` sets `VICTORY_BENCH_TEXTURES_NOW=1` for the
  core (bench only, `crates/victory-gpu/src/bench.rs`). The old core brings the textures shaders pick by index to
  the card over many frames (a slot is due 4 to 8 frames after it was written, a pass uploads within a budget, a slot
  shows its texture a pass later); a game run has had those frames when a capture starts, a play has not, and its
  surfaces read no texture (black geometry under a right sky). With the switch the first pass takes every queued
  slot and the slots show their textures before it ends.
- `TPLAY_COMPARE_TEXTURES=<n>` (test only): before the window's n-th present every texture of the start image is
  read back (`victory_gpu::tcapture::read_texture`) and compared with the image's texels, one `texcmp` line each
  (bytes that differ, mean byte difference, zero bytes in the play and in the image): which targets the play's own
  frame left unlike the run's frame before.
- `TPLAY_NO_PRELOAD=targets` (own-work probe; also a list of title objects in hex): the textures the window's
  presents show are not preloaded, so a picture can only come from the play's own work.

A play fails (exit status) on a device error, a fence wait given up, or a translator wait at its cap. `play.txt`
also counts table entries used without a view, constant buffer views refused for alignment (the core's counters,
`victory_gpu::view_faults()`), and submitted lists with no recorded call.
Other data in heap pages is written raw: the image's after its slots (before the open lists are replayed), a
point's with the point's records after its slots (the core reads such data when a list runs, as it reads constants,
so the point is in time; `TPLAY_HEAP_DATA_AHEAD` also writes it ahead with the slots, `TPLAY_NO_HEAP_DATA` leaves it
out). Bytes in a heap go where the play's heap is; bytes beside a heap only into title memory the player holds
(counted as refused otherwise). With such a capture, a slot the player makes empty keeps what lies behind its
record's place. Captures before house8 lack this data: views that read heap memory read nothing in their plays.
Open: state of the old core's own that a play starts without. The stand-in for the indirect light
(`crates/victory-gpu/src/ambient.rs`) keeps the light of visible surfaces from the frame before and a slow mean in
buffers of its own; a play's first frame has neither, so its indirect light is missing or low (walls in shade dark)
and the second frame is closer. The capture carries what crosses the title's boundary, not this.
The table entries without a view a two-frame play still counts are of lists recorded after the window's last
point (the next frame's, never submitted in the window): their slots would come with a point the capture does not
have.

Player builds are separate from game-run builds: linked at a high image base
(`EXTRA_RUSTFLAGS="-C link-arg=/BASE:0x7ff700000000" scripts/build-victory.sh <tree> <name> diag`). A game run has
`victory.exe` at the default base (0x140000000) and title memory starts right after its image, so a player at the
default base sits on the first pool. `tplay` refuses to play when its image overlaps captured title memory; `tbench`
refuses a default-base exe; game runs keep the default base. The wrapper `p1/tplay.sh` (lock, 4070 filters, memory
cap, card-lost watch) runs from a scratch folder so vkd3d-proton's pipeline cache never lands in a source tree.
`tplay` sets `VICTORY_THIN_THREADS=1` unless given: with the core's eight translation threads plays lost the card
intermittently (the old core's own fault), with one they played clean and bit-identical. A play that makes no
progress for 120 s ends with `DXGI_ERROR_DEVICE_HUNG`; `tbench` retries a play whose card was lost (`--attempts`,
default 3) and lists each loss as `play.attempt-<n>  loss`, apart from picture failures.
`tplay` plays window frame 1 by default (`--frames all` or `a..b` for more): later frames still lose the card on
the old core. `VICTORY_WAITLOG=<file>` writes every wait and signal of the title queues' line as it is queued and as
it passes, with the player's submissions, written through so a loss leaves the last wait that never passed.

## Bench tools on top

- **Compare** `victory tcompare <a> <b>`: per present exact hash and PSNR; per checkpoint resource checksums;
  first difference named (submission, list, call).
- **Test runner** `victory tbench <captures...>`: every capture through the core of the build, compared with the
  capture's reference and with the last good run; a known-failure list (`bench/known-failures.toml`: capture, check,
  reason) turns expected differences into "known", anything else is a failure.
- Built (crate `victory-bench`, host-tested; the app's commands are thin front ends):
  `victory tcompare <a> <b> [--floor <dB>]`, `victory tcompare --floor-from <c> <d> [--set-floor <capture>]`
  (floor = lowest PSNR of two plays minus 1 dB, written to `<capture>/floor.txt`; no file = exact), and
  `victory tbench <captures...> --out <dir> [--frames <a..b|all>] [--min-presents <n>]
  [--player "<cmd> {capture} {out} {frames}"] [--known <toml>] [--last <dir>] [--reference-db <dB>]` (checks: play, reference.presents/.checksums, last.presents/.checksums; writes
  `bench-result.tsv` and `bench-report.txt`; exit 1 on any unknown failure).
- Thresholds: plays of one capture are compared with each other at the floor (`floor.txt`; none = exact), and so is
  `last.*` (the last good play of the same core). The reference comes from the live title run, whose timing differs
  from a play's, so `reference.presents` is a sanity check: PSNR at least 30 dB (`--reference-db` for the run, else
  `<capture>/reference-db.txt`, else 30), over the reference presents within the frames asked for.
- Frames: `--frames` (default `1..1`) is given to the player (`tplay --frames`; a `--player` command takes it as
  `{frames}`, and must hold that word when `--frames` is given; a `--player` without it and without `--frames` is
  held to `all`). A play of `a..b` produces presents 1 to `b`. Every
  reference present up to `b` (all of them with `all`) must have been played: one that was not fails
  `reference.presents` ("missing in a"); only reference presents after `b` are left out, counted in the detail
  line. The `play` check also fails when the play produced fewer presents than `--min-presents` (default: the
  capture's reference presents with `--frames all`, else `b`, or the reference's count if that is less), whatever
  its exit status. So a play that stops after present 1 cannot pass a bench asked for more.
- A broken core for the "broken build is caught" check, without a patched tree: `VICTORY_BENCH_BREAK=draws` in the
  play's environment (test only, read once, off by default; `crates/victory-gpu/src/bench.rs`) leaves out every
  second draw and dispatch of the translated lists; `draws:<n>` starts at the n-th picture. Present 1 is the start
  image's preloaded picture on some captures, so the check needs a play of at least two frames
  (`--frames all`).
- Wrappers, versioned: `scripts/p1/tplay.sh`, `tbench.sh`, `vtool.sh` (lock, card filter, memory fence through
  `scripts/heavy.sh`); `tbench.sh` passes its arguments to `tbench` unchanged.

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
