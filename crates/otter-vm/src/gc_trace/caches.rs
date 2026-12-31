//! Heap-owned roots for realm caches, pending host calls and module evaluation.
//!
//! # Contents
//! - [RealmCache] owns the global, intrinsic tables, RegExp state and caches.
//! - [CachedRoots] adds isolate-wide callable bags, shapes and typeof strings,
//!   plus timers, pending dynamic imports and stable default prototypes.
//! - Pinned constructor, pattern and array caches participate in marking only.
//!
//! # Invariants
//! Active and parked realms use one walk. Realm switches swap values in
//! place, preserving the address of the active global for generated code.
//! The typeof table stays in the stable root box
//! for the lifetime of generated code. Argument shapes are pinned.
//! Module roots are traced together in the record for their canonical URL.
//! Global binding caches hold only slot numbers in their own realm.
//!
//! # See also
//! [super::HeapRoots] and [crate::RealmState].

use super::{HeapRoots, RootCell};
use crate::{Interpreter, JsArray, JsObject, Value};
use otter_gc::{RootRelocator, RootStorage, RootTrace};
use std::{collections::HashMap, sync::Arc};

type ModuleObjects = HashMap<Arc<str>, RootCell<JsObject>>;

pub(crate) struct RealmCache {
    pub(crate) global_this: RootCell<JsObject>,
    pub(crate) error_classes: crate::ErrorClassRegistry,
    pub(crate) intrinsics: crate::realm_intrinsics::RealmIntrinsics,
    pub(crate) regexp_legacy: crate::regexp_legacy::RegExpLegacyState,
    /// Fresh iterators inherit their active realm's prototype.
    pub(crate) iterator_prototypes: crate::iterator_state::IteratorPrototypes,
    /// Scalar indices follow their declarative and object records on realm swaps.
    pub(crate) global_bindings: crate::global_ops::GlobalBindingCache,
    /// Cyclic evaluation records keep metadata, errors and promise gates live.
    pub(crate) module_records: HashMap<Arc<str>, crate::module_records::ModuleRecordState>,
    pub(crate) rejection_tracker: crate::promise_rejection::RejectionTracker,
    pub(crate) template_objects: rustc_hash::FxHashMap<(u32, u32), RootCell<JsArray>>,
    pub(crate) intl_fallback_symbol: Option<RootCell<crate::symbol::SymbolHandle>>,
    /// Builtin namespaces survive per-program module resets.
    pub(crate) host_module_env_cache: ModuleObjects,
}

pub(crate) struct CachedRoots {
    pub(crate) symbol_registry: crate::SymbolRegistry,
    pub(crate) well_known_symbols: crate::WellKnownSymbols,
    /// Bare iterators retain default-realm semantics even during a foreign call.
    pub(crate) default_realm_iterator_prototypes: crate::iterator_state::IteratorPrototypes,
    pub(crate) function_kind_prototypes: crate::function_kind::FunctionKindPrototypes,
    pub(crate) timer_callbacks: crate::timers::TimerCallbacks,
    pub(crate) dynamic_import_registry: crate::dynamic_import::DynamicImportRegistry,
    pub(crate) realm: RealmCache,
    pub(crate) function_user_props: HashMap<u32, RootCell<JsObject>>,
    pub(crate) function_prototype_overrides: HashMap<u32, RootCell<Value>>,
    pub(crate) function_prototype_slots: HashMap<u32, (RootCell<Value>, bool)>,
    pub(crate) typeof_strings: [RootCell<Value>; 8],
    /// Megamorphic loads have weak holders, stores retain their transition targets.
    pub(crate) property_cache: crate::property_cache::PropertyActionCache,
    pub(crate) object_layout_cache: crate::object_layout_cache::ObjectLayoutCache,
    pub(crate) regex_compile_cache: crate::regexp::RegexCompileCache,
    /// Function ids select layout heads without retaining the code itself.
    pub(crate) function_constructor_layouts:
        rustc_hash::FxHashMap<u32, crate::constructor_layout::ConstructorLayout>,
    pub(crate) arguments_shape_cache: rustc_hash::FxHashMap<
        (u32, crate::arguments_object::ArgumentsShapeKind),
        crate::object::ShapeHandle,
    >,
}

impl Default for CachedRoots {
    fn default() -> Self {
        Self {
            symbol_registry: Default::default(),
            well_known_symbols: crate::WellKnownSymbols::restored_shell(),
            default_realm_iterator_prototypes: Default::default(),
            function_kind_prototypes: Default::default(),
            timer_callbacks: Default::default(),
            dynamic_import_registry: Default::default(),
            realm: Default::default(),
            function_user_props: Default::default(),
            function_prototype_overrides: Default::default(),
            function_prototype_slots: Default::default(),
            typeof_strings: Default::default(),
            property_cache: Default::default(),
            object_layout_cache: Default::default(),
            regex_compile_cache: Default::default(),
            function_constructor_layouts: Default::default(),
            arguments_shape_cache: Default::default(),
        }
    }
}

