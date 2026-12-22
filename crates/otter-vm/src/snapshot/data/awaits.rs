//! Transfer ready and Promise-backed async frames without executing their prefix.
//!
//! # Contents
//! Verify the selected await site and handler layout, retain registers live
//! on settlement, and reattach the frame to the ordinary async machinery.
//!
//! # Invariants
//! The receiver derives the function ID, PC and destination from its verified
//! code. No frame pointer, context, native metadata or executable is imported.
//! Register layouts and function source must agree. All allocations finish
//! under traced handles before publishing a job or a pending reaction pair.
//!
//! # See also
//! [`crate::async_ops`] owns execution and result settlement.

use super::{
    Encoder, Field, INVALID, Interpreter, LIMIT, Local, NativeError, NativeScope, Reader, Value,
};
use crate::{
    ExecutionContext, JsPromiseHandle,
    cold_frame::ColdFrame,
    frame_state::{AsyncFrameState, ParkedFrameState},
    microtask::{Microtask, MicrotaskKind},
    native_abi::VmFrameHeader,
};
use otter_bytecode::{Op, Operand};
use std::fmt::Write;

pub(super) mod bindings;
mod live;

const UNSUPPORTED: &str = "unsupported suspended async frame";
const MAX_SLOTS: usize = 256;

// Only the ordinal crosses the process boundary. A register can be reused
// by several awaits, so the donor identifies the site by its resume PC.
enum Selector {
    ResumePc(u32),
    Ordinal(u32),
}

struct Site {
    ordinal: u32,
    context: ExecutionContext,
    header: VmFrameHeader,
    dst: u16,
    layout: String,
    bindings: Option<bindings::Layout>,
}

impl Site {
    fn source(&self) -> Option<&str> {
        self.context.function_source_text(self.header.function_id)
    }
}

fn function_id(vm: &Interpreter, callee: Value) -> Option<u32> {
    callee.as_function().or_else(|| {
        callee
            .as_closure(vm.gc_heap())
            .map(|c| c.cached_function_id)
    })
}

// Branch and handler destinations always come from local code.
// Only a direct, compiler-owned closure register can name context slots.
fn site(vm: &Interpreter, callee: Value, selector: Selector) -> Option<Site> {
    let id = function_id(vm, callee)?;
    let context = vm.function_context(None, id).ok()?;
    let f = context.function(id)?;
    if !f.is_async
        || f.is_generator
        || f.is_async_generator
        || f.is_method
        || f.is_arrow
        || f.needs_arguments
        || f.has_rest
        || f.handlers.len() > 512
        || f.contains_direct_eval
        || f.lazy.is_some()
        || !f.scopes.is_empty()
        || f.is_module
    {
        return None;
    }
    let code = context.exec_function(id)?;
    let mut header = VmFrameHeader::interpreter(id, f.register_count()?);
    if header.register_count as usize > MAX_SLOTS || code.instruction_count() > 512 {
        return None;
    }
    let mut layout = format!("{} {}", f.param_count, f.is_strict);
    for handler in &f.handlers {
        if handler.target < handler.end {
            return None;
        }
        write!(
            layout,
            " h{}.{}.{}.{}",
            handler.start, handler.end, handler.target, handler.exception
        )
        .ok()?;
    }
    let mut bindings = None;
    let mut selected = None;
    let mut ordinal = 0;
    for pc in 0..code.instruction_count() {
        let ins = code.instr_at_index(pc as usize)?;
        match ins.op {
            Op::LoadClosureContext if pc == 0 => {
                bindings = Some(bindings::Layout::new(ins.reg(0)));
            }
            Op::LoadContextSlot
            | Op::LoadContextSlotChecked
            | Op::StoreContextSlot
            | Op::StoreContextSlotChecked => {
                let Operand::Imm32(coord) = code.operand(ins, 2)? else {
                    return None;
                };
                bindings.as_mut()?.record(ins.reg(1), coord)?;
            }
            Op::Await => {
                if match selector {
                    Selector::ResumePc(next) => next == pc + 1,
                    Selector::Ordinal(index) => index == ordinal,
                } {
                    header.pc = pc + 1;
                    selected = Some((ordinal, ins.reg(0)));
                }
                ordinal += 1;
            }
            Op::Jump
            | Op::JumpIfFalse
            | Op::JumpIfTrue
            | Op::JumpIfNullish
            | Op::LessThan
            | Op::LessEq
            | Op::GreaterThan
            | Op::GreaterEq
            | Op::LessThanImm
            | Op::Equal
            | Op::NotEqual
            | Op::NotEqualImm
            | Op::LogicalNot
            | Op::ToBoolean
            | Op::EqualImm
            | Op::Nop
            | Op::LoadUndefined
            | Op::LoadNull
            | Op::LoadTrue
            | Op::LoadFalse
            | Op::LoadString
            | Op::LoadInt32
            | Op::LoadNumber
            | Op::LoadLocal
            | Op::StoreLocal
            | Op::Add
            | Op::Sub
            | Op::Mul
            | Op::Div
            | Op::AddImm
            | Op::SubImm
            | Op::Increment
            | Op::ToNumeric
            | Op::ToNumber
            | Op::LoadGlobalOrThrow
            | Op::LoadGlobalOrUndefined
            | Op::StoreGlobalBinding
            | Op::StoreGlobalChecked
            | Op::LoadProperty
            | Op::Return
            | Op::ReturnUndefined
            | Op::ReturnValue
            | Op::Throw => {}
            _ => return None,
        }
        write!(layout, " {}", ins.op.mnemonic()).ok()?;
        for index in 0..code.operand_count(ins) {
            match code.operand(ins, index)? {
                Operand::Register(reg) => write!(layout, ".{reg}").ok()?,
                Operand::Imm32(n) => write!(layout, ":{n}").ok()?,
                Operand::ConstIndex(_) => {}
            }
        }
    }
    if header.pc >= code.instruction_count() {
        return None;
    }
    if let Some(binding) = &bindings {
        binding.describe(vm, callee, &mut layout)?;
    }
    let (ordinal, dst) = selected?;
    Some(Site {
        ordinal,
        context,
        header,
        dst,
        layout,
        bindings,
    })
}

