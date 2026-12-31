//! Typed local roots for a moving collector and persistent session handles.
//!
//! # Contents
//! - [HandleStack] owns a contiguous range of strong handles.
//! - [HandleScope] bounds each [Local] by a borrow of the scope.
//! - [EscapableHandleScope] reserves one parent slot for a nested result.
//! - Session roots live in separate arenas owned by [crate::branded].
//!
//! # Invariants
//! - The heap owns the stack. Dropping it closes all surviving scopes.
//! - Only the current scope appends slots. Closing an outer scope early
//!   defers truncation until the last nested scope closes.
//! - Marking borrows the live slice read-only. Relocation exclusively borrows
//!   the same slice. No slot address escapes into a local or collector callback.
//! - A local cannot outlive its scope. Clones share its slot.
//! - [Local::read] and [Local::update] reload that slot under a borrow of its issuing heap.
//! - [Local::store_field] validates both roots before mutation and owns the barrier.
//!
//! # See also
//! - [crate::branded] for roots held beyond a local operation.
//! - [crate::root_arena] for independently released root keys.

#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::rc::Rc;

use crate::RootStorage;
use crate::compressed::{Gc, RawGc};

// Empty heaps allocate no slot buffer. Truncation keeps the high-water
// capacity for the next scope, including after large argument lists.
struct StackState {
    live: Cell<bool>,
    depth: Cell<usize>,
    words: RefCell<Vec<Gc<()>>>,
    // Only used when an outer scope is explicitly dropped before its child.
    closed: RefCell<Vec<(usize, usize)>>,
}

impl StackState {
    #[inline]
    fn close(&self, depth: usize, base: usize) {
        if depth != self.depth.get() {
            self.closed.borrow_mut().push((depth, base));
            return;
        }
        self.words.borrow_mut().truncate(base);
        self.depth.set(depth - 1);
        if !self.closed.borrow().is_empty() {
            self.finish_deferred();
        }
    }

    #[cold]
    fn finish_deferred(&self) {
        let mut closed = self.closed.borrow_mut();
        while let Some(index) = closed.iter().position(|&(d, _)| d == self.depth.get()) {
            let (depth, base) = closed.swap_remove(index);
            self.words.borrow_mut().truncate(base);
            self.depth.set(depth - 1);
        }
    }
}

/// Heap-owned stack of roots. Scopes share the storage so moving the heap
/// cannot invalidate a stack address.
pub struct HandleStack(Rc<StackState>);

impl HandleStack {
    pub(crate) fn new() -> Self {
        Self(Rc::new(StackState {
            live: Cell::new(true),
            depth: Cell::new(0),
            words: RefCell::default(),
            closed: RefCell::default(),
        }))
    }

    /// Live slots, including reserved escape slots.
    pub fn len(&self) -> usize {
        self.0.words.borrow().len()
    }

    /// Whether the stack has no live slots.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl RootStorage for HandleStack {
    fn mark(&self, visit: &mut dyn FnMut(crate::GcEdge)) {
        for handle in self.0.words.borrow().iter() {
            handle.mark(visit);
        }
    }

    fn relocate(&mut self, pass: &mut crate::RootRelocator<'_>) {
        for handle in self.0.words.borrow_mut().iter_mut() {
            handle.relocate_root(pass);
        }
    }
}

impl Drop for HandleStack {
    fn drop(&mut self) {
        self.0.live.set(false);
    }
}

/// A saved offset cannot become a fresh root through the scope API.
///
/// ```compile_fail,E0624
/// use otter_gc::{Gc, HandleScope};
/// fn invalid(scope: &HandleScope, stale: Gc<()>) {
///     scope.local(stale);
/// }
/// ```
///
/// Open a range of roots. The heap may allocate and collect while the
/// scope exists. A local borrows this scope, so it cannot survive closure.
///
/// ```compile_fail
/// use otter_gc::{GcHeap, HandleScope, test_support::OpaqueLeaf};
/// let mut heap = GcHeap::new().unwrap();
/// let stale = {
///     let scope = HandleScope::new(heap.handle_stack());
///     scope.alloc(&mut heap, OpaqueLeaf { payload: 42 }).unwrap()
/// };
/// let _ = stale.borrow(&heap);
/// ```
pub struct HandleScope {
    stack: Rc<StackState>,
    depth: usize,
    base: usize,
}

