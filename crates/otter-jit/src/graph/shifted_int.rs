//! Select the scaled integer operands supported by the native target.
//!
//! # Contents
//! - AArch64 arithmetic or bitwise operations with shifted operands.
//! - x86-64 wrapping addition with a constant-scale LEA.
//!
//! # Invariants
//! - A shifted operand may be folded only if no other instruction
//!   or interpreter frame state needs the standalone result.
//! - Shift counts use the original JavaScript low five bits.
//! - A checked add or subtract retains its own source and overflow exit.
//!
//! # See also
//! - `super::ir::Kind::Int32WithShift` is the native selection.

use super::ir::{BlockId, Graph, Kind, NodeId, ShiftedIntOp, ShiftedIntValue};

pub(super) fn select(graph: &mut Graph, layout: &[BlockId]) {
    if !graph.nodes.iter().any(|node| {
        matches!(node.kind, Kind::Int32ShiftLeft)
            || cfg!(target_arch = "aarch64") && matches!(node.kind, Kind::Int32ShiftRight)
    }) {
        return;
    }
    let uses = super::dead_values::use_counts(graph);
    let mut selected = false;
    for &block in layout {
        for id in graph.block(block).body.clone() {
            let node = graph.node(id);
            let op = match node.kind {
                Kind::Int32AddWrapping => ShiftedIntOp::Add,
                Kind::Int32Add if cfg!(target_arch = "aarch64") => ShiftedIntOp::AddChecked,
                Kind::Int32SubWrapping if cfg!(target_arch = "aarch64") => ShiftedIntOp::Sub,
                Kind::Int32Sub if cfg!(target_arch = "aarch64") => ShiftedIntOp::SubChecked,
                Kind::Int32BitAnd if cfg!(target_arch = "aarch64") => ShiftedIntOp::And,
                Kind::Int32BitOr if cfg!(target_arch = "aarch64") => ShiftedIntOp::Or,
                Kind::Int32BitXor if cfg!(target_arch = "aarch64") => ShiftedIntOp::Xor,
                _ => continue,
            };
            let [left, right] = node.inputs[..] else {
                continue;
            };
            let pair = operand(graph, &uses, left, right).or_else(|| {
                if op.commutative() {
                    operand(graph, &uses, right, left)
                } else {
                    None
                }
            });
            let Some((base, value, shift, amount)) = pair else {
                continue;
            };
            let node = graph.node_mut(id);
            node.kind = Kind::Int32WithShift { op, shift, amount };
            node.inputs = smallvec::smallvec![base, value];
            selected = true;
        }
    }
    if selected {
        super::dead_values::remove(graph, layout);
    }
}

fn operand(
    graph: &Graph,
    uses: &[u8],
    base: NodeId,
    shift: NodeId,
) -> Option<(NodeId, NodeId, ShiftedIntValue, u8)> {
    if graph.node(base).kind.is_constant() || uses[shift.0 as usize] != 1 {
        return None;
    }
    let data = graph.node(shift);
    let shift = match data.kind {
        Kind::Int32ShiftLeft => ShiftedIntValue::Left,
        Kind::Int32ShiftRight if cfg!(target_arch = "aarch64") => ShiftedIntValue::SignedRight,
        _ => return None,
    };
    let [value, count] = data.inputs[..] else {
        return None;
    };
    let Kind::ConstInt32(count) = graph.node(count).kind else {
        return None;
    };
    let amount = (count & 31) as u8;
    let max = if cfg!(target_arch = "aarch64") { 31 } else { 3 };
    (amount != 0 && amount <= max).then_some((base, value, shift, amount))
}
