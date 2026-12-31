//! Lifetimes of heap assumptions retained by compiled code.
//!
//! # Contents
//! - [`CompilationRoot`] owns embedded proof allocations and identity cells.
//! - [`CalleeIdentityCell`] caches the callee a generated call site proved.
//! - [`InstanceofCell`] caches the target an `instanceof` site proved, with
//!   the prototype OrdinaryHasInstance searches for and one direct receiver shape.
//! - Weak processing relocates live cache entries and forgets dead ones.
//! - Installation retains only identity cells used by finalized native code.
//! - [`CompileProofs`] — where a compilation reading feedback names the
//!   shapes and validity proofs it embeds.
//!
//! # Invariants
//! - Compile sessions retain every embedded allocation until installation;
//!   an observation's payload remains weak even while its cell is retained.
//! - Prepared inline candidates do not become installed-code owners merely
//!   by existing. Emitted references and finalized validity dependencies select
//!   identity cells; other proof-root classes retain their existing ownership.
//! - Installed generations retain roots through invalidation until physical
//!   retirement, including while an active frame can return into their code.
//! - Shapes are pinned GC cells; validity cells are address-stable Rust
//!   allocations containing no GC references.
//! - Writable callee and `instanceof` caches never own their observed values.
//!   Minor and full weak processing rewrite surviving handles before reuse
//!   or clear a dead entry before its offset can name another allocation.
//! - A held identity is an embedded constant, not a writable cache: the same
//!   carrier traces that value strongly for the generation's lifetime.
//! - Source reclamation retires generations with roots that may transitively
//!   own source ids before its census. It never empties an embedded constant.
//! - The VM also empties an `instanceof` cache before a closure that ever
//!   filled one changes its `prototype`, own properties or `[[Prototype]]`
//!   (see `Interpreter::retire_instanceof_proofs_for`).
//!
//! # See also
//! - [`crate::jit_registry`] for installed generations.
//! - [`crate::object::prototype_validity`] for mutation dependencies.

#![forbid(unsafe_code)]

use otter_gc::raw::AtomicWeakSlot;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::object::{ShapeHandle, prototype_validity::PrototypeValidity};
use otter_gc::raw::RawGc;

/// Where a compilation reading feedback names what its code embeds: each
/// shape and validity proof it keeps becomes one of its roots.
pub(crate) trait CompileProofs {
    /// Name `shape` in the code being compiled; `None` when the shape cannot
    /// authorize a native proof.
    fn shape(&mut self, shape: ShapeHandle) -> Option<u32>;
    /// Name the dictionary shape `shape` in the code being compiled. Such a
    /// shape proves only an object's dictionary mode and prototype, so it
    /// guards only a key-table read; `None` for any other shape.
    fn dictionary_shape(&mut self, shape: ShapeHandle) -> Option<u32>;
    /// Retain `cell` while it still holds; `None` once retired.
    fn validity(
        &mut self,
        cell: &Arc<PrototypeValidity>,
    ) -> Option<crate::jit::JitPrototypeValidity>;
}

impl<S, V> CompileProofs for (S, V)
where
    S: FnMut(ShapeHandle) -> Option<u32>,
    V: FnMut(&Arc<PrototypeValidity>) -> Option<crate::jit::JitPrototypeValidity>,
{
    fn shape(&mut self, shape: ShapeHandle) -> Option<u32> {
        (self.0)(shape)
    }

    fn dictionary_shape(&mut self, shape: ShapeHandle) -> Option<u32> {
        (self.0)(shape)
    }

    fn validity(
        &mut self,
        cell: &Arc<PrototypeValidity>,
    ) -> Option<crate::jit::JitPrototypeValidity> {
        (self.1)(cell)
    }
}

/// The last callee value one generated call site proved to be its baked
/// target. A later call with the identical value skips the full proof; any
/// other value takes the proof and, on success, replaces the cached one.
#[derive(Debug)]
pub(crate) struct CalleeIdentityCell {
    value: AtomicU64,
    strong: bool,
}

impl CalleeIdentityCell {
    /// Bits no `Value` encoding produces: an empty cell matches nothing.
    pub(crate) const EMPTY: u64 = u64::MAX;

