//! Rebuild VM indexes and derived addresses from a restored isolate's pages.
//!
//! # Contents
//! - `finish_restored_heap` finds the bodies needed by each runtime owner in one walk.
//!
//! # Invariants
//! - Keyed sidecars and GC edges have already been relocated.
//! - The heap is unpublished. No managed allocation or collection runs until
//!   weak registration, native entry relocation and layout rebuilding finish.
//!
//! # See also
//! - [`super`] owns restoration and the order of operations.

use crate::array::ArrayBody;
use crate::collections::{WeakMapBody, WeakSetBody};
use crate::constructor_layout::{ConstructorFamilies, ConstructorLayoutBody};
use crate::native_function::NativeFunctionBody;
use crate::object::{ShapeBody, shape_interner::ShapeInterner};
use crate::weak_refs::{FinalizationRegistryBody, WeakRefBody};
use otter_gc::{GcHeap, Traceable};

pub(super) fn finish_restored_heap(heap: &mut GcHeap, slide: isize) -> ConstructorFamilies {
    let mut shapes = Vec::new();
    let mut layouts = Vec::new();
    let mut natives = Vec::new();
    let mut maps = Vec::new();
    let mut sets = Vec::new();
    let mut refs = Vec::new();
    let mut registries = Vec::new();
    heap.for_each_live_body(|_, body| match body.type_tag() {
        ArrayBody::TYPE_TAG => body
            .downcast::<ArrayBody>()
            .unwrap()
            .refresh_dense_own_guard(),
        ShapeBody::TYPE_TAG => shapes.extend(body.handle::<ShapeBody>()),
        ConstructorLayoutBody::TYPE_TAG => layouts.extend(body.handle::<ConstructorLayoutBody>()),
        NativeFunctionBody::TYPE_TAG if slide != 0 => {
            natives.extend(body.handle::<NativeFunctionBody>())
        }
        WeakMapBody::TYPE_TAG => maps.extend(body.handle::<WeakMapBody>()),
        WeakSetBody::TYPE_TAG => sets.extend(body.handle::<WeakSetBody>()),
        WeakRefBody::TYPE_TAG => refs.extend(body.handle::<WeakRefBody>()),
        FinalizationRegistryBody::TYPE_TAG => {
            registries.extend(body.handle::<FinalizationRegistryBody>())
        }
        _ => {}
    });
    for map in maps {
        heap.register_ephemeron_table(map);
    }
    for set in sets {
        heap.register_ephemeron_table(set);
    }
    for weak_ref in refs {
        heap.register_ephemeron_table(weak_ref);
        heap.register_weak_ref(weak_ref);
    }
    for registry in registries {
        heap.register_ephemeron_table(registry);
        heap.register_finalization_registry(registry);
    }
    for native in natives {
        heap.with_payload(native, |body| body.slide_restored_entry(slide));
    }
    ShapeInterner::rebuild_restored(heap, shapes);
    ConstructorFamilies::restored(heap, layouts)
}
