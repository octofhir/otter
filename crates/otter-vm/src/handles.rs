//! Scope-based GC handle rooting.
//!
//! Native Rust code building JS values holds raw [`Value`] cage offsets. The
//! young generation is a moving Cheney semispace, so any allocation can
//! relocate any young object and turn a copy held in a Rust local into a
//! dangling offset. The collector updates one rooted store, the [`HandleArena`],
//! rather than relying on callers to pass lists of temporary roots.
//!
//! A [`Local`] handle carries an owner and index into that store, never a cached
//! payload, so every read resolves through the current slot and can never be
//! stale. Contributor-facing handles are minted by [`crate::NativeScope`]
//! inside [`crate::NativeCtx::scope`]. The internal scope frame owns the arena
//! range it opened and truncates back to it on return or panic, so a `Local`
//! cannot outlive the scope that created it (the `'s` lifetime pins it) and can
//! never dangle.
//!
//! # Contents
//!
//! - [`HandleArena`] — contiguous, collector-traced handle storage; one per
//!   [`Interpreter`].
//! - [`HandleScope`] — a scope token owning an arena range `[base, len)`.
//! - [`Local`] — a `Copy` index handle whose lifetime pins it to its scope.
//! - [`PendingValues`] — identifies one heap-owned temporary root table.
//! - [`ObjectLayout`] — stable token for a complete ordered property shape.
//!
//! # Invariants
//!
//! - The heap retains the scoped buffer for the lifetime of the interpreter.
//!   Reads and writes borrow the buffer only until the next safepoint.
//!   Marking reads plain values and relocation gets an exclusive slice.
//! - The arena is a strict stack: [`HandleScope`] truncation may only drop the
//!   range the scope opened, never slots an outer scope owns. Nesting is free —
//!   an inner scope's `base` is the current arena length, and its truncate
//!   leaves every outer slot in place.
//! - A `Local` never caches a payload. The arena checks its owner. Reads go
//!   through [`HandleArena::get`], which the collector keeps live.
//! - Descriptor preparation roots its actual receiver, key and pending values.
//!   When the interpreter's runtime-root source is not
//!   registered, a scope installs that exact source for its lifetime (see
//!   [`Interpreter::with_runtime_roots`]) — an unrelated native-call
//!   provider is not accepted as a substitute. The arena is then traced by any
//!   collection the box drives, while the dispatch hot path pays nothing
//!   because its matching source is already present.
//! - Ordinary and null-prototype layouts share one strong root-keyed cache;
//!   a returned token survives turns and GC even before its first instance.
//!   Fixed RegExp layouts use that cache's typed slots, independent of realms.
//! - Bulk layout construction allocates the final shape's immutable inline
//!   capacity and publishes all its initial slots in the same allocation.
//!
//! # See also
//!
//! - [`crate::gc_trace::HeapRoots`] retains the arena publication.
//! - [`crate::allocation_ops`] — direct-provider host allocation helpers.

#![forbid(unsafe_code)]

use std::marker::PhantomData;

use crate::{Interpreter, JsString, Value, VmError};

/// The hidden class for a fixed list of own data properties, in order.
///
/// Held as a shape id rather than a handle so it stays valid across
/// collections: the isolate's root-keyed layout cache strongly retains the final
/// shape, and an id resolves to the current handle each time it is used. Build one with
/// [`crate::NativeScope::object_layout`] and keep it for as long as objects of
/// that logical layout keep coming. Physical representation preferences are
/// resolved at each birth, so an old owned layout remains valid after widening.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectLayout {
    owner: HandleOwner,
    shape: crate::object::ShapeId,
    len: u32,
}

impl ObjectLayout {
    pub(crate) fn belongs_to(self, arena: &HandleArena) -> bool {
        self.owner == arena.owner
    }

    /// How many properties an object of this layout has.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    /// Stable logical layout id; each birth selects its current physical representation.
    #[must_use]
    pub(crate) const fn shape_id(&self) -> crate::object::ShapeId {
        self.shape
    }

    /// Whether the layout has no properties at all.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

use otter_gc::RootStorage;

/// One identity per interpreter, including restores. Keeping the owner and
/// index at 32 bits apiece makes a local fit in a machine word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HandleOwner(u32);

impl Default for HandleOwner {
    fn default() -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(1);
        Self(
            NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                .expect("handle owner identity exhausted"),
        )
    }
}

#[derive(Debug, Clone, Copy)]
struct LocalIndex {
    owner: HandleOwner,
    slot: u32,
}

#[derive(Debug, Default)]
struct LocalSlots(Vec<Value>);

impl RootStorage for LocalSlots {
    fn mark(&self, visit: &mut dyn FnMut(otter_gc::GcEdge)) {
        for value in &self.0 {
            value.mark(visit);
        }
    }

    fn relocate(&mut self, pass: &mut otter_gc::RootRelocator<'_>) {
        for value in &mut self.0 {
            value.relocate(pass);
        }
    }
}

/// Contiguous scope storage shared with the heap through one publication.
#[derive(Debug)]
pub struct HandleArena {
    owner: HandleOwner,
    depth: usize,
    slots: otter_gc::RootBuffer<LocalSlots>,
}

impl HandleArena {
    pub(crate) fn install(heap: &mut otter_gc::GcHeap) -> Self {
        let slots = otter_gc::RootBuffer::default();
        let roots = heap.isolate_roots_mut::<crate::gc_trace::HeapRoots>();
        assert!(roots.locals.is_none(), "duplicate local handle arena");
        roots.locals = Some(slots.publication());
        Self {
            owner: HandleOwner::default(),
            depth: 0,
            slots,
        }
    }

    /// Number of live handle slots. Used as the truncation base when a new
    /// scope opens.
    pub(crate) fn len(&self) -> usize {
        self.slots.read(|slots| slots.0.len())
    }

    /// Park `v` and return its stable slot index for the lifetime of the
    /// owning scope.
    fn push(&mut self, v: Value) -> LocalIndex {
        let idx = self.slots.update(|slots| {
            let idx = u32::try_from(slots.0.len()).expect("scope slot capacity exceeded");
            slots.0.push(v);
            idx
        });
        LocalIndex {
            owner: self.owner,
            slot: idx,
        }
    }

    /// Mint a local only in the active range. An outer scope may still
    /// read its slots, but appending through it would issue a long-lived
    /// handle into storage that the child is about to truncate.
    pub(crate) fn park<'s>(&mut self, scope: &'s HandleScope, value: Value) -> Local<'s> {
        assert_eq!(scope.owner, self.owner, "foreign handle scope");
        assert_eq!(scope.depth, self.depth, "inactive handle scope");
        Local {
            idx: self.push(value),
            _scope: PhantomData,
        }
    }

    pub(crate) fn owns(&self, value: Local<'_>) -> bool {
        value.idx.owner == self.owner
    }

    /// Resolve a scoped local while the collector borrows the heap separately.
    pub(crate) fn resolve(&self, local: Local<'_>) -> Value {
        self.get(local.idx)
    }

    /// Read the (possibly relocated) value parked at `idx`.
    fn get(&self, idx: LocalIndex) -> Value {
        assert_eq!(
            self.owner, idx.owner,
            "local belongs to a different interpreter"
        );
        self.slots.read(|slots| slots.0[idx.slot as usize])
    }

    /// Overwrite the value parked at `idx`.
    ///
    /// Internal spec algorithms use this to advance a fixed rooted cursor
    /// along a prototype chain without opening one handle scope per hop.
    /// The slot remains collector-visible throughout the enclosing scope.
    fn set(&mut self, idx: LocalIndex, v: Value) {
        assert_eq!(
            self.owner, idx.owner,
            "local belongs to a different interpreter"
        );
        self.slots.update(|slots| slots.0[idx.slot as usize] = v);
    }

    /// Drop every slot at or above `base`, restoring the arena to the state a
    /// scope found on entry.
    fn truncate(&mut self, base: usize) {
        self.slots.update(|slots| slots.0.truncate(base));
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        self.slots.read(|slots| {
            for value in &slots.0 {
                crate::code_liveness::visit_value(value, visitor);
            }
        });
    }
}

impl crate::gc_trace::HeapRoots {
    pub(crate) fn begin_pending(&mut self) -> PendingValues {
        let table = otter_gc::root_arena::RootArena::default();
        let key = PendingValues {
            depth: self.pending.len(),
            owner: table.id(),
        };
        self.pending.push(table);
        key
    }

    pub(crate) fn end_pending(&mut self, key: &PendingValues) {
        assert_eq!(self.pending.last().map(|table| table.id()), Some(key.owner));
        self.pending.pop();
    }

    pub(crate) fn pending_table(
        &mut self,
        key: &PendingValues,
    ) -> Option<&mut otter_gc::root_arena::RootArena<Value>> {
        self.pending
            .get_mut(key.depth)
            .filter(|table| table.id() == key.owner)
    }
}

/// Borrowed operation key supplied by [`crate::NativeScope::with_pending_values`].
/// The heap owns the table. Nested operations have separate identities
/// and can still use an enclosing operation's key.
#[derive(Debug)]
pub struct PendingValues {
    depth: usize,
    owner: otter_gc::root_arena::RootArenaId,
}

/// Opaque generational slot. A later operation cannot reuse its identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingValue(pub(crate) otter_gc::root_arena::RootKey);

