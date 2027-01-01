//! Property-related opcode helpers.
//!
//! Named and indexed reads share one property lookup after their probes.
//! The consumer decides whether to stage a getter or call it synchronously.
//!
//! # Contents
//! - Legacy `instanceof` prototype-chain fallback.
//! - Synchronous `in` / `HasProperty` checks through the shared object resolver.
//! - Synchronous property and element load/store tails, including the shared
//!   named-value `[[Set]]` entry used by JIT miss transitions.
//! - Property references for delete, including key coercion and strict failure.
//! - Shared primitive own-property rules and prototype lookup.
//! - Prepare one own-property append before interning its child shape.
//! - Allocation-free completion for plain dense-array slots after a generated
//!   element guard rejects a hole or pointer-valued store.
//!
//! # Invariants
//! - The original receiver stays rooted as a proxy or prototype walk changes base.
//! - Inputs are already decoded from the executable instruction format.
//! - Rooted expando installation invalidates direct hits before publication.
//! - A dense hole bypasses prototype lookup only while the one-shot indexed
//!   accessor protector remains intact; named and symbol properties use the
//!   ordinary shaped expando without changing the original receiver.
//!
//! # See also
//! - [`crate::executable`]
//! - [`crate::object`]

#![forbid(unsafe_code)]

use crate::activation_stack::ActivationStack;
use crate::heap_read::RootCurrent as _;
use crate::native_abi::CommittedValueError;

use crate::{
    ExecutionContext, Interpreter, JsObject, JsString, Value, VmError, VmPropertyKey, object,
    property_atom::AtomizedPropertyKey, read_register, value_kind_name,
};

mod drivers;
mod elements;
mod indexed_set;
pub(crate) use indexed_set::{IndexedSet, StoreSite};
mod jit_runtime;
mod keyed;
mod properties;

/// No guest effect has occurred on a miss or a deferred setter.
enum StoreAction {
    Complete,
    Setter(Value),
    Reject,
    Miss,
}

impl Interpreter {
    pub(crate) fn capture_store_property_transition_with_stack_roots(
        &mut self,
        stack: &ActivationStack,
        obj: &mut JsObject,
        key: AtomizedPropertyKey<'_>,
        value: &mut Value,
    ) -> Result<Option<object::StorePropertyTransition>, VmError> {
        let Some(append) =
            object::StorePropertyAppend::prepare(*obj, &self.gc_heap, key, |parent, atom| {
                self.shape_slot_of_atom(parent, atom).is_some()
            })
        else {
            return Ok(None);
        };
        self.commit_store_append(stack, obj, key, value, append)
    }

    fn commit_store_append(
        &mut self,
        stack: &ActivationStack,
        obj: &mut JsObject,
        key: AtomizedPropertyKey<'_>,
        value: &mut Value,
        append: object::StorePropertyAppend,
    ) -> Result<Option<object::StorePropertyTransition>, VmError> {
        let parent = append.parent;
        self.with_allocation_roots(stack, |vm| {
            let next_shape =
                object::with_rooted_receiver(obj, &mut vm.gc_heap, |heap, _| {
                    match key.symbol_handle() {
                        Some(symbol) => {
                            let symbol = crate::symbol::JsSymbol::from_handle(heap, symbol);
                            vm.shape_runtime.symbol_child_with_roots(
                                heap,
                                parent,
                                symbol,
                                object::PropertyFlags::data_default(),
                                false,
                                &mut |visitor| value.trace_body(visitor),
                            )
                        }
                        None => vm.shape_runtime.child_with_roots(
                            heap,
                            parent,
                            key,
                            object::PropertyFlags::data_default(),
                            false,
                            &mut |visitor| value.trace_body(visitor),
                        ),
                    }
                })
                .map_err(VmError::from)?;
            append
                .install(obj, &mut vm.gc_heap, value, next_shape)
                .map_err(VmError::from)
        })
    }

