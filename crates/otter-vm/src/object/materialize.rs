//! Convert an ordinary hidden class to its dictionary layout.
//!
//! # Contents
//! - [prepare] walks the shape chain once for names, flags and source slots.
//! - [Tables::install] moves symbols and compacts strings before the caller
//!   publishes the final shape for an append, integrity change or conversion.
//! - [convert] handles a direct transition, optionally omitting a deleted slot.
//! - [replace_symbol] publishes a validated replacement during that transfer.
//!
//! # Invariants
//! - A deleted slot never enters the new tables. Source offsets refer to
//!   the original shape until all retained values have been read.
//! - Only atoms, offsets, attributes and scoped handles cross reservations.
//!   The receiver and pending values are forwarded on every allocation.
//! - No fallible work remains when the first prepared table is installed.
//!
//! # See also
//! - [super::dictionary] owns the atom table and its collision chains.
//! - [super::symbol_table] owns the dictionary object's symbol entries.

#![forbid(unsafe_code)]

use super::*;
use otter_gc::{HandleScope, Local, OutOfMemory};

pub(super) struct Tables<'s> {
    owner: Local<'s, ExoticSlots>,
    slots: Local<'s, SlotMetaBody>,
    keys: Local<'s, dictionary::DictKeysBody>,
    offsets: Option<Vec<usize>>,
    symbols: Vec<(Local<'s, crate::symbol::SymbolBody>, shape_body::ShapeSlot)>,
}

impl Tables<'_> {
    /// Count retained strings before a source slot or the end of the shape.
    pub(super) fn string_index(&self, source: usize) -> usize {
        self.offsets
            .as_ref()
            .map_or(source, |offsets| offsets.partition_point(|&i| i < source))
    }

    fn install_tables(&self, heap: &mut GcHeap) {
        self.owner
            .store_field(heap, &self.slots, otter_gc::gc_field!(ExoticSlots, slots));
        self.owner.store_field(
            heap,
            &self.keys,
            otter_gc::gc_field!(ExoticSlots, dictionary_keys),
        );
    }
}

/// Prepare the final string layout. A caller about to append reserves
/// the incoming descriptor together with the retained descriptors.
pub(super) fn prepare<'s>(
    obj: &mut JsObject,
    heap: &mut GcHeap,
    pending: &mut [Value],
    scope: &'s HandleScope,
    omit: Option<usize>,
    spare: usize,
) -> Result<Option<Tables<'s>>, OutOfMemory> {
    if is_dictionary(*obj, heap) {
        return Ok(None);
    }
    ensure_exotic_with_pending_values(obj, heap, pending)?;
    let mut shape = shape(*obj, heap);
    let count = shape_body::property_count_of(shape) as usize;
    let mut keys = Vec::with_capacity(count);
    let mut metas = Vec::with_capacity(count);
    let mut offsets =
        (omit.is_some() || shape_body::has_symbol_keys(shape)).then(|| Vec::with_capacity(count));
    let mut symbols = Vec::new();
    // Each transition owns exactly one field. The walk runs newest first.
    for index in (0..count).rev() {
        shape = heap.read_payload(shape, |node| {
            debug_assert_eq!(node.own_offset() as usize, index);
            if Some(index) != omit {
                let atom = node.transition_atom();
                if atom.is_string() {
                    keys.push(atom);
                    metas.push(SlotMeta {
                        flags: node.own_flags(),
                        is_accessor: node.own_is_accessor(),
                        watched: false,
                    });
                    if let Some(offsets) = &mut offsets {
                        offsets.push(index);
                    }
                } else {
                    let symbol = node
                        .transition_key()
                        .as_symbol()
                        .expect("symbol transition");
                    symbols.push((scope.local(symbol, heap), node.own_slot()));
                }
            }
            node.parent()
        });
    }
    keys.reverse();
    metas.reverse();
    if let Some(offsets) = &mut offsets {
        offsets.reverse();
    }
    symbols.reverse();
    // A symbol that leaves the slab already frees a word for the append.
    let needed = metas.len() + spare;
    if needed > count {
        reserve_slot_capacity(obj, heap, needed, pending)?;
    }
    let slots = with_rooted_receiver(obj, heap, |heap, _| {
        slot_meta_table_from(heap, &metas, needed, &mut pending_roots(pending))
    })?;
    let slots = scope.local(slots, heap);
    let keys = dict_keys_table_for_install(obj, heap, Some(&keys), pending)?
        .expect("ordered atoms always prepare a table");
    let keys = scope.local(keys, heap);
    if !symbols.is_empty() {
        reserve_symbol_prop_capacity(obj, heap, symbols.len(), &mut pending_roots(pending))?;
    }
    Ok(Some(Tables {
        owner: scope.local(heap.read_payload(*obj, |body| body.exotic.get()), heap),
        slots,
        keys,
        offsets,
        symbols,
    }))
}

