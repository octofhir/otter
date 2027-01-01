//! Interpreter entry and host entry into the common JavaScript stack.
//!
//! # Contents
//! - [`Transfer`] carries successful dispatch exits straight to the trampoline.
//! - [`interpreter_turn`] admits one published activation. Restored frames
//!   resume at their exact PC without a second logical entry.
//! - Restored parents hand off to their children before opcode execution.
//! - Resumption failures, explicit throws and opcode errors use the admitted
//!   body's exception table. An escaping value goes back to the trampoline.
//! - Lazy entry replaces the placeholder window after compilation, including
//!   when a reentrant prototype getter linked the body before its first opcode.
//! - asm.js linking borrows the exact source from the activation's chunk.
//!
//! # Invariants
//! An interpreter entry never dispatches its caller or child. Child requests
//! return to assembly after all Rust borrows end. No guest allocation or
//! reentry may separate a delivered throw from its handler or final result.
//! Body admission uses only executable metadata for a resumed frame.
//! Protocol completion consumes its continuation here
//! without entering opcode dispatch twice. The native chain stays published
//! during conversion and suspension cleanup. An activation waiting on a call it
//! staged stands at the staging instruction until the call completes.
//! Each physical turn resolves its source and executable before dispatch.
//! An active source stays live independently of cache replacement.
//! First-use allocation refusals retain their resource class and byte counts.
//! A completed Fatal pair propagates without another Error allocation.
//! StackOverflow is projected once by the published caller, interpreted or
//! compiled, because the rejected child never executed guest code.
//! A restored parent keeps its call PC until the queued child completes.
//! The queue alone identifies a waiting parent, including at PC zero.
//!
//! # See also
//! - [`super::dispatch`] for bytecode execution.
//! - [`crate::native_abi::call_trampoline`] for activation ownership.

#![cfg_attr(not(test), forbid(unsafe_code))]

use crate::runtime_activation::CommittedValueError::JavaScript;
use crate::{
    ActivationStack, CodeBlock, ExecutionContext, Interpreter, Value, VmError,
    activation_stack::{Delivery, DispatchFrame, Transfer},
    frame_state::SuspensionOwner,
    native_abi::{NativeFrameKind, NativeResultDomain, NativeResultPair, NativeResultStatus},
    prepared_call::ResumeInput,
    runtime_activation::CommittedValueError,
};
use Failure::Operation;

/// A guest throw already has a value and a source instruction. Only a
/// failed operation needs the VM's error disposition and materialization.
pub(super) enum Failure {
    Throw { value: Value, pc: u32 },
    Operation(CommittedValueError),
}

impl From<CommittedValueError> for Failure {
    fn from(error: CommittedValueError) -> Self {
        Self::Operation(error)
    }
}

/// Realm global holding the host's asm.js linker. A realm without it runs
/// every `"use asm"` body as ordinary JavaScript.
const ASM_LINKER_GLOBAL: &str = "__otterAsmLink";

/// Offer the `"use asm"` module the published `frame` runs to the realm's
/// asm.js linker as `(sourceText, functionId, stdlib, foreign, heap)`:
/// `Some` exports when it linked the module, `None` to run the body as
/// ordinary JavaScript.
fn link_asm_module(
    vm: &mut Interpreter,
    stack: &mut ActivationStack,
    context: &ExecutionContext,
    function_id: u32,
) -> Result<Option<Value>, VmError> {
    let Some(linker) = crate::object::get(vm.global_this(), &vm.gc_heap, ASM_LINKER_GLOBAL)
        .filter(|linker| linker.is_callable())
    else {
        return Ok(None);
    };
    let Some(source) = context.function_source_text(function_id) else {
        return Ok(None);
    };
    vm.with_handle_scope(|vm, scope| {
        let linker = vm.scoped_value(scope, linker);
        let source =
            crate::JsString::from_str(source, vm.gc_heap_mut()).map_err(crate::oom_to_vm)?;
        // Reacquire the relocated inputs after allocating the source.
        let active =
            crate::ActiveFrameRef::from_frame(stack.last().ok_or(VmError::InvalidOperand)?);
        let mut args: smallvec::SmallVec<[Value; 8]> = smallvec::SmallVec::new();
        args.push(Value::string(source));
        args.push(Value::number_i32(function_id as i32));
        for register in 0..3u16 {
            args.push(active.read(register).unwrap_or(Value::undefined()));
        }
        let linker = vm.escape_scoped(linker);
        let exports =
            vm.run_callable_sync_rooted(stack, Some(context), &linker, Value::undefined(), args)?;
        Ok((!exports.is_undefined()).then_some(exports))
    })
}