/// Internal scope token. Created by the handle-scope frame behind
/// [`crate::NativeCtx::scope`]; owns the arena range `[base, len)`, which is
/// truncated when the scope exits.
///
/// Kept private-constructible so user code cannot forge one and hand a
/// [`Local`] a range it does not own.
pub(crate) struct HandleScope {
    base: usize,
    owner: HandleOwner,
    depth: usize,
}

/// Run a scope over an already rooted owner. A native context always has
/// a runtime turn. An interpreter outside dispatch publishes itself first.
#[inline]
pub(crate) fn with_handle_range<T, R>(
    owner: &mut T,
    arena: fn(&mut T) -> &mut HandleArena,
    body: impl FnOnce(&mut T, &HandleScope) -> R,
) -> R {
    struct Range<'a, T> {
        owner: &'a mut T,
        arena: fn(&mut T) -> &mut HandleArena,
        token: HandleScope,
    }
    impl<T> Drop for Range<'_, T> {
        fn drop(&mut self) {
            let arena = (self.arena)(self.owner);
            arena.truncate(self.token.base);
            arena.depth = self.token.depth - 1;
        }
    }
    let storage = arena(owner);
    storage.depth = storage
        .depth
        .checked_add(1)
        .expect("handle nesting exhausted");
    let token = HandleScope {
        base: storage.len(),
        owner: storage.owner,
        depth: storage.depth,
    };
    let range = Range {
        owner,
        arena,
        token,
    };
    body(range.owner, &range.token)
}

/// A rooted, always-current handle into the [`HandleArena`].
///
/// `Copy` and cheap: it carries only the arena index, never a payload. The `'s`
/// lifetime pins it inside the [`HandleScope`] that created it, so it cannot
/// escape the `with_handle_scope` closure and can never dangle.
///
/// The lifetime makes escape a compile error. A `Local` cannot be returned out
/// of the scope closure — the closure result type cannot name the scope's
/// higher-ranked lifetime:
///
/// ```compile_fail
/// use otter_vm::{Interpreter, NativeCallInfo, NativeCtx};
///
/// let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
/// let escaped = NativeCtx::with_host_context(
///     &mut interp,
///     NativeCallInfo::default_call(),
///     None,
///     |ctx| ctx.scope(|mut scope| scope.object().unwrap()),
/// );
/// // Returning the handle from the closure fails to compile: `scope`'s result
/// // type is fixed and cannot capture the scope's lifetime.
/// let _ = escaped;
/// ```
///
/// Nor can it be stashed into a binding that outlives the scope:
///
/// ```compile_fail
/// use otter_vm::{Interpreter, NativeCallInfo, NativeCtx};
///
/// let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
/// let mut leaked = None;
/// NativeCtx::with_host_context(
///     &mut interp,
///     NativeCallInfo::default_call(),
///     None,
///     |ctx| {
///         ctx.scope(|mut scope| {
///             // Storing the handle into a binding declared outside the scope would let
///             // it outlive the arena range it indexes — the borrow checker rejects it.
///             leaked = Some(scope.object().unwrap());
///         });
///     },
/// );
/// let _ = leaked;
/// ```
#[derive(Debug, Clone, Copy)]
pub struct Local<'s> {
    idx: LocalIndex,
    _scope: PhantomData<&'s HandleScope>,
}

impl Local<'_> {
    /// The arena slot index this handle resolves through.
    fn index(self) -> LocalIndex {
        self.idx
    }
}

/// Scope entry point and scoped allocation/access built on the arena.
///
/// These are the surface VM-internal callers use to build JS values without
/// passing temporary roots by hand. They are the private backend for
/// [`crate::NativeScope`]'s `Local`-based builders and interpreter-internal
/// adoption.
impl Interpreter {
    /// Open a handle scope, run `f`, then truncate the arena back to the length
    /// it had on entry.
    ///
    /// Backend handles minted inside `f` borrow the `&HandleScope` token, not
    /// the interpreter, so allocating calls interleave freely with live
    /// handles. The `'s` lifetime pins every [`Local`] to the closure, so none
    /// can escape. An RAII frame restores both the arena and temporary
    /// runtime-root registration on ordinary return, early `?`, or panic.
    ///
    /// Interpreter-internal reflection paths (e.g.
    /// `Object.getOwnPropertyDescriptors`) drive this variant directly; the
    /// native-context [`crate::NativeCtx::scope`] wrapper is the surface feature
    /// authors use.
    pub(crate) fn with_handle_scope<R>(
        &mut self,
        f: impl FnOnce(&mut Interpreter, &HandleScope) -> R,
    ) -> R {
        // An active turn already publishes this interpreter. Detached host
        // construction still needs the scoped runtime registration.
        if self.runtime_turn_depth != 0 {
            debug_assert!(self.gc_heap.has_extra_root_source(self));
            return with_handle_range(self, |vm| &mut vm.handle_arena, f);
        }
        self.with_runtime_roots(|vm| with_handle_range(vm, |vm| &mut vm.handle_arena, f))
    }

    /// Resolve and strongly retain the complete layout for ordered string keys.
    pub(crate) fn object_layout(&mut self, keys: &[&str]) -> Result<ObjectLayout, VmError> {
        let tag = self.host_atom("[[HostObjectLayout]]");
        let atoms: smallvec::SmallVec<[crate::HostAtom; 8]> =
            keys.iter().map(|key| self.host_atom(key)).collect();
        let refs: smallvec::SmallVec<[&crate::HostAtom; 8]> = atoms.iter().collect();
        self.object_layout_for_atoms(&tag, &refs)
    }

    /// Intern a host property name in this interpreter's stable host table.
    #[must_use]
    pub(crate) fn host_atom(&self, name: &str) -> crate::HostAtom {
        self.host_atoms.intern(name)
    }

    /// Resolve an ordinary record layout under the current Object prototype.
    pub(crate) fn object_layout_for_atoms(
        &mut self,
        tag: &crate::HostAtom,
        keys: &[&crate::HostAtom],
    ) -> Result<ObjectLayout, VmError> {
        self.record_layout_for_atoms(self.object_prototype_object_opt(), tag, keys)
    }

    /// Return the stable neutral token of a fixed null-prototype RegExp record.
    pub(crate) fn regexp_record_layout(
        &mut self,
        kind: crate::object_layout_cache::RegExpRecordLayout,
    ) -> Result<ObjectLayout, VmError> {
        if let Some(layout) = self.object_layout_cache.regexp(kind) {
            return Ok(layout);
        }
        self.with_runtime_roots(|vm| {
            let keys = kind.keys();
            let mut shape = vm.object_root(
                None,
                crate::object::inline_capacity_for(keys.len()),
                crate::object::ShapeState::ORDINARY,
            )?;
            for key in keys {
                shape = vm.layout_shape_child(shape, key)?;
            }
            // A match record's fields hold whatever each match produced, as a
            // fixed result layout's fields do: they track nothing.
            crate::object::field_type::generalize(shape);
            let layout = ObjectLayout {
                owner: vm.handle_arena.owner,
                shape: vm.shape_runtime.id_for_handle(&vm.gc_heap, shape),
                len: keys.len() as u32,
            };
            vm.object_layout_cache.insert_regexp(kind, layout);
            Ok(layout)
        })
    }

    fn record_layout_for_atoms(
        &mut self,
        prototype: Option<crate::object::JsObject>,
        tag: &crate::HostAtom,
        keys: &[&crate::HostAtom],
    ) -> Result<ObjectLayout, VmError> {
        self.with_runtime_roots(|vm| {
            let root = vm.object_root(
                prototype,
                crate::object::inline_capacity_for(keys.len()),
                crate::object::ShapeState::ORDINARY,
            )?;
            let root_id = vm.shape_runtime.id_for_handle(&vm.gc_heap, root);
            let signature = crate::object_layout_cache::Signature::new(root_id, tag, keys);
            if let Some(layout) = vm.object_layout_cache.get(&signature) {
                return Ok(layout);
            }
            let mut shape = root;
            for key in keys {
                shape = vm.layout_shape_child(shape, key.as_str())?;
            }
            let layout = ObjectLayout {
                owner: vm.handle_arena.owner,
                shape: vm.shape_runtime.id_for_handle(&vm.gc_heap, shape),
                len: keys.len() as u32,
            };
            vm.object_layout_cache.insert(signature, layout);
            Ok(layout)
        })
    }

