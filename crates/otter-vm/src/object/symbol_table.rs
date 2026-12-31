//! Managed insertion-ordered symbol descriptor storage for ordinary objects.
//!
//! # Contents
//! - Four-word descriptor records, tracing and function liveness.
//! - Rooted table growth with actual cap admission and noncollecting copying.
//! - Descriptor reads/publication, deletion, ordering and integrity attributes.
//!
//! # Invariants
//! - Ordinary objects and Array expando objects use one table/type/tag/layout.
//! - All words are valid tagged values. Unused records contain only zeros.
//! - Capacity growth roots the old table until its current records are copied.
//! - No payload borrow encloses allocation; writes require prepared capacity.
//! - Existing entries update without allocation or cap reservation.
//!
//! # See also
//! - `super::descriptor_install` owns object descriptor publication.
//! - `crate::object_internal_ops::array_define` owns Array descriptor validation.

use super::{PropertyDescriptor, PropertyFlags, SlotData};
use crate::Value;
use crate::heap_read::{CurrentPayload as _, inspect, install_bank, words_from};
use crate::symbol::{JsSymbol, SymbolHandle, WellKnown};
use otter_gc::{BodyTracer, GcHeap, heap::PendingRoots, trace::WordTrace};

mod record;

use record::Record;
const WIDTH: usize = size_of::<Record>() / size_of::<u64>();

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`SymbolPropsBody`].
pub(crate) const SYMBOL_PROPS_BODY_TYPE_TAG: u8 = 0x3b;

/// Handle to the ordinary-object symbol descriptor table.
pub(crate) type SymbolPropsHandle = otter_gc::Gc<SymbolPropsBody>;

/// One symbol-keyed own property.
pub(super) type SymbolProp = (crate::symbol::JsSymbol, SlotData);

/// The symbol body owns its description. Entries retain only its tagged
/// handle, attribute metadata and two descriptor values.
#[repr(C, align(8))]
pub(crate) struct SymbolPropsBody {
    capacity: u32,
    len: u32,
}

impl otter_gc::heap::WordPayload for SymbolPropsBody {
    type Word = u64;
    const MUTABLE_BANK: bool = true;
}

impl otter_gc::SafeTraceable for SymbolPropsBody {
    otter_gc::image_scalars!(capacity, len; words);
    const TYPE_TAG: u8 = SYMBOL_PROPS_BODY_TYPE_TAG;
    const WORD_TRACE: Option<WordTrace<Self>> =
        Some(WordTrace::initialized(Value::trace_tagged_slot));
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

impl SymbolPropsBody {
    pub(crate) fn capacity(&self) -> usize {
        self.capacity as usize
    }
    fn len(&self) -> usize {
        self.len as usize
    }

    fn live<'a>(&self, words: &'a [u64]) -> &'a [Record] {
        &words.as_chunks::<WIDTH>().0[..self.len()]
    }
}

pub(crate) fn visit_function_ids(
    live: otter_gc::LivePayload<'_>,
    visitor: &mut dyn FnMut(u32),
) -> bool {
    let Some((body, words)) = live.downcast_words::<SymbolPropsBody>() else {
        return false;
    };
    for entry in body.live(words) {
        for &bits in &entry[2..] {
            crate::code_liveness::visit_value(&Value::from_abi_bits(bits), visitor);
        }
    }
    true
}

#[derive(Clone, Copy, Default)]
pub(super) struct Entries<'a>(&'a [Record]);

