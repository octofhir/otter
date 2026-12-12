//! Graph string proofs shared by both target encoders.
//!
//! # Contents
//! - The successful result type of string-producing nodes.
//! - Scalar content of an immutable source literal and concat-cache admission.
//! - String type propagation through merged SSA values.
//! - One character projection shared by strict comparisons to literals or
//!   the result of a UTF-16 indexed read.
//! - Reuse of immutable String type proofs at later character reads.
//!
//! # Invariants
//! The literal belongs to its producer's source body, including when the
//! comparison and the producer belong to different inlined bodies.

use super::ir::{BlockId, Condition, Graph, Kind, NodeId, Repr};
use otter_vm::jit::{JitCompileSnapshot, JitShortStringLiteral};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::sync::Arc;

/// How an encoder obtains the length of a short string comparison operand.
pub(super) enum LiteralLength {
    Read,
    Register(u8),
    Proved,
}

/// A producer whose successful result is a string.
pub(super) fn produces_string(kind: &Kind) -> bool {
    match *kind {
        Kind::LoadLiteral {
            is_string: true, ..
        }
        | Kind::StringFromCharCode
        | Kind::StringFromLatin1Packet(_)
        | Kind::TypeOfName
        | Kind::NumberToString
        | Kind::AppendArrayCharCodes => true,
        Kind::PrimitiveAdd { input_strings } => input_strings[0] || input_strings[1],
        _ => false,
    }
}

/// A loop-carried or previously concatenated prefix can amortize a short
/// tail. The encoders check the actual representation and width of its
/// computed suffix before touching the tail.
pub(super) fn buffer_short_suffix(graph: &Graph, concat: NodeId) -> bool {
    let [prefix, suffix, ..] = graph.node(concat).inputs[..] else {
        return false;
    };
    matches!(
        graph.node(prefix).kind,
        Kind::Phi | Kind::PrimitiveAdd { .. }
    ) && matches!(
        graph.node(suffix).kind,
        Kind::LoadPresentElement { .. } | Kind::LoadKeyedCached { .. } | Kind::PrimitiveAdd { .. }
    )
}

pub(super) fn short_literal(
    kind: &Kind,
    source: &JitCompileSnapshot,
) -> Option<JitShortStringLiteral> {
    let Kind::LoadLiteral {
        byte_pc,
        is_string: true,
    } = *kind
    else {
        return None;
    };
    source.literal_cells.get(&byte_pc)?.short_string
}

/// Use the compile-owned character without reading or comparing its heap
/// string on the ordered fast path. Index identifies the literal operand.
pub(super) fn ordered_unit_literal<'a>(
    graph: &Graph,
    node: NodeId,
    source: impl Fn(NodeId) -> &'a JitCompileSnapshot,
) -> Option<(usize, u8)> {
    graph
        .node(node)
        .inputs
        .iter()
        .enumerate()
        .find_map(|(index, &input)| {
            let [unit] = *short_literal(&graph.node(input).kind, source(input))?.as_bytes() else {
                return None;
            };
            Some((index, unit))
        })
}

