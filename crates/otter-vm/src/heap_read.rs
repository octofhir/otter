//! VM storage publication, mutator access and compiler reads.
//!
//! # Contents
//! - [store_object_word] guards and publishes an inline field under one object pin.
//! - [WordAllocation] binds a pending body and its sources to one exclusive heap loan.
//! - [RootCurrent], [CurrentMutation], [CurrentEdit] and [CurrentPayload] consume current
//!   VM edges at the operation that publishes, mutates or reads a body.
//! - [`HeapRead`] — what reading object, shape and context bodies needs: a
//!   payload read, the shape tables and, on the mutator, the name interner.
//!   The mutator's [`otter_gc::GcHeap`] and a compiler thread's
//!   [`HeapView`] both answer it.
//! - [`HeapView`] — a compiler thread's read-only view of one isolate's heap.
//!
//! # Invariants
//! - VM storage must be reloaded after a safepoint. Only this module
//!   imports VM storage under the phase that owns the operation.
//! - A queued view holds no read guard. A running bake pins the heap before
//!   refreshing handles and releases it after publishing compilation roots.
//! - Retained shape projections take copied inputs and return copied facts.
//! - A compiler thread reads through a view only while it holds the
//!   isolate's heap-read right, which excludes collection: no body it reads
//!   moves or is freed. Bodies the mutator writes meanwhile may read stale;
//!   every fact baked from them is re-verified before its code is published.
//! - Shape tables are shared ([`crate::mutator_owned::MutatorCell`]); a view
//!   reads them only while the mutator is not writing them, and reads
//!   nothing when it is.
//! - Compiler reads use the isolate atoms already resolved by the mutator
//!   when the relevant bytecode was linked. A view never reads the interner.
//!
//! # See also
//! - `interp::jit_bake_env` — the view's holder.

use crate::collections::weak_table::{
    MapKind, SetKind, WeakTableBody, WeakTableHandle, WeakTableKind,
};
use crate::mutator_owned::MutatorCell;
use crate::object::shape_interner::WeakShapeTables;

use otter_gc::raw::{Drain, Install, Mutate, Read, Relayout, RootWrite, ScalarChange, TracedWrite};
use otter_gc::{Gc, GcHeap, GcMut, GcRef, GcStore, HandleScope, Local, SafeTraceable};

/// Read a tag without exposing a header borrow or accepting an address.
#[inline(always)]
pub(crate) fn current_tag(edge: Gc<()>) -> Option<u8> {
    // SAFETY: VM cell decoding consumes the current word without a safepoint.
    // The caller holds the mutator or compiler read right for this operation.
    resolve(otter_gc::raw::CurrentTag, edge)
}

/// Import current VM storage only while its owner excludes collection.
/// Copied offsets cannot prove identity, even when the type tag matches.
pub(crate) trait RootCurrent {
    /// Publish a current edge in the innermost scope.
    fn local<T: 'static>(&self, gc: Gc<T>, heap: &GcHeap) -> Local<'_, T>;
}

/// Read a storage edge reloaded under the current noncollecting phase.
/// Saved offsets cannot establish this invariant.
pub(crate) trait CurrentPayload {
    /// Project a live edge under its heap borrow.
    #[inline(always)]
    fn read_payload<T: SafeTraceable, R>(&self, handle: Gc<T>, f: impl FnOnce(&T) -> R) -> R {
        self.read_resident(handle, |resident| f(resident))
    }

