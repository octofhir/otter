//! Computed element load tails.
//!
//! # Contents
//! - The receiver family an element site records.
//! - The register and value forms of `LoadElement`.
//! - Typed-array element coercion.
//!
//! # Invariants
//! - Feedback selects dense own-slot access only while the receiver's cached
//!   eligibility agrees with its current exotic state.
//! - A dense hole bypasses prototype lookup only while the one-shot indexed
//!   accessor protector remains intact.
//! - Numeric keys are classified by their Number value; integral Double
//!   words and Int32 words address the same indexed element, including `-0`.
//! - Expando storage never replaces the original Array receiver during
//!   prototype lookup or accessor invocation.
//!
//! # See also
//! - [crate::object_internal_ops]: canonical value-level internal methods.
//! - [crate::array]: indexed storage and shaped expando attachment.

use crate::native_abi::CommittedValueError;
use smallvec::SmallVec;

use super::{canonical_numeric_index_string, typed_array_valid_index};
use crate::activation_stack::ActivationStack;
use crate::{
    ExecutionContext, Interpreter, Value, VmError, VmGetOutcome, VmPropertyKey, binary, object,
    read_register, rooting::RootScopeExt, write_register,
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

    pub(crate) fn run_load_element_regs(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        top_idx: usize,
        dst: u16,
        recv_reg: u16,
        idx_reg: u16,
    ) -> Result<(), CommittedValueError> {
        let receiver =
            *read_register(&stack[top_idx], recv_reg).map_err(CommittedValueError::Fatal)?;
        let key = *read_register(&stack[top_idx], idx_reg).map_err(CommittedValueError::Fatal)?;
        let value = self.load_element_values(stack, context, receiver, key)?;
        write_register(&mut stack[top_idx], dst, value).map_err(CommittedValueError::Fatal)?;
        stack[top_idx]
            .advance_pc()
            .map_err(CommittedValueError::Fatal)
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
        if string.is_contiguous(&self.gc_heap) {
            return Ok(Some(string));
        }
        self.with_handle_scope(|interp, scope| {
            let rooted = interp.scoped_value(scope, value);
            string
                .flatten_in_place(&mut interp.gc_heap)
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
            Ok(interp.escape_scoped(rooted).as_string(&interp.gc_heap))
        })
    }

    pub(crate) fn load_element_values(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        mut recv: Value,
        mut idx_value_raw: Value,
    ) -> Result<Value, CommittedValueError> {
        // Generated dense loads enter this Rust completion only for a failed
        // guard. The common misses are a hole and an index past the end. When
        // the one-shot indexed-accessor protector is still intact and the
        // receiver has no exotic sidecar, the prototype chain cannot answer
        // either, so avoid `ToPropertyKey` and the full descriptor walk.
        if !self.array_index_accessor_protector
            && let Some(arr) = recv.as_array()
            && let Some(index) = idx_value_raw
                .as_number()
                .and_then(crate::array::index_from_number)
            && crate::array::is_plain_dense_absent(arr, &self.gc_heap, index)
        {
            return Ok(Value::undefined());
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
        let mut idx_value = Value::undefined();
        let mut result = Value::undefined();
        let mut roots = otter_gc::RootScope::new(&mut self.gc_heap);
        // SAFETY: all rooted locals precede `roots` and remain stationary until
        // the scope is explicitly dropped after the complete observable get.
        unsafe {
            roots.add_value(&mut recv);
            roots.add_value(&mut idx_value_raw);
            roots.add_value(&mut idx_value);
            roots.add_value(&mut result);
        }
        if recv.is_nullish() {
            let key = self.element_key_text(idx_value_raw);
            return Err(CommittedValueError::JavaScript(
                self.nullish_read_error(&recv, key.as_deref()),
            ));
        }
        idx_value = self.coerce_property_key_value(stack, context, idx_value_raw)?;
        // Exotic receivers that keep their own-property bag on an expando —
        // RegExp, Map, Set, class constructors, boxed primitives — dispatch on
        // a string or symbol key only. A numeric index reaches them still
        // spelled as a Number, so give them the `ToPropertyKey` string here
        // instead of leaving the family match to fail. Arrays, typed arrays,
        // strings, and ordinary objects keep the raw numeric key for their
        // integer fast paths.
        if let Some(number) = idx_value.as_number()
            && recv.as_object().is_none()
            && recv.as_array().is_none()
            && recv.as_typed_array(&self.gc_heap).is_none()
            && recv.as_string(&self.gc_heap).is_none()
        {
            let spelled = number.to_display_string();
            idx_value = Value::string(
                crate::string::JsString::from_str(&spelled, &mut self.gc_heap)
                    .map_err(|error| CommittedValueError::JavaScript(error.into()))?,
            );
        }
        let value = if let Some(obj) = recv.as_object() {
            let name: std::sync::Arc<str>;
            let key = if let Some(sym) = idx_value.as_symbol(&self.gc_heap) {
                VmPropertyKey::Symbol(sym)
            } else if let Some((atom, spelling)) = idx_value
                .as_string(&self.gc_heap)
                .and_then(|key| self.interned_string_key(key))
            {
                // An interned key spells its atom: no decoding, one lookup.
                name = spelling;
                VmPropertyKey::Atom(crate::property_atom::AtomizedPropertyKey::new(
                    crate::property_atom::PropertyAtom::new(atom),
                    &name,
                ))
            } else {
                name = if let Some(key) = idx_value.as_string(&self.gc_heap) {
                    key.to_key_spelling(&self.gc_heap).into()
                } else if let Some(n) = idx_value.as_number() {
                    n.to_display_string().into()
                } else {
                    return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
                };
                // Atomized once for the whole prototype walk.
                VmPropertyKey::Atom(self.atomized_key(&name))
            };
            match self.ordinary_get_value(
                stack,
                Some(context),
                Value::object(obj),
                recv,
                &key,
                0,
            )? {
                VmGetOutcome::Value(value) => value,
                VmGetOutcome::InvokeGetter { getter } => self
                    .run_callable_sync_rooted(stack, Some(context), &getter, recv, SmallVec::new())
                    .map_err(CommittedValueError::completed_call)?,
            }
        } else if let Some(arr) = recv.as_array() {
            if let Some(index) = idx_value
                .as_number()
                .and_then(crate::array::index_from_number)
                && !crate::array::has_index_accessors(arr, &self.gc_heap)
                && crate::array::has_own_element(arr, &self.gc_heap, index)
            {
                crate::array::get(arr, &self.gc_heap, index)
            } else {
                let mut digits = itoa::Buffer::new();
                let key = if let Some(symbol) = idx_value.as_symbol(&self.gc_heap) {
                    VmPropertyKey::Symbol(symbol)
                } else if let Some(key) = idx_value.as_string(&self.gc_heap) {
                    VmPropertyKey::OwnedString(key.to_key_spelling(&self.gc_heap))
                } else if let Some(index) = idx_value.as_i32() {
                    // An integer key is spelled on the stack, not allocated.
                    VmPropertyKey::Atom(self.index_atomized_key(index, &mut digits))
                } else if let Some(number) = idx_value.as_number() {
                    VmPropertyKey::OwnedString(number.to_display_string())
                } else {
                    return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
                };
                match self.ordinary_get_value(stack, Some(context), recv, recv, &key, 0)? {
                    VmGetOutcome::Value(value) => value,
                    VmGetOutcome::InvokeGetter { getter } => self
                        .run_callable_sync_rooted(
                            stack,
                            Some(context),
                            &getter,
                            recv,
                            SmallVec::new(),
                        )
                        .map_err(CommittedValueError::completed_call)?,
                }
            }
        } else if recv.as_function().is_some() || recv.as_closure(&self.gc_heap).is_some() {
            // Computed keys walk the ordinary [[Get]] ladder like dotted
            // access: own slots (allocating a default `prototype`), then the
            // function's prototype chain.
            let key = if let Some(key) = idx_value.as_string(&self.gc_heap) {
                Some(VmPropertyKey::OwnedString(
                    key.to_key_spelling(&self.gc_heap),
                ))
            } else {
                idx_value
                    .as_symbol(&self.gc_heap)
                    .map(VmPropertyKey::Symbol)
            };
            if let Some(key) = key {
                match self.ordinary_get_value(stack, Some(context), recv, recv, &key, 0)? {
                    crate::VmGetOutcome::Value(v) => v,
                    crate::VmGetOutcome::InvokeGetter { getter } => {
                        let args: smallvec::SmallVec<[Value; 8]> = smallvec::SmallVec::new();
                        self.run_callable_sync_rooted(stack, Some(context), &getter, recv, args)
                            .map_err(CommittedValueError::completed_call)?
                    }
                }
            } else {
                return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
            }
        } else if recv.as_native_function().is_some() {
            // Computed string keys walk the same ordinary [[Get]]
            // ladder as dotted access (own props, then the
            // prototype_override chain down to %Function.prototype%) —
            // the old own-descriptor read made Object['toString']
            // undefined while Object.toString resolved.
            if let Some(key) = idx_value.as_string(&self.gc_heap) {
                let key = key.to_key_spelling(&self.gc_heap);
                let key = VmPropertyKey::OwnedString(key);
                match self.ordinary_get_value(stack, Some(context), recv, recv, &key, 0)? {
                    crate::VmGetOutcome::Value(v) => v,
                    crate::VmGetOutcome::InvokeGetter { getter } => {
                        let args: smallvec::SmallVec<[Value; 8]> = smallvec::SmallVec::new();
                        self.run_callable_sync_rooted(stack, Some(context), &getter, recv, args)
                            .map_err(CommittedValueError::completed_call)?
                    }
                }
            } else if let Some(sym) = idx_value.as_symbol(&self.gc_heap) {
                let key = VmPropertyKey::Symbol(sym);
                match self.ordinary_get_value(stack, Some(context), recv, recv, &key, 0)? {
                    crate::VmGetOutcome::Value(v) => v,
                    crate::VmGetOutcome::InvokeGetter { getter } => {
                        let args: smallvec::SmallVec<[Value; 8]> = smallvec::SmallVec::new();
                        self.run_callable_sync_rooted(stack, Some(context), &getter, recv, args)
                            .map_err(CommittedValueError::completed_call)?
                    }
                }
            } else {
                return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
            }
        } else if recv.as_bound_function().is_some() {
            // Same ladder for bound functions — own descriptor first,
            // then %Function.prototype% via the shared resolver.
            if let Some(key) = idx_value.as_string(&self.gc_heap) {
                let key = key.to_key_spelling(&self.gc_heap);
                let key = VmPropertyKey::OwnedString(key);
                match self.ordinary_get_value(stack, Some(context), recv, recv, &key, 0)? {
                    crate::VmGetOutcome::Value(v) => v,
                    crate::VmGetOutcome::InvokeGetter { getter } => {
                        let args: smallvec::SmallVec<[Value; 8]> = smallvec::SmallVec::new();
                        self.run_callable_sync_rooted(stack, Some(context), &getter, recv, args)
                            .map_err(CommittedValueError::completed_call)?
                    }
                }
            } else if let Some(sym) = idx_value.as_symbol(&self.gc_heap) {
                let key = VmPropertyKey::Symbol(sym);
                match self.ordinary_get_value(stack, Some(context), recv, recv, &key, 0)? {
                    crate::VmGetOutcome::Value(v) => v,
                    crate::VmGetOutcome::InvokeGetter { getter } => {
                        let args: smallvec::SmallVec<[Value; 8]> = smallvec::SmallVec::new();
                        self.run_callable_sync_rooted(stack, Some(context), &getter, recv, args)
                            .map_err(CommittedValueError::completed_call)?
                    }
                }
            } else {
                return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
            }
        } else if let Some(t) = recv.as_typed_array(&self.gc_heap) {
            if let Some(key) = idx_value.as_string(&self.gc_heap) {
                let name = key.to_key_spelling(&self.gc_heap);
                if let Some(n) = canonical_numeric_index_string(&name) {
                    match typed_array_valid_index(&t, &self.gc_heap, n) {
                        Some(idx) => t
                            .get(&mut self.gc_heap, idx)
                            .map_err(crate::oom_to_vm)
                            .map_err(CommittedValueError::JavaScript)?,
                        None => Value::undefined(),
                    }
                } else {
                    let mut value = Value::undefined();
                    let mut found = false;
                    if let Some(bag) = t.expando(&self.gc_heap)
                        && let Some(outcome) =
                            Self::expando_own_get_outcome(bag, &self.gc_heap, &name)
                    {
                        value = match outcome {
                            VmGetOutcome::Value(v) => v,
                            VmGetOutcome::InvokeGetter { getter } => {
                                let args: SmallVec<[Value; 8]> = SmallVec::new();
                                self.run_callable_sync_rooted(
                                    stack,
                                    Some(context),
                                    &getter,
                                    recv,
                                    args,
                                )
                                .map_err(CommittedValueError::completed_call)?
                            }
                        };
                        found = true;
                    }
                    if !found {
                        let direct =
                            binary::typed_array_prototype::load_property(&t, &self.gc_heap, &name);
                        value = if direct.is_undefined() {
                            let kind_name = t.kind().name();
                            self.load_from_constructor_prototype(
                                stack, context, kind_name, &recv, &name,
                            )?
                        } else {
                            direct
                        };
                    }
                    value
                }
            } else if let Some(n) = idx_value.as_number() {
                match crate::array::index_from_number(n) {
                    Some(idx) => match t.get_uint8_value(&self.gc_heap, idx) {
                        Some(value) => value,
                        None => t
                            .get(&mut self.gc_heap, idx)
                            .map_err(crate::oom_to_vm)
                            .map_err(CommittedValueError::JavaScript)?,
                    },
                    None => Value::undefined(),
                }
            } else if let Some(sym) = idx_value.as_symbol(&self.gc_heap) {
                let key = VmPropertyKey::Symbol(sym);
                match self.ordinary_get_value(stack, Some(context), recv, recv, &key, 0)? {
                    crate::VmGetOutcome::Value(v) => v,
                    crate::VmGetOutcome::InvokeGetter { getter } => {
                        let args: smallvec::SmallVec<[Value; 8]> = smallvec::SmallVec::new();
                        self.run_callable_sync_rooted(stack, Some(context), &getter, recv, args)
                            .map_err(CommittedValueError::completed_call)?
                    }
                }
            } else {
                return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
            }
        } else if let Some(s) = recv.as_string(&self.gc_heap) {
            // §10.4.3 String exotic [[GetOwnProperty]] — UTF-16 code
            // unit indexed access then String.prototype fallback.
            if let Some(key) = idx_value.as_string(&self.gc_heap) {
                let name = key.to_key_spelling(&self.gc_heap);
                self.load_string_primitive_property(stack, context, &recv, s, &name)?
            } else if let Some(n) = idx_value.as_number() {
                // §10.4.3.5 — every numeric index, in- or out-of-bounds,
                // goes through the one String [[Get]] funnel so OOB
                // reads return `undefined` (not the empty string) and
                // the prototype fallback stays consistent.
                let name = n.to_display_string();
                self.load_string_primitive_property(stack, context, &recv, s, &name)?
            } else if let Some(sym) = idx_value.as_symbol(&self.gc_heap) {
                let key = VmPropertyKey::Symbol(sym);
                let proto = self
                    .constructor_prototype_value("String")
                    .map_err(CommittedValueError::Fatal)?;
                if proto.is_nullish() {
                    Value::undefined()
                } else {
                    match self.ordinary_get_value(stack, Some(context), proto, recv, &key, 0)? {
                        crate::VmGetOutcome::Value(v) => v,
                        crate::VmGetOutcome::InvokeGetter { getter } => {
                            let args: smallvec::SmallVec<[Value; 8]> = smallvec::SmallVec::new();
                            self.run_callable_sync_rooted(stack, Some(context), &getter, recv, args)
                                .map_err(CommittedValueError::completed_call)?
                        }
                    }
                }
            } else {
                return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
            }
        } else if recv.as_regexp().is_some() {
            if let Some(key) = idx_value.as_string(&self.gc_heap) {
                // Computed string-key on RegExp: the ordinary [[Get]]
                // funnel owns expando, `lastIndex`, the prototype
                // override (cross-realm literals), and the observable
                // `%RegExp.prototype%` accessors — identical to the
                // static-key path.
                let name = key.to_key_spelling(&self.gc_heap);
                let key = VmPropertyKey::OwnedString(name);
                match self.ordinary_get_value(stack, Some(context), recv, recv, &key, 0)? {
                    crate::VmGetOutcome::Value(v) => v,
                    crate::VmGetOutcome::InvokeGetter { getter } => {
                        let args: smallvec::SmallVec<[Value; 8]> = smallvec::SmallVec::new();
                        self.run_callable_sync_rooted(stack, Some(context), &getter, recv, args)
                            .map_err(CommittedValueError::completed_call)?
                    }
                }
            } else if let Some(sym) = idx_value.as_symbol(&self.gc_heap) {
                let key = VmPropertyKey::Symbol(sym);
                match self.ordinary_get_value(stack, Some(context), recv, recv, &key, 0)? {
                    crate::VmGetOutcome::Value(v) => v,
                    crate::VmGetOutcome::InvokeGetter { getter } => {
                        let args: smallvec::SmallVec<[Value; 8]> = smallvec::SmallVec::new();
                        self.run_callable_sync_rooted(stack, Some(context), &getter, recv, args)
                            .map_err(CommittedValueError::completed_call)?
                    }
                }
            } else {
                return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
            }
        } else if recv.is_symbol() || recv.is_boolean() || recv.is_number() || recv.is_big_int() {
            // §7.1.18 ToObject — primitive receivers walk wrapper
            // prototype for string/symbol/number key access.
            let ctor_name = if recv.is_symbol() {
                "Symbol"
            } else if recv.is_boolean() {
                "Boolean"
            } else if recv.is_number() {
                "Number"
            } else {
                "BigInt"
            };
            let key = if let Some(sym) = idx_value.as_symbol(&self.gc_heap) {
                VmPropertyKey::Symbol(sym)
            } else if let Some(s) = idx_value.as_string(&self.gc_heap) {
                VmPropertyKey::OwnedString(s.to_key_spelling(&self.gc_heap))
            } else if let Some(n) = idx_value.as_number() {
                VmPropertyKey::OwnedString(n.to_display_string())
            } else {
                return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
            };
            let proto = self
                .constructor_prototype_value(ctor_name)
                .map_err(CommittedValueError::Fatal)?;
            if proto.is_nullish() {
                Value::undefined()
            } else {
                match self.ordinary_get_value(stack, Some(context), proto, recv, &key, 0)? {
                    crate::VmGetOutcome::Value(v) => v,
                    crate::VmGetOutcome::InvokeGetter { getter } => {
                        let args: smallvec::SmallVec<[Value; 8]> = smallvec::SmallVec::new();
                        self.run_callable_sync_rooted(stack, Some(context), &getter, recv, args)
                            .map_err(CommittedValueError::completed_call)?
                    }
                }
            }
        } else {
            // Remaining heap receivers — class constructors, proxies and every
            // family `get_walks_prototype_chain` names — resolve through the
            // generic value-level [[Get]] funnel, exactly as the interpreter
            // opcode routes them.
            let key = if let Some(sym) = idx_value.as_symbol(&self.gc_heap) {
                VmPropertyKey::Symbol(sym)
            } else if let Some(k) = idx_value.as_string(&self.gc_heap) {
                VmPropertyKey::OwnedString(k.to_key_spelling(&self.gc_heap))
            } else if let Some(n) = idx_value.as_number() {
                VmPropertyKey::OwnedString(n.to_display_string())
            } else {
                return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
            };
            match self.ordinary_get_value(stack, Some(context), recv, recv, &key, 0)? {
                crate::VmGetOutcome::Value(v) => v,
                crate::VmGetOutcome::InvokeGetter { getter } => {
                    let args: smallvec::SmallVec<[Value; 8]> = smallvec::SmallVec::new();
                    self.run_callable_sync_rooted(stack, Some(context), &getter, recv, args)
                        .map_err(CommittedValueError::completed_call)?
                }
            }
        };
        result = value;
        drop(roots);
        Ok(result)
    }

    /// §10.4.5.16 step 2 — convert a value being stored into a typed
    /// array with `ToBigInt` for BigInt element kinds and `ToNumber`
    /// otherwise (firing the operand's coercion and throwing for a
    /// Symbol / cross-numeric type), then narrow it to the element
    /// representation. The conversion runs before the index check.
    pub(crate) fn typed_array_coerce_element(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        kind: crate::binary::TypedArrayKind,
        value: Value,
    ) -> Result<Value, CommittedValueError> {
        let converted = if kind.is_bigint() {
            Value::big_int(crate::coerce::to_big_int_or_throw(
                self, stack, context, &value,
            )?)
        } else {
            Value::number(crate::coerce::to_number_or_throw(
                self, stack, context, &value,
            )?)
        };
        binary::dispatch::coerce_element_for_store(&mut self.gc_heap, kind, &converted)
            .map_err(CommittedValueError::JavaScript)
    }
}
