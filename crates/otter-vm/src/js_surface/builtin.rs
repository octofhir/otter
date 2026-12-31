//! Install builtin constructors from static declarations.
//!
//! # Contents
//! - Constructor allocation policy, method bags, prototype links and hooks.
//!
//! # Invariants
//! - A generated installer owns no root slots. The global and constructor
//!   live in typed locals through publication and the post-install hook.
//! - Callability and ordinary receiver construction are independent of
//!   whether the builtin exposes a prototype.
//! - Resolve the parent before borrowing the prototype for descriptor writes.
//!
//! # See also
//! - [`super::ObjectBuilder`] owns methods, constants and accessor pairs.

#![forbid(unsafe_code)]

use super::*;
use crate::native_function::NativeFunctionBody;

type ObjectResolver = fn(JsObject, &mut GcHeap) -> JsObject;
type PostInstall = fn(&mut GcHeap, JsObject, NativeFunction) -> Result<(), JsSurfaceError>;

/// Allocation policy selected by the constructor declaration.
pub enum ConstructorKind {
    /// No [[Construct]] entry.
    Callable,
    /// The native body creates the result.
    Constructor,
    /// The VM creates an ordinary receiver before the call.
    OrdinaryReceiver,
}

/// Static input to the generated builtin installer.
pub struct BuiltinSpec {
    /// Name, arity, callable and inline methods.
    pub constructor: &'static ConstructorSpec,
    /// How the native entry handles construction.
    pub kind: ConstructorKind,
    /// Additional static method groups in declaration order.
    pub static_methods: &'static [&'static [MethodSpec]],
    /// Constants on the constructor.
    pub static_constants: &'static [ConstSpec],
    /// Additional prototype method groups in declaration order.
    pub prototype_methods: &'static [&'static [MethodSpec]],
    /// Getter and setter pairs.
    pub prototype_accessors: &'static [AccessorSpec],
    /// Constants on the prototype.
    pub prototype_constants: &'static [ConstSpec],
    /// Whether to create a prototype and its constructor backlink.
    pub has_prototype: bool,
    /// Override the default Object.prototype parent.
    pub prototype_parent: Option<ObjectResolver>,
    /// Resolve an inherited constructor, for example a typed array base.
    pub constructor_parent: Option<fn(JsObject, &mut GcHeap) -> Value>,
    /// Select a namespace instead of the realm global.
    pub install_on: Option<ObjectResolver>,
    /// Complete installation after the binding becomes visible.
    pub post_install: Option<PostInstall>,
}

impl BuiltinSpec {
    fn allocate(&self, heap: &mut GcHeap) -> Result<NativeFunction, JsSurfaceError> {
        let spec = self.constructor;
        let NativeCall::Static(call) = spec.call else {
            return Err(JsSurfaceError::DefinePropertyFailed(spec.name));
        };
        Ok(match self.kind {
            ConstructorKind::Callable => {
                NativeFunction::new_static(heap, spec.name, spec.length, call)?
            }
            ConstructorKind::Constructor => {
                NativeFunction::new_constructor_static(heap, spec.name, spec.length, call)?
            }
            ConstructorKind::OrdinaryReceiver => {
                NativeFunction::new_receiver_constructor_static_with_roots(
                    heap,
                    spec.name,
                    spec.length,
                    call,
                    &mut |_| {},
                )?
            }
        })
    }

