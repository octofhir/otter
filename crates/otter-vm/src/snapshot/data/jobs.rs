//! Named, zero-argument microtasks at a host checkpoint.
//!
//! # Contents
//! Read the donor FIFO, validate names and bind fresh target callbacks.
//!
//! # Invariants
//! No source or callable identity crosses processes. Both hosts explicitly
//! select own data properties. The receiver supplies the closure and realm.
//! Promise capabilities, suspended frames and async context stay local.
//!
//! # See also
//! [`crate::microtask`] owns queue order and execution.

use super::{
    Encoder, INVALID, ImageReader, Interpreter, LIMIT, NativeError, NativeScope, Value,
    check_names, object,
};
use crate::microtask::MicrotaskKind;
use std::collections::HashSet;

const MAX_JOBS: usize = 4096;
const UNSUPPORTED: &str =
    "expected a named default-realm microtask without arguments or dependencies";

fn callback(vm: &Interpreter, name: &str) -> Option<Value> {
    let desc = object::get_own_descriptor(*vm.global_this(), vm.gc_heap(), name)?;
    let object::DescriptorKind::Data { value } = desc.kind else {
        return None;
    };
    vm.is_callable_runtime(&value).then_some(value)
}

pub(super) fn capture(
    vm: &Interpreter,
    names: &[&str],
    encoder: &mut Encoder,
) -> Result<(), &'static str> {
    let queue = vm.microtasks().checkpoint_jobs().ok_or(UNSUPPORTED)?;
    if queue.len() > MAX_JOBS {
        return Err(LIMIT);
    }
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
            return Err("ambiguous microtask callback names");
        }
        bindings.push((name, value));
    }
    encoder.output.len(queue.len());
    for task in queue {
        if !matches!(task.kind, MicrotaskKind::Call)
            || task.realm_id != 0
            || task.result_capability.is_some()
            || !task.args.is_empty()
            || !task.this_value.is_undefined()
            || !task.async_context.is_undefined()
        {
            return Err(UNSUPPORTED);
        }
        let (name, _) = bindings
            .iter()
            .find(|(_, value)| crate::abstract_ops::same_value(&task.callee, value, vm.gc_heap()))
            .ok_or(UNSUPPORTED)?;
        encoder.string(name)?;
    }
    Ok(())
}

pub(super) fn decode<'a>(
    input: &mut ImageReader<'a>,
    names: &[&str],
) -> Result<Vec<&'a str>, &'static str> {
    if !names.is_empty() {
        check_names(names)?;
    }
    let allowed: HashSet<_> = names.iter().copied().collect();
    let count = input.record_count(4).ok_or(INVALID)?;
    if count > MAX_JOBS {
        return Err(LIMIT);
    }
    let mut jobs = Vec::with_capacity(count);
    for _ in 0..count {
        let name = input.str().ok_or(INVALID)?;
        if !allowed.contains(name) {
            return Err("microtask callback not allowed by receiving host");
        }
        jobs.push(name);
    }
    Ok(jobs)
}

pub(super) fn install(scope: &mut NativeScope<'_, '_>, jobs: &[&str]) -> Result<(), NativeError> {
    for &name in jobs {
        let callee = scope
            .with_turn_parts(|vm, _| callback(vm, name))
            .ok_or_else(|| NativeError::TypeError {
                name: "microtask checkpoint",
                reason: format!("missing callable {name:?}"),
            })?;
        let local = scope.value(callee);
        scope.queue_microtask(local, &[])?;
    }
    Ok(())
}
