//! Index heap bodies requiring VM work after page relocation.
//!
//! # Contents
//! - Capture groups offsets by type so each restore visits only affected bodies.
//!
//! # Invariants
//! - Dictionary partners remain in the page graph but have no ordinary shape id.
//!   Only ordinary roots and transitions need interner entries.
//! - Offsets are image coordinates, never roots. Restore follows relocation of
//!   GC edges and keyed sidecars and checks the tag before using each handle.
//! - The heap is unpublished. No managed allocation or collection runs until
//!   weak registration, native entry relocation and layout rebuilding finish.
//!
//! # See also
//! - [`super`] owns capture and the startup image codec.

use crate::array::ArrayBody;
use crate::collections::{WeakMapBody, WeakSetBody};
use crate::constructor_layout::{ConstructorFamilies, ConstructorLayoutBody};
use crate::native_function::NativeFunctionBody;
use crate::object::{ShapeBody, ShapeId, shape_interner::ShapeInterner};
use crate::weak_refs::{FinalizationRegistryBody, WeakRefBody};
use otter_gc::{Gc, GcHeap, ImageError, Relocation, SafeTraceable, raw::RawGc};

// Also the startup image list order. In-process restores skip the entire
// native list because their executable addresses have not moved.
const TAGS: [u8; 8] = [
    ShapeBody::TYPE_TAG,
    ConstructorLayoutBody::TYPE_TAG,
    ArrayBody::TYPE_TAG,
    WeakMapBody::TYPE_TAG,
    WeakSetBody::TYPE_TAG,
    WeakRefBody::TYPE_TAG,
    FinalizationRegistryBody::TYPE_TAG,
    NativeFunctionBody::TYPE_TAG,
];

fn index_of(body: otter_gc::LivePayload<'_>) -> Option<usize> {
    if body
        .downcast::<ShapeBody>()
        .is_some_and(ShapeBody::is_dictionary)
    {
        return None;
    }
    TAGS.iter().position(|&tag| tag == body.type_tag())
}

/// Immutable edges in parent order. Only scalar identities cross isolates.
/// The buffer can outlive its image, so it retains its own lease.
pub(crate) struct ShapeChildren {
    pub(crate) edges: Vec<(ShapeId, ShapeId)>,
    _lease: otter_resource::ResourceLease,
}

impl ShapeChildren {
    pub(super) fn allocate(
        count: usize,
        account: &otter_resource::ResourceAccount,
    ) -> Result<Self, otter_resource::ResourceError> {
        let lease = account.reserve_exact(
            otter_resource::ResourceClass::ExternalBytes,
            (count * size_of::<(ShapeId, ShapeId)>()) as u64,
        )?;
        Ok(Self {
            edges: Vec::with_capacity(count),
            _lease: lease,
        })
    }

    pub(super) fn bytes(&self) -> u64 {
        size_of_val(self.edges.as_slice()) as u64
    }

    pub(crate) fn children(&self, parent: ShapeId) -> impl Iterator<Item = ShapeId> + '_ {
        let start = self
            .edges
            .partition_point(|(id, _)| id.raw() < parent.raw());
        self.edges[start..]
            .iter()
            .take_while(move |(id, _)| *id == parent)
            .map(|&(_, child)| child)
    }
}

#[derive(Default)]
pub(super) struct Counts {
    counts: [usize; TAGS.len()],
    pub(super) transitions: usize,
}

impl Counts {
    pub(super) fn count(&mut self, body: otter_gc::LivePayload<'_>) {
        if let Some(i) = index_of(body) {
            self.counts[i] += 1;
            if body
                .downcast::<ShapeBody>()
                .is_some_and(|shape| !shape.is_root())
            {
                self.transitions += 1;
            }
        }
    }

    pub(super) fn bytes(&self) -> u64 {
        (self.counts.iter().sum::<usize>() * size_of::<RawGc>()) as u64
    }

    pub(super) fn allocate(self) -> BodyIndex {
        BodyIndex {
            offsets: self.counts.map(Vec::with_capacity),
        }
    }
}

#[derive(Default)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) struct BodyIndex {
    pub(super) offsets: [Vec<RawGc>; TAGS.len()],
}

impl BodyIndex {
    pub(super) fn record(
        &mut self,
        body: otter_gc::LivePayload<'_>,
        heap: &GcHeap,
        children: &mut ShapeChildren,
    ) {
        if let Some(i) = index_of(body) {
            self.offsets[i].push(body.raw());
            if let Some(shape) = body.downcast::<ShapeBody>()
                && !shape.is_root()
            {
                let parent = heap.read_payload(shape.parent(), ShapeBody::id);
                children.edges.push((parent, shape.id()));
            }
        }
    }

