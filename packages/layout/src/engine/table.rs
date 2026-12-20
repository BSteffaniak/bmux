//! Placeholder.

use super::{Engine, Input, Output};
use crate::boxtree::BoxId;

pub(crate) fn layout_table(e: &mut Engine<'_>, id: BoxId, input: Input) -> Output {
    super::block::layout_independent_block(e, id, input)
}
