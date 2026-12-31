//! Context-slot constants of a method body spliced against its exact closure.
//!
//! # Contents
//! - A proven method's body reads its closure's watched slots as constants,
//!   each use behind a slot proof, and its closure's context in one field.
//! - Slots the bake did not fix stay loads or forward a dominating definition.
//! - A forwarded raw slot still needs its first initialization check.
//! - A slot store notes the write for the slot's watch.
//! - Heap-backed primitive constants retain sloppy receiver conversion.
//!
//! # Invariants
//! Synthetic snapshots describe compiler geometry only: the cell, validity
//! and watch identities are never dereferenced, and no code is emitted.
//!
//! # See also
//! - `otter_vm::code_dependencies` for watches and their firing.
//! - `crates/otter-difftest/corpus/context_slot_constants.js` for the runtime
//!   behaviour of every writer.

use std::rc::Rc;
use std::sync::Arc;

use otter_bytecode::{ContextCoord, Op, Operand};
use otter_vm::JitCompileSnapshot;
use otter_vm::jit::{
    JitConstantValue, JitContextConstant, JitDirectCallPlan, JitDirectCallThisMode,
    JitDirectCallee, JitMethodGuard, JitMethodTarget, JitPrototypeValidity, JitTestInstruction,
};
use otter_vm::native_abi::{FUNCTION_CALL_NO_RECEIVER_CONVERSION, NativeFrameKind};

use super::{Kind, build};
use crate::graph::{BaselineSupport, bytecode::Analysis};

const METHOD_FID: u32 = 8;

fn coord(depth: u16, slot: u16) -> Operand {
    Operand::Imm32(
        ContextCoord::new(depth, slot)
            .expect("addressable slot")
            .to_imm32(),
    )
}

/// `r1 = closure.slot1; closure.slot2 = r1; r3 = closure.parent.slot0;
/// r1 = closure.slot1; return r1`.
fn body() -> JitCompileSnapshot {
    let instructions = vec![
        JitTestInstruction::new(Op::LoadClosureContext, 0, 0, vec![Operand::Register(0)]),
        JitTestInstruction::new(
            Op::LoadContextSlot,
            1,
            8,
            vec![Operand::Register(1), Operand::Register(0), coord(0, 1)],
        ),
        JitTestInstruction::new(
            Op::StoreContextSlot,
            2,
            24,
            vec![Operand::Register(1), Operand::Register(0), coord(0, 2)],
        ),
        JitTestInstruction::new(
            Op::LoadContextSlot,
            3,
            40,
            vec![Operand::Register(3), Operand::Register(0), coord(1, 0)],
        ),
        JitTestInstruction::new(
            Op::LoadContextSlot,
            4,
            56,
            vec![Operand::Register(1), Operand::Register(0), coord(0, 1)],
        ),
        JitTestInstruction::new(Op::Return, 5, 72, vec![Operand::Register(1)]),
    ];
    let mut body = JitCompileSnapshot::without_feedback(METHOD_FID, 0, 4, instructions);
    body.closure_constants = vec![JitContextConstant {
        depth: 0,
        slot: 1,
        watch: 5,
        value: JitConstantValue::Int32(7),
    }];
    body
}

/// `r0 = r1.method()` whose one target's holder slot is proven.
fn caller(body: JitCompileSnapshot) -> JitCompileSnapshot {
    let mut view = JitCompileSnapshot::without_feedback(
        7,
        0,
        4,
        vec![
            JitTestInstruction::new(
                Op::CallMethodValue,
                0,
                0,
                vec![
                    Operand::Register(0),
                    Operand::Register(1),
                    Operand::ConstIndex(0),
                    Operand::ConstIndex(0),
                ],
            ),
            JitTestInstruction::new(Op::Return, 1, 32, vec![Operand::Register(0)]),
        ],
    );
    view.cage_base = 0x1000;
    view.instructions[0].call_attempted = true;
    let method = JitMethodTarget {
        target_index: 0,
        target_count: 1,
        guard: JitMethodGuard {
            method_fid: METHOD_FID,
            recv_shape: 0x80,
            prototype_validity: Some(JitPrototypeValidity {
                address: 0x2000,
                identity: 0x90,
            }),
            holder_root: 0x90,
            method_field: otter_vm::object::FieldLocation::inline(0),
            slot_proven: true,
            method_cell: 0x3000,
            accessor_byte: None,
        },
        callee: Some(JitDirectCallee {
            plan: JitDirectCallPlan {
                function_id: METHOD_FID,
                code_object_id: 91,
                entry_cell: 0x4000,
                tier: NativeFrameKind::Baseline,
                this_mode: JitDirectCallThisMode::StrictOrLexical,
                is_derived_constructor: false,
                call_flags: FUNCTION_CALL_NO_RECEIVER_CONVERSION,
                callee_cell: 0,
            },
            receiver_allocation: None,
        }),
        body: Some(Arc::new(body)),
        inline_fields: None,
    };
    view.method_targets.insert(0, vec![method]);
    view
}

