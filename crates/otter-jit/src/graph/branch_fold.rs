//! Reduce truthiness branches to the predicate their condition computed.
//!
//! A branch on `!x` or on `ToBoolean(x)` takes the same edges as a branch on
//! `x` itself, the first with its successors swapped: `Branch(Truthy)`
//! already applies ToBoolean. Rewriting the branch to read `x` leaves the
//! conversion without the branch as a user, and the allocator drops a pure
//! node no one reads, so `if (!(a instanceof B))` tests the instanceof answer
//! directly instead of materializing and negating it first. Typed numeric
//! comparisons feed their operands and condition directly to the control
//! node. Only the other consumers of the comparison need a tagged answer.
//!
//! # Contents
//! - [`fold_branch_negations`] unwraps truthiness conversions.
//! - [`fold_bit_tests`] turns single-bit int32 comparisons into branches on the source word.
//! - [`fold_boolean_phis`] tests the truth bit of proved tagged Booleans.
//!
//! # Invariants
//! - Bit tests use a known Int32 mask or the truth bit of a proved Boolean.
//!   Predicate selection and successor swaps preserve CFG edge assignments.
//! - A conversion other nodes still read stays in place for them.
//!
//! # See also
//! - `regalloc::Allocator::allocate_node` — skips unused pure nodes.

use super::ir::{BlockId, BranchKind, Condition, Graph, Kind, NodeId, Repr};
use otter_vm::value::tag::{VALUE_FALSE, VALUE_TRUE};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

/// Reject a Boolean merge when any incoming definition can carry another
/// type. Iterate from the conservative non-Boolean inputs so a loop that
/// only carries its previous Boolean value keeps the proof.
pub(super) fn fold_boolean_phis(graph: &mut Graph, layout: &[BlockId]) {
    let mut users = FxHashMap::<NodeId, SmallVec<[NodeId; 2]>>::default();
    let mut unknown = Vec::new();
    let mut boolean = vec![false; graph.nodes.len()];
    for (index, node) in graph.nodes.iter().enumerate() {
        let id = NodeId(index as u32);
        let proved = match node.kind {
            Kind::Phi if node.repr == Repr::Tagged && !node.inputs.is_empty() => {
                for &input in &node.inputs {
                    users.entry(input).or_default().push(id);
                }
                true
            }
            Kind::ConstTagged(VALUE_FALSE | VALUE_TRUE) => true,
            _ => node.repr == Repr::Tagged && node.kind.produces_boolean(),
        };
        boolean[index] = proved;
        if !proved {
            unknown.push(id);
        }
    }
    while let Some(input) = unknown.pop() {
        if let Some(consumers) = users.remove(&input) {
            for phi in consumers {
                if std::mem::replace(&mut boolean[phi.0 as usize], false) {
                    unknown.push(phi);
                }
            }
        }
    }
    const _: () = assert!(VALUE_TRUE ^ VALUE_FALSE == 1 && VALUE_TRUE & 1 != 0);
    for &block in layout {
        let Some(control) = graph.block(block).control else {
            continue;
        };
        let node = graph.node_mut(control);
        if let Kind::Branch { kind, .. } = &mut node.kind
            && *kind == BranchKind::Truthy
            && boolean[node.inputs[0].0 as usize]
        {
            *kind = BranchKind::BitSet(0);
        }
    }
}

/// Make every truthiness branch read the value under its chain of `!` and
/// ToBoolean conversions, swapping its successors once per `!`.
pub(crate) fn fold_branch_negations(graph: &mut Graph) {
    for index in 0..graph.blocks.len() {
        let Some(control) = graph.blocks[index].control else {
            continue;
        };
        let Kind::Branch {
            kind: BranchKind::Truthy,
            ..
        } = graph.node(control).kind
        else {
            continue;
        };
        let mut condition = graph.node(control).inputs[0];
        let mut negated = false;
        loop {
            match graph.node(condition).kind {
                Kind::LogicalNot => negated = !negated,
                Kind::ToBoolean => {}
                _ => break,
            }
            condition = graph.node(condition).inputs[0];
        }
        let predicate = graph.node(condition);
        let comparison = match predicate.kind {
            Kind::Int32Compare(condition) => Some(BranchKind::Int32(condition)),
            Kind::Float64Compare(condition) => Some(BranchKind::Float64(condition)),
            _ => None,
        };
        let inputs = if comparison.is_some() {
            predicate.inputs.clone()
        } else {
            smallvec::smallvec![condition]
        };
        let node = graph.node_mut(control);
        node.inputs = inputs;
        if let Kind::Branch {
            kind,
            if_true,
            if_false,
        } = &mut node.kind
        {
            if let Some(comparison) = comparison {
                *kind = comparison;
            }
            if negated {
                std::mem::swap(if_true, if_false);
            }
        }
    }
}