    /// Preserve the checked cell extent when a reader also needs the tail.
    fn read_resident<T: SafeTraceable, R>(
        &self,
        handle: Gc<T>,
        f: impl FnOnce(&otter_gc::raw::Resident<'_, T>) -> R,
    ) -> R;
}

/// Only metadata without strong GC edges may bypass a compound store's barrier.
/// Dynamic values travel in the separate, traced argument.
pub(crate) trait RootData {}
impl RootData for () {}
impl RootData for usize {}
impl RootData for bool {}
impl RootData for u8 {}
impl RootData for u16 {}
impl RootData for u32 {}
impl RootData for u64 {}
impl RootData for i32 {}
impl RootData for f64 {}
impl RootData for &str {}
impl RootData for &[u8] {}
impl RootData for &[u16] {}
impl RootData for &mut [u8] {}
impl<A: RootData> RootData for Option<A> {}
impl<A: RootData, B: RootData> RootData for (A, B) {}
impl<A: RootData, B: RootData, C: RootData> RootData for (A, B, C) {}
impl RootData for smallvec::SmallVec<[crate::object::MappedArgumentEntry; 4]> {}

/// Typed edges are supplied separately through a reloaded Local.
pub(crate) trait RootValues: GcStore {}
impl RootValues for () {}
impl RootValues for crate::Value {}
impl RootValues for &[crate::Value] {}

/// The parked state defines its own barrier and installation together.
pub(crate) fn park_generator(
    pin: GcMut<'_, crate::generator::GeneratorBody>,
    state: crate::generator::ParkedState,
) {
    use crate::generator::ParkedState;
    resolve(
        pin,
        TracedWrite(state, ParkedState::trace, ParkedState::install),
    )
}

/// A rooted operation fixes its inputs before borrowing the body. The
/// function pointer cannot capture an older offset or the mutator.
pub(crate) trait CurrentEdit<T: SafeTraceable>: Sized {
    fn change_scalar<A: otter_gc::Scalar>(self, arg: A, apply: fn(&mut T, A));
    fn publish_root<U: SafeTraceable, A: RootData, V: RootValues>(
        self,
        source: &Local<'_, U>,
        args: A,
        values: V,
        slot: fn(&mut T, A, V) -> &mut Gc<U>,
    );
    fn publish_layout<A: otter_gc::Scalar>(
        self,
        source: &Local<'_, T>,
        arg: A,
        prepare: fn(&mut T, A, Gc<T>),
    );
    fn drain_into<V>(self, output: &mut Vec<V>, drain: fn(&mut T, &mut dyn FnMut(V)));
}

impl<T: SafeTraceable> CurrentEdit<T> for GcMut<'_, T> {
    #[inline(always)]
    fn change_scalar<A: otter_gc::Scalar>(self, arg: A, apply: fn(&mut T, A)) {
        resolve(self, ScalarChange(arg, apply))
    }
    #[inline]
    fn publish_root<U: SafeTraceable, A: RootData, V: RootValues>(
        self,
        source: &Local<'_, U>,
        args: A,
        values: V,
        slot: fn(&mut T, A, V) -> &mut Gc<U>,
    ) {
        resolve(self, RootWrite(source, args, values, slot))
    }
    #[inline]
    fn publish_layout<A: otter_gc::Scalar>(
        self,
        source: &Local<'_, T>,
        arg: A,
        prepare: fn(&mut T, A, Gc<T>),
    ) {
        resolve(self, Relayout(source, arg, prepare))
    }
    #[inline]
    fn drain_into<V>(self, output: &mut Vec<V>, drain: fn(&mut T, &mut dyn FnMut(V))) {
        resolve(self, Drain(|v| output.push(v), drain))
    }
}

/// Extend only the unused suffix of an existing Latin-1 tail. The caller
/// supplies the range and the lock excludes the marker during publication.
pub(crate) fn extend_tail<T: SafeTraceable>(
    heap: &mut GcHeap,
    tail: Gc<T>,
    op: otter_gc::raw::AppendBytes<'_, T>,
) {
    resolve((heap, tail), op)
}

/// Edit current engine storage. The caller must barrier new outgoing edges.
pub(crate) trait CurrentMutation {
    /// Edit metadata in the current noncollecting phase. The operation
    /// cannot capture caller state. Incoming edges require a store.
    fn edit_current<T: SafeTraceable, A: RootData, R>(
        &mut self,
        owner: Gc<T>,
        args: A,
        edit: fn(&mut T, A) -> R,
    ) -> R;
    /// Publish the same incoming edges that the write barrier observed.
    fn store_with<T: SafeTraceable, V: GcStore, A: RootData, R>(
        &mut self,
        owner: Gc<T>,
        value: V,
        args: A,
        install: fn(&mut T, V, A) -> R,
    ) -> R;

    /// Borrow the fixed slab and its physical tail after recording incoming edges.
    fn install_words<T: otter_gc::heap::DensePayload, V: GcStore, A: RootData, R>(
        &mut self,
        owner: Gc<T>,
        value: V,
        args: A,
        install: fn(&mut T, &mut [u64], V, A) -> R,
    ) -> R;

    /// Move a prepared value into the selected traced field.
    fn store_field<T: SafeTraceable, V: GcStore>(
        &mut self,
        owner: Gc<T>,
        value: V,
        field: fn(&mut T) -> &mut V,
    );

    /// Replace one direct primitive field without lending the body.
    fn set_scalar<T: SafeTraceable, F: otter_gc::Scalar>(
        &mut self,
        owner: Gc<T>,
        field: otter_gc::GcField<T, F>,
        value: F,
    );
}

