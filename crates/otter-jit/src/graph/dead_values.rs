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
//! - Each node, frame and virtual recipe is visited once for reachability.
//! - Use counts preserve operand multiplicity in full reconstruction recipes.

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
    let mut recipes = vec![false; graph.nodes.len()];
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
            let mut cursor = Some(state);
            while let Some(frame) = cursor {
                if std::mem::replace(&mut states[frame.0 as usize], true) {
                    break;
                }
                let frame = graph.frame_state(frame);
                for value in frame.values() {
                    graph.visit_value_recipe(
                        value,
                        &mut |recipe| !std::mem::replace(&mut recipes[recipe.0 as usize], true),
                        &mut |operand| {
                            work.push(operand);
                            true
                        },
                    );
                }
                cursor = frame.caller.as_ref().map(|caller| caller.state);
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
    use_counts_for(graph, |_| true)
}

pub(super) fn use_counts_for(graph: &Graph, include_node: impl Fn(NodeId) -> bool) -> Vec<u8> {
    let mut used = vec![0u8; graph.nodes.len()];
    let mut add = |value: NodeId| {
        let count = &mut used[value.0 as usize];
        *count = count.saturating_add(1);
    };
    let mut seen_states = vec![false; graph.frame_states.len()];
    for block in &graph.blocks {
        for &node in block
            .phis
            .iter()
            .chain(&block.body)
            .chain(block.control.iter())
        {
            if !include_node(node) {
                continue;
            }
            let data = graph.node(node);
            data.inputs.iter().copied().for_each(&mut add);
            for state in [data.eager, data.lazy].into_iter().flatten() {
                if std::mem::replace(&mut seen_states[state.0 as usize], true) {
                    continue;
                }
                graph.for_each_state_operand(state, &mut add);
            }
        }
    }
    used
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::ir::{FrameState, InlineCaller, Kind};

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

    #[test]
    fn shared_caller_and_virtual_operands_keep_exact_reconstruction_inputs() {
        let mut graph = Graph::default();
        let block = graph.new_block();
        let raw = graph.constant(Kind::ConstInt32(42));
        let field = graph.add_node(Kind::Int32ToTagged, &[raw], Repr::Tagged);
        let unused = graph.add_node(Kind::Int32ToTagged, &[raw], Repr::Tagged);
        let object = graph.add_node(
            Kind::Virtual(otter_vm::deopt::VirtualObjectKind::Shaped { shape: 0 }),
            &[field],
            Repr::Tagged,
        );
        let undefined = graph.constant(Kind::ConstTagged(crate::entry::VALUE_UNDEFINED));
        let outer = graph.add_frame_state(FrameState {
            pc: 4,
            byte_pc: 16,
            function_id: 1,
            register_count: 1,
            registers: vec![(0, object)],
            caller: None,
        });
        for pc in 0..2 {
            let inner = graph.add_frame_state(FrameState {
                pc,
                byte_pc: 4 * pc,
                function_id: 2,
                register_count: 2,
                registers: vec![(0, object), (1, field)],
                caller: Some(InlineCaller {
                    state: outer,
                    return_register: 0,
                    closure: undefined,
                    this: object,
                    new_target: undefined,
                    arguments: Some(smallvec::smallvec![object]),
                }),
            });
            let operands = graph.all_state_values();
            assert_eq!(operands.of(inner), &[field, undefined, undefined, field]);
            assert!(operands.materializes(inner));
            assert!(graph.state_reads(inner, field));
            assert!(!graph.state_reads(inner, object));
            let check = graph.add_node(Kind::CheckDependencies, &[], Repr::None);
            graph.node_mut(check).eager = Some(inner);
            graph.block_mut(block).body.push(check);
        }
        graph.block_mut(block).body.extend([field, unused]);
        assert_eq!(use_counts(&graph)[field.0 as usize], 4);
        remove(&mut graph, &[block]);
        assert!(graph.block(block).body.contains(&field));
        assert!(!graph.block(block).body.contains(&unused));
    }
}
