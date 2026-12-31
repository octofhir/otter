//! Integration tests for `#[derive(Pelt)]`.
//!
//! Each test exercises one shape supported by the derive:
//!
//! - named struct with `Value` + `Option<Value>` + skipped primitive,
//! - tuple struct with `Gc<T>`,
//! - body with no traced slots (no fields after `#[pelt(skip)]`).

use std::cell::{Cell, RefCell};

use otter_gc::SafeTraceable;
use otter_macros::Pelt;
use otter_vm::Value;

const PROXY_LIKE_TYPE_TAG: u8 = 0xC1;
const COUNTER_LIKE_TYPE_TAG: u8 = 0xC2;
const REGEXP_LIKE_TYPE_TAG: u8 = 0xC3;

#[derive(Pelt)]
#[pelt(tag = PROXY_LIKE_TYPE_TAG)]
struct ProxyLike {
    target: Value,
    handler: Value,
    #[pelt(skip)]
    #[allow(dead_code)]
    revoked: bool,
}

#[derive(Pelt)]
#[pelt(tag = COUNTER_LIKE_TYPE_TAG)]
struct CounterLike {
    #[pelt(skip)]
    #[allow(dead_code)]
    count: u64,
}

#[derive(Pelt)]
#[pelt(tag = REGEXP_LIKE_TYPE_TAG)]
struct RegExpLike {
    last_index: RefCell<Value>,
    extra: Option<Value>,
    #[pelt(skip)]
    #[allow(dead_code)]
    flags: u32,
}

fn count_slots<T: SafeTraceable>(body: &mut T) -> usize {
    let mut count = 0;
    otter_gc::trace::observe_edges(|trace| body.trace_slots_safe(trace), |_| count += 1);
    count
}

#[test]
fn type_tag_matches_attribute() {
    assert_eq!(<ProxyLike as SafeTraceable>::TYPE_TAG, PROXY_LIKE_TYPE_TAG);
    assert_eq!(
        <CounterLike as SafeTraceable>::TYPE_TAG,
        COUNTER_LIKE_TYPE_TAG
    );
    assert_eq!(
        <RegExpLike as SafeTraceable>::TYPE_TAG,
        REGEXP_LIKE_TYPE_TAG
    );
}

#[test]
fn proxy_like_traces_immediate_values_as_noop() {
    let mut body = ProxyLike {
        target: Value::UNDEFINED,
        handler: Value::NULL,
        revoked: true,
    };
    // Immediate `Value`s carry no slot; visitor must not fire.
    assert_eq!(count_slots(&mut body), 0);
}

#[test]
fn counter_like_with_only_skipped_fields_compiles_and_is_noop() {
    let mut body = CounterLike { count: 42 };
    assert_eq!(count_slots(&mut body), 0);
}

#[test]
fn regexp_like_walks_refcell_and_option() {
    let mut body = RegExpLike {
        last_index: RefCell::new(Value::UNDEFINED),
        extra: Some(Value::NULL),
        flags: 0,
    };
    // Both `Value`s are immediate — still a no-op, but exercises the
    // expansion path through `RefCell::get_mut()` and `Option::Some`.
    assert_eq!(count_slots(&mut body), 0);
}

#[derive(Pelt)]
#[pelt(tag = 0xC4)]
struct Aliases {
    direct: Cell<otter_gc::Gc<CounterLike>>,
    nested: RefCell<Option<otter_gc::Gc<CounterLike>>>,
}

#[test]
fn relocation_rewrites_both_cell_fields_in_place() {
    use otter_gc::{EmptyRoots, GcHeap, HandleScope};

    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<CounterLike>();
    heap.register_traceable::<Aliases>();
    let scope = HandleScope::new(heap.handle_stack());
    let child = heap.alloc(CounterLike { count: 42 }).expect("child");
    let owner = scope
        .alloc(
            &mut heap,
            Aliases {
                direct: Cell::new(child),
                nested: RefCell::new(Some(child)),
            },
        )
        .expect("owner");
    let before = owner.read(&heap, |a| a.direct.get().offset());
    heap.collect_minor(EmptyRoots).expect("minor");
    let moved = owner.read(&heap, |a| {
        let handle = a.direct.get();
        assert_ne!(before, handle.offset());
        assert_eq!(a.nested.borrow().expect("alias").offset(), handle.offset());
        // Aliases must be the only owner during relocation. Observe the
        // rewritten field under this borrow after the collection.
        let mut observed = None;
        heap.for_each_live_body(|_, body| {
            if body.raw() == handle.raw() {
                observed = body.observe::<CounterLike>();
            }
        });
        observed.expect("live counter")
    });
    assert_eq!(moved.read(&heap, |c| c.count), Some(42));
}
