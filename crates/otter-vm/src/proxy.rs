//! ECMA-262 §28.2 `Proxy` object — meta-programming hook between
//! `[[Get]]` / `[[Set]]` / etc. and a user-defined handler.
//!
//! A proxy carries a `(target, handler)` pair. Each property
//! operation consults the corresponding handler trap; a missing trap
//! delegates to the target, while a revoked proxy raises `TypeError` in the
//! active execution realm.
//!
//! # Contents
//! - [`ProxyHandle`] — compressed proxy handle.
//! - [`ProxyBodyGc`] — internal storage and traced private fields.
//! - [`alloc_proxy_with_roots`] — allocation-safe host construction path.
//!
//! # Invariants
//! - Private fields form a newest-first chain. Each insertion traces its
//!   name, value and previous link before publishing the head.
//! - `target` is any Object-like [`Value`] accepted by §7.2.4
//!   `IsConstructor` / §7.2.3 `IsCallable` (`Value::Object`,
//!   `Value::Array`, the callable variants, and nested
//!   `Value::Proxy`). The constructor coerces callables so the
//!   `apply` / `construct` trap fallback can invoke the underlying
//!   function directly.
//! - `revoked` flips from `false` to `true` once and never back; a
//!   revoked proxy raises `TypeError` from every trap dispatch.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-proxy-objects>

#![forbid(unsafe_code)]

use crate::Value;
use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use otter_macros::Pelt;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`ProxyBodyGc`].
pub const PROXY_BODY_TYPE_TAG: u8 = 0x29;

/// GC body for [`crate::Value::Proxy`].
///
/// Mutators flip `revoked` through [`crate::heap_read::CurrentMutation::edit_current`]
/// (no interior mutability in GC bodies).
#[derive(Debug, Pelt)]
#[pelt(tag = PROXY_BODY_TYPE_TAG, value_cell, image_scalars)]
#[repr(C)]
pub struct ProxyBodyGc {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<PROXY_BODY_TYPE_TAG>,
    /// Target value trap-less operations fall through to. ECMA-262
    /// §28.2 accepts any object, including callables.
    pub target: Value,
    /// Handler object — trap properties live here.
    pub handler: Value,
    /// `true` once `Proxy.revocable().revoke()` has fired.
    #[pelt(skip)]
    pub revoked: bool,
    /// §10.5.15 ProxyCreate step 7 — whether [[Call]] was installed,
    /// i.e. the target was callable at creation. `typeof` consults
    /// this slot; revocation nulls the target but never strips it.
    #[pelt(skip)]
    pub callable: bool,
    /// §6.2.12 [[PrivateElements]] — private names attach to the
    /// proxy itself and never route through traps. The `(name, value)`
    /// pairs live in their own GC body so the proxy owns nothing outside
    /// the heap; null until the first private field is installed. Linear
    /// scan, because private name counts are tiny.
    pub private_elements: PrivateSlotsHandle,
    /// Actual Proxy new.target families; no trap is reread during sampling.
    pub(crate) constructor_layouts: crate::constructor_layout::ConstructorLayout,
}

impl ProxyBodyGc {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.target, visitor);
        crate::code_liveness::visit_value(&self.handler, visitor);
    }
}

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`PrivateSlotsBody`].
pub const PRIVATE_SLOTS_BODY_TYPE_TAG: u8 = 0x36;

/// Handle to a proxy's [[PrivateElements]] storage.
pub type PrivateSlotsHandle = otter_gc::Gc<PrivateSlotsBody>;

/// One private field. The symbol body owns its description. Identity lookup
/// needs only the compressed handle, so no wrapper cache is copied or traced.
#[derive(Debug, Pelt)]
#[pelt(tag = PRIVATE_SLOTS_BODY_TYPE_TAG, image_scalars)]
#[repr(C)]
pub struct PrivateSlotsBody {
    name: crate::symbol::SymbolHandle,
    previous: PrivateSlotsHandle,
    value: Value,
}

impl PrivateSlotsBody {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.value, visitor);
    }
}

