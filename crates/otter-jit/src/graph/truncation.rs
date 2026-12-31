//! Truncated-use selection of wrapping int32 arithmetic, and the int32 values
//! whose uses cannot tell `-0` from `0`.
//!
//! # Contents
//! - [`wrap_truncated_arithmetic`] — turn checked sums and exact products
//!   observed only modulo their width into two's-complement operations.
//! - [`zero_insensitive`] — the int32 values every use of which identifies
//!   `-0` with `0`.
//! - Both analyses close a dense candidate set by following rejecting uses
//!   back to their inputs.
//!
//! # Invariants
//! - Both operands are int32, so the exact sum or difference is an integer
//!   below 2^33 in magnitude and is exact as a double. `ToInt32` and
//!   `ToUint32` are additive modulo 2^32, so the wrapped word is what every
//!   truncating use computes from the exact result, also through a chain of
//!   wrapping additions.
//! - A product may wrap only when a known factor proves the binary64
//!   product is exact and every use truncates it directly. Adding to an
//!   exact product can still round, so products never feed a wrapping chain.
//! - A use truncates when it is a bitwise or shift operand, or a wrapping
//!   addition itself selected by this pass, or the value written to an
//!   integer typed array modulo its width. Indices, clamping, ordinary
//!   arrays and floating stores observe the exact value.
//! - No frame state may record a wrapped value: a deopt resumes the
//!   interpreter with exact values, so a node any frame state captures keeps
//!   its overflow check.
//! - A selected node no longer deopts; it drops its eager frame state.
//! - A use identifies zeros when it applies `ToInt32`/`ToUint32`, compares
//!   int32 operands, reads an element index, or adds the value to an operand
//!   that is never `-0`, or when it is an int32 addition, subtraction,
//!   multiplication, negation or phi whose own uses all identify zeros: such
//!   an operation maps operands that differ only in the sign of a zero to
//!   results that differ only in the sign of a zero.
//!   A frame state is not a use: the interpreter it resumes reads the value
//!   only through the bytecode reads the graph's uses stand for.
//!
//! # See also
//! - [`super::phi_repr`] — unboxes the phis these additions feed.
//! - [`super::builder`] — builds the checked forms from int32 feedback.

use super::ir::{BlockId, BranchKind, Graph, Kind, NodeId, Repr};
use super::node_set::NodeSet;

/// Whether an operation itself truncates all its inputs.
fn truncates(kind: &Kind) -> bool {
    matches!(
        kind,
        Kind::Int32BitAnd
            | Kind::Int32BitOr
            | Kind::Int32BitXor
            | Kind::Int32BitNot
            | Kind::Int32ShiftLeft
            | Kind::Int32ShiftRight
            | Kind::Int32ShiftRightLogical
            | Kind::Int32ShiftRightLogicalWrapping
            | Kind::Uint32ShiftRightToFloat64
    )
}

/// Whether `node` is an int32 whose exact value is never `-0`: a constant or
/// a bitwise result, or a sum or difference that cannot produce one
/// (`x + y` is `-0` only when both are, `x - y` only when `x` is).
fn never_minus_zero(graph: &Graph, node: NodeId, depth: u8) -> bool {
    let data = graph.node(node);
    match &data.kind {
        Kind::ConstInt32(_) => true,
        kind if truncates(kind) => true,
        Kind::Int32Add | Kind::Int32AddWrapping if depth > 0 => {
            never_minus_zero(graph, data.inputs[0], depth - 1)
                || never_minus_zero(graph, data.inputs[1], depth - 1)
        }
        Kind::Int32Sub | Kind::Int32SubWrapping if depth > 0 => {
            never_minus_zero(graph, data.inputs[0], depth - 1)
        }
        _ => false,
    }
}

/// Whether `user`, reading its input `index`, sees `-0` and `0` alike by
/// itself (`Some(true)`), only when its own result does (`None`), or tells
/// them apart (`Some(false)`).
fn identifies_zeros(graph: &Graph, user: NodeId, index: usize) -> Option<bool> {
    let data = graph.node(user);
    let other = |position: usize| never_minus_zero(graph, data.inputs[position], 4);
    match &data.kind {
        kind if truncates(kind) => Some(true),
        Kind::Int32Compare(_)
        | Kind::Branch {
            kind: BranchKind::Int32(_),
            ..
        } => Some(true),
        Kind::CheckBounds => Some(index == 0),
        Kind::LoadElement(_)
        | Kind::LoadHoleyNumericElement { .. }
        | Kind::LoadElementUint32ToFloat64
        | Kind::CheckElementPresent
        | Kind::LoadPresentElement { .. }
        | Kind::LoadElementOrUndefined
        | Kind::CheckHoleyElementPresent(_)
        | Kind::StoreElement(_)
        | Kind::ElementWriteBarrier => Some(index == 1),
        // `x + y` with `y` never `-0` is `y`'s value or `x + y` alike.
        Kind::Int32Add | Kind::Int32AddWrapping if other(1 - index) => Some(true),
        // `x - (-0)` and `x - 0` differ only for an `x` that is `-0`.
        Kind::Int32Sub | Kind::Int32SubWrapping if index == 1 && other(0) => Some(true),
        Kind::Int32Add
        | Kind::Int32Sub
        | Kind::Int32AddWrapping
        | Kind::Int32SubWrapping
        | Kind::Int32Mul
        | Kind::Int32MulWrapping
        | Kind::Int32MulIdentifyZeros
        | Kind::Int32Negate
        | Kind::Phi => None,
        _ => Some(false),
    }
}

