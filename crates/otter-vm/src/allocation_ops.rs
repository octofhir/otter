//! Allocation opcode helpers.
//!
//! These helpers allocate VM heap objects for bytecode instructions that do not
//! alter the call stack. They sit behind the dense executable operand format so
//! the main dispatch loop can keep allocation tails out of `lib.rs`.
//!
//! # Contents
//! - Object literal allocation and creation in a caller-selected prototype shape.
//! - Fixed-layout iterator results with a rooted cold layout lookup.
//! - Array allocation from a collector-rewritable element slice.
//! - Dense virtual-object materialization from scoped fields and live frame actuals.
//! - Dense appends with lazy frame publication for spread/rest lowering.
//! - Iterator state allocation for native and interpreter callers.
//!
//! # Invariants
//! - Dispatch collects verified register operands before entering the value kernels.
//! - Value kernels leave register publication and PC advancement to their caller.
//! - Empty objects and arrays select their own source-function realm through
//!   `literal_allocation`, including native inlined slow transitions.
//! - Object-with-prototype allocation parks both object and prototype in a
//!   handle scope before either raw handle is used after a possible scavenge.
//! - A runtime turn already owns its native frames and call inputs. A detached
//!   allocation publishes the input queue only until the allocation finishes.
//!   Root discovery follows the compiler-reader handshake.
//! - Virtual-object dependencies and scalar fields stay in one handle scope
//!   and are re-read after every allocation, so moving collection cannot stale
//!   an earlier identity or a later recipe input.
//!
//! # See also
//! - [`crate::array`]
//! - [`crate::object`]
//! - [`crate::executable`]

use crate::activation_stack::ActivationStack;
use crate::heap_read::RootCurrent as _;
use crate::{ExecutionContext, Interpreter, IteratorHandle, IteratorState, Value, VmError, regexp};

impl Interpreter {
    /// Allocate a null-prototype object in the current realm.
    pub(crate) fn alloc_bare_object(&mut self) -> Result<crate::JsObject, VmError> {
        self.alloc_shaped_object(self.null_prototype_root())
    }

    /// The shape fixes the prototype and the inline geometry. Pending values
    /// belong to the caller's scope, never to an array of stack addresses.
    pub(crate) fn alloc_shaped_object(
        &mut self,
        root: crate::object::ShapeHandle,
    ) -> Result<crate::JsObject, VmError> {
        crate::object::alloc_object_with_shape_roots(&mut self.gc_heap, root, &mut |_| {})
            .map_err(VmError::from)
    }

    /// Both namespace phases have a null prototype and are non-extensible.
    /// Only the tag is stored on the object. Exports stay live through the record.
    pub(crate) fn alloc_module_namespace_object(
        &mut self,
        env: crate::object::JsObject,
        module_url: std::sync::Arc<str>,
        deferred: bool,
    ) -> Result<crate::object::JsObject, otter_gc::OutOfMemory> {
        self.with_handle_scope(|interp, scope| {
            // The pending host payload traces the environment until installation.
            let shape_root = interp.null_prototype_root();
            let obj = crate::object::alloc_traced_host_object_with_shape_roots(
                &mut interp.gc_heap,
                shape_root,
                crate::object::ModuleNamespaceData::new(env, module_url, deferred),
                &mut |_| {},
            )?;
            let obj = interp.scoped_value(scope, Value::object(obj));
            let module_str = crate::JsString::from_str(
                if deferred {
                    "Deferred Module"
                } else {
                    "Module"
                },
                &mut interp.gc_heap,
            )?;
            let module_str = interp.scoped_value(scope, Value::string(module_str));
            let tag_sym = interp
                .well_known_symbols()
                .get(crate::symbol::WellKnown::ToStringTag);
            let obj_raw = interp
                .escape_scoped(obj)
                .as_object()
                .expect("rooted module namespace remains an object");
            let module_str = interp.escape_scoped(module_str);
            crate::object::define_own_symbol_property(
                obj_raw,
                &mut interp.gc_heap,
                tag_sym,
                crate::object::PropertyDescriptor::data(module_str, false, false, false),
            )?;
            // §10.4.6 namespaces are non-extensible from creation.
            let obj_raw = interp
                .escape_scoped(obj)
                .as_object()
                .expect("rooted module namespace remains an object");
            crate::object::prevent_extensions(&mut { obj_raw }, &mut interp.gc_heap)?;
            Ok(interp
                .escape_scoped(obj)
                .as_object()
                .expect("rooted module namespace remains an object"))
        })
    }

