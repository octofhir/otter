//! Shape-owned summaries of values stored in ordinary data fields.
//!
//! # Contents
//! - Boolean and Int32 constants, numeric/category unions and two exact shapes describe a field.
//! - `owner` finds the shape which introduced a logical slot.
//! - `snapshot` and `observe_owner` read and widen its scalar summary.
//! - Repeated shape samples check packed identities before joining the union.
//! - `seed` accounts for initialized fields at birth and shape adoption.
//!
//! # Invariants
//! - Every live field is observed before another mutator operation can read it.
//! - Classification borrows the heap after publication. Self-referential values
//!   therefore observe their installed shape without aliasing a mutable body.
//! - Append descendants share the defining shape's summary; independent
//!   lineages observe their retained values when adopted.
//! - Other primitives, opaque objects and wider unions produce `TOP`, which
//!   never narrows. Int32 denotes the stored representation, not integer-valued
//!   doubles. Shape identities are range-checked before packing.
//! - Exact Boolean and Int32 words retain the first value. A different value
//!   widens a Boolean to Top and an Int32 to its category union or Top.
//! - Union counts match their canonical sorted identities. Every widening changes
//!   the low byte, which cannot return to a former value in one owner's history.
//!   Comparing that byte with a captured byte proves the whole word unchanged.
//! - Shape identities describe values at observation time. A loaded-value
//!   bound additionally requires every target shape to remain stable. A
//!   writer's exact current shape can match an unstable historical identity.
//! - One mutator widens summaries. The words contain identities, not handles,
//!   so collector relocation neither traces nor changes them.
//!
//! # See also
//! - `super::shape_body` owns the non-moving atomic words.
//! - `super::ObjectBody` owns field publication and adoption.

#![forbid(unsafe_code)]

use crate::Value;
use otter_gc::GcHeap;

use super::{ShapeHandle, shape_body};

/// Undefined belongs to this field's stored-value union.
pub const UNDEFINED: u64 = 1;
/// Null belongs to this field's stored-value union.
pub const NULL: u64 = 1 << 1;
/// An int32-tagged number belongs to this field's stored-value union.
pub const INT32: u64 = 1 << 4;
/// The word contains an exact primitive payload instead of shape identities.
/// INT32 distinguishes a numeric payload from a boxed Boolean.
pub const CONST_PAYLOAD: u64 = 1 << 5;
/// An offset-encoded double belongs to this field's stored-value union.
pub const DOUBLE: u64 = 1 << 6;
/// Bit position of the count of packed exact identities.
pub const SHAPE_COUNT_SHIFT: u32 = 2;
/// Two count bits encode zero, one or two exact identities.
pub const SHAPE_COUNT_MASK: u64 = 3 << SHAPE_COUNT_SHIFT;
/// Low bits present in a constrained canonical summary.
pub const VALID_LOW_BITS: u64 =
    UNDEFINED | NULL | INT32 | CONST_PAYLOAD | DOUBLE | SHAPE_COUNT_MASK;
/// Any value can belong to this field's stored-value union.
pub const TOP: u64 = 1 << 7;
/// Largest exact identity which fits a packed shape slot.
pub const SHAPE_MASK: u64 = (1 << 28) - 1;
/// Bit position of the first packed shape identity.
pub const FIRST_SHAPE_SHIFT: u32 = 8;
/// Bit position of the second packed shape identity.
pub const SECOND_SHAPE_SHIFT: u32 = 36;

const SCALAR_BITS: u64 = UNDEFINED | NULL | INT32 | DOUBLE;
const LOW_MASK: u64 = (1 << FIRST_SHAPE_SHIFT) - 1;

/// First observation of one Int32-tagged value.
#[must_use]
pub const fn int32_sample(value: i32) -> u64 {
    INT32 | CONST_PAYLOAD | ((value as u32 as u64) << FIRST_SHAPE_SHIFT)
}

/// A Boolean constant holds its boxed word. The first differing store
/// widens directly to Top, changing the low byte watched by native code.
const fn boolean_sample(value: bool) -> u64 {
    CONST_PAYLOAD | (crate::Value::boolean(value).to_bits() << FIRST_SHAPE_SHIFT)
}

/// The exact Boolean of a canonical constant field.
#[must_use]
pub const fn boolean_constant(word: u64) -> Option<bool> {
    if word == boolean_sample(false) {
        Some(false)
    } else if word == boolean_sample(true) {
        Some(true)
    } else {
        None
    }
}

/// The exact Int32 value of a canonical constant word.
#[must_use]
pub const fn int32_constant(word: u64) -> Option<i32> {
    if word & LOW_MASK == INT32 | CONST_PAYLOAD && word >> (FIRST_SHAPE_SHIFT + 32) == 0 {
        Some((word >> FIRST_SHAPE_SHIFT) as u32 as i32)
    } else {
        None
    }
}

/// Whether the entire stored-value bound has an Int32 representation.
#[must_use]
pub const fn is_int32_only(word: u64) -> bool {
    word == INT32 || int32_constant(word).is_some()
}

