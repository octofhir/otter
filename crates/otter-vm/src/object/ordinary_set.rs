//! Ordinary assignment gates over the sole descriptor publication owner.
//!
//! # Contents
//! - [resolve_assignment] stops at the first descriptor or exotic prototype.
//! - [own_assignment] resolves a single own entry without inheriting a setter.
//! - Symbol-keyed writes with the same descriptor rejection contract.
//! - Non-collecting dictionary overwrites and in-capacity string appends.
//!
//! # Invariants
//! - `Ok(false)` means an ECMAScript assignment rejection, never actual OOM.
//! - A resolved own field or symbol entry is valid only until reentry or a layout change.
//! - Existing writable data preserves attributes. Accessors dispatch before publication.
//! - Missing keys use ordinary default data attributes only on extensible objects.
//! - Descriptor installation roots all pending receiver/key/value/shape slots.
//! - Dictionary stores check the slot and prototype chain and commit in one
//!   heap borrow. No receiver or reserved slot escapes for later use.
//! - Construction uses CreateDataProperty through descriptor installation directly.
//!
//! # See also
//! - `super::descriptor_install` owns preparation and noncollecting publication.
//! - `super::lookup` describes the preceding receiver/prototype resolver.

use super::*;

/// A physical own slot, valid until reentry or a layout change. A side-table
/// data write preserves the flags obtained while locating its record.
pub(crate) enum SlotLocation {
    Field(u32),
    Symbol { index: usize, flags: PropertyFlags },
}

/// Resolve OrdinarySet up to the receiver phase, without executing guest code.
/// Inherited data permits a new own property. Its slot never belongs to the write.
pub(crate) fn resolve_assignment(
    target: JsObject,
    heap: &GcHeap,
    key: AtomizedPropertyKey<'_>,
    same_receiver: bool,
) -> (SetOutcome, Option<SlotLocation>) {
    let atom = key.atom().id();
    let symbol = key.symbol_handle();
    let (own, parent, extensible) = heap.read_payload(target, |body| {
        (
            assignment_slot(heap, body, atom, symbol),
            body.prototype().as_value(),
            body.extensible(),
        )
    });
    if let Some((outcome, slot)) = own {
        let writable = same_receiver && matches!(outcome, SetOutcome::AssignData);
        return (outcome, writable.then_some(slot));
    }
    let mut outcome = inherited(heap, parent, atom, symbol);
    if same_receiver && !extensible && matches!(outcome, SetOutcome::AssignData) {
        outcome = SetOutcome::Reject {
            reason: SetRejectReason::NonExtensible,
        };
    }
    (outcome, None)
}

/// One read per ordinary prototype. An opaque link delegates to the
/// value-level method, including for a symbol or an uninterned spelling.
fn inherited(
    heap: &GcHeap,
    mut parent: Option<Value>,
    atom: AtomId,
    symbol: Option<crate::symbol::SymbolHandle>,
) -> SetOutcome {
    for _ in 1..PROTO_CHAIN_HARD_CAP {
        let Some(value) = parent else {
            return SetOutcome::AssignData;
        };
        let Some(object) = value.as_object() else {
            return SetOutcome::ExoticParent { parent: value };
        };
        let (outcome, next) = heap.read_payload(object, |body| {
            if body.state().is_opaque() || intrinsic_brand::has_array_prototype_brand(body) {
                return (Some(SetOutcome::ExoticParent { parent: value }), None);
            }
            let outcome = assignment_slot(heap, body, atom, symbol).map(|(outcome, _)| outcome);
            (outcome, body.prototype().as_value())
        });
        if let Some(outcome) = outcome {
            return outcome;
        }
        parent = next;
    }
    match parent {
        Some(parent) => SetOutcome::ExoticParent { parent },
        None => SetOutcome::AssignData,
    }
}

/// A binding or storage operation that must not consult the prototype chain.
pub(crate) fn own_assignment(
    object: JsObject,
    heap: &GcHeap,
    key: AtomizedPropertyKey<'_>,
) -> Option<(SetOutcome, SlotLocation)> {
    heap.read_payload(object, |body| {
        assignment_slot(heap, body, key.atom().id(), key.symbol_handle())
    })
}

