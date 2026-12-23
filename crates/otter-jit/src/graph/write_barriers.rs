//! Elide remembered-set work for stores that cannot introduce an edge.
//!
//! # Contents
//! - Omit the ordinary insertion barrier for a proved immediate Value.
//!
//! # Invariants
//! The original store and field-type observation stay in place. Unproved
//! values keep their barrier, including every pointer and unresolved merge.
//! Element barriers still own their slab's dirty interval.
//!
//! # See also
//! - `otter_gc::GcHeap::record_write` shades the new child, if any.

use super::ir::{BlockId, Graph, Kind, NodeId, Repr};
use otter_vm::value::tag::NOT_CELL_MASK;
use rustc_hash::FxHashSet;

pub(super) fn is_immediate(graph: &Graph, value: NodeId) -> bool {
    let value = graph.node(value);
    match value.kind {
        Kind::ConstTagged(bits) => bits & NOT_CELL_MASK != 0,
        Kind::Int32ToTagged | Kind::Float64ToTagged => true,
        _ => value.repr == Repr::Tagged && value.kind.produces_boolean(),
    }
}

pub(super) fn is_boxed_int32(graph: &Graph, value: NodeId) -> bool {
    match graph.node(value).kind {
        Kind::Int32ToTagged => true,
        Kind::ConstTagged(bits) => otter_vm::Value::from_immediate_bits(bits)
            .as_i32()
            .is_some(),
        _ => false,
    }
}

pub(super) fn elide_immediates(graph: &mut Graph, layout: &[BlockId]) {
    let mut dead = FxHashSet::default();
    for &block in layout {
        for &node in &graph.block(block).body {
            let data = graph.node(node);
            if data.kind == Kind::WriteBarrier && is_immediate(graph, data.inputs[1]) {
                dead.insert(node);
            }
        }
    }
    if dead.is_empty() {
        return;
    }
    for &block in layout {
        graph
            .block_mut(block)
            .body
            .retain(|node| !dead.contains(node));
    }
}
