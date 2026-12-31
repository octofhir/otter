//! Final observation records for the numeric words generated stores publish.
//!
//! # Contents
//! - [`finalize`] refreshes existing store and literal records after Phi and
//!   conversion rewriting have chosen their actual stored representations.
//!
//! # Invariants
//! - Float64 boxing produces an encoded Double even for integral values.
//! - Int32 narrowing knowledge never changes an existing Tagged word's encoding.
//! - Only a producer's physical numeric representation replaces its old record;
//!   object and nullish bounds retain the builder's original path proof.
//! - The source snapshot remains the sole defining-field authority.
//! - An own store carries the builder's selected receiver shapes through
//!   representation selection. Site programs may describe unrelated shapes
//!   or transitions and cannot recover this selection.
//!
//! # See also
//! - [`super::builder_field_type`] selects path-dependent nonnumeric bounds.
//! - [`crate::field_store`] owns the selected observation record.

use std::sync::Arc;

use otter_vm::{JitCacheIrOp, JitCompileSnapshot};
use smallvec::SmallVec;

use super::ir::{BlockId, Graph, Kind, NodeId, Repr};
use crate::field_store::{FieldStoreOwner, StoreValueBound};

/// An exact bound on the actual stored Number word, without path knowledge.
fn numeric_word(graph: &Graph, value: NodeId) -> Option<StoreValueBound> {
    let data = graph.node(value);
    let integer = match data.kind {
        Kind::ConstTagged(bits) => {
            let value = otter_vm::Value::from_immediate_bits(bits);
            if !value.is_number() {
                return None;
            }
            value.as_i32().map(Some)
        }
        Kind::Int32ToTagged => Some(match graph.node(data.inputs[0]).kind {
            Kind::ConstInt32(value) => Some(value),
            _ => None,
        }),
        Kind::Float64ToTagged => None,
        _ if data.repr == Repr::Float64 => None,
        _ => return None,
    };
    Some(StoreValueBound {
        shapes: Default::default(),
        nullish: 0,
        int32: integer.is_some(),
        double: integer.is_none(),
        int32_constant: integer.flatten(),
    })
}

