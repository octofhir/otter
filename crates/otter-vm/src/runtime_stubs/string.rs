//! Primitive string operations shared by both compiled tiers and targets.
//!
//! # Contents
//! - Scoped collecting concatenation over explicit Number/String operands,
//!   placed for the calling instruction's allocation site.
//! - Concatenation with UTF-16 units read from a guarded packed Int32 span.
//! - A Number's decimal string through the isolate's cache.
//! - `String.prototype.slice` / `substring` of a primitive string with
//!   Int32 or absent bounds.
//! - In-range code-unit and code-point reads, flattening their rope on demand.
//! - Pure UTF-16 or numeric primitive ordering using canonical VM algorithms.
//!
//! # Invariants
//! A collecting entry roots its ABI operands and current safepoint, then builds
//! strings through the production handle arena. No raw value crosses a GC.
//! No object coercion, JS or property protocol runs inside these Probes.
//! Successful concats record the current rooted operands after allocation;
//! the heap forgets the observation before a later collection.
//! Ordering never allocates in the managed heap, flattens a body or fills caches;
//! the existing general numeric parser may use temporary Rust text storage.
//! The third concat operand is `undefined`, an Int32 site id, or the
//! complemented id when the result must stay private to generated code.
//! Rejected tags and logical length overflow are pre-effect Misses; canonical
//! arithmetic owns coercion order and catchable errors after eager resumption.
//!
//! # See also
//! - `crate::string::gc_body` owns content and rope hash/depth invariants.
//! - `crate::number::parse` is the one StringNumericLiteral parser.

use super::*;
use crate::native_abi::NativeResultStatus;

/// Allocate an exact, pre-coerced short Latin-1 string.
pub(super) extern "C" fn string_latin1_packet_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    packed: u64,
    count: u64,
    unused: u64,
) -> NativeResultPair {
    let result = latin1_packet(ctx, safepoint, [packed, count, unused]);
    record_alloc_value_stub_result(ctx, result)
}

fn latin1_packet(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    bits: [u64; 3],
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(vm) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let values = bits.map(Value::from_abi_bits);
    let (Some(packed), Some(count @ 2..=4)) = (values[0].as_i32(), values[1].as_i32()) else {
        return NativeResultPair::miss();
    };
    // SAFETY: the generated caller has published these operands and the
    // current safepoint. They stay live through the initialized allocation.
    let Ok(roots) = (unsafe { alloc_value_stub_call_roots(ctx, safepoint, values) }) else {
        return NativeResultPair::miss();
    };
    vm.with_call_roots(&roots, |vm| {
        match crate::JsString::from_latin1(&packed.to_le_bytes()[..count as usize], &mut vm.gc_heap)
        {
            Ok(string) => NativeResultPair::success(Value::string(string)),
            Err(_) => NativeResultPair::out_of_memory(),
        }
    })
}

/// Append a packed own-element span, preserving every UTF-16 code unit.
pub(super) extern "C" fn string_array_span_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    left: u64,
    array: u64,
    span: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(ctx, array_span(ctx, safepoint, [left, array, span]))
}

