//! Elide Array literals whose elements the builder forwarded to their users.
//!
//! # Contents
//! - Replace a literal with a fixed-array recipe when it has no machine use.
//! - Keep its original SSA elements available for moving GC and deoptimization.
//!
//! # Invariants
//! A real consumer, including a phi or an opaque call, keeps the allocation.
//! A recipe only names a literal whose complete contents are explicit in
//! Graph. A shared constant boilerplate has no operands and stays allocated.
//!
//! # See also
//! - `super::builder` forwards present elements before lowering a selected read.
//! - `super::frame` records the fixed-array materialization recipe.

use otter_vm::deopt::VirtualObjectKind;
use rustc_hash::FxHashSet;

use super::ir::{BlockId, Graph, Kind};

pub(super) fn elide(graph: &mut Graph, layout: &[BlockId]) {
    let mut literals = FxHashSet::default();
    for &block in layout {
        for &id in &graph.block(block).body {
            let node = graph.node(id);
            if node.kind == Kind::NewArrayLiteral
                && !node.inputs.is_empty()
                && node.inputs.iter().all(|&input| {
                    graph.node(input).kind != Kind::ConstTagged(otter_vm::value::tag::VALUE_HOLE)
                })
            {
                literals.insert(id);
            }
        }
    }
    if literals.is_empty() {
        return;
    }

    for &block in layout {
        let data = graph.block(block);
        for &id in data.phis.iter().chain(&data.body).chain(&data.control) {
            for input in &graph.node(id).inputs {
                literals.remove(input);
            }
        }
    }
    for &block in layout {
        graph.defer_in_block(block, |id| {
            literals
                .contains(&id)
                .then_some(VirtualObjectKind::FixedArray)
        });
    }
}