/// Compare exact single units as integers. When only one side is known to
/// be a unit, the other may yield -1, which cannot equal a UTF-16 unit.
/// Never compare two sentinels. The dominator pass can share projections.
pub(super) fn lower_unit_comparisons(
    graph: &mut Graph,
    layout: &[BlockId],
    view: &JitCompileSnapshot,
    inlined: &[Arc<JitCompileSnapshot>],
) {
    #[derive(Clone, Copy)]
    enum Unit {
        Literal(u8),
        Read(NodeId),
    }
    let mut uses = rustc_hash::FxHashMap::<NodeId, u32>::default();
    let mut comparisons = rustc_hash::FxHashMap::default();
    for &block in layout {
        for &node in &graph.block(block).body {
            let original = graph.node(node);
            let Kind::StrictEqual { negate, .. } = original.kind else {
                continue;
            };
            let exact = [0, 1].into_iter().find_map(|index| {
                let unit = exact_unit(graph, original.inputs[index])?;
                Some((original.inputs[1 - index], unit))
            });
            let unit_literal = [0, 1].into_iter().find_map(|index| {
                let literal = graph.node(original.inputs[index]);
                let source = if literal.origin == 0 {
                    view
                } else {
                    inlined.get(usize::from(literal.origin) - 1)?.as_ref()
                };
                let [unit] = *short_literal(&literal.kind, source)?.as_bytes() else {
                    return None;
                };
                Some((original.inputs[1 - index], unit))
            });
            if let Some((operand, unit)) = unit_literal {
                *uses.entry(operand).or_default() += 1;
                comparisons.insert(node, (operand, Unit::Literal(unit), negate));
            } else if let Some((operand, unit)) = exact
                && graph.node(operand).repr == Repr::Tagged
            {
                comparisons.insert(node, (operand, Unit::Read(unit), negate));
            }
        }
    }
    let saved = (graph.position, graph.origin);
    for &block in layout {
        let mut body = Vec::new();
        for node in graph.block(block).body.clone() {
            if let Some(&(operand, unit, negate)) = comparisons.get(&node)
                && (matches!(unit, Unit::Read(_))
                    || uses[&operand] > 1
                    || exact_unit(graph, operand).is_some())
            {
                let character = if let Some(unit) = exact_unit(graph, operand) {
                    unit
                } else {
                    graph.position = graph.node(node).pc;
                    graph.origin = graph.node(node).origin;
                    let character =
                        graph.add_node(Kind::StringUnitOrSentinel, &[operand], Repr::Int32);
                    graph.node_mut(character).block = Some(block);
                    body.push(character);
                    character
                };
                let unit = match unit {
                    Unit::Literal(byte) => graph.constant(Kind::ConstInt32(i32::from(byte))),
                    Unit::Read(read) => read,
                };
                let compared = graph.node_mut(node);
                compared.kind = Kind::Int32Compare(if negate {
                    Condition::NotEqual
                } else {
                    Condition::Equal
                });
                compared.inputs = [character, unit].into_iter().collect();
            }
            body.push(node);
        }
        graph.block_mut(block).body = body;
    }
    (graph.position, graph.origin) = saved;
}

/// Keep an immutable short literal in the operation's source metadata so
/// the hot comparison reads only the candidate value.
pub(super) fn lower_short_equality(
    graph: &mut Graph,
    layout: &[BlockId],
    view: &JitCompileSnapshot,
    inlined: &[Arc<JitCompileSnapshot>],
) {
    let mut candidates = rustc_hash::FxHashMap::default();
    let mut counts = rustc_hash::FxHashMap::<NodeId, u32>::default();
    for &block in layout {
        for node in graph.block(block).body.clone() {
            let data = graph.node(node);
            let Kind::StrictEqual { negate, .. } = data.kind else {
                continue;
            };
            let literal = [0, 1].into_iter().find_map(|index| {
                let literal = data.inputs[index];
                let definition = graph.node(literal);
                let source = super::metadata::source_view(view, inlined, graph, literal);
                short_literal(&definition.kind, source)?;
                Some((literal, data.inputs[1 - index]))
            });
            if let Some((literal, value)) = literal {
                if graph.node(value).kind == Kind::TypeOfName {
                    let source = super::metadata::source_view(view, inlined, graph, literal);
                    let text =
                        short_literal(&graph.node(literal).kind, source).expect("matched literal");
                    let kind = std::str::from_utf8(text.as_bytes())
                        .ok()
                        .and_then(otter_bytecode::TypeOfKind::from_name);
                    let code = graph.node(value).inputs[0];
                    if let Some(kind) = kind {
                        let constant = graph.constant(Kind::ConstInt32(kind as i32));
                        let compared = graph.node_mut(node);
                        compared.kind = Kind::Int32Compare(if negate {
                            Condition::NotEqual
                        } else {
                            Condition::Equal
                        });
                        compared.inputs = [code, constant].into_iter().collect();
                    }
                    continue;
                }
                candidates.insert(node, (literal, value, negate));
                *counts.entry(value).or_default() += 1;
            }
        }
    }
    let saved = (graph.position, graph.origin);
    for &block in layout {
        let mut body = Vec::new();
        for node in graph.block(block).body.clone() {
            if let Some(&(literal, value, negate)) = candidates.get(&node) {
                let value_is_string = produces_string(&graph.node(value).kind);
                let length = if counts[&value] > 1 {
                    let source = graph.node(node);
                    (graph.position, graph.origin) = (source.pc, source.origin);
                    let length =
                        graph.add_node(Kind::StringLengthOrSentinel, &[value], Repr::Int32);
                    graph.node_mut(length).block = Some(block);
                    body.push(length);
                    Some(length)
                } else {
                    None
                };
                let data = graph.node_mut(node);
                data.kind = Kind::StringEqualsLiteral {
                    literal,
                    negate,
                    value_is_string,
                    length_proved: false,
                };
                data.inputs = std::iter::once(value).chain(length).collect();
            }
            body.push(node);
        }
        graph.block_mut(block).body = body;
    }
    (graph.position, graph.origin) = saved;
}

