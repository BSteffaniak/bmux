//! Diagram types: one module per type, each with an AST, a parser (`parse`), a layout
//! (`layout`), and an element count for resource limits (`element_count`).

pub mod class;
pub mod common;
pub mod er;
pub mod flowchart;
pub mod gantt;
pub mod gitgraph;
pub mod journey;
pub mod mindmap;
pub mod pie;
pub mod quadrant;
pub mod sequence;
pub mod state;
pub mod timeline;
pub mod xychart;
