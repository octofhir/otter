//! Scalar reads of an activation's implicit arguments object.
//!
//! # Contents
//! - [ActiveFrameRef] supplies the original actuals and live parameter cells.
//! - Interpreter and native entry points share argument-window reads.
//! - An observable property access materializes one stable object identity.
//!
//! # Invariants
//! - Only a compiler-proven non-escaping binding may use these operations.
//! - In-range actuals are own properties. A mapped index reads the live
//!   parameter slot, including writes through a captured binding.
//! - No formal supplies a value for a missing actual.
//! - Non-index keys and out-of-range accesses use ordinary property semantics.
//! - Once exposed to a getter, every later access uses the same live object.
//! - Keys are rooted before materialization can trigger moving collection.
//!
//! # See also
//! - `jit_spread_call_ops` owns canonical arguments materialization.
//! - `otter-compiler/src/arguments_elision.rs` proves the identity cannot escape.

#![forbid(unsafe_code)]

use crate::native_abi::CommittedValueError;
use crate::{
    ActivationStack, ActiveFrameMut, ActiveFrameRef, ExecutionContext, Interpreter, Value, VmError,
};
#[inline]
pub(crate) fn length_value(count: u32) -> Value {
    Value::number(crate::NumberValue::from_f64(f64::from(count)))
}

impl Interpreter {
    #[inline]
    pub(crate) fn unmaterialized_argument_read(
        &self,
        frame: ActiveFrameRef<'_>,
        key: Option<Value>,
        mapped: Option<&crate::CodeBlock>,
    ) -> Result<Option<Value>, VmError> {
        let Some(count) = self.elided_forward_argument_count(&frame) else {
            return Ok(None);
        };
        let Some(key) = key else {
            return Ok(Some(length_value(count)));
        };
        let Some(index) = key.as_i32().and_then(|index| usize::try_from(index).ok()) else {
            return Ok(None);
        };
        if index >= count as usize {
            return Ok(None);
        }
        if let Some(storage) = mapped.and_then(|function| function.scalar_argument_binding(index)) {
            return self
                .live_argument_binding(storage, |reg| frame.read(reg))
                .map(Some);
        }
        frame.incoming_argument(index).map(Some)
    }

    /// Re-read the key after creating or finding the unique arguments object.
    /// Both physical frame layouts use the same scope and property semantics.
    fn read_materialized_arguments(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        key: Option<Value>,
        materialize: impl FnOnce(&mut Self, &mut ActivationStack) -> Result<Value, VmError>,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let key = key.map(|value| vm.scoped_value(scope, value));
            let object = materialize(vm, stack).map_err(CommittedValueError::JavaScript)?;
            match key {
                None => vm.get_property(stack, context, object, "length"),
                Some(key) => vm.load_element_values(stack, context, object, vm.escape_scoped(key)),
            }
        })
    }

    pub(crate) fn read_materialized_frame_arguments(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        index: usize,
        key: Option<Value>,
    ) -> Result<Value, CommittedValueError> {
        self.read_materialized_arguments(context, stack, key, |vm, stack| {
            vm.materialize_frame_arguments_object(context, stack, index)
        })
    }

    pub(crate) fn jit_read_arguments(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame: &mut ActiveFrameMut<'_>,
        key: Option<Value>,
    ) -> Result<Value, CommittedValueError> {
        let mapped = if key.is_some() {
            let function = context
                .exec_function(frame.function_id())
                .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
            (!function
                .code
                .wordcode()
                .mapped_argument_bindings()
                .is_empty())
            .then_some(function)
        } else {
            None
        };
        if let Some(value) = self
            .unmaterialized_argument_read(frame.as_ref(), key, mapped)
            .map_err(CommittedValueError::JavaScript)?
        {
            return Ok(value);
        }
        self.read_materialized_arguments(context, stack, key, |vm, stack| {
            vm.jit_materialize_arguments(context, stack, frame)
        })
    }
}
