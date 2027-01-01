//! Argument forwarding from a published compiled caller.
//!
//! # Contents
//! - Staging from the current exact actual list and mapped parameter bindings.
//! - Committed boxed-value completion with pure exception results.
//!
//! # Invariants
//! - Committed completion roots explicit operands before allocation or reentry.
//! - Frame and window pointers remain engine-private and are validated before use.
//! - Callee frame construction and missing formals belong to its entry; forwarding
//!   never creates or initializes a private callee window.
//!
//! # See also
//! - [`crate::forward_arguments`] — source semantics and mapped bindings.

#![forbid(unsafe_code)]

use super::RuntimeCall;

use crate::{CommittedValueError, Interpreter, Value, VmError, VmIntrinsicFunction};
use CommittedValueError::{Fatal, JavaScript};
use otter_bytecode::ArgumentBindingStorage;
use smallvec::SmallVec;

impl RuntimeCall<'_> {
    /// Resolve one forwarded call from `[method, callee, receiver, register
    /// bindings…, formals context]` into its callee, receiver and actuals.
    /// Register bindings follow the immutable CodeBlock mapping order; the
    /// trailing context word is present exactly when a mapped formal is
    /// context-held. The caller stages the result before any allocation.
    pub fn stage_forward_values(
        &mut self,
        values: &[Value],
    ) -> Result<(Value, Value, SmallVec<[Value; 8]>), CommittedValueError> {
        let context = &self.source.context;
        let pc = self.pc();
        let function = context
            .exec_function(self.function_id())
            .ok_or(Fatal(VmError::InvalidOperand))?;
        let instruction = function
            .instr_at_index(pc as usize)
            .ok_or(Fatal(VmError::InvalidOperand))?;
        let &[method, target, receiver, ref words @ ..] = values else {
            return Err(Fatal(VmError::InvalidOperand));
        };
        if function.op(instruction) != otter_bytecode::Op::CallForwardArguments {
            return Err(Fatal(VmError::InvalidOperand));
        }
        let mut active = self.frame.published(self.stack.get_mut()).map_err(Fatal)?;
        let mut registers = 0;
        let mut environment = None;
        for (_, storage) in function.forwarded_argument_bindings() {
            match storage {
                ArgumentBindingStorage::Register { .. } => registers += 1,
                ArgumentBindingStorage::Context { reg, .. } => environment = Some(reg),
            }
        }
        if words.len() != registers + usize::from(environment.is_some()) {
            return Err(Fatal(VmError::InvalidOperand));
        }
        let mut frame = active.active_mut().map_err(Fatal)?;
        let vm = self.vm.get_mut();
        let call = instruction.begin_call();
        vm.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Reentrant);
        let apply = crate::method_ops::is_function_prototype_intrinsic_value(
            method,
            &vm.gc_heap,
            VmIntrinsicFunction::FunctionPrototypeApply,
        );
        let mut bindings = words[..registers].iter().copied();
        let result = if apply {
            if !vm.is_callable_runtime(&target) {
                return Err(JavaScript(VmError::NotCallable));
            }
            if let Some(object) = frame.as_ref().native_arguments_object() {
                // Getters may move both the target and receiver. The frame
                // already owns the object, and no binding word is needed.
                vm.with_handle_scope(|vm, scope| {
                    let target = vm.scoped_value(scope, target);
                    let receiver = vm.scoped_value(scope, receiver);
                    let args = vm.create_list_from_array_like(
                        active.stack(),
                        context,
                        Value::object(object),
                    )?;
                    Ok::<_, CommittedValueError>((
                        vm.escape_scoped(target),
                        vm.escape_scoped(receiver),
                        args,
                    ))
                })?
            } else {
                let mut args = SmallVec::new();
                Interpreter::forward_actuals(function, &frame.as_ref(), &mut args, |storage| {
                    vm.live_argument_binding(storage, |_| match storage {
                        ArgumentBindingStorage::Register { .. } => {
                            bindings.next().ok_or(VmError::InvalidOperand)
                        }
                        ArgumentBindingStorage::Context { .. } => {
                            words.get(registers).copied().ok_or(VmError::InvalidOperand)
                        }
                    })
                    .map_err(Fatal)
                })?;
                (target, receiver, args)
            }
        } else {
            // A shadowed method receives the unique exotic object. Publish
            // current aliases before allocation using the admitted frame.
            for (_, storage) in function.forwarded_argument_bindings() {
                if let ArgumentBindingStorage::Register { reg } = storage {
                    frame
                        .write(reg, bindings.next().ok_or(Fatal(VmError::InvalidOperand))?)
                        .map_err(Fatal)?;
                }
            }
            if let Some(reg) = environment {
                frame.write(reg, words[registers]).map_err(Fatal)?;
            }
            vm.with_handle_scope(|vm, scope| {
                let method = vm.scoped_value(scope, method);
                let target = vm.scoped_value(scope, target);
                let receiver = vm.scoped_value(scope, receiver);
                let object = vm
                    .materialize_arguments(function, &mut frame)
                    .map_err(JavaScript)?;
                Ok::<_, CommittedValueError>((
                    vm.escape_scoped(method),
                    vm.escape_scoped(target),
                    smallvec::smallvec![vm.escape_scoped(receiver), object],
                ))
            })?
        };
        vm.jit_runtime_stats.jit_to_rust_call_transitions = vm
            .jit_runtime_stats
            .jit_to_rust_call_transitions
            .saturating_add(1);
        if let Some(slot) = call
            && let Some(target) = vm.resolved_call_target(result.0, Value::UNDEFINED)
        {
            slot.record(target);
        }
        Ok(result)
    }
}
