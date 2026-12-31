//! ECMAScript `WeakRef` and `FinalizationRegistry` value bodies.
//!
//! Both types are backed by explicit `GcHeap` APIs. `WeakRef`
//! stores a weak raw handle and never traces it. A
//! `FinalizationRegistry` traces its cleanup callback and held
//! values strongly, while targets and unregister tokens remain
//! weak. Both bodies are ephemeron tables, so a scavenge rewrites
//! moved young targets/tokens in place and nulls dead ones; every
//! full collection runs [`post_mark_processor`] between marking and
//! sweep. Emptied finalization cells become cleanup jobs at the
//! interpreter's next job checkpoint.
//!
//! # Contents
//!
//! - [`JsWeakRef`] / [`WeakRefBody`] — weak target holder.
//! - [`JsFinalizationRegistry`] / [`FinalizationRegistryBody`] —
//!   cleanup callback plus registered cells.
//! - [`post_mark_processor`] — the heap's weak-semantics pass.
//! - [`take_finalization_jobs`] — cleanup jobs for emptied cells.
//!
//! # Invariants
//!
//! - Images retain prototypes and cleanup callbacks. Weak targets, registrations
//!   and isolate-local cleanup state are initialized afresh before relocation.
//! - A hole selects the intrinsic prototype. Explicit null remains observable.
//! - Stopped marking clears only weak words through shared borrows, without
//!   copying the registries. Moving collection visits each word exclusively.
//! - Weak targets and unregister tokens are never traced as strong
//!   edges; they are visited only as weak ephemeron keys.
//! - A null cell target is an empty `[[WeakRefTarget]]`: the cell
//!   remains removable by `unregister` until its job is taken.
//! - Cleanup callbacks are not invoked during GC; the interpreter
//!   enqueues [`crate::microtask::MicrotaskKind::FinalizationCallback`]
//!   jobs at a job checkpoint.
//! - A finalized cell is removed when its job is created, so cleanup
//!   fires at most once per cell.
//!
//! # See also
//!
//! - <https://tc39.es/ecma262/#sec-weak-ref-objects>
//! - <https://tc39.es/ecma262/#sec-finalization-registry-objects>
//! - [GC API](../../../docs/book/src/engine/gc-api.md)

#![forbid(unsafe_code)]

use crate::Value;
use crate::abstract_ops::{is_callable, same_value};
use crate::execution_context::ExecutionContext;
use crate::heap_read::CurrentEdit as _;
use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::pelt::PeltField as _;
use otter_gc::cell_map::{MapLayout, MapWord};
use otter_gc::raw::RawGc;
use otter_gc::{BodyTracer, SafeTraceable, WeakKind};
use std::cell::Cell;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`WeakRefBody`].
pub const WEAK_REF_BODY_TYPE_TAG: u8 = 0x17;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for
/// [`FinalizationRegistryBody`].
pub const FINALIZATION_REGISTRY_BODY_TYPE_TAG: u8 = 0x18;

/// Heap-shared `WeakRef` handle.
pub type JsWeakRef = otter_gc::Gc<WeakRefBody>;

/// Heap-shared `FinalizationRegistry` handle.
pub type JsFinalizationRegistry = otter_gc::Gc<FinalizationRegistryBody>;

/// GC-allocated payload backing every [`JsWeakRef`].
///
/// The target is weak by spec and is cleared by
/// [`post_mark_processor`] after marking. Only its prototype is strong.
#[derive(Debug, Clone)]
#[repr(C)]
pub struct WeakRefBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<WEAK_REF_BODY_TYPE_TAG>,
    target: Cell<RawGc>,
    prototype_override: Value,
}

const _: () = assert!(size_of::<WeakRefBody>() == 16);

impl SafeTraceable for WeakRefBody {
    const TYPE_TAG: u8 = WEAK_REF_BODY_TYPE_TAG;
    const WEAK_KIND: Option<WeakKind> = Some(WeakKind::WeakRef);
    const MAP: MapLayout<Self> = MapLayout::new(
        MapWord::of_type(Self::TYPE_TAG),
        std::mem::offset_of!(Self, map),
        |body: &Self| body.map.word(),
    );
    const IMAGE_TRACE_ONCE: bool = true;
    otter_gc::image_scalars!(map, prototype_override; skip target; |_body, tail| {
        assert!(tail.is_empty());
    });

    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        self.prototype_override.trace_body(visitor);
    }

    fn trace_ephemeron_slots_safe(&mut self, visitor: &mut otter_gc::trace::EphemeronVisitor<'_>) {
        visitor(self.target.get_mut(), &mut |_| {});
    }
}

