//! Batch a bounded byte comparison and accumulation loop.
//!
//! # Contents
//! - Recognize the equal successor of two checked local Uint8Array reads.
//! - Replace the checked sum delta, index step and poll charge together.
//!
//! # Invariants
//! - The scalar comparison still owns the first mismatch and all original
//!   eager exits. A packet advances only when all its pairs compare equal.
//! - An unchanged, fixed local view makes the extra loads unobservable.
//! - The machine checks both index spans, the loop limit and poll fuel for
//!   four vectors, then tries a single vector if that packet cannot run.
//! - The checked sum's original frame state still holds the scalar byte.
//!   If a packet overflows, deopt before committing any sum or index change.
//!
//! # See also
//! - `super::typed_copy_loop` owns the shared unit-step induction proof.

use super::builder::LoopHeader;
use super::ir::{BlockId, BranchKind, Condition, Graph, Kind, NodeId, Repr};
use super::typed_copy_loop::unit_increment;
use otter_vm::jit::JitElementRepr;

pub(super) const COUNT_BITS: i32 = 7;
pub(super) const VECTOR_BYTES: usize = 16;
pub(super) const PACKET_BYTES: usize = 4 * VECTOR_BYTES;

struct Plan {
    latch: BlockId,
    arguments: [NodeId; 8],
    sum: (NodeId, usize),
    index: (NodeId, usize),
    poll: NodeId,
}

pub(super) fn batch(graph: &mut Graph, headers: &[LoopHeader]) {
    for header in headers {
        let Some(plan) = recognize(graph, header.block) else {
            continue;
        };
        let original = (graph.position, graph.origin);
        let source = graph.node(plan.sum.0);
        (graph.position, graph.origin) = (source.pc, source.origin);
        let packet = graph.add_node(Kind::Uint8EqualSumStep, &plan.arguments, Repr::Int32);
        let shift = graph.constant(Kind::ConstInt32(COUNT_BITS));
        let mask = graph.constant(Kind::ConstInt32((1 << COUNT_BITS) - 1));
        let delta = graph.add_node(Kind::Int32ShiftRight, &[packet, shift], Repr::Int32);
        let count = graph.add_node(Kind::Int32BitAnd, &[packet, mask], Repr::Int32);
        for id in [packet, delta, count] {
            graph.node_mut(id).block = Some(plan.latch);
        }
        graph
            .block_mut(plan.latch)
            .body
            .splice(0..0, [packet, delta, count]);
        graph.node_mut(plan.sum.0).inputs[plan.sum.1] = delta;
        graph.node_mut(plan.index.0).inputs[plan.index.1] = count;
        graph.node_mut(plan.poll).inputs.push(count);
        (graph.position, graph.origin) = original;
    }
}

