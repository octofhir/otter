//! Isolate-owned registry of installed JIT code objects.
//!
//! The registry maps unique code-object ids to installed
//! [`crate::jit::JitFunctionCode`] objects, snapshots their isolate-state
//! dependencies, and publishes one stable [`CodeRegistryView`] so native code
//! can resolve active helper safepoints and exact suspended JS return addresses
//! in the expected retained code object. Entry, root and source metadata share
//! that same code-object lifetime.
//!
//! # Contents
//! - [`JitCodeRegistry`] — boxed, address-stable registry cell.
//! - Stable per-function entry dispatch plus per-generation
//!   [`crate::native_abi::CodeEntryCell`] installation, unlinking, and
//!   tombstone retention.
//! - Dependency registration, exact-epoch entry consistency, and monotonic
//!   invalidation.
//! - [`pressure`] reclaims inactive fallback bodies, then old functions
//!   when the isolate's generated code budget is nearly exhausted.
//! - `resolve_jit_registry_safepoint` — the machine-visible resolver behind
//!   the published view, plus exact return-PC lookup in one expected mapping.
//!   Frames prove their function identity and resolve their record from one
//!   retained generation lookup. Records contain complete inline source recipes.
//!
//! # Invariants
//! - The registry is heap-boxed once at interpreter construction; its view and
//!   map addresses never move, so the published view survives interpreter
//!   moves.
//! - Registration happens on the mutator at compile installation, never
//!   while the resolver can run inside a native call; the single-threaded
//!   isolate contract keeps reads and writes disjoint in time.
//! - A registered object is retained by the registry `Arc`, keeping every
//!   safepoint-record address it hands out alive.
//! - Entry storage is append-only. Feedback watches address its entries by
//!   stable insertion index and reconcile against the counters last seen there.
//!   OSR reads live entries and the function's subtotal at unlink time.
//!   A suspended activation can report a late deopt but never another entry.
//! - Existing GeneratedCodeBytes leases bound mappings, owned generation
//!   payloads and permanent entry-cell tombstones. Directory/bucket and
//!   allocator bookkeeping are excluded; this is not a total process RSS cap.
//! - Existing GeneratedCodeBytes leases bound all retained mappings, including
//!   active invalid bodies, to the isolate cap and the host account limit.
//! - Each function has one installed generation id per native tier, including
//!   OSR bodies. Admission completes before this slot replaces a generation;
//!   unlinked mappings retain their root and deopt records until retirement.
//! - Dependency epochs are isolate-local and monotonic. Install and entry
//!   selection require `expected == current`; invalidation marks Installed
//!   code only when `expected < current` for the same `(kind, identity)`.
//! - Invalid code remains available to safepoint resolution until its last
//!   external anchor drops and its function has no published activation. A
//!   physical frame retains its function identity through deopt and tier
//!   transfer even when its currently executing generation changes or clears.
//!   Safepoint resolution therefore does not apply the entry check.
//! - Cold generation snapshots derive callable-entry offsets from the one
//!   retained code mapping and current selection from the permanent function
//!   cell; compile-trigger labels do not describe callable capability.
//! - Function publication points only into registry-owned generation cells,
//!   including retained tombstones. Reading the current target never scans
//!   generation history or consults a second address-to-generation index.
//! - Generated callers retain only stable function-cell addresses. Publishing a
//!   new generation never invalidates or recompiles dependent callers.
//! - A code object's immutable spliced-function list covers actual inlines,
//!   including ones without safepoints or exits. A deopt unlinks the source
//!   function's optimizing generations; spliced callers retain their code
//!   until their own guards fail. Its baseline generation stays installed,
//!   and its stable cell selects the interpreter until retraining completes.
//! - Invalidating a generation unlinks its entry cell before executable
//!   retirement. The cell address remains valid and is never reused.
//! - Source reclamation preserves generations independent of candidate source
//!   and of source-owning heap graphs. Source bodies, actual splices and
//!   speculative heap owners retire before the full-GC liveness census.
//!
//! # See also
//! - [`crate::native_abi::CodeRegistryView`] — the published lookup surface.

#[path = "jit_registry/function_entries.rs"]
mod function_entries;
mod pressure;
pub(crate) use function_entries::EntryDirectory;
use function_entries::{FunctionEntries, assert_layout};

use crate::jit::{
    JitCodeGenerationSnapshot, JitDirectCallPlan, JitDirectCallThisMode, JitFunctionCode,
};
use crate::native_abi::{
    CODE_ENTRY_HAS_SAFEPOINTS, CODE_ENTRY_OPTIMIZING_TIER, CodeDependency, CodeDependencyKind,
    CodeEntryCell, CodeLifetimeState, CodeRegistryView, FunctionEntryCell, NativeFrameKind,
    SafepointId, SafepointRecord,
};
use std::sync::Arc;

const TEMPLATE_SLOT: usize = 0;
const GRAPH_SLOT: usize = 1;

#[cfg(test)]
#[path = "jit_registry/reclamation_tests.rs"]
mod reclamation_tests;

/// Admission failure at the canonical code-object installation boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JitInstallError {
    InvalidCode,
    /// A fact the code was compiled under no longer holds: the compile is
    /// stale, not refused, and the function compiles again from current state.
    DependencyChanged,
    ResourceBudget {
        required_bytes: u64,
    },
}

/// One registered code object with its lifecycle state.
struct RegisteredCode {
    code: Arc<dyn JitFunctionCode>,
    dependencies: Box<[CodeDependency]>,
    /// The epoch dependencies among `dependencies`, compared on every entry.
    epoch_dependencies: Box<[CodeDependency]>,
    /// The flag subscribed to the rest, tested on every entry.
    dependency_flag: Option<Arc<crate::code_dependencies::DependencyFlag>>,
    state: CodeLifetimeState,
    /// Shapes and validity cells embedded by this generation. Invalidated
    /// code may still execute, so these live until physical retirement.
    roots: Box<[crate::jit_roots::CompilationRoot]>,
    /// Exact `GeneratedCodeBytes` charge for the executable mapping and its
    /// owned metadata. Released when the retired object is physically
    /// dropped from the registry.
    generated_code_lease: otter_resource::ResourceLease,
}

/// The generation entry and its permanent metadata charge share one owner.
/// Tombstone cells stay address-stable and charged after executable retirement.
struct RegisteredEntry {
    watching: bool,
    seen: (u64, u64, u64),
    cell: Box<CodeEntryCell>,
    generated_code_lease: otter_resource::ResourceLease,
}

/// New generated-call observations since the previous cold reconciliation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GeneratedCallFeedback {
    pub(crate) function_id: u32,
    pub(crate) code_object_id: u64,
    pub(crate) tier: NativeFrameKind,
    pub(crate) entries: u64,
    pub(crate) returns: u64,
    pub(crate) deopts: u64,
}

/// Current direct-call health for one exact generated code object.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GeneratedDeoptState {
    pub(crate) function_id: u32,
    pub(crate) tier: NativeFrameKind,
    pub(crate) linked: bool,
}

/// Isolate-owned installed-code registry behind a stable published view.
pub struct JitCodeRegistry {
    /// Published C-layout lookup surface; `context` names this registry.
    view: CodeRegistryView,
    /// Ledger charged for every installed code object's retained bytes.
    /// Defaults to a private unlimited account; the runtime installs its
    /// shared account at construction.
    account: otter_resource::ResourceAccount,
    /// Installed code objects by unique code-object id.
    codes: rustc_hash::FxHashMap<u64, RegisteredCode>,
    /// Installed Template and Graph ids by source function. Zero is vacant.
    /// Invalid generations remain available only through their exact id.
    installed: rustc_hash::FxHashMap<u32, [u64; 2]>,
    /// Cumulative entries of unlinked generations. Only functions with a
    /// nonzero count need storage. Retiring the code leaves this unchanged.
    unlinked_entries: rustc_hash::FxHashMap<u32, u64>,
    /// Invalidated generations still in [`Self::codes`]: the only candidates
    /// a retirement epoch has to look at.
    invalid_generations: Vec<u64>,
    /// Address-stable entry cells by code generation. Cells are tombstoned on
    /// invalidation and intentionally survive executable retirement so a baked
    /// pointer can never observe freed or repurposed metadata.
    entry_cells: indexmap::IndexMap<
        u64,
        RegisteredEntry,
        std::hash::BuildHasherDefault<rustc_hash::FxHasher>,
    >,
    /// Sum of every `codes` and `entry_cells` lease amount, maintained at each
    /// insertion and removal so admission never walks the generation maps.
    retained_bytes: u64,
    /// Permanent generated-call linkage cells by bytecode function. Callers
    /// bake these addresses once; tier publication switches only the contained
    /// generation-cell pointer.
    function_entry_cells: FunctionEntries,
    /// Functions retraining after a deopt: their stable cells select the
    /// interpreter while their baseline generation stays installed.
    retraining: rustc_hash::FxHashSet<u32>,
    /// Stable indices of installed counting generations and undrained exits.
    counting_generations: Vec<usize>,
    /// Latest isolate-local epoch by dependency family and stable identity.
    epochs: rustc_hash::FxHashMap<(CodeDependencyKind, u32), u64>,
    /// Installed generations' subscriptions to monotone shape facts.
    subscriptions: crate::code_dependencies::ShapeSubscriptions,
    /// Watched slots of live contexts and their subscribers.
    contexts: crate::code_dependencies::ContextSubscriptions,
    /// Permanent source context facts, also owning their moving roots.
    pub(crate) closure_contexts: crate::closure_contexts::ClosureContexts,
    /// Flags of this registry's generations set since the last drain.
    fired: Arc<std::sync::atomic::AtomicU32>,
}

impl JitCodeRegistry {
    /// Allocate the registry cell and wire its published view to itself.
    #[must_use]
    pub(crate) fn new_boxed() -> Box<Self> {
        let mut registry = Box::new(Self {
            view: CodeRegistryView {
                context: 0,
                resolve_safepoint: resolve_jit_registry_safepoint as *const () as u64,
                function_entries: 0,
                function_entry_count: 0,
                resolve_return_pc: resolve_jit_registry_return_pc as *const () as u64,
            },
            account: otter_resource::ResourceAccount::default(),
            codes: rustc_hash::FxHashMap::default(),
            installed: rustc_hash::FxHashMap::default(),
            unlinked_entries: rustc_hash::FxHashMap::default(),
            invalid_generations: Vec::new(),
            entry_cells: indexmap::IndexMap::default(),
            counting_generations: Vec::new(),
            retained_bytes: 0,
            function_entry_cells: FunctionEntries::default(),
            retraining: rustc_hash::FxHashSet::default(),
            epochs: rustc_hash::FxHashMap::default(),
            subscriptions: crate::code_dependencies::ShapeSubscriptions::default(),
            contexts: crate::code_dependencies::ContextSubscriptions::default(),
            closure_contexts: crate::closure_contexts::ClosureContexts::default(),
            fired: Arc::default(),
        });
        registry.view.context = std::ptr::addr_of!(*registry) as u64;
        registry
    }

    /// Publish permanent linkage for a bytecode function at module linking.
    ///
    /// The cell is built from the function's admitted header alone, so
    /// linking never verifies or builds a body; the first call does.
    /// Give the entry of lazy record `function_id` the layout of the body
    /// its first call compiled.
    pub(crate) fn relink_lazy_body(
        &mut self,
        function_id: u32,
        function: &otter_bytecode::Function,
    ) {
        if let Some(cell) = self.function_entry_cells.get_mut(function_id) {
            debug_assert_eq!(cell.param_count, function.param_count);
            cell.relayout_lazy_body(
                function
                    .register_count()
                    .expect("admitted function header has a register window"),
                crate::executable::bytecode_call_flags(function),
            );
        }
    }

    pub(crate) fn link_function(&mut self, function: &otter_bytecode::Function, realm_id: u32) {
        self.link_function_header(crate::code_space::FunctionHeader::of(function), realm_id);
    }

