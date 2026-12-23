//! Construct an interpreter from an isolate snapshot instead of
//! running the bootstrap.
//!
//! # Contents
//! Restore heap pages, interpreter roots, code directories and keyed state.
//!
//! The restore is the mirror of `snapshot::IsolateSnapshot`'s three
//! parts: put the old-space pages back (relocated), write the fixed
//! root walk's handles into a shell interpreter, and replay the keyed
//! side state — atoms, global lexicals, registered symbols, dynamic-native
//! closures, regexp and array records by body handle. What
//! is neither pages nor roots nor keyed state is a cache, and caches
//! start empty: shape identities, transitions and provisional descendants
//! rebuild from the restored bodies, while source-to-state associations
//! refill on demand. Realm intrinsics, iterator prototypes, and function-kind
//! prototypes are installed from captured, relocated roots without
//! allocating against the restored heap.
//!
//! # Invariants
//!
//! - A snapshot comes from this process, or from the startup image this
//!   executable carries: static native entries then move by the image
//!   slide, and the image names no dynamic closure. In process, admitted
//!   bytecode is shared by `Arc` and dynamic closures are Arc-clones at
//!   their captured host-ref indices.
//! - Object roots and keyed handles must match their expected body type
//!   after relocation, before they are installed in the interpreter.
//! - Captured offsets select VM-specific repairs after keyed state is installed.
//! - Weak collections, `WeakRef`s and `FinalizationRegistry`s rejoin the
//!   collector's weak registries before anything can collect.
//! - Host payloads are severed; the host's run services give the declared
//!   bootstrap host objects fresh ones.
//! - The supplied account holds the image byte charge during VM reconstruction,
//!   including code admission, and releases it on every return.
//! - Each restored code directory owns private atom IDs. Function slots
//!   start empty. Headers restore compiled lazy bodies' entry layouts before
//!   their first call, including when their chunks remain dormant.
//!   IC shapes and validity cells never refer to the donor's heap.
//! - The fixed root walk must consume exactly the captured sequence;
//!   a length mismatch is a layout drift between capture and restore
//!   builds and panics rather than mis-rooting.
//! - Array own-element eligibility is refreshed after sidecar descriptors are
//!   reconstructed, after the earlier page relocation has refreshed slab bases.
//!
//! # See also
//!
//! - `crate::snapshot` — the capture half.
//! - `otter-gc/src/heap_image.rs` — the unsafe low-level page operation whose
//!   capture provenance this safe wrapper establishes.

use crate::snapshot::IsolateSnapshot;
use crate::{Interpreter, object, symbol::SymbolRegistry};
use otter_gc::ImageOffset;

/// Consume the same typed positions as capture. Stop installing handles on
/// the first invalid body and discard the incomplete isolate.
struct RestoreRoots<'a> {
    heap: &'a otter_gc::GcHeap,
    relocation: &'a otter_gc::Relocation,
    roots: std::slice::Iter<'a, ImageOffset>,
    error: Option<otter_gc::ImageError>,
}

impl crate::gc_trace::HandlePass for RestoreRoots<'_> {
    const INCLUDE_EMPTY: bool = true;

    fn handle<T: otter_gc::SafeTraceable>(&mut self, cell: &std::cell::Cell<otter_gc::Gc<T>>) {
        if self.error.is_some() {
            return;
        }
        let captured = *self.roots.next().expect("restore walk longer than capture");
        if captured.is_null() {
            cell.set(otter_gc::Gc::null());
        } else {
            match self.relocation.handle(self.heap, captured) {
                Ok(handle) => cell.set(handle),
                Err(error) => self.error = Some(error),
            }
        }
    }
}

fn relocate_object_roots<const N: usize>(
    heap: &otter_gc::GcHeap,
    relocation: &otter_gc::Relocation,
    captured_roots: &[ImageOffset; N],
) -> Result<[Option<object::JsObject>; N], otter_gc::ImageError> {
    let mut restored = [None; N];
    for (slot, captured) in restored.iter_mut().zip(captured_roots.iter().copied()) {
        if captured.is_null() {
            continue;
        }
        *slot = Some(relocation.handle(heap, captured)?);
    }
    Ok(restored)
}