    /// Return the array's current ordinary property bag, allocating it once.
    pub(crate) fn ensure_array_expando<'s>(
        &mut self,
        scope: &'s HandleScope,
        array: Local<'_>,
    ) -> Result<Local<'s>, VmError> {
        self.with_runtime_roots(|vm| {
            let arr = vm
                .handle_arena
                .get(array.index())
                .as_array()
                .ok_or(VmError::TypeMismatch)?;
            if let Some(bag) = crate::array::expando_object(arr, &vm.gc_heap) {
                return Ok(vm.scoped_value(scope, Value::object(bag)));
            }
            let layout = match vm.object_layout_cache.array_expando() {
                Some(layout) => layout,
                // The null-prototype root with room for a few named keys: the
                // bag exists to receive them.
                None => {
                    let root = vm.null_prototype_root();
                    let layout = ObjectLayout {
                        owner: vm.handle_arena.owner,
                        shape: vm.shape_runtime.id_for_handle(&vm.gc_heap, root),
                        len: 0,
                    };
                    vm.object_layout_cache.insert_array_expando(layout);
                    layout
                }
            };
            let bag = vm.scoped_object_of_layout(scope, layout)?;
            vm.attach_array_expando(scope, array, bag)?;
            Ok(bag)
        })
    }

    /// Publish one rooted null-prototype ordinary bag and its generational edge.
    pub(crate) fn attach_array_expando(
        &mut self,
        _scope: &HandleScope,
        array: Local<'_>,
        expando: Local<'_>,
    ) -> Result<(), VmError> {
        let arr = self
            .handle_arena
            .get(array.index())
            .as_array()
            .ok_or(VmError::TypeMismatch)?;
        let bag = self
            .handle_arena
            .get(expando.index())
            .as_object()
            .ok_or(VmError::TypeMismatch)?;
        if crate::array::expando_object(arr, &self.gc_heap).is_some()
            || crate::object::prototype_value(bag, &self.gc_heap).is_some()
            || crate::object::state(bag, &self.gc_heap).is_opaque()
            || crate::object::state(bag, &self.gc_heap).is_prototype()
        {
            return Err(VmError::TypeMismatch);
        }
        self.gc_heap.with_payload(arr, |body| body.expando = bag);
        self.gc_heap.record_write(arr, &bag);
        Ok(())
    }

    /// One transition of [`Self::object_layout`], cached where possible.
    fn layout_shape_child(
        &mut self,
        parent: crate::object::ShapeHandle,
        key: &str,
    ) -> Result<crate::object::ShapeHandle, VmError> {
        if let Some(child) = self.shape_runtime.child_if_cached(
            &self.gc_heap,
            parent,
            key,
            crate::object::PropertyFlags::data_default(),
            false,
        ) {
            return Ok(child);
        }
        // Both layout builders publish the runtime. The shape interner
        // roots its parent across key preparation and child allocation.
        let mut external_visit = |_: &mut otter_gc::BodyTracer<'_>| {};
        self.shape_runtime
            .child_with_roots(
                &mut self.gc_heap,
                parent,
                key,
                crate::object::PropertyFlags::data_default(),
                false,
                &mut external_visit,
            )
            .map_err(VmError::from)
    }

    /// Build an object that already has `layout`'s properties, every one of
    /// them `undefined`, ready for [`Self::scoped_set_slot`] to fill by index.
    ///
    /// The bulk counterpart of [`Self::scoped_set`]: for a surface that knows
    /// an object's key list before its values arrive — a parser reading a
    /// record of a repeating schema, a marshaller turning a Rust struct into
    /// JavaScript — this costs one hidden class and one slab for the whole
    /// object, where a `set` per property costs a presence lookup and a
    /// transition each.
    pub(crate) fn scoped_object_of_layout<'s>(
        &mut self,
        scope: &'s HandleScope,
        layout: ObjectLayout,
    ) -> Result<Local<'s>, VmError> {
        if !layout.belongs_to(&self.handle_arena) {
            return Err(VmError::TypeMismatch);
        }
        let mut slots =
            smallvec::SmallVec::<[Value; 8]>::from_elem(Value::undefined(), layout.len());
        let value = self.allocate_object_with_layout(
            layout,
            &mut slots,
            otter_gc::SitePlacement::Young(0),
        )?;
        Ok(self.scoped_value(scope, value))
    }

    /// Build an object whose layout slots contain `values` from its first
    /// observable moment.
    pub(crate) fn scoped_object_with_layout<'s>(
        &mut self,
        scope: &'s HandleScope,
        layout: ObjectLayout,
        values: &[Local<'_>],
    ) -> Result<Local<'s>, VmError> {
        if values.len() != layout.len() || !layout.belongs_to(&self.handle_arena) {
            return Err(VmError::TypeMismatch);
        }
        let mut stored = smallvec::SmallVec::<[Value; 8]>::with_capacity(values.len());
        for value in values {
            if !self.handle_arena.owns(*value) {
                return Err(VmError::TypeMismatch);
            }
            stored.push(self.handle_arena.get(value.index()));
        }
        let value = self.allocate_object_with_layout(
            layout,
            &mut stored,
            otter_gc::SitePlacement::Young(0),
        )?;
        Ok(self.scoped_value(scope, value))
    }

    /// Overwrite slot `index` of an object built by
    /// [`Self::scoped_object_of_layout`].
    ///
    /// The immutable layout proves the slot exists and which name answers to
    /// it. Any valid Value word can replace its current data word.
    pub(crate) fn scoped_set_slot(
        &mut self,
        _scope: &HandleScope,
        obj: Local<'_>,
        index: usize,
        value: Local<'_>,
    ) -> Result<(), VmError> {
        let mut object = self.scoped_object_handle(obj)?;
        if !self.handle_arena.owns(value)
            || !crate::object::native_data_slot(object, &self.gc_heap, index, true)
        {
            return Err(VmError::TypeMismatch);
        }
        let stored = self.handle_arena.get(value.index());
        crate::object::write_layout_slot(&mut object, &mut self.gc_heap, index, stored);
        Ok(())
    }

    /// Read slot `index` of an object built by
    /// [`Self::scoped_object_of_layout`].
    pub(crate) fn scoped_slot<'s>(
        &mut self,
        scope: &'s HandleScope,
        obj: Local<'_>,
        index: usize,
    ) -> Result<Local<'s>, VmError> {
        let object = self.scoped_object_handle(obj)?;
        if !crate::object::native_data_slot(object, &self.gc_heap, index, false) {
            return Err(VmError::TypeMismatch);
        }
        let value = crate::object::layout_slot(object, &self.gc_heap, index);
        Ok(self.scoped_value(scope, value))
    }

    /// The object a handle currently names.
    fn scoped_object_handle(&self, handle: Local<'_>) -> Result<crate::object::JsObject, VmError> {
        if !self.handle_arena.owns(handle) {
            return Err(VmError::TypeMismatch);
        }
        self.handle_arena
            .get(handle.index())
            .as_object()
            .ok_or(VmError::TypeMismatch)
    }

    /// Root an incoming raw `Value` in the current scope and hand back a
    /// [`Local`] handle to it.
    pub(crate) fn scoped_value<'s>(&mut self, scope: &'s HandleScope, value: Value) -> Local<'s> {
        self.handle_arena.park(scope, value)
    }

    /// Park a batch in a single contiguous range. The iterator carries only
    /// the scope lifetime and slot identities, so callbacks may grow the arena
    /// and move values between reads without invalidating the remaining keys.
    pub(crate) fn scoped_values<'s>(
        &mut self,
        scope: &'s HandleScope,
        values: &[Value],
    ) -> impl ExactSizeIterator<Item = Local<'s>> + Clone + use<'s> {
        let arena = &mut self.handle_arena;
        assert_eq!(scope.owner, arena.owner, "foreign handle scope");
        assert_eq!(scope.depth, arena.depth, "inactive handle scope");
        let start = arena.len();
        let end = start
            .checked_add(values.len())
            .and_then(|n| u32::try_from(n).ok())
            .expect("scope slot capacity exceeded");
        arena
            .slots
            .update(|slots| slots.0.extend_from_slice(values));
        let owner = arena.owner;
        (start as u32..end).map(move |slot| Local {
            idx: LocalIndex { owner, slot },
            _scope: PhantomData,
        })
    }

    /// Replace a value in an existing local slot.
    ///
    /// The handle identity and scope lifetime are unchanged; subsequent reads
    /// observe either this value or the collector-rewritten forwarding value.
    pub(crate) fn set_scoped(&mut self, handle: Local<'_>, value: Value) {
        self.handle_arena.set(handle.index(), value);
    }

    /// Allocate a string and park it in the current scope.
    ///
    /// `JsString::from_str` can relocate young objects; every prior handle in
    /// the arena is traced across that allocation, and the freshly built string
    /// is parked immediately, so nothing goes stale.
    pub(crate) fn scoped_string<'s>(
        &mut self,
        scope: &'s HandleScope,
        text: &str,
    ) -> Result<Local<'s>, VmError> {
        let string = JsString::from_str(text, &mut self.gc_heap)?;
        Ok(self.scoped_value(scope, Value::string(string)))
    }

    /// Allocate exact UTF-16 code units and immediately root the string.
    /// Prior scoped values remain traced if allocation collects.
    pub(crate) fn scoped_utf16_string<'s>(
        &mut self,
        scope: &'s HandleScope,
        units: &[u16],
    ) -> Result<Local<'s>, VmError> {
        let string = JsString::from_utf16_units(units, &mut self.gc_heap)?;
        Ok(self.scoped_value(scope, Value::string(string)))
    }

    /// Allocate the string a property-key spelling stands for (see
    /// [`crate::wtf16_escape`]) and root it in `scope`.
    pub(crate) fn scoped_key_string<'s>(
        &mut self,
        scope: &'s HandleScope,
        spelling: &str,
    ) -> Result<Local<'s>, VmError> {
        let string = JsString::from_key_spelling(spelling, &mut self.gc_heap)?;
        Ok(self.scoped_value(scope, Value::string(string)))
    }

    /// Build a rooted substring view over a rooted JavaScript string.
    pub(crate) fn scoped_string_slice<'s>(
        &mut self,
        scope: &'s HandleScope,
        source: Local<'_>,
        start: u32,
        length: u32,
    ) -> Result<Local<'s>, VmError> {
        let source = self
            .handle_arena
            .get(source.index())
            .as_string(&self.gc_heap)
            .ok_or(VmError::TypeMismatch)?;
        self.with_runtime_roots(|vm| {
            let string = source.slice(start, length, &mut vm.gc_heap)?;
            Ok(vm.scoped_value(scope, Value::string(string)))
        })
    }

    /// Allocate the final array before its strings so each completed key
    /// stays reachable through a single handle during later allocations.
    pub(crate) fn scoped_key_strings(&mut self, keys: &[String]) -> Result<Value, VmError> {
        // The answer array is built first and each name is written straight
        // into it. Parking the whole set of names as handles instead makes
        // the work quadratic: every allocation drives collections that
        // re-trace the arena, which by then holds one live handle per name.
        let array = {
            let mut values: smallvec::SmallVec<[Value; 8]> =
                smallvec::smallvec![Value::undefined(); keys.len()];
            self.alloc_array_from_pending(&mut values)?
        };
        self.with_handle_scope(|interp, scope| {
            let parked = interp.scoped_value(scope, Value::array(array));
            for (index, key) in keys.iter().enumerate() {
                let string = JsString::from_key_spelling(key, &mut interp.gc_heap)?;
                // The allocation above may have moved the array; the parked
                // handle reads back the live one. The slot already exists,
                // so the write cannot allocate and the fresh string needs no
                // root of its own.
                let array = interp
                    .escape_scoped(parked)
                    .as_array()
                    .ok_or(VmError::InvalidOperand)?;
                crate::array::define_index_value(
                    array,
                    &mut interp.gc_heap,
                    index,
                    Value::string(string),
                )?;
            }
            Ok(interp.escape_scoped(parked))
        })
    }

    /// Build an array holding one single-code-unit string per unit, in
    /// order, with the same allocate-then-fill discipline as
    /// [`Self::scoped_key_strings`]. Lone surrogates stay exact.
    pub(crate) fn scoped_code_unit_strings(&mut self, units: &[u16]) -> Result<Value, VmError> {
        let array = {
            let mut values: smallvec::SmallVec<[Value; 8]> =
                smallvec::smallvec![Value::undefined(); units.len()];
            self.alloc_array_from_pending(&mut values)?
        };
        self.with_handle_scope(|interp, scope| {
            let parked = interp.scoped_value(scope, Value::array(array));
            for (index, unit) in units.iter().enumerate() {
                let string = JsString::from_utf16_units(&[*unit], &mut interp.gc_heap)?;
                let array = interp
                    .escape_scoped(parked)
                    .as_array()
                    .ok_or(VmError::InvalidOperand)?;
                crate::array::define_index_value(
                    array,
                    &mut interp.gc_heap,
                    index,
                    Value::string(string),
                )?;
            }
            Ok(interp.escape_scoped(parked))
        })
    }

    /// Allocate an ordinary object with `%Object.prototype%` installed (the
    /// prototype an object-literal `{}` resolves to) and park it in the current
    /// scope. The allocation snapshots the runtime roots (including the arena),
    /// so prior handles survive any collection it drives.
    pub(crate) fn scoped_object<'s>(
        &mut self,
        scope: &'s HandleScope,
    ) -> Result<Local<'s>, VmError> {
        let object = match self.object_prototype_object_opt() {
            Some(proto) => self.alloc_object_with_prototype(Value::object(proto))?,
            None => self.alloc_bare_object()?,
        };
        Ok(self.scoped_value(scope, Value::object(object)))
    }

    /// Allocate a bare (null-prototype) object and park it in the current
    /// scope. Same rooting contract as [`Self::scoped_object`], without the
    /// prototype install.
    pub(crate) fn scoped_object_bare<'s>(
        &mut self,
        scope: &'s HandleScope,
    ) -> Result<Local<'s>, VmError> {
        let object = self.alloc_bare_object()?;
        Ok(self.scoped_value(scope, Value::object(object)))
    }

    /// Allocate an array whose `length` is `len` (elements start as holes) and
    /// park it in the current scope. The scope's direct runtime-root provider
    /// keeps prior handles live across shell and prototype allocation.
    pub(crate) fn scoped_array<'s>(
        &mut self,
        scope: &'s HandleScope,
        len: usize,
    ) -> Result<Local<'s>, VmError> {
        let len = u32::try_from(len).map_err(|_| self.err_range("Invalid array length".into()))?;
        self.with_runtime_roots(|vm| {
            let mut external_visit = |_visitor: &mut otter_gc::BodyTracer<'_>| {};
            let array =
                crate::array::alloc_array_with_roots(&mut vm.gc_heap, len, &mut external_visit)
                    .map_err(VmError::from)?;
            let array = vm.register_array_prototype_override(array)?;
            Ok(vm.scoped_value(scope, Value::array(array)))
        })
    }

    /// Allocate an array holding `elements` at their indices — length, dense
    /// storage and contents in one allocation sequence — and park it in the
    /// current scope.
    pub(crate) fn scoped_array_from<'s>(
        &mut self,
        scope: &'s HandleScope,
        elements: &[Local<'_>],
    ) -> Result<Local<'s>, VmError> {
        let mut values: smallvec::SmallVec<[Value; 16]> = elements
            .iter()
            .map(|element| self.handle_arena.get(element.index()))
            .collect();
        let array = self.alloc_array_from_pending(&mut values)?;
        Ok(self.scoped_value(scope, Value::array(array)))
    }

    /// Allocate a Set collection and park it in the current scope.
    pub(crate) fn scoped_collection_set<'s>(
        &mut self,
        scope: &'s HandleScope,
    ) -> Result<Local<'s>, VmError> {
        self.with_runtime_roots(|vm| {
            let mut external_visit = |_visitor: &mut otter_gc::BodyTracer<'_>| {};
            let set =
                crate::collections::alloc_set_with_roots(&mut vm.gc_heap, &mut external_visit)?;
            Ok(vm.scoped_value(scope, Value::set(set)))
        })
    }

    /// Allocate a Map collection and park it in the current scope.
    pub(crate) fn scoped_collection_map<'s>(
        &mut self,
        scope: &'s HandleScope,
    ) -> Result<Local<'s>, VmError> {
        self.with_runtime_roots(|vm| {
            let mut external_visit = |_visitor: &mut otter_gc::BodyTracer<'_>| {};
            let map =
                crate::collections::alloc_map_with_roots(&mut vm.gc_heap, &mut external_visit)?;
            Ok(vm.scoped_value(scope, Value::map(map)))
        })
    }

    /// Allocate a Proxy over scoped target and handler handles, keeping both
    /// live and relocatable across old-space allocation.
    pub(crate) fn scoped_proxy<'s>(
        &mut self,
        scope: &'s HandleScope,
        target: Local<'_>,
        handler: Local<'_>,
    ) -> Result<Local<'s>, VmError> {
        let target = self.handle_arena.get(target.index());
        let handler = self.handle_arena.get(handler.index());
        if !target.is_object_type() || !handler.is_object_type() {
            return Err(VmError::TypeMismatch);
        }
        self.with_runtime_roots(|vm| {
            let mut external_visit = |_visitor: &mut otter_gc::BodyTracer<'_>| {};
            let proxy = crate::proxy::alloc_proxy_with_roots(
                &mut vm.gc_heap,
                target,
                handler,
                &mut external_visit,
            )?;
            Ok(vm.scoped_value(
                scope,
                Value::proxy(crate::proxy::JsProxy::from_handle(proxy)),
            ))
        })
    }

    /// Park an `f64` number in the current scope. Numbers are NaN-boxed
    /// immediates, so this never allocates; it exists so number construction
    /// reads the same as every other scoped creation.
    pub(crate) fn scoped_number<'s>(&mut self, scope: &'s HandleScope, n: f64) -> Local<'s> {
        self.scoped_value(scope, Value::number_f64(n))
    }

    /// Park a boolean immediate in the current scope.
    pub(crate) fn scoped_boolean<'s>(&mut self, scope: &'s HandleScope, b: bool) -> Local<'s> {
        self.scoped_value(scope, Value::boolean(b))
    }

    /// Park a `BigInt` built from a signed 64-bit integer. Allocates a BigInt
    /// body, so — unlike [`Self::scoped_number`] — this preserves the full
    /// 64-bit range. Used by hosts that surface integral 64-bit values (e.g.
    /// WebAssembly `i64`) as JS `BigInt` rather than a lossy `Number`.
    pub(crate) fn scoped_bigint_i64<'s>(
        &mut self,
        scope: &'s HandleScope,
        n: i64,
    ) -> Result<Local<'s>, VmError> {
        self.scoped_bigint_i128(scope, i128::from(n))
    }

    /// Park a `BigInt` built from a signed 128-bit integer. This is the
    /// allocation-safe host path for integral counters that can exceed `i64`.
    pub(crate) fn scoped_bigint_i128<'s>(
        &mut self,
        scope: &'s HandleScope,
        n: i128,
    ) -> Result<Local<'s>, VmError> {
        let bigint = crate::bigint::BigIntValue::from_i128(&mut self.gc_heap, n)?;
        Ok(self.scoped_value(scope, Value::big_int(bigint)))
    }

    /// Park the `undefined` immediate in the current scope.
    pub(crate) fn scoped_undefined<'s>(&mut self, scope: &'s HandleScope) -> Local<'s> {
        self.scoped_value(scope, Value::undefined())
    }

    /// Park the `null` immediate in the current scope.
    pub(crate) fn scoped_null<'s>(&mut self, scope: &'s HandleScope) -> Local<'s> {
        self.scoped_value(scope, Value::null())
    }

    /// Resolve captures once, then park the new callable in the same scope.
    /// The allocator traces pending captures through metadata and slab allocation.
    pub(crate) fn scoped_native_call<'s>(
        &mut self,
        scope: &'s HandleScope,
        name: &'static str,
        length: u8,
        call: crate::NativeCall,
        captures: &[Local<'_>],
    ) -> Result<Local<'s>, VmError> {
        self.with_runtime_roots(|vm| {
            let captures = captures
                .iter()
                .map(|local| vm.escape_scoped(*local))
                .collect();
            let native = crate::NativeFunction::from_call_with_captures(
                &mut vm.gc_heap,
                name,
                length,
                call,
                captures,
            )?;
            let value = vm.stamp_native_creation_realm(Value::native_function(native));
            Ok(vm.scoped_value(scope, value))
        })
    }

    /// Read property `key` from the object handle `obj`, resolving `obj`
    /// through the arena at call time, and park the result in the current
    /// scope. Absent properties read back as `undefined`.
    pub(crate) fn scoped_get<'s>(
        &mut self,
        scope: &'s HandleScope,
        obj: Local<'_>,
        key: &str,
    ) -> Result<Local<'s>, VmError> {
        let object = self
            .handle_arena
            .get(obj.index())
            .as_object()
            .ok_or(VmError::TypeMismatch)?;
        let value = crate::object::get(object, &self.gc_heap, key).unwrap_or_else(Value::undefined);
        Ok(self.scoped_value(scope, value))
    }

    /// Assign the data half of an ordinary own property write after resolving
    /// receiver and value through their current arena slots.
    ///
    /// Read-only data, accessor and non-extensible rejections surface as
    /// [`VmError::TypeMismatch`]. Real allocation failures retain their cause.
    /// The descriptor owner traces its actual receiver/value preparation slots;
    /// collection independently rewrites the authoritative arena aliases.
    pub(crate) fn scoped_set(
        &mut self,
        _scope: &HandleScope,
        obj: Local<'_>,
        key: &str,
        value: Local<'_>,
    ) -> Result<(), VmError> {
        let receiver = self.handle_arena.get(obj.index());
        let stored = self.handle_arena.get(value.index());
        if let Some(object) = receiver.as_object() {
            // A new property advances the hidden class like a JavaScript
            // store, so host-built objects share shapes and inline caches.
            return if self.ordinary_set_data_property(object, key, stored)? {
                Ok(())
            } else {
                Err(VmError::TypeMismatch)
            };
        }
        if let Some(array) = receiver.as_array() {
            let property = crate::VmPropertyKey::String(key);
            if crate::array::classify_property_key(&property)
                != crate::array::ArrayPropertyKey::Expando
            {
                return Err(VmError::TypeMismatch);
            }
            let current = self.array_own_property_descriptor(array, &property);
            if current.as_ref().is_some_and(|desc| !desc.writable())
                || current.is_none() && !crate::array::is_extensible(array, &self.gc_heap)
            {
                return Err(VmError::TypeMismatch);
            }
            let bag = self.ensure_array_expando(_scope, obj)?;
            let object = self
                .handle_arena
                .get(bag.index())
                .as_object()
                .ok_or(VmError::TypeMismatch)?;
            let stored = self.handle_arena.get(value.index());
            let accepted = self.ordinary_set_data_property(object, key, stored)?;
            if accepted {
                return Ok(());
            }
            return Err(VmError::TypeMismatch);
        }
        Err(VmError::TypeMismatch)
    }

    /// Atom-aware counterpart of [`Self::scoped_set`].
    pub(crate) fn scoped_set_atom(
        &mut self,
        _scope: &HandleScope,
        obj: Local<'_>,
        atom: &crate::HostAtom,
        value: Local<'_>,
    ) -> Result<(), VmError> {
        self.scoped_set(_scope, obj, atom.as_str(), value)
    }

    /// Write `value` to the symbol-keyed property `key` on the object handle
    /// `obj`, resolving both handles through the arena at call time. Same
    /// authoritative-slot contract as [`Self::scoped_set`]. A rejected write
    /// (non-extensible object) surfaces as [`VmError::TypeMismatch`].
    pub(crate) fn scoped_set_symbol(
        &mut self,
        _scope: &HandleScope,
        obj: Local<'_>,
        key: crate::symbol::JsSymbol,
        value: Local<'_>,
    ) -> Result<(), VmError> {
        let receiver = self.handle_arena.get(obj.index());
        let stored = self.handle_arena.get(value.index());
        if let Some(mut object) = receiver.as_object() {
            return if crate::object::ordinary_set_symbol_data_property(
                &mut object,
                &mut self.gc_heap,
                key,
                stored,
            )? {
                Ok(())
            } else {
                Err(VmError::TypeMismatch)
            };
        }
        if let Some(array) = receiver.as_array() {
            let symbol = self.scoped_value(_scope, Value::symbol(key));
            let current =
                self.array_own_property_descriptor(array, &crate::VmPropertyKey::Symbol(key));
            if current.as_ref().is_some_and(|desc| !desc.writable())
                || current.is_none() && !crate::array::is_extensible(array, &self.gc_heap)
            {
                return Err(VmError::TypeMismatch);
            }
            let bag = self.ensure_array_expando(_scope, obj)?;
            let mut object = self
                .handle_arena
                .get(bag.index())
                .as_object()
                .ok_or(VmError::TypeMismatch)?;
            let key = self
                .handle_arena
                .get(symbol.index())
                .as_symbol(&self.gc_heap)
                .ok_or(VmError::TypeMismatch)?;
            let stored = self.handle_arena.get(value.index());
            let accepted = crate::object::ordinary_set_symbol_data_property(
                &mut object,
                &mut self.gc_heap,
                key,
                stored,
            )?;
            if accepted {
                return Ok(());
            }
            return Err(VmError::TypeMismatch);
        }
        Err(VmError::TypeMismatch)
    }

    /// Create an object with the supplied object or null prototype, including
    /// callable and exotic objects that have no ordinary object handle.
    pub(crate) fn scoped_object_with_proto<'s>(
        &mut self,
        scope: &'s HandleScope,
        proto: Local<'_>,
    ) -> Result<Local<'s>, VmError> {
        let prototype = self.escape_scoped(proto);
        if !prototype.is_object_type() && !prototype.is_null() {
            return Err(VmError::TypeMismatch);
        }
        let object = self.alloc_object_with_prototype(prototype)?;
        Ok(self.scoped_value(scope, Value::object(object)))
    }

    /// Define the symbol-keyed data property `key` on the object handle `obj`
    /// with explicit attribute `flags`. The symbol is carried in a scope handle
    /// (`key`) so it stays live across the earlier allocations that built the
    /// value being stored; all three handles resolve through the arena at call
    /// time. A `key` handle that does not hold a symbol, or a rejected define
    /// (non-extensible object), surfaces as [`VmError::TypeMismatch`].
    pub(crate) fn scoped_define_symbol(
        &mut self,
        _scope: &HandleScope,
        obj: Local<'_>,
        key: Local<'_>,
        value: Local<'_>,
        flags: crate::object::PropertyFlags,
    ) -> Result<(), VmError> {
        let receiver = self.handle_arena.get(obj.index());
        if let Some(array) = receiver.as_array() {
            let symbol = self
                .handle_arena
                .get(key.index())
                .as_symbol(&self.gc_heap)
                .ok_or(VmError::TypeMismatch)?;
            let descriptor = crate::object::PropertyDescriptor::data(
                self.handle_arena.get(value.index()),
                flags.writable(),
                flags.enumerable(),
                flags.configurable(),
            );
            return if self.define_array_expando_property(
                array,
                &crate::VmPropertyKey::Symbol(symbol),
                crate::object::PartialPropertyDescriptor::from_full(&descriptor),
            )? {
                Ok(())
            } else {
                Err(VmError::TypeMismatch)
            };
        }
        let object = self
            .handle_arena
            .get(obj.index())
            .as_object()
            .ok_or(VmError::TypeMismatch)?;
        let symbol = self
            .handle_arena
            .get(key.index())
            .as_symbol(&self.gc_heap)
            .ok_or(VmError::TypeMismatch)?;
        let stored = self.handle_arena.get(value.index());
        let descriptor = crate::object::PropertyDescriptor {
            kind: crate::object::DescriptorKind::Data { value: stored },
            flags,
        };
        if crate::object::define_own_symbol_property(object, &mut self.gc_heap, symbol, descriptor)?
        {
            Ok(())
        } else {
            Err(VmError::TypeMismatch)
        }
    }

    /// Build a §6.2.5.4 FromPropertyDescriptor result object for `desc` and park
    /// it in the current scope.
    ///
    /// The descriptor's own `Value` fields (data value, accessor get/set) are
    /// parked *before* the result object is allocated, so the allocation and
    /// each subsequent field write cannot strand them; every write then resolves
    /// the result through the arena, so an intermediate collection can never
    /// leave a half-built descriptor. Field order matches the spec:
    /// `value`/`writable` (data) or `get`/`set` (accessor), then `enumerable`
    /// and `configurable`.
    pub(crate) fn scoped_descriptor_object<'s>(
        &mut self,
        scope: &'s HandleScope,
        desc: &crate::object::PropertyDescriptor,
    ) -> Result<Local<'s>, VmError> {
        use crate::object::DescriptorKind;
        let (value_h, get_h, set_h) = match &desc.kind {
            DescriptorKind::Data { value } => (Some(self.scoped_value(scope, *value)), None, None),
            DescriptorKind::Accessor { getter, setter } => (
                None,
                Some(self.scoped_value(scope, getter.unwrap_or_else(Value::undefined))),
                Some(self.scoped_value(scope, setter.unwrap_or_else(Value::undefined))),
            ),
        };
        let result = self.scoped_object(scope)?;
        match &desc.kind {
            DescriptorKind::Data { .. } => {
                self.scoped_define_data(
                    scope,
                    result,
                    "value",
                    value_h.expect("data value parked"),
                    crate::object::PropertyFlags::data_default(),
                )?;
                let writable = self.scoped_boolean(scope, desc.writable());
                self.scoped_define_data(
                    scope,
                    result,
                    "writable",
                    writable,
                    crate::object::PropertyFlags::data_default(),
                )?;
            }
            DescriptorKind::Accessor { .. } => {
                self.scoped_define_data(
                    scope,
                    result,
                    "get",
                    get_h.expect("accessor getter parked"),
                    crate::object::PropertyFlags::data_default(),
                )?;
                self.scoped_define_data(
                    scope,
                    result,
                    "set",
                    set_h.expect("accessor setter parked"),
                    crate::object::PropertyFlags::data_default(),
                )?;
            }
        }
        let enumerable = self.scoped_boolean(scope, desc.enumerable());
        self.scoped_define_data(
            scope,
            result,
            "enumerable",
            enumerable,
            crate::object::PropertyFlags::data_default(),
        )?;
        let configurable = self.scoped_boolean(scope, desc.configurable());
        self.scoped_define_data(
            scope,
            result,
            "configurable",
            configurable,
            crate::object::PropertyFlags::data_default(),
        )?;
        Ok(result)
    }

    /// Define data property `key` on the object handle `obj` with explicit
    /// attribute `flags`, resolving both handles through the arena at call
    /// time. A rejected define (non-extensible object, non-configurable
    /// redefinition) surfaces as [`VmError::TypeMismatch`].
    pub(crate) fn scoped_define_data(
        &mut self,
        _scope: &HandleScope,
        obj: Local<'_>,
        key: &str,
        value: Local<'_>,
        flags: crate::object::PropertyFlags,
    ) -> Result<(), VmError> {
        let receiver = self.handle_arena.get(obj.index());
        if let Some(array) = receiver.as_array() {
            let property = crate::VmPropertyKey::String(key);
            if crate::array::classify_property_key(&property)
                != crate::array::ArrayPropertyKey::Expando
            {
                return Err(VmError::TypeMismatch);
            }
            let descriptor = crate::object::PropertyDescriptor::data(
                self.handle_arena.get(value.index()),
                flags.writable(),
                flags.enumerable(),
                flags.configurable(),
            );
            return if self.define_array_expando_property(
                array,
                &property,
                crate::object::PartialPropertyDescriptor::from_full(&descriptor),
            )? {
                Ok(())
            } else {
                Err(VmError::TypeMismatch)
            };
        }
        if let Some(native) = receiver.as_native_function() {
            let stored = self.handle_arena.get(value.index());
            let descriptor = crate::object::PropertyDescriptor {
                kind: crate::object::DescriptorKind::Data { value: stored },
                flags,
            };
            return if native.define_own_property(&mut self.gc_heap, key, descriptor)? {
                Ok(())
            } else {
                Err(VmError::TypeMismatch)
            };
        }
        let object = if let Some(object) = receiver.as_object() {
            object
        } else if let Some(set) = receiver.as_set() {
            crate::property_dispatch::set_ensure_expando_pub(&mut self.gc_heap, set)?
        } else {
            return Err(VmError::TypeMismatch);
        };
        // A Set creates its expando lazily. That allocation can move `value`,
        // so resolve the stored handle only after the receiver-specific
        // allocation has completed.
        let stored = self.handle_arena.get(value.index());
        let descriptor = crate::object::PropertyDescriptor {
            kind: crate::object::DescriptorKind::Data { value: stored },
            flags,
        };
        if crate::object::define_own_property(object, &mut self.gc_heap, key, descriptor)? {
            Ok(())
        } else {
            Err(VmError::TypeMismatch)
        }
    }

    /// Define an accessor property on the object handle `obj`, resolving all
    /// handles through the arena at mutation time so the accessor-cell
    /// allocation cannot leave them stale.
    pub(crate) fn scoped_define_accessor(
        &mut self,
        _scope: &HandleScope,
        obj: Local<'_>,
        key: &str,
        getter: Local<'_>,
        setter: Local<'_>,
        flags: crate::object::PropertyFlags,
    ) -> Result<(), VmError> {
        let receiver = self.handle_arena.get(obj.index());
        let getter = self.handle_arena.get(getter.index());
        let setter = self.handle_arena.get(setter.index());
        let descriptor = crate::object::PropertyDescriptor {
            kind: crate::object::DescriptorKind::Accessor {
                getter: (!getter.is_undefined()).then_some(getter),
                setter: (!setter.is_undefined()).then_some(setter),
            },
            flags,
        };
        if let Some(array) = receiver.as_array() {
            let property = crate::VmPropertyKey::String(key);
            if crate::array::classify_property_key(&property)
                != crate::array::ArrayPropertyKey::Expando
            {
                return Err(VmError::TypeMismatch);
            }
            return if self.define_array_expando_property(
                array,
                &property,
                crate::object::PartialPropertyDescriptor::from_full(&descriptor),
            )? {
                Ok(())
            } else {
                Err(VmError::TypeMismatch)
            };
        }
        let object = receiver.as_object().ok_or(VmError::TypeMismatch)?;
        if crate::object::define_own_property(object, &mut self.gc_heap, key, descriptor)? {
            Ok(())
        } else {
            Err(VmError::TypeMismatch)
        }
    }

    /// Make the object handle `obj` callable through the native callable held
    /// by `call`, resolving both handles through the arena at mutation time.
    pub(crate) fn scoped_set_call_native(
        &mut self,
        _scope: &HandleScope,
        obj: Local<'_>,
        call: Local<'_>,
    ) -> Result<(), VmError> {
        let mut object = self
            .handle_arena
            .get(obj.index())
            .as_object()
            .ok_or(VmError::TypeMismatch)?;
        let call = self.handle_arena.get(call.index());
        crate::object::set_call_native(&mut object, &mut self.gc_heap, call);
        Ok(())
    }

    /// Set an object's prototype from scoped handles. `None` installs a null
    /// prototype; every object-like [`Value`] (including arrays, functions,
    /// and proxies) is accepted, while an invalid or rejected transition maps
    /// to [`VmError::TypeMismatch`].
    pub(crate) fn scoped_set_prototype(
        &mut self,
        _scope: &HandleScope,
        obj: Local<'_>,
        prototype: Option<Local<'_>>,
    ) -> Result<(), VmError> {
        let object = self
            .handle_arena
            .get(obj.index())
            .as_object()
            .ok_or(VmError::TypeMismatch)?;
        let prototype = prototype.map(|handle| self.handle_arena.resolve(handle));
        let mut object = object;
        if self.set_ordinary_prototype(&mut object, prototype)? {
            Ok(())
        } else {
            Err(VmError::TypeMismatch)
        }
    }

    /// Store `value` at array index `index` on the array handle `arr`,
    /// resolving both handles through the arena at call time. The array shell
    /// keeps its identity across the store, so the collector-tracked arena slot
    /// stays current without a re-park.
    pub(crate) fn scoped_set_index(
        &mut self,
        _scope: &HandleScope,
        arr: Local<'_>,
        index: usize,
        value: Local<'_>,
    ) -> Result<(), VmError> {
        let array = self
            .handle_arena
            .get(arr.index())
            .as_array()
            .ok_or(VmError::TypeMismatch)?;
        let stored = self.handle_arena.get(value.index());
        self.with_runtime_roots(|vm| {
            let mut external_visit = |_visitor: &mut otter_gc::BodyTracer<'_>| {};
            crate::array::set_with_roots(array, &mut vm.gc_heap, index, stored, &mut external_visit)
                .map_err(VmError::from)
        })
    }

    /// Read array element `index` and park the result in the current scope.
    /// Missing elements and indices beyond `length` read as `undefined`.
    pub(crate) fn scoped_get_index<'s>(
        &mut self,
        scope: &'s HandleScope,
        arr: Local<'_>,
        index: usize,
    ) -> Result<Local<'s>, VmError> {
        let array = self
            .handle_arena
            .get(arr.index())
            .as_array()
            .ok_or(VmError::TypeMismatch)?;
        let value = crate::array::with_elements(array, &self.gc_heap, |elements| {
            elements
                .get(index)
                .copied()
                .unwrap_or_else(Value::undefined)
        });
        Ok(self.scoped_value(scope, value))
    }

    /// Read the current logical length of an exact Array or branded Array
    /// prototype, resolving the handle through the arena at call time.
    pub(crate) fn scoped_array_length(&self, arr: Local<'_>) -> Result<usize, VmError> {
        self.exact_array_length(self.handle_arena.get(arr.index()))
            .ok_or(VmError::TypeMismatch)
    }

    /// Read the current raw `Value` behind a scope handle for immediate
    /// hand-off across the scope boundary (returning to the VM, or storing into
    /// an already-rooted object). Valid until the next allocation.
    pub(crate) fn escape_scoped(&self, handle: Local<'_>) -> Value {
        self.handle_arena.resolve(handle)
    }
}