impl HandleScope {
    /// Enter a new scope, releasing the heap borrow immediately.
    #[inline]
    pub fn new(stack: &HandleStack) -> Self {
        Self::open(&stack.0)
    }

    #[inline]
    fn open(stack: &Rc<StackState>) -> Self {
        let depth = stack
            .depth
            .get()
            .checked_add(1)
            .expect("handle nesting exhausted");
        stack.depth.set(depth);
        Self {
            stack: stack.clone(),
            depth,
            base: stack.words.borrow().len(),
        }
    }

    #[inline(always)]
    pub(crate) fn belongs_to(&self, heap: &crate::GcHeap) -> bool {
        Rc::ptr_eq(&self.stack, &heap.handle_stack().0)
    }

    #[inline(always)]
    fn push(&self, handle: Gc<()>) -> usize {
        assert!(self.stack.live.get(), "handle heap was dropped");
        assert_eq!(
            self.stack.depth.get(),
            self.depth,
            "root in the innermost scope"
        );
        let mut words = self.stack.words.borrow_mut();
        let idx = words.len();
        words.push(handle);
        idx
    }

    fn check_allocation(&self, heap: &crate::GcHeap) {
        assert!(self.belongs_to(heap), "foreign handle scope");
        assert_eq!(
            self.stack.depth.get(),
            self.depth,
            "allocate in the innermost scope"
        );
    }

    /// Allocate and root in one operation. No unrooted return value can
    /// be retained across another allocation. Check the scope before GC.
    #[inline]
    pub fn alloc<T: crate::SafeTraceable>(
        &self,
        heap: &mut crate::GcHeap,
        value: T,
    ) -> Result<Local<'_, T>, crate::OutOfMemory> {
        self.check_allocation(heap);
        Ok(self.local(heap.alloc(value)?))
    }

    /// Allocate directly in old space and publish its strong slot before returning.
    #[inline]
    pub fn alloc_old<T: crate::SafeTraceable>(
        &self,
        heap: &mut crate::GcHeap,
        value: T,
    ) -> Result<Local<'_, T>, crate::OutOfMemory> {
        self.check_allocation(heap);
        Ok(self.local(heap.alloc_old(value)?))
    }

    /// Allocate a zeroed tail and root the cell before the next safepoint.
    #[inline]
    pub fn alloc_trailing<T: crate::SafeTraceable>(
        &self,
        heap: &mut crate::GcHeap,
        value: T,
        extra_bytes: usize,
    ) -> Result<Local<'_, T>, crate::OutOfMemory> {
        self.check_allocation(heap);
        Ok(self.local(heap.alloc_trailing_with_roots(value, extra_bytes, &mut |_| {})?))
    }

    /// Allocate a rooted variable-size cell directly in old space.
    #[inline]
    pub fn alloc_old_trailing<T: crate::SafeTraceable>(
        &self,
        heap: &mut crate::GcHeap,
        value: T,
        extra_bytes: usize,
    ) -> Result<Local<'_, T>, crate::OutOfMemory> {
        self.check_allocation(heap);
        Ok(self.local(heap.alloc_old_trailing_with_roots(value, extra_bytes, &mut |_| {})?))
    }

    /// Apply allocation-site placement to a fixed-size rooted cell.
    #[inline]
    pub fn alloc_at_site<T: crate::SafeTraceable>(
        &self,
        heap: &mut crate::GcHeap,
        value: T,
        placement: crate::SitePlacement,
    ) -> Result<Local<'_, T>, crate::OutOfMemory> {
        self.check_allocation(heap);
        Ok(
            self.local(heap.alloc_trailing_at_site_with_roots_initialized(
                value,
                0,
                placement,
                &mut |_| {},
                |_, _| {},
            )?),
        )
    }

    /// Reserve a typed empty slot without importing an offset.
    #[inline]
    pub fn null<T: ?Sized>(&self) -> Local<'_, T> {
        self.local(Gc::null())
    }

    /// Copy a traced slot into the innermost scope. Both scopes must
    /// belong to the same live heap. No object address escapes.
    #[inline]
    pub fn duplicate<T: ?Sized>(&self, source: &Local<'_, T>) -> Local<'_, T> {
        assert!(
            Rc::ptr_eq(&self.stack, &source.scope.stack),
            "foreign handle scope"
        );
        let word = self.stack.words.borrow()[source.idx];
        Local {
            idx: self.push(word),
            scope: self,
            _t: PhantomData,
        }
    }

    /// A bare offset cannot prove identity after address reuse.
    #[inline]
    pub(crate) fn local<T: ?Sized>(&self, gc: Gc<T>) -> Local<'_, T> {
        Local {
            idx: self.push(gc.erase()),
            scope: self,
            _t: PhantomData,
        }
    }
}

