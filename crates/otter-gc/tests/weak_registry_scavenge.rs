//! Young-generation relocation for non-root weak registries.

use otter_gc::raw::RawGc;
use otter_gc::test_support::OpaqueLeaf;

use otter_gc::trace::{BodyTracer, EphemeronVisitor, SafeTraceable};

use otter_gc::{HandleScope, WeakKind};

type Entry = Record<0x60>;
type Reference = Record<0x61>;
type Registry = Record<0x62>;

struct Record<const TAG: u8> {
    key: RawGc,
    value: RawGc,
}

impl<const TAG: u8> SafeTraceable for Record<TAG> {
    const TYPE_TAG: u8 = TAG;
    const WEAK_KIND: Option<WeakKind> = Some(match TAG {
        0x60 => WeakKind::Ephemeron,
        0x61 => WeakKind::WeakRef,
        0x62 => WeakKind::FinalizationRegistry,
        _ => panic!("unknown fixture kind"),
    });

    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}

    fn trace_ephemeron_slots_safe(&mut self, visit: &mut EphemeronVisitor<'_>) {
        visit(&mut self.key, &mut |strong| strong(&mut self.value));
    }
}

#[test]
fn weak_registries_follow_rooted_bodies_and_prune_dead_entries() {
    let mut heap = otter_gc::GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let live = scope
        .alloc(
            &mut heap,
            Reference {
                key: RawGc::NULL,
                value: RawGc::NULL,
            },
        )
        .unwrap();
    let original = live.borrow(&heap).offset();
    heap.alloc(Reference {
        key: RawGc::NULL,
        value: RawGc::NULL,
    })
    .unwrap();
    assert_eq!(heap.weak_ref_count(), 2);
    heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    let moved = live.borrow(&heap).offset();
    assert_ne!(original, moved);
    assert_eq!(heap.weak_refs().len(), 1);
    assert_eq!(heap.weak_refs()[0].offset(), moved);
    assert_eq!(heap.ephemeron_tables(), heap.weak_refs());
    drop(scope);
    heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    assert!(heap.weak_refs().is_empty() && heap.ephemeron_tables().is_empty());
}

#[test]
fn later_table_can_retain_an_earlier_key_until_the_fixpoint() {
    for reverse in [true, false] {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let tables = HandleScope::new(heap.handle_stack());
        let first = heap.alloc(OpaqueLeaf { payload: 1 }).unwrap();
        let mut leaf = |payload| heap.alloc(OpaqueLeaf { payload }).unwrap().raw();
        let middle = leaf(2);
        let last = leaf(3);
        let mut table = |key, value| tables.alloc_old(&mut heap, Entry { key, value }).unwrap();
        let (head, tail) = if reverse {
            let tail = table(middle, last);
            (table(first.raw(), middle), tail)
        } else {
            (table(first.raw(), middle), table(middle, last))
        };
        let mut key = first;
        heap.collect_minor_with_roots(&mut |tracer| tracer.handle(&mut key))
            .unwrap();
        assert_eq!(head.read(&heap, |entry| entry.key), key.raw());
        let moved = head.read(&heap, |entry| entry.value);
        assert!(!moved.is_null());
        assert_ne!(moved, middle);
        tail.read(&heap, |entry| {
            assert_eq!(entry.key, moved);
            assert!(!entry.value.is_null());
            assert_ne!(entry.value, last);
        });
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        for table in [head, tail] {
            assert!(table.read(&heap, |entry| entry.key.is_null()));
        }
    }
}

#[test]
fn unrooted_weak_cycle_cannot_keep_itself_alive() {
    let mut heap = otter_gc::GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let mut target = || {
        heap.alloc(Reference {
            key: RawGc::NULL,
            value: RawGc::NULL,
        })
        .unwrap()
    };
    let a = target();
    let b = target();
    let scope = HandleScope::new(heap.handle_stack());
    let tables = [(a, b), (b, a)].map(|(key, value)| {
        scope
            .alloc_old(
                &mut heap,
                Entry {
                    key: key.raw(),
                    value: value.raw(),
                },
            )
            .unwrap()
    });
    assert_eq!(heap.weak_ref_count(), 2);
    heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    assert_eq!(heap.weak_ref_count(), 0);
    for table in tables {
        assert!(table.read(&heap, |entry| entry.key.is_null()));
    }
}

#[test]
fn late_table_survives_ordered_compaction_across_all_weak_registries() {
    let mut heap = otter_gc::GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let mut key = heap.alloc(OpaqueLeaf { payload: 1 }).unwrap();
    let leaf = heap.alloc(OpaqueLeaf { payload: 2 }).unwrap();
    // The final reference rescues the earlier registry, which in turn
    // rescues its leaf. Unreachable siblings must disappear from both lists.
    let registry = || Registry {
        key: key.raw(),
        value: leaf.raw(),
    };
    heap.alloc(registry()).unwrap();
    let late = heap.alloc(registry()).unwrap();
    let reference = || Reference {
        key: key.raw(),
        value: late.raw(),
    };
    heap.alloc(reference()).unwrap();
    let head = scope.alloc(&mut heap, reference()).unwrap();
    for _ in 0..2 {
        heap.collect_minor_with_roots(&mut |visitor| visitor.handle(&mut key))
            .unwrap();
        let moved = head.read(&heap, |e| {
            assert_eq!(e.key, key.raw());
            e.value
        });
        assert_eq!(heap.weak_refs().len(), 1);
        assert_eq!(heap.weak_refs()[0].offset(), head.borrow(&heap).offset());
        assert_eq!(heap.finalization_registries(), &[moved]);
        assert_eq!(heap.ephemeron_tables(), &[moved, heap.weak_refs()[0]]);
        let mut value = None;
        let mut rescued = None;
        heap.for_each_live_body(|_, body| {
            if body.raw() == moved {
                value = Some(body.downcast::<Registry>().unwrap().value);
            }
            if let Some(leaf) = body.downcast::<OpaqueLeaf>()
                && leaf.payload == 2
            {
                rescued = Some(body.raw());
            }
        });
        assert_eq!(
            value.expect("missing late registry"),
            rescued.expect("missing rescued leaf")
        );
    }
}