fn placed_nodes<'a>(graph: &'a Graph, layout: &'a [BlockId]) -> impl Iterator<Item = NodeId> + 'a {
    layout.iter().flat_map(|&block| {
        let block = graph.block(block);
        block
            .phis
            .iter()
            .chain(&block.body)
            .chain(&block.control)
            .copied()
    })
}

/// A use admits its input unconditionally (`Some(true)`), only if the user
/// is admitted (`None`), or never. A removal can invalidate only its own
/// input uses. Follow those edges without rescanning unrelated uses.
fn close_over_uses(
    graph: &Graph,
    layout: &[BlockId],
    candidates: &mut NodeSet,
    admits: impl Fn(NodeId, usize) -> Option<bool>,
) {
    if candidates.is_empty() {
        return;
    }
    let mut rejected = Vec::new();
    for user in placed_nodes(graph, layout) {
        for (index, &input) in graph.node(user).inputs.iter().enumerate() {
            if candidates.contains(&input)
                && !admits(user, index).unwrap_or_else(|| candidates.contains(&user))
            {
                candidates.remove(input);
                rejected.push(input);
            }
        }
    }
    while let Some(user) = rejected.pop() {
        for (index, &input) in graph.node(user).inputs.iter().enumerate() {
            if candidates.contains(&input) && admits(user, index).is_none() {
                candidates.remove(input);
                rejected.push(input);
            }
        }
    }
}

/// The int32 nodes whose every use identifies `-0` with `0`.
pub(crate) fn zero_insensitive(graph: &Graph, layout: &[BlockId]) -> NodeSet {
    let mut insensitive = NodeSet::for_nodes(graph.nodes.len());
    for node in placed_nodes(graph, layout) {
        if graph.node(node).repr == Repr::Int32 {
            insensitive.insert(node);
        }
    }
    close_over_uses(graph, layout, &mut insensitive, |user, index| {
        identifies_zeros(graph, user, index)
    });
    insensitive
}

/// A signed word has magnitude at most 2^31. Multiplying it by an odd
/// factor of magnitude below 2^22 needs at most 53 bits. Any remaining
/// power of two shifts the exponent without affecting that precision.
fn exact_product(graph: &Graph, product: NodeId) -> bool {
    graph.node(product).inputs.iter().any(|&input| {
        let Kind::ConstInt32(factor) = graph.node(input).kind else {
            return false;
        };
        let magnitude = factor.unsigned_abs();
        magnitude == 0 || (magnitude >> magnitude.trailing_zeros()) < (1 << 22)
    })
}

