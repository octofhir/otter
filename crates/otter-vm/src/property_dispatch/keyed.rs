//! Computed accesses and shared resolution of ordinary named and computed stores.
//!
//! # Contents
//! - [Interpreter::resolve_store] commits a field or append from one lookup.
//! - [PropertyFeedbackSlot::bound_atom] proves a live handler key without training.
//! - [Key] defers acquiring the spelling until a handler needs it.
//! - [Interpreter::finish_keyed_load] and [Interpreter::try_keyed_store]
//!   share key binding and the same shape-only handler admission.
//!
//! # Invariants
//! A load returns the value or uncalled getter to its consumer.
//! A direct handler never runs without an exact atom match. A different
//! key or a receiver overflow sends loads through the shared table. Key
//! binding is noncollecting. After publication an unresolved read may
//! enter a proxy with the existing key. A collecting store forwards its
//! operands before returning a miss.
//! A bound miss carries only an atom and, for a write, an optional
//! transition. No second shape probe runs before resolving the miss.
//!
//! # See also
//! [crate::property_ic] and [super::elements].

#![forbid(unsafe_code)]

use super::{IndexedSet, StoreAction};
use crate::activation_stack::ActivationStack;
use crate::feedback::PropertyFeedbackSlot;
use crate::heap_read::CurrentPayload as _;
use crate::native_abi::CommittedValueError;
use crate::property_atom::{AtomId, AtomizedPropertyKey, PropertyAtom};
use crate::property_ic::{LoadHit, NamedStore, PropertyStorageProjection};
use crate::{Interpreter, Value, object};
use std::sync::Arc;

impl PropertyFeedbackSlot<'_> {
    /// Match the exact compiled key proof. Neither a local nor a published
    /// hit needs to intern a name, mint a symbol or alter the site's binding.
    #[inline]
    pub(crate) fn bound_atom(
        self,
        vm: &Interpreter,
        obj: object::JsObject,
        key: Value,
    ) -> Option<AtomId> {
        use crate::jit::{JitKeyAtom, JitKeyedName};
        if self.is_megamorphic() {
            return None;
        }
        let heap = &vm.gc_heap;
        let (atom, guard) = self.native().keyed_guard()?;
        let matches = match guard {
            JitKeyedName::Index { index } => key.as_i32() == Some(index),
            JitKeyedName::Cell(JitKeyAtom::String(atom)) => key
                .as_string(heap)
                .and_then(|s| {
                    heap.read_payload(s.handle(), crate::string::JsStringBody::cached_atom)
                })
                .is_some_and(|id| id.raw() == atom),
            JitKeyedName::Cell(JitKeyAtom::Symbol(atom)) => key
                .as_symbol(heap)
                .and_then(|s| s.minted_atom(heap))
                .is_some_and(|id| id.raw() == atom),
        };
        if !matches {
            return None;
        }
        let state = object::state(obj, heap);
        if state.is_dictionary()
            || state.is_opaque()
            || (self.native().kind() == crate::property_ic::PropertyIcKind::Store
                && (state.is_prototype() || vm.is_array_prototype_object(obj)))
        {
            return None;
        }
        Some(atom)
    }
}

enum Key {
    Text(AtomId),
    Symbol(AtomId, crate::symbol::SymbolHandle),
}

impl Key {
    /// The matching symbol stays in the original register until publication.
    fn bound(atom: AtomId, key: Value, heap: &otter_gc::GcHeap) -> Self {
        if atom.is_string() {
            Self::Text(atom)
        } else {
            Self::Symbol(
                atom,
                key.as_symbol(heap).expect("verified symbol key").handle(),
            )
        }
    }

    fn materialize<'a>(
        self,
        vm: &Interpreter,
        spelling: &'a mut Option<Arc<str>>,
    ) -> Option<AtomizedPropertyKey<'a>> {
        match self {
            Self::Symbol(atom, symbol) => Some(AtomizedPropertyKey::symbol(atom, symbol)),
            Self::Text(atom) => {
                let name = crate::isolate_names::names(&vm.gc_heap).spelling(atom)?;
                Some(AtomizedPropertyKey::new(
                    PropertyAtom::new(atom),
                    spelling.insert(name.clone()),
                ))
            }
        }
    }
}

