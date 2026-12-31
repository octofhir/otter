//! Per-scope binding contexts: the heap storage of every captured or
//! eval-visible binding.
//!
//! A context is one scope's bindings (§9.1 Environment Records) laid out as a
//! fixed slot array. The compiler decides statically which scopes own a
//! context and which slot each binding occupies; bytecode reaches a binding as
//! a register holding a context plus a packed
//! [`otter_bytecode::ContextCoord`] (`depth` parent hops, then `slot`). A
//! closure keeps exactly the one context it was created over; every outer
//! binding its body reaches is a hop from there.
//!
//! # Contents
//! - [`ContextBody`] — the GC body: scope identity, parent and watch word,
//!   then the trailing slot array and, for a scope that can receive one, the
//!   eval extension word after the last slot.
//! - [`ContextHandle`] — its compressed handle.
//! - [`otter_gc::trace::WordTrace`] visits initialized bindings and the extension.
//! - Byte offsets of every field, published to generated code through
//!   [`crate::jit::JitContextLayout`].
//! - Allocation (`alloc_context_with_roots`, `copy_context_with_roots`),
//!   chain walking, slot access, and the eval-extension probe used by the
//!   `Lookup*` operations.
//!
//! # Invariants
//! - `parent` holds a context value or `undefined`; the extension word, which
//!   only a scope whose descriptor has `has_extension` (present only for
//!   sloppy-eval scopes) carries, holds an `EvalExtensionBody` value or
//!   `undefined`. Both are full 8-byte `Value` words, so generated code
//!   dereferences them with one load and no cage-base arithmetic. Slot
//!   offsets never depend on the extension.
//! - The body and its whole slot array are initialized before the cell can be
//!   observed by any collection: allocation goes through
//!   [`crate::heap_read::words_from`], whose
//!   initializer runs at the final address before any safepoint. A pending
//!   (stack-resident) body traces only `parent`. A copy keeps its source in a
//!   collector-traced input slot until its parent and slots are installed.
//! - Compiler probes acquire one word from a checked resident view. Bulk
//!   copies and snapshots borrow the full initialized bank on the mutator.
//! - Contexts are allocated young, or old under bootstrap tenuring. Every
//!   store into a slot or the extension field after allocation records the
//!   write barrier; no store elides it, because a context may sit in old
//!   space (tenuring or nursery overflow) whatever its age.
//! - `(scope_function_id, scope_index)` names the descriptor in
//!   `CodeBlock::scopes` that fixes the slot names and kinds. A live context
//!   reports `scope_function_id` to code liveness, so the owning chunk (and
//!   its descriptor table) is never evicted under it.
//! - A context is an internal value: never an ECMAScript Object, never
//!   `typeof`-observable, never recorded by type feedback.
//! - A slot holding [`Value::hole`] is a binding in its temporal dead zone.
//! - `watch` is zero unless some compile read constants from the context;
//!   then it names the context's registry-owned
//!   [`crate::code_dependencies::ContextWatch`] for the context's whole life,
//!   moving with the body. Every slot write tests the watch's bit for its
//!   slot and fires the slot's subscribers. A new or copied context starts
//!   unwatched.
//!
//! # See also
//! - `crate::eval_env` — the eval extension a sloppy direct eval adds.
//! - `crate::context_ops` — the interpreter kernels over contexts.
//! - `benchmarks/measurements/2026-09-27-environments-contract.md`.

use crate::heap_read::CurrentMutation as _;
use crate::heap_read::{CurrentPayload as _, WordAllocation};
use otter_gc::BodyTracer;
use otter_gc::GcHeap;
use otter_gc::OutOfMemory;
use otter_gc::heap::PendingRoots;

use crate::Value;
use crate::eval_env::EvalExtensionHandle;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`ContextBody`].
pub const CONTEXT_BODY_TYPE_TAG: u8 = 0x21;

