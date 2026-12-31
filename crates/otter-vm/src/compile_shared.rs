//! The isolate tables a compilation reads, shared with compiler threads.
//!
//! # Contents
//! - [`CompileShared`] — every table baking reads that the mutator also
//!   changes, each a [`crate::mutator_owned::MutatorOwned`] value, behind the
//!   one `Arc` shared by the heap, interpreter and its compiler threads.
//!
//! # Invariants
//! - The interpreter borrows the heap's unique `MutatorToken`. Baking
//!   reads tables through `MutatorOwned::try_read` and goes without a
//!   fact whose table is being written.
//! - Values these tables hold that name GC cells are traced by the isolate's
//!   root walk on the mutator; no compiler thread reads while it rewrites
//!   them.
//!
//! # See also
//! - [`crate::mutator_owned`] — the ownership protocol.

use crate::mutator_owned::{MutatorOwned, MutatorToken, MutatorWrite};
use crate::{Interpreter, constructor_fast_path, interp, jit, native_abi, regexp};

/// Active and parked realms use the same declarative record. Only the
/// mutator can access the root cells; compiler threads receive copies.
/// Entries are append-only within each realm. Inline caches use their stable
/// ordinal so the declarative record remains the sole owner of each root.
pub(crate) type GlobalLexicals = indexmap::IndexMap<
    Box<str>,
    (crate::gc_trace::RootCell<crate::UpvalueCell>, bool),
    rustc_hash::FxBuildHasher,
>;

/// Active and parked records have the same moving-root layout. The active
/// record stays behind its compiler lock while parked records are heap-only.
pub(crate) fn trace_lexical_table(
    bindings: &GlobalLexicals,
    visitor: &mut otter_gc::RootTrace<'_>,
) {
    for (slot, _) in bindings.values() {
        slot.trace_handle(visitor);
    }
}

