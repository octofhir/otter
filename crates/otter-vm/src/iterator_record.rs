//! Synchronous iterator records held in a register pair.
//!
//! `Op::GetIterator` writes an iterator record into two consecutive
//! registers: the iterator, then its cursor. GetIterator over an ordinary
//! Array whose iteration nothing can observe keeps the array itself and an
//! int32 cursor, with no iterator object:
//! `%ArrayIteratorPrototype%.next` reads the array's length and the element at
//! the cursor on every step, so the record needs no other state. Every other
//! iterable keeps an iterator value and an `undefined` cursor.
//!
//! # Contents
//! - [`ArrayStep`] shares dense stepping and exhaustion across activation types.
//! - Dense records commit their cursor without publishing the stack. An
//!   observable miss passes only its index to the rooted property read.
//! - [`RecordCursor`] — a record's mode, read from its cursor.
//! - The caller supplies the source function's primordial iteration policy.
//! - `Interpreter::step_fast_array_record` and `close_iterator_record` drive fast records;
//!   `write_iterator_record` publishes a generic one.
//!
//! # Invariants
//! - The cursor is an int32 `n >= 0` for a live fast record, `true` once the
//!   record is exhausted or a step threw, and `undefined` for a generic one.
//! - A fast record opens only while GetIterator's `@@iterator` and the
//!   iterator's `next` are the built-ins (the realm's iteration proof, or
//!   runtime-internal code). GetIterator caches `next`, so a later patch of
//!   `%ArrayIteratorPrototype%.next` never reaches an open record.
//! - Closing reads `return` at the close: while the proof keeps it absent,
//!   or for runtime-internal code, nothing runs; otherwise the record first
//!   becomes an ArrayIterator object at its cursor, so a user `return`
//!   observes an ordinary iterator.
//! - A cursor past `i32::MAX` turns the record into that ArrayIterator too.
//!
//! # See also
//! - [`crate::iteration_protocol`] for the iteration proofs.
//! - [`crate::iterator_ops`] for the generic record's steps.

use crate::{
    ActivationStack, BuiltinIteratorOrigin, CommittedValueError, ExecutionContext, Interpreter,
    IteratorState, Value, VmError, feedback::InstructionFeedbackRecorder, read_register,
    write_register,
};

/// A synchronous iterator record's mode, read from its cursor register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordCursor {
    /// A fast Array record about to read this index.
    Fast(u32),
    /// A fast Array record that finished, or whose step threw.
    Exhausted,
    /// An iterator value in the record's first register.
    Generic,
}

impl RecordCursor {
    /// The mode of the record whose cursor is `cursor`.
    pub(crate) fn of(cursor: Value) -> Self {
        match cursor.as_i32() {
            Some(index) => Self::Fast(index as u32),
            None if cursor.as_boolean() == Some(true) => Self::Exhausted,
            None => Self::Generic,
        }
    }

    /// The mode of the record at `record` in `frame`.
    pub(crate) fn read(frame: &crate::Frame, record: u16) -> Result<Self, VmError> {
        Ok(Self::of(read_register(frame, record + 1)?))
    }
}

/// A probe never advances the cursor. Only the full path may call a getter
/// or allocate the iterator that replaces an overflowing cursor.
pub(crate) struct ArrayStep {
    pub value: Value,
    pub cursor: Value,
}

impl ArrayStep {
    pub fn done(&self) -> bool {
        self.cursor.as_boolean() == Some(true)
    }
}

impl Interpreter {
    #[inline]
    pub(crate) fn probe_array_step(
        &self,
        receiver: Value,
        index: u32,
        feedback: Option<InstructionFeedbackRecorder<'_>>,
    ) -> Result<Option<ArrayStep>, VmError> {
        let array = receiver.as_array().ok_or(VmError::InvalidOperand)?;
        {
            use crate::heap_read::CurrentPayload as _;
            let heap = &self.gc_heap;
            heap.read_payload(array, |body| {
                let own = body.observe_dense_access(heap, feedback);
                if index as usize >= body.length() {
                    return Ok(Some(ArrayStep {
                        value: Value::UNDEFINED,
                        cursor: Value::TRUE,
                    }));
                }
                let Some(next) = i32::try_from(index).ok().and_then(|i| i.checked_add(1)) else {
                    return Ok(None);
                };
                if !own {
                    return Ok(None);
                }
                Ok(body
                    .dense_value(heap, index as usize)
                    .filter(|v| !v.is_hole())
                    .map(|value| ArrayStep {
                        value,
                        cursor: Value::number_i32(next),
                    }))
            })
        }
    }