/// GC body of one scope's context. The slot array follows the fixed fields in
/// the same cell.
#[repr(C, align(8))]
#[derive(Debug)]
pub struct ContextBody {
    /// Global VM function id of the function whose `CodeBlock::scopes` holds
    /// this context's descriptor.
    pub(crate) scope_function_id: u32,
    /// Index of the descriptor in that function's scope table, with
    /// [`CONTEXT_HAS_EXTENSION`] set when the cell carries the eval-extension
    /// word after its slots.
    pub(crate) scope_index: u16,
    /// Number of trailing slots.
    pub(crate) slot_count: u16,
    /// Enclosing context, or `undefined` for the outermost.
    pub(crate) parent: Value,
    /// Address of the registry-owned [`crate::code_dependencies::ContextWatch`]
    /// of a context some compile has read constants from; zero for every
    /// other context.
    pub(crate) watch: u64,
}

/// [`ContextBody::scope_index`] bit marking a context with an eval-extension
/// word. Scope tables never reach this index.
pub(crate) const CONTEXT_HAS_EXTENSION: u16 = otter_bytecode::CONTEXT_EXTENSION_BIT;

/// Compressed handle to a [`ContextBody`].
pub type ContextHandle = otter_gc::Gc<ContextBody>;

/// Byte offset of `scope_function_id` in the payload.
pub const CONTEXT_BODY_SCOPE_FUNCTION_ID_OFFSET: usize =
    std::mem::offset_of!(ContextBody, scope_function_id);
/// Byte offset of `scope_index` in the payload.
pub const CONTEXT_BODY_SCOPE_INDEX_OFFSET: usize = std::mem::offset_of!(ContextBody, scope_index);
/// Byte offset of `slot_count` in the payload.
pub const CONTEXT_BODY_SLOT_COUNT_OFFSET: usize = std::mem::offset_of!(ContextBody, slot_count);
/// Byte offset of `parent` in the payload.
pub const CONTEXT_BODY_PARENT_OFFSET: usize = std::mem::offset_of!(ContextBody, parent);
/// Byte offset of the `watch` word in the payload.
pub const CONTEXT_BODY_WATCH_OFFSET: usize = std::mem::offset_of!(ContextBody, watch);
/// Byte offset of slot 0 in the payload; slot `i` is `8 * i` further.
pub const CONTEXT_BODY_SLOTS_OFFSET: usize = std::mem::size_of::<ContextBody>();

const _: [(); 0] = [(); CONTEXT_BODY_SCOPE_FUNCTION_ID_OFFSET];
const _: [(); 4] = [(); CONTEXT_BODY_SCOPE_INDEX_OFFSET];
const _: [(); 6] = [(); CONTEXT_BODY_SLOT_COUNT_OFFSET];
const _: [(); 8] = [(); CONTEXT_BODY_PARENT_OFFSET];
const _: [(); 16] = [(); CONTEXT_BODY_WATCH_OFFSET];
const _: [(); 24] = [(); CONTEXT_BODY_SLOTS_OFFSET];
const _: [(); 8] = [(); std::mem::align_of::<ContextBody>()];

impl otter_gc::heap::WordPayload for ContextBody {
    type Word = u64;
}

impl otter_gc::SafeTraceable for ContextBody {
    otter_gc::image_scalars!(scope_function_id, scope_index, slot_count, parent, watch; words);
    const TYPE_TAG: u8 = CONTEXT_BODY_TYPE_TAG;
    const WORD_TRACE: Option<otter_gc::trace::WordTrace<Self>> = Some(
        otter_gc::trace::WordTrace::initialized(Value::trace_tagged_slot),
    );

    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        self.parent.trace_body(visitor);
    }
}

impl ContextBody {
    /// Parent context handle, `None` for the outermost.
    pub(crate) fn parent_handle(&self) -> Option<ContextHandle> {
        self.parent.as_context()
    }

