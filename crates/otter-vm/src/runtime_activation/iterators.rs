//! Iterator operations through a single published activation.
//!
//! # Contents
//! - Fast Array iterator records opened and stepped for generated callees.
//! - Spread acquisition through the full iterator protocol.
//! - Observable iteration continues through the full iterator protocol on a fast miss.
//!
//! # Invariants
//! - A fast record opens only while the realm proves the Array's GetIterator
//!   and `next` built-in, and steps only over plain dense elements.
//! - A fast miss has run no callback and written no iterator or result.
//! - A throw from next marks the current record done after any relocation.
//! - Every input remains rooted through the published runtime activation
//!   during collection.
//! - No materialized interpreter frame or raw register window escapes this
//!   typed boundary.
//!
//! # See also
//! - [`crate::Interpreter::iterator_next_full`]
//! - [`crate::array_prototype::ArrayMethodTag::Values`]

#![forbid(unsafe_code)]

use crate::heap_read::CurrentPayload as _;
use otter_bytecode::Op;

use crate::iterator_record::RecordCursor;
use crate::{BuiltinIteratorOrigin, IteratorState, Value, VmError, array, step_iterator};

use super::{CommittedValueError, RuntimeCall};
use crate::{read_register, write_register};
use CommittedValueError::{Fatal, JavaScript};

/// Result of a representation-neutral iterator operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IteratorRuntimeOutcome {
    /// The opcode completed and generated code may fall through.
    Completed,
    /// The source requires observable/custom semantics owned by the
    /// materialized interpreter path. No effect has occurred.
    Bail,
}

