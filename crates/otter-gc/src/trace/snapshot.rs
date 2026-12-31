//! Borrowed atomic reads during marking and nursery copy scans.
//!
//! # Contents
//! - [scan_copy] accepts only fully traced copies without nursery edges.
//! - [Sampled] rejects nursery edges before touching their headers.
//! - [ConcurrentSnapshot] selects published fields and tail lengths.
//! - [AtomicField] and [AtomicPrefix] authorize one pinned projection each.
//! - [ConcurrentSnapshot::tagged_words] samples a locked initialized bank.
//! - [ConcurrentSnapshot::handle] reads only a direct, typed compressed field.
//! - [ConcurrentSnapshot::initialized_words] scans exactly the physical word bank.
//! - [SnapshotWord] fixes the atomic width and ordering of each scalar load.
//! - [Field] binds each fixed projection to its payload and load width.
//!
//! # Invariants
//! - A reader never borrows the mutator's whole payload or receives its address.
//! - During concurrent marking a fixed handle load holds the same lock as
//!   an exclusive Rust edit. During evacuation a unique ticket owns the copy.
//!   Native stores publish those edges as aligned atomic-width words.
//! - Tail owners certify initialization independently of the fixed-field types.
//! - No atomic reference or mutable access crosses the snapshot boundary.
//!
//! # See also
//! - [super::SafeTraceable::trace_concurrent_snapshot]
//! - [super::cell] projects each grant without borrowing the enclosing payload.

use super::{Gray, SafeTraceable, TraceBody};
use crate::compressed::RawGc;
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

impl<'a> crate::marking::PendingSnapshot<'a> {
    /// Bind the reader before claiming black. Missing or stopped-only
    /// registrations defer to the pause. The reader only emits gray tickets.
    #[inline]
    pub(crate) fn reader(self) -> Option<impl FnOnce(&mut Vec<Gray>) -> bool + 'a> {
        let (table, body) = self.into_parts();
        let header = body.header();
        let layout = table.layouts[header.type_tag() as usize]?;
        let read = layout.concurrent?;
        assert!(
            header.size_bytes() as usize >= layout.minimum_bytes,
            "registered snapshot payload with invalid extent"
        );
        Some(move |local: &mut Vec<Gray>| {
            read(super::RegisteredSnapshot { body, layout }, &mut |edge| {
                if let Some(child) =
                    Sampled::new(body, edge).and_then(|edge| edge.with_old(|target| target.shade()))
                {
                    local.push(child);
                }
            })
        })
    }
}

impl crate::heap::scavenger::ScanGrant<'_, '_> {
    /// The ticket owns a new copy. Do not borrow a thread-local payload
    /// or expose any mutable slot while deciding whether it needs repair.
    #[inline]
    pub(crate) fn scan_copy(self) -> Option<usize> {
        let (table, body) = self.into_parts();
        let header = body.header();
        let layout = table.layouts[header.type_tag() as usize]?;
        let scan = layout.copy_snapshot?;
        assert!(header.size_bytes() as usize >= layout.minimum_bytes);
        scan(super::RegisteredSnapshot {
            body: &body,
            layout,
        })
    }
}

/// Only the evacuation winner's ticket visits this copy. There is no
/// concurrent mutator, and shared or layout-locked banks cannot opt in.
/// A nursery edge requires the collector's full visitor, even when it
/// already has a forwarding address. Never commit a partial scan.
pub(super) fn scan_copy<T: SafeTraceable>(
    registered: super::RegisteredSnapshot<'_>,
) -> Option<usize> {
    let super::RegisteredSnapshot { body, layout } = registered;
    assert_eq!(layout.ty, std::any::TypeId::of::<T>());
    let snapshot = ConcurrentSnapshot {
        body,
        ty: std::marker::PhantomData,
    };
    if !T::COPY_SNAPSHOT?(&snapshot) {
        return None;
    }
    let mut slots = 0;
    let mut old = true;
    let complete = T::trace_concurrent_snapshot(snapshot, &mut |edge| {
        if let Some(target) = Sampled::new(body, edge) {
            slots += 1;
            old &= target.with_old(|_| Some(())).is_some();
        }
    });
    (complete && old).then_some(slots)
}

