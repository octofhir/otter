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
//! - [RecordStep] either completes a noncollecting step or identifies the
//!   one operation left after the caller publishes the source PC.
//! - Both drivers consume the same record. A dense step commits its cursor
//!   before either result and a failed probe never restarts the operation.
//! - Opening and closing use the function's primordial iteration policy.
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
    BuiltinIteratorOrigin, CommittedValueError, ExecutionContext, Interpreter, IteratorState,
    Value, VmError, activation_stack::DispatchFrame, feedback::InstructionFeedbackRecorder,
    read_register, write_register,
};

use crate::{Frame, IteratorHandle, iterator_ops::IteratorStateSnapshot};
use CommittedValueError::{Fatal, JavaScript};

/// Consume immediately. Publishing the PC cannot collect. No frame borrow
/// or unchecked pointer is retained across a getter or a child call.
pub(crate) enum RecordStep {
    Ready(Value, bool),
    Get(u32),
    Iterator(IteratorHandle, IteratorStateSnapshot),
}

/// A synchronous iterator record's mode, read from its cursor register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordCursor {
    /// A fast Array record about to read this index.
    Fast(u32),
    /// A fast Array record that finished, or whose step threw.
    Exhausted,
    /// An iterator value in the record's first register.
    Generic,
}

impl RecordCursor {
    /// The mode of the record whose cursor is `cursor`.
    fn of(cursor: Value) -> Self {
        match cursor.as_i32() {
            Some(index) => Self::Fast(index as u32),
            None if cursor.as_boolean() == Some(true) => Self::Exhausted,
            None => Self::Generic,
        }
    }

    /// The mode of the record at `record` in `frame`.
    fn read(frame: &crate::Frame, record: u16) -> Result<Self, VmError> {
        Ok(Self::of(read_register(frame, record + 1)?))
    }
}

impl Interpreter {
    /// Read the pair together. Exhaustion and ordinary dense elements commit
    /// before returning. Holes and overflow need a rooted property access.
    pub(crate) fn probe_iterator_record(
        &mut self,
        frame: &Frame,
        record: u16,
        feedback: Option<InstructionFeedbackRecorder<'_>>,
    ) -> Result<RecordStep, CommittedValueError> {
        let cursor = RecordCursor::read(frame, record).map_err(Fatal)?;
        let index = match cursor {
            RecordCursor::Exhausted => return Ok(RecordStep::Ready(Value::UNDEFINED, true)),
            RecordCursor::Generic => {
                let handle = read_register(frame, record)
                    .map_err(Fatal)?
                    .as_iterator()
                    .ok_or(JavaScript(VmError::TypeMismatch))?;
                return self.probe_heap_iterator(handle);
            }
            RecordCursor::Fast(index) => index,
        };
        let receiver = read_register(frame, record).map_err(Fatal)?;
        let array = receiver.as_array().ok_or(Fatal(VmError::InvalidOperand))?;
        use crate::heap_read::CurrentPayload as _;
        let heap = &self.gc_heap;
        let cursor = &frame.registers.cells()[usize::from(record) + 1];
        Ok(heap.read_payload(array, |body| {
            let own = body.observe_dense_access(heap, feedback);
            if index as usize >= body.length() {
                cursor.set(Value::TRUE);
                return RecordStep::Ready(Value::UNDEFINED, true);
            }
            if own
                && index < i32::MAX as u32
                && let Some(value) = body.dense_value(heap, index as usize)
                && !value.is_hole()
            {
                cursor.set(Value::number_i32(index as i32 + 1));
                return RecordStep::Ready(value, false);
            }
            RecordStep::Get(index)
        }))
    }

    /// A proof can allocate prototype metadata. Reload the array from
    /// its published register before writing either lane of a new record.
    pub(crate) fn open_array_record(
        &mut self,
        mut frame: crate::ActiveFrameMut<'_>,
        dst: u16,
        src: u16,
        primordial: bool,
    ) -> Result<bool, VmError> {
        let value = frame.read(src)?;
        if !value.is_array() || !self.fast_array_iterable(value, primordial) {
            return Ok(false);
        }
        let array = frame.read(src)?;
        frame.write(dst, array)?;
        frame.write(dst + 1, Value::number_i32(0))?;
        Ok(true)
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

    /// Reload the receiver from the record before entering [[Get]]. A getter
    /// can move the stack and array or throw, which exhausts this record.
    pub(crate) fn step_observable_array_record(
        &mut self,
        context: &ExecutionContext,
        active: &mut DispatchFrame<'_>,
        record: u16,
        index: u32,
    ) -> Result<(Value, bool), CommittedValueError> {
        let fatal = CommittedValueError::Fatal;
        let receiver = read_register(active.frame(), record).map_err(fatal)?;
        let value = match self.load_property_value(
            context,
            active.stack(),
            receiver,
            itoa::Buffer::new().format(index),
        ) {
            Ok(value) => value,
            Err(error) => {
                write_register(active.frame_mut(), record + 1, Value::boolean(true))
                    .map_err(fatal)?;
                return Err(error);
            }
        };
        if let Ok(next) = i32::try_from(index + 1) {
            write_register(active.frame_mut(), record + 1, Value::number_i32(next))
                .map_err(fatal)?;
            return Ok((value, false));
        }
        self.with_handle_scope(|vm, scope| {
            let root = vm.scoped_value(scope, value);
            vm.materialize_array_record(active.active_mut().map_err(Fatal)?, record, index + 1)
                .map_err(JavaScript)?;
            Ok((vm.escape_scoped(root), false))
        })
    }

    /// Resolve the close target once. A live array materializes only if a
    /// user `return` is observable. Its published record owns the new iterator.
    pub(crate) fn iterator_close_target(
        &mut self,
        frame: crate::ActiveFrameMut<'_>,
        record: u16,
        primordial: bool,
    ) -> Result<Option<Value>, VmError> {
        match RecordCursor::of(frame.read(record + 1)?) {
            RecordCursor::Exhausted => Ok(None),
            RecordCursor::Generic => frame.read(record).map(Some),
            RecordCursor::Fast(index) => {
                if primordial || self.array_iterator_close_proven() {
                    return Ok(None);
                }
                self.materialize_array_record(frame, record, index)
                    .map(Some)
            }
        }
    }

    /// Turn the fast record at `record` into an ArrayIterator object at
    /// `index`, held as a generic record.
    fn materialize_array_record(
        &mut self,
        mut frame: crate::ActiveFrameMut<'_>,
        record: u16,
        index: u32,
    ) -> Result<Value, VmError> {
        let array = frame
            .read(record)?
            .as_array()
            .ok_or(VmError::InvalidOperand)?;
        let iterator = Value::iterator(self.allocate_iterator_body(IteratorState::Array {
            array,
            index: index as usize,
            origin: BuiltinIteratorOrigin::Array,
        })?);
        frame.write(record, iterator)?;
        frame.write(record + 1, Value::UNDEFINED)?;
        Ok(iterator)
    }
}

/// Commit the two lanes in order, even when the destination aliases the record.
pub(crate) fn write_iterator_result(
    frame: &mut Frame,
    dst: u16,
    flag_dst: u16,
    value: Value,
    flag: bool,
) -> Result<(), CommittedValueError> {
    if dst != flag_dst {
        write_register(frame, dst, value).map_err(Fatal)?;
    }
    write_register(frame, flag_dst, Value::boolean(flag)).map_err(Fatal)
}
