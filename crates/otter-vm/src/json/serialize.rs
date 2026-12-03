//! Spec-faithful `JSON.stringify` (§25.5.2) driven by a live
//! interpreter so user-observable hooks fire.
//!
//! The heap-only walker in [`super::stringify`] stays the fast path
//! for [`super::call`] callers that have no execution context. This
//! module implements the full abstract algorithm — `toJSON`
//! invocation, `ReplacerFunction` / `PropertyList`, wrapper-object
//! unwrapping, accessor-aware `[[Get]]`, and `IsArray` over proxy
//! chains — for the native `JSON.stringify` entry point.
//!
//! # Contents
//! - [`Interpreter::json_stringify_spec`] — §25.5.2.1 entry.
//! - `serialize_json_property` — §25.5.2.2 SerializeJSONProperty.
//! - `serialize_json_object` / `serialize_json_array` — §25.5.2.4/.5.
//!
//! # Invariants
//! - Plain reviver objects and stringify wrappers use the canonical handle
//!   scope; their incoming leaves are parked before collecting preparation.
//! - **Cycle / depth guard.** `state.stack` holds the identity
//!   root index of every container currently being serialised.
//!   Revisiting one raises a `TypeError`; exceeding
//!   [`MAX_NESTING_DEPTH`] does too, which also bounds host-stack
//!   recursion.
//! - **Diagnostic parity.** Cyclic and BigInt failures reuse the
//!   exact messages the heap-only path emits so existing runtime
//!   assertions keep matching.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-json.stringify>

use crate::ValueWindow;
use crate::native_abi::CommittedValueError;
use smallvec::{SmallVec, smallvec};

use super::MAX_NESTING_DEPTH;
use super::serialize_keys::MemberList;
use crate::number::NumberValue;
use crate::object;
use crate::string::JsString;
use crate::{ActivationStack, ExecutionContext, Interpreter, Value, VmError};

const CYCLIC_MESSAGE: &str = "JSON.stringify cannot serialize cyclic structures.";
const BIGINT_MESSAGE: &str = "JSON.stringify cannot serialize BigInt values.";

/// §25.5.2.2 step 4 wrapper classification.
enum WrapperKind {
    None,
    Number,
    String,
    Boolean(bool),
    BigInt(crate::bigint::BigIntValue),
}

/// Mutable serialisation state threaded through the recursion.
#[derive(Default)]
struct JsonState {
    /// Existing traced holder slots, including across reentrant moving GC.
    stack: SmallVec<[usize; 8]>,
    /// `gap` — the indent unit (§25.5.2.1 steps 6–9).
    gap: String,
    /// Current cumulative indentation.
    indent: String,
    /// `PropertyList` from an array replacer (§25.5.2.1 step 5).
    property_list: Option<Vec<String>>,
    /// Scratch-root index of the `ReplacerFunction` (when the replacer
    /// is callable). Held on the interpreter's root stack rather than
    /// inline so a scavenge during traversal can't strand it.
    replacer_root: Option<usize>,
}

/// Resolved enumerable member list for one object container.
enum KeySource {
    /// Ordinary fast path: a hidden-class-cached `(name, flat slot)` list
    /// shared (via `Rc`) across every object of the same shape, plus the
    /// shape id used to re-validate the holder before each direct slot read.
    Fast(MemberList, object::ShapeId),
    /// Observable/replacer path: owned key names read through `[[Get]]`.
    Slow(Vec<String>),
}

impl KeySource {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Fast(list, _) => list.len(),
            Self::Slow(keys) => keys.len(),
        }
    }

    #[inline]
    fn fast_shape(&self) -> Option<object::ShapeId> {
        match self {
            Self::Fast(_, sid) => Some(*sid),
            Self::Slow(_) => None,
        }
    }

    /// `(key name, direct slot offset)` for member `i`. The slot offset is
    /// present only on the fast path (the slow path always re-reads via
    /// `[[Get]]`).
    #[inline]
    fn entry(&self, i: usize) -> (&str, Option<u16>) {
        match self {
            Self::Fast(list, _) => (&list[i].name, Some(list[i].slot)),
            Self::Slow(keys) => (keys[i].as_str(), None),
        }
    }
}

impl Interpreter {
    /// §25.5.2.1 `JSON.stringify(value, replacer, space)`.
    ///
    /// Returns `Value::undefined()` when the root serialises to
    /// nothing (e.g. a function or `undefined`).
    pub(crate) fn json_stringify_spec(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        let value = args.first().copied().unwrap_or_else(Value::undefined);
        let replacer = args.get(1).copied().unwrap_or_else(Value::undefined);
        let space = args.get(2).copied().unwrap_or_else(Value::undefined);

        let mut state = JsonState::default();

        // Park the input value across replacer classification and gap
        // derivation — both can allocate (and a property-list replacer
        // or a `space` wrapper's `valueOf` can scavenge). `value_root`
        // is the bottom of this call's scratch-root region.
        let value_root = self.json_root_push(value);
        let space_root = self.json_root_push(space);
        let result: Result<(bool, String), CommittedValueError> = (|| {
            // §25.5.2.1 steps 4–5 — classify the replacer argument.
            if replacer.is_object_type() {
                if replacer.is_callable() {
                    state.replacer_root = Some(self.json_root_push(replacer));
                } else if self
                    .is_array(&replacer)
                    .map_err(CommittedValueError::JavaScript)?
                {
                    state.property_list =
                        Some(self.json_build_property_list(stack, context, &replacer)?);
                }
            }

            // §25.5.2.1 steps 6–9 — derive `gap` from `space`.
            state.gap = self.json_gap(stack, context, &self.json_root_get(space_root))?;

            // Only the replacer function can observe the top-level holder as
            // its receiver. Its own data property already contains the input.
            let holder_root = if state.replacer_root.is_some() {
                let wrapper = self
                    .json_make_wrapper(self.json_root_get(value_root))
                    .map_err(CommittedValueError::JavaScript)?;
                Some(self.json_root_push(Value::object(wrapper)))
            } else {
                None
            };
            let mut buffer = String::with_capacity(self.json_stringify_capacity_hint);
            let wrote = self.serialize_json_property_rooted_into(
                stack,
                context,
                &mut state,
                "",
                holder_root,
                value_root,
                &mut buffer,
            )?;
            Ok((wrote, buffer))
        })();
        // Release this call's scratch roots (value + any replacer) on
        // success and every abrupt completion.
        self.json_root_pop_to(value_root);
        let (wrote, buffer) = result?;

        if wrote {
            // Pre-size the next stringify from this one's output length so a
            // repeated call on similarly-shaped data never re-grows from empty.
            self.json_stringify_capacity_hint = buffer.len();
            let s = JsString::from_str(&buffer, self.gc_heap_mut())
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
            Ok(Value::string(s))
        } else {
            Ok(Value::undefined())
        }
    }

