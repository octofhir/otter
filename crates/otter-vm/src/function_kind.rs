//! Function-kind prototype cache for callable `@@toStringTag`.
//!
//! ECMAScript exposes generator, async, and async-generator function
//! branding through inherited prototype properties rather than through
//! `Object.prototype.toString`'s builtinTag table. This module owns
//! the small VM-side prototype graph needed for those ordinary
//! bytecode functions.
//!
//! # Contents
//! - [`FunctionKindPrototypes`] — cached constructor/prototype pairs.
//! - Post-bootstrap allocation of the prototype objects.
//! - Lookup helpers keyed by bytecode function metadata.
//! - Allocation-free snapshot capture and restore of the cached roots.
//!
//! # Invariants
//! - Cached objects are allocated after `%Function.prototype%` exists.
//! - Collection and snapshots walk the same eight heap-owned root cells. Empty
//!   slots are null until bootstrap publishes their handles.
//! - Constructor and prototype pairs share their initial shapes and stay
//!   in typed locals until both sides of each link are installed.
//! - Snapshot restore only accepts handles relocated from its captured image;
//!   it never rebuilds this graph under the restoring heap cap.
//! - The default ordinary function kind is represented by `None`;
//!   callers should then fall back to `%Function.prototype%`.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-generatorfunction-objects>
//! - <https://tc39.es/ecma262/#sec-async-function-objects>

#![forbid(unsafe_code)]

use crate::heap_read::RootCurrent as _;
use crate::js_surface::{Attr, ObjectBuilder};
use crate::{
    ExecutionContext, Interpreter, JsObject, JsString, Value, gc_trace::RootCell,
    js_surface::JsSurfaceError, native_function::NativeFunction, object, symbol::WellKnown,
};
use otter_gc::HandleScope;
use otter_gc::ImageOffset;
use otter_gc::raw::LocalTransfer as _;

pub(crate) struct FunctionKindPrototypes {
    generator_constructor: RootCell<JsObject>,
    generator_prototype: RootCell<JsObject>,
    async_constructor: RootCell<JsObject>,
    async_prototype: RootCell<JsObject>,
    async_generator_constructor: RootCell<JsObject>,
    async_generator_prototype: RootCell<JsObject>,
    /// `%GeneratorPrototype%` (§27.5.1) — the shared prototype of
    /// every generator function's `.prototype` object.
    generator_object_prototype: RootCell<JsObject>,
    /// `%AsyncGeneratorPrototype%` (§27.6.1).
    async_generator_object_prototype: RootCell<JsObject>,
}

impl Default for FunctionKindPrototypes {
    fn default() -> Self {
        Self::from_snapshot_roots([None; Self::SNAPSHOT_ROOT_COUNT])
    }
}

impl FunctionKindPrototypes {
    pub(crate) const SNAPSHOT_ROOT_COUNT: usize = 8;

    fn slots(&self) -> [&RootCell<JsObject>; Self::SNAPSHOT_ROOT_COUNT] {
        [
            &self.generator_constructor,
            &self.generator_prototype,
            &self.async_constructor,
            &self.async_prototype,
            &self.async_generator_constructor,
            &self.async_generator_prototype,
            &self.generator_object_prototype,
            &self.async_generator_object_prototype,
        ]
    }

    pub(crate) fn snapshot_roots(&self) -> [ImageOffset; Self::SNAPSHOT_ROOT_COUNT] {
        self.slots().map(|slot| slot.get().raw().into())
    }

    pub(crate) fn from_snapshot_roots(
        roots: [Option<JsObject>; Self::SNAPSHOT_ROOT_COUNT],
    ) -> Self {
        let [
            generator_constructor,
            generator_prototype,
            async_constructor,
            async_prototype,
            async_generator_constructor,
            async_generator_prototype,
            generator_object_prototype,
            async_generator_object_prototype,
        ] = roots.map(|object| RootCell::new(object.unwrap_or_else(JsObject::null)));
        Self {
            generator_constructor,
            generator_prototype,
            async_constructor,
            async_prototype,
            async_generator_constructor,
            async_generator_prototype,
            generator_object_prototype,
            async_generator_object_prototype,
        }
    }

