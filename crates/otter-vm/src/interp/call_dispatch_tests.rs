//! Completion ownership while reconstructed inline children enter and return.
//!
//! # Contents
//! - Real trampoline resumption of a three-frame restored chain.
//! - Depth refusal releases the rejected frame and all unentered packets.
//! - Rejected recipes leave the physical frame, feedback and queue unchanged.
//! - Suspended source PCs, moved argument roots and child success/throw delivery.
//!
//! # Invariants
//! - Native callbacks record observations without assertions across the C ABI.
//! - A waiting parent stays on its call until the actual child completion.
//! - Queued inputs and the published physical window remain moving-GC roots.
//!
//! # See also
//! - [`super::interpreter_turn`] for completion consumption.
//! - [`Interpreter::prepare_inline_deopt_frames`] for inline reconstruction.

use std::sync::{Arc, Mutex};

use otter_bytecode::{Function, Instruction, Op, Operand};

use crate::deopt::{DeoptFrame, DeoptFrameEntry};
use crate::native_abi::{ExitAction, ExitReason, SideExit, VmFrameHeader};
use crate::native_stack_snapshot::FrameSite;
use crate::{ExecutionContext, Frame, Interpreter, NativeFunction, Value};

#[derive(Default)]
struct Observation {
    calls: usize,
    before: Vec<FrameSite>,
    after: Vec<FrameSite>,
    moved: bool,
    marker: i32,
}

fn context(catch_parent: Option<u32>) -> ExecutionContext {
    let functions = (0..3)
        .map(|id| {
            let mut function = Function {
                id,
                name: format!("restored_{id}").into(),
                param_count: u16::from(id == 2),
                scratch: if id == 2 { 2 } else { 3 },
                code: if id == 2 {
                    vec![
                        Instruction {
                            pc: 0,
                            op: Op::Call,
                            operands: vec![
                                Operand::Register(2),
                                Operand::Register(0),
                                Operand::ConstIndex(1),
                                Operand::Register(1),
                            ],
                        },
                        Instruction {
                            pc: 1,
                            op: Op::Return,
                            operands: vec![Operand::Register(2)],
                        },
                    ]
                    .into()
                } else {
                    vec![
                        Instruction {
                            pc: 0,
                            op: Op::Call,
                            operands: vec![
                                Operand::Register(0),
                                Operand::Register(1),
                                Operand::ConstIndex(0),
                            ],
                        },
                        Instruction {
                            pc: 1,
                            op: Op::Return,
                            operands: vec![Operand::Register(0)],
                        },
                        Instruction {
                            pc: 2,
                            op: Op::Return,
                            operands: vec![Operand::Register(1)],
                        },
                    ]
                    .into()
                },
                ..Function::default()
            };
            if catch_parent == Some(id) {
                let mut code = function.code.to_builder();
                code.handlers.push(otter_bytecode::ExceptionHandler {
                    start: 0,
                    end: 1,
                    target: 2,
                    exception: 1,
                });
                function.code = code.finish();
            }
            function
        })
        .collect();
    let mut module = crate::test_support::minimal_bytecode_module("restored-completion.js");
    module.functions = functions;
    ExecutionContext::from_module(module, crate::source_registry::SourceRegistry::default())
        .expect("verified restored chain")
}

