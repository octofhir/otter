//! Register execution on the current published JavaScript frame.
//!
//! # Contents
//! - [Action] carries the result or decoded inputs directly to the driver.
//! - [Block::run] keeps the register bank and hands the fetched view directly to exits.
//! - Calls transfer control to the active stack. Returns and throws carry the value
//!   read from that same register bank before the frame is removed.
//! - Ordinary field hits write their result in the loop. Only other receivers
//!   need length checks or projected lookup.
//! - The first indexed read enters the slab with its decoded operands. Only
//!   subsequent words dispatch under the loan. Binary arms execute the selected
//!   operation directly and carry the operator to the driver only on a miss.
//! - Single stepping uses the same scalar and heap operations as ordinary execution.
//! - [flow] reads conditions from the current register bank.
//! - Synchronous array records open, step and close against live iteration proofs.
//! - Global reads use the linked function's realm and live lexical or object slot.
//!   Only the published driver resolves an absent or invalidated binding.
//! - Named and computed hits send an uncalled getter directly to dispatch.
//! - Projected named reads check virtual keys before probing shared holders.
//! - A computed object read with a proven key and handler stays immutable.
//!   A shape miss passes the verified atom to resolution after releasing loans.
//!
//! # Invariants
//! Only the loop advances the PC. One array pin covers scalar work and
//! reads from the same receiver. Any mutation or control transfer ends the borrow.
//! Every exit retains the source PC. Direct exits carry borrowed state only
//! until the handler consumes it. No action is queued across another call.
//! Argument reads separate incoming actuals from the callee's mutable slots.
//! Step hooks observe each source instruction before the evaluator runs.
//!
//! # See also
//! [super::heap_ops] handles noncollecting probes and stores.
//! [super] owns hooks, source observations, OSR and effectful handlers.

#![forbid(unsafe_code)]

use super::{
    BinaryOperator, CodeBlock, Interpreter, NumberValue, Op, PendingSourceWork, Value, VmError,
    WordInstruction, apply_branch, charge_word,
};
use crate::arithmetic_dispatch::{self, LooseCoercion, UnaryNumeric};
mod flow;
mod scalar;
use crate::element_feedback::LoadMiss;
use crate::executable::CodeBlockInstruction;
use crate::{ExecutionContext, Frame};
pub(super) use flow::branch;

use std::cell::Cell;

/// Data passed to an effectful operation never crosses a safepoint here.
/// The VM consumes these operands immediately, before any further fetch.
pub(super) enum Action<'a> {
    Fallthrough,
    Branch(i32),
    Binary(BinaryOperator, Value, Value, bool),
    Unary(UnaryNumeric, Value),
    Convert(Value),
    ToPrimitive(Value, otter_bytecode::ToPrimitiveHint),
    Loose(LooseCoercion),
    Getter(Value),
    ArgumentsMiss(Option<Value>),
    NamedLoad(
        crate::feedback::PropertyFeedbackSlot<'a>,
        crate::property_cache::NamedMiss,
    ),
    IndexedStore(
        crate::property_dispatch::StoreSite<'a>,
        crate::property_dispatch::IndexedSet,
        crate::property_dispatch::SetMiss<'a>,
    ),
    NamedStore(
        crate::feedback::PropertyFeedbackSlot<'a>,
        crate::property_ic::NamedStore<'a>,
    ),
    Invoke,
    Method,
    Return(Value),
    Throw(Value),
    IteratorNext(crate::iterator_record::RecordCursor),
    Global(crate::global_ops::GlobalLoadMiss),
    IndexedLoad(crate::element_feedback::LoadMiss),
    HasPrototype(crate::property_atom::AtomId),
    SlotFault(crate::context_ops::SlotFault),
    InvalidOperand,
    Opcode,
}

pub(super) struct Block<'a, 'r> {
    pub function: &'a CodeBlock,
    pub context: &'r ExecutionContext,
    pub registers: &'r [Cell<Value>],
    pub frame: &'r Frame,
    pub vm: &'r mut Interpreter,
}

// Both loops can execute register-only words. Expand these arms into the
// caller's match so there is one opcode selection even under a slab loan.
// The caller supplies the remaining arms and handles all control transfers.
macro_rules! match_word {
    ($block:expr, $word:expr, $pc:expr, $tier:expr, { $($op:pat => $body:expr),+ $(,)? }) => {{
        use BinaryOperator as B;
        let word: &WordInstruction = $word;
        let registers = $block.registers;
        let write = |value| $block.write(word.first_register(), value);
        match word.op {
            Op::Move => Ok(write(registers[word.direct_word(1) as usize].get())),
            Op::LoadUndefined => Ok(write(Value::UNDEFINED)),
            Op::LoadHole => Ok(write(Value::hole())),
            Op::LoadInt32 => Ok(write(Value::number_i32(word.direct_word(1) as i32))),
            Op::LoadPrimitive => Ok(write(Value::from_abi_bits(u64::from(word.direct_word(1))))),
            Op::ToNumber | Op::ToNumeric => {
                let input = registers[word.direct_word(1) as usize].get();
                let value = arithmetic_dispatch::fold_numeric_conversion(
                    word.op, input, &$block.vm.gc_heap,
                );
                Ok(value.map_or(Action::Convert(input), write))
            },
            Op::Neg | Op::BitwiseNot | Op::Increment => {
                Ok(match scalar::unary(word, registers, $pc, $tier) {
                    Ok(value) => write(value),
                    Err((op, input)) => Action::Unary(op, input),
                })
            },
            Op::Add | Op::AddImm => Ok(scalar::binary(registers, word, $pc, $tier, B::Add)),
            Op::Sub | Op::SubImm => Ok(scalar::binary(registers, word, $pc, $tier, B::Sub)),
            Op::Mul => Ok(scalar::binary(registers, word, $pc, $tier, B::Mul)),
            Op::Div => Ok(scalar::binary(registers, word, $pc, $tier, B::Div)),
            Op::Rem => Ok(scalar::binary(registers, word, $pc, $tier, B::Rem)),
            Op::Pow => Ok(scalar::binary(registers, word, $pc, $tier, B::Pow)),
            Op::BitwiseAnd | Op::BitwiseAndImm => Ok(scalar::binary(registers, word, $pc, $tier, B::BitwiseAnd)),
            Op::BitwiseOr => Ok(scalar::binary(registers, word, $pc, $tier, B::BitwiseOr)),
            Op::BitwiseXor => Ok(scalar::binary(registers, word, $pc, $tier, B::BitwiseXor)),
            Op::Shl => Ok(scalar::binary(registers, word, $pc, $tier, B::Shl)),
            Op::Shr => Ok(scalar::binary(registers, word, $pc, $tier, B::Shr)),
            Op::Ushr => Ok(scalar::binary(registers, word, $pc, $tier, B::Ushr)),
            Op::LessThan | Op::LessThanImm => Ok(scalar::binary(registers, word, $pc, $tier, B::LessThan)),
            Op::LessEq => Ok(scalar::binary(registers, word, $pc, $tier, B::LessEq)),
            Op::GreaterThan => Ok(scalar::binary(registers, word, $pc, $tier, B::GreaterThan)),
            Op::GreaterEq => Ok(scalar::binary(registers, word, $pc, $tier, B::GreaterEq)),
            $( $op => $body, )+
        }
    }};
}

