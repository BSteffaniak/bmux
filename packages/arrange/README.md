# BMUX arrange

Layered (Sugiyama-style) arrangement of linked items, for diagrams drawn in
a terminal or anywhere else. Pure: no I/O and no TUI types.

Give `arrange` items (stable caller ids and sizes), links between them,
optional nested zones per item (any depth) and zones to fold. It returns:

- a placement per item (rectangle and layer), with id lookups;
- a routed connector per link, whose point pairs alternate between the gap
  between two layers (draw a curve) and a layer (draw straight);
- each zone's region, as one span per layer it has items in;
- folds (a folded zone placed as one item, with its members' links merged);
- the overall bounds, and parent, child and reachability queries.

Links flow left to right or top to bottom. Every zone stays contiguous in
each layer, components are packed onto shelves aiming for a wide shape, and
unlinked items share a grid. `Input::key` digests an input so a caller can
lay out in the background and drop superseded results, and
`unique_suffix_labels` names each item by the fewest trailing path segments
that tell it apart.

For an input that changes over time, `arrange_with` takes `Hints` (the
previous arrangement and items pinned by hand) and keeps what was placed
before stable: layers (unless a new link needs an item further along),
order within each layer, and component positions, with new components
appended below; an unchanged component is placed exactly as before.
`Arranger` keeps the history and the pins between calls, and
`Arranger::rearrange` lays out from scratch again.

The output is deterministic: ordered collections only, and no platform math
library calls. The tests pin it bit for bit against the layout this crate
was generalized from (see `tests/parity.rs`).