#[test]
fn queued_inline_child_owns_source_pc_completion_and_moving_roots() {
    for catch_parent in [None, Some(0), Some(1)] {
        let context = context(catch_parent);
        let mut vm = Interpreter::new().expect("fixture interpreter bootstrap");
        let mut stack = crate::test_support::FrameChainFixture::new();
        let mut registers = [Value::undefined(); 3];
        let mut physical = Frame::new(
            VmFrameHeader::interpreter(0, 3),
            registers.as_mut_ptr() as u64,
            Value::function(0),
            Value::undefined(),
        );
        let observed = Arc::new(Mutex::new(Observation::default()));
        // SAFETY: the physical record and initialized window stay stationary
        // throughout the rooted resumption and are unlinked before dropping.
        unsafe { vm.jit_push_native_frame(&mut physical).unwrap() };
        let calls = vm.work_budget_stats().bytecode_calls;
        let result = vm.with_runtime_turn(&mut stack, |turn| {
            let (vm, stack) = turn.into_parts();
            vm.with_handle_scope(|vm, scope| {
                let observed = Arc::clone(&observed);
                let probe =
                    NativeFunction::new(vm.gc_heap_mut(), "restored-child", move |ctx, args, _| {
                        let (value, before, after, moved, marker) = ctx.scope(|mut scope| {
                            let value = scope.argument(args, 0);
                            let old = scope.raw(value).to_bits();
                            let before = scope.with_turn_parts(|vm, _| vm.capture_active_sites(3));
                            scope.with_turn_parts(|vm, _| vm.force_gc())?;
                            let after = scope.with_turn_parts(|vm, _| vm.capture_active_sites(3));
                            let moved = scope.raw(value).to_bits() != old;
                            let marker = scope.get(value, "marker")?;
                            let marker = scope
                                .raw(marker)
                                .as_number()
                                .map_or(-1, |number| number.as_f64() as i32);
                            Ok::<_, crate::NativeError>((
                                scope.finish(value),
                                before,
                                after,
                                moved,
                                marker,
                            ))
                        })?;
                        if let Ok(mut observation) = observed.lock() {
                            observation.calls += 1;
                            observation.before = before;
                            observation.after = after;
                            observation.moved = moved;
                            observation.marker = marker;
                        }
                        if catch_parent.is_some() {
                            Err(ctx.throw_value("restored-child", value))
                        } else {
                            Ok(value)
                        }
                    })
                    .expect("native child observer");
                let probe = vm.scoped_value(scope, Value::native_function(probe));
                let value = vm.scoped_object(scope).expect("young rooted input");
                let marker = vm.scoped_value(scope, Value::number_i32(719));
                vm.scoped_set(scope, value, "marker", marker).unwrap();
                let value = vm.escape_scoped(value);
                let entry = |function_id| {
                    Some(DeoptFrameEntry {
                        return_register: 0,
                        this: Value::undefined(),
                        closure: Value::function(function_id),
                        new_target: Value::undefined(),
                    })
                };
                let resume_byte_pc = |function_id, pc| {
                    context
                        .exec_function(function_id)
                        .unwrap()
                        .instruction_byte_pc(pc)
                        .unwrap()
                };
                let mut frames = [
                    DeoptFrame::with_window(
                        0,
                        1,
                        resume_byte_pc(0, 1),
                        None,
                        [Value::undefined(), Value::function(1), value],
                    ),
                    DeoptFrame::with_window(
                        1,
                        1,
                        resume_byte_pc(1, 1),
                        entry(1),
                        [Value::undefined(), Value::function(2), value],
                    ),
                    DeoptFrame::with_window(
                        2,
                        0,
                        resume_byte_pc(2, 0),
                        entry(2),
                        [vm.escape_scoped(probe), value, Value::undefined()],
                    ),
                ];
                // The first formal now contains the probe, not its incoming value.
                frames[2].arguments = Some(Box::new([Value::number_i32(41)]));
                vm.prepare_inline_deopt_frames(
                    &context,
                    stack,
                    &mut physical,
                    &frames,
                    SideExit::new(1, ExitReason::InsufficientFeedback, ExitAction::Recompile),
                )
                .unwrap();
                crate::test_support::resume_prepared_frame(vm, stack, &context, &mut physical)
                    .expect("restored child completion reaches its exact parent")
            })
        });
        vm.jit_pop_native_frame();
        let observed = observed.lock().expect("completed observer");
        assert_eq!(
            vm.work_budget_stats().bytecode_calls,
            calls,
            "neither restored PC zero is a new invocation"
        );
        let expected = (0..3)
            .rev()
            .map(|function_id| FrameSite::Instruction { function_id, pc: 0 })
            .collect::<Vec<_>>();
        assert_eq!(observed.before, expected, "parent source remains its call");
        assert_eq!(
            observed.after, expected,
            "collection preserves source ownership"
        );
        assert_eq!(observed.calls, 1, "child executes once");
        assert!(
            observed.moved,
            "actual argument crossed a moving collection"
        );
        assert_eq!(observed.marker, 719);
        assert_eq!(
            result, registers[2],
            "child payload and parent root moved together"
        );
        assert!(!stack.has_pending_call());
        assert!(stack.is_empty());
    }
}

