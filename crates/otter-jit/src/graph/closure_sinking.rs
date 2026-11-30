//! Defer a closure allocation until paths that use the callable.
//!
//! # Contents
//! - Find one cold materialization point that dominates the closure's calls.
//! - Leave a virtual closure in earlier eager and lazy frame states.
//! - Forward the immutable context of a closure constructed in Graph.
//!
//! # Invariants
//! The allocation only moves into a dominated region and runs at most once
//! per source execution. The three original lexical values stay live until
//! materialization. A phi uses the closure on its incoming edge, where an
//! actual identity must already exist. Other ordinary uses must belong to the
//! call or inline-entry sequence. Frame states and calls refer to that same
//! identity after the sink, including on exits inside an inlined callee.
//!
//! # See also
//! - `super::frame` lowers virtual closure recipes to collector-visible homes.

use otter_vm::JitCompileSnapshot;
use rustc_hash::{FxHashMap, FxHashSet};

use super::dominators::{Dominators, successors};
use super::ir::{BlockId, FrameStateId, Graph, Kind, NodeId, Repr};

struct Use {
    block: BlockId,
    phi_input: Option<(NodeId, usize)>,
}

pub(super) fn sink(graph: &mut Graph, layout: &[BlockId], view: &JitCompileSnapshot) {
    forward_contexts(graph, layout);
    // Only the root's prepared lexical allocations participate. Inlined calls
    // can still recover such a closure as an outer-frame value.
    let candidates: FxHashSet<_> = layout
        .iter()
        .flat_map(|&block| &graph.block(block).body)
        .copied()
        .filter(|&id| {
            let node = graph.node(id);
            node.kind == Kind::NewClosure
                && node.origin == 0
                && view
                    .instructions
                    .get(node.pc as usize)
                    .is_some_and(|instruction| {
                        instruction.op(&view.code_block) == otter_bytecode::Op::MakeClosure
                            && view.closure_allocations.contains_key(&instruction.byte_pc)
                    })
        })
        .collect();
    if candidates.is_empty() {
        return;
    }
    let mut rejected = FxHashSet::default();
    let mut uses: FxHashMap<NodeId, Vec<Use>> = FxHashMap::default();
    let placed = layout.iter().flat_map(|&block| {
        let block = graph.block(block);
        block
            .phis
            .iter()
            .chain(&block.body)
            .chain(&block.control)
            .copied()
    });
    let virtuals = graph.nodes.iter().enumerate().filter_map(|(index, node)| {
        matches!(
            node.kind,
            Kind::VirtualObject { .. } | Kind::VirtualClosure { .. } | Kind::VirtualArray
        )
        .then_some(NodeId(index as u32))
    });
    for id in placed.chain(virtuals) {
        let node = graph.node(id);
        for (operand, &input) in node.inputs.iter().enumerate() {
            if !candidates.contains(&input) {
                continue;
            }
            if node.kind == Kind::Phi {
                let block = node.block.expect("placed closure phi");
                let predecessor = graph.block(block).predecessors[operand];
                uses.entry(input).or_default().push(Use {
                    block: predecessor,
                    phi_input: Some((id, operand)),
                });
            } else if operand == 0
                && matches!(
                    node.kind,
                    Kind::CallJs {
                        construct: false,
                        ..
                    } | Kind::CheckFunction { .. }
                        | Kind::LoadClosureContext
                )
            {
                uses.entry(input).or_default().push(Use {
                    block: node.block.expect("placed closure use"),
                    phi_input: None,
                });
            } else {
                rejected.insert(input);
            }
        }
    }

    let dominators = Dominators::compute(graph, layout);
    // Use layout order so the two entry paths produce the same graph from the
    // same set of candidates regardless of the hash table's key order.
    let allocations: Vec<_> = layout
        .iter()
        .flat_map(|&block| &graph.block(block).body)
        .copied()
        .filter(|id| candidates.contains(id) && !rejected.contains(id))
        .collect();
    for id in allocations {
        let Some(consumers) = uses.get(&id) else {
            continue;
        };
        let Some(source) = graph.node(id).block else {
            continue;
        };
        let mut target = consumers[0].block;
        for consumer in &consumers[1..] {
            let block = consumer.block;
            while !dominators.dominates(target, block) && target != source {
                target = dominators.immediate(target).unwrap_or(source);
            }
        }
        if target == source
            || !dominators.dominates(source, target)
            || !keeps_one_identity(graph, &dominators, target, source, id)
        {
            continue;
        }
        let Some((position, state)) = entry_state(graph, target, id) else {
            continue;
        };
        let original = graph.node(id).clone();
        graph.position = original.pc;
        graph.origin = original.origin;
        let real = graph.add_node(Kind::NewClosure, &original.inputs, Repr::Tagged);
        graph.node_mut(real).eager = Some(state);
        graph.node_mut(real).block = Some(target);

        let data = graph.node_mut(id);
        data.kind = Kind::VirtualClosure {
            function_id: view.code_block.id,
            pc: original.pc,
        };
        data.block = None;
        data.eager = None;
        data.lazy = None;
        graph.block_mut(source).body.retain(|&node| node != id);
        // Materialize only on the incoming paths that actually carry this
        // closure. An OSR or untaken edge keeps its already existing value.
        for consumer in consumers {
            if let Some((phi, operand)) = consumer.phi_input {
                debug_assert!(dominators.dominates(target, consumer.block));
                graph.node_mut(phi).inputs[operand] = real;
            }
        }

        let mut rewrite = FxHashMap::default();
        for &block in layout {
            if !dominators.dominates(target, block) {
                continue;
            }
            let block_data = graph.block(block);
            let start = if block == target { position } else { 0 };
            let nodes: Vec<_> = block_data.body[start..]
                .iter()
                .chain(&block_data.control)
                .copied()
                .collect();
            for node in nodes {
                let data = graph.node(node);
                let eager = data.eager;
                let lazy = data.lazy;
                let eager = eager.map(|state| replace_state(graph, state, id, real, &mut rewrite));
                let lazy = lazy.map(|state| replace_state(graph, state, id, real, &mut rewrite));
                let data = graph.node_mut(node);
                for input in &mut data.inputs {
                    if *input == id {
                        *input = real;
                    }
                }
                data.eager = eager;
                data.lazy = lazy;
            }
        }
        graph.block_mut(target).body.insert(position, real);
    }
}