    pub(crate) fn new() -> Self {
        Self {
            value: AtomicU64::new(Self::EMPTY),
            strong: false,
        }
    }

    /// A populated weak cache entry, as after a successful generated probe.
    #[cfg(test)]
    pub(crate) fn weak_for_test(value: crate::Value) -> Self {
        Self {
            value: AtomicU64::new(value.to_bits()),
            strong: false,
        }
    }

    /// A strong constant cell, which generated code reads or compares.
    pub(crate) fn holding(value: crate::Value) -> Self {
        Self {
            value: AtomicU64::new(value.to_bits()),
            strong: true,
        }
    }

    /// Address generated code reads and writes.
    pub(crate) fn address(&self) -> u64 {
        self.value.as_ptr() as u64
    }

    /// The value a strong cell holds, as the collector last rewrote it.
    pub(crate) fn held(&self) -> crate::Value {
        crate::Value::from_abi_bits(self.value.load(Ordering::Relaxed))
    }

    pub(crate) fn trace(&self, visitor: &mut otter_gc::RootTrace<'_>) {
        if !self.strong {
            return;
        }
        let mut value = self.held();
        match visitor {
            otter_gc::RootTrace::Mark(mark) => otter_gc::GcStore::visit_gc_edges(&value, *mark),
            otter_gc::RootTrace::Relocate(pass) => {
                let before = value.to_bits();
                value.relocate_root(pass);
                if before != value.to_bits() {
                    self.value.store(value.to_bits(), Ordering::Relaxed);
                }
            }
        }
    }

    fn process_weak(&self, visitor: &mut dyn FnMut(RawGc) -> Option<RawGc>) {
        if !self.strong {
            let bits = self.value.load(Ordering::Relaxed);
            self.value.store(
                rewritten_weak_bits(bits, visitor).unwrap_or(Self::EMPTY),
                Ordering::Relaxed,
            );
        }
    }
}

/// Keep a Value's immediate representation or rewrite only its cage offset.
fn rewritten_weak_bits(bits: u64, visitor: &mut dyn FnMut(RawGc) -> Option<RawGc>) -> Option<u64> {
    if !crate::value::tag::is_cell_bits(bits) {
        return Some(bits);
    }
    visitor(crate::Value::from_abi_bits(bits).as_raw_gc()?)
        .map(|raw| (bits & !u64::from(u32::MAX)) | u64::from(raw.offset()))
}

/// The last `instanceof` target one generated site proved to answer through
/// the default `@@hasInstance`: an ordinary closure without own properties
/// or a `[[Prototype]]` override, whose `prototype` held an ordinary object,
/// with that object. A later test against the identical target reads the
/// cached prototype; the VM empties the cell before any change that could
/// alter that answer becomes observable. A positive direct link can also
/// memoize the receiver's immutable shape with that same target.
#[derive(Debug)]
#[repr(C)]
pub(crate) struct InstanceofCell {
    target: AtomicU64,
    prototype: AtomicU64,
    receiver_shape: AtomicWeakSlot,
}

const _: () = assert!(
    std::mem::offset_of!(InstanceofCell, target)
        == crate::jit::JIT_INSTANCEOF_CELL_TARGET_OFFSET as usize
);
const _: () = assert!(
    std::mem::offset_of!(InstanceofCell, prototype)
        == crate::jit::JIT_INSTANCEOF_CELL_PROTOTYPE_OFFSET as usize
);
const _: () = assert!(
    std::mem::offset_of!(InstanceofCell, receiver_shape)
        == crate::jit::JIT_INSTANCEOF_CELL_RECEIVER_SHAPE_OFFSET as usize
);

impl InstanceofCell {
    pub(crate) fn new() -> Self {
        Self {
            target: AtomicU64::new(CalleeIdentityCell::EMPTY),
            prototype: AtomicU64::new(CalleeIdentityCell::EMPTY),
            receiver_shape: AtomicWeakSlot::default(),
        }
    }

    /// Address generated code reads and writes.
    pub(crate) fn address(&self) -> u64 {
        std::ptr::from_ref(self) as u64
    }

