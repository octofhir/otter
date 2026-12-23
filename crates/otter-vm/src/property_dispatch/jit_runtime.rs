//! Runtime entries generated code calls when a guard misses.
//!
//! # Contents
//! - Property, element and global load/store completions.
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
    ActiveFrameMut, ActiveFrameRef, ExecutionContext, Interpreter, Value, VmError, VmPropertyKey,
    object, property_atom::AtomizedPropertyKey, property_ic::PropertyIcKind, read_register,
    value_kind_name,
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
        (PropertyIcKind::Store, Op::StoreProperty) => instruction.const_word(1),
        _ => return Err(VmError::InvalidOperand),
    };
    let key = context
        .property_atom(name_index)
        .ok_or(VmError::InvalidOperand)?;
    let slot = function
        .property_feedback_at(instruction_pc as usize, kind)
        .ok_or(VmError::InvalidOperand)?;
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
        slot.record_attempt();
        slot.record_length_receiver(atomized_key.name(), receiver);
        self.record_jit_runtime_property_stub();
        let object_receiver = receiver.as_object();
        let mut getter_hit = None;
        if let Some(object) = object_receiver
            && !slot.is_megamorphic()
            && let Some(hit) = slot.probe_load_hit(object, &self.gc_heap)
        {
            slot.record_hit();
            match hit {
                LoadHit::Value(value) => return Ok(value),
                LoadHit::Getter(getter) => getter_hit = Some(getter),
            }
        }
        self.with_handle_scope(|vm, scope| {
            let receiver_root = vm.scoped_value(scope, receiver);
            if let Some(getter) = getter_hit {
                return vm.call_ic_getter(stack, context, receiver_root, getter);
            }
            // Non-object receivers (primitives, proxies) and saturated sites
            // complete through the full resolution cascade below; the IC layers
            // only serve cache-representable ordinary-object loads.
            let Some(obj) = object_receiver else {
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

    /// The one name an element site's cache may serve for `key`: a symbol,
    /// or an integer index an ordinary object keys a named slot by (its
    /// canonical spelling's atom, once some shape has keyed it), with its
    /// atomized form. Any other key has none.
    fn keyed_site_name(
        &mut self,
        key: Value,
        digits: &mut itoa::Buffer,
    ) -> Option<(
        crate::property_atom::AtomId,
        Option<crate::symbol::SymbolHandle>,
    )> {
        if let Some(symbol) = key.as_symbol(&self.gc_heap) {
            return Some((
                symbol.property_atom(&mut self.gc_heap),
                Some(symbol.handle()),
            ));
        }
        let index = key.as_i32().filter(|&index| index >= 0)?;
        let atom = crate::isolate_names::names(&self.gc_heap).lookup(digits.format(index));
        (atom != crate::property_atom::AtomId::NONE).then_some((atom, None))
    }

    /// The element site at `instruction_pc` reading a symbol or an integer
    /// index key from an ordinary object, through the site's named cache
    /// bound to that key: a cached or newly resolved data slot, or
    /// `undefined` for a key the chain lacks. `None` leaves the access to the
    /// full keyed path: another receiver, another key at a site bound to one,
    /// or an accessor. Neither allocates nor runs code.
    pub(crate) fn keyed_name_load(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        instruction_pc: u32,
        receiver: Value,
        key: Value,
    ) -> Option<Value> {
        let obj = receiver.as_object()?;
        if !object::supports_fast_property_ic(obj, &self.gc_heap) {
            return None;
        }
        let slot =
            context.property_feedback_slot(function_id, instruction_pc, PropertyIcKind::Load)?;
        let mut digits = itoa::Buffer::new();
        let (atom, symbol) = self.keyed_site_name(key, &mut digits)?;
        let index = symbol.is_none().then(|| key.as_i32()).flatten();
        if !slot.bind_keyed_atom(atom.raw(), index.map(|index| index as u32)) {
            return None;
        }
        if let Some(LoadHit::Value(value)) = slot.probe_load_hit(obj, &self.gc_heap) {
            slot.record_hit();
            return Some(value);
        }
        slot.record_miss();
        let mut spelling = itoa::Buffer::new();
        let key = match symbol {
            Some(symbol) => crate::property_atom::AtomizedPropertyKey::symbol(atom, symbol),
            None => crate::property_atom::AtomizedPropertyKey::new(
                crate::property_atom::PropertyAtom::new(atom),
                spelling.format(key.as_i32()?),
            ),
        };
        let load = self.resolve_property_load(obj, key);
        self.update_load_ic(slot, obj, key, &load);
        match load {
            crate::property_cache::PropertyLoad::Data(resolved) => Some(resolved.value),
            crate::property_cache::PropertyLoad::Absent(_) => Some(Value::undefined()),
            crate::property_cache::PropertyLoad::Other => None,
        }
    }

    /// The element site at `instruction_pc` writing a symbol or an integer
    /// index key into an ordinary object through its named cache bound to
    /// that key, as a named store does: a cached slot or add, an existing
    /// writable own slot, or an add the receiver's chain allows. `false`
    /// leaves the store to the full keyed path, with nothing written. The add
    /// may collect; it roots the stack and both values.
    pub(crate) fn keyed_name_store(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        function_id: u32,
        instruction_pc: u32,
        receiver: Value,
        key: Value,
        mut value: Value,
    ) -> Result<bool, CommittedValueError> {
        let Some(mut obj) = receiver.as_object() else {
            return Ok(false);
        };
        if self.is_array_prototype_object(obj)
            || !object::supports_fast_property_ic(obj, &self.gc_heap)
            || object::state(obj, &self.gc_heap).is_prototype()
        {
            return Ok(false);
        }
        let Some(slot) =
            context.property_feedback_slot(function_id, instruction_pc, PropertyIcKind::Store)
        else {
            return Ok(false);
        };
        let mut digits = itoa::Buffer::new();
        let Some((atom, symbol)) = self.keyed_site_name(key, &mut digits) else {
            return Ok(false);
        };
        let index = symbol.is_none().then(|| key.as_i32()).flatten();
        if !slot.bind_keyed_atom(atom.raw(), index.map(|index| index as u32)) {
            return Ok(false);
        }
        let mut spelling = itoa::Buffer::new();
        let key = match symbol {
            Some(symbol) => crate::property_atom::AtomizedPropertyKey::symbol(atom, symbol),
            None => {
                let Some(index) = key.as_i32() else {
                    return Ok(false);
                };
                crate::property_atom::AtomizedPropertyKey::new(
                    crate::property_atom::PropertyAtom::new(atom),
                    spelling.format(index),
                )
            }
        };
        if slot
            .probe_store(obj, &mut self.gc_heap, key, &value)
            .map_err(|error| CommittedValueError::JavaScript(error.into()))?
        {
            slot.record_hit();
            return Ok(true);
        }
        slot.record_miss();
        if slot.is_megamorphic()
            || !matches!(
                object::resolve_set_atomized(obj, &self.gc_heap, key),
                object::SetOutcome::AssignData
            )
        {
            return Ok(false);
        }
        if let Some((handler, hit)) =
            crate::property_ic::IcHandler::store_existing_hit(obj, &self.gc_heap, key)
        {
            object::store_proven_data_slot(obj, &mut self.gc_heap, hit.slot, value);
            self.property_cache.record_own_store(hit);
            slot.install(handler);
            return Ok(true);
        }
        if object::keyed_addition_normalizes(obj, &self.gc_heap, key.atom().id()) {
            return Ok(false);
        }
        let from_shape = object::keyed_shape(obj, &self.gc_heap);
        let Some(transition) = self
            .capture_store_property_transition_with_stack_roots(stack, &mut obj, key, &mut value)
            .map_err(CommittedValueError::JavaScript)?
        else {
            return Ok(false);
        };
        if let Some(handler) =
            crate::property_ic::IcHandler::store_transition(from_shape, &transition)
        {
            slot.install(handler);
        }
        self.property_cache.record_store(transition);
        Ok(true)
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
                .probe_store(obj, &mut vm.gc_heap, atomized_key, &value)
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            {
                slot.record_hit();
                return Ok(());
            }
            slot.record_miss();
            // A megamorphic site installs no transitions of its own; the
            // shared table replays one another site (or this one) captured
            // for this receiver class, under the same complete guards.
            if slot.is_megamorphic()
                && let Some(action) = vm
                    .property_cache
                    .replay_store(obj, &mut vm.gc_heap, atomized_key, &value)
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
            if let Some((handler, hit)) = crate::property_ic::IcHandler::store_existing_hit(
                current_obj,
                &vm.gc_heap,
                atomized_key,
            ) {
                path = Path::InstallExisting;
                object::store_proven_data_slot(current_obj, &mut vm.gc_heap, hit.slot, value);
                vm.property_cache.record_own_store(hit);
                slot.install(handler);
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
                if let Some(handler) =
                    crate::property_ic::IcHandler::store_transition(from_shape, &transition)
                {
                    slot.install(handler);
                }
                vm.property_cache.record_store(transition);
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
                if let Some((handler, hit)) = crate::property_ic::IcHandler::store_existing_hit(
                    current_obj,
                    &vm.gc_heap,
                    atomized_key,
                ) {
                    // Preference can widen while returning to the same Tagged
                    // shape. Its existing load action may still hit, so refresh
                    // the independent store policy from this committed owner.
                    vm.property_cache.record_own_store(hit);
                    if !slot.is_megamorphic() {
                        slot.install(handler);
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
        if let Some(code_block) = context.exec_function(function_id)
            && let Some(instruction) = code_block.instr_at_index(instruction_pc as usize)
            && let Some(feedback) = code_block.feedback_recorder_at(instruction_pc as usize)
        {
            self.record_element_access_feedback(feedback, instruction.op, receiver, key);
        }
        self.load_element_values(stack, context, receiver, key)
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
        let value = self.load_global_or_throw_value(stack, context, function_id, name_idx)?;
        frame.write(dst, value).map_err(CommittedValueError::Fatal)
    }

    /// `Op::DefineDataProperty obj, key, value` — construction-time data-property
    /// definition for object literals. Shared by the dispatch loop and compiled
    /// runtime operation; does **not** advance the PC (the caller does).
    ///
    /// # Errors
    /// Propagates a `TypeError` when the target rejects the definition, plus any
    /// error from key coercion (`ToPropertyKey`).
    pub(crate) fn run_define_data_property_regs(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        top_idx: usize,
        obj_reg: u16,
        key_reg: u16,
        value_reg: u16,
    ) -> Result<(), CommittedValueError> {
        let frame = stack
            .get(top_idx)
            .ok_or(VmError::InvalidOperand)
            .map_err(CommittedValueError::Fatal)?;
        let target = *read_register(frame, obj_reg).map_err(CommittedValueError::Fatal)?;
        let key_value = *read_register(frame, key_reg).map_err(CommittedValueError::Fatal)?;
        let value = *read_register(frame, value_reg).map_err(CommittedValueError::Fatal)?;
        self.define_data_property_values(stack, context, target, key_value, value)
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
        self.define_data_property_values(stack, context, target, key_value, value)
    }

    pub(crate) fn define_data_property_values(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Value,
        key_value: Value,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let target = interp.scoped_value(scope, target);
            let key_value = interp.scoped_value(scope, key_value);
            let value = interp.scoped_value(scope, value);
            let key =
                interp.to_property_key_sync(stack, context, interp.escape_scoped(key_value))?;
            let target = interp.escape_scoped(target);
            let value = interp.escape_scoped(value);
            if let Some(mut obj) = target.as_object()
                && !interp.is_array_prototype_object(obj)
            {
                match &key {
                    VmPropertyKey::Symbol(sym) => {
                        let descriptor = object::PartialPropertyDescriptor::from_full(
                            &object::PropertyDescriptor::data(value, true, true, true),
                        );
                        if !object::define_own_symbol_property_partial(
                            &mut obj,
                            &mut interp.gc_heap,
                            *sym,
                            descriptor,
                        )
                        .map_err(|error| CommittedValueError::JavaScript(error.into()))?
                        {
                            return Err(CommittedValueError::JavaScript(interp.err_type(
                                "Cannot define symbol on object literal".to_string().into(),
                            )));
                        }
                    }
                    _ => {
                        let name = key
                            .string_name()
                            .expect("non-symbol key has string spelling");
                        interp
                            .create_data_property(&mut obj, name, value)
                            .map_err(CommittedValueError::JavaScript)?;
                    }
                }
            } else {
                let descriptor = object::PartialPropertyDescriptor {
                    value: Some(value),
                    writable: Some(true),
                    enumerable: Some(true),
                    configurable: Some(true),
                    ..Default::default()
                };
                if !interp.define_own_property_value(stack, context, &target, &key, descriptor)? {
                    return Err(CommittedValueError::JavaScript(interp.err_type(
                        ("Cannot define property on object literal".to_string()).into(),
                    )));
                }
            }
            Ok(())
        })
    }

    /// Complete one computed `[[Set]]` from boxed values owned by generated
    /// SSA rather than an interpreter-compatible register window.
    ///
    /// Strictness is derived from `function_id`; feedback is recorded at the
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
        if let Some(code_block) = context.exec_function(function_id)
            && let Some(instruction) = code_block.instr_at_index(instruction_pc as usize)
            && let Some(feedback) = code_block.feedback_recorder_at(instruction_pc as usize)
        {
            self.record_element_access_feedback(feedback, instruction.op, receiver, key_value);
        }
        self.store_element_values(
            stack,
            context,
            function_id,
            receiver,
            key_value,
            value,
            false,
        )
    }

    /// Complete computed `[[Set]]` from copied, representation-independent
    /// operands. No frame or stack view survives into this method, so GC and
    /// synchronous JavaScript reentry can revisit the published activation
    /// without aliasing a retained Rust borrow.
    pub(crate) fn store_element_values(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        function_id: u32,
        mut receiver: Value,
        mut key_value: Value,
        mut value: Value,
        force_strict: bool,
    ) -> Result<(), CommittedValueError> {
        if let Some(result) =
            self.store_typed_number_element(stack, context, receiver, key_value, value)
        {
            return result;
        }
        // Complete the dense-array miss without allocating a property key.
        // Existing slots need only the write barrier; plain holes, appends
        // and dense gaps are also safe while no indexed property has ever
        // polluted the prototype universe, because the spec's `[[Set]]` then
        // reduces to the receiver's own `CreateDataProperty`. Sidecars retain
        // the descriptor-aware authority below.
        let allow_plain_hole = !self.array_index_accessor_protector;
        if let Some(arr) = receiver.as_array()
            && let Some(index) = key_value
                .as_number()
                .and_then(crate::array::index_from_number)
        {
            if crate::array::set_plain_dense_slot(
                arr,
                &mut self.gc_heap,
                index,
                value,
                allow_plain_hole,
            ) {
                return Ok(());
            }
            if allow_plain_hole
                && crate::array::create_plain_dense_element(arr, &mut self.gc_heap, index, value)
                    .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            {
                return Ok(());
            }
        }
        // Ordinary receivers can commit a proved dictionary write or a
        // shaped cache hit before bringing up the full Set machinery.
        if let Some(mut obj) = receiver.as_object() {
            let state = object::state(obj, &self.gc_heap);
            if !state.is_prototype() && !state.is_opaque() {
                if state.is_dictionary() {
                    if let Some(key) = key_value.as_string(&self.gc_heap)
                        && self.try_dictionary_string_store(obj, key, value)
                    {
                        return Ok(());
                    }
                } else if let Some((atom, name, symbol)) = self.keyed_property_atom(key_value) {
                    let key = match symbol {
                        Some(symbol) => {
                            crate::property_atom::AtomizedPropertyKey::symbol(atom, symbol)
                        }
                        None => crate::property_atom::AtomizedPropertyKey::new(
                            crate::property_atom::PropertyAtom::new(atom),
                            name.as_deref().unwrap_or_default(),
                        ),
                    };
                    if self
                        .property_cache
                        .replay_store(obj, &mut self.gc_heap, key, &value)
                        .map_err(|error| CommittedValueError::JavaScript(error.into()))?
                        .is_some()
                    {
                        return Ok(());
                    }
                    // An existing writable own slot is also recorded for the class,
                    // so generated keyed stores of the same key write it in place.
                    if let Some((_, hit)) =
                        crate::property_ic::IcHandler::store_existing_hit(obj, &self.gc_heap, key)
                    {
                        object::store_proven_data_slot(obj, &mut self.gc_heap, hit.slot, value);
                        self.property_cache.record_own_store(hit);
                        return Ok(());
                    }
                    // The generic keyed store adds a key its receiver's chain lets it
                    // add by the receiver class's transition, shared with every site
                    // as a named add is, unless the keyed soft limit first leaves the
                    // receiver a dictionary.
                    if !object::keyed_addition_normalizes(obj, &self.gc_heap, key.atom().id()) {
                        // Interning the child shape may collect; a refused add leaves
                        // the full path below with current receiver and key words.
                        let transition = self.with_handle_scope(|vm, scope| {
                            let pending_key = vm.scoped_value(scope, key_value);
                            let transition = vm
                                .capture_store_property_transition_with_stack_roots(
                                    stack, &mut obj, key, &mut value,
                                )
                                .map_err(CommittedValueError::JavaScript)?;
                            key_value = vm.escape_scoped(pending_key);
                            receiver = Value::object(obj);
                            Ok::<_, CommittedValueError>(transition)
                        })?;
                        if let Some(transition) = transition {
                            self.property_cache.record_store(transition);
                            return Ok(());
                        }
                    }
                }
            }
        }
        // Only an ordinary Array without a bag can take the first-key
        // transition. Resolve the name once for the applicable path.
        if let Some(array) = receiver.as_array()
            && key_value.as_i32().is_none_or(|i| i < 0)
            && crate::array::is_ordinary_dense(array, &self.gc_heap)
            && let Some((atom, name, symbol)) = self.keyed_property_atom(key_value)
        {
            let key = match symbol {
                Some(symbol) => crate::property_atom::AtomizedPropertyKey::symbol(atom, symbol),
                None => crate::property_atom::AtomizedPropertyKey::new(
                    crate::property_atom::PropertyAtom::new(atom),
                    name.as_deref().unwrap_or_default(),
                ),
            };
            if self
                .try_add_array_expando(receiver, key, value)
                .map_err(CommittedValueError::JavaScript)?
            {
                return Ok(());
            }
        }
        // An Array's own writable named data property lives in its bag; the
        // shared table records the bag's slot, which keyed code then writes.
        if let Some((bag, atom, name, symbol)) = self.array_bag_name_key(receiver, key_value) {
            let key = match symbol {
                Some(symbol) => crate::property_atom::AtomizedPropertyKey::symbol(atom, symbol),
                None => crate::property_atom::AtomizedPropertyKey::new(
                    crate::property_atom::PropertyAtom::new(atom),
                    name.as_deref().unwrap_or_default(),
                ),
            };
            if let crate::property_cache::PropertyLoad::Data(resolved) =
                self.resolve_property_load(bag, key)
                && resolved.hops == 0
                && resolved.is_writable
            {
                object::store_proven_data_slot(bag, &mut self.gc_heap, resolved.hit.slot, value);
                return Ok(());
            }
        }
        let strict = force_strict || context.function_is_strict(function_id);
        self.with_handle_scope(|vm, scope| {
            let owner = vm.scoped_value(scope, receiver);
            let pending = vm.scoped_value(scope, value);
            let property_key = vm.coerce_property_key_value(stack, context, key_value)?;
            let receiver = vm.escape_scoped(owner);
            let value = vm.escape_scoped(pending);
            if let Some(result) =
                vm.store_typed_number_element(stack, context, receiver, property_key, value)
            {
                return result;
            }

            let name: std::sync::Arc<str>;
            let mut digits = itoa::Buffer::new();
            let key = if let Some(symbol) = property_key.as_symbol(&vm.gc_heap) {
                VmPropertyKey::Symbol(symbol)
            } else if let Some((atom, spelling)) = property_key
                .as_string(&vm.gc_heap)
                .and_then(|key| vm.interned_string_key(key))
            {
                name = spelling;
                VmPropertyKey::Atom(crate::property_atom::AtomizedPropertyKey::new(
                    crate::property_atom::PropertyAtom::new(atom),
                    &name,
                ))
            } else if let Some(string) = property_key.as_string(&vm.gc_heap) {
                VmPropertyKey::OwnedString(string.to_key_spelling(&vm.gc_heap))
            } else if let Some(index) = property_key.as_i32() {
                // An integer key is spelled on the stack, not allocated.
                VmPropertyKey::Atom(vm.index_atomized_key(index, &mut digits))
            } else if let Some(number) = property_key.as_number() {
                VmPropertyKey::OwnedString(number.to_display_string())
            } else {
                return Err(CommittedValueError::Fatal(VmError::InvalidOperand));
            };

            if receiver.is_undefined() || receiver.is_null() || receiver.is_hole() {
                return Err(CommittedValueError::JavaScript(vm.err_type(
                    (format!("Cannot set property on {}", value_kind_name(&receiver))).into(),
                )));
            }
            // A keyed store that adds a string-keyed property may first leave its
            // receiver in dictionary mode.
            if let Some(mut obj) = receiver.as_object()
                && let Some(atom) = (match &key {
                    VmPropertyKey::Atom(key) => Some(key.atom().id()),
                    VmPropertyKey::OwnedString(name) => {
                        Some(crate::isolate_names::names(&vm.gc_heap).lookup(name))
                    }
                    VmPropertyKey::Symbol(_) => None,
                    VmPropertyKey::String(name) => {
                        Some(crate::isolate_names::names(&vm.gc_heap).lookup(name))
                    }
                })
                && object::keyed_addition_normalizes(obj, &vm.gc_heap, atom)
                && matches!(
                    vm.lookup_own_vm_property_key(obj, &key),
                    crate::object::PropertyLookup::Absent
                )
            {
                crate::object::normalize_before_keyed_addition(&mut obj, &mut vm.gc_heap, atom)
                    .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
            }
            let receiver = vm.escape_scoped(owner);
            let value = vm.escape_scoped(pending);
            let wrapper_name = if receiver.is_boolean() {
                Some(crate::realm_intrinsics::Intrinsic::BooleanPrototype)
            } else if receiver.is_number() {
                Some(crate::realm_intrinsics::Intrinsic::NumberPrototype)
            } else if receiver.is_string() {
                Some(crate::realm_intrinsics::Intrinsic::StringPrototype)
            } else if receiver.is_symbol() {
                Some(crate::realm_intrinsics::Intrinsic::SymbolPrototype)
            } else if receiver.is_big_int() {
                Some(crate::realm_intrinsics::Intrinsic::BigIntPrototype)
            } else {
                None
            };
            let accepted = if let Some(wrapper_name) = wrapper_name {
                let parent = vm
                    .primitive_wrapper_prototype(wrapper_name)
                    .map_err(CommittedValueError::JavaScript)?;
                vm.ordinary_set_data_value(
                    stack,
                    context,
                    Value::object(parent),
                    &key,
                    value,
                    receiver,
                    0,
                )?
            } else {
                vm.ordinary_set_data_value(stack, context, receiver, &key, value, receiver, 0)?
            };
            if !accepted {
                let name = key.string_name().unwrap_or("symbol");
                vm.failed_set_result(strict, format!("Cannot assign to property '{name}'"))
                    .map_err(CommittedValueError::JavaScript)?;
            }
            Ok(())
        })
    }

    /// A primitive string needs no observable key coercion. Complete a
    /// proved dictionary write before allocating a generic Set frame or
    /// decoding the spelling of an already interned key.
    fn try_dictionary_string_store(
        &mut self,
        object: object::JsObject,
        key: crate::JsString,
        value: Value,
    ) -> bool {
        use crate::property_atom::AtomId;

        let atom = self.string_key_atom(key).unwrap_or(AtomId::NONE);
        let Some(store) = object::DictionaryStringStore::prepare(object, &self.gc_heap, atom)
        else {
            return false;
        };
        let atom = if atom == AtomId::NONE {
            let name = key.to_key_spelling(&self.gc_heap);
            let atom = crate::isolate_names::names_mut(&mut self.gc_heap).intern(&name);
            self.gc_heap
                .with_payload(key.handle(), |body| body.set_cached_atom(atom));
            atom
        } else {
            atom
        };
        store.commit(&mut self.gc_heap, atom, value);
        true
    }

    /// This store site's cache program lowered for inline execution, or `None`
    /// to leave the access on the stub.
    ///
    /// Existing-slot programs name their guarded writable own slot. A bounded
    /// add-transition program additionally names immutable parent/child shapes
    /// and the complete null/direct-terminal-prototype proof; anything that may
    /// allocate or observe user code stays on the stub.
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
