//! Young-generation relocation for non-root weak registries.

use otter_gc::test_support::OpaqueLeaf;

use otter_gc::raw::RawGc;
use otter_gc::trace::{BodyTracer, EphemeronVisitor, SafeTraceable};

#[test]
fn weak_ref_registry_updates_forwarded_young_handles() {
    let mut heap = otter_gc::GcHeap::new().expect("heap");
    let weak = heap.alloc(OpaqueLeaf { payload: 1 }).expect("weak");
    let original = weak.raw();
    heap.register_weak_ref(weak);

    let mut root = weak;
    let mut roots = |visitor: &mut otter_gc::BodyTracer<'_>| {
        visitor.handle(&mut root);
    };
    heap.collect_minor_with_roots(&mut roots).expect("minor GC");

    assert_eq!(heap.weak_refs_snapshot(), vec![root.raw()]);
    assert_ne!(root.raw(), original);
}

#[test]
fn weak_ref_registry_prunes_dead_young_handles() {
    let mut heap = otter_gc::GcHeap::new().expect("heap");
    let weak = heap.alloc(OpaqueLeaf { payload: 1 }).expect("weak");
    heap.register_weak_ref(weak);

    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");

    assert_eq!(heap.weak_ref_count(), 0);
}

#[test]
fn ephemeron_registry_updates_forwarded_young_handles() {
    let mut heap = otter_gc::GcHeap::new().expect("heap");
    let table = heap.alloc(OpaqueLeaf { payload: 1 }).expect("table");
    let original = table.raw();
    heap.register_ephemeron_table(table);

    let mut root = table;
    let mut roots = |visitor: &mut otter_gc::BodyTracer<'_>| {
        visitor.handle(&mut root);
    };
    heap.collect_minor_with_roots(&mut roots).expect("minor GC");

    assert_eq!(heap.ephemeron_tables_snapshot(), vec![root.raw()]);
    assert_ne!(root.raw(), original);
}

#[test]
fn ephemeron_registry_prunes_dead_young_handles() {
    let mut heap = otter_gc::GcHeap::new().expect("heap");
    let table = heap.alloc(OpaqueLeaf { payload: 1 }).expect("table");
    heap.register_ephemeron_table(table);

    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");

    assert_eq!(heap.ephemeron_table_count(), 0);
}

struct Entry {
    key: RawGc,
    value: RawGc,
}

impl SafeTraceable for Entry {
    const TYPE_TAG: u8 = 0x60;

    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}

    fn trace_ephemeron_slots_safe(&mut self, visit: &mut EphemeronVisitor<'_>) {
        visit(&mut self.key, &mut |strong| strong(&mut self.value));
    }
}

#[test]
fn later_table_can_retain_an_earlier_key_until_the_fixpoint() {
    for reverse in [true, false] {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let mut leaf = |payload| heap.alloc(OpaqueLeaf { payload }).unwrap().raw();
        let first = leaf(1);
        let middle = leaf(2);
        let last = leaf(3);
        let head = heap
            .alloc_old(Entry {
                key: first,
                value: middle,
            })
            .unwrap();
        let tail = heap
            .alloc_old(Entry {
                key: middle,
                value: last,
            })
            .unwrap();
        for table in if reverse { [tail, head] } else { [head, tail] } {
            heap.register_ephemeron_table(table);
        }
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let _key = scope.local(heap.cast_raw_if_type::<OpaqueLeaf>(first).unwrap());
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        let moved = heap.read_payload(head, |entry| entry.value);
        assert!(!moved.is_null());
        assert_ne!(moved, middle);
        heap.read_payload(tail, |entry| {
            assert_eq!(entry.key, moved);
            assert!(!entry.value.is_null());
            assert_ne!(entry.value, last);
        });
        drop(scope);
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        for table in [head, tail] {
            assert!(heap.read_payload(table, |entry| entry.key.is_null()));
        }
    }
}

#[test]
fn unrooted_weak_cycle_cannot_keep_itself_alive() {
    let mut heap = otter_gc::GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let a = heap.alloc(OpaqueLeaf { payload: 1 }).unwrap();
    let b = heap.alloc(OpaqueLeaf { payload: 2 }).unwrap();
    let tables = [(a, b), (b, a)].map(|(key, value)| {
        let table = heap
            .alloc_old(Entry {
                key: key.raw(),
                value: value.raw(),
            })
            .unwrap();
        heap.register_ephemeron_table(table);
        table
    });
    heap.register_weak_ref(a);
    heap.register_weak_ref(b);
    heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    assert_eq!(heap.weak_ref_count(), 0);
    for table in tables {
        assert!(heap.read_payload(table, |entry| entry.key.is_null()));
    }
}