impl Drop for HandleScope {
    #[inline]
    fn drop(&mut self) {
        self.stack.close(self.depth, self.base);
    }
}

/// A child scope with a single result slot in its borrowed parent.
///
/// ```
/// use otter_gc::{EscapableHandleScope, GcHeap, HandleScope, test_support::OpaqueLeaf};
/// let mut heap = GcHeap::new().unwrap();
/// let parent = HandleScope::new(heap.handle_stack());
/// let escaped = {
///     let child = EscapableHandleScope::new(&parent);
///     let local = child.alloc(&mut heap, OpaqueLeaf { payload: 94 }).unwrap();
///     child.escape(&local)
/// };
/// assert_eq!(escaped.read(&heap, |leaf| leaf.payload), 94);
/// ```
pub struct EscapableHandleScope<'parent> {
    scope: HandleScope,
    parent: &'parent HandleScope,
    escape_idx: usize,
    escaped: Cell<bool>,
}

impl std::ops::Deref for EscapableHandleScope<'_> {
    type Target = HandleScope;

    fn deref(&self) -> &HandleScope {
        &self.scope
    }
}

impl<'parent> EscapableHandleScope<'parent> {
    /// Reserve a slot in an active parent before opening its child.
    pub fn new(parent: &'parent HandleScope) -> Self {
        let escape_idx = parent.push(Gc::null());
        Self {
            scope: HandleScope::open(&parent.stack),
            parent,
            escape_idx,
            escaped: Cell::new(false),
        }
    }

    /// Publish one of this child's roots in the parent.
    ///
    /// # Panics
    /// Rejects a second escape and a local from another scope.
    pub fn escape<T: ?Sized>(&self, local: &Local<'_, T>) -> Local<'parent, T> {
        assert!(
            std::ptr::eq(local.scope, &self.scope),
            "foreign escape slot"
        );
        assert!(
            !self.escaped.replace(true),
            "EscapableHandleScope::escape called twice"
        );
        let handle = Gc::from_local(local).erase();
        self.parent.stack.words.borrow_mut()[self.escape_idx] = handle;
        Local {
            idx: self.escape_idx,
            scope: self.parent,
            _t: PhantomData,
        }
    }
}

/// Typed root that borrows its issuing scope and preserves the exact payload type.
///
/// ```compile_fail
/// use otter_gc::Local;
/// fn change_type<'s>(root: Local<'s, fn(&u8)>) -> Local<'s, fn(&'static u8)> {
///     root
/// }
/// ```
pub struct Local<'gc, T: ?Sized> {
    idx: usize,
    scope: &'gc HandleScope,
    _t: PhantomData<Gc<T>>,
}