impl Default for RootCell<Value> {
    fn default() -> Self {
        Self::new(Value::undefined())
    }
}

impl Interpreter {
    #[inline]
    pub(crate) fn cached_roots(&self) -> &CachedRoots {
        &HeapRoots::of(&self.gc_heap).cached
    }
    #[inline]
    pub(crate) fn cached_roots_mut(&mut self) -> &mut CachedRoots {
        &mut self.gc_heap.isolate_roots_mut::<HeapRoots>().cached
    }

    #[inline]
    pub(crate) fn realm_intrinsics(&self) -> &crate::realm_intrinsics::RealmIntrinsics {
        &self.cached_roots().realm.intrinsics
    }

    #[inline]
    pub(crate) fn realm_intrinsics_mut(&mut self) -> &mut crate::realm_intrinsics::RealmIntrinsics {
        &mut self.cached_roots_mut().realm.intrinsics
    }

    #[inline]
    pub(crate) fn error_classes(&self) -> &crate::ErrorClassRegistry {
        &self.cached_roots().realm.error_classes
    }
}

impl Default for RealmCache {
    fn default() -> Self {
        Self::new(
            JsObject::null(),
            crate::ErrorClassRegistry::restored_shell(),
        )
    }
}

impl RealmCache {
    pub(crate) fn new(global: JsObject, error_classes: crate::ErrorClassRegistry) -> Self {
        Self {
            global_this: RootCell::new(global),
            error_classes,
            intrinsics: Default::default(),
            regexp_legacy: Default::default(),
            iterator_prototypes: Default::default(),
            global_bindings: Default::default(),
            module_records: Default::default(),
            rejection_tracker: Default::default(),
            template_objects: Default::default(),
            intl_fallback_symbol: None,
            host_module_env_cache: Default::default(),
        }
    }

    pub(crate) fn trace(&self, pass: &mut RootTrace<'_>) {
        if !self.global_this.get().is_null() {
            self.global_this.trace_handle(pass);
            self.error_classes.trace_gc_roots(pass);
            self.intrinsics.trace_roots(pass);
            self.regexp_legacy.trace_roots(pass);
        }
        self.iterator_prototypes.trace(pass);
        self.rejection_tracker.trace(pass);
        for record in self.module_records.values() {
            record.trace(pass);
        }
        for slot in self.host_module_env_cache.values() {
            slot.trace_handle(pass);
        }
        for slot in self.template_objects.values() {
            slot.trace_handle(pass);
        }
        if let Some(symbol) = &self.intl_fallback_symbol {
            symbol.trace_handle(pass);
        }
    }
}

impl CachedRoots {
    fn walk(&self, pass: &mut RootTrace<'_>) {
        self.realm.trace(pass);
        self.default_realm_iterator_prototypes.trace(pass);
        self.function_kind_prototypes.trace_roots(pass);
        self.timer_callbacks.trace_roots(pass);
        self.dynamic_import_registry.trace_roots(pass);
        for slot in self.function_user_props.values() {
            slot.trace_handle(pass);
        }
        for slot in self
            .function_prototype_overrides
            .values()
            .chain(self.function_prototype_slots.values().map(|slot| &slot.0))
            .chain(&self.typeof_strings)
        {
            slot.trace_extra(pass);
        }
    }
}

impl crate::compile_shared::CompileShared {
    /// Compiler readers share these old-space handles. No nursery fixup is needed.
    pub(crate) fn mark_pinned(
        &self,
        token: &crate::mutator_owned::MutatorToken,
        visit: &mut dyn FnMut(otter_gc::GcEdge),
    ) {
        for shape in self.constructor_plans.get(token).shapes() {
            shape.mark(visit);
        }
        for shape in self.object_literal_layouts.get(token).values() {
            shape.mark(visit);
        }
        for slab in self.array_boilerplates.get(token).values() {
            slab.mark(visit);
        }
        for site in self.regexp_literals.get(token).values() {
            site.pattern.mark(visit);
        }
    }
}

