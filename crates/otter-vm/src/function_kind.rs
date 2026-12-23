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
//! - Collection and snapshots walk the same eight root cells. Empty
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

use crate::js_surface::{Attr, ObjectBuilder};
use crate::{
    ExecutionContext, Interpreter, JsObject, JsString, Value, gc_trace::RootCell,
    js_surface::JsSurfaceError, native_function::NativeFunction, object, symbol::WellKnown,
};
use otter_gc::HandleScope;
use otter_gc::ImageOffset;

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
        let parent = scope.local(function_proto);
        let ctor_shape = scope.local(object::root_for_prototype_value(
            heap,
            Some(function_ctor.unwrap_or_else(|| Value::object(parent.get()))),
            object::ShapeState::ORDINARY,
            &mut |_| {},
        )?);
        let proto_shape = scope.local(object::root_for_prototype(
            heap,
            Some(parent.get()),
            object::ShapeState::ORDINARY,
            &mut |_| {},
        )?);
        let mut make = |tag: &'static str, call: crate::native_function::NativeFastFn| {
            let proto = scope.local(object::alloc_object_with_shape_roots(
                heap,
                proto_shape.get(),
                &mut |_| {},
            )?);
            let name = scope.local(JsString::from_str(tag, heap)?.handle());
            let mut receiver = proto.get();
            let descriptor = object::PropertyDescriptor::data(
                Value::string(JsString::from_handle(name.get(), heap)),
                false,
                false,
                true,
            );
            if !object::define_own_symbol_property_partial(
                &mut receiver,
                heap,
                well_known.get(WellKnown::ToStringTag),
                object::PartialPropertyDescriptor::from_full(&descriptor),
            )? {
                return Err(JsSurfaceError::DefinePropertyFailed("@@toStringTag"));
            }
            let ctor = scope.local(object::alloc_object_with_shape_roots(
                heap,
                ctor_shape.get(),
                &mut |_| {},
            )?);
            ObjectBuilder::from_object(heap, ctor.get()).property(
                "prototype",
                Value::object(proto.get()),
                Attr::read_only(),
            )?;
            let metadata = Attr::new(false, false, true);
            ObjectBuilder::from_object(heap, proto.get()).property(
                "constructor",
                Value::object(ctor.get()),
                metadata,
            )?;
            let native = NativeFunction::new_constructor_static(heap, tag, 1, call)?;
            let mut receiver = ctor.get();
            object::set_constructor_native(&mut receiver, heap, Value::native_function(native))?;
            ObjectBuilder::from_object(heap, ctor.get()).property(
                "length",
                Value::number_i32(1),
                metadata,
            )?;
            let name = Value::string(JsString::from_handle(name.get(), heap));
            ObjectBuilder::from_object(heap, ctor.get()).property("name", name, metadata)?;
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
            generator_constructor: RootCell::new(generator_constructor.get()),
            generator_prototype: RootCell::new(generator_prototype.get()),
            async_constructor: RootCell::new(async_constructor.get()),
            async_prototype: RootCell::new(async_prototype.get()),
            async_generator_constructor: RootCell::new(async_generator_constructor.get()),
            async_generator_prototype: RootCell::new(async_generator_prototype.get()),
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
        self.function_kind_prototypes = FunctionKindPrototypes::build_post_bootstrap(
            &mut self.gc_heap,
            function_proto,
            function_ctor,
            &self.well_known_symbols,
        )?;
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
            .map(|obj| scope.local(obj));
        let sync = self
            .function_kind_prototypes
            .generator_prototype
            .get_handle()
            .map(|obj| scope.local(obj));
        let async_kind = self
            .function_kind_prototypes
            .async_generator_prototype
            .get_handle()
            .map(|obj| scope.local(obj));
        let async_parent = scope.local(self.build_async_iterator_prototype()?);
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
        let mut build = |parent,
                         kind: Option<otter_gc::Local<'_, object::ObjectBody>>,
                         tag: &str,
                         methods: Methods| {
            let Some(kind) = kind else {
                return Ok::<_, JsSurfaceError>(None);
            };
            let root = self.object_root(
                parent,
                object::DEFAULT_INLINE_CAPACITY,
                object::ShapeState::ORDINARY,
            )?;
            let shared = scope.local(object::alloc_object_with_shape_roots(
                &mut self.gc_heap,
                root,
                &mut |_| {},
            )?);
            let mut builder = ObjectBuilder::from_object(&mut self.gc_heap, shared.get());
            for (name, call) in methods {
                builder.method(
                    name,
                    1,
                    crate::NativeCall::Static(call),
                    Attr::builtin_function(),
                )?;
            }
            let attrs = Attr::new(false, false, true);
            builder.to_string_tag(&self.well_known_symbols, tag)?;
            builder.property("constructor", Value::object(kind.get()), attrs)?;
            ObjectBuilder::from_object(&mut self.gc_heap, kind.get()).property(
                "prototype",
                Value::object(shared.get()),
                attrs,
            )?;
            Ok(Some(shared))
        };
        let sync = build(parent.map(|p| p.get()), sync, "Generator", sync_methods)?;
        let asynchronous = build(
            Some(async_parent.get()),
            async_kind,
            "AsyncGenerator",
            async_methods,
        )?;
        self.function_kind_prototypes
            .generator_object_prototype
            .set(sync.map_or_else(JsObject::null, |p| p.get()));
        self.function_kind_prototypes
            .async_generator_object_prototype
            .set(asynchronous.map_or_else(JsObject::null, |p| p.get()));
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
        let scope = HandleScope::new(self.gc_heap.handle_stack());
        let proto = scope.local(object::alloc_object_with_shape_roots(
            &mut self.gc_heap,
            root,
            &mut |_| {},
        )?);
        ObjectBuilder::from_object(&mut self.gc_heap, proto.get()).symbol_method(
            &self.well_known_symbols,
            WellKnown::AsyncIterator,
            "[Symbol.asyncIterator]",
            0,
            crate::intrinsics::iterator::async_iterator_proto_symbol_async_iterator,
        )?;
        Ok(proto.get())
    }

    /// Shared `%GeneratorPrototype%` / `%AsyncGeneratorPrototype%` for
    /// a generator function's `.prototype` parent.
    pub(crate) fn shared_generator_object_prototype(&self, is_async: bool) -> Option<JsObject> {
        if is_async {
            self.function_kind_prototypes
                .async_generator_object_prototype
                .get_handle()
        } else {
            self.function_kind_prototypes
                .generator_object_prototype
                .get_handle()
        }
    }

    pub(crate) fn function_kind_prototype_for(
        &self,
        context: &ExecutionContext,
        function_id: u32,
    ) -> Option<JsObject> {
        self.function_kind_prototypes
            .prototype_for(context, function_id)
    }

    /// Trace function-kind constructor/prototype caches.
    pub fn trace_function_kind_roots(&self, visitor: &mut otter_gc::RootTrace<'_>) {
        self.function_kind_prototypes.trace_roots(visitor);
    }
}