impl Interpreter {
    /// Build an interpreter from `snapshot` without running the
    /// bootstrap.
    ///
    /// # Errors
    /// Propagates page, heap and resource admission errors. The supplied account
    /// owns every fresh restored execution table and directory allocation.
    pub fn from_isolate_snapshot(
        snapshot: &IsolateSnapshot,
        account: &otter_resource::ResourceAccount,
    ) -> Result<Self, otter_gc::ImageError> {
        Self::from_isolate_snapshot_capped(snapshot, 0, account)
    }

    /// [`Self::from_isolate_snapshot`] with a heap cap (`0` =
    /// unlimited), for hosts that bound per-isolate memory — the
    /// test262 runner caps every test at 512 MiB.
    ///
    /// # Errors
    /// Propagates [`otter_gc::ImageError`] from the page restore.
    pub fn from_isolate_snapshot_capped(
        snapshot: &IsolateSnapshot,
        max_heap_bytes: u64,
        account: &otter_resource::ResourceAccount,
    ) -> Result<Self, otter_gc::ImageError> {
        let dynamic_natives = &snapshot.dynamic_natives;
        let snapshot = &snapshot.data;
        // Limit concurrent image work independently of retained storage and
        // guest fuel. Keep the lease until the entire VM is ready or fails.
        let _restore = account.reserve_exact(
            otter_resource::ResourceClass::SnapshotRestoreBytes,
            snapshot.heap_image_bytes(),
        )?;
        // Admit code before touching heap pages or the process-wide shape floor.
        // No externally visible owner is published if any fresh table refuses.
        let mut names = crate::property_atom::NameInterner::from_snapshot(
            &snapshot.atom_names,
            snapshot.symbol_atoms,
        );
        let code_space = snapshot.code_space.restore(&mut names, account)?;
        let mut gc_heap = otter_gc::GcHeap::with_max_heap_bytes(max_heap_bytes)?;
        gc_heap.set_external_bytes_account(account)?;
        object::register_gc_traceables(&mut gc_heap);
        // SAFETY: `IsolateSnapshot` has no public constructor or mutable raw
        // fields; it is produced by this VM's capture, or decoded under
        // `IsolateSnapshot::decode`'s contract from bytes this executable
        // wrote.
        // The trace/sever registrations above are the same registrations used
        // by the source interpreter.
        let relocation = unsafe { gc_heap.restore_old_space(&snapshot.image) }?;
        // Give every copied matcher cell an owned program reference before
        // any fallible root repair could drop the heap.
        for (raw, pattern) in &snapshot.regexp_payloads {
            let cell = relocation
                .handle::<crate::regexp::RegExpPatternBody>(&gc_heap, *raw)
                .expect("captured regexp pattern cell");
            gc_heap.with_payload(cell, |cell| cell.rebuild_after_restore(pattern));
        }
        use crate::iterator_state::IteratorPrototypes;
        let iterator_prototype_roots =
            relocate_object_roots(&gc_heap, &relocation, &snapshot.iterator_prototype_roots)?
                .map(|object| object.unwrap_or_else(object::JsObject::null));
        let function_kind_prototypes =
            crate::function_kind::FunctionKindPrototypes::from_snapshot_roots(
                relocate_object_roots(
                    &gc_heap,
                    &relocation,
                    &snapshot.function_kind_prototype_roots,
                )?,
            );
        // No shell construction above mints object shapes. Publish the donor's
        // id floor only after page admission succeeds so a failed restore has
        // no process-global side effect, and before any later code can mint a
        // shape that would collide with restored bodies.
        object::bump_next_shape_id_to(snapshot.next_shape_id);
        // Static entry points share their captured indices; a startup image
        // read in another process already moved them by the image slide.
        gc_heap.restore_external_refs(&snapshot.external_refs);

        // Keyed side state uses the same atom ids as the admitted directory.
        let shape_runtime = object::ShapeRuntime::restored_shell(&mut gc_heap, names);

        let jit_code_registry = crate::jit_registry::JitCodeRegistry::new_boxed();
        let compile_shared = std::sync::Arc::new(crate::compile_shared::CompileShared::new(
            jit_code_registry.entry_directory(),
        ));
        let mut interp = Self {
            math_random_state: None,
            local_time_zone: crate::date::LocalTimeZone::default(),
            template_objects: rustc_hash::FxHashMap::default(),
            mutator: crate::mutator_owned::MutatorToken::new(),
            compile_shared,
            number_strings: crate::string::number_strings::NumberStrings::empty(),
            regexp_match_shape: crate::object::ShapeHandle::null(),
            pending_error_detail: std::cell::RefCell::new(None),
            handle_arena: crate::handles::HandleArena::new(),
            host_atoms: crate::HostAtomInterner::new(),
            object_layout_cache: crate::object_layout_cache::ObjectLayoutCache::default(),
            json_stringify_capacity_hint: 0,
            json_member_cache: Default::default(),
            descriptor_inputs: Default::default(),
            external_memory_adjustment: None,
            array_index_accessor_protector: false,
            array_buffer_detach_protector: false,
            typed_array_length_protector: false,
            array_species_default: std::cell::Cell::new(
                crate::array_prototype::ArraySpeciesState::Unknown,
            ),
            preparing_stack_trace: false,
            array_index_accessor_protector_epoch: 0,
            interrupt: {
                let interrupt = crate::InterruptFlag::new();
                interrupt.arm_fuel(Self::JIT_BACKEDGE_POLL_BATCH);
                interrupt
            },
            atomics_wait_agent: crate::atomics_wait::WaitAgent::new(),
            jit_backedge_fuel_window: Self::JIT_BACKEDGE_POLL_BATCH,
            gc_heap,
            code_space,
            code_eviction_high_water_bytes: Self::DEFAULT_CODE_EVICTION_HIGH_WATER_BYTES,
            code_eviction_trigger_bytes: Self::DEFAULT_CODE_EVICTION_HIGH_WATER_BYTES,
            code_eviction_stats: crate::CodeEvictionStats::default(),
            property_cache: crate::property_cache::PropertyActionCache::default(),
            realm_context: None,
            shape_runtime,
            simple_constructor_absence: rustc_hash::FxHashMap::default(),
            function_constructor_layouts: rustc_hash::FxHashMap::default(),
            arguments_shape_cache: rustc_hash::FxHashMap::default(),
            dynamic_functions: Default::default(),
            builtin_tag_atoms: [crate::property_atom::AtomId::NONE;
                crate::object_string_tag::BUILTIN_TAG_COUNT],
            max_stack_depth: crate::DEFAULT_MAX_STACK_DEPTH,
            sync_reentry_depth: 0,
            allow_blocking_atomics_wait: false,
            microtasks: crate::MicrotaskQueue::new(),
            module_environments: std::collections::HashMap::new(),
            host_module_env_cache: std::collections::HashMap::new(),
            module_init_closures: std::collections::HashMap::new(),
            global_lexical_load_ic: rustc_hash::FxHashMap::default(),
            global_object_load_ic: rustc_hash::FxHashMap::default(),
            module_hoisted: std::collections::HashSet::new(),
            module_evaluation_depth: 0,
            module_resolution_cache: std::collections::HashMap::new(),
            module_records: std::collections::HashMap::new(),
            next_module_async_order: 0,
            deferred_namespaces: std::collections::HashMap::new(),
            module_namespaces: std::collections::HashMap::new(),
            module_resolved_exports: std::collections::HashMap::new(),
            rejection_tracker: crate::promise_rejection::RejectionTracker::default(),
            jit_hook: None,
            jit_debug: crate::jit_debug::JitDebugState::default(),
            jit_artifacts: crate::jit_artifact::JitArtifactState::default(),
            optimizing_tier_policy: crate::tier_policy::TierPolicy::default(),
            jit_entry_bail_counts: rustc_hash::FxHashMap::default(),
            jit_osr_disabled: rustc_hash::FxHashSet::default(),
            jit_code: rustc_hash::FxHashMap::default(),
            jit_template_osr_fids: rustc_hash::FxHashSet::default(),
            jit_template_compiling: rustc_hash::FxHashSet::default(),
            jit_optimized_code: rustc_hash::FxHashMap::default(),
            jit_optimized_code_cache: None,
            own_slot_cache: crate::object::OwnSlotCache::new(),
            jit_optimized_declined_epoch: rustc_hash::FxHashMap::default(),
            jit_code_cache: None,
            jit_entry_osr_only: rustc_hash::FxHashSet::default(),
            jit_runtime_stats: crate::JitRuntimeStats::default(),
            jit_code_registry,
            caller_owner_cache: std::cell::Cell::new(None),
            jit_compile_queue: crate::jit_compile_queue::OptimizingCompileQueue::default(),
            jit_instanceof_cells: std::cell::RefCell::default(),
            runtime_turn_depth: 0,
            jit_generated_feedback_pending: false,
            jit_next_code_object_id: 1,
            jit_context: None,
            native_stack_floor: None,
            jit_detached_frame: 0,
            work_budget: crate::WorkBudget::default(),
            work_budget_stats: crate::WorkBudgetStats::default(),
            work_budget_telemetry: crate::WorkBudgetTelemetry::default(),
            work_slice_gate: None,
            work_budget_depth: 0,
            work_budget_slice_started_at: None,
            work_budget_clock_due: 0,
            work_budget_elapsed_nanos: 0,
            work_budget_heap_start: None,
            well_known_symbols: crate::symbol::WellKnownSymbols::restored_shell(),
            symbol_registry: SymbolRegistry::new(),
            error_classes: crate::error_classes::ErrorClassRegistry::restored_shell(),
            global_this: crate::gc_trace::RootCell::new(object::JsObject::null()),
            extra_realms: Vec::new(),
            active_realm_id: 0,
            next_realm_id: 1,
            active_realm_is_extra: false,
            eval_hook: None,
            lazy_compile_hook: None,
            lazy_bodies_compiled: 0,
            lazy_body_store: crate::lazy_body_cache::LazyBodyStore::default(),
            owner_cache: std::cell::RefCell::new(crate::execution_context::OwnerCache::new()),
            pending_uncaught_throw: None,
            completed_activation_result: None,
            uncaught_from_promise_rejection: false,
            async_context: crate::gc_trace::RootCell::new(crate::Value::undefined()),
            iteration_anchors: Vec::new(),
            pending_throw_provenance: None,
            resource_account: account.clone(),
            function_user_props: std::collections::HashMap::new(),
            function_prototype_overrides: std::collections::HashMap::new(),
            function_prototype_slots: std::collections::HashMap::new(),
            function_non_extensible: std::collections::HashSet::new(),
            function_deleted_metadata: std::collections::HashSet::new(),
            persistent_roots: crate::persistent_roots::PersistentRoots::new(),
            pending_atomic_waits: Vec::new(),
            intl_fallback_symbol: None,
            typeof_strings: Box::new(
                [const { crate::gc_trace::RootCell::new(crate::Value::undefined()) }; 8],
            ),
            console_sink: crate::console::default_console_sink(),
            timer_scheduler: None,
            host_completion_sink: None,
            promise_rejection_hook: None,
            timer_callbacks: crate::timers::TimerCallbacks::new(),
            dynamic_import_loader: None,
            dynamic_import_registry: crate::dynamic_import::DynamicImportRegistry::new(),
            iterator_prototypes: IteratorPrototypes::new(std::array::from_fn(|i| {
                iterator_prototype_roots[i]
            })),
            default_realm_iterator_prototypes: IteratorPrototypes::new(std::array::from_fn(|i| {
                iterator_prototype_roots[IteratorPrototypes::COUNT + i]
            })),
            function_kind_prototypes,
            cold_frames: crate::cold_frame::ColdFramePool::new(),
            realm_intrinsics: crate::realm_intrinsics::RealmIntrinsics::default(),
            regexp_legacy: crate::regexp_legacy::RegExpLegacyState::default(),
            regex_compile_cache: crate::regexp::RegexCompileCache::default(),
            regex_scratch: std::cell::Cell::default(),
            regexp_offsets: Vec::new(),
            tracer: None,
            cpu_profiler: None,
            host_services: crate::host_services::HostServices::default(),
        };

        interp.jit_code_registry.set_account(account.clone());
        interp.code_space.visit_function_headers(|header, alias| {
            if let Some(record) = alias {
                interp.jit_code_registry.relink_lazy_body(record, header);
            } else {
                interp.jit_code_registry.link_function_header(header, 0);
            }
        });
        // Host events run their callbacks against the realm's host-script
        // context, which a restored isolate never ran a script to set.
        interp.realm_context = snapshot.realm_context_base.and_then(|base| {
            match interp.code_space.resolve_chunk(base) {
                crate::code_space::ChunkResolution::Live {
                    function_base,
                    payload,
                } => Some(crate::ExecutionContext::from_chunk_payload(
                    payload,
                    function_base,
                    std::sync::Arc::clone(&interp.code_space),
                )),
                _ => None,
            }
        });

        // Write the captured fixed roots back through the same walk that
        // collected them, relocated to the restored pages.
        let mut restore = RestoreRoots {
            heap: &interp.gc_heap,
            relocation: &relocation,
            roots: snapshot.fixed_roots.iter(),
            error: None,
        };
        interp.visit_snapshot_roots(&mut restore);
        if let Some(error) = restore.error {
            return Err(error);
        }
        for index in 0..interp.gc_heap.embedder_root_count() {
            let captured = *restore
                .roots
                .next()
                .expect("restore walk longer than capture");
            let restored = if captured.is_null() {
                otter_gc::raw::RawGc::NULL
            } else {
                match index {
                    crate::object::shape_body::NULL_ROOT_SLOT => relocation
                        .handle::<crate::object::ShapeBody>(&interp.gc_heap, captured)?
                        .raw(),
                    crate::string::UNIT_STRINGS_SLOT => relocation
                        .handle::<crate::value_slab::ValueSlabBody>(&interp.gc_heap, captured)?
                        .raw(),
                    _ => return Err(otter_gc::ImageError::DanglingSlot { offset: captured.0 }),
                }
            };
            interp.gc_heap.set_embedder_root(index, restored);
        }
        assert_eq!(restore.roots.len(), 0, "restore walk shorter than capture");
        interp
            .well_known_symbols
            .refresh_from_bodies(&interp.gc_heap);

        // Keyed state: global lexicals, registered symbols and dynamic-native
        // closures.
        for (name, cell, is_const) in &snapshot.global_lexicals {
            let cell = relocation.handle(&interp.gc_heap, *cell)?;
            interp.global_lexicals_mut().insert(
                name.clone(),
                (crate::gc_trace::RootCell::new(cell), *is_const),
            );
        }
        for (key, symbol) in &snapshot.registered_symbols {
            let handle = relocation.handle(&interp.gc_heap, *symbol)?;
            interp
                .symbol_registry
                .restore_entry(key, crate::JsSymbol::from_handle(&interp.gc_heap, handle));
        }
        for (index, payload) in dynamic_natives {
            crate::native_function::install_dynamic_native(&mut interp.gc_heap, *index, payload);
        }
        {
            let heap = &mut interp.gc_heap;
            for (sidecar, record) in &snapshot.array_indexed_records {
                let sidecar =
                    relocation.handle::<crate::array::ArrayExoticSlots>(heap, *sidecar)?;
                heap.with_payload(sidecar, |sidecar| sidecar.restore_indexed_snapshot(record));
            }
        }

        let families = snapshot.bodies.finish_restored_heap(
            &mut interp.gc_heap,
            &relocation,
            snapshot.image_slide,
            &snapshot.children,
        )?;
        std::sync::Arc::get_mut(&mut interp.compile_shared)
            .expect("no compiler thread shares a restoring isolate")
            .constructor_families = families;

        interp.gc_heap.set_tenure_all(false);
        Ok(interp)
    }
}

