//! Folded construction of the array a RegExp match returns.
//!
//! # Contents
//! - [`exec_result`] shares matching and result placement across native and generated callers.
//! - [`carve_match_result`] — the match array, its substrings and its
//!   `index` / `input` / `groups` record, carved from an allocation buffer
//!   that already holds them: the leaf `exec` entry's builder.
//! - [`build_match_result_folded`] — the same cells from one reservation
//!   the subject and receiver are rooted across.
//!
//! # Invariants
//! - One reservation admits every cell of the result. No allocation after it
//!   can collect, so the raw handles the construction holds stay valid. When
//!   the current buffer cannot hold them, the subject and the receiver are
//!   rooted across the reservation, which may collect even when it declines:
//!   the caller's copies are updated in place.
//! - The record's hidden class is resolved once per isolate and kept: shapes
//!   never move and the layout cache roots this one. Its field summaries are
//!   generalized, so the record is written without observing its values.
//!   Cold preparation roots both operands. The leaf reads only a prepared
//!   shape, since it has no collecting frame.
//! - The cells are the ones the scoped builder
//!   ([`crate::regexp_prototype::build_match_result_native`]) makes: a
//!   string per participating group (reusing the input for a whole-subject
//!   capture), `undefined` for the others, a dense
//!   tagged array of them, and an object of the record layout's shape,
//!   field types seeded, attached as the array's expando.
//! - The grouped allocator initializes a short capture list directly and
//!   publishes longer lists in bounded, barriered batches.
//! - A declined reservation (collector stress, bootstrap tenuring)
//!   and a pattern with named groups leave the result to the scoped builder.
//!   `hasIndices` is the caller's to route there.
//!
//! # See also
//! - [`crate::regexp_fast::exec_direct`] and [`crate::regexp_fast::exec_leaf`]
//!   produce the match this builds.
//! - [`otter_gc::GcHeap::ensure_machine_allocation_with_roots`] makes the
//!   reservation generated allocation groups also use.

#![forbid(unsafe_code)]

use crate::regexp::engine::{MatchGroups, MatchOffsets};
use crate::string::gc_body::{SubstringCell, SubstringSource};
use crate::{Interpreter, Value, VmError};

/// A completed call or committed captures requiring the general array builder.
pub(crate) enum ExecResult {
    Value(Value),
    Record(crate::regexp::engine::MatchRecord, bool),
}

/// Match once, publish the RegExp state, then place the result. A caller
/// falls back to the full operation only when admission declined before
/// matching. A declined placement carries the captures already found.
pub(crate) fn exec_result(
    vm: &mut Interpreter,
    receiver: &mut Value,
    input: &mut Value,
    test: bool,
) -> Option<Result<ExecResult, VmError>> {
    let direct = crate::regexp_fast::exec_direct(vm, *receiver, *input, test)?;
    Some(direct.and_then(|direct| {
        let offsets = match direct {
            crate::regexp_fast::DirectExec::Done(value) => return Ok(ExecResult::Value(value)),
            crate::regexp_fast::DirectExec::Matched(offsets) => offsets,
        };
        let regexp = receiver.as_regexp().expect("direct RegExp receiver");
        let indices = regexp.flags(&vm.gc_heap).has_indices;
        let placed = if indices {
            Ok(None)
        } else {
            build_match_result_folded(vm, receiver, input, &offsets)
        };
        let result = placed.map(|value| match value {
            Some(value) => ExecResult::Value(value),
            None => {
                let regexp = receiver.as_regexp().expect("rooted RegExp receiver");
                ExecResult::Record(regexp.match_record(&vm.gc_heap, &offsets), indices)
            }
        });
        vm.recycle_match_offsets(offsets);
        result
    }))
}

/// Common results keep their entire plan on the stack. Large capture lists
/// recompute the excess entries during placement within the same reservation.
const PLANNED_GROUPS: usize = 16;

struct MatchResultPlan {
    bytes: usize,
    cells: [Option<SubstringCell>; PLANNED_GROUPS],
}