    /// §25.5.1 steps 7–9 — apply a callable `reviver` to a freshly
    /// parsed value. Builds the `{ "": unfiltered }` root holder and
    /// runs InternalizeJSONProperty from there. `source` is the
    /// `context.source` span tree for the parsed text (the
    /// `json-parse-with-source` proposal); `None` disables it.
    pub(crate) fn json_internalize_root(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        unfiltered: Value,
        reviver: Value,
        source: Option<&crate::json::parse::SourceNode>,
    ) -> Result<Value, CommittedValueError> {
        let base_root = self.json_root_push(unfiltered);
        let reviver_root = self.json_root_push(reviver);
        let result = (|| {
            let root = self
                .json_make_wrapper(self.json_root_get(base_root))
                .map_err(CommittedValueError::JavaScript)?;
            self.internalize_json_property(
                stack,
                context,
                Value::object(root),
                "",
                reviver_root,
                source,
            )
        })();
        self.json_root_pop_to(base_root);
        result
    }

    /// §25.5.1.1 InternalizeJSONProperty(holder, name, reviver).
    fn internalize_json_property(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        holder: Value,
        name: &str,
        reviver_root: usize,
        source: Option<&crate::json::parse::SourceNode>,
    ) -> Result<Value, CommittedValueError> {
        // `holder` and `value` are parked on the scratch root stack: every
        // recursive revive, the reviver context build, the key-argument
        // string, and the reviver call below can scavenge, and reading or
        // writing through a moved handle would touch freed heap. Each step
        // re-reads from the slot.
        let holder_root = self.json_root_push(holder);
        let result = (|| {
            let value0 = self.get_property_value_for_call(
                stack,
                context,
                self.json_root_get(holder_root),
                name,
            )?;
            let value_root = self.json_root_push(value0);

            if self.json_root_get(value_root).is_object_type() {
                if self
                    .is_array(&self.json_root_get(value_root))
                    .map_err(CommittedValueError::JavaScript)?
                {
                    let len = self.json_length(stack, context, &self.json_root_get(value_root))?;
                    for index in 0..len {
                        let key = index.to_string();
                        let child = source.and_then(|s| s.array_child(index));
                        self.internalize_one(
                            stack,
                            context,
                            self.json_root_get(value_root),
                            &key,
                            reviver_root,
                            child,
                        )?;
                    }
                } else {
                    // EnumerableOwnPropertyNames is snapshotted up front so
                    // a reviver mutating later siblings cannot perturb the
                    // key set already chosen (§25.5.1.1 step 2.c.i).
                    let keys = self.json_enumerable_string_keys(
                        stack,
                        context,
                        &self.json_root_get(value_root),
                    )?;
                    for key in keys {
                        let child = source.and_then(|s| s.object_child(&key));
                        self.internalize_one(
                            stack,
                            context,
                            self.json_root_get(value_root),
                            &key,
                            reviver_root,
                            child,
                        )?;
                    }
                }
            }

            // §25.5.1.1 — the reviver receives a `context` object whose
            // own `source` property is present only for primitive leaves. Park
            // every reviver argument so a later argument's allocation cannot
            // dangle an earlier one before the call assembles them.
            let name_arg = self
                .json_key_value(name)
                .map_err(CommittedValueError::JavaScript)?;
            let name_root = self.json_root_push(name_arg);
            let context_obj = self
                .json_make_reviver_context(self.json_root_get(value_root), source)
                .map_err(CommittedValueError::JavaScript)?;
            let context_root = self.json_root_push(context_obj);
            let args: SmallVec<[Value; 8]> = smallvec![
                self.json_root_get(name_root),
                self.json_root_get(value_root),
                self.json_root_get(context_root),
            ];
            let holder = self.json_root_get(holder_root);
            let reviver = self.json_root_get(reviver_root);
            self.run_callable_sync_rooted(stack, Some(context), &reviver, holder, args)
                .map_err(CommittedValueError::completed_call)
        })();
        self.json_root_pop_to(holder_root);
        result
    }

    /// Build the reviver `context` object: a plain `%Object.prototype%`
    /// object carrying an own `source` data property when `value` is a
    /// primitive leaf with recorded source text.
    fn json_make_reviver_context(
        &mut self,
        value: Value,
        source: Option<&crate::json::parse::SourceNode>,
    ) -> Result<Value, VmError> {
        // Root the leaf before allocating the context object; that first
        // allocation can itself collect.
        let value_root = self.json_root_push(value);
        let result = (|| {
            let obj = self.json_make_plain_object()?;
            let obj_root = self.json_root_push(Value::object(obj));
            if !self.json_root_get(value_root).is_object_type()
                && let Some(src) = source.and_then(|s| s.source())
            {
                // The `source` text applies only while the leaf still holds
                // its originally parsed value; a reviver that forward-
                // replaces a slot makes the new value source-less. Compare
                // against the re-parsed token via SameValue.
                let still_original = match crate::json::parse::parse(src, self.gc_heap_mut()) {
                    Ok(parsed) => {
                        let leaf = self.json_root_get(value_root);
                        crate::abstract_ops::same_value(&leaf, &parsed, self.gc_heap())
                    }
                    Err(crate::json::ParseError::OutOfMemory(error)) => return Err(error.into()),
                    Err(crate::json::ParseError::Syntax { .. }) => false,
                };
                if still_original {
                    let js = JsString::from_str(src, self.gc_heap_mut())?;
                    let mut obj_now = self
                        .json_root_get(obj_root)
                        .as_object()
                        .expect("rooted reviver context object");
                    self.create_data_property(&mut obj_now, "source", Value::string(js))?;
                }
            }
            Ok(self.json_root_get(obj_root))
        })();
        self.json_root_pop_to(value_root);
        result
    }

