//! Array join with primitive snapshot admission and live reentrant reads.
//!
//! # Contents
//! - Ordered length, separator and element coercion.
//! - Direct sequential allocation for dense string arrays, including ropes.
//! - An encoding-aware output buffer fed by borrowed runs of own primitives
//!   and ordered reads across reentrant conversions.
//! - One separator view per borrowed run and shared decimal text for numbers.
//!
//! # Invariants
//! - The direct path admits only present own strings and nullish data.
//! - The collector updates the receiver and separator before copying any
//!   ranges into the new body.
//! - Every fallback read observes the live receiver after previous coercions.
//! - Borrowed source views end before a getter, coercion, or VM allocation.
//! - Receiver and separator are scoped before boxing or coercion.
//! - Output keeps UTF-16 units, including unpaired surrogates, end to end.
//!   Once its buffer widens, a non-Latin-1 unit remains in every later result.
//! - Materialization retains the existing Array-driver length ceiling.
//!
//! # See also
//! - `super::Interpreter::array_to_string` calls the receiver's currently resolved join.
//! - `super::join_rooting_tests` checks collecting abrupt cleanup.

use crate::array::JsArray;
use crate::native_abi::CommittedValueError;
use crate::string::gc_body::{
    SubstringSource, alloc_flat_string_body_with_roots, copy_string, fits_latin1, visit_chunks,
};
use crate::string::number_strings::NumberStrings;
use crate::string::{CodeUnits, JsString, JsStringBody, JsStringHandle};
use crate::{ActivationStack, ExecutionContext, Interpreter, Value};
use otter_gc::raw::RawGc;
use otter_gc::{GcHeap, SitePlacement};

use super::{MAX_ARRAY_LIKE_PROBE_LEN, length_of_array_like};

impl Interpreter {
    /// §23.1.3.18 live `Array.prototype.join` over a generic array-like receiver.
    pub(crate) fn array_join(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        separator_arg: Option<Value>,
        roots: &mut [&mut [Value]],
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            // Root both inputs before ToObject: boxing a primitive can collect
            // while an object separator is still waiting for its ToString.
            let receiver_root = interp.scoped_value(scope, receiver);
            let separator_root =
                interp.scoped_value(scope, separator_arg.unwrap_or(Value::undefined()));
            let receiver = interp.escape_scoped(receiver_root);
            let o = if receiver.is_object_type() {
                receiver
            } else {
                interp
                    .box_sloppy_this_primitive_runtime_rooted(receiver, roots)
                    .map_err(CommittedValueError::JavaScript)?
            };
            let o_root = interp.scoped_value(scope, o);
            // §23.1.3.16 step 2 — len = ? LengthOfArrayLike(O). Reads
            // `O.length` through `[[Get]]`, so a `get length()` accessor
            // fires here exactly once.
            let len = length_of_array_like(interp, stack, context, &o)?;
            // §23.1.3.16 step 3 — sep = (separator is undefined) ? ","
            // : ? ToString(separator). Ordered AFTER the length read.
            // Kept as UTF-16 units end to end: a lossy Rust-string detour would
            // replace lone surrogates with U+FFFD, which join must preserve.
            let separator_value = interp.escape_scoped(separator_root);
            let separator = if separator_value.is_undefined() {
                JsString::from_latin1(b",", interp.gc_heap_mut())
                    .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            } else {
                crate::coerce::to_js_string_or_throw(interp, stack, context, &separator_value)?
            };
            let separator_root = interp.scoped_value(scope, Value::string(separator));
            let count = len.min(MAX_ARRAY_LIKE_PROBE_LEN);
            if count == 0 {
                return Ok(Value::string(
                    JsString::from_latin1(b"", interp.gc_heap_mut())
                        .map_err(|error| CommittedValueError::JavaScript(error.into()))?,
                ));
            }
            if let Some(array) = interp.escape_scoped(o_root).as_array()
                && let Some(joined) = join_dense_strings(interp, array, count, separator)
            {
                return joined;
            }

            let mut output = JoinBuffer::default();
            let mut index = 0;
            while index < count {
                let receiver = interp.escape_scoped(o_root);
                let separator = interp
                    .escape_scoped(separator_root)
                    .as_string(&interp.gc_heap)
                    .expect("rooted join separator");
                if let Some(array) = receiver.as_array() {
                    let heap = &interp.gc_heap;
                    let numbers = &mut interp.number_strings;
                    index = heap.read_payload(array, |body| {
                        if !body.exotic.is_null() {
                            return index;
                        }
                        output.append_dense_prefix(body, index, count, separator, heap, numbers)
                    });
                    if index == count {
                        break;
                    }
                }
                if index != 0 && !separator.is_empty() {
                    output.append_string(separator.handle(), &interp.gc_heap);
                }
                let own = receiver.as_array().and_then(|array| {
                    interp.gc_heap.read_payload(array, |body| {
                        if !body.exotic.is_null() {
                            return None;
                        }
                        body.dense_value(index).filter(|value| !value.is_hole())
                    })
                });
                let value = match own {
                    Some(value) => value,
                    None => interp.get_property_value_for_call(
                        stack,
                        context,
                        receiver,
                        &index.to_string(),
                    )?,
                };
                if let Some(piece) = JoinPiece::of(value) {
                    output.append_piece(piece, &interp.gc_heap, &mut interp.number_strings);
                } else {
                    let string =
                        crate::coerce::to_js_string_or_throw(interp, stack, context, &value)?;
                    output.append_string(string.handle(), &interp.gc_heap);
                }
                index += 1;
            }
            if output.len() > u32::MAX as usize {
                return Err(join_overflow(interp));
            }
            output.finish(interp.gc_heap_mut())
        })
    }
}

