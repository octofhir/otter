//! Reduce a nonescaping RegExp exec result to its capture-length sum.
//!
//! # Contents
//! - Prove the complete null arm and unit-step reduction of every capture.
//! - Check uses in SSA and reconstruction states, then replace the region.
//!
//! # Invariants
//! - One guarded original exec runs, followed only by own array and string
//!   reads. A nonparticipating capture contributes zero, as does an empty
//!   one. The reduction includes group zero.
//! - No array, capture, loop value or reconstruction reference escapes the
//!   region. The only output is its checked Int32 sum.
//! - The projection owns the original call's eager state. A declined leaf
//!   has made no observable change and resumes at that exact call.
//! - No block entered by OSR is removed.

use crate::intrinsic_calls::IntrinsicMethodForm;
use otter_vm::jit::JitElementRepr;
use otter_vm::value::tag::{VALUE_NULL, VALUE_UNDEFINED};

use super::builder::Built;
use super::ir::{BlockId, BranchKind, Condition, Graph, Kind, NodeId, Repr};

struct Reduction {
    call: NodeId,
    source: BlockId,
    join: BlockId,
    result: NodeId,
    blocks: [BlockId; 8],
}

pub(super) fn reduce(built: &mut Built) {
    let graph = &mut built.graph;
    let mut reductions = Vec::new();
    let mut private = None;
    for &source in &built.layout {
        let Some(plan) = recognize(graph, source) else {
            continue;
        };
        let private = private.get_or_insert_with(|| vec![false; graph.blocks.len()]);
        if plan.blocks.contains(&plan.source)
            || plan.blocks.contains(&plan.join)
            || built
                .osr_entry
                .is_some_and(|entry| plan.blocks.contains(&entry))
            || private[plan.source.0 as usize]
            || plan.blocks.iter().any(|b| private[b.0 as usize])
        {
            continue;
        }
        for &block in &plan.blocks {
            private[block.0 as usize] = true;
        }
        reductions.push(plan);
    }
    if reductions.is_empty() {
        return;
    }

    // Index only the definitions whose representation or reachability would
    // change. A single walk rejects escaping uses in any proposed region.
    let mut owner = vec![None; graph.nodes.len()];
    for (index, plan) in reductions.iter().enumerate() {
        owner[plan.call.0 as usize] = Some(index);
        for &block in &plan.blocks {
            for id in nodes(graph, block) {
                owner[id.0 as usize] = Some(index);
            }
        }
    }
    let mut escapes = vec![false; reductions.len()];
    let mut check_use = |user: NodeId, value: NodeId| {
        if let Some(index) = owner[value.0 as usize] {
            let plan = &reductions[index];
            if user == plan.call
                || (owner[user.0 as usize] != Some(index)
                    && user != plan.result
                    && Some(user) != graph.block(plan.source).control)
            {
                escapes[index] = true;
            }
        }
    };
    for &block in &built.layout {
        for user in nodes(graph, block) {
            let node = graph.node(user);
            for &value in &node.inputs {
                check_use(user, value);
            }
            let lazy = node.lazy.filter(|_| {
                owner[user.0 as usize].is_none_or(|index| reductions[index].call != user)
            });
            for state in [node.eager, lazy].into_iter().flatten() {
                for value in graph.state_values(state) {
                    check_use(user, value);
                }
            }
        }
    }
    let mut removed = vec![false; graph.blocks.len()];
    for plan in reductions
        .into_iter()
        .zip(escapes)
        .filter_map(|(plan, escapes)| (!escapes).then_some(plan))
    {
        let call = graph.node_mut(plan.call);
        call.kind = Kind::RegExpCaptureLengthSum;
        call.repr = Repr::Int32;
        call.lazy = None;
        let control = graph.block(plan.source).control.expect("proved branch");
        let control = graph.node_mut(control);
        control.kind = Kind::Jump(plan.join);
        control.inputs.clear();
        control.eager = None;
        control.lazy = None;
        graph.block_mut(plan.join).predecessors.clear();
        graph.block_mut(plan.join).predecessors.push(plan.source);
        graph.node_mut(plan.result).inputs.clear();
        graph.node_mut(plan.result).inputs.push(plan.call);
        for block in plan.blocks {
            *graph.block_mut(block) = Default::default();
            removed[block.0 as usize] = true;
        }
    }
    built.layout.retain(|block| !removed[block.0 as usize]);
    built
        .loop_headers
        .retain(|header| !removed[header.block.0 as usize]);
}

