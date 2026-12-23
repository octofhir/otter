//! Session-owned strong and weak roots for a moving heap.
//!
//! # Contents
//! - [with_gc_session] lends a fresh isolate brand and two dense arenas.
//! - [GcSession] roots allocations before returning them.
//! - [Root] lends a payload for a read. [Weak] can acquire a new strong root.
//!
//! # Invariants
//! - The caller cannot import a bare offset, replace the heap or retain a
//!   root beyond its session. Even forgotten slots die with the arenas.
//! - Only the strong arena participates in marking and evacuation.
//! - Weak clones share one observation. The collector updates or clears
//!   each observation before reusing storage.
//!
//! # See also
//! - [crate::root_arena] for slot identity and [crate::handle] for locals.

#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::marker::PhantomData;

use crate::compressed::{Gc, RawGc};
use crate::root_arena::{RootArena, RootKey};
use crate::{ExtraRootSource, GcHeap, OutOfMemory, RootTrace, SafeTraceable};

type Brand<'iso> = PhantomData<fn(&'iso ()) -> &'iso ()>;

#[derive(Default)]
struct SessionRoots {
    strong: RefCell<RootArena<Cell<Gc<()>>>>,
    weak: RefCell<RootArena<Observation>>,
}

struct Observation {
    target: Cell<RawGc>,
    owners: Cell<usize>,
}

impl ExtraRootSource for SessionRoots {
    fn trace_extra_roots(&self, trace: &mut RootTrace<'_>) {
        for slot in self.strong.borrow().values() {
            trace.handle(slot);
        }
    }

    fn process_weak(&self, resolve: &mut dyn FnMut(RawGc) -> Option<RawGc>) {
        for slot in self.weak.borrow().values() {
            let target = slot.target.get();
            if !target.is_null() {
                slot.target.set(resolve(target).unwrap_or(RawGc::NULL));
            }
        }
    }
}

/// Enter one branded session. Arena ownership stays outside the callback,
/// so unwind and forgotten handles cannot leave a root installed in the heap.
pub fn with_gc_session<R>(
    heap: &mut GcHeap,
    f: impl for<'iso> FnOnce(GcSession<'iso, '_>) -> R,
) -> R {
    let roots = SessionRoots::default();
    GcHeap::with_extra_roots(
        heap,
        |heap| heap,
        &roots,
        |heap| {
            f(GcSession {
                heap,
                roots: &roots,
                brand: PhantomData,
            })
        },
    )
}

/// Exclusive allocation and collection access to one isolate.
pub struct GcSession<'iso, 'gc> {
    heap: &'gc mut GcHeap,
    roots: &'iso SessionRoots,
    brand: Brand<'iso>,
}

impl<'iso> GcSession<'iso, '_> {
    /// Allocate and publish a strong root before the next safepoint.
    pub fn alloc<T: SafeTraceable>(&mut self, value: T) -> Result<Root<'iso, T>, OutOfMemory> {
        let gc = self.heap.alloc(value)?;
        Ok(self.retain(gc.erase()))
    }

    /// Allocate a rooted old-generation body.
    pub fn alloc_old<T: SafeTraceable>(&mut self, value: T) -> Result<Root<'iso, T>, OutOfMemory> {
        let gc = self.heap.alloc_old(value)?;
        Ok(self.retain(gc.erase()))
    }

    fn retain<T>(&self, handle: Gc<()>) -> Root<'iso, T> {
        let key = self.roots.strong.borrow_mut().insert(Cell::new(handle));
        Root {
            roots: self.roots,
            key,
            brand: self.brand,
            ty: PhantomData,
        }
    }

    /// Collect the nursery, forwarding every live session root.
    pub fn collect_minor(&mut self) -> Result<(), OutOfMemory> {
        self.heap.collect_minor(crate::EmptyRoots)
    }

    /// Complete a full collection including weak processing.
    pub fn collect_full(&mut self) -> Result<(), OutOfMemory> {
        self.heap.collect_full(&mut |_| {})
    }
}

/// One independently released, typed strong slot.
pub struct Root<'iso, T> {
    roots: &'iso SessionRoots,
    key: RootKey,
    brand: Brand<'iso>,
    ty: PhantomData<fn(T) -> T>,
}

impl<'iso, T: SafeTraceable> Root<'iso, T> {
    pub(crate) fn raw(&self) -> RawGc {
        self.roots
            .strong
            .borrow()
            .get(self.key)
            .expect("live strong root")
            .get()
            .raw()
    }

    /// Read the current payload. The borrow cannot escape or span allocation.
    pub fn read<R>(&self, session: &GcSession<'iso, '_>, f: impl FnOnce(&T) -> R) -> R {
        session.heap.read_payload(Gc::from_session_root(self), f)
    }

    /// Observe this root without keeping it alive.
    #[must_use]
    pub fn downgrade(&self) -> Weak<'iso, T> {
        let key = self.roots.weak.borrow_mut().insert(Observation {
            target: Cell::new(self.raw()),
            owners: Cell::new(1),
        });
        Weak {
            roots: self.roots,
            key,
            brand: self.brand,
            ty: PhantomData,
        }
    }
}

impl<T> Drop for Root<'_, T> {
    fn drop(&mut self) {
        self.roots.strong.borrow_mut().remove(self.key);
    }
}

impl<T> std::fmt::Debug for Root<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Root").field("key", &self.key).finish()
    }
}