    /// [`Self::link_function`] from a header alone, for a function whose
    /// chunk is not decoded yet.
    pub(crate) fn link_function_header(
        &mut self,
        header: crate::code_space::FunctionHeader,
        realm_id: u32,
    ) {
        self.ensure_function_entry(
            header.id,
            header.param_count,
            header.register_count,
            header.call_flags,
            realm_id,
        );
    }

    /// Link one dense batch with one directory publication.
    pub(crate) fn link_functions<'a>(
        &mut self,
        functions: impl IntoIterator<Item = &'a otter_bytecode::Function>,
        realm_id: u32,
    ) {
        let headers = functions
            .into_iter()
            .map(|function| (crate::code_space::FunctionHeader::of(function), realm_id));
        self.function_entry_cells.link(headers, &mut self.view);
    }

    fn ensure_function_entry(
        &mut self,
        function_id: u32,
        param_count: u16,
        register_count: u16,
        call_flags: u32,
        realm_id: u32,
    ) {
        if let Some(cell) = self.function_entry_cells.get(function_id) {
            assert_layout(cell, param_count, register_count);
            return;
        }
        let header = crate::code_space::FunctionHeader {
            id: function_id,
            param_count,
            register_count,
            call_flags,
        };
        self.function_entry_cells
            .link([(header, realm_id)], &mut self.view);
    }

    /// Install the ledger charged for installed code objects' retained bytes.
    pub(crate) fn set_account(&mut self, account: otter_resource::ResourceAccount) {
        self.account = account;
    }

    /// Register one current code object under its unique id.
    ///
    /// Declines without installing when the metadata identity or code
    /// size is invalid, the declared count differs from the dependency slice,
    /// or any dependency is not exactly current. The code object owns the
    /// declaration surface; the registry snapshots it so later invalidation
    /// never depends on a virtual call into mutable compiler state.
    #[cfg(test)]
    pub(crate) fn register(
        &mut self,
        code_object_id: u64,
        code: Arc<dyn JitFunctionCode>,
    ) -> Result<(), JitInstallError> {
        self.register_inner(code_object_id, code, None, Box::new([]))
    }

    /// Install one compiled body using authoritative CodeBlock layout.
    ///
    /// Compile callers provide the exact verified function and code owner; the
    /// registry derives identity, frame counts, safepoint flags, and stable
    /// entry metadata internally. No caller assembles a native entry cell.
    pub(crate) fn install_compiled(
        &mut self,
        expected_code_object_id: u64,
        code: Arc<dyn JitFunctionCode>,
        function: &crate::executable::CodeBlock,
        optimizing_work_target: Option<u64>,
        roots: Box<[crate::jit_roots::CompilationRoot]>,
    ) -> Result<(), JitInstallError> {
        let metadata = code.metadata();
        if metadata.id != expected_code_object_id || metadata.code_block_id != function.id {
            return Err(JitInstallError::InvalidCode);
        }
        self.register_generation(
            metadata.id,
            code,
            function.param_count,
            function.register_count,
            optimizing_work_target,
            roots,
        )
    }

    /// Low-level generation registration used by the high-level installer and
    /// focused registry fixtures.
    fn register_generation(
        &mut self,
        code_object_id: u64,
        code: Arc<dyn JitFunctionCode>,
        param_count: u16,
        register_count: u16,
        optimizing_work_target: Option<u64>,
        roots: Box<[crate::jit_roots::CompilationRoot]>,
    ) -> Result<(), JitInstallError> {
        let Some(entry_addr) = code.entry_addr() else {
            return Err(JitInstallError::InvalidCode);
        };
        if entry_addr == 0 {
            return Err(JitInstallError::InvalidCode);
        }
        let metadata = code.metadata();
        let (tier, mut flags) = match code.native_frame_kind() {
            NativeFrameKind::Baseline => (TEMPLATE_SLOT, 0),
            NativeFrameKind::Optimizing => (GRAPH_SLOT, CODE_ENTRY_OPTIMIZING_TIER),
            NativeFrameKind::Interpreter | NativeFrameKind::Host => {
                return Err(JitInstallError::InvalidCode);
            }
        };
        if code.safepoint_count() != 0 {
            flags |= CODE_ENTRY_HAS_SAFEPOINTS;
        }
        if param_count > register_count {
            return Err(JitInstallError::InvalidCode);
        }
        // A body without a call entry is reached only through classification,
        // which runs a suspendable function's interpreter destination.
        let call_entry = code
            .call_entry_addr()
            .unwrap_or(crate::native_abi::call_generic_entry as *const () as usize);
        let receiver_entry = code
            .call_entry_addr()
            .and_then(|_| code.receiver_entry_addr())
            .unwrap_or(call_entry);
        let entry_cell = Box::new(CodeEntryCell::new(
            call_entry,
            receiver_entry,
            code_object_id,
            metadata.code_block_id,
            register_count,
            flags,
            optimizing_work_target,
        ));
        self.register_inner(
            code_object_id,
            code,
            Some((entry_cell, param_count, register_count)),
            roots,
        )?;
        let function_id = metadata.code_block_id;
        let previous = std::mem::replace(
            &mut self.installed.entry(function_id).or_default()[tier],
            code_object_id,
        );
        if previous != 0 {
            self.unlink_generation(previous);
        }
        self.refresh_function_entry(function_id);
        Ok(())
    }

    /// Exact requested mapping and owned payload bytes for one finalized
    /// generation, including its persistent entry cell. Shared Arc/GC targets,
    /// directory/bucket storage and allocator bookkeeping have other owners.
    pub(crate) fn retained_admission_bytes(
        code: &dyn JitFunctionCode,
        roots: &[crate::jit_roots::CompilationRoot],
    ) -> u64 {
        Self::retained_payload_bytes(code, roots)
            .saturating_add(std::mem::size_of::<CodeEntryCell>() as u64)
    }

    fn retained_payload_bytes(
        code: &dyn JitFunctionCode,
        roots: &[crate::jit_roots::CompilationRoot],
    ) -> u64 {
        code.retained_bytes()
            .saturating_add(std::mem::size_of_val(code.dependencies()) as u64)
            .saturating_add(std::mem::size_of_val(roots) as u64)
    }

    pub(crate) fn retained_generated_bytes(&self) -> u64 {
        debug_assert_eq!(
            self.retained_bytes,
            self.codes
                .values()
                .map(|registered| registered.generated_code_lease.amount())
                .chain(
                    self.entry_cells
                        .values()
                        .map(|entry| entry.generated_code_lease.amount())
                )
                .sum::<u64>()
        );
        self.retained_bytes
    }

    /// Remaining admission headroom from the existing physical mapping leases.
    /// Invalid active generations remain charged until physical retirement.
    /// The host account may impose a lower limit than the isolate cap.
    pub(crate) fn available_code_bytes(&self) -> u64 {
        let retained = self.retained_generated_bytes();
        let isolate_available =
            crate::tier_policy::JIT_CODE_RESOURCE_LIMIT_BYTES.saturating_sub(retained);
        isolate_available.min(
            self.account
                .available(otter_resource::ResourceClass::GeneratedCodeBytes),
        )
    }

    fn register_inner(
        &mut self,
        code_object_id: u64,
        code: Arc<dyn JitFunctionCode>,
        entry_cell: Option<(Box<CodeEntryCell>, u16, u16)>,
        roots: Box<[crate::jit_roots::CompilationRoot]>,
    ) -> Result<(), JitInstallError> {
        debug_assert_ne!(code_object_id, 0);
        debug_assert_eq!(code.metadata().id, code_object_id);
        let metadata = code.metadata();
        let dependencies: Box<[CodeDependency]> = code.dependencies().into();
        let spliced = code.spliced_functions();
        if code_object_id == 0
            || metadata.id != code_object_id
            || metadata.code_size == 0
            || metadata.dependency_count as usize != dependencies.len()
            || (dependencies.iter().any(CodeDependency::is_subscribed)
                && code.dependency_flag().is_none())
            || spliced.binary_search(&metadata.code_block_id).is_ok()
            || !spliced.windows(2).all(|pair| pair[0] < pair[1])
            || !crate::native_abi::valid_return_sites(code.as_ref())
        {
            return Err(JitInstallError::InvalidCode);
        }
        if !self.dependencies_hold(&dependencies, &roots) {
            return Err(JitInstallError::DependencyChanged);
        }
        if self.codes.contains_key(&code_object_id)
            || self.entry_cells.contains_key(&code_object_id)
        {
            debug_assert!(false, "code-object ids are never reused");
            return Err(JitInstallError::InvalidCode);
        }
        // Mapping/metadata and the address-stable entry cell have separate
        // physical lifetimes. Reserve both before publication; any failure
        // drops the first lease and leaves the previous generation installed.
        let payload_bytes = Self::retained_payload_bytes(code.as_ref(), &roots);
        let entry_bytes = if entry_cell.is_some() {
            std::mem::size_of::<CodeEntryCell>() as u64
        } else {
            0
        };
        let required_bytes = payload_bytes.saturating_add(entry_bytes);
        if required_bytes
            > crate::tier_policy::JIT_CODE_RESOURCE_LIMIT_BYTES
                .saturating_sub(self.retained_generated_bytes())
        {
            return Err(JitInstallError::ResourceBudget { required_bytes });
        }
        let generated_code_lease = self
            .account
            .reserve_exact(
                otter_resource::ResourceClass::GeneratedCodeBytes,
                payload_bytes,
            )
            .map_err(|_| JitInstallError::ResourceBudget { required_bytes })?;
        let entry_lease = if entry_cell.is_some() {
            Some(
                self.account
                    .reserve_exact(
                        otter_resource::ResourceClass::GeneratedCodeBytes,
                        entry_bytes,
                    )
                    .map_err(|_| JitInstallError::ResourceBudget { required_bytes })?,
            )
        } else {
            None
        };
        let replaced = self.codes.insert(
            code_object_id,
            RegisteredCode {
                epoch_dependencies: dependencies
                    .iter()
                    .filter(|dependency| !dependency.is_subscribed())
                    .copied()
                    .collect(),
                dependency_flag: code.dependency_flag().cloned(),
                code,
                dependencies,
                state: CodeLifetimeState::Installed,
                roots,
                generated_code_lease,
            },
        );
        debug_assert!(replaced.is_none(), "code-object ids are never reused");
        self.retained_bytes += payload_bytes;
        if let Some((entry_cell, param_count, register_count)) = entry_cell {
            let function_id = entry_cell.native_frame_header.function_id;
            self.ensure_function_entry(function_id, param_count, register_count, 0, 0);
            let function_entry = self
                .function_entry_cells
                .get(function_id)
                .expect("linked function cell");
            if function_entry.param_count != param_count
                || function_entry.register_count != register_count
            {
                debug_assert!(
                    false,
                    "function entry layout cannot change across generations"
                );
                self.codes.remove(&code_object_id);
                self.retained_bytes -= payload_bytes;
                return Err(JitInstallError::InvalidCode);
            }
            let replaced = self.entry_cells.insert(
                code_object_id,
                RegisteredEntry {
                    watching: false,
                    seen: (0, 0, 0),
                    cell: entry_cell,
                    generated_code_lease: entry_lease
                        .expect("compiled generation owns entry lease"),
                },
            );
            debug_assert!(replaced.is_none(), "entry-cell ids are never reused");
            self.retained_bytes += entry_bytes;
            if self.entry_cells[&code_object_id]
                .cell
                .native_frame_header
                .kind
                == NativeFrameKind::Baseline
            {
                self.watch_generated_feedback(code_object_id);
            }
        }
        // Every fact held when it was verified above; from here a writer that
        // breaks one sets the generation's flag.
        let registered = &self.codes[&code_object_id];
        if let Some(flag) = &registered.dependency_flag {
            for dependency in registered.dependencies.iter() {
                if let Some((shape, fact)) = shape_fact(dependency) {
                    self.subscriptions.watch(shape, fact, flag);
                } else if let Some(cell) = validity_cell(dependency, &registered.roots) {
                    cell.subscribe(flag);
                } else if let Some((context, slot)) = context_slot(dependency) {
                    self.contexts.subscribe(context, slot, flag);
                } else if dependency.kind == CodeDependencyKind::ClosureContext {
                    self.closure_contexts.subscribe(dependency.identity, flag);
                }
            }
        }
        Ok(())
    }

    /// Watch slot `slot` of the live `context` for a compile that reads it as
    /// a constant. Returns the identity of the context's watch when the slot
    /// is watched.
    pub(crate) fn watch_context_slot(
        &mut self,
        heap: &mut otter_gc::GcHeap,
        context: crate::context::ContextHandle,
        slot: u16,
    ) -> Option<u32> {
        self.contexts.watch_slot(heap, context, slot)
    }

    /// Give the live `context` its watch, so a compile can read its slots
    /// as constants.
    pub(crate) fn ensure_context_watch(
        &mut self,
        heap: &mut otter_gc::GcHeap,
        context: crate::context::ContextHandle,
    ) -> Option<u32> {
        self.contexts.ensure_watch(heap, context)
    }

    /// Whether this exact installed generation remains current for entry.
    ///
    /// Entry requires the exact registered generation to remain Installed even
    /// when it declares no external dependencies. Cache eviction is therefore
    /// an optimization, not the only correctness barrier after invalidation.
    pub(crate) fn is_current_for_entry(&self, code: &dyn JitFunctionCode) -> bool {
        let metadata = code.metadata();
        self.codes.get(&metadata.id).is_some_and(|registered| {
            std::ptr::eq::<dyn JitFunctionCode>(registered.code.as_ref(), code)
                && metadata.dependency_count as usize == registered.dependencies.len()
                && self.registered_can_enter(metadata.id, registered)
        })
    }

    fn registered_can_enter(&self, id: u64, registered: &RegisteredCode) -> bool {
        registered.state == CodeLifetimeState::Installed
            && Self::registered_is_current(&self.epochs, registered)
            && self.entry_cells.get(&id).is_none_or(|entry| {
                entry
                    .cell
                    .entry_addr
                    .load(std::sync::atomic::Ordering::Acquire)
                    != 0
            })
    }

    /// Whether the exact generation currently executing a native loop remains
    /// installed. Invalidated mappings remain readable for active deopt, but
    /// cannot continue indefinitely through their spliced bodies.
    pub(crate) fn is_current_generation(&self, code_object_id: u64) -> bool {
        self.codes
            .get(&code_object_id)
            .is_some_and(|registered| self.registered_can_enter(code_object_id, registered))
    }

    /// Store the policy-owned absolute source-work wakeup without charging
    /// entries or restarting already observed work.
    pub(crate) fn defer_generated_tiering(&self, function_id: u32, target: Option<u64>) {
        if let Some((_, generation)) = self.published_function_entry(function_id) {
            match target {
                Some(target) => {
                    generation.generated_tiering_work_target.set(target);
                    generation.generated_tiering_enabled.set(u32::from(
                        generation.code_object_id != 0
                            && generation.flags & CODE_ENTRY_OPTIMIZING_TIER == 0,
                    ));
                }
                None => {
                    generation.generated_tiering_work_target.set(u64::MAX);
                    generation.generated_tiering_enabled.set(0);
                }
            }
        }
    }

    /// A cached compile outcome makes repeated requests from this generation
    /// redundant. A future replacement owns its own fresh eligibility bit.
    pub(crate) fn suppress_generated_tiering(&self, function_id: u32) {
        if let Some((_, generation)) = self.published_function_entry(function_id) {
            generation.generated_tiering_work_target.set(u64::MAX);
            generation.generated_tiering_enabled.set(0);
        }
    }

    /// The function entry cells' directory, shared with compiler threads.
    pub(crate) fn entry_directory(&self) -> std::sync::Arc<EntryDirectory> {
        self.function_entry_cells.directory()
    }

    /// Read the registry-owned publication without scanning generation history.
    /// Kept beside [`published_plan`], the plan of one publication.
    /// The publication itself is the sole authority; no reverse-address index or
    /// separately cached generation id participates in target selection.
    fn published_function_entry(
        &self,
        function_id: u32,
    ) -> Option<(&FunctionEntryCell, &CodeEntryCell)> {
        let function = self.function_entry_cells.get(function_id)?;
        let address = function.current_generation();
        if address == 0 {
            return None;
        }
        // SAFETY: only this registry publishes its boxed CodeEntryCell addresses
        // into its private function cells. Generation cells, including unlinked
        // tombstones, are retained for the entire registry lifetime. The single
        // mutator cannot change publication while this shared borrow is live.
        let generation = unsafe { &*(address as *const CodeEntryCell) };
        debug_assert_eq!(generation.native_frame_header.function_id, function_id);
        Some((function, generation))
    }

    /// Stable machine-visible cell for the exact installed code generation.
    ///
    /// The returned address remains valid for the registry lifetime, including
    /// after invalidation and executable retirement. Native linkage must still
    /// acquire/recheck the cell because an invalidated tombstone has a zero
    /// entry address.
    #[must_use]
    #[cfg(test)]
    fn entry_cell_addr_for_entry(&self, code: &dyn JitFunctionCode) -> Option<u64> {
        if !self.is_current_for_entry(code) {
            return None;
        }
        self.entry_cells
            .get(&code.metadata().id)
            .map(|entry| std::ptr::from_ref(entry.cell.as_ref()) as u64)
    }

    /// Unlink installed bodies compiled from or actually splicing `function_id`.
    /// Ordinary stable function-cell callers remain installed and follow its
    /// replacement destination. Active frames keep invalidated mappings alive
    /// until their compiled extents return.
    pub(crate) fn invalidate_function(&mut self, function_id: u32) -> Vec<u32> {
        let seeds = self
            .codes
            .iter()
            .filter_map(|(&code_object_id, registered)| {
                (registered.state == CodeLifetimeState::Installed
                    && (registered.code.metadata().code_block_id == function_id
                        || registered
                            .code
                            .spliced_functions()
                            .binary_search(&function_id)
                            .is_ok()))
                .then_some(code_object_id)
            })
            .collect::<Vec<_>>();
        self.invalidate_code_objects(seeds)
    }

    /// Unlink the optimizing generations compiled from `function_id` alone,
    /// for a deopt's retraining. Baseline generations and optimizing callers
    /// that spliced the body stay installed.
    pub(crate) fn invalidate_own_optimizing(&mut self, function_id: u32) -> Vec<u32> {
        let code_id = self
            .installed
            .get(&function_id)
            .map_or(0, |ids| ids[GRAPH_SLOT]);
        self.invalidate_code_objects([code_id])
    }

    /// Route `function_id`'s stable cell to the interpreter while it retrains,
    /// or back to its best installed generation once retraining completes.
    pub(crate) fn set_retraining(&mut self, function_id: u32, retraining: bool) {
        let changed = if retraining {
            self.retraining.insert(function_id)
        } else {
            self.retraining.remove(&function_id)
        };
        if changed {
            self.refresh_function_entry(function_id);
        }
    }

    /// A clear dependency flag for one compile of this registry: setting it
    /// counts toward [`Self::invalidate_fired`].
    pub(crate) fn dependency_flag(&self) -> Arc<crate::code_dependencies::DependencyFlag> {
        crate::code_dependencies::DependencyFlag::counted(&self.fired)
    }

    /// Unlink the installed generations whose dependency flags were set since
    /// the last drain. Their active frames leave at their next flag test.
    pub(crate) fn invalidate_fired(&mut self) -> Vec<u32> {
        use std::sync::atomic::Ordering;
        if self.fired.load(Ordering::Relaxed) == 0 {
            return Vec::new();
        }
        // Only the isolate drains this counter. A concurrent fire after the
        // swap remains visible to the next poll.
        self.fired.swap(0, Ordering::Relaxed);
        let seeds = self
            .codes
            .iter()
            .filter_map(|(&code_object_id, registered)| {
                (registered.state == CodeLifetimeState::Installed
                    && registered
                        .dependency_flag
                        .as_ref()
                        .is_some_and(|flag| flag.is_set()))
                .then_some(code_object_id)
            })
            .collect::<Vec<_>>();
        self.invalidate_code_objects(seeds)
    }

    /// Unlink every installed generation.
    #[cfg(test)]
    pub(crate) fn invalidate_all(&mut self) -> Vec<u32> {
        let seeds = self
            .codes
            .iter()
            .filter_map(|(&code_object_id, registered)| {
                (registered.state == CodeLifetimeState::Installed).then_some(code_object_id)
            })
            .collect::<Vec<_>>();
        self.invalidate_code_objects(seeds)
    }

    /// Unlink one exact installed generation while preserving every other tier
    /// and OSR body for the same function.
    ///
    /// Successful baseline feedback refresh uses this narrow operation: a new
    /// entry generation must not discard an independently installed optimizing
    /// loop body.
    pub(crate) fn invalidate_code_object(&mut self, code_object_id: u64) -> Vec<u32> {
        self.invalidate_code_objects([code_object_id])
    }

    /// Publish `current_epoch` and invalidate installed code whose matching
    /// dependency is stale. Retained active frames also see the generation
    /// flag set at their next dependency check, even if already unlinked.
    ///
    /// Epochs never move backwards. A redundant publication is a no-op; a
    /// lower publication is rejected by a debug assertion and ignored in
    /// release builds. Dependencies at exactly the current epoch remain
    /// Installed, while future dependencies are left Installed but fail the
    /// exact-equality install/entry consistency check.
    pub(crate) fn invalidate_dependents(
        &mut self,
        kind: CodeDependencyKind,
        identity: u32,
        current_epoch: u64,
    ) -> Vec<u32> {
        let published = self.epochs.entry((kind, identity)).or_insert(0);
        debug_assert!(
            current_epoch >= *published,
            "dependency epochs must not move backwards"
        );
        if current_epoch <= *published {
            return Vec::new();
        }
        *published = current_epoch;
        let seeds = self
            .codes
            .iter()
            .filter_map(|(&code_object_id, registered)| {
                if !registered.dependencies.iter().any(|dependency| {
                    dependency.kind == kind
                        && dependency.identity == identity
                        && dependency.expected < current_epoch
                }) {
                    return None;
                }
                if let Some(flag) = &registered.dependency_flag {
                    flag.set();
                }
                (registered.state == CodeLifetimeState::Installed).then_some(code_object_id)
            })
            .collect::<Vec<_>>();
        self.invalidate_code_objects(seeds)
    }

    /// Release speculative source owners before a chunk liveness census.
    /// Ordinary generated callers use permanent function cells and survive if
    /// their own source, splices and retained roots are independent. Roots with
    /// arbitrary heap graphs remain conservative: a captured object or shape
    /// prototype can reach a candidate closure without directly naming it.
    pub(crate) fn invalidate_for_code_reclamation(
        &mut self,
        candidates: &[crate::code_space::ChunkEvictionCandidate],
    ) -> Vec<u32> {
        if candidates.is_empty() {
            return Vec::new();
        }
        let ranges = crate::constructor_layout::EvictedRanges::new(candidates);
        let contains = |id| ranges.contains(id);
        let seeds = self
            .codes
            .iter()
            .filter_map(|(&id, registered)| {
                (registered.state == CodeLifetimeState::Installed
                    && (contains(registered.code.metadata().code_block_id)
                        || registered
                            .code
                            .spliced_functions()
                            .iter()
                            .copied()
                            .any(contains)
                        || registered
                            .roots
                            .iter()
                            .any(crate::jit_roots::CompilationRoot::may_retain_source)))
                .then_some(id)
            })
            .collect::<Vec<_>>();
        self.invalidate_code_objects(seeds)
    }

    /// Visit every hidden class a registered (not yet retired) code object
    /// embeds, as strong roots.
    pub(crate) fn trace_retained_roots(
        &self,
        visitor: &mut otter_gc::raw::SlotVisitor<'_>,
        young: bool,
    ) {
        for registered in self.codes.values() {
            // A scavenge moves no old cell: only the value cells can name a
            // young one.
            let roots = if young {
                crate::jit_roots::CompilationRoot::value_cells(&registered.roots)
            } else {
                &registered.roots
            };
            for root in roots {
                root.trace(visitor);
            }
        }
    }

    /// Resolve speculative observations without retaining their JavaScript
    /// graphs. An actual generation assumption holds its context strongly;
    /// an unowned source observation expires before its offset can be reused.
    pub(crate) fn process_weak(
        &self,
        resolve: &mut dyn FnMut(otter_gc::raw::RawGc) -> Option<otter_gc::raw::RawGc>,
    ) {
        self.closure_contexts.process_weak(resolve);
        for registered in self.codes.values() {
            for root in crate::jit_roots::CompilationRoot::value_cells(&registered.roots) {
                root.process_weak(resolve);
            }
        }
    }

    pub(crate) fn has_invalid_generations(&self) -> bool {
        !self.invalid_generations.is_empty()
    }

    /// Release unlinked bodies with neither a physical activation of their
    /// function nor an external code owner or entry lease.
    pub(crate) fn retire_unreferenced(&mut self, active_functions: &[u32]) -> usize {
        if self.invalid_generations.is_empty() {
            return 0;
        }
        let before = self.codes.len();
        let codes = &mut self.codes;
        let entry_cells = &self.entry_cells;
        let retained_bytes = &mut self.retained_bytes;
        let subscriptions = &mut self.subscriptions;
        let contexts = &mut self.contexts;
        let closure_contexts = &mut self.closure_contexts;
        self.invalid_generations.retain(|code_object_id| {
            let Some(registered) = codes.get(code_object_id) else {
                return false;
            };
            let keep = active_functions.contains(&registered.code.metadata().code_block_id)
                || Arc::strong_count(&registered.code) > 1
                || entry_cells
                    .get(code_object_id)
                    .is_some_and(|entry| !entry.cell.can_retire());
            if keep {
                return true;
            }
            let registered = codes
                .remove(code_object_id)
                .expect("candidate generation is registered");
            *retained_bytes -= registered.generated_code_lease.amount();
            // The roots dropped with this entry keep the shapes alive
            // until here.
            if let Some(flag) = &registered.dependency_flag {
                for dependency in registered.dependencies.iter() {
                    if let Some((shape, _)) = shape_fact(dependency) {
                        subscriptions.unwatch(shape, flag);
                    } else if let Some(cell) = validity_cell(dependency, &registered.roots) {
                        cell.unsubscribe(flag);
                    } else if let Some((context, _)) = context_slot(dependency) {
                        contexts.unsubscribe(context, flag);
                    } else if dependency.kind == CodeDependencyKind::ClosureContext {
                        closure_contexts.unsubscribe(dependency.identity, flag);
                    }
                }
            }
            false
        });
        before - self.codes.len()
    }

    /// Stable address of one generation's entry cell, including tombstones.
    #[must_use]
    #[cfg(test)]
    pub(crate) fn entry_cell_addr(&self, code_object_id: u64) -> Option<u64> {
        self.entry_cells
            .get(&code_object_id)
            .map(|entry| std::ptr::from_ref(entry.cell.as_ref()) as u64)
    }

    /// Snapshot every permanent entry-cell generation in deterministic
    /// code-object order.
    ///
    /// Registered executable metadata contributes lifecycle and dependencies.
    /// Once retired, the retained cell remains observable as a dependency-free
    /// tombstone with its final counters.
    #[must_use]
    pub(crate) fn generation_snapshot(&self) -> Vec<JitCodeGenerationSnapshot> {
        let mut generations = Vec::with_capacity(self.entry_cells.len());
        for (&code_object_id, entry) in &self.entry_cells {
            let cell = &entry.cell;
            debug_assert_eq!(cell.code_object_id, code_object_id);
            let function_id = cell.native_frame_header.function_id;
            let function_entry = self
                .function_entry_cells
                .get(function_id)
                .expect("every generation retains its permanent function cell");
            let registered = self.codes.get(&code_object_id);
            let (entries, returns, deopts) = cell.generated_feedback();
            generations.push(JitCodeGenerationSnapshot {
                code_object_id,
                function_id,
                tier: if cell.flags & CODE_ENTRY_OPTIMIZING_TIER == 0 {
                    NativeFrameKind::Baseline
                } else {
                    NativeFrameKind::Optimizing
                },
                lifecycle: registered
                    .map_or(CodeLifetimeState::Retired, |registered| registered.state),
                linked: cell.entry_addr.load(std::sync::atomic::Ordering::Acquire) != 0,
                current_entry: function_entry.current_generation()
                    == std::ptr::from_ref(cell.as_ref()) as u64,
                call_entry_offset: registered
                    .and_then(|registered| retained_call_entry_offset(registered.code.as_ref())),
                active_count: cell.active_count(),
                param_count: function_entry.param_count,
                register_count: function_entry.register_count,
                generated_entries: entries,
                generated_returns: returns,
                generated_deopts: deopts,
                dependencies: registered.map(|registered| {
                    let mut dependencies = registered.dependencies.to_vec();
                    dependencies.sort_unstable_by_key(|dependency| {
                        (
                            dependency.kind as u16,
                            dependency.identity,
                            dependency.expected,
                        )
                    });
                    dependencies
                }),
            });
        }
        generations.sort_unstable_by_key(|generation| generation.code_object_id);
        generations
    }

    /// Calls of `function_id` its generated generations and its interpreter
    /// route have counted, drained or not.
    pub(crate) fn counted_entries(&self, function_id: u32) -> u64 {
        let routed = self
            .function_entry_cells
            .get(function_id)
            .map_or(0, |function| {
                function.interpreter_destination().generated_feedback().0
            });
        let past = self
            .unlinked_entries
            .get(&function_id)
            .copied()
            .unwrap_or(0);
        let live = self.installed.get(&function_id).map_or(0, |ids| {
            // Only Template increments generated_entries on entry.
            self.entry_cells
                .get(&ids[TEMPLATE_SLOT])
                .map_or(0, |entry| entry.cell.generated_entries.get())
        });
        routed.saturating_add(past).saturating_add(live)
    }

    /// Drain exact-generation generated-call deltas for cold tier-policy and
    /// budget reconciliation. Entry cells are retained tombstones, so feedback
    /// remains available after invalidation and executable retirement.
    pub(crate) fn take_generated_feedback(&mut self) -> Vec<GeneratedCallFeedback> {
        let mut feedback = Vec::new();
        let mut index = 0;
        while index < self.counting_generations.len() {
            let (_, entry) = self
                .entry_cells
                .get_index_mut(self.counting_generations[index])
                .expect("entry-cell storage is append-only");
            let cell = &entry.cell;
            // Graph counts exits alone. Each exit re-arms its own watch, so
            // subsequent drains need not keep scanning a linked Graph cell.
            if cell.flags & CODE_ENTRY_OPTIMIZING_TIER != 0
                || cell.entry_addr.load(std::sync::atomic::Ordering::Acquire) == 0
            {
                entry.watching = false;
                self.counting_generations.swap_remove(index);
            } else {
                index += 1;
            }
            let current = cell.generated_feedback();
            if current != entry.seen {
                let seen = std::mem::replace(&mut entry.seen, current);
                feedback.push(GeneratedCallFeedback {
                    function_id: cell.native_frame_header.function_id,
                    code_object_id: cell.code_object_id,
                    tier: cell.native_frame_header.kind,
                    entries: current.0.saturating_sub(seen.0),
                    returns: current.1.saturating_sub(seen.1),
                    deopts: current.2.saturating_sub(seen.2),
                });
            }
        }
        feedback.sort_unstable_by_key(|entry| (entry.code_object_id, entry.function_id));
        feedback
    }

    /// Make the next drain read `code_object_id`'s counters.
    fn watch_generated_feedback(&mut self, code_object_id: u64) {
        let (index, _, entry) = self
            .entry_cells
            .get_full_mut(&code_object_id)
            .expect("only registered entries have feedback");
        if !entry.watching {
            entry.watching = true;
            self.counting_generations.push(index);
        }
    }

    /// The state of one exact generation as it takes a side exit. A deopt is
    /// counted in its feedback; a hand-off (`deopt` false) is not.
    pub(crate) fn generated_exit_state(
        &mut self,
        code_object_id: u64,
        function_id: u32,
        frame_kind: NativeFrameKind,
        deopt: bool,
    ) -> Option<GeneratedDeoptState> {
        let cell = &self.entry_cells.get(&code_object_id)?.cell;
        let tier = if cell.flags & CODE_ENTRY_OPTIMIZING_TIER == 0 {
            NativeFrameKind::Baseline
        } else {
            NativeFrameKind::Optimizing
        };
        if cell.native_frame_header.function_id != function_id || tier != frame_kind {
            return None;
        }
        let state = GeneratedDeoptState {
            function_id: cell.native_frame_header.function_id,
            tier,
            linked: cell.entry_addr.load(std::sync::atomic::Ordering::Acquire) != 0,
        };
        if deopt {
            cell.generated_deopts
                .set(cell.generated_deopts.get().saturating_add(1));
            self.watch_generated_feedback(code_object_id);
        }
        Some(state)
    }

    /// Notify the exact retained generation after validating its completion.
    pub(crate) fn note_completion(
        &self,
        code_object_id: u64,
        status: crate::native_abi::NativeResultStatus,
    ) {
        if let Some(registered) = self.codes.get(&code_object_id) {
            registered.code.note_completion(status);
        }
    }

    /// Address of the published view for [`crate::native_abi::VmThread`].
    #[must_use]
    pub(crate) fn view_addr(&self) -> u64 {
        std::ptr::addr_of!(self.view) as u64
    }

    /// Whether a registered generation's dependencies all still hold: no
    /// subscribed shape fact has fired, and every epoch is current.
    fn registered_is_current(
        epochs: &rustc_hash::FxHashMap<(CodeDependencyKind, u32), u64>,
        registered: &RegisteredCode,
    ) -> bool {
        !registered
            .dependency_flag
            .as_ref()
            .is_some_and(|flag| flag.is_set())
            && registered.epoch_dependencies.iter().all(|dependency| {
                dependency.expected
                    == epochs
                        .get(&(dependency.kind, dependency.identity))
                        .copied()
                        .unwrap_or(0)
            })
    }

    /// Whether every dependency of a generation not yet subscribed holds,
    /// reading each subscribed fact from its shape or retained cell.
    fn dependencies_hold(
        &self,
        dependencies: &[CodeDependency],
        roots: &[crate::jit_roots::CompilationRoot],
    ) -> bool {
        dependencies
            .iter()
            .all(|dependency| match shape_fact(dependency) {
                Some((shape, crate::code_dependencies::ShapeFact::Stable)) => {
                    crate::object::shape_body::is_stable(shape)
                }
                Some((shape, crate::code_dependencies::ShapeFact::FieldType)) => {
                    crate::object::shape_body::field_type_low_byte_is(
                        shape,
                        dependency.expected as u8,
                    )
                }
                None if dependency.kind == CodeDependencyKind::PrototypeValidity => {
                    validity_cell(dependency, roots).is_some_and(|cell| cell.is_valid())
                }
                None if dependency.kind == CodeDependencyKind::ClosureContext => {
                    self.closure_contexts.single(dependency.identity).is_some()
                }
                None if dependency.kind == CodeDependencyKind::ContextSlot => {
                    context_slot(dependency)
                        .is_some_and(|(context, slot)| self.contexts.holds(context, slot))
                }
                None => {
                    dependency.expected
                        == self
                            .epochs
                            .get(&(dependency.kind, dependency.identity))
                            .copied()
                            .unwrap_or(0)
                }
            })
    }

    /// Select the best entry-capable installed generation for one function and
    /// publish it through the permanent function cell.
    fn refresh_function_entry(&mut self, function_id: u32) {
        let Some(function_entry) = self.function_entry_cells.get(function_id) else {
            return;
        };
        if self.retraining.contains(&function_id) {
            function_entry.restore_interpreter();
            return;
        }
        let target = self
            .installed
            .get(&function_id)
            .into_iter()
            .flatten()
            .rev()
            .find_map(|code_object_id| {
                let registered = self.codes.get(code_object_id)?;
                debug_assert_eq!(registered.state, CodeLifetimeState::Installed);
                if registered.code.osr_only()
                    || !Self::registered_is_current(&self.epochs, registered)
                {
                    return None;
                }
                let cell = &self.entry_cells.get(code_object_id)?.cell;
                if cell.entry_addr.load(std::sync::atomic::Ordering::Acquire) == 0 {
                    return None;
                }
                Some(std::ptr::from_ref(cell.as_ref()) as u64)
            });
        if let Some(target) = target {
            function_entry.publish(target);
        } else {
            function_entry.restore_interpreter();
        }
    }

    /// Unlink one exact installed generation. Callers coalesce publication
    /// after their mutation, keeping an admitted replacement in its tier slot.
    fn unlink_generation(&mut self, code_object_id: u64) -> Option<u32> {
        let registered = self.codes.get_mut(&code_object_id)?;
        if registered.state != CodeLifetimeState::Installed {
            return None;
        }
        registered.state = CodeLifetimeState::Invalid;
        self.invalid_generations.push(code_object_id);
        let function_id = registered.code.metadata().code_block_id;
        if let Some(entry) = self.entry_cells.get(&code_object_id) {
            entry.cell.unlink();
            let entries = entry.cell.generated_entries.get();
            if entries != 0 {
                let past = self.unlinked_entries.entry(function_id).or_default();
                *past = past.saturating_add(entries);
            }
        }
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            self.installed.entry(function_id)
        {
            let ids = entry.get_mut();
            if let Some(slot) = ids.iter_mut().find(|id| **id == code_object_id) {
                *slot = 0;
            }
            if *ids == [0, 0] {
                entry.remove();
            }
        }
        Some(function_id)
    }

    /// Invalidate exact generations only. Stable function cells are refreshed
    /// after unlinking, so a remaining entry-capable tier becomes visible
    /// atomically without touching caller code.
    fn invalidate_code_objects(&mut self, seeds: impl IntoIterator<Item = u64>) -> Vec<u32> {
        let mut affected = std::collections::BTreeSet::new();
        for code_object_id in seeds {
            if let Some(function_id) = self.unlink_generation(code_object_id) {
                affected.insert(function_id);
            }
        }
        for &function_id in &affected {
            self.refresh_function_entry(function_id);
        }
        affected.into_iter().collect()
    }

    /// Resolve immutable source/root metadata retained by an active generation.
    pub(crate) fn safepoint_record(
        &self,
        code_object_id: u64,
        safepoint_id: SafepointId,
    ) -> Option<&SafepointRecord> {
        // Invalid code still resolves: active frames keep rooting until retirement.
        self.codes
            .get(&code_object_id)
            .and_then(|registered| registered.code.safepoint_record(safepoint_id))
    }

    /// Resolve exactly this generation's genuine machine return address.
    /// Invalid active generations retain the same mapping and table until retirement.
    pub(crate) fn return_pc_record(
        &self,
        code_object_id: u64,
        return_pc: u64,
    ) -> Option<&SafepointRecord> {
        let code = self.codes.get(&code_object_id)?.code.as_ref();
        crate::native_abi::return_pc_record(code, return_pc)
    }

    /// Resolve a published frame's active helper or suspended JS call in its
    /// exact retained generation, including retired generations still on stack.
    pub(crate) fn frame_safepoint_record(
        &self,
        frame: &crate::native_abi::Frame,
        return_pc: u64,
    ) -> Option<&SafepointRecord> {
        let code = self
            .codes
            .get(&u64::from(frame.code_object_id))?
            .code
            .as_ref();
        if code.metadata().code_block_id != frame.header.function_id {
            return None;
        }
        if return_pc != 0 {
            return crate::native_abi::return_pc_record(code, return_pc);
        }
        let record = code.safepoint_record(frame.call_site)?;
        (record.id == frame.call_site).then_some(record)
    }

    fn resolve(&self, code_object_id: u64, safepoint_id: SafepointId) -> *const SafepointRecord {
        self.safepoint_record(code_object_id, safepoint_id)
            .map_or(std::ptr::null(), std::ptr::from_ref)
    }
}

