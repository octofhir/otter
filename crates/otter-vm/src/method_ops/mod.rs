//! Method implementations and guarded builtin lookup.
//!
//! # Contents
//! - Array and collection builtin invocation over published arguments.
//! - One property load site for own and inherited data methods across
//!   published frames and generated resolution.
//! - [builtin] validates cached array and collection methods before [leaf] operations.
//! - A checked builtin holder supplies a final property or its unchecked parent.
//!
//! # Invariants
//! - Receiver and arguments remain rooted across a collecting builtin.
//! - Generator and iterator methods dispatch through their installed natives.
//! - Method arguments use the caller's register span or a rooted packet.
//!   Resolution paths reload registers after observable callbacks.
//! - Array and collection guards run before argument materialization. Only
//!   allocating builtin paths publish owned receiver and argument cells.
//!
//! # See also
//! - [`crate::call_ops`]
//! - [`crate::executable`]

#![forbid(unsafe_code)]

use crate::activation_stack::ActivationStack;
use crate::runtime_activation::CommittedValueError;

use crate::{
    ExecutionContext, Interpreter, Value, VmError, native_function::VmIntrinsicFunction,
    read_register, write_register,
};

/// `true` when a collection's recorded `[[Prototype]]` is the canonical realm
/// prototype: either implicit (`None` — the default) or an explicit override
/// that still points at `expected`. Any other object is a user-installed
/// prototype that could shadow the builtin, so the direct dispatch bails.
fn prototype_override_is(override_value: Option<Value>, expected: crate::object::JsObject) -> bool {
    match override_value {
        None => true,
        Some(value) => value.as_object() == Some(expected),
    }
}

mod builtin;
#[cfg(test)]
mod callable_get_tests;
pub(crate) use builtin::{Builtin, MethodTarget};
mod ic;
mod jit_snapshot;
pub(crate) mod leaf;
pub(crate) use ic::{CollectionFastOp, MethodCallIc};
pub(crate) use jit_snapshot::{
    array_named_lookup_guard, collection_guard, regexp_guard, regexp_last_index_slot,
};

pub(crate) fn is_function_prototype_intrinsic_value(
    value: Value,
    heap: &otter_gc::GcHeap,
    intrinsic: VmIntrinsicFunction,
) -> bool {
    value
        .native_for_call(heap)
        .is_some_and(|native| native.is_vm_intrinsic(heap, intrinsic))
}

impl Interpreter {
    /// Run the resolved Map/Set builtin with the receiver and arguments rooted
    /// (an inserting `set` / `add` can scavenge). Flattens a string key in place
    /// so the per-entry SameValueZero compare runs flat (see
    /// `equals_string_bodies`); for the inserting ops the forwarded receiver is
    /// read back from the root slot to return the relocated collection.
    pub(crate) fn dispatch_collection_builtin_rooted(
        &mut self,
        op: CollectionFastOp,
        recv: Value,
        key: Value,
        value: Value,
    ) -> Result<Value, VmError> {
        self.with_inline_native_args(recv, [key, value], 2, |vm, info, args| {
            // Flatten the string key once so stored keys stay flat and lookups
            // compare flat-vs-flat instead of re-materializing a rope per probe.
            let key = args.at(0);
            if let Some(s) = key.as_string(&vm.gc_heap) {
                let _ = s.flatten_in_place(&mut vm.gc_heap);
            }

            let key = args.at(0);
            match op {
                CollectionFastOp::MapGet => {
                    let map = info.receiver().as_map().ok_or(VmError::InvalidOperand)?;
                    Ok(crate::collections::map_get(map, &vm.gc_heap, &key)
                        .unwrap_or_else(Value::undefined))
                }
                CollectionFastOp::MapHas => {
                    let map = info.receiver().as_map().ok_or(VmError::InvalidOperand)?;
                    Ok(Value::boolean(crate::collections::map_has(
                        map,
                        &vm.gc_heap,
                        &key,
                    )))
                }
                CollectionFastOp::MapDelete => {
                    let map = info.receiver().as_map().ok_or(VmError::InvalidOperand)?;
                    Ok(Value::boolean(crate::collections::map_delete(
                        map,
                        &mut vm.gc_heap,
                        &key,
                    )))
                }
                CollectionFastOp::MapSet => {
                    let map = info.receiver().as_map().ok_or(VmError::InvalidOperand)?;
                    let value = args.at(1);
                    crate::collections::map_set(map, &mut vm.gc_heap, key, value)
                        .map_err(VmError::from)?;
                    Ok(info.receiver())
                }
                CollectionFastOp::SetHas => {
                    let set = info.receiver().as_set().ok_or(VmError::InvalidOperand)?;
                    Ok(Value::boolean(crate::collections::set_has(
                        set,
                        &vm.gc_heap,
                        &key,
                    )))
                }
                CollectionFastOp::SetDelete => {
                    let set = info.receiver().as_set().ok_or(VmError::InvalidOperand)?;
                    Ok(Value::boolean(crate::collections::set_delete(
                        set,
                        &mut vm.gc_heap,
                        &key,
                    )))
                }
                CollectionFastOp::SetAdd => {
                    let set = info.receiver().as_set().ok_or(VmError::InvalidOperand)?;
                    crate::collections::set_add(set, &mut vm.gc_heap, key)
                        .map_err(VmError::from)?;
                    Ok(info.receiver())
                }
            }
        })
    }

    /// Optimizing-tier `Array.prototype.push(value)` runtime entry.
    ///
    /// The compiled site has already guarded that `frame[recv_reg]` is an
    /// ordinary dense array whose `%Array.prototype%` push slot still holds the
    /// original builtin, and has materialized the live frame for the call's
    /// safepoint. The receiver is read back from the (rooted) frame window;
    /// `value_bits` is the boxed argument passed by value (its source register
    /// may already be reused). Both words are rooted across any backing
    /// store growth. The new length is written back to `frame[dst]`.
    pub fn jit_runtime_array_push(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame_index: usize,
        dst: u16,
        recv_reg: u16,
        value_bits: u64,
    ) -> Result<(), CommittedValueError> {
        let recv =
            read_register(&stack[frame_index], recv_reg).map_err(CommittedValueError::Fatal)?;
        let value = Value::from_abi_bits(value_bits);
        let result =
            self.with_inline_native_args(recv, [value, Value::UNDEFINED], 1, |vm, info, args| {
                vm.array_live_method_dispatch(
                    stack,
                    context,
                    crate::array_prototype::ArrayMethodTag::Push,
                    info.receiver(),
                    args,
                )
            })?;
        write_register(&mut stack[frame_index], dst, result).map_err(CommittedValueError::Fatal)?;
        Ok(())
    }

    /// Both IC and lookup hits use the same rooted register packet.
    fn dispatch_array_builtin_rooted(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        tag: crate::array_prototype::ArrayMethodTag,
        recv: Value,
        registers: otter_bytecode::wordcode::ArgumentRegisters<'_>,
    ) -> Result<Value, CommittedValueError> {
        self.with_register_args(stack, recv, registers, |vm, stack, receiver, args| {
            vm.array_live_method_dispatch(stack, context, tag, receiver, args)
        })
    }
}
