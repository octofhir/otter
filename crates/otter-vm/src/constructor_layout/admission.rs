//! Direct admission of an already prepared constructor family.
//!
//! # Contents
//! - [PreparedFamily::lookup] performs the same pure admission for bytecode
//!   preparation and generated allocation.
//! - [PreparedFamily::fits_inline] checks the limit for noncollecting placement.
//!
//! # Invariants
//! - The caller has already admitted the actual constructor. Only a direct
//!   own prototype slot can satisfy Get without executing guest code.
//! - A miss has no effects. Only the head of the exact live target, entered
//!   base function and current instance prototype may reuse preparation.
//! - The frame roots new.target until allocation and ticket publication.
//!   Layout and root are pinned and reachable through that target. No moving
//!   value or borrowed proof escapes the read. Consume before any reentry.
//!
//! # See also
//! - [super::preparation] owns the revocable instance chain proof.
//! - [super::native_receiver] owns the private native result encoding.

#![forbid(unsafe_code)]

use super::ConstructorLayout;
use crate::{
    Value,
    heap_read::CurrentPayload as _,
    object::{self, ShapeHandle, shape_body},
};
use otter_gc::GcHeap;

pub(crate) struct PreparedFamily {
    pub(crate) layout: ConstructorLayout,
    pub(crate) root: ShapeHandle,
    pub(crate) reserved: usize,
}

impl PreparedFamily {
    pub(crate) fn lookup(heap: &GcHeap, target: Value, base: u32) -> Option<Self> {
        let (layout, prototype) = if let Some(closure) = target.as_closure(heap) {
            let (prototype, _) = closure.prototype_slot(heap)?;
            prototype.as_object()?;
            (closure.constructor_layouts(heap), prototype)
        } else {
            let class = target.as_class_constructor()?;
            (
                class.constructor_layouts(heap),
                Value::object(class.prototype(heap)),
            )
        };
        if layout.is_null() {
            return None;
        }
        heap.read_payload(layout, |body| {
            if body.detached() || body.base_function_id() != base {
                return None;
            }
            let root = body.root();
            let reserved = body.prepared_capacity(root, prototype)?;
            if shape_body::property_count_of(root) != 0
                || !matches!(shape_body::prototype_of(root),
                    shape_body::ShapePrototype::Object(owner) if Value::object(owner) == prototype)
            {
                return None;
            }
            Some(Self {
                layout,
                root,
                reserved,
            })
        })
    }

    /// Native cell carving can only allocate the inline prefix. The
    /// collecting allocator can reserve a larger suffix on the same proof.
    pub(crate) fn fits_inline(&self) -> bool {
        let capacity = shape_body::inline_capacity_of(self.root);
        capacity <= object::MAX_INLINE_CAPACITY && self.reserved <= capacity
    }
}