impl std::fmt::Debug for JitCodeRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JitCodeRegistry")
            .field("codes", &self.codes.len())
            .finish()
    }
}

/// The validity cell a prototype-validity dependency names, among the roots
/// its generation retains.
fn validity_cell<'roots>(
    dependency: &CodeDependency,
    roots: &'roots [crate::jit_roots::CompilationRoot],
) -> Option<&'roots Arc<crate::object::prototype_validity::PrototypeValidity>> {
    if dependency.kind != CodeDependencyKind::PrototypeValidity {
        return None;
    }
    roots.iter().find_map(|root| match root {
        crate::jit_roots::CompilationRoot::Prototype(cell)
            if cell.address() as u64 == dependency.expected =>
        {
            Some(cell)
        }
        _ => None,
    })
}

/// The context watch and slot a context-slot dependency names.
fn context_slot(dependency: &CodeDependency) -> Option<(u32, u16)> {
    (dependency.kind == CodeDependencyKind::ContextSlot && dependency.identity != 0)
        .then(|| u16::try_from(dependency.expected).ok())
        .flatten()
        .map(|slot| (dependency.identity, slot))
}

/// The shape and fact a shape-fact dependency names. A registered
/// generation roots every shape its dependencies name.
fn shape_fact(
    dependency: &CodeDependency,
) -> Option<(
    crate::object::ShapeHandle,
    crate::code_dependencies::ShapeFact,
)> {
    let fact = match dependency.kind {
        CodeDependencyKind::ShapeStable => crate::code_dependencies::ShapeFact::Stable,
        CodeDependencyKind::FieldType => crate::code_dependencies::ShapeFact::FieldType,
        _ => return None,
    };
    if dependency.identity == 0 {
        return None;
    }
    // SAFETY: a nonzero identity of a shape-fact dependency is the compressed
    // handle of a shape the generation roots.
    Some((
        unsafe { otter_gc::Gc::from_offset(dependency.identity) },
        fact,
    ))
}

