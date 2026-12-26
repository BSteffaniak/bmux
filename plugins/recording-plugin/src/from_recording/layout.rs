//! The panes a playbook has, and the steps that make them those of a recording.

use bmux_pane_runtime_plugin_api::pane_runtime_recorded_events_v1::{
    RecordedNode, RecordedSplitDirection,
};
use std::collections::BTreeSet;
use switchy_uuid::Uuid;

/// How a split puts its panes, as `split-pane` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    Vertical,
    Horizontal,
}

impl Direction {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Vertical => "vertical",
            Self::Horizontal => "horizontal",
        }
    }
}

/// A layout: panes, split in two again and again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LayoutTree {
    Pane(Uuid),
    Split {
        direction: Direction,
        ratio_percent: u8,
        first: Box<Self>,
        second: Box<Self>,
    },
}

/// A step from one layout towards another. An index is the pane's when the
/// step is taken.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum LayoutStep {
    Close {
        pane_id: Uuid,
        index: usize,
    },
    Split {
        target: Uuid,
        index: usize,
        direction: Direction,
        ratio_percent: u8,
        pane_id: Uuid,
    },
}

impl LayoutTree {
    /// The tree of a recorded layout; `None` for an empty or broken one.
    pub(super) fn from_recorded(nodes: &[RecordedNode]) -> Option<Self> {
        let mut nodes = nodes.iter();
        let tree = Self::read(&mut nodes)?;
        nodes.next().is_none().then_some(tree)
    }

    fn read(nodes: &mut std::slice::Iter<'_, RecordedNode>) -> Option<Self> {
        Some(match nodes.next()? {
            RecordedNode::Pane { pane_id } => Self::Pane(*pane_id),
            RecordedNode::Split {
                direction,
                ratio_percent,
            } => Self::Split {
                direction: match direction {
                    RecordedSplitDirection::Vertical => Direction::Vertical,
                    RecordedSplitDirection::Horizontal => Direction::Horizontal,
                },
                ratio_percent: *ratio_percent,
                first: Box::new(Self::read(nodes)?),
                second: Box::new(Self::read(nodes)?),
            },
        })
    }

    pub(super) fn first_pane(&self) -> Uuid {
        match self {
            Self::Pane(pane_id) => *pane_id,
            Self::Split { first, .. } => first.first_pane(),
        }
    }

    /// What a new session has before it is split into this.
    pub(super) fn first_pane_alone(&self) -> Self {
        Self::Pane(self.first_pane())
    }

    fn panes(&self) -> Vec<Uuid> {
        match self {
            Self::Pane(pane_id) => vec![*pane_id],
            Self::Split { first, second, .. } => {
                let mut panes = first.panes();
                panes.extend(second.panes());
                panes
            }
        }
    }

    pub(super) fn len(&self) -> usize {
        self.panes().len()
    }

    /// The index the playbook knows a pane by: its place in the layout, from 1.
    pub(super) fn index_of(&self, pane_id: Uuid) -> Option<usize> {
        self.panes()
            .iter()
            .position(|known| *known == pane_id)
            .map(|position| position + 1)
    }

    /// Turn this into `wanted`, as far as closing panes and splitting them can,
    /// and say how. Where it cannot, every pane still exists and has its index.
    pub(super) fn steps_to(&mut self, wanted: &Self) -> Vec<LayoutStep> {
        let mut steps = Vec::new();
        let wanted_panes: BTreeSet<Uuid> = wanted.panes().into_iter().collect();
        // Panes to split come before those to close: a session's last pane
        // cannot be closed.
        let kept = self
            .panes()
            .iter()
            .any(|pane_id| wanted_panes.contains(pane_id));
        if !kept {
            let last = self.panes()[self.len() - 1];
            self.split(
                last,
                Direction::Vertical,
                50,
                wanted.first_pane(),
                &mut steps,
            );
        }
        for pane_id in self.panes() {
            if !wanted_panes.contains(&pane_id)
                && let Some(index) = self.index_of(pane_id)
            {
                self.remove(pane_id);
                steps.push(LayoutStep::Close { pane_id, index });
            }
        }
        self.grow(wanted, &mut steps);
        steps
    }

    /// Add the panes of `wanted` this lacks, outer splits first: a pane is
    /// split before the parts of its halves are.
    fn grow(&mut self, wanted: &Self, steps: &mut Vec<LayoutStep>) {
        let Self::Split {
            direction,
            ratio_percent,
            first,
            second,
        } = wanted
        else {
            return;
        };
        let known = |tree: &Self, part: &Self| {
            part.panes()
                .into_iter()
                .filter(|pane_id| tree.index_of(*pane_id).is_some())
                .collect::<Vec<_>>()
        };
        match (
            known(self, first).last().copied(),
            known(self, second).first().copied(),
        ) {
            (Some(target), None) => {
                self.split(
                    target,
                    *direction,
                    *ratio_percent,
                    second.first_pane(),
                    steps,
                );
            }
            // `split-pane` only adds the second half: the two trade places.
            (None, Some(target)) => {
                self.split(
                    target,
                    *direction,
                    *ratio_percent,
                    first.first_pane(),
                    steps,
                );
            }
            (Some(_), Some(_)) | (None, None) => {}
        }
        self.grow(first, steps);
        self.grow(second, steps);
    }

    fn split(
        &mut self,
        target: Uuid,
        direction: Direction,
        ratio_percent: u8,
        pane_id: Uuid,
        steps: &mut Vec<LayoutStep>,
    ) {
        if let Some(index) = self.index_of(target)
            && self.replace(target, direction, ratio_percent, pane_id)
        {
            steps.push(LayoutStep::Split {
                target,
                index,
                direction,
                ratio_percent,
                pane_id,
            });
        }
    }

    fn replace(
        &mut self,
        target: Uuid,
        direction: Direction,
        ratio_percent: u8,
        pane_id: Uuid,
    ) -> bool {
        match self {
            Self::Pane(known) if *known == target => {
                *self = Self::Split {
                    direction,
                    ratio_percent,
                    first: Box::new(Self::Pane(target)),
                    second: Box::new(Self::Pane(pane_id)),
                };
                true
            }
            Self::Pane(_) => false,
            Self::Split { first, second, .. } => {
                first.replace(target, direction, ratio_percent, pane_id)
                    || second.replace(target, direction, ratio_percent, pane_id)
            }
        }
    }

    /// Remove a pane; its sibling takes its place.
    fn remove(&mut self, pane_id: Uuid) {
        let Self::Split { first, second, .. } = self else {
            return;
        };
        if **first == Self::Pane(pane_id) {
            *self = (**second).clone();
        } else if **second == Self::Pane(pane_id) {
            *self = (**first).clone();
        } else {
            first.remove(pane_id);
            second.remove(pane_id);
        }
    }
}
