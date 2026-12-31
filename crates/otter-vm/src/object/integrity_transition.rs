//! Atomic preparation and publication of heap-only seal/freeze mutations.
//!
//! # Contents
//! - `apply` prepares the final dictionary state and descriptor tables.
//! - Existing dictionary metadata uses the common descriptor retirement owner.
//!
//! # Invariants
//! - Real receiver roots cover every allocation and typed OOM return.
//! - All required shapes/tables exist before observable state publication.
//! - One ordinary-to-dictionary mutation assigns one fresh structural identity.
//! - Watches retire before descriptor writes; state-only variants keep epochs.
//! - Repeated completed integrity operations allocate nothing and preserve IDs.
//!
//! # See also
//! - `super::descriptor_mutation` owns descriptor-change retirement and writes.
//! - `super::state_transition` owns immutable same-geometry state preparation.

#![forbid(unsafe_code)]

use super::{
    JsObject,
    descriptor_mutation::{self, IntegrityLevel},
    shape_body,
};
use crate::heap_read::CurrentEdit as _;
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use otter_gc::{GcHeap, HandleScope};

pub(super) fn apply(
    object: &mut JsObject,
    heap: &mut GcHeap,
    level: IntegrityLevel,
) -> Result<(), otter_gc::OutOfMemory> {
    let unchanged = match level {
        IntegrityLevel::Sealed => super::is_sealed(*object, heap),
        IntegrityLevel::Frozen => super::is_frozen(*object, heap),
    };
    if unchanged {
        return Ok(());
    }
    // Prepare the non-extensible shape before moving any fields. The same
    // conversion transfers symbols and strings for the integrity update.
    let scope = HandleScope::new(heap.handle_stack());
    let dictionary = shape_body::dictionary_of(super::shape(*object, heap));
    let target = shape_body::state_of(dictionary).with_extensible(false);
    let shape = super::with_rooted_receiver(object, heap, |heap, _| {
        super::state_transition::prepare_state_shape(heap, dictionary, target, &mut |_| {})
    })?;
    let shape = scope.local(shape, heap);
    let tables = super::materialize::prepare(object, heap, &mut [], &scope, None, 0)?;
    let entering_dictionary = tables.is_some();
    if let Some(tables) = tables {
        tables.install(*object, heap, None);
    }
    descriptor_mutation::apply_integrity_level(*object, heap, level);
    let owner = scope.local(*object, heap);
    owner.borrow_mut(heap).publish_root(
        &shape,
        entering_dictionary,
        (),
        |body, entering_dictionary, ()| {
            if entering_dictionary {
                // Retirement above occurred while the old shape was ordinary, so
                // only this transition mints the final structural identity.
                body.enter_dictionary_mode(false);
            }
            body.invalidate_prototype_proofs();
            &mut body.shape
        },
    );
    heap.read_payload(*object, |body| body.retire_shape(dictionary));
    Ok(())
}