    pub(super) fn bytes(&self) -> u64 {
        self.offsets
            .iter()
            .map(|list| size_of_val(list.as_slice()) as u64)
            .sum()
    }

    fn offsets<T: SafeTraceable>(&self) -> &[RawGc] {
        &self.offsets[TAGS
            .iter()
            .position(|&tag| tag == T::TYPE_TAG)
            .expect("indexed body type")]
    }

    pub(crate) fn finish_restored_heap(
        &self,
        heap: &mut GcHeap,
        relocation: &Relocation,
        slide: isize,
        children: &std::sync::Arc<ShapeChildren>,
    ) -> Result<ConstructorFamilies, ImageError> {
        fn handle<T: SafeTraceable>(
            heap: &GcHeap,
            relocation: &Relocation,
            raw: RawGc,
        ) -> Result<Gc<T>, ImageError> {
            relocation
                .relocate_raw(raw)
                .and_then(|r| heap.cast_raw_if_type(r))
                .ok_or(ImageError::DanglingSlot { offset: raw.0 })
        }
        for &raw in self.offsets::<ArrayBody>() {
            let array = handle::<ArrayBody>(heap, relocation, raw)?;
            heap.read_payload(array, ArrayBody::refresh_dense_own_guard);
        }
        for &raw in self.offsets::<WeakMapBody>() {
            heap.register_ephemeron_table(handle::<WeakMapBody>(heap, relocation, raw)?);
        }
        for &raw in self.offsets::<WeakSetBody>() {
            heap.register_ephemeron_table(handle::<WeakSetBody>(heap, relocation, raw)?);
        }
        for &raw in self.offsets::<WeakRefBody>() {
            let weak_ref = handle::<WeakRefBody>(heap, relocation, raw)?;
            heap.register_ephemeron_table(weak_ref);
            heap.register_weak_ref(weak_ref);
        }
        for &raw in self.offsets::<FinalizationRegistryBody>() {
            let registry = handle::<FinalizationRegistryBody>(heap, relocation, raw)?;
            heap.register_ephemeron_table(registry);
            heap.register_finalization_registry(registry);
        }
        if slide != 0 {
            for &raw in self.offsets::<NativeFunctionBody>() {
                let native = handle::<NativeFunctionBody>(heap, relocation, raw)?;
                heap.with_payload(native, |body| body.slide_restored_entry(slide));
            }
        }
        let mut shapes = Vec::with_capacity(self.offsets::<ShapeBody>().len());
        for &raw in self.offsets::<ShapeBody>() {
            shapes.push(handle(heap, relocation, raw)?);
        }
        ShapeInterner::rebuild_restored(heap, shapes, children);
        let mut layouts = Vec::with_capacity(self.offsets::<ConstructorLayoutBody>().len());
        for &raw in self.offsets::<ConstructorLayoutBody>() {
            layouts.push(handle(heap, relocation, raw)?);
        }
        Ok(ConstructorFamilies::restored(heap, layouts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_matches_live_image_bodies_before_and_after_relocation() {
        let source = crate::Interpreter::new().unwrap();
        let snapshot = source.capture_isolate_snapshot().unwrap();
        let restored = crate::Interpreter::from_isolate_snapshot(
            &snapshot,
            &otter_resource::ResourceAccount::default(),
        )
        .unwrap();
        let recaptured = restored.capture_isolate_snapshot().unwrap();
        assert!(std::ptr::eq(
            source.gc_heap().trace_table(),
            restored.gc_heap().trace_table()
        ));
        for (vm, image) in [(&source, &snapshot), (&restored, &recaptured)] {
            let index = &image.data.bodies;
            assert!(!index.offsets::<ShapeBody>().is_empty());
            assert!(!index.offsets::<NativeFunctionBody>().is_empty());
            let mut dictionaries = 0;
            let mut transitions = 0;
            for (&tag, offsets) in TAGS.iter().zip(&index.offsets) {
                let mut expected = Vec::new();
                vm.gc_heap().for_each_live_body(|_, body| {
                    if body.type_tag() != tag {
                        return;
                    }
                    if let Some(shape) = body.downcast::<ShapeBody>() {
                        if shape.is_dictionary() {
                            dictionaries += 1;
                            return;
                        }
                        transitions += usize::from(!shape.is_root());
                    }
                    expected.push(body.raw());
                });
                assert_eq!(*offsets, expected);
            }
            assert!(dictionaries > 0 && transitions > 0);
            assert_eq!(image.data.children.edges.len(), transitions);
        }
        assert_ne!(
            snapshot.data.bodies.offsets::<ShapeBody>(),
            recaptured.data.bodies.offsets::<ShapeBody>()
        );
    }
}
