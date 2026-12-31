//! Receiver eligibility for property access that starts on a different object.
//!
//! # Contents
//! [ProjectedSource] selects and probes the current storage owner.
//! [Interpreter::projected_store] authorizes overwrites on actual own bags only.
//! [NamedMiss] keeps ordinary and projected misses distinct.
//! [Interpreter::finish_projection] prepares mutable metadata only on publication.
//!
//! # Invariants
//! A holder shape alone does not prove a receiver lacks a virtual own key.
//! Check the actual receiver on every lookup, even when unrelated exotic
//! objects share an identical prototype. No action here survives a safepoint.
//! Only completed operations count as hits. A local miss cannot train.
//!
//! # See also
//! [Interpreter::lookup_start_object] resolves prototype and bag identity.
//! [crate::property_ic] owns the generated shape and projection encoding.

#![forbid(unsafe_code)]

use super::{AtomizedPropertyKey, JsObject, object};
use crate::property_ic::{LoadHit, PropertyStorageProjection as Projection};
use crate::{Interpreter, Value, feedback::PropertyFeedbackSlot};

pub(crate) enum NamedMiss {
    Plain,
    Primitive(JsObject),
    Projected(ProjectedSource),
}

pub(crate) struct ProjectedSource {
    start: JsObject,
    projection: Projection,
    prepare_view: bool,
}

impl ProjectedSource {
    pub(crate) fn select(
        vm: &Interpreter,
        receiver: Value,
        key: AtomizedPropertyKey<'_>,
    ) -> Option<Self> {
        let name = key.name();
        let heap = &vm.gc_heap;
        if let Some(array) = receiver.as_array() {
            if name == "length" || object::array_index_property_name(name).is_some() {
                return None;
            }
            if let Some(start) = crate::array::expando_object(array, heap) {
                return Some(Self {
                    start,
                    projection: Projection::ArrayExpando,
                    prepare_view: false,
                });
            }
        }
        if receiver.as_regexp().is_some() && name == "lastIndex" {
            return None;
        }
        let start = vm.lookup_start_object(receiver)?;
        if let Some(view) = receiver.as_typed_array(heap) {
            if crate::property_dispatch::canonical_numeric_index_string(name).is_some() {
                return None;
            }
            return Some(Self {
                start,
                projection: Projection::TypedArrayStart,
                prepare_view: vm.active_realm_id == 0 && view.lookup_start(heap).is_none(),
            });
        }
        // Callable virtual keys share one owner with their bag overrides.
        // A preliminary bag read here would repeat the descriptor lookup.
        let synthetic = match name {
            "prototype" => receiver.is_class_constructor() || receiver.as_closure(heap).is_some(),
            "name" | "length" => {
                receiver.as_native_function().is_some()
                    || receiver.is_class_constructor()
                    || receiver.as_closure(heap).is_some()
            }
            "caller" | "arguments" => receiver.as_closure(heap).is_some(),
            _ => false,
        };
        (!synthetic).then_some(Self {
            start,
            projection: Projection::LookupStart,
            prepare_view: false,
        })
    }

    pub(crate) fn hit(&self, vm: &Interpreter, slot: PropertyFeedbackSlot<'_>) -> Option<LoadHit> {
        if self.prepare_view {
            return None;
        }
        slot.native()
            .probe_projected_load(self.start, self.projection, &vm.gc_heap)
    }
}

impl Interpreter {
    /// Cold and compiled callers can immediately finish a failed probe.
    pub(crate) fn projected_load(
        &mut self,
        slot: PropertyFeedbackSlot<'_>,
        receiver: Value,
        key: AtomizedPropertyKey<'_>,
    ) -> Option<LoadHit> {
        let source = ProjectedSource::select(self, receiver, key)?;
        if let Some(hit) = source.hit(self, slot) {
            slot.record_hit();
            return Some(hit);
        }
        self.finish_projection(source, slot, receiver, key).ok()
    }

    /// A view without a proved default must first publish its traced holder.
    /// Preparing a function bag can collect. No input is reused afterwards.
    pub(crate) fn finish_projection(
        &mut self,
        source: ProjectedSource,
        slot: PropertyFeedbackSlot<'_>,
        receiver: Value,
        key: AtomizedPropertyKey<'_>,
    ) -> Result<LoadHit, Option<(Value, usize)>> {
        let ProjectedSource {
            start,
            projection,
            prepare_view,
        } = source;
        if prepare_view {
            receiver
                .as_typed_array(&self.gc_heap)
                .expect("selected view")
                .prove_default_lookup_start(&mut self.gc_heap, start);
            if let Some(hit) = slot
                .native()
                .probe_projected_load(start, projection, &self.gc_heap)
            {
                slot.record_hit();
                return Ok(hit);
            }
        }
        slot.record_miss();
        if projection == Projection::ArrayExpando {
            // The bag owns only local properties. Its prototype never
            // participates in the Array's [[Get]].
            if let Some(own) =
                crate::cache_ir::resolve_own(object::lookup_own_atom(start, &self.gc_heap, key))
            {
                if !slot.is_megamorphic() && matches!(own, crate::cache_ir::Lookup::Data(_)) {
                    self.install_load(slot, start, key, projection, &own);
                }
                return own.into_load_hit();
            }
            let array = receiver.as_array().expect("selected Array");
            let parent = self.array_prototype_value(array);
            return if parent.is_nullish() {
                Ok(LoadHit::Value(Value::UNDEFINED))
            } else {
                Err(Some((parent, 1)))
            };
        }
        let start = self.prepare_lookup_start(receiver, start).ok_or(None)?;
        self.resolve_site_property(slot, start, key, projection)
            .into_load_hit()
    }
}

impl Interpreter {
    /// An own writable field can end OrdinarySet without inspecting the
    /// prototype. The original receiver must still delegate this key to the
    /// bag, even if another receiver trained a handler for the same shape.
    pub(crate) fn projected_store(
        &mut self,
        slot: PropertyFeedbackSlot<'_>,
        receiver: Value,
        key: AtomizedPropertyKey<'_>,
        value: Value,
    ) -> bool {
        let (bag, projection) = if let Some(array) = receiver.as_array() {
            if key.name() == "length" || object::array_index_property_name(key.name()).is_some() {
                return false;
            }
            let Some(bag) = crate::array::expando_object(array, &self.gc_heap) else {
                return false;
            };
            (bag, Projection::ArrayExpando)
        } else {
            match key.name() {
                "name" | "length" => return false,
                "prototype" | "caller" | "arguments" if receiver.as_native_function().is_none() => {
                    return false;
                }
                _ => {}
            }
            let Some(bag) = self.function_bag(receiver) else {
                return false;
            };
            (bag, Projection::LookupStart)
        };
        if slot
            .native()
            .probe_projected_store(bag, projection, &mut self.gc_heap, value)
        {
            slot.record_hit();
            return true;
        }
        slot.record_miss();
        let Some(store) =
            crate::property_ic::OwnFieldStore::commit(bag, &mut self.gc_heap, key, value)
        else {
            return false;
        };
        if !slot.is_megamorphic()
            && let Some(handler) = store.into_handler().projected(projection)
        {
            slot.install(handler);
        }
        true
    }
}
