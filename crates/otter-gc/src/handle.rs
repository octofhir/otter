//! Typed local roots for a moving collector and persistent session handles.
//!
//! # Contents
//! - [HandleStack] owns collector-writable root words.
//! - [HandleScope] bounds each [Local] by a borrow of the scope.
//! - [EscapableHandleScope] reserves one parent slot for a nested result.
//! - Global handles use separate dense strong and weak tables.
//!
//! # Invariants
//! - The heap owns the stack. Dropping it closes all surviving scopes.
//! - Only the current scope appends slots. Closing an outer scope early
//!   defers truncation until the last nested scope closes.
//! - Moving GC writes the low-level root words only during a pause.
//! - A local cannot outlive its scope. Clones share its slot.
//!
//! # See also
//! - [crate::branded] for roots held beyond a local operation.
//! - [crate::root_arena] for independently released root keys.

use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::rc::Rc;

use crate::compressed::{Gc, RawGc};

// The common case fits in one allocation with the stack header. Larger
// scopes keep their overflow capacity for the next operation.
const INLINE: usize = 64;

struct StackState {
    live: Cell<bool>,
    top: Cell<usize>,
    depth: Cell<usize>,
    words: [Cell<RawGc>; INLINE],
    overflow: RefCell<Vec<Cell<RawGc>>>,
    // Only used when an outer scope is explicitly dropped before its child.
    closed: RefCell<Vec<(usize, usize)>>,
}

impl StackState {
    #[inline]
    fn write(&self, index: usize, raw: RawGc) {
        if let Some(slot) = self.words.get(index) {
            slot.set(raw);
        } else {
            self.write_overflow(index - INLINE, raw);
        }
    }

    #[cold]
    fn read_overflow(&self, index: usize) -> RawGc {
        self.overflow.borrow()[index].get()
    }

    #[cold]
    fn write_overflow(&self, index: usize, raw: RawGc) {
        let mut overflow = self.overflow.borrow_mut();
        if index == overflow.len() {
            overflow.push(Cell::new(raw));
        } else {
            overflow[index].set(raw);
        }
    }

    #[inline]
    fn close(&self, depth: usize, base: usize) {
        if depth != self.depth.get() {
            self.closed.borrow_mut().push((depth, base));
            return;
        }
        self.top.set(base);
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
            self.top.set(base);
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
            top: Cell::new(0),
            depth: Cell::new(0),
            words: std::array::from_fn(|_| Cell::new(RawGc::NULL)),
            overflow: RefCell::default(),
            closed: RefCell::default(),
        }))
    }

    pub(crate) fn visit_slots(&self, visitor: &mut dyn FnMut(*mut RawGc)) {
        let count = self.len();
        for entry in &self.0.words[..count.min(INLINE)] {
            visitor(entry.as_ptr());
        }
        if count > INLINE {
            for entry in &self.0.overflow.borrow()[..count - INLINE] {
                visitor(entry.as_ptr());
            }
        }
    }

    /// Live slots, including reserved escape slots.
    pub fn len(&self) -> usize {
        self.0.top.get()
    }

    /// Whether the stack has no live slots.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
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
            base: stack.top.get(),
        }
    }

    #[inline(always)]
    fn push(&self, raw: RawGc) -> usize {
        assert!(self.stack.live.get(), "handle heap was dropped");
        assert_eq!(
            self.stack.depth.get(),
            self.depth,
            "root in the innermost scope"
        );
        let idx = self.stack.top.get();
        self.stack.write(idx, raw);
        self.stack.top.set(idx + 1);
        idx
    }

    /// Root a typed value until this scope closes. Allocate new handles in
    /// the innermost scope. Outer handles stay readable in nested scopes.
    #[inline]
    pub fn local<T: ?Sized>(&self, gc: Gc<T>) -> Local<'_, T> {
        Local {
            idx: self.push(gc.raw()),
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
        let escape_idx = parent.push(RawGc::NULL);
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
        let raw = local.raw();
        self.parent.stack.write(self.escape_idx, raw);
        Local {
            idx: self.escape_idx,
            scope: self.parent,
            _t: PhantomData,
        }
    }
}

