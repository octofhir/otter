//! Synchronous iteration with a bounded handle range for each item.
//!
//! # Contents
//! - [NativeScope::try_for_each] drives the JS iterator protocol.
//! - The single scoped preservation extent for the incoming completion.
//! - Exact completed terminal failure from cleanup.
//!
//! # Invariants
//! - The iterator and incoming thrown value remain collector-traced handles.
//! - A catchable cleanup throw is suppressed only to preserve the incoming
//!   completion, including its owned detail and source-frame provenance.
//! - A completed terminal failure during cleanup leaves with its actual
//!   cause; no original error is restored over that new failure.
//!
//! # See also
//! - `crate::bootstrap_collections` for grouping and collection constructors.
//! - `crate::native_function::vm_to_native_error` owns projection.

use crate::{ExecutionContext, Local, NativeError, NativeScope};

impl<'rt> NativeScope<'_, 'rt> {
    /// Consume a JavaScript iterable one item at a time in the current turn.
    /// The callback can allocate and call JS. Each item and all temporary
    /// handles created in its scope expire before requesting the next item.
    /// Capture a parent handle to accumulate results across iterations.
    ///
    /// A catchable callback error closes the iterator with the original
    /// exception rooted. A failed iterator step propagates directly.
    pub fn try_for_each(
        &mut self,
        iterable: Local<'_>,
        name: &'static str,
        mut visit: impl for<'item> FnMut(
            &mut NativeScope<'item, 'rt>,
            Local<'item>,
            u64,
        ) -> Result<(), NativeError>,
    ) -> Result<(), NativeError> {
        let context =
            self.context()
                .execution_context()
                .cloned()
                .ok_or_else(|| NativeError::TypeError {
                    name,
                    reason: "no active execution context".into(),
                })?;
        self.scope(|mut outer| {
            let source = outer.raw(iterable);
            let (iterator, next) = outer.with_turn_parts(|vm, stack| {
                vm.get_iterator_sync(stack, &context, &source)
                    .map_err(|error| error.into_native(vm, name))
            })?;
            let iterator = outer.value(iterator);
            let next = outer.value(next);
            let mut index = 0_u64;
            loop {
                let receiver = outer.raw(iterator);
                let method = outer.raw(next);
                let item = outer.with_turn_parts(|vm, stack| {
                    vm.iterator_step_sync(stack, &context, &receiver, &method)
                        .map_err(|error| error.into_native(vm, name))
                })?;
                let Some(item) = item else { return Ok(()) };
                let result = outer.scope(|mut step| {
                    let item = step.value(item);
                    visit(&mut step, item, index)
                });
                if let Err(error) = result {
                    if !error.is_fatal() {
                        preserving_completion(&mut outer, Some(&context), iterator, name)?;
                    }
                    return Err(error);
                }
                index += 1;
            }
        })
    }
}

fn preserving_completion<'s>(
    scope: &mut NativeScope<'s, '_>,
    context: Option<&ExecutionContext>,
    iterator: Local<'s>,
    name: &'static str,
) -> Result<(), NativeError> {
    let iterator = scope.raw(iterator);
    scope.with_turn_parts(|interp, stack| {
        interp
            .iterator_close_discarding_completion(stack, context, &iterator)
            .map_err(|error| error.into_native(interp, name))
    })
}

#[cfg(test)]
mod tests;
