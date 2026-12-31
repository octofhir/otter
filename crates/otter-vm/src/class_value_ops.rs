//! Shared class values and direct-eval identity.
//!
//! # Contents
//! - Private name allocation in the source function’s owning chunk.
//! - A noncollecting direct-eval identity probe shared by both tiers.
//!
//! # Invariants
//! - Interpreter and JIT dispatch call the same VM helpers; no JavaScript
//!   semantics are implemented in machine-code glue.
//! - Constant and template-site indices resolve through the source function's
//!   owning chunk, never the ambient caller chunk.
//! - Reentrant helpers publish no frame borrow or raw source register across
//!   synchronous JavaScript completion.
//!
//! # See also
//! - [`crate::Interpreter::run_make_class_regs`]
//! - [`crate::Interpreter::direct_eval_value`]
//! - [`crate::coerce::to_number_or_throw`]

#![forbid(unsafe_code)]

use crate::{ExecutionContext, Interpreter, JsString, Value, VmError};

impl Interpreter {
    pub(crate) fn new_private_name_value(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        desc_idx: u32,
    ) -> Result<Value, VmError> {
        let description = context
            .string_constant_str_for_function(function_id, desc_idx)
            .ok_or(VmError::InvalidOperand)?
            .to_string();
        let description = JsString::from_str(&description, &mut self.gc_heap)?;
        let symbol = crate::symbol::JsSymbol::new_private(&mut self.gc_heap, Some(description))?;
        Ok(Value::symbol(symbol))
    }

    /// §13.3.6.2 direct-eval identity probe (`SameValue(func, %eval%)`).
    #[inline]
    pub(crate) fn is_eval_intrinsic(&self, value: Value) -> bool {
        value.as_native_function().is_some_and(|native| {
            native.is_static_fn(&self.gc_heap, crate::intrinsics::number::global_eval)
        })
    }
}