/// Whether every stored alternative is an Int32 or encoded double number.
#[must_use]
pub const fn is_number_only(word: u64) -> bool {
    int32_constant(word).is_some() || (word != 0 && word & !(INT32 | DOUBLE) == 0)
}

/// Encode one exact shape identity, saturating identities outside the range.
#[must_use]
pub const fn shape_id_sample(id: u64) -> u64 {
    if id == 0 || id > SHAPE_MASK {
        TOP
    } else {
        (1 << SHAPE_COUNT_SHIFT) | (id << FIRST_SHAPE_SHIFT)
    }
}

/// Whether a word has a complete canonical identity count and ordering.
#[must_use]
pub(crate) const fn is_canonical(word: u64) -> bool {
    if word == TOP {
        return true;
    }
    if word & CONST_PAYLOAD != 0 {
        return int32_constant(word).is_some() || boolean_constant(word).is_some();
    }
    if word & LOW_MASK & !VALID_LOW_BITS != 0 {
        return false;
    }
    let first = (word >> FIRST_SHAPE_SHIFT) & SHAPE_MASK;
    let second = (word >> SECOND_SHAPE_SHIFT) & SHAPE_MASK;
    match (word & SHAPE_COUNT_MASK) >> SHAPE_COUNT_SHIFT {
        0 => first == 0 && second == 0,
        1 => first != 0 && second == 0,
        2 => first != 0 && first < second,
        _ => false,
    }
}

/// Join two summaries with sorted exact identities and an absorbing top.
#[must_use]
pub fn merge(left: u64, right: u64) -> u64 {
    if left == TOP || right == TOP || !is_canonical(left) || !is_canonical(right) {
        return TOP;
    }
    if left == 0 {
        return right;
    }
    if right == 0 || left == right {
        return left;
    }
    if boolean_constant(left).is_some() || boolean_constant(right).is_some() {
        return TOP;
    }
    // Only the first observation or an identical write retains constness.
    // Category unions never become constants again, even after equal stores.
    let left = if left & CONST_PAYLOAD != 0 {
        INT32
    } else {
        left
    };
    let right = if right & CONST_PAYLOAD != 0 {
        INT32
    } else {
        right
    };
    let mut first = 0;
    let mut second = 0;
    for id in [
        (left >> FIRST_SHAPE_SHIFT) & SHAPE_MASK,
        (left >> SECOND_SHAPE_SHIFT) & SHAPE_MASK,
        (right >> FIRST_SHAPE_SHIFT) & SHAPE_MASK,
        (right >> SECOND_SHAPE_SHIFT) & SHAPE_MASK,
    ] {
        if id == 0 || id == first || id == second {
            continue;
        }
        if first == 0 {
            first = id;
        } else if second == 0 {
            second = id;
        } else {
            return TOP;
        }
    }
    if second != 0 && second < first {
        std::mem::swap(&mut first, &mut second);
    }
    let count = u64::from(first != 0) + u64::from(second != 0);
    (left | right) & SCALAR_BITS
        | (count << SHAPE_COUNT_SHIFT)
        | (first << FIRST_SHAPE_SHIFT)
        | (second << SECOND_SHAPE_SHIFT)
}

/// Defining data-field shape for a logical slot in a live shaped lineage.
#[must_use]
pub(crate) fn owner(
    heap: &impl crate::heap_read::HeapRead,
    shape: ShapeHandle,
    logical_slot: u32,
) -> Option<ShapeHandle> {
    shape_body::field_owner(heap, shape, logical_slot)
}

/// Writer authority, with null reserved for an already absorbing top summary.
#[must_use]
pub(crate) fn observer_owner(
    heap: &impl crate::heap_read::HeapRead,
    shape: ShapeHandle,
    logical_slot: u32,
) -> Option<ShapeHandle> {
    let owner = owner(heap, shape, logical_slot)?;
    Some(if snapshot(owner) == TOP {
        ShapeHandle::null()
    } else {
        owner
    })
}

/// Current packed summary of a live defining data-field shape.
#[must_use]
pub(crate) fn snapshot(owner: ShapeHandle) -> u64 {
    shape_body::field_type_snapshot(owner)
}

/// Install a packed summary for isolated metadata fixtures.
#[cfg(test)]
pub(crate) fn set_snapshot_for_test(owner: ShapeHandle, value: u64) {
    shape_body::set_field_type_snapshot(owner, value);
}

/// Observe a value without allocation, collection or user-code execution.
pub(crate) fn observe_owner(heap: &GcHeap, owner: ShapeHandle, value: Value) {
    let old = snapshot(owner);
    if old == TOP {
        return;
    }
    observe_sample(owner, old, classify(heap, value));
}

/// A classified shape carries exactly one identity. Scalar categories may
/// coexist with it, but a constant's payload can alias the identity bits.
fn contains_shape(old: u64, sample: u64) -> bool {
    if old & CONST_PAYLOAD != 0 {
        return false;
    }
    let id = sample >> FIRST_SHAPE_SHIFT;
    id == (old >> FIRST_SHAPE_SHIFT) & SHAPE_MASK || id == old >> SECOND_SHAPE_SHIFT
}

