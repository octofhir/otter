//! Shape-transition helpers and property definition slow paths.
//!
//! # Contents
//! Receiver and value handles for shape transitions,
//! data-property creation (`create_data_property`) and ordinary assignment,
//! partial descriptor definition, freeze/seal, and shape-from-slots rebuild.
//!
//! # Invariants
//! Shape children are interned via the shape runtime; allocating a
//! child must root any live object value passed alongside it. A descriptor
//! update reuses the current shape while the slot kind and attributes match.
//! Validation produces one slot word, rooted across a layout change.
//! Assignment and definition share a single lookup of the slot and flags.
//! A callable's virtual metadata is consulted only on a missing storage slot.
//!
//! # See also
//! `object::prototype_validity` for dependencies on prepared prototype chains.
#![forbid(unsafe_code)]
use crate::*;

impl Interpreter {
    /// Keep the receiver live without registering the address of a Rust local.
    /// Always reload it, including after a collection followed by an error.
    pub(super) fn with_shape_receiver<R>(
        &mut self,
        obj: &mut object::JsObject,
        transition: impl FnOnce(&mut Self, &crate::handles::HandleScope) -> R,
    ) -> R {
        self.with_handle_scope(|vm, scope| {
            let receiver = vm.scoped_value(scope, Value::object(*obj));
            let result = transition(vm, scope);
            *obj = vm
                .escape_scoped(receiver)
                .as_object()
                .expect("rooted receiver");
            result
        })
    }