/// Consume one event while the machine owns the frame and actuals. A new
/// physical record alone can claim an input packet. A resumed outer frame
/// can already have a queued child, including at the first instruction.
pub(crate) fn interpreter_turn(
    vm: &mut Interpreter,
    active: &mut DispatchFrame<'_>,
    admitted: Option<&ExecutionContext>,
    delivery: Delivery,
    limit: u64,
) -> Result<Transfer, VmError> {
    let depth = active.depth();
    let top_idx = depth.checked_sub(1).ok_or(VmError::InvalidOperand)?;
    let entering = matches!(delivery, Delivery::New);
    let (input, cold, waiting) = active.stack().enter_frame(&delivery);
    if entering && depth as u64 > limit {
        return Ok(Transfer::DepthLimit);
    }
    if let Some(cold) = cold {
        debug_assert!(active.frame().cold.is_none());
        active.frame_mut().cold = Some(vm.cold_frames_mut().attach(cold));
    }
    if waiting {
        // Reconstruction validated the chain before publication. The caller
        // needs its body only when the child actually returns or throws.
        vm.poll_dispatch(depth)?;
        return Ok(Transfer::Call);
    }
    let function_id = active.frame().header.function_id;
    let invocation = entering && matches!(input, None | Some(ResumeInput::Call { .. }));
    let owner = vm.entry_owner(admitted, function_id)?;
    let context = &*owner;
    let mut failure = match delivery {
        Delivery::New => match input {
            // Await and yield park the successor. The throw belongs to the
            // suspension instruction, even at a handler boundary.
            Some(ResumeInput::Throw(value)) => Some(Failure::Throw {
                value,
                pc: active
                    .frame()
                    .pc
                    .checked_sub(1)
                    .ok_or(VmError::InvalidOperand)?,
            }),
            None | Some(ResumeInput::Call { .. } | ResumeInput::Restored) => None,
        },
        Delivery::Resume => None,
        Delivery::Tier { result, generation } => {
            if let Some(status) = result.validate(NativeResultDomain::Compiled) {
                vm.jit_code_registry
                    .note_completion(u64::from(generation), status);
            }
            // A cold inline exit has already resumed and completed this frame.
            if active.frame().header.kind == NativeFrameKind::Interpreter {
                return match result.validate(NativeResultDomain::Execution) {
                    Some(
                        NativeResultStatus::Success
                        | NativeResultStatus::Throw
                        | NativeResultStatus::Fatal,
                    ) => Ok(Transfer::Complete(result)),
                    _ => Err(VmError::InvalidOperand),
                };
            }
            if result.validate(NativeResultDomain::Execution) == Some(NativeResultStatus::Fatal) {
                return Ok(terminal_failure(vm, active, result));
            }
            match vm.complete_compiled_entry(active, context, result) {
                Ok(Some(value)) => return Ok(Transfer::Complete(NativeResultPair::success(value))),
                Ok(None) => None,
                Err(error) => Some(Operation(JavaScript(error))),
            }
        }
        Delivery::Returned { destination, value } => {
            match vm.resume_call(active, context, destination, value) {
                Ok(Some(transfer)) => return Ok(transfer),
                Ok(None) => None,
                Err(CommittedValueError::Fatal(error)) => return Err(error),
                Err(error) => Some(Operation(error)),
            }
        }
        Delivery::Thrown(value) => {
            vm.abandon_child(active.frame_mut());
            Some(Failure::Throw {
                value,
                pc: active.frame().pc,
            })
        }
        Delivery::Overflow(error) => {
            // A probe can reject a child before it claims its input packet.
            active.stack().discard_prepared();
            vm.abandon_child(active.frame_mut());
            Some(Operation(JavaScript(error)))
        }
        Delivery::Fatal(result) => return Ok(terminal_failure(vm, active, result)),
        Delivery::Invalid => return Err(VmError::InvalidOperand),
    };
    // Completed turns need no body. A tier fallback still owns this frame.
    // Get(new.target, "prototype") may have linked a lazy body after its
    // window was reserved. Transfer the existing receiver without replay.
    let frame = active.frame();
    let body = match context
        .body_slot(function_id)
        .map_err(|error| vm.err_resource(error))?
    {
        Some(body) if usize::from(body.register_count) <= frame.registers.len() => body.as_ref(),
        _ if !invocation || frame.header.pc != 0 => return Err(VmError::InvalidOperand),
        Some(_) if context.is_linked_lazy_body(function_id) => return Ok(Transfer::LazyTail),
        None if context.lazy_pending(function_id) => {
            let closure_context = frame
                .self_value()
                .as_closure(&vm.gc_heap)
                .map_or(Value::undefined(), |closure| closure.context(&vm.gc_heap));
            return match vm.compile_lazy_body(context, function_id, closure_context) {
                Ok(()) => Ok(Transfer::LazyTail),
                Err(VmError::Uncaught) => {
                    vm.frame_release_cold(active.frame_mut());
                    thrown(vm)
                }
                Err(error) => Err(error),
            };
        }
        _ => return Err(VmError::InvalidOperand),
    };
    if vm.jit_hook.is_some() {
        body.code
            .prepare_tier_feedback()
            .map_err(|error| vm.err_resource(error))?;
        if invocation {
            body.note_interpreted_entry();
        }
    }
    if invocation {
        vm.work_budget_stats.record_bytecode_calls(1);
        if (body.is_generator || body.is_async)
            && let Err(error) = vm.begin_suspendable_activation(active, body)
        {
            failure = Some(Operation(JavaScript(error)));
        }
        if vm.optimizing_tier_policy.has_retraining() {
            vm.begin_interpreted_retraining_activation(active.frame_mut());
        }
        if failure.is_none() && body.asm_module {
            match link_asm_module(vm, active.stack(), context, function_id) {
                Ok(Some(exports)) => {
                    vm.frame_release_cold(active.frame_mut());
                    return Ok(Transfer::Complete(NativeResultPair::success(exports)));
                }
                Ok(None) => {}
                Err(error) => failure = Some(Operation(JavaScript(error))),
            }
        }
        if failure.is_none() && vm.jit_hook.is_some() {
            match vm.prepare_compiled_entry(active.stack(), context) {
                Ok(Some(entry)) => return Ok(Transfer::Tier(entry)),
                Ok(None) => {}
                Err(error) => failure = Some(Operation(JavaScript(error))),
            }
        }
    }
    debug_assert!(active.stack().is_runtime_rooted_by(vm));
    loop {
        if let Some(error) = failure
            && let Some(result) = vm.route_exception(active, context, body, error)?
        {
            return Ok(Transfer::Complete(result));
        }
        debug_assert!(active.is_current());
        vm.poll_dispatch(depth)?;
        match vm.dispatch_ticks(context, body, active, top_idx) {
            Ok(transfer) => return Ok(transfer),
            Err(error) => failure = Some(error),
        }
    }
}

