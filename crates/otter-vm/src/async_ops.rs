//! Await suspension and microtask resumption for functions and generators.
//!
//! # Contents
//! - `Op::Await` parking for async functions and async generators.
//! - Microtask-driven async function and async-generator resume.
//!
//! # Invariants
//! - Resolve the awaited value at its source PC. Both async functions and
//!   generators park the successor and resume from a single microtask kind.
//! - The detached cold record owns the result promise or generator backlink.
//!   Resume seeds the packet before publication and before attaching cold state.
//! - Rejected awaits restore the successor PC and deliver the rejection
//!   to the interpreter turn at the original suspension instruction.
//!
//! # See also
//! - [`crate::microtask`]
//! - [`crate::promise_dispatch`]
//! - [`crate::interp::call_dispatch`]

#![forbid(unsafe_code)]

use crate::activation_stack::{ActivationStack, DispatchFrame};

use crate::frame_state::SuspensionOwner;
use crate::runtime_activation::CommittedValueError;
use crate::{ExecutionContext, Interpreter, RunError, Value, VmError};

impl Interpreter {
    /// §27.7.5.3 Await step 2 — `PromiseResolve(%Promise%, value)`.
    ///
    /// A native promise is returned as-is; any other value (including
    /// a user-defined thenable) is settled through a fresh promise's
    /// resolve function so thenables are adopted (§27.2.1.3.2) rather
    /// than awaited as opaque values.
    fn await_promise_resolve(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        value: Value,
    ) -> Result<crate::promise::JsPromiseHandle, CommittedValueError> {
        // §27.2.4.7 PromiseResolve — a promise is handed back as itself
        // only once its `constructor` proves to be this realm's; that read
        // is observable, and skipping it also skipped the ticks a
        // mismatched constructor costs.
        let promise = self.promise_resolve_value(stack, Some(context), value)?;
        promise
            .as_promise()
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))
    }

    /// Resolve at the original instruction so a throwing constructor getter
    /// sees the correct handler. Every successful await defers the continuation,
    /// including a primitive or an already settled native promise.
    pub(crate) fn do_await(
        &mut self,
        active: &mut DispatchFrame<'_>,
        context: &ExecutionContext,
        dst: u16,
        awaited: Value,
    ) -> Result<Value, CommittedValueError> {
        let invalid = || CommittedValueError::Fatal(VmError::InvalidOperand);
        self.with_handle_scope(|vm, scope| {
            match vm.frame_suspension(active.frame()) {
                Some(SuspensionOwner::Async(_)) => {}
                Some(SuspensionOwner::Generator(owner)) if owner.is_async(&vm.gc_heap) => {}
                _ => return Err(invalid()),
            }
            let async_context = vm.scoped_value(scope, vm.async_context());
            let realm_id = vm.active_host_realm_id();
            let promise = if awaited.is_object_type() {
                Some(vm.await_promise_resolve(context, active.stack(), awaited)?)
            } else {
                None
            };
            // PromiseResolve may run guest code. Read the forwarded owner
            // from the captured record. Publication below cannot collect.
            let frame = vm
                .suspend_activation(active)
                .map_err(CommittedValueError::Fatal)?;
            let result = match frame
                .cold
                .as_ref()
                .and_then(|cold| cold.suspension)
                .ok_or_else(invalid)?
            {
                SuspensionOwner::Async(promise) => Value::promise(promise),
                SuspensionOwner::Generator(owner) => {
                    owner.set_async_state(
                        &mut vm.gc_heap,
                        crate::generator::AsyncGeneratorState::Awaiting,
                    );
                    Value::UNDEFINED
                }
            };
            let async_context = vm.escape_scoped(async_context);
            let job = match promise {
                Some(promise) => promise.perform_async_resume_then(
                    &mut vm.gc_heap,
                    frame,
                    dst,
                    Some(context.clone()),
                    async_context,
                    realm_id,
                ),
                None => Some(crate::Microtask {
                    context: Some(context.clone()),
                    realm_id,
                    async_context,
                    kind: crate::MicrotaskKind::AsyncResume {
                        frame,
                        await_dst: dst,
                        outcome: Ok(awaited),
                    },
                }),
            };
            if let Some(job) = job {
                vm.microtasks_mut().enqueue(job);
            }
            Ok(result)
        })
    }

    /// A rejected await injects the throw at the previous instruction.
    /// Seed before attaching the cold slot, so a malformed destination
    /// drops the detached state without leaving a live pool entry.
    pub(crate) fn run_async_resume(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        mut call: crate::PreparedCall,
        await_dst: u16,
        outcome: Result<Value, Value>,
    ) -> Result<(), RunError> {
        match outcome {
            Ok(value) => call
                .seed_register(await_dst, value)
                .map_err(RunError::bare)?,
            Err(reason) => call.resume = crate::prepared_call::ResumeInput::Throw(reason),
        }
        let owner = call
            .cold
            .as_ref()
            .and_then(|cold| cold.suspension)
            .ok_or_else(|| RunError::bare(VmError::InvalidOperand))?;
        stack.push(call);
        if let SuspensionOwner::Generator(owner) = owner {
            // The generator lives in old space. Keep it traced after
            // dispatch drops its frame and before request settlement.
            return self.with_handle_scope(|vm, scope| {
                let _root = vm.scoped_value(scope, Value::generator(owner));
                owner.set_async_state(
                    &mut vm.gc_heap,
                    crate::generator::AsyncGeneratorState::Executing,
                );
                vm.finish_generator_dispatch(stack, context, &owner, true)
                    .map(|_| ())
                    .map_err(|error| error.into_run_error(vm))
            });
        }
        self.execute_prepared_call(Some(context), stack)
            .map(|_| ())
            .map_err(|error| RunError {
                error,
                frames: self.snapshot_active_frames(context, usize::MAX),
                detail: self.take_error_detail(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_context() -> ExecutionContext {
        ExecutionContext::from_module(
            crate::test_support::minimal_bytecode_module("async-ops-test.js"),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture")
    }

    #[test]
    fn invalid_resume_drops_the_detached_record_before_publication() {
        let mut vm = Interpreter::new().unwrap();
        let context = empty_context();
        let function = otter_bytecode::Function {
            locals: 1,
            ..Default::default()
        };
        let mut frame = vm.test_frame_for_function(&function).unwrap();
        let result = crate::promise_dispatch::pending_runtime_rooted(&mut vm).unwrap();
        vm.frame_ensure_cold(&mut frame).suspension = Some(SuspensionOwner::Async(result));
        let call = vm.park_active_frame(&mut frame);
        let mut stack = ActivationStack::new();
        let error = vm
            .run_async_resume(&mut stack, &context, *call, 1, Ok(Value::UNDEFINED))
            .unwrap_err();
        assert!(matches!(error.error, VmError::InvalidOperand));
        assert!(!stack.has_pending_call());
        assert_eq!(vm.cold_frames().live_len(), 0);
    }
}