/// Only the registered reader can issue a
/// sample. The owning cell keeps the marking job alive through resolution.
pub(super) struct Sampled<'a> {
    target: crate::GcEdge,
    _owner: &'a TraceBody<'a>,
}

impl<'a> Sampled<'a> {
    #[inline(always)]
    fn new(owner: &'a TraceBody<'a>, raw: RawGc) -> Option<Self> {
        Some(Self {
            target: crate::GcEdge::from_raw(raw)?,
            _owner: owner,
        })
    }
    #[inline(always)]
    pub(super) fn raw(&self) -> RawGc {
        self.target.raw()
    }
}

mod private {
    pub trait Sealed {}
    // In particular, arbitrary AtomicU32 values cannot mint RawGc.
    pub struct Published;
    impl Sealed for u8 {}
    impl Sealed for u32 {}
    impl Sealed for u64 {}
    impl Sealed for super::RawGc {}
}

/// A scalar load supported by [ConcurrentSnapshot]. Byte discriminants
/// acquire the layout publication. Handles and full value words are
/// sampled once at their native width.
pub trait SnapshotWord: private::Sealed + Sized {
    #[doc(hidden)]
    type Atomic;
    #[doc(hidden)]
    fn load(word: &Self::Atomic, _: private::Published) -> Self;
}

impl SnapshotWord for u8 {
    type Atomic = AtomicU8;
    #[inline]
    fn load(word: &AtomicU8, _: private::Published) -> Self {
        word.load(Ordering::Acquire)
    }
}

impl SnapshotWord for u32 {
    type Atomic = AtomicU32;
    #[inline]
    fn load(word: &AtomicU32, _: private::Published) -> Self {
        word.load(Ordering::Relaxed)
    }
}

impl SnapshotWord for u64 {
    type Atomic = AtomicU64;
    #[inline]
    fn load(word: &AtomicU64, _: private::Published) -> Self {
        word.load(Ordering::Relaxed)
    }
}

impl SnapshotWord for RawGc {
    type Atomic = AtomicU32;
    #[inline]
    fn load(word: &AtomicU32, _: private::Published) -> Self {
        Self(word.load(Ordering::Relaxed))
    }
}

// Both type parameters are invariant. A declaration grants no ownership.
type Projection<T, W> = std::marker::PhantomData<fn(T, W) -> (T, W)>;

/// A projection declared by a layout owner. Construction checks the static
/// bounds and alignment; publication is certified by the declaration site.
struct Field<T, W>(usize, Projection<T, W>);

impl<T: SafeTraceable, W: SnapshotWord> Field<T, W> {
    #[inline]
    const fn checked(offset: usize) -> Self {
        assert!(offset.is_multiple_of(align_of::<W::Atomic>()));
        assert!(offset <= size_of::<T>() && size_of::<W::Atomic>() <= size_of::<T>() - offset);
        Self(offset, std::marker::PhantomData)
    }
}

/// A checked field paired with a live registration. Its atomic width is
/// fixed by the declaration, even when the result is a compressed handle.
pub(super) struct AtomicField<'a, T, W> {
    body: &'a TraceBody<'a>,
    field: Field<T, W>,
}

impl<'a, T, W> AtomicField<'a, T, W> {
    #[inline(always)]
    pub(super) fn into_parts(self) -> (&'a TraceBody<'a>, usize) {
        (self.body, self.field.0)
    }
}

/// The owner selected this count while its representation was pinned.
/// The projection still checks the entire prefix against the cell extent.
pub(super) struct AtomicPrefix<'a, T, W> {
    body: &'a TraceBody<'a>,
    count: usize,
    ty: Projection<T, W>,
}

impl<'a, T, W> AtomicPrefix<'a, T, W> {
    #[inline(always)]
    pub(super) fn into_parts(self) -> (&'a TraceBody<'a>, usize) {
        (self.body, self.count)
    }
}