// Only synchronous operations on freshly loaded engine storage enter
// here. A metadata query carries the complete operation in its phase.
#[inline(always)]
fn resolve<I, P: otter_gc::raw::Access<I>>(phase: P, input: I) -> P::Output {
    // SAFETY: mutator inputs are fresh allocations, reloaded roots or live
    // fields. Compiler inputs are refreshed under the active read guard.
    // Shape owners retain their immutable old lineage, and only atomic
    // feedback can change during the fixed, noncollecting query.
    // Allocation inputs are traced through admission. Child selectors
    // project only the pinned parent’s strong fields. Tail growth checks
    // the private live slab layout before moving its bitmap and zeroing
    // the newly reserved suffix. It never adds a traced value.
    // Strings select the exact initialized unit width or pair form from
    // their pinned discriminant. A slice's second word is only an index.
    // Every reserved inline slot is initialized before a resident object
    // can enter here. Inline writes use the owner’s insertion barrier.
    // Property reads and layout verification see an installed body and its own
    // suffix before either may move or be replaced. Stores are covered by
    // the object's barrier. The slab defines its own initialized extent.
    // Native stores consume the guarded header or data base and exact
    // stored value before any safepoint. The address never escapes.
    // Trimming accepts only the array's sole private tagged slab. Its
    // direct field is republished along with the repaired shell caches.
    // NativeCtx retains this same isolate through synchronous reentry.
    // Tenured captures stay rooted. Their extent is fixed at allocation
    // and only the collector rewrites live words during a native call.
    // Exclusive edits consume the current pin. VM callers maintain valid
    // layouts, record incoming edges and prune only during post-mark.
    // Weak walks start from a stopped collection's exclusive borrow.
    // Each owner has a private table, and workers have already joined.
    unsafe { otter_gc::raw::resolve(phase, input) }
}

/// Stopped ephemeron hooks follow only the current owner's table.
pub(crate) fn walk_weak_map(
    owner: &mut crate::collections::WeakMapBody,
    visitor: &mut otter_gc::trace::EphemeronVisitor<'_>,
) {
    let _ = resolve(
        (
            owner,
            |body: &mut WeakTableBody<MapKind>, units: &mut [u32]| body.walk(units, visitor),
        ),
        crate::collections::WeakMapBody::TABLE,
    );
}
pub(crate) fn walk_weak_set(
    owner: &mut crate::collections::WeakSetBody,
    visitor: &mut otter_gc::trace::EphemeronVisitor<'_>,
) {
    let _ = resolve(
        (
            owner,
            |body: &mut WeakTableBody<SetKind>, units: &mut [u32]| body.walk(units, visitor),
        ),
        crate::collections::WeakSetBody::TABLE,
    );
}

/// Every table is allocated with a completely initialized u32 tail.
pub(crate) fn weak_units<'a, K: WeakTableKind>(
    resident: &'a otter_gc::raw::Resident<'_, WeakTableBody<K>>,
) -> &'a [u32] {
    resolve(
        resident,
        otter_gc::raw::InlineUnits::<u32>::new(resident.unit_count()),
    )
}
pub(crate) fn live_weak_map(
    live: otter_gc::LivePayload<'_>,
) -> Option<(&WeakTableBody<MapKind>, &[u32])> {
    resolve(
        live,
        otter_gc::raw::LiveUnits::<WeakTableBody<MapKind>, u32>::new(WeakTableBody::unit_count),
    )
}

pub(crate) fn install_weak_units<K: WeakTableKind, V: GcStore, A: RootData>(
    heap: &mut GcHeap,
    table: WeakTableHandle<K>,
    value: V,
    args: A,
    install: fn(&mut WeakTableBody<K>, &mut [u32], V, A),
) {
    resolve(
        (heap, table),
        otter_gc::raw::InstallUnits(WeakTableBody::unit_count, value, args, install),
    )
}
pub(crate) fn prune_weak_table<K: WeakTableKind>(heap: &mut GcHeap, table: WeakTableHandle<K>) {
    resolve(
        (heap, table),
        otter_gc::raw::PruneUnits(WeakTableBody::<K>::unit_count, WeakTableBody::prune),
    )
}

/// Resident string storage can only be selected by the current tag.
/// An index is never decoded as a handle, even if its bits look like one.
pub(crate) mod string_tail {
    use super::resolve;
    use crate::string::gc_body::{
        JsStringBody, JsStringHandle, STRING_REPR_SEQ_FLAT, STRING_REPR_SEQ_LATIN1,
    };
    use otter_gc::raw::{InlineUnits, Resident};

