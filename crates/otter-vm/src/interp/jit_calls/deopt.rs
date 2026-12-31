//! Exact interpreter resumption after generated side exits.
//!
//! # Contents
//! - Physical deopt prepares the existing frame for an assembly continuation.
//! - Inline deopt restores the outer frame and publishes its descendants
//!   as one contiguous sequence of prepared inputs.
//!
//! # Invariants
//! The physical outer frame and its windows stay published throughout deopt.
//! Its tier changes in place, preserving actuals, SELF, constructor bindings
//! and arguments identity. Only inlined descendants require new native extents;
//! their owned inputs transfer through the common trampoline. A restored frame
//! waiting on a restored callee stands at its call instruction and moves past
//! it when the callee returns. A committed source operation is never replayed,
//! and dispatch stays above its caller floor. A cooperative inline poll
//! publishes every descendant before yielding and skips deopt feedback.
//!
//! # See also
//! - [`crate::active_frame`] for checked frame access.
//! - [`crate::deopt::DeoptFrame`] for inline reconstruction recipes.
//! - [`crate::interp::call_dispatch`] for native resumption.

#[path = "deopt/restore.rs"]
mod restore;

use crate::{
    ActivationStack, ExecutionContext, Frame, Interpreter, Value, VmError, native_abi::SideExit,
};

impl Interpreter {
    /// Restore interpreter ownership without executing JS.
    /// The native deopt entry resumes this frame after this method returns.
    pub(crate) fn prepare_deoptimized_frame(
        &mut self,
        context: &ExecutionContext,
        native: &mut Frame,
    ) -> Result<(), VmError> {
        crate::active_frame::validate_windows(native).map_err(|_| VmError::InvalidOperand)?;
        let function = context
            .exec_function(native.header.function_id)
            .ok_or(VmError::InvalidOperand)?;
        let register_count = native.registers.len();
        if register_count != usize::from(function.register_count) {
            return Err(VmError::InvalidOperand);
        }

        if !native.enter_interpreter() {
            return Err(VmError::InvalidOperand);
        }
        Ok(())
    }

