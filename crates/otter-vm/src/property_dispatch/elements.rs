//! Computed element load tails.
//!
//! # Contents
//! - The receiver family an element site records.
//! - The register and value forms of `LoadElement`.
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
//! - Slow keyed reads keep the receiver live across key coercion and
//!   reload it before invoking a getter returned by the shared lookup.
//! - Expando storage never replaces the original Array receiver during
//!   prototype lookup or accessor invocation.
//!
//! # See also
//! - [crate::object_internal_ops]: canonical value-level internal methods.
//! - [crate::array]: indexed storage and shaped expando attachment.

use crate::native_abi::CommittedValueError;
use smallvec::SmallVec;

use super::typed_array_integer_index;
use crate::activation_stack::ActivationStack;
use crate::binary::JsTypedArray;
use crate::{
    ExecutionContext, Interpreter, Value, VmError, VmGetOutcome, VmPropertyKey, binary, object,
};

impl Interpreter {
    /// Which element-bearing family a receiver belongs to, as an element site
    /// records it. Dense arrays, fixed typed views and primitive strings
    /// have generated access paths; other receivers keep the generic path.
    pub(crate) fn element_family_of(&self, recv: Value) -> crate::jit::JitElementFamily {
        use crate::jit::JitElementFamily as Family;
        if let Some(array) = recv.as_array() {
            return crate::array::dense_element_family(array, &self.gc_heap);
        }
        if recv.is_string() {
            return Family::String;
        }
        match recv.as_typed_array(&self.gc_heap).map(|view| view.kind()) {
            Some(kind) if crate::jit::JitElementRepr::for_typed_kind(kind).is_some() => {
                Family::Typed(kind)
            }
            _ => Family::Generic,
        }
    }

    /// Whether `key` is an array index naming no own element of `recv`, a
    /// plain Array with no exotic state: a hole, or an index past its dense
    /// elements.
    pub(crate) fn plain_array_index_absent(&self, recv: Value, key: Value) -> bool {
        let Some(index) = key.as_number().and_then(crate::array::index_from_number) else {
            return false;
        };
        recv.as_array()
            .is_some_and(|array| crate::array::is_plain_dense_absent(array, &self.gc_heap, index))
    }

    /// Whether an indexed store to `recv` at `key` reaches past the
    /// receiver's dense elements: an append or a gap. Only Array and
    /// typed-array receivers under a numeric array index qualify; every other store
    /// is not an element-bounds question.
    pub(crate) fn element_index_out_of_bounds(&self, recv: Value, key: Value) -> bool {
        let Some(index) = key.as_number().and_then(crate::array::index_from_number) else {
            return false;
        };
        if let Some(array) = recv.as_array() {
            return self
                .gc_heap
                .read_payload(array, |body| index >= body.dense_len());
        }
        recv.as_typed_array(&self.gc_heap)
            .is_some_and(|view| index >= view.length(&self.gc_heap))
    }

    /// Ordinary `[[Get]]` of a string or symbol key answered from data properties
    /// alone: shaped links through the shared `(shape, atom)` table,
    /// dictionary links by their own lookup. No rooting, coercion or decoded
    /// key. `None` when an accessor, an exotic link or a never-interned key
    /// needs the full `[[Get]]`.
    fn ordinary_keyed_load(&mut self, obj: object::JsObject, key: Value) -> Option<Value> {
        let (atom, name, symbol) = self.keyed_property_atom(key)?;
        let key = match symbol {
            Some(symbol) => crate::property_atom::AtomizedPropertyKey::symbol(atom, symbol),
            None => crate::property_atom::AtomizedPropertyKey::new(
                crate::property_atom::PropertyAtom::new(atom),
                name.as_deref().unwrap_or_default(),
            ),
        };
        let mut current = obj;
        for _ in 0..object::PROTO_CHAIN_HARD_CAP {
            if !object::is_dictionary(current, &self.gc_heap) {
                return match self.resolve_property_load(current, key) {
                    crate::property_cache::PropertyLoad::Data(resolved) => Some(resolved.value),
                    crate::property_cache::PropertyLoad::Absent(_) => Some(Value::undefined()),
                    crate::property_cache::PropertyLoad::Other => None,
                };
            }
            if object::state(current, &self.gc_heap).is_opaque() {
                return None;
            }
            match object::lookup_own_atom(current, &self.gc_heap, key).lookup {
                object::PropertyLookup::Data { value, .. } => return Some(value),
                object::PropertyLookup::Absent => {}
                object::PropertyLookup::Accessor { .. } => return None,
            }
            match object::prototype_value(current, &self.gc_heap) {
                None => return Some(Value::undefined()),
                Some(prototype) => current = prototype.as_object()?,
            }
        }
        None
    }