impl Interpreter {
    /// A site may keep its canonical name after the local handler list
    /// overflows. Only return a usable slot while both proofs hold.
    fn bind_keyed_site_name<'site>(
        &mut self,
        slot: Option<PropertyFeedbackSlot<'site>>,
        key: Value,
    ) -> Option<(Option<PropertyFeedbackSlot<'site>>, Key)> {
        let (atom, index, name) = if let Some(string) = key.as_string(&self.gc_heap) {
            let atom = self.string_key_atom(string).unwrap_or(AtomId::NONE);
            (atom, None, Key::Text(atom))
        } else if let Some(symbol) = key.as_symbol(&self.gc_heap) {
            let atom = symbol.property_atom(&mut self.gc_heap);
            (atom, None, Key::Symbol(atom, symbol.handle()))
        } else {
            let index = key.as_i32()?;
            let atom = crate::isolate_names::IsolateNames::of_mut(&mut self.gc_heap)
                .index_atom(index)
                .unwrap_or(AtomId::NONE);
            if index < 0 {
                // Negative integers are names, never unsigned index guards.
                return (atom != AtomId::NONE).then_some((None, Key::Text(atom)));
            }
            (atom, Some(index as u32), Key::Text(atom))
        };
        let local = slot.filter(|slot| slot.bind_keyed_atom(atom, index));
        (atom != AtomId::NONE).then_some((local, name))
    }

    /// Both sides of an expando access exclude the length property and
    /// canonical array indices. Never interpret a symbol as its description.
    pub(super) fn array_name_key<'a>(
        &mut self,
        key: Value,
        spelling: &'a mut Option<Arc<str>>,
    ) -> Option<AtomizedPropertyKey<'a>> {
        if key.as_i32().is_some_and(|i| i >= 0) {
            return None;
        }
        let (_, name) = self.bind_keyed_site_name(None, key)?;
        let key = name.materialize(self, spelling)?;
        if key.symbol_handle().is_none()
            && (key.name() == "length" || object::array_index_property_name(key.name()).is_some())
        {
            return None;
        }
        Some(key)
    }

    #[cfg(test)]
    pub(crate) fn warm_keyed_load(
        &mut self,
        slot: PropertyFeedbackSlot<'_>,
        obj: object::JsObject,
        raw: Value,
    ) -> LoadHit {
        let (local, key) = self.bind_keyed_site_name(Some(slot), raw).unwrap();
        let mut spelling = None;
        let key = key.materialize(self, &mut spelling).unwrap();
        self.resolve_site_property(
            local.unwrap(),
            obj,
            key,
            PropertyStorageProjection::Receiver,
        )
        .into_load_hit()
        .unwrap()
    }

    /// Resolve a register miss. An already guarded atom failed its shape
    /// probe. A newly bound name can still hit an existing handler, for
    /// example when a different string has the same spelling.
    pub(super) fn finish_keyed_load(
        &mut self,
        stack: &mut ActivationStack,
        context: &crate::ExecutionContext,
        receiver: crate::Local<'_>,
        raw: Value,
        slot: Option<PropertyFeedbackSlot<'_>>,
        bound: Option<AtomId>,
    ) -> Result<Option<LoadHit>, CommittedValueError> {
        let start = self.escape_scoped(receiver);
        let obj = start
            .as_object()
            .ok_or(CommittedValueError::Fatal(crate::VmError::InvalidOperand))?;
        let (local, key) = if let Some(atom) = bound {
            (slot, Key::bound(atom, raw, &self.gc_heap))
        } else {
            let Some((local, key)) = self.bind_keyed_site_name(slot, raw) else {
                return Ok(None);
            };
            let local = local.filter(|_| object::supports_fast_property_ic(obj, &self.gc_heap));
            if let Some(slot) = local
                && let Some(hit) = slot.native().probe_load_hit(obj, &self.gc_heap)
            {
                slot.record_hit();
                return Ok(Some(hit));
            }
            (local, key)
        };
        let mut spelling = None;
        let Some(key) = key.materialize(self, &mut spelling) else {
            return Ok(None);
        };
        let lookup = match local {
            Some(slot) => {
                slot.record_miss();
                self.resolve_site_property(slot, obj, key, PropertyStorageProjection::Receiver)
            }
            None => self.resolve_slot(obj, key),
        };
        let (base, hops) = match lookup.into_load_hit() {
            Ok(hit) => return Ok(Some(hit)),
            Err(cursor) => cursor.unwrap_or((start, 0)),
        };
        let key = if let Some(symbol) = raw.as_symbol(&self.gc_heap) {
            crate::VmPropertyKey::Symbol(symbol)
        } else {
            crate::VmPropertyKey::atom(key)
        };
        self.resolve_get(stack, Some(context), base, hops, receiver, &key)
            .map(Some)
    }

    /// One receiver decision, one binding and one append attempt. A local
    /// miss trains the site. Sites without a local handler consult the
    /// shared table before resolving an own field or proving an addition.
    pub(super) fn try_keyed_store<'a>(
        &mut self,
        stack: &mut ActivationStack,
        slot: Option<PropertyFeedbackSlot<'a>>,
        inputs: &mut IndexedSet,
        bound: Option<(AtomId, NamedStore<'a>)>,
    ) -> Result<StoreAction, CommittedValueError> {
        let mut obj = inputs
            .receiver
            .as_object()
            .expect("ordinary store candidate");
        let (local, key, probe) = if let Some((atom, probe)) = bound {
            (
                slot,
                Key::bound(atom, inputs.key, &self.gc_heap),
                Some(probe),
            )
        } else {
            let state = object::state(obj, &self.gc_heap);
            if state.is_prototype() || state.is_opaque() || self.is_array_prototype_object(obj) {
                return Ok(StoreAction::Miss);
            }
            if state.is_dictionary() {
                let Some(string) = inputs.key.as_string(&self.gc_heap) else {
                    return Ok(StoreAction::Miss);
                };
                let atom = self.string_key_atom(string).unwrap_or(AtomId::NONE);
                return Ok(
                    if object::store_dictionary_string(
                        obj,
                        &mut self.gc_heap,
                        atom,
                        Some(string),
                        inputs.value,
                    ) {
                        StoreAction::Complete
                    } else {
                        StoreAction::Miss
                    },
                );
            }
            let Some((local, key)) = self.bind_keyed_site_name(slot, inputs.key) else {
                return Ok(StoreAction::Miss);
            };
            let probe = local.map(|slot| {
                slot.native()
                    .probe_store(obj, &mut self.gc_heap, inputs.value)
            });
            (local, key, probe)
        };
        if matches!(probe, Some(NamedStore::Complete)) {
            return Ok(StoreAction::Complete);
        }
        let mut spelling = None;
        let Some(key) = key.materialize(self, &mut spelling) else {
            return Ok(StoreAction::Miss);
        };
        if let Some((slot, probe)) = local.zip(probe) {
            if probe
                .finish(obj, &mut self.gc_heap, key, inputs.value)
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            {
                return Ok(StoreAction::Complete);
            }
            slot.record_miss();
        } else if crate::property_cache::PropertyActionCache::replay_store(
            obj,
            &mut self.gc_heap,
            key,
            &inputs.value,
        )
        .map_err(|error| CommittedValueError::JavaScript(error.into()))?
        .is_some()
        {
            return Ok(StoreAction::Complete);
        }
        let action = self.resolve_store(
            stack,
            &mut obj,
            key,
            &mut inputs.value,
            local,
            Some(&mut inputs.key),
        )?;
        inputs.receiver = Value::object(obj);
        Ok(action)
    }

    /// One ordinary descriptor search supplies the effect and both caches.
    /// A computed key also needs forwarding if an append collects and declines.
    pub(super) fn resolve_store(
        &mut self,
        stack: &ActivationStack,
        obj: &mut crate::JsObject,
        key: AtomizedPropertyKey<'_>,
        value: &mut Value,
        site: Option<PropertyFeedbackSlot<'_>>,
        computed: Option<&mut Value>,
    ) -> Result<StoreAction, CommittedValueError> {
        use crate::cache_ir::Lookup;
        use object::StorePropertyTransitionKind as Kind;
        let kind = match crate::cache_ir::resolve_atom(*obj, &self.gc_heap, key) {
            Lookup::Unknown | Lookup::Resume { .. } | Lookup::Uncached(_) => {
                return Ok(StoreAction::Miss);
            }
            Lookup::OwnAccessor { setter, .. }
            | Lookup::Accessor(crate::cache_ir::ResolvedAccessorSlot { setter, .. }) => {
                return Ok(setter.map_or(StoreAction::Reject, StoreAction::Setter));
            }
            Lookup::Data(data) if !data.is_writable => return Ok(StoreAction::Reject),
            Lookup::Data(data) if data.hops == 0 => {
                let Some(store) = crate::property_ic::OwnFieldStore::from_writable_hit(
                    *obj,
                    &self.gc_heap,
                    data.hit,
                ) else {
                    return Ok(StoreAction::Miss);
                };
                store.write(*obj, &mut self.gc_heap, *value);
                self.publish_field_store(store, site);
                return Ok(StoreAction::Complete);
            }
            Lookup::Data(data) => Kind::PrototypeWritableData {
                validity: data
                    .validity
                    .expect("inherited descriptor has a chain proof"),
            },
            Lookup::Absent(Some(validity)) => Kind::PrototypeChainMissing { validity },
            Lookup::Absent(None) => Kind::OwnAdd,
        };
        if computed.is_some()
            && object::keyed_addition_normalizes(*obj, &self.gc_heap, key.atom().id())
        {
            return Ok(StoreAction::Miss);
        }
        let Some(append) = object::StorePropertyAppend::from_absent(*obj, &self.gc_heap, key, kind)
        else {
            return Ok(StoreAction::Miss);
        };
        let from_shape = append.parent;
        let transition = self
            .with_handle_scope(|vm, scope| {
                let rooted = computed.map(|word| (vm.scoped_value(scope, *word), word));
                let transition = vm.commit_store_append(stack, obj, key, value, append)?;
                if let Some((root, word)) = rooted {
                    *word = vm.escape_scoped(root);
                }
                Ok::<_, crate::VmError>(transition)
            })
            .map_err(CommittedValueError::JavaScript)?;
        let Some(transition) = transition else {
            return Ok(StoreAction::Miss);
        };
        if let Some(slot) = site
            && let Some(handler) = crate::property_ic::IcHandler::store_transition(
                &self.gc_heap,
                from_shape,
                &transition,
            )
        {
            slot.install(handler);
        }
        self.cached_roots()
            .property_cache
            .record_store(&self.gc_heap, transition);
        Ok(StoreAction::Complete)
    }
}
