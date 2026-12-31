//! Phase-specific import of current VM storage.
//!
//! # Contents
//! - [CurrentTag] reads only the tag of a current erased edge.
//! - [Access] pairs an operation with its only accepted input.
//! - [resolve] admits a read, edit or allocation in its owning phase.
//! - [GeneratedStore] and [GeneratedWordStore] consume native store addresses.
//! - [TrimHead] advances one private slab and replaces its owning edge.
//! - [AppendBytes] commits an exact byte suffix before advancing its cursor.
//! - [GrowWords] lends an exact extension of the active nursery tail.
//! - [CopyCell] lends a source pin and a disjoint unpublished slab.
//! - [AllocateWords] pins the same inputs for a nursery placement or after rooted admission.
//! - [OwnedChild] restricts a private child borrow to one operation.
//! - [InstallUnits], [PruneUnits] and [LiveUnits] operate on initialized scalar tails.
//! - [TableUnits] binds a scalar child table to its owning field.
//! - [InlineUnits] reads initialized tails.
//! - [SharedWindow] lends complete, rooted native capture banks.
//! - [StoreWord] selects, barriers and publishes one initialized slot.
//! - [InstallBank] and [InstallWords] lend symbol banks and dense storage respectively.
//! - [InlineLoad] and [InlineStore] address initialized banks.
//! - [ResidentSuffix] ties an installed word slab to its resident owner.
//! - [SuffixAccess] consumes one barrier-covered store or a stopped bank walk.
//! - [Children] and [ChildPair] follow live fields without accepting another raw offset.
//!
//! # Invariants
//! The unsafe import consumes the complete operation, including its data.
//! It never grants unrestricted write authority for later use. Rooted
//! operations use function pointers so they cannot capture saved offsets.
//!
//! # See also
//! - [crate::Observed] checks longer-lived identities before admission.

use super::{GcMut, GcRef};
use crate::raw::RawGc;
use crate::read_right::HeapReadGuard;
use crate::{Gc, GcHeap, HandleScope, InitRead, Local, SafeTraceable};

// Only resolve can construct this witness. Seal the input as well as the
// phase so downstream code cannot plug a local input into a foreign phase.
pub struct Input<I>(I);

mod sealed {
    pub trait Sealed<I> {}
}
use sealed::Sealed;

/// A fixed VM operation. The issuing phase determines the accepted input,
/// lifetime and rights of its result.
pub trait Access<I>: Sealed<I> {
    /// A restricted pin, new root or completed operation result.
    type Output;
    #[doc(hidden)]
    fn resolve_input(self, input: Input<I>) -> Self::Output;
}

/// Bind an edge to the issuing phase or finish a pinned operation.
///
/// # Safety
/// An edge must be reloaded from live storage after the last safepoint,
/// have exactly the registered type and belong to this phase's heap.
/// Only a root or a CurrentTag query may be null. Compiler inputs must permit concurrent reads
/// and may not expose mutator-exclusive banks.
/// For metadata, the live owner retains the immutable old cell and excludes
/// collection and conflicting access through completion of the fixed query.
/// Edits must retain valid current edges and use a locked edit for layout
/// changes. Every newly installed edge must be covered by a write barrier.
/// Allocation inputs must belong to this heap before admission. A child
/// selector may follow only current strong fields of the pinned parent.
/// Tail sizing must describe the actual layout. The initializer must
/// fully initialize the enlarged tail without panicking, adding edges
/// or reentering the heap. No interior pointer may survive growth.
/// Trimming requires a unique strong owner, no weak or external observers,
/// and one initialized removable word. Repair and refresh must not unwind,
/// add edges, reenter the heap or retain the old base. Repair must adjust
/// all metadata for exactly one fewer leading word.
/// Relayout installs a rooted parent into fixed fields and resets the scalar index.
/// Its installer may only store the supplied edge and must not unwind.
/// AppendBytes requires a locked byte payload with the supplied capacity
/// and cursor fields. Its unwritten suffix must have no other observers.
/// An exclusive word installation must not overlap a native window.
/// InlineUnits requires an initialized prefix of the selected width
/// immutable for the full owner borrow.
/// SharedWindow requires a stationary rooted bank and an owner that retains
/// this heap through the entire call, including unwinding and nested GC.
/// No exclusive tail mutation may overlap the window.
/// StoreWord requires an initialized tagged bank, a selector of a writable
/// slot and an encoder returning the exact tagged representation of its input.
/// OwnedChild must select a direct live strong field in the borrowed owner.
/// The child belongs solely to that owner. A mutable borrow excludes readers
/// and writers, including through other handles. Callbacks cannot collect, relocate
/// storage or reborrow an exclusive child. Writes must preserve the layout
/// and barrier invariants of the enclosing operation.
/// TableUnits must select a direct live field of its owner, naming a
/// table initialized with exactly the selected integer type. Only a stopped
/// ephemeron walk may rewrite weak edges through this path. A mutable owner
/// excludes all readers and writers during the operation.
/// TableUnits, LiveUnits, InstallUnits and PruneUnits require the initialized
/// unit count for the registered layout. The callback must not reenter the
/// heap or change the physical capacity. An installation must cover all new
/// strong edges with its supplied barrier input. Pruning only removes edges.
/// InstallBank requires exclusive access to both body and tail. The input
/// must cover every new edge, and the callback must leave all words valid
/// for the registered layout, including on unwind. It may not reenter the heap.
/// Inline bank access requires a resident owner with every physical trailing
/// word initialized as a tagged value. A single
/// load may overlap an atomic store. An inline store also requires an
/// exclusive owner and an insertion barrier for the exact incoming value.
/// Suffix reads and layout checks require a resident payload, a stable header and
/// a selector of the owner's actual strong suffix field. Suffix stores
/// require an initialized tagged slot and an owner barrier for the exact
/// incoming value. Clearing a retired bank may only install an immediate.
/// Suffix visits require a stopped owner with a fully
/// initialized bank. Unused words must contain no stale edges.
/// Generated stores consume the current header or word base immediately
/// after a guarded native store. The address must belong to the live
/// owner, and the value and slot index must describe that exact store.
/// Pruning may only remove dead entries in stopped post-mark processing.
///
/// ```compile_fail,E0133
/// use otter_gc::{Gc, GcHeap, raw::{Inspect, resolve}, test_support::OpaqueLeaf};
/// fn stale(heap: &mut GcHeap, saved: Gc<OpaqueLeaf>) {
///     resolve(Inspect(heap, |_: otter_gc::GcRef<OpaqueLeaf>| ()), saved);
/// }
/// ```
///
/// ```compile_fail,E0277
/// use otter_gc::{Gc, GcHeap, raw::resolve, test_support::OpaqueLeaf};
/// fn pin(heap: &mut GcHeap, saved: Gc<OpaqueLeaf>) {
///     let _ = unsafe { resolve(heap, saved) };
/// }
/// ```
#[inline(always)]
#[cfg_attr(
    not(test),
    expect(
        unsafe_code,
        reason = "the VM supplies proof of the current access phase"
    )
)]
pub unsafe fn resolve<I, P: Access<I>>(phase: P, input: I) -> P::Output {
    phase.resolve_input(Input(input))
}

/// Read the type tag of a current VM edge without lending the header.
/// The VM must reload this edge after every safepoint. Tag equality
/// does not establish the identity of a saved offset.
pub struct CurrentTag;

impl Sealed<Gc<()>> for CurrentTag {}
impl Access<Gc<()>> for CurrentTag {
    type Output = Option<u8>;

