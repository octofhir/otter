//! Opcode handlers for the interpreter.
//!
//! # Contents
//! - [`OpStep`] describes successful control flow. [`CommittedValueError`]
//!   keeps guest exceptions and terminal failures separate through dispatch.
//! - [`DispatchFrame`] — scoped access to the executing frame or its stack.
//! - [`OpRun`] — the activation state an opcode reads: its chunk, stack,
//!   frame and CodeBlock.
//! - Family handlers decode the fetched instruction. Indexed misses reuse the
//!   probe inputs and named misses retain the original feedback slot.
//! - Primitive conversion parks the next method and consumes each return once.
//! - Shared register commits reacquire the frame after observable operations.
//! - Named and computed reads share one result write or getter continuation.
//! - Argument access, iterator acquisition and spread append each decode
//!   shared operands once. Only dispatch advances a successful instruction.
//! - Class creation, validation, naming and constructor binding.
//! - Shared frame suspension for generator start, yield and delegation.
//! - Identifier misses complete with a published stack. The fetch loop owns
//!   fixed context slots and cache hits. Other bindings use the native schema.
//! - Object definitions and copies consume three values. Dispatch owns the successor.
//! - Private fields and synchronous module operations share their word decoders
//!   with compiled frames. Variadic literals gather verified register words
//!   into one pending buffer and commit like other synchronous value kernels.
//! - One `Interpreter::op_*` handler per opcode family: inline caches,
//!   calls, the slow paths of the arithmetic folds the fetch loop commits
//!   itself, and the JIT tier-up hooks. Each is its own
//!   function, so each prologue saves only what its family uses.
//!
//! # Invariants
//! - Ordinary returns finish in the activation driver. A derived
//!   return resolves its context slot before marking the frame complete.
//! - The dispatch loop sends explicit throws and failed calls to the same unwinder.
//! - Each handler receives the instruction already fetched by the loop.
//!   Branches, logical negation, register moves, numeric folds and plain
//!   dense reads, frame loads, primitive identities and strict equality complete
//!   in dispatch. Only loose comparisons requiring coercion reach a handler. Arithmetic misses
//!   receive the decoded operator and original operands after feedback, before any coercion.
//!   Each read releases its borrows before a store. Its probe records
//!   feedback once before publishing the remaining store action.
//! - The fetch loop in [`super::dispatch`] publishes the PC on handler entry.
//!   Synchronous kernels return `OpStep::Next` after committing their results.
//!   The fetch loop advances its local PC without touching the frame again.
//! - A protocol call parks its continuation on the caller. Child delivery
//!   finishes it or stages the next call without replaying the instruction.
//!   Only the final result commits to the caller's register and advances PC.
//! - The dispatch loop forwards the fetched view or decoded probe inputs.
//!   Effectful handlers reacquire the destination after guest execution.
//!
//! # See also
//! - [`super::dispatch`] — the fetch loop and the opcodes it commits inline.
#![forbid(unsafe_code)]
use crate::activation_stack::{DispatchFrame, Transfer};
use crate::arithmetic_dispatch::UnaryNumeric;
use crate::binding_dispatch::BindingSite;
use crate::feedback::PropertyFeedbackSlot;
use crate::frame_state::PendingProtocol;
use crate::iterator_ops::IteratorStep;
use crate::runtime_activation::CommittedValueError::{Fatal, JavaScript};
use crate::*;
use otter_bytecode::opcode_schema::opcode_schema;

/// Where the dispatch loop continues after one opcode.
pub(crate) enum OpStep {
    /// The current frame remains active at the source PC, with no staged call.
    Next,
    /// The caller is already parked at its call PC.
    Call,
    /// The activation is complete or suspended.
    Return(Value),
}

/// The activation state an opcode reads, built once per activation run.
pub(super) struct OpRun<'c, 's> {
    pub(super) context: &'c ExecutionContext,
    pub(super) activation: &'c mut DispatchFrame<'s>,
    pub(super) top_idx: usize,
    pub(super) function: &'c CodeBlock,
    pub(super) function_id: u32,
    pub(super) jit_installed: bool,
}

impl OpRun<'_, '_> {
    /// Reborrow after any guest calls and publish the result before advancing.
    #[inline]
    pub(super) fn write_result(
        &mut self,
        dst: u16,
        value: Value,
    ) -> Result<OpStep, CommittedValueError> {
        write_register(self.activation.frame_mut(), dst, value).map_err(Fatal)?;
        Ok(OpStep::Next)
    }

    /// The lookup can collect or invoke a proxy. Only reload the receiver
    /// if a getter actually needs it. Its successful delivery writes dst.
    pub(super) fn finish_get(
        &mut self,
        dst: u16,
        base: u16,
        outcome: LoadHit,
    ) -> Result<OpStep, CommittedValueError> {
        match outcome {
            LoadHit::Value(value) => self.write_result(dst, value),
            LoadHit::Getter(getter) => {
                let receiver = read_register(self.activation.frame(), base).map_err(Fatal)?;
                self.activation
                    .stage_call(
                        getter,
                        otter_bytecode::wordcode::CallKind::Method(receiver),
                        dst,
                        otter_bytecode::wordcode::ArgumentRegisters::Words(&[]),
                    )
                    .map_err(Fatal)?;
                Ok(OpStep::Call)
            }
        }
    }

