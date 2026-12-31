//! ECMAScript primitive conversion helpers.
//!
//! Keep VM conversion semantics in one place instead of scattering local
//! `ToNumber` / `ToString` fragments through opcode dispatch, builtins, and
//! arithmetic helpers.
//!
//! # Contents
//! - Shared primitive coercion tails.
//! - Register-valued property keys and primitive `ToString` helpers for string concatenation and `String(...)`.
//! - Shared method selection for staged and synchronous `ToPrimitive`.
//!
//! # Invariants
//! - Dispatch parks the next stage before invoking a method. Synchronous
//!   conversion holds its original receiver in one scope through all calls.
//!   A resumed conversion never calls the same method twice.
//! - Numeric conversion commits the destination only after synchronous coercion
//!   succeeds. Only `ToNumeric` accepts a BigInt result.
//! - `ToString(Symbol)` is an error, while bare `String(symbol)` returns the
//!   symbol descriptive form per §22.1.1.1.
//!
//! # See also
//! - [`crate::abstract_ops`]
//! - [`crate::number`]
//! - [`crate::string::intrinsic`]

use crate::activation_stack::ActivationStack;
use crate::heap_read::CurrentPayload as _;
use crate::native_abi::CommittedValueError;

use crate::{
    ExecutionContext, Interpreter, JsObject, JsString, Value, VmError, VmPropertyKey, abstract_ops,
    number, symbol,
};

pub(crate) fn to_js_string_primitive(
    value: &Value,
    gc_heap: &mut otter_gc::GcHeap,
) -> Result<JsString, VmError> {
    if let Some(s) = value.as_string(gc_heap) {
        return Ok(s);
    }
    // Below this point the value IS stringifiable; the only way the conversion
    // can fail is an allocation failure, which must surface as a catchable
    // out-of-memory error — not a `TypeMismatch` (that masks heap exhaustion as
    // a spurious "operation does not accept this value" TypeError).
    if let Some(n) = value.as_number() {
        return number::ecma::number_to_string(n.as_f64(), gc_heap).map_err(crate::oom_to_vm);
    }
    if let Some(b) = value.as_boolean() {
        let text = if b { "true" } else { "false" };
        return JsString::from_str(text, gc_heap).map_err(crate::oom_to_vm);
    }
    if value.is_null() {
        return JsString::from_str("null", gc_heap).map_err(crate::oom_to_vm);
    }
    if value.is_undefined() || value.is_hole() {
        return JsString::from_str("undefined", gc_heap).map_err(crate::oom_to_vm);
    }
    if let Some(b) = value.as_big_int() {
        let text = b.to_decimal_string(gc_heap);
        return JsString::from_str(&text, gc_heap).map_err(crate::oom_to_vm);
    }
    Err(VmError::TypeMismatch)
}

