//! Select private dense Array mutations for the native encoders.
//!
//! # Contents
//! - Specialize fixed forward or equal-width replacements with Int32 values.
//! - Reuse a private packed array for the final, guarded slice result.
//!
//! # Invariants
//! Call evaluation and the callable guard precede the operation. The backend
//! must guard the active realm, species, indexed prototype, private capacity
//! and removed slots before any write. With canonical Int32 insertions, moving
//! the existing tagged edges owes a dirty interval but no new child barrier.
//!
//! # See also
//! - The ordinary committed splice remains the owner of every refused case.

use super::ir::{BlockId, BranchKind, Condition, Graph, Kind, NodeId, Repr};
use crate::intrinsic_calls::IntrinsicMethodForm;
use otter_vm::Value;
use rustc_hash::{FxHashMap, FxHashSet};

pub(super) fn slice_cell(source: &otter_vm::JitCompileSnapshot, byte_pc: u32) -> Option<u64> {
    use otter_vm::{IntrinsicCallKind, JitNativeCall};
    let JitNativeCall::Intrinsic(proof) = source.native_calls.get(&byte_pc)? else {
        return None;
    };
    (proof.kind == IntrinsicCallKind::ArraySlice
        && source.literal_allocations.realm_id == 0
        && proof.realm_id == 0
        && proof.identity_cell != 0)
        .then_some(proof.identity_cell)
}

pub(super) fn specialize(graph: &mut Graph, layout: &[BlockId]) {
    for &block in layout {
        for node in graph.block(block).body.clone() {
            let data = graph.node(node);
            let Kind::BuiltinMethod(IntrinsicMethodForm::ArraySpliceDiscard {
                argc: argc @ (4 | 5),
                ..
            }) = data.kind
            else {
                continue;
            };
            let Kind::ConstTagged(count) = graph.node(data.inputs[2]).kind else {
                continue;
            };
            let Some(delete) = Value::from_immediate_bits(count)
                .as_i32()
                .filter(|count| (1..=i32::from(argc - 2)).contains(count))
            else {
                continue;
            };
            if data.inputs[3..]
                .iter()
                .any(|&input| match graph.node(input).kind {
                    Kind::Int32ToTagged => false,
                    Kind::ConstTagged(bits) => Value::from_immediate_bits(bits).as_i32().is_none(),
                    _ => true,
                })
            {
                continue;
            }
            graph.node_mut(node).kind =
                Kind::BuiltinMethod(IntrinsicMethodForm::ArraySpliceDiscard {
                    argc,
                    inline_delete: Some(delete as u8),
                });
        }
    }
}