    /// Use the pin's own extent. The width is fixed by this same body's tag.
    #[inline(always)]
    pub(crate) fn flat<'a>(
        body: &'a Resident<'_, JsStringBody>,
    ) -> Option<crate::string::gc_body::CodeUnits<'a>> {
        use crate::string::gc_body::CodeUnits;
        let len = body.len() as usize;
        match body.repr_tag() {
            STRING_REPR_SEQ_LATIN1 => Some(CodeUnits::Latin1(resolve(body, InlineUnits::new(len)))),
            STRING_REPR_SEQ_FLAT => Some(CodeUnits::Utf16(resolve(body, InlineUnits::new(len)))),
            _ => None,
        }
    }

    #[inline(always)]
    pub(crate) fn children(body: &Resident<'_, JsStringBody>) -> [JsStringHandle; 2] {
        assert!(body.is_cons(), "not a rope");
        body.children()
    }

    #[inline(always)]
    pub(crate) fn view(body: &Resident<'_, JsStringBody>) -> (JsStringHandle, u32) {
        assert!(body.is_slice(), "not a slice");
        (
            body.children()[0],
            resolve(body, InlineUnits::<u32>::new(1))[0],
        )
    }

    #[inline(always)]
    pub(crate) fn wide<'a>(body: &'a Resident<'_, JsStringBody>) -> &'a [u16] {
        assert_eq!(
            body.repr_tag(),
            STRING_REPR_SEQ_FLAT,
            "not a sequential WTF-16 string"
        );
        resolve(body, InlineUnits::new(body.len() as usize))
    }

    #[inline(always)]
    pub(crate) fn latin1<'a>(body: &'a Resident<'_, JsStringBody>) -> &'a [u8] {
        assert_eq!(
            body.repr_tag(),
            STRING_REPR_SEQ_LATIN1,
            "not a sequential Latin-1 string"
        );
        resolve(body, InlineUnits::new(body.len() as usize))
    }
}

/// The rooted capture bank stays tenured across synchronous native calls.
/// Only its read-only words cross reentry, never a borrow of the context.
#[inline]
pub(crate) fn with_captures<'rt, R>(
    ctx: &mut crate::NativeCtx<'rt>,
    root: &Local<'_, crate::value_slab::ValueSlabBody>,
    visit: impl FnOnce(&mut crate::NativeCtx<'rt>, &[otter_gc::heap::SharedWord]) -> R,
) -> R {
    resolve(
        (ctx, root),
        otter_gc::raw::SharedWindow {
            heap: crate::NativeCtx::heap,
            length: crate::value_slab::ValueSlabBody::len,
            visit,
        },
    )
}

/// Read a property slot without borrowing a concurrently edited bank.
#[inline(always)]
pub(crate) fn load_inline(owner: &crate::object::ObjectBody, index: usize) -> crate::Value {
    crate::Value::from_abi_bits(resolve(owner, otter_gc::raw::InlineLoad(index)))
}

/// Use the live object's shape to select a writable inline field. A miss
/// releases the pin without a barrier. Only the original value is published.
#[inline]
pub(crate) fn store_object_word<A, R>(
    heap: &mut GcHeap,
    owner: crate::JsObject,
    value: crate::Value,
    args: A,
    select: fn(&crate::object::ObjectBody, A) -> Option<(usize, R)>,
) -> Option<R> {
    resolve(
        (heap, owner),
        otter_gc::raw::StoreWord {
            value,
            encode: crate::Value::to_abi_bits,
            args,
            select,
        },
    )
}

/// Context layout checks select the slot before publication. The barrier
/// and the stored word always use the same value, even for an extension.
#[inline(always)]
pub(crate) fn store_context_word<A: RootData, R: RootData>(
    heap: &mut GcHeap,
    owner: crate::context::ContextHandle,
    value: crate::Value,
    args: A,
    select: fn(&crate::context::ContextBody, A) -> Option<(usize, R)>,
) -> Option<R> {
    resolve(
        (heap, owner),
        otter_gc::raw::StoreWord {
            value,
            encode: crate::Value::to_abi_bits,
            args,
            select,
        },
    )
}

/// Publish one field without lending the bank to caller code.
#[inline(always)]
pub(crate) fn store_inline(
    owner: &mut crate::object::ObjectBody,
    index: usize,
    value: crate::Value,
) {
    resolve(
        owner,
        otter_gc::raw::InlineStore(index, value.to_abi_bits()),
    )
}

/// Only the installed suffix inherits the object's existing borrow.
#[inline(always)]
pub(crate) fn property_suffix(
    body: &crate::object::ObjectBody,
) -> otter_gc::GcRef<'_, crate::object::slot_slab::SlotSlabBody> {
    resolve(body, crate::object::ObjectBody::SUFFIX)
}

/// Read the published slot without lending a reference to a changing slab.
#[inline(always)]
pub(crate) fn load_property_suffix(body: &crate::object::ObjectBody, index: usize) -> crate::Value {
    crate::Value::from_abi_bits(resolve((body, index), crate::object::ObjectBody::SUFFIX))
}