    /// Extend a record by one data field. The interner probes the exact
    /// transition and keeps the parent live while allocating a missing key.
    pub(crate) fn shape_child<'a>(
        &mut self,
        parent: object::ShapeHandle,
        key: impl Into<crate::property_atom::AtomizedPropertyKey<'a>>,
    ) -> Result<object::ShapeHandle, VmError> {
        self.shape_runtime
            .child_with_roots(
                &mut self.gc_heap,
                parent,
                key,
                object::PropertyFlags::data_default(),
                false,
                &mut |_| {},
            )
            .map_err(VmError::from)
    }

    pub(crate) fn shape_child_rooting_object_value(
        &mut self,
        parent: object::ShapeHandle,
        key: &str,
        obj: &mut object::JsObject,
        value: &mut Value,
    ) -> Result<object::ShapeHandle, VmError> {
        self.transition_shape(
            parent,
            key,
            obj,
            object::PropertyFlags::data_default(),
            false,
            value,
        )
    }

    fn transition_shape(
        &mut self,
        parent: object::ShapeHandle,
        key: &str,
        obj: &mut object::JsObject,
        flags: object::PropertyFlags,
        is_accessor: bool,
        value: &mut Value,
    ) -> Result<object::ShapeHandle, VmError> {
        // A cache hit cannot allocate. On a miss the interner roots the
        // parent and the receiver scope protects the pending slot word.
        if let Some(child) =
            self.shape_runtime
                .child_if_cached(&self.gc_heap, parent, key, flags, is_accessor)
        {
            return Ok(child);
        }
        self.with_shape_receiver(obj, |vm, scope| {
            let pending = vm.scoped_value(scope, *value);
            let child = vm.shape_runtime.child_with_roots(
                &mut vm.gc_heap,
                parent,
                key,
                flags,
                is_accessor,
                &mut |_| {},
            );
            *value = vm.escape_scoped(pending);
            child.map_err(VmError::from)
        })
    }

    /// Keep element and species protectors in sync after a committed store.
    pub(crate) fn observe_element_prototype_store(&mut self, object: object::JsObject, key: &str) {
        if object::array_index_property_name(key).is_some()
            && self.is_realm_element_prototype(Value::object(object))
        {
            self.activate_array_index_accessor_protector();
        }
        if key == "length" && self.is_realm_typed_array_length_prototype(Value::object(object)) {
            self.activate_typed_array_length_protector();
        }
        if key == "constructor" {
            self.observe_array_species_key(Value::object(object), Some(key));
        }
    }

    /// Descriptor-aware data assignment that advances the object's GC-managed
    /// hidden class when a new own data property is created.
    pub(crate) fn ordinary_set_data_property(
        &mut self,
        obj: object::JsObject,
        key: &str,
        value: Value,
    ) -> Result<bool, VmError> {
        let atom = self.atomized_key(key);
        let Some(slot) = self.own_property_slot(obj, atom) else {
            if !object::is_extensible(obj, &self.gc_heap) {
                return Ok(false);
            }
            return self.append_data_property(obj, atom, value);
        };
        let ok = object::assign_field(obj, &mut self.gc_heap, key, slot, value);
        if ok {
            self.observe_element_prototype_store(obj, key);
        }
        Ok(ok)
    }

    /// The resolver already proved absence. Child preparation only decides
    /// whether the new field belongs in a shape or a dictionary.
    pub(crate) fn append_data_property(
        &mut self,
        mut obj: object::JsObject,
        atom: crate::property_atom::AtomizedPropertyKey<'_>,
        mut value: Value,
    ) -> Result<bool, VmError> {
        if let Some(symbol) = atom.symbol_handle() {
            let symbol = crate::symbol::JsSymbol::from_handle(&self.gc_heap, symbol);
            return Ok(object::append_symbol(
                &mut obj,
                &mut self.gc_heap,
                symbol,
                object::PropertyDescriptor::data(value, true, true, true),
            )?);
        }
        let key = atom.name();
        let shape = object::shape(obj, &self.gc_heap);
        let next_shape = if !object::shape_body::is_dictionary_of(shape)
            && object::shape_property_count(shape, &self.gc_heap) < object::MAX_FAST_PROPERTIES
        {
            Some(self.shape_child_rooting_object_value(shape, key, &mut obj, &mut value)?)
        } else {
            None
        };
        let ok = if let Some(next_shape) = next_shape {
            object::ordinary_set_data_property_with_shape(
                &mut obj,
                &mut self.gc_heap,
                key,
                value,
                next_shape,
            )?
        } else {
            object::append_string(&mut obj, &mut self.gc_heap, key, atom.atom().id(), value)?
        };
        if ok {
            self.observe_element_prototype_store(obj, key);
        }
        Ok(ok)
    }

    /// Construction-time data store that advances the object's GC-managed
    /// hidden class when a new own data property is created.
    pub(crate) fn create_data_property(
        &mut self,
        obj: &mut object::JsObject,
        key: &str,
        value: Value,
    ) -> Result<(), VmError> {
        let descriptor = object::PartialPropertyDescriptor::from_full(
            &object::PropertyDescriptor::data(value, true, true, true),
        );
        if !self.define_own_property_partial(obj, key, descriptor)? {
            return Err(VmError::TypeMismatch);
        }
        self.observe_element_prototype_store(*obj, key);
        Ok(())
    }

    /// Field-presence-aware defineProperty path that advances the object's
    /// GC-managed hidden class when a new own property is created.
    pub(crate) fn define_own_property_partial(
        &mut self,
        obj_ref: &mut object::JsObject,
        key: &str,
        descriptor: object::PartialPropertyDescriptor,
    ) -> Result<bool, VmError> {
        let key = self.atomized_key(key);
        let slot = self.own_property_slot(*obj_ref, key);
        self.define_own_property_at(obj_ref, key, slot, descriptor)
    }

    /// Offset and attributes are valid until an observable call or layout change.
    pub(crate) fn own_property_slot(
        &self,
        object: object::JsObject,
        key: crate::property_atom::AtomizedPropertyKey<'_>,
    ) -> Option<object::shape_body::ShapeSlot> {
        use crate::heap_read::CurrentPayload as _;
        self.gc_heap.read_payload(object, |body| {
            object::own_atom_slot_with(body, key.atom().id(), |shape, atom| {
                self.shape_slot_of_atom(shape, atom)
            })
        })
    }

    /// Consume a slot or proven absence before any observable work.
    pub(crate) fn define_own_property_at(
        &mut self,
        obj_ref: &mut object::JsObject,
        atom: crate::property_atom::AtomizedPropertyKey<'_>,
        slot: Option<object::shape_body::ShapeSlot>,
        descriptor: object::PartialPropertyDescriptor,
    ) -> Result<bool, VmError> {
        let key = atom.name();
        let shape = object::shape(*obj_ref, &self.gc_heap);
        if object::shape_body::is_dictionary_of(shape)
            || (slot.is_none()
                && object::shape_property_count(shape, &self.gc_heap)
                    >= object::MAX_FAST_PROPERTIES)
        {
            return object::define_at(
                obj_ref,
                &mut self.gc_heap,
                key,
                descriptor,
                atom.atom().id(),
                slot,
            )
            .map_err(VmError::from);
        }
        let offset = slot.map(|slot| slot.offset);
        let resolved =
            match object::prepare_string(obj_ref, &mut self.gc_heap, key, &descriptor, slot) {
                std::ops::ControlFlow::Continue(resolved) => resolved,
                std::ops::ControlFlow::Break(outcome) => return Ok(outcome),
            };
        let mapped = object::MappedDefine::from(&descriptor);
        // Accessor allocation may move both the receiver and its shape.
        let (meta, mut stored) = resolved.into_flat(&mut self.gc_heap, obj_ref)?;
        let shape = object::shape(*obj_ref, &self.gc_heap);
        let target = if let Some(slot) = slot {
            if (meta.flags, meta.is_accessor) == (slot.flags, slot.is_accessor) {
                shape
            } else {
                let mut ordered = object::shape_ordered_slot_attrs(&self.gc_heap, shape);
                let changed = &mut ordered[slot.offset as usize];
                changed.1 = meta.flags;
                changed.2 = meta.is_accessor;
                self.with_handle_scope(|vm, scope| {
                    let value = vm.scoped_value(scope, stored);
                    let state = object::state(*obj_ref, &vm.gc_heap).with_dictionary(false);
                    let target = vm.rebuild_shape_from_slots(obj_ref, &ordered, state)?;
                    stored = vm.escape_scoped(value);
                    Ok::<_, VmError>(target)
                })?
            }
        } else {
            self.transition_shape(
                shape,
                key,
                obj_ref,
                meta.flags,
                meta.is_accessor,
                &mut stored,
            )?
        };
        object::publish_shaped(
            obj_ref,
            &mut self.gc_heap,
            key,
            mapped,
            offset,
            target,
            stored,
        )?;
        Ok(true)
    }

    /// Give a dictionary-mode object — and every dictionary-mode object on its
    /// prototype chain — the hidden class describing the slots it already has.
    ///
    /// Bootstrap installers build namespace objects (`Math`, `JSON`, `Reflect`,
    /// `Atomics`, `Intl`, …) through descriptor-oriented heap-only paths which
    /// may leave them in dictionary storage. Nothing can be cached on such an object: an inline
    /// cache names its receiver by hidden class, and a dictionary object has
    /// none. Migrating on the first cache attach puts them back on the ordinary
    /// shaped path, where a validity cell can cover the complete chain.
    ///
    /// Handles root the receiver and traversal cursor across allocations.
    /// The walk has the same cycle/depth safety bound as prototype lookup.
    pub(crate) fn migrate_slow_to_fast(&mut self, obj: &mut object::JsObject) {
        self.with_handle_scope(|interp, scope| {
            let receiver = interp.scoped_value(scope, Value::object(*obj));
            let cursor = interp.scoped_value(scope, Value::object(*obj));
            for _ in 0..object::PROTO_CHAIN_HARD_CAP {
                // A function or other non-ordinary object in the chain keeps
                // its own property storage; the dictionary walk ends there.
                let Some(mut current) = interp.escape_scoped(cursor).as_object() else {
                    break;
                };
                if let Some(ordered) =
                    object::dictionary_ordered_slot_attrs(current, &interp.gc_heap)
                {
                    let state = object::state(current, &interp.gc_heap).with_dictionary(false);
                    let Ok(shape) = interp.rebuild_shape_from_slots(&mut current, &ordered, state)
                    else {
                        break;
                    };
                    object::adopt_fast_shape(current, &mut interp.gc_heap, shape);
                }
                interp
                    .shape_runtime
                    .register_shape(&interp.gc_heap, object::shape(current, &interp.gc_heap));
                let Some(next) = object::prototype(current, &interp.gc_heap) else {
                    break;
                };
                interp.set_scoped(cursor, Value::object(next));
            }
            *obj = interp.escape_scoped(receiver).as_object().unwrap();
        });
    }

    /// Prepare `obj`'s lookup path after an inline-cache miss
    /// (MakePrototypesFast): every dictionary object on its prototype chain
    /// gets its hidden class, and `obj` itself only when it already acts as a
    /// prototype.
    ///
    /// An ordinary dictionary receiver stays a dictionary. Objects reach
    /// dictionary mode by deletes or by outgrowing their shape, and such
    /// objects are typically created over and over; migrating each one on its
    /// first missed load builds and registers a new hidden class per object.
    /// The loads on it complete through the generic lookup instead.
    pub(crate) fn make_prototypes_fast(&mut self, obj: &mut object::JsObject) {
        if object::state(*obj, &self.gc_heap).is_prototype() {
            self.migrate_slow_to_fast(obj);
            return;
        }
        let Some(mut prototype) = object::prototype(*obj, &self.gc_heap) else {
            return;
        };
        self.with_handle_scope(|interp, scope| {
            let receiver = interp.scoped_value(scope, Value::object(*obj));
            interp.migrate_slow_to_fast(&mut prototype);
            *obj = interp
                .escape_scoped(receiver)
                .as_object()
                .expect("receiver stays an object");
        });
    }

    /// Replay `ordered` `(key, flags, is_accessor)` slots from the root of
    /// `obj`'s lineage, returning the attribute-encoding hidden class they
    /// describe. The replay reuses shared transitions, so objects modified the
    /// same way (frozen, sealed, redefined) converge on one class and keep ICs
    /// monomorphic. `obj` is rooted across every transition allocation.
    pub(crate) fn rebuild_shape_from_slots(
        &mut self,
        obj: &mut object::JsObject,
        ordered: &[(object::SlotName, object::PropertyFlags, bool)],
        state: object::ShapeState,
    ) -> Result<object::ShapeHandle, VmError> {
        let current = object::shape(*obj, &self.gc_heap);
        let root = object::shape_body::lineage_root_of(&self.gc_heap, current);
        self.with_shape_receiver(obj, |vm, _| {
            let root = vm.shape_runtime.state_with_roots(
                &mut vm.gc_heap,
                root,
                state.with_dictionary(false),
                &mut |_| {},
            )?;
            vm.replay_slots_from(root, ordered)
        })
    }

    /// The caller roots the receiver and its keys. Each transition roots its
    /// parent during allocation; no allocation occurs between successive steps.
    pub(super) fn replay_slots_from(
        &mut self,
        mut shape: object::ShapeHandle,
        ordered: &[(object::SlotName, object::PropertyFlags, bool)],
    ) -> Result<object::ShapeHandle, VmError> {
        for (key, flags, is_accessor) in ordered {
            shape = match key {
                object::SlotName::Str(key) => self.shape_runtime.child_with_roots(
                    &mut self.gc_heap,
                    shape,
                    &**key,
                    *flags,
                    *is_accessor,
                    &mut |_| {},
                ),
                object::SlotName::Symbol(key) => self.shape_runtime.symbol_child_with_roots(
                    &mut self.gc_heap,
                    shape,
                    *key,
                    *flags,
                    *is_accessor,
                    &mut |_| {},
                ),
            }?;
        }
        Ok(shape)
    }

    /// `Object.freeze` core: for a shaped object, transition to the
    /// attribute-encoding class recording every data slot as
    /// non-writable/non-configurable and accessor slots as non-configurable;
    /// dictionary-mode objects fall back to the in-place path.
    pub(crate) fn freeze_object(&mut self, obj: object::JsObject) -> Result<(), VmError> {
        self.with_handle_scope(|this, scope| {
            let owner = this.scoped_value(scope, Value::object(obj));
            let mut obj = this
                .escape_scoped(owner)
                .as_object()
                .expect("rooted object");
            let shape = object::shape(obj, &this.gc_heap);
            if object::shape_body::is_dictionary_of(shape) {
                object::freeze(&mut obj, &mut this.gc_heap)?;
                return Ok(());
            }
            let mut ordered = object::shape_ordered_slot_attrs(&this.gc_heap, shape);
            for (name, flags, is_accessor) in &mut ordered {
                if name.is_private_name() {
                    continue;
                }
                *flags = flags.with_configurable(false);
                if !*is_accessor {
                    *flags = flags.with_writable(false);
                }
            }
            let target = object::shape_body::state_of(shape).with_extensible(false);
            let new_shape = this.rebuild_shape_from_slots(&mut obj, &ordered, target)?;
            object::freeze_with_shape(obj, &mut this.gc_heap, new_shape);
            Ok(())
        })
    }

    /// `Object.seal` core: for a shaped object, transition to the
    /// attribute-encoding class recording every slot as non-configurable;
    /// dictionary-mode objects fall back to the in-place path.
    pub(crate) fn seal_object(&mut self, obj: object::JsObject) -> Result<(), VmError> {
        self.with_handle_scope(|this, scope| {
            let owner = this.scoped_value(scope, Value::object(obj));
            let mut obj = this
                .escape_scoped(owner)
                .as_object()
                .expect("rooted object");
            let shape = object::shape(obj, &this.gc_heap);
            if object::shape_body::is_dictionary_of(shape) {
                object::seal(&mut obj, &mut this.gc_heap)?;
                return Ok(());
            }
            let mut ordered = object::shape_ordered_slot_attrs(&this.gc_heap, shape);
            for (name, flags, _) in &mut ordered {
                if !name.is_private_name() {
                    *flags = flags.with_configurable(false);
                }
            }
            let target = object::shape_body::state_of(shape).with_extensible(false);
            let new_shape = this.rebuild_shape_from_slots(&mut obj, &ordered, target)?;
            object::seal_with_shape(obj, &mut this.gc_heap, new_shape);
            Ok(())
        })
    }

    #[cfg(test)]
    pub(crate) fn shape_offset_of(&self, shape: object::ShapeHandle, key: &str) -> Option<u32> {
        let atom = self.atomized_key(key).atom().id();
        if atom == crate::property_atom::AtomId::NONE {
            return None;
        }
        self.shape_slot_of_atom(shape, atom).map(|slot| slot.offset)
    }

    /// The slot `shape` gives `atom`, through the isolate's lookup cache
    /// before the transition-chain walk.
    #[must_use]
    pub(crate) fn shape_slot_of_atom(
        &self,
        shape: object::ShapeHandle,
        atom: crate::property_atom::AtomId,
    ) -> Option<object::shape_body::ShapeSlot> {
        let heap = &self.gc_heap;
        self.own_slot_cache
            .slot(object::shape_body::id_of(shape), atom, || {
                object::shape_body::shape_slot_of_atom(heap, shape, atom)
            })
    }
}