impl Interpreter {
    /// Poll each dispatch run, including handler entry and restored parents.
    /// Backedges and tail calls also poll inside the opcode stream.
    fn poll_dispatch(&mut self, depth: usize) -> Result<(), VmError> {
        if self.interrupt.is_set() {
            return Err(VmError::Interrupted);
        }
        let maximum = &mut self.work_budget_stats.max_stack_depth_observed;
        *maximum = (*maximum).max(u32::try_from(depth).unwrap_or(u32::MAX));
        Ok(())
    }

    /// A throw or stack refusal cancels any parked operation. A failed
    /// IteratorNext marks the iterator done before entering a local catch.
    fn abandon_child(&mut self, frame: &mut crate::Frame) {
        let Some(cold) = self.frame_cold_mut(frame) else {
            return;
        };
        if let Some(crate::frame_state::PendingProtocol::IteratorNext { iterator, .. }) =
            cold.protocol.take()
        {
            self.iterator_mark_done(iterator);
        }
    }

    /// One physical entry owns one handler lookup. A local catch keeps the
    /// frame and resumes dispatch. Only assembly may return to its caller.
    /// No collection occurs between obtaining the value and publishing it
    /// in the handler, the rejected promise or the native result.
    fn route_exception(
        &mut self,
        active: &mut DispatchFrame<'_>,
        context: &ExecutionContext,
        body: &CodeBlock,
        failure: Failure,
    ) -> Result<Option<NativeResultPair>, VmError> {
        let (value, pc, original) = match failure {
            Failure::Throw { value, pc } => (value, pc, None),
            Operation(CommittedValueError::Fatal(error)) => return Err(error),
            Operation(JavaScript(error)) => {
                let value = self.vm_error_to_throwable_with_stack_roots(
                    Some(context),
                    active.stack(),
                    &error,
                )?;
                (value, active.frame().pc, Some(error))
            }
        };
        // Return processing can fail after logical completion (e.g. an
        // invalid derived constructor return). Never catch in that frame
        // or inspect the physical caller in its place.
        if active.is_current() {
            if let Some(handler) = body.control_flow().handler_at(pc) {
                let frame = active.frame_mut();
                frame
                    .registers
                    .set(usize::from(handler.exception), value)
                    .ok_or(VmError::InvalidOperand)?;
                frame.pc = handler.target;
                self.clear_throw_provenance();
                return Ok(None);
            }
            let suspension = self.finish_frame(active.complete());
            if let Some(SuspensionOwner::Async(promise)) = suspension {
                // §27.7.5.3. Keep the promise in this invocation's handle
                // scope across reaction scheduling, including nested entries.
                return self.with_handle_scope(|vm, scope| {
                    let result = vm.scoped_value(scope, Value::promise(promise));
                    crate::promise_dispatch::reject_promise(vm, promise, value, Some(context));
                    vm.clear_throw_provenance();
                    Ok(Some(NativeResultPair::success(vm.escape_scoped(result))))
                });
            }
        }
        // Logical completion leaves the physical frame and source PC
        // published until the trampoline receives this result.
        self.record_throw_site();
        if let Some(error @ (VmError::OutOfMemory { .. } | VmError::JsonError)) = original {
            self.settle_throw_provenance(context);
            return Err(error);
        }
        Ok(Some(NativeResultPair::throw_value(value)))
    }
}

fn thrown(vm: &mut Interpreter) -> Result<Transfer, VmError> {
    let exception = vm
        .take_pending_uncaught_throw()
        .ok_or(VmError::InvalidOperand)?;
    Ok(Transfer::Complete(NativeResultPair::throw_value(exception)))
}

/// Preserve the original fatal error slot. There is no JS exception to rebuild.
fn terminal_failure(
    vm: &mut Interpreter,
    active: &mut DispatchFrame<'_>,
    result: NativeResultPair,
) -> Transfer {
    let _ = vm.take_pending_uncaught_throw();
    active.stack().discard_prepared();
    vm.frame_release_cold(active.frame_mut());
    Transfer::Complete(result)
}

#[cfg(test)]
#[path = "call_dispatch_tests.rs"]
mod tests;