fn array_span(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    bits: [u64; 3],
) -> NativeResultPair {
    use crate::jit::{
        STRING_CHAR_SPAN_MASK, STRING_CHAR_SPAN_MAX, STRING_CHAR_SPAN_MAX_INDEX,
        STRING_CHAR_SPAN_SHIFT,
    };

    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(vm) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let values = bits.map(Value::from_abi_bits);
    let Some(span) = values[2].as_i32().and_then(|span| u32::try_from(span).ok()) else {
        return NativeResultPair::miss();
    };
    let count = span & STRING_CHAR_SPAN_MASK;
    let first = span >> STRING_CHAR_SPAN_SHIFT;
    if !(2..=STRING_CHAR_SPAN_MAX).contains(&count) || first >= STRING_CHAR_SPAN_MAX_INDEX {
        return NativeResultPair::miss();
    }
    let Some(array) = values[1].as_array() else {
        return NativeResultPair::miss();
    };
    let Some(prefix) = values[0].as_string_gc() else {
        return NativeResultPair::miss();
    };
    let mut units = [0u16; STRING_CHAR_SPAN_MAX as usize];
    let units = &mut units[..count as usize];
    if !crate::array::copy_packed_code_units(array, &vm.gc_heap, first as usize, units) {
        return NativeResultPair::miss();
    }

    // SAFETY: the active generated frame owns the operand and safepoint
    // packet for the complete span operation.
    let Ok(roots) = (unsafe { alloc_value_stub_call_roots(ctx, safepoint, values) }) else {
        return NativeResultPair::miss();
    };
    vm.with_call_roots(&roots, |vm| {
        if units.len() >= 16 && units.iter().all(|&unit| unit <= 0xff) {
            let mut bytes = [0; STRING_CHAR_SPAN_MAX as usize];
            for (byte, &unit) in bytes.iter_mut().zip(units.iter()) {
                *byte = unit as u8;
            }
            return match crate::string::gc_body::append_latin1_span(
                &mut vm.gc_heap,
                prefix,
                &bytes[..units.len()],
                &mut |_| {},
            ) {
                Ok(string) => NativeResultPair::success(Value::string_gc(string)),
                Err(crate::string::StringConcatError::StringTooLong { .. }) => {
                    NativeResultPair::miss()
                }
                Err(crate::string::StringConcatError::OutOfMemory(_)) => {
                    NativeResultPair::out_of_memory()
                }
            };
        }
        vm.with_handle_scope(|vm, scope| {
            let left = vm.scoped_value(scope, roots.value(0));
            let Ok(suffix) = crate::JsString::from_utf16_units(units, &mut vm.gc_heap) else {
                return NativeResultPair::out_of_memory();
            };
            let right = vm.scoped_value(scope, Value::string(suffix));
            // These reads take place after suffix allocation and before concat's
            // own rooted allocation path. Neither raw value crosses another call.
            let lhs = vm
                .escape_scoped(left)
                .as_string(&vm.gc_heap)
                .expect("scoped String");
            let rhs = vm
                .escape_scoped(right)
                .as_string(&vm.gc_heap)
                .expect("scoped String");
            match crate::JsString::concat_at(
                lhs,
                rhs,
                &mut vm.gc_heap,
                otter_gc::SitePlacement::Young(0),
            ) {
                Ok(string) => NativeResultPair::success(Value::string(string)),
                Err(crate::string::StringConcatError::StringTooLong { .. }) => {
                    NativeResultPair::miss()
                }
                Err(crate::string::StringConcatError::OutOfMemory(_)) => {
                    NativeResultPair::out_of_memory()
                }
            }
        })
    })
}

/// Complete the typed code-unit read for a rope or a UTF-16 surrogate pair.
#[must_use]
pub(super) extern "C" fn string_code_at_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    receiver: u64,
    index: u64,
    code_point: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(ctx, code_at(ctx, safepoint, [receiver, index, code_point]))
}

fn code_at(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    bits: [u64; 3],
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(vm) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let values = bits.map(Value::from_abi_bits);
    let (Some(string), Some(index), Some(code_point)) = (
        values[0].as_string(&vm.gc_heap),
        values[1]
            .as_i32()
            .and_then(|index| u32::try_from(index).ok()),
        values[2].as_boolean(),
    ) else {
        return NativeResultPair::miss();
    };
    if index >= string.len() {
        return NativeResultPair::miss();
    }
    // SAFETY: the caller published this node's collecting safepoint and
    // retains the call packet until the rope has been materialized.
    let Ok(roots) = (unsafe { alloc_value_stub_call_roots(ctx, safepoint, values) }) else {
        return NativeResultPair::miss();
    };
    vm.with_call_roots(&roots, |vm| {
        if string.flatten_in_place(&mut vm.gc_heap).is_err() {
            return NativeResultPair::out_of_memory();
        }
        let string = roots
            .value(0)
            .as_string(&vm.gc_heap)
            .expect("rooted string");
        let result = if code_point {
            string.code_point_at(index, &vm.gc_heap)
        } else {
            string.char_code_at(index, &vm.gc_heap).map(u32::from)
        };
        NativeResultPair::success(Value::number_i32(
            result.expect("validated string index") as i32
        ))
    })
}

/// Concatenate explicit admitted primitives using current typed safepoint roots.
/// `site` is `undefined` or the Int32 id of the instruction's allocation site.
#[must_use]
pub extern "C" fn string_concat_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    lhs: u64,
    rhs: u64,
    site: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(ctx, concat(ctx, safepoint, [lhs, rhs, site]))
}

/// `(number, _, _)` as boxed words: the Number's decimal string from the
/// isolate's cache, converted and cached on a miss. Any other value misses
/// before an effect.
#[must_use]
pub extern "C" fn number_to_string_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    number: u64,
    padding0: u64,
    padding1: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        number_to_string(ctx, safepoint, [number, padding0, padding1]),
    )
}

