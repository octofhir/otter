//! Preserve a field's Int32 tag through a copy or a single-bit update.
//!
//! # Contents
//! - `preserve_tags` selects a full-word load for a direct copy and
//!   word-wide AND/OR for a single-bit update that immediately reboxes.
//!
//! # Invariants
//! - The load remains at its original guarded program point. Only a field
//!   already proved to contain a tagged Int32 may supply the whole word.
//! - Every unboxed intermediate must have just one consumer, including deopt
//!   states. Reboxing the unchanged payload is an identity. A bitwise update
//!   affects only a payload bit, and stores still publish complete words.
//! - Immediate store barriers are resolved before this pass. The exact
//!   physical word remains a tagged Int32 throughout the replacement.
//!
//! # See also
//! - `field_store_selection` resolves observation records before this pass.

use super::ir::{BlockId, Graph, Kind, NodeId, Repr};
use rustc_hash::FxHashMap;

fn field_bit(graph: &Graph, op: NodeId) -> Option<(NodeId, u8, bool)> {
    let operation = graph.node(op);
    let set = match operation.kind {
        Kind::Int32BitOr => true,
        Kind::Int32BitAnd => false,
        _ => return None,
    };
    let [a, b] = operation.inputs[..] else {
        return None;
    };
    let (field, mask) = match (&graph.node(a).kind, &graph.node(b).kind) {
        (Kind::LoadOwnField { .. }, Kind::ConstInt32(mask)) => (a, *mask),
        (Kind::ConstInt32(mask), Kind::LoadOwnField { .. }) => (b, *mask),
        _ => return None,
    };
    let mask = if set { mask as u32 } else { !mask as u32 };
    (graph.node(field).repr == Repr::Int32 && mask.is_power_of_two()).then_some((
        field,
        mask.trailing_zeros() as u8,
        set,
    ))
}

pub(super) fn preserve_tags(graph: &mut Graph, layout: &[BlockId]) {
    let mut counts = None;
    let mut changed = false;
    let mut direct = FxHashMap::default();
    for &block in layout {
        for index in 0..graph.block(block).body.len() {
            let boxed = graph.block(block).body[index];
            let data = graph.node(boxed);
            if data.kind != Kind::Int32ToTagged {
                continue;
            }
            let op = data.inputs[0];
            let input = graph.node(op);
            if matches!(input.kind, Kind::LoadOwnField { .. }) && input.repr == Repr::Int32 {
                let uses = counts.get_or_insert_with(|| super::dead_values::use_counts(graph));
                if uses[op.0 as usize] == 1 {
                    graph.node_mut(op).repr = Repr::Tagged;
                    direct.insert(boxed, op);
                    changed = true;
                }
                continue;
            }
            let Some((field, bit, set)) = field_bit(graph, op) else {
                continue;
            };
            let uses = counts.get_or_insert_with(|| super::dead_values::use_counts(graph));
            if uses[field.0 as usize] != 1 || uses[op.0 as usize] != 1 {
                continue;
            }
            graph.node_mut(field).repr = Repr::Tagged;
            let node = graph.node_mut(boxed);
            node.kind = Kind::TaggedInt32Bit { bit, set };
            node.inputs[0] = field;
            changed = true;
        }
    }
    if !direct.is_empty() {
        let rewrite = |input: &mut NodeId| {
            if let Some(&field) = direct.get(input) {
                *input = field;
            }
        };
        for node in &mut graph.nodes {
            node.inputs.iter_mut().for_each(rewrite);
        }
        for state in &mut graph.frame_states {
            state.for_each_value_mut(rewrite);
        }
    }
    if changed {
        super::dead_values::remove(graph, layout);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_copy_reads_the_original_int32_tag() {
        for shared in [false, true] {
            let mut graph = Graph::default();
            let block = graph.new_block();
            let receiver = graph.add_node(Kind::InitialRegister(0), &[], Repr::Tagged);
            let load = graph.add_node(
                Kind::LoadOwnField {
                    field: otter_vm::object::FieldLocation::inline(0),
                    atom: 1,
                },
                &[receiver],
                Repr::Int32,
            );
            let boxed = graph.add_node(Kind::Int32ToTagged, &[load], Repr::Tagged);
            let ret = graph.add_node(Kind::Return, &[boxed], Repr::None);
            graph.block_mut(block).body.extend([load, boxed]);
            graph.block_mut(block).control = Some(ret);
            if shared {
                let next = graph.add_node(Kind::Int32BitNot, &[load], Repr::Int32);
                graph.block_mut(block).body.push(next);
            }
            preserve_tags(&mut graph, &[block]);
            assert_eq!(
                graph.node(load).repr,
                if shared { Repr::Int32 } else { Repr::Tagged }
            );
            assert_eq!(
                graph.node(ret).inputs.as_slice(),
                [if shared { boxed } else { load }]
            );
        }
    }

    #[test]
    fn only_single_use_guarded_int32_loads_keep_their_tag() {
        for (operation, mask, extra_load_use, extra_result_use, expected) in [
            (Kind::Int32BitOr, i32::MIN, false, false, Some((31, true))),
            (Kind::Int32BitAnd, !4, false, false, Some((2, false))),
            (Kind::Int32BitAnd, !3, false, false, None),
            (Kind::Int32BitOr, 2, true, false, None),
            (Kind::Int32BitOr, 2, false, true, None),
        ] {
            let mut graph = Graph::default();
            let block = graph.new_block();
            let receiver = graph.add_node(Kind::InitialRegister(0), &[], Repr::Tagged);
            let load = graph.add_node(
                Kind::LoadOwnField {
                    field: otter_vm::object::FieldLocation::inline(0),
                    atom: 1,
                },
                &[receiver],
                Repr::Int32,
            );
            let mask = graph.constant(Kind::ConstInt32(mask));
            let op = graph.add_node(operation, &[mask, load], Repr::Int32);
            let boxed = graph.add_node(Kind::Int32ToTagged, &[op], Repr::Tagged);
            graph.block_mut(block).body.extend([load, op, boxed]);
            if extra_load_use || extra_result_use {
                let other = if extra_load_use { load } else { op };
                let extra = graph.add_node(Kind::Int32BitNot, &[other], Repr::Int32);
                graph.block_mut(block).body.push(extra);
            }
            let ret = graph.add_node(Kind::Return, &[boxed], Repr::None);
            graph.block_mut(block).control = Some(ret);
            preserve_tags(&mut graph, &[block]);
            if let Some((bit, set)) = expected {
                assert_eq!(graph.node(boxed).kind, Kind::TaggedInt32Bit { bit, set });
                assert_eq!(graph.node(boxed).inputs.as_slice(), [load]);
                assert_eq!(graph.node(load).repr, Repr::Tagged);
                assert!(!graph.block(block).body.contains(&op));
            } else {
                assert_eq!(graph.node(boxed).kind, Kind::Int32ToTagged);
                assert_eq!(graph.node(load).repr, Repr::Int32);
            }
        }
    }
}