impl Interpreter {
    /// Produce a register key for a later operation. Numeric inputs already
    /// encode the property spelling. A guest conversion can return a symbol
    /// or an existing UTF-16 string without a spelling round trip.
    pub(crate) fn property_key_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        input: Value,
    ) -> Result<Value, CommittedValueError> {
        if input.is_number() || input.is_string() || input.is_symbol() {
            return Ok(input);
        }
        let key = if input.is_hole() {
            Value::UNDEFINED
        } else {
            self.evaluate_to_primitive(
                stack,
                context,
                &input,
                abstract_ops::ToPrimitiveHint::String,
            )?
        };
        if key.is_symbol() {
            return Ok(key);
        }
        to_js_string_primitive(&key, &mut self.gc_heap)
            .map(Value::string)
            .map_err(CommittedValueError::JavaScript)
    }

    /// Resolve the realm prototype Object that `[[Get]]` walks for a
    /// non-`Value::Object` heap-shape value. Mirrors §7.1.1 step 1's
    /// requirement that any object — Function, Array, Map, etc. —
    /// participate in `ToPrimitive` lookup through its own prototype
    /// chain. `Value::Object` is handled directly by callers; this
    /// helper only resolves the exotic shapes whose prototype lives
    /// on the realm's intrinsic constructor object.
    ///
    /// Returns `None` when:
    /// - the value is a primitive (callers short-circuit before
    ///   reaching this helper),
    /// - the value is `Value::Object` (already an ordinary object),
    /// - the value is `Value::Proxy` (proxy lookups must invoke the
    ///   `get` trap; §7.1.1 callers fall back to the trap dispatcher
    ///   rather than direct proto walking), or
    /// - the realm has no installed constructor for that shape.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-toprimitive>
    /// - <https://tc39.es/ecma262/#sec-ordinaryget>
    pub(crate) fn intrinsic_prototype_object_for(&mut self, value: &Value) -> Option<JsObject> {
        if value.is_function()
            || value.is_closure()
            || value.is_native_function()
            || value.is_bound_function()
            || value.is_class_constructor()
        {
            return self.function_prototype_object().ok();
        }
        if value.is_object() || value.is_proxy() {
            return None;
        }
        use crate::realm_intrinsics::Intrinsic as I;
        let slot = if let Some(arr) = value.as_array() {
            return self.array_prototype_value(arr).as_object();
        } else if let Some(regexp) = value.as_regexp() {
            if let Some(proto) = regexp
                .prototype_override(&self.gc_heap)
                .and_then(|v| v.as_object())
            {
                return Some(proto);
            }
            I::RegExpPrototype
        } else if let Some(map) = value.as_map() {
            if let Some(proto) = crate::collections::map_prototype_override(map, &self.gc_heap)
                .and_then(|v| v.as_object())
            {
                return Some(proto);
            }
            I::MapPrototype
        } else if let Some(set) = value.as_set() {
            if let Some(proto) = crate::collections::set_prototype_override(set, &self.gc_heap)
                .and_then(|v| v.as_object())
            {
                return Some(proto);
            }
            I::SetPrototype
        } else if let Some(map) = value.as_weak_map() {
            if let Some(proto) = crate::collections::weak_map_prototype_override(map, &self.gc_heap)
                .and_then(|v| v.as_object())
            {
                return Some(proto);
            }
            I::WeakMapPrototype
        } else if let Some(set) = value.as_weak_set() {
            if let Some(proto) = crate::collections::weak_set_prototype_override(set, &self.gc_heap)
                .and_then(|v| v.as_object())
            {
                return Some(proto);
            }
            I::WeakSetPrototype
        } else if let Some(weak_ref) = value.as_weak_ref() {
            if let Some(proto) =
                crate::weak_refs::weak_ref_prototype_override(weak_ref, &self.gc_heap)
                    .and_then(|v| v.as_object())
            {
                return Some(proto);
            }
            I::WeakRefPrototype
        } else if let Some(registry) = value.as_finalization_registry() {
            if let Some(proto) =
                crate::weak_refs::finalization_registry_prototype_override(registry, &self.gc_heap)
                    .and_then(|v| v.as_object())
            {
                return Some(proto);
            }
            I::FinalizationRegistryPrototype
        } else if let Some(promise) = value.as_promise() {
            if let Some(proto) = promise
                .prototype_override(&self.gc_heap)
                .and_then(|v| v.as_object())
            {
                return Some(proto);
            }
            I::PromisePrototype
        } else if let Some(b) = value.as_array_buffer() {
            if let Some(proto) = self
                .non_gc_exotic_prototype_override(value)
                .and_then(|v| v.as_object())
            {
                return Some(proto);
            }
            if b.is_shared() {
                I::SharedArrayBufferPrototype
            } else {
                I::ArrayBufferPrototype
            }
        } else if value.as_data_view().is_some() {
            if let Some(proto) = self
                .non_gc_exotic_prototype_override(value)
                .and_then(|v| v.as_object())
            {
                return Some(proto);
            }
            I::DataViewPrototype
        } else if let Some(t) = value.as_typed_array(&self.gc_heap) {
            if let Some(proto) = self
                .non_gc_exotic_prototype_override(value)
                .and_then(|v| v.as_object())
            {
                return Some(proto);
            }
            I::typed_array_prototype(t.kind())
        } else if let Some(handle) = value.as_iterator() {
            // §22.1.5 / §23.1.5 / §24.1.5 / §24.2.5 — per-kind
            // iterator prototypes inherit from `%IteratorPrototype%`
            // and override `@@toStringTag`. Route through the cached
            // realm prototypes before falling back to the generic
            // `%IteratorPrototype%`.
            if let Some(proto) = self
                .non_gc_exotic_prototype_override(value)
                .and_then(|v| v.as_object())
            {
                return Some(proto);
            }
            let origin = self.gc_heap.read_payload(handle, |s| s.builtin_origin());
            if let Some(origin) = origin
                && let Some(proto) = self.builtin_iterator_prototype_for(origin)
            {
                return Some(proto);
            }
            I::IteratorPrototype
        } else if let Some(generator) = value.as_generator() {
            // §9.1.14 GetPrototypeFromConstructor fallback — a
            // generator whose function's `.prototype` was replaced
            // with a non-object uses the realm's shared
            // `%GeneratorPrototype%` / `%AsyncGeneratorPrototype%`.
            let is_async = generator.is_async(&self.gc_heap);
            if let Some(shared) = self.shared_generator_object_prototype(is_async) {
                return Some(shared);
            }
            I::IteratorPrototype
        } else if let Some(t) = value.as_temporal(&self.gc_heap) {
            return self.temporal_prototype_object(t.kind());
        } else if value.is_symbol() {
            I::SymbolPrototype
        } else if value.is_string() {
            I::StringPrototype
        } else if value.is_number() {
            I::NumberPrototype
        } else if value.is_boolean() {
            I::BooleanPrototype
        } else if value.is_big_int() {
            I::BigIntPrototype
        } else {
            return None;
        };
        // [[Prototype]] is fixed at creation: the realm's intrinsic, never
        // whatever the global constructor binding holds now.
        self.realm_intrinsics().get(slot)
    }
}