    /// Publish a generic record: `iterator` and an `undefined` cursor.
    pub(crate) fn write_iterator_record(
        frame: &mut crate::Frame,
        record: u16,
        iterator: Value,
    ) -> Result<(), VmError> {
        write_register(frame, record, iterator)?;
        write_register(frame, record + 1, Value::undefined())
    }

    /// One `%ArrayIteratorPrototype%.next` step of the fast record at
    /// `record`: the element at the cursor, or done past the array's length.
    /// A throw out of the element's `[[Get]]` exhausts the record.
    pub(crate) fn step_fast_array_record(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame_index: usize,
        record: u16,
        cursor: RecordCursor,
    ) -> Result<(Value, bool), CommittedValueError> {
        let RecordCursor::Fast(index) = cursor else {
            return Ok((Value::undefined(), true));
        };
        let fatal = CommittedValueError::Fatal;
        let receiver = read_register(&stack[frame_index], record).map_err(fatal)?;
        let Some(step) = self
            .probe_array_step(receiver, index, None)
            .map_err(fatal)?
        else {
            return self.step_observable_array_record(context, stack, frame_index, record, index);
        };
        write_register(&mut stack[frame_index], record + 1, step.cursor).map_err(fatal)?;
        Ok((step.value, step.done()))
    }

    /// Reload the receiver from the record before entering [[Get]]. A getter
    /// can move the stack and array or throw, which exhausts this record.
    pub(crate) fn step_observable_array_record(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame_index: usize,
        record: u16,
        index: u32,
    ) -> Result<(Value, bool), CommittedValueError> {
        let fatal = CommittedValueError::Fatal;
        let receiver = read_register(&stack[frame_index], record).map_err(fatal)?;
        let value = match self.load_property_value(
            context,
            stack,
            receiver,
            itoa::Buffer::new().format(index),
        ) {
            Ok(value) => value,
            Err(error) => {
                write_register(&mut stack[frame_index], record + 1, Value::boolean(true))
                    .map_err(fatal)?;
                return Err(error);
            }
        };
        if let Ok(next) = i32::try_from(index + 1) {
            write_register(&mut stack[frame_index], record + 1, Value::number_i32(next))
                .map_err(fatal)?;
            return Ok((value, false));
        }
        self.with_handle_scope(|vm, scope| {
            let root = vm.scoped_value(scope, value);
            vm.materialize_array_record(stack, frame_index, record, index + 1)
                .map_err(CommittedValueError::JavaScript)?;
            Ok((vm.escape_scoped(root), false))
        })
    }

    /// §7.4.11 IteratorClose. An exhausted record is done. A live array
    /// needs a materialized iterator only if its `return` may be observable.
    pub(crate) fn close_iterator_record(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame_index: usize,
        record: u16,
        mode: otter_bytecode::IteratorCloseMode,
        primordial: bool,
    ) -> Result<(), CommittedValueError> {
        let throw_completion = mode == otter_bytecode::IteratorCloseMode::Throw;
        let cursor =
            RecordCursor::read(&stack[frame_index], record).map_err(CommittedValueError::Fatal)?;
        match cursor {
            RecordCursor::Exhausted => return Ok(()),
            RecordCursor::Fast(index) => {
                if primordial || self.array_iterator_close_proven() {
                    return Ok(());
                }
                self.materialize_array_record(stack, frame_index, record, index)
                    .map_err(CommittedValueError::JavaScript)?;
            }
            RecordCursor::Generic => {}
        }
        let iterator =
            read_register(&stack[frame_index], record).map_err(CommittedValueError::Fatal)?;
        self.iterator_close_op(context, stack, primordial, iterator, throw_completion)
    }

    /// Turn the fast record at `record` into an ArrayIterator object at
    /// `index`, held as a generic record.
    fn materialize_array_record(
        &mut self,
        stack: &mut ActivationStack,
        frame_index: usize,
        record: u16,
        index: u32,
    ) -> Result<(), VmError> {
        let source = read_register(&stack[frame_index], record)?;
        let array = source.as_array().ok_or(VmError::InvalidOperand)?;
        let iterator = self.alloc_stack_iterator(
            stack,
            IteratorState::Array {
                array,
                index: index as usize,
                origin: BuiltinIteratorOrigin::Array,
            },
        )?;
        Self::write_iterator_record(&mut stack[frame_index], record, Value::iterator(iterator))
    }
}