pub(super) fn capture(
    vm: &Interpreter,
    encoder: &mut Encoder,
    frame: &ParkedFrameState,
    cold: &ColdFrame,
    dst: u16,
    fulfilled: Option<bool>,
) -> Result<JsPromiseHandle, &'static str> {
    if cold.generator_owner.is_some()
        || cold.pending_to_primitive.is_some()
        || cold.pending_bind_function.is_some()
        || cold.pending_get_iterator.is_some()
        || cold.pending_iterator_next.is_some()
        || cold.osr_origin.is_some()
        || cold.tier_retraining.is_some()
        || !frame.arguments_object.is_null()
        || !frame.new_target_value.is_undefined()
        || !frame.construct_layout.is_null()
        || !frame.derived_this_context.is_null()
    {
        return Err(UNSUPPORTED);
    }
    let target = site(vm, frame.self_value, Selector::ResumePc(frame.header.pc))
        .ok_or("async function has no matching supported await site")?;
    let (regs, args) = frame.checkpoint_inputs();
    if frame.header.function_id != target.header.function_id
        || dst != target.dst
        || regs.len() != target.header.register_count as usize
        || args.len() > MAX_SLOTS
    {
        return Err(UNSUPPORTED);
    }
    encoder.string(target.source().ok_or("async source unavailable")?)?;
    encoder.string(&target.layout)?;
    encoder.output.u32(target.ordinal);
    // A pending frame still needs its registers for possible fulfillment.
    if let Some(fulfilled) = fulfilled {
        encoder.output.u8(u8::from(fulfilled));
    }
    let global = frame.this_value.as_object() == Some(*vm.global_this());
    if !global && !frame.this_value.is_undefined() {
        return Err(UNSUPPORTED);
    }
    encoder.output.u8(u8::from(global));
    encoder.count(regs.len())?;
    let live = live::on_resume(&target, fulfilled).ok_or(UNSUPPORTED)?;
    for (idx, &value) in regs.iter().enumerate() {
        encoder.value(
            vm,
            if live.contains(idx) && !target.bindings.as_ref().is_some_and(|b| b.reg == idx) {
                value
            } else {
                Value::undefined()
            },
        )?;
    }
    encoder.count(args.len())?;
    for &arg in args {
        encoder.value(vm, arg)?;
    }
    if let Some(binding) = target.bindings {
        binding.capture(vm, encoder, frame.self_value, regs)?;
    } else {
        encoder.output.u32(u32::MAX);
    }
    Ok(cold.async_state.as_ref().ok_or(UNSUPPORTED)?.result_promise)
}