fn observe_sample(owner: ShapeHandle, old: u64, sample: u64) {
    // Most stores repeat a category the summary already holds.
    let covered = match sample {
        UNDEFINED | NULL | DOUBLE => old & CONST_PAYLOAD == 0 && old & sample != 0,
        _ if boolean_constant(sample).is_some() => old == sample,
        _ if sample & CONST_PAYLOAD != 0 => {
            old == sample || (old & CONST_PAYLOAD == 0 && old & INT32 != 0)
        }
        _ => sample != TOP && contains_shape(old, sample),
    };
    if covered {
        return;
    }
    let next = merge(old, sample);
    if next != old {
        shape_body::set_field_type_snapshot(owner, next);
    }
}

pub(super) fn observe_slot(
    heap: &otter_gc::GcHeap,
    shape: ShapeHandle,
    logical_slot: usize,
    value: Value,
) {
    if let Ok(slot) = u32::try_from(logical_slot)
        && let Some(owner) = owner(heap, shape, slot)
    {
        observe_owner(heap, owner, value);
    }
}

/// Widen the summary of each of `shape`'s fields to [`TOP`]: a layout whose
/// cells may hold anything there tracks nothing, so seeding and stores into
/// those fields return at their first test.
pub(crate) fn generalize(shape: ShapeHandle) {
    visit_data_fields(shape, |owner, _| {
        if snapshot(owner) != TOP {
            shape_body::set_field_type_snapshot(owner, TOP);
        }
    });
}

/// Slot numbers survive a noncollecting shape edit. Their contents must
/// be reloaded through shared access to the final receiver, including when
/// a field refers back to that same receiver.
#[must_use = "observe retained values after releasing the exclusive receiver"]
pub(super) struct RetainedFields(usize);

impl RetainedFields {
    pub(super) fn for_change(body: &super::ObjectBody, previous: ShapeHandle, live: usize) -> Self {
        if live == 0
            || body.shape == previous
            || body.is_dictionary()
            || shape_body::parent_of(body.shape) == previous
            || shape_body::parent_of(previous) == body.shape
        {
            return Self(0);
        }
        Self(live.min(body.slot_count()))
    }

    pub(super) fn observe(self, heap: &GcHeap, object: super::JsObject) {
        use crate::heap_read::CurrentPayload as _;
        if self.0 != 0 {
            heap.read_payload(object, |body| self.observe_body(heap, body));
        }
    }

    pub(super) fn observe_body(self, heap: &GcHeap, body: &super::ObjectBody) {
        if self.0 != 0 {
            seed(heap, body.shape, self.0, |slot| {
                body.slot_word(slot as usize)
            });
        }
    }
}

/// Uninitialized data fields have no object edges to follow.
pub(super) fn seed_undefined(shape: ShapeHandle) {
    visit_data_fields(shape, |owner, _| {
        let old = snapshot(owner);
        if old != TOP {
            observe_sample(owner, old, UNDEFINED);
        }
    });
}

pub(super) fn seed(
    heap: &GcHeap,
    shape: ShapeHandle,
    count: usize,
    mut read: impl FnMut(u32) -> Value,
) {
    visit_data_fields(shape, |owner, slot| {
        if (slot as usize) < count {
            observe_owner(heap, owner, read(slot));
        }
    });
}

/// Each transition owns the last slot of its prefix. No key lookup is needed
/// when walking the defining shapes themselves.
fn visit_data_fields(mut shape: ShapeHandle, mut visit: impl FnMut(ShapeHandle, u32)) {
    while !shape.is_null() {
        let Some((parent, slot, accessor)) = crate::heap_read::read_shape(shape, (), |body, ()| {
            (!body.is_root() && !body.is_dictionary())
                .then(|| (body.parent(), body.own_offset(), body.own_is_accessor()))
        }) else {
            break;
        };
        if !accessor {
            visit(shape, slot);
        }
        shape = parent;
    }
}

/// An append has already installed the shape introducing its new slot.
pub(super) fn observe_append(heap: &GcHeap, shape: ShapeHandle, value: Value) {
    if !shape.is_null()
        && crate::heap_read::read_shape(shape, (), |body, ()| {
            !body.is_root() && !body.is_dictionary() && !body.own_is_accessor()
        })
    {
        observe_owner(heap, shape, value);
    }
}

fn classify(heap: &GcHeap, value: Value) -> u64 {
    if let Some(value) = value.as_i32() {
        return int32_sample(value);
    }
    if value.is_number() {
        return DOUBLE;
    }
    if value.is_undefined() {
        return UNDEFINED;
    }
    if value.is_null() {
        return NULL;
    }
    if let Some(boolean) = value.as_boolean() {
        return boolean_sample(boolean);
    }
    let Some(object) = value.as_object() else {
        return TOP;
    };
    let shape = super::shape(object, heap);
    if shape.is_null() {
        return TOP;
    }
    crate::heap_read::read_shape(shape, (), |body, ()| {
        let state = body.state();
        if state.is_dictionary() || state.is_opaque() {
            TOP
        } else {
            shape_id_sample(body.id().raw())
        }
    })
}

#[cfg(test)]
mod tests;
