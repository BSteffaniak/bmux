# BMUX wipe

Overwrites secret bytes (private input, passwords, pasted text) with zeros using
volatile writes followed by a compiler fence, so the optimizer cannot drop the
writes as dead stores. `Wipe` covers byte slices, arrays, boxes, vectors and
strings; a vector or string is wiped across its whole allocation, spare
capacity included, and left empty. `WipeOnDrop` wipes its value when dropped.

Only the current allocation is wiped: bytes left behind by an earlier
reallocation are outside this crate's reach, so secret buffers should be
allocated once at their final size.