    /// Allocate an empty `%Object.prototype%`-backed object.
    fn json_make_plain_object(&mut self) -> Result<object::JsObject, VmError> {
        self.with_handle_scope(|this, scope| {
            let object = this.scoped_object(scope)?;
            this.escape_scoped(object)
                .as_object()
                .ok_or(VmError::TypeMismatch)
        })
    }

    /// One key of InternalizeJSONProperty: recurse, then Delete on
    /// `undefined` or CreateDataProperty otherwise (§25.5.1.1 step
    /// 2.b/2.c).
    fn internalize_one(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        holder: Value,
        key: &str,
        reviver_root: usize,
        source: Option<&crate::json::parse::SourceNode>,
    ) -> Result<(), CommittedValueError> {
        // The recursive revive moves the heap; root `holder` so the define /
        // delete below targets the live object, not a stale handle.
        let holder_root = self.json_root_push(holder);
        let result = (|| {
            let new_element = self.internalize_json_property(
                stack,
                context,
                self.json_root_get(holder_root),
                key,
                reviver_root,
                source,
            )?;
            let property_key = crate::VmPropertyKey::OwnedString(key.to_string());
            if new_element.is_undefined() {
                let holder = self.json_root_get(holder_root);
                self.ordinary_delete_value(stack, context, holder, &property_key, 0)?;
            } else {
                // Park the revived value across the define's transition allocation.
                let elem_root = self.json_root_push(new_element);
                let holder = self.json_root_get(holder_root);
                let descriptor = object::PartialPropertyDescriptor {
                    value: Some(self.json_root_get(elem_root)),
                    writable: Some(true),
                    enumerable: Some(true),
                    configurable: Some(true),
                    ..object::PartialPropertyDescriptor::default()
                };
                self.define_own_property_value(stack, context, &holder, &property_key, descriptor)?;
            }
            Ok(())
        })();
        self.json_root_pop_to(holder_root);
        result
    }

    /// §25.5.2.2 SerializeJSONProperty(key, holder).
    /// SerializeJSONProperty, appending the rendered text directly into
    /// `out` and returning whether anything was written (`false` =
    /// undefined / function / symbol, i.e. the property is omitted). The
    /// single shared `out` buffer replaces the previous per-node `String`
    /// allocation + parent-level `join`, which dominated `JSON.stringify`.
    fn serialize_json_property_into(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        state: &mut JsonState,
        key: &str,
        holder: Value,
        out: &mut String,
    ) -> Result<bool, CommittedValueError> {
        // step 1 — value = ? Get(holder, key).
        // `holder` and the evolving `value` are parked on the scratch
        // root stack so the JS-string allocations below (key arguments,
        // `[[OwnPropertyKeys]]` names) — or a user getter / `toJSON` /
        // replacer — can trigger a scavenge without leaving us
        // dereferencing a moved object. Each step re-reads from the slot.
        let holder_root = self.json_root_push(holder);
        let rendered = (|| {
            let value0 = self.get_property_value_for_call(
                stack,
                context,
                self.json_root_get(holder_root),
                key,
            )?;
            let value_root = self.json_root_push(value0);
            self.serialize_json_property_rooted_into(
                stack,
                context,
                state,
                key,
                Some(holder_root),
                value_root,
                out,
            )
        })();
        // Restore the strict-stack invariant regardless of outcome.
        self.json_root_pop_to(holder_root);
        rendered
    }

    /// Fast-path SerializeJSONProperty when the step-1 value is already in
    /// hand (read directly from the holder's data slot under a validated
    /// shape), skipping the `Get(holder, key)`. `holder_root` is the holder's
    /// scratch-root index (used only if a replacer is active — never on this
    /// path, but threaded for parity). Behaviour is otherwise identical to
    /// [`Self::serialize_json_property_into`].
    fn serialize_json_known_value_into(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        state: &mut JsonState,
        key: &str,
        holder_root: usize,
        value: Value,
        out: &mut String,
    ) -> Result<bool, CommittedValueError> {
        if state.replacer_root.is_none()
            && let Some(rendered) = render_json_primitive(value, self.gc_heap(), out)
        {
            return Ok(rendered);
        }
        let value_root = self.json_root_push(value);
        let rendered = self.serialize_json_property_rooted_into(
            stack,
            context,
            state,
            key,
            Some(holder_root),
            value_root,
            out,
        );
        self.json_root_pop_to(value_root);
        rendered
    }