    fn box_string_unit(&mut self, unit: u16) -> Result<Value, CommittedValueError> {
        JsString::from_utf16_units(&[unit], &mut self.gc_heap)
            .map(Value::string)
            .map_err(|error| CommittedValueError::JavaScript(error.into()))
    }

    /// A string owns only its length and the indices of its UTF-16 units.
    pub(crate) fn string_own_value(
        &mut self,
        string: JsString,
        name: &str,
    ) -> Result<Option<Value>, CommittedValueError> {
        if name == "length" {
            return Ok(Some(Value::number_u32(string.len())));
        }
        object::array_index_property_name(name)
            .and_then(|index| string.char_code_at(index, &self.gc_heap))
            .map(|unit| self.box_string_unit(unit))
            .transpose()
    }

    /// Synchronous string read with the key already in lookup form.
    pub(crate) fn load_string_primitive_property_key(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: &Value,
        string: JsString,
        name: &str,
        key: &VmPropertyKey<'_>,
    ) -> Result<Value, CommittedValueError> {
        if let Some(value) = self.string_own_value(string, name)? {
            return Ok(value);
        }
        self.with_handle_scope(|vm, scope| {
            let owner = vm.scoped_value(scope, *receiver);
            let proto = match vm
                .realm_intrinsics()
                .get(crate::realm_intrinsics::Intrinsic::StringPrototype)
            {
                Some(proto) => Value::object(proto),
                None => vm
                    .constructor_prototype_value("String")
                    .map_err(CommittedValueError::Fatal)?,
            };
            if !proto.is_object_type() {
                return Ok(Value::undefined());
            }
            let outcome = vm.resolve_get(stack, Some(context), proto, 0, owner, key)?;
            vm.complete_get_sync(stack, Some(context), owner, outcome)
        })
    }

    /// §13.5.1 Delete a property reference. The key expression has run, but
    /// ToPropertyKey must wait until after the nullish base check. The caller
    /// owns the destination and PC even when a conversion or trap throws.
    pub(crate) fn delete_reference(
        &mut self,
        active: &mut crate::activation_stack::DispatchFrame<'_>,
        context: &ExecutionContext,
        op: otter_bytecode::Op,
        base: u16,
        operand: u32,
        strict: bool,
    ) -> Result<Value, CommittedValueError> {
        use CommittedValueError::{Fatal, JavaScript};
        use otter_bytecode::Op;
        let frame = active.frame();
        let mut receiver = read_register(frame, base).map_err(Fatal)?;
        if receiver.is_nullish() {
            return Err(JavaScript(self.err_type(
                format!("Cannot convert {} to object", value_kind_name(&receiver)).into(),
            )));
        }
        let key = match op {
            Op::DeleteProperty => VmPropertyKey::atom(
                context
                    .property_atom_for_function(frame.function_id, operand)
                    .ok_or(Fatal(VmError::InvalidOperand))?,
            ),
            Op::DeleteElement => {
                let raw = read_register(frame, operand as u16).map_err(Fatal)?;
                let key = self.to_property_key_sync(active.stack(), context, raw)?;
                // A key object can invoke user code and move the receiver.
                receiver = read_register(active.frame(), base).map_err(Fatal)?;
                key
            }
            _ => return Err(Fatal(VmError::InvalidOperand)),
        };
        let removed = self.ordinary_delete_value(active.stack(), context, receiver, &key, 0)?;
        if !removed && strict {
            let Some(name) = key.string_name() else {
                return Err(JavaScript(self.err_type("Cannot delete property".into())));
            };
            // Preserve the named diagnostic without invoking a tag getter.
            let receiver = read_register(active.frame(), base).map_err(Fatal)?;
            let tag = receiver
                .as_object()
                .and_then(|object| {
                    let tag = self
                        .well_known_symbols()
                        .get(crate::symbol::WellKnown::ToStringTag);
                    object::get_symbol(object, &self.gc_heap, tag)
                        .and_then(|value| value.as_string(&self.gc_heap))
                        .map(|value| value.to_lossy_string(&self.gc_heap))
                })
                .unwrap_or_else(|| "Object".to_string());
            return Err(JavaScript(self.err_type(
                format!("Cannot delete property '{name}' of #<{tag}>").into(),
            )));
        }
        Ok(Value::boolean(removed))
    }
}