    /// The slab allocator traces the exclusively borrowed input until the
    /// array owns the elements. Callers must not reuse the inputs afterwards.
    pub(crate) fn alloc_array_from_pending(
        &mut self,
        values: &mut [Value],
    ) -> Result<crate::array::JsArray, VmError> {
        self.alloc_array_at_site(values, otter_gc::SitePlacement::Young(0))
    }

    pub(crate) fn alloc_array_at_site(
        &mut self,
        values: &mut [Value],
        placement: otter_gc::SitePlacement,
    ) -> Result<crate::array::JsArray, VmError> {
        let array = crate::array::from_values_with_roots(
            &mut self.gc_heap,
            values,
            placement,
            &mut |_| {},
        )?;
        self.register_array_prototype_override(array)
            .map_err(VmError::from)
    }

    /// The pending body traces the state and its creation-realm prototype
    /// together. An absent override selects the stable default-realm roots.
    /// Iterator handles remain tenured for native drains.
    pub(crate) fn allocate_iterator_body(
        &mut self,
        state: IteratorState,
    ) -> Result<IteratorHandle, otter_gc::OutOfMemory> {
        let prototype = if self.active_realm_is_extra {
            state
                .builtin_origin()
                .and_then(|kind| self.active_realm_iterator_prototype_for(kind))
                .map(Value::object)
        } else {
            None
        };
        self.gc_heap
            .alloc_old(crate::iterator_state::IteratorBody::new(state, prototype))
    }

    /// Keep a suspended helper and its callback alive until the child can
    /// be installed. The child state traces its own inputs during allocation.
    pub(crate) fn alloc_child_iterator(
        &mut self,
        parent: IteratorHandle,
        state: IteratorState,
    ) -> Result<IteratorHandle, VmError> {
        let scope = otter_gc::HandleScope::new(self.gc_heap.handle_stack());
        scope.local(parent, &self.gc_heap);
        self.alloc_runtime_iterator(state)
    }

    pub(crate) fn alloc_runtime_iterator(
        &mut self,
        state: IteratorState,
    ) -> Result<IteratorHandle, VmError> {
        self.allocate_iterator_body(state).map_err(VmError::from)
    }

    /// The record allocator forwards both fields in place. Only the first
    /// layout lookup can collect before the fields reach the allocator.
    pub(crate) fn make_iterator_result(
        &mut self,
        value: Value,
        done: bool,
    ) -> Result<Value, VmError> {
        let (layout, value) = match self.realm_intrinsics().iterator_result {
            Some(layout) => (layout, value),
            None => self.prepare_iterator_result(value)?,
        };
        self.allocate_object_with_layout(
            layout,
            &mut [value, Value::boolean(done)],
            otter_gc::SitePlacement::Young(0),
        )
    }

    #[cold]
    fn prepare_iterator_result(
        &mut self,
        value: Value,
    ) -> Result<(crate::handles::ObjectLayout, Value), VmError> {
        self.with_handle_scope(|vm, scope| {
            let value = vm.scoped_value(scope, value);
            let tag = vm.host_atom("IteratorResult");
            let keys = [vm.host_atom("value"), vm.host_atom("done")];
            let layout = vm.object_layout_for_atoms(&tag, &[&keys[0], &keys[1]])?;
            vm.realm_intrinsics_mut().iterator_result = Some(layout);
            Ok((layout, vm.escape_scoped(value)))
        })
    }