fn number_to_string(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    bits: [u64; 3],
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(vm) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let values = bits.map(Value::from_abi_bits);
    if !values[0].is_number() {
        return NativeResultPair::miss();
    }
    // SAFETY: exact current typed call packet and immutable safepoint remain
    // published until the conversion's allocation ends.
    let Ok(roots) = (unsafe { alloc_value_stub_call_roots(ctx, safepoint, values) }) else {
        return NativeResultPair::miss();
    };
    vm.with_call_roots(&roots, |vm| {
        match vm.generated_number_string(roots.value(0)) {
            Ok(string) => NativeResultPair::success(Value::string(string)),
            Err(crate::VmError::OutOfMemory { .. }) => NativeResultPair::out_of_memory(),
            Err(_) => NativeResultPair::miss(),
        }
    })
}

/// `receiver.slice(start, end)` of a primitive string, each bound an Int32
/// or `undefined`; any other operand misses before an effect.
#[must_use]
pub extern "C" fn string_slice_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    receiver: u64,
    start: u64,
    end: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        substring(ctx, safepoint, [receiver, start, end], SubstringForm::Slice),
    )
}

/// `receiver.substring(start, end)` of a primitive string, each bound an
/// Int32 or `undefined`; any other operand misses before an effect.
#[must_use]
pub extern "C" fn string_substring_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    receiver: u64,
    start: u64,
    end: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        substring(
            ctx,
            safepoint,
            [receiver, start, end],
            SubstringForm::Substring,
        ),
    )
}

#[derive(Clone, Copy)]
enum SubstringForm {
    /// §22.1.3.23: a negative bound counts from the end; `end < start` is empty.
    Slice,
    /// §22.1.3.25: bounds clamp to `[0, len]` and swap when reversed.
    Substring,
}

/// The `[from, to)` unit range `form` selects of a string of `len` units.
fn substring_range(
    form: SubstringForm,
    len: u32,
    start: Option<i32>,
    end: Option<i32>,
) -> (u32, u32) {
    let len = i64::from(len);
    let (start, end) = (start.map_or(0, i64::from), end.map_or(len, i64::from));
    let (from, to) = match form {
        SubstringForm::Slice => {
            let relative = |n: i64| if n < 0 { (len + n).max(0) } else { n.min(len) };
            let (from, to) = (relative(start), relative(end));
            (from, to.max(from))
        }
        SubstringForm::Substring => {
            let (a, b) = (start.clamp(0, len), end.clamp(0, len));
            (a.min(b), a.max(b))
        }
    };
    (from as u32, to as u32)
}

fn substring(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    bits: [u64; 3],
    form: SubstringForm,
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(vm) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let values = bits.map(Value::from_abi_bits);
    let bound = |value: Value| -> Option<Option<i32>> {
        if value.is_undefined() {
            Some(None)
        } else {
            value.as_i32().map(Some)
        }
    };
    let (Some(start), Some(end)) = (bound(values[1]), bound(values[2])) else {
        return NativeResultPair::miss();
    };
    let Some(string) = values[0].as_string(&vm.gc_heap) else {
        return NativeResultPair::miss();
    };
    let (from, to) = substring_range(form, string.len(), start, end);
    // SAFETY: exact current typed call packet and immutable safepoint remain
    // published until the slice's allocation ends.
    let Ok(roots) = (unsafe { alloc_value_stub_call_roots(ctx, safepoint, values) }) else {
        return NativeResultPair::miss();
    };
    vm.with_call_roots(&roots, |vm| {
        match string.slice(from, to - from, &mut vm.gc_heap) {
            Ok(slice) => NativeResultPair::success(Value::string(slice)),
            Err(_) => NativeResultPair::out_of_memory(),
        }
    })
}

