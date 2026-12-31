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

use crate::Local;
use crate::heap_read::{CurrentPayload as _, RootCurrent as _};
use crate::native_abi::CommittedValueError;
use crate::string::gc_body::{
    SubstringSource, alloc_flat_string_body_with_roots, alloc_string_parts, fits_latin1,
    visit_chunks,
};
use crate::string::number_strings::DecimalCache;
use crate::string::{CodeUnits, JsString, JsStringBody, JsStringHandle};
use crate::{ActivationStack, ExecutionContext, Interpreter, Value};
use otter_gc::GcHeap;

use super::{MAX_ARRAY_LIKE_PROBE_LEN, length_of_array_like};

impl Interpreter {
    /// §23.1.3.18 live `Array.prototype.join` over a generic array-like receiver.
    pub(crate) fn array_join(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        separator_arg: Option<Value>,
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
                    .box_primitive(receiver)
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
            if let Some(joined) = join_dense_strings(interp, o_root, count, separator_root) {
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
                    let numbers = &mut interp.decimal_cache;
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
                        body.dense_value(&interp.gc_heap, index)
                            .filter(|value| !value.is_hole())
                    })
                });
                let value = match own {
                    Some(value) => value,
                    None => interp.get_property(stack, context, receiver, &index.to_string())?,
                };
                if let Some(piece) = JoinPiece::of(value) {
                    output.append_piece(piece, &interp.gc_heap, &mut interp.decimal_cache);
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

fn join_dense_strings(
    interp: &mut Interpreter,
    receiver: Local<'_>,
    count: usize,
    separator_root: Local<'_>,
) -> Option<Result<Value, CommittedValueError>> {
    let array = interp.escape_scoped(receiver).as_array()?;
    let separator = interp.escape_scoped(separator_root).as_string_gc()?;
    // Only the two source roots cross admission. Element pins come
    // from the live slab after any collection by the allocator.
    let scope = otter_gc::HandleScope::new(interp.gc_heap.handle_stack());
    let slab = interp
        .gc_heap
        .read_payload(array, |body| body.join_slab(count))?;
    let slab = scope.local(slab, &interp.gc_heap);
    let separator = scope.local(separator, &interp.gc_heap);
    let sep = separator.borrow(&interp.gc_heap);
    let separator_len = sep.read(JsStringBody::len);
    let mut latin1 = fits_latin1(sep, separator_len);
    let mut total = u64::from(separator_len) * (count as u64 - 1);
    crate::array::elements::string_links(slab.borrow(&interp.gc_heap), count, |_, string| {
        if let Some(string) = string {
            let len = string.read(JsStringBody::len);
            total += u64::from(len);
            latin1 = latin1 && fits_latin1(string, len);
        }
    })?;
    let Ok(total) = u32::try_from(total) else {
        return Some(Err(join_overflow(interp)));
    };
    if total == 0 {
        return Some(JoinBuffer::default().finish(interp.gc_heap_mut()));
    }

    let result = alloc_string_parts(&mut interp.gc_heap, latin1, total, |output, read| {
        let separator = read.borrow_local(&separator);
        crate::array::elements::string_links(read.borrow_local(&slab), count, |index, string| {
            if index != 0 {
                output.append(separator);
            }
            if let Some(string) = string {
                output.append(string);
            }
        })
        .expect("admitted join parts");
    });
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

impl RunSeparator<'_> {
    fn with<R>(
        separator: JsString,
        heap: &GcHeap,
        mut visit: impl FnMut(RunSeparator<'_>) -> R,
    ) -> R {
        if separator.is_empty() {
            return visit(RunSeparator::Empty);
        }
        SubstringSource::with_units(heap, separator.handle(), |_, units| {
            visit(match units {
                CodeUnits::Latin1([byte]) => RunSeparator::Byte(*byte),
                _ => RunSeparator::Contiguous(units),
            })
        })
        .unwrap_or_else(|| visit(RunSeparator::Indirect(separator)))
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
        numbers: &mut DecimalCache,
    ) -> usize {
        let end = body.dense_len().min(count);
        if start >= end {
            return start;
        }
        RunSeparator::with(separator, heap, |separator| {
            body.with_dense(heap, |slab| {
                let Some(slab) = slab else {
                    return start;
                };
                for (index, value) in slab.iter().enumerate().take(end).skip(start) {
                    if value.is_hole() {
                        return index;
                    }
                    let Some(piece) = JoinPiece::of(value) else {
                        return index;
                    };
                    if index != 0 {
                        separator.append(self, heap);
                    }
                    self.append_piece(piece, heap, numbers);
                }
                end
            })
        })
    }

    fn append_piece(&mut self, piece: JoinPiece, heap: &GcHeap, numbers: &mut DecimalCache) {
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
        if SubstringSource::with_units(heap, source, |_, units| self.append_units(units)).is_none()
        {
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

#[test]
fn dense_join_reloads_strings_and_separator_after_collecting_admission() {
    use crate::{NativeCallInfo, NativeCtx, NativeError};
    let mut vm = Interpreter::new().unwrap();
    vm.gc_heap.set_gc_stress(0, false);
    NativeCtx::with_host_context(&mut vm, NativeCallInfo::default_call(), None, |ctx| {
        ctx.scope(|mut scope| {
            let array = scope.array(0)?;
            let left = scope.string("alpha")?;
            let right = scope.string("世界")?;
            let separator = scope.string("::")?;
            for (i, value) in [left, scope.undefined(), scope.null(), right]
                .into_iter()
                .enumerate()
            {
                scope.set_index(array, i, value)?;
            }
            scope.with_turn_parts(|interp, _| {
                interp.gc_heap.set_gc_stress(1, true);
                let before = interp.gc_heap.gc_cycle_counts();
                let result = join_dense_strings(interp, array, 4, separator)
                    .expect("tagged prefix")
                    .expect("joined");
                let heap = &interp.gc_heap;
                assert_ne!(before, heap.gc_cycle_counts());
                assert_eq!(
                    result.as_string(heap).unwrap().to_lossy_string(heap),
                    "alpha::::::世界"
                );
            });
            Ok::<_, NativeError>(())
        })
    })
    .unwrap();
}
