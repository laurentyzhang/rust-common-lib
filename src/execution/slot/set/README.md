# Set

`ISet` lets independent transactions update the same contract-owned set in parallel. Even
changes to different elements affect shared state, including the set's size and iteration
order.

Each sequence records its own additions and removals during execution. Generation commits only merge the conflict free changes; the persistent store applies them to the shared set once, at block end. The contract can check whether an element is present and iterate over the unique elements in insertion order.

## Typical uses

- **Member registries.** Two users can register different member IDs in parallel. The commit
  adds both IDs when both changes are accepted.
- **Open orders.** Transactions can open and close different orders in the same order book.
- **Token inventories.** Users can deposit different token IDs into the same vault in parallel.

## Contract interface

Each element is a `U256`. A contract uses a 32-byte key to select which set an `ISet` call
operates on. The interface provides `insert`, `remove`, `prune`, `contains`, `length`, `countLive`
and `at`, which reads the element in a slot.

A removed element keeps its slot until the block's commit: `at` reports the slot as not found
and `length` counts it; `countLive` doesn't. Reinserting a removed element, committed or added in
the block, restores it in its slot.

`prune` drops every committed element at once and resets the length; the block's additions stay,
now starting at slot 0. Unlike a removed element, a pruned one keeps no slot: inserting it again
adds it as a new element.

## Compact and indexed formats

All of a set's data lives in its owner's slots, in one of two formats:

- **Compact format**: a linked list, one slot per element. Small, but removing an element needs
  its predecessor, which means walking the list.
- **Indexed format**: an array plus an element → position lookup. Appending, removing and
  membership checks are O(1), at the cost of extra slots.

`Converter::expand` converts the list into the index as the cache loads a Set, and the
persistent store's committers apply the pending changes in each format, one O(n) pass each.
Contract calls work on the indexed format; only MDBX keeps the list.

## Slot key

Every slot of a set uses the same 32-byte key; the layout byte says what the slot holds.

```text
┌───────────┬───────────┬───────────┬─────────────┬────────────────────┐
│ prefix(6) │ set ID(7) │ layout(1) │ reserved(2) │ hash or index(16)  │
└───────────┴───────────┴───────────┴─────────────┴────────────────────┘
prefix   = the Arcology namespace prefix, standard for all crdts, without its flag byte.
set ID   = the prefix's flag byte (`Conflicts`: 0 possible, 1 free), then 6 bytes; a contract
           set's are keccak(set key)[..6]. Sets that differ in it never share a key, and the
           conflict detector skips every slot of a `Conflicts::Free` set.
layout   = what the slot holds: the high nibble is the group, by how long its slots live
           (1 persistent, 2 pending, 3 cached); any other byte isn't a Set slot, such as a Kv's
           values (0x40)
reserved = always 0; a key with a non-zero reserved byte isn't a Set key
hash     = keccak(element)[..16]   per-element slots
index    = slot number + 1         a map's index; the committed index's word 0 holds its byte length
```

A `Kv` keeps its keys as a Set's elements and each value beside its element, in slots the Set
never reads: `[prefix + set ID:13][0x40][reserved:2][keccak(element)[..8]][chunk:8]`, chunk 0
holding the value's byte length + 1. They are plain slots, merged and stored like any other.

## Compact format: a linked list

`Head` holds the first element and `Tail` the last. Each element `x` except the last has a
`Node` slot, keyed by `x`'s hash, whose value is the element after `x`. The key holds only a
16-byte hash, which can't be turned back into the element, so the value holds the full next
element; the next key is computed from it.

| #    | Layout      | Key field | Value                                       |
|------|-------------|-----------|---------------------------------------------|
| 0x10 | `Committed` | zeros     | none; conflict records' key for them all    |
| 0x11 | `Span`      | zeros     | number of elements                          |
| 0x12 | `Head`      | zeros     | first element                               |
| 0x13 | `Tail`      | zeros     | last element                                |
| 0x14 | `Node`      | hash      | element after x                             |
| 0x15 | `Members`   | zeros     | none; conflict records' key for all members |
| 0x15 | `Members`   | hash      | none; an element's membership word, for gas |

Set `{1, 3, 4}`:

```text
 slot              value   meaning
 Span                3     number of elements
 Head                1     first element
 Tail                4     last element
 Node[1]             3     after 1 comes 3
 Node[3]             4     after 3 comes 4

  Head          Tail
   │             │
   ▼             ▼
   1 ──▶ 3 ──▶ 4
```

