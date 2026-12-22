//! Host-authorized synchronous generator checkpoints.
//!
//! # Contents
//! Validate the donated suspension and bind it to a fresh target iterator.
//!
//! # Invariants
//! Both hosts authorize an own global generator function. The receiver
//! supplies its prototype, function and identity. Only a normal yield can
//! travel. No delegation, pending request or expando travels.
//!
//! # See also
//! The shared frame codec verifies the function and reconstructs registers.

use super::super::functions;
use super::{ColdFrame, Encoder, Interpreter, Local, NativeError, NativeScope, Resume, Value};
use crate::generator::JsGenerator;

const INVALID: &str = "expected an ordinary synchronous generator at yield";

pub(in crate::snapshot::data) fn capture(
    vm: &Interpreter,
    encoder: &mut Encoder,
    iterator: JsGenerator,
    functions: &[(&str, Value)],
) -> Result<(), &'static str> {
    iterator.with_body(vm.gc_heap(), |body| {
        if body.is_async
            || body.done
            || body.delegating
            || body.expando.is_some()
            || body.resume_dst == JsGenerator::RESUME_DST_NONE
            || body.yielded.is_some()
        {
            return Err(INVALID);
        }
        let frame = body.frame.as_deref().ok_or(INVALID)?;
        let cold = body.cold.as_deref().ok_or(INVALID)?;
        if cold.async_state.is_some() || !cold.generator_owner.is_some_and(|g| g.ptr_eq(&iterator))
        {
            return Err(INVALID);
        }
        encoder.string(functions::binding(vm, functions, frame.self_value)?)?;
        super::capture_frame(
            vm,
            encoder,
            frame,
            cold,
            body.resume_dst,
            Some(body.resume_kind_dst),
            None,
        )
    })
}

fn mismatch() -> NativeError {
    NativeError::TypeError {
        name: "generator checkpoint",
        reason: "expected a matching synchronous generator".into(),
    }
}

pub(in crate::snapshot::data) fn shell<'s>(
    scope: &mut NativeScope<'s, '_>,
) -> Result<Local<'s>, NativeError> {
    let iterator = scope
        .with_turn_parts(|vm, _| JsGenerator::new_for_running_activation(vm.gc_heap_mut(), false))
        .map_err(|error| NativeError::OutOfMemory {
            name: "generator checkpoint",
            requested_bytes: error.requested_bytes(),
            heap_limit_bytes: error.heap_limit_bytes(),
        })?;
    Ok(scope.value(Value::generator(iterator)))
}

pub(in crate::snapshot::data) fn install<'s>(
    scope: &mut NativeScope<'s, '_>,
    shells: &[Local<'s>],
    owner: Local<'s>,
    name: &str,
    resume: &Resume<'_>,
    environments: &mut super::bindings::Environments<'_, 's>,
) -> Result<(), NativeError> {
    let callee = functions::resolve(scope, name)?;
    resume.with_frame(
        scope,
        shells,
        callee,
        super::Op::Yield,
        environments,
        |vm, site, frame| {
            let iterator = vm
                .escape_scoped(owner)
                .as_generator()
                .ok_or_else(mismatch)?;
            let kind = site.kind_dst.ok_or_else(mismatch)?;
            let mut cold = ColdFrame::default();
            cold.generator_owner = Some(iterator);
            // Publish the traced frame before the receiver allocates its prototype.
            iterator.park_after_yield(
                vm.gc_heap_mut(),
                frame,
                Some(Box::new(cold)),
                kind,
                site.dst,
                None,
            );
            let function = vm.escape_scoped(callee);
            let prototype = vm
                .function_prototype_value(
                    &mut crate::ActivationStack::new(),
                    &site.context,
                    function.as_closure(vm.gc_heap()),
                    site.header.function_id,
                    Some(function),
                )
                .map_err(|error| {
                    crate::native_function::vm_to_native_error(vm, error, "generator checkpoint")
                })?;
            let iterator = vm
                .escape_scoped(owner)
                .as_generator()
                .ok_or_else(mismatch)?;
            iterator
                .set_prototype_override(vm.gc_heap_mut(), prototype.as_object().map(Value::object));
            Ok(())
        },
    )
}