impl WeakRefBody {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.prototype_override, visitor);
    }
}

impl otter_gc::trace::SeverRestoredPayload for WeakRefBody {
    /// Initialize the omitted target so deref observes `undefined`.
    fn sever_restored_payload(mut body: otter_gc::trace::Restoring<'_, Self>) {
        body.write(otter_gc::gc_field!(Self, target), Cell::new(RawGc::NULL));
    }
}

impl otter_gc::trace::SeverRestoredPayload for FinalizationRegistryBody {
    /// Initialize the omitted registrations and cleanup context before a
    /// typed registry can be borrowed. Bootstrap targets live in old
    /// space for the isolate's lifetime, so their finalizers cannot fire.
    fn sever_restored_payload(mut body: otter_gc::trace::Restoring<'_, Self>) {
        body.write(otter_gc::gc_field!(Self, cells), Vec::new());
        body.write(otter_gc::gc_field!(Self, cleanup_context), None);
        body.write(otter_gc::gc_field!(Self, cleanup_realm_id), 0);
        body.write(
            otter_gc::gc_field!(Self, cleanup_async_context),
            Value::undefined(),
        );
    }
}

/// One registered finalization cell.
///
/// `target` and `unregister_token` are weak — the GC never marks
/// through them; `held_value` is the strongly-traced cleanup argument
/// (§27.7.4 step 7). `FinalizerCell` is never registered as its own
/// GC body — it lives inline inside `FinalizationRegistryBody.cells`
/// — so it stays a plain Rust struct with a hand-written
/// `PeltField` impl that the surrounding `Vec<FinalizerCell>`
/// dispatches through.
#[derive(Debug, Clone)]
pub struct FinalizerCell {
    target: Cell<RawGc>,
    held_value: Value,
    unregister_token: Cell<RawGc>,
}

// Two nullable compressed offsets and one tagged held value.
const _: () = assert!(size_of::<FinalizerCell>() == 16);

impl crate::pelt::PeltField for FinalizerCell {
    #[inline]
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        // `target` + `unregister_token` are weak per §27.7.4.
        self.held_value.trace_body(visitor);
    }
}

/// GC-allocated payload backing every [`JsFinalizationRegistry`].
#[derive(Debug, Clone)]
#[repr(C)]
pub struct FinalizationRegistryBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<FINALIZATION_REGISTRY_BODY_TYPE_TAG>,
    cleanup_realm_id: u32,
    cleanup_callback: Value,
    cleanup_context: Option<ExecutionContext>,
    cleanup_async_context: Value,
    cells: Vec<FinalizerCell>,
    prototype_override: Value,
}

impl SafeTraceable for FinalizationRegistryBody {
    const TYPE_TAG: u8 = FINALIZATION_REGISTRY_BODY_TYPE_TAG;
    const WEAK_KIND: Option<WeakKind> = Some(WeakKind::FinalizationRegistry);
    const MAP: MapLayout<Self> = MapLayout::new(
        MapWord::of_type(Self::TYPE_TAG),
        std::mem::offset_of!(Self, map),
        |body: &Self| body.map.word(),
    );
    const IMAGE_TRACE_ONCE: bool = true;
    otter_gc::image_scalars!(
        map, cleanup_callback, prototype_override;
        skip cells, cleanup_context, cleanup_realm_id, cleanup_async_context;
        |_body, tail| { assert!(tail.is_empty()); }
    );

    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        self.cleanup_callback.trace_body(visitor);
        self.cleanup_async_context.trace_body(visitor);
        self.cells.pelt_trace(visitor);
        self.prototype_override.trace_body(visitor);
    }

    fn trace_ephemeron_slots_safe(&mut self, visitor: &mut otter_gc::trace::EphemeronVisitor<'_>) {
        for cell in &mut self.cells {
            for edge in [&mut cell.target, &mut cell.unregister_token] {
                if !edge.get().is_null() {
                    visitor(edge.get_mut(), &mut |_| {});
                }
            }
        }
    }
}