/// §7.1.16 CanonicalNumericIndexString — `"-0"` maps to `-0`, any
/// string whose ToNumber round-trips back to the same string maps to
/// that number, otherwise undefined. Used by TypedArray and TypedArray
/// prototype walks to recognise integer-indexed exotic keys.
/// <https://tc39.es/ecma262/#sec-canonicalnumericindexstring>
pub(crate) fn canonical_numeric_index_string(s: &str) -> Option<f64> {
    if s == "-0" {
        return Some(-0.0);
    }
    // These integers have an exact Number representation and their decimal
    // spelling is already canonical. Longer strings still need a round-trip.
    let digits = s.strip_prefix('-').unwrap_or(s);
    if digits.len() <= 15
        && let Some(first) = digits.as_bytes().first()
        && first.is_ascii_digit()
        && (*first != b'0' || digits.len() == 1)
        && let Ok(integer) = digits.parse::<u64>()
    {
        let integer = integer as f64;
        return Some(if s.starts_with('-') {
            -integer
        } else {
            integer
        });
    }
    let n: f64 = s.parse().ok()?;
    let mut spelling = [0; crate::number::ecma::ECMA_BUF_LEN];
    let len = crate::number::ecma::f64_to_ecma_string_buf(n, &mut spelling);
    (spelling[..len] == *s.as_bytes()).then_some(n)
}

/// A Number used as a property key spells either zero as "0".
#[inline]
pub(crate) fn number_element_index(number: crate::number::NumberValue) -> Option<usize> {
    if let crate::number::NumberValue::Smi(integer) = number {
        return usize::try_from(integer).ok();
    }
    let n = number.as_f64();
    typed_array_integer_index(if n == 0.0 { 0.0 } else { n })
}

/// Convert a canonical numeric key to an index without consulting the view.
/// Textual "-0" stays invalid. Number operands normalize their zero first.
#[inline]
pub(crate) fn typed_array_integer_index(n: f64) -> Option<usize> {
    if !n.is_finite() || n.fract() != 0.0 || n.is_sign_negative() {
        return None;
    }
    Some(n as usize)
}

/// §10.4.5.14 IsValidIntegerIndex — check a canonical numeric key against the
/// attached view's current extent. A detached or out-of-bounds view has length
/// zero, so neither can admit an index.
pub(crate) fn typed_array_valid_index(
    t: &crate::binary::typed_array::JsTypedArray,
    heap: &otter_gc::GcHeap,
    n: f64,
) -> Option<usize> {
    typed_array_integer_index(n).filter(|&index| index < t.length(heap))
}

fn allocate_expando(
    heap: &mut otter_gc::GcHeap,
    receiver: &mut Value,
) -> Result<JsObject, VmError> {
    Ok(crate::object::alloc_dictionary_object_with_roots(
        heap,
        &mut |visitor| receiver.trace_body(visitor),
    )?)
}

/// Lazily materialize a typed view's expando bag, the storage of its own
/// named properties, from heap-only callers (e.g. `Object.defineProperty`).
/// Only a definition on the view itself materializes it: an empty bag would
/// hide the view's lookup start.
pub(crate) fn typed_array_ensure_expando_pub(
    heap: &mut otter_gc::GcHeap,
    t: &crate::binary::typed_array::JsTypedArray,
) -> Result<JsObject, VmError> {
    if let Some(existing) = t.expando(heap) {
        return Ok(existing);
    }
    let mut recv = Value::typed_array(*t);
    let bag = allocate_expando(heap, &mut recv)?;
    let t = recv
        .as_typed_array(heap)
        .expect("receiver stays a typed array across the bag allocation");
    t.set_expando(heap, bag);
    Ok(bag)
}

