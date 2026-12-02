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

## N2: the fold redone with everything on (2026-12-02; branch `n2-fold`, not merged)

M = measured at the house, I = inferred, A = assumed. Census runs: `n2-census1` (void: the census made the card
crawl), `n2-census2` (diag, 600 s, chain and indirect dispatches on; branch `n2-census`).

### How the title uses its heap with everything on (M, `n2-census2`, one run, 3,087 frames)

| Title slots | Use |
|---|---|
| 0 - 0x20806 (to chunk 65) | The shader-indexed pool's used part: written, never in a table. Its top differs run to run: 0x20806 here, 0x20c82 in D1's census, at least 0x2100d in `i2-chain1` (alarm 1 from ~66 s, frame ~1,420), 0x21000 once in D2's runs (~68 s) |
| 0x20807 - 0x4ffff | Never written, never computed into, never in a table **in this run**: the pool's unused top (I: the pool is chunks 0-159 and grows from the bottom) |
| 0x50000 - 0x537ff | The small table block (free gaps of 300-1,000 slots between its tables) |
| 0x53800 - 0x57fff | Hole B: never used |
| 0x58000 - 0x12ffff | The table ring, all used |

- Computed indices into either D2 hole: 0 lanes, by graphics, compute and the chain's programs alike (the census
  noted every lane whose index fell into a hole). Hole writes: 0. Alarms 0 / 0 / 0 all run.
- **Tables (57.6 M in the run, ~28k a frame p50, 50k max): the longest is 258 slots.** 2.62 M (4.6 %) cross a chunk
  edge; 219 edges are crossed, 216 of the ring's 431. A crossing table reaches at most 226 slots past the edge and
  starts at most 40 before it. Seams no table ever spans: 432 of the ring's 884,736 slots (the edges never crossed,
  in this run). D2's seams (1,040,384 and 1,232,896) were never crossed; 1,230,848 was (162 tables).
- So: "seams only where no table crosses" means betting on the ~half of chunk edges not yet seen crossed. A twin
  (below) makes any seam safe for every table up to 258 slots.
- `i2-chain1`'s hole use was not the chain's views as such (I2's reading): with the chain on, `n2-census2` saw none,
  and N1's `t5-keep` (chain on, main) had alarms 0 / 0 / 0. It is the pool reaching past its usual top in some runs.

### The layout built (`n2-fold`)

- **Twins:** behind each piece that another follows, the host keeps a second copy of the first 257 title slots past
  the seam; a table that starts in a piece and reaches up to 257 slots past its end reads on into the twin. Every host
  write of a slot's view goes to both (the key cache's copies, nulls, texture views, makes in place, eviction, strides).
  ~514 slots written twice. Nothing per draw.
- **Identity** to 1,040,935 (the room less the twin and the sink; the seam is off a chunk, the twin covers it).
- **Move 1:** title 1,040,935 + 18,175 into hole B (0x53800), its twin behind it in hole B.
- **Move 2:** the rest, title 1,059,110 - 1,245,183 (186,074 slots), into the **top of the pool**, 0x22926 - 0x4ffff.
  The pool keeps 0x0 - 0x22925 as its own slots (identity): 6,438 slots past D2's hole A start, 8,479 past
  `n2-census2`'s top. Growth into that margin reads right; past 0x22926 it fires alarm 1 (with its slots on the
  descriptor line) and, for computed reads, alarm 3.
- Alarm 2 now fires only for a table reaching past a twin (longer than 258 slots, or a missed twin write), or running
  from a piece into a hole inside it.

### The runs (M; diag, headless house, 600 s, chain and indirect dispatches on)

| Run | Switches | Frames | Alarms (hole writes / crossing / computed into a hole) | `null_tables` | Hole slots |
|---|---|---|---|---|---|
| `n2-fold1` | I2's seven + N1's texture room (10,240 / 9,216 MB) | 5,045 | 0 / 0 / 0 on every line | 0 / 0 | 0 |
| `n2-fold2` | I2's seven (as `i2-chain1`) | 5,866 | 0 / 0 / 0 on every line | 0 / 0 | 0 |

