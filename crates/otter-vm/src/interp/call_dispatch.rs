//! Interpreter entry and host entry into the common JavaScript stack.
//!
//! # Contents
//! - [`DispatchOutcome`] returns completion or a pending call to assembly.
//! - [`interpreter_entry`] executes one published activation.
//! - Host invocation publishes one shared execution context for its extent.
//! - asm.js linking borrows the exact source from the activation's chunk.
//!
//! # Invariants
//! An interpreter entry never dispatches its caller or child. Child requests
//! return to assembly after all Rust borrows end. A resumed payload is homed
//! before allocation. The native frame chain stays published throughout error
//! conversion and suspension cleanup. An activation waiting on a call it
//! staged stands at the staging instruction until the call completes.
//! First-use allocation refusals retain their resource class and byte counts.
//! A completed Fatal pair propagates without another Error allocation.
//! StackOverflow is projected once by the published caller, interpreted or
//! compiled, because the rejected child never executed guest code.
//! Restored parents retain their call PC and resume flag until their queued
//! child completes; an entry's placeholder completion cannot advance them.
//!
//! # See also
//! - [`super::dispatch`] for bytecode execution.
//! - [`crate::native_abi::call_trampoline`] for activation ownership.

use crate::{
    ActivationFloor, ActivationStack, ExecutionContext, Interpreter, Value, VmError,
    jit::VmRuntimeActivation,
    native_abi::{
        JitCtx, NativeResultDomain, NativeResultPair, NativeResultStatus, VmThread, call_trampoline,
    },
};

pub(crate) enum DispatchOutcome {
    Returned(Value),
    Call,
    Tier(usize),
    /// An operation already completed with a terminal failure. Detail and
    /// frames stay in the canonical interpreter owner; no Error is rebuilt.
    Fatal(VmError),
}

