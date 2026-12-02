# Title memory and the card: the facts, as a balance

Written 2026-12-02 for a design session on the memory layer. This page holds measurements and stack facts only. It
proposes no design and carries no rules from earlier plans. Where an earlier plan forbade something, that is not
repeated here: a designer is free to use any mechanism the facts allow.

Labels: **M** measured, **R** read from code, **I** inferred. House = the headless house scene (the light case).
City figures come from the old core on a desk drive. Runs are under `/mnt/M.2/gta6/victory-linux/runs/`.

## 1. The problem in one paragraph

On the console, the title's CPU and its graphics chip share one memory. The title writes buffers with the CPU and
the chip reads them; the chip writes some buffers and the CPU or the chip reads them later. Here the card is a
separate device with its own 12 GB. Card reads of PC memory cross the bus and are slow (section 5). So the bytes
the card reads have to be on the card when it reads them, and the bytes the card writes have to reach whoever
reads them next. The memory layer is whatever makes that true. Its cost is the subject of this page.

## 2. The balance: what has to be where, by when

Per frame, house (city in brackets where known).

| Flow | Size | Source |
|---|---|---|
| Title submissions, each needing memory as of its own submit call | 17 (26) | M, old-core census |
| Sends to the host queue on the new core | 36 | M, `rv-base` |
| Distinct 64 KiB pages the CPU wrote in memory the card reads | 620-650 (825, max 1,160) | M, old-core census |
| ... of which in page-pool views (not write-watchable) | ~287 (~493) | M |
| Dirty 4 KiB parts per written 64 KiB page | 6.4 (7.3) | M |
| Title-to-card volume as whole dirty pages | ~42 MB at 64 KiB units, ~31 MB at 4 KiB (54 / 48) | I from M |
| Title-to-card volume the new core sends | 45 MB | M, `rv-base` |
| Dirty pages one submission's draws read | mean 25, max ~400 (22 / ~520) | M, old-core census |
| Card results the title side must see | 3.1 MB stored (new core); 12 MB stored of 41-45 MB fetched (old core) | M |
| Memory a writable view covers, so the card may write it | ~500 MB a frame summed over submissions | M, new core |
| Pages both the CPU and the card write within a frame | <= ~1,170 pages of 4 KiB, <= 4.8 MB | M, upper bound |
| Pages ever written by both (settles after the first minute) | ~78 MB | M |
| Remapped 64 KiB pages | 117 (664); inside title buffer objects 0 (0.1) | M |
| CPU writes of single values the card waits on | 105 (171), on 7 pages | M |

**What the balance says (I).** The bytes that must move are small: about 50 MB up and 3-12 MB down, a few
milliseconds at memory speed. The work is in two other places: finding which bytes changed, and doing that once for
every submission that needs them. Declared-writable memory is about 100 times what the card really writes.

## 3. Hard requirements (each shown by a failure)

1. **A submission must see title memory as of its submit call.** With memory arriving one sync pass late, the card
   hangs within about ten frames in settled gameplay, in the same three title compute programs both times, and during
   loading if late from the start (M, `rig-*`, `rig2-*`, 4 runs). Not separated: lateness alone, or the changed
   pairing of sync work with batches.
2. **Card results must be in title memory before the title is told the work is done.** A title store made after
   "done" and before the results land is otherwise lost (M: 8 of 8 in a native test; ~1 KB a minute at the house).
3. **A page both sides write must keep both sides' bytes.** Sending a title page whole over the card's copy undoes
   card writes on the same page (M, harness).
4. **A title store of the value a location held before the card changed it must still reach the card** (a counter
   reset, a memset). A diff against "what was last sent" misses it unless card writes are followed too (M, harness:
   8 of 8).
5. **One physical page shown at several addresses is one memory.** A card write through one address must be seen
   through the others (R; the title maps pool pages at several addresses, 7.1 addresses on average for the shared
   pages visited in a frame, M).
