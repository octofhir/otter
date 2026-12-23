//! Constant folding, constant branches and branches a dominating branch
//! decided.
//!
//! Inlined accessors and constant fields leave int32 arithmetic and compares
//! whose operands are all constants, and branches on them: an inlined
//! `return this.mark !== 0` over a field the builder proved to hold `0`
//! compares two constants. Such a node is its constant; such a branch is a
//! jump, and the blocks only its other edge reached leave the graph. Inlined
//! bodies also test what their caller already tested (`direction == 1`
//! twice in one loop body): below the edge the first test took, the second
//! takes the same edge.
//!
//! # Contents
//! - [`fold`] — fold every constant node and decided branch of `layout`,
//!   drop the blocks no entry reaches any more, and keep the loop headers
//!   current.
//! - Remove comparisons between values with disjoint JavaScript types.
//! - Place commutative Int32 literals on the immediate side. Elide
//!   identities after truncation analysis and fold wrapping products.
//! - Keep unsigned shifts in a word when consumed through ToInt32.
//! - Fold Float64 literal arithmetic and reuse an already rounded result of
//!   multiplication or division by positive one. Widening an Int32 and
//!   converting it back recovers the original SSA value exactly.
//! - Joining two proved strings with an empty literal preserves the other
//!   operand, including when the literal comes from an inlined caller.
//!
//! # Invariants
//! - Only operations that cannot deopt, throw or read memory fold, with the
//!   wrapping int32 semantics their nodes compute.
//! - A branch folds on constants, or below one edge of a dominating branch
//!   on the same condition and inputs: the edge's target has that branch's
//!   block as its only predecessor and dominates the folded branch, so every
//!   run that reaches it took that edge. A branch condition is a pure
//!   function of its inputs, so the edge it never takes is dead.
//! - A block loses its last predecessor only through a folded edge; it and
//!   every block that then has no predecessor (an entry never does) leave the
//!   layout with their edges. A value one of them defines is read only below
//!   it, so nothing that stays reads it.
//! - A loop header whose back edges all went keeps no loop: it is no longer a
//!   loop and leaves `loop_headers`; one that went itself leaves too.
//!
//! # See also
//! - [`super::branch_fold`] — rewrites branch inputs without changing edges.
//! - [`super::builder::remove_trivial_phis`] — merges a phi left with one
//!   distinct input.

use rustc_hash::{FxHashMap, FxHashSet};

use otter_bytecode::{TypeOfKind, TypeOfTest};
use otter_vm::value::tag;

use super::builder::LoopHeader;
use super::dominators::{Dominators, successors};
use super::ir::{BlockId, BranchKind, Condition, Graph, Kind, NodeId, Repr};

fn int32(graph: &Graph, node: NodeId) -> Option<i32> {
    match graph.node(node).kind {
        Kind::ConstInt32(value) => Some(value),
        _ => None,
    }
}

fn float64(graph: &Graph, node: NodeId) -> Option<f64> {
    match graph.node(node).kind {
        Kind::ConstFloat64(bits) => Some(f64::from_bits(bits)),
        _ => None,
    }
}

/// Widening an Int32 loses no bits. A positive unit factor preserves signed
/// zero and an already quiet NaN, but a raw signaling NaN needs arithmetic.
fn numeric_identity(graph: &Graph, node: NodeId) -> Option<NodeId> {
    let data = graph.node(node);
    if matches!(
        data.kind,
        Kind::TruncateFloat64ToInt32 | Kind::CheckedFloat64ToInt32
    ) {
        let widened = graph.node(data.inputs[0]);
        if widened.kind == Kind::Int32ToFloat64 {
            return Some(widened.inputs[0]);
        }
        return None;
    }
    let [left, right] = data.inputs[..] else {
        return None;
    };
    let value = match data.kind {
        Kind::Int32BitAnd | Kind::Int32BitOr if left == right => return Some(left),
        Kind::Int32BitAnd if int32(graph, right) == Some(-1) => return Some(left),
        Kind::Int32BitOr | Kind::Int32BitXor | Kind::Int32AddWrapping | Kind::Int32SubWrapping
            if int32(graph, right) == Some(0) =>
        {
            return Some(left);
        }
        Kind::Int32MulWrapping if int32(graph, right) == Some(1) => return Some(left),
        Kind::Int32ShiftLeft | Kind::Int32ShiftRight | Kind::Int32ShiftRightLogicalWrapping
            if int32(graph, right).is_some_and(|n| n & 31 == 0) =>
        {
            return Some(left);
        }
        // Logical right shift by zero still checks the sign bit.
        Kind::Float64Mul | Kind::Float64Div if float64(graph, right) == Some(1.0) => left,
        Kind::Float64Mul if float64(graph, left) == Some(1.0) => right,
        _ => return None,
    };
    matches!(
        graph.node(value).kind,
        Kind::Int32ToFloat64
            | Kind::Float64Add
            | Kind::Float64Sub
            | Kind::Float64Mul
            | Kind::Float64Div
    )
    .then_some(value)
}

