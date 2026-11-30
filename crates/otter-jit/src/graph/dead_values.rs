//! Remove unused, effect-free Graph body values by marking their consumers.
//!
//! # Contents
//! - remove follows uses backwards from controls, phis, and body
//!   operations that may have observable effects.
//! - After dependency placement, a protected method read with a proved
//!   receiver is retained only when its result is live.
//!
//! # Invariants
//! - Only pure body nodes can disappear. Every phi, control, check, and
//!   effectful operation keeps its placement.
//! - A visited reconstruction state keeps its frame-chain values and all
//!   virtual materialization inputs, even when no instruction uses them.
//! - Each node and each distinct referenced state is visited once.
//!
//! # See also
//! - super::ir::Graph::state_values defines the reconstruction inputs.

use super::ir::{BlockId, Graph, NodeId, Repr};

pub(crate) fn remove(graph: &mut Graph, layout: &[BlockId]) {
    remove_from(graph, layout.iter().copied(), |_| false);
}

/// Each selected method read has a proved receiver and an independent
/// dominating chain check. Its own read cannot deopt or invoke JS.
pub(super) fn remove_after_dependencies(graph: &mut Graph, protected: &[bool]) {
    let blocks = (0..graph.blocks.len()).map(|index| BlockId(index as u32));
    remove_from(graph, blocks, |id| {
        protected.get(id.0 as usize) == Some(&true)
    });
}

fn remove_from(
    graph: &mut Graph,
    blocks: impl Iterator<Item = BlockId> + Clone,
    is_pure_read: impl Fn(NodeId) -> bool,
) {
    let mut used = vec![false; graph.nodes.len()];
    let mut states = vec![false; graph.frame_states.len()];
    let mut work = Vec::<NodeId>::new();
    for block in blocks.clone() {
        let block = graph.block(block);
        work.extend(block.phis.iter().chain(&block.control).copied());
        work.extend(block.body.iter().copied().filter(|&id| {
            if is_pure_read(id) {
                return false;
            }
            let node = graph.node(id);
            let props = node.kind.properties();
            node.repr == Repr::None
                || props.effectful
                || props.eager_deopt
                || props.lazy_deopt
                || props.call
        }));
    }

    while let Some(id) = work.pop() {
        if std::mem::replace(&mut used[id.0 as usize], true) {
            continue;
        }
        let node = graph.node(id);
        work.extend(node.inputs.iter().copied());
        for state in [node.eager, node.lazy].into_iter().flatten() {
            if !std::mem::replace(&mut states[state.0 as usize], true) {
                work.extend(graph.state_values(state));
            }
        }
    }

    for block in blocks {
        graph
            .block_mut(block)
            .body
            .retain(|node| used[node.0 as usize]);
    }
}

/// Count operand uses and reconstruction references, saturating for heavily shared nodes.
pub(super) fn use_counts(graph: &Graph) -> Vec<u8> {
    let mut used = vec![0u8; graph.nodes.len()];
    let mut seen_states = vec![false; graph.frame_states.len()];
    for block in &graph.blocks {
        for &node in block
            .phis
            .iter()
            .chain(&block.body)
            .chain(block.control.iter())
        {
            let data = graph.node(node);
            for input in &data.inputs {
                let count = &mut used[input.0 as usize];
                *count = count.saturating_add(1);
            }
            for state in [data.eager, data.lazy].into_iter().flatten() {
                if std::mem::replace(&mut seen_states[state.0 as usize], true) {
                    continue;
                }
                for value in graph.state_values(state) {
                    let count = &mut used[value.0 as usize];
                    *count = count.saturating_add(1);
                }
            }
        }
    }
    used
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::ir::{FrameState, Kind};

    #[test]
    fn a_protected_method_and_context_survive_only_for_live_consumers() {
        for needs_context in [false, true] {
            let mut graph = Graph::default();
            let block = graph.new_block();
            let method = graph.add_node(
                Kind::LoadGuardedMethod {
                    byte_pc: 0,
                    target: 0,
                    receiver_proved: true,
                    cell_read: true,
                },
                &[],
                Repr::Tagged,
            );
            let context = graph.add_node(Kind::LoadTaggedField(24), &[method], Repr::Tagged);
            let check = graph.add_node(Kind::CheckDependencies, &[], Repr::None);
            let state = graph.add_frame_state(FrameState {
                pc: 0,
                byte_pc: 0,
                function_id: 1,
                register_count: 1,
                registers: if needs_context {
                    vec![(0, context)]
                } else {
                    vec![]
                },
                caller: None,
            });
            graph.node_mut(check).eager = Some(state);
            graph.block_mut(block).body.extend([method, context, check]);
            remove_after_dependencies(&mut graph, &[true, false, false]);
            let body = &graph.block(block).body;
            assert_eq!(body.contains(&method), needs_context);
            assert_eq!(body.contains(&context), needs_context);
            assert!(body.contains(&check));
        }
    }
}
