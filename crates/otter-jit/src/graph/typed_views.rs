//! Reuse the immutable type of a proved typed-array receiver.
//!
//! # Contents
//! - Keep the backing-store read and drop repeated type and element-kind tests
//!   on the same tagged SSA receiver.
//!
//! # Invariants
//! Cached-base checks describe typed-array cells and their immutable element
//! kind. Reuse requires a successful dominating check in the same graph.
//! Each access still reads the current base and retains its independent
//! detach protection and original deopt state.
//!
//! # See also
//! - `super::dependency_checks` owns generation-wide detach protection.

use super::dominators::Dominators;
use super::ir::{BlockId, Graph, Kind, NodeId};
use otter_vm::binary::typed_array::TYPED_ARRAY_BODY_TYPE_TAG;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

pub(super) fn reuse_types(graph: &mut Graph, layout: &[BlockId]) {
    let mut checks = FxHashMap::<NodeId, SmallVec<[(NodeId, BlockId, usize); 2]>>::default();
    for &block in layout {
        for (position, &node) in graph.block(block).body.iter().enumerate() {
            let data = graph.node(node);
            if matches!(
                data.kind,
                Kind::CheckElements {
                    type_tag: TYPED_ARRAY_BODY_TYPE_TAG,
                    guards: [_, None],
                    holes: None,
                    cached_base: Some(_),
                }
            ) {
                checks
                    .entry(data.inputs[0])
                    .or_default()
                    .push((node, block, position));
            }
        }
    }
    if checks.is_empty() {
        return;
    }

    let dominators = Dominators::compute(graph, layout);
    let mut proved = Vec::new();
    for sites in checks.into_values() {
        for &(node, block, position) in &sites {
            let kind = &graph.node(node).kind;
            let dominates = |&(_, proof, at): &(NodeId, BlockId, usize)| {
                if block == proof {
                    at < position
                } else {
                    dominators.dominates(proof, block)
                }
            };
            if sites
                .iter()
                .any(|site| dominates(site) && graph.node(site.0).kind == *kind)
            {
                let Kind::CheckElements {
                    cached_base: Some(byte),
                    ..
                } = *kind
                else {
                    unreachable!("collected cached base")
                };
                proved.push((node, byte));
            }
        }
    }
    for (node, byte) in proved {
        graph.node_mut(node).kind = Kind::LoadElementsBase {
            byte,
            check_nonnull: true,
        };
    }
}