    /// Whether the cell carries the eval-extension word.
    pub(crate) fn has_extension_word(&self) -> bool {
        self.scope_index & CONTEXT_HAS_EXTENSION != 0
    }

    /// Descriptor index in the owning function's scope table.
    pub(crate) fn scope_index(&self) -> u16 {
        self.scope_index & !CONTEXT_HAS_EXTENSION
    }

    /// Slots plus the extension word, when present.
    fn traced_word_count(&self) -> usize {
        self.slot_count as usize + usize::from(self.has_extension_word())
    }

    /// When present the extension follows the logical slot prefix.
    #[inline]
    fn extension_word(body: &otter_gc::raw::Resident<'_, Self>) -> Value {
        if body.has_extension_word() {
            Value::from_abi_bits(body.load_word(usize::from(body.slot_count)))
        } else {
            Value::undefined()
        }
    }
}

/// Scope identity and shape of a context about to be allocated.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ContextShape {
    /// Function whose scope table describes the context.
    pub(crate) scope_function_id: u32,
    /// Index into that table.
    pub(crate) scope_index: u16,
    /// Number of slots.
    pub(crate) slot_count: u16,
    /// The scope's descriptor has `has_extension`: the cell reserves the
    /// eval-extension word after its slots.
    pub(crate) has_extension: bool,
}

impl ContextShape {
    fn scope_index_word(self) -> u16 {
        debug_assert!(self.scope_index & CONTEXT_HAS_EXTENSION == 0);
        if self.has_extension {
            self.scope_index | CONTEXT_HAS_EXTENSION
        } else {
            self.scope_index
        }
    }
}

/// Allocate a context of `shape` under `parent`, starting slot `i` as the
/// hole when `initial_hole(i)` and as `undefined` otherwise.
///
/// `parent` rides through the allocation in the pending body, so a
/// collection triggered here rewrites it; callers holding other young values
/// in Rust locals expose them through `external_visit`.
///
/// # Errors
/// Surfaces [`OutOfMemory`] verbatim.
pub(crate) fn alloc_context_with_roots(
    heap: &mut GcHeap,
    shape: ContextShape,
    parent: Value,
    initial_hole: impl Fn(usize) -> bool,
    external_visit: &mut PendingRoots<'_>,
) -> Result<ContextHandle, OutOfMemory> {
    fresh_context(heap, shape, parent, initial_hole).allocate(external_visit)
}

/// Bind the parent to an exclusive heap loan until the context is initialized.
pub(crate) fn fresh_context(
    heap: &mut GcHeap,
    shape: ContextShape,
    parent: Value,
    initial_hole: impl Fn(usize) -> bool,
) -> impl WordAllocation<ContextBody> {
    debug_assert!(parent.is_undefined() || parent.as_context().is_some());
    let body = ContextBody {
        scope_function_id: shape.scope_function_id,
        scope_index: shape.scope_index_word(),
        slot_count: shape.slot_count,
        parent,
        watch: 0,
    };
    let count = body.traced_word_count();
    crate::heap_read::words_from(
        heap,
        [] as [ContextHandle; 0],
        body,
        count,
        move |_, [], words| {
            let (slots, extension) = words.split_at_mut(shape.slot_count as usize);
            for (index, slot) in slots.iter_mut().enumerate() {
                *slot = if initial_hole(index) {
                    Value::hole()
                } else {
                    Value::undefined()
                }
                .to_bits();
            }
            extension.fill(Value::undefined().to_bits());
        },
    )
}

/// §14.7.4.4 CreatePerIterationEnvironment. The allocator pins
/// the rewritten source before the initializer copies its parent and slots.
pub(crate) fn copy_context_with_roots(
    heap: &mut GcHeap,
    source: ContextHandle,
    external_visit: &mut PendingRoots<'_>,
) -> Result<ContextHandle, OutOfMemory> {
    copied_context(heap, source).allocate(external_visit)
}