    #[inline(always)]
    fn resolve_input(self, Input(edge): Input<Gc<()>>) -> Self::Output {
        edge.with_header(crate::GcHeader::type_tag)
    }
}

/// Select a private child through its current owner. The selector cannot
/// capture an earlier handle and the operation cannot return either borrow.
pub struct OwnedChild<O, T>(fn(&O) -> &Gc<T>);
impl<O, T> OwnedChild<O, T> {
    /// Select the direct field that owns this child.
    pub const fn new(field: fn(&O) -> &Gc<T>) -> Self {
        Self(field)
    }

    #[inline(always)]
    fn pin(self, owner: &O) -> Option<GcRef<'_, T>>
    where
        T: SafeTraceable,
    {
        let edge = *(self.0)(owner);
        (!edge.is_null()).then(|| GcRef::pinned(edge))
    }
}
impl<O, T, F> Sealed<OwnedChild<O, T>> for (&O, F) {}
impl<O, T: SafeTraceable, F: FnOnce(&T) -> R, R> Access<OwnedChild<O, T>> for (&O, F) {
    type Output = Option<R>;
    #[inline(always)]
    fn resolve_input(self, Input(child): Input<OwnedChild<O, T>>) -> Option<R> {
        Some(child.pin(self.0)?.read_resident(|body| (self.1)(body)))
    }
}
impl<O, T, F> Sealed<OwnedChild<O, T>> for (&mut O, F) {}
impl<O, T: SafeTraceable, F: FnOnce(&mut T) -> R, R> Access<OwnedChild<O, T>> for (&mut O, F) {
    type Output = Option<R>;
    #[inline(always)]
    fn resolve_input(self, Input(child): Input<OwnedChild<O, T>>) -> Option<R> {
        let grant = ChildEdit::<T, u8>::new(self.0, child, |_| 0)?;
        Some(grant.edit_units(|body, _| (self.1)(body)))
    }
}

/// A table reached through a borrowed owner. Only the owner determines
/// the child, and the child determines its initialized scalar count.
/// Neither callback can retain a borrow into storage.
pub struct TableUnits<O, T, W> {
    child: OwnedChild<O, T>,
    count: fn(&T) -> usize,
    unit: std::marker::PhantomData<W>,
}

impl<O, T, W> TableUnits<O, T, W> {
    /// The registered number of scalar units in this table.
    #[inline]
    pub fn unit_count(&self, table: &T) -> usize {
        (self.count)(table)
    }

    /// Describe the field and its initialized length in units of W.
    pub const fn new(field: fn(&O) -> &Gc<T>, count: fn(&T) -> usize) -> Self {
        Self {
            child: OwnedChild::new(field),
            count,
            unit: std::marker::PhantomData,
        }
    }
}

impl<O, T, W, F> Sealed<TableUnits<O, T, W>> for (&O, F) {}
impl<O, T: SafeTraceable, W: crate::heap::InlineWord, F: FnOnce(&T, &[W]) -> R, R>
    Access<TableUnits<O, T, W>> for (&O, F)
{
    type Output = Option<R>;
    #[inline(always)]
    fn resolve_input(self, Input(spec): Input<TableUnits<O, T, W>>) -> Option<R> {
        Some(
            spec.child
                .pin(self.0)?
                .read_resident(|r| (self.1)(r, r.read_units((spec.count)(r)))),
        )
    }
}

impl<O, T, W, F> Sealed<TableUnits<O, T, W>> for (&mut O, F) {}
impl<O, T: SafeTraceable, W: crate::heap::InlineWord, F: FnOnce(&mut T, &mut [W]) -> R, R>
    Access<TableUnits<O, T, W>> for (&mut O, F)
{
    type Output = Option<R>;
    #[inline(always)]
    fn resolve_input(self, Input(spec): Input<TableUnits<O, T, W>>) -> Option<R> {
        let grant = ChildEdit::<T, W>::new(self.0, spec.child, spec.count)?;
        Some(grant.edit_units(self.1))
    }
}

/// One exclusive child borrow. Fixed bodies grant no trailing units.
pub(crate) struct ChildEdit<'a, T, W> {
    pin: GcRef<'a, T>,
    count: fn(&T) -> usize,
    exclusive: std::marker::PhantomData<&'a mut [W]>,
}

impl<'a, T: SafeTraceable, W> ChildEdit<'a, T, W> {
    fn new<O>(owner: &'a mut O, child: OwnedChild<O, T>, count: fn(&T) -> usize) -> Option<Self> {
        Some(Self {
            pin: child.pin(owner)?,
            count,
            exclusive: std::marker::PhantomData,
        })
    }
    #[inline(always)]
    pub(crate) fn into_parts(self) -> (GcRef<'a, T>, fn(&T) -> usize) {
        (self.pin, self.count)
    }
}

/// Project one edge under a compiler read guard. Only a resident view is
/// lent, never a mutator pin capable of reading a whole mutable word bank.
/// Even a trusted import cannot return a reference into the payload.
///
/// ```compile_fail
/// use otter_gc::{Gc, GcHeap, raw::{Inspect, resolve}, test_support::OpaqueLeaf};
/// fn leak(heap: &GcHeap, edge: Gc<OpaqueLeaf>) -> &OpaqueLeaf {
///     unsafe { resolve(Inspect(heap, |pin: otter_gc::GcRef<OpaqueLeaf>|pin.read(|body|body)), edge) }
/// }
/// ```
pub struct Read<'a, F>(pub &'a HeapReadGuard, pub F);

/// An initializer cannot import an offset captured before allocation.
///
/// ```compile_fail,E0308
/// use otter_gc::{Gc, InitRead, raw::{Inspect, resolve}, test_support::OpaqueLeaf};
/// fn stale(read: InitRead<'_>, saved: Gc<OpaqueLeaf>) {
///     unsafe { resolve(Inspect(read, |_: otter_gc::GcRef<OpaqueLeaf>| ()), saved) }
/// }
/// ```
///
/// A traversal cannot retain the imported pin, even within a heap borrow.
///
/// ```compile_fail
/// use otter_gc::{Gc,GcHeap,GcRef,raw::{resolve, Inspect},test_support::OpaqueLeaf};
/// fn keep(heap:&GcHeap, edge:Gc<OpaqueLeaf>) -> GcRef<'_,OpaqueLeaf> {
///     unsafe {resolve(Inspect(heap, |pin:GcRef<'_,OpaqueLeaf>| pin), edge)}
/// }
/// ```
pub struct Inspect<'h, F>(pub &'h GcHeap, pub F);
impl<T, F> Sealed<Gc<T>> for Inspect<'_, F> {}
impl<T: SafeTraceable, R, F: for<'h> FnOnce(GcRef<'h, T>) -> R> Access<Gc<T>> for Inspect<'_, F> {
    type Output = R;
    #[inline(always)]
    fn resolve_input(self, Input(edge): Input<Gc<T>>) -> R {
        self.0.check_local_target::<T>(edge.raw());
        (self.1)(GcRef::pinned(edge))
    }
}