fn nodes(graph: &Graph, block: BlockId) -> impl Iterator<Item = NodeId> + '_ {
    let block = graph.block(block);
    block
        .phis
        .iter()
        .chain(&block.body)
        .chain(&block.control)
        .copied()
}

fn recognize(graph: &Graph, source: BlockId) -> Option<Reduction> {
    let call = *graph.block(source).body.last()?;
    let exec = graph.node(call);
    if exec.kind != Kind::BuiltinMethod(IntrinsicMethodForm::RegExpExec)
        || exec.eager.is_none()
        || exec.inputs.len() != 2
    {
        return None;
    }
    let (kind, inputs, a, b) = branch(graph, source)?;
    let (miss, prepare) = match kind {
        BranchKind::WordEqual(bits) if u64::from(bits) == VALUE_NULL => (a, b),
        BranchKind::Truthy => (b, a),
        _ => return None,
    };
    if inputs != [call] || !empty_arm(graph, miss, source) || !arm(graph, prepare, source) {
        return None;
    }
    let join = jump(graph, miss)?;
    let header = jump(graph, prepare)?;
    let (kind, inputs, element, done) = branch(graph, header)?;
    let [index, length] = *inputs else {
        return None;
    };
    if kind != BranchKind::Int32(Condition::Less)
        || !graph.block(header).is_loop
        || !graph.block(header).body.is_empty()
        || !arm(graph, element, header)
        || !arm(graph, done, header)
        || jump(graph, done)? != join
        || !pair(graph, join, miss, done)
    {
        return None;
    }
    let length_node = graph.node(length);
    if !matches!(length_node.kind, Kind::LoadArrayLength { .. })
        || length_node.block != Some(prepare)
        || length_node.inputs.as_slice() != [call]
    {
        return None;
    }
    let (kind, inputs, first, second) = branch(graph, element)?;
    let [capture] = *inputs else {
        return None;
    };
    let (measure, skip) = match kind {
        BranchKind::Truthy => (first, second),
        BranchKind::WordEqual(bits) if u64::from(bits) == VALUE_UNDEFINED => (second, first),
        _ => return None,
    };
    let load = graph.node(capture);
    let [base, key] = load.inputs[..] else {
        return None;
    };
    if key != index
        || load.block != Some(element)
        || !matches!(
            load.kind,
            Kind::LoadPresentElement { exact_int32: false }
                | Kind::LoadElement(JitElementRepr::Boxed)
        )
        || !arm(graph, measure, element)
        || !empty_arm(graph, skip, element)
    {
        return None;
    }
    let base_node = graph.node(base);
    if !matches!(base_node.kind, Kind::LoadElementsBase { .. })
        || base_node.block != Some(prepare)
        || base_node.inputs.as_slice() != [call]
    {
        return None;
    }
    let latch = jump(graph, measure)?;
    let tail = graph.block(latch);
    if jump(graph, skip)? != latch
        || !pair(graph, latch, measure, skip)
        || graph.node(tail.control?).kind != Kind::JumpLoop(header)
        || !pair(graph, header, prepare, latch)
    {
        return None;
    }
    let [result] = graph.block(join).phis.as_slice() else {
        return None;
    };
    let result = *result;
    let sum = phi_input(graph, join, result, done)?;
    let zero = |id| graph.node(id).kind == Kind::ConstInt32(0);
    if !zero(phi_input(graph, join, result, miss)?)
        || !zero(phi_input(graph, header, index, prepare)?)
        || !zero(phi_input(graph, header, sum, prepare)?)
    {
        return None;
    }
    let step = phi_input(graph, header, index, latch)?;
    let selection = phi_input(graph, header, sum, latch)?;
    let addition = phi_input(graph, latch, selection, measure)?;
    let advance = graph.node(step);
    if phi_input(graph, latch, selection, skip)? != sum
        || !matches!(advance.kind, Kind::Int32Add | Kind::Int32AddWrapping)
        || advance.block != Some(latch)
        || !sum_of(advance.inputs.as_slice(), index, |id| {
            graph.node(id).kind == Kind::ConstInt32(1)
        })
    {
        return None;
    }
    let [units, add] = graph.block(measure).body.as_slice() else {
        return None;
    };
    let units_node = graph.node(*units);
    let add_node = graph.node(*add);
    if *add != addition
        || units_node.kind != Kind::LoadStringLength
        || units_node.inputs.as_slice() != [capture]
        || add_node.kind != Kind::Int32Add
        || !sum_of(add_node.inputs.as_slice(), sum, |id| id == *units)
    {
        return None;
    }
    if !loop_scaffolding(
        graph,
        [prepare, element, latch, done],
        [call, length, base, index, capture, step],
    ) {
        return None;
    }
    let blocks = [miss, prepare, header, element, measure, skip, latch, done];
    for (index, block) in blocks.iter().enumerate() {
        if blocks[..index].contains(block) {
            return None;
        }
    }
    Some(Reduction {
        call,
        source,
        join,
        result,
        blocks,
    })
}