fn assignment_slot(
    heap: &GcHeap,
    body: &ObjectBody,
    atom: AtomId,
    symbol: Option<crate::symbol::SymbolHandle>,
) -> Option<(SetOutcome, SlotLocation)> {
    use SetOutcome::*;
    let (slot, flags, kind) = if let Some(slot) = own_atom_slot(heap, body, atom) {
        let kind = if slot.is_accessor {
            body.slot_data(heap, slot).kind
        } else {
            SlotKind::Data
        };
        (SlotLocation::Field(slot.offset), slot.flags, kind)
    } else {
        let symbol = symbol?;
        let (index, entry) = body.with_symbol_props(heap, |entries| entries.find(symbol))?;
        let flags = entry.flags;
        (SlotLocation::Symbol { index, flags }, flags, entry.kind)
    };
    let outcome = match kind {
        SlotKind::Accessor(pair) => match pair.setter {
            Some(setter) => InvokeSetter { setter },
            None => Reject {
                reason: SetRejectReason::AccessorWithoutSetter,
            },
        },
        SlotKind::Data if flags.writable() => AssignData,
        SlotKind::Data => Reject {
            reason: SetRejectReason::NonWritable,
        },
    };
    Some((outcome, slot))
}

/// Resolve and write a computed string key without collecting or running JS.
/// An uninterned spelling cannot exist on any ordinary prototype. Opaque
/// links still require the full Set driver. A generated leaf supplies only a
/// cached atom, so it never decodes a key or grows the interner.
pub(crate) fn store_dictionary_string(
    mut object: JsObject,
    heap: &mut GcHeap,
    atom: AtomId,
    unresolved: Option<JsString>,
    value: Value,
) -> bool {
    let Some((index, append, parent)) = heap.read_payload(object, |body| {
        let state = body.state();
        // The canonical Array prototype holds the prototype role from
        // birth, including after normalization to dictionary storage.
        if !state.is_dictionary() || state.is_opaque() || state.is_prototype() {
            return None;
        }
        if let Some(index) = body.dictionary_index_get(atom) {
            let index = index as usize;
            let (flags, accessor) = body.slot_attrs(heap, index);
            return (flags.writable() && !accessor).then_some((index, false, None));
        }
        if !state.is_extensible() {
            return None;
        }
        let index = descriptor_install::dictionary_append_index(body)?;
        Some((index, true, body.prototype().as_value()))
    }) else {
        return false;
    };
    if !append {
        write_layout_slot(&mut object, heap, index, value);
        return true;
    }
    if !matches!(inherited(heap, parent, atom, None), SetOutcome::AssignData) {
        return false;
    }
    let atom = if atom == AtomId::NONE {
        let Some(key) = unresolved else {
            return false;
        };
        let name = key.to_key_spelling(heap);
        let atom = crate::isolate_names::names_mut(heap).intern(&name);
        crate::string::gc_body::cache_atom(heap, key.handle(), atom);
        atom
    } else {
        atom
    };
    descriptor_install::append_reserved_dictionary_data(object, heap, index, atom, value);
    true
}

pub(super) fn symbol(
    object: &mut JsObject,
    heap: &mut GcHeap,
    key: JsSymbol,
    value: Value,
) -> Result<bool, otter_gc::OutOfMemory> {
    let atom = key.minted_atom(heap).unwrap_or(AtomId::NONE);
    let property = AtomizedPropertyKey::symbol(atom, key.handle());
    match own_assignment(*object, heap, property) {
        Some((SetOutcome::AssignData, slot)) => {
            write_resolved_data(*object, heap, property, slot, value);
            Ok(true)
        }
        Some(_) => Ok(false),
        None => descriptor_install::append_symbol(
            object,
            heap,
            key,
            PropertyDescriptor::data(value, true, true, true),
        ),
    }
}

#[cfg(test)]
mod tests;