6. **Whoever reads card results on the CPU must get them** (M, old-core read trap, ~40 % of result bytes covered):
   - the 7 value pages (frame tokens), read and written by the title;
   - results of the title's own copy commands into memory no title buffer covers: ~4 MB a frame, read heavily by
     eight title threads;
   - three 128 KiB shader-result buffers, city only, copied out whole by title threads;
   - most other shader results are written over by the title's CPU and not read.
   Card results in page-pool views were not trapped.

## 4. The memory itself

| Class | Size, house | Who writes | Notes |
|---|---|---|---|
| Title buffer objects | 1.04 GB, 3,921 buffers (old core: 1.19 GB of copies) | CPU and card | Every card write is here (M, both cores, house and city) |
| Loose memory (no title buffer object over it) | 2.34 GB and rising ~1 MB/s (old core in place: 1.4 GB; city 1.7-2.0 GB) | CPU only | The card reads it; it has never written it (M) |
| Texture memory | separate | CPU | Its card copy is a host texture; uploads follow dirty pages |

- Of the title's 1.14 GB of buffer extents, 0.84 GB is page-pool view memory (M, old core).
- Card memory: 12.28 GB, the system's budget for the process ~11.1 GB, the desktop holds ~1.1 GB. Textures want
  ~5.1-5.7 GB at the house and already churn in the city (M).

## 5. What the card pays for where memory sits (M, 2026-12-02, one run per arm)

Card timestamps around every send; "ours" is the core's own passes; the rest is the title's lists.

| Title memory served from PC memory | Card time a frame | Ours | The title's lists |
|---|---|---|---|
| none (`rv-base`) | 41.6 ms | 10.4 | 31.2 |
| loose, 2.5 GB (`rv-pc-loose`) | 52.8 | 12.7 | 40.1 |
| buffer objects, 1.0 GB (`rv-pc-buffers`) | 169 | 46.4 | 123 |
| everything, 3.4 GB (`rv-pc-all`) | 172 | 47.4 | 125 |

- The card reads PC memory at ~27 GB/s: +35 ms for each GB it reads a frame, about 23 times worse for scattered
  reads (M, harness).
- So buffer objects have to be on the card. Loose memory in PC memory costs ~9-11 ms of card time at the house and
  frees 2.5 GB of card memory.
- The old core's card time is ~44 ms a frame (I, from 95 % utilisation of a 47 ms frame), with loose memory in PC
  memory.
- Not separated: the cost of moving only the tiles the card really writes.

### Where the title's 31 ms goes (M, `rv-profile2`, timestamps inside the title's lists on every 8th frame)

The profile sums to 31.8 ms a frame against 31.6 ms by the send timestamps, so nothing is hidden between lists.

| Inside the title's lists, per frame | ms | Share |
|---|---|---|
| Indirect executions (3,930 runs of one pipeline) | 17.9 | 56 % |
| Direct compute dispatches (709 runs) | 9.9 | 31 % |
| Direct mesh and vertex draws | 2.2 | 7 % |
| End of each list: textures back to rest, clamp scratch (191 lists) | 1.3 | 4 % |
| Copies, barriers, clears | 0.4 | 1 % |

- **About two thirds is compute** (I: the direct dispatches, plus ~63 % of the indirect time by the largest 60
  entries), about 28 % geometry, about 5 % list plumbing.
- **It is flat:** the largest single program is 4 % and the largest 23 entries are 42 %.
- **It is many small pieces:** ~6,400 runs of one pipeline a frame in 191 lists, about 5 microseconds each on
  average.
- **The card is not working hard while busy:** it draws ~78 W at 38-41 % busy against a 285 W rating (I).
- Not known: how much of the compute time is the title's real work and how much is the translated form of its
  programs. That is a card-side question, separate from the memory layer.

## 6. What this stack does and does not allow

- **Finding CPU writes.** Kernel write watching works on private memory: one call asks and resets a range, 4 KiB
  bits. Page-pool views cannot be write-watched: they are guarded read-only and a fault handler opens them
  (R, both cores). Both are Wine calls and get slower with more threads (M). A page scan through the native helper
  is predicted to save 0-4.3 ms a frame for write watching and to lose for guards (14.3 GB of views to walk) (I,
  microbenchmark).
