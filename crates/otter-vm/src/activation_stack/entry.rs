//! Scoped publication of a host call into the native frame chain.
//!
//! # Contents
//! - Thread services shared by host calls and resumed frame fixtures.
//! - Paired publication of the heap and activation stack contexts.
//! - One result decoder for fresh and nested native-to-JavaScript calls.
//! - Escaping exceptions acquire source diagnostics at the Rust boundary.
//!
//! # Invariants
//! - The stack already publishes the packet's arguments as moving roots.
//! - Both context links are restored before the local context goes out of
//!   scope, including when Rust preparation or accounting unwinds.
//! - The activation is built after mutable setup, immediately before entry.
//! - This entry releases any unclaimed inputs before leaving the rooted turn.
//!   On a live nested entry only a terminal failure may consume the error slot.
//!
//! # See also
//! - [`super::ActivationStack`]
//! - [`crate::native_abi::call_trampoline`]

use super::ActivationStack;
use crate::{
    ExecutionContext, Interpreter, Value, VmError,
    jit::VmRuntimeActivation,
    native_abi::{
        JitCtx, NativeResultDomain, NativeResultPair, NativeResultStatus, VmThread, call_trampoline,
    },
};
use std::ptr::NonNull;

struct BoundEntry<'a> {
    vm: &'a mut Interpreter,
    stack: &'a mut ActivationStack,
    ctx: NonNull<JitCtx>,
    outer_vm: Option<NonNull<JitCtx>>,
    outer_stack: *mut JitCtx,
}

impl<'a> BoundEntry<'a> {
    fn new(vm: &'a mut Interpreter, stack: &'a mut ActivationStack, ctx: &'a mut JitCtx) -> Self {
        let published = NonNull::from(ctx);
        let outer_vm = vm.replace_jit_context(Some(published));
        let outer_stack = std::mem::replace(&mut stack.context, published.as_ptr());
        Self {
            vm,
            stack,
            ctx: published,
            outer_vm,
            outer_stack,
        }
    }
}

impl Drop for BoundEntry<'_> {
    fn drop(&mut self) {
        self.stack.context = self.outer_stack;
        self.vm.replace_jit_context(self.outer_vm);
    }
}

impl Interpreter {
    pub(crate) fn trampoline_thread(&mut self) -> VmThread {
        let mut thread = VmThread::empty();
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
        thread
    }

    pub(crate) fn execute_prepared_call(
        &mut self,
        context: Option<&ExecutionContext>,
        stack: &mut ActivationStack,
    ) -> Result<Value, VmError> {
        if !stack.is_runtime_rooted_by(self) {
            return Err(VmError::InvalidOperand);
        }
        let mut thread = self.trampoline_thread();
        let marker = 0_u8;
        let mut error = None;
        let mut ctx = JitCtx {
            thread: std::ptr::null_mut(),
            native_frame: self.jit_innermost_native_frame(),
            error: &mut error,
            generated_depth_limit: u64::from(self.max_stack_depth),
            global_this_offset: self.jit_global_this_offset_addr(),
            native_stack_limit: self.jit_native_stack_limit(std::ptr::from_ref(&marker).addr()),
            generated_feedback_clean: 1,
            alloc_window: self.jit_allocation_window(),
            runtime_stats: self.jit_runtime_stats_mut_ptr(),
            pending_call: stack.take_call().ok_or(VmError::InvalidOperand)?,
            completion: NativeResultPair::success(Value::UNDEFINED),
            completion_destination: u32::MAX,
            completion_generation: 0,
        };
        let outermost = self.jit_context().is_none();
        let result = {
            let entry = BoundEntry::new(self, stack, &mut ctx);
            entry.vm.begin_work_budget_turn();
            let mut activation = VmRuntimeActivation::new(entry.vm, entry.stack, context);
            thread.runtime_context = std::ptr::from_mut(&mut activation) as u64;
            // SAFETY: project from the same context pointer published to both
            // owners, without creating a second mutable context reference.
            thread.frame_cell = unsafe { &raw mut (*entry.ctx.as_ptr()).native_frame } as u64;
            // SAFETY: the thread, activation, frame cell and error mailbox stay
            // stationary until this synchronous call returns. Only the trampoline
            // accesses the VM and stack during that interval.
            let result = unsafe {
                (*entry.ctx.as_ptr()).thread = &mut thread;
                call_trampoline(entry.ctx.as_ptr())
            };
            entry.vm.finish_work_budget_turn();
            result
        };
        if outermost {
            self.caller_source_cache.set(None);
        }
        self.release_prepared_inputs(stack);
        let result = self.finish_compiled_entry_transaction(
            context,
            result,
            ctx.generated_feedback_clean == 0,
        )?;
        self.finish_trampoline(context, result, || error)
    }

    /// A live caller shares its error slot. Consume it only on terminal failure.
    pub(crate) fn finish_trampoline(
        &mut self,
        context: Option<&ExecutionContext>,
        result: NativeResultPair,
        take_error: impl FnOnce() -> Option<VmError>,
    ) -> Result<Value, VmError> {
        match result.validate(NativeResultDomain::Execution) {
            Some(NativeResultStatus::Success) => Ok(result.payload_value()),
            Some(NativeResultStatus::Throw) => {
                let value = result.payload_value();
                self.set_pending_uncaught_throw(value);
                if let Some(context) = context {
                    self.settle_throw_provenance(context);
                }
                Err(self.err_uncaught(self.render_thrown(&value).into()))
            }
            Some(NativeResultStatus::Fatal | NativeResultStatus::StackOverflow) => {
                Err(take_error().unwrap_or(VmError::InvalidOperand))
            }
            _ => Err(VmError::InvalidOperand),
        }
    }
}