/// Machine-visible resolver behind the registry's published view.
///
/// # Safety
/// `context` must be the address of a live [`JitCodeRegistry`] cell published
/// by the owning isolate; the isolate keeps it boxed and unmutated for the
/// duration of any native call that can invoke this resolver.
unsafe extern "C" fn resolve_jit_registry_safepoint(
    context: u64,
    code_object_id: u64,
    safepoint_id: SafepointId,
) -> *const SafepointRecord {
    if context == 0 {
        return std::ptr::null();
    }
    // SAFETY: the publishing isolate keeps the boxed registry alive and
    // unmutated across the native call (see module invariants).
    let registry = unsafe { &*(context as *const JitCodeRegistry) };
    registry.resolve(code_object_id, safepoint_id)
}

/// Exact expected-generation return resolver published by the owning isolate.
/// The installed Arc retains its mapping and record addresses through this call.
unsafe extern "C" fn resolve_jit_registry_return_pc(
    context: u64,
    code_object_id: u64,
    return_pc: u64,
) -> *const SafepointRecord {
    if context == 0 {
        return std::ptr::null();
    }
    let registry = unsafe { &*(context as *const JitCodeRegistry) };
    registry
        .return_pc_record(code_object_id, return_pc)
        .map_or(std::ptr::null(), std::ptr::from_ref)
}