    /// Body of SerializeJSONProperty once `holder` (`holder_root`) and
    /// the step-1 value (`value_root`) are parked on the scratch root
    /// stack. Reads both back through their slots after every call that
    /// can allocate, so a mid-serialization scavenge never strands a
    /// stale copy.
    fn serialize_json_property_rooted_into(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        state: &mut JsonState,
        key: &str,
        holder_root: Option<usize>,
        value_root: usize,
        out: &mut String,
    ) -> Result<bool, CommittedValueError> {
        // step 2 — invoke `toJSON` when present and callable.
        let value = self.json_root_get(value_root);
        if state.replacer_root.is_none()
            && state.property_list.is_none()
            && state.gap.is_empty()
            && let Some(obj) = value.as_object()
            && self.serialize_plain_record(obj, state, out)
        {
            return Ok(true);
        }
        if value.is_object_type() || value.is_big_int() {
            let to_json = self.get_property_value_for_call(stack, context, value, "toJSON")?;
            if to_json.is_callable() {
                let to_json_root = self.json_root_push(to_json);
                let key_arg = self
                    .json_key_value(key)
                    .map_err(CommittedValueError::JavaScript)?;
                let args: SmallVec<[Value; 8]> = smallvec![key_arg];
                let receiver = self.json_root_get(value_root);
                let to_json = self.json_root_get(to_json_root);
                let next = self
                    .run_callable_sync_rooted(stack, Some(context), &to_json, receiver, args)
                    .map_err(CommittedValueError::completed_call)?;
                self.json_root_pop_to(to_json_root);
                self.json_root_set(value_root, next);
            }
        }

        // step 3 — apply the replacer function.
        if let Some(replacer_root) = state.replacer_root {
            let key_arg = self
                .json_key_value(key)
                .map_err(CommittedValueError::JavaScript)?;
            let args: SmallVec<[Value; 8]> = smallvec![key_arg, self.json_root_get(value_root)];
            let holder = self.json_root_get(holder_root.expect("root holder for the replacer"));
            let replacer = self.json_root_get(replacer_root);
            let next = self
                .run_callable_sync_rooted(stack, Some(context), &replacer, holder, args)
                .map_err(CommittedValueError::completed_call)?;
            self.json_root_set(value_root, next);
        }

        let mut value = self.json_root_get(value_root);

        // step 4 — unwrap Number / String / Boolean / BigInt wrappers.
        // [[NumberData]] / [[StringData]] coerce through ToNumber /
        // ToString so a user `valueOf` / `toString` / `@@toPrimitive`
        // fires; [[BooleanData]] / [[BigIntData]] take the raw slot.
        if let Some(obj) = value.as_object() {
            let kind = {
                let heap = self.gc_heap();
                if object::number_data(obj, heap).is_some() {
                    WrapperKind::Number
                } else if object::string_data(obj, heap).is_some() {
                    WrapperKind::String
                } else if let Some(b) = object::boolean_data(obj, heap) {
                    WrapperKind::Boolean(b)
                } else {
                    object::bigint_data(obj, heap).map_or(WrapperKind::None, WrapperKind::BigInt)
                }
            };
            match kind {
                WrapperKind::Number => {
                    value = Value::number(self.coerce_to_number(stack, context, &value)?)
                }
                WrapperKind::String => {
                    let s = self.coerce_to_string(stack, context, &value)?;
                    let js = JsString::from_str(&s, self.gc_heap_mut())
                        .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
                    value = Value::string(js);
                }
                WrapperKind::Boolean(b) => value = Value::boolean(b),
                WrapperKind::BigInt(bi) => value = Value::big_int(bi),
                WrapperKind::None => {}
            }
        }

        // §25.5.3 — an object carrying [[IsRawJSON]] serialises to its
        // own `"rawJSON"` text verbatim (no quoting, no recursion).
        if let Some(obj) = value.as_object()
            && object::is_raw_json(obj, self.gc_heap())
        {
            let raw = self.get_property_value_for_call(stack, context, value, "rawJSON")?;
            if let Some(s) = raw.as_string(self.gc_heap()) {
                out.push_str(&s.to_lossy_string(self.gc_heap()));
                return Ok(true);
            }
        }

        // steps 5–12 — render by type.
        if let Some(rendered) = render_json_primitive(value, self.gc_heap(), out) {
            return Ok(rendered);
        }
        if value.is_big_int() {
            return Err(CommittedValueError::JavaScript(
                self.err_type((BIGINT_MESSAGE.to_string()).into()),
            ));
        }
        // step 11 — Object that is not callable.
        if value.is_object_type() && !value.is_callable() {
            if self
                .is_array(&value)
                .map_err(CommittedValueError::JavaScript)?
            {
                self.serialize_json_array_into(stack, context, state, value, out)?;
            } else {
                self.serialize_json_object_into(stack, context, state, value, out)?;
            }
            return Ok(true);
        }
        // undefined / function / symbol → omitted.
        Ok(false)
    }

    /// Write an ordinary, hook-free record of scalar values under one layout
    /// guard. No JS or GC can intervene while its data slots are borrowed.
    /// An object-valued member leaves the full property algorithm at entry.
    fn serialize_plain_record(
        &mut self,
        obj: object::JsObject,
        state: &JsonState,
        out: &mut String,
    ) -> bool {
        let Some(members) = self.plain_json_members(obj) else {
            return false;
        };
        let heap = &self.gc_heap;
        if state.stack.len() >= MAX_NESTING_DEPTH
            || state
                .stack
                .iter()
                .any(|&root| self.json_root_get(root) == Value::object(obj))
        {
            return false;
        }
        object::plain_record::with_slots(obj, heap, |read| render_record(&members, read, heap, out))
    }

    /// Resolve member order and the absence of toJSON on the receiver and its
    /// live Object prototype. No JavaScript runs while these proofs are reused.
    fn plain_json_members(&mut self, obj: object::JsObject) -> Option<MemberList> {
        let heap = &self.gc_heap;
        let intrinsic = self.realm_intrinsics.object_prototype();
        let Some((layout, parent)) = object::plain_record::layout(obj, heap, intrinsic) else {
            return None;
        };
        let Some(members) = self.json_member_cache.get(layout) else {
            return None;
        };
        let parent_id = parent.map_or(object::ShapeId::UNASSIGNED, |p| object::shape_id(p, heap));
        if !self.json_member_cache.hook_free(layout, parent_id) {
            if object::get_own_descriptor(obj, heap, "toJSON").is_some()
                || parent.is_some_and(|proto| {
                    object::prototype_value(proto, heap).is_some()
                        || object::get_own_descriptor(proto, heap, "toJSON").is_some()
                })
            {
                return None;
            }
            self.json_member_cache.note_hook_free(layout, parent_id);
        }
        Some(members)
    }