/// A child selector extracts scalar facts and a fixed set of links.
pub type ChildSelector<T, U, A, R, const N: usize> =
    fn(&crate::trace::Resident<'_, T>, A) -> (R, [Gc<U>; N]);

/// Follow a fixed set of traced fields. Every child inherits the parent's
/// borrow. Null fields represent missing children, never readable cells.
pub struct Children<T, U, A, R, const N: usize>(pub A, pub ChildSelector<T, U, A, R, N>);
impl<T, U, A, R, const N: usize> Sealed<Children<T, U, A, R, N>> for &GcRef<'_, T> {}
impl<'h, T: SafeTraceable, U: SafeTraceable, A, R, const N: usize> Access<Children<T, U, A, R, N>>
    for &GcRef<'h, T>
{
    type Output = (R, [Option<GcRef<'h, U>>; N]);
    #[inline(always)]
    fn resolve_input(
        self,
        Input(Children(args, project)): Input<Children<T, U, A, R, N>>,
    ) -> Self::Output {
        let (result, edges) = self.read_resident(|body| project(body, args));
        (
            result,
            edges.map(|edge| (!edge.is_null()).then(|| GcRef::pinned(edge))),
        )
    }
}

/// Select two differently typed fields alongside their owner's scalar facts.
pub type PairSelector<T, U, V, R> = fn(&T) -> (R, Gc<U>, Gc<V>);

/// Resolve two sibling links under a single parent read. Both links
/// inherit the registration and liveness invariant of their typed fields.
pub struct ChildPair<T, U, V, R>(pub PairSelector<T, U, V, R>);

impl<T, U, V, R> Sealed<ChildPair<T, U, V, R>> for &GcRef<'_, T> {}
impl<'h, T: SafeTraceable, U: SafeTraceable, V: SafeTraceable, R> Access<ChildPair<T, U, V, R>>
    for &GcRef<'h, T>
{
    type Output = (R, Option<GcRef<'h, U>>, Option<GcRef<'h, V>>);
    #[inline(always)]
    fn resolve_input(
        self,
        Input(ChildPair(project)): Input<ChildPair<T, U, V, R>>,
    ) -> Self::Output {
        let (facts, first, second) = self.read(project);
        (
            facts,
            (!first.is_null()).then(|| GcRef::pinned(first)),
            (!second.is_null()).then(|| GcRef::pinned(second)),
        )
    }
}

/// Consume a current address within a resident cell. No provenance is
/// recovered from the integer. Only the heap can project the actual cell.
#[inline]
fn resident_owner(address: usize, displacement: usize) -> RawGc {
    let offset = address
        .checked_sub(crate::compressed::cage_base().addr())
        .and_then(|base| base.checked_sub(displacement))
        .and_then(|offset| u32::try_from(offset).ok())
        .expect("resident address outside the GC cage");
    RawGc(offset)
}

/// Load one slot while another thread can publish a new complete word.
pub struct InlineLoad(pub usize);

/// Publish one complete tagged word under the current owner's barrier.
pub struct InlineStore(pub usize, pub u64);

/// A detached fixed body carries no evidence of adjacent storage.
///
/// ```compile_fail
/// use otter_gc::{raw::{resolve,InlineUnits},test_support::OpaqueLeaf};
/// fn detached(owner:&OpaqueLeaf)->&[u8]{
///     unsafe {resolve(owner,InlineUnits::<u8>::new(1))}
/// }
/// ```
///
/// Borrow just the initialized prefix. The result cannot outlive its owner.
///
/// ```compile_fail
/// use otter_gc::{raw::{resolve,InlineUnits,Resident},test_support::OpaqueLeaf};
/// fn leak(owner:&Resident<'_,OpaqueLeaf>)->&'static [u8]{
///     unsafe {resolve(owner,InlineUnits::<u8>::new(1))}
/// }
/// ```
pub struct InlineUnits<W>(usize, std::marker::PhantomData<W>);
impl<W: crate::heap::InlineWord> InlineUnits<W> {
    /// Count in units of W, excluding padding or spare capacity.
    pub const fn new(count: usize) -> Self {
        Self(count, std::marker::PhantomData)
    }
}
impl<T, W> Sealed<InlineUnits<W>> for &crate::trace::Resident<'_, T> {}
impl<'a, T: SafeTraceable, W: crate::heap::InlineWord + 'a> Access<InlineUnits<W>>
    for &'a crate::trace::Resident<'_, T>
{
    type Output = &'a [W];
    #[inline(always)]
    fn resolve_input(self, Input(units): Input<InlineUnits<W>>) -> Self::Output {
        self.read_units(units.0)
    }
}

/// Only the sealed resident operations can select a physical bank.
pub(crate) struct InlineGrant<'a, T, const WRITE: bool>(&'a T);

impl<T, const WRITE: bool> InlineGrant<'_, T, WRITE> {
    #[inline(always)]
    pub(crate) fn address(self) -> usize {
        std::ptr::from_ref(self.0).addr()
    }
}

impl<T> Sealed<InlineLoad> for &T {}
impl<T: crate::heap::WordPayload<Word = u64>> Access<InlineLoad> for &T {
    type Output = u64;
    #[inline(always)]
    fn resolve_input(self, Input(InlineLoad(index)): Input<InlineLoad>) -> u64 {
        InlineGrant::<_, false>(self).load(index)
    }
}

impl<T> Sealed<InlineStore> for &mut T {}
impl<T: crate::heap::WordPayload<Word = u64>> Access<InlineStore> for &mut T {
    type Output = ();
    #[inline(always)]
    fn resolve_input(self, Input(InlineStore(index, value)): Input<InlineStore>) {
        InlineGrant::<_, true>(self).store(index, value)
    }
}

/// A resident object's private word slab. Its pin cannot outlive the
/// owner borrow. No free-standing offset can select this operation.
pub struct ResidentSuffix<T, U>(pub fn(&T) -> Gc<U>);

impl<T, U> Sealed<ResidentSuffix<T, U>> for (&T, usize) {}
impl<T: SafeTraceable, U: crate::heap::WordPayload<Word = u64>> Access<ResidentSuffix<T, U>>
    for (&T, usize)
{
    type Output = u64;
    #[inline(always)]
    fn resolve_input(self, Input(ResidentSuffix(select)): Input<ResidentSuffix<T, U>>) -> u64 {
        GcRef::pinned(select(self.0)).load_suffix(self.1)
    }
}

impl<T, U> Sealed<ResidentSuffix<T, U>> for &T {}
impl<'h, T: SafeTraceable, U: crate::heap::WordPayload> Access<ResidentSuffix<T, U>> for &'h T {
    type Output = GcRef<'h, U>;

    #[inline(always)]
    fn resolve_input(
        self,
        Input(ResidentSuffix(select)): Input<ResidentSuffix<T, U>>,
    ) -> Self::Output {
        GcRef::pinned(select(self))
    }
}

/// A suffix operation cannot export a mutable slice or invoke a caller's
/// arbitrary callback. Both operations follow the same typed owner field.
pub enum SuffixAccess<'a, 'v, T, U> {
    /// Write one complete tagged word under the owning object's barrier.
    Store(ResidentSuffix<T, U>, usize, u64),
    /// Release every edge just before replacing this bank.
    Clear(ResidentSuffix<T, U>, u64),
    /// Follow the installed bank of an independently remembered owner.
    Trace(ResidentSuffix<T, U>, &'a mut crate::BodyTracer<'v>),
}

impl<T, U> Sealed<SuffixAccess<'_, '_, T, U>> for &mut T {}
impl<T: SafeTraceable, U: crate::heap::WordPayload<Word = u64>> Access<SuffixAccess<'_, '_, T, U>>
    for &mut T
{
    type Output = ();
    #[inline(always)]
    fn resolve_input(self, Input(op): Input<SuffixAccess<'_, '_, T, U>>) {
        let selector = match &op {
            SuffixAccess::Store(field, ..)
            | SuffixAccess::Clear(field, ..)
            | SuffixAccess::Trace(field, ..) => field.0,
        };
        GcRef::pinned(selector(self)).with_current_extent("resident suffix", |body, tail| {
            SuffixGrant(op, body, tail).apply();
        });
    }
}

/// Only the selected, type-checked resident body can reach the projection.
pub(crate) struct SuffixGrant<'a, 'v, 'pin, T, U>(
    SuffixAccess<'a, 'v, T, U>,
    crate::trace::TraceBody<'pin>,
    usize,
);