- **A reserved (tiled) buffer with 64 KiB tiles bound from heaps works**, soaked with no driver lines; rebinding
  tiles works and is soaked in the harness, not in the city (M).
- **Tiles can come from PC memory** (custom heaps, pool L0): CPU writes are seen at the next submission, card
  reads and plain stores work, card and PC tiles mix in one buffer (M, harness; and 300 s in the game, picture not
  checked). An upload heap is card memory here.
- **Title memory opened in place as a host heap** (`OpenExistingHeapFromAddress1`) works for card reads at 1.4-2.0
  GB in the old core, opened in slabs (4.2 ms each) by section offset so aliases are one page. It has never been
  card-written. Tile mappings into such a heap are untested here.
- **Card memory mapped at the title's addresses** (placed mapping) was tried on 219 MB: +4.1 ms a frame in light
  views and it reliably sets off a driver address-mapping fault that also appears, rarely, without it (M, 3 runs
  each way). Bursts of mapping changes are the suspected trigger: allocate once and keep where possible.
- **Card-side buffer copies** work at list position and need barriers in both directions (M).
- **A raw view of 4 GiB reads zeros**; 4 GiB less 64 KiB and smaller work (M).
- **Copy rates:** dirty pages through a ring in card memory, 45 MB in ~0.7 ms of card time (M). A card pass
  comparing two copies reads ~65 GB/s in the game (M).
- Telling a fence at submission while the card still runs faults the card (M).

## 7. The two designs that exist, and what each costs

Neither is the answer. Both are instrumented, which is why the balance above exists.

### The old core (`crates/victory-gpu/src/`: `shadow.rs`, `watch.rs`, `inplace.rs`, `land.rs`, `safecopy.rs`)

- Title buffer objects get a card copy (cap 1.28 GB); loose memory is read in place from PC memory, untracked.
- At translation each binding records the range it reads. Before each submission, on one thread, the dirty parts of
  those ranges are copied up.
- Card writes are found by hash passes on the card before and after the lists; flagged 64 KiB pieces are fetched
  and merged into title memory on 4 threads, and only then are fences and values told.

| House, per frame (M) | ms |
|---|---|
| The one submit thread, worked | 42-45 |
| ... asking write watch (264 calls over 1.56 GB) | 2.6-4.4 (two figures in the record) |
| ... page-pool guard changes | 5.3 |
| ... merging title writes under card writes in flight | 5.6 |
| ... copies to the card | 10.3 |
| ... walking recorded ranges (14,114 spans, 93 % finding nothing) and planning | 13.5 + 7.8 |
| Bringing card results back (own thread) | 22 |
| Hash passes on the card | 5.6 (7.3 on a city frame) |
| Frame p50 / card utilisation / process memory | 47 / 95 % / 30 GB |

Known gap: a title store, made while a batch is in flight, of the value the card's copy already held.

### The new core (`crates/victory-gpu2/src/memory/`)

- One reserved buffer on the card keyed by title address holds everything any view or buffer names: 3.4 GB, bound
  once, never released. Each address of a shared page has its own tile.
- A worker finds every dirty page of everything bound and copies it up, about 30 times a frame; each submission
  waits for a pass begun after its call.
- Memory a writable view covers is diffed byte by byte against a CPU copy of what was last sent. Card writes are
  found by a card pass comparing against a second card copy, read back, and stored into title memory.

| House, per frame (M, `rv-base`, `p2-ctl1`) | ms |
|---|---|
| The sync worker, serial | 101 |
| ... write watch / guards | 10 / 9 |
| ... byte diff of card-writable tiles (42 MB, 1.2 M changed runs) | 61 |
| ... plain copies of other dirty pages | 2.5 |
| ... finding and queueing card results, joining helpers, the rest | ~18 |
| Beside it: descriptor sync (113k slots) and texture uploads | 20 |
| Storing card results into title memory (own thread) | 27 |
| Title threads waiting on the layer's locks, summed | 96 |
| Our card passes (compare 5.2 of it, over 498 MB) | 10.4 |
| Frame p50 / card utilisation / process memory / card memory | 102 / 38 % / 17 GB / 93 % of budget |

