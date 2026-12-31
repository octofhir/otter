//! Constant-pool opcode helpers.
//!
//! Literal loads that require non-trivial decoding live here so dense dispatch
//! can keep using typed executable operands without keeping conversion logic in
//! `lib.rs`.
//!
//! # Contents
//! - String and BigInt loads share one non-allocating typed probe.
//! - Only a miss enters the allocating materializer after frame publication.
//!
//! # Invariants
//! - Constant indexes are already decoded from executable operands.
//! - The caller owns register publication and PC advancement.
//! - A hit always reloads the current cell. No copied handle crosses a miss.
//!
//! # See also
//! - [`crate::execution_context::ExecutionContext`]
//! - [`crate::bigint`]

use crate::{ExecutionContext, Interpreter, JsString, Op, Value, VmError, bigint};

/// The bytecode, interpreter and compiler must agree on the literal kind.
#[inline]
pub(crate) fn literal_matches(op: Op, value: &Value) -> bool {
    match op {
        Op::LoadString => value.is_string(),
        Op::LoadBigInt => value.is_big_int(),
        _ => false,
    }
}

impl Interpreter {
    /// Read a traced canonical cell without allocating or publishing a PC.
    /// A wrong-kind cell is invalid and must never be overwritten as a miss.
    #[inline]
    pub(crate) fn cached_literal(
        &self,
        context: &ExecutionContext,
        idx: u32,
        op: Op,
    ) -> Result<Option<Value>, VmError> {
        let cell = self.literal_cells().get(&context.constant_cache_key(idx));
        if let Some(value) = cell
            && !literal_matches(op, &value)
        {
            return Err(VmError::InvalidOperand);
        }
        Ok(cell)
    }

    /// Allocate once for a missing cell, with any active frames published.
    /// Keep no borrow into the literal table while a collection can run.
    #[inline(never)]
    pub(crate) fn materialize_literal(
        &mut self,
        context: &ExecutionContext,
        idx: u32,
        op: Op,
    ) -> Result<Value, VmError> {
        let value = match op {
            Op::LoadString => {
                let units = context
                    .string_constant_units(idx)
                    .ok_or(VmError::InvalidOperand)?;
                let string = JsString::from_utf16_units(units, self.gc_heap_mut())?;
                // A spelling also used by a named operand already has a resolved atom.
                if let Some(atom) = context.property_atom(idx).map(|key| key.atom().id())
                    && atom != crate::property_atom::AtomId::NONE
                {
                    crate::string::gc_body::cache_atom(&mut self.gc_heap, string.handle(), atom);
                }
                Value::string(string)
            }
            Op::LoadBigInt => {
                let decimal = context
                    .bigint_decimal_constant(idx)
                    .ok_or(VmError::InvalidOperand)?;
                let bigint = bigint::BigIntValue::from_decimal(&mut self.gc_heap, decimal)
                    .ok_or(VmError::InvalidOperand)?
                    .map_err(crate::oom_to_vm)?;
                Value::big_int(bigint)
            }
            _ => return Err(VmError::InvalidOperand),
        };
        self.literal_cells_mut()
            .insert(context.constant_cache_key(idx), value);
        Ok(value)
    }
}