/// The successful closure allocation stores exactly its boxed context.
fn forward_contexts(graph: &mut Graph, layout: &[BlockId]) {
    let mut replacements = FxHashMap::default();
    for &block in layout {
        for &id in &graph.block(block).body {
            let node = graph.node(id);
            if node.kind == Kind::LoadClosureContext {
                let closure = graph.node(node.inputs[0]);
                if closure.kind == Kind::NewClosure {
                    replacements.insert(id, closure.inputs[0]);
                }
            }
        }
    }
    if replacements.is_empty() {
        return;
    }
    let rewrite = |id: &mut NodeId| {
        while let Some(&value) = replacements.get(id) {
            *id = value;
        }
    };
    for node in &mut graph.nodes {
        node.inputs.iter_mut().for_each(rewrite);
    }
    for state in &mut graph.frame_states {
        state.for_each_value_mut(rewrite);
    }
    for &block in layout {
        graph
            .block_mut(block)
            .body
            .retain(|id| !replacements.contains_key(id));
    }
}

/// Choose a state before the first call or mutation in the destination block.
fn entry_state(graph: &Graph, block: BlockId, closure: NodeId) -> Option<(usize, FrameStateId)> {
    for (position, &id) in graph.block(block).body.iter().enumerate() {
        let data = graph.node(id);
        if let Some(state) = data.eager {
            return graph
                .state_values(state)
                .contains(&closure)
                .then_some((position, state));
        }
        let properties = data.kind.properties();
        if properties.effectful || properties.call || data.inputs.contains(&closure) {
            return None;
        }
    }
    None
}

/// After the call, JavaScript could already have observed the callable's
/// identity. No reconverged state can recreate it as a different identity.
/// Also reject paths that return to the sink without executing the source.
fn keeps_one_identity(
    graph: &Graph,
    dominators: &Dominators,
    target: BlockId,
    source: BlockId,
    closure: NodeId,
) -> bool {
    let mut pending = successors(graph, target).to_vec();
    let mut seen = FxHashSet::default();
    while let Some(block) = pending.pop() {
        if block == target {
            return false;
        }
        if block == source || !seen.insert(block) {
            continue;
        }
        let data = graph.block(block);
        if !dominators.dominates(target, block)
            && data.body.iter().chain(&data.control).any(|&node| {
                let data = graph.node(node);
                [data.eager, data.lazy]
                    .into_iter()
                    .flatten()
                    .any(|state| graph.state_values(state).contains(&closure))
            })
        {
            return false;
        }
        pending.extend(successors(graph, block));
    }
    true
}

fn replace_state(
    graph: &mut Graph,
    state: FrameStateId,
    virtual_value: NodeId,
    real: NodeId,
    rewritten: &mut FxHashMap<FrameStateId, FrameStateId>,
) -> FrameStateId {
    if let Some(&state) = rewritten.get(&state) {
        return state;
    }

    let mut data = graph.frame_state(state).clone();
    let mut changed = false;
    if let Some(caller) = &mut data.caller {
        let new = replace_state(graph, caller.state, virtual_value, real, rewritten);
        changed = caller.state != new;
        caller.state = new;
    }
    data.for_each_value_mut(|value| {
        if *value == virtual_value {
            *value = real;
            changed = true;
        }
    });
    let updated = if changed {
        graph.add_frame_state(data)
    } else {
        state
    };
    rewritten.insert(state, updated);
    updated
}