| Read   | How                                                 | Example |
|--------|-----------------------------------------------------|---------|
| first  | `Head`                                              | 1       |
| last   | `Tail`                                              | 4       |
| walk   | start at `Head`, follow `Node` for `Span` elements  | 1, 3, 4 |
| length | `Span`                                              | 3       |

Appending `y` takes two writes: `Node[Tail] = y`, then `Tail = y`; on an empty set also
`Head = y`.

**Element 0.** A zero value reads as an empty slot, so the walk is bounded by `Span`: an empty
`Node[x]` before the last element means the element after `x` is 0. For `{5, 0, 6}`: `Head = 5`,
`Node[5]` is empty, `Node[0] = 6` and `Tail = 6`. An empty set has `Span = 0`, and `Head` and
`Tail` are ignored.

## Indexed format: an array

The elements sit in an array, one per slot, with a reverse lookup from element to position.
Every commit rebuilds it without holes; the cache holds nothing else.

| #    | Layout     | Key field | Value                                     |
|------|------------|-----------|-------------------------------------------|
| 0x11 | `Span`     | zeros     | number of live elements                   |
| 0x30 | `Index`    | index     | elements in order                         |
| 0x31 | `Position` | hash      | position + 1 in `Index`                   |
| 0x32 | `Indexed`  | zeros     | 1 once the set is expanded                |
| 0x33 | `Holes`    | zeros     | removed slots; 0 once rebuilt             |
| 0x34 | `FirstRemoved` | zeros | lowest removed index + 1; 0 for none      |

Set `{1, 3, 4}` right after `expand`:

```text
 slot              value   meaning
 Indexed             1     the set is expanded
 Span                3     number of live elements
 Index #0            1     element at position 0
 Index #1            3     element at position 1
 Index #2            4     element at position 2
 Position[1]         1     1 is at position 0 (stored as position + 1)
 Position[3]         2     3 is at position 1
 Position[4]         3     4 is at position 2
```

The same set once a commit removes 3 and adds 5:

```text
            #0    #1    #2
 Index    ┌─────┬─────┬─────┐
          │  1  │  4  │  5  │
          └─────┴─────┴─────┘

 Position[1] = 1   Position[4] = 2   Position[5] = 3   (Position[3] cleared)
 Span = 3
```

| Read      | How                         | Example     |
|-----------|-----------------------------|-------------|
| at(i)     | `Index #i`                  | at(1) = 4   |
| member(x) | `Position[x]` is non-zero   | 4 yes, 3 no |
| length    | `Span`                      | 3           |

`Span` bounds the index, so an entry of zero is the element 0.

## Converting between the formats

- **`expand`** walks the list from `Head`, writes each element to `Index` with its `Position`,
  and sets `Indexed`. It does nothing once `Indexed` is set.
- **`compact`** applies the pending changes to the committed list and updates it in place: only
  the `Node` slots whose next element changed are written, then `Head` and `Tail`. The indexed
  format never reaches MDBX.
- **`reindex`** applies them to the committed index, rewriting it without holes.

```text
 list 1 → 3 → 4 ─expand─▶ Index [1, 3, 4]
                            … remove 3, add 5 …
 list 1 → 4 → 5 ◀─compact─ committed [1, 3, 4] + pending ─reindex─▶ Index [1, 4, 5]
```

## Changes during a block

A transaction's `insert` and `remove` don't touch the indexed format. The storage-backed `Set`
(`set::Set::new`) writes them straight into two pending maps in the owner's slots, each laid out like
the index: `ADDED` holds the additions, `REMOVED` the elements pending removal, committed or added.
A removed element keeps its slot; reinserting it only takes it out of `REMOVED`, which leaves a
hole there. `ADDED` never loses an entry during a block.

| #    | Layout                | Key field | Value                                  |
|------|-----------------------|-----------|----------------------------------------|
| 0x20 | `Added`               | hash      | position + 1 in `DeltaAdded`           |
| 0x21 | `Removed`             | hash      | position + 1 in `PendingRemovals`      |
| 0x22 | `DeltaAdded`          | index     | added elements, in call order          |
| 0x23 | `PendingRemovals`     | index     | removed elements, committed or added   |
| 0x24 | `AddedSpan`           | zeros     | `DeltaAdded`'s span, holes included    |
| 0x25 | `AddedHoles`          | zeros     | `DeltaAdded`'s holes; stays 0          |
| 0x26 | `AddedFirstRemoved`   | zeros     | `DeltaAdded`'s lowest hole + 1; stays 0 |
| 0x27 | `RemovedSpan`         | zeros     | `PendingRemovals`' span, holes included |
| 0x28 | `RemovedHoles`        | zeros     | `PendingRemovals`' holes               |
| 0x29 | `RemovedFirstRemoved` | zeros     | `PendingRemovals`' lowest hole + 1     |

