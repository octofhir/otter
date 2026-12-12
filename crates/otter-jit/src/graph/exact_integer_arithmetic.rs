//! Lower exact integer arithmetic observed only through ToInt32.
//!
//! # Contents
//! - Bound the real mathematical value of each floating operation.
//! - Specialize invariant constants at an OSR entry with an exact guard.
//! - Read widened Int32 phis through their tagged uses before box folding.
//! - Emit modular Int32 arithmetic, retaining any independently observed
//!   Float64 expression and its original deoptimization values.
//!
//! # Invariants
//! Every intermediate is an integer of magnitude at most 2^53. Thus its
//! binary64 operation is exact and reduction modulo 2^32 commutes with the
//! whole tree. The root is a truncation, which also erases the sign of zero.
//! An OSR edge is specialized only after verifying the original Float64
//! bits. Other forward edges already supply the same constant.
//!
//! # See also
//! - `super::truncation` handles already-unboxed Int32 arithmetic.

use smallvec::SmallVec;

use super::builder::LoopHeader;
use super::ir::{BlockId, Graph, Kind, NodeId, Repr};

const MAX_EXACT_INTEGER: u64 = 1 << 53;
const MAX_EXPRESSION_DEPTH: u8 = 4;

enum Expression {
    Word(NodeId),
    Constant(i32),
    Operation(Kind, Box<[Expression; 2]>),
}

struct Proof {
    expression: Expression,
    magnitude: u64,
}

struct ConstantEdge {
    phi: NodeId,
    predecessor: BlockId,
    index: usize,
    source: NodeId,
    bits: u64,
}

pub(super) fn lower(
    graph: &mut Graph,
    layout: &[BlockId],
    loop_headers: &mut [LoopHeader],
    osr: Option<BlockId>,
) {
    let mut candidates = SmallVec::<[(BlockId, NodeId); 4]>::new();
    for &block in layout {
        for &node in &graph.block(block).body {
            let data = graph.node(node);
            if data.kind == Kind::TruncateFloat64ToInt32
                && integer_operation(&graph.node(data.inputs[0]).kind).is_some()
            {
                candidates.push((block, node));
            }
        }
    }
    let mut lowered = false;
    for (block, node) in candidates {
        let mut checks = Vec::new();
        let Some(proof) = prove(
            graph,
            graph.node(node).inputs[0],
            MAX_EXPRESSION_DEPTH,
            osr,
            &mut checks,
        ) else {
            continue;
        };
        let Expression::Operation(kind, operands) = proof.expression else {
            continue;
        };
        for check in checks {
            install_edge_check(graph, check);
        }
        let mut inserted = SmallVec::<[NodeId; 4]>::new();
        graph.position = graph.node(node).pc;
        graph.origin = graph.node(node).origin;
        let inputs = operands.map(|operand| emit(graph, operand, block, &mut inserted));
        let data = graph.node_mut(node);
        data.kind = kind;
        data.inputs = inputs.into_iter().collect();
        if !inserted.is_empty() {
            let body = &mut graph.block_mut(block).body;
            let position = body
                .iter()
                .position(|&value| value == node)
                .expect("placed conversion");
            body.splice(position..position, inserted);
        }
        lowered = true;
    }
    if lowered {
        super::builder::remove_trivial_phis(graph, layout, loop_headers);
        super::dead_values::remove(graph, layout);
    }
}

