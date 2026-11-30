//! Committed dense Array mutations over an outgoing native packet.
//!
//! # Contents
//! - Direct scoped dense splice before binding a runtime call.
//! - Guarded dense push of several arguments through one reservation.
//! - Source validation and canonical fallback for refused dense operations.
//! - Error projection through the exact calling source after allocation refusal.
//!
//! # Invariants
//! - Generated code proves the loaded callable is the source realm's original
//!   splice and its result has no instruction or reconstruction consumer.
//! - The outgoing native packet owns the evaluated receiver and arguments.
//!   Growing a dense slab can forward the insertion slots in place. Lookup
//!   and argument evaluation never replay after entry.
//! - The generated committed boundary publishes the precise safepoint before
//!   this entry; the scoped driver roots inputs before collection.
//! - A direct refusal neither collects nor charges native work. The canonical
//!   fallback runs once; a completed mutation is never replayed.
//! - Source metadata borrows end before exclusive VM access.
//!
//! # See also
//! - `crate::array_prototype::splice_discard` owns dense admission and native fallback.

use super::RuntimeCall;
use crate::{CommittedValueError, Value, VmError};

impl crate::native_abi::JitCtx {
    fn with_array_mutation_vm<T>(
        &mut self,
        run: impl FnOnce(&mut crate::Interpreter) -> T,
    ) -> Result<T, CommittedValueError> {
        // SAFETY: the trampoline publishes the activation for this context.
        // The mutable borrow excludes a bound RuntimeCall during the operation.
        let vm = unsafe {
            self.thread
                .as_ref()
                .map(|thread| thread.runtime_context as *const crate::VmRuntimeActivation)
                .filter(|activation| !activation.is_null())
                .and_then(|activation| (*activation).vm.as_mut())
        }
        .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        Ok(run(vm))
    }

    /// Complete the original splice without binding a runtime call for an
    /// accepted dense operation. The generated caller already published its
    /// precise safepoint and proved the loaded canonical callable.
    pub fn array_splice_discard(
        &mut self,
        values: &mut [Value],
    ) -> Result<Value, CommittedValueError> {
        let direct = self.with_array_mutation_vm(|vm| {
            let direct = vm.try_array_splice_discard(values);
            if direct.is_some() {
                vm.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Reentrant);
            }
            direct
        })?;
        match direct {
            Some(Ok(value)) => Ok(value),
            Some(Err(CommittedValueError::Fatal(error))) => Err(CommittedValueError::Fatal(error)),
            Some(Err(CommittedValueError::JavaScript(error))) => {
                let mut runtime = self.runtime_call().map_err(CommittedValueError::Fatal)?;
                Err(runtime.array_mutation_error(error, "splice"))
            }
            None => self
                .runtime_call()
                .map_err(CommittedValueError::Fatal)?
                .array_splice_discard(values),
        }
    }

    /// Append the complete rooted packet after the generated proof of an
    /// ordinary private-or-growable Array and its current indexed protector.
    pub fn array_push_many(&mut self, values: &mut [Value]) -> Result<Value, CommittedValueError> {
        let result = self.with_array_mutation_vm(|vm| {
            let (receiver, items) = values
                .split_first_mut()
                .ok_or(VmError::InvalidOperand)
                .map_err(CommittedValueError::Fatal)?;
            let plan = receiver
                .as_array()
                .and_then(|array| vm.dense_push_plan(array, items.len()))
                .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
            vm.record_runtime_native_call()
                .map_err(CommittedValueError::Fatal)?;
            vm.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Alloc);
            let length = plan.result_len();
            plan.commit(vm.gc_heap_mut(), items, None, &mut |_| {})
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
            Ok(Value::number_i32(length as i32))
        })?;
        match result {
            Err(CommittedValueError::JavaScript(error)) => {
                let mut runtime = self.runtime_call().map_err(CommittedValueError::Fatal)?;
                Err(runtime.array_mutation_error(error, "push"))
            }
            result => result,
        }
    }
}

impl RuntimeCall<'_> {
    /// Project a completed direct operation's allocation refusal, never replay
    /// its mutation or charge its native work a second time.
    fn array_mutation_error(&mut self, error: VmError, name: &'static str) -> CommittedValueError {
        let context = match self
            .semantic_source()
            .and_then(|(function, _)| self.owner(function))
        {
            Ok(context) => context,
            Err(error) => return CommittedValueError::Fatal(error),
        };
        // SAFETY: this bound operation owns exclusive VM and stack access.
        let vm = unsafe { &mut *self.vm.as_ptr() };
        let stack = unsafe { &mut *self.stack.as_ptr() };
        let error = crate::native_function::vm_to_native_error(vm, error, name);
        crate::error_ops::native_error_to_committed_with_stack(vm, stack, Some(&context), error)
    }

    /// Complete the original splice over `[receiver, arguments..]` once.
    pub fn array_splice_discard(&mut self, values: &[Value]) -> Result<Value, CommittedValueError> {
        let (receiver, args) = values
            .split_first()
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        let (function_id, pc) = self.semantic_source().map_err(CommittedValueError::Fatal)?;
        let context = self
            .owner(function_id)
            .map_err(CommittedValueError::Fatal)?;
        let function = context
            .exec_function(function_id)
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        let instruction = function
            .instr_at_index(pc as usize)
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        let count_operand = match function.op(instruction) {
            otter_bytecode::Op::CallMethodValue | otter_bytecode::Op::CallWithThis => 3,
            otter_bytecode::Op::Call | otter_bytecode::Op::TailCall => 2,
            _ => return Err(CommittedValueError::Fatal(VmError::InvalidOperand)),
        };
        let count = function
            .const_index(instruction, count_operand)
            .and_then(|count| usize::try_from(count).ok())
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        if instruction.instruction_pc != pc || args.len() != count {
            return Err(CommittedValueError::Fatal(VmError::InvalidOperand));
        }
        // SAFETY: this bound operation owns exclusive access to the VM and
        // activation stack; metadata borrows above have ended.
        let vm = unsafe { &mut *self.vm.as_ptr() };
        let stack = unsafe { &mut *self.stack.as_ptr() };
        vm.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Reentrant);
        vm.array_splice_discard(stack, &context, *receiver, args)
    }
}