/// Callable capability belongs to the retained code, rather than its compile
/// trigger or the entry-cell fallback used by a suspendable interpreter body.
fn retained_call_entry_offset(code: &dyn JitFunctionCode) -> Option<u32> {
    let base = code.native_code_address()?;
    let entry = u64::try_from(code.call_entry_addr()?).ok()?;
    let offset = entry.checked_sub(base)?;
    if offset >= u64::try_from(code.code_len()).ok()? {
        return None;
    }
    u32::try_from(offset).ok()
}

/// The direct-call plan of `function`'s published generation in
/// `function_entry`, when that generation has an entry. Reads atomics only:
/// a compiler thread may ask, and calls through the permanent cell reach
/// whatever generation is current when they run.
pub(crate) fn published_plan(
    function_entry: &FunctionEntryCell,
    function: &crate::executable::CodeBlock,
) -> Option<JitDirectCallPlan> {
    let address = function_entry.current_generation();
    if address == 0 {
        return None;
    }
    // SAFETY: published generation cells, tombstones included, live as long
    // as the registry that published them.
    let generation = unsafe { &*(address as *const CodeEntryCell) };
    if generation
        .entry_addr
        .load(std::sync::atomic::Ordering::Acquire)
        == 0
    {
        return None;
    }
    Some(JitDirectCallPlan {
        function_id: function.id,
        code_object_id: generation.code_object_id,
        entry_cell: std::ptr::from_ref(function_entry) as u64,
        tier: generation.native_frame_header.kind,
        // An unobservable binding needs no OrdinaryCallBindThis.
        this_mode: if function.is_strict || function.is_arrow || !function.observes_this {
            JitDirectCallThisMode::StrictOrLexical
        } else {
            JitDirectCallThisMode::SloppyGlobal
        },
        is_derived_constructor: function.is_derived_constructor,
        call_flags: function.call_flags(),
        callee_cell: 0,
    })
}

#[cfg(test)]
#[path = "jit_registry/entry_capability_tests.rs"]
mod entry_capability_tests;

