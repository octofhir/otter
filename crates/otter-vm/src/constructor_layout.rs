//! Constructor-owned receiver layouts with in-object slack tracking.
//!
//! # Contents
//! - [`ConstructorLayoutBody`] owns one exact base/new.target/prototype family.
//! - [PreparedFamily] admits the current receiver through its direct prototype slot.
//! - `owner` selects and publishes families on actual constructor objects.
//! - `completion` consumes canonical frame tickets without allocating.
//! - [`ConstructorFamilies`] is the isolate's weak family-identity index.
//!
//! # Invariants
//! - A family starts with 64 persistent in-object words on a provisional shape
//!   lineage (in-object slack tracking). Its shapes are ordinary layouts
//!   for every guard; no allocation plan ever allocates from a provisional
//!   root.
//! - Exactly seven terminal outer constructions are counted, including abrupt
//!   completion and explicit replacement-object returns. An ordinary call or a
//!   derived construction with no receiver supplies no sample.
//! - The family retains shapes/prototype and a non-owning base-id key, never an instance. Only
//!   the canonical active construct packet/frame owns the allocated receiver.
//! - Successful field preparation belongs to the exact family root. Its
//!   existing prototype proof invalidates on mutation; finishing the lineage
//!   clears the result. No per-root side map retains dead families or code.
//! - After the seventh sample a rooted preparation finishes slack tracking in
//!   place: the family keeps its root, and every shape of the root's
//!   transition tree shrinks to the fewest in-object slots that hold every
//!   field any of them places (and the static required count), so one lineage
//!   serves receivers allocated before and after. No existing field moves;
//!   first-seven cells keep their wider footprint. Metadata OOM leaves the
//!   provisional lineage usable.
//! - Layout cells live in old space. Their monotonic identity is the generated
//!   guard; no reclaimable or moving GC address is baked as family identity.
//! - Family identities are isolate-local and never reused. The weak index
//!   resolves an identity in O(1); the full collection's weak pass forgets
//!   unmarked cells, and a restored image re-registers its cells once.
//! - Each family records its actual owner (closure or class constructor and
//!   its function id) at creation; compilation never searches the heap.
//!
//! # See also
//! - [`crate::call_ops`] for receiver preparation.
//! - [`crate::native_abi::Frame`] for the canonical construct ticket.
//! - [`crate::object::ShapeState`] for lineage bakeability.

use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
mod admission;
pub(crate) use admission::PreparedFamily;
mod code_eviction;
pub(crate) use code_eviction::EvictedRanges;
pub(crate) mod compile;
mod completion;
mod lexical;
mod native_receiver;
pub use native_receiver::{constructor_receiver_commit, constructor_receiver_probe};
mod owner;
mod preparation;
pub use completion::constructor_terminal;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;

use crate::mutator_owned::MutatorCell;
use crate::{Value, object::ShapeHandle};
use otter_gc::BodyTracer;
use otter_gc::{Gc, GcHeap};
use rustc_hash::FxHashMap;

/// Reserved private engine GC payload tag.
pub(crate) const CONSTRUCTOR_LAYOUT_BODY_TYPE_TAG: u8 = 0x40;
/// Number of allocated receivers whose terminal completion teaches slack.
pub(crate) const CONSTRUCTOR_LAYOUT_SAMPLES: u8 = 7;
/// The first-seven physical footprint, independent of static field matching.
pub(crate) const CONSTRUCTOR_PROVISIONAL_CAPACITY: u8 = 64;
/// Sole constructor family handle, traced by the owning function/class and
/// by each live canonical construction ticket.
pub(crate) type ConstructorLayout = Gc<ConstructorLayoutBody>;

/// Actual constructor object kind owning one family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ConstructorFamilyOwner {
    /// A bound, proxy, native or bare-function owner: no generated fit.
    Other = 0,
    /// An ordinary closure owner.
    Closure = 1,
    /// A class constructor owner.
    Class = 2,
}

/// One actual constructor object's base-function/prototype family.
#[derive(Debug)]
#[repr(C)]
pub(crate) struct ConstructorLayoutBody {
    /// Never reused, even when a layout cell is collected.
    family_id: u64,
    /// The resolved prototype selected before receiver allocation.
    prototype: Value,
    /// The owner's next distinct base-function family, or null.
    next: ConstructorLayout,
    /// Provisional root initially; fresh final root after deferred publication.
    root: ShapeHandle,
    /// Exact source body allocating the receiver, not the wrapper's template id.
    base_function_id: u32,
    /// Function id of the actual new.target owner (closure or class ctor).
    owner_function_id: u32,
    /// Kind of the actual new.target owner.
    owner: ConstructorFamilyOwner,
    /// Set once the owner's head list drops this family (prototype
    /// replacement); a detached family never seeds a generated plan.
    detached: bool,
    /// Seven initially; zero permanently after the final terminal sample.
    samples_remaining: u8,
    /// Source-proven static slots required by the whole base/derived family.
    required_slots: u8,
    /// Successful preparation of this exact finalized root. No receiver or
    /// moving handle is retained; mutation retires its existing chain proof.
    preparation: Option<preparation::ConstructorPreparation>,
}

