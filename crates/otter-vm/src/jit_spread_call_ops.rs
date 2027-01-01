//! VM services for resolved calls and spread transitions.
//!
//! # Contents
//! - Synchronous full-completion siblings for frame-pushing call/construct
//!   helpers.
//! - Scoped method lookup and non-allocating feedback probes shared with dispatch.
//! - Packed-operand dispatch for the spread call/construct stub.
//!
//! # Invariants
//! - Calls and constructions append to the current rooted activation stack;
//!   JIT code owns no parallel JS call semantics.
//! - No frame borrow survives reentrant completion; the destination is
//!   re-borrowed from the published stack afterwards.
//! - A compiled generic method call records its attempt before receiver or
//!   method lookup, matching interpreter dispatch and invalidating any stale
//!   cold-exit snapshot even when lookup throws.
//! - Resolved explicit-receiver and forwarded targets use the same bounded
//!   CodeBlock feedback and invalidate stale caller generations on target growth.
//! - Spread validation order matches interpreter dispatch. The call trampoline
//!   owns the live argument span from entry through completion; property lookup
//!   roots its receiver and arguments separately until the callee is resolved.
//!
//! # See also
//! - [`crate::arguments_object`] owns arguments construction.
//! - [`crate::forward_arguments`] reads published actuals.

use crate::native_abi::CommittedValueError;
use otter_bytecode::Op;
use smallvec::SmallVec;

use crate::{
    ExecutionContext, Interpreter, Value, VmError, activation_stack::ActivationStack,
    interp::helpers::is_constructor_runtime, read_register, write_register,
};

