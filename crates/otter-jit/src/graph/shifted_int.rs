//! Select the scaled integer operands supported by the native target.
//!
//! # Contents
//! - AArch64 arithmetic or bitwise operations with shifted operands.
//! - x86-64 wrapping addition with a constant-scale LEA.
//! - Constant products expressible as shifts or shifted sums, and
//!   AArch64 wrapping multiply-add and multiply-subtract.
//!
//! # Invariants
//! - A shifted operand may be folded only if no other instruction
//!   or interpreter frame state needs the standalone result.
//! - Shift counts use the original JavaScript low five bits.
//! - A checked add or subtract retains its own source and overflow exit.
//! - Only wrapping products admit strength reduction. Fusion also requires
//!   a wrapping consumer and a single use within the product's block.
//!
//! # See also
//! - `super::ir::Kind::Int32WithShift` is the native selection.

use super::ir::{BlockId, Graph, Kind, NodeId, ShiftedIntOp, ShiftedIntValue};

pub(super) fn select(graph: &mut Graph, layout: &[BlockId]) {
    if !graph.nodes.iter().any(|node| {
        matches!(node.kind, Kind::Int32ShiftLeft | Kind::Int32MulWrapping)
            || cfg!(target_arch = "aarch64") && matches!(node.kind, Kind::Int32ShiftRight)
    }) {
        return;
    }
    let uses = super::dead_values::use_counts(graph);
    let mut selected = false;
    for &block in layout {
        for i in 0..graph.block(block).body.len() {
            let id = graph.block(block).body[i];
            let node = graph.node(id);
            let op = match node.kind {
                Kind::Int32MulWrapping => {
                    reduce_product(graph, id);
                    continue;
                }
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
                if cfg!(target_arch = "aarch64")
                    && matches!(op, ShiftedIntOp::Add | ShiftedIntOp::Sub)
                {
                    selected |= fuse_product(graph, &uses, id, left, right, op);
                }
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

fn reduce_product(graph: &mut Graph, id: NodeId) {
    let [left, right] = graph.node(id).inputs[..] else {
        return;
    };
    let (value, factor) = match (&graph.node(left).kind, &graph.node(right).kind) {
        (_, Kind::ConstInt32(c)) => (left, *c as u32),
        (Kind::ConstInt32(c), _) => (right, *c as u32),
        _ => return,
    };
    if factor.is_power_of_two() {
        let count = graph.constant(Kind::ConstInt32(factor.trailing_zeros() as i32));
        let node = graph.node_mut(id);
        node.kind = Kind::Int32ShiftLeft;
        node.inputs = smallvec::smallvec![value, count];
        return;
    }
    // x*(1 ± 2^k) == x ± (x << k), including signed wraparound.
    let (op, scale) = if factor.wrapping_sub(1).is_power_of_two() {
        (ShiftedIntOp::Add, factor.wrapping_sub(1))
    } else if cfg!(target_arch = "aarch64") && 1u32.wrapping_sub(factor).is_power_of_two() {
        (ShiftedIntOp::Sub, 1u32.wrapping_sub(factor))
    } else {
        return;
    };
    let amount = scale.trailing_zeros() as u8;
    if amount == 0 || (!cfg!(target_arch = "aarch64") && amount > 3) {
        return;
    }
    let node = graph.node_mut(id);
    node.kind = Kind::Int32WithShift {
        op,
        shift: ShiftedIntValue::Left,
        amount,
    };
    node.inputs = smallvec::smallvec![value, value];
}

fn fuse_product(
    graph: &mut Graph,
    uses: &[u8],
    id: NodeId,
    left: NodeId,
    right: NodeId,
    op: ShiftedIntOp,
) -> bool {
    let subtract = op == ShiftedIntOp::Sub;
    for (acc, product) in [(left, right), (right, left)] {
        if subtract && acc != left {
            break;
        }
        let mul = graph.node(product);
        if mul.kind != Kind::Int32MulWrapping
            || uses[product.0 as usize] != 1
            || mul.block != graph.node(id).block
            || graph.node(acc).kind.is_constant()
        {
            continue;
        }
        let [a, b] = mul.inputs[..] else { continue };
        let node = graph.node_mut(id);
        node.kind = Kind::Int32MultiplyAccumulate { subtract };
        node.inputs = smallvec::smallvec![acc, a, b];
        return true;
    }
    false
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::ir::{FrameState, Repr};

    #[test]
    fn selected_scales_match_the_low_product_for_both_operand_orders() {
        for k in 0..32 {
            let power = 1i32.wrapping_shl(k);
            for c in [power, 1i32.wrapping_add(power), 1i32.wrapping_sub(power)] {
                let mut graph = Graph::default();
                let x = graph.add_node(Kind::InitialRegister(0), &[], Repr::Int32);
                let y = graph.constant(Kind::ConstInt32(c));
                for inputs in [[x, y], [y, x]] {
                    let id = graph.add_node(Kind::Int32MulWrapping, &inputs, Repr::Int32);
                    reduce_product(&mut graph, id);
                    let node = graph.node(id);
                    for value in [i32::MIN, -12345, 0, 1, i32::MAX] {
                        let result = match node.kind {
                            Kind::Int32ShiftLeft => {
                                assert_eq!(node.inputs[0], x);
                                let Kind::ConstInt32(n) = graph.node(node.inputs[1]).kind else {
                                    panic!()
                                };
                                value.wrapping_shl(n as u32)
                            }
                            Kind::Int32WithShift {
                                op,
                                shift: ShiftedIntValue::Left,
                                amount,
                            } => {
                                assert_eq!(node.inputs[..], [x, x]);
                                let term = value.wrapping_shl(amount.into());
                                match op {
                                    ShiftedIntOp::Add => value.wrapping_add(term),
                                    ShiftedIntOp::Sub => value.wrapping_sub(term),
                                    _ => unreachable!(),
                                }
                            }
                            Kind::Int32MulWrapping => {
                                assert!(
                                    c == 0
                                        || cfg!(target_arch = "x86_64")
                                            && ![1, 2, 3, 4, 5, 8, 9].contains(&c)
                                );
                                continue;
                            }
                            _ => unreachable!(),
                        };
                        assert_eq!(result, value.wrapping_mul(c));
                    }
                }
            }
        }
    }

    #[test]
    fn only_a_local_single_use_wrapping_product_can_disappear() {
        for (consumer, reverse, save) in [
            (Kind::Int32AddWrapping, false, false),
            (Kind::Int32AddWrapping, true, false),
            (Kind::Int32SubWrapping, false, false),
            (Kind::Int32SubWrapping, true, false),
            (Kind::Int32Add, false, false),
            (Kind::Int32AddWrapping, false, true),
        ] {
            let mut graph = Graph::default();
            let block = graph.new_block();
            let [a, b, c] =
                [0, 1, 2].map(|i| graph.add_node(Kind::InitialRegister(i), &[], Repr::Int32));
            let product = graph.add_node(Kind::Int32MulWrapping, &[a, b], Repr::Int32);
            let inputs = if reverse { [product, c] } else { [c, product] };
            let sum = graph.add_node(consumer.clone(), &inputs, Repr::Int32);
            let ret = graph.add_node(Kind::Return, &[sum], Repr::None);
            graph.block_mut(block).control = Some(ret);
            for id in [a, b, c, product, sum] {
                graph.node_mut(id).block = Some(block);
                graph.block_mut(block).body.push(id);
            }
            if save {
                let state = graph.add_frame_state(FrameState {
                    function_id: 1,
                    pc: 0,
                    byte_pc: 0,
                    register_count: 1,
                    registers: vec![(0, product)],
                    caller: None,
                });
                graph.node_mut(ret).eager = Some(state);
            }
            select(&mut graph, &[block]);
            let subtract = consumer == Kind::Int32SubWrapping;
            if cfg!(target_arch = "aarch64")
                && !save
                && (consumer == Kind::Int32AddWrapping || subtract && !reverse)
            {
                assert_eq!(
                    graph.node(sum).kind,
                    Kind::Int32MultiplyAccumulate { subtract }
                );
                assert_eq!(graph.node(sum).inputs[..], [c, a, b]);
                assert!(!graph.block(block).body.contains(&product));
            } else {
                assert_eq!(graph.node(sum).kind, consumer);
                assert!(graph.block(block).body.contains(&product));
            }
        }
    }
}