fn placed(graph: &super::super::ir::Graph) -> Vec<&Kind> {
    graph
        .blocks
        .iter()
        .flat_map(|block| block.body.iter())
        .map(|&node| &graph.node(node).kind)
        .collect()
}

#[test]
fn a_proven_method_reads_its_closure_constants_behind_slot_proofs() {
    let view = caller(body());
    let analysis = Rc::new(Analysis::build(&view.code_block).unwrap());
    let built = build(
        &view,
        &analysis,
        &BaselineSupport {
            supported: vec![true; view.instructions.len()],
        },
        None,
    )
    .unwrap();
    assert_eq!(built.inline_views.len(), 1, "the method body is spliced");
    let kinds = placed(&built.graph);
    let slots = view.context_layout.slots_byte as i32;

    // Both reads of the fixed slot are its constant, each behind a proof.
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| ***kind == Kind::CheckContextSlot { watch: 5, slot: 1 })
            .count(),
        2
    );
    assert!(
        built
            .graph
            .nodes
            .iter()
            .any(|node| node.kind == Kind::ConstInt32(7))
    );
    assert!(!kinds.contains(&&Kind::LoadContextSlot(slots + 8)));
    // The proven closure is a heap closure: no tagged-function dispatch.
    assert!(!kinds.contains(&&Kind::LoadClosureContext));
    // The slot two scopes out was not fixed: a parent hop and a load.
    assert!(kinds.contains(&&Kind::LoadContextParent));
    assert!(kinds.contains(&&Kind::LoadContextSlot(slots)));
    // The store keeps its write and tells the slot's watch.
    assert!(kinds.contains(&&Kind::StoreContextSlot(slots + 16)));
    assert!(kinds.contains(&&Kind::NoteContextWrite(2)));
}

#[test]
fn method_guards_preserve_canonical_indices_past_template_only_targets() {
    for polymorphic in [false, true] {
        let mut view = caller(body());
        let methods = view.method_targets.get_mut(&0).unwrap();
        let mut template_only = methods[0].clone();
        template_only.callee = None;
        template_only.body = Some(Arc::new(body()));
        template_only.guard.recv_shape = 0x88;
        methods.insert(0, template_only);
        if polymorphic {
            let mut second = methods[1].clone();
            second.guard.recv_shape = 0x90;
            methods.push(second);
        }
        let target_count = methods.len() as u32;
        for (index, target) in methods.iter_mut().enumerate() {
            target.target_index = index as u32;
            target.target_count = target_count;
        }
        let template_only_body = methods[0].body.as_ref().unwrap().clone();
        let inline_plan = super::super::inline_plan::InlinePlan::choose(&view);
        assert!(!inline_plan.admits(&template_only_body));
        let analysis = Rc::new(Analysis::build(&view.code_block).unwrap());
        let built = build(
            &view,
            &analysis,
            &BaselineSupport {
                supported: vec![true; view.instructions.len()],
            },
            None,
        )
        .unwrap();
        let targets: Vec<_> = placed(&built.graph)
            .into_iter()
            .filter_map(|kind| match kind {
                Kind::LoadGuardedMethod { target, .. } => Some(*target),
                _ => None,
            })
            .collect();
        assert_eq!(targets, if polymorphic { vec![1, 2] } else { vec![1] });
    }
}

