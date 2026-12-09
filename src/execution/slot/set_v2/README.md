# Set

`ISet` lets independent transactions update the same contract-owned set in parallel. Even
changes to different elements affect shared state, including the set's size and iteration
order.

Each transaction writes its additions and removals straight into the set's indexed format. Generation commits replay the conflict free changes into the shared set; the persistent store applies them to the committed set once, at block end. The contract can check whether an element is present and iterate over the unique elements in insertion order.

## Typical uses

- **Member registries.** Two users can register different member IDs in parallel. The commit
  adds both IDs when both changes are accepted.
- **Open orders.** Transactions can open and close different orders in the same order book.
- **Token inventories.** Users can deposit different token IDs into the same vault in parallel.

## Contract interface

Each element is a `U256`. A contract uses a 32-byte key to select which set an `ISet` call
operates on. The interface provides `insert`, `remove`, `contains`, `length`, `countLive` and
`at`, which reads the element in a slot.

A removed element keeps its slot until the block's commit: `at` reports the slot as not found
and `length` counts it; `countLive` doesn't. Reinserting a removed element restores it in its
slot, at every level: in the same transaction, or one removed by an earlier transaction or
generation.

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

Every slot of a set uses the same 32-byte key; the property byte says what the slot holds.

```text
┌───────────┬───────────┬─────────────┬────────────────────┬─────────────┐
│ prefix(7) │ set ID(6) │ property(1) │ hash or index(16)  │ reserved(2) │
└───────────┴───────────┴─────────────┴────────────────────┴─────────────┘
prefix   = the Arcology namespace prefix, standard for all crdts.
set ID   = keccak(set key)[..6], unique set indentifier.
property = what the slot holds: the high nibble is the group, by how long its slots live
           (1 persistent, 2 pending, 3 cached)
hash     = keccak(element)[..16]   per-element slots
index    = word number             logs; word 0 holds the byte length
reserved = always 0; a key with a non-zero reserved byte isn't a Set key
```

## Compact format: a linked list

`Head` holds the first element and `Tail` the last. Each element `x` except the last has a
`Node` slot, keyed by `x`'s hash, whose value is the element after `x`. The key holds only a
16-byte hash, which can't be turned back into the element, so the value holds the full next
element; the next key is computed from it.

| #    | Property    | Key field | Value                                       |
|------|-------------|-----------|---------------------------------------------|
| 0x10 | `Committed` | zeros     | none; stands for all the committed elements |
| 0x11 | `Length`    | zeros     | number of elements                          |
| 0x12 | `Head`      | zeros     | first element                               |
| 0x13 | `Tail`      | zeros     | last element                                |
| 0x14 | `Node`      | hash      | element after x                             |

Set `{1, 3, 4}`:

```text
 slot              value   meaning
 Length              3     number of elements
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
| walk   | start at `Head`, follow `Node` for `Length` elements | 1, 3, 4 |
| length | `Length`                                            | 3       |

Appending `y` takes two writes: `Node[Tail] = y`, then `Tail = y`; on an empty set also
`Head = y`.

**Element 0.** A zero value reads as an empty slot, so the walk is bounded by `Length`: an empty
`Node[x]` before the last element means the element after `x` is 0. For `{5, 0, 6}`: `Head = 5`,
`Node[5]` is empty, `Node[0] = 6` and `Tail = 6`. An empty set has `Length = 0`, and `Head` and
`Tail` are ignored.

## Indexed format: an array

The elements sit in an array, one per slot, with a reverse lookup from element to position.
Every commit rebuilds it without holes; the cache holds nothing else.

| #    | Property   | Key field | Value                                     |
|------|------------|-----------|-------------------------------------------|
| 0x11 | `Length`   | zeros     | number of elements, holes included        |
| 0x30 | `Index`    | index     | elements in order                         |
| 0x31 | `Position` | hash      | position + 1 in `Index`                   |
| 0x32 | `Indexed`  | zeros     | 1 once the set is expanded                |
| 0x33 | `Holes`    | zeros     | removed elements keeping their slots during a block; none once committed |

Set `{1, 3, 4}` right after `expand`:

```text
 slot              value   meaning
 Indexed             1     the set is expanded
 Length              3     number of live elements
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
 Length = 3
```

| Read      | How                         | Example     |
|-----------|-----------------------------|-------------|
| at(i)     | `Index #i`                  | at(1) = 4   |
| member(x) | `Position[x]` is non-zero   | 4 yes, 3 no |
| length    | `Length`                    | 3           |

`Length` bounds the index, so an entry of zero is the element 0.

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

A transaction's `insert` and `remove` work on the indexed format directly. An addition is
appended to `Index` past `Length`; a removal marks the element `Removed` and leaves its slot as a
hole:

| #    | Property  | Key field | Value                                   |
|------|-----------|-----------|-----------------------------------------|
| 0x21 | `Removed` | hash      | 1 while the element is removed          |

| Call                        | Change                                                               |
|-----------------------------|----------------------------------------------------------------------|
| insert a new element        | `Index #Length` = x, `Position[x]` = Length + 1, `Length` + 1         |
| remove a live element       | `Removed[x]` = 1, `Holes` + 1                                         |
| re-insert a removed element | `Removed[x]` = 0, `Holes` − 1; x keeps its slot                       |

Reads use the same words at every level, with nothing computed:

- **member(x):** `Position[x]` is set and `Removed[x]` isn't.
- **at(i):** `Index #i`, not found if that element is `Removed`.
- **length:** `Length`.
- **countLive:** `Length` − `Holes`.

The changes accumulate across the jobs, sequences and generations of one block; each level reads
the levels below through the journal and the state chain as plain slots.

## Merging until block end

At each sequence and generation commit, `Applier::merge_from` reads each accepted state's own
calls from the words it changed, against their values in its base: the `Index` words past
`Length`'s original value are its appends, in order; a `Removed` mark it set is a removal, one it
cleared a restore. Removals and restores carry the element's 16-byte hash, which is all their
keys need. `Applier::merge_into` replays the calls into the shared state as `Set` calls, in
(block, generation, sequence, job) order:

1. An append is an insert: a new element is appended past the shared `Length`, one already there
   is restored if removed and dropped otherwise, so two states adding the same element index it
   once.
2. A removal marks the element if it is live; a restore clears its mark.

Conflict detection guarantees that the states' calls are independent, and every word they write
(`Length`, `Index`, `Position`, `Holes`, `Removed`) is a delta key, so states touching the same
set conflict only when one of them reads what the other changed.

## Applying at block end

The persistent store applies the block's calls once, through its two committers, which get the
same accepted batches. Each takes a Set's committed elements, replays the calls over them, and
drops the holes:

- **The cache** (`Converter::reindex`) rewrites `Index` and `Position` from the first position
  that changed, with no holes, and keeps no pending changes. A Set it doesn't hold is skipped and
  loads whole from MDBX on its next read.
- **MDBX** (`Converter::compact`) expands its list internally and writes back only the `Node`
  slots whose successor changed, a removed element's emptied, then `Head`, `Tail` and `Length`.

Example, starting from `{1, 3, 4}`:

```text
 sequence A: remove 3, add 5
 sequence B: add 6, add 7, remove 7      (7 keeps its slot as a hole until block end)

 block:    Index [1, 3, 4, 5, 6, 7]   Removed {3, 7}   Length = 6   Holes = 2

            #0    #1    #2    #3
 Index    ┌─────┬─────┬─────┬─────┐
          │  1  │  4  │  5  │  6  │      Length = 4
          └─────┴─────┴─────┴─────┘

 list 1 → 4 → 5 → 6, Head = 1, Tail = 6
```