#[cfg(test)]
impl Interpreter {
    /// Current scope-handle arena length.
    fn handle_arena_len_for_test(&self) -> usize {
        self.handle_arena.len()
    }

    /// Force a full (mark-sweep) collection while tracing the full runtime root
    /// set — the raw heap collection without the VM's weak-ref/ephemeron
    /// processing, so it exercises rooting alone. Tests only; a production
    /// full collection is [`crate::Interpreter::force_gc`].
    fn collect_full_tracing_runtime_roots(&mut self) {
        self.with_runtime_roots(|vm| {
            vm.gc_heap
                .collect_full(&mut |_visitor| {})
                .expect("full GC");
        })
    }

    /// Force a minor collection while the direct runtime-root provider is
    /// active, so tests can drive a relocation with handles live.
    ///
    /// `pub(crate)` so the native-context test module can drive a scavenge from
    /// inside a `NativeCtx::scope` closure with handles live.
    pub(crate) fn collect_minor_tracing_runtime_roots(&mut self) {
        self.with_runtime_roots(|vm| {
            vm.gc_heap
                .collect_minor_with_roots(&mut |_visitor| {})
                .expect("minor GC");
        })
    }

    /// Force a minor collection that roots *only* `receiver`, exactly as
    /// `object::ordinary_set_data_property`'s internal box allocation does (it hands `compress` a
    /// visitor over the receiver alone). Any sibling that survives does so only
    /// through a registered extra-roots provider — the handle arena — which the
    /// host-side scope is responsible for installing. Used to prove the
    /// set-boxing hole is closed at the scope boundary.
    pub(crate) fn collect_minor_rooting_only_receiver(&mut self, receiver: Local<'_>) {
        let mut value = self.handle_arena.get(receiver.index());
        assert!(value.is_cell());
        self.gc_heap
            .collect_minor_with_roots(&mut |visitor| {
                value.trace_body(visitor);
            })
            .expect("minor GC");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn imm(i: i32) -> Value {
        Value::number_i32(i)
    }

    #[test]
    fn native_layout_allocates_exact_capacity_and_keeps_children_through_gc() {
        for count in [0, 1, 3, 4, 64, 65] {
            let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
            // Explicit collection must move the fresh receiver and children.
            interp.gc_heap_mut().set_gc_stress(0, false);
            crate::NativeCtx::with_host_context(
                &mut interp,
                crate::NativeCallInfo::default_call(),
                None,
                |ctx| {
                    ctx.scope(|mut scope| {
                        let names = (0..count)
                            .map(|index| format!("p{index}"))
                            .collect::<Vec<_>>();
                        let keys = names.iter().map(String::as_str).collect::<Vec<_>>();
                        let layout = scope.object_layout(&keys).expect("layout");
                        let object = scope
                            .object_of_layout(layout)
                            .expect("exact layout receiver");
                        for index in 0..count {
                            let initial = scope.slot(object, index).expect("initialized slot");
                            assert!(scope.is_undefined(initial));
                        }
                        let before = scope.raw(object).as_raw_gc().unwrap().offset();
                        let mut child_offsets = Vec::new();
                        for index in (0..count).filter(|&index| index == 0 || index + 1 == count) {
                            // The receiver's fields are the only remaining
                            // roots of these children when this range closes.
                            let offset = scope.scope(|mut child_scope| {
                                let child = child_scope.object().expect("young child");
                                let marker = child_scope.number(index as f64 + 719.0);
                                child_scope
                                    .set(child, "marker", marker)
                                    .expect("child marker");
                                child_scope
                                    .set_slot(object, index, child)
                                    .expect("banked child");
                                child_scope.raw(child).as_raw_gc().unwrap().offset()
                            });
                            child_offsets.push((index, offset));
                        }
                        scope.with_turn_parts(|interp, _| {
                            interp.collect_minor_tracing_runtime_roots();
                        });
                        let raw = scope.raw(object);
                        assert_ne!(
                            raw.as_raw_gc().unwrap().offset(),
                            before,
                            "actual receiver move"
                        );
                        scope.with_turn_parts(|interp, _| {
                            let object = raw.as_object().unwrap();
                            assert_eq!(
                                crate::object::shape_id(object, interp.gc_heap()),
                                layout.shape
                            );
                            assert_eq!(
                                interp.gc_heap().read_payload(
                                    object,
                                    crate::object::ObjectBody::inline_capacity
                                ),
                                count.min(crate::object::MAX_INLINE_CAPACITY),
                                "capacity follows the layout before any shape install"
                            );
                        });
                        for (index, offset) in &child_offsets {
                            let child = scope.slot(object, *index).expect("rewritten child");
                            assert_ne!(
                                scope.raw(child).as_raw_gc().unwrap().offset(),
                                *offset,
                                "actual field child move"
                            );
                            let marker = scope.get(child, "marker").expect("live marker");
                            assert_eq!(scope.number_value(marker).unwrap(), *index as f64 + 719.0);
                        }
                        scope.with_turn_parts(|interp, _| {
                            interp.collect_full_tracing_runtime_roots();
                        });
                        for (index, _) in child_offsets {
                            let child = scope.slot(object, index).expect("full-GC child");
                            let marker = scope.get(child, "marker").expect("full-GC marker");
                            assert_eq!(scope.number_value(marker).unwrap(), index as f64 + 719.0);
                        }
                    });
                },
            );
        }
    }

    #[test]
    fn local_slots_relocate_without_runtime_registration() {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let mut arena = HandleArena::install(&mut heap);
        let object =
            crate::object::alloc_fixture_object_with_roots(&mut heap, &mut |_| {}).unwrap();
        let value = Value::object(object);
        let first = arena.push(value);
        for n in 0..128 {
            arena.push(imm(n));
        }
        let last = arena.push(value);
        assert!(!heap.has_extra_roots());
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        assert_ne!(arena.get(first), value);
        assert_eq!(arena.get(first), arena.get(last));
        arena.truncate(1);
        heap.collect_full(&mut |_| {}).unwrap();
        assert!(arena.get(first).as_object().is_some());
        assert_eq!(arena.len(), 1);
    }

    #[test]
    fn push_read_truncate() {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        let mut arena = HandleArena::install(&mut heap);
        assert_eq!(arena.len(), 0);

        let a = arena.push(imm(10));
        let b = arena.push(imm(20));
        let c = arena.push(imm(30));
        assert_eq!((a.slot, b.slot, c.slot), (0, 1, 2));
        assert_eq!(arena.len(), 3);

        assert_eq!(arena.get(a).as_i32(), Some(10));
        assert_eq!(arena.get(c).as_i32(), Some(30));

        arena.set(b, imm(99));
        assert_eq!(arena.get(b).as_i32(), Some(99));

        arena.truncate(1);
        assert_eq!(arena.len(), 1);
        assert_eq!(arena.get(a).as_i32(), Some(10));
    }

    #[test]
    fn nested_truncate_leaves_outer_slots() {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        let mut arena = HandleArena::install(&mut heap);
        let outer = arena.push(imm(1));

        // An inner scope opens at the current length and only owns what it
        // pushes; truncating back to that base must not touch `outer`.
        let inner_base = arena.len();
        arena.push(imm(2));
        arena.push(imm(3));
        assert_eq!(arena.len(), 3);

        arena.truncate(inner_base);
        assert_eq!(arena.len(), 1);
        assert_eq!(arena.get(outer).as_i32(), Some(1));
    }

    #[test]
    fn scope_truncates_on_return() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let base = interp.handle_arena_len_for_test();
        let out = interp.with_handle_scope(|interp, s| {
            let v = interp.scoped_value(s, imm(7));
            interp.escape_scoped(v).as_i32()
        });
        assert_eq!(out, Some(7));
        // The scope range is gone once the wrapper returns.
        assert_eq!(interp.handle_arena_len_for_test(), base);
    }