    /// A conversion can move the activation. Reacquire the destination only
    /// after the value kernel returns, keeping fatal errors off the catch path.
    fn commit_numeric(
        &mut self,
        instr: CodeBlockInstruction<'_>,
        result: Result<Value, CommittedValueError>,
        record: bool,
    ) -> Result<OpStep, CommittedValueError> {
        let result = result?;
        if record
            && self.jit_installed
            && let Some(cell) = self
                .function
                .feedback_recorder_at(instr.instruction_pc as usize)
        {
            cell.record_arith(result, result);
        }
        self.write_result(instr.reg(0), result)
    }
}

fn write_iterator_result(
    frame: &mut Frame,
    dst: u16,
    flag_dst: u16,
    value: Value,
    flag: bool,
) -> Result<(), CommittedValueError> {
    write_register(frame, dst, value).map_err(Fatal)?;
    write_register(frame, flag_dst, Value::boolean(flag)).map_err(Fatal)
}

impl Interpreter {
    /// §10.2.2 — Resolve the context-held `this` before leaving the constructor.
    pub(super) fn op_return_derived(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let frame = run.activation.frame();
        let coord = otter_bytecode::ContextCoord::from_imm32(instr.imm(2))
            .ok_or(JavaScript(VmError::InvalidOperand))?;
        let value = read_register(frame, instr.reg(0)).map_err(JavaScript)?;
        let ctx = read_register(frame, instr.reg(1)).map_err(JavaScript)?;
        let derived_this = self
            .derived_this_slot_value(ctx, coord)
            .map_err(JavaScript)?;
        let result = self
            .complete_activation(run.activation, value, Some(derived_this))
            .map_err(JavaScript)?;
        Ok(OpStep::Return(result))
    }

    /// Stage ordinary calls and constructors. Forwarding can materialize
    /// arguments or invoke getters. Classify the resulting callee before
    /// any further reentry and publish the same scalar feedback as a call.
    #[inline(never)]
    pub(super) fn op_call(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let op = instr.op;
        // A tail-call chain may never reach a back-edge.
        if op == Op::TailCall && self.interrupt.is_set() {
            return Err(JavaScript(VmError::Interrupted));
        }
        if run.jit_installed
            && matches!(
                op,
                Op::Call | Op::CallWithThis | Op::TailCall | Op::New | Op::CallForwardArguments
            )
        {
            self.record_call_attempt_feedback(run.function, instr.instruction_pc);
        }
        let (step, target) = if op == Op::CallForwardArguments {
            let callee = self.stage_forward_arguments(
                run.activation,
                run.context,
                run.function,
                instr.forward_operands(),
            )?;
            let target = if run.jit_installed {
                self.staged_bytecode_target(callee)
                    .or_else(|| self.native_call_target(callee))
            } else {
                None
            };
            (OpStep::Call, target)
        } else {
            self.stage_opcode_call(
                run.activation,
                instr.call_operands(),
                run.jit_installed.then_some(op),
            )
            .map_err(JavaScript)?
        };
        if let Some(target) = target {
            let _ = self.record_ordinary_call_feedback(run.function, instr.instruction_pc, target);
        }
        Ok(step)
    }

    /// `Op::CallMethodValue`.
    #[inline(never)]
    pub(super) fn op_call_method_value(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let context = run.context;
        let function = run.function;
        let function_id = run.function_id;
        let operands = instr.method_operands();
        if !run.jit_installed {
            return self.do_call_method_value(run.activation, context, function, instr, operands);
        }
        self.record_call_attempt_feedback(function, instr.instruction_pc);
        // Only the immutable proof and leaf id survive the call. The
        // receiver can move both while migrating its shape and on entry.
        let capture = instr
            .property_ic_site()
            .filter(|&site| !self.method_site_feedback_saturated(site))
            .and_then(|site| {
                let reg = operands.receiver;
                let name = operands.name;
                let mut receiver = run.activation.frame().registers.get(reg as usize)?;
                receiver.as_object()?;
                let argc = operands.args.len();
                let slot = function.property_feedback_at(
                    instr.instruction_pc as usize,
                    crate::property_ic::PropertyIcKind::Load,
                );
                if self
                    .recorded_method_call(site, slot, receiver, argc)
                    .is_some()
                {
                    return None;
                }
                let Some(proof) =
                    self.method_site_for_receiver(context, function_id, name, &mut receiver)
                else {
                    self.saturate_method_site_feedback(site);
                    return None;
                };
                // Native leaves do not stage a bytecode frame.
                let leaf = self.method_slot_native_leaf(context, function_id, name, argc, receiver);
                Some((site, proof, leaf))
            });
        let step = self.do_call_method_value(run.activation, context, function, instr, operands)?;
        // Resolved intrinsic shortcuts record their target before forwarding
        // to the receiver. This late observation covers requests that still
        // retain `%Function.prototype.call%` and its callable receiver.
        let request = run.activation.stack().staged_target();
        if let Some(target) = request
            .and_then(|(callee, receiver)| self.function_prototype_call_target(callee, receiver))
        {
            let _ = self.record_ordinary_call_feedback(function, instr.instruction_pc, target);
        } else if let Some((feedback_site, site, native_leaf)) = capture {
            use crate::interp::MethodFeedbackTarget;
            let target = request
                .and_then(|(callee, _)| self.staged_callee_id(callee))
                .map(MethodFeedbackTarget::Function)
                .or_else(|| native_leaf.map(MethodFeedbackTarget::NativeLeaf));
            if let Some(target) = target {
                self.publish_method_target(function, feedback_site, site, target);
            }
        }
        Ok(step)
    }