/// The isolate tables a compilation reads.
#[derive(Default)]
pub(crate) struct CompileShared {
    /// Weak family-identity index; never a root.
    pub(crate) constructor_families: crate::constructor_layout::ConstructorFamilies,
    /// Per-context literal cells for `LoadString` and `LoadBigInt`, keyed by
    /// linked chunk identity and constant-pool index. Both primitives are
    /// immutable with value semantics, so each literal materializes once, on
    /// its first execution or in compile preparation; compiled code reads
    /// the shared address-stable box. The isolate's root walk traces the
    /// values, so a moving collection rewrites them in place without
    /// invalidating relocations.
    pub(crate) literal_cells: MutatorOwned<crate::literal_cells::LiteralCells>,
    /// Regex literal sites resolved once, keyed like the literal cells:
    /// the program cell (old, rooted here) and the flags every evaluation of
    /// the site births a young RegExp from.
    pub(crate) regexp_literals:
        MutatorOwned<rustc_hash::FxHashMap<(usize, u32), regexp::RegExpLiteralSite>>,
    /// Shared copy-on-write element slabs of array-literal boilerplate
    /// constants, keyed like the literal cells. Each slab and every
    /// string it holds is old and never written, so arrays of every site that
    /// names the constant share it until their first write, and compiled code
    /// may bake its address.
    pub(crate) array_boilerplates: MutatorOwned<
        rustc_hash::FxHashMap<(usize, u32), crate::array::elements::ElementSlabHandle>,
    >,
    /// Pinned hidden class of each `Op::NewObjectLiteral` site, keyed by the
    /// owning function id and the site's first key constant.
    pub(crate) object_literal_layouts:
        MutatorOwned<rustc_hash::FxHashMap<(u32, u32), crate::object::ShapeHandle>>,
    /// Lifetime optimizing exit evidence keyed by the owning source function,
    /// PC and reason, including sites spliced into different native callers.
    /// The same record owns the requested policy, count and IC population.
    pub(crate) jit_optimized_exit_profiles: MutatorOwned<
        std::collections::BTreeMap<(u32, u32, native_abi::ExitReason), jit::JitExitProfile>,
    >,
    /// Per-function parameter widening learned from failed optimized entry
    /// guards; see [`jit::JitCompileSnapshot::parameter_widening`].
    pub(crate) jit_parameter_widening:
        MutatorOwned<rustc_hash::FxHashMap<u32, Box<[jit::JitParameterWidening]>>>,
    /// One publication boundary for source recognition, receiver selection
    /// and physical store plans. The heap marks each pinned final shape.
    pub(crate) constructor_plans: MutatorOwned<constructor_fast_path::ConstructorPlans>,
    /// Intrinsic-prototype programs of each property atom with the layout
    /// they were built against.
    pub(crate) jit_intrinsic_programs: MutatorOwned<
        rustc_hash::FxHashMap<
            u32,
            (
                interp::jit_intrinsic_properties::IntrinsicLayoutStamp,
                Vec<jit::JitCacheIrProgram>,
            ),
        >,
    >,
    /// Isolate-owned method-only IC and target distributions. Executable
    /// property programs live in their CodeBlock feedback slots instead.
    pub(crate) method_feedback: MutatorOwned<interp::MethodFeedbackDirectory>,
    /// §9.1.1.4 GlobalEnvironmentRecord declarative record — script
    /// top-level `let` / `const` / `class` bindings, shared across
    /// every script and eval chunk in the realm and *not* reflected
    /// as global object properties. Cells start as the TDZ hole.
    global_lexicals: MutatorOwned<GlobalLexicals>,
    /// Monotonic identity of the active realm's global declarative record's
    /// name set. Generated reads of object-record globals guard this live
    /// cell because a later script/eval lexical declaration may shadow an
    /// otherwise shape-stable global-object property.
    pub(crate) global_lexical_epoch: std::sync::atomic::AtomicU64,
    /// ECMAScript function `[[Realm]]` metadata for linked bytecode chunks.
    /// Both key and value are scalars; all moving-GC state remains owned and
    /// traced by [`RealmState`].
    pub(crate) function_realm_ids: MutatorOwned<rustc_hash::FxHashMap<u32, u32>>,
    /// Each classified closure source's context fact cell (`0` when the
    /// source is untracked), published by compile preparation; the facts
    /// live as long as the registry.
    pub(crate) closure_context_cells: MutatorOwned<crate::closure_contexts::PublishedContexts>,
    /// Every function entry cell by function, written by the registry.
    pub(crate) function_entries: std::sync::Arc<crate::jit_registry::EntryDirectory>,
}

impl CompileShared {
    /// Collection excludes compiler heap readers. The heap owns the token
    /// and can visit the active record without an interpreter registration.
    pub(crate) fn trace_lexicals(
        &self,
        token: &MutatorToken,
        visitor: &mut otter_gc::RootTrace<'_>,
    ) {
        trace_lexical_table(self.global_lexicals.get(token), visitor);
    }

    /// Exchange the active lexical table and its epoch under one compiler
    /// write guard. Both root owners stay installed throughout a realm switch.
    pub(crate) fn swap_lexicals(
        &self,
        mutator: &mut MutatorToken,
        bindings: &mut GlobalLexicals,
        epoch: &mut u64,
    ) {
        let mut active = self.global_lexicals.get_mut(mutator);
        std::mem::swap(&mut *active, bindings);
        *epoch = self
            .global_lexical_epoch
            .swap(*epoch, std::sync::atomic::Ordering::Relaxed);
    }

    /// Distinguish a busy table from a missing binding. The compiler holds
    /// the heap read right while copying the handle, excluding relocation.
    pub(crate) fn try_global_lexical(
        &self,
        name: &str,
    ) -> Result<Option<(crate::UpvalueCell, bool)>, ()> {
        let bindings = self.global_lexicals.read_briefly().ok_or(())?;
        Ok(bindings
            .get(name)
            .map(|(slot, is_const)| (slot.get(), *is_const)))
    }

