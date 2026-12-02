# Memory design B: read scope, one tile a page, one base on the card

Design only. Built from `MEMORY-FACTS.md` (cited as F§n) and the code of both cores. Numbers are marked **M**
(from the facts), **R** (read from code) or **I** (my inference, arithmetic shown). Start: the new core's
card-resident copy. It keeps the mirror, the directory, the line and the card passes, and changes four things:

1. **Scope:** a sync looks only at the memory its submission's lists can read (today: everything bound).
2. **Aliases:** inside title buffer objects one physical page is one card tile, shown at every address.
3. **Card writes:** the three-way merge runs on the card against one base copy. The CPU never diffs.
4. **Results:** found once on the card, landed with the old core's merge, then told to the base.

The memory path comes to **15-23 ms a frame at the house (I)** against 101 (M); the layer's own card passes to
**3.5 ms (I)** if the find pass can be halved, 6.7 ms if it cannot.

## 1. The mechanism

### Where each class lives

| Class | Card side | Dirt found by |
|---|---|---|
| Private memory, loose or in buffers | mirror tile per address, as today | kernel write watch, asked over the scope only |
| Page-pool pages under title buffer objects | **one heap tile a physical page**, mapped at every buffer address that shows it | guards, as today; guarded again only when a scope takes the page |
| Page-pool pages at loose addresses | mirror tile per address, as today (they are remapped 117-664 times a frame, M) | the same guards (dirt is per page already, `physical.rs`) |
| Tiles some list declared writable | the above, plus a slot in the **base** (today's reference `R`, `compare.rs`) | card writes: the find pass |
| Texture memory, descriptor heaps | unchanged (subscribers) | in the scope of the pieces that use them |

The mirror stays one reserved buffer keyed by title address, so `memory::locate`, views, root addresses and the
by-address windows (`address.rs`) do not change. Loose memory stays on the card by default: PC memory costs 9-11 ms
of card time (M, F§5) and the card is the next pacer at 41.6 ms (M). The per-region PC switch stays as a room valve.

### Title to card: the scoped harvest

- **Scope.** Translation already resolves every range a draw reads through three doors: `Translate::mirror`
  (root views, vertex and index views: "every one comes through here", R), `descriptor::buffer_view` for table
  entries (today called for unordered views only; the same loop over `tr.tables.groups` serves the others), and
  `address::ready` for programs that read by address. Each piece keeps the ranges, merged, as `Piece::reads`
  beside today's `Piece::written` (R: `list.rs`). Copy sources, indirect arguments, the recording's upload chunks,
  the textures a piece binds and the descriptor heaps join the same list. This is the old core's rule
  (`shadow.rs` `refresh`: ranges recorded at translation), done on the translation workers, not at submission.
- **A harvest** is asked by the line exactly as today (`Gate::Harvest`, begun after the submit call). It takes the
  union of its pieces' ranges and, inside it only:
  1. asks and resets write watching (ranges outside keep their bits in the kernel, so nothing is lost);
  2. takes the dirty pool pages that some address in scope shows: `Physical::take_dirty(os, want)` already has the
     filter; the change is that pages no scope wants **stay dirty and open** (no guard, no fault) until one does;
  3. copies the dirty 4 KiB parts (pool pages whole, 64 KiB) into the ring, plain `rep movsb`, on lanes
     (`helpers.rs`). No "last sent", no diff, no undo log;
  4. records one sync list: plain copies for tiles with no base, one **merge** dispatch a window for tiles with one.
- **The idle sweep.** Between asks the worker (where pre-rounds run today) takes what no scope took, a bounded
  slice at a time, and its copies ride with the next sync list. It yields to an ask, so it is not on the serial
  path. It bounds how stale a tile that translation never named can be (see requirement 1).
- **Remaps.** Loose addresses: dirty, copied when read, as today. Buffer addresses (0 a frame at the house, 0.1 in
  the city, M): one tile-mapping call (~0.5 ms a call, R: `card.rs` `bind_many`), sent with the next sync list.

### Card to title: one base, three passes

The **base** holds, for every tile a list has declared writable, *the bytes title memory held when we last
looked* (at the last upload, or the last landed result). It is today's 0.6 GB reference (M), with two changes:
the find pass no longer writes it, and the landing does. Two things are then always true:

- title memory = base, except where the title stored since. So "ring ≠ base" is exactly the title's stores.
- mirror = base, except where the card wrote and the result has not landed. So "mirror ≠ base" is exactly the
  card's unlanded results.

| Pass | When | What it does |
|---|---|---|
| **Merge** (replaces sync copies and scatter records on base tiles) | in the sync list, before the pieces | per byte of an uploaded part: if ring ≠ base, store the ring byte to mirror and base. Bytes the title did not change are not touched, whatever the card wrote there. |
| **Find** (today's compare) | behind the submission's pieces | per 256-byte block of the pieces' written ranges: if mirror ≠ base, copy out (new = mirror, old = base). A block copied out and unchanged since (a per-block mark: sequence and hash of the bytes copied) is not copied again. The base is not written. |
| **Ack** (today's scatter records "into the reference") | first thing in the next sync list | the bytes the landing stored, as masked dword records, stored into the base only. |

- **Landing** (the landing thread, before the batch's fence and values are told, `landing.rs` `Hold` as today): for
  each found block, the old core's merge (`safecopy::merge`: new against old 32 bytes at a time, title memory
  touched only where they differ): where new ≠ old and title memory still equals old, store new; where the title
  stored meanwhile, the title's byte stays and its part is forced into the next harvest. Pool pages are written
  through a view of our own (`native::map_mirror`, as the old core's `inplace::beside`), so no guard changes and
  no dirt of our own making.
- A block found a second time before its first ack reached the card (the card wrote it twice): the landing
  takes as "old" what it stored the first time (kept per block until the ack is sent).
- The harvest's copies of base tiles and the landing exclude each other (one lock), and a sync list carries every
  ack landed before its copies began (their ring room is reserved, `Ring::reserve`). That is the only ordering
  rule; "through", "in flight", carried ranges, joins and the undo log (`narrow.rs`, `harvest.rs`) have no
  counterpart. A harvest that finds the ring full leaves its parts dirty; there is nothing to undo.
- A found block needs no rule against uploads: until its ack, the base still holds what title memory holds, so a
  merge leaves the card's bytes alone and still takes the title's stores to other bytes of the same block.
- The 7 value pages, the three shader-result buffers and copy destinations outside the mirror stay fixed readback
  entries (`readback.rs`), unchanged. Card-only tiles stay sealed (`seal.rs`): no find, no landing, no base slot.

## 2. Why it is correct: the six requirements

1. **As of the submit call.** Every range translation resolved for the submission is harvested by a pass begun
   after its call, as today. **Gap:** memory the card reads that translation did not name. By construction that
   is none (a translated program reaches memory only through the three doors; the by-address directory's ready
   pages are in the scope of every piece that runs such a program), but if a door is missed, its tiles arrive with
   the idle sweep, late. The old core has the wider form (buffers reached only through heaps are never
   refreshed, R: `shadow.rs` shortcut) and draws a right picture. `VICTORY_SCOPE=all` gives today's scope for A/B.
2. **Results before "done".** The find runs behind the submission's own pieces; the landing stores its blocks,
   then tells the fence and values. Exact. (Only if slice 4 needs its last lever: tiles the card has not written
   for N frames are found once a frame; their first result then lands up to a frame after "done". The card's
   bytes are safe meanwhile, because the merge never needs the find; what widens is gap 4.)
3. **Both sides' bytes.** The merge moves only bytes where title memory differs from the base, byte-masked inside
   a dword (the scatter shader's merge). A card byte is overwritten only by a title store to that same byte.
   No tile with a base is ever sent whole over the card's copy. Kept gap (today's, R: `address.rs`): stores by
   address into tiles nothing declared writable have no base.
4. **Same-value store.** Once a result has landed and been acked, the base holds the card's value, so a title
   store of the earlier value differs from the base and goes up. **Gap:** the same store made while that result
   is still in flight is not seen, and the landing then stores the card's value over it. This is the old core's
   known gap (F§7), with the same window: from the submit call to the landing.
5. **One page, one memory.** Under title buffer objects, where every card write is (M), aliases are one heap
   tile: a card write is seen through every buffer address at once, and the base, the find and the merge work on
   the page once. **Gap:** a loose address showing such a page has its own tile and gets the result through
   title memory (the landing marks the page dirty for those addresses; it goes up when one of them is read).
   That is today's gap, now limited to loose addresses and paid as one page copy, not as diff runs.
6. **CPU readers.** Value pages, the three 128 KiB buffers and copy destinations: fixed entries, unchanged.
   Everything else the find reports lands in title memory, pool views included, so readers the trap did not see
   are covered.

## 3. The cost as a balance (house, per frame)

Inputs (all M): 17 submissions, ~30 asks, 635 dirty pages of 64 KiB of which 287 in pool views, 6.4 dirty parts a
page, 25 dirty pages read a submission, 3.1 MB of results stored, <= 4.8 MB on pages both sides write.

| Step, on the sync worker (the memory path) | Volume | ms | Basis |
|---|---|---|---|
| Union of the pieces' ranges, lookup of dirty pool pages in it | ~30 asks, 287 pages x 7.1 addresses | ~1 | I: ~2,000 lookups and a merge of some hundred runs an ask; unmeasured |
| Write watch over the scope | <= what the old core asked | 2.6-4.4 | M as a bound: the old core asked all 1.56 GB at every submission; a scope asks part of it |
| Guards of pool pages taken | 0.45 x 425 = 191 pages | 5.3 | M: the old core guards on this rule (a page is guarded when a copy takes it) |
| Copies into the ring | 191 x 64 KiB = 12.5 MB; 234 x 6.4 x 4 KiB = 6.1 MB; our own landings seen as dirt in private memory <= 4.8 MB; total ~24 MB | 4.4-8.9 | I: old core 10.3 ms for 425 x 64 KiB = 27.9 MB gives 2.7 GB/s; 24 / 2.7 = 8.9 on one thread, 4.4 on two lanes |
| Recording and sending the sync and find lists | ~30 lists | 2-3 | I: ~0.1 ms a list; today's "~18 ms" is not split in the facts |
| Byte diff, "last sent", undo, runs | 0 | 0 | was 61 (M) |
| **Memory path** | | **15-23** | target 20-25; today 101 |

Beside it, not on the path: translation records ~14,000 read spans a frame (M, old core) on its own workers,
~1-3 ms spread over them (I); the landing thread 4-12 ms (I: the old core's 22 ms for 41-45 MB fetched is
0.5 ms a MB; here 8-24 MB of new+old blocks) against 27 today (M); descriptor sync and texture uploads stay 20 (M)
and are then level with the path. Title threads no longer meet a card lock; the fault handler's wait on the
page lock shrinks with the guard loop (191 pages a frame, not every dirty page at every pass). Not quantified.

**How it scales to the city (I).** Per term, with 26 submissions, 22 dirty pages read each (572 visits), pool
share 493 / 825 = 60 %:
- Scope and lists follow asks: x1.5, 4.5-6.5 ms together.
- Write watch follows asks x scope: x1.5, 3.9-6.6 ms.
- Guards follow pool pages taken: 343 against 191, x1.8, 9.5 ms. This is the term that scales worst. Lever, not
  counted: pages that fault every frame stay open and are copied whenever a scope reads them.
- Copies: 343 x 64 KiB = 22.5 MB + 229 x 7.3 x 4 KiB = 6.8 MB + landings ~5 = ~34 MB: 6.3-12.7 ms.
- City total 24-35 ms, plus remapped loose pages: at most 664 x 64 KiB = 43.5 MB a frame if every one is read
  in its frame, 8-16 ms. The lever there is to give loose pool pages the shared tile too and pay mapping calls.
- Nothing scales with what is bound (3.4 GB) or with declared-writable memory (~500 MB): both were today's drivers.

## 4. What it does to the card

| Our passes, per frame | ms | Basis |
|---|---|---|
| Plain copies ring to mirror | <= 0.4 | M: 45 MB in 0.7 ms; here <= 24 MB |
| Merge | <= 0.8 | I: reads ring and base like a compare, 5.2 ms / 498 MB = 10.4 us a MB, x 24 MB = 0.25; x3 for the masked stores |
| Find | 2.0 (today 5.2, M) | I, a target: needs <= 190 MB compared a frame against 498 |
| Ack records, found blocks to staging | <= 0.3 | I: 3.1 MB stored is 0.8 M dword records, 6.2 MB of ring |
| **The layer's passes** | **3.5** (6.7 if the find stays at 5.2) | target <= 4 for all of "ours" |

- The find's three levers, cheapest first: the shader's own write set (translation already counts it beside
  today's rule, `tr.writes.root/table`, `instr` `SetRootBytes`/`SetTableBytes`); one compare a physical page a
  submission where aliases declared it twice; and tiles quiet for N frames found once a frame (gap in 2.2).
- **Card memory held:** mirror 3.4 GB less the alias duplicates under buffer objects (not in the facts; slice 0
  counts them); base 0.6 GB as today; marks 8 bytes a 256-byte block = 19 MB; ring 0.26 GB (R); the find's out
  buffer doubles (new and old), at most +33 MB. So today's total +0.05 GB less the duplicates.
- **Process memory:** every card tile's "last sent" copy goes (>= 0.6 GB).
- **Where title memory sits:** on the card, as today. Nothing here depends on that for loose memory: tiles on PC
  heaps need the same harvest and no other pass, so a region can move by the existing switch.

## 5. What it reuses and what it replaces

| Kept as is | From |
|---|---|
| Mirror, directory, `locate`, `make_resident`, `bind_soon`, the by-address windows, upload arenas | `memory/mod.rs`, `directory.rs`, `address.rs`, `upload.rs` |
| Ring, staging, sync and readback list slots, barriers, card-side title copies | `memory/card.rs` |
| Pages, aliases, guards, the fault handler, fault-safe copies | `physical.rs`, `win.rs`, `safe.rs` |
| Helper threads and lanes; fixed readback entries; seals | `helpers.rs`, `readback.rs`, `harvest/seal.rs` |
| The line, its gates and asks, results before signals | `line/order.rs`, `line/landing.rs` |
| Window views, dispatch layout, masked dword records, slot tables | `scatter.rs`, `compare.rs` |

| Changed or replaced | By |
|---|---|
| `harvest.rs` steps 1-2 over everything bound | the same steps over `Piece::reads` |
| `harvest.rs` step 4 for card tiles ("last sent", `changed`, `join`, undo, scatter records), `cards.rs` shards | plain part copies and merge entries; a tile's only state is its base slot |
| `compare.rs` shader: store the block into `R` | copy out new and old, mark the block; `R` is written by merge and ack only |
| `narrow.rs` (handed, carried, in flight, `through`), `slim.rs`, `Spine::land*` | the find list behind the submission's pieces; landing with `victory-gpu/src/safecopy.rs` `merge`, forked as `safe.rs` forked `copy` |
| `Card::bind_many`: next free heap tile for every address | for pool pages bound by a resource: the page's heap tile (`Physical` keeps page to tile) |
| Landing stores through title addresses (`open_tile`, pre-open) | a view of our own, as `victory-gpu/src/inplace.rs` `beside` and `land.rs` |

From the old core come three rules, not code: scope by what a submission reads, guard a page when it is
taken, merge a result against what the card held before. Its hash passes, per-buffer copies and submit-thread
range walk (13.5 + 7.8 ms, M) are not taken.

## 6. Build order

Each slice sits behind a switch, runs the house for 300 s with the picture compared, and keeps the old path.

| Slice | What | Number to hit | Proves |
|---|---|---|---|
| 0 | Counters only, on today's core (section 8), and two harness proofs | the figures section 3 assumes | that the scope is small and the copy rate holds, before anything is built |
| 1 | One tile a page under buffer objects (`bind_many`, a canonical address in step 4 and in the compare set) | changed runs 1.2 M to <= 0.7 M; diff 61 to <= 35 ms; worker <= 75 ms; mirror smaller by the duplicates | that shared tile mappings hold in the game (the one stack question), and that the echo was half the diff |
| 2 | The base: merge, find without store, ack, landing by old and new. Harness first (`proofs/spine.rs` `mixed_page`, `same_value_rewrite`, `alias`; `harvest/stress.rs` oracle), then the house | diff 0; worker <= 45 ms (I: 75 - 30 - ~8 of result bookkeeping + ~8 of whole-part copies); our passes no worse than 10.4 | that the CPU needs no copy of what it sent |
| 3 | `Piece::reads`, scoped steps 1-2, pages stay open until taken, idle sweep | worker <= 25 ms (15-23); write watch <= 4.4; guards <= 5.3; ring <= 25 MB a frame | the target; and what paces the frame next (F§9) |
| 4 | Find levers; landing through our own view | our passes <= 4 ms; landing thread <= 12 ms | the card target |
| 5 | City desk drive; the two city levers if the numbers ask | path <= 35 ms; no hang in 10 minutes | scaling |

Slice 1 is first because it is the smallest change with a number, and because it asks the stack the only new
question this design has. If shared tiles fail in the game, slices 2-4 still stand on per-address tiles: aliases
then get results through title memory as whole-page copies, and the path gains that volume.

## 7. How we would know early that it is not working

- **Slice 0:** dirty pages in scope a submission far above the old core's 25, or scope above about a third of
  bound private memory: the scope does not pay; stop before slice 3 and take slices 1-2 with fewer passes only.
- **Slice 1:** any driver line or a wrong stamp in the soak; in the game, changed runs not falling by about half.
- **Slice 2:** an audit switch compares mirror, base and title memory on tiles with nothing unlanded, every Nth
  frame: any byte off is a protocol error, seen within seconds. Found bytes a frame far above stored bytes
  (3.1 MB, M) means blocks are found again and again (marks or acks wrong). The known hang (three compute
  programs within ten frames, F§3.1) with `VICTORY_SCOPE=all` points at the merge, not the scope.
- **Slice 3:** the same hang only with the scope on means a door is missed: the idle sweep's volume says how much
  memory no scope names, and the A/B switch isolates it in one run. Ring volume near today's 45 MB means the
  scope is as wide as everything bound.
- **Any slice:** the worker's own split (watch, guards, copies, lists) is on the budget line already; a term more
  than 1.5 times its row in section 3 is investigated before the next slice.

## 8. What it needs measured first (slice 0)

| Missing | Cheapest way |
|---|---|
| Scope a submission, and dirty pages inside it, on the new core (F§9 row 1) | ranges pushed where `Translate::mirror` and `buffer_view` already run; counted against the harvest's dirty set; one house run |
| CPU copy rate into the ring, 1, 2 and 4 threads (the largest term of section 3 rests on 2.7 GB/s, I) | `victory-proof` `ringcopy`, minutes, `heavy.sh tool` |
| Shared tile mappings: results of the checks that exist | `proofs/mirror.rs` `mapping` and `pcmem` alias; plus `mirror` read cost for tiles from scattered heap places |
| Where the aliases of card-written pages are: buffer addresses or loose | a count in `Physical` at landing; decides how much slice 1 gives |
| Bytes declared writable by the shader's write set against today's rule; bytes the find copies out a frame | `instr` counters, existing |
| What the other 5.2 ms of "our" card time is | the existing timestamps, by list kind |

**What I am unsure of.**
- The copy rate. If it is nearer 1.2 GB/s than 2.7, copies are 10-20 ms and the path needs four lanes or 4 KiB
  dirt for pool pages.
- The size of the scope on the new core. Root views have no length and are cut at the region's end; a few such
  ranges can make the scope most of what is bound. The counter decides.
- Whether aliases of card-written pages are mostly buffer addresses. If they are loose, slice 1 gives little
  and the shared tile has to reach loose addresses, with a mapping call at each of their remaps.
- The find at 2.0 ms is a target, not a result.
- The per-block mark's hash: a collision delays a result by a few submissions, it does not lose it. If that is
  not acceptable, the find keeps its out records on the card and compares against them (+64-128 MB of card memory).
- Seals are kept but their rules cite "last sent"; with a base the rule is "page clean and base equals title
  memory", and a fetch copies mirror to title memory and to the base. Not walked through in detail.
