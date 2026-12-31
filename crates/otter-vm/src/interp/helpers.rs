//! Free functions backing the dispatch loop and builtins glue.
//!
//! # Contents
//! URL resolution for `import.meta.resolve`, register read/write,
//! iterator stepping (`step_iterator`, `GeneratorResumeKind`),
//! callability checks, and small property-key coercions. Re-exported
//! from the crate root where previously public.
//!
//! # Invariants
//! - Register access is checked against the initialized frame window.
//! - Indexed steps advance the cursor only after a successful pair allocation.
//!   Iterators are tenured and retain their movable sources through tracing.
//!
//! # See also
//! - [super::dispatch] for inline register operations.
#![forbid(unsafe_code)]
#![allow(unused_imports)]
use crate::heap_read::CurrentEdit as _;
use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use crate::*;

/// Resolve `specifier` against `referrer`, mirroring the WHATWG URL
/// join semantics used by `import.meta.resolve`. Foundation handles:
///
/// - Absolute URLs (any scheme `xxx://`) and `file://` paths pass
///   through unchanged.
/// - Relative paths (`./foo`, `../bar`, `bar.ts`) join against the
///   referrer's directory.
/// - Bare specifiers without a referrer return as-is so the embedder's
///   resolver can pick them up.
///
/// # See also
/// - <https://html.spec.whatwg.org/multipage/webappapis.html#resolve-a-module-specifier>
pub(crate) fn resolve_relative_url(referrer: Option<&str>, specifier: &str) -> String {
    // Absolute URLs / data: URIs etc. pass through.
    if specifier.contains("://") || specifier.starts_with("data:") {
        return specifier.to_string();
    }
    let Some(referrer) = referrer else {
        return specifier.to_string();
    };
    if referrer.is_empty() {
        return specifier.to_string();
    }
    if specifier.starts_with('/') {
        // Replace path component of referrer.
        if let Some(scheme_end) = referrer.find("://") {
            let after = scheme_end + 3;
            let host_end = referrer[after..]
                .find('/')
                .map(|i| after + i)
                .unwrap_or(referrer.len());
            return format!("{}{}", &referrer[..host_end], specifier);
        }
        return specifier.to_string();
    }
    // Relative path — pop referrer's last path segment and join.
    let dir_end = referrer.rfind('/').unwrap_or(referrer.len());
    let dir = &referrer[..dir_end];
    let mut parts: Vec<&str> = if dir.contains("://") {
        let scheme_end = dir.find("://").map(|i| i + 3).unwrap_or(0);
        let mut acc = vec![&dir[..scheme_end]];
        acc.extend(dir[scheme_end..].split('/'));
        acc
    } else {
        dir.split('/').collect()
    };
    for component in specifier.split('/') {
        match component {
            "" | "." => continue,
            ".." => {
                if parts.last().is_some_and(|s| !s.contains("://")) {
                    parts.pop();
                }
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

pub(crate) fn descriptor_value(desc: &crate::object::PropertyDescriptor) -> Value {
    match &desc.kind {
        crate::object::DescriptorKind::Data { value } => *value,
        crate::object::DescriptorKind::Accessor { .. } => Value::undefined(),
    }
}

impl Interpreter {
    /// The TypeError for reading a property of `null` / `undefined`:
    /// `Cannot read properties of null (reading 'x')`, naming the key when it
    /// is known without running user code.
    pub(crate) fn nullish_read_error(&self, base: &Value, key: Option<&str>) -> VmError {
        let kind = value_kind_name(base);
        let message = match key {
            Some(key) => format!("Cannot read properties of {kind} (reading '{key}')"),
            None => format!("Cannot read properties of {kind}"),
        };
        self.err_type(message.into())
    }

    /// The key text a nullish-read error shows for an element key: primitive
    /// keys only, which convert without user code.
    pub(crate) fn element_key_text(&self, key: Value) -> Option<String> {
        (key.is_string() || key.is_number() || key.is_symbol() || key.is_boolean())
            .then(|| key.display_string(&self.gc_heap))
    }
}

pub(crate) fn value_kind_name(value: &Value) -> &'static str {
    if value.is_undefined() || value.is_hole() {
        "undefined"
    } else if value.is_null() {
        "null"
    } else if value.is_boolean() {
        "boolean"
    } else if value.is_number() {
        "number"
    } else if value.is_string() {
        "string"
    } else if value.is_symbol() {
        "symbol"
    } else if value.is_big_int() {
        "bigint"
    } else if value.is_object() {
        "object"
    } else if value.is_array() {
        "array"
    } else if value.is_function()
        || value.is_closure()
        || value.is_native_function()
        || value.is_bound_function()
    {
        "function"
    } else if value.is_class_constructor() {
        "class constructor"
    } else if value.is_regexp() {
        "regexp"
    } else if value.is_promise() {
        "promise"
    } else if value.is_proxy() {
        "proxy"
    } else if value.is_map() {
        "map"
    } else if value.is_set() {
        "set"
    } else if value.is_weak_map() {
        "weakmap"
    } else if value.is_weak_set() {
        "weakset"
    } else if value.is_weak_ref() {
        "weakref"
    } else if value.is_finalization_registry() {
        "finalization registry"
    } else if value.is_generator() {
        "generator"
    } else if value.is_iterator() {
        "iterator"
    } else if value.is_temporal() {
        "temporal"
    } else if value.is_intl() {
        "intl"
    } else if value.is_array_buffer() {
        "arraybuffer"
    } else if value.is_data_view() {
        "dataview"
    } else if value.is_typed_array() {
        "typedarray"
    } else {
        "unknown"
    }
}

pub(crate) fn to_length(value: &Value, heap: &otter_gc::GcHeap) -> Result<usize, VmError> {
    if value.is_symbol() || value.is_big_int() {
        return Err(VmError::TypeMismatch);
    }
    let n = number::to_number_value(value, heap);
    if n.is_nan() || n <= 0.0 {
        return Ok(0);
    }
    if n.is_infinite() {
        return Ok(9_007_199_254_740_991);
    }
    let len = n.trunc().min(9_007_199_254_740_991.0);
    if len > usize::MAX as f64 {
        Ok(usize::MAX)
    } else {
        Ok(len as usize)
    }
}

/// Validate that the first callback argument to an Array method is
/// callable per ECMA-262 §23.1.3 step 3 (CheckObjectCoercible +
/// IsCallable). Returns the callable value cloned out for the
/// dispatch loop.
pub(crate) fn require_callable(arg: Option<&Value>) -> Result<Value, VmError> {
    match arg {
        Some(v) if abstract_ops::is_callable(v) => Ok(*v),
        _ => Err(VmError::NotCallable),
    }
}

pub(crate) fn read_register(frame: &Frame, idx: u16) -> Result<Value, VmError> {
    frame
        .registers
        .get(idx as usize)
        .ok_or(VmError::InvalidOperand)
}

pub(crate) fn write_register(frame: &mut Frame, idx: u16, value: Value) -> Result<(), VmError> {
    frame
        .registers
        .set(usize::from(idx), value)
        .ok_or(VmError::InvalidOperand)
}

/// Build the native callable that `arr[Symbol.iterator]` evaluates
/// to. Invoking the returned function (with any `this`) yields a
/// fresh iterator over the captured array — matching the
/// surface of `Array.prototype[@@iterator]` from
/// [ECMA-262 §23.1.5.1](https://tc39.es/ecma262/#sec-array.prototype-@@iterator).
///
/// # Invariants
/// - Capturing the array by handle means the iterator observes
///   subsequent in-place mutations through the same `JsArray`,
///   matching real-engine `Array.prototype[Symbol.iterator]`
///   semantics.
///
/// `String.prototype[Symbol.iterator]()` — receiver-dispatched
/// shim that materialises a string iterator from the calling
/// `this` value. Installed as the realm's iterator method per
/// §22.1.3.34.
pub(crate) fn string_proto_iterator(
    ctx: &mut NativeCtx<'_>,
    _args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    const NAME: &str = "String.prototype[Symbol.iterator]";
    let this = ctx.this_value().get();
    // §22.1.3.34 — RequireObjectCoercible(this), then `S = ?
    // ToString(this)`: the method is generic, so a plain-object
    // receiver runs its own `toString` / `valueOf` / `@@toPrimitive`
    // (and an abrupt completion from there propagates).
    if this.is_nullish() {
        return Err(NativeError::TypeError {
            name: NAME,
            reason: "called on null or undefined".to_string(),
        });
    }
    let exec = ctx.execution_context().cloned();
    ctx.scope(|mut scope| {
        let this = scope.value(this);
        let this_raw = scope.raw(this);
        let string = if let Some(string) = this_raw.as_string(scope.context().heap()) {
            scope.value(Value::string(string))
        } else if let Some(obj) = this_raw.as_object()
            && let Some(string) = crate::object::string_data(obj, scope.context().heap())
        {
            scope.value(Value::string(string))
        } else {
            let exec = exec.ok_or_else(|| NativeError::TypeError {
                name: NAME,
                reason: "missing execution context".to_string(),
            })?;
            let text = scope.with_turn_parts(|interp, stack| {
                interp
                    .coerce_to_string(stack, &exec, &this_raw)
                    .map_err(|error| error.into_native(interp, NAME))
            })?;
            scope.string(&text)?
        };
        let string_raw = scope
            .raw(string)
            .as_string(scope.context().heap())
            .expect("rooted string coercion result stays a string");
        let state = IteratorState::String {
            string: string_raw,
            index: 0,
        };
        let iterator = scope
            .context()
            .interp_mut()
            .allocate_iterator_body(state)
            .map_err(|_| NativeError::TypeError {
                name: NAME,
                reason: "out of memory".to_string(),
            })?;
        let iterator = scope.value(Value::iterator(iterator));
        Ok(scope.finish(iterator))
    })
}

/// Install `String.prototype[Symbol.iterator]` per §22.1.3.34.
pub(crate) fn install_string_iterator_post_bootstrap(
    heap: &mut otter_gc::GcHeap,
    global: crate::object::JsObject,
    well_known: &symbol::WellKnownSymbols,
) -> Result<(), crate::js_surface::JsSurfaceError> {
    let Some(string_ctor) = crate::object::get(global, heap, "String") else {
        return Ok(());
    };
    let prototype = if let Some(string_ctor) = string_ctor.as_object() {
        crate::object::get(string_ctor, heap, "prototype").and_then(|v| v.as_object())
    } else if let Some(string_ctor) = string_ctor.as_native_function() {
        string_ctor
            .own_property_descriptor(heap, "prototype")
            .and_then(|desc| match desc.kind {
                crate::object::DescriptorKind::Data { value } => value.as_object(),
                crate::object::DescriptorKind::Accessor { .. } => None,
            })
    } else {
        None
    };
    if let Some(prototype) = prototype {
        crate::js_surface::ObjectBuilder::from_object(heap, prototype).symbol_method(
            well_known,
            symbol::WellKnown::Iterator,
            "[Symbol.iterator]",
            0,
            string_proto_iterator,
        )?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn make_array_iterator_factory(
    array: JsArray,
    heap: &mut otter_gc::GcHeap,
) -> Result<Value, otter_gc::OutOfMemory> {
    native_value_with_captures(
        heap,
        "Array[Symbol.iterator]",
        smallvec::smallvec![Value::array(array)],
        array_iterator_factory_call,
    )
}

#[cfg(test)]
pub(crate) fn array_iterator_factory_call(
    ctx: &mut NativeCtx<'_>,
    _: ValueWindow<'_>,
    captures: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let Some(array) = captures.first().and_then(|v| v.as_array()) else {
        return Err(NativeError::TypeError {
            name: "Array[Symbol.iterator]",
            reason: "missing traced array capture".to_string(),
        });
    };
    let state = IteratorState::Array {
        array,
        index: 0,
        origin: BuiltinIteratorOrigin::Array,
    };
    Ok(Value::iterator(
        ctx.interp_mut().allocate_iterator_body(state)?,
    ))
}

/// Generator resume entry per ECMA-262 §27.5.3.
#[derive(Debug, Clone)]
pub enum GeneratorResumeKind {
    /// `gen.next(arg)`.
    Next(Value),
    /// `gen.return(arg)` — foundation closes the generator without
    /// running additional finally blocks.
    Return(Value),
    /// `gen.throw(reason)` — re-enters the body and unwinds.
    Throw(Value),
}

/// The pending pair owns both elements until its slab is initialized.
/// Keep the tenured iterator live across the allocation, including its source.
fn iterator_entry(
    heap: &mut otter_gc::GcHeap,
    iter: IteratorHandle,
    key: Value,
    value: Value,
) -> Result<Value, VmError> {
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let _iterator = scope.local(iter, heap);
    crate::array::from_values_with_roots(
        heap,
        &mut [key, value],
        otter_gc::SitePlacement::Young(0),
        &mut |_| {},
    )
    .map(Value::array)
    .map_err(VmError::from)
}

/// Drive an iterator one step. Returns `(value, done)`. Once an
/// iterator hands back `done = true`, its state transitions to
/// `Exhausted` so subsequent calls are stable no-ops (matches the
/// spec rule "an iterator never produces values after it has
/// produced `done: true`"; §7.4.2 step 6).
pub(crate) fn step_iterator(
    iter: IteratorHandle,
    gc_heap: &mut otter_gc::GcHeap,
) -> Result<(Value, bool), VmError> {
    enum FastIteratorSnapshot {
        Array(JsArray, usize, ArrayIterKind),
        ArrayLike(Value, usize, crate::iterator_state::ArrayIterKind),
        TypedArray(
            crate::binary::typed_array::JsTypedArray,
            usize,
            crate::iterator_state::ArrayIterKind,
        ),
        String(JsString, u32),
        MapCollection(JsMap, usize, MapIteratorKind),
        SetCollection(JsSet, usize, SetIteratorKind),
        Exhausted,
        Slow,
    }

    let snapshot = gc_heap.read_payload(iter, |state| match &**state {
        IteratorState::Array { array, index, .. } => {
            FastIteratorSnapshot::Array(*array, *index, ArrayIterKind::Value)
        }
        IteratorState::ArrayKey { array, index } => {
            FastIteratorSnapshot::Array(*array, *index, ArrayIterKind::Key)
        }
        IteratorState::ArrayEntry { array, index } => {
            FastIteratorSnapshot::Array(*array, *index, ArrayIterKind::Entry)
        }
        IteratorState::TypedArray {
            typed_array,
            index,
            kind,
        } => FastIteratorSnapshot::TypedArray(*typed_array, *index, *kind),
        IteratorState::String { string, index } => FastIteratorSnapshot::String(*string, *index),
        IteratorState::MapCollection { map, index, kind } => {
            FastIteratorSnapshot::MapCollection(*map, *index, *kind)
        }
        IteratorState::SetCollection { set, index, kind } => {
            FastIteratorSnapshot::SetCollection(*set, *index, *kind)
        }
        IteratorState::ArrayLike {
            object,
            index,
            kind,
        } => FastIteratorSnapshot::ArrayLike(*object, *index, *kind),
        IteratorState::Exhausted { .. } => FastIteratorSnapshot::Exhausted,
        IteratorState::User { .. }
        | IteratorState::RegExpString { .. }
        | IteratorState::Generator { .. }
        | IteratorState::Map { .. }
        | IteratorState::Filter { .. }
        | IteratorState::Take { .. }
        | IteratorState::Drop { .. }
        | IteratorState::FlatMap { .. }
        | IteratorState::Chunks { .. }
        | IteratorState::Windows { .. }
        | IteratorState::Concat { .. }
        | IteratorState::Zip { .. } => FastIteratorSnapshot::Slow,
    });

    let indexed = |heap: &mut otter_gc::GcHeap,
                   index: usize,
                   kind: ArrayIterKind,
                   element: Value|
     -> Result<_, VmError> {
        let key = || Value::number_f64(index as f64);
        let value = match kind {
            ArrayIterKind::Key => key(),
            ArrayIterKind::Value => element,
            ArrayIterKind::Entry => iterator_entry(heap, iter, key(), element)?,
        };
        crate::iterator_ops::advance_index(heap, iter);
        Ok(Some(value))
    };
    let outcome = match snapshot {
        FastIteratorSnapshot::Array(array, index, kind) => {
            if index >= crate::array::len(array, gc_heap) {
                None
            } else {
                let element = if matches!(kind, ArrayIterKind::Key) {
                    Value::undefined()
                } else {
                    crate::array::get(array, gc_heap, index)
                };
                indexed(gc_heap, index, kind, element)?
            }
        }
        FastIteratorSnapshot::ArrayLike(object, index, kind) => {
            // Read live length and data slots on each step. Observable
            // property reads use the reentrant iterator path.
            let object = object.as_object();
            let len = match object.and_then(|obj| crate::object::get(obj, gc_heap, "length")) {
                Some(v) => to_length(&v, gc_heap)?,
                None => 0,
            };
            if index >= len {
                None
            } else {
                let element = if matches!(kind, ArrayIterKind::Key) {
                    Value::undefined()
                } else {
                    object
                        .and_then(|obj| crate::object::get(obj, gc_heap, &index.to_string()))
                        .unwrap_or_else(Value::undefined)
                };
                indexed(gc_heap, index, kind, element)?
            }
        }
        FastIteratorSnapshot::TypedArray(typed_array, index, kind) => {
            // A detached or shrunk buffer can invalidate the view between steps.
            if typed_array.is_out_of_bounds(gc_heap) {
                return Err(VmError::TypeError);
            }
            if index >= typed_array.length(gc_heap) {
                None
            } else {
                let element = typed_array
                    .get(gc_heap, index)
                    .map_err(|_| VmError::TypeMismatch)?;
                indexed(gc_heap, index, kind, element)?
            }
        }
        FastIteratorSnapshot::String(string, index) => {
            let roots = otter_gc::HandleScope::new(gc_heap.handle_stack());
            let iterator = roots.local(iter, gc_heap);
            if let Some((value, next)) =
                crate::iterator_ops::string_iterator_step(string, index, gc_heap)?
            {
                iterator
                    .borrow_mut(gc_heap)
                    .change_scalar(next, |state, next| {
                        if let IteratorState::String { index, .. } = &mut **state {
                            *index = next;
                        }
                    });
                Some(value)
            } else {
                None
            }
        }
        FastIteratorSnapshot::MapCollection(map, index, kind) => {
            let mut next_index = index;
            let next_entry = crate::collections::map_next(map, gc_heap, &mut next_index);
            if let Some((key, value)) = next_entry {
                gc_heap.edit_current(iter, next_index, |state, next_index| {
                    if let IteratorState::MapCollection { index, .. } = &mut **state {
                        *index = next_index;
                    }
                });
                Some(match kind {
                    MapIteratorKind::Key => key,
                    MapIteratorKind::Value => value,
                    MapIteratorKind::Entry => iterator_entry(gc_heap, iter, key, value)?,
                })
            } else {
                None
            }
        }
        FastIteratorSnapshot::SetCollection(set, index, kind) => {
            let mut next_index = index;
            let next_value = crate::collections::set_next(set, gc_heap, &mut next_index);
            if let Some(value) = next_value {
                gc_heap.edit_current(iter, next_index, |state, next_index| {
                    if let IteratorState::SetCollection { index, .. } = &mut **state {
                        *index = next_index;
                    }
                });
                Some(match kind {
                    SetIteratorKind::Value => value,
                    SetIteratorKind::Entry => iterator_entry(gc_heap, iter, value, value)?,
                })
            } else {
                None
            }
        }
        FastIteratorSnapshot::Exhausted => None,
        FastIteratorSnapshot::Slow => return Err(VmError::TypeMismatch),
    };
    match outcome {
        Some(value) => Ok((value, false)),
        None => {
            crate::iterator_ops::exhaust(gc_heap, iter);
            Ok((Value::undefined(), true))
        }
    }
}

/// `true` when `value` is a VM constructor. This is intentionally
/// stricter than `IsCallable`: callable ordinary objects such as
/// `Function.prototype` must reject `new`.
pub(crate) fn is_constructor_runtime(
    value: &Value,
    context: &ExecutionContext,
    heap: &otter_gc::GcHeap,
) -> bool {
    let mut current = *value;
    while let Some(bound) = current.as_bound_function() {
        current = bound.target(heap);
    }
    if let Some(object) = current.as_object() {
        object::constructor_native(object, heap).is_some()
    } else {
        abstract_ops::is_constructor(&current, context, heap)
    }
}

pub(crate) fn is_restricted_function_property(name: &str) -> bool {
    matches!(name, "caller" | "arguments")
}

/// `true` when `value` is one of the call-site shapes the dispatcher
/// can invoke. Thin wrapper over [`abstract_ops::is_callable`]
/// (ECMA-262 §7.2.3) — kept under the same name so existing call
/// sites do not change.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-iscallable>
pub(crate) fn is_callable(value: &Value) -> bool {
    abstract_ops::is_callable(value)
}

/// Public re-export of [`is_callable`] for crate-external dispatch
/// helpers (e.g. [`crate::promise_dispatch`]).
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-iscallable>
#[must_use]
pub fn is_callable_value(value: &Value) -> bool {
    abstract_ops::is_callable(value)
}