    /// Prepare restored inline descendants for assembly-owned continuation.
    ///
    /// `frames` is ordered outermost first. The outermost completion returns to
    /// compiled code; every younger frame returns through its recorded parent
    /// destination. This owned reconstruction is reserved for inlined
    /// optimized exits that cannot resume one canonical native activation.
    pub fn prepare_inline_deopt_frames(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        native: &mut Frame,
        frames: &[crate::deopt::DeoptFrame<Value>],
        exit: SideExit,
    ) -> Result<(), VmError> {
        let (outermost, children) = frames.split_first().ok_or(VmError::InvalidOperand)?;
        let owner = context
            .for_function(outermost.function_id)
            .map_err(|_| VmError::InvalidOperand)?;
        let context = &*owner;
        let scheduling = self
            .frame_cold(native)
            .is_some_and(|cold| cold.yield_on_optimized_exit);
        if scheduling
            && (!Self::is_poll_handoff(exit)
                || native.header.kind != crate::native_abi::NativeFrameKind::Optimizing
                || children.is_empty()
                || exit.logical_pc() != outermost.resume_pc)
        {
            return Err(VmError::InvalidOperand);
        }
        let callee_code_object_id = u64::from(native.code_object_id);
        restore::publish(context, stack, native, outermost, children)?;
        if !scheduling {
            // The speculation that exited lives in the innermost spliced body, so
            // its site is the one an arithmetic exit widens.
            let innermost = frames.last().expect("validated nonempty frame chain");
            let (site_fid, site_pc) = (innermost.function_id, innermost.resume_pc);
            // The physical generation was entered and exits here, whichever of
            // its spliced bodies took the exit.
            let callee_resume_pc = exit.logical_pc();
            self.record_jit_debug_event(crate::jit_debug::Observation::GenerationDeopt, || {
                crate::JitDebugEvent::EnteredGenerationDeopt {
                    callee_function_id: outermost.function_id,
                    callee_code_object_id,
                    callee_tier: crate::jit_debug::JitDebugTier::Optimizing,
                    callee_resume_pc,
                    exit_reason: exit.reason(),
                    exit_action: exit.action(),
                }
            });
            self.note_jit_optimized_bail_at(
                context,
                outermost.function_id,
                callee_code_object_id,
                exit,
                (site_fid, site_pc),
                false,
            );
            for (index, deopt) in children.iter().enumerate() {
                self.record_jit_debug_event(crate::jit_debug::Observation::InlineFrame, || {
                    crate::JitDebugEvent::InlineDeoptFrame {
                        index: (index + 1) as u32,
                        total: frames.len() as u32,
                        function_id: deopt.function_id,
                        resume_pc: deopt.resume_pc,
                    }
                });
            }
        } else {
            // The outer window and the complete pending chain are rooted.
            // Consume the poll before waiting so a subsequent OSR can own
            // the same physical activation without inheriting its origin.
            let cold = self.frame_cold_mut(native).ok_or(VmError::InvalidOperand)?;
            cold.yield_on_optimized_exit = false;
            let osr = cold.osr_origin.take().is_some();
            let count = &mut self.work_budget_stats.optimized_inline_yields;
            *count = count.saturating_add(1);
            if let Err(error) = self.yield_reconstructed_loop(osr) {
                self.release_prepared_inputs(stack);
                self.frame_release_cold(native);
                return Err(error);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BytecodeModule, native_abi::NativeFrameFlags};
    use otter_bytecode::{Function, Instruction, Op, Operand, SourceKind};

    /// `catch (e) { return e }` around `throw r0`, after a call site at pc 0
    /// a waiting caller stands on.
    fn catch_function(id: u32) -> Function {
        Function {
            id,
            name: format!("deopt_catch_{id}").into(),
            scratch: 2,
            code: vec![
                Instruction {
                    pc: 0,
                    op: Op::Move,
                    operands: vec![Operand::Register(0), Operand::Register(0)],
                },
                Instruction {
                    pc: 1,
                    op: Op::Throw,
                    operands: vec![Operand::Register(0)],
                },
                Instruction {
                    pc: 2,
                    op: Op::ReturnUndefined,
                    operands: Vec::new(),
                },
                Instruction {
                    pc: 3,
                    op: Op::Return,
                    operands: vec![Operand::Register(1)],
                },
            ]
            .into(),
            handlers: vec![otter_bytecode::ExceptionHandler {
                start: 1,
                end: 2,
                target: 3,
                exception: 1,
            }],
            ..Function::default()
        }
    }

    fn context(functions: Vec<Function>) -> ExecutionContext {
        ExecutionContext::from_module(
            BytecodeModule {
                module: "deopt-materialization-test.js".to_string(),
                template_sites: Vec::new(),
                source_kind: SourceKind::JavaScript,
                functions,
                constants: Vec::new(),
                module_resolutions: Vec::new(),
                module_inits: Vec::new(),
                lazy_environments: Vec::new(),
                function_source: None,
            },
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture")
    }

    #[test]
    fn every_spliced_frame_routes_throws_through_its_handler_table() {
        let context = context(vec![catch_function(0), catch_function(1)]);
        let mut interpreter = Interpreter::new().expect("fixture interpreter bootstrap");
        let mut stack = crate::test_support::FrameChainFixture::new();
        let thrown = Value::number_i32(73);
        let mut native = Frame::new(
            crate::native_abi::VmFrameHeader {
                function_id: 0,
                pc: 1,
                register_count: 2,
                kind: crate::native_abi::NativeFrameKind::Optimizing,
                flags: NativeFrameFlags::empty(),
            },
            0,
            Value::function(0),
            Value::undefined(),
        );
        let mut native_registers = [Value::undefined(); 2];
        native.registers = crate::RegisterWindow::attached(native_registers.as_mut_ptr(), 2);
        // SAFETY: the frame and initialized window remain stationary through resumption.
        unsafe { interpreter.jit_push_native_frame(&mut native).unwrap() };
        let frames = [
            crate::deopt::DeoptFrame::with_window(
                0,
                1,
                context
                    .exec_function(0)
                    .unwrap()
                    .instruction_byte_pc(1)
                    .unwrap(),
                None,
                [Value::undefined(), Value::undefined()],
            ),
            crate::deopt::DeoptFrame::with_window(
                1,
                1,
                context
                    .exec_function(1)
                    .unwrap()
                    .instruction_byte_pc(1)
                    .unwrap(),
                Some(crate::deopt::DeoptFrameEntry {
                    return_register: 0,
                    this: Value::undefined(),
                    closure: Value::function(1),
                    new_target: Value::undefined(),
                }),
                [thrown, Value::undefined()],
            ),
        ];

        let result = interpreter
            .with_runtime_turn(&mut stack, |turn| {
                let (interpreter, stack) = turn.into_parts();
                interpreter.prepare_inline_deopt_frames(
                    &context,
                    stack,
                    &mut native,
                    &frames,
                    SideExit::new(
                        1,
                        crate::native_abi::ExitReason::UnsupportedOperation,
                        crate::native_abi::ExitAction::Recompile,
                    ),
                )?;
                crate::test_support::resume_prepared_frame(
                    interpreter,
                    stack,
                    &context,
                    &mut native,
                )
            })
            .expect("both nested catches resume");
        interpreter.jit_pop_native_frame();
        assert_eq!(result, thrown);
        assert!(stack.is_empty());
    }

    #[test]
    fn inline_constructor_restores_new_target_and_receiver_result() {
        for returns_target in [false, true] {
            let context = context(
                (0..3)
                    .map(|id| Function {
                        id,
                        scratch: 1,
                        code: if id == 1 {
                            vec![
                                Instruction {
                                    pc: 0,
                                    op: Op::LoadNewTarget,
                                    operands: vec![Operand::Register(0)],
                                },
                                Instruction {
                                    pc: 1,
                                    op: if returns_target {
                                        Op::Return
                                    } else {
                                        Op::ReturnUndefined
                                    },
                                    operands: if returns_target {
                                        vec![Operand::Register(0)]
                                    } else {
                                        vec![]
                                    },
                                },
                            ]
                            .into()
                        } else {
                            // The waiting caller stands on its call site at
                            // pc 0 and returns the callee's result.
                            vec![
                                Instruction {
                                    pc: 0,
                                    op: Op::Move,
                                    operands: vec![Operand::Register(0), Operand::Register(0)],
                                },
                                Instruction {
                                    pc: 1,
                                    op: Op::Return,
                                    operands: vec![Operand::Register(0)],
                                },
                            ]
                            .into()
                        },
                        ..Function::default()
                    })
                    .collect(),
            );
            let mut vm = Interpreter::new().expect("fixture interpreter bootstrap");
            let mut stack = crate::test_support::FrameChainFixture::new();
            let mut registers = [Value::undefined()];
            let mut native = Frame::new(
                crate::native_abi::VmFrameHeader::interpreter(0, 1),
                registers.as_mut_ptr() as u64,
                Value::function(0),
                Value::undefined(),
            );

            // SAFETY: the frame and initialized window remain stationary through resumption.
            unsafe { vm.jit_push_native_frame(&mut native).unwrap() };
            vm.with_runtime_turn(&mut stack, |turn| {
                let (vm, stack) = turn.into_parts();
                let receiver = Value::object(vm.alloc_bare_object().unwrap());
                let frames = [
                    crate::deopt::DeoptFrame::with_window(
                        0,
                        1,
                        context
                            .exec_function(0)
                            .unwrap()
                            .instruction_byte_pc(1)
                            .unwrap(),
                        None,
                        [Value::undefined()],
                    ),
                    crate::deopt::DeoptFrame::with_window(
                        1,
                        0,
                        0,
                        Some(crate::deopt::DeoptFrameEntry {
                            return_register: 0,
                            this: receiver,
                            closure: Value::function(1),
                            new_target: Value::function(2),
                        }),
                        [Value::undefined()],
                    ),
                ];
                vm.prepare_inline_deopt_frames(
                    &context,
                    stack,
                    &mut native,
                    &frames,
                    SideExit::new(
                        0,
                        crate::native_abi::ExitReason::UnsupportedOperation,
                        crate::native_abi::ExitAction::Recompile,
                    ),
                )
                .unwrap();
                let calls = vm.work_budget_stats().bytecode_calls;
                let result =
                    crate::test_support::resume_prepared_frame(vm, stack, &context, &mut native)
                        .unwrap();
                assert_eq!(vm.work_budget_stats().bytecode_calls, calls);
                assert_eq!(
                    result,
                    if returns_target {
                        Value::function(2)
                    } else {
                        receiver
                    }
                );
            });
            vm.jit_pop_native_frame();
            assert!(stack.is_empty());
        }
    }

    #[test]
    fn generated_stack_frame_resumes_into_its_handler_table() {
        let context = context(vec![catch_function(0)]);
        let mut interpreter = Interpreter::new().expect("fixture interpreter bootstrap");
        let mut stack = crate::test_support::FrameChainFixture::new();
        let thrown = Value::number_i32(91);
        let mut registers = [thrown, Value::undefined()];
        let mut native = Frame::new(
            crate::native_abi::VmFrameHeader {
                function_id: 0,
                pc: 1,
                register_count: 2,
                kind: crate::native_abi::NativeFrameKind::Optimizing,
                flags: NativeFrameFlags::empty(),
            },
            registers.as_mut_ptr() as u64,
            Value::function(0),
            Value::undefined(),
        );

        // SAFETY: this fixture keeps `native` and its register window live and
        // stationary through the complete rooted deopt transaction below.
        unsafe {
            interpreter
                .jit_push_native_frame(&mut native)
                .expect("publish generated frame");
        }

        let result = interpreter
            .with_runtime_turn(&mut stack, |turn| {
                let (interpreter, stack) = turn.into_parts();
                interpreter.prepare_deoptimized_frame(&context, &mut native)?;
                crate::test_support::resume_prepared_frame(
                    interpreter,
                    stack,
                    &context,
                    &mut native,
                )
            })
            .expect("stack-call catch resumes");
        interpreter.jit_pop_native_frame();
        assert_eq!(result, thrown);
        assert!(stack.is_empty());
    }
}