    /// Emit the initial run of ordinary scalar records under a single dense
    /// array borrow. The general loop continues at the first observable element.
    fn serialize_record_prefix(
        &mut self,
        state: &JsonState,
        array: crate::JsArray,
        out: &mut String,
    ) -> usize {
        if state.replacer_root.is_some()
            || state.property_list.is_some()
            || !state.gap.is_empty()
            || state.stack.len() >= MAX_NESTING_DEPTH
        {
            return 0;
        }
        let Some(first) = crate::array::own_data_element_without_accessors(array, &self.gc_heap, 0)
            .and_then(|value| value.as_object())
        else {
            return 0;
        };
        let Some(members) = self.plain_json_members(first) else {
            return 0;
        };
        let heap = &self.gc_heap;
        let shape = object::keyed_shape(first, heap);
        crate::array::with_plain_dense_values(array, heap, |values| {
            let mut count = 0;
            for value in values {
                let Some(obj) = value.as_object() else {
                    break;
                };
                if state
                    .stack
                    .iter()
                    .any(|&root| self.json_root_get(root) == value)
                {
                    break;
                }
                let mark = out.len();
                if count > 0 {
                    out.push(',');
                }
                if object::plain_record::with_inline_layout(obj, heap, shape, |slots| {
                    render_record(
                        &members,
                        |slot| slots.get(usize::from(slot)).copied(),
                        heap,
                        out,
                    )
                }) != Some(true)
                {
                    out.truncate(mark);
                    break;
                }
                count += 1;
            }
            count
        })
        .unwrap_or(0)
    }

    /// §25.5.2.4 SerializeJSONObject(value), appending into `out`.
    fn serialize_json_object_into(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        state: &mut JsonState,
        value: Value,
        out: &mut String,
    ) -> Result<(), CommittedValueError> {
        let value_root = self
            .json_enter(state, value)
            .map_err(CommittedValueError::JavaScript)?;
        // Park the container: `json_enumerable_string_keys` mints a
        // `JsString` per key and each property may recurse, so a
        // scavenge can move `value` mid-loop. Re-read from the slot.
        let stepback = state.indent.clone();
        let result = (|| {
            // Each entry is `(key, Some(slot))` for the fast path (read the value
            // straight from its flat data slot, re-validating the shape per key) or
            // `(key, None)` for the observable `[[Get]]` path. The fast path applies
            // only to an ordinary object with a replacer-free key list and no
            // enumerable accessors; everything else (replacer property list, proxy /
            // typed array / module namespace / String wrapper, any enumerable
            // getter) keeps the spec `[[Get]]` per key.
            // Resolve this container's enumerable member list. The fast object
            // path caches the (name, slot) list by hidden class so a homogeneous
            // array clones each key name once per stringify rather than per
            // element; the slow path keeps the observable `[[Get]]` key order.
            let keys: KeySource = match &state.property_list {
                Some(list) => KeySource::Slow(list.clone()),
                None => {
                    let v = self.json_root_get(value_root);
                    let heap = self.gc_heap();
                    let fast = v.as_object().filter(|obj| {
                        v.as_proxy().is_none()
                            && v.as_typed_array(heap).is_none()
                            && object::module_namespace_env(*obj, heap).is_none()
                            && object::string_data(*obj, heap).is_none()
                    });
                    let layout = fast.and_then(|obj| {
                        let sid = object::shape_id(obj, self.gc_heap());
                        let list = if let Some(list) = self.json_member_cache.get(sid) {
                            list
                        } else {
                            let offsets = object::with_properties(obj, self.gc_heap(), |p| {
                                p.enumerable_string_data_offsets()
                            })?;
                            self.json_member_cache.remember(sid, offsets)
                        };
                        Some(KeySource::Fast(list, sid))
                    });
                    match layout {
                        Some(keys) => keys,
                        None => {
                            let keys = self.json_enumerable_string_keys(stack, context, &v)?;
                            KeySource::Slow(keys)
                        }
                    }
                }
            };
            let fast_shape = keys.fast_shape();
            let key_count = keys.len();

            state.indent.push_str(&state.gap);

            out.push('{');
            let mut any = false;
            for entry_idx in 0..key_count {
                let (key, fast_slot) = keys.entry(entry_idx);
                let holder = self.json_root_get(value_root);
                // Tentatively write this member's separator + key prefix, then
                // its value; if the property is omitted, rewind `out` to undo
                // the prefix so no stray comma/key survives.
                let mark = out.len();
                if any {
                    out.push(',');
                }
                if !state.gap.is_empty() {
                    out.push('\n');
                    out.push_str(&state.indent);
                }
                if let KeySource::Fast(list, _) = &keys {
                    out.push_str(&list[entry_idx].prefix);
                } else {
                    quote_json_string_str_into(key, out);
                    out.push(':');
                }
                if !state.gap.is_empty() {
                    out.push(' ');
                }
                // Fast path: read the value directly from its data slot, but only
                // while the holder's live shape still matches the one enumerated
                // above (a nested `toJSON` could have mutated the holder). On any
                // mismatch fall back to the observable `[[Get]]`, so behaviour is
                // identical to the spec path.
                let fast_value = match fast_slot {
                    Some(slot) => holder
                        .as_object()
                        .filter(|o| Some(object::shape_id(*o, self.gc_heap())) == fast_shape)
                        .map(|o| object::data_value_at(o, self.gc_heap(), slot)),
                    None => None,
                };
                let rendered = match fast_value {
                    Some(value) => self.serialize_json_known_value_into(
                        stack, context, state, key, value_root, value, out,
                    )?,
                    None => {
                        self.serialize_json_property_into(stack, context, state, key, holder, out)?
                    }
                };
                if rendered {
                    any = true;
                } else {
                    out.truncate(mark);
                }
            }
            if any && !state.gap.is_empty() {
                out.push('\n');
                out.push_str(&stepback);
            }
            out.push('}');
            Ok(())
        })();

        state.indent = stepback;
        self.json_root_pop_to(value_root);
        state.stack.pop();
        result
    }

