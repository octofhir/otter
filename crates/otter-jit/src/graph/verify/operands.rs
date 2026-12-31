//! Machine operand contracts for checked Graph compilation.
//!
//! # Contents
//! - Representation and arity of phis, branches, selects and loop fuel.
//! - Numeric instructions, conversions and tagged comparisons.
//!
//! # Invariants
//! - Each operand already has a live definition. No machine register
//!   assignment or constant-folding assumption can change the required type.
//!
//! # See also
//! - [super::Schedule] proves SSA availability before this check.

use super::{Graph, Kind, Node, Repr};
use crate::graph::ir::BranchKind;

pub(super) fn check(graph: &Graph, node: &Node) -> Result<(), &'static str> {
    use Kind::*;
    use Repr::{Float64, Int32, Tagged, Word};

    let n = node.inputs.len();
    let at = |i: usize| graph.node(node.inputs[i]).repr;
    let all = |count: usize, repr| n == count && (0..count).all(|i| at(i) == repr);
    let condition = |kind: BranchKind| {
        let arity = kind.operands();
        match kind {
            BranchKind::Truthy | BranchKind::TaggedEqual | BranchKind::Nullish => {
                (0..arity).all(|i| at(i) == Tagged)
            }
            BranchKind::Int32(_) => (0..arity).all(|i| at(i) == Int32),
            BranchKind::Float64(_) | BranchKind::Float64Truthy => {
                (0..arity).all(|i| at(i) == Float64)
            }
            // A shape id is a raw word. Null and undefined guards read
            // the entire tagged word, including its discriminator.
            BranchKind::WordEqual(_) => matches!(at(0), Tagged | Word),
            BranchKind::BitSet(bit) => bit < 32 && matches!(at(0), Tagged | Int32),
        }
    };
    let valid = match node.kind {
        MaterializeReceiver(index) => graph
            .receiver_groups
            .get(index as usize)
            .is_some_and(|group| node.repr == Tagged && all(group.inputs, Tagged)),
        Phi => node.repr != Repr::None && all(n, node.repr),
        Branch { kind, .. } => n == kind.operands() && condition(kind),
        Select(kind) => {
            n == kind.operands() + 2
                && condition(kind)
                && at(n - 1) == node.repr
                && at(n - 2) == node.repr
        }
        Jump(_) | Deopt(_) | InitialRegister(_) | LoadBackedgeFuel => n == 0,
        JumpLoop(_) => n == 0 || all(1, Word),
        StoreBackedgeFuel => all(1, Word),
        DecrementBackedgeFuel => matches!(n, 1 | 2) && at(0) == Word && (n == 1 || at(1) == Int32),
        Return
        | CheckedNumberToInt32
        | CheckedTaggedToFloat64
        | CheckedTaggedToIndex
        | BooleanToInt32
        | TaggedInt32Bit { .. }
        | StringLengthOrSentinel
        | NumberTest(_) => all(1, Tagged),
        StrictEqual { .. } | PrimitiveCompare(_) | BigIntBinary(_) => all(2, Tagged),
        Int32ToFloat64 | Int32ToTagged | Int32Negate | Int32BitNot => all(1, Int32),
        Int32Add
        | Int32Sub
        | Int32AddWrapping
        | Int32SubWrapping
        | Int32WithShift { .. }
        | Int32Mul
        | Int32MulWrapping
        | Int32MulIdentifyZeros
        | Int32Div
        | Int32Mod
        | Int32BitAnd
        | Int32BitOr
        | Int32BitXor
        | Int32ShiftLeft
        | Int32ShiftRight
        | Int32ShiftRightLogical
        | Int32ShiftRightLogicalWrapping
        | Uint32ShiftRightToFloat64
        | Int32Compare(_) => all(2, Int32),
        Int32MultiplyAccumulate { .. } => all(3, Int32),
        Float64ToTagged
        | Float64Negate
        | TruncateFloat64ToInt32
        | CheckedFloat64ToInt32
        | CheckedFloat64ToIndex => all(1, Float64),
        Float64Add | Float64Sub | Float64Mul | Float64Div | Float64Mod | Float64Compare(_) => {
            all(2, Float64)
        }
        Float64Math(op) => {
            use otter_bytecode::method_id::MathMethod;
            !matches!(op, MathMethod::Random | MathMethod::Imul) && all(op.scalar_arity(), Float64)
        }
        _ => true,
    };
    if valid {
        Ok(())
    } else {
        Err("operand arity or representation")
    }
}
