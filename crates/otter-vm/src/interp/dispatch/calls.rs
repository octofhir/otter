//! Execute calls against one admitted interpreter activation.
//!
//! # Contents
//! - Ordinary, constructor, spread, tail and forwarded argument calls.
//! - Method lookup, getter completion, intrinsic forwarding and call feedback.
//! - [native] probes passive builtins over live register arguments.
//!
//! # Invariants
//! The caller stays at its published PC until delivery. Only a synchronous
//! completion can advance the current run. Probe misses publish the same
//! arguments. Getters and allocating targets require a fresh frame borrow.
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
    activation_stack::StagedCall,
    method_ops::{Builtin, MethodTarget},
    native_function::VmIntrinsicFunction,
    read_register,
};
use otter_bytecode::wordcode::{CallAction, CallOperands, MethodOperands, RegisterList};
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
        let CallOperands {
            dst,
            callee: reg,
            action,
        } = instr.call_operands();
        let activation = &mut *run.activation;
        let frame = activation.frame();
        let read = |reg| read_register(frame, reg).map_err(JavaScript);
        let mut step = OpStep::Call;
        let (callee, receiver) = match action {
            CallAction::Invoke { receiver, args } => {
                let callee = read(reg)?;
                let receiver = receiver.map(read).transpose()?.unwrap_or(Value::UNDEFINED);
                step = self
                    .dispatch_register_call(run, callee, receiver, dst, args, None)
                    .map_err(JavaScript)?;
                (callee, receiver)
            }
            CallAction::Spread { receiver, array } => {
                let callee = read(reg)?;
                let receiver = read(receiver)?;
                let arguments = read(array)?;
                activation
                    .stage_spread(
                        StagedCall::invoke(callee, receiver, dst),
                        arguments,
                        &self.gc_heap,
                    )
                    .map_err(JavaScript)?;
                (callee, receiver)
            }
            CallAction::Tail(args) => {
                let callee = read(reg)?;
                if self.can_replace_caller(activation, run.top_idx, callee) {
                    activation
                        .stage_call(StagedCall::tail(callee), args)
                        .map_err(JavaScript)?;
                    self.finish_frame(activation.frame_mut());
                } else {
                    activation
                        .stage_call(StagedCall::invoke(callee, Value::UNDEFINED, dst), args)
                        .map_err(JavaScript)?;
                }
                (callee, Value::UNDEFINED)
            }
            CallAction::Construct { super_call, args } => {
                let callee = read(reg)?;
                let call = activation.constructor(callee, dst, super_call);
                activation.stage_call(call, args).map_err(JavaScript)?;
                (callee, Value::UNDEFINED)
            }
            CallAction::ConstructSpread { super_call, array } => {
                let callee = read(reg)?;
                let arguments = read(array)?;
                let call = activation.constructor(callee, dst, super_call);
                activation
                    .stage_spread(call, arguments, &self.gc_heap)
                    .map_err(JavaScript)?;
                (callee, Value::UNDEFINED)
            }
            CallAction::Forward { target, receiver } => {
                let callee = self.stage_forward_arguments(run, dst, reg, target, receiver)?;
                (callee, Value::UNDEFINED)
            }
        };
        let target = run
            .tier
            .and_then(|_| self.opcode_call_target(op, callee, receiver));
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
        if let Some((feedback_site, site, native_leaf)) = capture {
            let request = run.activation.stack().staged_target();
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
        receiver: Value,
        dst: u16,
        args: RegisterList<'_>,
        builtin: Option<Builtin>,
    ) -> Result<OpStep, VmError> {
        let call = StagedCall::invoke(callee, receiver, dst);
        let Some(native) = callee.as_native_function() else {
            run.activation.stage_call(call, args)?;
            return Ok(OpStep::Call);
        };
        if builtin.is_none()
            && native.is_vm_intrinsic(&self.gc_heap, VmIntrinsicFunction::FunctionPrototypeCall)
            && self.is_callable_runtime(&receiver)
        {
            let (first, rest) = args.split_receiver();
            let this = match first {
                Some(reg) => read_register(run.activation.frame(), reg)?,
                None => Value::UNDEFINED,
            };
            run.activation
                .stage_call(StagedCall::invoke(receiver, this, dst), rest)?;
            return Ok(OpStep::Call);
        }
        if !run.allows_unobserved_call(self) {
            run.activation.stage_call(call, args)?;
            return Ok(OpStep::Call);
        }
        let depth = run.top_idx + 1;
        let result = run.activation.call_registers(call, args, |args| {
            native::probe(self, native, receiver, args, depth, builtin)
        })?;
        match result {
            Some(value) => {
                self.work_budget_stats.record_native_calls(1);
                crate::write_register(run.activation.frame_mut(), dst, value)?;
                Ok(OpStep::Next)
            }
            None => Ok(OpStep::Call),
        }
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
        let resolved = if recv_value.is_array() || recv_value.is_map() || recv_value.is_set() {
            property_slot
                .and_then(|slot| slot.native().named_site())
                .and_then(|id| self.builtin_method_target(id, recv_value, key))
        } else {
            None
        };
        let hit = match resolved {
            Some(MethodTarget::Builtin(target, method)) => {
                return self
                    .dispatch_register_call(run, method, recv_value, dst, args, Some(target))
                    .map_err(Fatal);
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
        // Getters can move the receiver. Only the actual method value
        // determines invocation, even if the property has an intrinsic name.
        let receiver = read_register(activation.frame(), recv_reg).map_err(Fatal)?;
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
        self.dispatch_register_call(run, method, receiver, dst, args, None)
            .map_err(Fatal)
    }

    /// The compiler proved the only use of arguments is this forward. A
    /// materialized object still requires the real method, with all observable
    /// list reads performed by the published host frame.
    fn stage_forward_arguments(
        &mut self,
        run: &mut OpRun<'_, '_>,
        dst: u16,
        method_reg: u16,
        callee_reg: u16,
        this_reg: u16,
    ) -> Result<Value, CommittedValueError> {
        let activation = &mut *run.activation;
        let frame = activation.frame();
        let method = read_register(frame, method_reg).map_err(Fatal)?;
        let callee = read_register(frame, callee_reg).map_err(Fatal)?;
        let apply = crate::method_ops::is_function_prototype_intrinsic_value(
            method,
            &self.gc_heap,
            VmIntrinsicFunction::FunctionPrototypeApply,
        );
        if apply && !self.is_callable_runtime(&callee) {
            return Err(JavaScript(VmError::NotCallable));
        }
        let (method, callee, arguments) = if let Some(object) = frame.arguments_object() {
            (method, callee, Value::object(object))
        } else if apply {
            let receiver = read_register(frame, this_reg).map_err(Fatal)?;
            activation.stage_incoming(self, run.function, callee, receiver, dst)?;
            return Ok(callee);
        } else {
            let object = self
                .materialize_arguments(run.function, &mut activation.active_mut().map_err(Fatal)?)
                .map_err(JavaScript)?;
            // Materialization may have moved both call operands.
            let frame = activation.frame();
            (
                read_register(frame, method_reg).map_err(Fatal)?,
                read_register(frame, callee_reg).map_err(Fatal)?,
                object,
            )
        };
        let receiver = read_register(activation.frame(), this_reg).map_err(Fatal)?;
        activation
            .stack()
            .stage_call(method, callee, None, [receiver, arguments], Some(dst));
        Ok(if apply { callee } else { method })
    }
}