/// A copy takes the live parent and slot bank from a single source pin
/// after admission, even when it replaces its own source register.
pub(crate) fn copied_context(
    heap: &mut GcHeap,
    source: ContextHandle,
) -> impl WordAllocation<ContextBody> {
    let body = heap.read_resident(source, |body| {
        debug_assert!(
            ContextBody::extension_word(body).is_undefined(),
            "a scope with an eval extension is never copied"
        );
        ContextBody {
            scope_function_id: body.scope_function_id,
            scope_index: body.scope_index,
            slot_count: body.slot_count,
            parent: Value::undefined(),
            watch: 0,
        }
    });
    let count = body.traced_word_count();
    crate::heap_read::words_from(heap, [source], body, count, |body, [source], words| {
        source.read_words(|from, source| {
            body.parent = from.parent;
            let (slots, extension) = words.split_at_mut(body.slot_count as usize);
            slots.copy_from_slice(&source[..slots.len()]);
            extension.fill(Value::undefined().to_bits());
        });
    })
}

/// `(scope_function_id, scope_index)` of `context`.
#[must_use]
pub(crate) fn scope_identity(heap: &GcHeap, context: ContextHandle) -> (u32, u16) {
    heap.read_payload(context, |body| (body.scope_function_id, body.scope_index()))
}

/// Parent of `context`, `None` for the outermost.
#[must_use]
pub(crate) fn parent(
    heap: &impl crate::heap_read::HeapRead,
    context: ContextHandle,
) -> Option<ContextHandle> {
    heap.read_payload(context, ContextBody::parent_handle)
}

/// Follow `depth` parent links from `context`. `None` when the chain is
/// shorter, which verified bytecode never produces.
#[must_use]
pub(crate) fn walk(
    heap: &impl crate::heap_read::HeapRead,
    context: ContextHandle,
    depth: u16,
) -> Option<ContextHandle> {
    let mut current = context;
    for _ in 0..depth {
        current = parent(heap, current)?;
    }
    Some(current)
}

/// Slot `slot` of `context`.
#[must_use]
pub(crate) fn read_slot(
    heap: &impl crate::heap_read::HeapRead,
    context: ContextHandle,
    slot: u16,
) -> Option<Value> {
    heap.read_resident(context, |body| {
        (slot < body.slot_count).then(|| Value::from_abi_bits(body.load_word(usize::from(slot))))
    })
}

/// Store `value` into slot `slot` of `context` and record the write barrier;
/// a watched slot fires its subscribers. Returns `false` for an out-of-range
/// slot.
pub(crate) fn write_slot(
    heap: &mut GcHeap,
    context: ContextHandle,
    slot: u16,
    value: Value,
) -> bool {
    let Some(watch) =
        crate::heap_read::store_context_word(heap, context, value, slot, |body, slot| {
            (slot < body.slot_count).then_some((usize::from(slot), body.watch))
        })
    else {
        return false;
    };
    if watch != 0 {
        crate::code_dependencies::context_slot_written(watch, slot);
    }
    true
}

/// The watch word of `context`.
#[must_use]
pub(crate) fn watch(heap: &impl crate::heap_read::HeapRead, context: ContextHandle) -> u64 {
    heap.read_payload(context, |body| body.watch)
}

/// Point `context`'s watch word at its registry-owned watch.
pub(crate) fn set_watch(heap: &mut GcHeap, context: ContextHandle, watch: u64) {
    heap.set_scalar(context, otter_gc::gc_field!(ContextBody, watch), watch);
}

/// The eval extension of `context`, if any.
#[must_use]
pub(crate) fn extension(heap: &GcHeap, context: ContextHandle) -> Option<EvalExtensionHandle> {
    heap.read_resident(context, ContextBody::extension_word)
        .as_eval_extension()
}