    /// `Op::Await`.
    #[inline(never)]
    pub(super) fn op_await(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let context: &ExecutionContext = run.context;
        let dst = instr.reg(0);
        let src = instr.reg(1);
        let awaited = read_register(run.activation.frame(), src).map_err(JavaScript)?;
        let result = self.do_await(run.activation.stack(), context, dst, awaited)?;
        debug_assert_eq!(run.activation.stack().len(), run.top_idx);
        Ok(OpStep::Return(result))
    }

    /// GeneratorStart, Yield and YieldDelegate all suspend the current
    /// activation before any observable resolution or promise work.
    #[inline(never)]
    pub(super) fn op_suspend_generator(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        use crate::generator::Suspension;
        let frame = run.activation.frame();
        let Some(crate::frame_state::SuspensionOwner::Generator(owner)) =
            self.frame_suspension(frame)
        else {
            return Err(JavaScript(VmError::TypeMismatch));
        };
        let delegating = instr.op == Op::YieldDelegate;
        let (suspension, value) = if instr.op == Op::GeneratorStart {
            (Suspension::Start, frame.self_value())
        } else {
            let (kind_dst, value_dst, src) = instr.reg3();
            let value = read_register(frame, src).map_err(JavaScript)?;
            (
                Suspension::Yield {
                    kind_dst,
                    value_dst,
                    delegating,
                    yielded: Some(value),
                },
                value,
            )
        };
        run.activation
            .frame_mut()
            .advance_pc()
            .map_err(JavaScript)?;
        let stack = run.activation.stack();
        let popped = stack.pop().expect("frame present");
        let cold = self.frame_detach_cold(popped);
        let parked = self.park_active_frame(popped);
        owner.park(&mut self.gc_heap, parked, cold, suspension);
        let context = run.context;
        if matches!(suspension, Suspension::Start) {
            // Resolve the prototype only after FunctionDeclarationInstantiation.
            return self
                .resolve_started_generator(stack, context, owner, value, run.function_id)
                .map(OpStep::Return);
        }
        if !owner.is_async(&self.gc_heap) {
            return Ok(OpStep::Return(if delegating {
                Value::undefined()
            } else {
                value
            }));
        }
        self.with_handle_scope(|vm, scope| {
            if delegating {
                // §27.6.3.8 only plain yield awaits the operand. Settlement
                // can collect before the delegated generator resumes.
                let root = vm.scoped_value(scope, Value::generator(owner));
                vm.async_generator_complete_step(Some(context), &owner, Ok(value), false)
                    .map_err(JavaScript)?;
                let owner = vm
                    .escape_scoped(root)
                    .as_generator()
                    .ok_or(JavaScript(VmError::TypeMismatch))?;
                vm.async_generator_resume_next(stack, Some(context), &owner)?;
                Ok(OpStep::Return(Value::undefined()))
            } else {
                let root = vm.scoped_value(scope, value);
                vm.async_generator_yield_awaited(stack, context, &owner, value)?;
                Ok(OpStep::Return(vm.escape_scoped(root)))
            }
        })
    }

    pub(super) fn op_to_primitive(
        &mut self,
        run: &mut OpRun<'_, '_>,
        dst: u16,
        obj: Value,
        hint: otter_bytecode::ToPrimitiveHint,
    ) -> Result<OpStep, CommittedValueError> {
        if let Some(value) = self.unobservable_to_primitive(obj).map_err(JavaScript)? {
            return run.write_result(dst, value);
        }
        self.stage_primitive_call(
            run.context,
            run.activation,
            dst,
            obj,
            crate::conversion::PrimitiveStep::Symbol(hint),
        )?;
        Ok(OpStep::Call)
    }