impl<T: crate::SafeTraceable> Local<'_, T> {
    /// Read the current body even after relocation. The heap cannot be
    /// collected or mutated while the callback borrows the payload.
    ///
    /// # Panics
    /// The scope must belong to this heap and the slot must be non-null.
    ///
    /// ```compile_fail,E0502
    /// use otter_gc::{GcHeap, HandleScope, EmptyRoots, test_support::OpaqueLeaf};
    /// let mut heap = GcHeap::new().unwrap();
    /// let scope = HandleScope::new(heap.handle_stack());
    /// let local = scope.alloc(&mut heap, OpaqueLeaf { payload: 1 }).unwrap();
    /// local.read(&heap, |body| {
    ///     heap.collect_minor(EmptyRoots).unwrap();
    ///     body.payload
    /// });
    /// ```
    #[inline]
    pub fn read<R>(&self, heap: &crate::GcHeap, f: impl FnOnce(&T) -> R) -> R {
        self.borrow(heap).read(f)
    }

    /// Reload and check the slot once for a sequence of noncollecting reads.
    /// Dropping the scope or mutating the heap requires ending this borrow.
    ///
    /// ```compile_fail,E0382
    /// use otter_gc::{GcHeap, HandleScope, Gc, test_support::OpaqueLeaf};
    /// let heap = GcHeap::new().unwrap();
    /// let scope = HandleScope::new(heap.handle_stack());
    /// let local = scope.null::<OpaqueLeaf>();
    /// drop(heap);
    /// let _ = local.borrow(&heap);
    /// ```
    ///
    /// ```compile_fail,E0308
    /// use otter_gc::{Gc, GcHeap, Local, test_support::OpaqueLeaf};
    /// fn save(local: &Local<'_, OpaqueLeaf>, heap: &GcHeap) -> Gc<OpaqueLeaf> {
    ///     local.borrow(heap)
    /// }
    /// ```
    #[inline]
    pub fn borrow<'a>(&'a self, heap: &'a crate::GcHeap) -> crate::GcRef<'a, T> {
        crate::GcRef::from_local(heap, self)
    }

    /// Pin this slot exclusively. The pin cannot be reused after collection.
    #[inline]
    pub fn borrow_mut<'h>(&self, heap: &'h mut crate::GcHeap) -> crate::GcMut<'h, T> {
        crate::GcMut::from_local(heap, self)
    }

    /// Edit one primitive field without exposing the whole payload.
    #[inline]
    pub fn update<F: crate::Scalar, R>(
        &self,
        heap: &mut crate::GcHeap,
        field: crate::GcField<T, F>,
        f: impl FnOnce(&mut F) -> R,
    ) -> R {
        self.borrow_mut(heap).update(field, f)
    }

    /// Replace the whole isolate root when it consists of just this handle.
    #[inline]
    pub fn store_as_root(&self, heap: &mut crate::GcHeap) {
        *heap.isolate_roots_mut::<Gc<T>>() = self.checked_edge(heap);
    }

    /// Write the current handle directly into the heap's traced isolate
    /// roots. The selector must choose the field of the installed root set.
    /// Like [crate::GcHeap::isolate_roots_mut], this initializes a missing
    /// root set and rejects a conflicting layout.
    ///
    /// ```compile_fail,E0308
    /// use otter_gc::{Gc, GcHeap, Local, test_support::OpaqueLeaf};
    /// fn leak(root: &Local<'_, OpaqueLeaf>, heap: &mut GcHeap) -> Gc<OpaqueLeaf> {
    ///     root.store_as_root(heap)
    /// }
    /// ```
    #[inline]
    pub fn store_root<R: crate::RootStorage + Default>(
        &self,
        heap: &mut crate::GcHeap,
        field: crate::GcField<R, Gc<T>>,
    ) {
        let edge = self.checked_edge(heap);
        *field.select(heap.isolate_roots_mut::<R>()) = edge;
    }

    /// Replace one traced field and record its barrier in the same heap
    /// borrow. [crate::gc_field!] selects the destination after both roots
    /// have been validated.
    ///
    /// The destination may be in separately allocated storage owned by the
    /// parent. The barrier always remembers the parent, not the field address.
    #[inline]
    pub fn store_field<U: crate::SafeTraceable>(
        &self,
        heap: &mut crate::GcHeap,
        source: &Local<'_, U>,
        field: crate::GcField<T, impl crate::EdgeSlot<U>>,
    ) {
        self.borrow_mut(heap).store_field(source, field);
    }

    /// Publish a nullable edge in an optional field. A null root clears it.
    /// The selector has the same contract as [Self::store_field].
    #[inline]
    pub fn store_optional<U: crate::SafeTraceable>(
        &self,
        heap: &mut crate::GcHeap,
        source: &Local<'_, U>,
        field: crate::GcField<T, Option<Gc<U>>>,
    ) {
        self.borrow_mut(heap).store_optional(source, field);
    }

    #[inline]
    pub(crate) fn checked_edge(&self, heap: &crate::GcHeap) -> Gc<T> {
        let handle = self.load(heap);
        if !handle.is_null() {
            heap.check_local_target::<T>(handle.raw());
        }
        handle
    }

    #[inline]
    pub(crate) fn current(&self, heap: &crate::GcHeap) -> Gc<T> {
        let current = self.load(heap);
        heap.check_local_target::<T>(current.raw());
        current
    }
}