/// The represented string has exactly the code unit already read from a
/// JS string. Its Latin-1 boxing may leave before the comparison; the read
/// itself has already proved this is a UTF-16 code unit.
pub(super) fn exact_unit(graph: &Graph, value: NodeId) -> Option<NodeId> {
    let producer = graph.node(value);
    if producer.kind != Kind::StringFromCharCode {
        return None;
    }
    let unit = producer.inputs[0];
    graph.is_utf16_unit(unit).then_some(unit)
}

/// Width of a successful single-unit or packed Latin-1 producer. A merged
/// value keeps this fact only when every incoming producer has the same width.
pub(super) fn fixed_latin1_width(graph: &Graph, value: NodeId) -> u8 {
    let width = |value| match graph.node(value).kind {
        Kind::StringFromCharCode => 1,
        Kind::StringFromLatin1Packet(count) => count,
        _ => 0,
    };
    let data = graph.node(value);
    if data.kind == Kind::Phi
        && let Some((&first, rest)) = data.inputs.split_first()
    {
        let count = width(first);
        if rest.iter().all(|&input| width(input) == count) {
            return count;
        }
    }
    width(value)
}

/// Literal and decimal-cache operands are likely to repeat their identity.
/// Proof of a String type alone does not predict reuse in an append loop.
pub(super) fn cacheable_concat(graph: &Graph, node: NodeId) -> bool {
    graph.node(node).inputs.iter().any(|&input| {
        matches!(
            graph.node(input).kind,
            Kind::LoadLiteral {
                is_string: true,
                ..
            } | Kind::NumberToString
        )
    })
}

/// Remove a String check when every input to its merged value is already a
/// String. A loop's first iteration needs the same proof as its back edges.
pub(super) fn remove_proved_checks(graph: &mut Graph, layout: &[BlockId]) {
    let strings = proved_string_values(graph, layout);
    for &block in layout {
        let body: Vec<_> = graph
            .block(block)
            .body
            .iter()
            .copied()
            .filter(|&node| {
                let data = graph.node(node);
                data.kind != Kind::CheckString || !strings[data.inputs[0].0 as usize]
            })
            .collect();
        graph.block_mut(block).body = body;
    }
}

fn proved_string_values(graph: &Graph, layout: &[BlockId]) -> Vec<bool> {
    let mut strings: Vec<bool> = graph
        .nodes
        .iter()
        .map(|node| produces_string(&node.kind))
        .collect();
    let phis: Vec<NodeId> = layout
        .iter()
        .flat_map(|&block| graph.block(block).phis.iter().copied())
        .collect();
    loop {
        let mut changed = false;
        for &phi in &phis {
            let index = phi.0 as usize;
            let inputs = &graph.node(phi).inputs;
            if !strings[index]
                && !inputs.is_empty()
                && inputs.iter().all(|input| strings[input.0 as usize])
            {
                strings[index] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    strings
}

/// String checks and successful primitive String property, length and
/// character reads establish an immutable type. Collection forwards the
/// tagged receiver, so it does not invalidate that proof.
pub(super) fn reuse_character_guards(graph: &mut Graph, layout: &[BlockId]) {
    let mut checks = FxHashMap::<NodeId, SmallVec<[(BlockId, usize); 2]>>::default();
    let mut reads = Vec::new();
    for &block in layout {
        for (position, &id) in graph.block(block).body.iter().enumerate() {
            let node = graph.node(id);
            if matches!(node.kind, Kind::StringCharCodeAt { .. }) {
                reads.push((id, block, position, node.inputs[0]));
            }
            if matches!(
                node.kind,
                Kind::CheckString
                    | Kind::LoadStringLength
                    | Kind::StringCharCodeAt { .. }
                    | Kind::LoadNamedProperty {
                        string_prototype_atom: Some(_),
                        ..
                    }
            ) {
                checks
                    .entry(node.inputs[0])
                    .or_default()
                    .push((block, position));
            }
        }
    }
    if reads.is_empty() {
        return;
    }
    let strings = proved_string_values(graph, layout);
    let dominators = super::dominators::Dominators::compute(graph, layout);
    for (node, block, position, receiver) in reads {
        let proper_proof = strings[receiver.0 as usize]
            || checks[&receiver].iter().any(|&(proof, at)| {
                if proof == block {
                    at < position
                } else {
                    dominators.dominates(proof, block)
                }
            });
        if let Kind::StringCharCodeAt { guard, .. } = &mut graph.node_mut(node).kind {
            *guard = if proper_proof {
                super::ir::StringIndexGuard::Bounds
            } else {
                super::ir::StringIndexGuard::TypeAndBounds
            };
        }
    }
}
