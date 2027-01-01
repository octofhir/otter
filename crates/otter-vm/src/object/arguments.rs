//! Arguments exotic objects and their parameter aliases.
//!
//! # Contents
//! - [install_arguments] publishes the brand and the traced parameter context.
//! - [ObjectBody::property_and_alias] resolves the observable own value.
//! - [ParameterUpdate] commits an alias change after descriptor installation.
//!
//! # Invariants
//! An entry survives layout changes at the same position until deletion or
//! detachment. No guest code runs between validation and publication. Only
//! the entry position and descriptor intent survive allocation. The context
//! is read from the moved receiver at commit, never from a saved raw handle.
//!
//! # See also
//! [crate::arguments_object] constructs the canonical layout from a frame.
//! [super::descriptor_install] publishes the validated descriptor once.

#![forbid(unsafe_code)]

use super::*;
use smallvec::SmallVec;

/// One mapped arguments index aliased to a slot of the parameter-scope
/// context (§10.4.4.7 CreateMappedArgumentsObject ParameterMap).
#[derive(Debug, Clone, Copy)]
pub(crate) struct MappedArgumentEntry {
    /// The aliased argument index; its key is the index's canonical string.
    pub(crate) index: u32,
    pub(crate) slot: u16,
}

/// The ParameterMap of a mapped arguments object: every entry aliases a slot
/// of the one parameter-scope context.
#[derive(Debug)]
pub(crate) struct MappedArguments<'scope> {
    pub(crate) context: otter_gc::Local<'scope, crate::context::ContextBody>,
    pub(crate) entries: SmallVec<[MappedArgumentEntry; 4]>,
}

#[derive(Debug)]
pub(super) struct MappedArgumentsData {
    pub(super) context: crate::context::ContextHandle,
    pub(super) entries: SmallVec<[MappedArgumentEntry; 4]>,
}

/// A mapped argument's aliased binding: the parameter-scope context and slot.
type MappedCell = (crate::context::ContextHandle, u16);

pub(super) fn mapped_read(
    heap: &impl crate::heap_read::HeapRead,
    (context, slot): MappedCell,
) -> Value {
    crate::context::read_slot(heap, context, slot).unwrap_or_else(Value::undefined)
}

pub(super) fn mapped_write(heap: &mut otter_gc::GcHeap, (context, slot): MappedCell, value: Value) {
    crate::context::write_slot(heap, context, slot, value);
}

/// Check the internal brand independently of mapped-parameter storage.
#[must_use]
pub fn is_arguments_object(obj: JsObject, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(obj, |body| body.is_arguments_object())
}

/// Only branded objects without aliases or dictionary mutations can be
/// read through the canonical arguments layout. The realm checks identity.
#[must_use]
pub(crate) fn unaliased_arguments_shape(obj: JsObject, heap: &GcHeap) -> Option<ShapeHandle> {
    heap.read_payload(obj, |body| {
        (body.is_arguments_object() && !body.has_host_data() && !body.is_dictionary())
            .then_some(body.shape)
    })
}

/// Brand an arguments object and install its optional parameter map.
/// The ordinary shape already carries the lookup fact on production entry.
/// Existing receivers must transition before an alias can become visible.
pub(crate) fn install_arguments(
    obj: &mut JsObject,
    heap: &mut GcHeap,
    mapped: Option<MappedArguments<'_>>,
) -> Result<(), otter_gc::OutOfMemory> {
    let Some(MappedArguments { context, entries }) = mapped else {
        return with_exotic(obj, heap, (), |slots, ()| {
            slots.set_brand(ExoticBrand::Arguments, true);
        });
    };
    debug_assert!(!entries.is_empty());
    let current = state(*obj, heap);
    let target = current.with_lookup(LookupFact::MappedArguments, true);
    if target != current {
        state_transition::transition_state(obj, heap, target)?;
    }
    // The context remains in its handle until the sidecar owns the edge.
    ensure_exotic(obj, heap)?;
    let sidecar = heap.read_payload(*obj, |body| body.exotic.get());
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let owner = scope.local(sidecar, heap);
    owner
        .borrow_mut(heap)
        .publish_root(&context, entries, (), |slots, entries, ()| {
            slots.set_brand(ExoticBrand::Arguments, true);
            assert!(slots.host_data.is_none());
            let HostData::Arguments(map) =
                slots
                    .host_data
                    .insert(HostData::Arguments(Box::new(MappedArgumentsData {
                        context: crate::context::ContextHandle::null(),
                        entries,
                    })))
            else {
                unreachable!()
            };
            &mut map.context
        });
    Ok(())
}