    fn prototype(&self, heap: &mut GcHeap, global: JsObject) -> Result<JsObject, JsSurfaceError> {
        let parent = match self.prototype_parent {
            Some(resolve) => Some(resolve(global, heap)),
            None => constructor_prototype(heap, global, "Object")?,
        };
        let scope = HandleScope::new(heap.handle_stack());
        let parent = parent.map(|object| scope.local(object, heap));
        let mut prototype = ObjectBuilder::new(heap)?.build();
        if let Some(parent) = parent
            && !object::set_prototype(&mut prototype, heap, Some(parent.for_store(heap)))?
        {
            return Err(JsSurfaceError::DefinePropertyFailed("[[Prototype]]"));
        }
        let mut builder = ObjectBuilder::from_object(heap, prototype);
        builder.methods(self.constructor.prototype_methods)?;
        for accessor in self.prototype_accessors {
            builder.accessor_from_spec(accessor)?;
        }
        for methods in self.prototype_methods {
            builder.methods(methods)?;
        }
        for constant in self.prototype_constants {
            builder.property_from_spec(constant)?;
        }
        Ok(builder.build())
    }

    /// Build and publish the declaration on the selected realm object.
    pub fn install(&self, heap: &mut GcHeap, global: JsObject) -> Result<(), JsSurfaceError> {
        let scope = HandleScope::new(heap.handle_stack());
        let global = scope.local(global, heap);
        let ctor = scope.local(self.allocate(heap)?.handle(), heap);
        let current = |heap: &GcHeap| NativeFunction::from_gc(ctor.for_store(heap));
        if let Some(resolve) = self.constructor_parent {
            let parent = resolve(global.for_store(heap), heap);
            current(heap).set_prototype_override(heap, Some(parent));
        }
        for methods in std::iter::once(self.constructor.static_methods)
            .chain(self.static_methods.iter().copied())
        {
            for method in methods {
                let NativeCall::Static(call) = method.call else {
                    return Err(JsSurfaceError::DefinePropertyFailed(method.name));
                };
                let native = NativeFunction::new_static(heap, method.name, method.length, call)?;
                define_static(
                    heap,
                    &ctor,
                    method.name,
                    method.attrs.descriptor(Value::native_function(native)),
                )?;
            }
        }
        for constant in self.static_constants {
            define_static(
                heap,
                &ctor,
                constant.name,
                constant.attrs.descriptor(constant.value.to_value()),
            )?;
        }
        if self.has_prototype {
            let prototype = scope.local(self.prototype(heap, global.for_store(heap))?, heap);
            let descriptor =
                PropertyDescriptor::data_local(heap, &prototype, Attr::read_only().to_flags());
            define_static(heap, &ctor, "prototype", descriptor)?;
            ObjectBuilder::from_local(heap, &prototype).local_property(
                "constructor",
                &ctor,
                Attr::builtin_function(),
            )?;
        }
        let host = match self.install_on {
            Some(resolve) => resolve(global.for_store(heap), heap),
            None => global.for_store(heap),
        };
        ObjectBuilder::from_object(heap, host).local_property(
            self.constructor.name,
            &ctor,
            self.constructor.attrs,
        )?;
        if let Some(post) = self.post_install {
            post(heap, global.for_store(heap), current(heap))?;
        }
        Ok(())
    }
}

fn define_static(
    heap: &mut GcHeap,
    ctor: &otter_gc::Local<'_, NativeFunctionBody>,
    name: &'static str,
    descriptor: PropertyDescriptor,
) -> Result<(), JsSurfaceError> {
    if NativeFunction::from_gc(ctor.for_store(heap)).define_own_property(heap, name, descriptor)? {
        Ok(())
    } else {
        Err(JsSurfaceError::DefinePropertyFailed(name))
    }
}

pub(super) fn constructor_prototype(
    heap: &mut GcHeap,
    host: JsObject,
    name: &str,
) -> Result<Option<JsObject>, JsSurfaceError> {
    let Some(ctor) = object::get(host, heap, name) else {
        return Ok(None);
    };
    if let Some(native) = ctor.as_native_function() {
        return Ok(native
            .own_property_descriptor(heap, "prototype")
            .and_then(|d| match d.kind {
                object::DescriptorKind::Data { value } => value.as_object(),
                _ => None,
            }));
    }
    Ok(ctor
        .as_object()
        .and_then(|obj| object::get(obj, heap, "prototype"))
        .and_then(|v| v.as_object()))
}