impl JsProxy {
    /// Walk newest first under a shared borrow. No position crosses a safepoint.
    fn private_slots(
        self,
        heap: &otter_gc::GcHeap,
    ) -> impl Iterator<Item = (PrivateSlotsHandle, crate::symbol::SymbolHandle, Value)> + '_ {
        let mut head = heap.read_payload(self.handle, |body| body.private_elements);
        std::iter::from_fn(move || {
            if head.is_null() {
                return None;
            }
            let current = head;
            Some(heap.read_payload(current, |slot| {
                head = slot.previous;
                (current, slot.name, slot.value)
            }))
        })
    }

    pub(crate) fn private_value(
        self,
        heap: &otter_gc::GcHeap,
        name: crate::symbol::SymbolHandle,
    ) -> Option<Value> {
        self.private_slots(heap)
            .find_map(|(_, key, value)| (key == name).then_some(value))
    }

    pub(crate) fn private_brands(
        self,
        heap: &otter_gc::GcHeap,
    ) -> impl Iterator<Item = Value> + '_ {
        self.private_slots(heap)
            .filter_map(|(_, _, value)| value.is_object().then_some(value))
    }

    /// Returns false for a duplicate declaration. An overwrite never allocates.
    pub(crate) fn define_private(
        self,
        heap: &mut otter_gc::GcHeap,
        name: crate::symbol::SymbolHandle,
        value: Value,
        overwrite: bool,
    ) -> Result<bool, otter_gc::OutOfMemory> {
        let existing = self
            .private_slots(heap)
            .find_map(|(slot, key, _)| (key == name).then_some(slot));
        if let Some(slot) = existing {
            if overwrite {
                heap.store_field(slot, value, |body| &mut body.value);
            }
            return Ok(overwrite);
        }
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let owner = scope.local(self.handle, heap);
        let previous = owner.read(heap, |body| body.private_elements);
        let slot = scope.alloc(
            heap,
            PrivateSlotsBody {
                name,
                previous,
                value,
            },
        )?;
        owner.store_field(
            heap,
            &slot,
            otter_gc::gc_field!(ProxyBodyGc, private_elements),
        );
        Ok(true)
    }
}

/// 4-byte compressed GC handle to a [`ProxyBodyGc`]. `Copy`.
pub type ProxyHandle = otter_gc::Gc<ProxyBodyGc>;

/// Allocate a Proxy body on the GC heap.
///
/// The proxy is tenured. Its target, handler and private storage remain traced.
///
/// # Errors
///
/// Surfaces [`otter_gc::OutOfMemory`] verbatim.
pub fn alloc_proxy(
    heap: &mut otter_gc::GcHeap,
    target: Value,
    handler: Value,
) -> Result<ProxyHandle, otter_gc::OutOfMemory> {
    let mut no_extra_roots = |_visitor: &mut otter_gc::BodyTracer<'_>| {};
    alloc_proxy_with_roots(heap, target, handler, &mut no_extra_roots)
}

/// Allocate a Proxy body while tracing caller roots and the pending
/// target/handler payload across a cap-triggered full collection.
pub fn alloc_proxy_with_roots(
    heap: &mut otter_gc::GcHeap,
    target: Value,
    handler: Value,
    external_visit: &mut otter_gc::heap::PendingRoots<'_>,
) -> Result<ProxyHandle, otter_gc::OutOfMemory> {
    let callable = proxy_target_callable(heap, &target);
    heap.alloc_old_with_roots(
        ProxyBodyGc {
            map: otter_gc::cell_map::TypeMap::NEW,
            target,
            handler,
            revoked: false,
            callable,
            private_elements: PrivateSlotsHandle::null(),
            constructor_layouts: crate::constructor_layout::ConstructorLayout::null(),
        },
        external_visit,
    )
}

/// Callability of a prospective proxy target: function-family value
/// shapes, ordinary objects carrying a native [[Call]] slot, and
/// nested proxies (which answer from their own creation-time slot).
fn proxy_target_callable(heap: &otter_gc::GcHeap, target: &Value) -> bool {
    crate::abstract_ops::is_callable_in_heap(target, heap)
}

/// Cheap-to-copy Proxy wrapper carrying a [`ProxyHandle`].
///
/// ECMA-262 §28.2 Proxy state lives in the GC body. All reader /
/// mutator entry points thread the heap explicitly — no off-heap
/// cache, no `Cell` / `RefCell`.
#[derive(Debug, Clone, Copy)]
pub struct JsProxy {
    handle: ProxyHandle,
}

impl JsProxy {
    /// Traced family head of this exact constructor object.
    pub(crate) fn constructor_layouts(
        self,
        heap: &otter_gc::GcHeap,
    ) -> crate::constructor_layout::ConstructorLayout {
        heap.read_payload(self.handle, |body| body.constructor_layouts)
    }
    pub(crate) fn set_constructor_layouts(
        self,
        heap: &mut otter_gc::GcHeap,
        layouts: crate::constructor_layout::ConstructorLayout,
    ) {
        heap.store_field(self.handle, layouts, |body| &mut body.constructor_layouts);
    }