    /// §25.5.2.5 SerializeJSONArray(value), appending into `out`.
    fn serialize_json_array_into(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        state: &mut JsonState,
        value: Value,
        out: &mut String,
    ) -> Result<(), CommittedValueError> {
        let value_root = self
            .json_enter(state, value)
            .map_err(CommittedValueError::JavaScript)?;
        // Park the container so per-index recursion (which allocates
        // index-key strings and may scavenge) can't strand a stale copy.
        let stepback = state.indent.clone();
        let result = (|| {
            let len = {
                let v = self.json_root_get(value_root);
                self.json_length(stack, context, &v)?
            };
            state.indent.push_str(&state.gap);

            out.push('[');
            let prefix = self
                .json_root_get(value_root)
                .as_array()
                .map_or(0, |array| self.serialize_record_prefix(state, array, out));
            for index in prefix..len {
                if index > 0 {
                    out.push(',');
                }
                if !state.gap.is_empty() {
                    out.push('\n');
                    out.push_str(&state.indent);
                }
                let mut index_buf = itoa::Buffer::new();
                let key = index_buf.format(index);
                let holder = self.json_root_get(value_root);
                // Fast path: read the element straight from the dense vector,
                // skipping the per-index `Get(holder, ToString(index))` string-keyed
                // property lookup. `own_data_element_without_accessors` returns the
                // own element only when the array has no indexed accessors and the
                // slot is a present (non-hole) value — so the read is identical to
                // `[[Get]]` and the prototype chain is never consulted. A hole,
                // accessor, sparse miss, or active array-form replacer falls back to
                // the observable path (which handles hole -> inherited / `null`).
                let fast_value = if state.property_list.is_none() {
                    holder.as_array().and_then(|arr| {
                        crate::array::own_data_element_without_accessors(arr, self.gc_heap(), index)
                    })
                } else {
                    None
                };
                let rendered = match fast_value {
                    Some(value) => self.serialize_json_known_value_into(
                        stack, context, state, key, value_root, value, out,
                    )?,
                    // §25.5.2.5 — an omitted element serialises as `null`.
                    None => {
                        self.serialize_json_property_into(stack, context, state, key, holder, out)?
                    }
                };
                if !rendered {
                    out.push_str("null");
                }
            }
            if len > 0 && !state.gap.is_empty() {
                out.push('\n');
                out.push_str(&stepback);
            }
            out.push(']');
            Ok(())
        })();

        state.indent = stepback;
        self.json_root_pop_to(value_root);
        state.stack.pop();
        result
    }

    /// Keep the current container in the same traced slot used to read its
    /// children. A getter or nested replacer may move any ancestor.
    fn json_enter(&mut self, state: &mut JsonState, value: Value) -> Result<usize, VmError> {
        if state.stack.len() >= MAX_NESTING_DEPTH {
            return Err(self
                .err_type((format!("JSON nesting exceeded {MAX_NESTING_DEPTH} levels.")).into()));
        }
        if state
            .stack
            .iter()
            .any(|&root| self.json_root_get(root) == value)
        {
            return Err(self.err_type((CYCLIC_MESSAGE.to_string()).into()));
        }
        let root = self.json_root_push(value);
        state.stack.push(root);
        Ok(root)
    }

    /// §7.3.18 LengthOfArrayLike(value) for the array branch.
    fn json_length(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        value: &Value,
    ) -> Result<usize, CommittedValueError> {
        if let Some(arr) = value.as_array() {
            return Ok(crate::array::len(arr, self.gc_heap()));
        }
        let len_val = self.get_property_value_for_call(stack, context, *value, "length")?;
        crate::coerce::to_length_or_throw(self, stack, context, &len_val)
    }

    /// EnumerableOwnPropertyNames(value, key) restricted to string
    /// keys (§25.5.2.4 step 5). Symbol keys are skipped; non-
    /// enumerable keys are filtered out.
    fn json_enumerable_string_keys(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        value: &Value,
    ) -> Result<Vec<String>, CommittedValueError> {
        // Fast path — an ordinary object's enumerable own string keys
        // are read straight from its property table as Rust strings, in
        // ordinary own-key order. This skips both the per-key `JsString`
        // allocation and the per-key `[[GetOwnProperty]]` lookup of the
        // spec path; crucially it allocates nothing, so it can't trigger
        // a scavenge that would strand the container mid-enumeration.
        // Exotics with a custom `[[OwnPropertyKeys]]` / key order
        // (proxy, typed array, module namespace, String wrapper) keep
        // the spec path below.
        if let Some(obj) = value.as_object()
            && value.as_proxy().is_none()
            && value.as_typed_array(self.gc_heap()).is_none()
            && object::module_namespace_env(obj, self.gc_heap()).is_none()
            && object::string_data(obj, self.gc_heap()).is_none()
        {
            let keys = object::with_properties(obj, self.gc_heap(), |p| {
                p.enumerable_keys()
                    .map(str::to_string)
                    .collect::<Vec<String>>()
            });
            return Ok(keys);
        }

        // Spec path for exotic objects. `own_property_keys_value` mints a
        // `JsString` per key (which can scavenge), so the container is
        // parked and re-read from its root slot before each descriptor
        // lookup instead of dereferencing a possibly-moved copy.
        let value_root = self.json_root_push(*value);
        let result = (|| {
            let keys = {
                let v = self.json_root_get(value_root);
                self.own_property_keys_value(stack, context, &v)?
            };
            let key_roots: Vec<usize> = keys
                .into_iter()
                .map(|key| self.json_root_push(key))
                .collect();
            let mut out = Vec::with_capacity(key_roots.len());
            for key_root in key_roots {
                if self.json_root_get(key_root).is_symbol() {
                    continue;
                }
                let holder = self.json_root_get(value_root);
                let key = self.json_root_get(key_root);
                let desc =
                    self.get_own_property_descriptor_for_value(stack, context, holder, Some(&key))?;
                if desc.is_some_and(|d| d.enumerable()) {
                    let key = self.json_root_get(key_root);
                    let s = key
                        .as_string(self.gc_heap())
                        .map(|js| js.to_key_spelling(self.gc_heap()))
                        .unwrap_or_else(|| key.display_string(self.gc_heap()));
                    out.push(s);
                }
            }
            Ok(out)
        })();
        self.json_root_pop_to(value_root);
        result
    }