/// Typed root that borrows its issuing scope.
pub struct Local<'gc, T: ?Sized> {
    idx: usize,
    scope: &'gc HandleScope,
    _t: PhantomData<&'gc T>,
}

impl<T: ?Sized> Local<'_, T> {
    /// Reload the current handle after any intervening collection.
    #[inline]
    pub fn get(&self) -> Gc<T> {
        // SAFETY: this slot belongs to the borrowed scope, contains this T
        // and has been updated by each moving collection.
        unsafe { self.raw().cast() }
    }

    /// Compressed representation for collector code.
    #[doc(hidden)]
    #[inline(always)]
    pub fn raw(&self) -> RawGc {
        assert!(self.scope.stack.live.get(), "handle heap was dropped");
        if let Some(slot) = self.scope.stack.words.get(self.idx) {
            slot.get()
        } else {
            self.scope.stack.read_overflow(self.idx - INLINE)
        }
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

/// The table owns only slot metadata and compressed words. Its lifetime
/// is independent of the heap address. A handle can always release its slot.
type Slots = std::rc::Rc<std::cell::RefCell<crate::root_arena::RootArena<std::cell::Cell<RawGc>>>>;

pub(crate) struct GlobalHandle<T: ?Sized> {
    key: crate::root_arena::RootKey,
    slots: Slots,
    _t: PhantomData<*const T>,
}

impl<T: ?Sized> GlobalHandle<T> {
    pub(crate) fn raw(&self) -> RawGc {
        self.slots
            .borrow()
            .get(self.key)
            .expect("owned root slot")
            .get()
    }

    pub(crate) fn get(&self, table: &GlobalHandleTable) -> Gc<T> {
        assert!(
            table
                .strong
                .get()
                .is_some_and(|slots| std::rc::Rc::ptr_eq(slots, &self.slots)),
            "root belongs to another heap"
        );
        // SAFETY: the strong slot holds this T and participates in every move.
        unsafe { self.raw().cast() }
    }

    pub(crate) fn upgrade(&self, table: &GlobalHandleTable) -> Option<Gc<T>> {
        if !std::rc::Rc::ptr_eq(table.weak.get()?, &self.slots) {
            return None;
        }
        let raw = self.raw();
        // SAFETY: both collectors update or clear this weak T before reuse.
        (!raw.is_null()).then(|| unsafe { raw.cast() })
    }
}

impl<T: ?Sized> Drop for GlobalHandle<T> {
    fn drop(&mut self) {
        self.slots.borrow_mut().remove(self.key);
    }
}

/// Separate dense tables prevent weak entries from joining strong marking.
/// Heaps that do not use branded handles allocate neither table.
#[derive(Default)]
pub(crate) struct GlobalHandleTable {
    strong: std::cell::OnceCell<Slots>,
    weak: std::cell::OnceCell<Slots>,
}

impl GlobalHandleTable {
    fn insert<T: ?Sized>(table: &std::cell::OnceCell<Slots>, gc: Gc<T>) -> GlobalHandle<T> {
        let slots = table.get_or_init(Slots::default);
        let key = slots.borrow_mut().insert(std::cell::Cell::new(gc.raw()));
        GlobalHandle {
            key,
            slots: slots.clone(),
            _t: PhantomData,
        }
    }

    pub(crate) fn create<T: ?Sized>(&self, gc: Gc<T>) -> GlobalHandle<T> {
        Self::insert(&self.strong, gc)
    }

    pub(crate) fn weak<T: ?Sized>(&self, gc: Gc<T>) -> GlobalHandle<T> {
        Self::insert(&self.weak, gc)
    }

    pub(crate) fn visit_slots(&self, visitor: &mut dyn FnMut(*mut RawGc)) {
        if let Some(slots) = self.strong.get() {
            for word in slots.borrow().values() {
                if !word.get().is_null() {
                    visitor(word.as_ptr());
                }
            }
        }
    }

    pub(crate) fn process_weak(&self, resolve: &mut dyn FnMut(RawGc) -> Option<RawGc>) {
        if let Some(slots) = self.weak.get() {
            for word in slots.borrow().values() {
                if !word.get().is_null() {
                    word.set(resolve(word.get()).unwrap_or(RawGc::NULL));
                }
            }
        }
    }
}
