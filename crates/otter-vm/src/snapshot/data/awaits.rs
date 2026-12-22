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
}

impl Site {
    fn source(&self) -> Option<&str> {
        self.context.function_source_text(self.header.function_id)
    }
}

// Forward control flow only. Handler destinations always come from local code.
// Context slots, iterator state and special receivers are not portable.
fn site(vm: &Interpreter, callee: Value, selector: Selector) -> Option<Site> {
    let id = callee.as_function().or_else(|| {
        callee
            .as_closure(vm.gc_heap())
            .map(|c| c.cached_function_id)
    })?;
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
    let mut selected = None;
    let mut ordinal = 0;
    for pc in 0..code.instruction_count() {
        let ins = code.instr_at_index(pc as usize)?;
        match ins.op {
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
            Op::Jump | Op::JumpIfFalse | Op::JumpIfTrue | Op::JumpIfNullish => {
                if !matches!(code.operand(ins, 0)?, Operand::Imm32(delta) if delta >= 0) {
                    return None;
                }
            }
            Op::EqualImm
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
    let (ordinal, dst) = selected?;
    Some(Site {
        ordinal,
        context,
        header,
        dst,
        layout,
    })
}

#[derive(Clone, Copy, Default)]
struct Live([u64; MAX_SLOTS / 64]);

impl Live {
    fn contains(self, reg: usize) -> bool {
        self.0[reg / 64] & (1 << (reg % 64)) != 0
    }

    fn set(&mut self, reg: usize, keep: bool) -> Option<()> {
        let word = self.0.get_mut(reg / 64)?;
        let mask = 1 << (reg % 64);
        if keep {
            *word |= mask;
        } else {
            *word &= !mask;
        }
        Some(())
    }

    fn merge(&mut self, other: Self) {
        for (word, extra) in self.0.iter_mut().zip(other.0) {
            *word |= extra;
        }
    }
}

// Forward edges allow a single reverse pass. At the suspended instruction
// the input has already been consumed. Only fulfillment writes the output.
// A throw reaches the innermost handler with the pre-operation registers,
// except for the exception slot filled by the unwinder.
fn live_on_resume(site: &Site, fulfilled: Option<bool>) -> Option<Live> {
    use otter_bytecode::opcode_schema::{RegisterSource, operand_spec_at};
    let code = site.context.exec_function(site.header.function_id)?;
    let start = site.header.pc as usize - 1;
    let end = code.instruction_count() as usize;
    let mut live = vec![Live::default(); end + 1];
    for pc in (start..end).rev() {
        let ins = code.instr_at_index(pc)?;
        let mut needed = live[pc + 1];
        match ins.op {
            Op::Return | Op::ReturnValue | Op::ReturnUndefined | Op::Throw => {
                needed = Live::default()
            }
            Op::Jump | Op::JumpIfFalse | Op::JumpIfTrue | Op::JumpIfNullish => {
                let Operand::Imm32(delta) = code.operand(ins, 0)? else {
                    return None;
                };
                let target = live.get(pc + 1 + usize::try_from(delta).ok()?)?;
                if ins.op == Op::Jump {
                    needed = *target;
                } else {
                    needed.merge(*target);
                }
            }
            _ => {}
        }
        if pc == start && fulfilled == Some(false) {
            needed = Live::default();
        }
        // Collect reads separately so an aliased output never kills an input.
        let mut reads = Live::default();
        for index in 0..code.operand_count(ins) {
            let spec = operand_spec_at(ins.op, index)?;
            let access = spec.register_access;
            let Some(source) = spec.register_source else {
                continue;
            };
            let base = match (source, code.operand(ins, index)?) {
                (RegisterSource::RegisterOperand, Operand::Register(r)) => usize::from(r),
                (RegisterSource::Imm32RegisterIndex, Operand::Imm32(r)) => {
                    usize::try_from(r).ok()?
                }
                _ => return None,
            };
            for reg in base..base + usize::from(access.width()) {
                if access.writes() {
                    needed.set(reg, false)?;
                }
                if access.reads() && pc != start {
                    reads.set(reg, true)?;
                }
            }
        }
        needed.merge(reads);
        if (pc != start || fulfilled != Some(true))
            && let Some(handler) = code.control_flow().handler_at(pc as u32)
        {
            let mut landing = *live.get(handler.target as usize)?;
            landing.set(usize::from(handler.exception), false)?;
            needed.merge(landing);
        }
        live[pc] = needed;
    }
    Some(live[start])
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
    let live = live_on_resume(&target, fulfilled).ok_or(UNSUPPORTED)?;
    for (idx, &value) in regs.iter().enumerate() {
        encoder.value(
            vm,
            if live.contains(idx) {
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
}

pub(super) fn decode<'a>(reader: &mut Reader<'a>, ready: bool) -> Result<Resume<'a>, &'static str> {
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
    let mut fields = || {
        let count = reader.input.record_count(1).ok_or(INVALID)?;
        if count > MAX_SLOTS {
            return Err(LIMIT);
        }
        reader.remaining = reader.remaining.checked_sub(count).ok_or(LIMIT)?;
        (0..count)
            .map(|_| reader.field(false).ok_or(INVALID))
            .collect::<Result<Vec<_>, _>>()
    };
    Ok(Resume {
        ordinal,
        source,
        layout,
        fulfilled,
        global,
        regs: fields()?,
        args: fields()?,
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
    ) -> Result<(), NativeError> {
        let mismatch = || NativeError::TypeError {
            name: "async checkpoint",
            reason: "incompatible function or register layout".into(),
        };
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
        scope.with_turn_parts(|vm, _| {
            let receiver = if self.global {
                Value::object(*vm.global_this())
            } else {
                Value::undefined()
            };
            let frame = ParkedFrameState::from_inputs(
                target.header,
                regs.into_iter().map(|v| vm.escape_scoped(v)).collect(),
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
        let mut bytes = input.into_bytes();
        let valid = |data: &[u8], remaining| {
            let mut reader = Reader {
                input: ImageReader::new(data),
                remaining,
                discovered: 0,
            };
            decode(&mut reader, true).is_ok() && reader.input.is_empty()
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
        bytes[count..count + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(!valid(&bytes, usize::MAX));
    }
}
