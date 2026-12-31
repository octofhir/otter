//! Execute calls against one admitted interpreter activation.
//!
//! # Contents
//! - Ordinary, constructor, spread, tail and forwarded argument calls.
//! - Method lookup, getter completion, intrinsic forwarding and call feedback.
//! - [native] probes passive builtins over live register arguments.
//!
//! # Invariants
//! The caller stays at its published PC until delivery. Only a synchronous
//! completion can advance the current run. A miss leaves the arguments
//! unconsumed. Getters and allocating targets require a fresh frame borrow.
//! Call admission uses the run's depth and observation policy. Interrupts
//! and realm state are always checked at the point of use.
//!
//! # See also
//! [crate::activation_stack] owns staged calls. [crate::method_ops] owns
//! builtin semantics. [crate::call_ops] owns shared invocation and construction.

#![forbid(unsafe_code)]

mod native;

use super::{
    CodeBlockInstruction, CommittedValueError, DispatchFrame, Fatal, Interpreter, JavaScript, Op,
    OpRun, OpStep, Value, VmError,
};
use crate::{
    argument_window::BytecodeArgumentWindow,
    feedback::OrdinaryCallTarget,
    method_ops::{MethodTarget, is_function_prototype_intrinsic_value},
    native_function::VmIntrinsicFunction,
    read_register,
};
use otter_bytecode::wordcode::{
    ArgumentRegisters, CallArguments, CallKind, CallOperands, MethodOperands,
};
use smallvec::SmallVec;