#[test]
fn polymorphic_call_after_exact_guard_keeps_only_the_matching_target() {
    use Operand::{ConstIndex as C, Register as R};
    let pure = JitCompileSnapshot::without_feedback(
        METHOD_FID,
        0,
        1,
        vec![JitTestInstruction::new(Op::ReturnUndefined, 0, 0, vec![])],
    );
    let seed = caller(pure);
    let exact = seed.method_targets[&0][0].clone();
    let call = |pc, byte_pc| {
        JitTestInstruction::new(
            Op::CallMethodValue,
            pc,
            byte_pc,
            vec![R(0), R(1), C(0), C(0)],
        )
    };
    let mut view = JitCompileSnapshot::without_feedback(
        7,
        0,
        4,
        vec![
            call(0, 0),
            call(1, 32),
            JitTestInstruction::new(Op::Return, 2, 64, vec![R(0)]),
        ],
    );
    view.cage_base = seed.cage_base;
    view.instructions[0].call_attempted = true;
    view.instructions[1].call_attempted = true;
    view.method_targets.insert(0, vec![exact.clone()]);
    let mut other = exact.clone();
    other.guard.recv_shape += 8;
    other.target_count = 2;
    let mut matched = exact;
    matched.target_count = 2;
    matched.target_index = 1;
    view.method_targets.insert(32, vec![other, matched]);
    let analysis = Rc::new(Analysis::build(&view.code_block).unwrap());
    let built = build(
        &view,
        &analysis,
        &BaselineSupport {
            supported: vec![true; view.instructions.len()],
        },
        None,
    )
    .unwrap();
    let kinds = placed(&built.graph);
    assert!(!kinds.contains(&&Kind::LoadReceiverShape));
    let guards: Vec<_> = kinds
        .iter()
        .filter_map(|kind| match kind {
            Kind::LoadGuardedMethod {
                byte_pc,
                target,
                receiver_proved,
                ..
            } => Some((*byte_pc, *target, *receiver_proved)),
            _ => None,
        })
        .collect();
    assert_eq!(guards, [(0, 0, false), (32, 1, true)]);
}

#[test]
fn an_unproven_method_body_ignores_closure_constants() {
    let mut view = caller(body());
    view.method_targets.get_mut(&0).unwrap()[0]
        .guard
        .slot_proven = false;
    let analysis = Rc::new(Analysis::build(&view.code_block).unwrap());
    let built = build(
        &view,
        &analysis,
        &BaselineSupport {
            supported: vec![true; view.instructions.len()],
        },
        None,
    )
    .unwrap();
    let kinds = placed(&built.graph);
    let slots = view.context_layout.slots_byte as i32;
    assert!(
        !kinds
            .iter()
            .any(|kind| matches!(kind, Kind::CheckContextSlot { .. }))
    );
    assert!(kinds.contains(&&Kind::LoadClosureContext));
    assert!(kinds.contains(&&Kind::LoadContextSlot(slots + 8)));
}

#[test]
fn only_object_cells_bypass_sloppy_receiver_conversion() {
    use Operand::{ConstIndex as C, Register as R};
    for (constant, object) in [
        (
            JitConstantValue::Cell {
                cell: 0x5000,
                object: false,
                shape: 0,
                function: None,
                bag: 0,
            },
            false,
        ),
        (
            JitConstantValue::Cell {
                cell: 0x5000,
                object: true,
                shape: 0,
                function: None,
                bag: 0,
            },
            true,
        ),
        (
            JitConstantValue::Bits(otter_vm::Value::function_id(10).to_bits()),
            true,
        ),
    ] {
        let receiver = Arc::new(JitCompileSnapshot::without_feedback(
            9,
            0,
            1,
            vec![
                JitTestInstruction::new(Op::LoadThis, 0, 0, vec![R(0)]),
                JitTestInstruction::new(Op::Return, 1, 8, vec![R(0)]),
            ],
        ));
        let mut method = JitCompileSnapshot::without_feedback(
            METHOD_FID,
            1,
            3,
            vec![
                JitTestInstruction::new(Op::LoadClosureContext, 0, 0, vec![R(1)]),
                JitTestInstruction::new(Op::LoadContextSlot, 1, 8, vec![R(1), R(1), coord(0, 1)]),
                JitTestInstruction::new(Op::CallWithThis, 2, 24, vec![R(2), R(0), R(1), C(0)]),
                JitTestInstruction::new(Op::Return, 3, 48, vec![R(2)]),
            ],
        );
        method.closure_constants = vec![JitContextConstant {
            depth: 0,
            slot: 1,
            watch: 5,
            value: constant,
        }];
        method.instructions[2].call_attempted = true;
        method.direct_callees.insert(
            24,
            vec![JitDirectCallee {
                plan: JitDirectCallPlan {
                    function_id: 9,
                    code_object_id: 92,
                    entry_cell: 0x6000,
                    tier: NativeFrameKind::Baseline,
                    this_mode: JitDirectCallThisMode::SloppyGlobal,
                    is_derived_constructor: false,
                    call_flags: receiver.code_block.call_flags(),
                    callee_cell: 0,
                },
                receiver_allocation: None,
            }],
        );
        method
            .inline_callees
            .insert(24, otter_vm::JitInlineCallee { body: receiver });
        let view = caller(method);
        let analysis = Rc::new(Analysis::build(&view.code_block).unwrap());
        let built = build(
            &view,
            &analysis,
            &BaselineSupport {
                supported: vec![true; view.instructions.len()],
            },
            None,
        )
        .unwrap();
        assert_eq!(built.graph.inlined.len(), if object { 2 } else { 1 });
        if !object {
            assert!(placed(&built.graph).iter().any(|kind| matches!(
                kind,
                Kind::CallJs {
                    receiver_object: false,
                    ..
                }
            )));
        }
    }
}