impl Interpreter {
    /// Resolve the callable of one published `CallMethodValue` site through
    /// the interpreter's method caches and record its method/call feedback.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn jit_runtime_resolve_method(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        function_id: u32,
        call_pc: u32,
        receiver_root: crate::Local<'_>,
        name_index: u32,
        args_len: usize,
    ) -> Result<Value, CommittedValueError> {
        let function = context
            .exec_function(function_id)
            .ok_or(VmError::InvalidOperand)
            .map_err(CommittedValueError::Fatal)?;
        let instruction = function
            .instr_at_index(call_pc as usize)
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        let (property, call) = instruction
            .begin_method()
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        let property_slot = Some(property);
        self.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Reentrant);
        let mut receiver = self.escape_scoped(receiver_root);
        if receiver.is_nullish() {
            let name = context
                .string_constant_str_for_function(function_id, name_index)
                .map(str::to_owned);
            return Err(CommittedValueError::JavaScript(
                self.nullish_read_error(&receiver, name.as_deref()),
            ));
        }
        let feedback_site = property_slot.and_then(|slot| slot.native().named_site());
        let capture_site =
            feedback_site.is_some_and(|site| !self.method_site_feedback_saturated(site));
        // The interpreter and compiled site share one data handler.
        // Preparing a miss can allocate, so every fallback resumes from
        // the receiver root.
        let mut method = Value::undefined();
        let mut capture = capture_site;
        if receiver.as_array().is_some()
            && let Some(site) = feedback_site
            && let Some((_, callable)) = self.cached_builtin(site, receiver).or_else(|| {
                let name = context.string_constant_str_for_function(function_id, name_index)?;
                self.resolve_builtin(site, receiver, name)
            })
        {
            method = callable;
            capture = false;
        }
        if method.is_undefined()
            && capture
            && let Some(site) = feedback_site
            && let Some(recorded) =
                self.recorded_method_call(site, property_slot, receiver, args_len)
        {
            method = recorded;
            capture = false;
        }
        let method_site = capture
            .then(|| self.method_site_for_receiver(context, function_id, name_index, &mut receiver))
            .flatten();
        // Shape migration may allocate and relocate the receiver. The
        // scoped receiver is the canonical root used by all resolution
        // steps below.
        self.set_scoped(receiver_root, receiver);
        if method.is_undefined()
            && let Some(slot) = property_slot
            && let Some(obj) = receiver.as_object()
        {
            method = self
                .resolve_method_ic(obj, slot, || {
                    context.property_atom_for_function(function_id, name_index)
                })
                .filter(|method| self.is_callable_runtime(method))
                .unwrap_or(Value::UNDEFINED);
            // A missed resolution may have prepared the receiver's chain,
            // which allocates.
            receiver = self.escape_scoped(receiver_root);
        }
        if method.is_undefined()
            && let Some(slot) = property_slot
            && let Some(key) = context.property_atom_for_function(function_id, name_index)
        {
            if let Some(found) = self
                .projected_load(slot, receiver, key)
                .and_then(crate::property_ic::LoadHit::value)
                && self.is_callable_runtime(&found)
            {
                method = found;
            }
            // Preparing a function's bag can relocate the receiver.
            receiver = self.escape_scoped(receiver_root);
        }
        if method.is_undefined() {
            let method_key = context
                .property_atom_for_function(function_id, name_index)
                .ok_or(VmError::InvalidOperand)
                .map_err(CommittedValueError::Fatal)?;
            receiver = self.escape_scoped(receiver_root);
            method = self
                .get_method_value_for_call(context, stack, receiver, method_key)?
                .unwrap_or_else(Value::undefined);
            receiver = self.escape_scoped(receiver_root);
        }
        if !self.is_callable_runtime(&method) {
            return Err(CommittedValueError::JavaScript(VmError::NotCallable));
        }

        // Match interpreter dispatch's resolved-target publication. A
        // target is recorded only when the pre-call receiver/holder shape
        // program names the exact data slot that produced this callable.
        // Accessors, proxies, exotic receivers, and deep chains therefore
        // remain unrecorded rather than weakening the generated guard.
        // A receiver no guard can describe gets no record, so without
        // saturation the site would repeat this capture on every call.
        if capture
            && method_site.is_none()
            && receiver.as_object().is_some()
            && let Some(feedback_site) = feedback_site
        {
            self.saturate_method_site_feedback(feedback_site);
        }
        if let (Some(feedback_site), Some(method_site)) = (feedback_site, method_site) {
            if let Some(target) = self.method_feedback_target(method, args_len) {
                self.publish_method_target(function, feedback_site, method_site, target);
            } else {
                self.saturate_method_site_feedback(feedback_site);
            }
        }
        // `f.call(thisArg, ...)` with the intrinsic `call` runs `f`: the
        // site records that target for the optimizing tier.
        let receiver = self.escape_scoped(receiver_root);
        if let Some(slot) = call
            && let Some(target) = self.function_prototype_call_target(method, receiver)
        {
            slot.record(target);
        }
        Ok(method)
    }

    /// The cached method of a shaped receiver whose resolution `site`
    /// already records, or `None` when the call would change its feedback.
    /// A recorded call skips the layout capture (chain migration, lookup and
    /// shape registration). Runs no user code and never allocates.
    pub(crate) fn recorded_method_call(
        &mut self,
        site: usize,
        property_slot: Option<crate::feedback::PropertyFeedbackSlot<'_>>,
        receiver: Value,
        args_len: usize,
    ) -> Option<Value> {
        let obj = receiver.as_object()?;
        if crate::object::keyed_shape(obj, &self.gc_heap).is_null() {
            return None;
        }
        // A miss that prepares a prototype may move obj. This feedback-only
        // check reads existing caches and leaves preparation to rooted lookup.
        let slot = property_slot?;
        let method = slot.probe_load(obj, &self.gc_heap)?;
        slot.record_hit();
        let recv_shape = crate::object::shape_id(obj, &self.gc_heap);
        let target = self.method_feedback_target(method, args_len)?;
        self.method_feedback_records(site, recv_shape, target)
            .then_some(method)
    }

    /// The identity a method-site distribution records for `method`.
    fn method_feedback_target(
        &self,
        method: Value,
        args_len: usize,
    ) -> Option<crate::interp::MethodFeedbackTarget> {
        if let Some(fid) = method.as_function().or_else(|| {
            method
                .as_closure(&self.gc_heap)
                .map(|closure| closure.function_id())
        }) {
            return Some(crate::interp::MethodFeedbackTarget::Function(fid));
        }
        let declaration = crate::jit_static_native::jit_static_call_target(
            method.as_native_function()?,
            &self.gc_heap,
        )?;
        (usize::from(declaration.argument_count) == args_len && !declaration.this_operand)
            .then_some(crate::interp::MethodFeedbackTarget::NativeLeaf(
                declaration.leaf_stub_id,
            ))
    }

    /// Complete one explicit-receiver call for a published compiled frame:
    /// the callee value is already resolved, so only call-target feedback and
    /// the canonical rooted call remain.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn jit_runtime_call_with_this_values(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        function_id: u32,
        call_pc: u32,
        callee: Value,
        receiver: Value,
        args: SmallVec<[Value; 8]>,
    ) -> Result<Value, VmError> {
        let function = context
            .exec_function(function_id)
            .ok_or(VmError::InvalidOperand)?;
        let instruction = function
            .instr_at_index(call_pc as usize)
            .ok_or(VmError::InvalidOperand)?;
        let call = instruction.begin_call();
        self.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Reentrant);
        self.jit_runtime_stats.jit_to_rust_call_transitions = self
            .jit_runtime_stats
            .jit_to_rust_call_transitions
            .saturating_add(1);
        if let Some(slot) = call
            && let Some(target) = self.resolved_call_target(callee, receiver)
        {
            slot.record(target);
        }
        self.run_callable_sync_rooted(stack, Some(context), &callee, receiver, args)
    }

    /// Complete one `new` for a published compiled frame whose site owns no
    /// generated construct edge: record the attempt and the resolved target so
    /// the site can settle, then run the canonical rooted construct.
    pub(crate) fn jit_runtime_construct_values(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        function_id: u32,
        call_pc: u32,
        callee: Value,
        args: SmallVec<[Value; 8]>,
    ) -> Result<Value, VmError> {
        let function = context
            .exec_function(function_id)
            .ok_or(VmError::InvalidOperand)?;
        let instruction = function
            .instr_at_index(call_pc as usize)
            .ok_or(VmError::InvalidOperand)?;
        let call = instruction.begin_call();
        self.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Reentrant);
        // §13.3.5.1.1 step 7 — `new` of a value without [[Construct]] throws,
        // exactly as the interpreter's `Op::New`; natives that are callable
        // but not constructors must never run as a construct.
        if !is_constructor_runtime(&callee, context, &self.gc_heap) {
            return Err(VmError::NotCallable);
        }
        self.jit_runtime_stats.jit_to_rust_call_transitions = self
            .jit_runtime_stats
            .jit_to_rust_call_transitions
            .saturating_add(1);
        if let Some(slot) = call
            && let Some(target) = self.staged_bytecode_target(callee)
        {
            slot.record(target);
        }
        let mut callee = callee;
        let mut new_target = callee;
        let mut args = args;
        self.observe_class_constructor_field_transitions_rooted(
            context,
            &mut callee,
            &mut new_target,
            &mut args,
        )?;
        self.run_construct_sync_rooted(stack, context, &callee, callee, args, 0)
    }

    /// Gather an evaluated spread list before synchronous reentry.
    fn spread_arguments(
        &self,
        stack: &ActivationStack,
        frame_index: usize,
        args_reg: u16,
    ) -> Result<SmallVec<[Value; 8]>, VmError> {
        let args_array = read_register(&stack[frame_index], args_reg)?
            .as_array()
            .ok_or(VmError::TypeMismatch)?;
        Ok(crate::array::with_elements(
            args_array,
            &self.gc_heap,
            |elements| elements.iter().collect(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn run_call_spread_full_regs(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame_index: usize,
        dst: u16,
        callee_reg: u16,
        this_reg: u16,
        args_reg: u16,
    ) -> Result<(), VmError> {
        let callee = read_register(&stack[frame_index], callee_reg)?;
        let this_value = read_register(&stack[frame_index], this_reg)?;
        let args = self.spread_arguments(stack, frame_index, args_reg)?;
        let result =
            self.run_callable_sync_rooted(stack, Some(context), &callee, this_value, args)?;
        let frame = &mut stack[frame_index];
        write_register(frame, dst, result)?;
        frame.advance_pc()?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn run_construct_spread_full_regs(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame_index: usize,
        dst: u16,
        callee_reg: u16,
        args_reg: u16,
        super_construct: bool,
    ) -> Result<(), VmError> {
        let callee = read_register(&stack[frame_index], callee_reg)?;
        if !is_constructor_runtime(&callee, context, &self.gc_heap) {
            return Err(VmError::NotCallable);
        }
        let new_target = if super_construct {
            {
                let target = stack[frame_index].new_target();
                if target.is_undefined() {
                    callee
                } else {
                    target
                }
            }
        } else {
            callee
        };
        let args = self.spread_arguments(stack, frame_index, args_reg)?;
        let origin = if super_construct {
            std::ptr::from_mut(&mut stack[frame_index]) as u64
        } else {
            0
        };
        let result =
            self.run_construct_sync_rooted(stack, context, &callee, new_target, args, origin)?;
        let frame = &mut stack[frame_index];
        write_register(frame, dst, result)?;
        frame.advance_pc()?;
        Ok(())
    }

    /// Complete one spread/call-family opcode for a published compiled frame.
    pub fn jit_runtime_spread_call_op(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame_index: usize,
        opcode: u8,
        arg0: u64,
        arg1: u64,
        arg2: u64,
    ) -> Result<(), VmError> {
        if frame_index + 1 != stack.len() {
            return Err(VmError::InvalidOperand);
        }
        self.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Reentrant);
        if matches!(
            opcode,
            value
                if value == Op::CallSpread as u8
                    || value == Op::NewSpread as u8
                    || value == Op::SuperConstructSpread as u8
        ) {
            self.jit_runtime_stats.jit_to_rust_call_transitions = self
                .jit_runtime_stats
                .jit_to_rust_call_transitions
                .saturating_add(1);
        }
        let saved_pc = stack[frame_index].pc;
        let lane = |packed: u64, index: usize| ((packed >> (index * 16)) & 0xffff) as u16;
        match opcode {
            value if value == Op::CallSpread as u8 => {
                self.run_call_spread_full_regs(
                    context,
                    stack,
                    frame_index,
                    lane(arg0, 0),
                    lane(arg0, 1),
                    lane(arg0, 2),
                    lane(arg0, 3),
                )?;
            }
            value if value == Op::NewSpread as u8 || value == Op::SuperConstructSpread as u8 => {
                self.run_construct_spread_full_regs(
                    context,
                    stack,
                    frame_index,
                    arg0 as u16,
                    arg1 as u16,
                    arg2 as u16,
                    value == Op::SuperConstructSpread as u8,
                )?;
            }
            _ => return Err(VmError::InvalidOperand),
        }
        stack[frame_index].pc = saved_pc;
        Ok(())
    }
}
