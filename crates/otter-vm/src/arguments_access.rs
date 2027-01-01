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
//! - The caller reloads the key from its register or scope after materialization.
//!
//! # See also
//! - [`crate::arguments_object`] owns the single materialization and publication.
//! - `otter-compiler/src/arguments_elision.rs` proves the identity cannot escape.

#![forbid(unsafe_code)]

use crate::native_abi::CommittedValueError;
use crate::{ActivationStack, ActiveFrameRef, ExecutionContext, Interpreter, Value, VmError};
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
        if frame.native_arguments_object().is_some() {
            return Ok(None);
        }
        let count = frame.incoming_argument_count();
        let Some(key) = key else {
            return Ok(Some(length_value(count as u32)));
        };
        let Some(index) = key.as_i32().and_then(|index| usize::try_from(index).ok()) else {
            return Ok(None);
        };
        if index >= count {
            return Ok(None);
        }
        if let Some(storage) = mapped.and_then(|function| function.scalar_argument_binding(index)) {
            return self
                .live_argument_binding(storage, |reg| frame.read(reg))
                .map(Some);
        }
        frame.incoming_argument(index).map(Some)
    }

    /// Perform the observable Get after the frame owns its unique object.
    /// No frame view is required across conversion or an indexed getter.
    pub(crate) fn read_arguments_property(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        object: Value,
        key: Option<Value>,
    ) -> Result<Value, CommittedValueError> {
        match key {
            None => self.get_property(stack, context, object, "length"),
            Some(key) => self.load_element_values(stack, context, object, key),
        }
    }
}