impl<'a, 'v, 'pin, T, U> SuffixGrant<'a, 'v, 'pin, T, U> {
    #[inline(always)]
    pub(crate) fn into_parts(
        self,
    ) -> (
        SuffixAccess<'a, 'v, T, U>,
        crate::trace::TraceBody<'pin>,
        usize,
    ) {
        (self.0, self.1, self.2)
    }
}

/// Validate a resident owner and its optional suffix together. The
/// selector cannot supply a detached pointer or keep a header reference.
#[cfg(debug_assertions)]
pub struct ResidentLayout<T, U>(pub fn(&T) -> Gc<U>, pub fn(&U) -> usize);

#[cfg(debug_assertions)]
impl<T, U> Sealed<ResidentLayout<T, U>> for &T {}

#[cfg(debug_assertions)]
impl<T: SafeTraceable, U: SafeTraceable> Access<ResidentLayout<T, U>> for &T {
    type Output = (usize, Option<(usize, usize)>);

    fn resolve_input(
        self,
        Input(ResidentLayout(select, capacity)): Input<ResidentLayout<T, U>>,
    ) -> Self::Output {
        let raw = resident_owner(std::ptr::from_ref(self).addr(), crate::header::HEADER_SIZE);
        let bytes = raw
            .erase()
            .with_header(|header| {
                crate::heap::assert_handle_live::<T>(header, "resident layout");
                header.size_bytes() as usize
            })
            .expect("null resident cell");
        let suffix = select(self);
        let layout = (!suffix.is_null()).then(|| {
            let pin = GcRef::pinned(suffix);
            (pin.read(capacity), pin.size_bytes() as usize)
        });
        (bytes, layout)
    }
}

/// A native field store names the parent header directly.
///
/// ```compile_fail,E0599
/// use otter_gc::GcHeap;
/// fn detached(heap: &mut GcHeap, address: *mut otter_gc::GcHeader) {
///     unsafe { heap.record_write_at(address, &()) }
/// }
/// ```
pub struct GeneratedStore<V>(pub usize, pub V);

impl<V> Sealed<GeneratedStore<V>> for &mut GcHeap {}
impl<V: crate::GcStore> Access<GeneratedStore<V>> for &mut GcHeap {
    type Output = ();
    #[inline]
    fn resolve_input(self, Input(GeneratedStore(address, value)): Input<GeneratedStore<V>>) {
        if address != 0 {
            self.record_write(resident_owner(address, 0).erase(), &value);
        }
    }
}

/// A native element store names the word base. Check the registered
/// payload and combine its dirty-range update with the owner's barrier.
pub struct GeneratedWordStore<T, V> {
    /// Start of the inline words under the native store guard.
    pub base: usize,
    /// Written element index.
    pub index: usize,
    /// Newly stored value.
    pub value: V,
    /// Mark one initialized word without touching the tail.
    pub dirty: fn(&mut T, usize),
}

impl<T, V> Sealed<GeneratedWordStore<T, V>> for &mut GcHeap {}
impl<T: crate::heap::DensePayload, V: crate::GcStore> Access<GeneratedWordStore<T, V>>
    for &mut GcHeap
{
    type Output = ();
    #[inline]
    fn resolve_input(self, Input(op): Input<GeneratedWordStore<T, V>>) {
        let raw = resident_owner(op.base, size_of::<crate::page::Prefix<T>>());
        let owner = Gc::<T>::from_heap(self, raw).expect("invalid generated word owner");
        self.publish_move(owner, op.value, false, |pin, _| {
            (op.dirty)(pin.project(), op.index)
        });
    }
}

/// Remove a single leading word of a private slab. The direct field is
/// both the source and destination. Refusal leaves the source untouched.
/// No replacement offset crosses the operation boundary.
///
/// ```compile_fail,E0599
/// use otter_gc::{Gc, GcHeap, test_support::OpaqueLeaf};
/// fn detach(heap: &mut GcHeap, slab: Gc<OpaqueLeaf>) {
///     unsafe { heap.trim_inline_words(slab, 1, |_, _| {}) };
/// }
/// ```
pub struct TrimHead<T, U, R> {
    /// The sole incoming edge, selected on the pinned owner.
    pub field: crate::GcField<T, Gc<U>>,
    /// Reject shared or incompatible storage before any changes.
    pub admit: fn(GcRef<'_, U>) -> Option<R>,
    /// Update fixed metadata before moving the prefix.
    pub repair: fn(&mut U),
    /// Rebuild owner caches after installing the new edge.
    pub refresh: fn(&mut T, &U),
}

impl<T, U, R> Sealed<TrimHead<T, U, R>> for (&mut GcHeap, Gc<T>) {}
impl<T: SafeTraceable, U: crate::heap::DensePayload, R> Access<TrimHead<T, U, R>>
    for (&mut GcHeap, Gc<T>)
{
    type Output = Option<R>;

    #[inline]
    fn resolve_input(self, Input(op): Input<TrimHead<T, U, R>>) -> Option<R> {
        use crate::page::SpaceKind;
        const STEP: usize = size_of::<u64>();
        let (heap, owner) = self;
        if !STEP.is_multiple_of(crate::page::CELL_SIZE)
            || heap.marking.is_marking()
            || heap.sweeping.is_some()
            || heap.trace_table.needs_cleanup(U::TYPE_TAG)
        {
            return None;
        }
        let cell = heap.with_write_pin(owner, false, |pin| *op.field.select(pin.project()));
        if cell.is_null() {
            return None;
        }
        heap.check_local_target::<U>(cell.raw());
        let (moved, result) = GcRef::pinned(cell).with_current_body("trim_head", |body| {
            let header = body.header();
            if header.is_remembered()
                || STEP > (header.payload_size() as usize).checked_sub(size_of::<U>())?
            {
                return None;
            }
            let old = match body.space() {
                SpaceKind::Large | SpaceKind::NewLarge | SpaceKind::NewTo => return None,
                SpaceKind::Old => true,
                SpaceKind::NewFrom => false,
            };
            let result = (op.admit)(GcRef::pinned(cell))?;
            if old {
                heap.image_owner = None;
            }
            heap.observation_epoch.set(None);
            let moved = Gc::from_trim(super::PrefixTrim {
                body,
                repair: op.repair,
            });
            Some((moved, result))
        })?;
        heap.publish_move(owner, moved, false, |pin, moved| {
            let parent = pin.project();
            *op.field.select(parent) = moved;
            GcRef::pinned(moved).read(|slab| (op.refresh)(parent, slab));
        });
        Some(result)
    }
}

/// Project an initialized prefix of the current allocation's words.
pub type WordSlice<T, V> = for<'a> fn(&T, &'a [u64]) -> Option<&'a [V]>;

/// Select a link from a registered word tail. A missing result rejects
/// the slot, a null edge denotes an accepted immediate.
pub struct WordLinks<T, U, V, F>(
    pub usize,
    pub WordSlice<T, V>,
    pub fn(V) -> Option<Gc<U>>,
    pub F,
);