fn join_overflow(interp: &Interpreter) -> CommittedValueError {
    CommittedValueError::JavaScript(interp.err_range(crate::string::STRING_TOO_LONG_MESSAGE.into()))
}

/// Read a present own string or nullish value from a previously admitted
/// ordinary array. A missing value means the direct path must decline.
fn join_part(value: Value) -> Option<Option<JsStringHandle>> {
    if value.is_null() || value.is_undefined() {
        Some(None)
    } else {
        value.as_string_gc().map(Some)
    }
}

fn join_dense_strings(
    interp: &mut Interpreter,
    mut array: JsArray,
    count: usize,
    separator: JsString,
) -> Option<Result<Value, CommittedValueError>> {
    let separator_len = separator.len() as u32;
    let mut separator = separator.handle();
    let mut latin1 = fits_latin1(separator, separator_len);
    let total = interp.gc_heap.read_payload(array, |body| {
        if !body.exotic.is_null() {
            return None;
        }
        let mut total = u64::from(separator_len) * (count as u64 - 1);
        for index in 0..count {
            if let Some(string) = join_part(body.dense_value(index)?)? {
                let len = otter_gc::read_payload(string, JsStringBody::len);
                total += u64::from(len);
                latin1 = latin1 && fits_latin1(string, len);
            }
        }
        Some(total)
    })?;
    let Ok(total) = u32::try_from(total) else {
        return Some(Err(join_overflow(interp)));
    };
    if total == 0 {
        return Some(JoinBuffer::default().finish(interp.gc_heap_mut()));
    }

    let array_slot = std::ptr::from_mut(&mut array);
    let separator_slot = std::ptr::from_mut(&mut separator);
    let result = interp
        .gc_heap
        .alloc_trailing_at_site_with_roots_initialized(
            JsStringBody::seq(latin1, total),
            JsStringBody::trailing_bytes(latin1, total as usize),
            SitePlacement::Young(0),
            &mut |visitor| {
                visitor(array_slot.cast::<RawGc>());
                visitor(separator_slot.cast::<RawGc>());
            },
            |destination| {
                // SAFETY: the two local slots outlive the initializer and have
                // been forwarded by any collection during allocation.
                let (array, separator) = unsafe { (array_slot.read(), separator_slot.read()) };
                otter_gc::read_payload(array, |body| {
                    let mut at = 0;
                    for index in 0..count {
                        if index != 0 {
                            // SAFETY: the width and full span were proved before
                            // allocation; collection did not change source units.
                            unsafe { copy_string(separator, separator_len, at, destination) };
                            at += separator_len;
                        }
                        let value = body.dense_value(index).expect("admitted join slot");
                        if let Some(string) = join_part(value).expect("admitted join part") {
                            let len = otter_gc::read_payload(string, JsStringBody::len);
                            // SAFETY: this distinct live source is the next
                            // admitted range of the sequential result.
                            unsafe { copy_string(string, len, at, destination) };
                            at += len;
                        }
                    }
                    debug_assert_eq!(at, total);
                });
            },
        );
    Some(
        result
            .map(Value::string_gc)
            .map_err(|error| CommittedValueError::JavaScript(error.into())),
    )
}

enum JoinBuffer {
    Latin1(Vec<u8>),
    Utf16(Vec<u16>),
}

enum JoinPiece {
    Empty,
    String(JsStringHandle),
    Number(f64),
    Boolean(bool),
}

impl JoinPiece {
    fn of(value: Value) -> Option<Self> {
        if let Some(number) = value.as_f64() {
            Some(Self::Number(number))
        } else if let Some(string) = value.as_string_gc() {
            Some(Self::String(string))
        } else if value.is_nullish() {
            Some(Self::Empty)
        } else {
            value.as_boolean().map(Self::Boolean)
        }
    }
}

/// The separator as seen during a run with no user code or moving allocation.
enum RunSeparator<'a> {
    Empty,
    Byte(u8),
    Contiguous(CodeUnits<'a>),
    Indirect(JsString),
}