impl FinalizationRegistryBody {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.cleanup_callback, visitor);
        crate::code_liveness::visit_value(&self.cleanup_async_context, visitor);
        for cell in &self.cells {
            crate::code_liveness::visit_value(&cell.held_value, visitor);
        }
        crate::code_liveness::visit_value(&self.prototype_override, visitor);
    }
}

/// Cleanup work prepared during post-mark weak processing.
#[derive(Debug, Clone)]
pub struct FinalizationJob {
    /// Cleanup callback supplied to the registry constructor.
    pub cleanup_callback: Value,
    /// VM context that owns the cleanup callback.
    pub context: Option<ExecutionContext>,
    /// Realm selected when the registry was created.
    pub realm_id: u32,
    /// Traced async context selected when the registry was created.
    pub async_context: Value,
    /// Held value passed as the sole cleanup callback argument.
    pub held_value: Value,
}

/// Keep the target strong only through allocation. The pending body traces
/// the prototype; its weak edge is filled from the relocated local afterwards.
pub(crate) fn alloc_weak_ref(
    vm: &mut crate::Interpreter,
    target: crate::handles::Local<'_>,
    prototype_override: Option<Value>,
) -> Result<JsWeakRef, crate::VmError> {
    weak_target_raw(&vm.escape_scoped(target))?;
    let weak_ref = vm.gc_heap_mut().alloc(WeakRefBody {
        map: otter_gc::cell_map::TypeMap::NEW,
        target: Cell::new(RawGc::NULL),
        prototype_override: prototype_override.unwrap_or_else(Value::hole),
    })?;
    let target = weak_target_raw(&vm.escape_scoped(target))?;
    let heap = vm.gc_heap_mut();
    heap.edit_current(weak_ref, WeakTarget(target), |body, WeakTarget(target)| {
        body.target.set(target);
    });
    Ok(weak_ref)
}

#[cfg(test)]
pub(crate) fn alloc_weak_ref_for_mark_sweep_fixture(
    heap: &mut otter_gc::GcHeap,
    target: &Value,
) -> Result<JsWeakRef, crate::VmError> {
    let target = weak_target_raw(target)?;
    let weak_ref = heap.alloc_old(WeakRefBody {
        map: otter_gc::cell_map::TypeMap::NEW,
        target: Cell::new(target),
        prototype_override: Value::hole(),
    })?;
    Ok(weak_ref)
}

pub(crate) fn weak_ref_prototype_override(
    weak_ref: JsWeakRef,
    heap: &otter_gc::GcHeap,
) -> Option<Value> {
    heap.read_payload(weak_ref, |body| {
        (!body.prototype_override.is_hole()).then_some(body.prototype_override)
    })
}

/// Return the target while live, otherwise `undefined`.
#[must_use]
pub fn weak_ref_deref(weak_ref: JsWeakRef, heap: &otter_gc::GcHeap) -> Value {
    // The weak slot is cleared or rewritten on every collection. Pack it
    // while the owner remains pinned, without reconstructing a typed Gc.
    heap.read_payload(weak_ref, |body| {
        let raw = body.target.get();
        if raw.is_null() {
            Value::undefined()
        } else {
            Value::from_cell(raw)
        }
    })
}

/// The pending body traces the callback, async context and prototype together.
pub(crate) fn alloc_finalization_registry(
    heap: &mut otter_gc::GcHeap,
    cleanup_callback: Value,
    cleanup_context: Option<ExecutionContext>,
    cleanup_realm_id: u32,
    cleanup_async_context: Value,
    prototype_override: Option<Value>,
) -> Result<JsFinalizationRegistry, crate::VmError> {
    if !is_callable(&cleanup_callback) {
        return Err(crate::VmError::NotCallable);
    }
    let registry = heap.alloc(FinalizationRegistryBody {
        map: otter_gc::cell_map::TypeMap::NEW,
        cleanup_callback,
        cleanup_context,
        cleanup_realm_id,
        cleanup_async_context,
        cells: Vec::new(),
        prototype_override: prototype_override.unwrap_or_else(Value::hole),
    })?;
    Ok(registry)
}

