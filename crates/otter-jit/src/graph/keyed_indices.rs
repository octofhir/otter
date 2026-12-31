//! Preserve Int32 SSA operands in generic indexed loads and stores.
//!
//! # Contents
//! - `keep_int32` removes eager key and numeric store-value boxing.
//!
//! # Invariants
//! Machine lowering keeps raw indices and primitive numeric store values
//! through indexed storage and boxes them when tagged storage or an ABI
//! boundary requires a JavaScript Value.
//! Interpreter frame states keep their original reconstruction recipe.

use super::ir::{BlockId, Graph, Kind};

/// Keep Int32 operands unboxed through the cached element access.
pub(super) fn keep_int32(graph: &mut Graph, layout: &[BlockId]) {
    let mut changed = false;
    for &block in layout {
        for index in 0..graph.block(block).body.len() {
            let access = graph.block(block).body[index];
            let data = graph.node(access);
            if !matches!(
                data.kind,
                Kind::LoadKeyedCached { .. } | Kind::StoreKeyedCached { .. }
            ) {
                continue;
            }
            let input_count = data.inputs.len();
            for index in 1..input_count {
                let input = graph.node(graph.node(access).inputs[index]);
                if input.kind == Kind::Int32ToTagged {
                    let raw = input.inputs[0];
                    graph.node_mut(access).inputs[index] = raw;
                    changed = true;
                }
            }
        }
    }
    if changed {
        super::dead_values::remove(graph, layout);
    }
}