impl<'a> Block<'a, '_> {
    #[inline(always)]
    pub(super) fn write(&self, dst: u16, value: Value) -> Action<'a> {
        self.registers[dst as usize].set(value);
        Action::Fallthrough
    }

    /// Hold one register bank until a call, a pending effect, or a tier boundary.
    /// Leave the first uncommitted word and its charge to the caller.
    #[inline]
    pub(super) fn run(
        &mut self,
        work: &mut u64,
        pc: &mut u32,
        training: Option<&mut PendingSourceWork<'_>>,
    ) -> Result<Option<(CodeBlockInstruction<'a>, Action<'a>)>, VmError> {
        match training {
            Some(source) => self.run_loop::<true, false>(work, pc, &mut source.pending, None),
            None => self.run_loop::<false, false>(work, pc, &mut 0, None),
        }
    }

    /// Hooks have already charged this word and own the next PC.
    pub(super) fn execute(
        &mut self,
        view: CodeBlockInstruction<'a>,
        tier: Option<&CodeBlock>,
    ) -> Result<Action<'a>, VmError> {
        let mut pc = view.instruction_pc;
        let exit = if tier.is_some() {
            self.run_loop::<true, true>(&mut 0, &mut pc, &mut 0, Some(view))
        } else {
            self.run_loop::<false, true>(&mut 0, &mut pc, &mut 0, Some(view))
        };
        Ok(exit?.expect("step has a fetched word").1)
    }

    #[inline(never)]
    fn run_loop<const TRAIN: bool, const STEP: bool>(
        &mut self,
        work: &mut u64,
        pc: &mut u32,
        pending: &mut u64,
        step: Option<CodeBlockInstruction<'a>>,
    ) -> Result<Option<(CodeBlockInstruction<'a>, Action<'a>)>, VmError> {
        let tier = TRAIN.then_some(self.function);
        let code = &self.function.code;
        let registers = self.registers;
        let mut index = *pc as usize;
        let mut units = 0u64;
        let mut count = 0;
        let exit = 'run: loop {
            let Some(view) = (if STEP { step } else { code.get(index) }) else {
                break Ok(None);
            };
            let mut next = index + 1;
            let result = match_word!(self, &view, index, tier, {
                Op::Equal
                | Op::NotEqual
                | Op::EqualImm
                | Op::NotEqualImm
                | Op::LooseEqual
                | Op::LooseNotEqual => Ok(self.equality(view, tier)),
                Op::Jump | Op::JumpIfTrue | Op::JumpIfFalse | Op::JumpIfNullish => {
                    Ok(self.jump(view, tier))
                },
                Op::LoadElement => {
                    let (dst, base, key) = view.triple();
                    let receiver = registers[base as usize].get();
                    let key = registers[key as usize].get();
                    if !TRAIN && !STEP && let Some(array) = receiver.as_array() {
                        if let Some(action) = self.dense_reads(array, view, key, &mut index, &mut units) {
                            let pending = code.get(index).expect("dense miss has a word");
                            break 'run Ok(Some((pending, action)));
                        }
                        continue 'run;
                    }
                    let feedback = tier.and_then(|f| f.feedback_recorder_at(index));
                    Ok(match self.vm.probe_element_load(feedback, receiver, key) {
                        Ok(value) => self.write(dst, value),
                        Err(LoadMiss::Object(_)) => self.object_load(view, dst, receiver, key),
                        Err(miss) => Action::IndexedLoad(miss),
                    })
                },
                Op::StoreElement | Op::StoreElementStrict => Ok(self.store_indexed(view, tier)),
                Op::LoadContextSlot | Op::LoadContextSlotChecked => Ok(self.load_context(view)),
                Op::StoreContextSlot | Op::StoreContextSlotChecked | Op::BindThisContextSlot => {
                    Ok(self.store_context(&view))
                },
                Op::SymbolLoad => {
                    Ok(match otter_bytecode::WellKnown::from_index(view.direct_word(1)) {
                        Some(key) => self.write(view.first_register(), Value::symbol(self.vm.well_known_symbols().get(key))),
                        None => Action::InvalidOperand,
                    })
                },
                Op::ToPrimitive => {
                    let (dst, src, hint) = view.triple();
                    let input = registers[src as usize].get();
                    Ok(if input.is_primitive() {
                        self.write(dst, input)
                    } else if let Some(hint) = otter_bytecode::ToPrimitiveHint::from_index(hint) {
                        Action::ToPrimitive(input, hint)
                    } else {
                        Action::InvalidOperand
                    })
                },
                Op::ToObject | Op::ToPropertyKey | Op::TypeOf => {
                    let input = registers[view.direct_word(1) as usize].get();
                    let result = match view.op {
                        Op::ToObject => input.is_object_type().then_some(input),
                        Op::ToPropertyKey => (input.is_string() || input.is_symbol() || input.is_number()).then_some(input),
                        _ => {
                            let kind = input.typeof_kind_with_heap(&self.vm.gc_heap);
                            let value = self.vm.cached_roots().typeof_strings[kind as usize].get();
                            (!value.is_undefined()).then_some(value)
                        }
                    };
                    Ok(result.map_or(Action::Convert(input), |v| self.write(view.first_register(), v)))
                },
                Op::Instanceof => Ok(self.instanceof(view)),
                Op::GetIterator => Ok(self.get_iterator(view)),
                Op::IteratorClose => Ok(self.close_iterator(view)),
                Op::IteratorNext => self.iterator_next(view, tier),
                Op::LoadArgumentsLength | Op::LoadArgumentsElement | Op::LoadMappedArgument => {
                    self.load_argument(view)
                },
                Op::LoadGlobalOrThrow | Op::LoadGlobalOrUndefined => Ok(self.load_global(view)),
                Op::GlobalBindingExists => Ok(self.global_exists(view)),
                Op::StoreGlobalBinding | Op::StoreGlobalChecked => Ok(self.store_global(view)),
                Op::CreateContext | Op::CopyContext => Ok(self.place_context(view)),
                Op::MakeFunction | Op::MakeClosure => Ok(self.place_callable(view)),
                Op::NewObject | Op::NewObjectLiteral | Op::NewArray | Op::NewArrayBoilerplate => {
                    Ok(self.place_literal(view))
                },
                Op::HasProperty => Ok(self.has_property(view)),
                Op::StoreProperty | Op::StorePropertyStrict => Ok(self.store_named(view)),
                Op::LoadString | Op::LoadBigInt => self.cached_literal(view),
                Op::HasNamedProperty => Ok(self.has_named_property(view)),
                Op::LoadProperty => self.named_load(view, tier),
                Op::LogicalNot
                | Op::IsEvalIntrinsic
                | Op::LoadGlobalThis
                | Op::TestTypeOf
                | Op::LoadNumber
                | Op::LoadThis
                | Op::LoadNewTarget
                | Op::LoadSelf
                | Op::LoadClosureContext => self.load_value(view),
                Op::Call | Op::CallWithThis | Op::New | Op::TailCall | Op::CallSpread
                | Op::SuperConstruct | Op::NewSpread | Op::SuperConstructSpread
                | Op::CallForwardArguments => Ok(Action::Invoke),
                Op::CallMethodValue => Ok(Action::Method),
                Op::Throw => Ok(Action::Throw(
                    self.registers[view.first_register() as usize].get(),
                )),
                Op::Return => Ok(Action::Return(
                    self.registers[view.first_register() as usize].get(),
                )),
                Op::ReturnUndefined => Ok(Action::Return(Value::UNDEFINED)),
                _ => Ok(Action::Opcode),
            });
            if STEP {
                return result.map(|action| Some((view, action)));
            }
            match result {
                Ok(Action::Fallthrough) => {}
                Ok(Action::Branch(offset)) => {
                    if TRAIN && offset < 0 {
                        break Ok(Some((view, Action::Branch(offset))));
                    }
                    let mut target = index as u32;
                    if let Err(error) = apply_branch(&mut target, offset, &self.vm.interrupt) {
                        charge_word(work, &view);
                        count += 1;
                        break Err(error);
                    }
                    next = target as usize;
                }
                Ok(request) => break Ok(Some((view, request))),
                Err(error) => {
                    charge_word(work, &view);
                    count += 1;
                    break Err(error);
                }
            }
            units = units.wrapping_add(u64::from(view.work_units()));
            count += 1;
            index = next;
        };
        *pc = index as u32;
        *work = work.wrapping_add(units);
        if TRAIN {
            *pending += count;
        }
        exit
    }

    /// The caller already selected the first load. Commit it before looking
    /// ahead. A later load must recheck the base after any aliased write.
    /// A miss leaves the PC and its charge on the uncommitted instruction.
    fn dense_reads(
        &self,
        array: crate::JsArray,
        first: CodeBlockInstruction<'a>,
        key: Value,
        pc: &mut usize,
        units: &mut u64,
    ) -> Option<Action<'a>> {
        let vm = &*self.vm;
        let receiver = Value::array(array);
        let registers = self.registers;
        let dst = first.first_register();
        crate::array::ArrayBody::with_indexed_read(array, &vm.gc_heap, None, |slab, plain| {
            let protected = plain && !vm.array_index_accessor_protector;
            let load =
                |dst, key| match crate::element_feedback::dense_load(slab, key, protected, None) {
                    Ok(value) => self.write(dst, value),
                    Err(miss) => Action::IndexedLoad(miss),
                };
            let initial = load(dst, key);
            if !matches!(initial, Action::Fallthrough) {
                return Some(initial);
            }
            *units = units.wrapping_add(u64::from(first.work_units()));
            *pc += 1;
            for word in &self.function.code.wordcode().instructions()[*pc..] {
                let action = match_word!(self, word, *pc, None, {
                    Op::LoadElement => {
                        let (dst, base, key) = word.triple();
                        if registers[base as usize].get().to_bits() != receiver.to_bits() {
                            break;
                        }
                        Ok(load(dst, registers[key as usize].get()))
                    },
                    _ => break,
                });
                let Ok::<_, std::convert::Infallible>(action) = action;
                if !matches!(action, Action::Fallthrough) {
                    return Some(action);
                }
                *units = units.wrapping_add(u64::from(word.work_units()));
                *pc += 1;
            }
            None
        })
        .unwrap_or(Some(Action::IndexedLoad(LoadMiss::Property)))
    }

    #[inline(always)]
    fn equality(&self, view: CodeBlockInstruction<'a>, tier: Option<&CodeBlock>) -> Action<'a> {
        match scalar::equality(
            &view,
            self.registers,
            view.instruction_pc as usize,
            tier,
            self.vm,
        ) {
            Ok(answer) => self.write(view.first_register(), Value::boolean(answer)),
            Err(pair) => Action::Loose(pair),
        }
    }

    #[inline(always)]
    fn jump(&self, view: CodeBlockInstruction<'a>, tier: Option<&CodeBlock>) -> Action<'a> {
        branch(
            self.vm,
            &view,
            self.registers,
            view.instruction_pc as usize,
            tier,
        )
        .map_or(Action::Fallthrough, Action::Branch)
    }

    #[inline(always)]
    fn load_context(&self, view: CodeBlockInstruction<'a>) -> Action<'a> {
        let (_, base, coord) = view.triple();
        match self.vm.load_context_slot_value(
            self.registers[base as usize].get(),
            coord as i32,
            view.op == Op::LoadContextSlotChecked,
        ) {
            Ok(value) => self.write(view.first_register(), value),
            Err(fault) => Action::SlotFault(fault),
        }
    }

    pub(super) fn instanceof(&self, view: CodeBlockInstruction<'a>) -> Action<'a> {
        let vm = &*self.vm;
        let read = |reg: u32| self.registers[reg as usize].get();
        let (_, value, target) = view.triple();
        vm.probe_instanceof(read(u32::from(value)), read(target))
            .map_or(Action::Opcode, |v| {
                self.write(view.first_register(), Value::boolean(v))
            })
    }

    pub(super) fn get_iterator(&self, view: CodeBlockInstruction<'a>) -> Action<'a> {
        let vm = &*self.vm;
        let record = view.direct_word(0) as usize;
        let source = self.registers[view.direct_word(1) as usize].get();
        if !vm.can_open_array_record(source, self.function.primordial_iteration) {
            return Action::Opcode;
        }
        self.registers[record].set(source);
        self.registers[record + 1].set(Value::number_i32(0));
        Action::Fallthrough
    }

    pub(super) fn close_iterator(&self, view: CodeBlockInstruction<'a>) -> Action<'a> {
        let vm = &*self.vm;
        use crate::iterator_record::RecordCursor;
        let cursor = self.registers[view.direct_word(0) as usize + 1].get();
        let silent = match RecordCursor::of(cursor) {
            RecordCursor::Exhausted => true,
            RecordCursor::Fast(_) => {
                self.function.primordial_iteration || vm.can_skip_array_close()
            }
            RecordCursor::Generic => false,
        };
        if silent {
            Action::Fallthrough
        } else {
            Action::Opcode
        }
    }

    pub(super) fn load_global(&self, view: CodeBlockInstruction<'a>) -> Action<'a> {
        match self
            .vm
            .probe_global_identifier(self.function.id, view.direct_word(1))
        {
            Ok(value) => self.write(view.first_register(), value),
            Err(miss) => Action::Global(miss),
        }
    }

    pub(super) fn global_exists(&self, view: CodeBlockInstruction<'a>) -> Action<'a> {
        if self
            .vm
            .cached_global_exists(self.function.id, view.direct_word(1))
        {
            self.write(view.first_register(), Value::TRUE)
        } else {
            Action::Opcode
        }
    }

    pub(super) fn cached_literal(
        &self,
        view: CodeBlockInstruction<'a>,
    ) -> Result<Action<'a>, VmError> {
        Ok(self
            .vm
            .cached_literal(self.context, view.direct_word(1), view.op)?
            .map_or(Action::Opcode, |value| {
                self.write(view.first_register(), value)
            }))
    }

    pub(super) fn has_named_property(&self, view: CodeBlockInstruction<'a>) -> Action<'a> {
        let receiver = self.registers[view.triple().1 as usize].get();
        view.property_slot()
            .and_then(|slot| slot.probe_named_presence(receiver, &self.vm.gc_heap))
            .map_or(Action::Opcode, |v| {
                self.write(view.first_register(), Value::boolean(v))
            })
    }

    #[inline(always)]
    fn load_value(&self, view: CodeBlockInstruction<'a>) -> Result<Action<'a>, VmError> {
        let vm = &*self.vm;
        let read = |reg: u32| self.registers[reg as usize].get();
        let result = match view.op {
            Op::LogicalNot => Value::boolean(!read(view.direct_word(1)).to_boolean(&vm.gc_heap)),
            Op::IsEvalIntrinsic => Value::boolean(vm.is_eval_intrinsic(read(view.direct_word(1)))),
            Op::LoadGlobalThis => match vm.global_this_for_function(self.function.id) {
                Ok(global) => Value::object(global),
                Err(_) => return Ok(Action::InvalidOperand),
            },
            Op::TestTypeOf => {
                let (_, base, test) = view.triple();
                let test = otter_bytecode::TypeOfTest::decode(test as i32)
                    .ok_or(VmError::InvalidOperand)?;
                let kind = self.registers[base as usize]
                    .get()
                    .typeof_kind_with_heap(&vm.gc_heap);
                Value::boolean((kind == test.kind) != test.negate)
            }
            Op::LoadNumber => self
                .context
                .number_constant(view.direct_word(1))
                .ok_or(VmError::InvalidOperand)?,
            Op::LoadThis => vm.frame_this_value(self.frame)?,
            Op::LoadNewTarget => self.frame.new_target(),
            Op::LoadSelf | Op::LoadClosureContext => {
                let callee = self.frame.self_value();
                if view.op == Op::LoadSelf {
                    callee
                } else {
                    crate::active_frame::closure_context_of(callee, &vm.gc_heap)
                }
            }
            _ => unreachable!("register value opcode"),
        };
        Ok(self.write(view.first_register(), result))
    }

    pub(super) fn iterator_next(
        &self,
        view: CodeBlockInstruction<'a>,
        tier: Option<&CodeBlock>,
    ) -> Result<Action<'a>, VmError> {
        let vm = &*self.vm;
        let index = view.instruction_pc as usize;
        use crate::iterator_record::RecordCursor;
        let (dst, done, record) = view.triple();
        let record = record as usize;
        let cursor = &self.registers[record + 1];
        let state = RecordCursor::of(cursor.get());
        let (value, exhausted) = match state {
            RecordCursor::Exhausted => (Value::UNDEFINED, true),
            RecordCursor::Generic => return Ok(Action::IteratorNext(state)),
            RecordCursor::Fast(position) => {
                let feedback = tier.and_then(|f| f.feedback_recorder_at(index));
                let receiver = self.registers[record].get();
                let step = vm.probe_array_step(receiver, position, feedback)?;
                let Some(step) = step else {
                    return Ok(Action::IteratorNext(state));
                };
                cursor.set(step.cursor);
                (step.value, step.done())
            }
        };
        // Preserve cursor, value, done order even for aliased operands.
        self.registers[dst as usize].set(value);
        self.registers[done as usize].set(Value::boolean(exhausted));
        Ok(Action::Fallthrough)
    }

    pub(super) fn load_argument(
        &self,
        view: CodeBlockInstruction<'a>,
    ) -> Result<Action<'a>, VmError> {
        let vm = &*self.vm;
        let (key, mapped) = match view.op {
            Op::LoadArgumentsLength => (None, None),
            Op::LoadMappedArgument => {
                let (_, key, _) = view.triple();
                (
                    Some(self.registers[key as usize].get()),
                    Some(self.function),
                )
            }
            _ => (
                Some(self.registers[view.direct_word(1) as usize].get()),
                None,
            ),
        };
        let incoming = crate::ActiveFrameRef::from_frame(self.frame);
        let Some(value) = vm.unmaterialized_argument_read(incoming, key, mapped)? else {
            return Ok(Action::ArgumentsMiss(key));
        };
        Ok(self.write(view.first_register(), value))
    }

    #[inline(always)]
    fn named_load(
        &self,
        view: CodeBlockInstruction<'a>,
        tier: Option<&CodeBlock>,
    ) -> Result<Action<'a>, VmError> {
        let vm = &*self.vm;
        let (_, base, name) = view.triple();
        let receiver = self.registers[base as usize].get();
        let slot = view.property_slot().ok_or(VmError::InvalidOperand)?;
        use crate::property_ic::LoadHit;
        let hit = if tier.is_some() {
            let atom = self
                .context
                .property_atom(name)
                .ok_or(VmError::InvalidOperand)?;
            slot.probe_named_load(atom.name(), receiver, &vm.gc_heap)
        } else if let Some(object) = receiver.as_object() {
            slot.cached_named_load(object, &vm.gc_heap)
        } else {
            let length = self.context.string_constant_str(name) == Some("length");
            slot.interpreter_length(receiver, &vm.gc_heap, length)
                .map(LoadHit::Value)
        };
        use crate::property_cache::NamedMiss;
        match hit {
            Some(LoadHit::Value(value)) => Ok(self.write(view.first_register(), value)),
            Some(LoadHit::Getter(getter)) => Ok(Action::Getter(getter)),
            None if receiver.is_object() => Ok(Action::NamedLoad(slot, NamedMiss::Plain)),
            None => self.projected_load(view.first_register(), name, receiver, slot),
        }
    }

    fn projected_load(
        &self,
        dst: u16,
        name: u32,
        receiver: Value,
        slot: crate::feedback::PropertyFeedbackSlot<'a>,
    ) -> Result<Action<'a>, VmError> {
        use crate::property_cache::{NamedMiss, ProjectedSource};
        use crate::property_ic::LoadHit;
        let vm = &*self.vm;

        let key = self
            .context
            .property_atom(name)
            .ok_or(VmError::InvalidOperand)?;
        let Some(source) = ProjectedSource::select(vm, receiver, key) else {
            return Ok(Action::NamedLoad(slot, NamedMiss::Plain));
        };
        let value = match source.hit(vm, slot) {
            Some(LoadHit::Value(value)) => {
                slot.record_hit();
                value
            }
            Some(LoadHit::Getter(getter)) => {
                slot.record_hit();
                return Ok(Action::Getter(getter));
            }
            None => return Ok(Action::NamedLoad(slot, NamedMiss::Projected(source))),
        };
        Ok(self.write(dst, value))
    }

    #[inline(never)]
    fn object_load(
        &mut self,
        view: CodeBlockInstruction<'a>,
        dst: u16,
        receiver: Value,
        key: Value,
    ) -> Action<'a> {
        use crate::property_ic::LoadHit;
        let vm = &*self.vm;
        let obj = receiver.as_object().expect("object load");
        let slot = view.property_slot();
        let bound = slot.and_then(|slot| slot.bound_atom(vm, obj, key));
        if let (Some(slot), Some(_)) = (slot, bound)
            && let Some(hit) = slot.native().probe_load_hit(obj, &vm.gc_heap)
        {
            slot.record_hit();
            return match hit {
                LoadHit::Value(value) => self.write(dst, value),
                LoadHit::Getter(getter) => Action::Getter(getter),
            };
        }
        Action::IndexedLoad(LoadMiss::Object(bound))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_bytecode::{
        FunctionCodeBuilder,
        Operand::{Imm32, Register},
    };

    fn body(builder: FunctionCodeBuilder) -> std::sync::Arc<CodeBlock> {
        body_with_registers(builder, 3)
    }

    fn body_with_registers(builder: FunctionCodeBuilder, count: u16) -> std::sync::Arc<CodeBlock> {
        let code = builder.finish();
        let instructions = code
            .iter()
            .enumerate()
            .map(|(pc, inst)| {
                crate::jit::JitTestInstruction::new(
                    inst.op,
                    pc as u32,
                    pc as u32 * 12,
                    code.operands(inst).iter().collect(),
                )
            })
            .collect::<Vec<_>>();
        CodeBlock::jit_test_stub(0, 0, count, &instructions, &[])
    }

    fn fixture() -> (Interpreter, ExecutionContext, Frame) {
        use crate::native_abi::{NativeFrameFlags, NativeFrameKind, VmFrameHeader};
        let mut vm = Interpreter::new().unwrap();
        let context = vm
            .link_module(
                crate::test_support::minimal_bytecode_module("block.js"),
                Default::default(),
            )
            .unwrap();
        let frame = Frame::new(
            VmFrameHeader {
                function_id: 0,
                pc: 0,
                register_count: 0,
                kind: NativeFrameKind::Baseline,
                flags: NativeFrameFlags::empty(),
            },
            0,
            Value::function(0),
            Value::UNDEFINED,
        );
        (vm, context, frame)
    }

    #[test]
    fn coercion_and_interrupt_retain_the_correct_registers_work_and_pc() {
        let (mut vm, context, frame) = fixture();
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LessThanImm, &[Register(2), Register(0), Imm32(4)]);
        code.push(Op::JumpIfFalse, &[Imm32(3), Register(2)]);
        code.push(Op::Add, &[Register(1), Register(1), Register(0)]);
        code.push(Op::Increment, &[Register(0), Register(0), Imm32(1)]);
        code.push(Op::Jump, &[Imm32(-5)]);
        code.push(Op::Return, &[Register(1)]);
        let function = body(code);
        let registers = [Value::number_i32(1), Value::UNDEFINED, Value::UNDEFINED].map(Cell::new);
        let mut work = 0u64;
        let mut pc = 0;
        let (inst, action) = Block {
            function: &function,
            context: &context,
            registers: &registers,

            frame: &frame,
            vm: &mut vm,
        }
        .run(&mut work, &mut pc, None)
        .unwrap()
        .unwrap();
        assert!(
            matches!(action,Action::Binary(BinaryOperator::Add,l,r,true) if l.is_undefined() && r.as_i32()==Some(1))
        );
        assert_eq!((inst.instruction_pc, pc, work), (2, 2, 2));
        assert!(registers[1].get().is_undefined());
        registers[1].set(Value::number_i32(2));
        pc = 0;
        vm.interrupt.interrupt();
        assert!(matches!(
            Block {
                function: &function,
                context: &context,
                registers: &registers,
                frame: &frame,
                vm: &mut vm,
            }
            .run(&mut work, &mut pc, None),
            Err(VmError::Interrupted)
        ));
        assert_eq!((pc, work), (4, 7));
        assert_eq!(registers[0].get().as_i32(), Some(2));
        assert_eq!(registers[1].get().as_i32(), Some(3));
    }

    #[test]
    fn training_commits_forward_work_and_leaves_the_backedge_for_osr() {
        let (mut vm, context, frame) = fixture();
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::JumpIfTrue, &[Imm32(1), Register(0)]);
        code.push(Op::ReturnUndefined, &[]);
        code.push(Op::Add, &[Register(1), Register(1), Register(1)]);
        code.push(Op::JumpIfTrue, &[Imm32(-4), Register(0)]);
        code.push(Op::ReturnUndefined, &[]);
        let function = body(code);
        let registers = [Value::TRUE, Value::number_i32(2)].map(Cell::new);
        let mut block = Block {
            function: &function,
            context: &context,
            registers: &registers,

            frame: &frame,
            vm: &mut vm,
        };
        let mut work = 0u64;
        let mut training = PendingSourceWork::new(function.source_work());
        let mut pc = 0;
        let (view, action) = block
            .run(&mut work, &mut pc, Some(&mut training))
            .unwrap()
            .unwrap();
        assert!(matches!(action, Action::Branch(-4)));
        assert_eq!(
            (view.instruction_pc, pc, work, training.pending),
            (3, 3, 2, 2)
        );
        assert_eq!(registers[1].get().as_i32(), Some(4));
        assert_ne!(function.feedback_at(2).unwrap().arith_bits(), 0);
        for index in [0, 3] {
            assert_eq!(
                function.feedback_at(index).unwrap().branch_directions(),
                (true, false)
            );
        }
        // With the branch untaken the driver sees only the uncharged return.
        registers[0].set(Value::FALSE);
        let (view, action) = block
            .run(&mut work, &mut pc, Some(&mut training))
            .unwrap()
            .unwrap();
        assert!(matches!(action, Action::Return(_)));
        assert_eq!(
            (view.instruction_pc, pc, work, training.pending),
            (4, 4, 3, 3)
        );
        assert_eq!(view.op, Op::ReturnUndefined);
        assert_eq!(
            function.feedback_at(3).unwrap().branch_directions(),
            (true, true)
        );
    }

    #[test]
    fn predicate_commits_before_osr_and_a_branch_entry_reads_its_own_register() {
        let (mut vm, context, frame) = fixture();
        for tested in [0, 1] {
            let mut code = FunctionCodeBuilder::new();
            code.push(Op::EqualImm, &[Register(0), Register(0), Imm32(23)]);
            code.push(Op::JumpIfTrue, &[Imm32(-2), Register(tested)]);
            code.push(Op::Return, &[Register(0)]);
            let function = body(code);
            let registers = [Value::number_i32(23), Value::FALSE].map(Cell::new);
            let mut work = 0u64;
            let mut training = PendingSourceWork::new(function.source_work());
            let mut block = Block {
                function: &function,
                context: &context,
                registers: &registers,

                vm: &mut vm,
                frame: &frame,
            };
            let mut pc = 0;
            let (exit, action) = block
                .run(&mut work, &mut pc, Some(&mut training))
                .unwrap()
                .unwrap();
            assert_eq!(registers[0].get(), Value::TRUE);
            assert_eq!(exit.instruction_pc, pc);
            if tested == 0 {
                assert!(matches!(action, Action::Branch(-2)));
                assert_eq!((pc, work, training.pending), (1, 1, 1));
            } else {
                assert!(matches!(action, Action::Return(_)));
                assert_eq!(exit.op, Op::Return);
                assert_eq!((pc, work, training.pending), (2, 2, 2));
            }
            assert_eq!(
                function.feedback_at(1).unwrap().branch_directions(),
                (tested == 0, tested != 0)
            );
            pc = 1;
            registers[tested as usize].set(Value::boolean(tested != 0));
            let (exit, _) = block
                .run(&mut work, &mut pc, Some(&mut training))
                .unwrap()
                .unwrap();
            assert_eq!(exit.instruction_pc, if tested == 0 { 2 } else { 1 });
            assert_eq!((work, training.pending), (2, 2));
            assert_eq!(
                function.feedback_at(1).unwrap().branch_directions(),
                (true, true)
            );
        }
    }

    #[test]
    fn comparison_reads_aliased_inputs_before_branching_in_both_directions() {
        let (mut vm, context, frame) = fixture();
        for (op, rhs, lhs, expected) in [
            (Op::LessThan, Register(1), Value::number_i32(1), Some(true)),
            (Op::LessEq, Register(1), Value::number_i32(2), Some(true)),
            (
                Op::GreaterThan,
                Register(1),
                Value::number_i32(3),
                Some(true),
            ),
            (Op::GreaterEq, Register(1), Value::number_i32(2), Some(true)),
            (
                Op::LessThanImm,
                Imm32(-1),
                Value::number_i32(-2),
                Some(true),
            ),
            (Op::LessThan, Register(1), Value::number_i32(2), Some(false)),
            (
                Op::LessThanImm,
                Imm32(7),
                Value::number_f64(1.5),
                Some(true),
            ),
            (Op::LessThan, Register(1), Value::boolean(true), None),
        ] {
            let mut code = FunctionCodeBuilder::new();
            code.push(op, &[Register(0), Register(0), rhs]);
            code.push(Op::JumpIfFalse, &[Imm32(1), Register(0)]);
            code.push(Op::Return, &[Register(0)]);
            code.push(Op::ReturnUndefined, &[]);
            let function = body(code);
            let registers = [Cell::new(lhs), Cell::new(Value::number_i32(2))];
            let mut work = 0u64;
            let mut pc = 0;
            let (inst, action) = Block {
                function: &function,
                context: &context,
                registers: &registers,

                frame: &frame,
                vm: &mut vm,
            }
            .run(&mut work, &mut pc, None)
            .unwrap()
            .unwrap();
            assert_eq!(inst.instruction_pc, pc);
            if let Some(truth) = expected {
                assert!(matches!(action, Action::Return(_)));
                assert_eq!(
                    inst.op,
                    if truth {
                        Op::Return
                    } else {
                        Op::ReturnUndefined
                    }
                );
                assert_eq!((pc, work), (if truth { 2 } else { 3 }, 2));
                assert_eq!(registers[0].get(), Value::boolean(truth));
            } else {
                assert!(matches!(action, Action::Binary(..)));
                assert_eq!((pc, work), (0, 0));
                assert_eq!(registers[0].get(), lhs);
            }
        }
    }

    #[test]
    fn overlapping_transfers_stop_at_the_effect_without_charging_it() {
        let (mut vm, context, frame) = fixture();
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::Move, &[Register(1), Register(0)]);
        code.push(Op::LoadUndefined, &[Register(0)]);
        code.push(Op::Move, &[Register(0), Register(1)]);
        code.push(Op::Move, &[Register(1), Register(1)]);
        code.push(Op::Return, &[Register(0)]);
        let function = body(code);
        let registers = [
            Cell::new(Value::number_i32(42)),
            Cell::new(Value::UNDEFINED),
        ];
        let mut work = 0u64;
        let mut pc = 0;
        let (inst, action) = Block {
            function: &function,
            context: &context,
            registers: &registers,

            frame: &frame,
            vm: &mut vm,
        }
        .run(&mut work, &mut pc, None)
        .unwrap()
        .unwrap();
        assert!(matches!(action, Action::Return(_)));
        assert_eq!((inst.op, pc, work), (Op::Return, 4, 4));
        assert_eq!(registers.map(Cell::into_inner), [Value::number_i32(42); 2]);
    }
    #[test]
    fn dense_run_stops_at_a_hole_or_an_overwritten_base_without_charging_the_miss() {
        let (mut vm, context, frame) = fixture();
        vm.array_index_accessor_protector = true;
        let array = crate::test_support::array_from_elements_old(
            vm.gc_heap_mut(),
            [Value::number_i32(8), Value::number_i32(9), Value::hole()],
        )
        .unwrap();
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LoadElement, &[Register(2), Register(0), Register(1)]);
        code.push(Op::Increment, &[Register(1), Register(1), Imm32(1)]);
        code.push(Op::LoadElement, &[Register(0), Register(0), Register(1)]);
        code.push(Op::LoadElement, &[Register(2), Register(0), Register(1)]);
        let function = body(code);
        let instructions = function.code.wordcode().instructions();
        for (index, stop, base, first) in [
            (0, 3, Value::number_i32(9), Value::number_i32(8)),
            (1, 2, Value::array(array), Value::number_i32(9)),
            (2, 0, Value::array(array), Value::UNDEFINED),
        ] {
            let registers = [
                Value::array(array),
                Value::number_i32(index),
                Value::UNDEFINED,
            ]
            .map(Cell::new);
            let mut work = 0u64;
            let mut pc = 0;
            let (exit, action) = Block {
                function: &function,
                context: &context,
                registers: &registers,

                frame: &frame,
                vm: &mut vm,
            }
            .run(&mut work, &mut pc, None)
            .unwrap()
            .unwrap();
            assert_eq!(exit.instruction_pc, pc);
            assert!(matches!(action, Action::IndexedLoad(LoadMiss::Property)));
            assert_eq!(pc, stop);
            assert_eq!(registers[0].get(), base);
            assert_eq!(registers[2].get(), first);
            let expected = instructions[..stop as usize]
                .iter()
                .map(|i| u64::from(i.work_units()))
                .sum::<u64>();
            assert_eq!(work, expected);
        }
    }

    #[test]
    fn captured_bank_revalidates_depth_base_and_store_and_excludes_the_extension() {
        use crate::context::{self, ContextShape};
        use crate::context_ops::SlotFault;
        let (mut vm, context, frame) = fixture();
        vm.gc_heap_mut().set_gc_stress(0, false);
        let shape = ContextShape {
            scope_function_id: 17,
            scope_index: 3,
            slot_count: 2,
            has_extension: true,
        };
        let parent = context::alloc_context_with_roots(
            &mut vm.gc_heap,
            shape,
            Value::UNDEFINED,
            |slot| slot == 1,
            &mut |_| {},
        )
        .unwrap();
        assert!(context::write_slot(
            &mut vm.gc_heap,
            parent,
            0,
            Value::number_i32(7)
        ));
        let child = context::alloc_context_with_roots(
            &mut vm.gc_heap,
            shape,
            Value::context(parent),
            |_| false,
            &mut |_| {},
        )
        .unwrap();
        assert!(context::write_slot(
            &mut vm.gc_heap,
            child,
            0,
            Value::number_i32(11)
        ));
        let parent = context::parent(&vm.gc_heap, child).unwrap();
        for stop in [1, 2] {
            assert!(context::write_slot(
                &mut vm.gc_heap,
                parent,
                0,
                Value::number_i32(7)
            ));
            let mut code = FunctionCodeBuilder::new();
            let outer = Imm32(1 << 16);
            code.push(Op::LoadContextSlot, &[Register(2), Register(0), outer]);
            code.push(Op::LoadContextSlot, &[Register(3), Register(0), Imm32(0)]);
            code.push(Op::LoadContextSlot, &[Register(4), Register(1), Imm32(0)]);
            code.push(
                Op::StoreContextSlotChecked,
                &[Register(3), Register(0), outer],
            );
            code.push(
                Op::LoadContextSlotChecked,
                &[Register(5), Register(0), outer],
            );
            code.push(
                Op::LoadContextSlotChecked,
                &[Register(0), Register(0), Imm32((1 << 16) + stop)],
            );
            let function = body_with_registers(code, 6);
            let registers = [
                Value::context(child),
                Value::context(parent),
                Value::UNDEFINED,
                Value::UNDEFINED,
                Value::UNDEFINED,
                Value::UNDEFINED,
            ]
            .map(Cell::new);
            let mut work = 0u64;
            let mut pc = 0;
            let (_, action) = Block {
                function: &function,
                context: &context,
                registers: &registers,

                frame: &frame,
                vm: &mut vm,
            }
            .run(&mut work, &mut pc, None)
            .unwrap()
            .unwrap();
            assert_eq!((pc, work), (5, 5));
            assert_eq!(registers[0].get(), Value::context(child));
            for (reg, expected) in registers[2..].iter().zip([7, 11, 7, 11]) {
                assert_eq!(reg.get().as_i32(), Some(expected));
            }
            match stop {
                1 => assert!(matches!(
                    action,
                    Action::SlotFault(SlotFault::Uninitialized {
                        function_id: 17,
                        scope_index: 3,
                        slot: 1
                    })
                )),
                _ => assert!(matches!(
                    action,
                    Action::SlotFault(SlotFault::InvalidOperand)
                )),
            }
        }
    }

    #[test]
    fn mixed_array_and_typed_loop_preserves_poll_and_osr_pc() {
        use crate::binary::{JsArrayBuffer, JsTypedArray, TypedArrayKind};
        let (mut vm, context, frame) = fixture();
        vm.gc_heap_mut().set_gc_stress(0, false);
        let array = crate::test_support::array_from_elements_old(
            vm.gc_heap_mut(),
            [Value::number_i32(10), Value::number_i32(20)],
        )
        .unwrap();
        let buffer = JsArrayBuffer::new_resizable_with_roots(10, 16, &mut vm.gc_heap, &mut |_| {})
            .unwrap()
            .unwrap();
        buffer.with_bytes_mut(&mut vm.gc_heap, |bytes| {
            bytes[2..6].copy_from_slice(&[4, 0, 8, 0]);
        });
        let typed =
            JsTypedArray::new(&mut vm.gc_heap, buffer, TypedArrayKind::Uint16, 2, 2).unwrap();
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::IteratorNext, &[Register(2), Register(3), Register(0)]);
        code.push(Op::JumpIfTrue, &[Imm32(5), Register(3)]);
        code.push(Op::LoadElement, &[Register(6), Register(4), Register(5)]);
        code.push(Op::Add, &[Register(7), Register(7), Register(2)]);
        code.push(Op::Add, &[Register(7), Register(7), Register(6)]);
        code.push(Op::Increment, &[Register(5), Register(5), Imm32(1)]);
        code.push(Op::Jump, &[Imm32(-7)]);
        code.push(Op::Return, &[Register(7)]);
        let function = body_with_registers(code, 8);
        let charge = |count: usize| {
            function.code.wordcode().instructions()[..count]
                .iter()
                .map(|i| u64::from(i.work_units()))
                .sum::<u64>()
        };
        for (training, interrupt) in [(false, false), (true, false), (false, true)] {
            let registers = [
                Value::array(array),
                Value::number_i32(0),
                Value::UNDEFINED,
                Value::UNDEFINED,
                Value::typed_array(typed),
                Value::number_i32(0),
                Value::UNDEFINED,
                Value::number_i32(0),
            ]
            .map(Cell::new);
            let mut pc = 0;
            let mut work = 0u64;
            if interrupt {
                vm.interrupt.interrupt();
            }
            let mut source = PendingSourceWork::new(function.source_work());
            let mut block = Block {
                function: &function,
                context: &context,
                registers: &registers,

                vm: &mut vm,
                frame: &frame,
            };
            let exit = block
                .run(&mut work, &mut pc, training.then_some(&mut source))
                .map(|v| v.map(|(_, a)| a));
            if interrupt {
                assert!(matches!(exit, Err(VmError::Interrupted)));
                assert_eq!((pc, work), (6, charge(7)));
            } else if training {
                assert!(matches!(exit, Ok(Some(Action::Branch(-7)))));
                assert_eq!((pc, work, source.pending), (6, charge(6), 6));
                assert_eq!(
                    function.feedback_at(2).unwrap().element_family(),
                    crate::jit::JitElementFamily::Typed(TypedArrayKind::Uint16)
                );
            } else {
                assert!(matches!(exit, Ok(Some(Action::Return(_)))));
                assert_eq!(function.code.get(pc as usize).unwrap().op, Op::Return);
                assert_eq!((pc, work), (7, 2 * charge(7) + charge(2)));
                assert_eq!(registers[1].get(), Value::TRUE);
            }
            assert_eq!(
                registers[7].get().as_i32(),
                Some(if training || interrupt { 14 } else { 42 })
            );
        }
    }

    #[test]
    fn alternating_slabs_commit_once_and_every_site_observes_its_actual_base() {
        let (mut vm, context, frame) = fixture();
        vm.gc_heap_mut().set_gc_stress(0, false);
        let mut code = FunctionCodeBuilder::new();
        let order = [0, 1, 0, 2, 1, 0];
        for (i, &base) in order.iter().enumerate() {
            code.push(
                Op::LoadElement,
                &[Register(4 + i as u16), Register(base), Register(3)],
            );
        }
        code.push(Op::ReturnUndefined, &[]);
        let function = body_with_registers(code, 10);
        let registers = [const { Cell::new(Value::UNDEFINED) }; 10];
        let inputs = [Value::number_i32(17), Value::double(2.5), Value::TRUE];
        for (slot, value) in registers.iter().zip(inputs) {
            slot.set(Value::array(
                crate::test_support::array_from_elements_old(vm.gc_heap_mut(), [value]).unwrap(),
            ));
        }
        registers[3].set(Value::double(-0.0));
        let mut work = 0u64;
        let mut training = PendingSourceWork::new(function.source_work());
        let mut pc = 0;
        let (exit, _) = Block {
            function: &function,
            context: &context,
            registers: &registers,

            frame: &frame,
            vm: &mut vm,
        }
        .run(&mut work, &mut pc, Some(&mut training))
        .unwrap()
        .unwrap();
        assert_eq!((pc, exit.op, training.pending), (6, Op::ReturnUndefined, 6));
        let expected: u64 = function.code.wordcode().instructions()[..6]
            .iter()
            .map(|instruction| u64::from(instruction.work_units()))
            .sum();
        assert_eq!(work, expected);
        for (site, &base) in order.iter().enumerate() {
            let base = base as usize;
            assert_eq!(registers[site + 4].get(), inputs[base]);
            let array = registers[base].get().as_array().unwrap();
            let feedback = function.feedback_at(site).unwrap();
            assert_eq!(
                feedback.element_family(),
                crate::array::dense_element_family(array, &vm.gc_heap)
            );
            assert!(!feedback.element_out_of_bounds());
        }
    }

    #[test]
    fn shared_unit_stays_in_registers_and_wide_boxing_stops_at_the_source_pc() {
        let (mut vm, context, frame) = fixture();
        let string = crate::JsString::from_utf16_units(&[0xe9, 0xd800], vm.gc_heap_mut()).unwrap();
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LoadElement, &[Register(2), Register(0), Register(1)]);
        code.push(Op::LoadInt32, &[Register(1), Imm32(1)]);
        code.push(Op::LoadElement, &[Register(0), Register(0), Register(1)]);
        let function = body(code);
        let registers =
            [Value::string(string), Value::double(-0.0), Value::UNDEFINED].map(Cell::new);
        let mut work = 0u64;
        let mut pc = 0;
        let before = vm.gc_heap.gc_cycle_counts();
        let (exit, action) = Block {
            function: &function,
            context: &context,
            registers: &registers,
            vm: &mut vm,
            frame: &frame,
        }
        .run(&mut work, &mut pc, None)
        .unwrap()
        .unwrap();
        assert_eq!(vm.gc_heap.gc_cycle_counts(), before);
        assert_eq!((pc, exit.instruction_pc), (2, 2));
        assert!(matches!(
            action,
            Action::IndexedLoad(LoadMiss::Unit(0xd800))
        ));
        assert_eq!(registers[0].get(), Value::string(string));
        assert_eq!(
            registers[2].get().as_string(&vm.gc_heap),
            crate::JsString::shared_unit_string(1, Some(0xe9), &vm.gc_heap)
        );
        assert_eq!(
            work,
            function.code.wordcode().instructions()[..2]
                .iter()
                .map(|inst| u64::from(inst.work_units()))
                .sum::<u64>()
        );
    }

    #[test]
    fn guarded_computed_field_stays_in_the_block_until_the_shape_changes() {
        use crate::object;
        use crate::property_dispatch::SetMiss;
        use crate::property_ic::{IcHandler, NamedStore, PropertyIcKind};
        let (mut vm, context, frame) = fixture();
        vm.gc_heap_mut().set_gc_stress(0, false);
        let mut code = FunctionCodeBuilder::new();
        code.push(
            Op::StoreElementStrict,
            &[Register(0), Register(1), Register(2)],
        );
        code.push(Op::LoadElement, &[Register(1), Register(0), Register(1)]);
        code.push(Op::Return, &[Register(1)]);
        let function = body(code);
        let store = function
            .property_feedback_at(0, PropertyIcKind::Store)
            .unwrap();
        let load = function
            .property_feedback_at(1, PropertyIcKind::Load)
            .unwrap();
        let atom = object::intern_fixture_key(&mut vm.gc_heap, "field");
        let obj = object::alloc_object_old_for_fixture(&mut vm.gc_heap).unwrap();
        let empty = object::alloc_object_old_for_fixture(&mut vm.gc_heap).unwrap();
        object::append_shaped_data_for_fixture(obj, &mut vm.gc_heap, atom, Value::TRUE);
        let key = Value::from_str("field", vm.gc_heap_mut()).unwrap();
        assert_eq!(
            vm.warm_keyed_load(load, obj, key),
            crate::property_ic::LoadHit::Value(Value::TRUE)
        );
        assert!(store.bind_keyed_atom(atom.atom().id(), None));
        store.install(IcHandler::store_existing(obj, &vm.gc_heap, atom).unwrap());

        for receiver in [obj, empty] {
            let registers = [Value::object(receiver), key, Value::number_i32(42)].map(Cell::new);
            let mut pc = 0;
            let mut work = 0u64;
            let mut training = PendingSourceWork::new(function.source_work());
            let (exit, action) = Block {
                function: &function,
                context: &context,
                registers: &registers,

                frame: &frame,
                vm: &mut vm,
            }
            .run(&mut work, &mut pc, Some(&mut training))
            .unwrap()
            .unwrap();
            if receiver == obj {
                assert_eq!((exit.instruction_pc, pc, training.pending), (2, 2, 2));
                assert_eq!(registers[1].get(), Value::number_i32(42));
                assert_eq!(
                    object::get_own(obj, &vm.gc_heap, "field"),
                    Some(Value::number_i32(42))
                );
            } else {
                assert!(
                    matches!(action, Action::IndexedStore(_,_,SetMiss::Bound(id, NamedStore::Miss)) if id == atom.atom().id())
                );
                assert_eq!(
                    (exit.instruction_pc, pc, training.pending, work),
                    (0, 0, 0, 0)
                );
                assert_eq!(registers[1].get(), key);
                assert_eq!(object::get_own(empty, &vm.gc_heap, "field"), None);
            }
            assert_eq!(store.native().stats().store_hits, 1);
            assert_eq!(load.native().stats().load_hits, 1);
        }
    }

    #[test]
    fn dense_store_releases_the_read_binding_and_stops_before_growth() {
        use crate::array;
        use crate::element_feedback::StoreMiss;
        let (mut vm, context, frame) = fixture();
        let array =
            crate::test_support::array_from_elements_old(vm.gc_heap_mut(), [Value::number_i32(8)])
                .unwrap();
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LoadElement, &[Register(2), Register(0), Register(1)]);
        code.push(Op::Increment, &[Register(2), Register(2), Imm32(1)]);
        code.push(
            Op::StoreElementStrict,
            &[Register(0), Register(1), Register(2)],
        );
        code.push(Op::LoadElement, &[Register(2), Register(0), Register(1)]);
        code.push(Op::LoadInt32, &[Register(1), Imm32(97)]);
        code.push(Op::StoreElement, &[Register(0), Register(1), Register(2)]);
        code.push(Op::Return, &[Register(2)]);
        let function = body(code);
        let registers =
            [Value::array(array), Value::number_i32(0), Value::UNDEFINED].map(Cell::new);
        let mut pc = 0;
        let mut work = 0u64;
        let mut training = PendingSourceWork::new(function.source_work());
        let (exit, action) = Block {
            function: &function,
            context: &context,
            registers: &registers,

            frame: &frame,
            vm: &mut vm,
        }
        .run(&mut work, &mut pc, Some(&mut training))
        .unwrap()
        .unwrap();
        assert!(matches!(
            action,
            Action::IndexedStore(
                _,
                _,
                crate::property_dispatch::SetMiss::Element(StoreMiss::Reserve(97))
            )
        ));
        assert_eq!((exit.instruction_pc, pc, training.pending), (5, 5, 5));
        assert_eq!(
            work,
            function.code.wordcode().instructions()[..5]
                .iter()
                .map(|i| u64::from(i.work_units()))
                .sum::<u64>()
        );
        assert_eq!(array::len(array, &vm.gc_heap), 1);
        assert_eq!(array::get(array, &vm.gc_heap, 0), Value::number_i32(9));
        assert_eq!(registers[2].get(), Value::number_i32(9));
        for pc in [2, 5] {
            assert_ne!(function.feedback_at(pc).unwrap().arith_bits(), 0);
        }
    }

    #[test]
    fn computed_reads_commit_before_aliasing_and_park_before_guest_coercion() {
        use crate::object;
        use otter_bytecode::Operand::ConstIndex;
        let (mut vm, context, frame) = fixture();
        let atom = object::intern_fixture_key(&mut vm.gc_heap, "x");
        let obj = object::alloc_object_old_for_fixture(&mut vm.gc_heap).unwrap();
        object::append_shaped_data_for_fixture(obj, &mut vm.gc_heap, atom, Value::TRUE);
        let key = crate::string::JsString::from_utf16_units(&[120], vm.gc_heap_mut()).unwrap();
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::ToObject, &[Register(0), Register(0)]);
        code.push(Op::ToPropertyKey, &[Register(1), Register(1)]);
        code.push(Op::HasProperty, &[Register(2), Register(1), Register(0)]);
        code.push(Op::LoadElement, &[Register(1), Register(0), Register(1)]);
        code.push(Op::ToPrimitive, &[Register(1), Register(1), ConstIndex(0)]);
        code.push(Op::ToNumeric, &[Register(1), Register(1)]);
        code.push(Op::ToNumber, &[Register(2), Register(0)]);
        let function = body(code);
        let load = function
            .property_feedback_at(3, crate::property_ic::PropertyIcKind::Load)
            .unwrap();
        assert_eq!(
            vm.warm_keyed_load(load, obj, Value::string(key)),
            crate::property_ic::LoadHit::Value(Value::TRUE)
        );
        let registers = [Value::object(obj), Value::string(key), Value::UNDEFINED].map(Cell::new);
        let mut pc = 0;
        let mut work = 0u64;
        let (exit, request) = Block {
            function: &function,
            context: &context,
            registers: &registers,

            frame: &frame,
            vm: &mut vm,
        }
        .run(&mut work, &mut pc, None)
        .unwrap()
        .unwrap();
        assert!(matches!(request, Action::Convert(input) if input == Value::object(obj)));
        assert_eq!((exit.op, pc), (Op::ToNumber, 6));
        assert_eq!(
            work,
            function.code.wordcode().instructions()[..6]
                .iter()
                .map(|i| u64::from(i.work_units()))
                .sum::<u64>()
        );
        assert_eq!(
            registers.map(Cell::into_inner),
            [Value::object(obj), Value::number_i32(1), Value::TRUE]
        );
    }

    #[test]
    fn field_overwrite_requires_a_hit_and_charges_it_once() {
        use crate::object;
        use crate::property_ic::{IcHandler, PropertyIcKind};
        use otter_bytecode::Operand::ConstIndex;
        let (mut vm, context, frame) = fixture();
        let key = object::intern_fixture_key(&mut vm.gc_heap, "x");
        let obj = object::alloc_object_old_for_fixture(&mut vm.gc_heap).unwrap();
        object::append_shaped_data_for_fixture(obj, &mut vm.gc_heap, key, Value::number_i32(2));
        let mut code = FunctionCodeBuilder::new();
        code.push(
            Op::StoreProperty,
            &[Register(0), ConstIndex(0), Register(1), Register(2)],
        );
        code.push(Op::Increment, &[Register(1), Register(1), Imm32(1)]);
        code.push(Op::Return, &[Register(1)]);
        let function = body(code);
        let slot = function
            .property_feedback_at(0, PropertyIcKind::Store)
            .unwrap();
        assert!(!slot.attempted());
        let registers = [Value::object(obj), Value::number_i32(4), Value::UNDEFINED].map(Cell::new);
        let mut pc = 0;
        let mut work = 0u64;
        let (_, request) = Block {
            function: &function,
            context: &context,
            registers: &registers,
            vm: &mut vm,
            frame: &frame,
        }
        .run(&mut work, &mut pc, None)
        .unwrap()
        .unwrap();
        assert!(matches!(
            request,
            Action::NamedStore(_, crate::property_ic::NamedStore::Miss)
        ));
        assert!(!slot.attempted());
        assert_eq!((pc, work, slot.native().stats().store_hits), (0, 0, 0));
        assert_eq!(
            object::get_own(obj, &vm.gc_heap, "x"),
            Some(Value::number_i32(2))
        );
        slot.record_attempt();
        slot.install(IcHandler::store_existing(obj, &vm.gc_heap, key).unwrap());
        let before = vm.gc_heap.gc_cycle_counts();
        let (exit, request) = Block {
            function: &function,
            context: &context,
            registers: &registers,
            vm: &mut vm,
            frame: &frame,
        }
        .run(&mut work, &mut pc, None)
        .unwrap()
        .unwrap();
        assert!(matches!(request, Action::Return(_)));
        assert_eq!(
            (exit.op, pc, slot.native().stats().store_hits),
            (Op::Return, 2, 1)
        );
        assert_eq!(
            object::get_own(obj, &vm.gc_heap, "x"),
            Some(Value::number_i32(4))
        );
        assert_eq!(registers[1].get(), Value::number_i32(5));
        assert_eq!(before, vm.gc_heap.gc_cycle_counts());
        assert_eq!(
            work,
            function.code.wordcode().instructions()[..2]
                .iter()
                .map(|op| u64::from(op.work_units()))
                .sum::<u64>()
        );
        // A published activation must use the same handler and write barrier.
        pc = 0;
        let (exit, _) = Block {
            function: &function,
            context: &context,
            registers: &registers,

            frame: &frame,
            vm: &mut vm,
        }
        .run(&mut work, &mut pc, None)
        .unwrap()
        .unwrap();
        assert_eq!(
            (exit.op, pc, slot.native().stats().store_hits),
            (Op::Return, 2, 2)
        );
        assert_eq!(
            object::get_own(obj, &vm.gc_heap, "x"),
            Some(Value::number_i32(5))
        );
    }

    #[test]
    fn indexed_read_uses_the_new_base_after_an_aliased_load() {
        let (mut vm, context, frame) = fixture();
        let array = crate::test_support::array_from_elements_old(
            vm.gc_heap_mut(),
            [Value::number_i32(8), Value::number_i32(9)],
        )
        .unwrap();
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LoadElement, &[Register(2), Register(0), Register(1)]);
        code.push(Op::Increment, &[Register(1), Register(1), Imm32(1)]);
        code.push(Op::LoadElement, &[Register(0), Register(0), Register(1)]);
        code.push(Op::LoadElement, &[Register(2), Register(0), Register(1)]);
        code.push(Op::ReturnUndefined, &[]);
        let function = body(code);
        let registers =
            [Value::array(array), Value::number_i32(0), Value::UNDEFINED].map(Cell::new);
        let mut block = Block {
            function: &function,
            context: &context,
            registers: &registers,

            frame: &frame,
            vm: &mut vm,
        };
        let mut units = 0;
        let mut pc = 0;
        let (view, action) = block.run(&mut units, &mut pc, None).unwrap().unwrap();
        assert_eq!(view.instruction_pc, pc);
        assert!(matches!(action, Action::IndexedLoad(LoadMiss::Property)));
        assert_eq!(pc, 3);
        assert_eq!(registers[0].get(), Value::number_i32(9));
        assert_eq!(registers[2].get(), Value::number_i32(8));
        assert_eq!(
            units,
            function.code.wordcode().instructions()[..3]
                .iter()
                .map(|word| u64::from(word.work_units()))
                .sum::<u64>()
        );
    }

    #[test]
    fn trained_indexed_reads_observe_each_pc_and_yields_before_the_osr_edge() {
        use crate::jit::JitElementFamily;
        let (mut vm, context, frame) = fixture();
        let array = crate::test_support::array_from_elements_old(
            vm.gc_heap_mut(),
            [Value::number_i32(8), Value::number_i32(9)],
        )
        .unwrap();
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LoadElement, &[Register(2), Register(0), Register(1)]);
        code.push(Op::Increment, &[Register(1), Register(1), Imm32(1)]);
        code.push(Op::LoadElement, &[Register(2), Register(0), Register(1)]);
        code.push(Op::JumpIfTrue, &[Imm32(-4), Register(2)]);
        code.push(Op::ReturnUndefined, &[]);
        let function = body(code);
        vm.array_index_accessor_protector = true;
        for (index, stop) in [(0, 3), (1, 2), (2, 0)] {
            let registers = [
                Value::array(array),
                Value::number_i32(index),
                Value::UNDEFINED,
            ]
            .map(Cell::new);
            let mut work = 0u64;
            let mut training = PendingSourceWork::new(function.source_work());
            let mut pc = 0;
            let (exit, action) = Block {
                function: &function,
                context: &context,
                registers: &registers,

                frame: &frame,
                vm: &mut vm,
            }
            .run(&mut work, &mut pc, Some(&mut training))
            .unwrap()
            .unwrap();
            assert_eq!((exit.instruction_pc, pc), (stop, stop));
            let budget: u64 = function.code.wordcode().instructions()[..stop as usize]
                .iter()
                .map(|inst| u64::from(inst.work_units()))
                .sum();
            assert_eq!((work, training.pending), (budget, u64::from(stop)));
            if index == 0 {
                assert!(matches!(action, Action::Branch(-4)));
                assert_eq!(
                    function.feedback_at(3).unwrap().branch_directions(),
                    (true, false)
                );
                assert_ne!(function.feedback_at(1).unwrap().arith_bits(), 0);
                assert_eq!(registers[2].get(), Value::number_i32(9));
            } else {
                assert!(matches!(action, Action::IndexedLoad(LoadMiss::Property)));
            }
            for site in [0, 2] {
                let observed = function.feedback_at(site).unwrap();
                assert_eq!(observed.element_family(), JitElementFamily::DenseInt32);
                assert_eq!(
                    observed.element_out_of_bounds(),
                    index == 2 || (site == 2 && index == 1)
                );
            }
        }
    }
}