impl RootStorage for CachedRoots {
    fn mark(&self, visit: &mut dyn FnMut(otter_gc::GcEdge)) {
        self.walk(&mut RootTrace::Mark(visit));
        // Symbol identities are always old. Only their bodies can contain
        // young descriptions, covered by the allocation barrier.
        self.property_cache.mark_targets(visit);
        self.symbol_registry.mark(visit);
        self.well_known_symbols
            .visit_handles(&mut RootTrace::Mark(visit));
        for pattern in self.regex_compile_cache.cells_for_trace() {
            pattern.mark(visit);
        }
        for head in self.function_constructor_layouts.values() {
            head.mark(visit);
        }
        for shape in self.arguments_shape_cache.values() {
            shape.mark(visit);
        }
    }
    fn relocate(&mut self, pass: &mut RootRelocator<'_>) {
        self.walk(&mut RootTrace::Relocate(pass.reborrow()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiled_regexp_cache_is_a_root_without_interpreter_publication() {
        use crate::regexp::{RegExpFlags, RegexCompileCache};
        let mut vm = Interpreter::new().unwrap();
        let heap = &mut vm.gc_heap;
        heap.set_gc_stress(0, false);
        let units = [0xd800, b'q' as u16];
        let flags = RegExpFlags::parse("g").unwrap();
        let pattern = RegexCompileCache::get_or_compile(heap, &units, flags).unwrap();
        let expected = otter_gc::GcEdge::from_gc(pattern).unwrap();
        let mut marked = false;
        HeapRoots::of(heap).mark(&mut |edge| marked |= edge == expected);
        assert!(marked);
        assert!(!heap.has_extra_roots());
        heap.collect_full(&mut |_| {}).unwrap();
        let same = RegExpFlags::parse("y").unwrap();
        assert_eq!(
            RegexCompileCache::get_or_compile(heap, &units, same).unwrap(),
            pattern
        );
        let distinct = RegExpFlags::parse("i").unwrap();
        assert_ne!(
            RegexCompileCache::get_or_compile(heap, &units, distinct).unwrap(),
            pattern
        );
    }

    #[test]
    fn prototype_roots_move_without_interpreter_publication() {
        use crate::function_kind::FunctionKindPrototypes as Kinds;
        use crate::iterator_state::IteratorPrototypes as Iterators;
        let mut vm = Interpreter::new().unwrap();
        vm.gc_heap.set_gc_stress(0, false);
        let object = vm.alloc_bare_object().unwrap();
        let before = object.offset();
        let caches = vm.cached_roots_mut();
        caches.realm.iterator_prototypes = Iterators::new([object; Iterators::COUNT]);
        caches.default_realm_iterator_prototypes = caches.realm.iterator_prototypes.clone();
        caches.function_kind_prototypes =
            Kinds::from_snapshot_roots([Some(object); Kinds::SNAPSHOT_ROOT_COUNT]);
        assert!(!vm.gc_heap.has_extra_roots());
        vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        let caches = vm.cached_roots();
        let moved = caches
            .realm
            .iterator_prototypes
            .get(crate::BuiltinIteratorOrigin::Array)
            .unwrap();
        assert_ne!(moved.offset(), before);
        let expected = otter_gc::ImageOffset::from(moved.raw());
        assert_eq!(
            caches.realm.iterator_prototypes.snapshot(),
            [expected; Iterators::COUNT]
        );
        assert_eq!(
            caches.default_realm_iterator_prototypes.snapshot(),
            [expected; Iterators::COUNT]
        );
        assert_eq!(
            caches.function_kind_prototypes.snapshot_roots(),
            [expected; Kinds::SNAPSHOT_ROOT_COUNT]
        );
    }

    #[test]
    fn independent_cache_cells_move_without_interpreter_publication() {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let env = crate::test_support::alloc_old_object(&mut heap).unwrap();
        let subject = crate::JsString::from_str("cached module value", &mut heap).unwrap();
        let value = Value::string(subject);
        let before = value.as_raw_gc().unwrap();
        let caches = &mut heap.isolate_roots_mut::<HeapRoots>().cached;
        caches
            .function_prototype_overrides
            .insert(4, RootCell::new(value));
        caches
            .function_prototype_slots
            .insert(4, (RootCell::new(value), false));
        let mut record = crate::module_records::ModuleRecordState::fixture("source", env);
        record.init_closure = Some(RootCell::new(value));
        record.evaluation_error = Some(RootCell::new(value));
        caches
            .realm
            .module_records
            .insert(Arc::from("source"), record);
        caches.typeof_strings[3].set(value);
        let table = caches.typeof_strings.as_ptr();
        let mut count = 0;
        caches.mark(&mut |_| count += 1);
        assert_eq!(count, 7);
        assert!(!heap.has_extra_roots());
        heap.collect_minor_with_roots(&mut |_| {}).unwrap();
        let caches = &HeapRoots::of(&heap).cached;
        let moved = caches.realm.module_records["source"]
            .init_closure
            .as_ref()
            .unwrap()
            .get();
        assert_ne!(before, moved.as_raw_gc().unwrap());
        assert_eq!(caches.function_prototype_overrides[&4].get(), moved);
        assert_eq!(caches.function_prototype_slots[&4].0.get(), moved);
        assert_eq!(caches.realm.module_records["source"].error(), Some(moved));
        assert_eq!(caches.typeof_strings[3].get(), moved);
        assert_eq!(caches.typeof_strings.as_ptr(), table);
    }
}