/// Install `extension` on `context` and record the write barrier.
pub(crate) fn set_extension(
    heap: &mut GcHeap,
    context: ContextHandle,
    extension: EvalExtensionHandle,
) {
    crate::heap_read::store_context_word(
        heap,
        context,
        Value::eval_extension(extension),
        (),
        |body, ()| {
            body.has_extension_word()
                .then_some((usize::from(body.slot_count), ()))
        },
    )
    .expect("context has no extension slot");
}

/// First eval extension holding `name` among the contexts at hops
/// `[0, depth)` from `context`, innermost first.
///
/// Only a scope whose descriptor sets `has_extension` ever carries an
/// extension, so every non-`undefined` extension field on the walk is an
/// extension-capable scope.
#[must_use]
pub(crate) fn probe_extensions(
    heap: &GcHeap,
    context: Option<ContextHandle>,
    depth: u16,
    name: &str,
) -> Option<EvalExtensionHandle> {
    let mut current = context;
    for _ in 0..depth {
        let handle = current?;
        let (extension, parent) = heap.read_resident(handle, |body| {
            (
                ContextBody::extension_word(body).as_eval_extension(),
                body.parent_handle(),
            )
        });
        if let Some(extension) = extension
            && crate::eval_env::extension_has(heap, extension, name)
        {
            return Some(extension);
        }
        current = parent;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(slot_count: u16) -> ContextShape {
        ContextShape {
            scope_function_id: 3,
            scope_index: 1,
            slot_count,
            has_extension: true,
        }
    }

    #[test]
    fn layout_matches_the_published_offsets() {
        assert_eq!(std::mem::size_of::<ContextBody>(), 24);
        assert_eq!(CONTEXT_BODY_PARENT_OFFSET, 8);
        assert_eq!(CONTEXT_BODY_WATCH_OFFSET, 16);
        assert_eq!(CONTEXT_BODY_SLOTS_OFFSET, 24);
        assert_eq!(
            <ContextBody as otter_gc::SafeTraceable>::TYPE_TAG,
            CONTEXT_BODY_TYPE_TAG
        );
    }

    #[test]
    fn a_fresh_context_starts_each_slot_per_its_kind() {
        let mut heap = GcHeap::new().expect("heap");
        let context = alloc_context_with_roots(
            &mut heap,
            shape(3),
            Value::undefined(),
            |index| index == 1,
            &mut |_| {},
        )
        .expect("context");
        assert_eq!(read_slot(&heap, context, 0), Some(Value::undefined()));
        assert_eq!(read_slot(&heap, context, 1), Some(Value::hole()));
        assert_eq!(read_slot(&heap, context, 2), Some(Value::undefined()));
        assert_eq!(read_slot(&heap, context, 3), None);
        // Physical word 3 exists but is reserved for the extension.
        assert!(!write_slot(&mut heap, context, 3, Value::number_i32(99)));
        assert!(!write_slot(
            &mut heap,
            context,
            u16::MAX,
            Value::number_i32(99)
        ));
        assert!(
            heap.read_resident(context, ContextBody::extension_word)
                .is_undefined()
        );
        assert_eq!(scope_identity(&heap, context), (3, 1));
        assert_eq!(parent(&heap, context), None);
        assert_eq!(extension(&heap, context), None);
    }

    #[test]
    fn a_young_context_chain_survives_forced_scavenges_and_a_full_collection() {
        let mut heap = GcHeap::new().expect("heap");
        let outer = alloc_context_with_roots(
            &mut heap,
            shape(1),
            Value::undefined(),
            |_| false,
            &mut |_| {},
        )
        .expect("outer");
        let mut parent = Value::context(outer);
        let payload = crate::object::alloc_fixture_object_with_roots(&mut heap, &mut |visitor| {
            parent.trace_body(visitor)
        })
        .expect("young payload");
        let outer = parent.as_context().expect("current outer");
        assert!(write_slot(&mut heap, outer, 0, Value::object(payload)));
        // Only the pending inner body retains the parent from here on.
        let inner = alloc_context_with_roots(&mut heap, shape(2), parent, |_| true, &mut |_| {})
            .expect("inner");
        let mut inner_value = Value::context(inner);
        let before = inner_value.to_bits();
        for round in 0..3 {
            let mut roots =
                |visitor: &mut otter_gc::BodyTracer<'_>| inner_value.trace_body(visitor);
            if round == 2 {
                heap.collect_full(&mut roots).expect("full");
            } else {
                heap.collect_minor_with_roots(&mut roots).expect("scavenge");
            }
        }
        assert_ne!(inner_value.to_bits(), before, "the young context moved");
        let inner = inner_value.as_context().expect("still a context");
        assert_eq!(read_slot(&heap, inner, 0), Some(Value::hole()));
        let outer = walk(&heap, inner, 1).expect("parent survives");
        let held = read_slot(&heap, outer, 0)
            .and_then(Value::as_object)
            .expect("outer slot still names the object");
        assert_eq!(
            heap.debug_header_tag(held),
            Some(crate::object::OBJECT_BODY_TYPE_TAG)
        );
        assert_eq!(walk(&heap, inner, 2), None);
    }

    #[test]
    fn copy_context_duplicates_slots_holes_and_parent() {
        let mut heap = GcHeap::new().expect("heap");
        heap.set_gc_stress(0, false);
        let parent_ctx = alloc_context_with_roots(
            &mut heap,
            shape(0),
            Value::undefined(),
            |_| false,
            &mut |_| {},
        )
        .expect("parent");
        let source = alloc_context_with_roots(
            &mut heap,
            shape(2),
            Value::context(parent_ctx),
            |index| index == 1,
            &mut |_| {},
        )
        .expect("source");
        assert!(write_slot(&mut heap, source, 0, Value::number_i32(41)));
        let copy = copy_context_with_roots(&mut heap, source, &mut |_| {}).expect("copy");
        assert_ne!(copy, source);
        assert_eq!(read_slot(&heap, copy, 0), Some(Value::number_i32(41)));
        assert_eq!(read_slot(&heap, copy, 1), Some(Value::hole()));
        assert_eq!(parent(&heap, copy), Some(parent_ctx));
        assert_eq!(scope_identity(&heap, copy), scope_identity(&heap, source));
        // The copy is independent: writing it leaves the source intact.
        assert!(write_slot(&mut heap, copy, 0, Value::number_i32(42)));
        assert_eq!(read_slot(&heap, source, 0), Some(Value::number_i32(41)));

        // Only the pending body roots the source. Both its parent and a
        // captured value must be refreshed before the initializer copies it.
        assert!(write_slot(&mut heap, source, 0, Value::context(parent_ctx)));
        heap.set_gc_stress(1, false);
        let moved = copy_context_with_roots(&mut heap, source, &mut |_| {}).expect("moving copy");
        let current = parent(&heap, moved).expect("forwarded parent");
        assert_ne!(current, parent_ctx);
        assert_eq!(read_slot(&heap, moved, 0), Some(Value::context(current)));
        assert_eq!(read_slot(&heap, moved, 1), Some(Value::hole()));
    }

    #[test]
    fn contexts_are_an_internal_value_family() {
        let mut heap = GcHeap::new().expect("heap");
        let context = alloc_context_with_roots(
            &mut heap,
            shape(1),
            Value::undefined(),
            |_| false,
            &mut |_| {},
        )
        .expect("context");
        let value = Value::context(context);
        assert!(!value.is_object_type());
        assert!(!value.is_object_like());
        assert!(!value.is_callable());
        assert!(!value.is_primitive());
        assert_eq!(value.kind(), crate::ValueKind::Internal);
        assert_eq!(value.as_context(), Some(context));
        assert_eq!(value.as_eval_extension(), None);
    }
}
