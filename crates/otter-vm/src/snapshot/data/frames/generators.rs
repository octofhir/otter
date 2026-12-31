//! Host-authorized synchronous generator checkpoints.
//!
//! # Contents
//! Validate the donated suspension and bind it to a fresh target iterator.
//!
//! # Invariants
//! Both hosts authorize an own global generator function. The receiver
//! supplies its prototype, function and identity. Delegation requires
//! another authorized generator and a cached intrinsic next method.
//! The graph owns each iterator once, including nested delegates.
//!
//! # See also
//! The shared frame codec verifies the function and reconstructs registers.

use super::super::functions;
use super::{ColdFrame, Encoder, Interpreter, Local, NativeError, NativeScope, Resume, Value};
use crate::generator::JsGenerator;

const INVALID: &str = "expected an ordinary synchronous generator at yield";

/// A synchronous `yield*` jumps back to its dispatch loop. Its first
/// CallWithThis consumes the cached next method and the iterator. Derive
/// both registers from local bytecode, never from checkpoint metadata.
pub(super) struct Delegate {
    pub(super) next: usize,
    iterator: usize,
}

impl Delegate {
    pub(super) fn at(code: &crate::CodeBlock, pc: usize) -> Option<Self> {
        use otter_bytecode::{Op, Operand};
        let jump = code.instr_at_index(pc + 1)?;
        if jump.op != Op::Jump {
            return None;
        }
        let Operand::Imm32(delta) = code.operand(jump, 0)? else {
            return None;
        };
        let start = (pc + 2).checked_add_signed(delta as isize)?;
        for index in start..pc {
            let call = code.instr_at_index(index)?;
            if call.op == Op::CallWithThis {
                let Operand::Register(next) = code.operand(call, 1)? else {
                    return None;
                };
                let Operand::Register(iterator) = code.operand(call, 2)? else {
                    return None;
                };
                return Some(Self {
                    next: usize::from(next),
                    iterator: usize::from(iterator),
                });
            }
        }
        None
    }

    pub(super) fn validate(
        &self,
        vm: &Interpreter,
        regs: &[Value],
        live: super::live::Live,
    ) -> Result<(), &'static str> {
        if regs
            .get(self.iterator)
            .and_then(|v| v.as_generator())
            .is_none()
            || !vm.is_generator_next(*regs.get(self.next).ok_or(INVALID)?)
            || !live.contains(self.iterator)
            || !live.contains(self.next)
        {
            return Err(INVALID);
        }
        Ok(())
    }

    pub(super) fn restore(&self, vm: &Interpreter, regs: &mut [Value]) -> Result<(), NativeError> {
        if regs
            .get(self.iterator)
            .and_then(|v| v.as_generator())
            .is_none()
        {
            return Err(mismatch());
        }
        let prototype = vm
            .shared_generator_object_prototype(false)
            .ok_or_else(mismatch)?;
        let desc = crate::object::get_own_descriptor(prototype, vm.gc_heap(), "next")
            .ok_or_else(mismatch)?;
        let crate::object::DescriptorKind::Data { value } = desc.kind else {
            return Err(mismatch());
        };
        let slot = regs.get_mut(self.next).ok_or_else(mismatch)?;
        if !slot.is_undefined() || !vm.is_generator_next(value) {
            return Err(mismatch());
        }
        *slot = value;
        Ok(())
    }
}

pub(in crate::snapshot::data) fn capture(
    vm: &Interpreter,
    encoder: &mut Encoder,
    iterator: JsGenerator,
    functions: &[(&str, Value)],
) -> Result<(), &'static str> {
    iterator.with_body(vm.gc_heap(), |body| {
        if body.is_async
            || body.done
            || body.expando.is_some()
            || body.resume_dst == JsGenerator::RESUME_DST_NONE
            || body.yielded.is_some()
        {
            return Err(INVALID);
        }
        let frame = body.frame.as_deref().ok_or(INVALID)?;
        let cold = body.cold.as_deref().ok_or(INVALID)?;
        if !matches!(cold.suspension, Some(crate::frame_state::SuspensionOwner::Generator(g)) if g.ptr_eq(&iterator))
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
            let cold = ColdFrame {
                suspension: Some(crate::frame_state::SuspensionOwner::Generator(iterator)),
                ..ColdFrame::default()
            };
            // Publish the traced frame before the receiver allocates its prototype.
            iterator.park(
                vm.gc_heap_mut(),
                frame,
                Some(Box::new(cold)),
                crate::generator::Suspension::Yield {
                    kind_dst: kind,
                    value_dst: site.dst,
                    delegating: site.delegate.is_some(),
                    yielded: None,
                },
            );
            let function = vm.escape_scoped(callee);
            let (prototype, _) = vm
                .materialized_function_prototype(
                    &mut crate::ActivationStack::new(),
                    &site.context,
                    function.as_closure(vm.gc_heap()),
                    site.header.function_id,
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