impl MappedArgumentsData {
    fn position(&self, key: &str) -> Option<usize> {
        let index = key_order::array_index_property_name(key)?;
        self.entries.iter().position(|entry| entry.index == index)
    }

    fn cell(&self, position: usize) -> MappedCell {
        (self.context, self.entries[position].slot)
    }
}

fn resolve_alias(body: &ObjectBody, key: &str) -> Option<(usize, MappedCell)> {
    if !key.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    body.with_exotic(|slots| {
        let HostData::Arguments(map) = slots.host_data.as_ref()? else {
            return None;
        };
        let position = map.position(key)?;
        Some((position, map.cell(position)))
    })?
}

pub(super) fn mapped_argument_cell(body: &ObjectBody, key: &str) -> Option<MappedCell> {
    resolve_alias(body, key).map(|(_, cell)| cell)
}

impl ObjectBody {
    /// Validate against the actual parameter value. In particular, defining
    /// writable:false without a value must capture the live binding.
    pub(super) fn property_and_alias(
        &self,
        heap: &impl crate::heap_read::HeapRead,
        key: &str,
        slot: shape_body::ShapeSlot,
    ) -> (SlotData, Option<usize>) {
        if !slot.is_accessor
            && let Some((position, cell)) = resolve_alias(self, key)
        {
            let data = SlotData {
                flags: slot.flags,
                kind: SlotKind::Data,
                value: mapped_read(heap, cell),
            };
            return (data, Some(position));
        }
        (self.slot_data(heap, slot), None)
    }
}

impl ExoticSlots {
    fn detach_argument(&mut self, position: usize) -> MappedCell {
        let Some(HostData::Arguments(map)) = &mut self.host_data else {
            unreachable!("resolved parameter map")
        };
        let cell = map.cell(position);
        map.entries.remove(position);
        if map.entries.is_empty() {
            self.host_data = None;
        }
        cell
    }
}

pub(super) fn remove_mapped_argument(body: &mut ObjectBody, key: &str) {
    body.try_edit_exotic(|slots| {
        if let Some(HostData::Arguments(map)) = &slots.host_data
            && let Some(position) = map.position(key)
        {
            slots.detach_argument(position);
        }
    });
}

/// ECMA-262 §10.4.4.2. A new value writes through even when the same
/// definition also severs the alias. An accessor only severs it.
pub(crate) struct ParameterUpdate {
    position: usize,
    write: bool,
    detach: bool,
}

impl ParameterUpdate {
    pub(super) fn prepare(position: usize, descriptor: &PartialPropertyDescriptor) -> Option<Self> {
        let write = descriptor.value.is_some();
        let detach = descriptor.is_accessor() || descriptor.writable == Some(false);
        (write || detach).then_some(Self {
            position,
            write,
            detach,
        })
    }

    pub(super) fn commit(self, object: JsObject, heap: &mut GcHeap, stored: Value) {
        let cell = if self.detach {
            heap.edit_current(object, self.position, |body, position| {
                body.edit_exotic(|slots| slots.detach_argument(position))
            })
        } else {
            heap.read_payload(object, |body| {
                body.with_exotic(|slots| {
                    let Some(HostData::Arguments(map)) = &slots.host_data else {
                        unreachable!("resolved parameter map")
                    };
                    map.cell(self.position)
                })
                .expect("mapped arguments sidecar")
            })
        };
        if self.write {
            mapped_write(heap, cell, stored);
        }
    }
}