impl Interpreter {
    /// Stage ordinary calls and constructors. Forwarding can materialize
    /// arguments or invoke getters. Classify the resulting callee before
    /// any further reentry and publish the same scalar feedback as a call.
    #[inline(never)]
    pub(in crate::interp) fn op_call(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let op = instr.op;
        // A tail-call chain may never reach a back-edge.
        if op == Op::TailCall && self.interrupt.is_set() {
            return Err(JavaScript(VmError::Interrupted));
        }
        if run.tier.is_some()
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
            let target = if run.tier.is_some() {
                self.staged_bytecode_target(callee)
                    .or_else(|| self.native_call_target(callee))
            } else {
                None
            };
            (OpStep::Call, target)
        } else {
            self.stage_opcode_call(run, instr.call_operands(), op)
                .map_err(JavaScript)?
        };
        if let Some(target) = target {
            let _ = self.record_ordinary_call_feedback(run.function, instr.instruction_pc, target);
        }
        Ok(step)
    }

    /// `Op::CallMethodValue`.
    #[inline(never)]
    pub(in crate::interp) fn op_call_method_value(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let context = run.context;
        let function = run.function;
        let function_id = run.function_id;
        let operands = instr.method_operands();
        if run.tier.is_none() {
            return self.invoke_method(run, instr, operands);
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
        let step = self.invoke_method(run, instr, operands)?;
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

    /// Only a resolved native can complete here. Every JS callee enters the
    /// trampoline with its caller suspended at the original instruction.
    pub(in crate::interp) fn dispatch_register_call(
        &mut self,
        run: &mut OpRun<'_, '_>,
        callee: Value,
        kind: CallKind<Value>,
        dst: u16,
        args: ArgumentRegisters<'_>,
    ) -> Result<OpStep, VmError> {
        let receiver = match kind {
            CallKind::Plain => Some(Value::UNDEFINED),
            CallKind::Method(receiver) => Some(receiver),
            CallKind::Construct | CallKind::Super => None,
        };
        if let Some(receiver) = receiver
            && let Some(native) = callee.as_native_function()
            && run.allows_unobserved_call(self)
            && let Some(value) = native::probe(
                self,
                native,
                receiver,
                BytecodeArgumentWindow::new(run.activation.frame(), args),
                run.top_idx + 1,
            )?
        {
            self.work_budget_stats.record_native_calls(1);
            crate::write_register(run.activation.frame_mut(), dst, value)?;
            return Ok(OpStep::Next);
        }
        let activation = &mut *run.activation;
        activation.stage_call(callee, kind, dst, args)?;
        Ok(OpStep::Call)
    }

    /// Resolve live values once. Only scalar target evidence can escape
    /// staging. No code here interprets a variadic operand header.
    #[inline]
    fn stage_opcode_call(
        &mut self,
        run: &mut OpRun<'_, '_>,
        call: CallOperands<'_>,
        op: Op,
    ) -> Result<(OpStep, Option<OrdinaryCallTarget>), VmError> {
        let activation = &mut *run.activation;
        let frame = activation.frame();
        let callee = read_register(frame, call.callee)?;
        let kind = match call.kind {
            CallKind::Plain => CallKind::Plain,
            CallKind::Method(reg) => CallKind::Method(read_register(frame, reg)?),
            CallKind::Construct => CallKind::Construct,
            CallKind::Super => CallKind::Super,
        };
        let target = run
            .tier
            .and_then(|_| self.opcode_call_target(op, callee, kind));
        let dst = call.dst;
        match call.args {
            CallArguments::Spread(list) => {
                let args = read_register(frame, list)?;
                activation.stage_spread(callee, kind, dst, args, &self.gc_heap)?;
            }
            CallArguments::Tail(args) => {
                if self.can_replace_caller(activation, run.top_idx, callee) {
                    activation.stage_tail_call(callee, args)?;
                    self.finish_frame(activation.frame_mut());
                } else {
                    activation.stage_call(callee, CallKind::Plain, dst, args)?;
                }
            }
            CallArguments::Registers(args) => {
                if let CallKind::Method(receiver) = kind
                    && self.stage_forwarding_intrinsic(activation, callee, receiver, args, dst)?
                {
                    return Ok((OpStep::Call, target));
                }
                return Ok((
                    self.dispatch_register_call(run, callee, kind, dst, args)?,
                    target,
                ));
            }
        }
        Ok((OpStep::Call, target))
    }

    /// §15.10.3 PrepareForTailCall. Constructors and suspension owners must
    /// process the result. A Proxy must also retain its calling realm.
    fn can_replace_caller(
        &self,
        activation: &mut DispatchFrame<'_>,
        top_idx: usize,
        callee: Value,
    ) -> bool {
        let frame = activation.frame();
        if self.frame_has_suspension_owner(frame) || frame.is_construct() {
            return false;
        }
        if callee.as_proxy().is_none() {
            return true;
        }
        let realm = self.calling_realm(Some(frame));
        let below = top_idx.checked_sub(1);
        realm == self.calling_realm(below.map(|index| &activation.stack()[index]))
    }

    /// Stage `target(...)` in place of `target.apply(thisArg, argArray)` or
    /// `target.call(thisArg, ...args)` on the realm's intrinsics, when no step
    /// of the intrinsic is observable: `target` is callable and, for `apply`,
    /// `argArray` is nullish or a plain dense array, whose
    /// CreateListFromArrayLike is its elements. The call then takes one
    /// trampoline pass instead of a host frame and a second one. `false`
    /// stages nothing.
    fn stage_forwarding_intrinsic(
        &mut self,
        activation: &mut DispatchFrame<'_>,
        callee: Value,
        target: Value,
        args: ArgumentRegisters<'_>,
        dst: u16,
    ) -> Result<bool, VmError> {
        let Some(native) = callee.as_native_function() else {
            return Ok(false);
        };
        let apply = native.is_vm_intrinsic(
            &self.gc_heap,
            crate::native_function::VmIntrinsicFunction::FunctionPrototypeApply,
        );
        let call = !apply
            && native.is_vm_intrinsic(
                &self.gc_heap,
                crate::native_function::VmIntrinsicFunction::FunctionPrototypeCall,
            );
        if !(apply || call) || !self.is_callable_runtime(&target) {
            return Ok(false);
        }
        let window = BytecodeArgumentWindow::new(activation.frame(), args);
        let this_arg = window.argument(0)?;
        if call {
            activation.stage_call(
                target,
                CallKind::Method(this_arg),
                dst,
                args.without_receiver(),
            )?;
            return Ok(true);
        }
        if args.len() > 2 {
            return Ok(false);
        }
        let array_like = window.argument(1)?;
        if array_like.is_nullish() {
            activation.stage_call(
                target,
                CallKind::Method(this_arg),
                dst,
                ArgumentRegisters::Words(&[]),
            )?;
            return Ok(true);
        }
        let Some(array) = array_like.as_array() else {
            return Ok(false);
        };
        let staged = activation
            .stack()
            .stage_call_with(target, this_arg, None, Some(dst), |out| {
                crate::array::copy_plain_dense(array, &self.gc_heap, out)
                    .then_some(())
                    .ok_or(())
            });
        Ok(staged.is_ok())
    }

    /// Use the fetched method word for its operands and its property site.
    fn invoke_method(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instruction: CodeBlockInstruction<'_>,
        operands: MethodOperands<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let MethodOperands {
            dst,
            receiver: recv_reg,
            name: name_idx,
            args,
        } = operands;
        let context = run.context;
        let activation = &mut *run.activation;
        let caller = activation.frame();
        let recv_value = read_register(caller, recv_reg).map_err(Fatal)?;
        let property_slot = instruction.property_slot();
        if recv_value.is_nullish() {
            let name = context.string_constant_str(name_idx);
            return Err(JavaScript(self.nullish_read_error(&recv_value, name)));
        }
        let key = context
            .property_atom(name_idx)
            .ok_or(Fatal(VmError::InvalidOperand))?;
        let name = key.name();
        let resolved = if recv_value.is_array() || recv_value.is_map() || recv_value.is_set() {
            property_slot
                .and_then(|slot| slot.native().named_site())
                .and_then(|id| self.builtin_method_target(id, recv_value, key))
        } else {
            None
        };
        let hit = match resolved {
            Some(MethodTarget::Builtin(target, _)) => {
                let value = target.invoke(self, activation, context, recv_value, args)?;
                return run.write_result(dst, value);
            }
            Some(MethodTarget::Property(hit)) => hit,
            Some(MethodTarget::Parent(base)) => self.with_handle_scope(|vm, scope| {
                let owner = vm.scoped_value(scope, recv_value);
                vm.resolve_get(
                    activation.stack(),
                    Some(context),
                    base,
                    2,
                    owner,
                    &crate::VmPropertyKey::atom(key),
                )
            })?,
            None => self.load_method_target(
                activation.stack(),
                context,
                recv_reg,
                recv_value,
                property_slot,
                key,
            )?,
        };
        let method = match hit {
            crate::LoadHit::Value(value) => value,
            crate::LoadHit::Getter(getter) => {
                let receiver = read_register(activation.frame(), recv_reg).map_err(Fatal)?;
                self.run_callable_sync_rooted(
                    activation.stack(),
                    Some(context),
                    &getter,
                    receiver,
                    SmallVec::new(),
                )
                .map_err(CommittedValueError::completed_call)?
            }
        };
        if !self.is_callable_runtime(&method) {
            return Err(JavaScript(VmError::NotCallable));
        }
        // Intrinsic dispatch is authorized by the loaded function itself.
        // A shadowing method, including a getter result, wins over its name.
        let receiver = read_register(activation.frame(), recv_reg).map_err(Fatal)?;
        let mut resolved_intrinsic = |intrinsic| {
            if !self.is_callable_runtime(&receiver)
                || !is_function_prototype_intrinsic_value(method, &self.gc_heap, intrinsic)
            {
                return false;
            }
            if let Some(function) = run.tier
                && method.as_native_function().is_some()
            {
                self.record_resolved_call_feedback(
                    function,
                    instruction.instruction_pc,
                    method,
                    receiver,
                );
            }
            true
        };
        let arguments = BytecodeArgumentWindow::new(activation.frame(), args);
        match name {
            "call" if resolved_intrinsic(VmIntrinsicFunction::FunctionPrototypeCall) => {
                let this_value = arguments.argument(0).map_err(Fatal)?;
                activation
                    .stage_call(
                        receiver,
                        CallKind::Method(this_value),
                        dst,
                        args.without_receiver(),
                    )
                    .map_err(Fatal)?;
                Ok(OpStep::Call)
            }
            "apply" if resolved_intrinsic(VmIntrinsicFunction::FunctionPrototypeApply) => {
                let this_value = arguments.argument(0).map_err(Fatal)?;
                let list = arguments.argument(1).map_err(Fatal)?;
                self.stage_apply(activation, context, receiver, this_value, list, dst)?;
                Ok(OpStep::Call)
            }
            "bind" if resolved_intrinsic(VmIntrinsicFunction::FunctionPrototypeBind) => {
                let result = self.with_register_args(
                    activation.stack(),
                    receiver,
                    args,
                    |vm, stack, target, args| vm.bind_function(stack, context, target, args),
                )?;
                run.write_result(dst, result)
            }
            "toString" if resolved_intrinsic(VmIntrinsicFunction::FunctionPrototypeToString) => {
                run.write_result(dst, self.function_to_string(context, receiver)?)
            }
            _ => {
                let step = self
                    .dispatch_register_call(run, method, CallKind::Method(receiver), dst, args)
                    .map_err(Fatal)?;
                if matches!(step, OpStep::Call)
                    && let Some(function) = run.tier
                    && method.as_native_function().is_some()
                {
                    self.record_resolved_call_feedback(
                        function,
                        instruction.instruction_pc,
                        method,
                        receiver,
                    );
                }
                Ok(step)
            }
        }
    }
}