#[test]
fn rejected_descendants_leave_the_physical_frame_and_feedback_untouched() {
    let context = context(None);
    let mut vm = Interpreter::new().unwrap();
    let mut stack = crate::test_support::FrameChainFixture::new();
    let old = Value::number_i32(99);
    let mut registers = [old; 3];
    let mut physical = Frame::new(
        VmFrameHeader::interpreter(0, 3),
        registers.as_mut_ptr() as u64,
        Value::function(0),
        Value::undefined(),
    );
    assert!(physical.enter_compiled(crate::native_abi::NativeFrameKind::Optimizing));
    physical.code_object_id = 719;
    let recipe = |id: u32, pc: u32| {
        let mut frame = DeoptFrame::with_window(
            id,
            pc,
            context
                .exec_function(id)
                .unwrap()
                .instruction_byte_pc(pc as usize)
                .unwrap(),
            (id != 0).then_some(DeoptFrameEntry {
                return_register: 1,
                this: Value::undefined(),
                closure: Value::function(id),
                new_target: Value::undefined(),
            }),
            [Value::undefined(); 3],
        );
        frame.slots = Box::new([(1, Value::number_i32(17))]);
        frame
    };
    let mut frames = [recipe(0, 1), recipe(1, 0), recipe(2, 0)];
    let exit = SideExit::new(1, ExitReason::InsufficientFeedback, ExitAction::Recompile);
    let before = vm.jit_runtime_stats.optimized_deopts;
    for invalid in 0..2 {
        if invalid == 1 {
            frames[1] = recipe(1, 1);
            frames[2].entry.as_mut().unwrap().return_register = 3;
        }
        assert!(matches!(
            vm.prepare_inline_deopt_frames(&context, &mut stack, &mut physical, &frames, exit),
            Err(crate::VmError::InvalidOperand)
        ));
        assert_eq!(registers, [old; 3]);
        assert_eq!(physical.code_object_id, 719);
        assert_eq!(
            physical.header.kind,
            crate::native_abi::NativeFrameKind::Optimizing
        );
        assert_eq!(vm.jit_runtime_stats.optimized_deopts, before);
        assert!(!stack.has_pending_call());
    }
    frames[2] = recipe(2, 0);
    frames[2].arguments = Some(Box::new([old]));
    vm.prepare_inline_deopt_frames(&context, &mut stack, &mut physical, &frames, exit)
        .unwrap();
    let expected = [
        Value::undefined(),
        Value::number_i32(17),
        Value::undefined(),
    ];
    assert_eq!(registers, expected);
    assert_eq!(vm.jit_runtime_stats.optimized_deopts, before + 1);
    for id in 1..=2 {
        let call = stack.take_pending().unwrap();
        assert_eq!(call.header.function_id, id);
        assert_eq!(call.initial_registers.as_slice(), expected);
        assert_eq!(call.packet().parameter_count, 0);
        if id == 2 {
            assert_eq!(call.arguments.as_slice(), [old]);
        }
    }
    assert!(!stack.has_pending_call());
}

#[test]
fn depth_refusal_releases_the_entire_unentered_chain_before_the_caller_catches() {
    let mut vm = Interpreter::new().unwrap();
    let context = context(Some(0));
    let mut stack = crate::ActivationStack::new();
    vm.with_runtime_turn(&mut stack, |turn| {
        let (vm, stack) = turn.into_parts();
        let live = vm.cold_frames().live_len();
        let calls = vm.work_budget_stats().bytecode_calls;
        for (depth, count) in [(1, 7), (2, 5), (1, 2)] {
            vm.max_stack_depth = depth;
            let mut chain = stack.prepare_chain(count);
            for index in 0..count {
                let id = u32::from(index != 0);
                let mut packet = crate::PreparedCall::continuation(
                    context.exec_function(id).unwrap(),
                    0,
                    crate::prepared_call::EntryBindings {
                        callee: Value::function(id),
                        receiver: Value::UNDEFINED,
                        new_target: Value::UNDEFINED,
                    },
                    0,
                    smallvec::smallvec![Value::UNDEFINED;3],
                );
                if index == 0 {
                    packet.return_register = None;
                }
                packet.cold = Some(crate::cold_frame::ColdFrame::default());
                chain.push_back(packet);
            }
            stack.publish_chain(chain);
            let caught = vm
                .execute_prepared_call(Some(&context), stack)
                .expect("outer caller catches the stack limit at its call");
            assert!(caught.is_object());
            assert_eq!(vm.cold_frames().live_len(), live);
            assert_eq!(vm.work_budget_stats().bytecode_calls, calls);
            assert!(!stack.has_pending_call());
            assert!(stack.is_empty());
        }
    });
}