fn recognize(graph: &Graph, header: BlockId) -> Option<Plan> {
    let head = graph.block(header);
    if !head.body.is_empty() {
        return None;
    }
    let branch = graph.node(head.control?);
    let Kind::Branch {
        kind: BranchKind::Int32(Condition::Less),
        if_true: compare,
        if_false: _,
    } = branch.kind
    else {
        return None;
    };
    let [index, limit] = branch.inputs[..] else {
        return None;
    };
    let pair = graph.block(compare);
    if pair.predecessors.as_slice() != [header] {
        return None;
    }
    let comparison = graph.node(pair.control?);
    let Kind::Branch {
        kind,
        if_true,
        if_false,
    } = comparison.kind
    else {
        return None;
    };
    let latch = match kind {
        BranchKind::Int32(Condition::Equal) => if_true,
        BranchKind::Int32(Condition::NotEqual) => if_false,
        _ => return None,
    };
    let [difference, zero] = comparison.inputs[..] else {
        return None;
    };
    if graph.node(zero).kind != Kind::ConstInt32(0) {
        return None;
    }
    let subtract = graph.node(difference);
    if subtract.kind != Kind::Int32SubWrapping {
        return None;
    }
    let [first, second] = subtract.inputs[..] else {
        return None;
    };
    let left = graph.node(first);
    let right = graph.node(second);
    if left.kind != Kind::LoadElement(JitElementRepr::Uint8)
        || right.kind != Kind::LoadElement(JitElementRepr::Uint8)
        || left.block != Some(compare)
        || right.block != Some(compare)
    {
        return None;
    }
    let [base, from] = left.inputs[..] else {
        return None;
    };
    let [other, to] = right.inputs[..] else {
        return None;
    };
    if base != other {
        return None;
    }
    let Kind::CheckElements {
        cached_base: Some(_),
        ..
    } = graph.node(base).kind
    else {
        return None;
    };
    let [receiver] = graph.node(base).inputs[..] else {
        return None;
    };
    let tail = graph.block(latch);
    let control = graph.node(tail.control?);
    if control.kind != Kind::JumpLoop(header) || tail.predecessors.as_slice() != [compare] {
        return None;
    }
    let [poll] = control.inputs[..] else {
        return None;
    };
    let decrement = graph.node(poll);
    let [fuel] = decrement.inputs[..] else {
        return None;
    };
    if decrement.kind != Kind::DecrementBackedgeFuel {
        return None;
    }

    let back = head.predecessors.iter().position(|&p| p == latch)?;
    let invariant = |id| {
        let node = graph.node(id);
        match node.block {
            Some(block) if block == header => node.kind == Kind::Phi && node.inputs[back] == id,
            Some(block) => block != compare && block != latch,
            None => true,
        }
    };
    let affine = |id| {
        if id == index {
            return true;
        }
        let node = graph.node(id);
        node.block == Some(compare)
            && matches!(node.kind, Kind::Int32Add | Kind::Int32AddWrapping)
            && matches!(node.inputs[..], [a, b]
                if (a == index && invariant(b)) || (b == index && invariant(a)))
    };
    if !invariant(base) || !invariant(limit) || !affine(from) || !affine(to) {
        return None;
    }
    let length = |element| {
        pair.body.iter().find_map(|&id| {
            let node = graph.node(id);
            let Kind::CheckBounds = node.kind else {
                return None;
            };
            let [checked, length] = node.inputs[..] else {
                return None;
            };
            let geo = graph.node(length);
            (checked == element
                && matches!(geo.kind, Kind::LoadElementsLength { .. })
                && geo.inputs.as_slice() == [receiver]
                && invariant(length))
            .then_some((id, length))
        })
    };
    let (left_check, len) = length(from)?;
    let (right_check, right_len) = length(to)?;
    if len != right_len {
        return None;
    }
    if pair
        .body
        .iter()
        .any(|id| ![from, to, left_check, right_check, first, second, difference].contains(id))
    {
        return None;
    }
    let index_step = unit_increment(graph, index, header, latch, back)?;
    let [sum, increment, end] = tail.body.as_slice() else {
        return None;
    };
    if *increment != index_step.0 || *end != poll {
        return None;
    }
    let addition = graph.node(*sum);
    if addition.kind != Kind::Int32Add {
        return None;
    }
    let byte = addition.inputs.iter().position(|&input| input == first)?;
    let accumulator = addition.inputs[1 - byte];
    let carried = graph.node(accumulator);
    if carried.kind != Kind::Phi
        || carried.block != Some(header)
        || carried.inputs[back] != *sum
        || addition
            .eager
            .is_none_or(|state| !graph.state_values(state).contains(&first))
        || head.phis.iter().any(|&phi| {
            ![index, accumulator, fuel].contains(&phi) && graph.node(phi).inputs[back] != phi
        })
    {
        return None;
    }
    Some(Plan {
        latch,
        arguments: [base, len, from, to, index, limit, fuel, first],
        sum: (*sum, byte),
        index: index_step,
        poll,
    })
}
