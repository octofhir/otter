//! Runtime entries generated code calls when a guard misses.
//!
//! # Contents
//! - Property, element and global load/store completions.
//! - Computed reads and writes resume the same typed misses as register dispatch.
//! - CodeBlock feedback installation and the write barrier.
//!
//! # Invariants
//! - Every entry completes the whole observable operation, so a miss never
//!   leaves a half-performed effect for the interpreter to finish.
//! - Matched CodeBlock IC handlers commit directly; canonical `[[Set]]`
//!   resolution runs only on a miss. A miss updates the site's native slot,
//!   which already-published generated code reads on its next execution.
//! - An ordinary object's data IC hit reads the slot without collecting.
//!   Calls and collecting misses publish the receiver in the handle arena.
//! - Every source site records its first attempt before receiver classification
//!   or user code, including receivers no handler can describe.
//! - Keyed and named misses share the interpreter's existing-field commit.
//! - A committed cold data store refreshes the shared own action even at a
//!   terminal megamorphic site; a cached load alone cannot refresh store policy.
//! - Dense element completion accepts numeric array indices independently of
//!   their Int32 or Double Value encoding, without coercing them to strings.
//! - A primitive string write to an ordinary dictionary commits in existing
//!   capacity only after its own data or inherited Set proof is complete.
//!
//! # See also
//! - `property_ic` and `object::shape_transition` own the complete store guards.
//! - `handles` owns reusable operand storage and scope cleanup.

use crate::activation_stack::ActivationStack;
use crate::native_abi::CommittedValueError;
use crate::property_ic::LoadHit;
use crate::{
    ActiveFrameMut, ActiveFrameRef, ExecutionContext, Interpreter, Value, VmError, object,
    property_atom::AtomizedPropertyKey, property_ic::PropertyIcKind,
};
use otter_bytecode::Op;

/// Decode one fixed named-property operation from its explicit source
/// identity, independently of the published native activation. The immutable
/// CodeBlock remains the authority for property spelling and feedback site.
///
/// A load site is a `LoadProperty` or the method lookup of a
/// `CallMethodValue`, which shares the load table; a store site is a
/// `StoreProperty`.
fn named_property_site<'a>(
    context: &'a ExecutionContext,
    function_id: u32,
    instruction_pc: u32,
    kind: PropertyIcKind,
) -> Result<
    (
        AtomizedPropertyKey<'a>,
        crate::feedback::PropertyFeedbackSlot<'a>,
    ),
    VmError,
> {
    let function = context
        .exec_function(function_id)
        .ok_or(VmError::InvalidOperand)?;
    let instruction = function
        .instr_at_index(instruction_pc as usize)
        .ok_or(VmError::InvalidOperand)?;
    // The fixed-width forms read their verified opcode fields directly.
    // A method's variadic argument list may live in the overflow words.
    let name_index = match (kind, instruction.op) {
        (PropertyIcKind::Load, Op::LoadProperty) => instruction.const_word(2),
        (PropertyIcKind::Load, Op::CallMethodValue) => function
            .const_index(instruction, 2)
            .ok_or(VmError::InvalidOperand)?,
        (PropertyIcKind::Store, Op::StoreProperty) => instruction.const_word(2),
        _ => return Err(VmError::InvalidOperand),
    };
    let key = context
        .property_atom(name_index)
        .ok_or(VmError::InvalidOperand)?;
    let slot = instruction.property_slot().ok_or(VmError::InvalidOperand)?;
    Ok((key, slot))
}

