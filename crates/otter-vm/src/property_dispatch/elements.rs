//! Computed element probes and load tails.
//!
//! # Contents
//! - [LoadMiss] selects the collecting, coercing or property lookup tail.
//! - A single computed lookup for synchronous callers and bytecode dispatch.
//! - Cacheable object reads use the same descriptor resolution as named reads.
//! - Integer-indexed TypedArray loads, stores and element coercion.
//!
//! # Invariants
//! - Feedback selects dense own-slot access only while the receiver's cached
//!   eligibility agrees with its current exotic state.
//! - A dense hole bypasses prototype lookup only while the one-shot indexed
//!   accessor protector remains intact.
//! - Numeric keys are classified by their Number value; integral Double
//!   words and Int32 words address the same indexed element, including `-0`.
//! - TypedArray writes convert their value before checking the live index,
//!   reloading the rooted view if conversion can enter JavaScript.
//! - A load probe cannot collect. Key binding belongs to [super::keyed].
//! - Slow keyed reads keep the receiver live across key coercion and
//!   return a getter without calling it. Synchronous consumers use a handle
//!   and bytecode dispatch reloads the original receiver from its register.
//! - A known own string index never invokes a getter. Flattening reads the
//!   forwarded string and keeps only a scalar code unit before boxing.
//! - Expando storage never replaces the original Array receiver during
//!   prototype lookup or accessor invocation.
//!
//! # See also
//! - [crate::object_internal_ops]: canonical value-level internal methods.
//! - [crate::array]: indexed storage and shaped expando attachment.

use crate::native_abi::CommittedValueError;

use crate::activation_stack::ActivationStack;
use crate::binary::JsTypedArray;
use crate::element_feedback::LoadMiss;
use crate::{ExecutionContext, Interpreter, LoadHit, Value, VmError, binary};

impl Interpreter {
    pub(crate) fn load_typed_element(
        &mut self,
        view: JsTypedArray,
        index: Option<usize>,
    ) -> Result<Value, CommittedValueError> {
        match index {
            Some(index) => view
                .get(&mut self.gc_heap, index)
                .map_err(crate::oom_to_vm)
                .map_err(CommittedValueError::JavaScript),
            None => Ok(Value::undefined()),
        }
    }

    /// TypedArraySetElement converts before examining even an invalid index.
    /// Primitive values already of the right kind need no scope or coercion.
    pub(crate) fn store_typed_element(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        view: JsTypedArray,
        index: Option<usize>,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        let kind = view.kind();
        let already_converted = if kind.is_bigint() {
            value.is_big_int()
        } else {
            value.is_number()
        };
        if already_converted {
            if let Some(index) = index {
                view.set(&mut self.gc_heap, index, &value);
            }
            return Ok(());
        }
        self.with_handle_scope(|interp, scope| {
            let view = interp.scoped_value(scope, Value::typed_array(view));
            let value = interp.scoped_value(scope, value);
            let value = interp.typed_array_coerce_element(
                stack,
                context,
                kind,
                interp.escape_scoped(value),
            )?;
            if let Some(index) = index {
                let view = interp
                    .escape_scoped(view)
                    .as_typed_array(&interp.gc_heap)
                    .expect("root stays a typed array through coercion");
                view.set(&mut interp.gc_heap, index, &value);
            }
            Ok(())
        })
    }

    pub(crate) fn load_element_values(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        recv: Value,
        idx_value_raw: Value,
    ) -> Result<Value, CommittedValueError> {
        match self.probe_element_load(None, recv, idx_value_raw) {
            Ok(value) => Ok(value),
            Err(miss) => self.load_element_after_probe(stack, context, recv, idx_value_raw, miss),
        }
    }

    /// Fulfil the precise request from a noncollecting probe. An own string
    /// unit and an integer-indexed BigInt require no property-key conversion.
    pub(super) fn load_element_after_probe(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        recv: Value,
        idx_value_raw: Value,
        miss: LoadMiss,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let receiver = vm.scoped_value(scope, recv);
            let outcome = vm.resolve_element_load(
                stack,
                context,
                scope,
                receiver,
                idx_value_raw,
                miss,
                None,
            )?;
            vm.complete_get_sync(stack, Some(context), receiver, outcome)
        })
    }

    /// Resume the exact probe miss. Reload the owner after key coercion.
    pub(crate) fn resolve_element_load(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        scope: &crate::handles::HandleScope,
        receiver: crate::Local<'_>,
        idx_value_raw: Value,
        miss: LoadMiss,
        slot: Option<crate::feedback::PropertyFeedbackSlot<'_>>,
    ) -> Result<LoadHit, CommittedValueError> {
        let recv = self.escape_scoped(receiver);
        match miss {
            LoadMiss::BigInt(index) => {
                let view = recv
                    .as_typed_array(&self.gc_heap)
                    .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
                return self
                    .load_typed_element(view, Some(index))
                    .map(LoadHit::Value);
            }
            LoadMiss::Unit(unit) => return self.box_string_unit(unit).map(LoadHit::Value),
            LoadMiss::Flatten(index) => {
                let string = recv
                    .as_string(&self.gc_heap)
                    .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?
                    .flatten_in_place(&mut self.gc_heap)
                    .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
                let unit = string
                    .char_code_at(index, &self.gc_heap)
                    .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
                return self.box_string_unit(unit).map(LoadHit::Value);
            }
            LoadMiss::Object(bound) => {
                if let Some(hit) =
                    self.finish_keyed_load(stack, context, receiver, idx_value_raw, slot, bound)?
                {
                    return Ok(hit);
                }
            }
            LoadMiss::Property => {}
        }
        if recv.is_nullish() {
            let key = self.element_key_text(idx_value_raw);
            return Err(CommittedValueError::JavaScript(
                self.nullish_read_error(&recv, key.as_deref()),
            ));
        }
        // The index probes have already handled dense and numeric view
        // hits. Convert once into the actual property key, including when
        // the conversion runs JS. Do not box a spelling into a JS string
        // only to copy it back out again.
        let mut spelling = Default::default();
        let key = self.scoped_property_key(stack, context, scope, idx_value_raw, &mut spelling)?;
        self.resolve_get(
            stack,
            Some(context),
            self.escape_scoped(receiver),
            0,
            receiver,
            &key,
        )
    }

    /// §10.4.5.16 step 2 — convert a value being stored into a typed
    /// array with `ToBigInt` for BigInt element kinds and `ToNumber`
    /// otherwise (firing the operand's coercion and throwing for a
    /// Symbol / cross-numeric type). The storage write narrows the result
    /// to the element representation after the index check.
    pub(crate) fn typed_array_coerce_element(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        kind: binary::TypedArrayKind,
        value: Value,
    ) -> Result<Value, CommittedValueError> {
        Ok(if kind.is_bigint() {
            Value::big_int(crate::coerce::to_big_int_or_throw(
                self, stack, context, &value,
            )?)
        } else {
            Value::number(crate::coerce::to_number_or_throw(
                self, stack, context, &value,
            )?)
        })
    }
}