impl MatchResultPlan {
    /// Resolve capture cells from a contiguous source. The plan can hold
    /// moving handles and is used only while no collection has occurred.
    fn new(
        heap: &otter_gc::GcHeap,
        source: &SubstringSource,
        shape: crate::object::ShapeHandle,
        input: Value,
        matched: impl MatchGroups,
    ) -> Self {
        let groups = matched.groups();
        let subject = input.as_string_gc().expect("match subject is a string");
        let mut bytes = crate::array::tagged_array_cell_bytes(groups)
            + crate::object::object_cell_bytes(crate::object::shape_body::inline_capacity_of(
                shape,
            ));
        let mut cells = [None; PLANNED_GROUPS];
        for index in 0..groups {
            if let Some(range) = matched.group(index) {
                let (cell, cell_bytes) = source.plan(heap, subject, range);
                bytes += cell_bytes;
                if let Some(slot) = cells.get_mut(index) {
                    *slot = Some(cell);
                }
            }
        }
        Self { bytes, cells }
    }

    fn place(
        self,
        heap: &mut otter_gc::GcHeap,
        source: &SubstringSource,
        shape: crate::object::ShapeHandle,
        input: Value,
        matched: impl MatchGroups,
    ) -> Option<Value> {
        let mut carve = heap.carve(self.bytes)?;
        let groups = matched.groups();
        let record = [
            Value::number_f64(matched.range().start as f64),
            input,
            Value::undefined(),
        ];
        let bag = crate::object::place_inline_object(
            &mut carve,
            crate::object::empty_object_body(shape),
            &record,
            false,
        );
        let array = crate::array::place_tagged_array::<PLANNED_GROUPS>(
            carve,
            groups,
            bag,
            |carve, index| {
                let cell = self.cells.get(index).copied().unwrap_or_else(|| {
                    matched.group(index).map(|range| {
                        let subject = input.as_string_gc().expect("match subject is a string");
                        source.plan(carve.heap(), subject, range).0
                    })
                });
                match cell {
                    Some(cell) => Value::string_gc(source.place(carve, cell)),
                    None => Value::undefined(),
                }
            },
        );
        Some(Value::array(array))
    }
}

/// The array `exec` returns for `matched` in the contiguous `input`, carved
/// from the allocation buffer in one group when it holds every cell. No
/// handle moves. The caller rules out named groups and `hasIndices`.
pub(crate) fn carve_match_result(
    heap: &mut otter_gc::GcHeap,
    source: &SubstringSource,
    shape: crate::object::ShapeHandle,
    input: Value,
    matched: impl MatchGroups,
) -> Option<Value> {
    MatchResultPlan::new(heap, source, shape, input, matched)
        .place(heap, source, shape, input, matched)
}

/// The array `exec` of `receiver` returns for `matched` in `input`, or
/// `None` when the scoped builder must make it. Both values are updated in
/// place if a collection moved them.
///
/// # Errors
/// Reports the reservation's out-of-memory, or a failure to build the record
/// layout.
pub(crate) fn build_match_result_folded(
    interp: &mut Interpreter,
    receiver: &mut Value,
    input: &mut Value,
    matched: &MatchOffsets,
) -> Result<Option<Value>, VmError> {
    if receiver
        .as_regexp()
        .is_none_or(|regexp| regexp.has_named_groups(&interp.gc_heap))
    {
        return Ok(None);
    }
    let shape = if let Some(shape) = interp.cached_regexp_match_shape() {
        shape
    } else {
        // Only a cold layout lookup can allocate. Refresh both caller slots
        // before propagating a failed lookup or reservation.
        let result = interp.with_handle_scope(|vm, scope| {
            let rx = vm.scoped_value(scope, *receiver);
            let subject = vm.scoped_value(scope, *input);
            let result = vm.regexp_match_shape();
            *receiver = vm.escape_scoped(rx);
            *input = vm.escape_scoped(subject);
            result
        });
        let Some(shape) = result? else {
            return Ok(None);
        };
        shape
    };
    let text = input
        .as_string(&interp.gc_heap)
        .ok_or(VmError::TypeMismatch)?
        .handle();
    let Some(source) = crate::string::gc_body::SubstringSource::of(&interp.gc_heap, text) else {
        return Ok(None);
    };
    let plan = MatchResultPlan::new(&interp.gc_heap, &source, shape, *input, matched);
    // A reservation may collect, which moves the subject and receiver.
    // The source is resolved again over the moved subject after that path.
    if interp.gc_heap.machine_allocation_ready(plan.bytes) {
        return Ok(plan.place(&mut interp.gc_heap, &source, shape, *input, matched));
    }
    if !interp
        .gc_heap
        .ensure_machine_allocation_with_roots(plan.bytes, &mut |visitor| {
            receiver.trace_body(visitor);
            input.trace_body(visitor);
        })?
    {
        return Ok(None);
    }
    let text = input
        .as_string(&interp.gc_heap)
        .ok_or(VmError::TypeMismatch)?
        .handle();
    let Some(source) = crate::string::gc_body::SubstringSource::of(&interp.gc_heap, text) else {
        return Ok(None);
    };
    Ok(carve_match_result(
        &mut interp.gc_heap,
        &source,
        shape,
        *input,
        matched,
    ))
}

