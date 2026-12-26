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

    struct Source<'a> {
        contexts: &'a ClosureContexts,
        live: Cell<Value>,
    }
    impl otter_gc::ExtraRootSource for Source<'_> {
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
    contexts.prepare_pending(7);
    contexts.observe(7, first);
    let address = contexts.single(7).unwrap().0;
    let mut published = PublishedContexts::default();
    published
        .0
        .insert(0, contexts.groups[&0].cells.clone().unwrap());
    assert_eq!(published.classified(7), address);
    assert_eq!(published.classified(8), 0);
    assert!(published.single(8).is_none());
    let retired = DependencyFlag::new();
    contexts.subscribe(7, &retired);
    contexts.unsubscribe(7, &retired);
    let active = DependencyFlag::new();
    contexts.subscribe(7, &active);
    let source = Source {
        contexts: &contexts,
        live: Cell::new(first),
    };
    otter_gc::GcHeap::with_extra_roots(
        &mut heap,
        |heap| heap,
        &source,
        |heap| {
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
            assert!(!retired.is_set());
            assert!(contexts.single(7).is_none());
            assert_eq!(published.classified(7), 0);
            assert!(published.single(7).is_none());
        },
    );
    let other = context(&mut heap);
    contexts.observe(7, other);
    assert!(contexts.single(7).is_none(), "death is permanent widening");
}

#[test]
fn a_different_context_fires_once_and_permanently_releases_the_first() {
    let mut fact = ClosureContexts::default();
    fact.prepare_pending(63);
    assert_eq!(fact.classified(62), None);
    assert_eq!(fact.classify(62, false), 0);
    let address = fact.classified(63);
    for id in 64..1024 {
        fact.prepare_pending(id);
    }
    assert_eq!(fact.classified(63), address);
    assert_eq!(fact.classified(62), Some(0));
    assert!(fact.subscribers.is_empty());
    let mut heap = otter_gc::GcHeap::new().expect("heap");
    let first = context(&mut heap);
    let second = context(&mut heap);
    fact.observe(63, first);
    assert_eq!(fact.single(63).map(|(_, value)| value), Some(first));
    let flag = DependencyFlag::new();
    fact.subscribe(63, &flag);
    fact.observe(63, first);
    assert!(!flag.is_set());
    fact.observe(63, second);
    assert!(flag.is_set());
    assert!(fact.single(63).map(|(_, value)| value).is_none());
    assert!(fact.subscribers.is_empty());
    fact.observe(63, first);
    assert!(fact.single(63).map(|(_, value)| value).is_none());
}
