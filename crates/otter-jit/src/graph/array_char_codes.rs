//! Batch String conversion of consecutive own Int32 Array elements.
//!
//! # Contents
//! - Select a unit-step loop that appends one FromCharCode result per trip.
//! - Keep the scalar read and append for unsupported storage or poll fuel.
//! - Charge the skipped backedges and carry the original source state on miss.
//!
//! # Invariants
//! The only carried values changed by a skipped trip are its index and the
//! concatenated string. Captured versions of those two values are published
//! together at the original stores, after the collecting append succeeds.
//! The loop contains no operation that can run JavaScript; an already checked
//! builtin and ordinary packed own elements hold through the whole span.
//!
//! # See also
//! - `super::loop_string_append` proves ownership of the accumulator.
//! - `otter_vm::native_abi::STUB_STRING_ARRAY_SPAN_ALLOC` owns the rooted conversion.

use super::builder::LoopHeader;
use super::ir::{BlockId, BranchKind, Condition, Graph, Kind, NodeId, Repr};

pub(super) fn batch(graph: &mut Graph, headers: &[LoopHeader]) {
    for header in headers {
        let Some(plan) = recognize(graph, header.block) else {
            continue;
        };
        let data = graph.node(plan.append);
        let (pc, origin) = (data.pc, data.origin);
        graph.position = pc;
        graph.origin = origin;
        let mask = graph.constant(Kind::ConstInt32(
            otter_vm::jit::STRING_CHAR_SPAN_MASK as i32,
        ));
        let span = graph.add_node(
            Kind::ArrayCharCodeSpan,
            &[plan.array, plan.index, plan.bound],
            Repr::Int32,
        );
        let step = graph.add_node(Kind::Int32BitAnd, &[span, mask], Repr::Int32);
        for node in [span, step] {
            graph.node_mut(node).block = Some(plan.body);
        }
        let node = graph.node_mut(plan.append);
        node.kind = Kind::AppendArrayCharCodes;
        node.inputs.extend([plan.array, span]);
        let node = graph.node_mut(plan.increment);
        node.inputs[plan.step_operand] = step;
        node.kind = Kind::Int32AddWrapping;
        node.eager = None;
        let body = &mut graph.block_mut(plan.body).body;
        let position = body.iter().position(|&node| node == plan.append).unwrap();
        body.insert(position, span);
        body.insert(position + 2, step);
    }
}

struct Plan {
    body: BlockId,
    array: NodeId,
    index: NodeId,
    bound: NodeId,
    append: NodeId,
    increment: NodeId,
    step_operand: usize,
}

fn recognize(graph: &Graph, header: BlockId) -> Option<Plan> {
    let head = graph.block(header);
    let test = graph.node(head.control?);
    let Kind::Branch {
        kind: BranchKind::Int32(Condition::Less),
        if_true: body,
        if_false,
    } = test.kind
    else {
        return None;
    };
    if !head.body.is_empty()
        || body == header
        || body == if_false
        || head.predecessors.last().copied() != Some(body)
    {
        return None;
    }
    let loop_body = graph.block(body);
    if loop_body.predecessors.as_slice() != [header]
        || graph.node(loop_body.control?).kind != Kind::JumpLoop(header)
    {
        return None;
    }
    let [index, bound] = test.inputs[..] else {
        return None;
    };
    let induction = graph.node(index);
    let limit = graph.node(bound);
    if induction.kind != Kind::Phi
        || induction.block != Some(header)
        || limit.block == Some(body)
        || limit.block == Some(header)
            && (limit.kind != Kind::Phi || limit.inputs.last() != Some(&bound))
    {
        return None;
    }
    let increment = *induction.inputs.last()?;
    let change = graph.node(increment);
    if change.block != Some(body) || !matches!(change.kind, Kind::Int32Add | Kind::Int32AddWrapping)
    {
        return None;
    }
    let step_operand = usize::from(change.inputs[0] == index);
    if change.inputs[1 - step_operand] != index
        || graph.node(change.inputs[step_operand]).kind != Kind::ConstInt32(1)
    {
        return None;
    }

    let mut appends = loop_body.body.iter().copied().filter(|&node| {
        matches!(
            graph.node(node).kind,
            Kind::PrimitiveAdd {
                input_strings: [true, true]
            }
        )
    });
    let append = appends.next()?;
    if appends.next().is_some() {
        return None;
    }
    let [left, character, ownership] = graph.node(append).inputs[..] else {
        return None;
    };
    let left_phi = graph.node(left);
    if left_phi.kind != Kind::Phi
        || left_phi.block != Some(header)
        || left_phi.inputs.last() != Some(&append)
    {
        return None;
    }
    // No other carried values may depend on an individual skipped trip.
    if head.phis.iter().any(|&phi| {
        ![index, left, ownership].contains(&phi) && graph.node(phi).inputs.last() != Some(&phi)
    }) {
        return None;
    }
    let producer = graph.node(character);
    if producer.kind != Kind::StringFromCharCode || producer.block != Some(body) {
        return None;
    }
    let code_unit = producer.inputs[0];
    let read = graph.node(code_unit);
    if read.inputs.get(1) != Some(&index) || read.block != Some(body) {
        return None;
    }
    let base = read.inputs[0];
    let array = match read.kind {
        Kind::LoadOwnInt32Element => base,
        Kind::LoadElement(otter_vm::jit::JitElementRepr::PackedInt32) => {
            let layout = otter_vm::jit::JitArrayStorage::current();
            let base = graph.node(base);
            if base.kind
                != (Kind::LoadElementsBase {
                    byte: layout.base_byte,
                    check_nonnull: false,
                })
            {
                return None;
            }
            base.inputs[0]
        }
        _ => return None,
    };
    let mut published_context = None;
    for &node in &loop_body.body {
        if [append, character, code_unit, increment].contains(&node) {
            continue;
        }
        let data = graph.node(node);
        match data.kind {
            Kind::LoadElementsBase { .. } if node == base => {}
            Kind::CheckBounds if data.inputs.first() == Some(&index) => {}
            Kind::CheckString if data.inputs.as_slice() == [left] => {}
            Kind::Int32ToTagged if data.inputs.as_slice() == [increment] => {}
            Kind::StoreContextSlot(_) => {
                let [ctx, value] = data.inputs[..] else {
                    return None;
                };
                if value != append
                    && !(graph.node(value).kind == Kind::Int32ToTagged
                        && graph.node(value).inputs.as_slice() == [increment])
                {
                    return None;
                }
                if *published_context.get_or_insert(ctx) != ctx {
                    return None;
                }
            }
            Kind::WriteBarrier if data.inputs.as_slice() == [published_context?, append] => {}
            Kind::NoteContextWrite(_) if data.inputs.as_slice() == [published_context?] => {}
            _ => return None,
        }
    }
    Some(Plan {
        body,
        array,
        index,
        bound,
        append,
        increment,
        step_operand,
    })
}