/// Lazy-allocate (and cache) the RegExp expando JsObject used
/// to back non-spec own properties like `re.exec = fn`.
pub(crate) fn regexp_ensure_expando_pub(
    heap: &mut otter_gc::GcHeap,
    r: &crate::regexp::JsRegExp,
) -> Result<JsObject, VmError> {
    if let Some(existing) = r.expando(heap) {
        return Ok(existing);
    }
    // A bag created after preventExtensions must be born non-extensible.
    // Check before allocation, while the original receiver is current.
    install_expando(
        heap,
        r.handle(),
        r.is_extensible(heap),
        ExpandoFields {
            bag: otter_gc::gc_field!(crate::regexp::JsRegExpBody, expando),
            guard: Some((
                otter_gc::gc_field!(crate::regexp::JsRegExpBody, jit_guard_flags),
                crate::regexp::REGEXP_JIT_FLAG_EXPANDO,
            )),
        },
    )
}

/// Typed destinations for a receiver's own properties and any direct-hit guard.
pub(crate) struct ExpandoFields<T> {
    pub(crate) bag: otter_gc::GcField<T, JsObject>,
    pub(crate) guard: Option<(otter_gc::GcField<T, u32>, u32)>,
}

/// Keep the receiver rooted across bag allocation and any shape transition.
/// Updating the guard and installing the edge cannot allocate or reenter JS.
fn install_expando<T: otter_gc::SafeTraceable>(
    heap: &mut otter_gc::GcHeap,
    owner: otter_gc::Gc<T>,
    extensible: bool,
    fields: ExpandoFields<T>,
) -> Result<JsObject, VmError> {
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let receiver = scope.local(owner, heap);
    let bag = if extensible {
        crate::object::alloc_dictionary_object_with_roots(heap, &mut |_| {})?
    } else {
        crate::object::alloc_non_extensible_dictionary(heap, &mut |_| {})?
    };
    let bag_root = scope.local(bag, heap);
    if let Some((flags, mask)) = fields.guard {
        receiver.update(heap, flags, |bits| *bits |= mask);
    }
    receiver.store_field(heap, &bag_root, fields.bag);
    Ok(bag)
}

/// Lazy-allocate (and cache) the ordinary own-property bag for a Map. Maps are
/// ordinary extensible objects whose `[[MapData]]` entries are not own
/// properties; `m.x = 1` / `Object.defineProperty(m, …)` install onto this bag.
pub(crate) fn map_ensure_expando_pub(
    heap: &mut otter_gc::GcHeap,
    m: crate::collections::JsMap,
) -> Result<JsObject, VmError> {
    if let Some(existing) = crate::collections::map_expando(m, heap) {
        return Ok(existing);
    }
    install_expando(heap, m, true, crate::collections::map_expando_fields())
}

/// As [`map_ensure_expando_pub`] for a WeakMap.
pub(crate) fn weak_map_ensure_expando_pub(
    heap: &mut otter_gc::GcHeap,
    m: crate::collections::JsWeakMap,
) -> Result<JsObject, VmError> {
    if let Some(existing) = crate::collections::weak_map_expando(m, heap) {
        return Ok(existing);
    }
    install_expando(heap, m, true, crate::collections::weak_map_expando_fields())
}

/// As [`map_ensure_expando_pub`] for a WeakSet.
pub(crate) fn weak_set_ensure_expando_pub(
    heap: &mut otter_gc::GcHeap,
    s: crate::collections::JsWeakSet,
) -> Result<JsObject, VmError> {
    if let Some(existing) = crate::collections::weak_set_expando(s, heap) {
        return Ok(existing);
    }
    install_expando(heap, s, true, crate::collections::weak_set_expando_fields())
}

