//! Compiled call-family, arguments, and tail-call transitions.
//!
//! # Contents
//! - `CollectArguments` construction shared by interpreter frames and
//!   compiled activations, including stack-owned frames whose generated
//!   caller published the actual arguments after the register window.
//! - Synchronous full-completion siblings for frame-pushing call/construct
//!   helpers.
//! - Scoped method lookup and non-allocating feedback probes shared with dispatch.
//! - Packed-operand dispatch for the spread call/construct stub.
//!
//! # Invariants
//! - Calls and constructions append to the current rooted activation stack;
//!   JIT code owns no parallel JS call semantics.
//! - No frame borrow survives reentrant completion; the destination is
//!   re-borrowed from the published stack afterwards.
//! - A compiled generic method call records its attempt before receiver or
//!   method lookup, matching interpreter dispatch and invalidating any stale
//!   cold-exit snapshot even when lookup throws.
//! - Resolved explicit-receiver and forwarded targets use the same bounded
//!   CodeBlock feedback and invalidate stale caller generations on target growth.
//! - Spread validation order matches interpreter dispatch. The call trampoline
//!   owns the live argument span from entry through completion; property lookup
//!   roots its receiver and arguments separately until the callee is resolved.
//! - A local roots the parameter context from lookup through the final barrier.
//! - Elided mapped arguments read live parameter-context slots; after
//!   materialization,
//!   forwarding reads the actual arguments object through CreateListFromArrayLike.
//! - Arguments receivers start on the final shape's prototype/capacity root;
//!   initialization cannot change their persistent inline footprint.
//!
//! # See also
//! - [`crate::Interpreter::do_call_spread`]
//! - [`crate::Interpreter::do_construct_spread`]

use crate::heap_read::RootCurrent as _;
use crate::native_abi::CommittedValueError;
use otter_bytecode::{ArgumentBindingStorage, ArgumentsObjectKind, Op};
use smallvec::SmallVec;

use crate::{
    ExecutionContext, Interpreter, Value, VmError, activation_stack::ActivationStack,
    interp::helpers::is_constructor_runtime, read_register, write_register,
};

