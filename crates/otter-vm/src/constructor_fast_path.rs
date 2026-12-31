//! Prepared stores for ordinary base constructors.
//!
//! # Contents
//! - [ConstructorPlans] owns root selection and entry dispatch.
//! - [Initializer] binds the source fields to their permanent storage banks.
//!
//! # Invariants
//! - Every published result names the complete ordinary lineage from an
//!   exact prototype root. Preparation checks each key and descriptor once.
//! - The GC marks the pinned final shapes. Their strong predecessor links
//!   retain every pinned defining shape. No moving operand lives here.
//! - Bytecode verification supplies complete stores. The VM authorizes them
//!   only for the live prototype chain and physical receiver shape.
//! - Both indexes are published and evicted under one mutator write. The
//!   prototype proof belongs to allocation and must precede shape installation.
//! - An initializer reads only parameter homes and
//!   immediates. Only a published frame may survive a collection.
//!
//! # See also
//! - [otter_bytecode::constructor] owns the source proof.
//! - [crate::object::store_cached_field] owns the barrier and type observation.

#![forbid(unsafe_code)]

use crate::Value;
use crate::heap_read::CurrentPayload as _;
use crate::object::{self, FieldLocation, ShapeHandle, ShapeId, ShapeState, shape_body};
use crate::property_atom::AtomId;
use otter_bytecode::constructor::{FieldSource, SimpleConstructorInit};
use rustc_hash::FxHashMap;
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct ConstructorPlans {
    roots: FxHashMap<(u32, ShapeId), (ShapeHandle, Initializer)>,
    receivers: FxHashMap<(u32, u32), Initializer>,
}

#[derive(Clone)]
struct Initializer {
    stores: Arc<[Store]>,
    return_pc: u32,
    prefix_work: u64,
}

struct Store {
    owner: ShapeHandle,
    field: FieldLocation,
    source: FieldSource,
}

impl Initializer {
    fn prepare(
        heap: &otter_gc::GcHeap,
        root: ShapeHandle,
        shape: ShapeHandle,
        init: &SimpleConstructorInit,
        atom: impl Fn(u32) -> Option<AtomId>,
    ) -> Option<Self> {
        if shape.is_null()
            || root.is_null()
            || init.fields.is_empty()
            || shape_body::state_of(shape) != ShapeState::ORDINARY
            || shape_body::property_count_of(shape) as usize != init.fields.len()
        {
            return None;
        }
        let capacity = shape_body::inline_capacity_of(shape);
        let mut owner = shape;
        let mut stores = Vec::with_capacity(init.fields.len());
        for (index, field) in init.fields.iter().enumerate().rev() {
            let key = atom(field.name)?;
            if owner.is_null() || key == AtomId::NONE {
                return None;
            }
            let parent = heap.read_payload(owner, |body| {
                (body.transition_atom() == key
                    && body.own_offset() as usize == index
                    && body.own_flags().writable()
                    && !body.own_is_accessor()
                    && body.inline_capacity() == capacity)
                    .then(|| body.parent())
            })?;
            stores.push(Store {
                owner,
                field: FieldLocation::for_slot(index as u32, capacity),
                source: field.source,
            });
            owner = parent;
        }
        if owner != root {
            return None;
        }
        stores.reverse();
        Some(Self {
            stores: stores.into(),
            return_pc: init.return_pc,
            prefix_work: init.prefix_work,
        })
    }
}

impl ConstructorPlans {
    pub(crate) fn layout(&self, id: u32, root: ShapeId) -> Option<(ShapeHandle, usize)> {
        self.roots
            .get(&(id, root))
            .map(|(shape, init)| (*shape, init.stores.len()))
    }

    /// A shorter absence proof cannot authorize a plan retained across
    /// prototype mutation, even if the family still has the same root.
    fn prepared(
        &self,
        id: u32,
        root: ShapeHandle,
        reserved: usize,
    ) -> Option<&(ShapeHandle, Initializer)> {
        if reserved == 0 {
            return None;
        }
        self.roots
            .get(&(id, shape_body::id_of(root)))
            .filter(|(_, init)| init.stores.len() <= reserved)
    }

    pub(crate) fn prepared_shape(
        &self,
        id: u32,
        root: ShapeHandle,
        reserved: usize,
    ) -> Option<ShapeHandle> {
        self.prepared(id, root, reserved).map(|(shape, _)| *shape)
    }

    pub(crate) fn unique_shape(&self, id: u32) -> Option<ShapeHandle> {
        let mut shapes = self.roots.iter().filter(|((fid, _), _)| *fid == id);
        let (_, &(shape, _)) = shapes.next()?;
        shapes.next().is_none().then_some(shape)
    }

    pub(crate) fn shapes(&self) -> impl Iterator<Item = &ShapeHandle> {
        self.roots.values().map(|(shape, _)| shape)
    }

    #[cfg(test)]
    pub(crate) fn has_receiver(&self, id: u32, shape: ShapeHandle) -> bool {
        self.receivers.contains_key(&(id, shape.offset()))
    }

    pub(crate) fn retain_functions(&mut self, keep: impl Fn(&u32) -> bool) {
        self.roots.retain(|(id, _), _| keep(id));
        self.receivers.retain(|(id, _), _| keep(id));
    }
}

impl crate::Interpreter {
    /// Build outside the compiler lock. No managed allocation can occur
    /// between validation of the chain and publication of the final shape.
    pub(crate) fn publish_constructor_plan(
        &mut self,
        id: u32,
        root: ShapeHandle,
        shape: ShapeHandle,
        init: &SimpleConstructorInit,
        atom: impl Fn(u32) -> Option<AtomId>,
    ) {
        let Some(plan) = Initializer::prepare(&self.gc_heap, root, shape, init, atom) else {
            return;
        };
        let key = (id, shape_body::id_of(root));
        let mut plans = self.constructor_plans_mut();
        if let Some((previous, _)) = plans.roots.insert(key, (shape, plan.clone())) {
            plans.receivers.remove(&(id, previous.offset()));
        }
        plans.receivers.insert((id, shape.offset()), plan);
    }