fn holds(condition: Condition, a: i32, b: i32) -> bool {
    match condition {
        Condition::Equal => a == b,
        Condition::NotEqual => a != b,
        Condition::Less => a < b,
        Condition::LessEqual => a <= b,
        Condition::Greater => a > b,
        Condition::GreaterEqual => a >= b,
    }
}

fn boolean(value: bool) -> Kind {
    Kind::ConstTagged(tag::OTHER_TAG | tag::BOOL_TAG | u64::from(value))
}

fn known_typeof(graph: &Graph, id: NodeId) -> Option<TypeOfKind> {
    let value = graph.node(id);
    if matches!(value.repr, Repr::Int32 | Repr::Float64) {
        return Some(TypeOfKind::Number);
    }
    Some(match value.kind {
        Kind::Int32ToTagged | Kind::Float64ToTagged => TypeOfKind::Number,
        Kind::LoadLiteral {
            is_string: false, ..
        } => TypeOfKind::BigInt,
        Kind::NewArrayEmpty
        | Kind::NewArrayLiteral
        | Kind::NewArrayWithLength
        | Kind::NewRestArray(_)
        | Kind::NewObject
        | Kind::NewNullPrototypeObject
        | Kind::NewObjectLiteral { .. }
        | Kind::NewRegExp(_) => TypeOfKind::Object,
        Kind::ConstTagged(bits) if bits == tag::VALUE_NULL => TypeOfKind::Object,
        Kind::ConstTagged(bits) if bits == tag::VALUE_UNDEFINED => TypeOfKind::Undefined,
        Kind::ConstTagged(tag::VALUE_TRUE | tag::VALUE_FALSE) => TypeOfKind::Boolean,
        Kind::ConstTagged(bits) if otter_vm::Value::from_immediate_bits(bits).is_number() => {
            TypeOfKind::Number
        }
        ref kind if kind.produces_boolean() => TypeOfKind::Boolean,
        ref kind if super::string_values::produces_string(kind) => TypeOfKind::String,
        _ => return None,
    })
}

/// The final SSA representations can establish a mismatch after building,
/// in particular when an originally tagged merge is now an unboxed Number.
fn disjoint_types(graph: &Graph, a: NodeId, b: NodeId) -> bool {
    known_typeof(graph, a)
        .zip(known_typeof(graph, b))
        .is_some_and(|(a, b)| a != b)
}

fn nullish(graph: &Graph, value: NodeId) -> Option<bool> {
    match graph.node(value).kind {
        Kind::ConstTagged(tag::VALUE_NULL | tag::VALUE_UNDEFINED) => Some(true),
        _ => match known_typeof(graph, value)? {
            TypeOfKind::Number | TypeOfKind::Boolean | TypeOfKind::String | TypeOfKind::BigInt => {
                Some(false)
            }
            _ => None,
        },
    }
}

