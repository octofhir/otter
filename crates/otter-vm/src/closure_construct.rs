//! Out-of-line closure state: the own-property bag, the function's
//! `prototype` slot, constructor-owned layout families, and a
//! `[[Prototype]]` override.
//!
//! # Contents
//! - [`ClosureRareBody`] — GC body a closure points at once it needs any of
//!   this state.
//! - [`Interpreter::ensure_closure_rare`] installs a record on a rooted owner.
//! - [`Interpreter::create_function_bag`] builds missing parent bags first.
//!
//! # Invariants
//! - A pending chain contains scoped locals, not borrowed stack slots.
//!   Re-read each owner after allocation before attaching its new bag.
//! - A plain closure has no rare record; a closure gets one the first time it
//!   receives an own property or a prototype override, and keeps it.
//! - `own_props` is the sole traced property-bag handle; zero means absent.
//!   It owns an ordinary internal property table, never a JS exotic receiver.
//!   Dictionary migration may retain an empty metadata sidecar; that does not
//!   invalidate a matching shape with no overridden slot attributes.
//! - `prototype` holds the function's `prototype` property: the hole until
//!   the default object is allocated, then its value. It never lives in the
//!   bag, so assigning `F.prototype` gives the closure no own-property bag.
//!   The property is non-enumerable and non-configurable;
//!   `prototype_writable` is its only attribute that can change (true →
//!   false). Storing a different value detaches every constructor family and
//!   clears `constructor_layouts`.
//! - `prototype_ordinary` is set exactly while `prototype` holds an ordinary
//!   object: generated `instanceof` reads it in place of the slot's type.
//! - `instanceof_cached` is set by generated `instanceof` when a site's cell
//!   caches the closure and never cleared: a later change to its `prototype`,
//!   own properties or `[[Prototype]]` empties every such cell first.
//! - `proto_override` is meaningful only while the owning closure's
//!   [`crate::closure::CLOSURE_LOOKUP_PROTO_OVERRIDE`] bit is set; it is traced
//!   either way.
//! - Generated construct code reads the record through the closure's rare
//!   handle; a null handle is a guard miss.
//!
//! # See also
//! - `crate::constructor_layout` — seven terminal construction samples.
//! - `closure` — the closure body and its rare handle.

#![forbid(unsafe_code)]

use crate::{
    ActivationStack, Interpreter, JsObject, Local, Value, VmError, closure::JsClosure,
    handles::HandleScope, object,
};
use otter_gc::BodyTracer;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`ClosureRareBody`].
pub const CLOSURE_RARE_BODY_TYPE_TAG: u8 = 0x30;

/// Handle to a closure's out-of-line record.
pub type ClosureRareHandle = otter_gc::Gc<ClosureRareBody>;

/// Out-of-line closure state. `#[repr(C)]`: generated construct and
/// `instanceof` code reads the bag and the `prototype` slot; construct code reads the layout head
/// at fixed offsets.
#[repr(C)]
#[derive(Debug)]
pub struct ClosureRareBody {
    pub(crate) own_props: JsObject,
    pub(crate) prototype_writable: bool,
    pub(crate) prototype_ordinary: bool,
    pub(crate) instanceof_cached: bool,
    pub(crate) constructor_layouts: crate::constructor_layout::ConstructorLayout,
    pub(crate) prototype: Value,
    pub(crate) proto_override: Value,
}

/// Byte offset of the own-property bag handle in the payload.
pub const CLOSURE_RARE_OWN_PROPS_OFFSET: usize = std::mem::offset_of!(ClosureRareBody, own_props);
/// Byte offset of the flag that the `prototype` slot holds an ordinary object.
pub const CLOSURE_RARE_PROTOTYPE_ORDINARY_OFFSET: usize =
    std::mem::offset_of!(ClosureRareBody, prototype_ordinary);
/// Byte offset of the flag that a generated `instanceof` cell cached the closure.
pub const CLOSURE_RARE_INSTANCEOF_CACHED_OFFSET: usize =
    std::mem::offset_of!(ClosureRareBody, instanceof_cached);
/// Byte offset of the `prototype` slot (hole until allocated) in the payload.
pub const CLOSURE_RARE_PROTOTYPE_OFFSET: usize = std::mem::offset_of!(ClosureRareBody, prototype);
/// Byte offset of the traced constructor family head.
pub(crate) const CLOSURE_RARE_CONSTRUCTOR_LAYOUTS_OFFSET: usize =
    std::mem::offset_of!(ClosureRareBody, constructor_layouts);

impl Default for ClosureRareBody {
    fn default() -> Self {
        Self {
            own_props: JsObject::null(),
            prototype_writable: true,
            prototype_ordinary: false,
            instanceof_cached: false,
            constructor_layouts: crate::constructor_layout::ConstructorLayout::null(),
            prototype: Value::hole(),
            proto_override: Value::undefined(),
        }
    }
}