    /// Construct a proxy over `target` with `handler`.
    ///
    /// # Errors
    ///
    /// Surfaces [`otter_gc::OutOfMemory`] from the underlying
    /// `alloc_proxy` call.
    pub fn new(
        heap: &mut otter_gc::GcHeap,
        target: Value,
        handler: Value,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self {
            handle: alloc_proxy(heap, target, handler)?,
        })
    }

    /// Wrap an existing GC handle (e.g. after a downcast from
    /// [`crate::Value`]).
    #[must_use]
    pub fn from_handle(handle: ProxyHandle) -> Self {
        Self { handle }
    }

    /// Raw GC handle.
    #[must_use]
    pub fn handle(self) -> ProxyHandle {
        self.handle
    }

    /// Target value.
    #[must_use]
    pub fn target(self, heap: &otter_gc::GcHeap) -> Value {
        heap.read_payload(self.handle, |body| body.target)
    }

    /// Handler object.
    #[must_use]
    pub fn handler(self, heap: &otter_gc::GcHeap) -> Value {
        heap.read_payload(self.handle, |body| body.handler)
    }

    /// `true` once revoked.
    #[must_use]
    pub fn is_revoked(self, heap: &otter_gc::GcHeap) -> bool {
        heap.read_payload(self.handle, |body| body.revoked)
    }

    /// `true` when [[Call]] was installed at creation (§10.5.15
    /// step 7) — survives revocation.
    #[must_use]
    pub fn is_callable(self, heap: &otter_gc::GcHeap) -> bool {
        heap.read_payload(self.handle, |body| body.callable)
    }

    /// Revoke the proxy. Idempotent; subsequent calls are no-ops.
    /// Spec §28.2.2.1 RevokeProxy step 4 clears target/handler to
    /// `null` so trap dispatch can detect revocation without an
    /// extra heap read.
    pub fn revoke(self, heap: &mut otter_gc::GcHeap) {
        heap.edit_current(self.handle, (), |body, ()| {
            body.revoked = true;
            body.target = Value::null();
            body.handler = Value::null();
        });
    }

    /// Identity comparison via the underlying handle offset.
    #[must_use]
    pub fn ptr_eq(self, other: Self) -> bool {
        self.handle.offset() == other.handle.offset()
    }

    /// Stable identity address for cycle / identity sets.
    #[must_use]
    pub fn identity_addr(self) -> *const () {
        self.handle.offset() as usize as *const ()
    }
}

impl PartialEq for JsProxy {
    fn eq(&self, other: &Self) -> bool {
        self.ptr_eq(*other)
    }
}

impl Eq for JsProxy {}

impl std::hash::Hash for JsProxy {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.handle.offset().hash(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_gc::raw::LocalTransfer as _;

    #[test]
    fn private_slots_keep_identity_and_values_through_relocation_and_revocation() {
        let mut heap = crate::object::fixture_heap();
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let proxy = scope.local(
            alloc_proxy(&mut heap, Value::null(), Value::null()).unwrap(),
            &heap,
        );
        let first = scope.local(
            crate::symbol::alloc_private_name_symbol(&mut heap, None).unwrap(),
            &heap,
        );
        let second = scope.local(
            crate::symbol::alloc_private_name_symbol(&mut heap, None).unwrap(),
            &heap,
        );
        let receiver = |heap: &otter_gc::GcHeap| JsProxy::from_handle(proxy.for_store(heap));
        let value = crate::object::alloc_fixture_object_with_roots(&mut heap, &mut |_| {}).unwrap();
        let key = first.for_store(&heap);
        assert!(
            receiver(&heap)
                .define_private(&mut heap, key, Value::object(value), false)
                .unwrap()
        );
        heap.set_gc_stress(1, false);
        let key = second.for_store(&heap);
        assert!(
            receiver(&heap)
                .define_private(&mut heap, key, Value::number_i32(2), false)
                .unwrap()
        );
        receiver(&heap).revoke(&mut heap);
        heap.collect_full(&mut |_| {}).unwrap();
        let key = first.for_store(&heap);
        let receiver = receiver(&heap);
        assert!(
            !receiver
                .define_private(&mut heap, key, Value::undefined(), false)
                .unwrap()
        );
        let saved = receiver
            .private_value(&heap, key)
            .unwrap()
            .as_object()
            .unwrap();
        assert_eq!(
            heap.debug_header_tag(saved),
            Some(crate::object::OBJECT_BODY_TYPE_TAG)
        );
        assert!(
            receiver
                .define_private(&mut heap, key, Value::number_i32(1), true)
                .unwrap()
        );
        assert_eq!(
            receiver.private_value(&heap, key),
            Some(Value::number_i32(1))
        );
        assert_eq!(
            receiver.private_value(&heap, second.for_store(&heap)),
            Some(Value::number_i32(2))
        );
    }
}
