//! Transfer async and synchronous generator frames without replaying guest code.
//!
//! # Contents
//! Verify the selected await or yield site and handler layout, retain registers live
//! on resume, and restore the frame to its job or generator.
//!
//! # Invariants
//! The receiver derives the function ID, PC and destination from its verified
//! code. No frame pointer, context, native metadata or executable is imported.
//! Calls completed before suspension never replay. Later calls read their callee
//! and every argument through the receiver's verified instruction schema.
//! Register layouts and function source must agree. All allocations finish
//! under traced handles before publishing a job or a pending reaction pair.
//!
//! # See also
//! [`crate::async_ops`] owns result settlement. [`crate::generator`] owns suspended generators.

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

pub(super) mod generators;
const UNSUPPORTED: &str = "unsupported suspended frame";
const MAX_INSTRUCTIONS: u32 = 512;
const MAX_SLOTS: usize = 256;

// Only the ordinal crosses the process boundary. A register can be reused
// by several suspension sites, so the donor identifies the site by its resume PC.
enum Selector {
    ResumePc(u32),
    Ordinal(u32),
}

struct Site {
    ordinal: u32,
    context: ExecutionContext,
    header: VmFrameHeader,
    dst: u16,
    kind_dst: Option<u16>,
    delegate: Option<generators::Delegate>,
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
fn site(vm: &Interpreter, callee: Value, selector: Selector, suspension: Op) -> Option<Site> {
    let id = function_id(vm, callee)?;
    if vm.function_realm_id(id) != 0 {
        return None;
    }
    let context = vm.function_context(None, id).ok()?;
    let f = context.function(id)?;
    if f.is_async != (suspension == Op::Await)
        || f.is_generator != (suspension == Op::Yield)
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
    if header.register_count as usize > MAX_SLOTS || code.instruction_count() > MAX_INSTRUCTIONS {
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
            Op::GeneratorStart if suspension == Op::Yield => {}
            Op::SymbolLoad | Op::LoadElement | Op::IteratorClose | Op::NewError | Op::TypeOf
                if suspension == Op::Yield => {}
            op if op == suspension || (suspension == Op::Yield && op == Op::YieldDelegate) => {
                if match selector {
                    Selector::ResumePc(next) => next == pc + 1,
                    Selector::Ordinal(index) => index == ordinal,
                } {
                    header.pc = pc + 1;
                    let delegate = if op == Op::YieldDelegate {
                        Some(generators::Delegate::at(code, pc as usize)?)
                    } else {
                        None
                    };
                    selected = Some(if suspension == Op::Yield {
                        (ordinal, ins.reg(1), Some(ins.reg(0)), delegate)
                    } else {
                        (ordinal, ins.reg(0), None, None)
                    });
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
            | Op::Call
            | Op::CallMethodValue
            | Op::CallWithThis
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
    let (ordinal, dst, kind_dst, delegate) = selected?;
    Some(Site {
        ordinal,
        context,
        header,
        dst,
        kind_dst,
        delegate,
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
    if cold.generator_owner.is_some() {
        return Err(UNSUPPORTED);
    }
    capture_frame(vm, encoder, frame, cold, dst, None, fulfilled)?;
    Ok(cold.async_state.as_ref().ok_or(UNSUPPORTED)?.result_promise)
}

fn capture_frame(
    vm: &Interpreter,
    encoder: &mut Encoder,
    frame: &ParkedFrameState,
    cold: &ColdFrame,
    dst: u16,
    kind_dst: Option<u16>,
    fulfilled: Option<bool>,
) -> Result<(), &'static str> {
    if cold.pending_to_primitive.is_some()
        || cold.pending_bind_function.is_some()
        || cold.pending_get_iterator.is_some()
        || cold.pending_iterator_next.is_some()
        || cold.osr_origin.is_some()
        || cold.yield_on_optimized_exit
        || cold.tier_retraining.is_some()
        || !frame.arguments_object.is_null()
        || !frame.new_target_value.is_undefined()
        || !frame.construct_layout.is_null()
        || !frame.derived_this_context.is_null()
    {
        return Err(UNSUPPORTED);
    }
    let target = site(
        vm,
        frame.self_value,
        Selector::ResumePc(frame.header.pc),
        if kind_dst.is_some() {
            Op::Yield
        } else {
            Op::Await
        },
    )
    .ok_or("function has no matching supported suspension site")?;
    let (regs, args) = frame.checkpoint_inputs();
    if frame.header.function_id != target.header.function_id
        || kind_dst != target.kind_dst
        || dst != target.dst
        || regs.len() != target.header.register_count as usize
        || args.len() > MAX_SLOTS
    {
        return Err(UNSUPPORTED);
    }
    encoder.string(target.source().ok_or("frame source unavailable")?)?;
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
    if let Some(delegate) = &target.delegate {
        delegate.validate(vm, regs, live)?;
    }
    for (idx, &value) in regs.iter().enumerate() {
        encoder.value(
            vm,
            if live.contains(idx)
                && !target.delegate.as_ref().is_some_and(|d| d.next == idx)
                && !target.bindings.as_ref().is_some_and(|b| b.reg == idx)
            {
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
        encoder.count(0)?;
    }
    Ok(())
}

pub(super) struct Resume<'a> {
    ordinal: u32,
    source: &'a str,
    layout: &'a str,
    fulfilled: Option<bool>,
    global: bool,
    regs: Vec<Field<'a>>,
    args: Vec<Field<'a>>,
    chain: Vec<usize>,
}

pub(super) fn decode<'a>(
    reader: &mut Reader<'a>,
    ready: bool,
    environments: &mut Vec<bindings::Environment<'a>>,
) -> Result<Resume<'a>, &'static str> {
    let source = reader.input.str().ok_or(INVALID)?;
    let layout = reader.input.str().ok_or(INVALID)?;
    let ordinal = reader.input.u32().ok_or(INVALID)?;
    // The suspension needs an instruction after it. Reject impossible
    // frames before reserving their vectors or building the target isolate.
    if source.is_empty() || layout.is_empty() || ordinal >= MAX_INSTRUCTIONS - 1 {
        return Err(INVALID);
    }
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
    if regs.is_empty() {
        return Err(INVALID);
    }
    let args = fields(reader)?;
    let depth = reader.input.record_count(4).ok_or(INVALID)?;
    if depth > bindings::MAX_DEPTH {
        return Err(LIMIT);
    }
    reader.remaining = reader.remaining.checked_sub(depth).ok_or(LIMIT)?;
    let mut chain = Vec::with_capacity(depth);
    for _ in 0..depth {
        let id = reader.input.u32().ok_or(INVALID)? as usize;
        let parent = chain.last().copied();
        if id > environments.len() {
            return Err(INVALID);
        }
        if id == environments.len() {
            let slots = fields(reader)?;
            if slots.is_empty() {
                return Err(INVALID);
            }
            environments.push(bindings::Environment {
                parent,
                fields: slots,
            });
        } else if environments[id].parent != parent {
            return Err(INVALID);
        }
        chain.push(id);
    }
    chain.reverse(); // bytecode depth zero names the innermost context
    Ok(Resume {
        ordinal,
        source,
        layout,
        fulfilled,
        global,
        regs,
        args,
        chain,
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
        self.with_frame(
            scope,
            shells,
            callee,
            Op::Await,
            environments,
            |vm, target, frame| {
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
            },
        )
    }

    fn with_frame<'s>(
        &self,
        scope: &mut NativeScope<'s, '_>,
        shells: &[Local<'s>],
        callee: Local<'s>,
        suspension: Op,
        environments: &mut bindings::Environments<'_, 's>,
        install: impl FnOnce(&mut Interpreter, Site, ParkedFrameState) -> Result<(), NativeError>,
    ) -> Result<(), NativeError> {
        let mismatch = || NativeError::TypeError {
            name: "frame checkpoint",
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
                    crate::native_function::vm_to_native_error(vm, error, "frame checkpoint")
                })?;
            }
            // Linking may have forwarded the record to a new chunk. Admit
            // its body before the structural site check so a quota error
            // cannot be reported as an incompatible checkpoint.
            vm.function_context(None, id)
                .map_err(|_| mismatch())?
                .try_exec_function(id)
                .map_err(|error| NativeError::Resource { error })?
                .ok_or_else(mismatch)?;
            Ok(())
        })?;
        let target = scope
            .with_turn_parts(|vm, _| {
                site(
                    vm,
                    vm.escape_scoped(callee),
                    Selector::Ordinal(self.ordinal),
                    suspension,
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
        match &target.bindings {
            None if self.chain.is_empty() => {}
            Some(binding)
                if matches!(
                    self.regs.get(binding.reg),
                    Some(Field::Primitive(super::UNDEFINED))
                ) =>
            {
                environments.bind(scope, callee, &self.chain, binding)?;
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
            if let Some(binding) = &target.bindings {
                registers[binding.reg] =
                    bindings::context(vm, vm.escape_scoped(callee)).ok_or_else(mismatch)?;
            }
            if let Some(delegate) = &target.delegate {
                delegate.restore(vm, &mut registers)?;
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
            install(vm, target, frame)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_gc::image_codec::{ImageReader, ImageWriter};

    #[test]
    fn shared_environment_cannot_change_its_parent() {
        for (ids, valid) in [(&[0, 1][..], true), (&[1], false), (&[2, 1], false)] {
            let mut input = ImageWriter::new();
            input.str("source");
            input.str("layout");
            input.u32(0);
            input.u8(0);
            input.len(1);
            input.u8(super::super::UNDEFINED);
            input.len(0);
            let mut environments: Vec<_> = [None, Some(0)]
                .into_iter()
                .map(|parent| bindings::Environment {
                    parent,
                    fields: vec![Field::Primitive(super::super::UNDEFINED)],
                })
                .collect();
            input.len(ids.len());
            for &id in ids {
                input.u32(id);
                if id as usize >= environments.len() {
                    input.len(1);
                    input.u8(super::super::UNDEFINED);
                }
            }
            let bytes = input.into_bytes();
            let mut reader = Reader {
                input: ImageReader::new(&bytes),
                remaining: 4,
                discovered: 0,
            };
            assert_eq!(decode(&mut reader, false, &mut environments).is_ok(), valid);
        }
    }

    #[test]
    fn bound_the_lexical_chain_before_restoring_slots() {
        for depth in [bindings::MAX_DEPTH, bindings::MAX_DEPTH + 1] {
            let mut input = ImageWriter::new();
            input.str("source");
            input.str("layout");
            input.u32(0);
            input.u8(0);
            input.len(1);
            input.u8(super::super::UNDEFINED);
            input.len(0);
            input.len(depth);
            for id in 0..depth {
                input.u32(id as u32);
                input.len(1);
                input.u8(super::super::UNDEFINED);
            }
            let bytes = input.into_bytes();
            let mut reader = Reader {
                input: ImageReader::new(&bytes),
                remaining: 1 + depth * 2,
                discovered: 0,
            };
            let mut environments = Vec::new();
            let result = decode(&mut reader, false, &mut environments);
            if depth > bindings::MAX_DEPTH {
                assert!(matches!(result, Err(LIMIT)));
                assert!(environments.is_empty());
            } else {
                assert_eq!(result.unwrap().chain.len(), depth);
                assert_eq!(reader.remaining, 0);
                assert!(reader.input.is_empty());
            }
        }
    }

    #[test]
    fn reject_impossible_frames_before_restoring_the_receiver() {
        for (source, layout, ordinal, width, valid) in [
            ("f", "op", MAX_INSTRUCTIONS - 2, 1, true),
            ("f", "op", MAX_INSTRUCTIONS - 1, 1, false),
            ("f", "op", u32::MAX, 1, false),
            ("f", "op", 0, 0, false),
            ("", "op", 0, 1, false),
            ("f", "", 0, 1, false),
        ] {
            let mut input = ImageWriter::new();
            input.str(source);
            input.str(layout);
            input.u32(ordinal);
            input.u8(0);
            input.len(width);
            for _ in 0..width {
                input.u8(super::super::UNDEFINED);
            }
            input.len(0);
            input.len(0);
            let bytes = input.into_bytes();
            let mut reader = Reader {
                input: ImageReader::new(&bytes),
                remaining: 1,
                discovered: 0,
            };
            assert_eq!(decode(&mut reader, false, &mut Vec::new()).is_ok(), valid);
        }
    }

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
        input.len(0);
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
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        assert!(!valid(&bytes, usize::MAX)); // missing environment
        bytes[end..end + 4].copy_from_slice(&0u32.to_le_bytes());
        assert!(!valid(&bytes, usize::MAX)); // empty environment
        bytes[end + 4..].copy_from_slice(&1u32.to_le_bytes());
        bytes.push(super::super::UNDEFINED);
        assert!(valid(&bytes, MAX_SLOTS + 2));
        assert!(!valid(&bytes, MAX_SLOTS + 1));
        bytes[end - 4..end].copy_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        assert!(!valid(&bytes, usize::MAX)); // repeated parent
        bytes.truncate(bytes.len() - 4);
        bytes[end - 4..end].copy_from_slice(&1u32.to_le_bytes());
        bytes[count..count + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(!valid(&bytes, usize::MAX));
    }
}