/// As [`map_ensure_expando_pub`] for a Generator object — generators
/// are ordinary extensible objects (§27.5.2) whose user-defined own
/// properties (`gen.return = fn`) live on this lazy bag.
pub(crate) fn generator_ensure_expando_pub(
    heap: &mut otter_gc::GcHeap,
    g: &crate::generator::JsGenerator,
) -> Result<JsObject, VmError> {
    if let Some(existing) = g.expando(heap) {
        return Ok(existing);
    }
    let mut recv = Value::generator(*g);
    let bag = allocate_expando(heap, &mut recv)?;
    let g = recv
        .as_generator()
        .expect("receiver stays a generator across the bag allocation");
    g.set_expando(heap, bag);
    Ok(bag)
}

/// As [`map_ensure_expando_pub`] for a Set.
pub(crate) fn set_ensure_expando_pub(
    heap: &mut otter_gc::GcHeap,
    s: crate::collections::JsSet,
) -> Result<JsObject, VmError> {
    if let Some(existing) = crate::collections::set_expando(s, heap) {
        return Ok(existing);
    }
    install_expando(heap, s, true, crate::collections::set_expando_fields())
}

/// Lazy-allocate (and cache) the Temporal expando `JsObject` backing
/// ordinary own properties. Temporal instances are ordinary extensible
/// objects, so `Object.defineProperty(dt, …)` / `dt.x = 1` install onto
/// this bag, shadowing the prototype accessors.
pub(crate) fn temporal_ensure_expando_pub(
    heap: &mut otter_gc::GcHeap,
    t: &crate::temporal::JsTemporal,
) -> Result<JsObject, VmError> {
    if let Some(existing) = t.expando(heap) {
        return Ok(existing);
    }
    let mut recv = Value::temporal(*t);
    let bag = allocate_expando(heap, &mut recv)?;
    let t = recv
        .as_temporal(heap)
        .expect("receiver stays a temporal instance across the bag allocation");
    t.set_expando(heap, bag);
    Ok(bag)
}

/// Public-crate variant of the Promise expando lazy allocator.
pub(crate) fn promise_ensure_expando_pub(
    heap: &mut otter_gc::GcHeap,
    p: &crate::promise::JsPromiseHandle,
) -> Result<JsObject, VmError> {
    if let Some(existing) = p.expando(heap) {
        return Ok(existing);
    }
    let mut recv = Value::promise(*p);
    let bag = allocate_expando(heap, &mut recv)?;
    let p = recv
        .as_promise()
        .expect("receiver stays a promise across the bag allocation");
    p.set_expando(heap, bag);
    Ok(bag)
}

/// Lazy-allocate (and cache) the `DataView` expando `JsObject` backing
/// ordinary own properties (`dv.x = 1`). A `DataView` is an ordinary
/// extensible object per §25.3, so it must hold arbitrary own props.
/// Lazy-allocate (and cache) the ArrayBuffer expando bag backing
/// ordinary own properties (`ab.constructor = C` for the species
/// protocol). Local buffers only.
pub(crate) fn array_buffer_ensure_expando_pub(
    heap: &mut otter_gc::GcHeap,
    b: &crate::binary::array_buffer::JsArrayBuffer,
) -> Result<JsObject, VmError> {
    if let Some(existing) = b.expando(heap) {
        return Ok(existing);
    }
    let mut recv = Value::array_buffer(*b);
    let bag = allocate_expando(heap, &mut recv)?;
    let b = recv
        .as_array_buffer()
        .expect("receiver stays an array buffer across the bag allocation");
    b.set_expando(heap, bag);
    Ok(bag)
}

pub(crate) fn data_view_ensure_expando_pub(
    heap: &mut otter_gc::GcHeap,
    dv: &crate::binary::JsDataView,
) -> Result<JsObject, VmError> {
    if let Some(existing) = dv.expando(heap) {
        return Ok(existing);
    }
    let mut recv = Value::data_view(*dv);
    let bag = allocate_expando(heap, &mut recv)?;
    let dv = recv
        .as_data_view()
        .expect("receiver stays a data view across the bag allocation");
    dv.set_expando(heap, bag);
    Ok(bag)
}