/// A single-bit AND equals either zero or the mask, including for the sign
/// bit. Keep the original AND available to other users and to deoptimization.
pub(crate) fn fold_bit_tests(graph: &mut Graph, layout: &[BlockId]) -> bool {
    let mut changed = false;
    for &block in layout {
        let Some(control) = graph.block(block).control else {
            continue;
        };
        let branch = graph.node(control);
        let Kind::Branch {
            kind: BranchKind::Int32(condition @ (Condition::Equal | Condition::NotEqual)),
            if_true,
            if_false,
        } = branch.kind
        else {
            continue;
        };
        let [left, right] = branch.inputs[..] else {
            continue;
        };
        let Some((input, bit, compares_to_mask)) =
            tested_bit(graph, left, right).or_else(|| tested_bit(graph, right, left))
        else {
            continue;
        };
        let set_is_true = compares_to_mask == (condition == Condition::Equal);
        let (if_true, if_false) = if set_is_true {
            (if_true, if_false)
        } else {
            (if_false, if_true)
        };
        let branch = graph.node_mut(control);
        branch.kind = Kind::Branch {
            kind: BranchKind::BitSet(bit),
            if_true,
            if_false,
        };
        branch.inputs = smallvec::smallvec![input];
        changed = true;
    }
    changed
}

fn tested_bit(graph: &Graph, and: NodeId, constant: NodeId) -> Option<(NodeId, u8, bool)> {
    let Kind::ConstInt32(expected) = graph.node(constant).kind else {
        return None;
    };
    let and = graph.node(and);
    if and.kind != Kind::Int32BitAnd {
        return None;
    }
    let [left, right] = and.inputs[..] else {
        return None;
    };
    let (input, mask) = match (&graph.node(left).kind, &graph.node(right).kind) {
        (_, Kind::ConstInt32(mask)) => (left, *mask),
        (Kind::ConstInt32(mask), _) => (right, *mask),
        _ => return None,
    };
    ((mask as u32).is_power_of_two() && (expected == 0 || expected == mask)).then_some((
        input,
        mask.trailing_zeros() as u8,
        expected == mask,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::ir::Repr;

    #[test]
    fn a_boolean_merge_branches_on_its_bit_without_boxed_true() {
        for (incoming, expected) in [
            (Kind::ConstTagged(VALUE_FALSE), BranchKind::BitSet(0)),
            (
                Kind::ConstTagged(otter_vm::value::tag::VALUE_UNDEFINED),
                BranchKind::Truthy,
            ),
        ] {
            let mut graph = Graph::default();
            let join = graph.new_block();
            let yes = graph.new_block();
            let no = graph.new_block();
            let first = graph.constant(Kind::ConstTagged(VALUE_TRUE));
            let second = graph.constant(incoming);
            let value = graph.add_node(Kind::Phi, &[first, second], Repr::Tagged);
            graph.block_mut(join).phis.push(value);
            let branch = graph.add_node(
                Kind::Branch {
                    kind: BranchKind::Truthy,
                    if_true: yes,
                    if_false: no,
                },
                &[value],
                Repr::None,
            );
            graph.block_mut(join).control = Some(branch);

            fold_boolean_phis(&mut graph, &[join, yes, no]);
            assert_eq!(
                graph.node(branch).kind,
                Kind::Branch {
                    kind: expected,
                    if_true: yes,
                    if_false: no,
                }
            );
            assert_eq!(graph.node(branch).inputs.as_slice(), [value]);
        }
    }

    #[test]
    fn single_bit_comparisons_keep_the_correct_successors() {
        use Condition::{Equal, NotEqual};
        for (mask, expected, condition, set_takes_true) in [
            (4, 0, Equal, Some(false)),
            (4, 4, Equal, Some(true)),
            (4, 4, NotEqual, Some(false)),
            (i32::MIN, 0, NotEqual, Some(true)),
            (0, 0, Equal, None),
            (3, 0, NotEqual, None),
            (4, 2, Equal, None),
        ] {
            for reversed in [false, true] {
                let mut graph = Graph::default();
                let block = graph.new_block();
                let yes = graph.new_block();
                let no = graph.new_block();
                let input = graph.add_node(Kind::InitialRegister(0), &[], Repr::Int32);
                let bitmask = graph.constant(Kind::ConstInt32(mask));
                let operands = if reversed {
                    [bitmask, input]
                } else {
                    [input, bitmask]
                };
                let and = graph.add_node(Kind::Int32BitAnd, &operands, Repr::Int32);
                let constant = graph.constant(Kind::ConstInt32(expected));
                let operands = if reversed {
                    [constant, and]
                } else {
                    [and, constant]
                };
                let original = Kind::Branch {
                    kind: BranchKind::Int32(condition),
                    if_true: yes,
                    if_false: no,
                };
                let control = graph.add_node(original.clone(), &operands, Repr::None);
                graph.block_mut(block).control = Some(control);
                fold_bit_tests(&mut graph, &[block]);
                let result = graph.node(control);
                if let Some(set_takes_true) = set_takes_true {
                    let (if_true, if_false) = if set_takes_true { (yes, no) } else { (no, yes) };
                    assert_eq!(
                        result.kind,
                        Kind::Branch {
                            kind: BranchKind::BitSet(mask.trailing_zeros() as u8),
                            if_true,
                            if_false
                        }
                    );
                    assert_eq!(result.inputs.as_slice(), [input]);
                } else {
                    assert_eq!(result.kind, original);
                    assert_eq!(result.inputs.as_slice(), operands);
                }
            }
        }
    }
}