impl<T, U, V, F> Sealed<WordLinks<T, U, V, F>> for &GcRef<'_, T> {}
impl<
    'h,
    T: crate::heap::DensePayload,
    U: SafeTraceable,
    V: Copy + 'static,
    F: FnMut(usize, Option<GcRef<'h, U>>),
> Access<WordLinks<T, U, V, F>> for &GcRef<'h, T>
{
    type Output = Option<()>;
    #[inline(always)]
    fn resolve_input(
        self,
        Input(WordLinks(count, project, select, mut visit)): Input<WordLinks<T, U, V, F>>,
    ) -> Self::Output {
        self.read_words(|body, words| {
            let values = project(body, words)?.get(..count)?;
            for (index, &value) in values.iter().enumerate() {
                let edge = select(value)?;
                visit(index, (!edge.is_null()).then(|| GcRef::pinned(edge)));
            }
            Some(())
        })
    }
}

/// The allocator owns the input slots until it has run the initializer.
/// A root visitor allows collection. A unit request can only try the nursery
/// and returns no handle on refusal, without running the initializer.
/// The initializer receives a zeroed u64 slice of exactly the requested length.
/// Its pins cannot escape or be reused for a later allocation.
///
/// ```compile_fail
/// use otter_gc::{Gc, GcHeap, GcRef, raw::{AllocateWords,resolve}, test_support::OpaqueLeaf};
/// fn keep(heap:&mut GcHeap, edge:Gc<OpaqueLeaf>) {
///     let mut saved=None;
///     let mut roots=|_:&mut otter_gc::BodyTracer<'_>| {};
///     let _=unsafe {resolve((heap,[edge]),AllocateWords(OpaqueLeaf{payload:0},0,&mut roots as &mut otter_gc::heap::PendingRoots<'_>,
///         |_: &mut OpaqueLeaf, [pin]: [GcRef<'_,OpaqueLeaf>;1], _: &mut [u64]| saved=Some(pin)))};
/// }
/// ```
pub struct AllocateWords<T, R, F>(pub T, pub usize, pub R, pub F);

impl<T, S, R, F, const N: usize> Sealed<AllocateWords<T, R, F>> for (&mut GcHeap, [Gc<S>; N]) {}
impl<T: SafeTraceable, S: SafeTraceable, F, const N: usize> Access<AllocateWords<T, (), F>>
    for (&mut GcHeap, [Gc<S>; N])
where
    F: for<'h> FnOnce(&mut T, [GcRef<'h, S>; N], &mut [u64]),
{
    type Output = Option<Gc<T>>;
    #[inline(always)]
    fn resolve_input(
        self,
        Input(AllocateWords(value, count, (), fill)): Input<AllocateWords<T, (), F>>,
    ) -> Self::Output {
        let inputs = self.1.map(crate::SharedHandle::new);
        self.0
            .try_place_no_collect(
                value,
                count.checked_mul(size_of::<u64>())?,
                0,
                PinnedInputs {
                    inputs: &inputs,
                    fill,
                },
            )
            .ok()
    }
}

impl<T: SafeTraceable, S: SafeTraceable, F, const N: usize>
    Access<AllocateWords<T, &mut crate::raw::PendingRoots<'_>, F>> for (&mut GcHeap, [Gc<S>; N])
where
    F: for<'h> FnOnce(&mut T, [GcRef<'h, S>; N], &mut [u64]),
{
    type Output = Result<Gc<T>, crate::OutOfMemory>;
    #[inline(always)]
    fn resolve_input(
        self,
        Input(AllocateWords(value, count, roots, fill)): Input<
            AllocateWords<T, &mut crate::raw::PendingRoots<'_>, F>,
        >,
    ) -> Self::Output {
        let inputs = self.1.map(crate::SharedHandle::new);
        self.0.alloc_trailing_with_roots_inner(
            value,
            count.saturating_mul(size_of::<u64>()),
            0,
            &mut |visitor| {
                roots(visitor);
                for slot in &inputs {
                    visitor.handle_shared(slot);
                }
            },
            PinnedInputs {
                inputs: &inputs,
                fill,
            },
        )
    }
}

struct PinnedInputs<'a, S, F, const N: usize> {
    inputs: &'a [crate::SharedHandle<S>; N],
    fill: F,
}

impl<T, S: SafeTraceable, F, const N: usize> crate::heap::Initialize<T>
    for PinnedInputs<'_, S, F, N>
where
    F: for<'h> FnOnce(&mut T, [GcRef<'h, S>; N], &mut [u64]),
{
    type Slot = u64;
    #[inline(always)]
    fn run(self, body: &mut T, read: InitRead<'_>, tail: &mut [u64]) {
        let pins = self
            .inputs
            .each_ref()
            .map(|slot| read.pin_input(slot.get()));
        (self.fill)(body, pins, tail)
    }
}

impl<'h> InitRead<'h> {
    #[inline(always)]
    fn pin_input<T: SafeTraceable>(self, edge: Gc<T>) -> GcRef<'h, T> {
        self.heap().check_local_target::<T>(edge.raw());
        GcRef::pinned(edge)
    }
}

/// A private slab copy cannot collect. Both placement paths borrow the
/// same source and expose only the requested destination word count.
pub struct CopyCell<T, F>(pub T, pub usize, pub bool, pub F);

struct CopyFrom<T, F> {
    source: Gc<T>,
    fill: F,
}