/// The activation an interpreter entry dispatches: its published record and
/// the CodeBlock the entry resolved for it in the entry's owner context.
#[derive(Clone, Copy)]
pub(crate) struct EnteredActivation<'a> {
    pub(crate) frame: *mut crate::native_abi::Frame,
    pub(crate) function: &'a crate::CodeBlock,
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
    stack: &mut crate::activation_stack::ActivationStack,
    context: &crate::ExecutionContext,
    frame: *mut crate::native_abi::Frame,
) -> Result<Option<Value>, VmError> {
    let Some(linker) = crate::object::get(vm.global_this.get(), &vm.gc_heap, ASM_LINKER_GLOBAL)
        .filter(|linker| linker.is_callable())
    else {
        return Ok(None);
    };
    let function_id = unsafe { (*frame).header.function_id };
    let Some(source) = context.function_source_text(function_id) else {
        return Ok(None);
    };
    vm.with_handle_scope(|vm, scope| {
        let linker = vm.scoped_value(scope, linker);
        let source =
            crate::JsString::from_str(source, vm.gc_heap_mut()).map_err(crate::oom_to_vm)?;
        // SAFETY: the original activation stays published and its
        // collector-rewritten registers are read after allocating the source.
        let active = unsafe { crate::ActiveFrameMut::from_ptr(frame) }
            .map_err(|_| VmError::InvalidOperand)?;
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

pub(crate) extern "C" fn interpreter_entry(ctx: *mut JitCtx) -> NativeResultPair {
    interpreter_turn(ctx, true)
}

pub(crate) extern "C" fn interpreter_resume_entry(ctx: *mut JitCtx) -> NativeResultPair {
    interpreter_turn(ctx, false)
}

fn tier_request(ctx: &mut JitCtx, entry: usize) -> NativeResultPair {
    ctx.pending_call = crate::native_abi::CallRequest::EMPTY;
    ctx.pending_call.entry = entry as u64;
    ctx.pending_call.header.flags = crate::native_abi::NativeFrameFlags::from_bits(
        crate::native_abi::NativeFrameFlags::TIER_ENTRY,
    );
    NativeResultPair::continue_execution()
}

fn interpreter_turn(ctx: *mut JitCtx, entering: bool) -> NativeResultPair {
    // SAFETY: the trampoline retains this context, its services and its frame.
    let ctx = unsafe { &mut *ctx };
    let Some(activation) = ctx.checked_activation().copied() else {
        return NativeResultPair::fatal_internal();
    };
    let frame = ctx.native_frame;
    if frame.is_null() {
        return NativeResultPair::fatal_internal();
    }
    let function_id = unsafe { (*frame).header.function_id };
    // The published bytecode owner, and the activation's CodeBlock once an
    // earlier entry resolved it, from the isolate's owner cache at their
    // stable addresses; a first entry resolves and caches them.
    let cached =
        unsafe { activation.vm.as_ref() }.and_then(|vm| vm.owner_cache.borrow().entry(function_id));
    let (owner, cached_function) = match cached {
        Some(entry) => entry,
        None => {
            let Some(owner) = (unsafe { activation.owner_context(function_id) }) else {
                return NativeResultPair::fatal_internal();
            };
            let Some(vm) = (unsafe { activation.vm.as_ref() }) else {
                return NativeResultPair::fatal_internal();
            };
            let owner = vm
                .owner_cache
                .borrow_mut()
                .insert(function_id, ExecutionContext::clone(&owner));
            (owner, std::ptr::null())
        }
    };
    // SAFETY: a cached owner keeps its address until no execution is in
    // progress, which outlives this entry; its chunk owns the CodeBlock.
    let context: &ExecutionContext = unsafe { &*owner };
    let cached_function = unsafe { cached_function.as_ref() };
    let Some(vm) = (unsafe { activation.vm.as_mut() }) else {
        return NativeResultPair::fatal_internal();
    };
    let Some(stack) = (unsafe { activation.stack.as_mut() }) else {
        return NativeResultPair::fatal_internal();
    };
    let fresh_entry = entering;
    if fresh_entry {
        stack.clear_completion();
    }
    // The trampoline copied any staged request span before this entry.
    stack.clear_staged();
    let resume = if fresh_entry && stack.has_prepared_call() {
        stack.consume_pending()
    } else {
        crate::prepared_call::ResumeInput::Normal
    };
    let frame = ctx.native_frame;
    let depth = unsafe { crate::native_abi::Frame::logical_depth(frame) };
    let floor = ActivationFloor::at_depth(depth as usize - 1);
    let completion = ctx.completion;
    let destination = ctx.completion_destination;
    let generation = ctx.completion_generation;
    ctx.completion = NativeResultPair::success(Value::UNDEFINED);
    ctx.completion_destination = u32::MAX;
    ctx.completion_generation = 0;
    let tier_completion = destination == crate::native_abi::TIER_COMPLETION_DESTINATION;
    let park_error = move |vm: &mut Interpreter, ctx: &mut JitCtx, error| {
        vm.pending_uncaught_throw = None;
        // SAFETY: this activation and the trampoline's error slot remain
        // published through entry refusal and dispatch failure alike.
        vm.frame_release_cold(unsafe { &mut *frame });
        if let Some(slot) = unsafe { ctx.error.as_mut() } {
            *slot = Some(error);
        }
    };
    let fatal = |vm: &mut Interpreter, ctx: &mut JitCtx, error| {
        park_error(vm, ctx, error);
        NativeResultPair::fatal_internal()
    };
    // The trampoline already published this frame, so its logical depth
    // includes the callee. Refuse before compilation or any guest effects.
    if fresh_entry && !tier_completion && u64::from(depth) > ctx.generated_depth_limit {
        let limit = vm.max_stack_depth;
        park_error(vm, ctx, VmError::StackOverflow { limit });
        return NativeResultPair::stack_overflow();
    }
    // The first entry of a lazy record compiles its body, then enters the
    // body in this activation's place.
    if fresh_entry
        && !tier_completion
        && matches!(resume, crate::prepared_call::ResumeInput::Normal)
        && unsafe { (*frame).header.pc } == 0
        && unsafe { (*frame).header.kind } == crate::native_abi::NativeFrameKind::Interpreter
        && cached_function.is_none()
        && context.lazy_pending(function_id)
    {
        return enter_lazy_body(ctx, vm, stack, context, frame);
    }
    // The activation's CodeBlock, resolved once for every entry decision
    // below and for the dispatch run itself.
    let function =
        if unsafe { (*frame).header.kind } != crate::native_abi::NativeFrameKind::Interpreter {
            None
        } else if cached_function.is_some() {
            cached_function
        } else {
            let function = match context.try_exec_function(function_id) {
                Ok(function) => function,
                Err(error) => return fatal(vm, ctx, vm.err_resource(error)),
            };
            if let Some(function) = function {
                vm.owner_cache
                    .borrow_mut()
                    .set_code_block(function_id, function);
            }
            function
        };
    if tier_completion && let Some(status) = completion.validate(NativeResultDomain::Compiled) {
        vm.jit_code_registry
            .note_completion(u64::from(generation), status);
    }
    if tier_completion
        && unsafe { (*frame).header.kind } == crate::native_abi::NativeFrameKind::Interpreter
    {
        // A cold inline deopt already resumed and completed this activation.
        // Its generated exit returns the committed completion to assembly.
        return if completion
            .validate(NativeResultDomain::Execution)
            .is_some_and(|status| {
                matches!(
                    status,
                    NativeResultStatus::Success
                        | NativeResultStatus::Throw
                        | NativeResultStatus::Fatal
                )
            }) {
            completion
        } else {
            NativeResultPair::fatal_internal()
        };
    }
    // Final failures must never retry exception allocation.
    if completion.validate(NativeResultDomain::Execution) == Some(NativeResultStatus::Fatal) {
        vm.pending_uncaught_throw = None;
        vm.frame_release_cold(unsafe { &mut *frame });
        return completion;
    }
    // A call this activation staged has completed. The activation stands
    // at the staging instruction; a call instruction moves past it on a
    // normal completion. Only a frame waiting on its call carries the bit.
    let awaiting_child = stack.has_prepared_call();
    let advance_on_resume = !awaiting_child && !tier_completion && {
        let header = unsafe { &mut (*frame).header };
        let staged_past = header
            .flags
            .contains(crate::native_abi::NativeFrameFlags::ADVANCE_ON_RESUME);
        header.flags = header
            .flags
            .without(crate::native_abi::NativeFrameFlags::ADVANCE_ON_RESUME);
        staged_past
    };
    let resume_error = if awaiting_child {
        // Inline reconstruction queues the child before entering its waiting
        // parent. This entry's initial completion carries no child result.
        None
    } else if tier_completion {
        match vm.complete_compiled_entry(stack, context, floor, completion) {
            Ok(Some(value)) => return NativeResultPair::success(value),
            Ok(None) => None,
            Err(error) => Some(error),
        }
    } else {
        match completion.validate(NativeResultDomain::Execution) {
            Some(NativeResultStatus::Success) => {
                if destination != u32::MAX {
                    // SAFETY: the published record and its register window
                    // are live for this whole entry.
                    let registers = unsafe { &mut (*frame).registers };
                    if registers
                        .set(destination as usize, completion.payload_value())
                        .is_none()
                    {
                        return NativeResultPair::fatal_internal();
                    }
                }
                if advance_on_resume {
                    let header = unsafe { &mut (*frame).header };
                    let Some(next) = header.pc.checked_add(1) else {
                        return NativeResultPair::fatal_internal();
                    };
                    header.pc = next;
                }
                None
            }
            Some(NativeResultStatus::Throw) => {
                vm.set_pending_uncaught_throw(completion.payload_value());
                vm.abandon_pending_ladders(unsafe { &mut *frame });
                Some(VmError::Uncaught)
            }
            Some(NativeResultStatus::StackOverflow) => Some(
                unsafe { ctx.error.as_mut() }
                    .and_then(Option::take)
                    .unwrap_or(VmError::InvalidOperand),
            ),
            _ => Some(VmError::InvalidOperand),
        }
    };
    let mut resume_error = resume_error;
    let mut resume_site = crate::activation_stack::ThrowSite::Instruction;
    if let crate::prepared_call::ResumeInput::Throw(reason) = resume {
        // The thrown value unwinds the resumed body like any throw: a
        // handler may consume or replace it, so only the completion that
        // escapes the body reaches the resumer. The body is parked past its
        // `Await` or `GeneratorStart`.
        vm.set_pending_uncaught_throw(reason);
        resume_error = Some(VmError::Uncaught);
        resume_site = crate::activation_stack::ThrowSite::AfterCall;
    }
    // A first entry is the only interpreter entry that starts at PC zero:
    // every resumed caller stands at or past its call. The CodeBlock's entry
    // shape decides the rest of the first-entry work.
    if fresh_entry && !tier_completion && unsafe { (*frame).header.pc } == 0 {
        vm.record_runtime_bytecode_call();
        if vm.jit_hook.is_some()
            && let Some(function) = function
        {
            function.note_interpreted_entry();
        }
        let suspendable =
            function.is_some_and(|function| function.is_generator || function.is_async);
        if suspendable
            && resume_error.is_none()
            && let Some(function) = function
            && let Err(error) = vm.begin_suspendable_activation(stack, context, function)
        {
            resume_error = Some(error);
        }
        if vm.optimizing_tier_policy.has_retraining() {
            vm.begin_interpreted_retraining_activation(unsafe { &mut *frame });
        }
        // A `"use asm"` module offers itself to the host linker once per
        // entry: linked exports replace the body's completion.
        if resume_error.is_none() && function.is_some_and(|function| function.asm_module) {
            match link_asm_module(vm, stack, context, frame) {
                Ok(Some(exports)) => {
                    vm.frame_release_cold(unsafe { &mut *frame });
                    return NativeResultPair::success(exports);
                }
                Ok(None) => {}
                Err(error) => resume_error = Some(error),
            }
        }
    }
    // A compiled body that side-exited at its entry resumes here at PC zero;
    // entering it again in the same turn would repeat that exit forever.
    if fresh_entry
        && !tier_completion
        && resume_error.is_none()
        && vm.jit_hook.is_some()
        && !stack.has_prepared_call()
    {
        match vm.prepare_compiled_entry(stack, context) {
            Ok(Some(entry)) => return tier_request(ctx, entry),
            Ok(None) => {}
            Err(error) => resume_error = Some(error),
        }
    }
    // A tier completion may have rebuilt the activation; dispatch then finds
    // it on the chain.
    let entered = function
        .filter(|_| !tier_completion)
        .map(|function| EnteredActivation { frame, function });
    match vm.dispatch_current_activation(context, entered, stack, floor, resume_error, resume_site)
    {
        Ok(DispatchOutcome::Call) => {
            if stack.take_request_into(&mut ctx.pending_call) {
                return NativeResultPair::continue_execution();
            }
            match stack.pending_packet() {
                Some(packet) => {
                    ctx.pending_call = packet;
                    NativeResultPair::continue_execution()
                }
                None => NativeResultPair::fatal_internal(),
            }
        }
        Ok(DispatchOutcome::Tier(entry)) => tier_request(ctx, entry),
        Ok(DispatchOutcome::Returned(value)) => NativeResultPair::success(value),
        Err(VmError::Uncaught) => match vm.take_pending_uncaught_throw() {
            Some(exception) => NativeResultPair::throw_value(exception),
            None => NativeResultPair::fatal_internal(),
        },
        Ok(DispatchOutcome::Fatal(error)) | Err(error) => fatal(vm, ctx, error),
    }
}

/// Compile the body of the lazy record the published `frame` was entered
/// for, then re-enter the same call — callee, receiver, `new.target`,
/// actual arguments and construction state — as a tail call, so the
/// trampoline builds the body's own frame in this one's place.
fn enter_lazy_body(
    ctx: &mut JitCtx,
    vm: &mut Interpreter,
    stack: &mut ActivationStack,
    context: &ExecutionContext,
    frame: *mut crate::native_abi::Frame,
) -> NativeResultPair {
    // SAFETY: the trampoline published this frame for the whole entry.
    let record = unsafe { &mut *frame };
    let function_id = record.header.function_id;
    let callee = record.self_value();
    let closure_context = callee
        .as_closure(&vm.gc_heap)
        .map_or(Value::undefined(), |closure| closure.context(&vm.gc_heap));
    if let Err(error) = vm.compile_lazy_body(context, function_id, closure_context) {
        vm.frame_release_cold(record);
        return match error {
            VmError::Uncaught => match vm.take_pending_uncaught_throw() {
                Some(exception) => NativeResultPair::throw_value(exception),
                None => NativeResultPair::fatal_internal(),
            },
            error => {
                if let Some(slot) = unsafe { ctx.error.as_mut() } {
                    *slot = Some(error);
                }
                NativeResultPair::fatal_internal()
            }
        };
    }
    let construct = record.is_construct();
    let arguments: smallvec::SmallVec<[Value; 8]> = if record.argument_count == 0 {
        smallvec::SmallVec::new()
    } else {
        // SAFETY: the actual window holds `argument_count` initialized
        // values for the frame's whole extent.
        unsafe { std::slice::from_raw_parts(record.actuals, record.argument_count as usize) }
            .iter()
            .copied()
            .collect()
    };
    stack.stage_call(
        callee,
        record.this_value(),
        construct.then_some(record.new_target()),
        arguments,
        None,
    );
    // SAFETY: the published record is anchored at its live machine frame.
    let caller_return_pc = unsafe { record.return_pc_into_caller() };
    if stack
        .update_request(|request| {
            request.return_destination = record.return_destination;
            request.caller = record.caller;
            request.caller_return_pc = caller_return_pc;
            request.construct_layout = record.construct_layout.get();
            request.construct_receiver = record.construct_receiver.get();
            request.super_origin = record.super_origin;
            let inherited = record.header.flags.bits()
                & crate::native_abi::NativeFrameFlags::DERIVED_CONSTRUCTOR;
            request.header.flags = crate::native_abi::NativeFrameFlags::from_bits(
                request.header.flags.bits()
                    | inherited
                    | crate::native_abi::NativeFrameFlags::TAIL_CALL,
            );
        })
        .is_none()
    {
        return NativeResultPair::fatal_internal();
    }
    vm.frame_release_cold(record);
    match stack.take_request() {
        Some(packet) => {
            ctx.pending_call = packet;
            NativeResultPair::continue_execution()
        }
        None => NativeResultPair::fatal_internal(),
    }
}

impl Interpreter {
    pub(crate) fn execute_prepared_call(
        &mut self,
        context: Option<&ExecutionContext>,
        stack: &mut ActivationStack,
    ) -> Result<Value, VmError> {
        if !stack.is_runtime_rooted_by(self) {
            return Err(VmError::InvalidOperand);
        }
        let packet = stack
            .take_request()
            .or_else(|| stack.pending_packet())
            .ok_or(VmError::InvalidOperand)?;
        let mut activation = VmRuntimeActivation::new(self, stack, context);
        let mut thread = VmThread::empty();
        thread.runtime_context = std::ptr::from_mut(&mut activation) as u64;
        thread.code_registry = self.jit_code_registry_view_addr();
        thread.interrupt_cell = self.jit_interrupt_flag_ptr() as u64;
        thread.gc_heap = self.jit_gc_heap_ptr() as u64;
        thread.backedge_fuel_cell = self.jit_backedge_fuel_ptr() as u64;
        thread.inline_calls_ready = self.optimizing_tier_policy.inline_calls_ready.as_ptr() as u64;
        thread.global_lexical_epoch_cell = self.jit_global_lexical_epoch_addr() as u64;
        thread.marking_flag_cell = self.jit_marking_flag_ptr() as u64;
        thread.array_index_protector_cell = self.jit_array_index_protector_addr() as u64;
        thread.array_species_cell = self.array_species_default.as_ptr().cast::<u8>() as u64;
        thread.active_realm_cell = self.jit_active_realm_addr() as u64;
        thread.array_buffer_detach_protector_cell =
            self.jit_array_buffer_detach_protector_addr() as u64;
        thread.number_strings = self.jit_number_strings_addr() as u64;
        thread.concat_cache = crate::isolate_names::IsolateNames::of(&self.gc_heap)
            .concat_cache
            .addr();
        thread.index_atoms = self.jit_index_atoms_addr() as u64;
        thread.typed_array_length_protector_cell =
            self.jit_typed_array_length_protector_addr() as u64;
        let marker = 0_u8;
        let mut error = None;
        let mut ctx = JitCtx {
            thread: &mut thread,
            native_frame: self.jit_innermost_native_frame(),
            error: &mut error,
            generated_depth_limit: u64::from(self.max_stack_depth),
            global_this_offset: self.jit_global_this_offset_addr(),
            native_stack_limit: self.jit_native_stack_limit(std::ptr::from_ref(&marker).addr()),
            generated_feedback_clean: 1,
            alloc_window: self.jit_allocation_window(),
            runtime_stats: self.jit_runtime_stats_mut_ptr(),
            pending_call: packet,
            completion: NativeResultPair::success(Value::UNDEFINED),
            completion_destination: u32::MAX,
            completion_generation: 0,
        };
        unsafe { (*ctx.thread).frame_cell = std::ptr::from_mut(&mut ctx.native_frame) as u64 };
        let enclosing = self.jit_context.replace(std::ptr::NonNull::from(&mut ctx));
        let previous = unsafe { stack.bind_context(&mut ctx) };
        self.begin_work_budget_turn();
        let result = unsafe { call_trampoline(&mut ctx) };
        self.finish_work_budget_turn();
        stack.restore_context(previous);
        self.jit_context = enclosing;
        // Owners the cache stopped naming while this execution ran may have
        // been borrowed by its entries; with no execution left they go.
        if enclosing.is_none() {
            self.owner_cache.borrow_mut().release_retired();
            self.caller_owner_cache.set(None);
        }
        if let Some(call) = stack.take_pending() {
            self.release_prepared_inputs(call);
        }
        let result = self.finish_compiled_entry_transaction(
            context,
            result,
            ctx.generated_feedback_clean == 0,
        )?;
        match result.validate(NativeResultDomain::Execution) {
            Some(NativeResultStatus::Success) => Ok(result.payload_value()),
            Some(NativeResultStatus::Throw) => {
                self.set_pending_uncaught_throw(result.payload_value());
                Err(VmError::Uncaught)
            }
            Some(NativeResultStatus::Fatal | NativeResultStatus::StackOverflow) => {
                Err(error.unwrap_or(VmError::InvalidOperand))
            }
            _ => Err(VmError::InvalidOperand),
        }
    }
}

#[cfg(test)]
#[path = "call_dispatch_tests.rs"]
mod tests;