pub(super) struct Resume<'a> {
    ordinal: u32,
    source: &'a str,
    layout: &'a str,
    fulfilled: Option<bool>,
    global: bool,
    regs: Vec<Field<'a>>,
    args: Vec<Field<'a>>,
    environment: Option<usize>,
}

pub(super) fn decode<'a>(
    reader: &mut Reader<'a>,
    ready: bool,
    environments: &mut Vec<Vec<Field<'a>>>,
) -> Result<Resume<'a>, &'static str> {
    let source = reader.input.str().ok_or(INVALID)?;
    let layout = reader.input.str().ok_or(INVALID)?;
    let ordinal = reader.input.u32().ok_or(INVALID)?;
    let mut flag = || match reader.input.u8() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => Err(INVALID),
    };
    let fulfilled = ready.then(&mut flag).transpose()?;
    let global = flag()?;
    let fields = |reader: &mut Reader<'a>| {
        let count = reader.input.record_count(1).ok_or(INVALID)?;
        if count > MAX_SLOTS {
            return Err(LIMIT);
        }
        reader.remaining = reader.remaining.checked_sub(count).ok_or(LIMIT)?;
        (0..count)
            .map(|_| reader.field(false).ok_or(INVALID))
            .collect::<Result<Vec<_>, _>>()
    };
    let regs = fields(reader)?;
    let args = fields(reader)?;
    let environment = match reader.input.u32().ok_or(INVALID)? {
        u32::MAX => None,
        n if n as usize <= environments.len() => {
            if n as usize == environments.len() {
                let slots = fields(reader)?;
                if slots.is_empty() {
                    return Err(INVALID);
                }
                environments.push(slots);
            }
            Some(n as usize)
        }
        _ => return Err(INVALID),
    };
    Ok(Resume {
        ordinal,
        source,
        layout,
        fulfilled,
        global,
        regs,
        args,
        environment,
    })
}

