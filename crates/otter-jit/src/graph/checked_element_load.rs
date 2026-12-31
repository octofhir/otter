//! Fuse an exact Int32 use with the computed own-element read.
//!
//! # Contents
//! - Recognize keyed loads with exact Int32 or Number-to-Int32 users.
//! - Preserve the load's source state and the original Number in later states.
//! - Read unsigned 32-bit words directly when every observer truncates them.
//! - Attach loop-entry dense layout facts to a guarded own-element read.
//!
//! # Invariants
//! A successful machine read is an own data property of a supported receiver
//! and yields the exact Int32 Number. Every other case exits before Get, so
//! prototype and proxy effects execute only through the original operation.
//! The tagged form in a frame state is reconstructed from the raw Int32.
//! A Uint32 bit-pattern read retains the original address and memory ordering.
//! An exact Number consumer or reconstruction reference keeps unsigned widening.
//! Loop classification requires invariant array layout and the complete
//! unit-stride index range. An unsupported layout uses the full read.

use rustc_hash::FxHashMap;
use std::sync::Arc;

use otter_vm::{JitCompileSnapshot, native_abi::ExitReason};

use super::ir::{BlockId, Graph, Kind, NodeId, Repr};
use super::metadata::source_view;

/// Classify the source array in a loop preheader. The caller has established
/// that the array's layout cannot change and that this read advances from
/// `first` by one for each of the loop's `trips`.
pub(super) fn classify_dense_read(
    graph: &mut Graph,
    entry: BlockId,
    read: NodeId,
    first: NodeId,
    trips: NodeId,
) {
    let data = graph.node(read);
    let source = data.inputs[0];
    let position = (graph.position, graph.origin);
    (graph.position, graph.origin) = (data.pc, data.origin);
    let mode = graph.add_node(
        Kind::DenseInt32ReadMode,
        &[source, first, trips],
        Repr::Int32,
    );
    graph.node_mut(mode).block = Some(entry);
    graph.block_mut(entry).body.push(mode);
    graph.node_mut(read).inputs.push(mode);
    (graph.position, graph.origin) = position;
}

pub(super) fn fuse(
    graph: &mut Graph,
    layout: &[BlockId],
    view: &JitCompileSnapshot,
    inlined: &[Arc<JitCompileSnapshot>],
) -> bool {
    let mut uses = FxHashMap::<NodeId, Vec<NodeId>>::default();
    for &block in layout {
        let block = graph.block(block);
        for &node in block.phis.iter().chain(&block.body).chain(&block.control) {
            for &input in &graph.node(node).inputs {
                if matches!(
                    graph.node(input).kind,
                    Kind::LoadElementUint32ToFloat64
                        | Kind::LoadKeyedCached { .. }
                        | Kind::LoadPresentElement { exact_int32: false }
                        | Kind::CheckedTaggedToFloat64
                ) {
                    uses.entry(input).or_default().push(node);
                }
            }
        }
    }

    let mut replacements = FxHashMap::default();
    let mut counts = None;
    for &block in layout {
        let loads = graph.block(block).body.clone();
        for load in loads {
            let Some(users) = uses.get(&load) else {
                continue;
            };
            if graph.node(load).kind == Kind::LoadElementUint32ToFloat64 {
                // Signed and unsigned element reads produce the same 32 bits.
                // Frame states also count as observers of the exact JS Number.
                if users
                    .iter()
                    .all(|&id| graph.node(id).kind == Kind::TruncateFloat64ToInt32)
                    && users.len() < usize::from(u8::MAX)
                    && usize::from(
                        counts.get_or_insert_with(|| super::dead_values::use_counts(graph))
                            [load.0 as usize],
                    ) == users.len()
                {
                    let data = graph.node_mut(load);
                    data.kind = Kind::LoadElement(otter_vm::jit::JitElementRepr::Int32);
                    data.repr = Repr::Int32;
                    replacements.extend(users.iter().map(|&id| (id, load)));
                }
                continue;
            }
            let mut conversions = smallvec::SmallVec::<[NodeId; 4]>::new();
            if !users.iter().all(|&node| {
                let data = graph.node(node);
                if data.block != Some(block) {
                    return false;
                }
                match data.kind {
                    Kind::CheckedNumberToInt32 => conversions.push(node),
                    Kind::CheckedTaggedToFloat64 => {
                        let Some(truncations) = uses.get(&node) else {
                            return false;
                        };
                        if truncations.iter().any(|&truncation| {
                            let data = graph.node(truncation);
                            data.block != Some(block) || data.kind != Kind::TruncateFloat64ToInt32
                        }) {
                            return false;
                        }
                        conversions.push(node);
                        conversions.extend(truncations.iter().copied());
                    }
                    _ => return false,
                }
                true
            }) {
                continue;
            }
            let data = graph.node(load);
            let view = source_view(view, inlined, graph, load);
            let Some(instruction) = view.instructions.get(data.pc as usize) else {
                continue;
            };
            if view
                .out_of_bounds_element_sites
                .contains(&instruction.byte_pc)
                || view
                    .optimized_exit_reasons
                    .get(&data.pc)
                    .is_some_and(|reasons| reasons.contains(&ExitReason::TypeMismatch))
            {
                continue;
            }
            let key = data.inputs[1];
            let present = matches!(data.kind, Kind::LoadPresentElement { .. });
            let key_data = graph.node(key);
            let key = if key_data.kind == Kind::Int32ToTagged {
                key_data.inputs[0]
            } else if key_data.repr == Repr::Int32 {
                key
            } else {
                continue;
            };
            let data = graph.node_mut(load);
            data.kind = if present {
                Kind::LoadPresentElement { exact_int32: true }
            } else {
                Kind::LoadOwnInt32Element
            };
            data.inputs[1] = key;
            data.repr = Repr::Int32;
            for check in conversions {
                replacements.insert(check, load);
            }
        }
    }
    if replacements.is_empty() {
        return false;
    }
    let rewrite = |input: &mut NodeId| {
        if let Some(&value) = replacements.get(input) {
            *input = value;
        }
    };
    for node in &mut graph.nodes {
        for input in &mut node.inputs {
            rewrite(input);
        }
    }
    for state in &mut graph.frame_states {
        state.for_each_value_mut(rewrite);
    }
    for &block in layout {
        graph
            .block_mut(block)
            .body
            .retain(|node| !replacements.contains_key(node));
    }
    super::dead_values::remove(graph, layout);
    true
}