fn prove(
    graph: &Graph,
    node: NodeId,
    depth: u8,
    osr: Option<BlockId>,
    checks: &mut Vec<ConstantEdge>,
) -> Option<Proof> {
    let data = graph.node(node);
    let literal = |bits: u64| {
        let value = otter_vm::NumberValue::from_f64(f64::from_bits(bits)).as_exact_i32()?;
        Some(Proof {
            expression: Expression::Constant(value),
            magnitude: u64::from(value.unsigned_abs()),
        })
    };
    match data.kind {
        Kind::Int32ToFloat64 => Some(Proof {
            expression: Expression::Word(data.inputs[0]),
            magnitude: 1 << 31,
        }),
        // Phi untagging inserts boxes for remaining tagged uses. A
        // numeric read of this exact box is the same lossless widening
        // as Int32ToFloat64. Do not bypass an arbitrary tagged input.
        Kind::CheckedTaggedToFloat64 => {
            let boxed = graph.node(data.inputs[0]);
            (boxed.kind == Kind::Int32ToTagged).then(|| Proof {
                expression: Expression::Word(boxed.inputs[0]),
                magnitude: 1 << 31,
            })
        }
        Kind::ConstFloat64(bits) => literal(bits),
        Kind::Phi if data.repr == Repr::Float64 => {
            literal(invariant_phi(graph, node, osr, checks)?)
        }
        _ if depth != 0 => {
            let operation = integer_operation(&data.kind)?;
            let left = prove(graph, data.inputs[0], depth - 1, osr, checks)?;
            let right = prove(graph, data.inputs[1], depth - 1, osr, checks)?;
            let magnitude = if operation == Kind::Int32MulWrapping {
                left.magnitude.checked_mul(right.magnitude)?
            } else {
                left.magnitude.checked_add(right.magnitude)?
            };
            (magnitude <= MAX_EXACT_INTEGER).then_some(Proof {
                expression: Expression::Operation(
                    operation,
                    Box::new([left.expression, right.expression]),
                ),
                magnitude,
            })
        }
        _ => None,
    }
}

fn integer_operation(operation: &Kind) -> Option<Kind> {
    match operation {
        Kind::Float64Add => Some(Kind::Int32AddWrapping),
        Kind::Float64Sub => Some(Kind::Int32SubWrapping),
        Kind::Float64Mul => Some(Kind::Int32MulWrapping),
        _ => None,
    }
}

fn invariant_phi(
    graph: &Graph,
    phi: NodeId,
    osr: Option<BlockId>,
    checks: &mut Vec<ConstantEdge>,
) -> Option<u64> {
    let data = graph.node(phi);
    let block = data.block?;
    let bits = data
        .inputs
        .iter()
        .find_map(|&input| match graph.node(input).kind {
            Kind::ConstFloat64(bits) => Some(bits),
            _ => None,
        })?;
    for (index, (&input, &predecessor)) in data
        .inputs
        .iter()
        .zip(&graph.block(block).predecessors)
        .enumerate()
    {
        if input == phi || graph.node(input).kind == Kind::ConstFloat64(bits) {
            continue;
        }
        let entry = osr?;
        let source = graph.node(input);
        if entry != predecessor
            || source.block != Some(predecessor)
            || source.kind != Kind::CheckedTaggedToFloat64
            || source.eager.is_none()
            || !matches!(graph.node(source.inputs[0]).kind, Kind::InitialRegister(_))
        {
            return None;
        }
        if !checks
            .iter()
            .any(|check| check.phi == phi && check.index == index)
        {
            checks.push(ConstantEdge {
                phi,
                predecessor,
                index,
                source: input,
                bits,
            });
        }
    }
    Some(bits)
}

fn install_edge_check(graph: &mut Graph, check: ConstantEdge) {
    let (pc, origin, state) = {
        let source = graph.node(check.source);
        (source.pc, source.origin, source.eager)
    };
    graph.position = pc;
    graph.origin = origin;
    let guard = graph.add_node(
        Kind::CheckFloat64Bits(check.bits),
        &[check.source],
        Repr::None,
    );
    let data = graph.node_mut(guard);
    data.block = Some(check.predecessor);
    data.eager = state;
    graph.block_mut(check.predecessor).body.push(guard);
    let constant = graph.constant(Kind::ConstFloat64(check.bits));
    graph.node_mut(check.phi).inputs[check.index] = constant;
}

fn emit(
    graph: &mut Graph,
    expression: Expression,
    block: BlockId,
    inserted: &mut SmallVec<[NodeId; 4]>,
) -> NodeId {
    match expression {
        Expression::Word(node) => node,
        Expression::Constant(value) => graph.constant(Kind::ConstInt32(value)),
        Expression::Operation(kind, operands) => {
            let inputs = operands.map(|operand| emit(graph, operand, block, inserted));
            let node = graph.add_node(kind, &inputs, Repr::Int32);
            graph.node_mut(node).block = Some(block);
            inserted.push(node);
            node
        }
    }
}
