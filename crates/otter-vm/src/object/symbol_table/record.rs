//! Four tagged words for one symbol-keyed own property.
//!
//! # Contents
//! - [encode], [key] and [slot] translate between table storage and descriptors.
//! - [private], [accessor], [flags] and [set_flags] inspect or change attributes.
//!
//! # Invariants
//! Every word is a valid [Value]. The key and both payload words can be
//! relocated independently. A tagged Int32 stores the flag byte, Private
//! Name bit, slot kind and accessor presence bits. An unused payload word
//! holds undefined, so replacing a descriptor cannot retain an old edge.
//!
//! # See also
//! [super::SymbolPropsBody] owns the live records and their tracing.

#![forbid(unsafe_code)]

use crate::Value;
use crate::object::{PropertyFlags, SlotData, SlotKind};
use crate::symbol::{JsSymbol, SymbolHandle};

/// Symbol, metadata, data value or getter, setter.
pub(super) type Record = [u64; 4];

const FLAGS: i32 = u8::MAX as i32;
const PRIVATE: i32 = 1 << 8;
const ACCESSOR: i32 = 1 << 9;
const GETTER: i32 = 1 << 10;
const SETTER: i32 = 1 << 11;

#[inline]
fn metadata(words: &Record) -> i32 {
    Value::from_abi_bits(words[1])
        .as_i32()
        .expect("symbol record metadata must be an Int32")
}

#[inline]
pub(super) fn encode(key: JsSymbol, slot: SlotData) -> Record {
    let mut meta = i32::from(slot.flags.bits());
    if key.is_private_name() {
        meta |= PRIVATE;
    }
    let (first, second) = match slot.kind {
        SlotKind::Data => (slot.value, Value::undefined()),
        SlotKind::Accessor(pair) => {
            meta |= ACCESSOR;
            if pair.getter.is_some() {
                meta |= GETTER;
            }
            if pair.setter.is_some() {
                meta |= SETTER;
            }
            (
                pair.getter.unwrap_or_else(Value::undefined),
                pair.setter.unwrap_or_else(Value::undefined),
            )
        }
    };
    [
        Value::symbol(key).to_bits(),
        Value::number_i32(meta).to_bits(),
        first.to_bits(),
        second.to_bits(),
    ]
}

/// Decode only a current, pinned record. The collector visits the key
/// word directly during relocation, before a typed lookup is possible.
#[inline]
pub(super) fn key(words: &Record) -> SymbolHandle {
    Value::from_abi_bits(words[0])
        .as_symbol_gc()
        .expect("symbol record key must be a Symbol")
}

#[inline]
pub(super) fn slot(words: &Record) -> SlotData {
    let meta = metadata(words);
    let flags = PropertyFlags::from_bits(meta as u8);
    let first = Value::from_abi_bits(words[2]);
    if meta & ACCESSOR == 0 {
        return SlotData {
            flags,
            kind: SlotKind::Data,
            value: first,
        };
    }
    SlotData {
        flags,
        kind: SlotKind::accessor(
            (meta & GETTER != 0).then_some(first),
            (meta & SETTER != 0).then_some(Value::from_abi_bits(words[3])),
        ),
        value: Value::undefined(),
    }
}

#[inline]
pub(super) fn private(words: &Record) -> bool {
    metadata(words) & PRIVATE != 0
}

#[inline]
pub(super) fn accessor(words: &Record) -> bool {
    metadata(words) & ACCESSOR != 0
}

#[inline]
pub(super) fn flags(words: &Record) -> PropertyFlags {
    PropertyFlags::from_bits(metadata(words) as u8)
}

#[inline]
pub(super) fn set_flags(words: &mut Record, flags: PropertyFlags) {
    let meta = (metadata(words) & !FLAGS) | i32::from(flags.bits());
    words[1] = Value::number_i32(meta).to_bits();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_updates_preserve_key_payload_and_accessor_presence() {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        for is_private in [false, true] {
            let symbol = if is_private {
                JsSymbol::new_private(&mut heap, None)
            } else {
                JsSymbol::new(&mut heap, None)
            }
            .unwrap();
            let initial = PropertyFlags::data_default();
            let changed = PropertyFlags::empty();
            let data = encode(
                symbol,
                SlotData {
                    flags: initial,
                    kind: SlotKind::Data,
                    value: Value::number_f64(-0.0),
                },
            );
            assert_eq!(key(&data), symbol.handle());
            assert!(!accessor(&data));
            assert_eq!(private(&data), is_private);
            assert_eq!(
                slot(&data).value.to_bits(),
                Value::number_f64(-0.0).to_bits()
            );
            assert_eq!(data[3], Value::undefined().to_bits());

            let options = [None, Some(Value::undefined()), Some(Value::function_id(37))];
            for getter in options {
                for setter in options {
                    let mut record = encode(
                        symbol,
                        SlotData {
                            flags: initial,
                            kind: SlotKind::accessor(getter, setter),
                            value: Value::undefined(),
                        },
                    );
                    assert_eq!(flags(&record), initial);
                    set_flags(&mut record, changed);
                    assert_eq!(key(&record), symbol.handle());
                    assert_eq!(private(&record), is_private);
                    assert!(accessor(&record));
                    assert_eq!(flags(&record), changed);
                    let decoded = slot(&record);
                    assert_eq!(decoded.flags, changed);
                    let SlotKind::Accessor(pair) = decoded.kind else {
                        panic!("accessor changed kind");
                    };
                    assert_eq!(pair.getter, getter);
                    assert_eq!(pair.setter, setter);
                }
            }
        }
    }
}
