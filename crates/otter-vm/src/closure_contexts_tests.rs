//! Closure context birth, weak relocation and retirement proofs.
//!
//! # Contents
//! - Duplicate births, permanent widening, unsubscribe and moving observations.
//!
//! # Invariants
//! - A separate strong owner keeps a real context alive across a scavenge.
//! - The speculative fact cannot keep the context alive after that owner drops.
//!
//! # See also
//! - [`super::ClosureContexts`] owns the production source facts.

use super::*;

fn context(heap: &mut otter_gc::GcHeap) -> Value {
    Value::context(
        crate::context::alloc_context_with_roots(
            heap,
            crate::context::ContextShape {
                scope_function_id: 7,
                scope_index: 0,
                slot_count: 1,
                has_extension: false,
            },
            Value::undefined(),
            |_| false,
            &mut |_| {},
        )
        .expect("context"),
    )
}

#[test]
fn first_context_follows_its_live_owner_and_dies_without_one() {
    use std::cell::Cell;

    struct Source {
        contexts: ClosureContexts,
        live: Cell<Value>,
    }
    impl otter_gc::ExtraRootSource for Source {
        fn trace_extra_roots(&self, trace: &mut otter_gc::RootTrace<'_>) {
            crate::gc_trace::trace_value_cell(&self.live, trace);
        }

        fn process_weak(
            &self,
            visitor: &mut dyn FnMut(otter_gc::raw::RawGc) -> Option<otter_gc::raw::RawGc>,
        ) {
            self.contexts.process_weak(visitor);
        }
    }

    let mut heap = otter_gc::GcHeap::new().expect("heap");
    let first = context(&mut heap);
    let mut contexts = ClosureContexts::default();
    let published_group = contexts
        .record(7, || Some(true), || Some(first))
        .expect("first eligible source publishes");
    assert_eq!(contexts.groups[&0].live.get(), 1 << 7);
    let address = contexts.single(7).unwrap().0;
    let mut published = PublishedContexts::default();
    published.0.insert(0, published_group);
    assert_eq!(published.classified(7), address);
    assert_eq!(published.classified(8), 0);
    assert!(published.single(8).is_none());
    let retired = DependencyFlag::new();
    contexts.subscribe(7, &retired);
    contexts.unsubscribe(7, &retired);
    let active = DependencyFlag::new();
    contexts.subscribe(7, &active);
    let mut source = std::rc::Rc::new(Source {
        contexts,
        live: Cell::new(first),
    });
    otter_gc::GcHeap::with_shared_roots(
        &mut heap,
        |heap| heap,
        source.clone(),
        |heap, source| {
            let contexts = &source.contexts;
            for _ in 0..2 {
                heap.collect_minor_with_roots(&mut |_| {})
                    .expect("scavenge");
            }
            let (moved_address, moved) = contexts.single(7).unwrap();
            assert_eq!(address, moved_address);
            assert_eq!(published.single(7), Some((address, moved)));
            assert_ne!(first.to_bits(), moved.to_bits());
            assert_eq!(source.live.get(), moved);
            assert!(moved.as_context().is_some());
            assert!(!active.is_set());
            source.live.set(Value::undefined());
            heap.collect_full(&mut |_| {}).expect("full collection");
            assert!(active.is_set());
            assert_eq!(contexts.groups[&0].live.get(), 0);
            assert!(!retired.is_set());
            assert!(contexts.single(7).is_none());
            assert_eq!(published.classified(7), 0);
            assert!(published.single(7).is_none());
        },
    );
    let contexts = &mut std::rc::Rc::get_mut(&mut source).unwrap().contexts;
    assert!(
        contexts
            .record(7, || panic!("known"), || panic!("dead"))
            .is_none()
    );
    assert!(contexts.single(7).is_none(), "death is permanent widening");
}

#[test]
fn a_different_context_fires_once_and_permanently_releases_the_first() {
    let mut fact = ClosureContexts::default();
    let group = fact
        .record(63, || Some(true), || None)
        .expect("first group");
    assert_eq!(fact.groups[&0].live.get(), 0);
    assert!(
        fact.record(62, || Some(false), || panic!("ineligible"))
            .is_none()
    );
    assert!(
        fact.record(62, || panic!("known"), || panic!("ineligible"))
            .is_none()
    );
    assert!(
        fact.record(61, || Some(true), || None).is_none(),
        "one publication per group"
    );
    let address = group.classified(63);
    assert_ne!(address, 0);
    for id in 64..1024 {
        assert_eq!(
            fact.record(id, || Some(true), || None).is_some(),
            id % GROUP == 0
        );
    }
    assert_eq!(fact.cells(63).unwrap().classified(63), address);
    assert_eq!(group.classified(62), 0);
    assert!(fact.subscribers.is_empty());
    let mut heap = otter_gc::GcHeap::new().expect("heap");
    let first = context(&mut heap);
    let second = context(&mut heap);
    assert!(
        fact.record(63, || panic!("known"), || Some(first))
            .is_none()
    );
    assert_eq!(fact.single(63).map(|(_, value)| value), Some(first));
    let flag = DependencyFlag::new();
    fact.subscribe(63, &flag);
    assert!(
        fact.record(63, || panic!("known"), || Some(first))
            .is_none()
    );
    assert!(!flag.is_set());
    assert!(
        fact.record(63, || panic!("known"), || Some(second))
            .is_none()
    );
    assert_eq!(fact.groups[&0].live.get(), 0);
    assert!(flag.is_set());
    assert!(fact.single(63).map(|(_, value)| value).is_none());
    assert!(fact.subscribers.is_empty());
    assert!(
        fact.record(63, || panic!("known"), || panic!("widened"))
            .is_none()
    );
    assert!(fact.single(63).map(|(_, value)| value).is_none());
}