/// Drop old edges while the owner still selects the exact retired bank.
#[inline(always)]
pub(crate) fn clear_property_suffix(body: &mut crate::object::ObjectBody) {
    resolve(
        body,
        otter_gc::raw::SuffixAccess::Clear(
            crate::object::ObjectBody::SUFFIX,
            crate::Value::undefined().to_abi_bits(),
        ),
    )
}

/// A single atomic store cannot conflict with the concurrent word reader.
#[inline(always)]
pub(crate) fn store_property_suffix(
    body: &mut crate::object::ObjectBody,
    index: usize,
    value: crate::Value,
) {
    resolve(
        body,
        otter_gc::raw::SuffixAccess::Store(
            crate::object::ObjectBody::SUFFIX,
            index,
            value.to_abi_bits(),
        ),
    );
}

/// Follow the initialized bank without consulting a concurrently visited shape.
#[inline]
pub(crate) fn trace_property_suffix(
    body: &mut crate::object::ObjectBody,
    tracer: &mut otter_gc::BodyTracer<'_>,
) {
    resolve(
        body,
        otter_gc::raw::SuffixAccess::Trace(crate::object::ObjectBody::SUFFIX, tracer),
    );
}

/// Verify both extents of a resident object without exporting the
/// suffix address or borrowing its words.
#[cfg(debug_assertions)]
pub(crate) fn resident_layout(body: &crate::object::ObjectBody) -> (usize, Option<(usize, usize)>) {
    resolve(body, crate::object::ObjectBody::RESIDENT_LAYOUT)
}

/// Record the guarded native field store without exporting a header pointer.
#[inline]
pub(crate) fn generated_store(heap: &mut GcHeap, address: usize, value: crate::Value) {
    resolve(heap, otter_gc::raw::GeneratedStore(address, value));
}

/// Record only the initialized tagged slot written by the native store.
#[inline]
pub(crate) fn generated_element_store(
    heap: &mut GcHeap,
    base: usize,
    index: usize,
    value: crate::Value,
) {
    resolve(
        heap,
        otter_gc::raw::GeneratedWordStore {
            base,
            index,
            value,
            dirty: crate::array::elements::ElementSlabBody::mark_generated_slot,
        },
    );
}

/// Move one private tagged prefix and publish the repaired owner together.
#[inline]
pub(crate) fn trim_dense_head(
    heap: &mut GcHeap,
    owner: crate::array::JsArray,
) -> Option<crate::Value> {
    resolve((heap, owner), crate::array::trim_dense_head())
}

impl RootCurrent for HandleScope {
    #[inline]
    fn local<T: 'static>(&self, edge: Gc<T>, heap: &GcHeap) -> Local<'_, T> {
        resolve((heap, self), edge)
    }
}

impl CurrentPayload for GcHeap {
    #[inline(always)]
    fn read_resident<T: SafeTraceable, R>(
        &self,
        edge: Gc<T>,
        f: impl FnOnce(&otter_gc::raw::Resident<'_, T>) -> R,
    ) -> R {
        inspect(self, edge, |pin| pin.read_resident(f))
    }
}

/// Only synchronous inspection is permitted. A pin can neither escape the
/// callback nor be reused as the input of a later read or write.
#[inline(always)]
pub(crate) fn inspect<T: SafeTraceable, R>(
    heap: &GcHeap,
    edge: Gc<T>,
    f: impl for<'h> FnOnce(GcRef<'h, T>) -> R,
) -> R {
    resolve(otter_gc::raw::Inspect(heap, f), edge)
}

/// Read links from the pinned parent only. Child pins cannot outlive it.
#[inline(always)]
pub(crate) fn children<'h, T: SafeTraceable, U: SafeTraceable, A: RootData, R, const N: usize>(
    parent: GcRef<'h, T>,
    args: A,
    project: otter_gc::raw::ChildSelector<T, U, A, R, N>,
) -> (R, [Option<GcRef<'h, U>>; N]) {
    resolve(&parent, otter_gc::raw::Children(args, project))
}

/// The dense limit and both candidate stores belong to one array.
#[inline(always)]
pub(crate) fn array_storage<'h>(
    parent: GcRef<'h, crate::array::ArrayBody>,
) -> (
    usize,
    Option<GcRef<'h, crate::array::elements::ElementSlabBody>>,
    Option<GcRef<'h, crate::array::ArrayExoticSlots>>,
) {
    resolve(
        &parent,
        otter_gc::raw::ChildPair(|body: &crate::array::ArrayBody| {
            (body.dense_len(), body.slab, body.exotic)
        }),
    )
}

/// Visit selected links from one pinned tail. The noncapturing selector
/// reads one value at a time from the projected live prefix.
#[inline(always)]
pub(crate) fn word_links<
    'h,
    V: Copy + 'static,
    T: otter_gc::heap::DensePayload,
    U: SafeTraceable,