    fn stage_primitive_call(
        &mut self,
        context: &ExecutionContext,
        active: &mut DispatchFrame<'_>,
        dst: u16,
        obj: Value,
        next: crate::conversion::PrimitiveStep,
    ) -> Result<(), CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let receiver = vm.scoped_value(scope, obj);
            let call = vm.next_primitive_call(active.stack(), context, scope, receiver, next)?;
            let obj = vm.escape_scoped(receiver);
            vm.stage_protocol(
                active,
                dst,
                call.callee,
                obj,
                call.argument,
                PendingProtocol::ToPrimitive {
                    obj,
                    next: call.next,
                },
            );
            Ok(())
        })
    }

    /// Only the caller owns the continuation. The child receives its
    /// method, receiver, optional argument and final result register.
    fn stage_protocol(
        &mut self,
        active: &mut DispatchFrame<'_>,
        dst: u16,
        method: Value,
        receiver: Value,
        argument: Option<Value>,
        protocol: PendingProtocol,
    ) {
        let cold = self.frame_ensure_cold(active.frame_mut());
        debug_assert!(cold.protocol.is_none());
        cold.protocol = Some(protocol);
        active
            .stack()
            .stage_call(method, receiver, None, argument, Some(dst));
    }

    /// Commit a child return at its source instruction. Intermediate iterator
    /// results enter the handle scope in the iterator kernel before any GC.
    /// A conversion retry leaves both destination and PC untouched.
    pub(super) fn resume_call(
        &mut self,
        active: &mut DispatchFrame<'_>,
        context: &ExecutionContext,
        dst: u16,
        result: Value,
    ) -> Result<Option<Transfer>, CommittedValueError> {
        let protocol = self
            .frame_cold_mut(active.frame_mut())
            .and_then(|cold| cold.protocol.take());
        match protocol {
            Some(PendingProtocol::GetIterator { primordial }) => {
                let record =
                    self.wrap_iterator_method_result(context, active.stack(), result, primordial)?;
                Self::write_iterator_record(active.frame_mut(), dst, record).map_err(Fatal)?;
            }
            Some(PendingProtocol::IteratorNext { iterator, done_dst }) => {
                let iter = iterator
                    .as_iterator()
                    .ok_or(Fatal(VmError::InvalidOperand))?;
                let (value, done) = self
                    .finish_iterator_step(active.stack(), context, iter, result)
                    .inspect_err(|_| self.iterator_mark_done(iterator))?;
                write_iterator_result(active.frame_mut(), dst, done_dst, value, done)?;
            }
            Some(PendingProtocol::ToPrimitive { obj, next }) if !result.is_primitive() => {
                self.stage_primitive_call(context, active, dst, obj, next)?;
                return Ok(Some(Transfer::Call));
            }
            None | Some(PendingProtocol::ToPrimitive { .. }) => {
                write_register(active.frame_mut(), dst, result).map_err(Fatal)?;
            }
        }
        active.frame_mut().advance_pc().map_err(Fatal)?;
        Ok(None)
    }

    /// §7.4.5 `IteratorNext`. Built-in iterators step
    /// synchronously; user iterators push a call to
    /// `iter.next()` and resume to extract `value` /
    /// `done`.
    /// <https://tc39.es/ecma262/#sec-iteratornext>
    #[inline(never)]
    pub(super) fn op_iterator_next(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
        cursor: crate::iterator_record::RecordCursor,
    ) -> Result<OpStep, CommittedValueError> {
        let context: &ExecutionContext = run.context;
        let top_idx: usize = run.top_idx;
        // §7.4.8 IteratorStepValue — a throw out of `next` or out
        // of the result's getters sets the record's [[Done]], so
        // a handler's IteratorClose leaves it alone.
        let (dst, done_dst, iter_reg) = (instr.reg(0), instr.reg(1), instr.reg(2));
        let (value, done) = if let crate::iterator_record::RecordCursor::Fast(index) = cursor {
            self.step_observable_array_record(
                context,
                run.activation.stack(),
                top_idx,
                iter_reg,
                index,
            )?
        } else {
            let iterator = read_register(run.activation.frame(), iter_reg).map_err(Fatal)?;
            let iter = iterator
                .as_iterator()
                .ok_or(JavaScript(VmError::TypeMismatch))?;
            match self
                .iterator_step(context, run.activation.stack(), &iter)
                .inspect_err(|_| self.iterator_mark_done(iterator))?
            {
                IteratorStep::Complete(value, done) => (value, done),
                IteratorStep::Call { method, receiver } => {
                    self.stage_protocol(
                        run.activation,
                        dst,
                        method,
                        receiver,
                        None,
                        PendingProtocol::IteratorNext { iterator, done_dst },
                    );
                    return Ok(OpStep::Call);
                }
            }
        };
        write_iterator_result(run.activation.frame_mut(), dst, done_dst, value, done)?;
        Ok(OpStep::Next)
    }

    /// Child delivery completes staged GetIterator calls. Synchronous opens and
    /// closes complete immediately. Async close publishes whether to await.
    #[inline(never)]
    pub(super) fn op_iterator_record(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        match instr.op {
            Op::GetIterator => {
                let dst = instr.reg(0);
                let primordial = run.function.primordial_iteration;
                let Some((method, receiver)) = self.prepare_iterator_record(
                    run.context,
                    run.activation.stack(),
                    run.top_idx,
                    dst,
                    instr.reg(1),
                    primordial,
                )?
                else {
                    return Ok(OpStep::Next);
                };
                self.stage_protocol(
                    run.activation,
                    dst,
                    method,
                    receiver,
                    None,
                    PendingProtocol::GetIterator { primordial },
                );
                Ok(OpStep::Call)
            }
            Op::GetAsyncIterator => self
                .run_get_async_iterator_regs(
                    run.context,
                    run.activation.stack(),
                    run.top_idx,
                    instr.reg(0),
                    instr.reg(1),
                )
                .map(|_| OpStep::Next),
            Op::IteratorClose => {
                let mode = otter_bytecode::IteratorCloseMode::from_imm32(instr.imm(1))
                    .ok_or(JavaScript(VmError::InvalidOperand))?;
                let result = self.close_iterator_record(
                    run.context,
                    run.activation.stack(),
                    run.top_idx,
                    instr.reg(0),
                    mode,
                    run.function.primordial_iteration,
                );
                result.map(|_| OpStep::Next)
            }
            Op::CheckIteratorResult => {
                let value =
                    read_register(run.activation.frame(), instr.reg(0)).map_err(JavaScript)?;
                if !value.is_object() && !value.is_proxy() {
                    return Err(JavaScript(
                        self.err_type("iterator `return` did not yield an object".into()),
                    ));
                }
                Ok(OpStep::Next)
            }
            Op::AsyncIteratorReturn => {
                let iterator =
                    read_register(run.activation.frame(), instr.reg(2)).map_err(JavaScript)?;
                let value =
                    self.iterator_return_call(run.activation.stack(), Some(run.context), iterator)?;
                write_iterator_result(
                    run.activation.frame_mut(),
                    instr.reg(0),
                    instr.reg(1),
                    value.unwrap_or_else(Value::undefined),
                    value.is_some(),
                )?;
                Ok(OpStep::Next)
            }
            _ => Err(JavaScript(VmError::InvalidOperand)),
        }
    }

    /// A proxy or key coercion can reenter. Read both inputs before the
    /// operation and reacquire the destination after it returns.
    pub(super) fn op_has_property(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
        inherited: Option<crate::property_atom::AtomId>,
    ) -> Result<OpStep, CommittedValueError> {
        let frame = run.activation.frame();
        let result = if instr.op == Op::HasNamedProperty {
            let (_, base, name) = instr.triple();
            let receiver = read_register(frame, base).map_err(JavaScript)?;
            let key = run
                .context
                .property_atom(name)
                .ok_or(JavaScript(VmError::InvalidOperand))?;
            let slot = run.function.property_feedback_at(
                instr.instruction_pc as usize,
                crate::property_ic::PropertyIcKind::Load,
            );
            self.has_named_property_miss(run.context, run.activation.stack(), receiver, key, slot)
                .map(Value::boolean)
        } else {
            let (_, key, receiver) = instr.reg3();
            let key = read_register(frame, key).map_err(JavaScript)?;
            let receiver = read_register(frame, receiver).map_err(JavaScript)?;
            self.has_property_miss(
                run.activation.stack(),
                run.context,
                key,
                receiver,
                inherited,
            )
        };
        run.write_result(instr.first_register(), result?)
    }

    /// The dispatch probe already recorded the attempt and any getter hit.
    #[inline(never)]
    pub(super) fn op_load_property(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
        slot: PropertyFeedbackSlot<'_>,
        pending: crate::property_cache::NamedMiss,
    ) -> Result<OpStep, CommittedValueError> {
        let (dst, obj, name) = instr.triple();
        let key = run
            .context
            .property_atom(name)
            .ok_or(JavaScript(VmError::InvalidOperand))?;
        let outcome =
            self.resolve_named_load(run.activation.stack(), run.context, obj, key, slot, pending)?;
        run.finish_get(dst, obj, outcome)
    }

    pub(super) fn op_load_element(
        &mut self,
        run: &mut OpRun<'_, '_>,
        view: CodeBlockInstruction<'_>,
        miss: crate::element_feedback::LoadMiss,
    ) -> Result<OpStep, CommittedValueError> {
        let (dst, base, key) = view.reg3();
        let registers = run.activation.frame().registers.cells();
        let (receiver, key) = (
            registers[base as usize].get(),
            registers[key as usize].get(),
        );
        let outcome = self.with_handle_scope(|vm, scope| {
            let owner = vm.scoped_value(scope, receiver);
            vm.resolve_element_load(
                run.activation.stack(),
                run.context,
                scope,
                owner,
                key,
                miss,
                view.property_slot(),
            )
        })?;
        run.finish_get(dst, base, outcome)
    }

    /// Loads have [dst, base, key], stores have [base, key, value].
    /// The kernels root the base and receiver before computed key coercion.
    #[inline(never)]
    pub(super) fn op_super_access(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let words = std::array::from_fn(|i| instr.const_word(i));
        self.run_super_op(
            run.context,
            run.activation.stack(),
            run.top_idx,
            instr.op,
            words,
            run.function.is_strict,
        )
        .map(|_| OpStep::Next)
    }

    /// Finish the pending transition before falling back to observable Set.
    pub(super) fn op_store_property(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
        slot: PropertyFeedbackSlot<'_>,
        pending: crate::property_ic::NamedStore<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let &[obj, name, src, scratch] = instr
            .wide::<4>()
            .ok_or(JavaScript(VmError::InvalidOperand))?;
        let Some(key) = run.context.property_atom(name) else {
            return Err(Fatal(VmError::InvalidOperand));
        };
        let registers = run.activation.frame().registers.cells();
        let base = registers[obj as usize].get();
        let value = registers[src as usize].get();
        if let Some(receiver) = base.as_object()
            && pending
                .finish(receiver, &mut self.gc_heap, key, value)
                .map_err(|error| JavaScript(error.into()))?
        {
            return Ok(OpStep::Next);
        }
        let strict = instr.op == Op::StorePropertyStrict || run.function.is_strict;
        let Some(setter) = self.store_named_property(
            run.activation.stack(),
            run.context,
            base,
            key,
            value,
            slot,
            strict,
        )?
        else {
            return Ok(OpStep::Next);
        };
        run.activation
            .stage_call(
                setter,
                otter_bytecode::wordcode::CallKind::Method(base),
                scratch as u16,
                otter_bytecode::wordcode::ArgumentRegisters::Words(&[src]),
            )
            .map_err(Fatal)?;
        Ok(OpStep::Call)
    }

    /// Traps and getters may replace the active frame. Only SetPrototype
    /// consumes two sources without a destination.
    #[inline(never)]
    pub(super) fn op_object_protocol(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        use ObjectProtocolValueOp as Protocol;
        let frame = run.activation.frame();
        let source = |index| read_register(frame, instr.reg(index));
        let (operation, dst, lhs, rhs) = match instr.op {
            Op::SetPrototype => (
                Protocol::SetPrototype,
                None,
                source(0).map_err(JavaScript)?,
                source(1).map_err(JavaScript)?,
            ),
            Op::GetPrototype => (
                Protocol::GetPrototype,
                Some(instr.reg(0)),
                source(1).map_err(JavaScript)?,
                Value::undefined(),
            ),
            Op::Instanceof => (
                Protocol::Instanceof,
                Some(instr.reg(0)),
                source(1).map_err(JavaScript)?,
                source(2).map_err(JavaScript)?,
            ),
            _ => return Err(JavaScript(VmError::InvalidOperand)),
        };
        let result =
            self.object_protocol_value(run.activation.stack(), run.context, operation, lhs, rhs);
        if let Some(dst) = dst {
            return run.write_result(dst, result?);
        }
        result.map(|_| OpStep::Next)
    }

    /// Publish the boolean only after key conversion, [[Delete]] and the
    /// strict-mode check have all completed at the source PC.
    pub(super) fn op_delete(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let value = self.delete_reference(
            run.activation.stack(),
            run.context,
            run.top_idx,
            instr.op,
            instr.reg(1),
            instr.const_word(2),
            run.function.is_strict,
        )?;
        run.write_result(instr.reg(0), value)
    }

    /// Direct eval may dispatch a nested script. Its identity guard stays inline.
    #[inline(never)]
    pub(super) fn op_eval(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let (dst, src, context) = instr.reg3();
        let value = self
            .direct_eval_value(
                run.context,
                run.activation.stack(),
                src,
                context,
                instr.imm(3),
            )
            .map_err(JavaScript)?;
        run.write_result(dst, value)
    }

    /// The register loop has already declined the incoming argument window.
    #[inline(never)]
    pub(super) fn op_arguments_miss(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
        key: Option<Value>,
    ) -> Result<OpStep, CommittedValueError> {
        let result = self.read_materialized_frame_arguments(
            run.context,
            run.activation.stack(),
            run.top_idx,
            key,
        );
        run.write_result(instr.reg(0), result?)
    }

    #[inline(never)]
    pub(super) fn op_collect_arguments(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let dst = instr.reg(0);
        let top = run.top_idx;
        let stack = run.activation.stack();
        if instr.op == Op::CollectRest {
            self.collect_rest(stack, top, run.function.param_count, dst)
                .map_err(JavaScript)?;
        } else {
            self.run_collect_arguments_reg(run.context, stack, top, dst, instr.reg(1))
                .map_err(JavaScript)?;
        }
        Ok(OpStep::Next)
    }

    /// The class is a fixed identity. Only the message can invoke user code.
    pub(super) fn op_new_error(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let &[dst, kind, src] = instr.wide::<3>().ok_or(Fatal(VmError::InvalidOperand))?;
        let kind = crate::ErrorKind::from_index(kind).ok_or(Fatal(VmError::InvalidOperand))?;
        let message = read_register(run.activation.frame(), src as u16).map_err(Fatal)?;
        let value = self.new_error_value(
            run.context,
            run.activation.stack(),
            run.function_id,
            kind,
            message,
        )?;
        run.write_result(dst as u16, value)
    }

    /// Resolve a module pool reference in the current execution context.
    #[inline(never)]
    pub(super) fn op_load_constant(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let context = run.context;
        let function_id = run.function_id;
        if instr.op == Op::MakeClosure {
            let &[dst, idx, src] = instr
                .wide::<3>()
                .ok_or(JavaScript(VmError::InvalidOperand))?;
            let frame = run.activation.frame();
            let value = self
                .make_closure_value(
                    context,
                    idx,
                    read_register(frame, src as u16).map_err(JavaScript)?,
                    frame.this_value(),
                    frame.new_target(),
                )
                .map_err(JavaScript)?;
            return run.write_result(dst as u16, value);
        }
        let dst = instr.first_register();
        let idx = instr.direct_word(1);
        let value = match instr.op {
            Op::GetTemplateObject => self
                .get_template_object(context, function_id, idx)
                .map(Value::array),
            Op::NewPrivateName => self.new_private_name_value(context, function_id, idx),
            Op::EvaluateModule => {
                self.evaluate_module_constant(context, run.activation.stack(), function_id, idx)
            }
            Op::LoadString | Op::LoadBigInt => self.materialize_literal(context, idx, instr.op),
            Op::LoadRegExp => self.load_regexp_literal_value(context, function_id, idx),
            Op::MakeFunction => self.make_function_value(context, idx),
            _ => Err(VmError::InvalidOperand),
        }
        .map_err(JavaScript)?;
        run.write_result(dst, value)
    }

    /// Context creation and copying share destination and PC handling.
    #[inline(never)]
    pub(super) fn op_allocate_context(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let dst = instr.reg(0);
        let mut frame = ActiveFrameMut::from_frame(run.activation.frame_mut());
        match instr.op {
            Op::CreateContext => self
                .frame_create_context(
                    run.context,
                    &mut frame,
                    dst,
                    instr.reg(1),
                    instr.imm(2) as u32,
                )
                .map_err(JavaScript)?,
            Op::CopyContext => self
                .frame_copy_context(&mut frame, dst, instr.reg(1))
                .map_err(JavaScript)?,
            _ => return Err(JavaScript(VmError::InvalidOperand)),
        }
        Ok(OpStep::Next)
    }

    /// Both literal formats have a verified count and a register-only tail.
    /// Gather once before the allocator takes over tracing. The destination
    /// may alias an input, and only a fresh frame borrow may commit the result.
    #[inline(never)]
    pub(super) fn op_literal(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let dst = instr.reg(0);
        if instr.op == Op::NewObject {
            let object = self
                .allocate_object_literal_value(run.function_id)
                .map_err(JavaScript)?;
            return run.write_result(dst, object);
        }
        let function = run.function;
        let placement =
            self.literal_site_placement(function.allocation_site_at(instr.instruction_pc as usize));
        let value = match instr.op {
            Op::NewArrayBoilerplate => self
                .allocate_array_boilerplate_value(
                    run.context,
                    run.function_id,
                    instr.const_word(1),
                    placement,
                )
                .map_err(JavaScript)?,
            Op::NewArray | Op::NewObjectLiteral => {
                let object = instr.op == Op::NewObjectLiteral;
                let tail = instr.tail();
                let sources = &tail[usize::from(object)..];
                debug_assert_eq!(sources.len(), instr.const_word(1) as usize);
                let registers = run.activation.frame().registers.cells();
                let mut values = smallvec::SmallVec::<[Value; 8]>::with_capacity(sources.len());
                for &source in sources {
                    values.push(
                        registers
                            .get(source as usize)
                            .ok_or(JavaScript(VmError::InvalidOperand))?
                            .get(),
                    );
                }
                if object {
                    self.allocate_static_object_literal(
                        run.context,
                        run.function_id,
                        tail[0],
                        &mut values,
                        placement,
                    )
                    .map_err(JavaScript)?
                } else {
                    self.allocate_array_literal_value(run.function_id, values, placement)
                        .map_err(JavaScript)?
                }
            }
            _ => return Err(JavaScript(VmError::InvalidOperand)),
        };
        run.write_result(dst, value)
    }

    /// Class and constructor effects complete at the source PC.
    #[inline(never)]
    pub(super) fn op_class_initialization(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        match instr.op {
            Op::MakeClass => self
                .run_make_class_regs(
                    run.activation.stack(),
                    run.top_idx,
                    instr.reg(0),
                    instr.reg(1),
                    instr.reg(2),
                    instr.reg(3),
                    run.function.register(instr, 4),
                )
                .map_err(JavaScript)?,
            Op::BindThisValue => {
                let value = read_register(run.activation.frame(), instr.reg(0)).map_err(Fatal)?;
                self.bind_this_value(run.activation.stack(), run.top_idx, value)
                    .map_err(JavaScript)?;
            }
            Op::ClassCheck => {
                let kind = run.function.imm32(instr, 0).unwrap_or(0);
                let value =
                    read_register(run.activation.frame(), instr.reg(1)).map_err(JavaScript)?;
                self.check_class_value(run.context, kind as u32, value)
                    .map_err(JavaScript)?;
            }
            Op::SetFunctionName => {
                let frame = run.activation.frame();
                let callee = read_register(frame, instr.reg(0)).map_err(JavaScript)?;
                let key = read_register(frame, instr.reg(1)).map_err(JavaScript)?;
                self.set_function_name(
                    run.context,
                    run.activation.stack(),
                    run.function_id,
                    callee,
                    key,
                    instr.const_word(2),
                )
                .map_err(JavaScript)?;
            }
            _ => return Err(JavaScript(VmError::InvalidOperand)),
        }
        Ok(OpStep::Next)
    }

    /// A getter or realm transition may collect. Resolve the original
    /// miss exactly once and reacquire the destination after the call.
    #[inline(never)]
    pub(super) fn op_global_miss(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
        miss: crate::global_ops::GlobalLoadMiss,
    ) -> Result<OpStep, CommittedValueError> {
        use otter_bytecode::opcode_schema::BindingMissing;
        let missing = match instr.op {
            Op::LoadGlobalOrThrow => BindingMissing::Throw,
            Op::LoadGlobalOrUndefined => BindingMissing::Undefined,
            _ => return Err(JavaScript(VmError::InvalidOperand)),
        };
        let value = miss.resolve(self, run.context, run.activation.stack(), missing)?;
        run.write_result(instr.reg(0), value)
    }

    /// Bindings read at most two values in schema order. The register
    /// window remains the root owner and is reacquired after any reentry.
    #[inline(never)]
    pub(super) fn op_binding(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let schema = opcode_schema(instr.op);
        let site = BindingSite {
            context: run.context,
            function_id: run.function_id,
            instruction: instr,
        };
        let input = |operand: Option<u8>| match operand {
            Some(index) => read_register(run.activation.frame(), instr.reg(usize::from(index))),
            None => Ok(Value::undefined()),
        };
        if let Some(operation) = schema.binding {
            let [first, second] = operation.value_operands();
            let value0 = input(first).map_err(Fatal)?;
            let value1 = input(second).map_err(Fatal)?;
            let result = site.execute(self, run.activation.stack(), operation, value0, value1)?;
            if let Some(index) = operation.result_operand() {
                return run.write_result(instr.reg(usize::from(index)), result);
            }
        } else {
            let declaration = schema
                .global_declaration
                .expect("global declaration opcode");
            let value = input(declaration.value_operands()[0]).map_err(Fatal)?;
            site.declare(self, run.activation.stack(), declaration, value)?;
        }
        Ok(OpStep::Next)
    }

    /// All three operands are values read before any observable operation.
    /// Only DefineOwnProperty receives a user-provided descriptor object.
    #[inline(never)]
    pub(super) fn op_property_effect(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let (target, second, third) = instr.reg3();
        let frame = run.activation.frame();
        let target = read_register(frame, target).map_err(Fatal)?;
        let second = read_register(frame, second).map_err(Fatal)?;
        let third = read_register(frame, third).map_err(Fatal)?;
        let stack = run.activation.stack();
        match instr.op {
            Op::CopyDataProperties => {
                self.copy_data_properties(run.context, stack, target, second, third)?
            }
            Op::DefineOwnProperty => {
                self.define_property_or_throw(stack, run.context, target, second, third)?;
            }
            Op::DefineDataProperty | Op::DefineMember => {
                let definition = if instr.op == Op::DefineMember {
                    otter_bytecode::MemberDefinition::from_imm32(instr.imm(3))
                        .ok_or(Fatal(VmError::InvalidOperand))?
                } else {
                    otter_bytecode::MemberDefinition::FIELD
                };
                self.define_member(run.context, stack, target, second, third, definition)?;
            }
            _ => unreachable!("property effect opcode"),
        }
        Ok(OpStep::Next)
    }

    /// Private and synchronous module operations use the same word
    /// decoders as compiled frames. The caller owns the successor PC.
    #[inline(never)]
    pub(super) fn op_private_or_module(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let stack = run.activation.stack();
        let words = std::array::from_fn(|i| instr.word(i).unwrap_or_default());
        match instr.op {
            Op::PrivateGet | Op::PrivateSet | Op::PrivateBrandCheck => {
                self.run_private_op(run.context, stack, run.top_idx, instr.op, words)
            }
            _ => self.run_module_op(run.context, stack, run.top_idx, instr.op, words),
        }
        .map(|_| OpStep::Next)
    }

    /// A spread commits only after the iterable is exhausted.
    #[inline(never)]
    pub(super) fn op_array_append(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        if instr.op == Op::ArrayPush {
            let frame = run.activation.frame();
            let array = read_register(frame, instr.reg(0))
                .map_err(JavaScript)?
                .as_array()
                .ok_or(JavaScript(VmError::TypeMismatch))?;
            let value = read_register(frame, instr.reg(1)).map_err(JavaScript)?;
            self.push_array_operands(array, value, || run.activation.stack())
                .map_err(JavaScript)?;
            return Ok(OpStep::Next);
        }
        self.spread_append(
            run.context,
            run.activation.stack(),
            run.top_idx,
            instr.reg(0),
            instr.reg(1),
        )
        .map(|_| OpStep::Next)
    }

    /// Coercing binary operations. Only register arithmetic observes the result.
    #[inline(never)]
    pub(super) fn op_binary(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
        operator: crate::BinaryOperator,
        lhs: Value,
        rhs: Value,
        record: bool,
    ) -> Result<OpStep, CommittedValueError> {
        let site = if operator == crate::BinaryOperator::Add {
            crate::arithmetic_dispatch::add_site(run.context, run.activation.frame())
        } else {
            None
        };
        let result = self.binary_operator_value(
            run.activation.stack(),
            run.context,
            operator,
            lhs,
            rhs,
            site,
        );
        run.commit_numeric(instr, result, record)
    }

    /// Unary numeric operations whose input requires conversion or BigInt.
    #[inline(never)]
    pub(super) fn op_unary_numeric(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
        operation: UnaryNumeric,
        value: Value,
    ) -> Result<OpStep, CommittedValueError> {
        let result =
            self.unary_numeric_value(run.activation.stack(), run.context, value, operation);
        run.commit_numeric(instr, result, instr.op != Op::BitwiseNot)
    }

    /// Loose equality can reenter JavaScript while converting an object.
    #[inline(never)]
    pub(super) fn op_loose_equal(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
        pair: crate::arithmetic_dispatch::LooseCoercion,
    ) -> Result<OpStep, CommittedValueError> {
        let eq = self.coerce_loose_equal(run.activation.stack(), run.context, pair)?;
        let result = Value::boolean(eq ^ (instr.op == Op::LooseNotEqual));
        run.write_result(instr.reg(0), result)
    }

    pub(super) fn op_for_in_keys(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let target = read_register(run.activation.frame(), instr.reg(1)).map_err(Fatal)?;
        let keys = self.for_in_keys(run.activation.stack(), run.context, target)?;
        run.write_result(instr.reg(0), keys)
    }

    pub(super) fn op_dynamic_import(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let (dst, spec, options) = instr.reg3();
        let promise = self.dynamic_import_value(
            run.context,
            run.activation.stack(),
            run.top_idx,
            spec,
            options,
        )?;
        run.write_result(dst, promise)
    }
}
