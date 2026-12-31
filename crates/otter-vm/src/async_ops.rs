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

use crate::activation_stack::ActivationStack;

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
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        dst: u16,
        awaited: Value,
    ) -> Result<Value, CommittedValueError> {
        let invalid = || CommittedValueError::Fatal(VmError::InvalidOperand);
        self.with_handle_scope(|vm, scope| {
            let top = stack.len().checked_sub(1).ok_or_else(invalid)?;
            let owner = match vm.frame_suspension(&stack[top]) {
                Some(SuspensionOwner::Async(promise)) => Value::promise(promise),
                Some(SuspensionOwner::Generator(owner)) if owner.is_async(&vm.gc_heap) => {
                    Value::generator(owner)
                }
                _ => return Err(invalid()),
            };
            let owner = vm.scoped_value(scope, owner);
            let async_context = vm.scoped_value(scope, vm.async_context());
            let realm_id = vm.active_host_realm_id();
            let promise = if awaited.is_object_type() {
                Some(vm.await_promise_resolve(context, stack, awaited)?)
            } else {
                None
            };
            stack[top]
                .advance_pc()
                .map_err(CommittedValueError::Fatal)?;
            if let Some(owner) = vm.escape_scoped(owner).as_generator() {
                owner.set_async_state(
                    &mut vm.gc_heap,
                    crate::generator::AsyncGeneratorState::Awaiting,
                );
            }
            let settled = match promise {
                Some(promise) => promise.handle_settled(&mut vm.gc_heap),
                None => Some((awaited, true)),
            };
            if let Some(settled) = settled {
                vm.queue_async_resume(
                    stack,
                    context,
                    dst,
                    settled,
                    realm_id,
                    vm.escape_scoped(async_context),
                );
            } else {
                let promise = vm.scoped_value(scope, Value::promise(promise.ok_or_else(invalid)?));
                let frame = stack.pop().ok_or_else(invalid)?;
                let cold = vm.frame_detach_cold(frame);
                let frame = vm.park_active_frame(frame);
                let parked = crate::generator::alloc_parked_frame(&mut vm.gc_heap, frame, cold)
                    .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
                let promise = vm.escape_scoped(promise).as_promise().ok_or_else(invalid)?;
                let async_context = vm.escape_scoped(async_context);
                if let Some(job) = promise.perform_async_resume_then(
                    &mut vm.gc_heap,
                    parked,
                    dst,
                    Some(context.clone()),
                    async_context,
                    realm_id,
                ) {
                    vm.microtasks_mut().enqueue(job);
                }
            }
            let owner = vm.escape_scoped(owner);
            Ok(if owner.is_promise() {
                owner
            } else {
                Value::undefined()
            })
        })
    }

    /// Park the awaiting top frame and queue its resumption with an already
    /// known settlement `(value, fulfilled)`: the reaction job of an `await`
    /// whose promise is settled, without the promise or a managed parked
    /// frame in between.
    fn queue_async_resume(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        dst: u16,
        (value, fulfilled): (Value, bool),
        realm_id: u32,
        async_context: Value,
    ) {
        let parked = stack.pop().expect("top frame existed");
        let cold = self.frame_detach_cold(parked);
        let frame = Box::new(self.park_active_frame(parked));
        self.microtasks_mut().enqueue(crate::microtask::Microtask {
            callee: Value::undefined(),
            this_value: Value::undefined(),
            args: smallvec::smallvec![value],
            context: Some(context.clone()),
            realm_id,
            result_capability: None,
            kind: crate::microtask::MicrotaskKind::AsyncResume {
                frame,
                cold,
                await_dst: dst,
                fulfilled,
            },
            async_context,
        });
    }

    /// A rejected await injects the throw at the previous instruction.
    /// Seed before attaching the cold slot, so a malformed destination
    /// drops the detached state without leaving a live pool entry.
    #[allow(clippy::boxed_local)]
    pub(crate) fn run_async_resume(
        &mut self,
        context: &ExecutionContext,
        frame: Box<crate::frame_state::ParkedFrameState>,
        cold: Option<Box<crate::cold_frame::ColdFrame>>,
        await_dst: u16,
        fulfilled: bool,
        value: Value,
    ) -> Result<(), RunError> {
        let mut call = frame.into_prepared();
        if fulfilled {
            call.seed_register(await_dst, value)
                .map_err(RunError::bare)?;
        } else {
            call.resume = crate::prepared_call::ResumeInput::Throw(value);
        }
        let cold = cold.ok_or_else(|| RunError::bare(VmError::InvalidOperand))?;
        let owner = cold
            .suspension
            .ok_or_else(|| RunError::bare(VmError::InvalidOperand))?;
        self.prepared_attach_cold(&mut call, *cold);
        let mut stack = ActivationStack::new();
        stack.push(call);
        self.with_runtime_turn(&mut stack, |turn| {
            let (vm, stack) = turn.into_parts();
            if let SuspensionOwner::Generator(owner) = owner {
                // The generator lives in old space. Keep it traced after
                // dispatch drops its frame and before request settlement.
                return vm.with_handle_scope(|vm, scope| {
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
            vm.execute_prepared_call(Some(context), stack)
                .map(|_| ())
                .map_err(|error| RunError {
                    error,
                    frames: vm.snapshot_active_frames(context, usize::MAX),
                    detail: vm.take_error_detail(),
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_bytecode::Function;

    use crate::frame_state::ParkedFrameState;

    fn empty_context() -> ExecutionContext {
        ExecutionContext::from_module(
            crate::test_support::minimal_bytecode_module("async-ops-test.js"),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture")
    }

    fn function(registers: u16) -> Function {
        Function {
            locals: registers,
            ..Function::default()
        }
    }

    fn park_regular_async_frame(
        interp: &mut Interpreter,
        mut frame: crate::test_support::FrameFixture,
    ) -> (
        Box<ParkedFrameState>,
        Option<Box<crate::cold_frame::ColdFrame>>,
    ) {
        let result_promise = crate::promise_dispatch::pending_runtime_rooted(interp).unwrap();
        interp.frame_ensure_cold(&mut frame).suspension =
            Some(SuspensionOwner::Async(result_promise));
        let cold = interp.frame_detach_cold(&mut frame);
        let parked = Box::new(interp.park_active_frame(&frame));
        (parked, cold)
    }

    fn park_async_generator_frame(
        interp: &mut Interpreter,
        frame: crate::test_support::FrameFixture,
    ) -> (
        Box<ParkedFrameState>,
        Option<Box<crate::cold_frame::ColdFrame>>,
    ) {
        let parked = interp.park_active_frame(&frame);
        let owner = crate::generator::JsGenerator::new_with_prototype(
            &mut interp.gc_heap,
            parked,
            None,
            None,
        )
        .unwrap();
        owner.set_async(&mut interp.gc_heap, true);
        owner.install_owner_on_frame(&mut interp.gc_heap);
        let resume = owner.take_frame(&mut interp.gc_heap).unwrap();
        (resume.frame, resume.cold)
    }

    fn assert_invalid_resume_cleanup(interp: &Interpreter, error: RunError) {
        assert!(matches!(error.error, VmError::InvalidOperand));
        assert_eq!(interp.cold_frames().live_len(), 0);
    }

    #[test]
    fn async_resume_invalid_destination_releases_cold_record_and_window() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let context = empty_context();
        let frame = interp.test_frame_for_function(&function(1)).unwrap();
        let (parked, cold) = park_regular_async_frame(&mut interp, frame);

        assert_eq!(interp.cold_frames().live_len(), 0);

        let error = interp
            .run_async_resume(&context, parked, cold, 1, true, Value::number_i32(7))
            .unwrap_err();

        assert_invalid_resume_cleanup(&interp, error);
    }

    #[test]
    fn async_generator_resume_invalid_destination_releases_cold_record_and_window() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let context = empty_context();
        let frame = interp.test_frame_for_function(&function(1)).unwrap();
        let (parked, cold) = park_async_generator_frame(&mut interp, frame);

        assert_eq!(interp.cold_frames().live_len(), 0);

        let error = interp
            .run_async_resume(&context, parked, cold, 1, true, Value::number_i32(7))
            .unwrap_err();

        assert_invalid_resume_cleanup(&interp, error);
    }
}