    /// `(value, done)` of a generator result record. One of the realm's
    /// iterator-result hidden class is read by slot; any other object (a
    /// `yield*` delegate's own record) through ordinary data lookups.
    pub(crate) fn iterator_result_parts(&self, record: crate::object::JsObject) -> (Value, bool) {
        let heap = &self.gc_heap;
        if let Some(layout) = self.realm_intrinsics().iterator_result
            && crate::object::shape_id(record, heap) == layout.shape_id()
            && let (Some(value), Some(done)) = (
                crate::object::data_slot_value_at(record, heap, 0),
                crate::object::data_slot_value_at(record, heap, 1),
            )
        {
            return (value, done.to_boolean(heap));
        }
        let value = crate::object::get(record, heap, "value").unwrap_or(Value::undefined());
        let done = crate::object::get(record, heap, "done")
            .unwrap_or(Value::undefined())
            .to_boolean(heap);
        (value, done)
    }

    /// §7.4.12 CreateIteratorResultObject — OrdinaryObjectCreate
    /// (%Object.prototype%) with `value` and `done`, built in one allocation
    /// of the realm's cached iterator-result hidden class.
    pub(crate) fn scoped_iterator_result<'s>(
        &mut self,
        scope: &'s crate::handles::HandleScope,
        value: crate::Local<'_>,
        done: bool,
    ) -> Result<crate::Local<'s>, VmError> {
        if !self.handle_arena.owns(value) {
            return Err(VmError::TypeMismatch);
        }
        let result = self.make_iterator_result(self.escape_scoped(value), done)?;
        Ok(self.scoped_value(scope, result))
    }

    /// Allocate directly in the final shape. A caller with a detached
    /// activation stack publishes it around the whole operation.
    pub(crate) fn alloc_object_with_prototype(
        &mut self,
        prototype: Value,
    ) -> Result<crate::JsObject, VmError> {
        let root = crate::object::root_for_prototype_value(
            &mut self.gc_heap,
            Some(prototype),
            crate::object::ShapeState::ORDINARY,
            &mut |_| {},
        )?;
        self.shape_runtime.register_shape(&self.gc_heap, root);
        crate::object::alloc_object_with_shape_roots(&mut self.gc_heap, root, &mut |_| {})
            .map_err(VmError::from)
    }

    pub(crate) fn alloc_stack_array(
        &mut self,
        stack: &ActivationStack,
        mut values: impl AsMut<[Value]>,
    ) -> Result<crate::array::JsArray, VmError> {
        self.with_allocation_roots(stack, |vm| vm.alloc_array_from_pending(values.as_mut()))
    }

    /// [`crate::array::slice_plain_dense`] of `source` under the stack's
    /// roots, with the realm's array prototype override applied; `None` for
    /// an array it does not take.
    pub(crate) fn alloc_stack_rooted_array_slice(
        &mut self,
        stack: &ActivationStack,
        mut source: crate::array::JsArray,
        range: impl FnOnce(usize) -> std::ops::Range<usize>,
    ) -> Option<Result<crate::array::JsArray, VmError>> {
        self.with_allocation_roots(stack, |vm| {
            let array = match crate::array::slice_plain_dense(
                &mut vm.gc_heap,
                &mut source,
                range,
                &mut |_| {},
            )? {
                Ok(array) => array,
                Err(error) => return Some(Err(VmError::from(error))),
            };
            Some(
                vm.register_array_prototype_override(array)
                    .map_err(VmError::from),
            )
        })
    }

    pub(crate) fn alloc_stack_iterator(
        &mut self,
        stack: &ActivationStack,
        state: IteratorState,
    ) -> Result<IteratorHandle, VmError> {
        self.with_allocation_roots(stack, |vm| {
            vm.allocate_iterator_body(state).map_err(VmError::from)
        })
    }

    /// The complete hidden class of one static object-literal site, cached by
    /// function and key run. Resolve the isolate layout once. The compiler
    /// root set marks the nonmoving shape until the source is evicted.
    pub(crate) fn object_literal_layout(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        first_key: u32,
        count: usize,
    ) -> Result<crate::object::ShapeHandle, VmError> {
        if let Some(&shape) = self.object_literal_layouts().get(&(function_id, first_key)) {
            return Ok(shape);
        }
        let keys = (0..count as u32)
            .map(|offset| {
                context
                    .string_constant_str_for_function(function_id, first_key + offset)
                    .map(str::to_owned)
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(VmError::InvalidOperand)?;
        let keys = keys.iter().map(String::as_str).collect::<Vec<_>>();
        let layout = self.object_layout(&keys)?;
        let shape = self.object_layout_shape(layout, count)?;
        self.object_literal_layouts_mut()
            .insert((function_id, first_key), shape);
        Ok(shape)
    }

    /// Validate an embedding layout before using it in this isolate.
    fn object_layout_shape(
        &self,
        layout: crate::handles::ObjectLayout,
        count: usize,
    ) -> Result<crate::object::ShapeHandle, VmError> {
        if count != layout.len() || !layout.belongs_to(&self.handle_arena) {
            return Err(VmError::InvalidOperand);
        }
        self.shape_runtime
            .handle_for_id(&self.gc_heap, layout.shape_id())
            .ok_or(VmError::TypeMismatch)
    }

    /// Allocate an ordinary object of `layout` whose slots hold `values` from
    /// its first observable moment. `values` are rooted, and rewritten in
    /// place, across the allocation.
    pub(crate) fn allocate_object_with_layout(
        &mut self,
        layout: crate::handles::ObjectLayout,
        values: &mut [Value],
        placement: otter_gc::SitePlacement,
    ) -> Result<Value, VmError> {
        let shape = self.object_layout_shape(layout, values.len())?;
        self.allocate_object_with_shape(shape, values, placement)
    }

    pub(crate) fn allocate_object_with_shape(
        &mut self,
        shape: crate::object::ShapeHandle,
        values: &mut [Value],
        placement: otter_gc::SitePlacement,
    ) -> Result<Value, VmError> {
        if crate::object::shape_body::property_count_of(shape) as usize != values.len() {
            return Err(VmError::InvalidOperand);
        }
        // The object allocator owns the shape and value roots.
        let object = crate::object::alloc_object_with_shape_and_values_roots(
            &mut self.gc_heap,
            shape,
            values,
            placement,
            &mut |_| {},
        )
        .map_err(VmError::from)?;
        Ok(Value::object(object))
    }

    /// Materialize a verified dense virtual-object graph while one handle
    /// scope keeps every earlier allocation current across moving collection.
    pub(crate) fn materialize_virtual_objects(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame: &mut crate::ActiveFrameMut<'_>,
        recipes: &[crate::deopt::VirtualObject<crate::deopt::VirtualMaterializationValue>],
    ) -> Result<Vec<Value>, VmError> {
        use crate::deopt::VirtualMaterializationValue as Input;

        self.with_handle_scope(|interp, scope| {
            // Validate the complete dependency order before publishing any
            // identity. Only scalar occurrences need roots in advance. Edges
            // refer to the one root table of completed allocations.
            let mut scalars = Vec::new();
            for (index, recipe) in recipes.iter().enumerate() {
                if recipe.id.0 as usize != index
                    || !recipe.kind.accepts_field_count(recipe.fields.len())
                {
                    return Err(VmError::InvalidOperand);
                }
                for &input in &recipe.fields {
                    match input {
                        Input::Value(value) => scalars.push(interp.scoped_value(scope, value)),
                        Input::VirtualObject(child) if (child.0 as usize) < index => {}
                        Input::VirtualObject(_) => return Err(VmError::InvalidOperand),
                    }
                }
            }
            let mut scalars = scalars.into_iter();
            let mut roots = Vec::with_capacity(recipes.len());
            for recipe in recipes {
                let fields = recipe
                    .fields
                    .iter()
                    .map(|input| {
                        let root = match input {
                            Input::Value(_) => scalars.next().expect("rooted scalar occurrence"),
                            Input::VirtualObject(child) => roots[child.0 as usize],
                        };
                        interp.escape_scoped(root)
                    })
                    .collect::<Vec<_>>();
                let value = match recipe.kind {
                    crate::deopt::VirtualObjectKind::PlainObject => {
                        interp.allocate_object_in_active_realm()?
                    }
                    crate::deopt::VirtualObjectKind::FixedArray => interp
                        .allocate_array_in_active_realm(
                            fields,
                            otter_gc::SitePlacement::Young(0),
                        )?,
                    crate::deopt::VirtualObjectKind::Shaped { shape } => {
                        interp.materialize_shaped_object(shape, fields)?
                    }
                    crate::deopt::VirtualObjectKind::Closure { function_id, pc } => {
                        let owner = context
                            .for_function(function_id)
                            .map_err(|_| VmError::InvalidOperand)?;
                        let function = owner
                            .exec_function(function_id)
                            .ok_or(VmError::InvalidOperand)?;
                        let instruction = function
                            .instr_at_index(pc as usize)
                            .ok_or(VmError::InvalidOperand)?;
                        if function.op(instruction) != otter_bytecode::Op::MakeClosure {
                            return Err(VmError::InvalidOperand);
                        }
                        let constant = function
                            .const_index(instruction, 1)
                            .ok_or(VmError::InvalidOperand)?;
                        let [captured, lexical_this, lexical_new_target] = fields.as_slice() else {
                            return Err(VmError::InvalidOperand);
                        };
                        interp.make_closure_value(
                            &owner,
                            constant,
                            *captured,
                            *lexical_this,
                            *lexical_new_target,
                        )?
                    }
                    crate::deopt::VirtualObjectKind::StrictArguments => {
                        if !context
                            .exec_function(frame.function_id())
                            .is_some_and(crate::CodeBlock::has_strict_entry_arguments)
                        {
                            return Err(VmError::InvalidOperand);
                        }
                        // Publish the same activation identity as CollectArguments.
                        // The scope above holds all physical inputs through collection.
                        interp.jit_materialize_arguments(context, stack, frame)?
                    }
                    // Earlier recipes may have moved the actuals. Load
                    // the traced window only when this array is allocated.
                    crate::deopt::VirtualObjectKind::RestArray { skip } => interp
                        .allocate_array_in_active_realm(
                            frame.as_ref().copy_actuals(usize::from(skip))?,
                            otter_gc::SitePlacement::Young(0),
                        )?,
                };
                roots.push(interp.scoped_value(scope, value));
            }
            debug_assert_eq!(scalars.len(), 0);
            Ok(roots
                .iter()
                .map(|root| interp.escape_scoped(*root))
                .collect())
        })
    }

    /// An ordinary object of the exact hidden class `shape` holding `fields`
    /// in its slots, as a scalar-replaced allocation is rebuilt at a deopt.
    fn materialize_shaped_object(
        &mut self,
        shape: u32,
        mut fields: Vec<Value>,
    ) -> Result<Value, VmError> {
        if shape == 0 || !shape.is_multiple_of(8) {
            return Err(VmError::InvalidOperand);
        }
        // SAFETY: the deoptimizing code names this hidden class and roots it
        // for as long as it lives; old-space shapes never move.
        let shape: crate::object::ShapeHandle = unsafe { otter_gc::Gc::from_offset(shape) };
        if crate::object::shape_body::property_count_of(shape) as usize != fields.len()
            || crate::object::shape_body::is_dictionary_of(shape)
        {
            return Err(VmError::InvalidOperand);
        }
        // The allocator roots its shape and pending fields together.
        let object = crate::object::alloc_object_with_shape_and_values_roots(
            &mut self.gc_heap,
            shape,
            &mut fields,
            otter_gc::SitePlacement::Young(0),
            &mut |_| {},
        )
        .map_err(VmError::from)?;
        Ok(Value::object(object))
    }

    /// A fresh RegExp of the literal at constant `idx` of the chunk owning
    /// `function_id`, a representation-neutral value operation shared by
    /// interpreter and compiled tiers: the site resolves its program once
    /// ([`Self::resolve_regexp_literal_site`]), then every evaluation is one
    /// young birth.
    pub(crate) fn load_regexp_literal_value(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        idx: u32,
    ) -> Result<Value, VmError> {
        // The literal lives in the pool of the chunk that owns the function,
        // which keys its site: an inlined body, a lazily compiled body or a
        // builtin-driven frame may run under another chunk's context.
        let owner = context
            .for_function(function_id)
            .map_err(|_| VmError::InvalidOperand)?;
        let key = owner.constant_cache_key(idx);
        let site = match self.regexp_literals().get(&key) {
            Some(site) => *site,
            None => {
                let site = self.resolve_regexp_literal_site(&owner, function_id, idx)?;
                self.regexp_literals_mut().insert(key, site);
                site
            }
        };
        let regex = regexp::JsRegExp::fresh(
            &mut self.gc_heap,
            site.pattern,
            site.flags,
            site.legacy_features_enabled,
        )
        .map_err(|e| self.err_invalid_regexp((e.to_string()).into()))?;
        self.register_regexp_realm_proto(regex);
        Ok(Value::regexp(regex))
    }

    /// Resolve a regex literal site once: compile its pattern through the
    /// per-isolate cache and decide its legacy statics.
    ///
    /// The pattern is read from the pool of the chunk that owns
    /// `function_id`, not from the ambient context: a frame driven by a
    /// builtin (an `Array.prototype` callback, say) runs under its caller's
    /// context, and a literal in another chunk indexes a different pool.
    pub(crate) fn resolve_regexp_literal_site(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        idx: u32,
    ) -> Result<regexp::RegExpLiteralSite, VmError> {
        let (pattern_utf16, flag_str) = context
            .regexp_constant_for_function(function_id, idx)
            .ok_or(VmError::InvalidOperand)?;
        let flags = regexp::RegExpFlags::parse(flag_str)
            .map_err(|e| self.err_invalid_regexp((e.to_string()).into()))?;
        let pattern =
            regexp::RegexCompileCache::get_or_compile(&mut self.gc_heap, pattern_utf16, flags)
                .map_err(|e| self.err_invalid_regexp((e.to_string()).into()))?;
        // §B.2.4 — a match run by engine-hosted builtin code must not
        // publish into the realm's `RegExp.lastMatch` and friends, the
        // same exemption a self-hosted builtin gets elsewhere. Without
        // it every `console.log` overwrites what user code just matched.
        let engine_hosted = context
            .exec_function(function_id)
            .is_some_and(|block| module_is_engine_hosted(block.module_url()));
        Ok(regexp::RegExpLiteralSite {
            pattern,
            flags,
            legacy_features_enabled: !engine_hosted,
        })
    }

    /// Typed JIT allocation operation for `LoadRegExp`: materialize a fresh
    /// RegExp from the constant-pool `(pattern, flags)` through the isolate
    /// compile cache and publish it to the canonical activation. Compiled code
    /// owns PC progress.
    ///
    /// # Errors
    /// Propagates an invalid-pattern `SyntaxError` and allocation failure.
    pub fn jit_runtime_load_regexp(
        &mut self,
        context: &ExecutionContext,
        frame: &mut crate::ActiveFrameMut<'_>,
        dst: u16,
        idx: u32,
    ) -> Result<(), VmError> {
        let function_id = frame.function_id();
        let value = self.load_regexp_literal_value(context, function_id, idx)?;
        frame.write(dst, value)
    }

    /// Only a declined dense append needs a published PC and stack roots.
    /// Publication must not allocate or reenter before reservation takes
    /// ownership of the two live operands.
    #[inline]
    pub(crate) fn push_array_operands<'a>(
        &mut self,
        array: crate::array::JsArray,
        value: Value,
        publish: impl FnOnce() -> &'a ActivationStack,
    ) -> Result<(), VmError> {
        if crate::array::try_push_without_collection(array, &mut self.gc_heap, value).is_some() {
            return Ok(());
        }
        self.with_allocation_roots(publish(), |vm| {
            crate::array::reserve_and_push(array, &mut vm.gc_heap, value, 0)
        })?;
        Ok(())
    }
}

/// Whether a module URL names engine-hosted builtin code rather than a
/// user module. Hosted shims (`node:*`, `internal/*`, `otter:*`) are the
/// engine's own implementation surface.
fn module_is_engine_hosted(module_url: &str) -> bool {
    module_url.starts_with("node:")
        || module_url.starts_with("internal/")
        || module_url.starts_with("otter:")
}