- Half of the 1.2 M changed runs are a card result stored through one address of a shared page and found again at
  the page's other addresses; the other half are title stores into memory a wide writable view covers (M).
- Known gaps: a card write through one address of a shared page is stale at the others until it has gone through
  title memory; an unexplained failure in ~0.1 % of stress runs.
- The parts outside the memory layer hold: its submit thread works 1.6-2.0 ms a frame.

## 8. Each layer has its own number

The frame is about the largest of: the memory path, the card, the title's own threads. A design is judged by its own
term, which reads the same whoever paces the frame.

| Term | Today, house | Notes |
|---|---|---|
| Memory path (serial work every submission waits on) | 101 ms; 20 ms beside it | The subject of the design |
| Card | 41.6 ms (31.2 the title's lists) | Section 5 |
| The title's own threads, not waiting on us | <= 19 ms parked in the city (M, old core) | |

Arithmetic from measured parts of the two cores gives 15-25 ms for the memory path (I): write watch 2.6-4.4, guards
5.3, reconciling 5.6, copies 2.5, with range bookkeeping on the translation threads. Nothing has run them together.

## 9. Not measured

| Missing | Cheapest way |
|---|---|
| Which dirty pages each submission can read, on the new core | A counter at translation; the old core's figure is in section 2 |
| How hot each region is for card reads | The PC-memory switch per region (`VICTORY_MIRROR_PC`, diagnostics branch) |
| Anything about the new core in the city | A desk drive |
| What paces the frame once the memory path does not | The first working slice of a new design |
| The cost of moving only really-card-written tiles to PC memory | A per-tile version of the switch |
| Whether the title's compute time is real work or translation overhead | The largest compute programs, translated form against the console's, by hand |

## 10. Clarifications (added after both designers had read sections 1-9; their designs used the text above)

Both designers were asked what was unclear. Their points, answered from the record:

- **"~31 MB at 4 KiB units" (section 2).** Only write-watched memory can be taken in 4 KiB parts; page-pool views
  stay whole 64 KiB blocks. ~287 view blocks x 64 KiB = ~18 MB, plus ~350 watched pages x 6.4 parts x 4 KiB = ~9 MB:
  about 27 MB, recorded as "at most ~31".
- **Copy times and their volumes (section 7).** New core: the 2.5 ms of plain copies moves nearly all of the 45 MB
  sent a frame (the byte-diffed tiles go as ~6 MB of masked records, counted apart): about 18 GB/s into a ring in
  card memory (M, `rv-base`). Old core: 10.3 ms for ~37 MB, copied twice on the way (to a PC-side copy, then to
  send memory) (M).
- **Our 10.4 ms of card passes, split** (M, `rv-base`): compare 5.2, argument clamps for indirect executions 2.5,
  copying results out 1.65, page copies 0.7, applying masked records 0.17.
- **What is fetched to store 3.1 MB** (M): 38 MB a frame is copied to PC memory, of which found blocks are ~5.5 MB
  (21.6k blocks of 256 bytes); the rest is a fixed-size copy of the compare's output buffer, once per pass.
- **Copies into loose memory against "the card never writes loose memory" (sections 3 and 4).** Both hold: the
  title's copy commands whose destination no title buffer covers are run on the CPU by both cores, so their results
  are CPU stores. No shader or card-side copy has written loose memory.
- **Which count matters: 17, 30 or 36 (section 2).** The title makes 17 submissions a frame; that is the number of
  deadlines. The new core runs ~30 sync passes because it asks one at the front of each of its five title queues
  and one more behind every batch that wrote. 36 is its sends to the host queue, some carrying only its own work.
- **One heap tile at two places of the reserved buffer** works in the harness: both places read the same bytes,
  with card and PC tiles (M). It has not been run under the game's remaps.

## 11. Corrections from the review (`MEMORY-DESIGN-REVIEW.md` section 4; the designs used the text above)

- **Card memory the layer holds:** the copy of title memory is 3.5-3.6 GB bound and the compare's reference 0.98 GB
  (13,604 of its 16,384 slots), not 3.4 + 0.6 (M, `rv-base`). The 0.6 was an earlier figure, from before the
  compute chain and indirect dispatches ran.
- **Section 2's dirty-page figures are the old core's and cover title buffer objects only.** Its loose memory is in
  place and unwatched. The new core also syncs loose memory: 60 % of the page bytes it sends and 55 % of the pool
  pages it guards (M). So write-watch and guard costs taken from the old core are low for a design that keeps loose
  memory on the card.
- **Section 8's "15-25 ms" is too low.** It sums buffer-only figures and leaves out a measured floor: every sync
  pass waits for descriptor sync and texture uploads, which run beside it (20 ms a frame, M). The review's sum of
  the same parts on the new core: ~21 ms of own work, ~36 ms as a submission waits.
- **The brief's "our own card passes <= 4 ms":** 2.5 ms of today's 10.4 is argument clamps, outside the memory
  layer.
- Minor: plain copies are ~26-33 MB at ~12-14 GB/s (the 45 MB also counts long-run copies and record bytes); the
  compare reads ~94 GB/s today, not 65.

## 12. The scope census (M, 2026-12-02, after the review; `rv-scope2`, counters only, house, t 120-295 s)

Both designs sync only what a submission's lists can read. The review asked how often that is knowable. Counted at
translation, per title submission that draws (21.0 a frame):

| | A frame | Share |
|---|---|---|
| Submissions holding a program that reads buffers through views it picks from the heap by a computed index (the translator's strides table, `SLOT_STRIDES`): their reads cannot be named | 15.2 | **72 %** |
| Submissions whose reads can all be named | 5.8 | 28 % |
| Draws and dispatches by such programs | 3,774 of 9,262 | 41 % |
| Pieces holding one | | 45 % |
| Submissions holding a program that reads title memory by address | | 14 % |

- It is spread, not a few programs: the largest are mesh pipelines of the geometry passes and two compute programs.
- **Named memory** (the union of root, vertex and index views and the buffer and constant views at table entries):
  submissions that can be named, mean 49 MB (half of them under 4 MiB); all submissions, mean 156 MB of private
  memory and 92 MB of pool views, the largest single range 118 MB on average. Root, vertex and index views alone
  name 0.3 MB of private memory and 58 MB of pool views: the large extents are table views.
- **The old core's answer to the same programs** (R): it refreshes the buffer views such a program can reach once a
  frame, not at each submission, and its loose memory is read live. It draws a right picture. On the new core loose
  memory is a copy, so the same rule would leave more memory a frame late.
- **The write-set lever for the compare** (M, `rv-scope`, existing counters, chain on): 1,389 MB a frame declared
  writable by today's rule against 1,385 MB by the programs' own write sets: 0.3 %.
- Not counted in these runs: dirty pages inside a scope; the review's gap events and alias census.

## 13. The merge census (M, 2026-12-02; `rv-merge`, counters only, house, frames 1,715-3,567)

For the choice between merging on the CPU only where the card was lately seen to write (design A) and merging
everything on the card (design B). Per frame, in memory a writable view covers:

| | A frame |
|---|---|
| 4 KiB parts the title dirtied | 11,070 (45 MB) |
| ... that never had a card write found | 66 % |
| ... with a card write found within 1 / 60 / 600 frames | 9.9 / 13.5 / 14.9 MB |
| Bytes that really changed against what was last sent | 6.9 MB |
| Parts where a card write was found | 2,140 |
| ... whose title bytes also went up while that write was in flight | 1.7 (0.1 %) |
| ... first card write ever on the part | 0.7 |

- **Design A's merge volume** is 13.5-14.9 MB a frame, not the <= 4.8 MB it assumed: two thirds less than today's
  45 MB, but about three times its own figure.
- **Design A's gap events** (a part that would go up whole over a card write not yet landed, because no card write
  had been found there within K frames): 65 in the window at K = 60 frames, 25 at K = 600: one every 3 to 8
  seconds. An upper bound: today results land one pass later than either design would land them.
- **Real collisions are rare:** the title and an in-flight card write meet on the same 4 KiB part 1.7 times a
  frame. Today 45 MB a frame is diffed on the CPU to protect those.
