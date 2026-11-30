//! Dense splice admission and committed discarded-result calls.
//!
//! # Contents
//! - Shared ordinary dense/default-species admission for both splice paths.
//! - Numeric-bound splice mutation without collecting removed elements.
//! - One canonical native fallback for every refused receiver or argument.
//!
//! # Invariants
//! - Generated callers prove the original splice callable before entry.
//! - The dense plan roots the array and insertions before growing its slab.
//! - Refusal precedes mutation, coercions and species access; fallback runs once.
//! - The discarded-result path retains all dense/species/prototype guards.
//! - Native-call accounting and error disposition match ordinary native calls.
//!
//! # See also
//! - `crate::array::DenseSplice` owns the bounds, storage and barriers.
//! - `crate::runtime_activation::RuntimeCall::array_splice_discard` owns source validation.

use crate::{
    ActivationStack, CommittedValueError, ExecutionContext, Interpreter, Value, ValueWindow,
    VmError,
};

/// Live default-realm `ArraySpeciesCreate` cache read by generated splices.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ArraySpeciesState {
    Unknown,
    Default,
    Custom,
}

impl Interpreter {
    /// Attempt the non-reentrant dense call before binding a RuntimeCall.
    /// Refusal performs no GC, JavaScript effect or native-call charge.
    pub(crate) fn try_array_splice_discard(
        &mut self,
        values: &mut [Value],
    ) -> Option<Result<Value, CommittedValueError>> {
        let (receiver, arguments) = values.split_first_mut()?;
        let array = receiver.as_array()?;
        let bounds = DiscardBounds::from_arguments(arguments)?;
        let prefix = arguments.len().min(2);
        let items = &mut arguments[prefix..];
        let plan = self.dense_splice_plan(array, items.len(), |len| Some(bounds.at_length(len)))?;
        if let Err(error) = self.record_runtime_native_call() {
            return Some(Err(CommittedValueError::Fatal(error)));
        }
        Some(
            plan.commit(&mut self.gc_heap, items, None, &mut |_| {})
                .map(|_| Value::undefined())
                .map_err(|error| CommittedValueError::JavaScript(VmError::from(error))),
        )
    }

    /// Keep the prototype and species proof shared with ordinary splice.
    pub(super) fn dense_splice_plan(
        &self,
        array: crate::array::JsArray,
        insert: usize,
        bounds: impl FnOnce(usize) -> Option<(usize, usize)>,
    ) -> Option<crate::array::DenseSplice> {
        if self.active_realm_id != 0
            || self.array_index_accessor_protector
            || !self.array_species_is_default()
        {
            return None;
        }
        crate::array::DenseSplice::prepare(array, &self.gc_heap, insert, bounds)
    }

    /// Finish a splice whose dense proof failed at the generated entry.
    pub(crate) fn array_splice_discard(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        args: &[Value],
    ) -> Result<Value, CommittedValueError> {
        self.record_runtime_native_call()
            .map_err(CommittedValueError::Fatal)?;
        crate::call_ops::invoke_frame_native_call(
            self,
            stack,
            crate::runtime_cx::NativeContext::Exact(Some(context)),
            crate::native_function::NativeCallTarget::Static(super::native_splice),
            receiver,
            ValueWindow::from(args),
        )
        .map(|_| Value::undefined())
        .map_err(|error| {
            crate::error_ops::native_error_to_committed_with_stack(
                self,
                stack,
                Some(context),
                error,
            )
        })
    }
}

/// Coercion-free splice bounds, with signed infinities saturated past the
/// largest possible Array length. Absent delete count means the whole tail.
struct DiscardBounds {
    start: i64,
    delete: usize,
}

impl DiscardBounds {
    fn from_arguments(arguments: &[Value]) -> Option<Self> {
        let bound = |value: Value| {
            if let Some(integer) = value.as_i32() {
                Some(i64::from(integer))
            } else if value.is_undefined() {
                Some(0)
            } else {
                // A saturating cast maps NaN to zero and implements truncation.
                value.as_f64().map(|number| number as i64)
            }
        };
        match arguments {
            [] => Some(Self {
                start: 0,
                delete: 0,
            }),
            [start] => Some(Self {
                start: bound(*start)?,
                delete: usize::MAX,
            }),
            [start, count, ..] => Some(Self {
                start: bound(*start)?,
                delete: usize::try_from(bound(*count)?.max(0)).unwrap_or(usize::MAX),
            }),
        }
    }

    fn at_length(&self, len: usize) -> (usize, usize) {
        let start = if self.start < 0 {
            (len as i64 + self.start).max(0) as usize
        } else {
            self.start.min(len as i64) as usize
        };
        (start, self.delete.min(len - start))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smallvec::SmallVec;

    #[test]
    fn dense_discard_reuses_storage_without_allocating_a_removed_result() {
        let mut vm = Interpreter::new().expect("splice bootstrap");
        vm.with_handle_scope(|vm, scope| {
            let removed = vm.scoped_object_bare(scope).expect("removed object");
            let inserted = vm.scoped_object_bare(scope).expect("inserted object");
            let source = vm
                .scoped_array_from(scope, &[removed, removed])
                .expect("source");
            let arguments = [
                vm.scoped_value(scope, Value::number_i32(0)),
                vm.scoped_value(scope, Value::number_i32(1)),
                inserted,
            ];
            let allocations = |vm: &mut Interpreter| -> u64 {
                vm.gc_heap
                    .gc_stats()
                    .by_type
                    .iter()
                    .map(|row| row.alloc_count_total)
                    .sum()
            };
            let before = allocations(vm);
            let mut values = [source]
                .into_iter()
                .chain(arguments)
                .map(|value| vm.escape_scoped(value))
                .collect::<SmallVec<[Value; 8]>>();
            vm.try_array_splice_discard(&mut values)
                .expect("ordinary dense splice")
                .expect("equal-size replacement");
            assert_eq!(
                allocations(vm),
                before,
                "discard must not allocate a result array"
            );
            let array = vm.escape_scoped(source).as_array().unwrap();
            assert_eq!(crate::array::len(array, &vm.gc_heap), 2);
            assert_eq!(
                crate::array::get(array, &vm.gc_heap, 0),
                vm.escape_scoped(inserted)
            );
            assert_eq!(
                crate::array::get(array, &vm.gc_heap, 1),
                vm.escape_scoped(removed)
            );
        });
    }

    #[test]
    fn bounds_requiring_coercion_refuse_before_mutation() {
        let mut vm = Interpreter::new().expect("splice bootstrap");
        vm.with_handle_scope(|vm, scope| {
            let child = vm.scoped_object_bare(scope).expect("source child");
            let source = vm.scoped_array_from(scope, &[child]).expect("source");
            let start = vm.scoped_object_bare(scope).expect("coercible start");
            let count = vm.scoped_value(scope, Value::number_i32(1));
            let mut values = [source, start, count].map(|value| vm.escape_scoped(value));
            assert!(vm.try_array_splice_discard(&mut values).is_none());
            let array = vm.escape_scoped(source).as_array().unwrap();
            assert_eq!(crate::array::len(array, &vm.gc_heap), 1);
            assert_eq!(
                crate::array::get(array, &vm.gc_heap, 0),
                vm.escape_scoped(child)
            );
        });
    }
}