    /// Build the deduplicated `PropertyList` from an array replacer
    /// (§25.5.2.1 step 5.b.iii). Each item contributes a key when it
    /// is a String / Number (or their wrapper objects).
    fn json_build_property_list(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        replacer: &Value,
    ) -> Result<Vec<String>, CommittedValueError> {
        let replacer_root = self.json_root_push(*replacer);
        let result = (|| {
            let len = self.json_length(stack, context, &self.json_root_get(replacer_root))?;
            let mut list: Vec<String> = Vec::new();
            for index in 0..len {
                let key = index.to_string();
                let item = self.get_property_value_for_call(
                    stack,
                    context,
                    self.json_root_get(replacer_root),
                    &key,
                )?;
                if let Some(entry) = self.json_property_list_entry(stack, context, &item)?
                    && !list.contains(&entry)
                {
                    list.push(entry);
                }
            }
            Ok(list)
        })();
        self.json_root_pop_to(replacer_root);
        result
    }

    /// Coerce one array-replacer item to its key string per §25.5.2.1
    /// step 5.b.iii, or `None` when the item is neither a String /
    /// Number nor a wrapper of one. String values pass through
    /// verbatim; Number values and String / Number wrappers run
    /// `ToString` (so a wrapper `toString` is observable).
    fn json_property_list_entry(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        item: &Value,
    ) -> Result<Option<String>, CommittedValueError> {
        if let Some(s) = item.as_string(self.gc_heap()) {
            return Ok(Some(s.to_key_spelling(self.gc_heap())));
        }
        if let Some(n) = item.as_number() {
            return Ok(Some(render_number_key(n)));
        }
        if let Some(obj) = item.as_object() {
            let is_wrapper = {
                let heap = self.gc_heap();
                object::number_data(obj, heap).is_some() || object::string_data(obj, heap).is_some()
            };
            if is_wrapper {
                return Ok(Some(self.coerce_to_string(stack, context, item)?));
            }
        }
        Ok(None)
    }

    /// §25.5.2.1 steps 5–9 — translate `space` into the `gap` string.
    /// A Number / String wrapper coerces through ToNumber / ToString
    /// so a user `valueOf` / `toString` is observable.
    fn json_gap(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        space: &Value,
    ) -> Result<String, CommittedValueError> {
        let space = if let Some(obj) = space.as_object() {
            let heap = self.gc_heap();
            if object::number_data(obj, heap).is_some() {
                Value::number(self.coerce_to_number(stack, context, space)?)
            } else if object::string_data(obj, heap).is_some() {
                let text = self.coerce_to_string(stack, context, space)?;
                return Ok(text.chars().take(10).collect());
            } else {
                *space
            }
        } else {
            *space
        };

        if let Some(n) = space.as_number() {
            let f = n.as_f64();
            let count = if f.is_nan() || f <= 0.0 {
                0
            } else {
                (f.trunc() as usize).min(10)
            };
            return Ok(" ".repeat(count));
        }
        if let Some(s) = space.as_string(self.gc_heap()) {
            let text = s.to_lossy_string(self.gc_heap());
            return Ok(text.chars().take(10).collect());
        }
        Ok(String::new())
    }

    /// Allocate the `{ "": value }` wrapper holder (§25.5.2.1 steps
    /// 9–10): a plain extensible object whose `[[Prototype]]` is the
    /// realm `%Object.prototype%`, carrying `""` as an own data
    /// property installed via CreateDataProperty (no `[[Set]]`).
    fn json_make_wrapper(&mut self, value: Value) -> Result<object::JsObject, VmError> {
        self.with_handle_scope(|this, scope| {
            // Park the incoming leaf before prototype/root/object preparation.
            // The canonical define owner roots all pending descriptor storage;
            // both handles are refreshed by the existing runtime root visitor.
            let leaf = this.scoped_value(scope, value);
            let receiver = this.scoped_object(scope)?;
            this.scoped_define_data(
                scope,
                receiver,
                "",
                leaf,
                object::PropertyFlags::new(true, true, true),
            )?;
            this.escape_scoped(receiver)
                .as_object()
                .ok_or(VmError::TypeMismatch)
        })
    }

    /// Build the `key` argument passed to `toJSON` / the replacer.
    fn json_key_value(&mut self, key: &str) -> Result<Value, VmError> {
        let s = JsString::from_key_spelling(key, self.gc_heap_mut())?;
        Ok(Value::string(s))
    }
}

/// §25.5.2.3 QuoteJSONString over UTF-16 code units so lone
/// surrogates are escaped as `\uXXXX` (well-formed `JSON.stringify`).
fn quote_json_string_into(s: JsString, heap: &otter_gc::GcHeap, out: &mut String) {
    // Fast path: a Latin-1 string body's bytes are exactly its code units
    // (each in `0..=0xFF`, none a surrogate), so it can be escaped without
    // materialising a `Vec<u16>` — the dominant allocation for short ASCII
    // string members like `"user_123"` / `"a"` / `"tag5"`.
    if s.with_latin1(heap, |bytes| quote_latin1_into(bytes, out))
        .is_some()
    {
        return;
    }
    let units = s.to_utf16_vec(heap);
    quote_units_into(&units, out);
}

/// QuoteJSONString for a property-key spelling. A spelling that escapes a
/// lone surrogate quotes over its code units; any other spelling is
/// well-formed UTF-8 whose bytes escape in place: only ASCII `"`, `\\`,
/// and control bytes need escaping, and every multi-byte UTF-8 sequence —
/// being `>= 0x80` and never JSON-special — is copied verbatim, producing
/// the same output as the UTF-16 path with no Vec.
pub(super) fn quote_json_string_str_into(s: &str, out: &mut String) {
    use std::fmt::Write as _;
    if crate::wtf16_escape::is_escaped(s) {
        let units: Vec<u16> = crate::wtf16_escape::units(s).collect();
        quote_units_into(&units, out);
        return;
    }
    let bytes = s.as_bytes();
    out.reserve(bytes.len() + 2);
    out.push('"');
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b >= 0x20 && b != 0x22 && b != 0x5C {
            i += 1;
            continue;
        }
        if start < i {
            out.push_str(&s[start..i]);
        }
        match b {
            0x22 => out.push_str("\\\""),
            0x5C => out.push_str("\\\\"),
            0x08 => out.push_str("\\b"),
            0x0C => out.push_str("\\f"),
            0x0A => out.push_str("\\n"),
            0x0D => out.push_str("\\r"),
            0x09 => out.push_str("\\t"),
            _ => {
                let _ = write!(out, "\\u{b:04x}");
            }
        }
        i += 1;
        start = i;
    }
    if start < bytes.len() {
        out.push_str(&s[start..]);
    }
    out.push('"');
}