>(
    parent: GcRef<'h, T>,
    count: usize,
    project: otter_gc::raw::WordSlice<T, V>,
    select: fn(V) -> Option<Gc<U>>,
    visit: impl FnMut(usize, Option<GcRef<'h, U>>),
) -> Option<()> {
    resolve(
        &parent,
        otter_gc::raw::WordLinks(count, project, select, visit),
    )
}

/// Always follow the private edge of a borrowed object. The exclusive
/// operation inherits its owner's barrier and cannot carry out a reference.
#[inline(always)]
pub(crate) fn read_exotic<R>(
    owner: &crate::object::ObjectBody,
    read: impl FnOnce(&crate::object::ExoticSlots) -> R,
) -> Option<R> {
    resolve((owner, read), crate::object::EXOTIC_CHILD)
}
#[inline(always)]
pub(crate) fn edit_exotic<R>(
    owner: &mut crate::object::ObjectBody,
    edit: impl FnOnce(&mut crate::object::ExoticSlots) -> R,
) -> Option<R> {
    resolve((owner, edit), crate::object::EXOTIC_CHILD)
}

/// Integer-only tables remain exclusively owned by their object sidecar.
/// Both operations follow a direct field in the current borrow. No previous
/// offset, caller-supplied capacity or reference to the child escapes.
#[inline(always)]
pub(crate) fn read_table<T: SafeTraceable, W: otter_gc::heap::InlineWord, R>(
    owner: &crate::object::ExoticSlots,
    layout: crate::object::TableLayout<T, W>,
    read: impl FnOnce(&T, &[W]) -> R,
) -> Option<R> {
    resolve((owner, read), layout.into_spec())
}

#[inline(always)]
pub(crate) fn edit_table<T: SafeTraceable, W: otter_gc::heap::InlineWord, R>(
    owner: &mut crate::object::ExoticSlots,
    layout: crate::object::TableLayout<T, W>,
    edit: impl FnOnce(&mut T, &mut [W]) -> R,
) -> Option<R> {
    resolve((owner, edit), layout.into_spec())
}

#[inline(always)]
pub(crate) fn table_units<'a, T: SafeTraceable, W: otter_gc::heap::InlineWord + 'a>(
    resident: &'a otter_gc::raw::Resident<'_, T>,
    layout: crate::object::TableLayout<T, W>,
) -> &'a [W] {
    let count = layout.into_spec().unit_count(resident);
    resolve(resident, otter_gc::raw::InlineUnits::<W>::new(count))
}

/// Edit a complete nonconcurrent bank. Only the barrier input can carry
/// incoming edges. The installer cannot capture a prior heap observation.
#[inline]
pub(crate) fn install_bank<T: otter_gc::heap::WordPayload<Word = u64>, V: GcStore, A: RootData>(
    heap: &mut GcHeap,
    owner: Gc<T>,
    value: V,
    args: A,
    apply: fn(&mut T, &mut [u64], V, A),
) {
    resolve(
        (heap, owner),
        otter_gc::raw::InstallBank(value, args, apply),
    )
}

/// One pending body with an exclusive heap loan. Its inputs cannot go
/// stale between choosing a layout and consuming the allocation. The
/// initializer gets the same pinned inputs and word bank in either case.
pub(crate) trait WordAllocation<T>: Sized {
    fn try_place(self) -> Option<Gc<T>>;
    fn allocate(
        self,
        roots: &mut otter_gc::raw::PendingRoots<'_>,
    ) -> Result<Gc<T>, otter_gc::OutOfMemory>;
}

struct WordRequest<'a, T, S, F, const N: usize> {
    heap: &'a mut GcHeap,
    inputs: [Gc<S>; N],
    value: T,
    capacity: usize,
    fill: F,
}

impl<T: SafeTraceable, S: SafeTraceable, F, const N: usize> WordAllocation<T>
    for WordRequest<'_, T, S, F, N>
where
    F: for<'h> FnOnce(&mut T, [GcRef<'h, S>; N], &mut [u64]),
{
    #[inline]
    fn try_place(self) -> Option<Gc<T>> {
        resolve(
            (self.heap, self.inputs),
            otter_gc::raw::AllocateWords(self.value, self.capacity, (), self.fill),
        )
    }

    #[inline]
    fn allocate(
        self,
        roots: &mut otter_gc::raw::PendingRoots<'_>,
    ) -> Result<Gc<T>, otter_gc::OutOfMemory> {
        resolve(
            (self.heap, self.inputs),
            otter_gc::raw::AllocateWords(self.value, self.capacity, roots, self.fill),
        )
    }
}