/// A shared weak observation in a single session.
pub struct Weak<'iso, T> {
    roots: &'iso SessionRoots,
    key: RootKey,
    brand: Brand<'iso>,
    ty: PhantomData<fn(T) -> T>,
}

impl<T> Clone for Weak<'_, T> {
    fn clone(&self) -> Self {
        let slots = self.roots.weak.borrow();
        let count = &slots.get(self.key).expect("live weak slot").owners;
        count.set(count.get().checked_add(1).expect("weak owner overflow"));
        Self {
            roots: self.roots,
            key: self.key,
            brand: self.brand,
            ty: PhantomData,
        }
    }
}

impl<T> Drop for Weak<'_, T> {
    fn drop(&mut self) {
        let mut slots = self.roots.weak.borrow_mut();
        let count = &slots.get(self.key).expect("live weak slot").owners;
        if count.get() == 1 {
            slots.remove(self.key);
        } else {
            count.set(count.get() - 1);
        }
    }
}

impl<'iso, T: SafeTraceable> Weak<'iso, T> {
    /// Acquire an independent strong root before returning a surviving target.
    #[must_use]
    pub fn upgrade(&self, session: &GcSession<'iso, '_>) -> Option<Root<'iso, T>> {
        let target = self.roots.weak.borrow().get(self.key)?.target.get();
        (!target.is_null()).then(|| session.retain(target.erase()))
    }
}

impl<T> std::fmt::Debug for Weak<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Weak").field("key", &self.key).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::OpaqueLeaf;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn upgrade_roots_before_return_and_follows_both_moves() {
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        with_gc_session(&mut heap, |mut session| {
            let original = session.alloc(OpaqueLeaf { payload: 94 }).unwrap();
            let weak = original.downgrade();
            let alias = weak.clone();
            drop(weak);
            let retained = alias.upgrade(&session).unwrap();
            drop(original);
            for _ in 0..2 {
                let before = retained.raw();
                session.collect_minor().unwrap();
                assert_ne!(before, retained.raw());
                assert_eq!(retained.read(&session, |leaf| leaf.payload), 94);
                assert_eq!(alias.upgrade(&session).unwrap().raw(), retained.raw());
            }
            session.collect_full().unwrap();
            assert_eq!(retained.read(&session, |leaf| leaf.payload), 94);
            drop(retained);
            session.collect_full().unwrap();
            assert!(alias.upgrade(&session).is_none());
            let other = session.alloc(OpaqueLeaf { payload: 95 }).unwrap();
            let young = other.downgrade();
            drop(other);
            session.collect_minor().unwrap();
            assert!(young.upgrade(&session).is_none());
            assert!(alias.upgrade(&session).is_none());
            drop(alias);
            drop(young);
            assert_eq!(session.roots.weak.borrow().values().len(), 0);
        });
    }

    #[test]
    fn dense_slots_survive_swap_removal_and_reuse_at_all_strides() {
        let mut heap = GcHeap::new().unwrap();
        for stride in 1..=16 {
            heap.set_gc_stress(stride, false);
            with_gc_session(&mut heap, |mut session| {
                let first = session.alloc(OpaqueLeaf { payload: 0 }).unwrap();
                let key = first.key;
                let second = session.alloc(OpaqueLeaf { payload: 1 }).unwrap();
                let weak = second.downgrade();
                drop(first);
                let third = session.alloc_old(OpaqueLeaf { payload: 2 }).unwrap();
                assert_eq!(third.key.index(), key.index());
                assert!(session.roots.strong.borrow().get(key).is_none());
                for payload in 3..36 {
                    let temp = session.alloc(OpaqueLeaf { payload }).unwrap();
                    assert_eq!(temp.read(&session, |leaf| leaf.payload), payload);
                }
                assert_eq!(second.read(&session, |leaf| leaf.payload), 1);
                assert_eq!(third.read(&session, |leaf| leaf.payload), 2);
                assert_eq!(weak.upgrade(&session).unwrap().raw(), second.raw());
            });
        }
    }

    #[test]
    fn forgotten_roots_end_with_the_session_even_on_unwind() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        struct Counted(Arc<AtomicUsize>);
        impl SafeTraceable for Counted {
            const TYPE_TAG: u8 = 0x88;
            fn trace_slots_safe(&mut self, _: &mut crate::BodyTracer<'_>) {}
        }
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let mut heap = GcHeap::new().unwrap();
        for unwind in [false, true] {
            let count = Arc::new(AtomicUsize::new(0));
            let result = catch_unwind(AssertUnwindSafe(|| {
                with_gc_session(&mut heap, |mut session| {
                    let root = session.alloc_old(Counted(count.clone())).unwrap();
                    std::mem::forget(root);
                    session.collect_full().unwrap();
                    assert_eq!(count.load(Ordering::Relaxed), 0);
                    if unwind {
                        panic!("leave session");
                    }
                });
            }));
            assert_eq!(result.is_err(), unwind);
            heap.collect_full(&mut |_| {}).unwrap();
            assert_eq!(count.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn branded_shapes_stay_isolate_local() {
        static_assertions::assert_not_impl_any!(GcSession<'static, 'static>: Send, Sync);
        static_assertions::assert_not_impl_any!(Root<'static, OpaqueLeaf>: Send, Sync);
        static_assertions::assert_not_impl_any!(Weak<'static, OpaqueLeaf>: Send, Sync);
    }
}
