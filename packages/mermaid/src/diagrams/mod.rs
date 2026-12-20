//! Diagram types: one module per type, each with an AST, a parser (`parse`), a layout
//! (`layout`), and an element count for resource limits (`element_count`).

pub mod architecture;
pub mod block;
pub mod c4;
pub mod class;
pub mod common;
pub mod er;
pub mod flowchart;
pub mod gantt;
pub mod gitgraph;
pub mod journey;
pub mod kanban;
pub mod mindmap;
pub mod packet;
pub mod pie;
pub mod quadrant;
pub mod radar;
pub mod requirement;
pub mod sankey;
pub mod sequence;
pub mod state;
pub mod timeline;
pub mod treemap;
pub mod xychart;