pub(crate) const CONSTRUCTOR_LAYOUT_FAMILY_ID_OFFSET: usize =
    std::mem::offset_of!(ConstructorLayoutBody, family_id);
pub(crate) const CONSTRUCTOR_LAYOUT_ROOT_OFFSET: usize =
    std::mem::offset_of!(ConstructorLayoutBody, root);

impl ConstructorLayoutBody {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        family_id: u64,
        base_function_id: u32,
        owner: ConstructorFamilyOwner,
        owner_function_id: u32,
        required_slots: usize,
        prototype: Value,
        root: ShapeHandle,
        next: ConstructorLayout,
    ) -> Self {
        assert_eq!(
            crate::object::shape_body::inline_capacity_of(root),
            usize::from(CONSTRUCTOR_PROVISIONAL_CAPACITY)
        );
        assert!(crate::object::shape_body::state_of(root).is_provisional());
        Self {
            family_id,
            prototype,
            next,
            root,
            base_function_id,
            owner_function_id,
            owner,
            detached: false,
            samples_remaining: CONSTRUCTOR_LAYOUT_SAMPLES,
            required_slots: required_slots.min(usize::from(CONSTRUCTOR_PROVISIONAL_CAPACITY)) as u8,
            preparation: None,
        }
    }
    pub(crate) fn family_id(&self) -> u64 {
        self.family_id
    }
    pub(crate) fn root(&self) -> ShapeHandle {
        self.root
    }
    pub(crate) fn prototype(&self) -> Value {
        self.prototype
    }
    pub(crate) fn base_function_id(&self) -> u32 {
        self.base_function_id
    }
    pub(crate) fn owner(&self) -> (ConstructorFamilyOwner, u32) {
        (self.owner, self.owner_function_id)
    }
    pub(crate) fn detached(&self) -> bool {
        self.detached
    }
    pub(crate) fn samples_remaining(&self) -> u8 {
        self.samples_remaining
    }
    pub(crate) fn finalized(&self) -> bool {
        self.samples_remaining() == 0
            && !crate::object::shape_body::state_of(self.root).is_provisional()
    }
    /// Nonallocating, bounded, one-shot completion state change. Tickets own
    /// at-most-once delivery; samples after the seventh never change layout.
    pub(super) fn record_terminal(&mut self) -> bool {
        if self.samples_remaining == 0 {
            return false;
        }
        self.samples_remaining -= 1;
        self.samples_remaining == 0
    }
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.prototype, visitor);
    }
}

impl otter_gc::trace::ImageScalar for ConstructorFamilyOwner {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        (*self as u8).write_image_scalar(dst);
    }
}

impl otter_gc::SafeTraceable for ConstructorLayoutBody {
    otter_gc::image_scalars!(
        family_id,
        prototype,
        next,
        root,
        base_function_id,
        owner_function_id,
        owner,
        detached,
        samples_remaining,
        required_slots; skip preparation; |_body, tail| { assert!(tail.is_empty()); }
    );
    const TYPE_TAG: u8 = CONSTRUCTOR_LAYOUT_BODY_TYPE_TAG;
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        use crate::pelt::PeltField as _;
        self.prototype.pelt_trace(visitor);
        self.next.pelt_trace(visitor);
        self.root.pelt_trace(visitor);
    }
}

/// Isolate-owned weak index from family identity to its old-space cell.
///
/// The index never roots a family: the owner's head list, live construction
/// tickets and compiled code roots do. Lookups between collections may return
/// an unmarked cell whose memory is still intact; callers that retain it root
/// it through their own owners before the next full collection.
#[derive(Debug)]
pub(crate) struct ConstructorFamilies {
    next_id: std::sync::atomic::AtomicU64,
    by_id: MutatorCell<FxHashMap<u64, ConstructorLayout>>,
    /// The same cells by the function of their new.target owner.
    by_owner: MutatorCell<FxHashMap<u32, smallvec::SmallVec<[ConstructorLayout; 1]>>>,
}