#[cfg(test)]
#[path = "jit_registry/subscription_tests.rs"]
mod subscription_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_abi::{
        ARRAY_INDEX_ACCESSOR_PROTECTOR_IDENTITY, CodeObjectMetadata, NO_FRAME_STATE,
    };

    #[derive(Debug)]
    struct FakeCode {
        id: u64,
        records: Vec<SafepointRecord>,
        dependencies: Box<[CodeDependency]>,
    }

    impl JitFunctionCode for FakeCode {
        fn metadata(&self) -> CodeObjectMetadata {
            CodeObjectMetadata {
                id: self.id,
                code_block_id: 0,
                entry_offset: 0,
                code_size: 4,
                safepoint_count: self.records.len() as u32,
                frame_map_count: 0,
                spill_map_count: 0,
                dependency_count: self.dependencies.len() as u32,
            }
        }

        fn dependencies(&self) -> &[CodeDependency] {
            &self.dependencies
        }

        fn code_len(&self) -> usize {
            4
        }

        fn entry_addr(&self) -> Option<usize> {
            Some(0x1000 + self.id as usize * 16)
        }

        fn safepoint_record(&self, safepoint_id: SafepointId) -> Option<&SafepointRecord> {
            self.records
                .binary_search_by_key(&safepoint_id, |record| record.id)
                .ok()
                .map(|index| &self.records[index])
        }
    }

    #[derive(Debug)]
    struct GeneratedFakeCode {
        id: u64,
        function_id: u32,
        tier: NativeFrameKind,
    }

    #[derive(Debug)]
    struct SplicedFakeCode {
        source: GeneratedFakeCode,
        spliced: Box<[u32]>,
        records: Box<[SafepointRecord]>,
    }

    impl JitFunctionCode for SplicedFakeCode {
        fn metadata(&self) -> CodeObjectMetadata {
            let mut metadata = self.source.metadata();
            metadata.safepoint_count = self.records.len() as u32;
            metadata.frame_map_count = self.records.len() as u32;
            metadata
        }

        fn native_frame_kind(&self) -> NativeFrameKind {
            self.source.native_frame_kind()
        }

        fn spliced_functions(&self) -> &[u32] {
            &self.spliced
        }

        fn code_len(&self) -> usize {
            self.source.code_len()
        }

        fn entry_addr(&self) -> Option<usize> {
            self.source.entry_addr()
        }

        fn safepoint_record(&self, id: SafepointId) -> Option<&SafepointRecord> {
            self.records.iter().find(|record| record.id == id)
        }
    }

    impl JitFunctionCode for GeneratedFakeCode {
        fn metadata(&self) -> CodeObjectMetadata {
            CodeObjectMetadata {
                id: self.id,
                code_block_id: self.function_id,
                entry_offset: 0,
                code_size: 4,
                safepoint_count: 0,
                frame_map_count: 0,
                spill_map_count: 0,
                dependency_count: 0,
            }
        }

        fn native_frame_kind(&self) -> NativeFrameKind {
            self.tier
        }

        fn code_len(&self) -> usize {
            4
        }

        fn entry_addr(&self) -> Option<usize> {
            Some(0x10_0000 + self.id as usize * 16)
        }
    }

    #[test]
    fn resolves_safepoints_across_distinct_code_objects() {
        let mut registry = JitCodeRegistry::new_boxed();
        assert!(
            registry
                .register(
                    7,
                    Arc::new(FakeCode {
                        id: 7,
                        records: vec![SafepointRecord::window(3, NO_FRAME_STATE)],
                        dependencies: Vec::new().into_boxed_slice(),
                    }),
                )
                .is_ok()
        );
        assert!(
            registry
                .register(
                    9,
                    Arc::new(FakeCode {
                        id: 9,
                        records: vec![SafepointRecord::window(5, NO_FRAME_STATE)],
                        dependencies: Vec::new().into_boxed_slice(),
                    }),
                )
                .is_ok()
        );

        let view = unsafe { *(registry.view_addr() as *const CodeRegistryView) };
        let hit = unsafe { view.resolve(9, 5) }.expect("nested callee record resolves");
        assert_eq!(unsafe { (*hit).id }, 5);
        assert!(unsafe { &*hit }.spill_roots.is_empty());
        let other = unsafe { view.resolve(7, 3) }.expect("entry record resolves");
        assert_eq!(unsafe { (*other).id }, 3);
        assert!(unsafe { view.resolve(7, 5) }.is_none(), "id is per-object");
        assert!(unsafe { view.resolve(8, 3) }.is_none(), "unknown object");
    }

    #[test]
    fn invalid_code_resolves_until_last_anchor_drops() {
        let mut registry = JitCodeRegistry::new_boxed();
        let code: Arc<dyn JitFunctionCode> = Arc::new(FakeCode {
            id: 11,
            records: vec![SafepointRecord::window(1, NO_FRAME_STATE)],
            dependencies: Vec::new().into_boxed_slice(),
        });
        let anchor = code.clone();
        assert!(registry.register(11, code.clone()).is_ok());
        assert!(registry.is_current_for_entry(code.as_ref()));

        registry.invalidate_function(0);
        assert!(
            !registry.is_current_for_entry(code.as_ref()),
            "unlinked zero-dependency code must reject every new entry"
        );
        drop(code);
        // An explicit external owner keeps invalid code registered and
        // resolvable independently of native entry-cell leases.
        assert_eq!(registry.retire_unreferenced(&[]), 0);
        let view = unsafe { *(registry.view_addr() as *const CodeRegistryView) };
        assert!(unsafe { view.resolve(11, 1) }.is_some());

        drop(anchor);
        assert_eq!(registry.retire_unreferenced(&[]), 1);
        assert!(unsafe { view.resolve(11, 1) }.is_none());
    }

    #[test]
    fn production_entry_cell_unlinks_before_code_retires_and_remains_a_tombstone() {
        let mut registry = JitCodeRegistry::new_boxed();
        let code = fake_code(13, Vec::new());
        assert!(
            registry
                .register_generation(13, code.clone(), 2, 9, Some(1), Box::new([]),)
                .is_ok()
        );
        let cell_addr = registry.entry_cell_addr(13).expect("entry cell installed");
        assert_eq!(
            registry.entry_cell_addr_for_entry(code.as_ref()),
            Some(cell_addr)
        );
        // SAFETY: entry cells are boxed and retained for the registry lifetime.
        let cell = unsafe { &*(cell_addr as *const CodeEntryCell) };
        assert_eq!(cell.code_object_id, 13);
        let function_cell = registry
            .function_entry_cells
            .get(cell.native_frame_header.function_id)
            .unwrap();
        assert_eq!(function_cell.param_count, 2);
        assert_eq!(function_cell.register_count, 9);
        assert!(cell.try_acquire().is_some());

        registry.invalidate_function(0);
        assert_eq!(registry.entry_cell_addr_for_entry(code.as_ref()), None);
        assert!(cell.try_acquire().is_none(), "invalidation unlinks first");
        assert!(cell.can_retire());
        drop(code);
        assert_eq!(registry.retire_unreferenced(&[]), 1);
        assert_eq!(registry.entry_cell_addr(13), Some(cell_addr));
        // SAFETY: retirement deliberately retains the tombstone cell.
        let tombstone = unsafe { &*(cell_addr as *const CodeEntryCell) };
        assert_eq!(
            tombstone
                .entry_addr
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }

    #[test]
    fn generated_tiering_suppression_belongs_to_one_generation() {
        let mut registry = JitCodeRegistry::new_boxed();
        for (id, tier, expected) in [
            (301, NativeFrameKind::Baseline, 1),
            (302, NativeFrameKind::Baseline, 1),
            (303, NativeFrameKind::Optimizing, 0),
        ] {
            let code: Arc<dyn JitFunctionCode> = Arc::new(GeneratedFakeCode {
                id,
                function_id: 7,
                tier,
            });
            assert!(
                registry
                    .register_generation(id, code, 0, 4, Some(1), Box::new([]),)
                    .is_ok()
            );
            assert_eq!(
                registry
                    .published_function_entry(7)
                    .unwrap()
                    .1
                    .generated_tiering_enabled
                    .get(),
                expected
            );
            registry.suppress_generated_tiering(7);
            assert_eq!(
                registry
                    .published_function_entry(7)
                    .unwrap()
                    .1
                    .generated_tiering_enabled
                    .get(),
                0
            );
        }
        registry.suppress_generated_tiering(999);
    }

    #[test]
    fn linked_interpreter_entries_survive_directory_growth_and_invalidation() {
        let mut registry = JitCodeRegistry::new_boxed();
        registry.ensure_function_entry(0, 2, 9, 5, 0);
        let directory = registry.entry_directory();
        let stable = directory.borrow()[0];
        let destination = registry
            .function_entry_cells
            .get(0)
            .unwrap()
            .current_generation();
        let (_, entry) = registry.published_function_entry(0).unwrap();
        assert_eq!(entry.native_frame_header.kind, NativeFrameKind::Interpreter);
        assert_eq!(entry.native_frame_header.register_count, 9);
        assert_eq!(entry.code_object_id, 0);
        assert_eq!(entry.flags, 0);
        assert_eq!(
            entry.entry_addr.load(std::sync::atomic::Ordering::Acquire),
            crate::native_abi::call_generic_entry as *const () as u64
        );
        for function_id in 1..4096 {
            registry.ensure_function_entry(function_id, 0, 1, 0, 0);
        }
        assert_eq!(registry.view.function_entry_count, 4096);
        assert_eq!(
            registry.view.function_entries,
            directory.borrow().as_ptr() as u64
        );
        assert_eq!(directory.borrow()[0], stable);
        assert_eq!(
            registry
                .function_entry_cells
                .get(0)
                .unwrap()
                .current_generation(),
            destination
        );
        registry.invalidate_all();
        assert_eq!(
            registry
                .function_entry_cells
                .get(0)
                .unwrap()
                .current_generation(),
            destination
        );
        // SAFETY: every address is owned by a permanent registry page.
        let directory = unsafe {
            std::slice::from_raw_parts(registry.view.function_entries as *const u64, 4096)
        };
        assert!(directory.iter().all(|address| *address != 0));
    }

    #[test]
    fn a_drain_reads_only_generations_whose_counters_can_move() {
        let mut registry = JitCodeRegistry::new_boxed();
        // Linked functions with no generation: their interpreter routes
        // never count, and a drain does not read them.
        for id in 0..1000 {
            registry.ensure_function_entry(id, 1, 4, 0, 0);
        }
        let baseline: Arc<dyn JitFunctionCode> = Arc::new(GeneratedFakeCode {
            id: 301,
            function_id: 7,
            tier: NativeFrameKind::Baseline,
        });
        let optimizing: Arc<dyn JitFunctionCode> = Arc::new(GeneratedFakeCode {
            id: 302,
            function_id: 8,
            tier: NativeFrameKind::Optimizing,
        });
        assert!(
            registry
                .register_generation(301, baseline, 1, 4, Some(1), Box::new([]))
                .is_ok()
        );
        assert!(
            registry
                .register_generation(302, optimizing, 1, 4, Some(1), Box::new([]))
                .is_ok()
        );
        // The counting baseline is watched; the optimizing one only once it
        // takes a side exit.
        assert_eq!(
            registry.counting_generations,
            [registry.entry_cells.get_index_of(&301).unwrap()]
        );
        registry.entry_cells[&301].cell.generated_entries.set(3);
        let feedback = registry.take_generated_feedback();
        assert_eq!(feedback.len(), 1);
        assert_eq!(
            (
                feedback[0].function_id,
                feedback[0].entries,
                feedback[0].returns
            ),
            (7, 3, 3)
        );
        assert!(registry.take_generated_feedback().is_empty());
        // A hand-off is no deopt: nothing is counted or drained.
        assert!(
            registry
                .generated_exit_state(302, 8, NativeFrameKind::Optimizing, false)
                .is_some()
        );
        assert!(registry.take_generated_feedback().is_empty());
        assert!(
            registry
                .generated_exit_state(302, 8, NativeFrameKind::Optimizing, true)
                .is_some()
        );
        let feedback = registry.take_generated_feedback();
        assert_eq!(feedback.len(), 1);
        assert_eq!((feedback[0].function_id, feedback[0].deopts), (8, 1));
        assert_eq!(registry.counting_generations.len(), 1);
        registry
            .generated_exit_state(302, 8, NativeFrameKind::Optimizing, true)
            .unwrap();
        let feedback = registry.take_generated_feedback();
        assert_eq!(feedback.len(), 1);
        assert_eq!((feedback[0].function_id, feedback[0].deopts), (8, 1));
        assert_eq!(registry.counting_generations.len(), 1);
        // Unlinked generations leave the watch list once drained.
        let _ = registry.invalidate_all();
        let _ = registry.take_generated_feedback();
        assert!(registry.counting_generations.is_empty());
        // A frame can still report a deopt after its generation was unlinked.
        let exit = registry
            .generated_exit_state(301, 7, NativeFrameKind::Baseline, true)
            .unwrap();
        assert!(!exit.linked);
        let late = registry.take_generated_feedback();
        assert_eq!(late.len(), 1);
        assert_eq!(
            (late[0].entries, late[0].returns, late[0].deopts),
            (0, 0, 1)
        );
        assert!(registry.counting_generations.is_empty());
        assert!(registry.take_generated_feedback().is_empty());
    }

    #[test]
    fn stable_function_entry_switches_tiers_without_invalidating_callers() {
        let mut registry = JitCodeRegistry::new_boxed();
        let baseline: Arc<dyn JitFunctionCode> = Arc::new(GeneratedFakeCode {
            id: 101,
            function_id: 7,
            tier: NativeFrameKind::Baseline,
        });
        let optimizing: Arc<dyn JitFunctionCode> = Arc::new(GeneratedFakeCode {
            id: 102,
            function_id: 7,
            tier: NativeFrameKind::Optimizing,
        });
        let caller: Arc<dyn JitFunctionCode> = Arc::new(GeneratedFakeCode {
            id: 201,
            function_id: 8,
            tier: NativeFrameKind::Baseline,
        });

        assert!(registry.published_function_entry(7).is_none());
        assert!(
            registry
                .register_generation(101, baseline, 2, 9, Some(1), Box::new([]),)
                .is_ok()
        );
        assert_eq!(
            registry
                .published_function_entry(7)
                .unwrap()
                .1
                .code_object_id,
            101
        );
        assert!(
            registry
                .register_generation(201, caller, 2, 12, Some(1), Box::new([]),)
                .is_ok()
        );
        let stable_addr = std::ptr::from_ref(registry.function_entry_cells.get(7).unwrap()) as u64;
        assert_eq!(
            registry
                .function_entry_cells
                .get(7)
                .unwrap()
                .current_generation(),
            registry.entry_cell_addr(101).unwrap()
        );

        assert!(
            registry
                .register_generation(102, optimizing, 2, 9, Some(1), Box::new([]),)
                .is_ok()
        );
        assert_eq!(
            registry
                .published_function_entry(7)
                .unwrap()
                .1
                .code_object_id,
            102
        );
        assert_eq!(
            std::ptr::from_ref(registry.function_entry_cells.get(7).unwrap()) as u64,
            stable_addr,
            "promotion must preserve the caller-baked function-cell address"
        );
        assert_eq!(
            registry
                .function_entry_cells
                .get(7)
                .unwrap()
                .current_generation(),
            registry.entry_cell_addr(102).unwrap(),
            "optimizing tier becomes the published target"
        );
        // SAFETY: generation cells are stable for the registry lifetime.
        let optimizing_cell =
            unsafe { &*(registry.entry_cell_addr(102).unwrap() as *const CodeEntryCell) };
        assert_eq!(
            registry.function_entry_cells.get(7).unwrap().register_count,
            9
        );
        assert_eq!(optimizing_cell.native_frame_header.register_count, 9);

        assert_eq!(registry.invalidate_code_object(102), vec![7]);
        assert_eq!(
            registry
                .published_function_entry(7)
                .unwrap()
                .1
                .code_object_id,
            101
        );
        assert_eq!(
            registry
                .function_entry_cells
                .get(7)
                .unwrap()
                .current_generation(),
            registry.entry_cell_addr(101).unwrap(),
            "invalidating the optimizer republishes the installed baseline"
        );
        assert_eq!(
            registry.codes[&201].state,
            CodeLifetimeState::Installed,
            "callee tier changes must not invalidate generated callers"
        );

        let optimizing_refresh: Arc<dyn JitFunctionCode> = Arc::new(GeneratedFakeCode {
            id: 103,
            function_id: 7,
            tier: NativeFrameKind::Optimizing,
        });
        assert!(
            registry
                .register_generation(103, optimizing_refresh, 2, 9, Some(1), Box::new([]),)
                .is_ok()
        );
        assert_eq!(registry.invalidate_code_object(101), vec![7]);
        assert_eq!(
            registry
                .function_entry_cells
                .get(7)
                .unwrap()
                .current_generation(),
            registry.entry_cell_addr(103).unwrap(),
            "refreshing baseline must preserve the independent optimizing generation"
        );
        assert_eq!(
            registry
                .published_function_entry(7)
                .unwrap()
                .1
                .code_object_id,
            103
        );
        assert_eq!(registry.invalidate_function(7), vec![7]);
        registry.retire_unreferenced(&[]);
        let (function, destination) = registry.published_function_entry(7).unwrap();
        assert_eq!(std::ptr::from_ref(function) as u64, stable_addr);
        assert_eq!(destination.code_object_id, 0);
        assert_eq!(
            destination.native_frame_header.kind,
            NativeFrameKind::Interpreter
        );
        assert_ne!(
            destination
                .entry_addr
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
        assert!(
            registry.entry_cell_addr(103).is_some(),
            "retired cells remain owned tombstones"
        );
    }

    #[test]
    fn invalidating_source_unlinks_both_tiers_and_all_spliced_callers_only() {
        let mut registry = JitCodeRegistry::new_boxed();
        for (id, fid, tier, spliced) in [
            (301, 7, NativeFrameKind::Baseline, vec![]),
            (302, 7, NativeFrameKind::Optimizing, vec![]),
            (303, 10, NativeFrameKind::Optimizing, vec![7]),
            (304, 11, NativeFrameKind::Baseline, vec![7]),
            (305, 12, NativeFrameKind::Optimizing, vec![]),
        ] {
            let code: Arc<dyn JitFunctionCode> = Arc::new(SplicedFakeCode {
                source: GeneratedFakeCode {
                    id,
                    function_id: fid,
                    tier,
                },
                spliced: spliced.into_boxed_slice(),
                records: Box::default(),
            });
            assert!(
                registry
                    .register_generation(id, code, 1, 4, Some(1), Box::new([]),)
                    .is_ok()
            );
        }
        let stable_source =
            std::ptr::from_ref(registry.function_entry_cells.get(7).unwrap()) as u64;
        let ordinary_destination = registry
            .function_entry_cells
            .get(12)
            .unwrap()
            .current_generation();
        assert_eq!(registry.invalidate_function(7), [7, 10, 11]);
        for id in 301..=304 {
            assert!(!registry.is_current_generation(id));
            assert_eq!(registry.codes[&id].state, CodeLifetimeState::Invalid);
            assert!(
                registry.codes[&id].code.safepoint_count() == 0,
                "splices without deopt or safepoint records still invalidate"
            );
        }
        for fid in [7, 10, 11] {
            let (_, destination) = registry.published_function_entry(fid).unwrap();
            assert_eq!(destination.code_object_id, 0);
            assert_eq!(
                destination.native_frame_header.kind,
                NativeFrameKind::Interpreter
            );
        }
        assert_eq!(
            std::ptr::from_ref(registry.function_entry_cells.get(7).unwrap()) as u64,
            stable_source,
            "ordinary callers retain the permanent source entry address"
        );
        assert!(registry.is_current_generation(305));
        assert_eq!(
            registry
                .function_entry_cells
                .get(12)
                .unwrap()
                .current_generation(),
            ordinary_destination
        );
    }

    #[test]
    fn same_tier_replacement_cannot_resurrect_old_code_and_keeps_active_roots() {
        let mut registry = JitCodeRegistry::new_boxed();
        let baseline: Arc<dyn JitFunctionCode> = Arc::new(GeneratedFakeCode {
            id: 601,
            function_id: 7,
            tier: NativeFrameKind::Baseline,
        });
        assert!(
            registry
                .register_generation(601, baseline, 0, 1, Some(1), Box::new([]),)
                .is_ok()
        );
        let old: Arc<dyn JitFunctionCode> = Arc::new(SplicedFakeCode {
            source: GeneratedFakeCode {
                id: 602,
                function_id: 7,
                tier: NativeFrameKind::Optimizing,
            },
            spliced: Box::default(),
            records: Box::new([SafepointRecord::window(9, NO_FRAME_STATE)]),
        });
        assert!(
            registry
                .register_generation(602, old.clone(), 0, 1, Some(1), Box::new([]),)
                .is_ok()
        );
        let cell_addr = registry.entry_cell_addr(602).unwrap();
        // SAFETY: cells are boxed permanent registry records, even after unlink.
        let cell = unsafe { &*(cell_addr as *const CodeEntryCell) };
        let lease = cell.try_acquire().unwrap();
        let newest: Arc<dyn JitFunctionCode> = Arc::new(GeneratedFakeCode {
            id: 603,
            function_id: 7,
            tier: NativeFrameKind::Optimizing,
        });
        assert!(
            registry
                .register_generation(603, newest, 0, 1, Some(1), Box::new([]),)
                .is_ok()
        );
        assert_eq!(registry.codes[&602].state, CodeLifetimeState::Invalid);
        assert!(!registry.is_current_for_entry(old.as_ref()));
        assert_eq!(registry.codes[&603].state, CodeLifetimeState::Installed);
        assert_eq!(
            registry
                .published_function_entry(7)
                .unwrap()
                .1
                .code_object_id,
            603
        );
        assert!(
            cell.try_acquire().is_none(),
            "no new entry into superseded code"
        );
        drop(old);
        assert_eq!(
            registry.retire_unreferenced(&[]),
            0,
            "active code retains exact roots"
        );
        assert!(registry.safepoint_record(602, 9).is_some());
        assert_eq!(registry.invalidate_code_object(603), [7]);
        assert_eq!(
            registry
                .published_function_entry(7)
                .unwrap()
                .1
                .code_object_id,
            601,
            "fallback selects the independent baseline, never the superseded optimizer"
        );
        assert!(registry.is_current_generation(601));
        drop(lease);
        assert_eq!(registry.retire_unreferenced(&[]), 2);
        assert!(registry.safepoint_record(602, 9).is_none());
        assert_eq!(
            registry
                .published_function_entry(7)
                .unwrap()
                .1
                .code_object_id,
            601
        );
    }

    #[test]
    fn rejected_same_tier_replacement_preserves_previous_publication() {
        let mut registry = JitCodeRegistry::new_boxed();
        let account = otter_resource::ResourceAccount::new(
            otter_resource::ResourceLimits::builder()
                .limit(
                    otter_resource::ResourceClass::GeneratedCodeBytes,
                    4 + std::mem::size_of::<CodeEntryCell>() as u64,
                )
                .build(),
        );
        registry.set_account(account);
        let old: Arc<dyn JitFunctionCode> = Arc::new(GeneratedFakeCode {
            id: 701,
            function_id: 7,
            tier: NativeFrameKind::Optimizing,
        });
        assert!(
            registry
                .register_generation(701, old.clone(), 0, 1, Some(1), Box::new([]),)
                .is_ok()
        );
        let rejected: Arc<dyn JitFunctionCode> = Arc::new(GeneratedFakeCode {
            id: 702,
            function_id: 7,
            tier: NativeFrameKind::Optimizing,
        });
        assert!(
            !registry
                .register_generation(702, rejected, 0, 1, Some(1), Box::new([]),)
                .is_ok()
        );
        assert!(registry.is_current_for_entry(old.as_ref()));
        assert!(!registry.codes.contains_key(&702));
        assert!(!registry.entry_cells.contains_key(&702));
        assert_eq!(
            registry
                .published_function_entry(7)
                .unwrap()
                .1
                .code_object_id,
            701
        );
    }

    #[test]
    fn osr_entry_total_survives_replacement_unlink_and_retirement() {
        let mut registry = JitCodeRegistry::new_boxed();
        for (id, entries, expected) in [(1, 5, 5), (2, 12, 17), (3, u64::MAX, u64::MAX)] {
            let code = Arc::new(GeneratedFakeCode {
                id,
                function_id: 7,
                tier: NativeFrameKind::Baseline,
            });
            registry
                .register_generation(id, code, 0, 1, None, Box::new([]))
                .unwrap();
            registry.entry_cells[&id]
                .cell
                .generated_entries
                .set(entries);
            assert_eq!(registry.counted_entries(7), expected);
            let _ = registry.take_generated_feedback();
            registry.retire_unreferenced(&[]);
            assert_eq!(registry.counted_entries(7), expected);
            assert_eq!(registry.counted_entries(8), 0);
            if id == 2 {
                assert_eq!(registry.invalidate_code_object(id), [7]);
                assert!(registry.invalidate_code_object(id).is_empty());
                assert_eq!(registry.counted_entries(7), expected);
            }
        }
    }

    #[derive(Debug)]
    struct SizedCode {
        source: GeneratedFakeCode,
        retained: u64,
    }

    impl JitFunctionCode for SizedCode {
        fn metadata(&self) -> CodeObjectMetadata {
            self.source.metadata()
        }
        fn native_frame_kind(&self) -> NativeFrameKind {
            self.source.native_frame_kind()
        }
        fn code_len(&self) -> usize {
            self.source.code_len()
        }
        fn entry_addr(&self) -> Option<usize> {
            self.source.entry_addr()
        }
        fn retained_bytes(&self) -> u64 {
            self.retained
        }
    }

    #[test]
    fn pressure_prefers_inactive_fallbacks_and_preserves_dispatch() {
        let mut registry = JitCodeRegistry::new_boxed();
        let mib = 1024 * 1024;
        // Each publication is cheaper than the cap. The last crosses the
        // watermark. Two Graph entries now have redundant baseline bodies.
        for (id, fid, size) in [
            (1, 1, 10),
            (2, 2, 10),
            (3, 3, 6),
            (4, 3, 4),
            (5, 4, 20),
            (6, 1, 10),
        ] {
            assert_eq!(registry.pressure_batch_bytes(), None);
            let tier = if id == 4 || id == 6 {
                NativeFrameKind::Optimizing
            } else {
                NativeFrameKind::Baseline
            };
            let code = Arc::new(SizedCode {
                source: GeneratedFakeCode {
                    id,
                    function_id: fid,
                    tier,
                },
                retained: size * mib,
            });
            registry
                .register_generation(id, code, 0, 1, None, Box::new([]))
                .unwrap();
        }
        let before = registry.available_code_bytes();
        let batch = registry.pressure_batch_bytes().unwrap();
        assert!(batch < 10 * mib && batch > 6 * mib);
        assert_eq!(
            registry.unlink_pressure_batch(batch, |fid| fid == 2),
            [1, 3]
        );
        assert_eq!(registry.available_code_bytes(), before);
        assert_eq!(registry.retire_unreferenced(&[1, 3]), 0);
        assert_eq!(registry.retire_unreferenced(&[]), 2);
        assert_eq!(registry.available_code_bytes(), before + 16 * mib);
        assert_eq!(registry.pressure_batch_bytes(), None);
        assert_eq!(registry.installed[&1], [0, 6]);
        assert_eq!(registry.installed[&2], [2, 0]);
        assert_eq!(registry.installed[&3], [0, 4]);
        assert_eq!(registry.installed[&4], [5, 0]);
        assert_eq!(
            registry
                .published_function_entry(3)
                .unwrap()
                .1
                .code_object_id,
            4
        );
        assert_eq!(
            registry
                .published_function_entry(1)
                .unwrap()
                .1
                .code_object_id,
            6
        );
        // No fallbacks remain. The oldest eligible function loses its entry.
        assert_eq!(registry.unlink_pressure_batch(1, |fid| fid == 2), [3]);
        let (function, current) = registry.published_function_entry(3).unwrap();
        assert!(std::ptr::eq(current, function.interpreter_destination()));
        assert!(registry.entry_cell_addr(3).is_some());
        assert!(registry.entry_cell_addr(4).is_some());
    }

    #[test]
    fn source_work_admission_accounts_active_invalid_mappings_and_host_headroom() {
        let mut registry = JitCodeRegistry::new_boxed();
        let cap = crate::tier_policy::JIT_CODE_RESOURCE_LIMIT_BYTES;
        let entry_bytes = std::mem::size_of::<CodeEntryCell>() as u64;
        let active: Arc<dyn JitFunctionCode> = Arc::new(SizedCode {
            source: GeneratedFakeCode {
                id: 801,
                function_id: 7,
                tier: NativeFrameKind::Baseline,
            },
            retained: cap - entry_bytes - 4,
        });
        assert!(
            registry
                .register_generation(801, active.clone(), 0, 1, None, Box::new([]),)
                .is_ok()
        );
        assert_eq!(registry.available_code_bytes(), 4);
        registry.invalidate_code_object(801);
        assert_eq!(
            registry.available_code_bytes(),
            4,
            "invalid active mapping is still charged"
        );
        let replacement: Arc<dyn JitFunctionCode> = Arc::new(SizedCode {
            source: GeneratedFakeCode {
                id: 802,
                function_id: 7,
                tier: NativeFrameKind::Baseline,
            },
            retained: 8,
        });
        assert!(
            !registry
                .register_generation(802, replacement.clone(), 0, 1, None, Box::new([]),)
                .is_ok()
        );
        assert_eq!(
            registry.retire_unreferenced(&[]),
            0,
            "active lease retains the mapping"
        );
        drop(active);
        assert_eq!(registry.retire_unreferenced(&[]), 1);
        assert_eq!(
            registry.available_code_bytes(),
            cap - entry_bytes,
            "retired tombstone stays charged"
        );
        assert!(
            registry
                .register_generation(802, replacement, 0, 1, None, Box::new([]),)
                .is_ok()
        );
        assert_eq!(registry.available_code_bytes(), cap - 8 - 2 * entry_bytes);

        let mut limited = JitCodeRegistry::new_boxed();
        let account = otter_resource::ResourceAccount::new(
            otter_resource::ResourceLimits::builder()
                .limit(
                    otter_resource::ResourceClass::GeneratedCodeBytes,
                    12 + entry_bytes,
                )
                .build(),
        );
        limited.set_account(account.clone());
        assert_eq!(limited.available_code_bytes(), 12 + entry_bytes);
        let code: Arc<dyn JitFunctionCode> = Arc::new(GeneratedFakeCode {
            id: 803,
            function_id: 8,
            tier: NativeFrameKind::Baseline,
        });
        assert!(
            limited
                .register_generation(803, code.clone(), 0, 1, None, Box::new([]),)
                .is_ok()
        );
        limited.invalidate_code_object(803);
        assert_eq!(limited.available_code_bytes(), 8);
        assert_eq!(
            account
                .snapshot()
                .get(otter_resource::ResourceClass::GeneratedCodeBytes)
                .current(),
            4 + entry_bytes
        );
        drop(code);
        assert_eq!(limited.retire_unreferenced(&[]), 1);
        assert_eq!(limited.available_code_bytes(), 12);
    }

    #[test]
    fn source_work_finalized_payload_refusal_reports_full_demand_and_rolls_back() {
        let mut registry = JitCodeRegistry::new_boxed();
        let dependency = CodeDependency::epoch(CodeDependencyKind::Protector, 1, 0);
        let code = fake_code(811, vec![dependency]);
        let roots = Box::new([crate::jit_roots::CompilationRoot::CalleeIdentity(Arc::new(
            crate::jit_roots::CalleeIdentityCell::new(),
        ))]);
        let required = JitCodeRegistry::retained_admission_bytes(code.as_ref(), &roots[..]);
        assert!(required > code.retained_bytes());
        let account = otter_resource::ResourceAccount::new(
            otter_resource::ResourceLimits::builder()
                .limit(
                    otter_resource::ResourceClass::GeneratedCodeBytes,
                    required - 1,
                )
                .build(),
        );
        registry.set_account(account.clone());
        let function = crate::executable::CodeBlock::jit_test_stub(0, 0, 1, &[], &[]);
        assert_eq!(
            registry.install_compiled(811, code, &function, None, roots),
            Err(JitInstallError::ResourceBudget {
                required_bytes: required
            })
        );
        assert!(registry.codes.is_empty());
        assert!(registry.entry_cells.is_empty());
        assert_eq!(
            account
                .snapshot()
                .get(otter_resource::ResourceClass::GeneratedCodeBytes)
                .current(),
            0,
            "mapping lease must roll back when persistent entry reservation fails"
        );
        let wrong_function = crate::executable::CodeBlock::jit_test_stub(7, 0, 1, &[], &[]);
        assert_eq!(
            registry.install_compiled(
                812,
                fake_code(812, vec![]),
                &wrong_function,
                None,
                Box::new([])
            ),
            Err(JitInstallError::InvalidCode)
        );
    }

    fn fake_code(id: u64, dependencies: Vec<CodeDependency>) -> Arc<dyn JitFunctionCode> {
        Arc::new(FakeCode {
            id,
            records: Vec::new(),
            dependencies: dependencies.into_boxed_slice(),
        })
    }

    #[test]
    fn generated_code_bytes_are_charged_limited_and_released() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let code = fake_code(61, Vec::new());
        let per_object = code.retained_bytes();
        let account = otter_resource::ResourceAccount::new(
            otter_resource::ResourceLimits::builder()
                .limit(
                    otter_resource::ResourceClass::GeneratedCodeBytes,
                    per_object,
                )
                .build(),
        );
        interp
            .set_resource_account(account.clone())
            .expect("an idle interpreter installs against any budget");

        assert!(interp.jit_code_registry.register(61, code).is_ok());
        let entry = *account
            .snapshot()
            .get(otter_resource::ResourceClass::GeneratedCodeBytes);
        assert_eq!(entry.current(), per_object);

        // The budget is exhausted: the next install declines without side
        // effects and the rejection is visible on the ledger.
        assert!(
            !interp
                .jit_code_registry
                .register(62, fake_code(62, Vec::new()))
                .is_ok()
        );
        assert!(!interp.jit_code_registry.codes.contains_key(&62));
        let entry = *account
            .snapshot()
            .get(otter_resource::ResourceClass::GeneratedCodeBytes);
        assert_eq!(entry.current(), per_object);
        assert_eq!(entry.rejections(), 1);

        // Physical retirement releases the charge with the object.
        interp.jit_code_registry.invalidate_code_object(61);
        interp.jit_code_registry.retire_unreferenced(&[]);
        assert!(!interp.jit_code_registry.codes.contains_key(&61));
        let entry = *account
            .snapshot()
            .get(otter_resource::ResourceClass::GeneratedCodeBytes);
        assert_eq!(entry.current(), 0);

        // With the charge released the registry admits new code again.
        assert!(
            interp
                .jit_code_registry
                .register(63, fake_code(63, Vec::new()))
                .is_ok()
        );
    }

    #[test]
    fn protector_bump_invalidates_only_stale_matching_dependencies() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let protector = CodeDependency::epoch(
            CodeDependencyKind::Protector,
            ARRAY_INDEX_ACCESSOR_PROTECTOR_IDENTITY,
            0,
        );
        assert!(
            interp
                .jit_code_registry
                .register(21, fake_code(21, vec![protector]))
                .is_ok()
        );
        assert!(
            interp
                .jit_code_registry
                .register(22, fake_code(22, Vec::new()))
                .is_ok()
        );
        assert!(
            interp
                .jit_code_registry
                .register(
                    23,
                    fake_code(
                        23,
                        vec![CodeDependency::epoch(
                            CodeDependencyKind::Protector,
                            ARRAY_INDEX_ACCESSOR_PROTECTOR_IDENTITY + 1,
                            0,
                        )],
                    ),
                )
                .is_ok()
        );

        interp.activate_array_index_accessor_protector();

        assert_eq!(
            interp.jit_code_registry.codes[&21].state,
            CodeLifetimeState::Invalid
        );
        assert_eq!(
            interp.jit_code_registry.codes[&22].state,
            CodeLifetimeState::Installed
        );
        assert_eq!(
            interp.jit_code_registry.codes[&23].state,
            CodeLifetimeState::Installed
        );
        assert!(
            !interp
                .jit_code_registry
                .is_current_for_entry(interp.jit_code_registry.codes[&21].code.as_ref())
        );

        let current = CodeDependency::epoch(
            CodeDependencyKind::Protector,
            ARRAY_INDEX_ACCESSOR_PROTECTOR_IDENTITY,
            interp.array_index_accessor_protector_epoch(),
        );
        assert!(
            interp
                .jit_code_registry
                .register(24, fake_code(24, vec![current]))
                .is_ok()
        );
        interp.jit_code_registry.invalidate_dependents(
            CodeDependencyKind::Protector,
            ARRAY_INDEX_ACCESSOR_PROTECTOR_IDENTITY,
            interp.array_index_accessor_protector_epoch(),
        );
        assert_eq!(
            interp.jit_code_registry.codes[&24].state,
            CodeLifetimeState::Installed
        );
        assert!(
            interp
                .jit_code_registry
                .is_current_for_entry(interp.jit_code_registry.codes[&24].code.as_ref())
        );
    }

    #[test]
    fn array_index_accessor_protector_epoch_advances_once() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        assert!(!interp.array_index_accessor_protector);
        assert_eq!(interp.array_index_accessor_protector_epoch(), 0);

        interp.activate_array_index_accessor_protector();
        assert!(interp.array_index_accessor_protector);
        assert_eq!(interp.array_index_accessor_protector_epoch(), 1);
        assert_eq!(interp.array_index_accessor_protector_epoch(), 1);

        interp.activate_array_index_accessor_protector();
        assert!(interp.array_index_accessor_protector);
        assert_eq!(interp.array_index_accessor_protector_epoch(), 1);
    }

    #[test]
    fn register_requires_exact_current_dependency_epoch() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        interp.activate_array_index_accessor_protector();

        for (id, expected) in [(31, 0), (32, 2)] {
            let dependency = CodeDependency::epoch(
                CodeDependencyKind::Protector,
                ARRAY_INDEX_ACCESSOR_PROTECTOR_IDENTITY,
                expected,
            );
            assert!(
                !interp
                    .jit_code_registry
                    .register(id, fake_code(id, vec![dependency]))
                    .is_ok()
            );
            assert!(!interp.jit_code_registry.codes.contains_key(&id));
        }

        let current = CodeDependency::epoch(
            CodeDependencyKind::Protector,
            ARRAY_INDEX_ACCESSOR_PROTECTOR_IDENTITY,
            1,
        );
        assert!(
            interp
                .jit_code_registry
                .register(33, fake_code(33, vec![current]))
                .is_ok()
        );
    }
}