/// Reuse the packed destination on paths that allocated it locally. The
/// sibling path still calls the evaluated method for an OSR-borrowed Array.
pub(super) fn private_slices(
    graph: &mut Graph,
    layout: &mut Vec<BlockId>,
    view: &otter_vm::JitCompileSnapshot,
    inlined: &[std::sync::Arc<otter_vm::JitCompileSnapshot>],
) {
    let saved = (graph.position, graph.origin);
    for block in layout.clone() {
        let code = graph.block(block);
        let (Some(&call), Some(ret)) = (code.body.last(), code.control) else {
            continue;
        };
        if graph.node(ret).kind != Kind::Return || graph.node(ret).inputs.as_slice() != [call] {
            continue;
        }
        let data = graph.node(call);
        if !matches!(
            data.kind,
            Kind::CallJs {
                receiver: true,
                construct: false,
                tail: false,
                ..
            }
        ) {
            continue;
        }
        let [callee, array, start] = data.inputs[..] else {
            continue;
        };
        if !matches!(graph.node(callee).kind, Kind::LoadNamedProperty { .. })
            || graph.node(callee).inputs.as_slice() != [array]
        {
            continue;
        }
        let source = super::metadata::source_view(view, inlined, graph, call);
        let Some(instruction) = source.instructions.get(data.pc as usize) else {
            continue;
        };
        let byte_pc = instruction.byte_pc;
        if slice_cell(source, byte_pc).is_none() {
            continue;
        }
        let Some(aliases) = slice_sources(graph, array) else {
            continue;
        };
        let mut packed = false;
        let escapes = layout.iter().any(|&block| {
            let code = graph.block(block);
            code.phis
                .iter()
                .chain(&code.body)
                .chain(&code.control)
                .any(|&user| {
                    if [callee, call].contains(&user) || aliases.contains(&user) {
                        return false;
                    }
                    let use_node = graph.node(user);
                    if !use_node.inputs.iter().any(|value| aliases.contains(value)) {
                        return false;
                    }
                    if matches!(
                        use_node.kind,
                        Kind::StorePackedAppend | Kind::CheckPackedAppendEntry
                    ) && aliases.contains(&use_node.inputs[0])
                        && !use_node.inputs[1..]
                            .iter()
                            .any(|value| aliases.contains(value))
                    {
                        packed |= matches!(use_node.kind, Kind::StorePackedAppend);
                        return false;
                    }
                    true
                })
        });
        if escapes || !packed {
            continue;
        }
        (graph.position, graph.origin) = (data.pc, data.origin);

        let ownership = if aliases
            .iter()
            .any(|&value| matches!(graph.node(value).kind, Kind::InitialRegister(_)))
        {
            slice_ownership(graph, &aliases, array)
        } else {
            graph.constant(Kind::ConstInt32(1))
        };
        let refused = graph.constant(Kind::ConstInt32(0));
        let fast = graph.new_block();
        let slow = graph.new_block();
        for successor in [fast, slow] {
            graph.block_mut(successor).predecessors.push(block);
        }
        let fit = graph.add_node(
            Kind::CanReuseArraySlice(byte_pc),
            &[array, start, ownership, callee],
            Repr::Int32,
        );
        graph.node_mut(fit).block = Some(block);
        let branch = graph.add_node(
            Kind::Branch {
                kind: BranchKind::Int32(Condition::NotEqual),
                if_true: fast,
                if_false: slow,
            },
            &[fit, refused],
            Repr::None,
        );
        graph.node_mut(branch).block = Some(block);
        graph.block_mut(block).body.pop();
        graph.block_mut(block).body.push(fit);
        graph.block_mut(block).control = Some(branch);

        graph.node_mut(call).block = Some(slow);
        graph.node_mut(ret).block = Some(slow);
        graph.block_mut(slow).body.push(call);
        graph.block_mut(slow).control = Some(ret);

        let reused = graph.add_node(Kind::PrivateArraySlice, &[array, start], Repr::Tagged);
        graph.node_mut(reused).block = Some(fast);
        graph.block_mut(fast).body.push(reused);
        let original_return = graph.node(ret);
        (graph.position, graph.origin) = (original_return.pc, original_return.origin);
        let return_reused = graph.add_node(Kind::Return, &[reused], Repr::None);
        graph.node_mut(return_reused).block = Some(fast);
        graph.block_mut(fast).control = Some(return_reused);
        let position = layout
            .iter()
            .position(|&item| item == block)
            .expect("laid-out slice");
        layout.splice(position + 1..position + 1, [fast, slow]);
    }
    (graph.position, graph.origin) = saved;
}

/// The tracked aliases only merge a new local allocation and
/// interpreter-supplied registers. The latter never provide ownership.
fn slice_sources(graph: &Graph, array: NodeId) -> Option<FxHashSet<NodeId>> {
    let mut aliases = FxHashSet::default();
    let mut fresh = false;
    let mut open = vec![array];
    while let Some(value) = open.pop() {
        if !aliases.insert(value) {
            continue;
        }
        let data = graph.node(value);
        match data.kind {
            Kind::NewArrayEmpty => fresh = true,
            Kind::InitialRegister(_) => {}
            Kind::Phi if !data.inputs.is_empty() => open.extend(data.inputs.iter().copied()),
            _ => return None,
        }
    }
    fresh.then_some(aliases)
}

/// Carry the bit with the original SSA value. Make all phis first so a
/// loop-carried copy still holds its previous bit.
fn slice_ownership(graph: &mut Graph, aliases: &FxHashSet<NodeId>, array: NodeId) -> NodeId {
    let fresh = graph.constant(Kind::ConstInt32(1));
    let borrowed = graph.constant(Kind::ConstInt32(0));
    let mut values = FxHashMap::default();
    let mut ordered = aliases.iter().copied().collect::<Vec<_>>();
    ordered.sort_unstable();
    for value in ordered.iter().copied() {
        let data = graph.node(value);
        let proof = match data.kind {
            Kind::NewArrayEmpty => fresh,
            Kind::InitialRegister(_) => borrowed,
            Kind::Phi => {
                let block = data.block.expect("located slice phi");
                let proof = graph.add_node(Kind::Phi, &[], Repr::Int32);
                graph.node_mut(proof).block = Some(block);
                graph.block_mut(block).phis.push(proof);
                proof
            }
            _ => unreachable!("selected slice source"),
        };
        values.insert(value, proof);
    }
    for value in ordered {
        let data = graph.node(value);
        if data.kind == Kind::Phi {
            let inputs = data.inputs.iter().map(|input| values[input]).collect();
            graph.node_mut(values[&value]).inputs = inputs;
        }
    }
    values[&array]
}
