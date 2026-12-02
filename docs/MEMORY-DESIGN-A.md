# Memory layer, design A: the old core's rules, one turn per piece, on the new core's threads

Design only. Numbers are **M** (from `MEMORY-FACTS.md`) or **I** (my inference, arithmetic shown). House, per
frame, unless said. Starting point: the old core's sync rules (`shadow.rs`, `watch.rs`, `land.rs`), run on the new
core's workers behind the new core's gate.

**In short.** The new core pays 101 ms because it treats every dirty page of everything bound, about 30 times a
frame, and byte-diffs every dirty page under a view that is *declared* writable (42 of 45 MB, M). The old core's
rules were cheaper in every one of those terms (M, facts section 7) and lost only by doing them on one thread with
a per-binding walk. This design keeps the new core's mirror, line, descriptors and card passes, and changes three
things: (1) a piece syncs only what it can read, known from translation; (2) only the parts the card *really*
writes are merged, the rest go up whole; (3) the sync and the search for card writes are tied to the piece's
place in the line, so the "as of which sync" bookkeeping (`through`, undo, carried ranges, seals) goes away.

## 1. The mechanism

**Where memory lives.** Unchanged at first: one reserved buffer keyed by title address (`memory/card.rs`,
`memory/directory.rs`), 64 KiB tiles from card heaps, bound once. `locate` and every view stay as they are.

| Class | Lives | Changes found by | Moved by |
|---|---|---|---|
| Title buffer objects (1.04 GB, M) | card tiles | write watch; guards on pool views; card compare | turns (up), landing (down) |
| Loose memory (2.34 GB, M) | card tiles; cold regions to PC tiles in slice 5 | write watch; guards | turns (up) only |
| Texture memory | host textures (unchanged) | same dirty runs, handed to the subscriber | texture uploads (unchanged) |

