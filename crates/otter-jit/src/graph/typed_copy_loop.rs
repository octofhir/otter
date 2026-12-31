//! Batch element-at-a-time fixed Uint8Array copy loops.
//!
//! # Contents
//! - Match source, destination, their unit-step induction and the poll.
//! - Admit source and destination indices separated by a stable offset.
//! - Replace the store with a step that writes either one or sixteen bytes.
//!
//! # Invariants
//! The original scalar checks and first load keep their exits and frame
//! states. A vector step fits both views, the source loop's limit and the
//! remaining poll fuel. It preserves forward-copy ordering under aliasing.
//! Only the index and fuel change from one iteration to the next.
//!
//! # See also
//! - `super::backedge_fuel` supplies the carried poll budget.

use super::builder::LoopHeader;
use super::ir::{BlockId, BranchKind, Condition, Graph, Kind, NodeId, Repr};
use otter_vm::jit::JitElementRepr;
use smallvec::SmallVec;

struct Copy {
    store: NodeId,
    increments: SmallVec<[(NodeId, usize); 2]>,
    poll: NodeId,
    /// Two checked bases/lengths for a cross-view copy, or one checked
    /// base/length followed by separate indices inside that view.
    address: [NodeId; 4],
    within: bool,
    index: NodeId,
    limit: NodeId,
    fuel: NodeId,
    first_unit: NodeId,
}

pub(super) fn batch(graph: &mut Graph, headers: &[LoopHeader]) {
    for header in headers {
        let Some(copy) = recognize(graph, header.block) else {
            continue;
        };
        let store = graph.node_mut(copy.store);
        store.kind = Kind::CopyUint8Step {
            within: copy.within,
        };
        store.repr = Repr::Int32;
        store.inputs = [
            copy.address[0],
            copy.address[1],
            copy.address[2],
            copy.address[3],
            copy.index,
            copy.limit,
            copy.fuel,
            copy.first_unit,
        ]
        .into_iter()
        .collect();
        for (increment, step) in copy.increments {
            graph.node_mut(increment).inputs[step] = copy.store;
        }
        graph.node_mut(copy.poll).inputs.push(copy.store);
    }
}

pub(super) fn unit_increment(
    graph: &Graph,
    index: NodeId,
    header: BlockId,
    body: BlockId,
    back: usize,
) -> Option<(NodeId, usize)> {
    let phi = graph.node(index);
    if phi.kind != Kind::Phi || phi.repr != Repr::Int32 || phi.block != Some(header) {
        return None;
    }
    let increment = phi.inputs[back];
    let change = graph.node(increment);
    if change.block != Some(body) || !matches!(change.kind, Kind::Int32Add | Kind::Int32AddWrapping)
    {
        return None;
    }
    let [a, b] = change.inputs[..] else {
        return None;
    };
    let (step, unit) = if a == index {
        (1, b)
    } else if b == index {
        (0, a)
    } else {
        return None;
    };
    (graph.node(unit).kind == Kind::ConstInt32(1)).then_some((increment, step))
}

