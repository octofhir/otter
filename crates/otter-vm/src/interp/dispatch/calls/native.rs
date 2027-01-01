//! Complete noncollecting builtin calls directly over a bound argument window.
//!
//! # Contents
//! - [probe] binds the receiver and at most two arguments from the prepared actuals.
//!
//! # Invariants
//! - Only the resolved native identity selects an entry. In-place methods
//!   commit through typed register operations. Collecting, reentrant and
//!   realm-switching calls require the published frame chain.
//! - A miss neither charges the call nor writes a result. The caller owns
//!   destination aliasing, work accounting and the exact continuation PC.
//! - The passive probe has only read access to the heap.
//!
//! # See also
//! - [crate::jit_static_native] owns operand policy and declaration identity.
//! - [crate::runtime_stubs::passive_probe] checks the descriptor contract.

#![forbid(unsafe_code)]

use crate::{
    NativeFunction, Value, ValueWindow, VmError,
    native_abi::{NativeResultDomain, NativeResultStatus},
};

pub(super) fn probe(
    vm: &mut crate::Interpreter,
    native: NativeFunction,
    receiver: Value,
    window: ValueWindow<'_>,
    depth: usize,
    builtin: Option<crate::method_ops::Builtin>,
) -> Result<Option<Value>, VmError> {
    if depth >= vm.max_stack_depth as usize || vm.interrupt.is_set() || vm.active_realm_is_extra {
        return Ok(None);
    }
    let heap = &vm.gc_heap;
    if native.realm_global(heap).is_some() {
        return Ok(None);
    }
    if let Some(target) = builtin {
        return Ok(target.probe(vm, receiver, window));
    }
    let Some(row) = crate::jit_static_native::jit_static_call_target(native, heap) else {
        return Ok(None);
    };
    if !row.leaf_admits(window.len()) {
        return Ok(None);
    }
    if let Some(target) = row.register_method {
        return Ok(target.probe(vm, receiver, window));
    }
    if row.operand_words() > 2 {
        return Ok(None);
    }
    let Some(stub) = crate::runtime_stubs::passive_probe(row.leaf_stub_id) else {
        return Ok(None);
    };
    let (left, right) = if row.this_operand {
        (receiver, window.argument(0))
    } else {
        (window.argument(0), window.argument(1))
    };
    let pair = stub.invoke_raw(heap, left.to_abi_bits(), right.to_abi_bits());
    match pair.validate(NativeResultDomain::Probe) {
        Some(NativeResultStatus::Success) => Ok(Some(pair.payload_value())),
        Some(NativeResultStatus::SideExit) => Ok(None),
        _ => Err(VmError::InvalidOperand),
    }
}