impl Default for ConstructorFamilies {
    fn default() -> Self {
        Self {
            next_id: std::sync::atomic::AtomicU64::new(1),
            by_id: MutatorCell::default(),
            by_owner: MutatorCell::default(),
        }
    }
}

impl ConstructorFamilies {
    /// Reserve the next never-reused family identity.
    pub(crate) fn allocate_id(&self) -> u64 {
        let id = self.next_id.load(std::sync::atomic::Ordering::Relaxed);
        self.next_id.store(
            id.checked_add(1)
                .expect("constructor family identity exhausted"),
            std::sync::atomic::Ordering::Relaxed,
        );
        id
    }

    /// Index one freshly allocated family cell under its identity.
    pub(crate) fn register(&self, heap: &GcHeap, layout: ConstructorLayout) {
        let (id, (_, owner)) = heap.read_payload(layout, |body| (body.family_id(), body.owner()));
        let replaced = self.by_id.borrow_mut().insert(id, layout);
        debug_assert!(replaced.is_none(), "family identities are never reused");
        self.by_owner
            .borrow_mut()
            .entry(owner)
            .or_default()
            .push(layout);
    }

    /// Every indexed family whose new.target owner is a closure or class of
    /// the function `owner`; `None` while the mutator writes the index.
    pub(crate) fn try_of_owner(
        &self,
        owner: u32,
    ) -> Option<smallvec::SmallVec<[ConstructorLayout; 1]>> {
        Some(
            self.by_owner
                .try_read()?
                .get(&owner)
                .cloned()
                .unwrap_or_default(),
        )
    }

    /// The family `family_id`; `None` when unindexed or while the mutator
    /// writes the index.
    pub(crate) fn try_get(&self, family_id: u64) -> Option<ConstructorLayout> {
        self.by_id.try_read()?.get(&family_id).copied()
    }

    /// The full collection's weak pass: forget every family the marking left
    /// unreached before the sweep frees its cell.
    pub(crate) fn sweep_dead(&self, heap: &GcHeap) {
        self.by_id
            .borrow_mut()
            .retain(|_, layout| heap.is_marked(layout.raw()));
        self.by_owner.borrow_mut().retain(|_, layouts| {
            layouts.retain(|layout| heap.is_marked(layout.raw()));
            !layouts.is_empty()
        });
    }

    /// Populate the installed index before publishing a restored isolate.
    /// New identities continue after the largest restored one.
    pub(crate) fn restore(&self, heap: &GcHeap, layouts: Vec<ConstructorLayout>) {
        let mut next = 1u64;
        {
            let mut by_id = self.by_id.borrow_mut();
            let mut by_owner = self.by_owner.borrow_mut();
            debug_assert!(by_id.is_empty() && by_owner.is_empty());
            by_id.reserve(layouts.len());
            for layout in layouts {
                let (id, owner) =
                    heap.read_payload(layout, |body| (body.family_id, body.owner_function_id));
                next = next.max(id.saturating_add(1));
                by_id.insert(id, layout);
                by_owner.entry(owner).or_default().push(layout);
            }
        }
        self.next_id
            .store(next, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Detach every family of one owner's list starting at `head`, after its
/// prototype changed: none may seed a generated plan again, and the caller
/// clears the head so no generated family hit survives the change. In-flight
/// canonical tickets keep their detached family alive. Old layout cells and
/// no allocation: the walk cannot collect.
pub(crate) fn detach_families(heap: &mut GcHeap, head: ConstructorLayout) {
    let mut current = head;
    while !current.is_null() {
        current = heap.edit_current(current, (), |body, ()| {
            body.detached = true;
            body.next
        });
    }
}

/// Best-effort deferred finalization: complete in-object slack tracking on
/// the family's own lineage once its seven samples are in. `layout` is
/// reachable from a rooted actual constructor or canonical construction
/// packet throughout this call. Returning false is metadata refusal, not a
/// JavaScript error.
pub(crate) fn try_finalize_root(
    layout: ConstructorLayout,
    heap: &mut GcHeap,
    shapes: &crate::object::ShapeRuntime,
    roots: &mut otter_gc::heap::PendingRoots<'_>,
) -> bool {
    let Some((root, required)) = heap.read_payload(layout, |body| {
        (body.samples_remaining == 0 && !body.finalized())
            .then(|| (body.root, usize::from(body.required_slots)))
    }) else {
        return false;
    };
    // The root stays the family's root: its lineage shrinks in place, so the
    // first seven receivers and every later one share their shapes.
    if shapes
        .finish_slack_tracking(heap, root, required, roots)
        .is_err()
    {
        return false;
    }
    heap.edit_current(layout, (), |body, ()| body.preparation = None);
    true
}
