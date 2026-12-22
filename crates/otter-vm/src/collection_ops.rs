//! Collection constructor opcode helpers.
//!
//! The compiler still emits a compact `NewCollection` bytecode for collection
//! constructor fast paths. This module owns the synchronous construction tail
//! and seed decoding so the main VM loop can stay focused on dispatch.
//!
//! # Contents
//! - `Map`, `Set`, `WeakMap`, and `WeakSet` construction.
//! - Array-seed validation and entry insertion.
//!
//! # Invariants
//! - The seed array stays in its source register until the final write.
//!   Insertion does not call user code. Reload the array after every possible
//!   collection without keeping a second vector of its elements.
//! - Helpers advance the current frame PC exactly once on success.
//! - Weak collection keys are validated by the collection backend and surface
//!   as VM type errors.
//!
//! # See also
//! - [`crate::collections`]
//! - [`crate::executable`]

use crate::activation_stack::ActivationStack;
use crate::{ExecutionContext, Interpreter, Value, VmError, read_register, write_register};

impl Interpreter {
    pub(crate) fn run_new_collection_regs(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        top_idx: usize,
        dst: u16,
        kind_idx: u32,
        iter_reg: u16,
    ) -> Result<(), VmError> {
        let kind = context
            .string_constant_str(kind_idx)
            .ok_or(VmError::InvalidOperand)?;
        let value = self.with_allocation_roots(stack, |vm| {
            let seed = read_register(&stack[top_idx], iter_reg)?;
            let count = if seed.is_undefined() || seed.is_null() {
                0
            } else {
                let array = seed.as_array().ok_or(VmError::TypeMismatch)?;
                vm.gc_heap.read_payload(array, |body| body.dense_len())
            };
            let entry = |heap: &otter_gc::GcHeap, index: usize| {
                let array = read_register(&stack[top_idx], iter_reg)?
                    .as_array()
                    .ok_or(VmError::TypeMismatch)?;
                heap.read_payload(array, |body| body.dense_value(index))
                    .ok_or(VmError::TypeMismatch)
            };
            let pair = |heap: &otter_gc::GcHeap, index: usize| -> Result<_, VmError> {
                let pair = entry(heap, index)?
                    .as_array()
                    .ok_or(VmError::TypeMismatch)?;
                if crate::array::len(pair, heap) < 2 {
                    return Err(VmError::TypeMismatch);
                }
                Ok((
                    crate::array::get(pair, heap, 0),
                    crate::array::get(pair, heap, 1),
                ))
            };
            match kind {
                "Map" => {
                    let mut m =
                        crate::collections::alloc_map_with_roots(&mut vm.gc_heap, &mut |_| {})?;
                    for index in 0..count {
                        let (key, value) = pair(&vm.gc_heap, index)?;
                        crate::collections::map_set_with_roots(
                            &mut m,
                            &mut vm.gc_heap,
                            key,
                            value,
                            &mut |_| {},
                        )?;
                    }
                    Ok(Value::map(m))
                }
                "Set" => {
                    let mut s =
                        crate::collections::alloc_set_with_roots(&mut vm.gc_heap, &mut |_| {})?;
                    for index in 0..count {
                        let value = entry(&vm.gc_heap, index)?;
                        crate::collections::set_add_with_roots(
                            &mut s,
                            &mut vm.gc_heap,
                            value,
                            &mut |_| {},
                        )?;
                    }
                    Ok(Value::set(s))
                }
                "WeakMap" => {
                    let mut m = crate::collections::alloc_weak_map_with_roots(
                        &mut vm.gc_heap,
                        &mut |_| {},
                    )?;
                    for index in 0..count {
                        let (key, value) = pair(&vm.gc_heap, index)?;
                        crate::collections::weak_map_set_with_roots(
                            &mut m,
                            &mut vm.gc_heap,
                            key,
                            value,
                            &mut |_| {},
                        )
                        .map_err(weak_collection_to_vm_error)?;
                    }
                    Ok(Value::weak_map(m))
                }
                "WeakSet" => {
                    let mut s = crate::collections::alloc_weak_set_with_roots(
                        &mut vm.gc_heap,
                        &mut |_| {},
                    )?;
                    for index in 0..count {
                        let value = entry(&vm.gc_heap, index)?;
                        crate::collections::weak_set_add_with_roots(
                            &mut s,
                            &mut vm.gc_heap,
                            value,
                            &mut |_| {},
                        )
                        .map_err(weak_collection_to_vm_error)?;
                    }
                    Ok(Value::weak_set(s))
                }
                _ => Err(vm.err_unknown_intrinsic(format!("new {kind}").into())),
            }
        })?;
        let frame = &mut stack[top_idx];
        write_register(frame, dst, value)?;
        frame.advance_pc()?;
        Ok(())
    }
}

fn weak_collection_to_vm_error(err: crate::collections::CollectionError) -> VmError {
    match err {
        crate::collections::CollectionError::OutOfMemory {
            requested_bytes,
            heap_limit_bytes,
        } => VmError::OutOfMemory {
            requested_bytes,
            heap_limit_bytes,
        },
        _ => VmError::TypeMismatch,
    }
}
