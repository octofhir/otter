//! Advance a counted Int32 loop with a constant-stride accumulator.
//!
//! # Contents
//! - Recognize a unit induction, invariant additive step and carried fuel.
//! - Feed the same proved trip count to both updates and to the poll.
//!
//! # Invariants
//! - The loop has no intervening effect, call, guard or additional
//!   recurrence. The original scalar operations own all possible exits.
//! - A count above one fits the signed distance and remaining fuel. Both
//!   the scaled step and the final accumulator fit Int32. A constant step
//!   is monotone, so every intervening value is in range as well.
//! - A zero budget, a divergent inequality or any failed range proof selects
//!   exactly one iteration. An overflow then exits at the original source.
//! - Poll reconstruction reads the updated values, never stale inputs.
//!
//! # See also
//! - [`super::backedge_fuel`] supplies the register countdown.
//! - [`super::ir::Kind::Int32LoopStep`] defines the shared input order.

use super::builder::LoopHeader;
use super::ir::{BlockId, BranchKind, Condition, Graph, Kind, Repr};

pub(super) fn batch(graph: &mut Graph, headers: &[LoopHeader]) {
    for header in headers {
        specialize(graph, header.block);
    }
}

fn specialize(graph: &mut Graph, header: BlockId) -> Option<()> {
    let head = graph.block(header);
    let branch = graph.node(head.control?);
    let Kind::Branch {
        kind: BranchKind::Int32(condition),
        if_true: body,
        if_false: exit,
    } = branch.kind
    else {
        return None;
    };
    let [index, limit] = branch.inputs[..] else {
        return None;
    };
    let block = graph.block(body);
    if header == body
        || exit == body
        || !head.body.is_empty()
        || !block.phis.is_empty()
        || block.predecessors != [header]
    {
        return None;
    }
    let [add, advance, poll] = block.body[..] else {
        return None;
    };
    let edge = graph.node(block.control?);
    if edge.kind != Kind::JumpLoop(header)
        || edge.inputs[..] != [poll]
        || graph.node(poll).kind != Kind::DecrementBackedgeFuel
    {
        return None;
    }
    let [fuel] = graph.node(poll).inputs[..] else {
        return None;
    };
    let back = head.predecessors.iter().position(|&pred| pred == body)?;
    let updated = |phi, update| head.phis.contains(&phi) && graph.node(phi).inputs[back] == update;
    if !updated(index, advance) || !updated(fuel, poll) {
        return None;
    }
    let stable = |value| {
        let node = graph.node(value);
        node.block != Some(body)
            && (node.block != Some(header) || node.kind == Kind::Phi && node.inputs[back] == value)
    };
    let counter = graph.node(advance);
    let [source, unit] = counter.inputs[..] else {
        return None;
    };
    if source != index || !stable(limit) {
        return None;
    }
    let Kind::ConstInt32(step) = graph.node(unit).kind else {
        return None;
    };
    let descending = match (&counter.kind, step) {
        (Kind::Int32Add | Kind::Int32AddWrapping, 1)
        | (Kind::Int32Sub | Kind::Int32SubWrapping, -1) => false,
        (Kind::Int32Add | Kind::Int32AddWrapping, -1)
        | (Kind::Int32Sub | Kind::Int32SubWrapping, 1) => true,
        _ => return None,
    };
    if !matches!(
        (descending, condition),
        (_, Condition::NotEqual) | (false, Condition::Less) | (true, Condition::Greater)
    ) {
        return None;
    }
    let sum = graph.node(add);
    let subtract = match sum.kind {
        Kind::Int32Add | Kind::Int32AddWrapping => false,
        Kind::Int32Sub | Kind::Int32SubWrapping => true,
        _ => return None,
    };
    let [left, right] = sum.inputs[..] else {
        return None;
    };
    let (acc, delta, operand) = if updated(left, add) && stable(right) {
        (left, right, 1)
    } else if !subtract && updated(right, add) && stable(left) {
        (right, left, 0)
    } else {
        return None;
    };
    if head
        .phis
        .iter()
        .any(|&id| ![acc, index, fuel].contains(&id) && !stable(id))
        || !graph.all_state_operands(edge.eager?, |id| ![acc, index, fuel].contains(&id))
    {
        return None;
    }

    let checked = matches!(counter.kind, Kind::Int32Add | Kind::Int32Sub);
    let (origin, pc) = (sum.origin, sum.pc);
    let count = graph.add_node(
        Kind::Int32LoopStep {
            descending,
            subtract,
        },
        &[index, limit, fuel, delta, acc],
        Repr::Int32,
    );
    let scaled = graph.add_node(Kind::Int32MulWrapping, &[delta, count], Repr::Int32);
    for id in [count, scaled] {
        let node = graph.node_mut(id);
        node.block = Some(body);
        (node.origin, node.pc) = (origin, pc);
    }
    graph.block_mut(body).body.splice(0..0, [count, scaled]);
    graph.node_mut(add).inputs[operand] = scaled;
    let counter = graph.node_mut(advance);
    counter.inputs[1] = count;
    counter.kind = match (descending, checked) {
        (true, true) => Kind::Int32Sub,
        (true, false) => Kind::Int32SubWrapping,
        (false, true) => Kind::Int32Add,
        (false, false) => Kind::Int32AddWrapping,
    };
    graph.node_mut(poll).inputs.push(count);
    Some(())
}
