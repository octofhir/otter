//! Named microtasks and ready Promise handlers at a host checkpoint.
//!
//! # Contents
//! Read the donor FIFO, validate names and bind fresh target callbacks.
//!
//! # Invariants
//! No source or callable identity crosses processes. Both hosts explicitly
//! select own data properties. The receiver supplies the closure and realm.
//! Each native result promise has one queued producer. Custom capabilities,
//! suspended frames and async context stay local.
//!
//! # See also
//! [`crate::microtask`] owns queue order and execution.

use super::{
    Encoder, Field, INVALID, Interpreter, LIMIT, Local, NativeError, NativeScope, Node, PROMISE,
    Reader, Value, check_names, object,
};
use crate::microtask::MicrotaskKind;
use std::collections::HashSet;

const MAX_JOBS: usize = 4096;
const UNSUPPORTED: &str = "expected a named default-realm call or ready native Promise reaction";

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
        match (task.args.as_slice(), &task.result_capability) {
            ([], None) => encoder.output.u8(0),
            ([argument], Some(cap)) if cap.is_bare() && cap.reject.is_undefined() => {
                let promise = cap.promise.as_promise().ok_or(UNSUPPORTED)?;
                if !encoder.results.insert(promise.raw()) {
                    return Err(UNSUPPORTED);
                }
                encoder.output.u8(1);
                encoder.values += 2;
                if encoder.values > super::MAX_VALUES {
                    return Err(LIMIT);
                }
                encoder.value(vm, *argument)?;
                encoder.value(vm, cap.promise)?;
            }
            _ => return Err(UNSUPPORTED),
        }
    }
    Ok(())
}

pub(super) struct Job<'a> {
    name: &'a str,
    reaction: Option<(Field<'a>, usize)>,
}

pub(super) fn decode<'a>(
    reader: &mut Reader<'a>,
    calls: &[&str],
    reactions: &[&str],
) -> Result<Vec<Job<'a>>, &'static str> {
    for names in [calls, reactions] {
        if !names.is_empty() {
            check_names(names)?;
        }
    }
    let calls: HashSet<_> = calls.iter().copied().collect();
    let reactions: HashSet<_> = reactions.iter().copied().collect();
    let count = reader.input.record_count(5).ok_or(INVALID)?;
    if count > MAX_JOBS {
        return Err(LIMIT);
    }
    let mut jobs = Vec::with_capacity(count);
    for _ in 0..count {
        let name = reader.input.str().ok_or(INVALID)?;
        let reaction = match reader.input.u8().ok_or(INVALID)? {
            0 if calls.contains(name) => None,
            1 if reactions.contains(name) => {
                reader.remaining = reader.remaining.checked_sub(2).ok_or(LIMIT)?;
                let argument = reader.field(false).ok_or(INVALID)?;
                let Some(Field::Ref(result)) = reader.field(false) else {
                    return Err(INVALID);
                };
                Some((argument, result))
            }
            0 | 1 => return Err("callback kind not allowed by receiving host"),
            _ => return Err(INVALID),
        };
        jobs.push(Job { name, reaction });
    }
    Ok(jobs)
}

pub(super) fn validate_results(jobs: &[Job<'_>], nodes: &[Node<'_>]) -> Result<(), &'static str> {
    let mut targets = HashSet::new();
    for job in jobs {
        if let Some((_, result)) = &job.reaction
            && (nodes.get(*result).is_none_or(|n| n.kind != PROMISE) || !targets.insert(*result))
        {
            return Err(INVALID);
        }
    }
    if targets.len() != nodes.iter().filter(|n| n.kind == PROMISE).count() {
        return Err(INVALID);
    }
    Ok(())
}

pub(super) fn install<'s>(
    scope: &mut NativeScope<'s, '_>,
    jobs: &[Job<'_>],
    shells: &[Local<'s>],
) -> Result<(), NativeError> {
    for job in jobs {
        let name = job.name;
        let callee = scope
            .with_turn_parts(|vm, _| callback(vm, name))
            .ok_or_else(|| NativeError::TypeError {
                name: "microtask checkpoint",
                reason: format!("missing callable {name:?}"),
            })?;
        let local = scope.value(callee);
        if let Some((argument, result)) = &job.reaction {
            let argument = argument.materialize(scope, shells)?;
            scope.queue_checkpoint_reaction(local, argument, shells[*result])?;
        } else {
            scope.queue_microtask(local, &[])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::data::{GlobalData, NULL, OBJECT, REFERENCE};
    use otter_gc::image_codec::ImageWriter;

    #[test]
    fn result_nodes_require_one_native_producer() {
        for (count, kind, valid) in [
            (0, PROMISE, false),
            (1, OBJECT, false),
            (2, PROMISE, false),
            (1, PROMISE, true),
        ] {
            let mut w = ImageWriter::new();
            w.u64(0);
            w.len(count);
            for _ in 0..count {
                w.str("fn");
                w.u8(1);
                w.u8(NULL);
                w.u8(REFERENCE);
                w.u32(0);
            }
            w.len(1);
            w.u8(0);
            w.str("out");
            w.u8(REFERENCE);
            w.u32(0);
            w.u8(kind);
            if kind == OBJECT {
                w.len(0);
            }
            let bytes = w.into_bytes();
            assert_eq!(
                GlobalData::decode(&bytes, &["out"], &[], &["fn"]).is_ok(),
                valid
            );
        }
    }
}