impl Interpreter {
    /// The fixed match layout when already prepared, without any allocation.
    pub(crate) fn cached_regexp_match_shape(&self) -> Option<crate::object::ShapeHandle> {
        (!self.regexp_match_shape.is_null()).then_some(self.regexp_match_shape)
    }

    /// The hidden class of match records, resolved once from the fixed
    /// layout, whose field summaries are generalized; `None` when the
    /// layout names no live class.
    pub(crate) fn regexp_match_shape(
        &mut self,
    ) -> Result<Option<crate::object::ShapeHandle>, VmError> {
        if let Some(shape) = self.cached_regexp_match_shape() {
            return Ok(Some(shape));
        }
        let kind = crate::object_layout_cache::RegExpRecordLayout::Match;
        let layout = match self.cached_roots().object_layout_cache.regexp(kind) {
            Some(layout) => layout,
            None => self.regexp_record_layout(kind)?,
        };
        let shape = self
            .shape_runtime
            .handle_for_id(&self.gc_heap, layout.shape_id());
        if let Some(shape) = shape {
            self.regexp_match_shape = shape;
        }
        Ok(shape)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object;
    use crate::object_layout_cache::RegExpRecordLayout;

    fn folded(vm: &mut Interpreter, receiver: &mut Value, input: &mut Value) -> Value {
        let Some(Ok(crate::regexp_fast::DirectExec::Matched(offsets))) =
            crate::regexp_fast::exec_direct(vm, *receiver, *input, false)
        else {
            panic!("plain matching RegExp");
        };
        let result = build_match_result_folded(vm, receiver, input, &offsets);
        vm.recycle_match_offsets(offsets);
        result
            .expect("record representation preparation")
            .expect("prepared record retains folded allocation")
    }

    #[test]
    fn regexp_result_traces_captures_across_batch_boundaries() {
        use crate::array;
        use crate::regexp::engine::NO_OFFSET;

        let mut vm = Interpreter::new().unwrap();
        vm.gc_heap.set_gc_stress(0, false);
        vm.with_handle_scope(|vm, scope| {
            let regexp =
                crate::regexp::JsRegExp::compile_cached(&mut vm.gc_heap, &[u16::from(b'a')], "")
                    .unwrap();
            let root = vm.scoped_value(scope, Value::regexp(regexp));
            let text = crate::string::JsString::from_str("abcd", &mut vm.gc_heap).unwrap();
            let mut input = Value::string(text);
            let mut receiver = vm.escape_scoped(root);
            let mut offsets = vec![0, 4];
            for _ in 0..=PLANNED_GROUPS {
                offsets.extend([1, 3, NO_OFFSET, NO_OFFSET]);
            }
            let captures = MatchOffsets(offsets);
            let result = build_match_result_folded(vm, &mut receiver, &mut input, &captures)
                .unwrap()
                .expect("folded match");
            let result = vm.scoped_value(scope, result);
            vm.force_gc().unwrap();
            let array = vm.escape_scoped(result).as_array().unwrap();
            assert_eq!(array::len(array, &vm.gc_heap), captures.groups());
            for i in 1..captures.groups() {
                assert!(array::has_own_element(array, &vm.gc_heap, i));
                let value = array::get(array, &vm.gc_heap, i);
                if i % 2 == 1 {
                    assert!(
                        value
                            .as_string(&vm.gc_heap)
                            .unwrap()
                            .eq_str("bc", &vm.gc_heap)
                    );
                } else {
                    assert!(value.is_undefined());
                }
            }
        });
    }

    #[test]
    fn regexp_result_keeps_one_layout_across_numeric_and_nonnumber_history() {
        let mut vm = Interpreter::new().expect("fixture interpreter");
        vm.gc_heap.set_gc_stress(0, false);
        vm.with_handle_scope(|vm, scope| {
            let regexp =
                crate::regexp::JsRegExp::compile_cached(&mut vm.gc_heap, &[u16::from(b'a')], "")
                    .expect("plain pattern");
            let receiver_root = vm.scoped_value(scope, Value::regexp(regexp));
            let text = crate::string::JsString::from_str("a", &mut vm.gc_heap).expect("subject");
            let input_root = vm.scoped_value(scope, Value::string(text));
            let mut receiver = vm.escape_scoped(receiver_root);
            let mut input = vm.escape_scoped(input_root);
            // No scoped result builder has observed the fixed layout yet:
            // its first String input must prepare the ordinary cold birth.
            let first = folded(vm, &mut receiver, &mut input);
            let first_root = vm.scoped_value(scope, first);
            let logical = vm.regexp_record_layout(RegExpRecordLayout::Match).unwrap();
            let first_bag =
                crate::array::expando_object(first.as_array().unwrap(), &vm.gc_heap).unwrap();
            assert_eq!(
                object::get_own(first_bag, &vm.gc_heap, "input"),
                Some(input)
            );
            assert_eq!(
                object::get_own(first_bag, &vm.gc_heap, "groups"),
                Some(Value::UNDEFINED)
            );
            assert!(
                vm.ordinary_set_data_property(first_bag, "index", Value::number_f64(1.5))
                    .expect("user assignment promotes the actual record field")
            );
            receiver = vm.escape_scoped(receiver_root);
            input = vm.escape_scoped(input_root);
            let second = folded(vm, &mut receiver, &mut input);
            assert_eq!(
                vm.regexp_record_layout(RegExpRecordLayout::Match).unwrap(),
                logical
            );
            let second_bag =
                crate::array::expando_object(second.as_array().unwrap(), &vm.gc_heap).unwrap();
            assert_eq!(
                vm.cached_roots()
                    .object_layout_cache
                    .regexp(RegExpRecordLayout::Match)
                    .unwrap()
                    .shape_id(),
                object::shape_id(second_bag, &vm.gc_heap),
                "the existing private slot retains the one geometric layout"
            );
            assert_eq!(
                object::get_own(second_bag, &vm.gc_heap, "index"),
                Some(Value::number_i32(0)),
                "the next integral index is independent of prior field values"
            );
            assert_eq!(
                object::get_own(second_bag, &vm.gc_heap, "input"),
                Some(input)
            );
            let first = vm.escape_scoped(first_root).as_array().unwrap();
            let first_bag = crate::array::expando_object(first, &vm.gc_heap).unwrap();
            assert_eq!(
                object::get_own(first_bag, &vm.gc_heap, "index"),
                Some(Value::number_f64(1.5)),
                "a new result does not rewrite the previous match"
            );
            assert!(
                vm.ordinary_set_data_property(first_bag, "index", Value::null())
                    .expect("non-number assignment keeps the same geometry")
            );
            receiver = vm.escape_scoped(receiver_root);
            input = vm.escape_scoped(input_root);
            let third = folded(vm, &mut receiver, &mut input);
            let third_bag =
                crate::array::expando_object(third.as_array().unwrap(), &vm.gc_heap).unwrap();
            assert_eq!(
                vm.regexp_record_layout(RegExpRecordLayout::Match).unwrap(),
                logical,
                "layout tokens are independent of stored value history"
            );
            assert_eq!(
                vm.cached_roots()
                    .object_layout_cache
                    .regexp(RegExpRecordLayout::Match)
                    .unwrap()
                    .shape_id(),
                object::shape_id(third_bag, &vm.gc_heap)
            );
        });
    }
}