pub(super) fn read<R>(
    heap: &GcHeap,
    table: SymbolPropsHandle,
    visit: impl FnOnce(Entries<'_>) -> R,
) -> R {
    inspect(heap, table, |pin| {
        pin.read_words(|body, words| visit(Entries(body.live(words))))
    })
}

impl Entries<'_> {
    pub(super) fn is_empty(self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn find(self, key: SymbolHandle) -> Option<(usize, SlotData)> {
        let bits = Value::symbol_gc(key).to_bits();
        self.0
            .iter()
            .enumerate()
            .find(|(_, words)| words[0] == bits)
            .map(|(index, words)| (index, record::slot(words)))
    }

    pub(super) fn well_known(self, heap: &GcHeap, tag: WellKnown) -> Option<SlotData> {
        self.0
            .iter()
            .find(|words| {
                JsSymbol::from_handle(heap, record::key(words)).well_known_tag() == Some(tag)
            })
            .map(record::slot)
    }

    pub(super) fn extend(self, heap: &GcHeap, output: &mut Vec<SymbolProp>) {
        output.extend(self.0.iter().map(|words| {
            (
                JsSymbol::from_handle(heap, record::key(words)),
                record::slot(words),
            )
        }));
    }

    pub(super) fn all_public(self, mut check: impl FnMut(PropertyFlags, bool) -> bool) -> bool {
        self.0.iter().all(|words| {
            record::private(words) || check(record::flags(words), record::accessor(words))
        })
    }
}

pub(super) fn apply_integrity(
    heap: &mut GcHeap,
    table: SymbolPropsHandle,
    level: super::descriptor_mutation::IntegrityLevel,
) {
    install_bank(heap, table, (), level, |body, words, (), level| {
        for entry in &mut words.as_chunks_mut::<WIDTH>().0[..body.len()] {
            if !record::private(entry) {
                record::set_flags(
                    entry,
                    level.flags(record::flags(entry), record::accessor(entry)),
                );
            }
        }
    })
}

pub(super) fn remove(heap: &mut GcHeap, table: SymbolPropsHandle, index: usize) {
    install_bank(heap, table, (), index, |body, words, (), index| {
        let entries = &mut words.as_chunks_mut::<WIDTH>().0[..body.len()];
        assert!(index < entries.len());
        entries.copy_within(index + 1.., index);
        entries[body.len() - 1] = [0; WIDTH];
        body.len -= 1;
    })
}

pub(super) fn prepend(body: &mut SymbolPropsBody, words: &mut [u64], entries: Vec<SymbolProp>) {
    let count = entries.len();
    let end = body.len() + count;
    let dst = &mut words.as_chunks_mut::<WIDTH>().0[..end];
    dst.copy_within(..body.len(), count);
    for (target, (key, slot)) in dst.iter_mut().zip(entries) {
        *target = record::encode(key, slot);
    }
    body.len = end as u32;
}

pub(super) fn put_descriptor(
    heap: &mut GcHeap,
    table: SymbolPropsHandle,
    index: Option<usize>,
    key: JsSymbol,
    descriptor: PropertyDescriptor,
) {
    install_bank(
        heap,
        table,
        (key, descriptor),
        index,
        |body, words, (key, descriptor), index| {
            let entries = words.as_chunks_mut::<WIDTH>().0;
            let updated = record::encode(key, SlotData::from_descriptor(descriptor));
            if let Some(index) = index {
                debug_assert_eq!(record::key(&entries[index]), key.handle());
                entries[index] = updated;
            } else {
                entries[body.len()] = updated;
                body.len += 1;
            }
        },
    )
}

/// Prepare `additional` append slots, preserving the old table on actual
/// allocator failure.
/// The caller roots its receiver and pending key/descriptor through external_visit
/// or the heap's normal root providers. This owner roots the actual table slot.
pub(crate) fn reserve_table(
    handle: &mut SymbolPropsHandle,
    heap: &mut GcHeap,
    additional: usize,
    external_visit: &mut PendingRoots<'_>,
) -> Result<(), otter_gc::OutOfMemory> {
    let (len, capacity) = if handle.is_null() {
        (0, 0)
    } else {
        heap.read_payload(*handle, |table| (table.len(), table.capacity()))
    };
    if len + additional <= capacity {
        return Ok(());
    }
    let grown = (capacity * 2).max(2).max(len + additional);
    let empty = SymbolPropsBody {
        capacity: u32::try_from(grown).expect("symbol table capacity"),
        len: 0,
    };
    let words = grown.saturating_mul(WIDTH);
    // Reload the source only after collecting admission. Birth traces the
    // completed words once, with no intermediate descriptor allocation.
    let replacement = if handle.is_null() {
        words_from::<_, SymbolPropsBody, 0>(heap, [], empty, words, external_visit, |_, _, _| {})?
    } else {
        words_from(
            heap,
            [*handle],
            empty,
            words,
            external_visit,
            |target, [source], dst| {
                source.read_words(|body, src| {
                    let used = body.len() * WIDTH;
                    dst[..used].copy_from_slice(&src[..used]);
                    target.len = body.len;
                });
            },
        )?
    };
    *handle = replacement;
    Ok(())
}

#[cfg(test)]
mod array_expando_tests;
