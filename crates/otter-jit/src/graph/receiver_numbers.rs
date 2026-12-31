//! Numeric projections for virtual constructor fields.
//!
//! # Contents
//! - [projection] finds an existing Number check in a straight-line constructor
//!   and caller continuation. It returns the check to move before allocation.
//! - [anchor] binds the moved check to the construct's original eager state.
//!
//! # Invariants
//! - The checked value is live before construction. The path crosses only
//!   initialization of this receiver and jumps with a single entry.
//! - A prepared own slot or fresh transition must belong to the same
//!   receiver, with no intervening collection or observable operation.
//! - Only a field already admitting every Int32 and Double can use the proof.
//!   On failure the original construct runs with its evaluated operands.
//! - Discovery never mutates the graph. Placement waits for a successful walk.
//!
//! # See also
//! - [super::receiver_admission] selects the defining field record.
//! - [super::escape] publishes projections and materialization recipes together.

use super::ir::{Graph, Kind, NodeId, Repr};

// Bound work even in generated code containing very long initialization chains.
const MAX_STEPS: usize = 16;

fn initialization(graph: &Graph, id: NodeId, receiver: NodeId) -> bool {
    let data = graph.node(id);
    data.inputs.first() == Some(&receiver)
        && matches!(
            data.kind,
            Kind::StoreNamedProperty { fresh: true, .. }
                | Kind::StoreOwnField { .. }
                | Kind::StoreDoubleOwnField { .. }
                | Kind::WriteBarrier
                | Kind::CheckShapes { .. }
        )
}

/// Search from the store in both directions. Block boundaries introduced
/// by inlining the constructor need no physical block merge.
pub(super) fn projection(
    graph: &Graph,
    receiver: NodeId,
    store: NodeId,
    position: usize,
) -> Option<NodeId> {
    let allocation = graph.node(receiver);
    let site = graph.node(store);
    let value = site.inputs[1];
    if graph.node(value).repr != Repr::Tagged
        || !matches!(
            site.kind,
            Kind::StoreNamedProperty { fresh: true, .. } | Kind::StoreOwnField { .. }
        )
        || !graph
            .frame_state(allocation.eager?)
            .registers
            .iter()
            .any(|&(_, id)| id == value)
    {
        return None;
    }

    let mut block = site.block?;
    let mut cursor = position;
    let mut budget = MAX_STEPS;
    loop {
        budget = budget.checked_sub(1)?;
        let data = graph.block(block);
        if cursor == 0 {
            let [previous] = data.predecessors[..] else {
                return None;
            };
            if data.is_loop
                || !matches!(graph.node(graph.block(previous).control?).kind, Kind::Jump(target) if target == block)
            {
                return None;
            }
            block = previous;
            cursor = graph.block(block).body.len();
        } else {
            cursor -= 1;
            let earlier = data.body[cursor];
            if earlier == receiver {
                break;
            }
            if !initialization(graph, earlier, receiver) {
                return None;
            }
        }
    }

    block = site.block?;
    cursor = position + 1;
    while budget > 0 {
        budget -= 1;
        let data = graph.block(block);
        if let Some(&next) = data.body.get(cursor) {
            let node = graph.node(next);
            if matches!(node.kind, Kind::CheckedTaggedToFloat64)
                && node.inputs.as_slice() == [value]
                && node.origin == allocation.origin
                && node.eager.is_some()
                && node.lazy.is_none()
            {
                return Some(next);
            }
            if !initialization(graph, next, receiver) {
                return None;
            }
            cursor += 1;
        } else {
            let Kind::Jump(target) = graph.node(data.control?).kind else {
                return None;
            };
            let next = graph.block(target);
            if next.is_loop || next.predecessors.as_slice() != [block] {
                return None;
            }
            block = target;
            cursor = 0;
        }
    }
    None
}

/// The construct's state is already rewritten for any outer virtual objects.
pub(super) fn anchor(graph: &mut Graph, guard: NodeId, receiver: NodeId) {
    let at = graph.node(receiver);
    let (origin, pc, eager) = (at.origin, at.pc, at.eager);
    let projection = graph.node_mut(guard);
    projection.origin = origin;
    projection.pc = pc;
    projection.eager = eager;
}