| Call                                          | Pending change                                  |
|-----------------------------------------------|-------------------------------------------------|
| insert a new element                          | append to `ADDED`                               |
| insert an element pending removal             | remove it from `REMOVED`; it is back in its slot |
| remove a committed element or a pending addition | append to `REMOVED`                          |
| prune                                         | take the committed elements out of `REMOVED`, then set `Span` to 0 |

A prune leaves the index itself as it is: an element is committed only if its `Position` is within
`Span`, so the cost depends on the block's removals, not on the set's size.

Reads combine the indexed format with the pending maps:

- **member(x):** in `ADDED` or committed (its `Position` within `Span`), and not in `REMOVED`.
- **at(i):** the index, then `ADDED`'s slots; a slot whose element is in `REMOVED` reads as not
  found.
- **length:** `Span` + `AddedSpan`.
- **countLive:** `Span` + live entries in `ADDED` − live entries in `REMOVED`.

The pending maps accumulate across the jobs, sequences and generations of one block, and start
each block empty.

## Gas

A call is priced like the Solidity storage it stands for, under the active spec's gas rules:
each element's membership, the set's size and each slot are words. `insert` and `remove` are
SSTOREs of the element's membership word (1 or 0), measured against its value at transaction
start; `contains` is an SLOAD of it, `length` and `countLive` of the size word, `at` of the slot's.
`prune` clears each committed element as a cold SSTORE, without refunds. A word is cold until the
transaction first touches its key, which only gas touches and which holds no value: the
element's `Members` key, `Members` for the size and an `Index` key of the index's hash for a slot.

## Merging until block end

Every store above the persistent store only merges: at each sequence and generation commit,
`Applier::merge_from` reads each accepted state's own changes from its pending maps' original and
present slots, and `Applier::merge_into` applies them to the shared pending maps through the
storage-backed `Set`. The committed index stays as the block found it. Conflict
detection guarantees that the states' changes are independent, so the merge is a plain union:

1. The live entries past a map's original length are new: additions in `ADDED`, removals in
   `REMOVED`. An element a state both added and removed is both, as in the state.
2. A `Removed` position going from set to empty cancels the base's pending removal in that slot,
   so it becomes an addition, which restores the element. `ADDED` never loses an entry, so it
   has no cancels.
3. `Span` going to zero is a prune. It is applied before the rest, and the committed elements it
   took out of `REMOVED` aren't restored.
4. The additions keep (block, generation, sequence, job) order; `add_delta` keeps each element
   once.

A prune is one record on `Committed` and deltas on `Span` and `Members`, so it conflicts with `length`,
`countLive`, `at` and a `contains` that finds a committed element, not with another prune, an
`insert` or a `remove`. It also conflicts with a `contains` of a committed element an earlier
generation removed, as it clears that removal.

A level reads the levels above as stored: their pending maps are its base, so its diff holds
only its own changes.

## Applying at block end

The persistent store applies the merged pending changes once, through its two committers, which
get the same accepted batches; the pending maps never reach it. Each takes a Set's committed
elements, none if the block pruned it, appends the additions in batch order, and drops the removals
from both, each element kept once:

- **The cache** (`Converter::reindex`) rewrites `Index` and `Position` from the first position
  that changed, with no holes, and keeps no pending changes. A Set it doesn't hold is skipped and
  loads whole from MDBX on its next read.
- **MDBX** (`Converter::compact`) expands its list internally and writes back only the `Node`
  slots whose successor changed, a removed element's emptied, then `Head`, `Tail` and `Span`.

Example, starting from `{1, 3, 4}`:

```text
 sequence A: remove 3, add 5
 sequence B: add 6, add 7, remove 7      (7 stays in ADDED and is pending removal)

 pending:  added [5, 6, 7]   removed [3, 7]

            #0    #1    #2    #3
 Index    ┌─────┬─────┬─────┬─────┐
          │  1  │  4  │  5  │  6  │      Span = 4
          └─────┴─────┴─────┴─────┘

 list 1 → 4 → 5 → 6, Head = 1, Tail = 6
```