    /// A failed reservation leaves the receiver at its root, which cannot
    /// select a plan. All guards finish before the first observable write.
    pub(crate) fn initialize_constructed_fields(
        &mut self,
        frame: &crate::Frame,
    ) -> Option<(u32, u64)> {
        if frame.is_derived_constructor() || frame.this_value() != frame.construct_receiver.get() {
            return None;
        }
        let receiver = frame.this_value().as_object()?;
        let shape = object::shape(receiver, &self.gc_heap);
        let key = (frame.header.function_id, shape.offset());
        let plan = self.constructor_plans().receivers.get(&key)?.clone();
        let registers = frame.registers.cells();
        for store in plan.stores.iter() {
            let value = match store.source {
                FieldSource::Parameter(i) => registers[usize::from(i)].get(),
                FieldSource::Int32(n) => Value::number_i32(n),
                FieldSource::Undefined => Value::UNDEFINED,
            };
            object::store_cached_field(
                receiver,
                &mut self.gc_heap,
                store.field,
                store.owner,
                value,
            );
        }
        Some((plan.return_pc, plan.prefix_work))
    }
}

#[cfg(test)]
pub(crate) fn for_fields(count: u32) -> SimpleConstructorInit {
    SimpleConstructorInit {
        fields: (0..count)
            .map(|name| otter_bytecode::constructor::SimpleConstructorField {
                name,
                source: FieldSource::Undefined,
            })
            .collect(),
        return_pc: count,
        prefix_work: u64::from(count),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide_layout(
        vm: &mut crate::Interpreter,
    ) -> (ShapeHandle, ShapeHandle, SimpleConstructorInit, Vec<AtomId>) {
        let keys = (0..object::MAX_INLINE_CAPACITY + 2)
            .map(|n| format!("field{n}"))
            .collect::<Vec<_>>();
        let names = keys.iter().map(String::as_str).collect::<Vec<_>>();
        let layout = vm.object_layout(&names).unwrap();
        let shape = vm
            .shape_runtime
            .handle_for_id(&vm.gc_heap, layout.shape_id())
            .unwrap();
        let mut root = shape;
        for _ in &names {
            root = shape_body::parent_of(root);
        }
        let atoms = names
            .iter()
            .map(|name| crate::isolate_names::names(&vm.gc_heap).lookup(name))
            .collect();
        (root, shape, for_fields(names.len() as u32), atoms)
    }

    #[test]
    fn a_rejected_slab_never_exposes_a_prepared_receiver() {
        let cap = 4 * 1024 * 1024;
        let mut vm = crate::Interpreter::with_string_heap_cap(cap).unwrap();
        vm.gc_heap.set_gc_stress(0, false);
        let (root, shape, init, atoms) = wide_layout(&mut vm);
        let atom = |i: u32| atoms.get(i as usize).copied();
        let count = init.fields.len();
        vm.publish_constructor_plan(23, root, shape, &init, atom);
        vm.force_gc().unwrap();

        // Admit a bare receiver, but not the derived constructor's suffix.
        let reserved = cap - vm.gc_heap.tracked_bytes() - 4096;
        vm.gc_heap.reserve_bytes_no_collect(reserved).unwrap();
        let cycles = vm.gc_heap.gc_cycle_counts();
        let capacity = count + 2048;
        let current =
            object::alloc_constructor_receiver(&mut vm.gc_heap, root, Some(shape), capacity)
                .unwrap();
        assert!(vm.gc_heap.gc_cycle_counts().1 > cycles.1);
        assert_eq!(object::shape(current, &vm.gc_heap), root);
        assert!(!vm.constructor_plans().has_receiver(23, root));
        assert!(object::alloc_constructor_receiver(&mut vm.gc_heap, root, None, capacity).is_err());

        vm.gc_heap.release_bytes(reserved);
        let current =
            object::alloc_constructor_receiver(&mut vm.gc_heap, root, Some(shape), count).unwrap();
        assert_eq!(object::shape(current, &vm.gc_heap), shape);
        assert!(vm.constructor_plans().has_receiver(23, shape));
    }

    #[test]
    fn only_a_complete_ordered_lineage_can_bind_inline_and_overflow_stores() {
        let mut vm = crate::Interpreter::new().unwrap();
        let (root, shape, init, atoms) = wide_layout(&mut vm);
        let atom = |i: u32| atoms.get(i as usize).copied();
        let plan = Initializer::prepare(&vm.gc_heap, root, shape, &init, atom).unwrap();
        assert_eq!(plan.stores.len(), init.fields.len());
        assert!(!plan.stores.last().unwrap().field.is_inline());
        for (slot, store) in plan.stores.iter().enumerate() {
            assert_eq!(store.field, object::field_location(shape, slot as u32));
            assert_eq!(
                Some(store.owner),
                object::field_type::owner(&vm.gc_heap, shape, slot as u32)
            );
        }
        let short = shape_body::parent_of(shape);
        assert!(Initializer::prepare(&vm.gc_heap, root, short, &init, atom).is_none());
        assert!(Initializer::prepare(&vm.gc_heap, short, shape, &init, atom).is_none());
        let mut reordered = init;
        reordered.fields.swap(0, 1);
        assert!(Initializer::prepare(&vm.gc_heap, root, shape, &reordered, atom).is_none());
    }
}