/// QuoteJSONString over a Latin-1 byte body. A byte in `0x00..=0x7F` is an
/// ASCII code unit; `0x80..=0xFF` is the Latin-1 code point `U+0080..=U+00FF`
/// (no surrogates possible), pushed as its `char`. ASCII runs are flushed as
/// `&str` slices so the common pure-ASCII member stays a single `push_str`.
fn quote_latin1_into(bytes: &[u8], out: &mut String) {
    use std::fmt::Write as _;
    out.reserve(bytes.len() + 2);
    out.push('"');
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if (0x20..0x80).contains(&b) && b != 0x22 && b != 0x5C {
            i += 1;
            continue;
        }
        if start < i {
            // SAFETY: every byte in `bytes[start..i]` is in `0x20..0x80`, i.e.
            // printable ASCII, which is valid UTF-8.
            out.push_str(unsafe { std::str::from_utf8_unchecked(&bytes[start..i]) });
        }
        match b {
            0x22 => out.push_str("\\\""),
            0x5C => out.push_str("\\\\"),
            0x08 => out.push_str("\\b"),
            0x0C => out.push_str("\\f"),
            0x0A => out.push_str("\\n"),
            0x0D => out.push_str("\\r"),
            0x09 => out.push_str("\\t"),
            0x00..=0x1F => {
                let _ = write!(out, "\\u{b:04x}");
            }
            // 0x80..=0xFF: Latin-1 code point == `char` value.
            _ => out.push(b as char),
        }
        i += 1;
        start = i;
    }
    if start < bytes.len() {
        // SAFETY: trailing run is all `0x20..0x80` printable ASCII.
        out.push_str(unsafe { std::str::from_utf8_unchecked(&bytes[start..]) });
    }
    out.push('"');
}

pub(super) fn quote_units_into(units: &[u16], out: &mut String) {
    use std::fmt::Write as _;
    out.reserve(units.len() + 2);
    out.push('"');
    let mut i = 0;
    while i < units.len() {
        let c = units[i];
        match c {
            0x22 => out.push_str("\\\""),
            0x5C => out.push_str("\\\\"),
            0x08 => out.push_str("\\b"),
            0x0C => out.push_str("\\f"),
            0x0A => out.push_str("\\n"),
            0x0D => out.push_str("\\r"),
            0x09 => out.push_str("\\t"),
            0x00..=0x1F => {
                let _ = write!(out, "\\u{c:04x}");
            }
            0xD800..=0xDBFF => {
                if let Some(&low) = units.get(i + 1)
                    && (0xDC00..=0xDFFF).contains(&low)
                {
                    let cp = 0x10000 + (((c as u32) - 0xD800) << 10) + ((low as u32) - 0xDC00);
                    if let Some(ch) = char::from_u32(cp) {
                        out.push(ch);
                    }
                    i += 2;
                    continue;
                }
                let _ = write!(out, "\\u{c:04x}");
            }
            0xDC00..=0xDFFF => {
                let _ = write!(out, "\\u{c:04x}");
            }
            _ => {
                if let Some(ch) = char::from_u32(c as u32) {
                    out.push(ch);
                }
            }
        }
        i += 1;
    }
    out.push('"');
}

/// Render only scalar members. The first object-valued member restores the
/// original output position before the full algorithm can observe it.
fn render_record(
    members: &MemberList,
    read: impl Fn(u16) -> Option<Value>,
    heap: &otter_gc::GcHeap,
    out: &mut String,
) -> bool {
    let mark = out.len();
    out.push('{');
    let complete = (|| {
        let mut emitted = false;
        for member in members.iter() {
            let Some(value) = read(member.slot) else {
                return false;
            };
            let start = out.len();
            if emitted {
                out.push(',');
            }
            out.push_str(&member.prefix);
            match render_json_primitive(value, heap, out) {
                Some(true) => emitted = true,
                Some(false) => out.truncate(start),
                None => return false,
            }
        }
        true
    })();
    if complete {
        out.push('}');
    } else {
        out.truncate(mark);
    }
    complete
}

/// Values whose JSON representation is independent of user code and holder.
fn render_json_primitive(value: Value, heap: &otter_gc::GcHeap, out: &mut String) -> Option<bool> {
    if value.is_null() {
        out.push_str("null");
        return Some(true);
    }
    if let Some(b) = value.as_boolean() {
        out.push_str(if b { "true" } else { "false" });
        return Some(true);
    }
    if let Some(s) = value.as_string(heap) {
        quote_json_string_into(s, heap, out);
        return Some(true);
    }
    if let Some(n) = value.as_number() {
        render_number_into(n, out);
        return Some(true);
    }
    if value.is_undefined() || value.is_symbol() {
        Some(false)
    } else {
        None
    }
}

/// ToString(Number) with the §25.5.2.2 non-finite → `null` rule,
/// written straight into `out` so a number member never allocates an
/// intermediate `String` (number rendering is a per-element hot path).
fn render_number_into(n: NumberValue, out: &mut String) {
    if let NumberValue::Smi(integer) = n {
        out.push_str(itoa::Buffer::new().format(integer));
        return;
    }
    let f = n.as_f64();
    if !f.is_finite() {
        out.push_str("null");
        return;
    }
    if f == 0.0 {
        out.push('0');
        return;
    }
    let mut buf = [0u8; crate::number::ecma::ECMA_BUF_LEN];
    let len = crate::number::ecma::f64_to_ecma_string_buf(f, &mut buf);
    // `f64_to_ecma_string_buf` emits ASCII by construction.
    out.push_str(unsafe { std::str::from_utf8_unchecked(&buf[..len]) });
}

/// ToString(Number) for a PropertyList key (no `null` substitution —
/// `Infinity`/`NaN` simply ToString as themselves there).
fn render_number_key(n: NumberValue) -> String {
    n.to_display_string()
}