/// The constant `node` computes from constant inputs, if it folds.
fn folded(graph: &Graph, node: NodeId) -> Option<Kind> {
    let data = graph.node(node);
    let operand = |index: usize| int32(graph, *data.inputs.get(index)?);
    Some(match data.kind {
        Kind::TestTypeOf { test } => {
            let test = TypeOfTest::decode(test)?;
            boolean((known_typeof(graph, data.inputs[0])? == test.kind) != test.negate)
        }
        Kind::StrictEqual { negate, .. }
            if disjoint_types(graph, data.inputs[0], data.inputs[1]) =>
        {
            boolean(negate)
        }
        Kind::NullishEqual { negate, .. } => boolean(nullish(graph, data.inputs[0])? ^ negate),
        Kind::Int32Compare(condition) => boolean(holds(condition, operand(0)?, operand(1)?)),
        Kind::Int32BitXor | Kind::Int32SubWrapping if data.inputs[0] == data.inputs[1] => {
            Kind::ConstInt32(0)
        }
        Kind::Int32BitAnd | Kind::Int32MulWrapping if operand(1) == Some(0) => Kind::ConstInt32(0),
        Kind::Int32BitOr if operand(1) == Some(-1) => Kind::ConstInt32(-1),
        Kind::Int32BitAnd => Kind::ConstInt32(operand(0)? & operand(1)?),
        Kind::Int32BitOr => Kind::ConstInt32(operand(0)? | operand(1)?),
        Kind::Int32BitXor => Kind::ConstInt32(operand(0)? ^ operand(1)?),
        Kind::Int32BitNot => Kind::ConstInt32(!operand(0)?),
        Kind::TruncateFloat64ToInt32 => Kind::ConstInt32(otter_vm::number::to_int32(
            otter_vm::NumberValue::Double(float64(graph, data.inputs[0])?),
        )),
        Kind::Int32AddWrapping => Kind::ConstInt32(operand(0)?.wrapping_add(operand(1)?)),
        Kind::Int32SubWrapping => Kind::ConstInt32(operand(0)?.wrapping_sub(operand(1)?)),
        Kind::Int32MulWrapping => Kind::ConstInt32(operand(0)?.wrapping_mul(operand(1)?)),
        Kind::Int32ShiftLeft => Kind::ConstInt32(operand(0)?.wrapping_shl(operand(1)? as u32 & 31)),
        Kind::Int32ShiftRight => Kind::ConstInt32(operand(0)? >> (operand(1)? as u32 & 31)),
        Kind::Int32ShiftRightLogicalWrapping => {
            Kind::ConstInt32((operand(0)? as u32).wrapping_shr(operand(1)? as u32) as i32)
        }
        Kind::Uint32ShiftRightToFloat64 => {
            let word = (operand(0)? as u32).wrapping_shr(operand(1)? as u32);
            Kind::ConstFloat64(f64::from(word).to_bits())
        }
        Kind::Float64Add | Kind::Float64Sub | Kind::Float64Mul | Kind::Float64Div => {
            let (left, right) = (
                float64(graph, data.inputs[0])?,
                float64(graph, data.inputs[1])?,
            );
            let result = match data.kind {
                Kind::Float64Add => left + right,
                Kind::Float64Sub => left - right,
                Kind::Float64Mul => left * right,
                Kind::Float64Div => left / right,
                _ => unreachable!(),
            };
            if result.is_nan() {
                return None;
            }
            Kind::ConstFloat64(result.to_bits())
        }
        _ => return None,
    })
}

/// The edge a branch on constants always takes: `Some(true)` for its true
/// successor.
fn decided(graph: &Graph, control: NodeId) -> Option<bool> {
    let data = graph.node(control);
    let Kind::Branch { kind, .. } = data.kind else {
        return None;
    };
    condition_value(graph, kind, &data.inputs)
}

fn condition_value(graph: &Graph, kind: BranchKind, inputs: &[NodeId]) -> Option<bool> {
    let constant = |index: usize| Some(&graph.node(*inputs.get(index)?).kind);
    match kind {
        BranchKind::Int32(condition) => Some(holds(
            condition,
            int32(graph, inputs[0])?,
            int32(graph, inputs[1])?,
        )),
        BranchKind::Nullish => nullish(graph, inputs[0]),
        BranchKind::TaggedEqual => match (constant(0)?, constant(1)?) {
            (Kind::ConstTagged(a), Kind::ConstTagged(b)) => Some(a == b),
            _ if disjoint_types(graph, inputs[0], inputs[1]) => Some(false),
            _ => None,
        },
        BranchKind::WordEqual(expected) => match *constant(0)? {
            Kind::ConstInt32(value) => Some(value as u32 == expected),
            _ => None,
        },
        BranchKind::Truthy => match *constant(0)? {
            Kind::ConstTagged(bits) if bits == tag::OTHER_TAG | tag::BOOL_TAG | 1 => Some(true),
            Kind::ConstTagged(bits) if bits == tag::OTHER_TAG | tag::BOOL_TAG => Some(false),
            Kind::ConstInt32(value) => Some(value != 0),
            _ => None,
        },
        _ => None,
    }
}

fn selected_value(graph: &Graph, node: NodeId) -> Option<NodeId> {
    let data = graph.node(node);
    let Kind::Select(kind) = data.kind else {
        return None;
    };
    let (condition, alternatives) = data.inputs.split_at(kind.operands());
    let [yes, no] = *alternatives else {
        return None;
    };
    if yes == no {
        return Some(yes);
    }
    Some(if condition_value(graph, kind, condition)? {
        yes
    } else {
        no
    })
}