impl<T, F> crate::heap::Initialize<T> for &CopyFrom<T, F>
where
    T: crate::heap::DensePayload,
    F: Fn(&mut T, &mut [u64], GcRef<'_, T>),
{
    type Slot = u64;

    #[inline(always)]
    fn run(self, body: &mut T, read: InitRead<'_>, tail: &mut [Self::Slot]) {
        (self.fill)(body, tail, read.pin_input(self.source));
    }
}

impl<T, F> Sealed<CopyCell<T, F>> for (&mut GcHeap, Gc<T>) {}
impl<T, F> Access<CopyCell<T, F>> for (&mut GcHeap, Gc<T>)
where
    T: crate::heap::DensePayload,
    F: Fn(&mut T, &mut [u64], GcRef<'_, T>),
{
    type Output = Result<Option<Gc<T>>, crate::OutOfMemory>;
    #[inline]
    fn resolve_input(
        self,
        Input(CopyCell(value, words, required, fill)): Input<CopyCell<T, F>>,
    ) -> Self::Output {
        let (heap, source) = self;
        let initialize = CopyFrom { source, fill };
        let bytes = words.saturating_mul(size_of::<u64>());
        match heap.try_place_no_collect(value, bytes, 0, &initialize) {
            Ok(cell) => Ok(Some(cell)),
            Err(value) if required => heap
                .place_old_no_collect(value, bytes, &initialize)
                .map(Some),
            Err(_) => Ok(None),
        }
    }
}

impl<T, F> Sealed<Gc<T>> for Read<'_, F> {}
impl<T: SafeTraceable, R, F: FnOnce(&crate::trace::Resident<'_, T>) -> R> Access<Gc<T>>
    for Read<'_, F>
{
    type Output = R;
    #[inline(always)]
    fn resolve_input(self, Input(edge): Input<Gc<T>>) -> R {
        GcRef::pinned(edge).read_resident(self.1)
    }
}

impl<T> Sealed<Gc<T>> for (&GcHeap, &HandleScope) {}
impl<'s, T: 'static> Access<Gc<T>> for (&GcHeap, &'s HandleScope) {
    type Output = Local<'s, T>;
    #[inline(always)]
    fn resolve_input(self, Input(edge): Input<Gc<T>>) -> Self::Output {
        self.0.init_read().root_current(self.1, edge)
    }
}

#[inline(always)]
fn current<T: SafeTraceable>(heap: &mut GcHeap, owner: Gc<T>) -> GcMut<'_, T> {
    heap.check_local_target::<T>(owner.raw());
    GcMut { heap, owner }
}

/// A private young tail can grow only in the last cell of the active
/// allocation window. Check representation and size on the same pinned
/// cell that receives the extension. No cursor changes on refusal.
///
/// ```compile_fail,E0599
/// use otter_gc::{Gc, GcHeap, test_support::OpaqueLeaf};
/// fn grow(heap:&mut GcHeap, saved:Gc<OpaqueLeaf>) {
///     unsafe {heap.try_extend_young_lab_tail(saved, 64, |_| {})};
/// }
/// ```
pub struct GrowWords<T, A>(
    pub A,
    pub fn(&T, A) -> Option<usize>,
    pub fn(&mut T, &mut [u64], A),
);

/// Only successful admission can extend the write pin beyond its header's
/// current size. Carry the admitted byte extent until projection, including
/// any unpublished growth. Both disjoint regions share one borrow.
pub(crate) struct WordSpan<'a, 'h, T>(&'a mut super::WritePin<'h, T>, usize);

impl<'a, 'h, T> WordSpan<'a, 'h, T> {
    #[inline(always)]
    fn published(pin: &'a mut super::WritePin<'h, T>) -> Self
    where
        T: SafeTraceable,
    {
        let bytes = pin.tail_bytes();
        Self(pin, bytes)
    }

    pub(crate) fn into_parts(self) -> (&'a mut super::WritePin<'h, T>, usize) {
        (self.0, self.1)
    }
}

impl<T, A> Sealed<GrowWords<T, A>> for (&mut GcHeap, Gc<T>) {}
impl<T: crate::heap::DensePayload, A: Copy> Access<GrowWords<T, A>> for (&mut GcHeap, Gc<T>) {
    type Output = bool;
    #[inline]
    fn resolve_input(
        self,
        Input(GrowWords(args, size, initialize)): Input<GrowWords<T, A>>,
    ) -> bool {
        let (heap, cell) = self;
        heap.check_local_target::<T>(cell.raw());
        // The allocation window uses native byte addresses. The write pin
        // below still owns access to the cell and its tail.
        let start = crate::compressed::cage_base().addr() + cell.offset() as usize;
        let top = heap.lab.top;
        let limit = heap.lab.limit;
        if heap.lab_start == 0 || start < heap.lab_start || start >= top {
            return false;
        }
        let Some(growth) = heap.with_write_pin(cell, false, |pin| {
            let live = pin.header();
            let old = live.size_bytes() as usize;
            if old != top - start {
                return None;
            }
            debug_assert!(live.is_young());
            let words = size(pin.fixed(), args)?;
            let trailing = words.checked_mul(size_of::<u64>())?;
            let extended = GcHeap::checked_cell_bytes::<T>(trailing).ok()?;
            if extended <= old
                || extended > crate::page::LARGE_OBJECT_THRESHOLD
                || extended > limit - start
            {
                return None;
            }
            let (body, tail) = WordSpan(pin, trailing).extend();
            initialize(body, tail, args);
            pin.header().set_size_bytes(extended as u32);
            Some(extended - old)
        }) else {
            return false;
        };
        heap.lab.top += growth;
        heap.runtime_lab_bytes += growth as u64;
        heap.count_runtime_growth(T::TYPE_TAG, growth);
        true
    }
}

/// Direct primitive assignment. A field with traced edges cannot use it.
///
/// ```compile_fail,E0277
/// use otter_gc::{raw::{SetScalar,resolve},GcHeap,Gc,gc_field,test_support::OpaquePair};
/// fn inject(heap:&mut GcHeap,owner:Gc<OpaquePair>,saved:Gc<()>) {
///    unsafe {resolve((heap,owner),SetScalar(gc_field!(OpaquePair,first),saved))}
/// }
/// ```
pub struct SetScalar<T, F>(pub crate::GcField<T, F>, pub F);
impl<T, F> Sealed<SetScalar<T, F>> for (&mut GcHeap, Gc<T>) {}
impl<T: SafeTraceable, F: crate::Scalar> Access<SetScalar<T, F>> for (&mut GcHeap, Gc<T>) {
    type Output = ();
    #[inline(always)]
    fn resolve_input(self, Input(SetScalar(field, value)): Input<SetScalar<T, F>>) {
        current(self.0, self.1).update(field, |slot| *slot = value);
    }
}

/// Append to a byte tail only while its cursor still matches the source
/// view. Neither the fixed body nor its trailing storage escapes the pin.
pub struct AppendBytes<'a, T> {
    /// Initialized byte count.
    pub cursor: crate::GcField<T, u8>,
    /// Physical byte capacity declared by this representation.
    pub capacity: crate::GcField<T, u32>,
    /// Prefix length on the rope which authorized the append.
    pub expected: u8,
    /// New bytes following that prefix.
    pub suffix: &'a [u8],
}

impl<T> Sealed<AppendBytes<'_, T>> for (&mut GcHeap, Gc<T>) {}
impl<T: SafeTraceable> Access<AppendBytes<'_, T>> for (&mut GcHeap, Gc<T>) {
    type Output = ();
    #[inline]
    fn resolve_input(self, Input(op): Input<AppendBytes<'_, T>>) {
        const {
            assert!(T::LAYOUT_LOCKED);
        }
        let (heap, owner) = self;
        heap.check_local_target::<T>(owner.raw());
        heap.with_write_pin(owner, true, |pin| {
            let body = pin.project();
            let start = *op.cursor.select(body);
            assert_eq!(start, op.expected, "stale byte tail");
            let count = u8::try_from(op.suffix.len()).expect("large byte suffix");
            let end = start.checked_add(count).expect("byte cursor overflow");
            assert!(u32::from(end) <= *op.capacity.select(body));
            pin.write_bytes(usize::from(start), op.suffix, |_| {});
            *op.cursor.select(pin.project()) = end;
        });
    }
}

/// A raw VM mutation is authorized only together with its callback.
/// A pin obtained from a public root does not accept this operation.
///
/// ```compile_fail,E0277
/// use otter_gc::{GcMut, raw::{resolve, Mutate}, test_support::OpaqueLeaf};
/// fn unrestricted(pin: GcMut<'_, OpaqueLeaf>) {
///     unsafe { resolve(pin, Mutate::<_,_,_>((), |body: &mut OpaqueLeaf, ()| body.payload = 1)) }
/// }
/// ```
///
/// ```compile_fail,E0308
/// use otter_gc::{raw::Mutate, test_support::OpaqueLeaf};
/// fn capture(saved: u32) {
///     let _ = Mutate::<_,_,_>((), |body: &mut OpaqueLeaf, ()| body.payload = saved as _);
/// }
/// ```
pub struct Mutate<T, A, R>(pub A, pub fn(&mut T, A) -> R);
/// Record every incoming edge before passing the same value to the installer.
pub struct Install<T, V, A, R>(pub V, pub A, pub fn(&mut T, V, A) -> R);
/// A rooted, immutable-length bank of native captures. The callback
/// may collect, but cannot retain the slice or any elided heap borrow.
pub struct SharedWindow<C, T, F> {
    /// The calling context's heap, borrowed only to reload the root.
    pub heap: fn(&C) -> &GcHeap,
    /// The published length, which must cover the entire allocation.
    pub length: fn(&T) -> usize,
    /// Synchronous native call.
    pub visit: F,
}