impl<'a> RunSeparator<'a> {
    fn new(separator: JsString, heap: &'a GcHeap) -> Self {
        if separator.is_empty() {
            return Self::Empty;
        }
        match SubstringSource::with_units(heap, separator.handle()) {
            Some((_, CodeUnits::Latin1([byte]))) => Self::Byte(*byte),
            Some((_, units)) => Self::Contiguous(units),
            None => Self::Indirect(separator),
        }
    }

    #[inline]
    fn append(&self, output: &mut JoinBuffer, heap: &GcHeap) {
        match *self {
            Self::Empty => {}
            Self::Byte(byte) => match output {
                JoinBuffer::Latin1(bytes) => bytes.push(byte),
                JoinBuffer::Utf16(units) => units.push(u16::from(byte)),
            },
            Self::Contiguous(units) => output.append_units(units),
            Self::Indirect(separator) => {
                output.append_indirect(separator.handle(), separator.len(), heap);
            }
        }
    }
}

impl Default for JoinBuffer {
    fn default() -> Self {
        Self::Latin1(Vec::new())
    }
}

impl JoinBuffer {
    /// Read the next run of present own primitive slots without repeatedly
    /// reopening the Array's handle. The first hole or coercing value stays
    /// at the cursor for the ordinary Get/ToString steps.
    fn append_dense_prefix(
        &mut self,
        body: &crate::array::ArrayBody,
        start: usize,
        count: usize,
        separator: JsString,
        heap: &GcHeap,
        numbers: &mut NumberStrings,
    ) -> usize {
        let end = body.dense_len().min(count);
        if start >= end {
            return start;
        }
        let separator = RunSeparator::new(separator, heap);
        let mut add = |index, value: Value| {
            if value.is_hole() {
                return false;
            }
            let Some(piece) = JoinPiece::of(value) else {
                return false;
            };
            if index != 0 {
                separator.append(self, heap);
            }
            self.append_piece(piece, heap, numbers);
            true
        };
        if let Some(values) = body.tagged_dense_values() {
            for (offset, &value) in values[start..end].iter().enumerate() {
                if !add(start + offset, value) {
                    return start + offset;
                }
            }
        } else {
            for index in start..end {
                if !body
                    .dense_value(index)
                    .is_some_and(|value| add(index, value))
                {
                    return index;
                }
            }
        }
        end
    }

    fn append_piece(&mut self, piece: JoinPiece, heap: &GcHeap, numbers: &mut NumberStrings) {
        match piece {
            JoinPiece::Empty => {}
            JoinPiece::String(string) => self.append_string(string, heap),
            JoinPiece::Number(number) => self.append_bytes(numbers.decimal_text(number)),
            JoinPiece::Boolean(boolean) => {
                self.append_bytes(if boolean { b"true" } else { b"false" })
            }
        }
    }

    fn append_bytes(&mut self, bytes: &[u8]) {
        match self {
            Self::Latin1(output) => output.extend_from_slice(bytes),
            Self::Utf16(output) => output.extend(bytes.iter().copied().map(u16::from)),
        }
    }

    fn append_string(&mut self, source: JsStringHandle, heap: &GcHeap) {
        if let Some((_, units)) = SubstringSource::with_units(heap, source) {
            self.append_units(units);
        } else {
            let len = heap.read_payload(source, JsStringBody::len);
            self.append_indirect(source, len, heap);
        }
    }

    fn append_indirect(&mut self, source: JsStringHandle, len: u32, heap: &GcHeap) {
        visit_chunks(heap, source, 0, len, |units| self.append_units(units));
    }

    fn append_units(&mut self, units: CodeUnits<'_>) {
        match (&mut *self, units) {
            (output, CodeUnits::Latin1(bytes)) => output.append_bytes(bytes),
            (Self::Utf16(output), CodeUnits::Utf16(units)) => output.extend_from_slice(units),
            (Self::Latin1(output), CodeUnits::Utf16(units)) => {
                if units.iter().all(|&unit| unit <= 0xff) {
                    output.extend(units.iter().map(|&unit| unit as u8));
                } else {
                    let mut wide =
                        Vec::with_capacity(output.capacity().max(output.len() + units.len()));
                    wide.extend(output.iter().copied().map(u16::from));
                    wide.extend_from_slice(units);
                    *self = Self::Utf16(wide);
                }
            }
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Latin1(output) => output.len(),
            Self::Utf16(output) => output.len(),
        }
    }

    fn finish(self, heap: &mut GcHeap) -> Result<Value, CommittedValueError> {
        let result = match self {
            Self::Latin1(output) => JsString::from_latin1(&output, heap).map(Value::string),
            Self::Utf16(output) => {
                alloc_flat_string_body_with_roots(heap, &output, &mut |_| {}).map(Value::string_gc)
            }
        };
        result.map_err(|error| CommittedValueError::JavaScript(error.into()))
    }
}