impl otter_gc::SafeTraceable for ClosureRareBody {
    otter_gc::image_scalars!(
        own_props,
        prototype_writable,
        prototype_ordinary,
        instanceof_cached,
        constructor_layouts,
        prototype,
        proto_override; |_body, tail| { assert!(tail.is_empty()); }
    );
    const TYPE_TAG: u8 = CLOSURE_RARE_BODY_TYPE_TAG;

    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        use crate::pelt::PeltField as _;
        self.own_props.pelt_trace(visitor);
        self.constructor_layouts.pelt_trace(visitor);
        self.prototype.pelt_trace(visitor);
        self.proto_override.pelt_trace(visitor);
    }
}

impl ClosureRareBody {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.prototype, visitor);
        crate::code_liveness::visit_value(&self.proto_override, visitor);
    }
}

impl Interpreter {
    fn closure_owner(&self, owner: Local<'_>) -> Result<JsClosure, VmError> {
        self.escape_scoped(owner)
            .as_closure(&self.gc_heap)
            .ok_or(VmError::TypeMismatch)
    }

    /// The caller has published its stack. Return the relocated owner, even
    /// on the first write, when installing the record may collect.
    pub(crate) fn ensure_closure_rare(&mut self, owner: Local<'_>) -> Result<JsClosure, VmError> {
        let closure = self.closure_owner(owner)?;
        if closure.rare(&self.gc_heap).is_some() {
            return Ok(closure);
        }
        let rare = self.gc_heap.alloc(ClosureRareBody::default())?;
        let closure = self.closure_owner(owner)?;
        closure.install_rare(&mut self.gc_heap, rare);
        Ok(closure)
    }

    /// The caller has already established that this owner has no bag.
    /// Only ancestors can have storage to reuse during construction.
    pub(crate) fn create_function_bag<'s>(
        &mut self,
        stack: &ActivationStack,
        scope: &'s HandleScope,
        owner: Local<'s>,
        function_id: u32,
    ) -> Result<JsObject, VmError> {
        self.with_allocation_roots(stack, |vm| {
            if vm.escape_scoped(owner).is_closure() {
                return vm.create_closure_bag(scope, owner);
            }
            let bag = vm.alloc_bare_object()?;
            vm.cached_roots_mut()
                .function_user_props
                .insert(function_id, crate::gc_trace::RootCell::new(bag));
            Ok(bag)
        })
    }

    /// Build a missing chain from the oldest parent down. One arena range
    /// keeps the owners alive without rebuilding a root list at each depth.
    fn create_closure_bag<'s>(
        &mut self,
        scope: &'s HandleScope,
        mut owner: Local<'s>,
    ) -> Result<JsObject, VmError> {
        let mut pending = smallvec::SmallVec::<[_; 4]>::new();
        let mut prototype = loop {
            if pending.len() >= object::PROTO_CHAIN_HARD_CAP {
                return Err(VmError::TypeError);
            }
            self.ensure_closure_rare(owner)?;
            pending.push(owner);
            let parent = self.get_prototype_for_op(&self.escape_scoped(owner))?;
            let Some(closure) = parent.as_closure(&self.gc_heap) else {
                break self.function_lookup_parent(parent);
            };
            if let Some(bag) = closure.own_props(&self.gc_heap) {
                break Value::object(bag);
            }
            owner = self.scoped_value(scope, parent);
        };
        for owner in pending.into_iter().rev() {
            let bag = self.alloc_object_with_prototype(prototype)?;
            let closure = self.closure_owner(owner)?;
            self.retire_instanceof_proofs_for(closure);
            closure.set_own_props(&mut self.gc_heap, bag);
            prototype = Value::object(bag);
        }
        prototype.as_object().ok_or(VmError::TypeMismatch)
    }

    /// Prepare the lookup chain before publishing the override. Allocation
    /// failure must not report a successful change or leave a stale owner.
    pub(crate) fn set_function_prototype_override(
        &mut self,
        value: Value,
        proto: Value,
    ) -> Result<(), VmError> {
        if let Some(function_id) = value.as_function() {
            self.cached_roots_mut()
                .function_prototype_overrides
                .insert(function_id, crate::gc_trace::RootCell::new(proto));
            return Ok(());
        }
        self.with_handle_scope(|vm, scope| {
            let owner = vm.scoped_value(scope, value);
            let parent = vm.scoped_value(scope, proto);
            vm.ensure_closure_rare(owner)?;
            let prototype = vm.escape_scoped(parent);
            let lookup = if let Some(closure) = prototype.as_closure(&vm.gc_heap) {
                Value::object(match closure.own_props(&vm.gc_heap) {
                    Some(bag) => bag,
                    None => vm.create_closure_bag(scope, parent)?,
                })
            } else {
                vm.function_lookup_parent(prototype)
            };
            let existing = vm.closure_owner(owner)?.own_props(&vm.gc_heap);
            let bag = if let Some(mut bag) = existing {
                if !object::set_prototype_value(&mut bag, &mut vm.gc_heap, Some(lookup))? {
                    return Err(VmError::TypeError);
                }
                bag
            } else {
                vm.alloc_object_with_prototype(lookup)?
            };
            let closure = vm.closure_owner(owner)?;
            vm.retire_instanceof_proofs_for(closure);
            if existing.is_none() {
                closure.set_own_props(&mut vm.gc_heap, bag);
            }
            let proto = vm.escape_scoped(parent);
            closure.set_proto_override(&mut vm.gc_heap, proto);
            Ok(())
        })
    }
}
