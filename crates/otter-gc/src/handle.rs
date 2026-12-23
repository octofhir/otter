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

/// Open a range of roots. The heap may allocate and collect while the
/// scope exists. A local borrows this scope, so it cannot survive closure.
///
/// ```compile_fail
/// use otter_gc::{GcHeap, HandleScope, test_support::OpaqueLeaf};
/// let mut heap = GcHeap::new().unwrap();
/// let gc = heap.alloc(OpaqueLeaf { payload: 42 }).unwrap();
/// let stale = {
///     let scope = HandleScope::new(heap.handle_stack());
///     scope.local(gc)
/// };
/// let _ = stale.get();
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

    /// Root a typed value until this scope closes. Allocate new handles in
    /// the innermost scope. Outer handles stay readable in nested scopes.
    #[inline]
    pub fn local<T: ?Sized>(&self, gc: Gc<T>) -> Local<'_, T> {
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
/// let gc = heap.alloc(OpaqueLeaf { payload: 94 }).unwrap();
/// let parent = HandleScope::new(heap.handle_stack());
/// let escaped = {
///     let child = EscapableHandleScope::new(&parent);
///     let local = child.local(gc);
///     child.escape(&local)
/// };
/// assert_eq!(escaped.get().offset(), gc.offset());
/// ```
pub struct EscapableHandleScope<'parent> {
    scope: HandleScope,
    parent: &'parent HandleScope,
    escape_idx: usize,
    escaped: Cell<bool>,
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

    /// Root a temporary until the nested scope closes.
    pub fn local<T: ?Sized>(&self, gc: Gc<T>) -> Local<'_, T> {
        self.scope.local(gc)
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
        let handle = local.get().erase();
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

impl<T: ?Sized> Local<'_, T> {
    /// Reload the current handle after any intervening collection.
    #[inline]
    pub fn get(&self) -> Gc<T> {
        Gc::from_local(self)
    }

    /// Compressed representation for collector code.
    #[doc(hidden)]
    #[inline(always)]
    pub fn raw(&self) -> RawGc {
        assert!(self.scope.stack.live.get(), "handle heap was dropped");
        self.scope.stack.words.borrow()[self.idx].raw()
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
