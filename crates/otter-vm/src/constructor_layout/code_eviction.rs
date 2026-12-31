//! Cold removal of evicted base-function selection keys.
//!
//! # Contents
//! - Bounded family-list unlinking without GC or JavaScript work.
//! - Exact existing GC owner heads and the immediate-function registry.
//!
//! # Invariants
//! The code-eviction owner has completed its full-GC census and proved no
//! materialized/native activation is live. A family's base id is metadata,
//! never a semantic callable root. Only genuinely unreachable evicted ranges
//! reach this hook; ids are never reused. Existing prototype/field shapes own
//! their real callable values and are covered by the normal heap census.
//! This hook allocates only Rust scratch vectors; the GC heap cannot move
//! during the walk, and no layout, shape or receiver is repointed.
//!
//! # See also
//! - `crate::code_liveness` distinguishes semantic values from selection keys.
//! - `crate::interp::exec` invokes this only after successful code eviction.

#![forbid(unsafe_code)]

use super::ConstructorLayout;
use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use otter_gc::{GcHeap, Observed, SafeTraceable};

/// Function-id ranges of the chunks one reclamation pass evicted, sorted.
#[derive(Debug, Default)]
pub(crate) struct EvictedRanges {
    ranges: Vec<(u32, u32)>,
}

impl EvictedRanges {
    pub(crate) fn new(evicted: &[crate::code_space::ChunkEvictionCandidate]) -> Self {
        let mut ranges: Vec<(u32, u32)> = evicted
            .iter()
            .map(|candidate| (candidate.function_base, candidate.function_end()))
            .collect();
        ranges.sort_unstable();
        Self { ranges }
    }

    /// Whether `function_id` belongs to an evicted chunk.
    pub(crate) fn contains(&self, function_id: u32) -> bool {
        let after = self
            .ranges
            .partition_point(|&(start, _)| start <= function_id);
        after
            .checked_sub(1)
            .is_some_and(|index| function_id < self.ranges[index].1)
    }
}

fn prune_chain(
    heap: &mut GcHeap,
    head: ConstructorLayout,
    evicted: &EvictedRanges,
) -> ConstructorLayout {
    let mut current = head;
    let mut retained_head = ConstructorLayout::null();
    let mut last = ConstructorLayout::null();
    let mut removed = false;
    while !current.is_null() {
        let (base, next) = heap.read_payload(current, |body| (body.base_function_id, body.next));
        if !evicted.contains(base) {
            if retained_head.is_null() {
                retained_head = current;
            }
            if removed && !last.is_null() {
                heap.store_field(last, current, |body| &mut body.next);
            }
            removed = false;
            last = current;
        } else {
            removed = true;
            heap.edit_current(current, (), |body, ()| body.detached = true);
        }
        current = next;
    }
    if removed && !last.is_null() {
        heap.edit_current(last, (), |body, ()| body.next = ConstructorLayout::null());
    }
    retained_head
}

/// Each registered body has the same traced field. Keep discovery and
/// writeback in one list so adding an owner cannot omit its barrier.
fn prune_live_chains(heap: &mut GcHeap, evicted: &EvictedRanges) {
    macro_rules! owners {
        ($($list:ident: $ty:ty),+ $(,)?) => {{
            $(let mut $list = Vec::<Observed<$ty>>::new();)+
            heap.for_each_live_body(|_, body| {
                $(
                    if let Some(owner) = body.downcast::<$ty>() {
                        if !owner.constructor_layouts.is_null() {
                            $list.push(body.observe().expect("typed layout owner"));
                        }
                        return;
                    }
                )+
            });
            $(prune_owners(heap, $list, evicted, |owner| owner.constructor_layouts,
                otter_gc::gc_field!($ty, constructor_layouts));)+
        }};
    }
    owners! {
        closures: crate::closure_construct::ClosureRareBody,
        classes: crate::class_constructor::ClassConstructorBody,
        bound: crate::bound_function::BoundFunctionBody,
        proxies: crate::proxy::ProxyBodyGc,
        natives: crate::native_function::NativeFunctionBody,
    }
}

fn prune_owners<T: SafeTraceable>(
    heap: &mut GcHeap,
    owners: Vec<Observed<T>>,
    evicted: &EvictedRanges,
    read: fn(&T) -> ConstructorLayout,
    field: otter_gc::GcField<T, ConstructorLayout>,
) {
    for owner in owners {
        let head = owner
            .borrow(heap)
            .expect("expired layout census")
            .read(read);
        let retained = prune_chain(heap, head, evicted);
        if retained != head {
            let scope = otter_gc::HandleScope::new(heap.handle_stack());
            owner
                .try_store_field(heap, &scope.local(retained, heap), field)
                .expect("collection during unlink");
        }
    }
}

impl crate::Interpreter {
    /// Unlink the constructor layouts keyed by functions of `evicted`
    /// chunks from every owner, walking the heap once for all of them.
    pub(crate) fn prune_constructor_layouts_for_evicted(&mut self, evicted: &EvictedRanges) {
        debug_assert!(!self.jit_has_native_frames());
        let heap = &mut self.gc_heap;
        prune_live_chains(heap, evicted);
        // No GC allocation or callback is possible while unlinking chains.
        // Reuse the table allocation and avoid collecting a separate key list.
        let mut layouts = std::mem::take(&mut self.cached_roots_mut().function_constructor_layouts);
        layouts.retain(|target, head| {
            if evicted.contains(*target) {
                return false;
            }
            *head = prune_chain(&mut self.gc_heap, *head, evicted);
            !head.is_null()
        });
        self.cached_roots_mut().function_constructor_layouts = layouts;
    }
}