    /// Complete computed element lookup against either physical activation.
    ///
    /// Coercion may allocate or invoke JavaScript, so the coerced key is first
    /// committed and the receiver is then re-read from the traced frame. This
    /// prevents a moving collection from leaving a stale receiver in a Rust
    /// local. Dispatch owns PC advancement.
    /// The String `value` as one contiguous run of units: a rope or a slice
    /// of one is flattened in place, its handle rooted across the
    /// allocation and read back. `None` for any other value.
    pub(crate) fn contiguous_string(
        &mut self,
        value: Value,
    ) -> Result<Option<crate::string::JsString>, CommittedValueError> {
        let Some(string) = value.as_string(&self.gc_heap) else {
            return Ok(None);
        };
        string
            .flatten_in_place(&mut self.gc_heap)
            .map(Some)
            .map_err(|error| CommittedValueError::JavaScript(error.into()))
    }

    /// Numeric keys address an actual TypedArray directly, including an
    /// invalid element. Proxy traps and non-numeric keys use ordinary lookup.
    #[inline]
    pub(crate) fn load_typed_number_element(
        &mut self,
        recv: Value,
        key: Value,
    ) -> Option<Result<Value, CommittedValueError>> {
        let number = key.as_number()?;
        let view = recv.as_typed_array(&self.gc_heap)?;
        Some(self.load_typed_element(view, number_element_index(number)))
    }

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

    #[inline]
    pub(crate) fn store_typed_number_element(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        recv: Value,
        key: Value,
        value: Value,
    ) -> Option<Result<(), CommittedValueError>> {
        let number = key.as_number()?;
        let view = recv.as_typed_array(&self.gc_heap)?;
        Some(self.store_typed_element(stack, context, view, number_element_index(number), value))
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
        if let Some(result) = self.load_typed_number_element(recv, idx_value_raw) {
            return result;
        }
        // A generic keyed site can see several plain dense layouts. A
        // present own slot answers directly. Holes and out-of-bounds
        // accesses additionally need the indexed prototype protector.
        if let Some(arr) = recv.as_array()
            && let Some(index) = idx_value_raw
                .as_number()
                .and_then(crate::array::index_from_number)
        {
            if let Some(value) = crate::array::plain_dense_get(arr, &self.gc_heap, index) {
                return Ok(value);
            }
            if !self.array_index_accessor_protector
                && crate::array::is_plain_dense_absent(arr, &self.gc_heap, index)
            {
                return Ok(Value::undefined());
            }
        }
        // A string's own index below its length is its one-unit string,
        // the heap's shared one for a Latin-1 unit. A rope is flattened in
        // place first: indexing walks it otherwise, once per read.
        if recv.is_string()
            && let Some(index) = idx_value_raw.as_i32()
            && let Ok(index) = u32::try_from(index)
            && let Some(string) = self.contiguous_string(recv)?
            && let Some(unit) = string.char_code_at(index, &self.gc_heap)
            && let Some(shared) =
                crate::string::JsString::shared_unit_string(1, Some(unit), &self.gc_heap)
        {
            return Ok(Value::string(shared));
        }
        if let Some(obj) = recv.as_object()
            && let Some(value) = self.ordinary_keyed_load(obj, idx_value_raw)
        {
            return Ok(value);
        }
        // An Array's own named data property is its bag's slot, which the
        // shared table records for keyed code.
        if let Some((bag, atom, name, symbol)) = self.array_bag_name_key(recv, idx_value_raw) {
            let key = match symbol {
                Some(symbol) => crate::property_atom::AtomizedPropertyKey::symbol(atom, symbol),
                None => crate::property_atom::AtomizedPropertyKey::new(
                    crate::property_atom::PropertyAtom::new(atom),
                    name.as_deref().unwrap_or_default(),
                ),
            };
            if let crate::property_cache::PropertyLoad::Data(resolved) =
                self.resolve_property_load(bag, key)
                && resolved.hops == 0
            {
                return Ok(resolved.value);
            }
        }
        if recv.is_nullish() {
            let key = self.element_key_text(idx_value_raw);
            return Err(CommittedValueError::JavaScript(
                self.nullish_read_error(&recv, key.as_deref()),
            ));
        }
        self.with_handle_scope(|vm, scope| {
            let receiver = vm.scoped_value(scope, recv);
            let key = vm.coerce_property_key_value(stack, context, idx_value_raw)?;
            vm.load_coerced_element(stack, context, receiver, key)
        })
    }