**State kept** (all small or PC memory):
- a **stale bit** per 4 KiB part of every bound mirror tile: title memory is newer than the tile there;
- **held**: a PC-memory copy of what we last sent, for tiles under views the card may write (<= 0.6 GB, I: the
  size of today's reference, M) - the old core's "CPU side";
- **reference**: the card copy the compare reads (today's `compare.rs` `R`, 0.6 GB, M);
- a **hot bit** per 4 KiB part: a compare found a card write there in the last K frames, or its tile was first
  declared writable less than K frames ago (K from slice 0; start at 600);
- per tile, how many sent and not yet landed pieces declare it written (the old core's `Flights`), counted from
  the piece's turn; and the dword runs sent to such tiles, by turn number (the old core's `SentRuns`).

**Who does what, in order.**

- **Translation (workers).** Each piece keeps `reads` beside today's `written`: every range that goes through
  `Recorder::mirror()` (root views, vertex, index), the buffer views at its pipelines' static table entries (the
  walk `bind.rs` does today for unordered views, extended to all buffer views), indirect arguments, copy sources
  and by-address pages (`address::plan`). A piece whose program picks descriptors by a computed index is flagged
  **wide**: it reads everything bound, as today. A by-address reader reads every page the directory holds.
- **Fault (title thread).** First write to a guarded view page: page dirty, its views opened (`physical.rs`,
  unchanged).
- **Turn (one coordinator thread, asked by the line exactly where it asks a harvest today).**
  1. *want* = the piece's reads, plus descriptor-heap and tracked texture memory for the subscribers, as today.
  2. Write watch is asked and reset over want's private spans, joined when under 8 MiB apart
     (`watch::ask_ahead`); every page found sets stale bits, also outside want. `Physical::take_dirty(os, want)`
     guards again only wanted view pages, and sets the stale bit at every bound address that shows the page.
  3. *take* = stale AND want; those bits are cleared.
  4. Helpers copy what was taken. A plain part goes to the ring whole. A part of a declared-writable tile goes
     title -> held -> ring whole, and into the reference. A part that is hot **and** under an unlanded declared
     write is compared with held: only the changed dwords go (held updated, scatter records, runs noted).
  5. The sync list is recorded. The piece's written tiles count as in flight from here. The piece's **down
     list** is recorded: a compare of its written ranges with the reference; found 256-byte blocks, each with a
     byte mask of what differed, go to staging.
  6. The gate is met.
- **Send (submit thread, unchanged).** The sync lists of every unsent turn in turn order (`take_harvest` already
  does this), the piece's list, its down list, one signal.
- **Landing (landing thread and up to 4 helpers, after the host fence, before the piece's values and fences).**
  Per found block the masked bytes go into title memory (through a view of our own where the page is guarded, so
  guards stay: `land.rs`, `inplace::beside`) and into held; the part is set hot; the stale bit is set at the
  page's other bound addresses; the in-flight count goes down. Two exceptions. Bytes inside a run sent in a later
  turn are skipped: the title's later store stands on both sides. A part sent whole in a later turn takes the
  bytes in title memory but not in held, and is set stale, so they go up again.

Up is pulled by the reader; down is pushed by the writer, in the same send. Nothing waits on the card inside a
frame; no fence is told early; no tile is rebound in slices 1-4.

## 2. Why it is correct: the six requirements

1. **Memory as of the submit call.** The turn is asked after the submit call and after any gate the title could
   see met (the line's rule, unchanged), asks write watch then, and its sync list runs before the piece. It covers
   what the piece can read by the old core's rule (bindings recorded at translation), which draws a right picture.
   Reads translation cannot name make the piece wide, which is today's rule. *No gap accepted.* PC tiles (slice 5)
   are newer than the submit call, as on the console.
2. **Results before "done".** The down list rides behind its own piece and lands before that piece's values and
   fences. Today's shortcut ("results one batch later", `narrow.rs`) goes.
3. **Both sides' bytes on one page.** A hot part under an unlanded write sends only the dwords the title changed
   against held; the landing stores only the bytes the card changed (the mask). *Gap accepted:* a part that is not
   hot is sent whole. If the card writes it for the first time in K frames in a piece still unlanded, and the title
   wrote the same 4 KiB part meanwhile, the whole send undoes the card's bytes on the card. They are not lost:
   the landing puts them in title memory and the part goes up again. One or two pieces read the old bytes. It is
   tolerable because it needs three things at once on a part with no card write for K frames, it heals itself, and
   the new core already has the same window at a tile's first `card_writes` and draws close to right. Declared
   but cold is the price of not diffing 42 MB; slice 0 counts how often it would happen before anything is built.
4. **A store of the old value.** Held follows the card (the landing writes it), so a store made after the results
   landed differs from held and goes up. *Gap accepted:* a store made while the writing piece is unlanded, of the
   value held had. This is the old core's known gap; the title has not been told "done", so it races the chip.
5. **One page at several addresses.** Title memory is one memory. Tiles are per address: a card write through one
   address reaches the others when it has landed and the next reader's turn copies the part. *Gap accepted:* stale
   through the other addresses until then, as in both cores today. What changes: only addresses somebody reads
   are copied, whole parts, no diff (today this is half of 1.2 M diff runs, M). Slice 6 can close it.
6. **CPU readers get results.** Every declared written range is compared and every found block lands, pool views
   included; copy destinations with no title buffer over them keep their exact entries (`readback.rs`). Value
   pages are CPU stores of the landing, unchanged.

## 3. The cost as a balance (house, per frame)

About 30 turns (M: today's passes; the line's asking rule is kept). 17 submissions, 36 sends (M).

| Step | Thread | Volume | ms | Source |
|---|---|---|---|---|
| Read ranges recorded | translation workers | 14,114 spans (M) | 1.4-2.8, **off the path** | I: x 0.1-0.2 us; the old core's 13.5 + 7.8 ms was this walk plus the dirty lookup, on the submit thread |
| Plan: want, stale AND want | coordinator | 30 turns | 0.6-1.5 | I: 20-50 us a turn, bitmaps |
| Write watch | coordinator | 264 calls over 1.56 GB (M) | 2.6-4.4 | M, old core, same rule. Ceiling 10 (M): today's ask-everything |
| Guards | coordinator | ~287 view pages (M) x up to 7.1 views (M) | 5.3 | M, old core, same rule (new core: 9) |
| Merge of hot parts | helpers | <= 4.8 MB (M, upper bound) | 5.6 serial; 1.8 on 4 | M, old core, same job. Check: 4.8 MB x 61 ms / 42 MB = 7.0 (I); / 4 = 1.8 |
| Copies, title -> held -> ring | helpers | 31 MB (facts) | 10.3 serial; 2.6 on 4 | M, old core, same two-step copy; / 4 is I |
| Record sync and down lists | coordinator | 60 lists, ~3,000 copies | 1.5-2 | I: 60 x 25 us + 3,000 x 0.15 us |
| Hand-offs and joins | coordinator | 30 turns x 2 wakes | 1.2-3 | I: 20-50 us each |
| **Memory path** | | | **about 19 (15-21)** | I: 1.0 + 4.4 + 5.3 + 1.8 + 2.6 + 2.0 + 2.0 = 19.1 |

- **Against the target (20-25):** inside it if merge and copies spread over 4 helpers. If they do not spread at all
  the path is 30 (I: 1.5 + 4.4 + 5.3 + 5.6 + 10.3 + 2 + 1.2). If write watch cannot be narrowed (texture memory
  asked whole every turn) add up to 5.6 (I: 10 - 4.4): 25. Both are measured by slice 2 and 3.
- **Beside the path, not serial on it:** descriptor sync and texture uploads, 20 (M), unchanged and still gating
  each turn. Landing: today 27 (M) to store 3.1 MB; the old core 22 (M) for 12 of 41-45 MB. Here masked stores
  with no undo and no `through`, on up to 4 threads: at most 22 of thread time (M, as ceiling), about 6 of wall (I:
  / 4). It paces title threads at fences, not submissions.
- **Title threads on our locks** (96 summed, M): the fault handler and the notifications keep their locks, but a
  turn holds the physical lock only while it guards the pages it takes. Goal <= 20; not derivable, measured in
  slice 3.

**How each cost scales to the city** (M ratios from facts section 2):

| Step | Scales with | City factor | City ms (I) |
|---|---|---|---|
| Plan, lists, hand-offs | turns (submissions 26 / 17) | x 1.5 | 1.5 + 3 + 3 |
| Write watch | spans asked, about submissions | x 1.5 | 6.6 |
| Guards | dirty view pages 493 / 287 | x 1.7 | 9.1 |
| Merge | pages both write; taken as dirty pages 825 / 650 | x 1.3 | 2.3 |
| Copies | volume 48 / 31 MB | x 1.55 | 4.0 |
| Remapped loose pages, sent whole when read | 664 pages x 64 KiB = 42 MB | new term | up to 3.5 (42 MB x 0.33 ms/MB / 4; 0.33 = 10.3 / 31) |
| **City memory path** | | | **about 33** |

The city is over 25. Its largest term is guards. The lever there is the old core's "rest" (`watch.rs` `Guards`):
a view page written in each of the last frames is left open and taken as dirty by each turn that reads it. A
protect call is 2.6 us (I: 5.3 ms / (287 x 7.1 calls)); a rested page costs one 64 KiB copy, 5 us (I: 0.33 ms/MB
/ 4), instead of up to 7.1 calls and the title's fault. Not counted above. Nothing scales with bound memory or
with declared-writable memory any more; today both do.

## 4. What it does to the card

| Our passes | Volume | ms |
|---|---|---|
| Ring to mirror | 31-45 MB | 0.7 (M, for 45 MB) |
| The same bytes into the reference | <= 42 MB (M: today's card-writable share) | <= 0.7 (I: same rate) |
| Scatter of merged runs | <= 4.8 MB | <= 0.2 (I) |
| Compare | 498 MB (M) | 5.2 (M); 2.1 at 200 MB (I: 5.2 / 498 = 10.4 us/MB) |
| Out buffer to staging | 3-12 MB (M) + 12.5 % mask | <= 0.3 (I: ring rate) |
| **Ours** | | **7.1 at slice 3; 4.0 at slice 4** |

- **The 4 ms target is not met by the mechanism alone.** It needs the compare cut from 498 to about 200 MB. Two
  exact ways, both in slice 4: compare only views a program stores through (the write sets translation already
  has; `instr.rs` counts them beside today's rule as `SetRoot*`, `SetTable*`), and compare once per submission
  over the union of its pieces' ranges, so overlapping declarations are read once. How far they go is unknown
  (slice 0 reads the existing counters). The compare cannot be limited to hot parts: it is what finds the first
  write.
- **The title's lists:** unchanged at 31.2 (M) in slices 1-4. Everything the card reads stays on the card.
- **Card memory:** slices 1-4 hold what today holds: 3.4 + 0.6 + 0.3 GB (M). Slice 5 moves loose regions with
  little card reading to PC tiles of the same buffer (works mixed, M) and releases regions not read for a while.
  All of loose in PC memory frees 2.5 GB for +11.2 ms of card time (M: 52.8 - 41.6), which is too dear; the
  slice takes regions by measured heat until +2 ms. How much that frees is not known (facts section 9). PC tiles
  need no ring and no card copy: a turn copies the stale parts straight into the mapped heap.
- **Not used, because the stack refused or never proved it:** card memory mapped at title addresses, buffer
  objects in PC memory (169 ms, M), telling fences at send, raw views of 4 GiB, tile mappings into a heap opened
  on title memory (`inplace.rs` records them removing the device on Windows; untested here).

## 5. What it reuses, and what it replaces

**Kept from the new core:** `memory/directory.rs`; `memory/card.rs` (mirror, heaps, bind, ring, `record_sync`,
`record_copy`, staging); `memory/physical.rs` (`write_fault`, `take_dirty` with its `want` filter);
`memory/win.rs` (`watch_one`, `WinProtect`, `on_write`); `memory/safe.rs`; `memory/scatter.rs`;
`memory/compare.rs` (slots, sets, the pass; one change: each found block carries a byte mask);
`memory/readback.rs` (copy and fixed entries); `memory/address.rs`; `memory/upload.rs`; `memory/helpers.rs`;
`held.rs`, `instr.rs`; the surface in `memory/mod.rs` (`title_memory_*`, `locate*`, `make_resident`, `bind_soon`,
`track`, `allocate_upload`, the subscribers). The line's gate as it is: `request_harvest_why`, `harvested`,
`take_harvest`, `Gate::Harvest` (`line/order.rs`), and the landing order (`line/landing.rs`).

**Taken from the old core:** `shadow.rs` `Flights` and `SentRuns`, `merge_piece` with its tests as the model,
`word_runs_avx2`; `safecopy.rs` `merge` (one pass, 32 bytes at a time, stores only changed dwords); `land.rs`
(pieces of one 64 KiB in one job, a few threads) and `inplace::beside`; `watch.rs` span joining and `rests`.

**Replaced:** in `memory/harvest.rs` the pass over everything bound, the byte diff of every card tile and the
undo log; `memory/narrow.rs` (hand-over to the next harvest, `through`, carried ranges, in-flight from
translation); `harvest/seal.rs`; the worker and pre-rounds in `memory/mod.rs` (become the coordinator).
**Added outside the layer, small:** `reads` beside `written` in `list/translate/host.rs` (`mirror()`, `commit()`)
and `bind.rs`, carried in `PieceEnd` and `Piece`. Table records are read at translation, as the written ranges'
walk does today; a recording submitted again without re-recording resolves its table entries again in its turn.

## 6. Build order

Each slice runs in the game. Slices 1 and 2 are changes inside today's harvest; slice 3 is the restructuring.

| # | Slice | Number to hit (house) |
|---|---|---|
| 0 | Counters only, in the present core: (a) dirty parts a pass sends that lie in the reads of the piece it serves; (b) dirty volume in parts where the compare found a write within K = 1, 60, 600 frames; (c) pieces that would be wide, and their share of dirty volume; (d) bytes sent to a tile only because another address of its page changed; (e) compare volume under the write-set rule (existing counters) | (a) mean near 25 pages a submission (M, old core); (b) <= 10 MB at some K >= 60; (c) <= 20 % of volume; (e) <= 200 MB |
| 1 | Merge only hot parts; other parts of card tiles go whole into held, ring and reference. Landing rule for a part sent whole meanwhile (section 1) | diff 61 -> <= 10 ms; sync worker 101 -> <= 50 (I: 101 - 51); picture as before; 10 minutes with no card hang |
| 2 | `reads` at translation; the pass takes stale AND want; write watch over want; guards only for what is taken | write watch 10 -> <= 4.4; guards 9 -> <= 5.3; sync worker <= 41 (I: 50 - (10 - 4.4) - (9 - 5.3)); view check (`list/probe.rs`) finds no located range differing from title memory at send |
| 3 | Turns in line order: in flight from the turn, the down list with its piece, masked landing; `through`, undo, carried ranges and seals removed; copies and merge on helpers | **memory path <= 25, aim 19**; ours on the card <= 7.5; title threads on our locks <= 20; frame paced by the card (about 42-45) |
| 4 | Compare by write set, once per submission | ours on the card <= 4 |
| 5 | Loose regions by heat to PC tiles; idle regions released; mapping changes in one batch a second at most | >= 1.5 GB of card memory freed for <= +2 ms of card time |
| 6 | City desk drive; rest for hot view pages; shared tiles for aliases if the harness proves them | city memory path <= 30; no hang in a 10-minute drive |

**What the first slice proves.** Slice 0 proves, on the new core's own frames and before any code depends on it,
the two bets the whole balance rests on: that a piece reads few of the frame's dirty pages, and that the dirty
volume the card really also writes is a few MB and not 42. Slice 1 is the first change of behaviour and the
smallest: it shows the largest term (61 ms) follows what the card really writes, and that sending the rest whole
keeps the picture.

## 7. How we would know early that it is not working

- **Slice 0 says no:** (b) over 15 MB at every K means the merge term is 20 ms and more; (c) over half the volume
  means read sets buy little. Either stops the design before code.
- **The gap of requirement 3 is counted:** whole sends of a part that an unlanded piece then turns out to have
  written. Expected near zero after the first minute (facts: both-written pages settle then). A steady rate, or
  the three compute programs of requirement 1 hanging, means K is too short or cold parts must be merged too.
- **Read sets are checked, not trusted:** the existing view check compares located ranges with title memory at
  send on sampled frames. Any range differing outside a wide piece means a read translation did not name.
- **The path number itself** after each slice, from the coordinator's own clock, with its parts. Slice 1 missing
  50 ms by much means the diff was not the cost we think it is.
- **Helpers do not spread** (copies stay near 10 ms of wall): the path lands at 30, and the next step is fewer
  bytes (rest, shared tiles), not more threads.
- **Frame does not fall when the path does:** expected. The card (41.6, M) paces next; that is facts section 9's
  open row, answered by slice 3.

## 8. What it needs measured first

1. **Slice 0's five counts**, house and one city desk drive. Cheapest way: counters in the present core's
   harvest, compare landing and translation; no behaviour change, one run each.
2. For slice 5 only: read heat per loose region (facts section 9: the PC-memory switch per region).
3. For slice 6 only, in the harness: two offsets of one reserved buffer mapped to one heap tile (write through
   one, read through the other, with our compare running). If it holds, aliases need no copies at all and
   requirement 5 has no gap for buffer objects, whose pages are almost never remapped (0 a frame, M).
4. Not needed, worth knowing: really-written tiles in PC memory (facts section 9, the per-tile switch). If it
   costs under 2 ms of card time it replaces compare, reference and readback, and section 4 falls to about 2 ms.

## 9. What I am unsure of

- Whether write-combined copies spread over 4 threads (the 2.6 ms). The fallback is 30 ms, not 19.
- The write-watch figure with the new core's extra memory: the old core's 264 calls did not cover loose memory
  or the descriptor heaps. I took the old figure and gave today's 10 ms as the ceiling.
- K, and the dirty volume in hot parts. Bounded below by 4.8 MB and above by 42 MB (both M); slice 0 decides.
- The landing's two exceptions (later runs, later whole sends) are the old core's numbered sends in a new shape;
  they need the old core's tests (`shadow.rs`, "two flights, overlapping ranges, a CPU write in between").
- Whether the driver takes shared tile mappings (item 3 above). Nothing before slice 6 depends on it.
