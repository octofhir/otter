//! Collision-chain regression for dictionary keys and slot metadata.
//!
//! # Contents
//! - Growth, deletion and reinsertion through ordinary property operations.
//!
//! # Invariants
//! - Only the receiver root spans collections. Its slots keep the strings alive.
//! - Every atom lands in the last bucket for capacities through 64.
//!
//! # See also
//! - `super::dict_key_hash` selects the bucket used by the dictionary.

use crate::Value;
use crate::heap_read::RootCurrent as _;
use crate::object::{self, DescriptorKind, PropertyDescriptor};
use crate::string::JsString;
use otter_gc::{EmptyRoots, HandleScope};

#[test]
fn colliding_keys_keep_descriptor_order_through_growth_deletion_and_gc() {
    let mut heap = object::fixture_heap();
    heap.set_gc_stress(0, false);
    // Include one interned miss to exercise the entire chain at every size.
    let names = crate::isolate_names::names_mut(&mut heap);
    let keys: Vec<_> = (0..8192)
        .map(|i| format!("collision_{i}"))
        .filter(|key| super::dict_key_hash(names.intern(key)) & 63 == 63)
        .take(35)
        .collect();
    assert_eq!(keys.len(), 35);

    let scope = HandleScope::new(heap.handle_stack());
    let owner = object::alloc_fixture_object_with_roots(&mut heap, &mut |_| {}).unwrap();
    let original = owner.offset();
    let owner = scope.local(owner, &heap);
    let current = |heap: &otter_gc::GcHeap| Value::from_local(heap, &owner).as_object().unwrap();

    for (i, key) in keys[..34].iter().enumerate() {
        let descriptor = if i == 17 {
            PropertyDescriptor::accessor(Some(Value::function(17)), None, true, true)
        } else {
            let text = JsString::from_str(key, &mut heap).unwrap();
            PropertyDescriptor::data(Value::string(text), i % 2 == 1, i % 3 != 0, i != 15)
        };
        let mut receiver = current(&heap);
        assert!(
            object::define_own_property_in_place(&mut receiver, &mut heap, key, descriptor)
                .unwrap()
        );
        if i == 3 {
            heap.collect_minor(EmptyRoots).unwrap();
            assert_ne!(current(&heap).offset(), original, "receiver must move");
            heap.set_gc_stress(1, false);
        }
        assert!(object::get_own_descriptor(current(&heap), &heap, &keys[34]).is_none());
    }

    let mut receiver = current(&heap);
    assert!(object::is_dictionary(receiver, &heap));
    assert!(!object::delete(&mut receiver, &mut heap, &keys[15]).unwrap());
    // Remove the head, a middle entry and the tail, then reuse a name with
    // different attributes. The accessor immediately follows the middle gap.
    for i in [33, 16, 0] {
        assert!(object::delete(&mut receiver, &mut heap, &keys[i]).unwrap());
        assert!(object::get_own_descriptor(receiver, &heap, &keys[i]).is_none());
    }
    let replacement = PropertyDescriptor::data(Value::number_i32(77), true, false, true);
    assert!(
        object::define_own_property_in_place(&mut receiver, &mut heap, &keys[16], replacement)
            .unwrap()
    );
    heap.collect_full(&mut |_| {}).unwrap();

    let receiver = current(&heap);
    let order = (1usize..33).filter(|&i| i != 16).chain([16]);
    object::with_properties(receiver, &heap, |properties| {
        assert!(
            properties
                .keys()
                .eq(order.clone().map(|i| keys[i].as_str()))
        );
        assert!(
            properties.enumerable_keys().eq(order
                .clone()
                .filter(|&i| i != 16 && i % 3 != 0)
                .map(|i| keys[i].as_str()))
        );
    });
    for i in order {
        let descriptor = object::get_own_descriptor(receiver, &heap, &keys[i]).unwrap();
        assert_eq!(descriptor.enumerable(), i != 16 && i % 3 != 0);
        assert_eq!(descriptor.configurable(), i != 15);
        match (i, descriptor.kind) {
            (17, DescriptorKind::Accessor { getter, setter }) => {
                assert_eq!(getter, Some(Value::function(17)));
                assert_eq!(setter, None);
            }
            (16, DescriptorKind::Data { value }) => {
                assert!(descriptor.flags.writable());
                assert_eq!(value, Value::number_i32(77));
            }
            (_, DescriptorKind::Data { value }) => {
                assert_ne!(i, 17);
                assert_eq!(descriptor.flags.writable(), i % 2 == 1);
                assert_eq!(
                    value.as_string(&heap).unwrap().to_lossy_string(&heap),
                    keys[i]
                );
            }
            _ => panic!("unexpected accessor at {i}"),
        }
    }
}