#[cfg(test)]
mod tests {
    use super::Interpreter;

    #[test]
    fn restored_compiler_readers_see_only_their_heaps_registrations() {
        let donor = Interpreter::new().expect("bootstrap");
        let snapshot = donor.capture_isolate_snapshot().expect("capture");
        let account = otter_resource::ResourceAccount::default();
        let restore = || Interpreter::from_isolate_snapshot(&snapshot, &account).expect("restore");
        let mut first = restore();
        let second = restore();
        let a = first.gc_heap.shared_external_refs();
        let b = second.gc_heap.shared_external_refs();
        let entries = snapshot.data.external_refs.addresses();
        assert!(std::ptr::eq(
            entries,
            first.gc_heap.external_refs().addresses()
        ));
        assert!(std::ptr::eq(
            entries,
            second.gc_heap.external_refs().addresses()
        ));
        let marker = std::ptr::from_ref(&snapshot).addr();
        let next = first.gc_heap.intern_external_ref(marker);
        assert_eq!(next as usize, entries.len() + 1);
        assert_eq!(a.try_lookup(marker), Ok(Some(next)));
        assert_eq!(b.try_lookup(marker), Ok(None));
        assert_eq!(snapshot.data.external_refs.lookup(marker), None);
        assert_eq!(a.try_lookup(entries[0]), Ok(Some(1)));
        assert_eq!(b.try_lookup(entries[0]), Ok(Some(1)));
    }