    #[test]
    fn scope_truncates_and_unwinds_roots_on_panic() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let base = interp.handle_arena_len_for_test();
        assert!(!interp.gc_heap().has_extra_roots());

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            interp.with_handle_scope(|interp, scope| {
                let _root = interp.scoped_value(scope, imm(7));
                panic!("scope body");
            });
        }));

        assert!(result.is_err());
        assert_eq!(interp.handle_arena_len_for_test(), base);
        assert!(!interp.gc_heap().has_extra_roots());
    }

    #[test]
    fn scoped_object_survives_and_moves_under_minor_gc() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let (moved, content) = interp.with_handle_scope(|interp, s| {
            // Objects are young-space, so a minor scavenge relocates a survivor
            // — the case that turns a raw held offset stale. Park a string
            // property so we can prove the whole object is intact post-move.
            let obj = interp.scoped_object(s).unwrap();
            let value = interp.scoped_string(s, "payload").unwrap();
            interp.scoped_set(s, obj, "k", value).unwrap();
            let before = interp
                .escape_scoped(obj)
                .as_raw_gc()
                .expect("object is a heap cell")
                .offset();

            // Force minor collections until the survivor is evacuated to the
            // other semispace (its offset changes), proving the arena slot was
            // rewritten in place rather than left dangling. Cheney evacuation
            // moves a young survivor on the first flip; the bounded loop guards
            // against promotion having already parked it in old space.
            let mut after = before;
            let mut moved = false;
            for _ in 0..8 {
                // Churn young space so a collection has something to evacuate.
                let _ = interp.scoped_object(s).unwrap();
                interp.collect_minor_tracing_runtime_roots();
                after = interp
                    .escape_scoped(obj)
                    .as_raw_gc()
                    .expect("object still a heap cell after gc")
                    .offset();
                if after != before {
                    moved = true;
                    break;
                }
            }
            assert!(
                moved,
                "scoped object never relocated across a minor GC (before={before}, after={after}); \
                 the move test did not exercise a relocation",
            );

            // Read the property back through the relocated handle: the arena
            // rewrote the object slot, and the object's own slots were fixed up
            // by the scavenge.
            let read_back = interp.scoped_get(s, obj, "k").unwrap();
            let content = interp
                .escape_scoped(read_back)
                .as_string(interp.gc_heap())
                .expect("property value still a string")
                .to_lossy_string(interp.gc_heap());
            (moved, content)
        });
        assert!(moved);
        assert_eq!(content, "payload");
    }

    #[test]
    fn scoped_prototype_accepts_array_and_proxy_values() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        interp.with_handle_scope(|interp, scope| {
            let object = interp.scoped_object_bare(scope).expect("receiver");
            let array = interp.scoped_array(scope, 0).expect("array prototype");
            interp
                .scoped_set_prototype(scope, object, Some(array))
                .expect("array is an object-like prototype");

            let object_handle = interp
                .escape_scoped(object)
                .as_object()
                .expect("ordinary receiver");
            assert_eq!(
                crate::object::prototype_value(object_handle, interp.gc_heap()),
                Some(interp.escape_scoped(array)),
            );

            let target = interp.scoped_object(scope).expect("proxy target");
            let handler = interp.scoped_object(scope).expect("proxy handler");
            let proxy = interp
                .scoped_proxy(scope, target, handler)
                .expect("proxy prototype");
            interp
                .scoped_set_prototype(scope, object, Some(proxy))
                .expect("proxy is an object-like prototype");
            let object_handle = interp
                .escape_scoped(object)
                .as_object()
                .expect("relocated ordinary receiver");
            assert_eq!(
                crate::object::prototype_value(object_handle, interp.gc_heap()),
                Some(interp.escape_scoped(proxy)),
            );
        });
    }

    #[test]
    fn scoped_string_survives_full_gc() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        // String bodies live in old space (mark-sweep, non-moving), so the
        // relocation proof uses an object above. Here a full GC would sweep any
        // unreachable old-space body; surviving one proves the arena roots the
        // string. Only the arena keeps it live.
        let content = interp.with_handle_scope(|interp, s| {
            let a = interp.scoped_string(s, "hello handle scope").unwrap();
            interp.collect_full_tracing_runtime_roots();
            interp
                .escape_scoped(a)
                .as_string(interp.gc_heap())
                .expect("slot still holds a string after full gc")
                .to_lossy_string(interp.gc_heap())
        });
        assert_eq!(content, "hello handle scope");
    }

    #[test]
    fn inner_scope_truncation_leaves_outer_handle_valid() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let content = interp.with_handle_scope(|interp, outer| {
            let outer_str = interp.scoped_string(outer, "outer").unwrap();

            // An inner scope allocates and forces a collection, then exits and
            // truncates its own range. The outer handle must still resolve.
            interp.with_handle_scope(|interp, inner| {
                let _tmp = interp.scoped_string(inner, "inner-temp").unwrap();
                interp.collect_minor_tracing_runtime_roots();
            });

            interp
                .escape_scoped(outer_str)
                .as_string(interp.gc_heap())
                .expect("outer handle valid after inner scope closed")
                .to_lossy_string(interp.gc_heap())
        });
        assert_eq!(content, "outer");
    }

    #[test]
    fn nested_range_cannot_issue_a_local_in_its_parent_even_with_equal_bases() {
        let mut vm = Interpreter::new().unwrap();
        vm.with_handle_scope(|vm, parent| {
            let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                vm.with_handle_scope(|vm, _| vm.scoped_value(parent, Value::undefined()))
            }));
            assert!(attempt.is_err());
            let live = vm.scoped_value(parent, Value::boolean(true));
            assert_eq!(vm.escape_scoped(live), Value::boolean(true));
        });
    }

    #[test]
    fn unrelated_extra_roots_do_not_suppress_handle_arena_provider() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let unrelated = crate::NativeCallInfo::default_call();
        interp.with_call_roots(&unrelated, |interp| {
            assert!(interp.gc_heap.has_extra_roots());
            assert!(
                !interp.gc_heap.has_extra_root_source(&*interp),
                "the fixture must begin with only the narrow call-local provider",
            );

            let content = interp.with_handle_scope(|interp, scope| {
                assert!(
                    interp.gc_heap.has_extra_root_source(interp as &Interpreter),
                    "a handle scope must publish this interpreter's complete runtime roots",
                );
                let array = interp.scoped_array(scope, 1).unwrap();
                let value = interp.scoped_string(scope, "rooted element").unwrap();
                interp.scoped_set_index(scope, array, 0, value).unwrap();

                let _churn = interp.scoped_object(scope).unwrap();
                interp.collect_minor_tracing_runtime_roots();

                let value = interp.scoped_get_index(scope, array, 0).unwrap();
                interp
                    .escape_scoped(value)
                    .as_string(interp.gc_heap())
                    .expect("array element remains a string")
                    .to_lossy_string(interp.gc_heap())
            });

            assert_eq!(content, "rooted element");
            assert!(interp.gc_heap.has_extra_root_source(&unrelated));
        });
        assert!(!interp.gc_heap.has_extra_roots());
    }

    #[test]
    fn scoped_wide_number_write_keeps_sibling_handle_live() {
        // On the host-side path (no dispatch provider), a collection during a
        // property write must still trace every sibling parked in the handle
        // arena. `with_handle_scope` installs the runtime-root provider for the
        // scope, so slot-growth collections cannot strand those siblings.
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        // No dispatch loop is running, so the scope must install the provider
        // itself — the exact condition the fix targets.
        assert!(
            !interp.gc_heap.has_extra_roots(),
            "test must start on the host-side path (no extra-roots provider)",
        );

        let (moved, sibling_content, target_number) = interp.with_handle_scope(|interp, s| {
            // Park a sibling with a distinctive string property, then the write
            // target. Only the arena keeps the sibling reachable.
            let sibling = interp.scoped_object(s).unwrap();
            let marker = interp.scoped_string(s, "sibling-payload").unwrap();
            interp.scoped_set(s, sibling, "k", marker).unwrap();
            let target = interp.scoped_object(s).unwrap();

            // Store a wide double through the direct-Value slot path.
            let wide = interp.scoped_number(s, 12345.6789);
            interp.scoped_set(s, target, "n", wide).unwrap();

            let before = interp
                .escape_scoped(sibling)
                .as_raw_gc()
                .expect("sibling is a heap cell")
                .offset();

            // Force a minor collection that explicitly roots only the receiver.
            // The sibling survives through the scope-registered runtime-root
            // provider (the arena). Churn young space so the scavenge has a
            // survivor to relocate.
            let mut after = before;
            let mut moved = false;
            for _ in 0..8 {
                let _ = interp.scoped_object(s).unwrap();
                interp.collect_minor_rooting_only_receiver(target);
                after = interp
                    .escape_scoped(sibling)
                    .as_raw_gc()
                    .expect("sibling still a heap cell after gc")
                    .offset();
                if after != before {
                    moved = true;
                    break;
                }
            }
            assert!(
                moved,
                "sibling never relocated (before={before}, after={after}); the receiver-only \
                 collection did not exercise a move",
            );

            // Read the sibling's property back through its (relocated) handle:
            // intact only if the arena slot was traced and rewritten.
            let read_back = interp.scoped_get(s, sibling, "k").unwrap();
            let sibling_content = interp
                .escape_scoped(read_back)
                .as_string(interp.gc_heap())
                .expect("sibling property value still a string")
                .to_lossy_string(interp.gc_heap());
            let target_number = interp.scoped_get(s, target, "n").unwrap();
            let target_number = interp.escape_scoped(target_number).as_f64();
            (moved, sibling_content, target_number)
        });

        assert!(moved);
        assert_eq!(sibling_content, "sibling-payload");
        assert_eq!(target_number, Some(12345.6789));
    }

    #[test]
    fn stress_scoped_creation_with_interleaved_scavenges() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        interp.with_handle_scope(|interp, s| {
            for i in 0..1000 {
                interp.with_handle_scope(|interp, inner| {
                    let text = format!("value-{i}");
                    let str_handle = interp.scoped_string(inner, &text).unwrap();
                    let obj = interp.scoped_object(inner).unwrap();
                    interp.scoped_set(inner, obj, "k", str_handle).unwrap();

                    // Force a scavenge with the handles live, then verify both
                    // the string content and the property read survived the
                    // relocation.
                    interp.collect_minor_tracing_runtime_roots();

                    let read_back = interp.scoped_get(inner, obj, "k").unwrap();
                    let content = interp
                        .escape_scoped(read_back)
                        .as_string(interp.gc_heap())
                        .expect("property value still a string")
                        .to_lossy_string(interp.gc_heap());
                    assert_eq!(content, text, "iteration {i} lost its string across gc");
                });
            }
            // The outer scope only holds the single opening frame after all
            // inner scopes truncated.
            assert_eq!(interp.handle_arena_len_for_test(), s.base);
        });
    }
}
