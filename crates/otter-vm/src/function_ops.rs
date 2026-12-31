//! Function and closure construction opcode helpers.
//!
//! Keep callable value construction out of the main interpreter file while
//! preserving the compact executable operand path used by dispatch.
//!
//! # Contents
//! - Distinct function identities over no context for `MakeFunction`.
//! - Shared rooted and noncollecting construction over one context for `MakeClosure`.
//! - Class constructor wrapper construction for `MakeClass`.
//! - `Function.prototype.bind` metadata and bound-function construction.
//! - Own callable descriptors and legacy restricted properties.
//! - Shared allocation-free `instanceof` probes for interpreter and native code.
//! - Array-like argument collection with roots across observable getters.
//!
//! # Invariants
//! - Own callable accessors run with the callable as receiver; data-only
//!   storage reads must never substitute for descriptor dispatch.
//! - `MakeFunction` and `MakeClosure` receive already-decoded executable
//!   operands. A closure keeps exactly the context in its `ctx` register; the
//!   pending closure body carries it through the allocation, so a collection
//!   rewrites it before the copy into the cell.
//! - Closure lookup kind and lexical flags are final before allocation.
//! - Eligible source context facts observe every birth after allocation has
//!   rewritten its operands, before the callable escapes to JavaScript.
//! - Arrow closures snapshot the enclosing activation's `this` and
//!   `new.target` values from their exact lexical source at construction.
//! - Both class entry paths publish the same scoped constructor directly into
//!   the result register before defining its potentially allocating backlink.
//! - Callable metadata and lazy prototype slots provide own descriptors.
//!   The Object and Reflect entries expose them via the shared internal method.
//! - Both bind entries keep the argument window published through prototype,
//!   length and name traps. The target and prototype live in one handle scope.
//! - Array-like collection keeps the source and earlier arguments rooted while
//!   length coercion or later indexed getters allocate and reenter.
//!
//! # See also
//! - [`crate::executable`]
//! - [`crate::Frame`]

use crate::activation_stack::ActivationStack;
use crate::class_constructor::ClassConstructorBody;
use crate::heap_read::RootCurrent as _;
use crate::runtime_activation::CommittedValueError;
use crate::runtime_cx::NativeContext;
use otter_gc::{HandleScope, Local};
use smallvec::SmallVec;

use crate::{
    ActiveFrameMut, ClassConstructor, ExecutionContext, Interpreter, JsObject, Value, VmError,
    VmIntrinsicFunction, VmPropertyKey, abstract_ops, function_metadata, object, symbol, to_length,
};

use crate::closure::{ClosureInit, LexicalInputs};

impl Interpreter {
    /// Create the function value one `MakeFunction` site denotes.
    ///
    /// §10.2 OrdinaryFunctionCreate — every evaluation of a function literal
    /// produces a DISTINCT function object: siblings minted from the same
    /// source template keep their own `.prototype` / expando bag, so even a
    /// function that closes over no context allocates a per-instance closure.
    pub(crate) fn make_function_value(
        &mut self,
        context: &ExecutionContext,
        idx: u32,
    ) -> Result<Value, VmError> {
        self.make_callable_value(context, idx, None)
    }

    /// Construct a closure from explicit lexical bindings, independent of the
    /// physical frame that happens to execute this source operation.
    pub(crate) fn make_closure_value(
        &mut self,
        context: &ExecutionContext,
        function_index: u32,
        closure_context: Value,
        lexical_this: Value,
        lexical_new_target: Value,
    ) -> Result<Value, VmError> {
        self.make_callable_value(
            context,
            function_index,
            Some(LexicalInputs {
                environment: closure_context,
                receiver: lexical_this,
                new_target: lexical_new_target,
            }),
        )
    }

    fn make_callable_value(
        &mut self,
        context: &ExecutionContext,
        function_index: u32,
        captures: Option<LexicalInputs>,
    ) -> Result<Value, VmError> {
        let init = ClosureInit::literal(context, function_index, captures)?;
        let closure = init
            .allocate(&mut self.gc_heap, &mut |_| {})
            .map_err(crate::oom_to_vm)?;
        Ok(self.finish_callable(context, closure))
    }

    pub(crate) fn try_place_callable(
        &mut self,
        context: &ExecutionContext,
        function_index: u32,
        captures: Option<LexicalInputs>,
    ) -> Option<Value> {
        let init = ClosureInit::literal(context, function_index, captures).ok()?;
        let closure = init.try_place(&mut self.gc_heap)?;
        Some(self.finish_callable(context, closure))
    }

    /// Observation cannot collect or reenter the guest. A failed
    /// reservation must never train context provenance or lookup flags.
    fn finish_callable(
        &mut self,
        context: &ExecutionContext,
        closure: crate::closure::JsClosure,
    ) -> Value {
        self.note_closure_context(context, closure);
        Value::closure(closure)
    }

    pub(crate) fn run_make_class_regs(
        &mut self,
        stack: &mut ActivationStack,
        frame_idx: usize,
        dst: u16,
        ctor_reg: u16,
        proto_reg: u16,
        statics_reg: u16,
        parent_reg: Option<u16>,
    ) -> Result<(), VmError> {
        let scope = HandleScope::new(self.gc_heap.handle_stack());
        let class = self.prepare_class(
            stack,
            &scope,
            crate::ActiveFrameRef::from_frame(&stack[frame_idx]),
            ctor_reg,
            proto_reg,
            statics_reg,
            parent_reg,
        )?;
        self.publish_class(
            ActiveFrameMut::from_frame(&mut stack[frame_idx]),
            dst,
            &class,
        )
    }