impl Interpreter {
    /// Resolve the callable of one published `CallMethodValue` site through
    /// the interpreter's method caches and record its method/call feedback.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn jit_runtime_resolve_method(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        function_id: u32,
        call_pc: u32,
        receiver_root: crate::Local<'_>,
        name_index: u32,
        args_len: usize,
    ) -> Result<Value, CommittedValueError> {
        let function = context
            .exec_function(function_id)
            .ok_or(VmError::InvalidOperand)
            .map_err(CommittedValueError::Fatal)?;
        self.record_call_attempt_feedback(function, call_pc);
        self.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Reentrant);
        let mut receiver = self.escape_scoped(receiver_root);
        if receiver.is_nullish() {
            let name = context
                .string_constant_str_for_function(function_id, name_index)
                .map(str::to_owned);
            return Err(CommittedValueError::JavaScript(
                self.nullish_read_error(&receiver, name.as_deref()),
            ));
        }
        let feedback_site = context.property_ic_site(function_id, call_pc);
        let property_slot = context.property_feedback_slot(
            function_id,
            call_pc,
            crate::property_ic::PropertyIcKind::Load,
        );
        let capture_site =
            feedback_site.is_some_and(|site| !self.method_site_feedback_saturated(site));
        // The interpreter and compiled site share one data handler.
        // Preparing a miss can allocate, so every fallback resumes from
        // the receiver root.
        let mut method = Value::undefined();
        let mut capture = capture_site;
        if receiver.as_array().is_some()
            && let Some(site) = feedback_site
            && let Some((_, callable)) = self.cached_builtin(site, receiver).or_else(|| {
                let name = context.string_constant_str_for_function(function_id, name_index)?;
                self.resolve_builtin(site, receiver, name)
            })
        {
            method = callable;
            capture = false;
        }
        if method.is_undefined()
            && capture
            && let Some(site) = feedback_site
            && let Some(recorded) =
                self.recorded_method_call(site, property_slot, receiver, args_len)
        {
            method = recorded;
            capture = false;
        }
        let method_site = capture
            .then(|| self.method_site_for_receiver(context, function_id, name_index, &mut receiver))
            .flatten();
        // Shape migration may allocate and relocate the receiver. The
        // scoped receiver is the canonical root used by all resolution
        // steps below.
        self.set_scoped(receiver_root, receiver);
        if method.is_undefined()
            && let Some(slot) = property_slot
            && let Some(obj) = receiver.as_object()
        {
            method = self
                .resolve_method_ic(obj, slot, || {
                    context.property_atom_for_function(function_id, name_index)
                })
                .filter(|method| self.is_callable_runtime(method))
                .unwrap_or(Value::UNDEFINED);
            // A missed resolution may have prepared the receiver's chain,
            // which allocates.
            receiver = self.escape_scoped(receiver_root);
        }
        if method.is_undefined()
            && let Some(slot) = property_slot
            && let Some(key) = context.property_atom_for_function(function_id, name_index)
        {
            if let Some(found) = self
                .projected_load(slot, receiver, key)
                .and_then(crate::property_ic::LoadHit::value)
                && self.is_callable_runtime(&found)
            {
                method = found;
            }
            // Preparing a function's bag can relocate the receiver.
            receiver = self.escape_scoped(receiver_root);
        }
        if method.is_undefined() {
            let method_key = context
                .property_atom_for_function(function_id, name_index)
                .ok_or(VmError::InvalidOperand)
                .map_err(CommittedValueError::Fatal)?;
            receiver = self.escape_scoped(receiver_root);
            method = self
                .get_method_value_for_call(context, stack, receiver, method_key)?
                .unwrap_or_else(Value::undefined);
            receiver = self.escape_scoped(receiver_root);
        }
        if !self.is_callable_runtime(&method) {
            return Err(CommittedValueError::JavaScript(VmError::NotCallable));
        }

        // Match interpreter dispatch's resolved-target publication. A
        // target is recorded only when the pre-call receiver/holder shape
        // program names the exact data slot that produced this callable.
        // Accessors, proxies, exotic receivers, and deep chains therefore
        // remain unrecorded rather than weakening the generated guard.
        // A receiver no guard can describe gets no record, so without
        // saturation the site would repeat this capture on every call.
        if capture
            && method_site.is_none()
            && receiver.as_object().is_some()
            && let Some(feedback_site) = feedback_site
        {
            self.saturate_method_site_feedback(feedback_site);
        }
        if let (Some(feedback_site), Some(method_site)) = (feedback_site, method_site) {
            if let Some(target) = self.method_feedback_target(method, args_len) {
                self.publish_method_target(function, feedback_site, method_site, target);
            } else {
                self.saturate_method_site_feedback(feedback_site);
            }
        }
        // `f.call(thisArg, ...)` with the intrinsic `call` runs `f`: the
        // site records that target for the optimizing tier.
        let receiver = self.escape_scoped(receiver_root);
        if let Some(target) = self.function_prototype_call_target(method, receiver) {
            let _ = self.record_ordinary_call_feedback(function, call_pc, target);
        }
        Ok(method)
    }

    /// The cached method of a shaped receiver whose resolution `site`
    /// already records, or `None` when the call would change its feedback.
    /// A recorded call skips the layout capture (chain migration, lookup and
    /// shape registration). Runs no user code and never allocates.
    pub(crate) fn recorded_method_call(
        &mut self,
        site: usize,
        property_slot: Option<crate::feedback::PropertyFeedbackSlot<'_>>,
        receiver: Value,
        args_len: usize,
    ) -> Option<Value> {
        let obj = receiver.as_object()?;
        if crate::object::keyed_shape(obj, &self.gc_heap).is_null() {
            return None;
        }
        // A miss that prepares a prototype may move obj. This feedback-only
        // check reads existing caches and leaves preparation to rooted lookup.
        let slot = property_slot?;
        let method = slot.probe_load(obj, &self.gc_heap)?;
        slot.record_hit();
        let recv_shape = crate::object::shape_id(obj, &self.gc_heap);
        let target = self.method_feedback_target(method, args_len)?;
        self.method_feedback_records(site, recv_shape, target)
            .then_some(method)
    }

    /// The identity a method-site distribution records for `method`.
    fn method_feedback_target(
        &self,
        method: Value,
        args_len: usize,
    ) -> Option<crate::interp::MethodFeedbackTarget> {
        if let Some(fid) = method.as_function().or_else(|| {
            method
                .as_closure(&self.gc_heap)
                .map(|closure| closure.function_id())
        }) {
            return Some(crate::interp::MethodFeedbackTarget::Function(fid));
        }
        let declaration = crate::jit_static_native::jit_static_call_target(
            method.as_native_function()?,
            &self.gc_heap,
        )?;
        (usize::from(declaration.argument_count) == args_len && !declaration.this_operand)
            .then_some(crate::interp::MethodFeedbackTarget::NativeLeaf(
                declaration.leaf_stub_id,
            ))
    }

    /// Complete one explicit-receiver call for a published compiled frame:
    /// the callee value is already resolved, so only call-target feedback and
    /// the canonical rooted call remain.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn jit_runtime_call_with_this_values(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        function_id: u32,
        call_pc: u32,
        callee: Value,
        receiver: Value,
        args: SmallVec<[Value; 8]>,
    ) -> Result<Value, VmError> {
        let function = context
            .exec_function(function_id)
            .ok_or(VmError::InvalidOperand)?;
        self.record_call_attempt_feedback(function, call_pc);
        self.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Reentrant);
        self.jit_runtime_stats.jit_to_rust_call_transitions = self
            .jit_runtime_stats
            .jit_to_rust_call_transitions
            .saturating_add(1);
        self.record_resolved_call_feedback(function, call_pc, callee, receiver);
        self.run_callable_sync_rooted(stack, Some(context), &callee, receiver, args)
    }

    /// Complete one `new` for a published compiled frame whose site owns no
    /// generated construct edge: record the attempt and the resolved target so
    /// the site can settle, then run the canonical rooted construct.
    pub(crate) fn jit_runtime_construct_values(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        function_id: u32,
        call_pc: u32,
        callee: Value,
        args: SmallVec<[Value; 8]>,
    ) -> Result<Value, VmError> {
        let function = context
            .exec_function(function_id)
            .ok_or(VmError::InvalidOperand)?;
        self.record_call_attempt_feedback(function, call_pc);
        self.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Reentrant);
        // §13.3.5.1.1 step 7 — `new` of a value without [[Construct]] throws,
        // exactly as the interpreter's `Op::New`; natives that are callable
        // but not constructors must never run as a construct.
        if !is_constructor_runtime(&callee, context, &self.gc_heap) {
            return Err(VmError::NotCallable);
        }
        self.jit_runtime_stats.jit_to_rust_call_transitions = self
            .jit_runtime_stats
            .jit_to_rust_call_transitions
            .saturating_add(1);
        if let Some(target) = self.staged_bytecode_target(callee) {
            let _ = self.record_ordinary_call_feedback(function, call_pc, target);
        }
        let mut callee = callee;
        let mut new_target = callee;
        let mut args = args;
        self.observe_class_constructor_field_transitions_rooted(
            context,
            &mut callee,
            &mut new_target,
            &mut args,
        )?;
        self.run_construct_sync_rooted(stack, context, &callee, callee, args, 0)
    }

    /// Final hidden class of an `arguments` object: index keys, `length`,
    /// `callee` and `@@iterator`, built through the ordinary transition table
    /// so every arguments object of one arity shares a shape and stays
    /// IC-cacheable. Uncached above the arity cap, but still shaped — the
    /// transition chain itself is interned by the shape runtime.
    ///
    /// `parameter_map` selects the lineage whose state carries the
    /// mapped-arguments lookup fact: a sloppy object that aliases at least one
    /// formal starts from that state's root, so installing its ParameterMap
    /// never re-derives a private shape chain per object.
    ///
    /// A cached shape is reused while it still grows from the current realm's
    /// `%Object.prototype%`, so a hit never resolves the root.
    fn arguments_object_shape(
        &mut self,
        stack: &ActivationStack,
        argc: usize,
        mapped: bool,
        parameter_map: bool,
        iterator: Option<crate::symbol::JsSymbol>,
    ) -> Result<crate::object::ShapeHandle, VmError> {
        const CACHED_ARGC_MAX: usize = 64;
        // An arguments object's prototype is the realm's `%Object.prototype%`
        // (§10.4.4.6 step 2, §10.4.4.7 step 5); its root starts the chain.
        let object_prototype = self.object_prototype_object_opt();
        let key = (
            argc as u32,
            crate::arguments_object::ArgumentsShapeKind::new(
                mapped,
                parameter_map,
                iterator.is_some(),
            ),
        );
        if argc <= CACHED_ARGC_MAX
            && let Some(&shape) = self.cached_roots().arguments_shape_cache.get(&key)
            && match crate::object::shape_body::prototype_of(shape) {
                crate::object::shape_body::ShapePrototype::Object(prototype) => {
                    Some(prototype) == object_prototype
                }
                _ => object_prototype.is_none(),
            }
        {
            return Ok(shape);
        }
        let state = crate::object::ShapeState::ORDINARY
            .with_lookup(crate::object::LookupFact::MappedArguments, parameter_map);
        let mut shape = self.object_root(
            object_prototype,
            crate::object::inline_capacity_for(argc + 2 + usize::from(iterator.is_some())),
            state,
        )?;
        self.with_allocation_roots(stack, |vm| {
            let mut key_buffer = itoa::Buffer::new();
            let hidden = crate::object::PropertyFlags::new(true, false, true);
            for index in 0..argc {
                let name = key_buffer.format(index);
                shape = if let Some(child) = vm.shape_runtime.child_if_cached(
                    &vm.gc_heap,
                    shape,
                    name,
                    crate::object::PropertyFlags::data_default(),
                    false,
                ) {
                    child
                } else {
                    vm.shape_runtime
                        .child_with_roots(
                            &mut vm.gc_heap,
                            shape,
                            name,
                            crate::object::PropertyFlags::data_default(),
                            false,
                            &mut |_| {},
                        )
                        .map_err(VmError::from)?
                };
            }
            let tail: [(&str, crate::object::PropertyFlags, bool); 2] = [
                ("length", hidden, false),
                if mapped {
                    ("callee", hidden, false)
                } else {
                    (
                        "callee",
                        crate::object::PropertyFlags::new(false, false, false),
                        true,
                    )
                },
            ];
            for (name, flags, is_accessor) in tail {
                shape = if let Some(child) =
                    vm.shape_runtime
                        .child_if_cached(&vm.gc_heap, shape, name, flags, is_accessor)
                {
                    child
                } else {
                    vm.shape_runtime
                        .child_with_roots(
                            &mut vm.gc_heap,
                            shape,
                            name,
                            flags,
                            is_accessor,
                            &mut |_| {},
                        )
                        .map_err(VmError::from)?
                };
            }
            if let Some(symbol) = iterator {
                shape = vm
                    .shape_runtime
                    .symbol_child_with_roots(
                        &mut vm.gc_heap,
                        shape,
                        symbol,
                        hidden,
                        false,
                        &mut |_| {},
                    )
                    .map_err(VmError::from)?;
            }
            if argc <= CACHED_ARGC_MAX {
                vm.cached_roots_mut()
                    .arguments_shape_cache
                    .insert(key, shape);
            }
            Ok(shape)
        })
    }

    /// §10.4.4 Arguments exotic object construction for an interpreter frame.
    /// `CollectArguments dst, ctx`. A mapped object aliases the slots of the
    /// parameter-scope context in `ctx`, the register every context-held
    /// mapped formal names.
    pub(crate) fn run_collect_arguments_reg(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame_index: usize,
        dst: u16,
        ctx: u16,
    ) -> Result<(), VmError> {
        debug_assert!(
            context
                .exec_function(stack[frame_index].function_id)
                .is_none_or(|function| function
                    .code
                    .wordcode()
                    .mapped_argument_bindings()
                    .iter()
                    .all(|binding| match binding.storage {
                        ArgumentBindingStorage::Context { reg, .. } => reg == ctx,
                        ArgumentBindingStorage::Register { .. } => true,
                    })),
            "CollectArguments names the mapped formals' context register"
        );
        let value = self.materialize_frame_arguments_object(context, stack, frame_index)?;
        let frame = &mut stack[frame_index];
        write_register(frame, dst, value)
    }

    /// The interpreter frame's arguments exotic object, built on first use
    /// and kept in the common frame so every later use in the activation
    /// observes the same object.
    pub(crate) fn materialize_frame_arguments_object(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame_index: usize,
    ) -> Result<Value, VmError> {
        if let Some(existing) = stack[frame_index].arguments_object() {
            return Ok(Value::object(existing));
        }
        let scope = otter_gc::HandleScope::new(self.gc_heap.handle_stack());
        let (elements, kind, mapped_entries, callee) = {
            let function_id = stack[frame_index].function_id;
            let function = context
                .exec_function(function_id)
                .ok_or(VmError::InvalidOperand)?;
            let frame = &mut stack[frame_index];
            let view = crate::ActiveFrameRef::from_frame(frame);
            let elements = view.copy_actuals(0)?;
            let mapped_entries =
                Self::mapped_arguments(&self.gc_heap, &scope, function, elements.len(), |reg| {
                    frame.registers.get(usize::from(reg))
                });
            (
                elements,
                function.arguments_object_kind,
                mapped_entries,
                frame.self_value(),
            )
        };
        let value = self.collect_arguments_value(stack, elements, kind, mapped_entries, callee)?;
        stack[frame_index].set_arguments_object(value.as_object());
        Ok(value)
    }

    /// §10.4.4 Arguments exotic object construction for a compiled activation.
    ///
    /// A stack-owned frame reads the actual arguments its generated caller
    /// published after the register window; a materialized activation reads
    /// the same list from its cold record. Mapped parameters alias slots of
    /// the activation's parameter context either way.
    pub(crate) fn jit_runtime_collect_arguments(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame: &mut crate::ActiveFrameMut<'_>,
        dst: u16,
    ) -> Result<(), VmError> {
        let value = self.jit_materialize_arguments(context, stack, frame)?;
        frame.write(dst, value)
    }

    pub(crate) fn jit_materialize_arguments(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame: &mut crate::ActiveFrameMut<'_>,
    ) -> Result<Value, VmError> {
        let existing = frame.as_ref().native_arguments_object().map(Value::object);
        if let Some(value) = existing {
            frame.set_native_arguments_object(value.as_object().ok_or(VmError::InvalidOperand)?)?;
            return Ok(value);
        }
        let function = context
            .exec_function(frame.function_id())
            .ok_or(VmError::InvalidOperand)?;
        let elements = frame.as_ref().copy_actuals(0)?;
        let scope = otter_gc::HandleScope::new(self.gc_heap.handle_stack());
        let mapped_entries =
            Self::mapped_arguments(&self.gc_heap, &scope, function, elements.len(), |reg| {
                frame.read(reg).ok()
            });
        let callee = frame.self_value();
        let kind = function.arguments_object_kind;
        let value = self.collect_arguments_value(stack, elements, kind, mapped_entries, callee)?;
        frame.set_native_arguments_object(value.as_object().ok_or(VmError::InvalidOperand)?)?;
        Ok(value)
    }

    /// Parameter bindings that alias the arguments object's indexed entries:
    /// slots of the parameter-scope context held in the register the
    /// context-held mapped formals name.
    fn mapped_arguments<'scope>(
        heap: &otter_gc::GcHeap,
        scope: &'scope otter_gc::HandleScope,
        function: &crate::executable::CodeBlock,
        argument_count: usize,
        mut read_register: impl FnMut(u16) -> Option<Value>,
    ) -> Option<crate::object::MappedArguments<'scope>> {
        if function.arguments_object_kind != ArgumentsObjectKind::Mapped {
            return None;
        }
        let mut context_register = None;
        let entries: SmallVec<[_; 4]> = function
            .code
            .wordcode()
            .mapped_argument_bindings()
            .iter()
            .filter_map(|binding| {
                if binding.argument_index as usize >= argument_count {
                    return None;
                }
                let ArgumentBindingStorage::Context { reg, slot } = binding.storage else {
                    return None;
                };
                context_register = Some(reg);
                Some(crate::object::MappedArgumentEntry {
                    index: u32::from(binding.argument_index),
                    slot,
                })
            })
            .collect();
        let context = read_register(context_register?)?.as_context()?;
        Some(crate::object::MappedArguments {
            context: scope.local(context, heap),
            entries,
        })
    }

    /// Allocate and initialize one arguments exotic object from already
    /// collected inputs; the caller commits the result to its destination.
    fn collect_arguments_value(
        &mut self,
        stack: &mut ActivationStack,
        elements: SmallVec<[Value; 8]>,
        kind: ArgumentsObjectKind,
        mapped: Option<crate::object::MappedArguments<'_>>,
        callee: Value,
    ) -> Result<Value, VmError> {
        let elements_len = elements.len();
        let callee_anchor = self.push_iteration_anchor(callee) - 1;
        let anchor_base = callee_anchor;
        let elements_start = callee_anchor + 1;
        for value in elements {
            self.push_iteration_anchor(value);
        }
        let collect = |interp: &mut Self| {
            let iterator_method = interp.realm_intrinsics().array_values();
            let iterator_symbol = interp
                .well_known_symbols()
                .get(crate::symbol::WellKnown::Iterator);
            let iterator_anchor =
                interp.push_iteration_anchor(iterator_method.unwrap_or(Value::undefined())) - 1;
            let mapped_kind = kind == ArgumentsObjectKind::Mapped;
            let parameter_map =
                mapped_kind && mapped.as_ref().is_some_and(|map| !map.entries.is_empty());
            let shape = interp.arguments_object_shape(
                stack,
                elements_len,
                mapped_kind,
                parameter_map,
                iterator_method.map(|_| iterator_symbol),
            )?;
            // A mapped object's `callee` is the function; an unmapped one's
            // the realm's shared restricted accessor cell.
            let callee_anchor = if mapped_kind {
                callee_anchor
            } else {
                let cell = interp.restricted_callee_cell(stack)?;
                interp.push_iteration_anchor(cell) - 1
            };
            // Every allocation above can relocate the pending values: read
            // the canonical anchors only now.
            let callee = interp.iteration_anchor(callee_anchor);
            let iterator_root = iterator_method.map(|_| interp.iteration_anchor(iterator_anchor));
            let elements: SmallVec<[Value; 4]> = (elements_start..elements_start + elements_len)
                .map(|index| interp.iteration_anchor(index))
                .collect();
            interp.with_allocation_roots(stack, |vm| {
                let obj = crate::arguments_object::allocate(
                    &mut vm.gc_heap,
                    shape,
                    &elements,
                    callee,
                    iterator_root,
                    mapped,
                    &mut |_| {},
                )?;
                Ok(Value::object(obj))
            })
        };
        let result = collect(self);
        self.pop_iteration_anchors_to(anchor_base);
        result
    }

    /// The realm's shared `callee` accessor cell for unmapped arguments
    /// objects, built on first use.
    fn restricted_callee_cell(&mut self, stack: &ActivationStack) -> Result<Value, VmError> {
        if let Some(cell) = self.realm_intrinsics().restricted_callee() {
            return Ok(cell);
        }
        let thrower = self.restricted_throw_type_error()?;
        self.with_allocation_roots(stack, |vm| {
            let cell = vm.gc_heap.alloc_with_roots(
                crate::object::AccessorCellBody {
                    getter: thrower,
                    setter: thrower,
                },
                &mut |_| {},
            )?;
            vm.realm_intrinsics_mut().set_restricted_callee(cell);
            Ok(Value::from_cell(cell.raw()))
        })
    }

    /// Allocate the slotless receiver whose footprint the arguments shape owns.
    /// Pending inputs live in iteration anchors and are reread by the caller.
    fn spread_arguments(
        &self,
        stack: &ActivationStack,
        frame_index: usize,
        args_reg: u16,
    ) -> Result<SmallVec<[Value; 8]>, VmError> {
        let args_array = read_register(&stack[frame_index], args_reg)?
            .as_array()
            .ok_or(VmError::TypeMismatch)?;
        Ok(crate::array::with_elements(
            args_array,
            &self.gc_heap,
            |elements| elements.iter().collect(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn run_call_spread_full_regs(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame_index: usize,
        dst: u16,
        callee_reg: u16,
        this_reg: u16,
        args_reg: u16,
    ) -> Result<(), VmError> {
        let callee = read_register(&stack[frame_index], callee_reg)?;
        let this_value = read_register(&stack[frame_index], this_reg)?;
        let args = self.spread_arguments(stack, frame_index, args_reg)?;
        let result =
            self.run_callable_sync_rooted(stack, Some(context), &callee, this_value, args)?;
        let frame = &mut stack[frame_index];
        write_register(frame, dst, result)?;
        frame.advance_pc()?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn run_construct_spread_full_regs(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame_index: usize,
        dst: u16,
        callee_reg: u16,
        args_reg: u16,
        super_construct: bool,
    ) -> Result<(), VmError> {
        let callee = read_register(&stack[frame_index], callee_reg)?;
        if !is_constructor_runtime(&callee, context, &self.gc_heap) {
            return Err(VmError::NotCallable);
        }
        let new_target = if super_construct {
            {
                let target = stack[frame_index].new_target();
                if target.is_undefined() {
                    callee
                } else {
                    target
                }
            }
        } else {
            callee
        };
        let args = self.spread_arguments(stack, frame_index, args_reg)?;
        let origin = if super_construct {
            std::ptr::from_mut(&mut stack[frame_index]) as u64
        } else {
            0
        };
        let result =
            self.run_construct_sync_rooted(stack, context, &callee, new_target, args, origin)?;
        let frame = &mut stack[frame_index];
        write_register(frame, dst, result)?;
        frame.advance_pc()?;
        Ok(())
    }

    /// Complete one spread/call-family opcode for a published compiled frame.
    pub fn jit_runtime_spread_call_op(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame_index: usize,
        opcode: u8,
        arg0: u64,
        arg1: u64,
        arg2: u64,
    ) -> Result<(), VmError> {
        if frame_index + 1 != stack.len() {
            return Err(VmError::InvalidOperand);
        }
        self.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Reentrant);
        if matches!(
            opcode,
            value
                if value == Op::CallSpread as u8
                    || value == Op::NewSpread as u8
                    || value == Op::SuperConstructSpread as u8
        ) {
            self.jit_runtime_stats.jit_to_rust_call_transitions = self
                .jit_runtime_stats
                .jit_to_rust_call_transitions
                .saturating_add(1);
        }
        let saved_pc = stack[frame_index].pc;
        let lane = |packed: u64, index: usize| ((packed >> (index * 16)) & 0xffff) as u16;
        match opcode {
            value if value == Op::CallSpread as u8 => {
                self.run_call_spread_full_regs(
                    context,
                    stack,
                    frame_index,
                    lane(arg0, 0),
                    lane(arg0, 1),
                    lane(arg0, 2),
                    lane(arg0, 3),
                )?;
            }
            value if value == Op::NewSpread as u8 || value == Op::SuperConstructSpread as u8 => {
                self.run_construct_spread_full_regs(
                    context,
                    stack,
                    frame_index,
                    arg0 as u16,
                    arg1 as u16,
                    arg2 as u16,
                    value == Op::SuperConstructSpread as u8,
                )?;
            }
            _ => return Err(VmError::InvalidOperand),
        }
        stack[frame_index].pc = saved_pc;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap_read::CurrentPayload as _;

    #[test]
    fn arguments_receiver_allocates_arity_capacity_before_initialization() {
        for argc in 0..=3 {
            let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
            interp.gc_heap_mut().set_gc_stress(0, false);
            let mut stack = ActivationStack::new();
            interp.with_handle_scope(|interp, scope| {
                let (elements, offsets) = interp.with_handle_scope(|interp, children| {
                    let mut elements = SmallVec::<[Value; 8]>::new();
                    let mut offsets = Vec::new();
                    for index in 0..argc {
                        let child = interp.scoped_object(children).expect("argument child");
                        let marker = interp.scoped_number(children, index as f64 + 317.0);
                        interp
                            .scoped_set(children, child, "marker", marker)
                            .expect("argument marker");
                        let value = interp.escape_scoped(child);
                        offsets.push(value.as_raw_gc().unwrap().offset());
                        elements.push(value);
                    }
                    (elements, offsets)
                });
                // No allocation intervenes before these values enter the
                // production constructor's iteration-anchor root window.
                let value = interp
                    .collect_arguments_value(
                        &mut stack,
                        elements,
                        ArgumentsObjectKind::Mapped,
                        None,
                        Value::undefined(),
                    )
                    .expect("arguments exact-capacity allocation");
                let arguments = interp.scoped_value(scope, value);
                let object = value.as_object().unwrap();
                let receiver_offset = value.as_raw_gc().unwrap().offset();
                assert_eq!(
                    interp
                        .gc_heap()
                        .read_payload(object, crate::object::ObjectBody::inline_capacity),
                    argc + 3,
                );
                assert_eq!(
                    crate::object::get_own(object, interp.gc_heap(), "length"),
                    Some(Value::number_i32(argc as i32))
                );
                assert_eq!(
                    crate::object::get_own(object, interp.gc_heap(), "callee"),
                    Some(Value::undefined())
                );
                interp.collect_minor_tracing_runtime_roots();
                assert_ne!(
                    interp
                        .escape_scoped(arguments)
                        .as_raw_gc()
                        .unwrap()
                        .offset(),
                    receiver_offset,
                    "actual arguments receiver move",
                );
                for (index, offset) in offsets.into_iter().enumerate() {
                    let child = interp
                        .scoped_get(scope, arguments, &index.to_string())
                        .expect("moved argument");
                    let value = interp.escape_scoped(child);
                    assert_ne!(
                        value.as_raw_gc().unwrap().offset(),
                        offset,
                        "actual argument-child move"
                    );
                    let marker = interp
                        .scoped_get(scope, child, "marker")
                        .expect("moved argument marker");
                    assert_eq!(
                        interp.escape_scoped(marker).as_f64(),
                        Some(index as f64 + 317.0)
                    );
                }
                interp.force_gc().expect("full arguments collection");
                let object = interp.escape_scoped(arguments).as_object().unwrap();
                assert!(crate::object::is_arguments_object(object, interp.gc_heap()));
                assert_eq!(
                    interp
                        .gc_heap()
                        .read_payload(object, crate::object::ObjectBody::inline_capacity),
                    argc + 3,
                );
            });
        }
    }
}