/// Remaining work after a non-primitive result. Once the exotic lookup
/// misses, the order of ordinary methods is fixed. The hint is consumed.
#[derive(Debug, Clone, Copy)]
pub(crate) enum PrimitiveStep {
    Symbol(abstract_ops::ToPrimitiveHint),
    RejectSymbolResult,
    ToStringThenValueOf,
    ValueOfThenToString,
    ToString,
    ValueOf,
    Exhausted,
}

impl PrimitiveStep {
    fn ordinary(hint: abstract_ops::ToPrimitiveHint) -> Self {
        match hint {
            abstract_ops::ToPrimitiveHint::String => Self::ToStringThenValueOf,
            abstract_ops::ToPrimitiveHint::Default | abstract_ops::ToPrimitiveHint::Number => {
                Self::ValueOfThenToString
            }
        }
    }
}

/// A callable selected by ToPrimitive. Consume immediately before any
/// safepoint. Only the symbol method receives an argument.
pub(crate) struct PrimitiveCall {
    pub(crate) callee: Value,
    pub(crate) argument: Option<Value>,
    pub(crate) next: PrimitiveStep,
}

impl Interpreter {
    pub(crate) fn evaluate_to_primitive(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        input: &Value,
        hint: abstract_ops::ToPrimitiveHint,
    ) -> Result<Value, CommittedValueError> {
        if input.is_primitive() {
            return Ok(*input);
        }
        if let Some(converted) = self
            .unobservable_to_primitive(*input)
            .map_err(CommittedValueError::JavaScript)?
        {
            return Ok(converted);
        }
        self.evaluate_observable_to_primitive(stack, context, input, hint)
    }

    /// The ordinary conversion proof was already tried by the caller.
    pub(crate) fn evaluate_observable_to_primitive(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        input: &Value,
        hint: abstract_ops::ToPrimitiveHint,
    ) -> Result<Value, CommittedValueError> {
        self.call_primitive_methods(stack, context, *input, PrimitiveStep::Symbol(hint))
    }

    /// Date's symbol method starts directly at OrdinaryToPrimitive.
    pub(crate) fn evaluate_ordinary_to_primitive(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        input: &Value,
        hint: abstract_ops::ToPrimitiveHint,
    ) -> Result<Value, CommittedValueError> {
        self.call_primitive_methods(stack, context, *input, PrimitiveStep::ordinary(hint))
    }

    fn call_primitive_methods(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        input: Value,
        mut step: PrimitiveStep,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let receiver = vm.scoped_value(scope, input);
            loop {
                let call = vm.next_primitive_call(stack, context, scope, receiver, step)?;
                let result = vm
                    .run_callable_sync_rooted(
                        stack,
                        Some(context),
                        &call.callee,
                        vm.escape_scoped(receiver),
                        call.argument.into_iter().collect(),
                    )
                    .map_err(CommittedValueError::completed_call)?;
                if result.is_primitive() {
                    return Ok(result);
                }
                step = call.next;
            }
        })
    }

    /// Both synchronous consumers and the bytecode continuation enter here
    /// with the next untried method. A primitive result finishes before reentry.
    pub(crate) fn next_primitive_call(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        scope: &crate::handles::HandleScope,
        receiver: crate::Local<'_>,
        mut step: PrimitiveStep,
    ) -> Result<PrimitiveCall, CommittedValueError> {
        use CommittedValueError::JavaScript;
        use PrimitiveStep::*;
        loop {
            let (name, next) = match step {
                Symbol(hint) => {
                    let symbol = self
                        .well_known_symbols()
                        .get(symbol::WellKnown::ToPrimitive);
                    let callee = self.get_scoped(
                        stack,
                        Some(context),
                        receiver,
                        &VmPropertyKey::Symbol(symbol),
                    )?;
                    if callee.is_nullish() {
                        step = PrimitiveStep::ordinary(hint);
                        continue;
                    }
                    if !self.is_callable_runtime(&callee) {
                        return Err(JavaScript(
                            self.err_type("Symbol.toPrimitive method is not callable".into()),
                        ));
                    }
                    let callee = self.scoped_value(scope, callee);
                    let argument = self
                        .scoped_string(scope, hint.as_token())
                        .map_err(JavaScript)?;
                    return Ok(PrimitiveCall {
                        callee: self.escape_scoped(callee),
                        argument: Some(self.escape_scoped(argument)),
                        next: RejectSymbolResult,
                    });
                }
                ToStringThenValueOf => ("toString", ValueOf),
                ValueOfThenToString => ("valueOf", ToString),
                ToString => ("toString", Exhausted),
                ValueOf => ("valueOf", Exhausted),
                RejectSymbolResult => {
                    return Err(JavaScript(
                        self.err_type("Symbol.toPrimitive returned a non-primitive".into()),
                    ));
                }
                Exhausted => {
                    return Err(JavaScript(self.err_type(
                        "OrdinaryToPrimitive could not convert object to primitive".into(),
                    )));
                }
            };
            let callee =
                self.get_scoped(stack, Some(context), receiver, &VmPropertyKey::String(name))?;
            if self.is_callable_runtime(&callee) {
                return Ok(PrimitiveCall {
                    callee,
                    argument: None,
                    next,
                });
            }
            step = next;
        }
    }
}