#[test]
fn own_source_constants_use_a_dependency_without_a_context_identity_check() {
    let mut view = body();
    view.unique_closure_context = Some(0x6000);
    let analysis = Rc::new(Analysis::build(&view.code_block).unwrap());
    let built = build(
        &view,
        &analysis,
        &BaselineSupport {
            supported: vec![true; view.instructions.len()],
        },
        None,
    )
    .unwrap();
    let kinds = placed(&built.graph);
    assert!(kinds.contains(&&Kind::CheckClosureContext(METHOD_FID)));
    assert!(kinds.contains(&&Kind::LoadCellValue(0x6000)));
    assert!(
        built
            .graph
            .nodes
            .iter()
            .any(|node| node.kind == Kind::ConstInt32(7))
    );
    assert!(!kinds.contains(&&Kind::LoadClosureContext));
    assert!(
        !kinds
            .iter()
            .any(|kind| matches!(kind, Kind::CheckCellValue(_)))
    );
    assert!(!kinds.contains(&&Kind::LoadContextSlot(
        view.context_layout.slots_byte as i32 + 8
    )));
}

#[test]
fn forwarded_context_values_need_a_dominating_initialization_proof() {
    use Operand::Register as R;
    // A check on one edge cannot prove initialization at the join. A
    // check at the join covers a repeat and a copy to another slot.
    // The proof belongs to the SSA value even when the address changes.
    let ops = [
        (Op::Move, vec![R(3), R(0)]),
        (Op::LoadClosureContext, vec![R(0)]),
        (Op::LoadContextSlot, vec![R(1), R(0), coord(0, 1)]),
        (Op::JumpIfFalse, vec![Operand::Imm32(1), R(3)]),
        (Op::LoadContextSlotChecked, vec![R(2), R(0), coord(0, 1)]),
        (Op::LoadContextSlotChecked, vec![R(2), R(0), coord(0, 1)]),
        (Op::LoadContextSlotChecked, vec![R(2), R(0), coord(0, 1)]),
        (Op::StoreContextSlot, vec![R(1), R(0), coord(0, 2)]),
        (Op::LoadContextSlotChecked, vec![R(2), R(0), coord(0, 2)]),
        (Op::LoadContextSlot, vec![R(3), R(0), coord(0, 3)]),
        (Op::StoreContextSlot, vec![R(3), R(0), coord(0, 1)]),
        (Op::LoadContextSlotChecked, vec![R(2), R(0), coord(0, 1)]),
        (Op::Return, vec![R(2)]),
    ];
    let mut byte_pc = 0;
    let instructions = ops
        .into_iter()
        .enumerate()
        .map(|(pc, (op, operands))| {
            let start = byte_pc;
            byte_pc += 4 * (1 + operands.len() as u32);
            JitTestInstruction::new(op, pc as u32, start, operands)
        })
        .collect();
    let view = JitCompileSnapshot::without_feedback(METHOD_FID, 1, 4, instructions);
    let analysis = Rc::new(Analysis::build(&view.code_block).unwrap());
    let built = build(
        &view,
        &analysis,
        &BaselineSupport {
            supported: vec![true; view.instructions.len()],
        },
        None,
    )
    .unwrap();
    let mut guarded = Vec::new();
    for &id in built.graph.blocks.iter().flat_map(|b| &b.body) {
        let node = built.graph.node(id);
        if node.kind == Kind::CheckNotHole {
            guarded.push(&built.graph.node(node.inputs[0]).kind);
        }
    }
    let slots = view.context_layout.slots_byte as i32;
    assert_eq!(
        guarded,
        [
            &Kind::LoadContextSlot(slots + 8),
            &Kind::LoadContextSlot(slots + 8),
            &Kind::LoadContextSlot(slots + 24)
        ]
    );
}
