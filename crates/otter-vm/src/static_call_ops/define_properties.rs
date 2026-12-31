//! Scoped Object descriptor batches over live own-property keys.
//!
//! # Contents
//! - Own-key collection for Object and primitive descriptor sources.
//! - Descriptor preparation followed by the separate definition phase.
//!
//! # Invariants
//! - Every key and descriptor payload remains in the canonical handle arena
//!   through coercion, getters, Proxy traps, and later definitions.
//! - Only present own enumerable properties contribute descriptors, including
//!   Symbols; inherited properties and Array holes never contribute.
//! - All source reads and descriptor conversions finish before target writes.
//!
//! # See also
//! - [super]: Object.create and Object.defineProperties dispatch.
//! - [crate::object_internal_ops]: canonical own-key and descriptor semantics.

use super::property_key_label;
use crate::native_abi::CommittedValueError;
use crate::{
    ActivationStack, ExecutionContext, Interpreter, Value, object_internal_ops::ScopedDescriptor,
};

impl Interpreter {
    /// ObjectDefineProperties reads the whole batch before any target mutation.
    pub(super) fn define_properties_from_source(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Value,
        source_value: Value,
    ) -> Result<Value, CommittedValueError> {
        if source_value.is_nullish() {
            return Err(CommittedValueError::JavaScript(
                self.err_type("Cannot convert null or undefined to object".into()),
            ));
        }
        self.with_handle_scope(|vm, scope| {
            let target = vm.scoped_value(scope, target);
            let source = if source_value.is_string() {
                vm.box_primitive(source_value)
                    .map_err(CommittedValueError::JavaScript)?
            } else {
                source_value
            };
            let source = vm.scoped_value(scope, source);
            let mut prepared = Vec::new();
            vm.visit_own_descriptors(
                scope,
                context,
                stack,
                source,
                |_, _| true,
                |vm, stack, key_handle, key, own| {
                    if !own.enumerable() {
                        return Ok(());
                    }
                    let descriptor_value = vm.get_scoped(stack, Some(context), source, &key)?;
                    let descriptor = vm.evaluate_to_property_descriptor(
                        stack,
                        Some(context),
                        &descriptor_value,
                    )?;
                    prepared.push((
                        key,
                        key_handle,
                        ScopedDescriptor::new(vm, scope, descriptor),
                    ));
                    Ok(())
                },
            )?;
            for (key, handle, descriptor) in prepared {
                let live_key = vm.property_key_after_call(&key, handle)?;
                if !vm.define_own_property_value(
                    stack,
                    context,
                    &vm.escape_scoped(target),
                    &live_key,
                    descriptor.current(vm),
                )? {
                    let key = vm.property_key_after_call(&key, handle)?;
                    return Err(CommittedValueError::JavaScript(
                        vm.err_type(
                            format!(
                                "Cannot define property '{}'",
                                property_key_label(&key, vm.gc_heap())
                            )
                            .into(),
                        ),
                    ));
                }
            }
            Ok(vm.escape_scoped(target))
        })
    }
}