impl RuntimeCall<'_> {
    /// Execute one iterator instruction. A fast miss continues in this
    /// binding, so a callback always sees the same source and physical frame.
    pub fn iterator_op(&mut self, op: Op, [a, b, c]: [u16; 3]) -> Result<(), CommittedValueError> {
        let slots = self.frame.view().map_err(Fatal)?.register_count();
        let fits = |reg: u16| usize::from(reg) < slots;
        let pair = |reg: u16| usize::from(reg) + 1 < slots;
        match op {
            Op::GetIterator if pair(a) && fits(b) => {
                if self.get_builtin_array_iterator(a, b).map_err(JavaScript)?
                    == IteratorRuntimeOutcome::Completed
                {
                    return Ok(());
                }
                self.with_instruction(|vm, context, stack, index| {
                    vm.get_iterator_full(context, stack, index, a, b)
                })
            }
            Op::IteratorClose if pair(a) => {
                let mode = otter_bytecode::IteratorCloseMode::from_imm32(i32::from(b))
                    .ok_or(Fatal(VmError::InvalidOperand))?;
                if self.close_fast_record(a).map_err(JavaScript)?
                    == IteratorRuntimeOutcome::Completed
                {
                    return Ok(());
                }
                self.with_instruction(|vm, context, stack, index| {
                    let primordial = vm.frame_iterates_primordially(context, stack, index);
                    vm.close_iterator_record(context, stack, index, a, mode, primordial)
                })
            }
            Op::IteratorNext if fits(a) && fits(b) && pair(c) => {
                if self.step_builtin_iterator(a, b, c).map_err(JavaScript)?
                    == IteratorRuntimeOutcome::Completed
                {
                    return Ok(());
                }
                self.with_instruction(|vm, context, stack, index| {
                    let cursor = RecordCursor::read(&stack[index], c).map_err(Fatal)?;
                    let (value, done) = if cursor == RecordCursor::Generic {
                        let handle = read_register(&stack[index], c)
                            .map_err(Fatal)?
                            .as_iterator()
                            .ok_or(JavaScript(VmError::TypeMismatch))?;
                        match vm.iterator_next_full(context, stack, &handle) {
                            Ok(step) => step,
                            Err(error) => {
                                // A callback may have moved the record before throwing.
                                vm.iterator_mark_done(
                                    read_register(&stack[index], c).map_err(Fatal)?,
                                );
                                return Err(error);
                            }
                        }
                    } else {
                        vm.step_fast_array_record(context, stack, index, c, cursor)?
                    };
                    let frame = &mut stack[index];
                    write_register(frame, a, value).map_err(Fatal)?;
                    write_register(frame, b, Value::boolean(done)).map_err(Fatal)
                })
            }
            Op::SpreadAppend if fits(a) && fits(b) => {
                self.with_instruction(|vm, context, stack, index| {
                    vm.spread_append(context, stack, index, a, b)
                })
            }
            Op::GetAsyncIterator if fits(a) && fits(b) => {
                self.with_instruction(|vm, context, stack, index| {
                    vm.run_get_async_iterator_regs(context, stack, index, a, b)
                })
            }
            _ => Err(Fatal(VmError::InvalidOperand)),
        }
    }

    /// Open a fast Array record (see [`crate::iterator_record`]) while the
    /// realm proves GetIterator and `next` built-in. Without a frame the
    /// caller's primordial iteration is unknown, so only the proof opens one.
    fn get_builtin_array_iterator(
        &mut self,
        destination: u16,
        source: u16,
    ) -> Result<IteratorRuntimeOutcome, VmError> {
        let source_value = self.frame.view()?.read(source)?;
        if !source_value.is_array() {
            return Ok(IteratorRuntimeOutcome::Bail);
        }
        let vm = self.vm.get_mut();
        let proven = {
            // Proving the chain caches its prototype roles once.
            vm.fast_array_iterable(source_value, false)
        };
        if !proven {
            return Ok(IteratorRuntimeOutcome::Bail);
        }
        let array = self.frame.view()?.read(source)?;
        self.frame.view_mut()?.write(destination, array)?;
        self.frame
            .view_mut()?
            .write(destination + 1, Value::number_i32(0))?;
        Ok(IteratorRuntimeOutcome::Completed)
    }

    /// Close a fast Array record that is done, or whose `return` the realm
    /// proves absent; anything that may run `return` is refused first.
    fn close_fast_record(&mut self, record: u16) -> Result<IteratorRuntimeOutcome, VmError> {
        let vm = self.vm.get_mut();
        Ok(
            match RecordCursor::of(self.frame.view()?.read(record + 1)?) {
                RecordCursor::Exhausted => IteratorRuntimeOutcome::Completed,
                RecordCursor::Fast(_) => {
                    let proven = { vm.array_iterator_close_proven() };
                    if proven {
                        IteratorRuntimeOutcome::Completed
                    } else {
                        IteratorRuntimeOutcome::Bail
                    }
                }
                RecordCursor::Generic => IteratorRuntimeOutcome::Bail,
            },
        )
    }

    /// Step a fast Array record whose element is one plain dense value, or a
    /// built-in Array iterator value; anything observable is refused first.
    fn step_builtin_iterator(
        &mut self,
        value_destination: u16,
        done_destination: u16,
        record: u16,
    ) -> Result<IteratorRuntimeOutcome, VmError> {
        let vm = self.vm.get_mut();
        let (value, done) = match RecordCursor::of(self.frame.view()?.read(record + 1)?) {
            RecordCursor::Exhausted => (Value::undefined(), true),
            RecordCursor::Fast(index) => {
                let receiver = self.frame.view()?.read(record)?;
                let Some(step) = vm.probe_array_step(receiver, index, None)? else {
                    return Ok(IteratorRuntimeOutcome::Bail);
                };
                self.frame.view_mut()?.write(record + 1, step.cursor)?;
                (step.value, step.done())
            }
            RecordCursor::Generic => {
                let Some(iterator) = self.frame.view()?.read(record)?.as_iterator() else {
                    return Ok(IteratorRuntimeOutcome::Bail);
                };
                let position = vm.gc_heap.read_payload(iterator, |state| match &**state {
                    IteratorState::Array {
                        array,
                        index,
                        origin: BuiltinIteratorOrigin::Array,
                    } => Some((*array, *index)),
                    _ => None,
                });
                // A hole, an accessor or a sparse element needs the observable
                // `[[Get]]` the materialized step runs.
                let Some((array, index)) = position else {
                    return Ok(IteratorRuntimeOutcome::Bail);
                };
                if index < array::len(array, &vm.gc_heap)
                    && array::plain_dense_element(array, &vm.gc_heap, index).is_none()
                {
                    return Ok(IteratorRuntimeOutcome::Bail);
                }
                step_iterator(iterator, &mut vm.gc_heap)?
            }
        };
        self.frame.view_mut()?.write(value_destination, value)?;
        self.frame
            .view_mut()?
            .write(done_destination, Value::boolean(done))?;
        Ok(IteratorRuntimeOutcome::Completed)
    }
}