impl Resume<'_> {
    pub(super) fn install<'s>(
        &self,
        scope: &mut NativeScope<'s, '_>,
        shells: &[Local<'s>],
        callee: Local<'s>,
        input: Local<'s>,
        result: Local<'s>,
        environments: &mut bindings::Environments<'_, 's>,
    ) -> Result<(), NativeError> {
        let mismatch = || NativeError::TypeError {
            name: "async checkpoint",
            reason: "incompatible function or register layout".into(),
        };
        // A fresh template can still hold a lazy record. Compile only the
        // receiver's own matching source without entering the function.
        scope.with_turn_parts(|vm, _| {
            let value = vm.escape_scoped(callee);
            let id = function_id(vm, value).ok_or_else(mismatch)?;
            let code = vm.function_context(None, id).map_err(|_| mismatch())?;
            if code.function(id).ok_or_else(mismatch)?.lazy.is_some() {
                if code.function_source_text(id) != Some(self.source) {
                    return Err(mismatch());
                }
                let outer = bindings::context(vm, value).unwrap_or_else(Value::undefined);
                vm.compile_lazy_body(&code, id, outer).map_err(|error| {
                    crate::native_function::vm_to_native_error(vm, error, "async checkpoint")
                })?;
            }
            Ok(())
        })?;
        let target = scope
            .with_turn_parts(|vm, _| {
                site(
                    vm,
                    vm.escape_scoped(callee),
                    Selector::Ordinal(self.ordinal),
                )
            })
            .ok_or_else(mismatch)?;
        if target.source() != Some(self.source)
            || target.layout != self.layout
            || self.regs.len() != target.header.register_count as usize
        {
            return Err(mismatch());
        }
        let mut materialize = |fields: &[Field<'_>]| {
            fields
                .iter()
                .map(|f| f.materialize(scope, shells))
                .collect::<Result<Vec<_>, _>>()
        };
        let regs = materialize(&self.regs)?;
        let args = materialize(&self.args)?;
        match (&target.bindings, self.environment) {
            (None, None) => {}
            (Some(binding), Some(id))
                if matches!(
                    self.regs.get(binding.reg),
                    Some(Field::Primitive(super::UNDEFINED))
                ) =>
            {
                environments.bind(scope, shells, callee, id, binding)?;
            }
            _ => return Err(mismatch()),
        }
        scope.with_turn_parts(|vm, _| {
            let receiver = if self.global {
                Value::object(*vm.global_this())
            } else {
                Value::undefined()
            };
            let mut registers: smallvec::SmallVec<[Value; 8]> =
                regs.into_iter().map(|v| vm.escape_scoped(v)).collect();
            if let Some(binding) = target.bindings {
                registers[binding.reg] =
                    bindings::context(vm, vm.escape_scoped(callee)).ok_or_else(mismatch)?;
            }
            let frame = ParkedFrameState::from_inputs(
                target.header,
                registers,
                args.into_iter().map(|v| vm.escape_scoped(v)).collect(),
                0,
                vm.escape_scoped(callee),
                receiver,
                Value::undefined(),
                crate::JsObject::null(),
                None,
            );
            let mut cold = ColdFrame::default();
            cold.async_state = Some(AsyncFrameState {
                result_promise: vm.escape_scoped(result).as_promise().ok_or_else(mismatch)?,
            });
            let Some(fulfilled) = self.fulfilled else {
                let parked = crate::generator::alloc_parked_frame(
                    vm.gc_heap_mut(),
                    frame,
                    Some(Box::new(cold)),
                )
                .map_err(|error| NativeError::OutOfMemory {
                    name: "async checkpoint",
                    requested_bytes: error.requested_bytes(),
                    heap_limit_bytes: error.heap_limit_bytes(),
                })?;
                // Parking can move the awaited Promise. Read its traced shell again.
                let parent = vm.escape_scoped(input).as_promise().ok_or_else(mismatch)?;
                let outcome = parent.perform_async_resume_then(
                    vm.gc_heap_mut(),
                    parked,
                    target.dst,
                    crate::promise::PromiseCapability::none(),
                    None,
                    Some(target.context),
                    Value::undefined(),
                    0,
                );
                debug_assert!(outcome.immediate_job.is_none());
                return Ok(());
            };
            let value = vm.escape_scoped(input);
            vm.microtasks_mut().enqueue(Microtask {
                callee: Value::undefined(),
                this_value: Value::undefined(),
                args: smallvec::smallvec![value],
                context: Some(target.context),
                realm_id: 0,
                result_capability: None,
                async_context: Value::undefined(),
                kind: MicrotaskKind::AsyncResume {
                    frame: Box::new(frame),
                    cold: Some(Box::new(cold)),
                    await_dst: target.dst,
                    fulfilled,
                },
            });
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_gc::image_codec::{ImageReader, ImageWriter};

    #[test]
    fn validate_frame_counts_and_flags_before_materialization() {
        let mut input = ImageWriter::new();
        input.str("source");
        input.str("layout");
        input.u32(0);
        let flags = input.byte_len();
        input.u8(1);
        input.u8(0);
        let count = input.byte_len();
        input.len(MAX_SLOTS);
        for _ in 0..MAX_SLOTS {
            input.u8(super::super::UNDEFINED);
        }
        input.len(0);
        input.u32(u32::MAX);
        let mut bytes = input.into_bytes();
        let valid = |data: &[u8], remaining| {
            let mut reader = Reader {
                input: ImageReader::new(data),
                remaining,
                discovered: 0,
            };
            decode(&mut reader, true, &mut Vec::new()).is_ok() && reader.input.is_empty()
        };
        assert!(valid(&bytes, MAX_SLOTS));
        assert!(!valid(&bytes, MAX_SLOTS - 1));
        for end in 0..bytes.len() {
            assert!(!valid(&bytes[..end], MAX_SLOTS));
        }
        for index in [flags, flags + 1] {
            let saved = bytes[index];
            bytes[index] = 2;
            assert!(!valid(&bytes, MAX_SLOTS));
            bytes[index] = saved;
        }
        let end = bytes.len();
        bytes[end - 4..].copy_from_slice(&1u32.to_le_bytes());
        assert!(!valid(&bytes, usize::MAX)); // no previous environment
        bytes[end - 4..].copy_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        assert!(!valid(&bytes, usize::MAX)); // empty environment
        bytes[end..].copy_from_slice(&1u32.to_le_bytes());
        bytes.push(super::super::UNDEFINED);
        assert!(valid(&bytes, MAX_SLOTS + 1));
        assert!(!valid(&bytes, MAX_SLOTS));
        bytes[count..count + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(!valid(&bytes, usize::MAX));
    }
}