pub(crate) fn finalize(
    graph: &mut Graph,
    layout: &[BlockId],
    view: &JitCompileSnapshot,
    inline_views: &[Arc<JitCompileSnapshot>],
) {
    for &block in layout {
        for index in 0..graph.block(block).body.len() {
            let node = graph.block(block).body[index];
            let source = super::metadata::source_view(view, inline_views, graph, node);
            match &graph.node(node).kind {
                Kind::StoreOwnField {
                    field,
                    owners: existing,
                    ..
                }
                | Kind::StoreDoubleOwnField {
                    field,
                    owners: existing,
                    ..
                } => {
                    if existing.is_empty() {
                        continue;
                    }
                    let field = *field;
                    let bound = numeric_word(graph, graph.node(node).inputs[1]);
                    let (Kind::StoreOwnField { owners, .. }
                    | Kind::StoreDoubleOwnField { owners, .. }) = &mut graph.node_mut(node).kind
                    else {
                        unreachable!()
                    };
                    if let Some(bound) = bound {
                        for (shape, owner) in owners.iter_mut() {
                            let record = &source.field_types[&(*shape, field)];
                            *owner = FieldStoreOwner::select(record, Some(&bound));
                        }
                    }
                    if owners.iter().all(|(_, owner)| !owner.observes()) {
                        *owners = Box::default();
                    }
                }
                Kind::StoreNamedProperty {
                    byte_pc,
                    receiver,
                    proved,
                    ..
                } => {
                    let Some(bound) = numeric_word(graph, graph.node(node).inputs[1]) else {
                        continue;
                    };
                    let Some(programs) = super::feedback::store_node_programs(
                        source,
                        *byte_pc,
                        receiver.exact(),
                        *proved,
                    ) else {
                        continue;
                    };
                    let owners: Option<Box<[FieldStoreOwner]>> = programs
                        .iter()
                        .map(|program| {
                            let (object, field) = program.ops.iter().find_map(|op| match *op {
                                JitCacheIrOp::StoreField { object, field } => Some((object, field)),
                                _ => None,
                            })?;
                            let target = program.ops.iter().rev().find_map(|op| match *op {
                                JitCacheIrOp::PublishShape {
                                    object: guarded,
                                    shape,
                                }
                                | JitCacheIrOp::GuardShape {
                                    object: guarded,
                                    shape,
                                } if object == guarded => Some(shape),
                                _ => None,
                            })?;
                            Some(FieldStoreOwner::select(
                                source.field_types.get(&(target, field))?,
                                Some(&bound),
                            ))
                        })
                        .collect();
                    if let Some(owners) = owners
                        && let Kind::StoreNamedProperty { owners: target, .. } =
                            &mut graph.node_mut(node).kind
                    {
                        *target = owners;
                    }
                }
                Kind::NewObjectLiteral {
                    fields: Some(fields),
                } => {
                    let Some(plan) = source.literal_allocations.objects.get(&graph.node(node).pc)
                    else {
                        continue;
                    };
                    let updates: SmallVec<[(usize, FieldStoreOwner); 4]> = graph
                        .node(node)
                        .inputs
                        .iter()
                        .take(fields.len())
                        .enumerate()
                        .filter_map(|(index, &value)| {
                            let bound = numeric_word(graph, value)?;
                            let record = source.field_types.get(&(
                                plan.shape,
                                otter_vm::object::FieldLocation::inline(index as u32),
                            ))?;
                            Some((index, FieldStoreOwner::select(record, Some(&bound))))
                        })
                        .collect();
                    if let Kind::NewObjectLiteral { fields: target } =
                        &mut graph.node_mut(node).kind
                        && let Some(fields) = target
                    {
                        for (index, owner) in updates {
                            fields[index] = owner;
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_vm::jit::{JitCacheIrProgram, JitFieldType, JitFieldTypeGuard};
    use otter_vm::object::{FieldLocation, field_type};

    #[test]
    fn numeric_store_selection_uses_final_double_box_instead_of_int32_knowledge() {
        let field = FieldLocation::inline(0);
        let mut view = JitCompileSnapshot::without_feedback(
            1,
            0,
            3,
            vec![otter_vm::jit::JitTestInstruction::new(
                otter_bytecode::Op::StoreProperty,
                0,
                0,
                vec![
                    otter_bytecode::Operand::Register(0),
                    otter_bytecode::Operand::ConstIndex(0),
                    otter_bytecode::Operand::Register(1),
                    otter_bytecode::Operand::Register(2),
                ],
            )],
        );
        view.property_programs.insert(
            0,
            vec![JitCacheIrProgram {
                ops: vec![
                    JitCacheIrOp::GuardShape {
                        object: 0,
                        shape: 128,
                    },
                    JitCacheIrOp::StoreField { object: 0, field },
                ]
                .into_boxed_slice(),
            }],
        );
        let record = JitFieldType {
            writable_atom: None,
            guard: JitFieldTypeGuard {
                owner_shape: 136,
                expected: field_type::INT32,
            },
            shapes: Default::default(),
            stored_shapes: Default::default(),
            nullish_mask: 0,
        };
        view.field_types.insert((128, field), record.clone());
        let mut graph = Graph::default();
        let block = graph.new_block();
        let receiver = graph.constant(Kind::ConstTagged(otter_vm::Value::undefined().to_bits()));
        let number = graph.constant(Kind::ConstFloat64(0.0f64.to_bits()));
        let boxed = graph.add_node(Kind::Float64ToTagged, &[number], Repr::Tagged);
        graph.node_mut(boxed).block = Some(block);
        graph.block_mut(block).body.push(boxed);
        let old = FieldStoreOwner::select(
            &record,
            Some(&StoreValueBound {
                shapes: Default::default(),
                nullish: 0,
                int32: true,
                double: false,
                int32_constant: None,
            }),
        );
        assert!(!old.observes());
        let node = graph.add_node(
            Kind::StoreNamedProperty {
                plan: super::super::ir::NamedStorePlan::Programs,
                byte_pc: 0,
                owners: Box::new([old.clone()]),
                receiver: crate::graph::ir::NamedPropertyReceiver::Exact(128),
                fresh: false,
                proved: false,
            },
            &[receiver, boxed],
            Repr::None,
        );
        graph.node_mut(node).block = Some(block);
        graph.block_mut(block).body.push(node);
        let own = graph.add_node(
            Kind::StoreOwnField {
                field,
                atom: 1,
                owners: Box::new([(128, old)]),
            },
            &[receiver, boxed],
            Repr::None,
        );
        // The site also observed an unrelated shape with the same slot.
        // Only the selected shape can authorize a generated observation.
        let mut unrelated = record.clone();
        unrelated.guard.owner_shape = 520;
        view.field_types.insert((512, field), unrelated);
        view.property_programs
            .get_mut(&0)
            .unwrap()
            .push(JitCacheIrProgram {
                ops: Box::new([
                    JitCacheIrOp::GuardShape {
                        object: 0,
                        shape: 512,
                    },
                    JitCacheIrOp::StoreField { object: 0, field },
                ]),
            });
        graph.node_mut(own).block = Some(block);
        graph.block_mut(block).body.push(own);
        view.literal_allocations.objects.insert(
            0,
            otter_vm::jit::JitObjectLiteralAllocationPlan {
                shape: 128,
                shape_byte: 0,
                cell_bytes: 64,
                header_word: 0,
                inline_capacity: 1,
                value_count: 1,
                fields: otter_vm::object::FieldLayout::current(),
            },
        );
        let literal = graph.add_node(
            Kind::NewObjectLiteral {
                fields: Some(Box::new([FieldStoreOwner::select(
                    &record,
                    Some(&StoreValueBound {
                        shapes: Default::default(),
                        nullish: 0,
                        int32: true,
                        double: false,
                        int32_constant: None,
                    }),
                )])),
            },
            &[boxed],
            Repr::Tagged,
        );
        graph.node_mut(literal).block = Some(block);
        graph.block_mut(block).body.push(literal);
        finalize(&mut graph, &[block], &view, &[]);
        let Kind::StoreNamedProperty { owners, .. } = &graph.node(node).kind else {
            unreachable!()
        };
        assert_eq!(
            owners[0].owner_shape, 136,
            "integral Double widens a raw-Int32 summary"
        );
        let Kind::StoreOwnField { owners, .. } = &graph.node(own).kind else {
            unreachable!()
        };
        assert_eq!(owners.len(), 1);
        assert_eq!(
            (owners[0].0, owners[0].1.owner_shape),
            (128, 136),
            "refresh the selected shape even when its original probe was elided"
        );
        let Kind::NewObjectLiteral {
            fields: Some(fields),
        } = &graph.node(literal).kind
        else {
            unreachable!()
        };
        assert_eq!(
            fields[0].owner_shape, 136,
            "literal fits observe the same actual Double word"
        );
    }
}
