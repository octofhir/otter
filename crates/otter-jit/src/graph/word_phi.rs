//! Keep low words of loop-carried unsigned Numbers in integer registers.
//!
//! # Contents
//! - Promote a repeated ToInt32 of a Float64 loop phi to a parallel phi.
//! - Convert a dynamic entry value once, including on the OSR edge.
//!
//! # Invariants
//! - Each backedge already carries the exact word through a signed widening
//!   or an unsigned shift by zero. No truncation moves into the latch.
//! - The original Float64 phi keeps every exact use and deopt frame. Only
//!   the result of a nonthrowing truncation gets a new definition site.
//! - An entry conversion is placed only on a dedicated incoming jump.
//!
//! # See also
//! - [`super::fold`] eliminates direct widen/truncate pairs.

use super::ir::{BlockId, Graph, Kind, NodeId, Repr};
use smallvec::SmallVec;

fn word(graph: &Graph, id: NodeId) -> Option<NodeId> {
    let node = graph.node(id);
    match node.kind {
        Kind::Int32ToFloat64 => Some(node.inputs[0]),
        Kind::Uint32ShiftRightToFloat64
            if matches!(
                graph.node(node.inputs[1]).kind, Kind::ConstInt32(n) if n & 31 == 0
            ) =>
        {
            Some(node.inputs[0])
        }
        _ => None,
    }
}

pub(super) fn carry(graph: &mut Graph, layout: &[BlockId]) {
    if !graph
        .nodes
        .iter()
        .any(|node| node.kind == Kind::Uint32ShiftRightToFloat64)
    {
        return;
    }
    for &block in layout {
        let mut body = std::mem::take(&mut graph.block_mut(block).body);
        body.retain(|&id| {
            let node = graph.node(id);
            if node.kind != Kind::TruncateFloat64ToInt32 {
                return true;
            }
            let source = graph.node(node.inputs[0]);
            if source.kind != Kind::Phi || source.repr != Repr::Float64 {
                return true;
            }
            let Some(header) = source.block else {
                return true;
            };
            let in_latch = graph
                .block(block)
                .control
                .is_some_and(|id| graph.node(id).kind == Kind::JumpLoop(header));
            if !graph.block(header).is_loop || !(block == header || in_latch) {
                return true;
            }
            let mut edges = SmallVec::<[(BlockId, NodeId); 4]>::new();
            let mut backedge = false;
            for (&pred, &input) in graph.block(header).predecessors.iter().zip(&source.inputs) {
                let Some(control) = graph.block(pred).control else {
                    return true;
                };
                match graph.node(control).kind {
                    Kind::JumpLoop(target) if target == header && word(graph, input).is_some() => {
                        backedge = true
                    }
                    Kind::Jump(target) if target == header && pred != block => {}
                    _ => return true,
                }
                edges.push((pred, input));
            }
            if !backedge || edges.len() != source.inputs.len() {
                return true;
            }
            let mut inputs = SmallVec::<[NodeId; 3]>::new();
            for (pred, input) in edges {
                let value = if let Some(word) = word(graph, input) {
                    word
                } else if let Kind::ConstFloat64(bits) = graph.node(input).kind {
                    graph.constant(Kind::ConstInt32(otter_vm::number::to_int32(
                        otter_vm::NumberValue::Double(f64::from_bits(bits)),
                    )))
                } else {
                    let control = graph.block(pred).control.expect("incoming jump");
                    let (pc, origin) = (graph.node(control).pc, graph.node(control).origin);
                    let entry = graph.add_node(Kind::TruncateFloat64ToInt32, &[input], Repr::Int32);
                    let data = graph.node_mut(entry);
                    (data.block, data.pc, data.origin) = (Some(pred), pc, origin);
                    graph.block_mut(pred).body.push(entry);
                    entry
                };
                inputs.push(value);
            }
            let data = graph.node_mut(id);
            data.kind = Kind::Phi;
            data.block = Some(header);
            data.inputs = inputs;
            graph.block_mut(header).phis.push(id);
            false
        });
        graph.block_mut(block).body = body;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_osr_values_are_truncated_once_but_a_nonzero_shift_stays_in_place() {
        for shift in [0, 32, 1] {
            let mut g = Graph::default();
            let [osr, entry, header, latch] = std::array::from_fn(|_| g.new_block());
            g.block_mut(header).is_loop = true;
            g.block_mut(header).predecessors = vec![osr, entry, latch];
            for block in [osr, entry, latch] {
                let kind = if block == latch {
                    Kind::JumpLoop(header)
                } else {
                    Kind::Jump(header)
                };
                let control = g.add_node(kind, &[], Repr::None);
                g.block_mut(block).control = Some(control);
            }
            let initial = g.add_node(Kind::InitialRegister(0), &[], Repr::Float64);
            g.block_mut(osr).body.push(initial);
            let first = g.constant(Kind::ConstFloat64(4294967295f64.to_bits()));
            let scale = g.constant(Kind::ConstInt32(shift));
            let x = g.add_node(Kind::InitialRegister(1), &[], Repr::Int32);
            let wide = g.add_node(Kind::Uint32ShiftRightToFloat64, &[x, scale], Repr::Float64);
            let phi = g.add_node(Kind::Phi, &[initial, first, wide], Repr::Float64);
            g.node_mut(phi).block = Some(header);
            g.block_mut(header).phis.push(phi);
            let low = g.add_node(Kind::TruncateFloat64ToInt32, &[phi], Repr::Int32);
            g.node_mut(low).block = Some(latch);
            g.block_mut(latch).body.extend([low, wide]);
            carry(&mut g, &[osr, entry, header, latch]);
            assert_eq!(g.node(phi).inputs[..], [initial, first, wide]);
            if shift == 1 {
                assert_eq!(g.block(latch).body, [low, wide]);
                assert_eq!(g.block(osr).body, [initial]);
            } else {
                assert_eq!(g.block(header).phis, [phi, low]);
                assert_eq!(g.block(latch).body, [wide]);
                let inputs = &g.node(low).inputs;
                assert_eq!(g.node(inputs[0]).inputs[..], [initial]);
                assert_eq!(g.node(inputs[0]).block, Some(osr));
                assert_eq!(g.node(inputs[1]).kind, Kind::ConstInt32(-1));
                assert_eq!(inputs[2], x);
            }
        }
    }
}
