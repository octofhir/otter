//! Resolve explicitly authorized functions for portable checkpoints.
//!
//! # Contents
//! Capture unique global names and rebind them in the receiving isolate.
//!
//! # Invariants
//! Only own data properties are inspected. No getter or guest code runs.
//! The receiver supplies every callable and its executable body.
//!
//! # See also
//! The jobs and frames modules validate each callable's use.

use super::{Interpreter, Local, NativeError, NativeScope, Value, check_names, object};

const UNSUPPORTED: &str = "expected an authorized own global function";

fn callback(vm: &Interpreter, name: &str) -> Option<Value> {
    let desc = object::get_own_descriptor(*vm.global_this(), vm.gc_heap(), name)?;
    let object::DescriptorKind::Data { value } = desc.kind else {
        return None;
    };
    vm.is_callable_runtime(&value).then_some(value)
}

pub(super) fn bindings_for<'a>(
    vm: &Interpreter,
    names: &[&'a str],
) -> Result<Vec<(&'a str, Value)>, &'static str> {
    if !names.is_empty() {
        check_names(names)?;
    }
    let mut bindings = Vec::new();
    for &name in names {
        let value = callback(vm, name).ok_or(UNSUPPORTED)?;
        if bindings
            .iter()
            .any(|(_, other)| crate::abstract_ops::same_value(&value, other, vm.gc_heap()))
        {
            return Err("ambiguous checkpoint function names");
        }
        bindings.push((name, value));
    }
    Ok(bindings)
}

pub(super) fn binding<'a>(
    vm: &Interpreter,
    bindings: &[(&'a str, Value)],
    callee: Value,
) -> Result<&'a str, &'static str> {
    bindings
        .iter()
        .find(|(_, value)| crate::abstract_ops::same_value(&callee, value, vm.gc_heap()))
        .map(|(name, _)| *name)
        .ok_or(UNSUPPORTED)
}

pub(super) fn resolve<'s>(
    scope: &mut NativeScope<'s, '_>,
    name: &str,
) -> Result<Local<'s>, NativeError> {
    let callee = scope
        .with_turn_parts(|vm, _| callback(vm, name))
        .ok_or_else(|| NativeError::TypeError {
            name: "checkpoint function",
            reason: format!("missing callable {name:?}"),
        })?;
    Ok(scope.value(callee))
}