/// A registered payload pinned for one atomic visit. A layout-locked
/// type holds its lock for the entire borrow.
///
/// ```compile_fail
/// use otter_gc::trace::{ConcurrentSnapshot, SafeTraceable};
/// fn retain<T: SafeTraceable>(visit: ConcurrentSnapshot<'_, T>) -> ConcurrentSnapshot<'static, T> {
///     visit
/// }
/// ```
pub struct ConcurrentSnapshot<'a, T: ?Sized> {
    pub(super) body: &'a TraceBody<'a>,
    pub(super) ty: std::marker::PhantomData<fn(&T) -> &T>,
}

impl<T: SafeTraceable> ConcurrentSnapshot<'_, T> {
    /// Read one compressed field while Rust edits are excluded. A u32
    /// discriminant or a box cannot be interpreted as a traced handle.
    ///
    /// ```compile_fail,E0308
    /// use otter_gc::{GcField, SafeTraceable, trace::ConcurrentSnapshot};
    /// fn wrong<T: SafeTraceable>(s: ConcurrentSnapshot<'_, T>, f: GcField<T, u32>) {
    ///     s.handle(f);
    /// }
    /// ```
    #[inline(always)]
    pub fn handle<U: ?Sized>(&self, field: crate::GcField<T, crate::Gc<U>>) -> RawGc {
        const {
            assert!(T::SNAPSHOT_HANDLES);
        }
        self.scalar(Field::checked(field.offset()))
    }

    #[inline]
    fn scalar<W: SnapshotWord>(&self, field: Field<T, W>) -> W {
        let grant = AtomicField {
            body: self.body,
            field,
        };
        W::load(grant.project(), private::Published)
    }

    /// The only callers derive the initialized count and atomic width
    /// from the same certified declaration. Never visit a partial range.
    #[inline]
    fn prefix<W: SnapshotWord>(&self, count: usize, mut visit: impl FnMut(W)) -> bool {
        let grant = AtomicPrefix::<T, W> {
            body: self.body,
            count,
            ty: std::marker::PhantomData,
        };
        let Some(words) = grant.project() else {
            return false;
        };
        for word in words {
            visit(W::load(word, private::Published));
        }
        true
    }
}