/// Bind the current inputs before lending the heap to either allocator.
#[inline]
pub(crate) fn words_from<T: SafeTraceable, S: SafeTraceable, const N: usize>(
    heap: &mut GcHeap,
    inputs: [Gc<S>; N],
    value: T,
    capacity: usize,
    fill: impl for<'h> FnOnce(&mut T, [GcRef<'h, S>; N], &mut [u64]),
) -> impl WordAllocation<T> {
    WordRequest {
        heap,
        inputs,
        value,
        capacity,
        fill,
    }
}

/// Grow trailing storage in place, measured in u64 slots. Both sizing and initialization use
/// the same scalar request and cannot capture a second storage edge.
#[inline]
pub(crate) fn grow_words<T: otter_gc::heap::DensePayload, A: RootData + Copy>(
    heap: &mut GcHeap,
    owner: Gc<T>,
    args: A,
    size: fn(&T, A) -> Option<usize>,
    initialize: fn(&mut T, &mut [u64], A),
) -> bool {
    resolve(
        (heap, owner),
        otter_gc::raw::GrowWords(args, size, initialize),
    )
}

/// Continue a grouped allocation after a typed write to its placed slab.
/// The active carve keeps the owner and all batch values current.
#[inline]
pub(crate) fn install_group_words<T: otter_gc::heap::DensePayload>(
    carve: &mut otter_gc::CellCarve<'_>,
    owner: Gc<T>,
    values: &[crate::Value],
    start: usize,
    install: fn(&mut T, &mut [u64], &[crate::Value], usize),
) {
    resolve(
        (carve, owner),
        otter_gc::raw::InstallWords(values, start, install),
    )
}