    /// The caller holds the receiver and has already run observable ToPropertyKey.
    pub(super) fn load_coerced_element(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: crate::Local<'_>,
        key: Value,
    ) -> Result<Value, CommittedValueError> {
        let recv = self.escape_scoped(receiver);

        // Non-symbol String keys use the primitive's UTF-16 index and
        // prototype semantics. A symbol walks the wrapper prototype below.
        if let Some(string) = recv.as_string(&self.gc_heap) {
            if let Some(text) = key.as_string(&self.gc_heap) {
                let name = text.to_key_spelling(&self.gc_heap);
                return self.load_string_primitive_property(stack, context, &recv, string, &name);
            }
            if let Some(number) = key.as_number() {
                return self.load_string_primitive_property(
                    stack,
                    context,
                    &recv,
                    string,
                    &number.to_display_string(),
                );
            }
        }
        if let Some(array) = recv.as_array()
            && let Some(index) = key.as_number().and_then(crate::array::index_from_number)
            && !crate::array::has_index_accessors(array, &self.gc_heap)
            && crate::array::has_own_element(array, &self.gc_heap, index)
        {
            return Ok(crate::array::get(array, &self.gc_heap, index));
        }
        if let Some(result) = self.load_typed_number_element(recv, key) {
            return result;
        }

        let wrapper = if recv.is_string() {
            Some("String")
        } else if recv.is_symbol() {
            Some("Symbol")
        } else if recv.is_boolean() {
            Some("Boolean")
        } else if recv.is_number() {
            Some("Number")
        } else if recv.is_big_int() {
            Some("BigInt")
        } else {
            None
        };
        let start = if let Some(name) = wrapper {
            let proto = self
                .constructor_prototype_value(name)
                .map_err(CommittedValueError::Fatal)?;
            if proto.is_nullish() {
                return Ok(Value::undefined());
            }
            proto
        } else {
            recv
        };

        // Preserve atom identity for ordinary objects and spell integer
        // array indices on the stack. Exotic numeric keys need a spelling,
        // not a separately allocated JS string.
        let name: std::sync::Arc<str>;
        let mut digits = itoa::Buffer::new();
        let key = if let Some(symbol) = key.as_symbol(&self.gc_heap) {
            VmPropertyKey::Symbol(symbol)
        } else if recv.as_object().is_some() {
            if let Some((atom, spelling)) = key
                .as_string(&self.gc_heap)
                .and_then(|text| self.interned_string_key(text))
            {
                name = spelling;
                VmPropertyKey::Atom(crate::property_atom::AtomizedPropertyKey::new(
                    crate::property_atom::PropertyAtom::new(atom),
                    &name,
                ))
            } else {
                name = if let Some(text) = key.as_string(&self.gc_heap) {
                    text.to_key_spelling(&self.gc_heap).into()
                } else if let Some(number) = key.as_number() {
                    number.to_display_string().into()
                } else {
                    return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
                };
                VmPropertyKey::Atom(self.atomized_key(&name))
            }
        } else if let Some(text) = key.as_string(&self.gc_heap) {
            VmPropertyKey::OwnedString(text.to_key_spelling(&self.gc_heap))
        } else if recv.as_array().is_some()
            && let Some(index) = key.as_i32()
        {
            VmPropertyKey::Atom(self.index_atomized_key(index, &mut digits))
        } else if let Some(number) = key.as_number() {
            VmPropertyKey::OwnedString(number.to_display_string())
        } else {
            return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
        };
        match self.ordinary_get_value(stack, Some(context), start, recv, &key, 0)? {
            VmGetOutcome::Value(value) => Ok(value),
            VmGetOutcome::InvokeGetter { getter } => {
                let recv = self.escape_scoped(receiver);
                self.run_callable_sync_rooted(stack, Some(context), &getter, recv, SmallVec::new())
                    .map_err(CommittedValueError::completed_call)
            }
        }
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

/// A Number used as a property key spells either zero as "0".
#[inline]
fn number_element_index(number: crate::number::NumberValue) -> Option<usize> {
    if let crate::number::NumberValue::Smi(integer) = number {
        return usize::try_from(integer).ok();
    }
    let n = number.as_f64();
    typed_array_integer_index(if n == 0.0 { 0.0 } else { n })
}
