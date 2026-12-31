//! Batch counted zero stores to fixed local integer views.
//!
//! # Contents
//! - Ascending `i < end` and descending `--i >= 0` unit-step loops.
//! - Shared iteration count for the store, index and backedge poll.
//!
//! # Invariants
//! - Only the checked local base of a fixed typed array qualifies. Its
//!   non-null cache excludes shared and resizable buffers. The body has
//!   exactly one effect and no observer between the check and the poll.
//! - The scalar bounds check still guards the first store. A wider step
//!   stays inside the view, trip count and remaining poll budget.
//! - A descending step rewrites only the poll's private frame. Earlier
//!   exits still see the original predecrement and its first checked index.
//!
//! # See also
//! - [`super::typed_copy_loop`] for forward unit induction recognition.
//! - [`super::backedge_fuel`] for the register countdown and interrupt poll.

use super::builder::LoopHeader;
use super::ir::{BlockId, BranchKind, Condition, Graph, Kind, Repr};
use otter_vm::jit::JitElementRepr as E;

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
    let data = graph.block(body);
    if body == header || body == exit || data.predecessors != [header] || !data.phis.is_empty() {
        return None;
    }
    let back = head.predecessors.iter().position(|&pred| pred == body)?;
    let edge = data.control?;
    let jump = graph.node(edge);
    let [poll] = jump.inputs[..] else { return None };
    if jump.kind != Kind::JumpLoop(header) || graph.node(poll).kind != Kind::DecrementBackedgeFuel {
        return None;
    }
    let [fuel] = graph.node(poll).inputs[..] else {
        return None;
    };
    let [check, store, ref rest @ ..] = data.body[..] else {
        return None;
    };
    let bounds = graph.node(check);
    let [checked, length] = bounds.inputs[..] else {
        return None;
    };
    if bounds.kind != Kind::CheckBounds || checked != index {
        return None;
    }
    let write = graph.node(store);
    let [base, address, value] = write.inputs[..] else {
        return None;
    };
    if address != index || graph.node(value).kind != Kind::ConstInt32(0) {
        return None;
    }
    let shift = match write.kind {
        Kind::StoreElement(E::Int8 | E::Uint8 | E::Uint8Clamped) => 0,
        Kind::StoreElement(E::Int16 | E::Uint16) => 1,
        Kind::StoreElement(E::Int32 | E::Uint32) => 2,
        _ => return None,
    };
    let proof = graph.node(base);
    let count = graph.node(length);
    if !matches!(
        proof.kind,
        Kind::CheckElements {
            cached_base: Some(_),
            ..
        }
    ) || !matches!(count.kind, Kind::LoadElementsLength { .. })
        || proof.inputs != count.inputs
    {
        return None;
    }

    let descending = condition == Condition::GreaterEqual;
    let (phi, increment) = if descending {
        if graph.node(limit).kind != Kind::ConstInt32(0) || head.body != [index] || rest != [poll] {
            return None;
        }
        let update = graph.node(index);
        let [phi, unit] = update.inputs[..] else {
            return None;
        };
        match (&update.kind, &graph.node(unit).kind) {
            (Kind::Int32Add | Kind::Int32AddWrapping, Kind::ConstInt32(-1))
            | (Kind::Int32Sub | Kind::Int32SubWrapping, Kind::ConstInt32(1)) => {}
            _ => return None,
        }
        if !head.phis.contains(&phi) || graph.node(phi).inputs[back] != index {
            return None;
        }
        (phi, None)
    } else {
        let (update, operand) =
            super::typed_copy_loop::unit_increment(graph, index, header, body, back)?;
        if condition != Condition::Less
            || !head.body.is_empty()
            || rest != [update, poll]
            || matches!(graph.node(limit).block, Some(id) if id == header || id == body)
        {
            return None;
        }
        (index, Some((update, operand)))
    };
    if !head.phis.contains(&fuel)
        || graph.node(fuel).inputs[back] != poll
        || head
            .phis
            .iter()
            .any(|&id| id != phi && id != fuel && graph.node(id).inputs[back] != id)
    {
        return None;
    }

    // Other live iteration-dependent values would need their own update.
    // Only the direct index in the innermost frame can change here.
    let state = jump.eager?;
    let mut uses = 0;
    if !graph.all_state_operands(state, |id| {
        uses += usize::from(id == index);
        id != phi && id != fuel
    }) || uses
        != graph
            .frame_state(state)
            .values()
            .filter(|&id| id == index)
            .count()
    {
        return None;
    }
    let write = graph.node_mut(store);
    write.kind = Kind::ClearTypedStep { shift, descending };
    write.inputs = smallvec::smallvec![base, index, fuel];
    write.repr = Repr::Int32;
    if let Some((update, operand)) = increment {
        write.inputs.extend([length, limit]);
        graph.node_mut(update).inputs[operand] = store;
    } else {
        let (origin, pc) = (write.origin, write.pc);
        let next = graph.add_node(Kind::Int32SubWrapping, &[phi, store], Repr::Int32);
        let node = graph.node_mut(next);
        node.block = Some(body);
        (node.origin, node.pc) = (origin, pc);
        graph.block_mut(body).body.insert(2, next);
        graph.node_mut(phi).inputs[back] = next;
        let mut frame = graph.frame_state(state).clone();
        frame.for_each_value_mut(|value| {
            if *value == index {
                *value = next
            }
        });
        let updated = graph.add_frame_state(frame);
        graph.node_mut(edge).eager = Some(updated);
    }
    graph.node_mut(poll).inputs.push(store);
    Some(())
}

#[cfg(test)]
#[path = "typed_zero_loop_tests.rs"]
mod tests;