impl<T: ?Sized> Local<'_, T> {
    #[inline]
    fn check_stack(&self, heap: &crate::GcHeap) {
        assert!(self.scope.belongs_to(heap), "foreign handle scope");
    }

    #[inline]
    pub(crate) fn load(&self, heap: &crate::GcHeap) -> Gc<T> {
        self.check_stack(heap);
        Gc::from_local(self)
    }

    /// Compressed representation for collector code.
    #[inline(always)]
    pub(crate) fn raw(&self) -> RawGc {
        assert!(self.scope.stack.live.get(), "handle heap was dropped");
        self.scope.stack.words.borrow()[self.idx].raw()
    }
}

/// Engine boundary for writing compressed edges into traced storage.
/// A copied edge is not a root. Reload from the slot after every safepoint.
/// Ordinary payload access uses [Local::borrow], [Local::read] or [Local::update].
pub trait LocalTransfer<T> {
    /// Fill a full-width VM cell word with a non-null root's current address.
    /// Validate the issuing stack and target before touching the destination.
    /// The caller must trace that word before any further collection.
    fn store_address(&self, heap: &crate::GcHeap, destination: &mut u64);

    /// Fill a VM root word or receiver slot outside a managed object.
    /// Its owner must enroll the destination before the next safepoint.
    fn store_into(&self, heap: &crate::GcHeap, destination: &mut Gc<T>);

    /// Check the issuing stack and target heap before transferring an edge.
    /// Null edges are allowed in optional fields.
    fn for_store(&self, heap: &crate::GcHeap) -> Gc<T>;
}

impl<T: crate::SafeTraceable> LocalTransfer<T> for Local<'_, T> {
    #[inline]
    fn store_address(&self, heap: &crate::GcHeap, destination: &mut u64) {
        self.check_stack(heap);
        let raw = self.raw();
        heap.check_local_target::<T>(raw);
        *destination = raw.as_header_ptr().addr() as u64;
    }

    #[inline]
    fn store_into(&self, heap: &crate::GcHeap, destination: &mut Gc<T>) {
        *destination = self.checked_edge(heap);
    }

    #[inline]
    fn for_store(&self, heap: &crate::GcHeap) -> Gc<T> {
        self.checked_edge(heap)
    }
}

impl<T: ?Sized> Clone for Local<'_, T> {
    fn clone(&self) -> Self {
        Self {
            idx: self.idx,
            scope: self.scope,
            _t: PhantomData,
        }
    }
}

impl<T: ?Sized> std::fmt::Debug for Local<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Local")
            .field("idx", &self.idx)
            .field("offset", &format_args!("0x{:x}", self.raw().0))
            .finish()
    }
}

#[test]
fn unpublished_offsets_cannot_be_transferred_after_evacuation_or_between_heaps() {
    use crate::{EmptyRoots, GcHeap, test_support::OpaqueLeaf};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    let mut heap = GcHeap::new().unwrap();
    let mut other = GcHeap::new().unwrap();
    let outer = HandleScope::new(heap.handle_stack());
    let leaf = outer.alloc(&mut heap, OpaqueLeaf { payload: 1 }).unwrap();
    let saved = leaf.for_store(&heap);
    heap.collect_minor(EmptyRoots).unwrap();
    let foreign = other.alloc(OpaqueLeaf { payload: 2 }).unwrap();
    for edge in [saved, foreign] {
        // Inject a corrupt internal slot and discard it before any scan.
        let inner = HandleScope::new(heap.handle_stack());
        let invalid = inner.local(edge);
        let mut ran = false;
        assert!(catch_unwind(AssertUnwindSafe(|| invalid.for_store(&heap))).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| invalid.read(&heap, |_| ran = true))).is_err());
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _pin = invalid.borrow_mut(&mut heap);
                ran = true;
            }))
            .is_err()
        );
        assert!(!ran);
    }
    assert!(outer.null::<OpaqueLeaf>().for_store(&heap).is_null());
    assert_eq!(leaf.read(&heap, |body| body.payload), 1);
}