/// The edge each branch takes because a dominating branch on the same
/// condition and inputs took one that is its target's only way in, and
/// that target dominates the branch: `true` for its true successor.
fn implied_by_dominating_branches(graph: &Graph, layout: &[BlockId]) -> FxHashMap<NodeId, bool> {
    let mut implied = FxHashMap::default();
    let branches: Vec<(BlockId, NodeId)> = layout
        .iter()
        .filter_map(|&block| {
            let control = graph.block(block).control?;
            matches!(graph.node(control).kind, Kind::Branch { .. }).then_some((block, control))
        })
        .collect();
    if branches.len() < 2 {
        return implied;
    }
    let dominators = Dominators::compute(graph, layout);
    for (block, control) in branches {
        let data = graph.node(control);
        let Kind::Branch { kind, .. } = data.kind else {
            continue;
        };
        let mut current = block;
        while let Some(parent) = dominators.immediate(current) {
            current = parent;
            let Some(parent_control) = graph.block(parent).control else {
                continue;
            };
            let parent_data = graph.node(parent_control);
            let Kind::Branch {
                kind: parent_kind,
                if_true,
                if_false,
            } = parent_data.kind
            else {
                continue;
            };
            if parent_kind != kind || parent_data.inputs != data.inputs || if_true == if_false {
                continue;
            }
            let sole_edge = |target: BlockId| {
                graph.block(target).predecessors.as_slice() == [parent]
                    && dominators.dominates(target, block)
            };
            if sole_edge(if_true) {
                implied.insert(control, true);
                break;
            }
            if sole_edge(if_false) {
                implied.insert(control, false);
                break;
            }
        }
    }
    implied
}

/// Remove the edge `from` → `target` with its phi inputs.
fn remove_edge(graph: &mut Graph, from: BlockId, target: BlockId) {
    let Some(index) = graph
        .block(target)
        .predecessors
        .iter()
        .position(|&predecessor| predecessor == from)
    else {
        return;
    };
    for phi in graph.block(target).phis.clone() {
        graph.node_mut(phi).inputs.remove(index);
    }
    graph.block_mut(target).predecessors.remove(index);
}

/// Fold every constant node and branch of `layout`. Returns how many nodes
/// and branches folded.
pub(crate) fn fold(
    graph: &mut Graph,
    layout: &mut Vec<BlockId>,
    loop_headers: &mut Vec<LoopHeader>,
    empty_literal: impl Fn(&Graph, NodeId) -> bool,
) -> usize {
    let mut replaced: FxHashMap<NodeId, NodeId> = FxHashMap::default();
    let resolve = |replaced: &FxHashMap<NodeId, NodeId>, mut node: NodeId| {
        while let Some(&next) = replaced.get(&node) {
            node = next;
        }
        node
    };
    // Values, in layout order: a folded input is a constant by the time its
    // user is visited.
    for &block in layout.iter() {
        let mut body = std::mem::take(&mut graph.block_mut(block).body);
        body.retain(|&node| {
            if !replaced.is_empty() {
                for input in &mut graph.node_mut(node).inputs {
                    *input = resolve(&replaced, *input);
                }
            }
            // ToInt32(x >>> n) observes precisely the bits of the shift.
            // Keep the full unsigned Number for any other user or exit.
            if graph.node(node).kind == Kind::TruncateFloat64ToInt32 {
                let input = graph.node(graph.node(node).inputs[0]);
                if input.kind == Kind::Uint32ShiftRightToFloat64 {
                    let operands = input.inputs.clone();
                    let data = graph.node_mut(node);
                    data.kind = Kind::Int32ShiftRightLogicalWrapping;
                    data.inputs = operands;
                }
            }
            // These are already evaluated SSA words. Only commute
            // integer operations whose result and exits are symmetric.
            if matches!(
                graph.node(node).kind,
                Kind::Int32BitAnd
                    | Kind::Int32BitOr
                    | Kind::Int32BitXor
                    | Kind::Int32Add
                    | Kind::Int32AddWrapping
                    | Kind::Int32MulWrapping
            ) && let [left, right] = graph.node(node).inputs[..]
                && int32(graph, left).is_some()
                && int32(graph, right).is_none()
            {
                graph.node_mut(node).inputs.swap(0, 1);
            }
            let data = graph.node(node);
            if matches!(
                data.kind,
                Kind::PrimitiveAdd {
                    input_strings: [true, true]
                }
            ) && let [lhs, rhs] = data.inputs[..]
            {
                if empty_literal(graph, lhs) {
                    replaced.insert(node, rhs);
                    return false;
                }
                if empty_literal(graph, rhs) {
                    replaced.insert(node, lhs);
                    return false;
                }
            }
            if let Some(kind) = folded(graph, node) {
                let constant = graph.constant(kind);
                replaced.insert(node, constant);
                return false;
            }
            if let Some(value) =
                numeric_identity(graph, node).or_else(|| selected_value(graph, node))
            {
                replaced.insert(node, value);
                return false;
            }
            true
        });
        graph.block_mut(block).body = body;
    }
    let folded_values = replaced.len();
    if !replaced.is_empty() {
        for &block in layout.iter() {
            let data = &graph.blocks[block.0 as usize];
            for node in data.phis.iter().chain(data.control.iter()) {
                for input in &mut graph.nodes[node.0 as usize].inputs {
                    *input = resolve(&replaced, *input);
                }
            }
        }
        for state in &mut graph.frame_states {
            state.for_each_value_mut(|value| *value = resolve(&replaced, *value));
        }
        for node in &mut graph.nodes {
            if node.kind.is_virtual_recipe() {
                for input in &mut node.inputs {
                    *input = resolve(&replaced, *input);
                }
            }
        }
    }
    let implied = implied_by_dominating_branches(graph, layout);
    fold_edges(
        graph,
        layout,
        loop_headers,
        folded_values,
        |graph, control| decided(graph, control).or_else(|| implied.get(&control).copied()),
    )
}

