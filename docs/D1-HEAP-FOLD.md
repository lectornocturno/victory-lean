# D1: folding the title's view heap into the host's (design, not built)

Owner: the PM. Written 2026-12-01 from the census (`phase2-digest.md` section 50, run `d1-census1`). M = measured at
the house (300 s headless, new core, one run), I = inferred, A = assumed.

## The problem in one line

The title's shader-visible view heap has 1,245,184 slots; the host heap takes 999,742 title slots (1,000,000 less the
null slot and M3's 257 by-address views); every slot past that reads the null slot. At the house that is 2,150-3,530
draws and 350-410 dispatches a frame (M), among them the indirect-dispatch append counters' reset (digest 49).

## What the census found (M unless marked)

| Title slots (2,048-slot chunks) | Use |
|---|---|
| 0 - 0x20c82 (chunks 0-65) | Written, never inside a bound table: the slots shaders index themselves (135,921) |
| **0x21000 - 0x4ffff (66-159)** | **Never written: hole A, 192,512 slots** |
| 0x50000 - 0x537ff (160-166) | A small table block, used by tables every frame |
| **0x53800 - 0x57fff (167-175)** | **Never written: hole B, 18,432 slots** |
| 0x58000 - 0x12ffff (176-607) | The table ring: 432 chunks, all written, all bound as tables |

- Tables a frame: 25-48k (p50), past the cap 4.5-8.5k; chunks a frame 115-150; slots referenced a frame 57-96k.
- Live at once (union of slots tables referenced): 2 frames 114-192k, 4 frames 208-330k, 8 frames 371-555k.
- Chunk reuse: the ring turns in about 3 frames. Gaps between two uses of a chunk: 1 frame 8 %, 2 frames 55 %, 3-4 17 %,
  5-8 15 %, 9-16 5 %, more 1 %. Tables are handed out top-down inside a chunk (`...ffc0`, `...ff80`, digest 49).
- Shader-computed indices seen: 0x11 and 0x6ce3-0x1b755 (the H1 program's heap entries A and B), all in chunks 0-65.
  The census cannot see indices on the card; that every computed index lies below 0x21000 is **A** (supported by
  "written, never in a table" being exactly chunks 0-65 plus ~1.6k slots of the small block).
- The card: `maxResourceHeapSize` 32 MiB of 32-byte views, less vkd3d's reserve: about **1,041,450 views (I)**; the
  current probe tries 2^21, is refused, and falls back to 1,000,000.

## Option 1, simplest: a fixed fold (recommended to build first)

1. **Size the host heap to the card's most** (a binary search between 1,000,000 and 2^21 at device creation, as the
   probe does now with two values). Host title slots H = that less 258: about 1,041,190 (I).
2. **One fixed, piecewise map** title slot -> host slot: identity below H; title slots [H, 1,245,184) (about 204k)
   go into hole A, then hole B. About 7k slots of the holes stay spare (I, exact at the probe). Both holes and H are
   on chunk boundaries, so no table crosses a piece (A: tables never cross a chunk; counted, see 5).
   **Overturned (I1, digest 52, M):** tables do cross chunk edges. See "What the runs found" at the end.
3. **Where it applies**, all at places that already compute the value, nothing made per draw:
   - table bases: the user word a table gives the shader (`bind.rs` `user_word`, `RootType::Table`) is the folded
     byte offset;
   - the descriptor sync: a title slot's host slot is `fold(title)` (`HostHeap` `make`, `Book` by host slot, `slot_of`);
   - the translator: a heap index a shader computes (`lower.rs` `heap_index`, `fetched_index`, the descriptor
     choices) is folded in the shader, by one compare and select per piece, after the existing clamp; the pieces are
     constants given at device creation (in the shader cache's key, as the heap limit is).
4. **Two live title slots never share a host slot** because nothing shares: every title slot has its own host slot,
   except title slots inside the holes, which map onto the folded ring.
5. **Guards, counted on the descriptor line:** a title write into a hole slot (the fold would collide): the slot is
   not made, counted, an error line once; a table crossing a piece; a computed index at or past 0x21000 (the shader
   writes it to a counter page, as M3's faults). Any of them non-zero = the fixed fold does not hold for that
   content: go to option 2.
- **Risk:** the census is one scene. The shader-indexed region ends inside chunk 65 (1,155 of 2,048 written): if more
  content (the city) grows it into hole A, or the title writes the holes elsewhere, the fold's guards fire and those
  slots read null again (no worse than today, but visible). The spare is ~7k slots (I).
- **Size:** about one session: probe (small), the map and its use in sync, bind and the translator, guards, native
  tests (map, crossing, guard), the harness proof `heaps` with a folded heap, a card proof that a folded slot and a
  computed index read right; one house run with indirect dispatches on (the H1 hang test) and one with them off (cost).

## Option 2, if the holes are not free: title chunks mapped onto host chunks as they come into use

- Identity for chunks 0-65 and the small block; the 432 ring chunks share a host pool of about 418 chunks at the card's
  most (I) (at 1,000,000: 415).
- A ring chunk gets a host chunk at its first sight in a recording (translation: `bind` notes the table's chunk, per
  command, not per draw; a table base is translated where the list binds it: SetGraphics/ComputeRootDescriptorTable).
  The map entry carries the epoch of the last unlanded recording naming it; a host chunk is freed when that landing
  passes. The descriptor sync writes a title chunk's slots into its current host chunk; a chunk with no host chunk is
  not made until one is given (its slots are made at the give, from the title's records).
- **Two live title slots never share** because a host chunk is reused only after every list naming its last owner has
  landed.
- **What it cannot do:** shader-computed indices into ring chunks (A: none; guarded as in option 1), and a free host
  chunk when all are held. The ring turns in ~3 frames (M) and needs ~432 live chunks if 3 frames are in flight against
  ~418 host chunks (I): with more than ~2.9 frames in flight the pool runs dry, and waiting for a landing would be a
  sync point the mandate forbids. So option 2 needs fewer frames in flight than that, or option 1's larger heap too.
- **Size:** two to three sessions (the map and its epochs on the line's landings, the sync through the map, bind,
  guards, stress like the harvest's), plus the same proofs and runs.

## Recommendation

Build option 1 first: it is exact at the house with no new state, and its guards say at once if the holes stop being
free. Option 2 only if a guard fires in the city or on a desk drive. Neither copies descriptors per draw.

## What the runs found (D2 and I1, 2026-12-01; M)

- **Assumption A is wrong: the title's tables do cross chunk edges.** Built as designed, the fold has its seams at title
  slot 1,040,384 (identity to hole A) and 1,232,896 (hole A to hole B). No table has been seen to cross either in five
  house runs (D2's four, and I1's picture run on `main`). I1 started hole A a chunk later, which moved the second seam
  to 1,230,848, the edge of chunk 601. In both runs, tables crossed it: 122 and 181 a run, from about 60 s, e.g. title
  slots 1,230,843-1,230,859 (alarm 2). A crossing table's slots past the seam read other views.
- So a seam is safe only where no table is seen to cross. That is a fact about where this title's tables fall, not a
  rule. Any change to the layout (other holes, another heap size, another card, the city) needs alarm 2 watched.
- **Hole A is not wholly free:** the title wrote a view into its first slot (0x21000) once, in one of D2's four runs
  (alarm 1). The layout stays as built, and that slot reads null when it happens: a counted shortcut on the ledger.
- Option 2 (chunks mapped as they come into use) has the same exposure: a table crossing from one title chunk into
  the next would cross host chunks too. Its design must handle tables that cross chunks, by giving a crossing pair
  neighbouring host chunks or another way.