    pub(crate) fn build_post_bootstrap(
        heap: &mut otter_gc::GcHeap,
        function_proto: JsObject,
        function_ctor: Option<Value>,
        well_known: &crate::symbol::WellKnownSymbols,
    ) -> Result<Self, JsSurfaceError> {
        let scope = HandleScope::new(heap.handle_stack());
        let parent = scope.local(function_proto, heap);
        let ctor_parent = function_ctor.unwrap_or_else(|| Value::from_local(heap, &parent));
        let ctor_shape = scope.local(
            object::root_for_prototype_value(
                heap,
                Some(ctor_parent),
                object::ShapeState::ORDINARY,
                &mut |_| {},
            )?,
            heap,
        );
        let proto_shape = scope.local(
            object::root_for_prototype(
                heap,
                Some(parent.for_store(heap)),
                object::ShapeState::ORDINARY,
                &mut |_| {},
            )?,
            heap,
        );
        let mut make = |tag: &'static str, call: crate::native_function::NativeFastFn| {
            let proto = scope.local(
                object::alloc_object_with_shape_roots(
                    heap,
                    proto_shape.for_store(heap),
                    &mut |_| {},
                )?,
                heap,
            );
            let tag_string = JsString::from_str(tag, heap)?;
            let name = scope.local(tag_string.handle(), heap);
            ObjectBuilder::from_local(heap, &proto).define_string_tag(well_known, tag_string)?;
            let ctor = scope.local(
                object::alloc_object_with_shape_roots(
                    heap,
                    ctor_shape.for_store(heap),
                    &mut |_| {},
                )?,
                heap,
            );
            ObjectBuilder::from_local(heap, &ctor).local_property(
                "prototype",
                &proto,
                Attr::read_only(),
            )?;
            let metadata = Attr::new(false, false, true);
            ObjectBuilder::from_local(heap, &proto).local_property(
                "constructor",
                &ctor,
                metadata,
            )?;
            let native = NativeFunction::new_constructor_static(heap, tag, 1, call)?;
            ObjectBuilder::from_local(heap, &ctor)
                .constructor_native(native)?
                .property("length", Value::number_i32(1), metadata)?
                .local_property("name", &name, metadata)?;
            Ok::<_, JsSurfaceError>((ctor, proto))
        };
        let (generator_constructor, generator_prototype) = make(
            "GeneratorFunction",
            crate::intrinsics::function::generator_function_ctor_call,
        )?;
        let (async_constructor, async_prototype) = make(
            "AsyncFunction",
            crate::intrinsics::function::async_function_ctor_call,
        )?;
        let (async_generator_constructor, async_generator_prototype) = make(
            "AsyncGeneratorFunction",
            crate::intrinsics::function::async_generator_function_ctor_call,
        )?;
        Ok(Self {
            generator_constructor: RootCell::from_local(heap, &generator_constructor),
            generator_prototype: RootCell::from_local(heap, &generator_prototype),
            async_constructor: RootCell::from_local(heap, &async_constructor),
            async_prototype: RootCell::from_local(heap, &async_prototype),
            async_generator_constructor: RootCell::from_local(heap, &async_generator_constructor),
            async_generator_prototype: RootCell::from_local(heap, &async_generator_prototype),
            generator_object_prototype: RootCell::new(JsObject::null()),
            async_generator_object_prototype: RootCell::new(JsObject::null()),
        })
    }

    pub(crate) fn prototype_for(
        &self,
        context: &ExecutionContext,
        function_id: u32,
    ) -> Option<JsObject> {
        let owner = context.for_function(function_id).ok()?;
        match owner.function(function_id) {
            Some(function) if function.is_async_generator => {
                self.async_generator_prototype.get_handle()
            }
            Some(function) if function.is_async => self.async_prototype.get_handle(),
            Some(function) if function.is_generator => self.generator_prototype.get_handle(),
            _ => None,
        }
    }

    /// Flag-based variant of [`Self::prototype_for`] for callers
    /// resolving function metadata through the code space rather than
    /// an [`ExecutionContext`].
    pub(crate) fn kind_prototype_for_flags(
        &self,
        is_generator: bool,
        is_async: bool,
    ) -> Option<JsObject> {
        match (is_generator, is_async) {
            (true, true) => self.async_generator_prototype.get_handle(),
            (true, false) => self.generator_prototype.get_handle(),
            (false, true) => self.async_prototype.get_handle(),
            (false, false) => None,
        }
    }

    pub(crate) fn trace_roots(&self, visitor: &mut otter_gc::RootTrace<'_>) {
        for slot in self.slots() {
            if !slot.get().is_null() {
                slot.trace_handle(visitor);
            }
        }
    }
}

impl Interpreter {
    pub(crate) fn install_function_kind_prototypes_post_bootstrap(
        &mut self,
    ) -> Result<(), JsSurfaceError> {
        let Some(function_proto) = self.function_prototype_object().ok() else {
            return Ok(());
        };
        let function_ctor = object::get(self.global_this(), &self.gc_heap, "Function")
            .filter(|v| v.is_object_type());
        let symbols = self.well_known_symbols().for_install();
        let kinds = FunctionKindPrototypes::build_post_bootstrap(
            &mut self.gc_heap,
            function_proto,
            function_ctor,
            &symbols,
        )?;
        self.cached_roots_mut().function_kind_prototypes = kinds;
        self.install_shared_generator_object_prototypes()?;
        Ok(())
    }