/// Placement of one concatenation at the site `value` names.
fn site_placement(heap: &otter_gc::GcHeap, value: Value) -> Option<otter_gc::SitePlacement> {
    use otter_gc::pretenuring::PretenureDecision;
    if value.is_undefined() || value.as_i32() == Some(0) {
        return Some(otter_gc::SitePlacement::Young(0));
    }
    let site = u16::try_from(value.as_i32()?).ok()?;
    let sites = heap.allocation_sites();
    if !sites.contains(site) {
        return None;
    }
    Some(match sites.decision(site) {
        PretenureDecision::Tenure => otter_gc::SitePlacement::Old,
        PretenureDecision::DontTenure => otter_gc::SitePlacement::Young(0),
        PretenureDecision::Undecided | PretenureDecision::MaybeTenure => {
            otter_gc::SitePlacement::Young(site)
        }
    })
}
fn concat(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    bits: [u64; 3],
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(vm) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let values = bits.map(Value::from_abi_bits);
    let private = values[2].as_i32().filter(|site| *site < 0);
    let site = private.map_or(values[2], |site| Value::number_i32(!site));
    let Some(placement) = site_placement(&vm.gc_heap, site) else {
        return NativeResultPair::miss();
    };
    let admitted = |value: Value| value.is_number() || value.as_string(&vm.gc_heap).is_some();
    if !admitted(values[0])
        || !admitted(values[1])
        || (values[0].is_number() && values[1].is_number())
    {
        return NativeResultPair::miss();
    }
    // SAFETY: exact current typed call packet and immutable safepoint remain
    // published until all scoped conversions and final cell initialization end.
    let Ok(roots) = (unsafe { alloc_value_stub_call_roots(ctx, safepoint, values) }) else {
        return NativeResultPair::miss();
    };
    vm.with_call_roots(&roots, |vm| {
        let result = if let Some(fast) =
            vm.try_concat_string_int32(roots.value(0), roots.value(1), placement)
        {
            match fast {
                Ok(value) => NativeResultPair::success(value),
                Err(_) => NativeResultPair::out_of_memory(),
            }
        } else {
            vm.with_handle_scope(|vm, scope| {
                let lhs = vm.scoped_value(scope, roots.value(0));
                let rhs = vm.scoped_value(scope, roots.value(1));
                let left = vm.escape_scoped(lhs);
                let left = match left.as_string(&vm.gc_heap) {
                    Some(string) => Ok(string),
                    None => vm.js_string_for_concat(left, placement),
                };
                let left = match left {
                    Ok(string) => vm.scoped_value(scope, Value::string(string)),
                    Err(crate::VmError::OutOfMemory { .. }) => {
                        return NativeResultPair::out_of_memory();
                    }
                    Err(_) => return NativeResultPair::miss(),
                };
                let right = vm.escape_scoped(rhs);
                let right = match right.as_string(&vm.gc_heap) {
                    Some(string) => Ok(string),
                    None => vm.js_string_for_concat(right, placement),
                };
                let right = match right {
                    Ok(string) => vm.scoped_value(scope, Value::string(string)),
                    Err(crate::VmError::OutOfMemory { .. }) => {
                        return NativeResultPair::out_of_memory();
                    }
                    Err(_) => return NativeResultPair::miss(),
                };
                let left = vm
                    .escape_scoped(left)
                    .as_string(&vm.gc_heap)
                    .expect("scoped converted string");
                let right = vm
                    .escape_scoped(right)
                    .as_string(&vm.gc_heap)
                    .expect("scoped converted string");
                match crate::JsString::concat_at(left, right, &mut vm.gc_heap, placement) {
                    Ok(value) => NativeResultPair::success(Value::string(value)),
                    Err(crate::string::StringConcatError::StringTooLong { .. }) => {
                        NativeResultPair::miss()
                    }
                    Err(crate::string::StringConcatError::OutOfMemory(_)) => {
                        NativeResultPair::out_of_memory()
                    }
                }
            })
        };
        if private.is_none()
            && result.validate(NativeResultDomain::Probe) == Some(NativeResultStatus::Success)
            && let Some(data) = crate::isolate_names::IsolateNames::get(&vm.gc_heap)
        {
            data.concat_cache.insert(
                &vm.gc_heap,
                roots.value(0),
                roots.value(1),
                result.payload_value(),
            );
        }
        result
    })
}

/// Return exact primitive ordering without managed allocation or user coercion.
#[must_use]
pub(crate) extern "C" fn primitive_string_order(
    heap: *const otter_gc::GcHeap,
    lhs: u64,
    rhs: u64,
) -> NativeResultPair {
    // SAFETY: the classified leaf ABI provides the current heap for this
    // synchronous immutable call. A null diagnostic fixture safely misses.
    let Some(heap) = (unsafe { heap.as_ref() }) else {
        return NativeResultPair::miss();
    };
    let lhs = Value::from_abi_bits(lhs);
    let rhs = Value::from_abi_bits(rhs);
    let order = if let (Some(a), Some(b)) = (lhs.as_string(heap), rhs.as_string(heap)) {
        Some(a.compare_lex(b, heap))
    } else {
        let numeric = |value: Value| {
            value.as_number().map(|number| number.as_f64()).or_else(|| {
                value.as_string(heap).map(|string| {
                    crate::number::parse::to_number_from_js_string(string, heap).as_f64()
                })
            })
        };
        let (Some(a), Some(b)) = (numeric(lhs), numeric(rhs)) else {
            return NativeResultPair::miss();
        };
        a.partial_cmp(&b)
    };
    let word = match order {
        Some(std::cmp::Ordering::Less) => -1,
        Some(std::cmp::Ordering::Equal) => 0,
        Some(std::cmp::Ordering::Greater) => 1,
        None => 2,
    };
    NativeResultPair::success(Value::number_i32(word))
}

#[cfg(test)]
mod tests;