    /// Install compiler and collector views of the same code registry.
    pub(crate) fn install(
        heap: &mut otter_gc::GcHeap,
        code_space: std::sync::Arc<crate::code_space::CodeSpace>,
        registry: &crate::jit_registry::JitCodeRegistry,
    ) -> std::sync::Arc<Self> {
        let shapes = crate::object::shape_interner::ShapeInterner::shared_tables(heap);
        let roots = heap.isolate_roots_mut::<crate::gc_trace::HeapRoots>();
        assert!(roots.compiler.is_none(), "one compilation owner per heap");
        let shared = std::sync::Arc::new(Self {
            function_entries: registry.entry_directory(),
            ..Self::default()
        });
        roots.compiler = Some(crate::gc_trace::CompilerRoots {
            code_space,
            installed: registry.installed_roots(),
            shared: shared.clone(),
            shapes,
        });
        shared
    }
}

// SAFETY: the mutator is every table's sole writer (`MutatorOwned`). The GC
// handles the tables hold are offsets a compiler thread follows only while it
// holds the isolate's heap-read right, which excludes collection; the values
// it reads may be stale and every fact it bakes from them is re-verified on
// the isolate thread before code depending on it is published.
// LiteralCells keeps a private RefCell frontier in addition to its map: shared
// frontier access requires the mutator token, which compiler threads never own.
unsafe impl Send for CompileShared {}
// SAFETY: as above.
unsafe impl Sync for CompileShared {}

/// The mutator's read (`name`) and write (`name_mut`) of each shared table.
macro_rules! shared_tables {
    ($($name:ident, $name_mut:ident: $ty:ty;)*) => {
        impl Interpreter {
            $(
                #[inline]
                #[allow(dead_code)]
                pub(crate) fn $name(&self) -> &$ty {
                    let roots = crate::gc_trace::HeapRoots::of(&self.gc_heap);
                    self.compile_shared.$name.get(&roots.mutator)
                }

                #[inline]
                pub(crate) fn $name_mut(&mut self) -> MutatorWrite<'_, $ty> {
                    let roots = self.gc_heap.isolate_roots_mut::<crate::gc_trace::HeapRoots>();
                    self.compile_shared.$name.get_mut(&mut roots.mutator)
                }
            )*
        }
    };
}

shared_tables! {
    literal_cells, literal_cells_mut: crate::literal_cells::LiteralCells;
    regexp_literals, regexp_literals_mut: rustc_hash::FxHashMap<(usize, u32), regexp::RegExpLiteralSite>;
    array_boilerplates, array_boilerplates_mut: rustc_hash::FxHashMap<(usize, u32), crate::array::elements::ElementSlabHandle>;
    object_literal_layouts, object_literal_layouts_mut: rustc_hash::FxHashMap<(u32, u32), crate::object::ShapeHandle>;
    jit_optimized_exit_profiles, jit_optimized_exit_profiles_mut: std::collections::BTreeMap<(u32, u32, native_abi::ExitReason), jit::JitExitProfile>;
    jit_parameter_widening, jit_parameter_widening_mut: rustc_hash::FxHashMap<u32, Box<[jit::JitParameterWidening]>>;
    constructor_plans, constructor_plans_mut: constructor_fast_path::ConstructorPlans;
    jit_intrinsic_programs, jit_intrinsic_programs_mut: rustc_hash::FxHashMap<u32, (interp::jit_intrinsic_properties::IntrinsicLayoutStamp, Vec<jit::JitCacheIrProgram>)>;
    method_feedback, method_feedback_mut: interp::MethodFeedbackDirectory;
    global_lexicals, global_lexicals_mut: GlobalLexicals;
    function_realm_ids, function_realm_ids_mut: rustc_hash::FxHashMap<u32, u32>;
    closure_context_cells, closure_context_cells_mut: crate::closure_contexts::PublishedContexts;
}

impl Interpreter {
    /// The global declarative record's name-set identity.
    #[cfg(test)]
    pub(crate) fn global_lexical_epoch(&self) -> u64 {
        self.compile_shared
            .global_lexical_epoch
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A lexical declaration changed the global declarative record's names.
    pub(crate) fn bump_global_lexical_epoch(&mut self) {
        let epoch = &self.compile_shared.global_lexical_epoch;
        epoch.store(
            epoch
                .load(std::sync::atomic::Ordering::Relaxed)
                .wrapping_add(1),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
}