pub(super) fn convert(
    obj: &mut JsObject,
    heap: &mut GcHeap,
    omit: Option<usize>,
) -> Result<(), OutOfMemory> {
    let scope = HandleScope::new(heap.handle_stack());
    let Some(tables) = prepare(obj, heap, &mut [], &scope, omit, 0)? else {
        debug_assert!(omit.is_none());
        return Ok(());
    };
    tables.into_dictionary(*obj, heap, None);
    Ok(())
}

/// The shape holds the key through reservation. Only the two possible
/// payload words of the merged descriptor need additional roots.
pub(super) fn replace_symbol(
    obj: &mut JsObject,
    heap: &mut GcHeap,
    offset: u32,
    mut updated: SlotData,
) -> Result<(), OutOfMemory> {
    let scope = HandleScope::new(heap.handle_stack());
    let tables = match &mut updated.kind {
        SlotKind::Data => prepare(
            obj,
            heap,
            std::slice::from_mut(&mut updated.value),
            &scope,
            None,
            0,
        )?,
        SlotKind::Accessor(pair) => {
            let mut values = [
                pair.getter.unwrap_or_default(),
                pair.setter.unwrap_or_default(),
            ];
            let tables = prepare(obj, heap, &mut values, &scope, None, 0)?;
            pair.getter = pair.getter.map(|_| values[0]);
            pair.setter = pair.setter.map(|_| values[1]);
            tables
        }
    }
    .expect("symbol field belongs to a shape");
    tables.into_dictionary(*obj, heap, Some((offset, updated)));
    Ok(())
}

impl Tables<'_> {
    pub(super) fn into_dictionary(
        self,
        obj: JsObject,
        heap: &mut GcHeap,
        replacement: Option<(u32, SlotData)>,
    ) {
        self.install(obj, heap, replacement);
        heap.edit_current(obj, (), |body, ()| body.enter_dictionary_mode(false));
    }

    /// The caller must publish the dictionary shape before any allocation.
    pub(super) fn install(
        self,
        obj: JsObject,
        heap: &mut GcHeap,
        mut replacement: Option<(u32, SlotData)>,
    ) {
        // Reload values and symbol identities after the final collecting reserve.
        let symbols: Vec<_> = heap.read_payload(obj, |body| {
            self.symbols
                .iter()
                .map(|(key, slot)| {
                    let symbol = JsSymbol::from_handle(heap, key.for_store(heap));
                    let data = match replacement.take_if(|(offset, _)| *offset == slot.offset) {
                        Some((_, updated)) => updated,
                        None => body.slot_data(heap, *slot),
                    };
                    (symbol, data)
                })
                .collect()
        });
        assert!(
            replacement.is_none(),
            "replacement must name a transferred symbol"
        );
        self.install_tables(heap);
        if let Some(offsets) = self.offsets {
            heap.edit_current(obj, offsets, |body, offsets| {
                body.compact_dictionary_slots(&offsets)
            });
        }
        if !symbols.is_empty() {
            struct Spill(Vec<(JsSymbol, SlotData)>);
            impl otter_gc::GcStore for Spill {
                fn visit_gc_edges(&self, visitor: &mut (impl FnMut(otter_gc::GcEdge) + ?Sized)) {
                    for (key, slot) in &self.0 {
                        key.visit_gc_edges(visitor);
                        slot.to_descriptor().visit_gc_edges(visitor);
                    }
                }
            }
            let table =
                heap.read_payload(obj, |body| body.with_exotic(|e| e.symbol_props).unwrap());
            crate::heap_read::install_bank(
                heap,
                table,
                Spill(symbols),
                (),
                |table, words, Spill(symbols), ()| symbol_table::prepend(table, words, symbols),
            );
        }
    }
}