/// Select checked int32 arithmetic whose uses all truncate the result.
/// Run before range analysis so no branch fact assumes a removed overflow exit.
pub(crate) fn wrap_truncated_arithmetic(graph: &mut Graph, layout: &[BlockId]) {
    let mut candidates = NodeSet::for_nodes(graph.nodes.len());
    for node in placed_nodes(graph, layout) {
        let kind = &graph.node(node).kind;
        if matches!(kind, Kind::Int32Add | Kind::Int32Sub)
            || (*kind == Kind::Int32Mul && exact_product(graph, node))
        {
            candidates.insert(node);
        }
    }
    if candidates.is_empty() {
        return;
    }
    // Include full materialization recipes: an exact sum can be live
    // only inside the virtual fields of an object reconstructed on exit.
    for state in &graph.frame_states {
        for value in state.values() {
            candidates.remove(value);
        }
    }
    for recipe in graph
        .nodes
        .iter()
        .filter(|node| node.kind.is_virtual_recipe())
    {
        for &field in &recipe.inputs {
            candidates.remove(field);
        }
    }
    close_over_uses(graph, layout, &mut candidates, |user, index| {
        use otter_vm::jit::JitElementRepr as E;
        let kind = &graph.node(user).kind;
        if matches!(kind, Kind::Int32Add | Kind::Int32Sub) {
            (graph.node(graph.node(user).inputs[index]).kind == Kind::Int32Mul).then_some(false)
        } else if index == 2
            && matches!(
                kind,
                Kind::StoreElement(
                    E::Uint8 | E::Int8 | E::Uint16 | E::Int16 | E::Uint32 | E::Int32
                )
            )
        {
            Some(true)
        } else {
            Some(truncates(kind))
        }
    });
    for node in candidates.iter() {
        let data = graph.node_mut(node);
        data.kind = match data.kind {
            Kind::Int32Add => Kind::Int32AddWrapping,
            Kind::Int32Sub => Kind::Int32SubWrapping,
            Kind::Int32Mul => Kind::Int32MulWrapping,
            _ => unreachable!("non-arithmetic wrapping candidate"),
        };
        data.eager = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn append(
        graph: &mut Graph,
        block: BlockId,
        kind: Kind,
        inputs: &[NodeId],
        repr: Repr,
    ) -> NodeId {
        let node = graph.add_node(kind, inputs, repr);
        graph.node_mut(node).block = Some(block);
        graph.block_mut(block).body.push(node);
        node
    }

    #[test]
    fn a_product_identifies_zeros_only_through_zero_blind_uses() {
        let mut graph = Graph::default();
        let block = graph.new_block();
        let a = append(
            &mut graph,
            block,
            Kind::InitialRegister(0),
            &[],
            Repr::Int32,
        );
        let b = append(
            &mut graph,
            block,
            Kind::InitialRegister(1),
            &[],
            Repr::Int32,
        );
        let mask = graph.constant(Kind::ConstInt32(0x3fff));
        // Truncated through an addition: the sign of a zero product is lost.
        let truncated = append(&mut graph, block, Kind::Int32Mul, &[a, b], Repr::Int32);
        let sum = append(
            &mut graph,
            block,
            Kind::Int32Add,
            &[truncated, b],
            Repr::Int32,
        );
        let masked = append(
            &mut graph,
            block,
            Kind::Int32BitAnd,
            &[sum, mask],
            Repr::Int32,
        );
        // Boxed: `-0` is observable.
        let boxed = append(&mut graph, block, Kind::Int32Mul, &[a, b], Repr::Int32);
        let tagged = append(
            &mut graph,
            block,
            Kind::Int32ToTagged,
            &[boxed],
            Repr::Tagged,
        );
        // Added into a value that is boxed: the sum keeps the zero's sign.
        let summed = append(&mut graph, block, Kind::Int32Mul, &[a, b], Repr::Int32);
        let exact_sum = append(&mut graph, block, Kind::Int32Add, &[summed, b], Repr::Int32);
        let exact = append(
            &mut graph,
            block,
            Kind::Int32ToTagged,
            &[exact_sum],
            Repr::Tagged,
        );
        let returned = graph.add_node(Kind::Return, &[tagged], Repr::None);
        graph.node_mut(returned).block = Some(block);
        graph.block_mut(block).control = Some(returned);
        let _ = (masked, exact);

        // Added to a shift result, which is never `-0`, then boxed: the sum
        // is `-0` only when both operands are.
        let carried = append(&mut graph, block, Kind::Int32Mul, &[a, b], Repr::Int32);
        let shifted = append(
            &mut graph,
            block,
            Kind::Int32ShiftRight,
            &[a, mask],
            Repr::Int32,
        );
        let carry = append(
            &mut graph,
            block,
            Kind::Int32Add,
            &[shifted, carried],
            Repr::Int32,
        );
        let boxed_carry = append(
            &mut graph,
            block,
            Kind::Int32ToTagged,
            &[carry],
            Repr::Tagged,
        );
        let _ = boxed_carry;

        let insensitive = zero_insensitive(&graph, &[block]);
        assert!(insensitive.contains(&carried));
        assert!(!insensitive.contains(&carry));
        assert!(insensitive.contains(&truncated));
        assert!(insensitive.contains(&sum));
        assert!(!insensitive.contains(&boxed));
        assert!(!insensitive.contains(&summed));
        assert!(!insensitive.contains(&exact_sum));
    }

    #[test]
    fn masked_products_must_be_exact_before_reduction() {
        for (factor, exact) in [
            (0, true),
            (-67, true),
            (i32::MIN, true),
            ((1 << 22) - 1, true),
            ((1 << 22) + 1, false),
            (((1 << 22) - 1) << 9, true),
            (i32::MAX, false),
        ] {
            let mut graph = Graph::default();
            let block = graph.new_block();
            let x = append(
                &mut graph,
                block,
                Kind::InitialRegister(0),
                &[],
                Repr::Int32,
            );
            let k = graph.constant(Kind::ConstInt32(factor));
            let mask = graph.constant(Kind::ConstInt32(65535));
            for inputs in [[x, k], [k, x], [x, x]] {
                let p = append(&mut graph, block, Kind::Int32Mul, &inputs, Repr::Int32);
                append(
                    &mut graph,
                    block,
                    Kind::Int32BitAnd,
                    &[p, mask],
                    Repr::Int32,
                );
                wrap_truncated_arithmetic(&mut graph, &[block]);
                assert_eq!(
                    graph.node(p).kind == Kind::Int32MulWrapping,
                    exact && inputs.contains(&k)
                );
            }
        }
    }

    #[test]
    fn a_product_needed_by_a_frame_or_a_later_addition_keeps_its_guard() {
        use super::super::ir::FrameState;
        let mut graph = Graph::default();
        let block = graph.new_block();
        let x = append(
            &mut graph,
            block,
            Kind::InitialRegister(0),
            &[],
            Repr::Int32,
        );
        let k = graph.constant(Kind::ConstInt32(i32::MIN));
        let [recorded, chained, reduced] = std::array::from_fn(|_| {
            append(&mut graph, block, Kind::Int32Mul, &[x, k], Repr::Int32)
        });
        let frame = graph.add_frame_state(FrameState {
            pc: 0,
            byte_pc: 0,
            function_id: 0,
            register_count: 1,
            registers: vec![(0, recorded)],
            caller: None,
        });
        graph.node_mut(reduced).eager = Some(frame);
        let sum = append(
            &mut graph,
            block,
            Kind::Int32Add,
            &[chained, x],
            Repr::Int32,
        );
        for value in [recorded, sum, reduced] {
            append(
                &mut graph,
                block,
                Kind::Int32BitOr,
                &[value, x],
                Repr::Int32,
            );
        }
        wrap_truncated_arithmetic(&mut graph, &[block]);
        assert_eq!(graph.node(recorded).kind, Kind::Int32Mul);
        assert_eq!(graph.node(chained).kind, Kind::Int32Mul);
        assert_eq!(graph.node(sum).kind, Kind::Int32AddWrapping);
        assert_eq!(graph.node(reduced).kind, Kind::Int32MulWrapping);
        assert!(graph.node(reduced).eager.is_none());
    }

    #[test]
    fn exact_recovery_and_clamping_survive_truncating_uses() {
        use otter_vm::jit::JitElementRepr as E;
        let mut graph = Graph::default();
        let block = graph.new_block();
        let one = graph.constant(Kind::ConstInt32(1));
        let max = graph.constant(Kind::ConstInt32(i32::MAX));
        let base = append(&mut graph, block, Kind::InitialRegister(0), &[], Repr::Word);
        let [word, clamped, field, index] = std::array::from_fn(|_| {
            append(&mut graph, block, Kind::Int32Add, &[max, one], Repr::Int32)
        });
        append(
            &mut graph,
            block,
            Kind::StoreElement(E::Uint8),
            &[base, index, word],
            Repr::None,
        );
        append(
            &mut graph,
            block,
            Kind::StoreElement(E::Uint8Clamped),
            &[base, one, clamped],
            Repr::None,
        );
        append(
            &mut graph,
            block,
            Kind::Int32BitAnd,
            &[field, one],
            Repr::Int32,
        );
        graph.add_node(
            Kind::Virtual(otter_vm::deopt::VirtualObjectKind::Shaped { shape: 0 }),
            &[field],
            Repr::Tagged,
        );
        wrap_truncated_arithmetic(&mut graph, &[block]);
        assert_eq!(graph.node(word).kind, Kind::Int32AddWrapping);
        for node in [clamped, field, index] {
            assert_eq!(graph.node(node).kind, Kind::Int32Add);
        }
    }

    #[test]
    fn an_exact_use_reaches_the_start_of_a_long_wrapping_chain() {
        let mut graph = Graph::default();
        let block = graph.new_block();
        let one = graph.constant(Kind::ConstInt32(1));
        let mut previous = one;
        let observed: Vec<_> = (0..96)
            .map(|_| {
                previous = append(
                    &mut graph,
                    block,
                    Kind::Int32Add,
                    &[previous, one],
                    Repr::Int32,
                );
                previous
            })
            .collect();
        append(
            &mut graph,
            block,
            Kind::Int32ToTagged,
            &[previous],
            Repr::Tagged,
        );
        let first = append(&mut graph, block, Kind::Int32Sub, &[one, one], Repr::Int32);
        let second = append(
            &mut graph,
            block,
            Kind::Int32Add,
            &[first, one],
            Repr::Int32,
        );
        append(
            &mut graph,
            block,
            Kind::Int32BitAnd,
            &[second, one],
            Repr::Int32,
        );

        wrap_truncated_arithmetic(&mut graph, &[block]);
        assert!(
            observed
                .into_iter()
                .all(|node| graph.node(node).kind == Kind::Int32Add)
        );
        assert_eq!(graph.node(first).kind, Kind::Int32SubWrapping);
        assert_eq!(graph.node(second).kind, Kind::Int32AddWrapping);
    }
}