impl<T: crate::heap::WordPayload<Word = u64>> ConcurrentSnapshot<'_, T> {
    /// Read only the published tagged prefix. The layout lock excludes
    /// Rust edits. Acquire the representation before sampling its bounds.
    /// A malformed extent declines before any word is visited.
    #[inline]
    pub fn tagged_words(
        &self,
        kind: crate::GcField<T, AtomicU8>,
        tag: u8,
        length: crate::GcField<T, u32>,
        capacity: crate::GcField<T, u32>,
        visit: impl FnMut(u64),
    ) -> bool {
        const {
            assert!(T::LAYOUT_LOCKED);
            assert!(size_of::<T>().is_multiple_of(align_of::<AtomicU64>()));
        }
        if self.scalar::<u8>(Field::checked(kind.offset())) != tag {
            return true;
        }
        let n = self
            .scalar::<u32>(Field::checked(length.offset()))
            .min(self.scalar(Field::checked(capacity.offset())));
        self.prefix(n as usize, visit)
    }

    /// Read a complete registered bank without following metadata that can
    /// change or move concurrently. No caller supplies a length.
    ///
    /// ```compile_fail,E0624
    /// use otter_gc::trace::{ConcurrentSnapshot,SafeTraceable};
    /// fn overread<T:SafeTraceable>(s:ConcurrentSnapshot<'_,T>) {
    ///     s.prefix::<u64>(42, |_| {});
    /// }
    /// ```
    #[inline]
    pub fn initialized_words(&self, visit: impl FnMut(u64)) -> bool {
        assert!(matches!(
            T::WORD_TRACE,
            Some(super::WordTrace(super::WordWalk::Initialized(_)))
        ));
        self.prefix(self.body.word_count::<T>(), visit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(C, align(8))]
    struct Words {
        capacity: u32,
        kind: AtomicU8,
        length: u32,
    }

    impl crate::heap::WordPayload for Words {
        type Word = u64;
    }
    impl SafeTraceable for Words {
        const LAYOUT_LOCKED: bool = true;
        const TYPE_TAG: u8 = 0xB6;
        fn trace_slots_safe(&mut self, _: &mut super::super::BodyTracer<'_>) {}
    }

    #[test]
    fn typed_snapshot_reads_only_the_selected_edges() {
        use crate::{Gc, gc_field, test_support::OpaqueLeaf};
        #[repr(C)]
        struct Inline {
            metadata: u32,
            child: Gc<OpaqueLeaf>,
        }
        #[repr(C)]
        struct Owner {
            direct: Gc<OpaqueLeaf>,
            inline: Inline,
        }
        impl SafeTraceable for Owner {
            const TYPE_TAG: u8 = 0xb8;
            const CONCURRENT_MARKING: bool = true;
            const SNAPSHOT_HANDLES: bool = true;
            fn trace_slots_safe(&mut self, visitor: &mut crate::BodyTracer<'_>) {
                visitor.handle(&mut self.direct);
                visitor.handle(&mut self.inline.child);
            }
            fn trace_concurrent_snapshot(
                snapshot: ConcurrentSnapshot<'_, Self>,
                visit: &mut super::super::ConcurrentSlotVisitor<'_>,
            ) -> bool {
                visit(snapshot.handle(gc_field!(Owner, direct)));
                visit(snapshot.handle(gc_field!(Owner, inline).then(gc_field!(Inline, child))));
                true
            }
        }

        let mut heap = crate::GcHeap::new().unwrap();
        let scope = crate::HandleScope::new(heap.handle_stack());
        let leaf = heap.alloc_old(OpaqueLeaf { payload: 7 }).unwrap();
        let expected = leaf.offset();
        let owner = scope
            .alloc_old(
                &mut heap,
                Owner {
                    direct: Gc::null(),
                    inline: Inline {
                        metadata: u32::MAX,
                        child: leaf,
                    },
                },
            )
            .unwrap();
        owner.borrow(&heap).with_read_pin(|body| {
            body.header().with_layout_lock(|| {
                let snapshot = ConcurrentSnapshot::<Owner> {
                    body: &body,
                    ty: std::marker::PhantomData,
                };
                let mut seen = Vec::new();
                assert!(
                    Owner::trace_concurrent_snapshot(snapshot, &mut |raw| seen.push(raw.offset()))
                );
                assert_eq!(seen, [0, expected]);
            });
        });
    }

    #[test]
    fn copy_scan_requires_an_accepted_layout_and_only_old_edges() {
        use crate::{Gc, gc_field, test_support::OpaqueLeaf};

        struct Owner {
            suffix: Gc<OpaqueLeaf>,
            child: Gc<OpaqueLeaf>,
        }
        impl SafeTraceable for Owner {
            const TYPE_TAG: u8 = 0xb9;
            const CONCURRENT_MARKING: bool = true;
            const SNAPSHOT_HANDLES: bool = true;
            const COPY_SNAPSHOT: Option<fn(&ConcurrentSnapshot<'_, Self>) -> bool> =
                Some(|snapshot| snapshot.handle(gc_field!(Owner, suffix)).is_null());

            fn trace_slots_safe(&mut self, visitor: &mut crate::BodyTracer<'_>) {
                visitor.handle(&mut self.suffix);
                visitor.handle(&mut self.child);
            }

            fn trace_concurrent_snapshot(
                snapshot: ConcurrentSnapshot<'_, Self>,
                visit: &mut super::super::ConcurrentSlotVisitor<'_>,
            ) -> bool {
                visit(snapshot.handle(gc_field!(Owner, suffix)));
                visit(snapshot.handle(gc_field!(Owner, child)));
                true
            }
        }

        let mut heap = crate::GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let scope = crate::HandleScope::new(heap.handle_stack());
        let old = scope
            .alloc_old(&mut heap, OpaqueLeaf { payload: 7 })
            .unwrap();
        let young = scope.alloc(&mut heap, OpaqueLeaf { payload: 8 }).unwrap();
        let old = Gc::from_local(&old);
        let young = Gc::from_local(&young);
        for (suffix, child, expected) in [
            (Gc::null(), Gc::null(), Some(0)),
            (Gc::null(), old, Some(1)),
            (old, old, None),
            (Gc::null(), young, None),
        ] {
            let owner = scope.alloc(&mut heap, Owner { suffix, child }).unwrap();
            let table = heap.trace_table();
            assert!(!table.parallel_trace(Owner::TYPE_TAG));
            assert!(table.can_share_copy(Owner::TYPE_TAG));
            owner.borrow(&heap).with_read_pin(|body| {
                let layout = table.layouts[Owner::TYPE_TAG as usize].unwrap();
                let scan = layout.copy_snapshot.unwrap();
                assert_eq!(
                    scan(super::super::RegisteredSnapshot {
                        body: &body,
                        layout
                    }),
                    expected
                );
            });
        }
    }

    #[test]
    fn initialized_snapshot_uses_cell_extent_even_when_metadata_is_smaller() {
        #[repr(C, align(8))]
        struct Bank(u64);
        impl crate::heap::WordPayload for Bank {
            type Word = u64;
        }
        impl SafeTraceable for Bank {
            const TYPE_TAG: u8 = 0xb7;
            const WORD_TRACE: Option<super::super::WordTrace<Self>> =
                Some(super::super::WordTrace::initialized(|_, _| {}));
            fn trace_slots_safe(&mut self, _: &mut super::super::BodyTracer<'_>) {}
        }
        let mut heap = crate::GcHeap::new().unwrap();
        let bank = heap
            .alloc_trailing_with_roots(Bank(1), 2 * size_of::<u64>(), &mut |_| {})
            .unwrap();
        let scope = crate::HandleScope::new(heap.handle_stack());
        scope.local(bank).borrow(&heap).with_read_pin(|body| {
            let snapshot = ConcurrentSnapshot::<Bank> {
                body: &body,
                ty: std::marker::PhantomData,
            };
            let mut seen = Vec::new();
            assert!(snapshot.initialized_words(|bits| seen.push(bits)));
            assert_eq!(seen, [0, 0]);
        });
    }

    #[test]
    fn snapshot_rejects_bad_extents_before_visiting_any_word() {
        let mut heap = crate::GcHeap::new().unwrap();
        heap.register_traceable::<Words>();
        let cell = heap
            .alloc_old_trailing_with_roots(
                Words {
                    capacity: 2,
                    kind: AtomicU8::new(0),
                    length: 3,
                },
                2 * size_of::<u64>(),
                &mut |_| {},
            )
            .unwrap();
        let scope = crate::HandleScope::new(heap.handle_stack());
        scope.local(cell).borrow(&heap).with_read_pin(|body| {
            let snapshot = ConcurrentSnapshot::<Words> {
                body: &body,
                ty: std::marker::PhantomData,
            };
            let mut seen = Vec::new();
            let scan = |tag, seen: &mut Vec<u64>| {
                snapshot.tagged_words(
                    crate::gc_field!(Words, kind),
                    tag,
                    crate::gc_field!(Words, length),
                    crate::gc_field!(Words, capacity),
                    |word| seen.push(word),
                )
            };
            assert!(scan(1, &mut seen));
            assert!(!snapshot.prefix::<u64>(3, |word| seen.push(word)));
            assert!(!snapshot.prefix::<u64>(usize::MAX, |word| seen.push(word)));
            assert!(snapshot.prefix::<u64>(0, |word| seen.push(word)));
            assert!(seen.is_empty());
            assert!(scan(0, &mut seen));
            assert_eq!(seen, [0, 0]);
        });
    }
}