/// Apply already-proved branch decisions, repairing predecessor order, phi
/// inputs and loop metadata in the same way for every deciding pass.
pub(super) fn fold_edges(
    graph: &mut Graph,
    layout: &mut Vec<BlockId>,
    loop_headers: &mut Vec<LoopHeader>,
    mut folded_count: usize,
    mut decision: impl FnMut(&Graph, NodeId) -> Option<bool>,
) -> usize {
    let entries: Vec<BlockId> = layout
        .iter()
        .copied()
        .filter(|&block| graph.block(block).predecessors.is_empty())
        .collect();
    let mut edges_removed = false;
    for &block in layout.iter() {
        let Some(control) = graph.block(block).control else {
            continue;
        };
        let Some(taken) = decision(graph, control) else {
            continue;
        };
        let Kind::Branch {
            if_true, if_false, ..
        } = graph.node(control).kind
        else {
            continue;
        };
        let (target, other) = if taken {
            (if_true, if_false)
        } else {
            (if_false, if_true)
        };
        let data = graph.node_mut(control);
        data.kind = Kind::Jump(target);
        data.inputs.clear();
        folded_count += 1;
        if other != target {
            remove_edge(graph, block, other);
            edges_removed = true;
        }
    }
    if folded_count == 0 {
        return 0;
    }
    // Blocks no entry reaches any more, a loop that lost its entering edge
    // included, leave with their edges.
    let mut removed: FxHashSet<BlockId> = FxHashSet::default();
    if edges_removed {
        let mut reachable: FxHashSet<BlockId> = FxHashSet::default();
        let mut work = entries.clone();
        while let Some(block) = work.pop() {
            if reachable.insert(block) {
                work.extend(successors(graph, block));
            }
        }
        removed = layout
            .iter()
            .copied()
            .filter(|block| !reachable.contains(block))
            .collect();
        for &block in &removed {
            for successor in successors(graph, block) {
                remove_edge(graph, block, successor);
            }
        }
        for &block in &removed {
            let data = graph.block_mut(block);
            data.phis.clear();
            data.body.clear();
            data.control = None;
            data.predecessors.clear();
        }
        layout.retain(|block| !removed.contains(block));
    }
    // A header keeps its loop while a back edge still enters it.
    loop_headers.retain(|header| {
        if removed.contains(&header.block) {
            return false;
        }
        let looping = graph
            .block(header.block)
            .predecessors
            .iter()
            .any(|&predecessor| {
                graph.block(predecessor).control.is_some_and(|control| {
                    matches!(graph.node(control).kind, Kind::JumpLoop(target) if target == header.block)
                })
            });
        if !looping {
            graph.block_mut(header.block).is_loop = false;
        }
        looping
    });
    super::builder::remove_trivial_phis(graph, layout, loop_headers);
    folded_count
}

#[cfg(test)]
#[path = "fold_tests.rs"]
mod tests;