    /// §27.5.1 `%GeneratorPrototype%` / §27.6.1 `%AsyncGeneratorPrototype%`:
    /// one shared object per kind, wired as
    /// `%GeneratorFunction.prototype%.prototype` (writable: false,
    /// enumerable: false, configurable: true) with a back-pointing
    /// `constructor` and the kind's `@@toStringTag`. Every generator
    /// function's own `.prototype` object inherits from it.
    fn install_shared_generator_object_prototypes(&mut self) -> Result<(), JsSurfaceError> {
        use crate::intrinsics::iterator as iter_natives;
        let scope = HandleScope::new(self.gc_heap.handle_stack());
        let parent = self
            .constructor_prototype_value("Iterator")
            .ok()
            .and_then(|value| value.as_object())
            .map(|obj| scope.local(obj, &self.gc_heap));
        let sync = self
            .cached_roots()
            .function_kind_prototypes
            .generator_prototype
            .get_handle()
            .map(|obj| scope.local(obj, &self.gc_heap));
        let async_kind = self
            .cached_roots()
            .function_kind_prototypes
            .async_generator_prototype
            .get_handle()
            .map(|obj| scope.local(obj, &self.gc_heap));
        let async_parent = scope.local(self.build_async_iterator_prototype()?, &self.gc_heap);
        type Methods = [(&'static str, crate::native_function::NativeFastFn); 3];
        let sync_methods: Methods = [
            ("next", iter_natives::generator_proto_next),
            ("return", iter_natives::generator_proto_return),
            ("throw", iter_natives::generator_proto_throw),
        ];
        let async_methods: Methods = [
            ("next", iter_natives::async_generator_proto_next),
            ("return", iter_natives::async_generator_proto_return),
            ("throw", iter_natives::async_generator_proto_throw),
        ];
        let symbols = self.well_known_symbols().for_install();
        let mut build = |parent: Option<otter_gc::Local<'_, object::ObjectBody>>,
                         kind: Option<otter_gc::Local<'_, object::ObjectBody>>,
                         tag: &str,
                         methods: Methods| {
            let Some(kind) = kind else {
                return Ok::<_, JsSurfaceError>(None);
            };
            let root = self.object_root(
                parent.map(|root| root.for_store(&self.gc_heap)),
                object::DEFAULT_INLINE_CAPACITY,
                object::ShapeState::ORDINARY,
            )?;
            let shared = scope.local(
                object::alloc_object_with_shape_roots(&mut self.gc_heap, root, &mut |_| {})?,
                &self.gc_heap,
            );
            let mut builder = ObjectBuilder::from_local(&mut self.gc_heap, &shared);
            for (name, call) in methods {
                builder.method(
                    name,
                    1,
                    crate::NativeCall::Static(call),
                    Attr::builtin_function(),
                )?;
            }
            let attrs = Attr::new(false, false, true);
            builder.to_string_tag(&symbols, tag)?;
            builder.local_property("constructor", &kind, attrs)?;
            ObjectBuilder::from_local(&mut self.gc_heap, &kind).local_property(
                "prototype",
                &shared,
                attrs,
            )?;
            Ok(Some(shared))
        };
        let sync = build(parent, sync, "Generator", sync_methods)?;
        let asynchronous = build(
            Some(async_parent),
            async_kind,
            "AsyncGenerator",
            async_methods,
        )?;
        let publish = |source: Option<otter_gc::Local<'_, object::ObjectBody>>| {
            source.map_or_else(
                || RootCell::new(JsObject::null()),
                |local| RootCell::from_local(&self.gc_heap, &local),
            )
        };
        let (sync, asynchronous) = (publish(sync), publish(asynchronous));
        let kinds = &mut self.cached_roots_mut().function_kind_prototypes;
        kinds.generator_object_prototype = sync;
        kinds.async_generator_object_prototype = asynchronous;
        Ok(())
    }

    /// §27.1.3 — allocate `%AsyncIteratorPrototype%` with its
    /// `@@asyncIterator` self-returner.
    fn build_async_iterator_prototype(&mut self) -> Result<JsObject, JsSurfaceError> {
        let root = self.object_root(
            self.object_prototype_object_opt(),
            object::DEFAULT_INLINE_CAPACITY,
            object::ShapeState::ORDINARY,
        )?;
        let proto = object::alloc_object_with_shape_roots(&mut self.gc_heap, root, &mut |_| {})?;
        let symbols = self.well_known_symbols().for_install();
        let mut builder = ObjectBuilder::from_object(&mut self.gc_heap, proto);
        builder.symbol_method(
            &symbols,
            WellKnown::AsyncIterator,
            "[Symbol.asyncIterator]",
            0,
            crate::intrinsics::iterator::async_iterator_proto_symbol_async_iterator,
        )?;
        Ok(builder.build())
    }

    /// Shared `%GeneratorPrototype%` / `%AsyncGeneratorPrototype%` for
    /// a generator function's `.prototype` parent.
    pub(crate) fn shared_generator_object_prototype(&self, is_async: bool) -> Option<JsObject> {
        if is_async {
            self.cached_roots()
                .function_kind_prototypes
                .async_generator_object_prototype
                .get_handle()
        } else {
            self.cached_roots()
                .function_kind_prototypes
                .generator_object_prototype
                .get_handle()
        }
    }

    pub(crate) fn function_kind_prototype_for(
        &self,
        context: &ExecutionContext,
        function_id: u32,
    ) -> Option<JsObject> {
        self.cached_roots()
            .function_kind_prototypes
            .prototype_for(context, function_id)
    }

    /// Trace function-kind constructor/prototype caches.
    pub fn trace_function_kind_roots(&self, visitor: &mut otter_gc::RootTrace<'_>) {
        self.cached_roots()
            .function_kind_prototypes
            .trace_roots(visitor);
    }
}