impl Interpreter {
    /// Resolve and complete the source-owned `LoadProperty` over one boxed
    /// receiver.
    ///
    /// The function id and logical PC select and validate the immutable
    /// instruction, property name, and feedback site. The shared handle arena
    /// roots the receiver across IC setup, moving collection and synchronous
    /// accessor/proxy reentry. The result is returned without another GC-capable
    /// operation; no outcome requests replay.
    pub fn jit_runtime_load_property_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        function_id: u32,
        instruction_pc: u32,
        mut receiver: Value,
    ) -> Result<Value, CommittedValueError> {
        let (atomized_key, slot) =
            named_property_site(context, function_id, instruction_pc, PropertyIcKind::Load)
                .map_err(CommittedValueError::Fatal)?;
        self.record_jit_runtime_property_stub();
        let getter_hit = match slot.probe_named_load(atomized_key.name(), receiver, &self.gc_heap) {
            Some(LoadHit::Value(value)) => return Ok(value),
            Some(LoadHit::Getter(getter)) => Some(getter),
            None => None,
        };
        self.with_handle_scope(|vm, scope| {
            let receiver_root = vm.scoped_value(scope, receiver);
            if let Some(getter) = getter_hit {
                return vm.call_ic_getter(stack, context, receiver_root, getter);
            }
            // Non-object receivers (primitives, proxies) and saturated sites
            // complete through the full resolution cascade below; the IC layers
            // only serve cache-representable ordinary-object loads.
            let Some(obj) = receiver.as_object() else {
                match vm.projected_load(slot, receiver, atomized_key) {
                    Some(LoadHit::Value(value)) => return Ok(value),
                    Some(LoadHit::Getter(getter)) => {
                        return vm.call_ic_getter(stack, context, receiver_root, getter);
                    }
                    None => {}
                }
                let receiver = vm.escape_scoped(receiver_root);
                // A String's prototype lookup reads by the site's atom.
                if let Some(string) = receiver.as_string(&vm.gc_heap) {
                    return vm.load_string_primitive_property_key(
                        stack,
                        context,
                        &receiver,
                        string,
                        atomized_key.name(),
                        &crate::VmPropertyKey::Atom(atomized_key),
                    );
                }
                let result =
                    vm.load_property_value(context, stack, receiver, atomized_key.name())?;
                return Ok(result);
            };
            if slot.is_megamorphic() {
                // A saturated site still reads one slot per receiver class. The
                // shared `(shape, atom)` table answers it without the ladder; only
                // a pair nothing has resolved falls through.
                let mut prepared = obj;
                let load = vm.resolve_property_load_preparing(&mut prepared, atomized_key);
                receiver = Value::object(prepared);
                vm.set_scoped(receiver_root, receiver);
                match load {
                    crate::property_cache::PropertyLoad::Data(resolved) => {
                        slot.record_hit();
                        return Ok(resolved.value);
                    }
                    crate::property_cache::PropertyLoad::Absent(_) => {
                        slot.record_hit();
                        return Ok(Value::undefined());
                    }
                    crate::property_cache::PropertyLoad::Other => {}
                }
                let result =
                    vm.load_property_value(context, stack, receiver, atomized_key.name())?;
                return Ok(result);
            }
            slot.record_miss();
            // Prototypes on the lookup path get their hidden classes so a handler
            // can describe the access; the preparation allocates and may relocate
            // the receiver, so re-read it.
            let mut migrating = obj;
            vm.make_prototypes_fast(&mut migrating);
            receiver = Value::object(migrating);
            vm.set_scoped(receiver_root, receiver);
            let obj = migrating;
            let load = vm.resolve_property_load(obj, atomized_key);
            vm.update_load_ic(slot, obj, atomized_key, &load);
            match load {
                crate::property_cache::PropertyLoad::Data(resolved) => return Ok(resolved.value),
                crate::property_cache::PropertyLoad::Absent(_) => return Ok(Value::undefined()),
                crate::property_cache::PropertyLoad::Other => {}
            }
            if let Some(getter) = vm.cache_inherited_getter(
                slot,
                obj,
                atomized_key,
                crate::property_ic::PropertyStorageProjection::Receiver,
            ) {
                // An inherited getter is what an optimizing caller can call
                // directly.
                vm.note_accessor_target(
                    context,
                    function_id,
                    instruction_pc,
                    obj,
                    atomized_key,
                    false,
                );
                return vm.call_ic_getter(stack, context, receiver_root, getter);
            }
            // An inherited getter is what an optimizing caller can call directly.
            vm.note_accessor_target(
                context,
                function_id,
                instruction_pc,
                obj,
                atomized_key,
                false,
            );
            // No data slot (accessor, opaque lookup, absent): complete the load in
            // place through the full cascade.
            let result = vm.load_property_value(context, stack, receiver, atomized_key.name())?;
            Ok(result)
        })
    }

    /// Call the getter an inline cache named, with the rooted receiver as
    /// `this`.
    fn call_ic_getter(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: crate::handles::Local<'_>,
        getter: Value,
    ) -> Result<Value, CommittedValueError> {
        let receiver = self.escape_scoped(receiver);
        self.run_callable_sync_rooted(
            stack,
            Some(context),
            &getter,
            receiver,
            smallvec::SmallVec::new(),
        )
        .map_err(CommittedValueError::completed_call)
    }

    /// Complete the exact published `StoreProperty` over boxed receiver/value
    /// operands.
    ///
    /// Instruction metadata is decoded from `function_id` and logical PC.
    /// Both operands remain rooted across shape work, moving collection, and
    /// setter/proxy reentry. Success means the store committed exactly once and
    /// publishes eligible CacheIR and shared action facts for either tier.
    pub fn jit_runtime_store_property_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        function_id: u32,
        instruction_pc: u32,
        receiver: Value,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        if self.jit_debug_request().events_enabled() {
            self.complete_named_store::<true>(
                stack,
                context,
                function_id,
                instruction_pc,
                receiver,
                value,
            )
        } else {
            self.complete_named_store::<false>(
                stack,
                context,
                function_id,
                instruction_pc,
                receiver,
                value,
            )
        }
    }

    /// One store implementation; constant capture removes observation state
    /// and post-result bookkeeping from the ordinary execution body.
    fn complete_named_store<const CAPTURE: bool>(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        function_id: u32,
        instruction_pc: u32,
        receiver: Value,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        let (atomized_key, slot) =
            named_property_site(context, function_id, instruction_pc, PropertyIcKind::Store)
                .map_err(CommittedValueError::Fatal)?;
        slot.record_attempt();
        self.record_jit_runtime_property_stub();
        let strict = context.function_is_strict(function_id);
        use crate::jit_debug::JitPropertyStorePath as Path;
        let mut path = Path::UncachedData;
        let result = self.with_handle_scope(|vm, scope| {
            let receiver_root = vm.scoped_value(scope, receiver);
            let value_root = vm.scoped_value(scope, value);
            let Some(obj) = receiver.as_object() else {
                if vm.projected_store(slot, receiver, atomized_key, value) {
                    path = Path::Cached;
                    return Ok(());
                }
                if vm
                    .try_add_array_expando(receiver, atomized_key, value)
                    .map_err(CommittedValueError::JavaScript)?
                {
                    path = Path::NonObject;
                    return Ok(());
                }
                path = Path::NonObject;
                vm.store_property_value(
                    context,
                    stack,
                    receiver,
                    atomized_key.name(),
                    value,
                    strict,
                )?;
                return Ok(());
            };
            if vm.is_array_prototype_object(obj)
                || !object::supports_fast_property_ic(obj, &vm.gc_heap)
            {
                path = Path::UnsupportedReceiver;
                vm.store_property_value(
                    context,
                    stack,
                    receiver,
                    atomized_key.name(),
                    value,
                    strict,
                )?;
                return Ok(());
            }
            // An installed handler is the authority for its own outcome — an
            // own writable data slot or a captured add-transition — so a hit
            // needs no semantic resolution, exactly as on the interpreter's
            // store path.
            path = Path::Cached;
            if slot
                .native()
                .probe_store(obj, &mut vm.gc_heap, value)
                .finish(obj, &mut vm.gc_heap, atomized_key, value)
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            {
                return Ok(());
            }
            slot.record_miss();
            // A megamorphic site installs no transitions of its own; the
            // shared table replays one another site (or this one) captured
            // for this receiver class, under the same complete guards.
            if slot.is_megamorphic()
                && let Some(action) = crate::property_cache::PropertyActionCache::replay_store(
                    obj,
                    &mut vm.gc_heap,
                    atomized_key,
                    &value,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            {
                path = match action {
                    crate::property_cache::PropertyStoreAction::OwnWritable => Path::SharedOwn,
                    crate::property_cache::PropertyStoreAction::AddOwn => Path::SharedTransition,
                    crate::property_cache::PropertyStoreAction::Unknown => {
                        unreachable!("completed cache action")
                    }
                };
                return Ok(());
            }

            // An uncached store needs canonical `[[Set]]` resolution before a
            // new shape program can be installed. Inherited setters, non-writable data,
            // proxies/exotic parents, and non-extensible receivers retain the full
            // value-level implementation (and strict-mode throwing behavior).
            let outcome = object::resolve_set_atomized(obj, &vm.gc_heap, atomized_key);
            if !matches!(outcome, object::SetOutcome::AssignData) {
                // An inherited setter is what an optimizing caller can call
                // directly.
                if matches!(outcome, object::SetOutcome::InvokeSetter { .. }) {
                    vm.note_accessor_target(
                        context,
                        function_id,
                        instruction_pc,
                        obj,
                        atomized_key,
                        true,
                    );
                }
                path = Path::SetSemantics;
                vm.store_property_value(
                    context,
                    stack,
                    receiver,
                    atomized_key.name(),
                    value,
                    strict,
                )?;
                return Ok(());
            }
            // Canonical resolution above proved an ordinary data assignment. Only
            // now may the cache install a writable existing slot or capture the
            // first add as its authoritative transition sample; the very next peer
            // receiver can then stay entirely in generated code.
            let mut current_obj = vm
                .escape_scoped(receiver_root)
                .as_object()
                .ok_or(VmError::InvalidOperand)
                .map_err(CommittedValueError::Fatal)?;
            if vm.try_store_existing_field(current_obj, atomized_key, value, Some(slot)) {
                path = Path::InstallExisting;
                return Ok(());
            }
            // Shape interning and slab preparation may collect. The helper
            // roots the complete stack plus receiver/value and commits the
            // property exactly once when it returns a transition. Shapes never
            // move, so the pre-store layout still names the handler.
            path = Path::InstallTransition;
            let from_shape = object::keyed_shape(current_obj, &vm.gc_heap);
            let mut value = vm.escape_scoped(value_root);
            if let Some(transition) = vm
                .capture_store_property_transition_with_stack_roots(
                    stack,
                    &mut current_obj,
                    atomized_key,
                    &mut value,
                )
                .map_err(CommittedValueError::JavaScript)?
            {
                if let Some(handler) = crate::property_ic::IcHandler::store_transition(
                    &vm.gc_heap,
                    from_shape,
                    &transition,
                ) {
                    slot.install(handler);
                }
                vm.cached_roots()
                    .property_cache
                    .record_store(&vm.gc_heap, transition);
                return Ok(());
            }

            // A rejected transition attempt may have collected while interning its
            // child shape, so never reuse the pre-attempt raw object handle.
            let current_obj = vm
                .escape_scoped(receiver_root)
                .as_object()
                .ok_or(VmError::InvalidOperand)
                .map_err(CommittedValueError::Fatal)?;
            path = Path::UncachedData;
            let value = vm.escape_scoped(value_root);
            if !vm
                .ordinary_set_data_property(current_obj, atomized_key.name(), value)
                .map_err(CommittedValueError::JavaScript)?
            {
                vm.failed_set_result(
                    strict,
                    format!("Cannot assign to property '{}'", atomized_key.name()),
                )
                .map_err(CommittedValueError::JavaScript)?;
            } else {
                // The committed store may have allocated a slab or published a
                // child shape. Re-read the rooted receiver, then make that
                // final own writable slot available to already-installed
                // megamorphic code without recompiling it.
                let current_obj = vm
                    .escape_scoped(receiver_root)
                    .as_object()
                    .ok_or(VmError::InvalidOperand)
                    .map_err(CommittedValueError::Fatal)?;
                if let Some(store) = crate::property_ic::OwnFieldStore::resolve(
                    current_obj,
                    &vm.gc_heap,
                    atomized_key,
                ) {
                    // Preference can widen while returning to the same Tagged
                    // shape. Its existing load action may still hit, so refresh
                    // the independent store policy from this committed owner.
                    vm.cached_roots().property_cache.record_own_store(&store);
                    if !slot.is_megamorphic() {
                        slot.install(store.into_handler());
                    }
                }
            }
            Ok(())
        });
        if CAPTURE {
            self.jit_debug.record_property_store(
                function_id,
                instruction_pc,
                path,
                result.is_err(),
                matches!(path, Path::InstallExisting | Path::InstallTransition),
                || atomized_key.name().to_owned(),
            );
        }
        result
    }

    /// Complete one computed `[[Get]]` from boxed values owned by generated
    /// SSA rather than an interpreter-compatible register window.
    ///
    /// `function_id` and `instruction_pc` identify the currently published
    /// native frame. Recording happens before key coercion or receiver
    /// dispatch, so a throwing proxy/getter still matures the same feedback
    /// cell as interpreted execution. The operation either returns its value
    /// or throws; it never requests replay at the original instruction.
    pub fn jit_runtime_load_element_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        function_id: u32,
        instruction_pc: u32,
        receiver: Value,
        key: Value,
    ) -> Result<Value, CommittedValueError> {
        self.record_jit_runtime_property_stub();
        let index = instruction_pc as usize;
        let feedback = context.exec_function(function_id).and_then(|function| {
            let op = function.instr_at_index(index)?.op;
            (op == Op::LoadElement)
                .then(|| function.feedback_recorder_at(index))
                .flatten()
        });
        match self.probe_element_load(feedback, receiver, key) {
            Ok(value) => Ok(value),
            Err(miss) => self.load_element_after_probe(stack, context, receiver, key, miss),
        }
    }

    /// Complete `LoadGlobalOrThrow` from a compiled activation. Resolves a free
    /// identifier through the global object and throws `ReferenceError` when
    /// unbound without mutating the caller's PC.
    ///
    /// # Errors
    /// Propagates the `ReferenceError` for an unbound identifier (and any
    /// throwing global accessor) plus `InvalidOperand`.
    pub fn jit_runtime_load_global(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        frame: &mut crate::ActiveFrameMut<'_>,
        function_id: u32,
        dst: u16,
        name_idx: u32,
    ) -> Result<(), CommittedValueError> {
        self.record_jit_runtime_property_stub();
        let value = self.load_global_identifier(
            stack,
            context,
            function_id,
            name_idx,
            otter_bytecode::opcode_schema::BindingMissing::Throw,
        )?;
        frame.write(dst, value).map_err(CommittedValueError::Fatal)
    }

    /// Representation-neutral object-literal property definition.
    ///
    /// All three source values enter the handle arena before key coercion can
    /// allocate or re-enter JavaScript. This lets a frameless compiled callee
    /// complete the opcode against its canonical register window without a
    /// temporary interpreter frame or copied window.
    pub(crate) fn run_define_data_property_active(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        frame: &mut ActiveFrameMut<'_>,
        obj_reg: u16,
        key_reg: u16,
        value_reg: u16,
    ) -> Result<(), CommittedValueError> {
        let target = frame.read(obj_reg).map_err(CommittedValueError::Fatal)?;
        let key_value = frame.read(key_reg).map_err(CommittedValueError::Fatal)?;
        let value = frame.read(value_reg).map_err(CommittedValueError::Fatal)?;
        self.define_member(
            context,
            stack,
            target,
            key_value,
            value,
            otter_bytecode::MemberDefinition::FIELD,
        )
    }

    /// Complete one computed `[[Set]]` from boxed values owned by generated
    /// SSA rather than an interpreter-compatible register window.
    ///
    /// The published store and its function determine strictness at the
    /// exact published logical PC before any observable key coercion, proxy
    /// trap, or setter call. A successful return means the complete store has
    /// committed exactly once.
    #[allow(clippy::too_many_arguments)]
    pub fn jit_runtime_store_element_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        function_id: u32,
        instruction_pc: u32,
        receiver: Value,
        key_value: Value,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        self.record_jit_runtime_property_stub();
        let index = instruction_pc as usize;
        let source = context.exec_function(function_id).and_then(|function| {
            let instr = function.instr_at_index(index)?;
            matches!(instr.op, Op::StoreElement | Op::StoreElementStrict)
                .then_some((function, instr))
        });
        let feedback = source.and_then(|(function, _)| function.feedback_recorder_at(index));
        let operands = super::IndexedSet {
            receiver,
            key: key_value,
            value,
        };
        let Err(pending) = self.probe_element_store(
            source.map(|(_, instr)| instr),
            feedback,
            receiver,
            key_value,
            value,
        ) else {
            return Ok(());
        };
        let strict = source.map_or_else(
            || context.function_is_strict(function_id),
            |(function, instr)| function.is_strict || instr.op == Op::StoreElementStrict,
        );
        self.finish_indexed_set(stack, context, strict, operands, pending)
    }

    /// Run the GC write barrier after an inline pointer-valued property store.
    ///
    /// Parent and child are read through the canonical activation. The
    /// emitted fast path already performed the slot store and calls here only
    /// for heap-pointer values, so this operation merely records the old→young
    /// edge; it never needs a materialized interpreter frame or raw window.
    pub fn jit_runtime_write_barrier(
        &mut self,
        frame: &ActiveFrameRef<'_>,
        obj_reg: u16,
        src: u16,
    ) -> Result<(), VmError> {
        let receiver = frame.read(obj_reg)?;
        let value = frame.read(src)?;
        if let Some(obj) = receiver.as_object() {
            self.gc_heap.record_write(obj, &value);
        } else if let Some(arr) = receiver.as_array() {
            self.gc_heap.record_write(arr, &value);
        }
        Ok(())
    }
}