impl<C, T, F> Sealed<SharedWindow<C, T, F>> for (&mut C, &Local<'_, T>) {}
impl<C, T: crate::heap::WordPayload<Word = crate::heap::SharedWord>, F, R>
    Access<SharedWindow<C, T, F>> for (&mut C, &Local<'_, T>)
where
    F: FnOnce(&mut C, &[crate::heap::SharedWord]) -> R,
{
    type Output = R;
    #[inline(always)]
    fn resolve_input(self, Input(op): Input<SharedWindow<C, T, F>>) -> R {
        let (ctx, root) = self;
        let current = root.current((op.heap)(ctx));
        GcRef::pinned(current).with_shared_window(op.length, |words| (op.visit)(ctx, words))
    }
}

/// Select one slot with the live layout before applying the insertion
/// barrier. A rejected index cannot remember an unrelated incoming value.
/// Neither the slot nor a mutable payload is exposed to the selector.
pub struct StoreWord<T, V, A, R> {
    /// Installed value, also observed by the collector.
    pub value: V,
    /// Its canonical representation in a tagged bank.
    pub encode: fn(V) -> u64,
    /// Input to the layout check.
    pub args: A,
    /// The physical index and scalar facts for post-store invalidation.
    pub select: fn(&T, A) -> Option<(usize, R)>,
}

impl<T, V, A, R> Sealed<StoreWord<T, V, A, R>> for (&mut GcHeap, Gc<T>) {}
impl<T: crate::heap::WordPayload<Word = u64>, V: crate::GcStore, A, R> Access<StoreWord<T, V, A, R>>
    for (&mut GcHeap, Gc<T>)
{
    type Output = Option<R>;
    #[inline(always)]
    fn resolve_input(self, Input(op): Input<StoreWord<T, V, A, R>>) -> Option<R> {
        let (heap, owner) = self;
        heap.check_local_target::<T>(owner.raw());
        heap.with_write_pin(owner, T::LAYOUT_LOCKED, |pin| {
            let (index, result) = (op.select)(pin.fixed(), op.args)?;
            pin.record_store(&op.value);
            pin.store_word(index, (op.encode)(op.value));
            Some(result)
        })
    }
}

/// Install a barrier-covered value into a mutator-exclusive initialized bank.
/// The callback receives the entire physical extent of the pinned allocation.
pub struct InstallBank<T, V, A, R>(pub V, pub A, pub fn(&mut T, &mut [u64], V, A) -> R);

impl<T, V, A, R> Sealed<InstallBank<T, V, A, R>> for (&mut GcHeap, Gc<T>) {}
impl<T: crate::heap::WordPayload<Word = u64>, V: crate::GcStore, A, R>
    Access<InstallBank<T, V, A, R>> for (&mut GcHeap, Gc<T>)
{
    type Output = R;
    #[inline(always)]
    fn resolve_input(
        self,
        Input(InstallBank(value, args, install)): Input<InstallBank<T, V, A, R>>,
    ) -> R {
        let (heap, owner) = self;
        heap.check_local_target::<T>(owner.raw());
        heap.publish_move(owner, value, false, |pin, value| {
            let (body, words) = WordSpan::published(pin).bank();
            install(body, words, value, args)
        })
    }
}

/// A published word payload is mutated under its own insertion barrier.
/// The callback sees the physical word capacity, including alignment slack.
/// It cannot retain either borrow or supply a different allocation's extent.
pub struct InstallWords<T, V, A, R>(pub V, pub A, pub fn(&mut T, &mut [u64], V, A) -> R);

impl<T, V, A, R> Sealed<InstallWords<T, V, A, R>> for (&mut GcHeap, Gc<T>) {}
impl<T: crate::heap::DensePayload, V: crate::GcStore, A, R> Access<InstallWords<T, V, A, R>>
    for (&mut GcHeap, Gc<T>)
{
    type Output = R;
    #[inline(always)]
    fn resolve_input(
        self,
        Input(InstallWords(value, args, install)): Input<InstallWords<T, V, A, R>>,
    ) -> R {
        let (heap, owner) = self;
        heap.check_local_target::<T>(owner.raw());
        heap.publish_move(owner, value, T::LAYOUT_LOCKED, |pin, value| {
            let (body, words) = WordSpan::published(pin).project();
            install(body, words, value, args)
        })
    }
}

impl<T, V, A, R> Sealed<InstallWords<T, V, A, R>> for (&mut crate::CellCarve<'_>, Gc<T>) {}
impl<T: crate::heap::DensePayload, V: crate::GcStore, A, R> Access<InstallWords<T, V, A, R>>
    for (&mut crate::CellCarve<'_>, Gc<T>)
{
    type Output = R;
    #[inline(always)]
    fn resolve_input(self, input: Input<InstallWords<T, V, A, R>>) -> R {
        self.0.install_words(self.1, input)
    }
}

/// A noncapturing store into an initialized scalar table. Only the barrier
/// input may supply new edges. The selector reads the current header.
pub struct InstallUnits<T, W, V, A>(
    pub fn(&T) -> usize,
    pub V,
    pub A,
    pub fn(&mut T, &mut [W], V, A),
);

/// Drop dead entries after the ephemeron fixpoint. The marking predicate is
/// available only during the exclusive table edit.
pub struct PruneUnits<T, W>(
    pub fn(&T) -> usize,
    pub fn(&mut T, &mut [W], &dyn Fn(RawGc) -> bool),
);

/// A registered scalar layout for the live-cell walk.
pub struct LiveUnits<T, W>(fn(&T) -> usize, std::marker::PhantomData<W>);
impl<T, W> LiveUnits<T, W> {
    /// Describe the initialized length in units of W.
    pub const fn new(count: fn(&T) -> usize) -> Self {
        Self(count, std::marker::PhantomData)
    }
}

/// Only an admitted operation can certify the initialized prefix. A count
/// alone cannot be used to project a live cell or a write pin.
pub(crate) struct UnitLayout<T, W>(fn(&T) -> usize, std::marker::PhantomData<W>);
impl<T, W> UnitLayout<T, W> {
    pub(crate) fn count(self, body: &T) -> usize {
        (self.0)(body)
    }
}

#[cfg(test)]
impl GcHeap {
    /// Fixture stores follow the same barrier and extent checks as InstallUnits.
    pub(crate) fn set_vector_element(
        &mut self,
        owner: Gc<crate::test_support::OpaqueVector>,
        index: usize,
        value: Gc<()>,
    ) {
        self.publish_move(owner, value, false, |pin, value| {
            let (_, units) = pin.edit_units(UnitLayout::<_, u32>(
                crate::test_support::OpaqueVector::len,
                std::marker::PhantomData,
            ));
            units[index] = value.offset();
        });
    }
}

impl<T, W> Sealed<LiveUnits<T, W>> for crate::LivePayload<'_> {}
impl<'a, T: SafeTraceable, W: crate::heap::InlineWord + 'a> Access<LiveUnits<T, W>>
    for crate::LivePayload<'a>
{
    type Output = Option<(&'a T, &'a [W])>;
    fn resolve_input(self, Input(layout): Input<LiveUnits<T, W>>) -> Self::Output {
        self.live_units(UnitLayout(layout.0, std::marker::PhantomData))
    }
}

impl<T, W, V, A> Sealed<InstallUnits<T, W, V, A>> for (&mut GcHeap, Gc<T>) {}
impl<T: SafeTraceable, W: crate::heap::InlineWord, V: crate::GcStore, A>
    Access<InstallUnits<T, W, V, A>> for (&mut GcHeap, Gc<T>)
{
    type Output = ();
    #[inline]
    fn resolve_input(
        self,
        Input(InstallUnits(count, value, args, install)): Input<InstallUnits<T, W, V, A>>,
    ) {
        let (heap, owner) = self;
        heap.check_local_target::<T>(owner.raw());
        heap.publish_move(owner, value, false, |pin, value| {
            let (body, units) = pin.edit_units(UnitLayout(count, std::marker::PhantomData));
            install(body, units, value, args);
        });
    }
}

impl<T, W> Sealed<PruneUnits<T, W>> for (&mut GcHeap, Gc<T>) {}
impl<T: SafeTraceable, W: crate::heap::InlineWord> Access<PruneUnits<T, W>>
    for (&mut GcHeap, Gc<T>)
{
    type Output = ();
    #[inline]
    fn resolve_input(self, Input(PruneUnits(count, remove)): Input<PruneUnits<T, W>>) {
        current(self.0, self.1).prune(|pin, marked| {
            let (body, units) = pin.edit_units(UnitLayout(count, std::marker::PhantomData));
            remove(body, units, marked);
        });
    }
}

impl<T, A, R> Sealed<Mutate<T, A, R>> for (&mut GcHeap, Gc<T>) {}
impl<T: SafeTraceable, A, R> Access<Mutate<T, A, R>> for (&mut GcHeap, Gc<T>) {
    type Output = R;
    #[inline(always)]
    fn resolve_input(self, Input(Mutate(args, f)): Input<Mutate<T, A, R>>) -> R {
        current(self.0, self.1).edit::<false, _>(|body| f(body, args))
    }
}

impl<T, V, A, R> Sealed<Install<T, V, A, R>> for (&mut GcHeap, Gc<T>) {}
impl<T: SafeTraceable, V: crate::GcStore, A, R> Access<Install<T, V, A, R>>
    for (&mut GcHeap, Gc<T>)
{
    type Output = R;
    #[inline(always)]
    fn resolve_input(self, Input(Install(value, args, f)): Input<Install<T, V, A, R>>) -> R {
        current(self.0, self.1).install(value, |body, value| f(body, value, args))
    }
}

/// Run a noncapturing operation with primitive input.
///
/// ```compile_fail,E0308
/// use otter_gc::{Gc, raw::ScalarChange, test_support::OpaqueLeaf};
/// fn capture(saved: Gc<OpaqueLeaf>) {
///     let _ = ScalarChange((), |_: &mut OpaqueLeaf, ()| drop(saved));
/// }
/// ```
pub struct ScalarChange<T, A>(pub A, pub fn(&mut T, A));
impl<T, A> Sealed<ScalarChange<T, A>> for GcMut<'_, T> {}
impl<T: SafeTraceable, A: crate::Scalar> Access<ScalarChange<T, A>> for GcMut<'_, T> {
    type Output = ();
    #[inline(always)]
    fn resolve_input(self, Input(ScalarChange(arg, f)): Input<ScalarChange<T, A>>) {
        self.edit::<false, _>(|body| f(body, arg));
    }
}

/// Publish one refreshed root alongside explicitly barriered inputs.
pub struct RootWrite<'a, 's, T, U, A, V>(
    pub &'a Local<'s, U>,
    pub A,
    pub V,
    pub fn(&mut T, A, V) -> &mut Gc<U>,
);
impl<T, U, A, V> Sealed<RootWrite<'_, '_, T, U, A, V>> for GcMut<'_, T> {}
impl<T: SafeTraceable, U: SafeTraceable, A, V: crate::GcStore> Access<RootWrite<'_, '_, T, U, A, V>>
    for GcMut<'_, T>
{
    type Output = ();
    #[inline]
    fn resolve_input(
        self,
        Input(RootWrite(root, args, values, select)): Input<RootWrite<'_, '_, T, U, A, V>>,
    ) {
        self.store_field_with(root, values, |body, values| select(body, args, values));
    }
}

/// Replace the two child words of a rope with one rooted parent and
/// a zero index. The callback receives only the fixed representation.
pub struct Relayout<'a, 's, T, A>(pub &'a Local<'s, T>, pub A, pub fn(&mut T, A, Gc<T>));
impl<T, A> Sealed<Relayout<'_, '_, T, A>> for GcMut<'_, T> {}
impl<T: SafeTraceable, A: crate::Scalar> Access<Relayout<'_, '_, T, A>> for GcMut<'_, T> {
    type Output = ();
    #[inline]
    fn resolve_input(self, Input(Relayout(root, arg, prepare)): Input<Relayout<'_, '_, T, A>>) {
        self.store_relayout(root, |body, edge| prepare(body, arg, edge));
    }
}

/// A single value supplies both the trace and the installation input.
pub struct TracedWrite<T, V>(
    pub V,
    pub fn(&mut V, &mut crate::BodyTracer<'_>),
    pub fn(&mut T, V),
);
impl<T, V> Sealed<TracedWrite<T, V>> for GcMut<'_, T> {}
impl<T: SafeTraceable, V> Access<TracedWrite<T, V>> for GcMut<'_, T> {
    type Output = ();
    #[inline]
    fn resolve_input(self, Input(TracedWrite(value, trace, install)): Input<TracedWrite<T, V>>) {
        self.store_traced(value, trace, install);
    }
}

/// Only the output sink can capture caller state. It never sees the body.
pub struct Drain<T, V, F>(pub F, pub fn(&mut T, &mut dyn FnMut(V)));
impl<T, V, F> Sealed<Drain<T, V, F>> for GcMut<'_, T> {}
impl<T: SafeTraceable, V, F: FnMut(V)> Access<Drain<T, V, F>> for GcMut<'_, T> {
    type Output = ();
    #[inline]
    fn resolve_input(self, Input(Drain(mut sink, drain)): Input<Drain<T, V, F>>) {
        self.edit::<false, _>(|body| drain(body, &mut sink));
    }
}

/// The query and copied input are fixed before admission. No pending
/// metadata access can escape into code that reenters the mutator.
///
/// ```compile_fail,E0308
/// use otter_gc::{EmptyRoots, GcHeap, raw::Metadata, test_support::OpaqueLeaf};
/// fn bad(heap: &mut GcHeap) {
///     let _ = Metadata((), |leaf: &OpaqueLeaf, ()| {
///         heap.collect_minor(EmptyRoots).unwrap();
///         leaf.payload
///     });
/// }
/// ```
pub struct Metadata<T, A: Copy + 'static, R: Copy + 'static>(pub A, pub fn(&T, A) -> R);

impl<T, A: Copy + 'static, R: Copy + 'static> Sealed<Gc<T>> for Metadata<T, A, R> {}
impl<T: SafeTraceable, A: Copy + 'static, R: Copy + 'static> Access<Gc<T>> for Metadata<T, A, R> {
    type Output = R;
    #[inline(always)]
    fn resolve_input(self, Input(edge): Input<Gc<T>>) -> R {
        GcRef::pinned(edge).read_checked::<true, _>(|body| (self.1)(body, self.0))
    }
}