fn loop_scaffolding(
    graph: &Graph,
    [prepare, element, latch, done]: [BlockId; 4],
    [call, length, base, index, capture, step]: [NodeId; 6],
) -> bool {
    let element_length = |id| {
        let node = graph.node(id);
        matches!(node.kind, Kind::LoadElementsLength { .. })
            && node.block == Some(prepare)
            && node.inputs.as_slice() == [call]
    };
    let zero = |id| graph.node(id).kind == Kind::ConstInt32(0);
    let trip_count = |node: NodeId| {
        let node = graph.node(node);
        matches!(node.kind, Kind::CheckLoopTripCount { inclusive: false })
            && node.block == Some(prepare)
            && matches!(node.inputs[..], [start, end] if zero(start) && end == length)
    };
    graph.block(prepare).body.iter().all(|&id| {
        let node = graph.node(id);
        id == length
            || id == base
            || element_length(id)
            || trip_count(id)
            || match node.kind {
                Kind::CheckElements { .. } => node.inputs.as_slice() == [call],
                Kind::CheckLoopIndexRange { .. } => matches!(node.inputs[..], [start, count, end]
                    if zero(start) && trip_count(count) && element_length(end)),
                Kind::LoadBackedgeFuel => node.inputs.is_empty(),
                _ => false,
            }
    }) && graph.block(element).body.iter().all(|&id| {
        let node = graph.node(id);
        id == capture
            || (node.kind == Kind::CheckBounds
                && matches!(node.inputs[..], [key, end] if key == index && element_length(end)))
    }) && graph.block(latch).body.iter().all(|&id| {
        let node = graph.node(id);
        id == step || (node.kind == Kind::DecrementBackedgeFuel && node.inputs.len() == 1)
    }) && graph
        .block(done)
        .body
        .iter()
        .all(|&id| graph.node(id).kind == Kind::StoreBackedgeFuel)
}

fn branch(graph: &Graph, block: BlockId) -> Option<(BranchKind, &[NodeId], BlockId, BlockId)> {
    let node = graph.node(graph.block(block).control?);
    let Kind::Branch {
        kind,
        if_true,
        if_false,
    } = node.kind
    else {
        return None;
    };
    Some((kind, &node.inputs, if_true, if_false))
}

fn jump(graph: &Graph, block: BlockId) -> Option<BlockId> {
    match graph.node(graph.block(block).control?).kind {
        Kind::Jump(target) => Some(target),
        _ => None,
    }
}

fn arm(graph: &Graph, block: BlockId, parent: BlockId) -> bool {
    let block = graph.block(block);
    block.predecessors.as_slice() == [parent] && block.phis.is_empty()
}

fn empty_arm(graph: &Graph, block: BlockId, parent: BlockId) -> bool {
    arm(graph, block, parent) && graph.block(block).body.is_empty()
}

fn pair(graph: &Graph, block: BlockId, a: BlockId, b: BlockId) -> bool {
    let predecessors = &graph.block(block).predecessors;
    a != b && predecessors.len() == 2 && predecessors.contains(&a) && predecessors.contains(&b)
}

fn phi_input(graph: &Graph, block: BlockId, phi: NodeId, predecessor: BlockId) -> Option<NodeId> {
    let block = graph.block(block);
    if !block.phis.contains(&phi) || graph.node(phi).repr != Repr::Int32 {
        return None;
    }
    let incoming = block
        .predecessors
        .iter()
        .position(|&id| id == predecessor)?;
    graph.node(phi).inputs.get(incoming).copied()
}

fn sum_of(inputs: &[NodeId], first: NodeId, second: impl Fn(NodeId) -> bool) -> bool {
    matches!(*inputs, [a, b] if (a == first && second(b)) || (b == first && second(a)))
}