    /// Forget the cached proof, including any direct receiver shape.
    pub(crate) fn clear(&self) {
        self.target
            .store(CalleeIdentityCell::EMPTY, Ordering::Relaxed);
        self.prototype
            .store(CalleeIdentityCell::EMPTY, Ordering::Relaxed);
        self.receiver_shape.store(RawGc::NULL);
    }

    fn process_weak(&self, visitor: &mut dyn FnMut(RawGc) -> Option<RawGc>) {
        let target = rewritten_weak_bits(self.target.load(Ordering::Relaxed), visitor);
        let prototype = rewritten_weak_bits(self.prototype.load(Ordering::Relaxed), visitor);
        if let (Some(target), Some(prototype)) = (target, prototype) {
            self.target.store(target, Ordering::Relaxed);
            self.prototype.store(prototype, Ordering::Relaxed);
            let shape = self.receiver_shape.load();
            if !shape.is_null() {
                self.receiver_shape
                    .store(visitor(shape).unwrap_or(RawGc::NULL));
            }
        } else {
            self.clear();
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum CompilationRoot {
    Shape(ShapeHandle),
    /// A constructor family a receiver plan names by its cell handle.
    Family(crate::constructor_layout::ConstructorLayout),
    Prototype(Arc<PrototypeValidity>),
    CalleeIdentity(Arc<CalleeIdentityCell>),
    Instanceof(Arc<InstanceofCell>),
}

impl CompilationRoot {
    /// Transfer prepared owners to a generation, discarding unused identity
    /// cells. The compiler supplies one sorted current-format use proof.
    pub(crate) fn retain_required_cells(roots: Box<[Self]>, required: &[u64]) -> Box<[Self]> {
        assert!(
            required.windows(2).all(|pair| pair[0] < pair[1]),
            "compiled identity-cell uses must be sorted and unique"
        );
        let mut roots = roots.into_vec();
        roots.retain(|root| match root {
            Self::CalleeIdentity(cell) => required.binary_search(&cell.address()).is_ok(),
            Self::Shape(_) | Self::Family(_) | Self::Prototype(_) | Self::Instanceof(_) => true,
        });
        roots.into_boxed_slice()
    }

    /// The roots of a [`Self::key`]-sorted list that hold values a
    /// collection may move or forget: its callee identity and `instanceof`
    /// cells. Hidden classes, families and validity cells before and after
    /// them are old-space cells or no heap value at all.
    pub(crate) fn value_cells(sorted: &[Self]) -> &[Self] {
        debug_assert!(sorted.windows(2).all(|pair| pair[0].key() <= pair[1].key()));
        let start = sorted.partition_point(|root| root.key().0 < 2);
        let end = sorted.partition_point(|root| root.key().0 < 4);
        &sorted[start..end]
    }

    pub(crate) fn key(&self) -> (u8, usize) {
        match self {
            Self::Shape(shape) => (0, shape.offset() as usize),
            Self::Family(family) => (4, family.offset() as usize),
            Self::Prototype(cell) => (1, cell.address()),
            Self::CalleeIdentity(cell) => (2, cell.address() as usize),
            Self::Instanceof(cell) => (3, cell.address() as usize),
        }
    }

    /// Whether retaining this proof may keep JavaScript source alive, directly
    /// or through an arbitrary heap graph. Reclamation cannot treat those
    /// speculative owners as evidence of application liveness.
    pub(crate) fn may_retain_source(&self) -> bool {
        match self {
            Self::Shape(_) | Self::Family(_) => true,
            Self::CalleeIdentity(cell) if cell.strong => {
                let value = cell.held();
                value.is_function_id()
                    || (value.is_cell() && !value.is_string() && !value.is_big_int())
            }
            Self::CalleeIdentity(_) | Self::Prototype(_) | Self::Instanceof(_) => false,
        }
    }

    pub(crate) fn trace(&self, visitor: &mut otter_gc::RootTrace<'_>) {
        match self {
            Self::Shape(shape) => {
                if let otter_gc::RootTrace::Mark(mark) = visitor {
                    otter_gc::GcStore::visit_gc_edges(shape, *mark);
                }
            }
            Self::Family(family) => {
                if let otter_gc::RootTrace::Mark(mark) = visitor {
                    otter_gc::GcStore::visit_gc_edges(family, *mark);
                }
            }
            Self::Prototype(_) => {}
            Self::CalleeIdentity(cell) => cell.trace(visitor),
            Self::Instanceof(_) => {}
        }
    }

    /// Rewrite live observations and forget dead ones after strong tracing.
    pub(crate) fn process_weak(&self, visitor: &mut dyn FnMut(RawGc) -> Option<RawGc>) {
        match self {
            Self::CalleeIdentity(cell) => cell.process_weak(visitor),
            Self::Instanceof(cell) => cell.process_weak(visitor),
            Self::Shape(_) | Self::Family(_) | Self::Prototype(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Owners {
        roots: Vec<CompilationRoot>,
        live: Cell<[crate::Value; 2]>,
    }

    impl otter_gc::ExtraRootSource for Owners {
        fn trace_extra_roots(&self, trace: &mut otter_gc::RootTrace<'_>) {
            let mut live = self.live.get();
            match trace {
                otter_gc::RootTrace::Mark(visit) => {
                    for value in &live {
                        otter_gc::GcStore::visit_gc_edges(value, *visit);
                    }
                }
                otter_gc::RootTrace::Relocate(pass) => {
                    for value in &mut live {
                        value.relocate_root(pass);
                    }
                    self.live.set(live);
                }
            }
            for root in &self.roots {
                root.trace(trace);
            }
        }

        fn process_weak(&self, visitor: &mut dyn FnMut(RawGc) -> Option<RawGc>) {
            for root in &self.roots {
                root.process_weak(visitor);
            }
        }
    }

    fn context(heap: &mut otter_gc::GcHeap) -> crate::Value {
        crate::Value::context(
            crate::context::alloc_context_with_roots(
                heap,
                crate::context::ContextShape {
                    scope_function_id: 7,
                    scope_index: 0,
                    slot_count: 1,
                    has_extension: false,
                },
                crate::Value::undefined(),
                |_| false,
                &mut |_| {},
            )
            .expect("context"),
        )
    }

    #[test]
    fn source_reclamation_distinguishes_strong_graphs_from_weak_and_primitive_roots() {
        let held =
            |value| CompilationRoot::CalleeIdentity(Arc::new(CalleeIdentityCell::holding(value)));
        assert!(held(crate::Value::function(7)).may_retain_source());
        assert!(!held(crate::Value::number_i32(7)).may_retain_source());

        let mut vm = crate::Interpreter::new().expect("root-classification interpreter");
        vm.with_handle_scope(|vm, scope| {
            let string = vm
                .scoped_string(scope, "immutable compiled string constant")
                .unwrap();
            let bigint = vm.scoped_bigint_i128(scope, i128::MAX).unwrap();
            for value in [vm.escape_scoped(string), vm.escape_scoped(bigint)] {
                assert!(value.is_cell(), "exercise allocated primitive values");
                assert!(!held(value).may_retain_source());
            }

            let object = vm.scoped_object_bare(scope).unwrap();
            assert!(held(vm.escape_scoped(object)).may_retain_source());
            let value = context(&mut vm.gc_heap);
            let context = vm.scoped_value(scope, value);
            assert!(held(vm.escape_scoped(context)).may_retain_source());

            let cache = Arc::new(CalleeIdentityCell::new());
            cache
                .value
                .store(vm.escape_scoped(context).to_bits(), Ordering::Relaxed);
            assert!(!CompilationRoot::CalleeIdentity(cache).may_retain_source());
            let pair = Arc::new(InstanceofCell::new());
            pair.target
                .store(crate::Value::function(7).to_bits(), Ordering::Relaxed);
            pair.prototype
                .store(vm.escape_scoped(object).to_bits(), Ordering::Relaxed);
            assert!(!CompilationRoot::Instanceof(pair).may_retain_source());

            let (validity, _) = vm
                .prove_chain(crate::Interpreter::object_prototype_object_opt)
                .expect("ordinary prototype proof");
            assert!(!CompilationRoot::Prototype(validity).may_retain_source());
            let shape =
                crate::object::shape(vm.escape_scoped(object).as_object().unwrap(), &vm.gc_heap);
            assert!(!shape.is_null());
            assert!(CompilationRoot::Shape(shape).may_retain_source());
            let family = vm
                .constructor_layout_for_receiver(
                    7,
                    crate::Value::function(7),
                    vm.escape_scoped(object),
                    |_, _| 0,
                )
                .unwrap();
            assert!(!family.is_null());
            assert!(CompilationRoot::Family(family).may_retain_source());
        });
    }

    #[test]
    fn writable_cache_tracks_real_owner_but_constant_remains_an_owner() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let observed = context(&mut heap);
        let constant = context(&mut heap);
        let cache = Arc::new(CalleeIdentityCell::new());
        cache.value.store(observed.to_bits(), Ordering::Relaxed);
        let held = Arc::new(CalleeIdentityCell::holding(constant));
        let owners = Owners {
            roots: vec![
                CompilationRoot::CalleeIdentity(Arc::clone(&cache)),
                CompilationRoot::CalleeIdentity(Arc::clone(&held)),
            ],
            live: Cell::new([observed, crate::Value::undefined()]),
        };
        otter_gc::GcHeap::with_shared_roots(
            &mut heap,
            |heap| heap,
            std::rc::Rc::new(owners),
            |heap, owners| {
                heap.collect_minor_with_roots(&mut |_| {})
                    .expect("moving collection");
                assert_ne!(owners.live.get()[0], observed);
                assert_eq!(
                    cache.value.load(Ordering::Relaxed),
                    owners.live.get()[0].to_bits()
                );
                assert_ne!(held.value.load(Ordering::Relaxed), constant.to_bits());
                owners.live.set([crate::Value::undefined(); 2]);
                heap.collect_full(&mut |_| {}).expect("full collection");
                assert_eq!(
                    cache.value.load(Ordering::Relaxed),
                    CalleeIdentityCell::EMPTY
                );
                let held_value = crate::Value::from_abi_bits(held.value.load(Ordering::Relaxed));
                assert_eq!(
                    heap.raw_type_tag(held_value.as_raw_gc().expect("constant")),
                    Some(crate::context::CONTEXT_BODY_TYPE_TAG)
                );
            },
        );
    }

    #[test]
    fn instanceof_pair_moves_together_and_forgets_both_if_one_dies() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let target = context(&mut heap);
        let prototype = context(&mut heap);
        let orphan = context(&mut heap);
        let pair = Arc::new(InstanceofCell::new());
        pair.target.store(target.to_bits(), Ordering::Relaxed);
        pair.prototype.store(prototype.to_bits(), Ordering::Relaxed);
        pair.receiver_shape.store(orphan.as_raw_gc().unwrap());
        let owners = Owners {
            roots: vec![CompilationRoot::Instanceof(Arc::clone(&pair))],
            live: Cell::new([target, prototype]),
        };
        otter_gc::GcHeap::with_shared_roots(
            &mut heap,
            |heap| heap,
            std::rc::Rc::new(owners),
            |heap, owners| {
                heap.collect_minor_with_roots(&mut |_| {})
                    .expect("moving collection");
                assert_ne!(owners.live.get()[0], target);
                assert_ne!(owners.live.get()[1], prototype);
                assert_eq!(
                    pair.target.load(Ordering::Relaxed),
                    owners.live.get()[0].to_bits()
                );
                assert_eq!(
                    pair.prototype.load(Ordering::Relaxed),
                    owners.live.get()[1].to_bits()
                );
                assert_eq!(pair.receiver_shape.load(), RawGc::NULL);
                pair.receiver_shape
                    .store(owners.live.get()[0].as_raw_gc().unwrap());
                owners
                    .live
                    .set([owners.live.get()[0], crate::Value::undefined()]);
                heap.collect_full(&mut |_| {})
                    .expect("partial reachability");
                assert_eq!(
                    pair.target.load(Ordering::Relaxed),
                    CalleeIdentityCell::EMPTY
                );
                assert_eq!(
                    pair.prototype.load(Ordering::Relaxed),
                    CalleeIdentityCell::EMPTY
                );
                assert_eq!(pair.receiver_shape.load(), RawGc::NULL);
            },
        );
    }
}