    /// §15.7.14. Read the same published operand window for interpreted and
    /// compiled class construction. Only the wrapper root survives preparation.
    pub(crate) fn prepare_class<'scope>(
        &mut self,
        stack: &ActivationStack,
        scope: &'scope HandleScope,
        frame: crate::ActiveFrameRef<'_>,
        ctor_reg: u16,
        proto_reg: u16,
        statics_reg: u16,
        parent_reg: Option<u16>,
    ) -> Result<Local<'scope, ClassConstructorBody>, VmError> {
        let ctor = frame.read(ctor_reg)?;
        if !self.is_callable_runtime(&ctor) {
            return Err(VmError::NotCallable);
        }
        let prototype = frame
            .read(proto_reg)?
            .as_object()
            .ok_or(VmError::TypeMismatch)?;
        let statics = frame
            .read(statics_reg)?
            .as_object()
            .ok_or(VmError::TypeMismatch)?;
        self.with_allocation_roots(stack, |vm| {
            let class = ClassConstructor::new(&mut vm.gc_heap, ctor, prototype, statics)?;
            let root = scope.local(class.handle(), &vm.gc_heap);
            // Allocation can move both operands. Read the rewritten fields
            // together, before any subsequent prototype transition.
            let (ctor, mut statics) = root.read(&vm.gc_heap, |body| (body.ctor, body.statics));
            // Static members suppress virtual metadata even if later deleted.
            // Closure flags belong to this instance, not its shared function id.
            let closure = ctor.as_closure(&vm.gc_heap);
            let function = ctor.as_function();
            if closure.is_some() || function.is_some() {
                for key in ["name", "length"] {
                    if object::get_own_descriptor(statics, &vm.gc_heap, key).is_some() {
                        if let Some(closure) = closure {
                            closure.set_metadata_deleted(&mut vm.gc_heap, key, true);
                        } else if let Some(id) = function {
                            vm.function_deleted_metadata.insert((id, key));
                        }
                    }
                }
            }
            // Only real heritage sets constructorParent. Both base classes
            // and `extends null` inherit Function.prototype's static methods.
            if let Some(parent) = parent_reg.map(|reg| frame.read(reg)).transpose()?
                && !parent.is_undefined()
                && !parent.is_null()
            {
                class.set_ctor_proto(&mut vm.gc_heap, parent);
            } else if let Some(function_prototype) = vm.realm_intrinsics().function_prototype()
                && !object::set_prototype(&mut statics, &mut vm.gc_heap, Some(function_prototype))?
            {
                return Err(VmError::TypeError);
            }
            Ok(root)
        })
    }

    /// Install the constructor in its traced register, then fill only the
    /// reserved placeholder. A computed method or accessor can already own it.
    pub(crate) fn publish_class(
        &mut self,
        mut frame: ActiveFrameMut<'_>,
        dst: u16,
        class: &Local<'_, ClassConstructorBody>,
    ) -> Result<(), VmError> {
        frame.write_local(dst, &self.gc_heap, class)?;
        // Read from the wrapper so even an overlapping destination cannot
        // overwrite the prototype before its final use.
        let mut prototype = class.read(&self.gc_heap, |body| body.prototype);
        let pending = object::get_own_descriptor(prototype, &self.gc_heap, "constructor")
            .is_none_or(|descriptor| match descriptor.kind {
                object::DescriptorKind::Data { value } => value.is_undefined(),
                object::DescriptorKind::Accessor { .. } => false,
            });
        if pending {
            let descriptor = object::PartialPropertyDescriptor {
                value: Some(frame.read(dst)?),
                writable: Some(true),
                enumerable: Some(false),
                configurable: Some(true),
                ..Default::default()
            };
            self.define_own_property_partial(&mut prototype, "constructor", descriptor)?;
        }
        Ok(())
    }

    /// Function.prototype.bind. Both entries have checked IsCallable and
    /// published the receiver and prefix for the duration of this call.
    pub(crate) fn bind_function(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Value,
        args: crate::ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let target_root = vm.scoped_value(scope, target);
            let bound_count = args.len().saturating_sub(1);
            // §10.4.1.3 BoundFunctionCreate step 1 runs FIRST: the
            // bound function's [[Prototype]] is the target's current
            // [[GetPrototypeOf]] result (trap-observable for a
            // Proxy target), read before the length/name reads.
            let target_proto = {
                let target = vm.escape_scoped(target_root);
                if target.is_proxy() {
                    vm.ordinary_get_prototype_value(stack, context, target, 0)?
                } else {
                    vm.get_prototype_for_op(&target)
                        .map_err(CommittedValueError::JavaScript)?
                }
            };
            let prototype = vm.scoped_value(scope, target_proto);
            let intrinsic = vm
                .escape_scoped(target_root)
                .as_closure(&vm.gc_heap)
                .and_then(|closure| {
                    function_metadata::intrinsic_closure_bind_metadata(
                        context,
                        &vm.gc_heap,
                        closure,
                        bound_count,
                    )
                });
            let metadata = match intrinsic {
                Some(metadata) => metadata,
                None => {
                    // §20.2.3.2 step 3 — the length transfer keys off
                    // HasOwnProperty(Target, "length") (a trap-observable
                    // [[GetOwnProperty]]); an inherited `length` (mutated
                    // [[Prototype]]) leaves L = 0. The read precedes `name`.
                    let target_length = {
                        let target = vm.escape_scoped(target_root);
                        let key = VmPropertyKey::String("length");
                        let own = vm.ordinary_get_own_property_descriptor_value(
                            stack,
                            Some(context),
                            target,
                            &key,
                            0,
                        )?;
                        if own.is_some() {
                            vm.get_property(
                                stack,
                                context,
                                vm.escape_scoped(target_root),
                                "length",
                            )?
                        } else {
                            Value::undefined()
                        }
                    };
                    let length = vm.scoped_value(scope, target_length);
                    // §20.2.3.2 step 4 — targetName is a plain observable
                    // Get (no HasOwnProperty probe); a non-string result
                    // coerces to "" inside the metadata builder.
                    let target_name = {
                        let target = vm.escape_scoped(target_root);
                        vm.get_property(stack, context, target, "name")?
                    };
                    function_metadata::bound_create_metadata_from_values(
                        &target_name,
                        &vm.escape_scoped(length),
                        bound_count,
                        &vm.gc_heap,
                    )
                }
            };
            vm.alloc_bound_function(scope, target_root, args, metadata, Some(prototype))
                .map(Value::bound_function)
                .map_err(CommittedValueError::JavaScript)
        })
    }

    /// Function.prototype.toString after the caller's IsCallable check.
    pub(crate) fn function_to_string(
        &mut self,
        context: &ExecutionContext,
        this_value: Value,
    ) -> Result<Value, CommittedValueError> {
        let owner_bag = self.callable_bag_for_value(&this_value);
        let owner_deleted = self.callable_deleted_flags_for_value(&this_value);
        let mut ctx = function_metadata::FunctionMetadataContext::new(
            context,
            &mut self.gc_heap,
            owner_bag,
            &self.function_deleted_metadata,
        )
        .with_owner_deleted(owner_deleted);
        function_metadata::callable_to_string(&mut ctx, &this_value)
            .map(Value::string)
            .map_err(crate::oom_to_vm)
            .map_err(CommittedValueError::JavaScript)
    }

    /// ECMA-262 §10.4.3 `OrdinaryHasInstance(C, O)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-ordinaryhasinstance>
    pub(crate) fn ordinary_has_instance(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        c: &Value,
        o: &Value,
    ) -> Result<bool, CommittedValueError> {
        if !self.is_callable_runtime(c) {
            return Ok(false);
        }
        if let Some(bound) = c.as_bound_function() {
            let bound_target = bound.target(&self.gc_heap);
            return self.instanceof_operator(stack, context, o, &bound_target);
        }
        if !o.is_object_type() {
            return Ok(false);
        }
        self.with_handle_scope(|vm, scope| {
            let object = vm.scoped_value(scope, *o);
            let constructor = vm.scoped_value(scope, *c);
            let prototype = vm.get_scoped(
                stack,
                Some(context),
                constructor,
                &VmPropertyKey::String("prototype"),
            )?;
            if !prototype.is_object_type() {
                return Err(CommittedValueError::JavaScript(
                    vm.err_type("instanceof prototype is not an object".into()),
                ));
            }
            let prototype = vm.scoped_value(scope, prototype);
            vm.value_has_proxy_aware_prototype(stack, context, object, prototype)
        })
    }

    /// Shared no-allocation probe for dispatch and generated code. The
    /// ordinary closure summary excludes an own @@hasInstance or a changed
    /// function parent. A primitive then fails before fetching `prototype`,
    /// even if the slot has never been materialized.
    pub(crate) fn probe_instanceof(&self, value: Value, target: Value) -> Option<bool> {
        use crate::closure::{CLOSURE_LOOKUP_ORDINARY, JsClosureBody};
        use crate::heap_read::CurrentPayload as _;

        let heap = &self.gc_heap;
        let ordinary = target.as_cell::<JsClosureBody>().and_then(|handle| {
            heap.read_payload(handle, |body| {
                (body.named_lookup() == CLOSURE_LOOKUP_ORDINARY).then(|| body.rare())
            })
        });
        let mut object = value.as_object();
        if object.is_none() && !value.is_object_type() {
            return (ordinary.is_some() || self.inherits_default_has_instance(&target))
                .then_some(false);
        }
        let prototype = match ordinary {
            Some(rare) => heap.read_payload(rare?, |body| {
                let prototype = body.prototype;
                (body.prototype_ordinary || (prototype.is_object_type() && !prototype.is_proxy()))
                    .then_some(prototype)
            })?,
            None => self.fixed_has_instance_prototype(&target)?,
        };
        let mut current = value;
        for _ in 0..object::PROTO_CHAIN_HARD_CAP {
            let next = if let Some(obj) = object {
                object::instance_parent(obj, heap)?
            } else if let Some(array) = current.as_array() {
                self.array_prototype_value(array)
            } else {
                // In particular a proxy must reach the committed operation.
                current.as_typed_array(heap)?.custom_proto(heap)?
            };
            if next == prototype || next.is_null() {
                return Some(next == prototype);
            }
            current = next;
            object = next.as_object();
        }
        None
    }

    /// §13.10.2 InstanceofOperator for a target whose `@@hasInstance` is the
    /// inherited, non-writable %Function.prototype%[@@hasInstance] and whose
    /// `prototype` is fixed data: OrdinaryHasInstance then reads internal
    /// slots only, so it is answered without a property read or call.
    ///
    /// Built-in constructors without a `[[Prototype]]` override and classes
    /// (through their static chain) qualify. A Proxy anywhere on the
    /// receiver's chain, or any other target, returns `None` for the full
    /// algorithm.
    fn instanceof_fixed_target(&mut self, value: &Value, target: &Value) -> Option<bool> {
        if !value.is_object_type() {
            return self.inherits_default_has_instance(target).then_some(false);
        }
        let prototype = self.fixed_has_instance_prototype(target)?;
        let mut current = *value;
        for _ in 0..object::PROTO_CHAIN_HARD_CAP {
            if current.is_proxy() {
                return None;
            }
            let next = self.get_prototype_for_op(&current).ok()?;
            if next.is_null() {
                return Some(false);
            }
            if next == prototype {
                return Some(true);
            }
            current = next;
        }
        None
    }

    /// Prove the target's ordinary handler without reading its `prototype`.
    /// A primitive receiver can finish before that property is consulted.
    pub(crate) fn inherits_default_has_instance(&self, target: &Value) -> bool {
        let heap = &self.gc_heap;
        let has_instance = crate::symbol::WellKnown::HasInstance;
        let Some(default) = self
            .realm_intrinsics()
            .function_prototype()
            .map(Value::object)
        else {
            return false;
        };
        let mut current = *target;
        for _ in 0..object::PROTO_CHAIN_HARD_CAP {
            if let Some(class) = current.as_class_constructor() {
                if object::has_own_well_known_symbol(class.statics(heap), heap, has_instance) {
                    return false;
                }
                let parent = class.ctor_proto(heap);
                if parent.is_undefined() {
                    return true;
                }
                current = parent;
                continue;
            }
            // `%Function.prototype%[@@hasInstance]` is non-writable and
            // non-configurable: a function reaching it without an own
            // `@@hasInstance` on the way runs OrdinaryHasInstance.
            if let Some(closure) = current.as_closure(heap) {
                if closure
                    .own_props(heap)
                    .is_some_and(|bag| object::has_own_well_known_symbol(bag, heap, has_instance))
                {
                    return false;
                }
                match closure.proto_override(heap) {
                    None => return true,
                    Some(parent) if parent == default => return true,
                    Some(parent) => current = parent,
                }
                continue;
            }
            let Some(native) = current.as_native_function() else {
                return false;
            };
            let bag = native.own_properties_bag(heap);
            if bag.is_null() || object::has_own_well_known_symbol(bag, heap, has_instance) {
                return false;
            }
            match native.prototype_override(heap) {
                None => return true,
                Some(parent) if parent == default => return true,
                Some(parent) => current = parent,
            }
        }
        false
    }

    /// The target's own, non-observable prototype value for a default handler.
    pub(crate) fn fixed_has_instance_prototype(&self, target: &Value) -> Option<Value> {
        if let Some(prototype) = target
            .as_native_function()
            .and_then(|native| native.default_instance_prototype(&self.gc_heap))
        {
            return Some(Value::object(prototype));
        }
        if !self.inherits_default_has_instance(target) {
            return None;
        }
        let heap = &self.gc_heap;
        let own_prototype = if let Some(class) = target.as_class_constructor() {
            Value::object(class.prototype(heap))
        } else if let Some(closure) = target.as_closure(heap) {
            // An ordinary function's `prototype` is a non-configurable data
            // property: its slot is the property.
            closure.prototype_slot(heap)?.0
        } else {
            let native = target.as_native_function()?;
            let bag = native.own_properties_bag(heap);
            if bag.is_null() {
                return None;
            }
            let object::PropertyLookup::Data { value, .. } =
                object::lookup_own(bag, heap, "prototype")
            else {
                return None;
            };
            value
        };
        if !own_prototype.is_object_type() || own_prototype.is_proxy() {
            return None;
        }
        Some(own_prototype)
    }

    /// ECMA-262 §13.10.2 `InstanceofOperator(V, target)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-instanceofoperator>
    pub(crate) fn instanceof_operator(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        v: &Value,
        target: &Value,
    ) -> Result<bool, CommittedValueError> {
        if !target.is_object_type() {
            return Err(CommittedValueError::JavaScript(self.err_type(
                ("Right-hand side of instanceof is not an object".to_string()).into(),
            )));
        }
        if let Some(answer) = self.instanceof_fixed_target(v, target) {
            return Ok(answer);
        }
        self.with_handle_scope(|vm, scope| {
            let value_root = vm.scoped_value(scope, *v);
            let target_root = vm.scoped_value(scope, *target);
            let has_instance_sym = vm.well_known_symbols().get(symbol::WellKnown::HasInstance);
            let key = VmPropertyKey::Symbol(has_instance_sym);
            let handler = vm.get_scoped(stack, Some(context), target_root, &key)?;
            let value = vm.escape_scoped(value_root);
            let target = vm.escape_scoped(target_root);
            if !handler.is_nullish() {
                if !vm.is_callable_runtime(&handler) {
                    return Err(CommittedValueError::JavaScript(
                        vm.err_type(("@@hasInstance must be callable".to_string()).into()),
                    ));
                }
                if let Some(native) = handler.as_native_function()
                    && native.is_vm_intrinsic(
                        &vm.gc_heap,
                        VmIntrinsicFunction::FunctionPrototypeSymbolHasInstance,
                    )
                {
                    return vm.ordinary_has_instance(stack, context, &target, &value);
                }
                let mut args: SmallVec<[Value; 8]> = SmallVec::new();
                args.push(value);
                let result = vm
                    .run_callable_sync_rooted(stack, Some(context), &handler, target, args)
                    .map_err(CommittedValueError::completed_call)?;
                return Ok(result.to_boolean(&vm.gc_heap));
            }
            if !vm.is_callable_runtime(&target) {
                return Err(CommittedValueError::JavaScript(vm.err_type(
                    ("Right-hand side of instanceof is not callable".to_string()).into(),
                )));
            }
            vm.ordinary_has_instance(stack, context, &target, &value)
        })
    }

    /// Visit the requested slots of an untouched `arguments` object.
    ///
    /// Sound exactly when nothing observable diverged from construction: the
    /// current hidden class is still the canonical arity shape (any add,
    /// delete, redefine, or attribute change moves or nulls it), no mapped
    /// parameter aliases exist, and the `length` slot still holds the arity.
    /// Value writes through the untouched shape land in the slab this reads.
    pub(crate) fn with_arguments_range<R>(
        &self,
        value: Value,
        range: impl FnOnce(usize) -> std::ops::Range<usize>,
        visit: impl FnOnce(&mut dyn Iterator<Item = Value>) -> R,
    ) -> Option<R> {
        let obj = value.as_object()?;
        let (shape, argc) = crate::object::arguments_direct_snapshot(obj, &self.gc_heap)?;
        // Only a cached final shape is canonical; argc names its arity.
        let canonical = [false, true].into_iter().any(|mapped| {
            self.cached_roots()
                .arguments_shape_cache
                .get(&(
                    argc as u32,
                    crate::arguments_object::ArgumentsShapeKind::new(mapped, false, true),
                ))
                .is_some_and(|cached| cached.offset() == shape.offset())
        });
        if !canonical {
            return None;
        }
        let length_slot = u16::try_from(argc).ok()?;
        if crate::object::data_value_at(obj, &self.gc_heap, length_slot)
            != Value::number(crate::NumberValue::from_i32(argc as i32))
        {
            return None;
        }
        let range = range(argc);
        if range.start > range.end || range.end > argc {
            return None;
        }
        Some(visit(&mut range.map(|index| {
            crate::object::data_value_at(obj, &self.gc_heap, index as u16)
        })))
    }

    pub(crate) fn create_list_from_array_like(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        value: Value,
    ) -> Result<SmallVec<[Value; 8]>, CommittedValueError> {
        self.with_array_like(
            stack,
            NativeContext::Exact(Some(context)),
            value,
            |_, _, values| values.collect(),
        )
    }

    /// CreateListFromArrayLike. The consumer copies the finished list into
    /// its final destination without calling JS. Direct storage needs no
    /// caller context. Observable reads keep handles until the last getter.
    pub(crate) fn with_array_like<R>(
        &mut self,
        stack: &mut ActivationStack,
        caller: NativeContext<'_>,
        value: Value,
        consume: impl Fn(&Self, &mut ActivationStack, &mut dyn Iterator<Item = Value>) -> R,
    ) -> Result<R, CommittedValueError> {
        let direct = |values: &mut dyn Iterator<Item = Value>| consume(self, stack, values);
        if let Some(result) = match value.as_array() {
            Some(array) => crate::array::with_plain_dense_values(array, &self.gc_heap, direct),
            None => self.with_arguments_range(value, |len| 0..len, direct),
        } {
            return Ok(result);
        }
        let context = caller
            .get(self)
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        // §7.3.18 — `Type(obj) must be Object`. Cover every shape
        // the VM models as a JS Object: ordinary objects, arrays,
        // proxies, every callable variant (so `Reflect.apply(fn,
        // null, new Function())` reads `.length` and walks indices
        // per spec), plus the exotic objects with their own
        // `[[Get]]` ladder (RegExp, ArrayBuffer, DataView,
        // TypedArray, collections, etc.).
        if !value.is_object_type() {
            return Err(CommittedValueError::JavaScript(
                self.err_type("argumentsList must be an object".into()),
            ));
        }
        self.with_handle_scope(|interp, scope| {
            let source = interp.scoped_value(scope, value);
            let length = interp.get_property(stack, context, value, "length")?;
            // ToLength and every indexed getter may allocate or reenter.
            // Retain both the array-like source and all earlier result values
            // in the arena until the complete argument list is ready.
            let length_num = interp.coerce_to_number(stack, context, &length)?;
            let len = to_length(&Value::number(length_num), &interp.gc_heap)
                .map_err(CommittedValueError::JavaScript)?;
            let mut values = SmallVec::<[_; 8]>::new();
            for index in 0..len {
                let key = index.to_string();
                let value =
                    interp.get_property(stack, context, interp.escape_scoped(source), &key)?;
                values.push(interp.scoped_value(scope, value));
            }
            let mut values = values.into_iter().map(|value| interp.escape_scoped(value));
            Ok(consume(interp, stack, &mut values))
        })
    }

    /// Public `[[Get]]` for host code (e.g. `assert.throws` inspecting a thrown
    /// error's `code`/`name`/`message`): walks the prototype chain and invokes
    /// accessors. Out-of-crate runtime/native bindings use this instead of the
    /// own-only `object::get`.
    ///
    /// # Errors
    /// Propagates any error thrown by an invoked getter.
    pub fn get_property(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        key: &str,
    ) -> Result<Value, CommittedValueError> {
        self.get_value(stack, Some(context), receiver, &VmPropertyKey::String(key))
    }

    /// §7.3.22 `SpeciesConstructor(O, defaultConstructor)`. Reads
    /// `O.constructor`, then its `@@species`, validating each per the
    /// spec ladder and falling back to `default_ctor` when the
    /// constructor or species hook is absent / nullish. Both reads run
    /// through the `[[Get]]` ladder so user getters fire.
    pub(crate) fn species_constructor_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        obj: &Value,
        default_ctor: &Value,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let object_root = interp.scoped_value(scope, *obj);
            let default_root = interp.scoped_value(scope, *default_ctor);

            let c = interp.get_scoped(
                stack,
                Some(context),
                object_root,
                &VmPropertyKey::String("constructor"),
            )?;
            let constructor_root = interp.scoped_value(scope, c);
            if c.is_undefined() {
                return Ok(interp.escape_scoped(default_root));
            }
            if !c.is_object_type() {
                return Err(CommittedValueError::JavaScript(interp.err_type(
                    ("constructor property is not an object".to_string()).into(),
                )));
            }
            let species_sym = interp
                .well_known_symbols()
                .get(crate::symbol::WellKnown::Species);
            let s = interp.get_scoped(
                stack,
                Some(context),
                constructor_root,
                &VmPropertyKey::Symbol(species_sym),
            )?;
            if s.is_nullish() {
                return Ok(interp.escape_scoped(default_root));
            }
            if abstract_ops::is_constructor(&s, context, &interp.gc_heap) {
                return Ok(s);
            }
            Err(CommittedValueError::JavaScript(interp.err_type(
                ("Symbol.species value is not a constructor".to_string()).into(),
            )))
        })
    }
    /// Owner-aware deleted-metadata check: closure instances read their
    /// body flags, bare template functions the global set.
    pub(crate) fn ordinary_metadata_deleted(
        &self,
        owner: Option<crate::closure::JsClosure>,
        function_id: u32,
        metadata_key: &'static str,
    ) -> bool {
        match owner {
            Some(c) => c.metadata_deleted(&self.gc_heap, metadata_key),
            None => self
                .function_deleted_metadata
                .contains(&(function_id, metadata_key)),
        }
    }

    pub(crate) fn callable_bag_read(
        &self,
        owner: Option<crate::closure::JsClosure>,
        function_id: u32,
    ) -> Option<JsObject> {
        match owner {
            Some(c) => c.own_props(&self.gc_heap),
            None => self
                .cached_roots()
                .function_user_props
                .get(&function_id)
                .map(crate::gc_trace::RootCell::get),
        }
    }

    /// Resolve a callable value's own-property bag directly (closure →
    /// per-instance body bag; bare function → template side table).
    /// Returns `None` for non-callables or callables with no expandos.
    /// Per-closure-instance deleted-metadata flags for a callable
    /// owner, `None` for bare template functions (global set applies).
    pub(crate) fn callable_deleted_flags(
        &self,
        owner: Option<crate::closure::JsClosure>,
    ) -> Option<(bool, bool)> {
        owner.map(|c| {
            (
                c.metadata_deleted(&self.gc_heap, "name"),
                c.metadata_deleted(&self.gc_heap, "length"),
            )
        })
    }

    /// As [`Self::callable_deleted_flags`] resolved from a value.
    pub(crate) fn callable_deleted_flags_for_value(&self, value: &Value) -> Option<(bool, bool)> {
        self.callable_deleted_flags(value.as_closure(&self.gc_heap))
    }

    pub(crate) fn callable_bag_for_value(&self, value: &Value) -> Option<JsObject> {
        if let Some(c) = value.as_closure(&self.gc_heap) {
            return c.own_props(&self.gc_heap);
        }
        if let Some(fid) = value.as_function() {
            return self
                .cached_roots()
                .function_user_props
                .get(&fid)
                .map(crate::gc_trace::RootCell::get);
        }
        None
    }

    /// §10.1.3 / §10.1.4 ordinary function `[[Extensible]]`.
    ///
    /// A closure is a distinct function object per evaluation of its
    /// definition, so its flag lives in the closure body. Interned
    /// `Value::function` templates own no body and keep theirs in the
    /// interpreter side table next to their expando bag.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots-isextensible>
    /// - <https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots-preventextensions>
    pub(crate) fn ordinary_function_is_extensible(
        &self,
        owner: Option<crate::closure::JsClosure>,
        function_id: u32,
    ) -> bool {
        match owner {
            Some(closure) => closure.is_extensible(&self.gc_heap),
            None => !self.function_non_extensible.contains(&function_id),
        }
    }

    pub(crate) fn ordinary_function_prevent_extensions(
        &mut self,
        owner: Option<crate::closure::JsClosure>,
        function_id: u32,
    ) {
        match owner {
            Some(closure) => closure.prevent_extensions(&mut self.gc_heap),
            None => {
                self.function_non_extensible.insert(function_id);
            }
        }
    }

    /// Own string-keyed property names for an ordinary function
    /// record, in spec creation order.
    ///
    /// Mirrors §10.2.4 OrdinaryFunctionCreate's installed metadata:
    /// `length`, `name`, and (for non-arrow callable shapes)
    /// `prototype` — plus any user-installed own properties that
    /// live in the function property cache. Each intrinsic key is
    /// suppressed if [`Self::function_deleted_metadata`] records a
    /// matching deletion, so the result agrees with
    /// [`Self::ordinary_function_own_property_descriptor`] and
    /// `hasOwnProperty`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-object.getownpropertynames>
    /// - <https://tc39.es/ecma262/#sec-ordinaryfunctioncreate>
    /// - <https://tc39.es/ecma262/#sec-makeconstructor>
    pub(crate) fn ordinary_function_own_property_keys(
        &self,
        context: &ExecutionContext,
        owner: Option<crate::closure::JsClosure>,
        function_id: u32,
    ) -> Vec<String> {
        let mut keys = Vec::new();
        let has_prototype = self
            .function_prototype_slot(context, owner, function_id)
            .is_some();
        let deleted = |key: &'static str| self.ordinary_metadata_deleted(owner, function_id, key);
        if !deleted("length") {
            keys.push("length".to_string());
        }
        if !deleted("name") {
            keys.push("name".to_string());
        }
        // §10.2.5 MakeConstructor defines `prototype` at creation, before any
        // user property.
        if has_prototype {
            keys.push("prototype".to_string());
        }
        if let Some(bag) = self.callable_bag_read(owner, function_id) {
            crate::object::with_properties(bag, &self.gc_heap, |p| {
                for k in p.keys() {
                    if k == "length" || k == "name" {
                        continue;
                    }
                    keys.push(k.to_string());
                }
            });
        }
        keys
    }

    /// Own string-keyed property names for constructor wrappers.
    ///
    /// `Value::ClassConstructor` stores the callable metadata
    /// (`length`, `name`) on the wrapped constructor value, while
    /// static methods live on a separate static-side object. The JS
    /// own-property surface observes both, plus the constructor's
    /// mandated `prototype` property.
    pub(crate) fn class_constructor_own_property_keys(
        &self,
        context: Option<&ExecutionContext>,
        class: ClassConstructor,
    ) -> Result<Vec<String>, VmError> {
        let ctor = class.ctor(&self.gc_heap);
        let function_id = ctor
            .as_function()
            .or_else(|| ctor.as_closure(&self.gc_heap).map(|c| c.cached_function_id));
        let ctor_owner = ctor.as_closure(&self.gc_heap);
        let mut keys = if let Some(function_id) = function_id {
            let Some(context) = context else {
                return Err(VmError::InvalidOperand);
            };
            self.ordinary_function_own_property_keys(context, ctor_owner, function_id)
        } else if let Some(native) = ctor.as_native_function() {
            native.own_property_keys(&self.gc_heap)
        } else if let Some(bound) = ctor.as_bound_function() {
            function_metadata::bound_own_property_keys(&bound, &self.gc_heap)
        } else if let Some(inner) = ctor.as_class_constructor() {
            self.class_constructor_own_property_keys(context, inner)?
        } else {
            Vec::new()
        };

        if !keys.iter().any(|key| key == "prototype") {
            keys.push("prototype".to_string());
        }

        let statics = class.statics(&self.gc_heap);
        // §15.7.14 — a static `name`/`length` member REDEFINES the
        // constructor's implicit property, so it keeps the implicit
        // slot's creation position (length, then name, before
        // `prototype`), not the statics-bag insertion position.
        for key in ["name", "length"] {
            if !keys.iter().any(|existing| existing == key)
                && crate::object::get_own_descriptor(statics, &self.gc_heap, key).is_some()
            {
                // "length" always heads the list; "name" follows any
                // existing "length".
                let pos = usize::from(key == "name" && keys.first().is_some_and(|k| k == "length"));
                keys.insert(pos, key.to_string());
            }
        }
        for key in crate::object::with_properties(statics, &self.gc_heap, |p| {
            p.keys().map(str::to_string).collect::<Vec<_>>()
        }) {
            if !keys.iter().any(|existing| existing == &key) {
                keys.push(key);
            }
        }
        // §10.1.11 OrdinaryOwnPropertyKeys — array-index keys come first
        // in ascending numeric order, then the remaining string keys in
        // creation order. The metadata + statics merge above preserves
        // creation order for the string keys but leaves integer-index
        // static names (e.g. `static [1]() {}`) interleaved, so lift
        // them to the front here.
        let mut indices: Vec<(u32, String)> = Vec::new();
        let mut strings: Vec<String> = Vec::with_capacity(keys.len());
        for key in keys {
            match crate::object::array_index_property_name(&key) {
                Some(idx) => indices.push((idx, key)),
                None => strings.push(key),
            }
        }
        if indices.is_empty() {
            return Ok(strings);
        }
        indices.sort_by_key(|(idx, _)| *idx);
        let mut ordered: Vec<String> = Vec::with_capacity(indices.len() + strings.len());
        ordered.extend(indices.into_iter().map(|(_, key)| key));
        ordered.extend(strings);
        Ok(ordered)
    }

    pub(crate) fn ordinary_function_own_property_descriptor(
        &mut self,
        context: Option<&ExecutionContext>,
        owner: Option<crate::closure::JsClosure>,
        function_id: u32,
        key: &str,
    ) -> Result<Option<object::PropertyDescriptor>, VmError> {
        if let Some(bag) = self.callable_bag_read(owner, function_id)
            && let Some(desc) = crate::object::get_own_descriptor(bag, &self.gc_heap, key)
        {
            return Ok(Some(desc));
        }
        // The implicit `prototype` slot. Its value is the hole until the
        // default object is allocated: callers that expose the value read it
        // through `materialized_function_prototype` first.
        if key == "prototype"
            && let Some(context) = context
            && let Some((value, writable)) =
                self.function_prototype_slot(context, owner, function_id)
        {
            return Ok(Some(object::PropertyDescriptor::data(
                value, writable, false, false,
            )));
        }
        let Some(metadata_key) = function_metadata::ordinary_function_metadata_key(key) else {
            return Ok(None);
        };
        if self.ordinary_metadata_deleted(owner, function_id, metadata_key) {
            return Ok(None);
        }
        let Some(context) = context else {
            return Ok(None);
        };
        let value = function_metadata::ordinary_function_intrinsic_property(
            context,
            &mut self.gc_heap,
            function_id,
            key,
        )?;
        Ok(Some(object::PropertyDescriptor::data(
            value, false, false, true,
        )))
    }

    /// Delete an ordinary function property after ruling out the implicit
    /// prototype. A configurable override and its metadata are one property.
    pub(crate) fn ordinary_function_delete_own_property(
        &mut self,
        owner: Option<crate::closure::JsClosure>,
        function_id: u32,
        key: &VmPropertyKey<'_>,
    ) -> Result<bool, otter_gc::OutOfMemory> {
        let metadata = key
            .string_name()
            .and_then(function_metadata::ordinary_function_metadata_key);
        self.with_handle_scope(|vm, scope| {
            let root = owner.map(|o| vm.scoped_value(scope, Value::closure(o)));
            if let Some(bag) = vm.callable_bag_read(owner, function_id)
                && !vm.delete_own_slot(bag, key)?
            {
                return Ok(false);
            }
            let owner = root.and_then(|root| vm.escape_scoped(root).as_closure(&vm.gc_heap));
            if let Some(metadata) = metadata {
                if let Some(closure) = owner {
                    closure.set_metadata_deleted(&mut vm.gc_heap, metadata, true);
                } else {
                    vm.function_deleted_metadata.insert((function_id, metadata));
                }
            }
            if let Some(owner) = owner {
                owner.release_empty_own_props(&mut vm.gc_heap);
            }
            Ok(true)
        })
    }

    /// Legacy magic `fn.caller` / `fn.arguments` read.
    /// `Some(value)` for an eligible sloppy ordinary function
    /// receiver (a live stack walk / arguments snapshot); `None`
    /// falls through to the poisoned %Function.prototype% accessors.
    pub(crate) fn legacy_restricted_property(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        name: &str,
    ) -> Result<Option<Value>, VmError> {
        let fid = receiver.as_function().or_else(|| {
            receiver
                .as_closure(&self.gc_heap)
                .map(|c| c.cached_function_id)
        });
        let Some(fid) = fid else {
            return Ok(None);
        };
        let owner = context
            .for_function(fid)
            .map_err(|_| VmError::InvalidOperand)?;
        let context = &*owner;
        if !self.legacy_function_metadata_eligible(context, fid) {
            return Ok(None);
        }
        match name {
            "caller" => Ok(Some(self.legacy_caller_value(context, receiver))),
            "arguments" => self
                .legacy_arguments_value(stack, context, receiver)
                .map(Some),
            _ => Ok(None),
        }
    }

    /// Legacy `fn.caller` / `fn.arguments` eligibility:
    /// only sloppy ordinary functions (not arrows, methods,
    /// generators, async functions) get the magic values; every other
    /// shape falls through to the poisoned %ThrowTypeError%
    /// accessors on %Function.prototype%.
    fn legacy_function_metadata_eligible(
        &self,
        context: &ExecutionContext,
        function_id: u32,
    ) -> bool {
        !context.function_is_strict(function_id)
            && !context.function_is_arrow(function_id)
            && context
                .function(function_id)
                .is_some_and(|f| !f.is_generator && !f.is_async && !f.is_method)
    }

    /// Legacy `fn.caller`: the function value of the
    /// nearest frame below `callee`'s innermost activation whose
    /// function is ordinary script code. `<main>` / eval-chunk /
    /// module frames are looked through (legacy `caller` sees past
    /// eval boundaries); strict, generator, and async callers are
    /// censored to `null`; no live activation yields `null`.
    fn legacy_caller_value(&self, context: &ExecutionContext, callee: Value) -> Value {
        let mut found = false;
        // Activations a compiled frame runs inlined are activations too.
        for activation in self.logical_activations() {
            if !found {
                found = activation.callee == callee;
                continue;
            }
            let function_id = activation.function_id;
            let Ok(owner) = context.for_function(function_id) else {
                continue;
            };
            let Some(function) = owner.exec_function(function_id) else {
                continue;
            };
            let is_main = owner
                .function(function_id)
                .is_none_or(|f| f.name == "<main>");
            if function.is_module || is_main {
                continue;
            }
            if owner.function_is_strict(function_id)
                || owner
                    .function(function_id)
                    .is_none_or(|f| f.is_generator || f.is_async)
            {
                return Value::null();
            }
            return activation.callee;
        }
        Value::null()
    }

    /// Legacy `fn.arguments`: a fresh snapshot object of
    /// the innermost live activation's arguments (`null` when the
    /// function is not executing). Exact when the frame captured its
    /// incoming argv (`needs_arguments` bodies); otherwise
    /// reconstructed from the parameter registers.
    fn legacy_arguments_value(
        &mut self,
        stack: &mut ActivationStack,
        _context: &ExecutionContext,
        callee: Value,
    ) -> Result<Value, VmError> {
        let mut args: Option<Vec<Value>> = None;
        // An activation a compiled frame runs inlined reads its actuals from
        // that frame's record; a physical one from its own frame.
        for activation in self.logical_activations() {
            if activation.callee != callee {
                continue;
            }
            if activation.inlined {
                args = activation.inlined_arguments;
                break;
            }
            // SAFETY: the published record stays live while it is linked.
            let frame = unsafe { &*activation.frame };
            let view = crate::ActiveFrameRef::from_frame(frame);
            let count = view.incoming_argument_count();
            args = Some(
                (0..count)
                    .map(|index| view.incoming_argument(index))
                    .collect::<Result<_, _>>()?,
            );
            break;
        }
        let Some(args) = args else {
            return Ok(Value::null());
        };
        self.with_allocation_roots(stack, |vm| {
            vm.with_handle_scope(|vm, scope| {
                let callee = vm.scoped_value(scope, callee);
                let actuals = vm.scoped_values(scope, &args);
                drop(args);
                let length = Value::number_i32(actuals.len() as i32);
                let mut obj = vm.alloc_bare_object()?;
                for (index, actual) in actuals.enumerate() {
                    let desc = object::PropertyDescriptor::data(
                        vm.escape_scoped(actual),
                        true,
                        true,
                        true,
                    );
                    object::define_own_property_in_place(
                        &mut obj,
                        &mut vm.gc_heap,
                        &index.to_string(),
                        desc,
                    )?;
                }
                let desc = object::PropertyDescriptor::data(length, true, false, true);
                object::define_own_property_in_place(&mut obj, &mut vm.gc_heap, "length", desc)?;
                let desc =
                    object::PropertyDescriptor::data(vm.escape_scoped(callee), true, false, true);
                object::define_own_property_in_place(&mut obj, &mut vm.gc_heap, "callee", desc)?;
                Ok(Value::object(obj))
            })
        })
    }

    pub(crate) fn finish_generator_function_prototype(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        proto: JsObject,
        parent: JsObject,
    ) -> Result<(), VmError> {
        self.with_handle_scope(|interp, scope| {
            let prototype = interp.scoped_value(scope, Value::object(proto));
            let parent = interp.scoped_value(scope, Value::object(parent));
            let iterator = interp.constructor_prototype_value("Iterator")?;
            if iterator.as_object().is_some() {
                let iterator = interp.scoped_value(scope, iterator);
                interp.scoped_set_prototype(scope, parent, Some(iterator))?;
            }
            let tag_name = match context.function(function_id) {
                Some(function) if function.is_async_generator => "AsyncGenerator",
                _ => "Generator",
            };
            interp
                .define_to_string_tag(interp.escape_scoped(parent), tag_name)
                .map_err(|error| match error {
                    crate::js_surface::JsSurfaceError::OutOfMemory(error) => VmError::from(error),
                    crate::js_surface::JsSurfaceError::DefinePropertyFailed(_) => {
                        VmError::TypeError
                    }
                })?;
            interp.scoped_set_prototype(scope, prototype, Some(parent))?;
            Ok(())
        })
    }
}