    #[test]
    fn an_encoded_image_restores_and_runs() {
        let mut source = Interpreter::new().expect("fixture interpreter bootstrap");
        // A registration lives in the registry, beside the page image.
        source
            .symbol_for_key("otter.image.registered")
            .expect("register a symbol");
        source.collect_minor_tracing_runtime_roots();
        source.force_gc().expect("promote the registered symbol");
        let units = [0xd800, b'a' as u16];
        let pattern = source
            .regex_compile_cache
            .get_or_compile(
                &mut source.gc_heap,
                &units,
                crate::regexp::RegExpFlags {
                    ignore_case: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let snapshot = source.capture_isolate_snapshot().expect("capture");
        let natives = source.startup_native_names(&snapshot);
        let mut out = otter_gc::image_codec::ImageWriter::new();
        snapshot.encode(&mut out, &natives);
        // A leaked copy stands in for the executable's own static section.
        let bytes: &'static [u8] = Box::leak(out.into_bytes().into_boxed_slice());
        let account = otter_resource::ResourceAccount::default();
        let mut input = otter_gc::image_codec::ImageReader::new(bytes);
        // SAFETY: the bytes were encoded by this executable just above.
        let decoded = unsafe {
            crate::snapshot::IsolateSnapshot::decode(&mut input, &mut |_| None, &account)
        }
        .expect("decode");
        assert!(input.is_empty());
        assert_eq!(decoded.atom_names(), snapshot.atom_names());
        assert_eq!(decoded.data.bodies, snapshot.data.bodies);
        assert_eq!(decoded.data.children.edges, snapshot.data.children.edges);
        let (_, decoded_pattern) = decoded
            .data
            .regexp_payloads
            .iter()
            .find(|(cell, _)| *cell == pattern.raw().into())
            .unwrap();
        assert_eq!(&*decoded_pattern.pattern_utf16, &units);
        assert!(decoded_pattern.regex.flags().ignore_case);
        let mut restored = Interpreter::from_isolate_snapshot(&decoded, &account).expect("restore");
        let recaptured = restored.capture_isolate_snapshot().unwrap();
        assert!(
            recaptured
                .data
                .regexp_payloads
                .iter()
                .any(|(_, p)| std::sync::Arc::ptr_eq(
                    &p.pattern_utf16,
                    &decoded_pattern.pattern_utf16
                ))
        );
        let entries = decoded.data.external_refs.addresses();
        assert!(!entries.is_empty());
        assert_eq!(entries, snapshot.data.external_refs.addresses());
        assert!(std::ptr::eq(
            entries,
            restored.gc_heap.external_refs().addresses()
        ));
        assert!(
            restored
                .iterator_prototypes
                .get(crate::BuiltinIteratorOrigin::Array)
                .is_some()
        );
        let registered = restored.symbol_registry().snapshot_entries();
        assert_eq!(registered.len(), 1);
        assert_eq!(&*registered[0].0, "otter.image.registered");
        let symbol = restored.symbol_for_key("otter.image.registered").unwrap();
        assert_eq!(
            restored.symbol_registry().key_for(symbol),
            Some("otter.image.registered".to_owned())
        );
    }

    #[test]
    fn rejects_symbol_in_global_object_slot() {
        let mut source = Interpreter::new().unwrap();
        source.symbol_for_key("wrong-global").unwrap();
        source.collect_minor_tracing_runtime_roots();
        source.force_gc().unwrap();
        let mut snapshot = source.capture_isolate_snapshot().unwrap();
        let data = std::sync::Arc::get_mut(&mut snapshot.data).unwrap();
        let symbol = data.registered_symbols[0].1;
        data.fixed_roots[0] = symbol;
        drop(source);
        let result = Interpreter::from_isolate_snapshot(
            &snapshot,
            &otter_resource::ResourceAccount::default(),
        );
        assert!(
            matches!(result, Err(otter_gc::ImageError::DanglingSlot { offset }) if offset == symbol.0)
        );
    }

    #[test]
    fn rejects_swapped_embedder_roots_and_interior_addresses() {
        let source = Interpreter::new().unwrap();
        let mut snapshot = source.capture_isolate_snapshot().unwrap();
        let n = snapshot.data.fixed_roots.len();
        let slab = n - source.gc_heap.embedder_root_count() + crate::string::UNIT_STRINGS_SLOT;
        let shape =
            n - source.gc_heap.embedder_root_count() + crate::object::shape_body::NULL_ROOT_SLOT;
        let original = snapshot.data.fixed_roots[slab];
        let other = snapshot.data.fixed_roots[shape];
        assert!(!original.is_null() && !other.is_null());
        drop(source);
        for invalid in [
            other,
            super::ImageOffset(original.0 + 8),
            super::ImageOffset(original.0 + 1),
        ] {
            std::sync::Arc::get_mut(&mut snapshot.data)
                .unwrap()
                .fixed_roots[slab] = invalid;
            let result = Interpreter::from_isolate_snapshot(
                &snapshot,
                &otter_resource::ResourceAccount::default(),
            );
            assert!(
                matches!(result, Err(otter_gc::ImageError::DanglingSlot {offset}) if offset == invalid.0)
            );
        }
    }

    #[test]
    fn rejects_symbol_in_iterator_prototype_slot() {
        let mut source = Interpreter::new().unwrap();
        source.symbol_for_key("wrong-body").unwrap();
        source.collect_minor_tracing_runtime_roots();
        source.force_gc().unwrap();
        let mut snapshot = source.capture_isolate_snapshot().unwrap();
        let data = std::sync::Arc::get_mut(&mut snapshot.data).unwrap();
        let symbol = data.registered_symbols[0].1;
        data.iterator_prototype_roots[0] = symbol;
        drop(source);
        let result = Interpreter::from_isolate_snapshot(
            &snapshot,
            &otter_resource::ResourceAccount::default(),
        );
        assert!(
            matches!(result, Err(otter_gc::ImageError::DanglingSlot { offset }) if offset == symbol.0)
        );
    }

    #[test]
    fn exact_image_cap_restore_does_not_allocate_or_panic() {
        let source = Interpreter::new().expect("fixture interpreter bootstrap");
        let snapshot = source
            .capture_isolate_snapshot()
            .expect("fresh isolate must be capturable");
        let exact_cap = snapshot.data.image.live_bytes();

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Interpreter::from_isolate_snapshot_capped(
                &snapshot,
                exact_cap,
                &otter_resource::ResourceAccount::default(),
            )
        }));
        let restored = result
            .expect("restore at the exact image cap must not panic")
            .expect("the image itself fits the exact cap");

        assert!(
            restored
                .iterator_prototypes
                .get(crate::BuiltinIteratorOrigin::Array)
                .is_some()
        );
        assert!(
            restored
                .function_kind_prototypes
                .snapshot_roots()
                .iter()
                .all(|root| !root.is_null())
        );
    }
}