#[cfg(test)]
pub(crate) fn alloc_finalization_registry_for_mark_sweep_fixture(
    heap: &mut otter_gc::GcHeap,
    cleanup_callback: Value,
    cleanup_context: Option<ExecutionContext>,
) -> Result<JsFinalizationRegistry, crate::VmError> {
    if !is_callable(&cleanup_callback) {
        return Err(crate::VmError::NotCallable);
    }
    let registry = heap.alloc_old(FinalizationRegistryBody {
        map: otter_gc::cell_map::TypeMap::NEW,
        cleanup_callback,
        cleanup_context,
        cleanup_realm_id: 0,
        cleanup_async_context: Value::undefined(),
        cells: Vec::new(),
        prototype_override: Value::hole(),
    })?;
    Ok(registry)
}

pub(crate) fn finalization_registry_prototype_override(
    registry: JsFinalizationRegistry,
    heap: &otter_gc::GcHeap,
) -> Option<Value> {
    heap.read_payload(registry, |body| {
        (!body.prototype_override.is_hole()).then_some(body.prototype_override)
    })
}

/// Register a target/held-value pair.
pub fn finalization_registry_register(
    registry: JsFinalizationRegistry,
    heap: &mut otter_gc::GcHeap,
    target: &Value,
    held_value: Value,
    unregister_token: Option<&Value>,
) -> Result<(), crate::VmError> {
    if same_value(target, &held_value, heap) {
        return Err(crate::VmError::TypeMismatch);
    }
    let Ok(target_raw) = weak_target_raw(target) else {
        // Bytecode function ids are immediate callable values in the current
        // VM, not GC-managed object handles. They satisfy Type(Object) for
        // language semantics but cannot ever become unreachable through GC
        // weak processing, so registration is observably a successful no-op.
        if target.is_function_id() {
            return Ok(());
        }
        return Err(crate::VmError::TypeMismatch);
    };
    let unregister_token = match unregister_token {
        None => RawGc::NULL,
        Some(v) if v.is_undefined() => RawGc::NULL,
        Some(value) => weak_target_raw(value)?,
    };
    // Only the held value is strong. Target and token stay weak.
    heap.store_with(
        registry,
        held_value,
        (WeakTarget(target_raw), WeakTarget(unregister_token)),
        |body, held_value, (WeakTarget(target_raw), WeakTarget(unregister_token))| {
            body.cells.push(FinalizerCell {
                target: Cell::new(target_raw),
                held_value,
                unregister_token: Cell::new(unregister_token),
            });
        },
    );
    Ok(())
}

/// Remove cells matching `unregister_token`.
pub fn finalization_registry_unregister(
    registry: JsFinalizationRegistry,
    heap: &mut otter_gc::GcHeap,
    unregister_token: &Value,
) -> Result<bool, crate::VmError> {
    let token = weak_target_raw(unregister_token)?;
    Ok(
        heap.edit_current(registry, WeakTarget(token), |body, WeakTarget(token)| {
            let before = body.cells.len();
            body.cells
                .retain(|cell| cell.unregister_token.get() != token);
            body.cells.len() != before
        }),
    )
}

/// Number of registered cells, exposed for focused GC tests.
#[must_use]
pub fn finalization_registry_cell_count(
    registry: JsFinalizationRegistry,
    heap: &otter_gc::GcHeap,
) -> usize {
    heap.read_payload(registry, |body| body.cells.len())
}

/// Weak-semantics pass installed on every VM heap.
///
/// Runs after strong marking and before sweep in every full collection:
/// the WeakMap ephemeron fixpoint, then clearing of `WeakRef` targets and of
/// finalization-cell targets and unregister tokens that were not marked.
/// A cleared cell target is the specification's empty `[[WeakRefTarget]]`;
/// the cell stays in its registry (so `unregister` can still remove it) until
/// [`take_finalization_jobs`] turns it into a cleanup job. No allocation and
/// no JavaScript run here.
pub fn post_mark_processor(heap: &mut otter_gc::GcHeap) {
    crate::collections::run_ephemeron_fixpoint(heap);
    if heap.weak_finalization_registry_is_empty() {
        return;
    }
    let clear_dead = |slot: &Cell<RawGc>| {
        let target = slot.get();
        if !target.is_null() && !heap.is_marked(target) {
            slot.set(RawGc::NULL);
        }
    };
    for index in 0..heap.weak_ref_count() {
        if let Some(weak_ref) = heap.marked_weak_ref::<WeakRefBody>(index) {
            weak_ref.read(|body| clear_dead(&body.target));
        }
    }
    for index in 0..heap.finalization_registry_count() {
        if let Some(registry) = heap.marked_finalization_registry::<FinalizationRegistryBody>(index)
        {
            registry.read(|body| {
                for cell in &body.cells {
                    clear_dead(&cell.target);
                    clear_dead(&cell.unregister_token);
                }
            });
        }
    }
}