/// A no-collection copy uses a single validated source for either placement.
#[inline]
pub(crate) fn copy_cell<T: otter_gc::heap::DensePayload>(
    heap: &mut GcHeap,
    source: Gc<T>,
    value: T,
    words: usize,
    required: bool,
    copy: fn(&mut T, &mut [u64], GcRef<'_, T>),
) -> Result<Option<Gc<T>>, otter_gc::OutOfMemory> {
    resolve(
        (heap, source),
        otter_gc::raw::CopyCell(value, words, required, copy),
    )
}

impl CurrentMutation for GcHeap {
    #[inline(always)]
    fn install_words<T: otter_gc::heap::DensePayload, V: GcStore, A: RootData, R>(
        &mut self,
        owner: Gc<T>,
        value: V,
        args: A,
        install: fn(&mut T, &mut [u64], V, A) -> R,
    ) -> R {
        resolve(
            (self, owner),
            otter_gc::raw::InstallWords(value, args, install),
        )
    }

    #[inline(always)]
    fn edit_current<T: SafeTraceable, A: RootData, R>(
        &mut self,
        owner: Gc<T>,
        args: A,
        edit: fn(&mut T, A) -> R,
    ) -> R {
        resolve((self, owner), Mutate(args, edit))
    }
    #[inline(always)]
    fn store_with<T: SafeTraceable, V: GcStore, A: RootData, R>(
        &mut self,
        owner: Gc<T>,
        value: V,
        args: A,
        install: fn(&mut T, V, A) -> R,
    ) -> R {
        resolve((self, owner), Install(value, args, install))
    }

    #[inline]
    fn store_field<T: SafeTraceable, V: GcStore>(
        &mut self,
        owner: Gc<T>,
        value: V,
        field: fn(&mut T) -> &mut V,
    ) {
        resolve(
            (self, owner),
            Install(value, field, |body: &mut T, value, field| {
                *field(body) = value
            }),
        );
    }

    #[inline(always)]
    fn set_scalar<T: SafeTraceable, F: otter_gc::Scalar>(
        &mut self,
        owner: Gc<T>,
        field: otter_gc::GcField<T, F>,
        value: F,
    ) {
        resolve((self, owner), otter_gc::raw::SetScalar(field, value))
    }
}

/// What reading heap bodies needs.
pub(crate) trait HeapRead: CurrentPayload {
    /// Only the mutator can read a mutable descriptor bank. A compiler
    /// probe must decline the bake before treating an unavailable key as absent.
    fn lookup_symbol_bank(
        &self,
        owner: &crate::object::ObjectBody,
        key: crate::symbol::SymbolHandle,
    ) -> crate::object::PropertyLookup;

    /// Run `f` over the isolate's shape tables; `None` when they cannot be
    /// read now.
    fn with_shape_tables<R>(&self, f: impl FnOnce(&WeakShapeTables) -> R) -> Option<R>;

    /// The external-reference index of `addr`; `None` when never interned or
    /// unreadable now.
    fn external_ref(&self, addr: usize) -> Option<u32>;

    /// The allocation-site records, whose registered entries never move.
    fn allocation_sites(&self) -> &otter_gc::pretenuring::SiteDirectory;
}

impl HeapRead for otter_gc::GcHeap {
    #[inline]
    fn lookup_symbol_bank(
        &self,
        owner: &crate::object::ObjectBody,
        key: crate::symbol::SymbolHandle,
    ) -> crate::object::PropertyLookup {
        owner.lookup_symbol_bank(self, key)
    }

    #[inline]
    fn with_shape_tables<R>(&self, f: impl FnOnce(&WeakShapeTables) -> R) -> Option<R> {
        crate::object::shape_interner::ShapeInterner::with_tables(self, f)
    }

    #[inline]
    fn external_ref(&self, addr: usize) -> Option<u32> {
        self.external_refs().lookup(addr)
    }

    fn allocation_sites(&self) -> &otter_gc::pretenuring::SiteDirectory {
        otter_gc::GcHeap::allocation_sites(self).directory_ref()
    }
}

/// A compiler thread's read-only view of one isolate's heap.
pub(crate) struct HeapView {
    right: std::sync::Arc<otter_gc::read_right::HeapReadRight>,
    guard: Option<otter_gc::read_right::HeapReadGuard>,
    /// A read met the mutator changing a shared table: what the bake
    /// read is incomplete, and it is retried.
    contended: std::cell::Cell<bool>,
    shape_tables: std::sync::Arc<MutatorCell<WeakShapeTables>>,
    external_refs: std::sync::Arc<otter_gc::external_refs::SharedExternalRefs>,
    allocation_sites: std::sync::Arc<otter_gc::pretenuring::SiteDirectory>,
}

impl HeapView {
    pub(crate) fn enter(&mut self) {
        assert!(self.guard.is_none());
        self.guard = Some(self.right.read());
    }

    pub(crate) fn guard(&self) -> &otter_gc::read_right::HeapReadGuard {
        self.guard.as_ref().expect("bake outside heap read phase")
    }

    /// Whether a read since the view was made met the mutator writing.
    pub(crate) fn contended(&self) -> bool {
        self.contended.get()
    }

    /// The view of `heap`, for one of its compilations.
    pub(crate) fn of(heap: &otter_gc::GcHeap) -> Self {
        Self {
            right: heap.read_right(),
            guard: None,
            contended: std::cell::Cell::new(false),
            shape_tables: crate::object::shape_interner::ShapeInterner::shared_tables(heap),
            external_refs: heap.shared_external_refs(),
            allocation_sites: heap.allocation_sites().directory(),
        }
    }
}

impl CurrentPayload for HeapView {
    #[inline]
    fn read_resident<T: SafeTraceable, R>(
        &self,
        handle: Gc<T>,
        f: impl FnOnce(&otter_gc::raw::Resident<'_, T>) -> R,
    ) -> R {
        resolve(Read(self.guard(), f), handle)
    }
}

impl HeapRead for HeapView {
    fn lookup_symbol_bank(
        &self,
        _: &crate::object::ObjectBody,
        _: crate::symbol::SymbolHandle,
    ) -> crate::object::PropertyLookup {
        self.contended.set(true);
        crate::object::PropertyLookup::Absent
    }

    fn with_shape_tables<R>(&self, f: impl FnOnce(&WeakShapeTables) -> R) -> Option<R> {
        let Some(tables) = self.shape_tables.read_briefly() else {
            self.contended.set(true);
            return None;
        };
        Some(f(&tables))
    }

    fn external_ref(&self, addr: usize) -> Option<u32> {
        crate::mutator_owned::retry_briefly(|| self.external_refs.try_lookup(addr).ok())
            .unwrap_or_else(|| {
                self.contended.set(true);
                None
            })
    }

    fn allocation_sites(&self) -> &otter_gc::pretenuring::SiteDirectory {
        &self.allocation_sites
    }
}

/// A live owner keeps its immutable old-space shape chain pinned. Reads
/// occur on the mutator or during a compiler read phase.
#[inline]
pub(crate) fn read_shape<A: Copy + 'static, R: Copy + 'static>(
    shape: crate::object::ShapeHandle,
    arg: A,
    project: fn(&crate::object::shape_body::ShapeBody, A) -> R,
) -> R {
    resolve(otter_gc::raw::Metadata(arg, project), shape)
}

impl RootData for crate::property_atom::AtomId {}
impl RootData for isize {}
impl RootData for std::sync::Arc<crate::object::prototype_validity::PrototypeValidity> {}
impl RootData for &crate::array::ArrayIndexedSnapshot {}
impl RootData for &crate::regexp::RegExpPattern {}