fn recognize(graph: &Graph, header: BlockId) -> Option<Copy> {
    let head = graph.block(header);
    let branch = graph.node(head.control?);
    let Kind::Branch {
        kind,
        if_true: body,
        if_false,
    } = branch.kind
    else {
        return None;
    };
    if body == header || body == if_false || graph.block(body).predecessors.as_slice() != [header] {
        return None;
    }
    if head
        .body
        .iter()
        .any(|&node| graph.node(node).kind != Kind::Int32ToFloat64)
    {
        return None;
    }
    let [mut index, limit] = branch.inputs[..] else {
        return None;
    };
    match kind {
        BranchKind::Int32(Condition::Less) => {}
        BranchKind::Float64(Condition::Less) if graph.node(index).kind == Kind::Int32ToFloat64 => {
            index = graph.node(index).inputs[0];
        }
        _ => return None,
    }
    let data = graph.block(body);
    let loop_edge = graph.node(data.control?);
    if loop_edge.kind != Kind::JumpLoop(header) {
        return None;
    }
    let [poll] = loop_edge.inputs[..] else {
        return None;
    };
    let poll_data = graph.node(poll);
    if poll_data.kind != Kind::DecrementBackedgeFuel {
        return None;
    }
    let [fuel] = poll_data.inputs[..] else {
        return None;
    };
    let back = head.predecessors.iter().position(|&pred| pred == body)?;
    let limit_node = graph.node(limit);
    if limit_node.block == Some(body)
        || limit_node.block == Some(header)
            && (limit_node.kind != Kind::Phi || limit_node.inputs[back] != limit)
    {
        return None;
    }
    let primary = unit_increment(graph, index, header, body, back)?;
    let mut increments = smallvec::smallvec![primary];
    let mut stores =
        data.body.iter().copied().enumerate().filter(|&(_, node)| {
            graph.node(node).kind == Kind::StoreElement(JitElementRepr::Uint8)
        });
    let (position, store) = stores.next()?;
    if stores.next().is_some() {
        return None;
    }
    let [target, target_index, first_unit] = graph.node(store).inputs[..] else {
        return None;
    };
    let load = graph.node(first_unit);
    let [source, source_index] = load.inputs[..] else {
        return None;
    };
    if load.kind != Kind::LoadElement(JitElementRepr::Uint8) {
        return None;
    }
    let within = source_index != index || target_index != index;
    if within {
        if target != source {
            return None;
        }
        if target_index != index {
            increments.push(unit_increment(graph, target_index, header, body, back)?);
        }
        if source_index != target_index {
            let source = graph.node(source_index);
            if source.block != Some(body)
                || !matches!(
                    source.kind,
                    Kind::Int32Add
                        | Kind::Int32Sub
                        | Kind::Int32AddWrapping
                        | Kind::Int32SubWrapping
                )
                || source.inputs[0] != target_index
            {
                return None;
            }
            let offset = source.inputs[1];
            let offset_node = graph.node(offset);
            if offset_node.block == Some(body)
                || offset_node.block == Some(header)
                    && (offset_node.kind != Kind::Phi || offset_node.inputs[back] != offset)
            {
                return None;
            }
        }
    }
    if head.phis.iter().any(|&phi| {
        ![index, target_index, fuel].contains(&phi) && graph.node(phi).inputs[back] != phi
    }) || data.body.last() != Some(&poll)
        || data.body.len() - position != increments.len() + 2
        || !increments
            .iter()
            .all(|&(step, _)| data.body[position + 1..].contains(&step))
    {
        return None;
    }
    let view_bounds = |base: NodeId, element_index: NodeId| {
        let proof = graph.node(base);
        let Kind::CheckElements {
            cached_base: Some(_),
            ..
        } = proof.kind
        else {
            return None;
        };
        let receiver = proof.inputs[0];
        data.body.iter().find_map(|&check| {
            let check = graph.node(check);
            if check.kind != Kind::CheckBounds || check.inputs[0] != element_index {
                return None;
            }
            let length = check.inputs[1];
            (matches!(graph.node(length).kind, Kind::LoadElementsLength { .. })
                && graph.node(length).inputs.as_slice() == [receiver])
            .then_some(length)
        })
    };
    let source_len = view_bounds(source, source_index)?;
    let target_len = view_bounds(target, target_index)?;
    if within && source_len != target_len {
        return None;
    }
    for &node in &data.body[..position] {
        let detail = graph.node(node);
        let allowed = match detail.kind {
            Kind::CheckArrayBufferProtector | Kind::CheckDependencies => true,
            Kind::CheckElements {
                cached_base: Some(_),
                ..
            } => node == source || node == target,
            Kind::LoadElementsLength { .. } => node == source_len || node == target_len,
            Kind::CheckBounds => {
                detail.inputs.as_slice() == [source_index, source_len]
                    || detail.inputs.as_slice() == [target_index, target_len]
            }
            Kind::LoadElement(JitElementRepr::Uint8) => node == first_unit,
            _ => within && node == source_index,
        };
        if !allowed {
            return None;
        }
    }
    Some(Copy {
        store,
        increments,
        poll,
        address: if within {
            [source, source_len, source_index, target_index]
        } else {
            [source, target, source_len, target_len]
        },
        within,
        index,
        limit,
        fuel,
        first_unit,
    })
}