No card stuck, no Xid, the chain ran (`hang-chain dispatches 0`). Native: `victory-gpu2` 402, `victory-shader` 230,
`victory-proof` 3; mutations 11 / 13 native (the two left are equivalent: the last move always ends at the top) and
2 / 2 card (twin writes dropped: three table checks fail; the twin's strides word dropped: both strides checks fail). Card proof `heaps` (`n2-heaps1`): every `folded` check passes (39), among them a table across each
seam read through its twin, a record copied as bytes past the identity seam read through the twin, strides at both
slots, tables past a twin crossing; the one fail is the known `house` 1 ms gate. One fresh review (no missed twin
write; its five findings fixed before the runs).

### What must hold in the city for this layout (I unless marked)

1. **The pool's high-water stays below 0x22926** (141,606 slots; the house: ~133-137k, M across four runs). This is
   the weak point: the margin is 3-6 % of the pool's use, and the city has more distinct resources resident. Failing
   shows as alarm 1 (hole writes, with lowest / highest slot) and alarm 3 (computed reads into the moved block); those
   views read null, nothing else is touched.
2. No table longer than 258 slots crosses a seam (M: none longer seen in 57.6 M). Failing shows as alarm 2.
3. The title's heap stays 1,245,184 slots, the ring where it is, hole B unused (M at the house). Another heap size
   turns the fold off (logged), and the cap returns.

A city census (the old core's diagnostics build on a PM drive, or this branch's census) answers 1 before anything
larger is built.

### The larger design, brought up to date and sized (for when 1 fails)

**Option 2 (title ring chunks mapped onto host chunks as they come into use), with N2's numbers:**
- Identity for the whole pool, the small block and hole B (title 0 - 0x57fff, 176 chunks): pool growth up to
  0x50000 (2.4 x the house's use) is free.
- The ring's 432 chunks share host 0x58000 - room: 680,745 slots. Tables cross chunk edges (M), so each host chunk
  carries a twin of its title successor's first 257 slots: 2,305 slots a host chunk, **295 host chunks**.
- The ring turns in ~3 frames, ~115-150 chunks a frame (D1, M). Host chunks are held until every list naming them has
  landed: (frames in flight + the one being recorded) x ~144 chunks. One frame in flight needs ~288 (fits, thin);
  two need ~432 (does not). When the pool runs dry the mandate forbids waiting: tables read null (counted).
- The twins depend on the next title chunk's host chunk, so a give must also make the predecessor's twin from the
  title's records, and a reuse must refill it.
- Size: 3 sessions (map and epochs on the line's landings, sync through the map with twins, bind, guards, stress),
  plus proofs and ~3 runs. **Risk: dry with two frames in flight, which the house reaches (I).**

**Option 3 (new here): two host heaps, picked per draw.** Both hold title 0 - 0x57fff as themselves (pool, small
block, hole B), so computed indices need no fold. Heap 1 is title 0 - room as itself (today's unfolded heap). Heap 2
holds the ring's tail past heap 1 (204k slots) plus an overlap below it and the ring's first chunks after the wrap
(up to 476k slots together) in host 0x58000 - room. At bind, a draw takes the heap holding all its tables (arithmetic
on the user words already computed); a list changes heap with `SetDescriptorHeaps` when the next draw needs the other
(the user words are recomputed per draw already). The sync writes overlap slots to both heaps.
- No epochs, nothing runs dry, no shader fold; the pool is free to 0x50000.
- A draw whose tables lie further apart in ring order than the overlap (a table kept from more than ~1 frame earlier)
  cannot be served whole: counted, those slots read null.
- Costs (I): a second 32 MB heap (D2 measured that two heaps of the card's largest size are made); ring writes in the
  overlap twice (with ~1 frame of overlap, ~35 % more ring writes on the sync workers); heap switches inside lists
  (cost on vkd3d unmeasured: one harness case first).
- Size: 2 sessions (heap pair and selection at bind, sync to both, the switch, guards, proofs incl. a switch-cost
  case), plus ~3 runs.

**Recommendation for the larger design:** option 3 before option 2. Option 2's pool runs dry at two frames in
flight; option 3 has no dry case and keeps the pool whole. Both only if the city census says the pool outgrows the
fixed layout.