/// Remove every finalization cell whose target was collected and return one
/// cleanup job per cell (ECMA-262 CleanupFinalizationRegistry).
///
/// Cheap unless a collection ran since the last call while registries exist.
/// The caller enqueues the jobs before any allocation, so their values stay
/// reachable: until then they are the removed cells' own contents.
#[must_use]
pub fn take_finalization_jobs(heap: &mut otter_gc::GcHeap) -> Vec<FinalizationJob> {
    if !heap.take_weak_cleanup_due() {
        return Vec::new();
    }
    let mut jobs = Vec::new();
    // Only the cells change here. No collection or registry insertion
    // can invalidate the index before the next job checkpoint.
    for index in 0..heap.finalization_registry_count() {
        let Some(registry) = heap.finalization_registry_mut::<FinalizationRegistryBody>(index)
        else {
            continue;
        };
        registry.drain_into(&mut jobs, |body, emit| {
            body.cells.retain(|cell| {
                if cell.target.get().is_null() {
                    emit(FinalizationJob {
                        cleanup_callback: body.cleanup_callback,
                        context: body.cleanup_context.clone(),
                        realm_id: body.cleanup_realm_id,
                        async_context: body.cleanup_async_context,
                        held_value: cell.held_value,
                    });
                    false
                } else {
                    true
                }
            });
        });
    }
    jobs
}

fn weak_target_raw(value: &Value) -> Result<RawGc, crate::VmError> {
    value.as_raw_gc().ok_or(crate::VmError::TypeMismatch)
}

/// Weak targets must never be shaded by a strong insertion barrier.
struct WeakTarget(RawGc);
impl crate::heap_read::RootData for WeakTarget {}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_gc::trace::ImageScalar;
    use std::mem::offset_of;

    #[test]
    fn image_keeps_weak_prototypes_and_callback_without_donor_state() {
        let mut vm = crate::Interpreter::new().unwrap();
        vm.with_handle_scope(|vm, scope| {
            let target = vm.scoped_object(scope).unwrap();
            let weak = alloc_weak_ref(vm, target, Some(Value::null())).unwrap();
            assert_eq!(
                weak_ref_prototype_override(weak, vm.gc_heap()),
                Some(Value::null())
            );
            assert_eq!(weak_ref_deref(weak, vm.gc_heap()), vm.escape_scoped(target));
            vm.gc_heap().read_resident(weak, |body| {
                let mut image = [0; size_of::<WeakRefBody>()];
                WeakRefBody::IMAGE_WRITER.unwrap()(body, &mut image);
                let mut expected = [0; size_of::<WeakRefBody>()];
                body.map.write_image_at(&mut expected, 0);
                Value::null()
                    .write_image_at(&mut expected, offset_of!(WeakRefBody, prototype_override));
                assert_eq!(image, expected);
            });

            let callback = Value::function(7);
            let registry = alloc_finalization_registry(
                vm.gc_heap_mut(),
                callback,
                None,
                12,
                Value::number_i32(9),
                Some(Value::undefined()),
            )
            .unwrap();
            let target = vm.escape_scoped(target);
            finalization_registry_register(
                registry,
                vm.gc_heap_mut(),
                &target,
                Value::number_i32(42),
                Some(&target),
            )
            .unwrap();
            assert_eq!(
                finalization_registry_prototype_override(registry, vm.gc_heap()),
                Some(Value::undefined())
            );
            vm.gc_heap().read_resident(registry, |body| {
                assert_eq!(body.cells.len(), 1);
                let mut image = [0; size_of::<FinalizationRegistryBody>()];
                FinalizationRegistryBody::IMAGE_WRITER.unwrap()(body, &mut image);
                let mut expected = [0; size_of::<FinalizationRegistryBody>()];
                body.map.write_image_at(&mut expected, 0);
                callback.write_image_at(
                    &mut expected,
                    offset_of!(FinalizationRegistryBody, cleanup_callback),
                );
                Value::undefined().write_image_at(
                    &mut expected,
                    offset_of!(FinalizationRegistryBody, prototype_override),
                );
                assert_eq!(image, expected);
            });
        });
    }
}
