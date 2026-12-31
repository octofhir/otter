//! Method-call opcode helpers.
//!
//! Property lookup supplies the target. This module handles invocation,
//! including guarded intrinsics and feedback on the resolved callable.
//!
//! # Contents
//! - `CallMethodValue` execution with prepared operands.
//! - Callback-driven Array and TypedArray prototype methods.
//! - One property load site for own and inherited data methods across
//!   published frames and generated resolution.
//! - [builtin] validates cached array and collection methods before [leaf] operations.
//! - A checked builtin holder supplies a final property or its unchecked parent.
//! - Getter invocation is shared by builtin replacements and ordinary methods.
//! - Resolved intrinsic target feedback before forwarding to a callable receiver.
//!
//! # Invariants
//! - A cacheable getter, an absent key and a non-callable result are final.
//!   Only an unknown lookup needs ordinary `[[Get]]`.
//! - The caller stays at its source PC through lookup and callbacks.
//!   A completed method returns Next. Staged calls arm successful delivery
//!   and return Call without advancing the frame.
//! - Callback receivers, elements, accumulators, and results stay in traced
//!   anchors across moving GC; nested calls share the current activation stack.
//! - Generator and iterator methods dispatch through their installed natives.
//! - Method arguments use the caller's register span or a rooted packet.
//!   Resolution paths reload registers after observable callbacks.
//! - Resolved function intrinsics publish their call target before forwarding
//!   to the receiver; callee effects and collection cannot precede observation.
//! - Native and bound callable receivers use ordinary `[[Get]]`; accessors
//!   receive the original receiver, and their returned callable is used once.
//! - Array and collection guards run before argument materialization. Only
//!   allocating builtin paths publish owned receiver and argument cells.
//!
//! # See also
//! - [`crate::call_ops`]
//! - [`crate::executable`]

#![forbid(unsafe_code)]

use crate::ValueWindow;
use crate::activation_stack::{ActivationStack, DispatchFrame};
use crate::interp::OpStep;
use crate::runtime_activation::CommittedValueError;
use otter_bytecode::wordcode::{CallKind, MethodOperands};
use smallvec::SmallVec;

use crate::argument_window::BytecodeArgumentWindow;
use crate::binary::dispatch::ViewRequest;
use crate::{
    CodeBlock, CodeBlockInstruction, ExecutionContext, Interpreter, NumberValue, Value, VmError,
    native_function::VmIntrinsicFunction, read_register, require_callable, write_register,
};

/// `true` when a collection's recorded `[[Prototype]]` is the canonical realm
/// prototype: either implicit (`None` — the default) or an explicit override
/// that still points at `expected`. Any other object is a user-installed
/// prototype that could shadow the builtin, so the direct dispatch bails.
fn prototype_override_is(override_value: Option<Value>, expected: crate::object::JsObject) -> bool {
    match override_value {
        None => true,
        Some(value) => value.as_object() == Some(expected),
    }
}

mod builtin;
#[cfg(test)]
mod callable_get_tests;
pub(crate) use builtin::Builtin;
mod ic;
mod jit_snapshot;
pub(crate) mod leaf;
pub(crate) use ic::{CollectionFastOp, MethodCallIc};
pub(crate) use jit_snapshot::{
    array_named_lookup_guard, collection_guard, regexp_guard, regexp_last_index_slot,
};

/// Clamp a `ToIntegerOrInfinity` result to an absolute index within
/// `[0, len]` per the relative-index convention shared by §23.2.3
/// `slice` / `subarray` (negative counts from the end, `±Infinity`
/// saturate to the bounds).
fn relative_index_clamp(relative: f64, len: i64) -> i64 {
    if relative < 0.0 {
        let v = len as f64 + relative;
        if v < 0.0 { 0 } else { v as i64 }
    } else {
        relative.min(len as f64) as i64
    }
}

pub(crate) fn is_function_prototype_intrinsic_value(
    value: Value,
    heap: &otter_gc::GcHeap,
    intrinsic: VmIntrinsicFunction,
) -> bool {
    value
        .native_for_call(heap)
        .is_some_and(|native| native.is_vm_intrinsic(heap, intrinsic))
}

/// Keep only bytecode coordinates across resolution. Getters and cache
/// preparation can collect, so the receiver and arguments must come from
/// their traced registers after lookup.
struct MethodSite<'code> {
    args: otter_bytecode::wordcode::ArgumentRegisters<'code>,
    function: &'code CodeBlock,
    pc: u32,
    dst: u16,
}

impl<'code> MethodSite<'code> {
    #[inline]
    fn arguments<'frame>(
        &self,
        frame: &'frame crate::Frame,
    ) -> BytecodeArgumentWindow<'frame, 'code> {
        BytecodeArgumentWindow::new(frame, self.args)
    }

    #[inline]
    fn argument(&self, frame: &crate::Frame, index: usize) -> Result<Value, CommittedValueError> {
        self.arguments(frame)
            .argument(index)
            .map_err(CommittedValueError::Fatal)
    }

    /// Publish a synchronous result after any reentry.
    fn complete(
        &self,
        activation: &mut DispatchFrame<'_>,
        value: Value,
    ) -> Result<OpStep, CommittedValueError> {
        write_register(activation.frame_mut(), self.dst, value)
            .map_err(CommittedValueError::Fatal)?;
        Ok(OpStep::Next)
    }

    /// Dispatch using the receiver refreshed after lookup.
    fn invoke(
        &self,
        vm: &mut Interpreter,
        activation: &mut DispatchFrame<'_>,
        method: Value,
        receiver: Value,
    ) -> Result<OpStep, CommittedValueError> {
        let step = vm
            .dispatch_register_call(
                activation,
                method,
                CallKind::Method(receiver),
                self.dst,
                self.args,
            )
            .map_err(CommittedValueError::Fatal)?;
        if matches!(step, OpStep::Call) {
            vm.record_method_native_call(self, method, receiver);
        }
        Ok(step)
    }
}

impl Interpreter {
    /// Observe the resolved native value at the existing source, without [[Get]]
    /// replay or retaining a movable callback across invocation.
    fn record_method_native_call(&mut self, site: &MethodSite<'_>, method: Value, receiver: Value) {
        if self.jit_hook.is_none() || method.as_native_function().is_none() {
            return;
        }
        self.record_resolved_call_feedback(site.function, site.pc, method, receiver);
    }

    /// Use the fetched method word for its operands and its property site.
    pub(crate) fn do_call_method_value(
        &mut self,
        activation: &mut DispatchFrame<'_>,
        context: &ExecutionContext,
        function: &CodeBlock,
        instruction: CodeBlockInstruction<'_>,
        operands: MethodOperands<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let MethodOperands {
            dst,
            receiver: recv_reg,
            name: name_idx,
            args,
        } = operands;
        let site = MethodSite {
            args,
            function,
            pc: instruction.instruction_pc,
            dst,
        };
        let caller = activation.frame();
        let recv_value = read_register(caller, recv_reg).map_err(CommittedValueError::Fatal)?;
        let property_slot = instruction.property_slot();
        if recv_value.is_nullish() {
            let name = context
                .string_constant_str_for_function(caller.function_id, name_idx)
                .map(str::to_owned);
            return Err(CommittedValueError::JavaScript(
                self.nullish_read_error(&recv_value, name.as_deref()),
            ));
        }
        let key = context
            .property_atom(name_idx)
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        let name = key.name();
        let stack = activation.stack();
        let top_idx = stack.len() - 1;
        use builtin::MethodTarget;
        let resolved = if (recv_value.is_array() || recv_value.is_map() || recv_value.is_set())
            && let Some(id) = property_slot.and_then(|slot| slot.native().named_site())
        {
            self.cached_method_target(id, recv_value)
                .or_else(|| self.lookup_builtin_holder(id, recv_value, key))
        } else {
            None
        };
        let hit = match resolved {
            Some(MethodTarget::Builtin(target, _)) => {
                let value = match target
                    .probe(self, recv_value, &site.arguments(&stack[top_idx]))
                    .map_err(CommittedValueError::Fatal)?
                {
                    Some(value) => value,
                    None => target.invoke_rooted(self, stack, context, recv_value, site.args)?,
                };
                return site.complete(activation, value);
            }
            Some(MethodTarget::Property(hit)) => hit,
            Some(MethodTarget::Parent(base)) => self.with_handle_scope(|vm, scope| {
                let owner = vm.scoped_value(scope, recv_value);
                vm.resolve_get(
                    stack,
                    Some(context),
                    base,
                    2,
                    owner,
                    &crate::VmPropertyKey::atom(key),
                )
            })?,
            None => {
                self.load_method_target(stack, context, recv_reg, recv_value, property_slot, key)?
            }
        };
        let method = match hit {
            crate::LoadHit::Value(value) => value,
            crate::LoadHit::Getter(getter) => {
                let receiver =
                    read_register(&stack[top_idx], recv_reg).map_err(CommittedValueError::Fatal)?;
                self.run_callable_sync_rooted(
                    stack,
                    Some(context),
                    &getter,
                    receiver,
                    SmallVec::new(),
                )
                .map_err(CommittedValueError::completed_call)?
            }
        };
        if !self.is_callable_runtime(&method) {
            return Err(CommittedValueError::JavaScript(VmError::NotCallable));
        }
        // Intrinsic dispatch is authorized by the loaded function itself.
        // A shadowing method, including a getter result, wins over its name.
        let receiver =
            read_register(&stack[top_idx], recv_reg).map_err(CommittedValueError::Fatal)?;
        let mut resolved_intrinsic = |intrinsic| {
            if !self.is_callable_runtime(&receiver)
                || !is_function_prototype_intrinsic_value(method, &self.gc_heap, intrinsic)
            {
                return false;
            }
            self.record_method_native_call(&site, method, receiver);
            true
        };
        match name {
            "call" if resolved_intrinsic(VmIntrinsicFunction::FunctionPrototypeCall) => {
                let this_value = site.argument(&stack[top_idx], 0)?;
                activation
                    .stage_call(
                        receiver,
                        CallKind::Method(this_value),
                        dst,
                        site.args.without_receiver(),
                    )
                    .map_err(CommittedValueError::Fatal)?;
                Ok(OpStep::Call)
            }
            "apply" if resolved_intrinsic(VmIntrinsicFunction::FunctionPrototypeApply) => {
                let this_value = site.argument(&stack[top_idx], 0)?;
                let list = site.argument(&stack[top_idx], 1)?;
                self.stage_apply(activation, context, receiver, this_value, list, dst)?;
                Ok(OpStep::Call)
            }
            "bind" if resolved_intrinsic(VmIntrinsicFunction::FunctionPrototypeBind) => {
                let result = self.with_register_args(
                    stack,
                    receiver,
                    site.args,
                    |vm, stack, target, args| vm.bind_function(stack, context, target, args),
                )?;
                site.complete(activation, result)
            }
            "toString" if resolved_intrinsic(VmIntrinsicFunction::FunctionPrototypeToString) => {
                site.complete(activation, self.function_to_string(context, receiver)?)
            }
            _ => site.invoke(self, activation, method, receiver),
        }
    }

    /// Run the resolved Map/Set builtin with the receiver and arguments rooted
    /// (an inserting `set` / `add` can scavenge). Flattens a string key in place
    /// so the per-entry SameValueZero compare runs flat (see
    /// `equals_string_bodies`); for the inserting ops the forwarded receiver is
    /// read back from the root slot to return the relocated collection.
    pub(crate) fn dispatch_collection_builtin_rooted(
        &mut self,
        op: CollectionFastOp,
        recv: Value,
        key: Value,
        value: Value,
    ) -> Result<Value, VmError> {
        self.with_inline_native_args(recv, [key, value], 2, |vm, info, args| {
            // Flatten the string key once so stored keys stay flat and lookups
            // compare flat-vs-flat instead of re-materializing a rope per probe.
            let key = args.at(0);
            if let Some(s) = key.as_string(&vm.gc_heap) {
                let _ = s.flatten_in_place(&mut vm.gc_heap);
            }

            let key = args.at(0);
            match op {
                CollectionFastOp::MapGet => {
                    let map = info.receiver().as_map().ok_or(VmError::InvalidOperand)?;
                    Ok(crate::collections::map_get(map, &vm.gc_heap, &key)
                        .unwrap_or_else(Value::undefined))
                }
                CollectionFastOp::MapHas => {
                    let map = info.receiver().as_map().ok_or(VmError::InvalidOperand)?;
                    Ok(Value::boolean(crate::collections::map_has(
                        map,
                        &vm.gc_heap,
                        &key,
                    )))
                }
                CollectionFastOp::MapDelete => {
                    let map = info.receiver().as_map().ok_or(VmError::InvalidOperand)?;
                    Ok(Value::boolean(crate::collections::map_delete(
                        map,
                        &mut vm.gc_heap,
                        &key,
                    )))
                }
                CollectionFastOp::MapSet => {
                    let map = info.receiver().as_map().ok_or(VmError::InvalidOperand)?;
                    let value = args.at(1);
                    crate::collections::map_set(map, &mut vm.gc_heap, key, value)
                        .map_err(VmError::from)?;
                    Ok(info.receiver())
                }
                CollectionFastOp::SetHas => {
                    let set = info.receiver().as_set().ok_or(VmError::InvalidOperand)?;
                    Ok(Value::boolean(crate::collections::set_has(
                        set,
                        &vm.gc_heap,
                        &key,
                    )))
                }
                CollectionFastOp::SetDelete => {
                    let set = info.receiver().as_set().ok_or(VmError::InvalidOperand)?;
                    Ok(Value::boolean(crate::collections::set_delete(
                        set,
                        &mut vm.gc_heap,
                        &key,
                    )))
                }
                CollectionFastOp::SetAdd => {
                    let set = info.receiver().as_set().ok_or(VmError::InvalidOperand)?;
                    crate::collections::set_add(set, &mut vm.gc_heap, key)
                        .map_err(VmError::from)?;
                    Ok(info.receiver())
                }
            }
        })
    }

    /// Optimizing-tier `Array.prototype.push(value)` runtime entry.
    ///
    /// The compiled site has already guarded that `frame[recv_reg]` is an
    /// ordinary dense array whose `%Array.prototype%` push slot still holds the
    /// original builtin, and has materialized the live frame for the call's
    /// safepoint. The receiver is read back from the (rooted) frame window;
    /// `value_bits` is the boxed argument passed by value (its source register
    /// may already be reused). Both words are rooted across any backing
    /// store growth. The new length is written back to `frame[dst]`.
    pub fn jit_runtime_array_push(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame_index: usize,
        dst: u16,
        recv_reg: u16,
        value_bits: u64,
    ) -> Result<(), CommittedValueError> {
        let recv =
            read_register(&stack[frame_index], recv_reg).map_err(CommittedValueError::Fatal)?;
        let value = Value::from_abi_bits(value_bits);
        let result =
            self.with_inline_native_args(recv, [value, Value::UNDEFINED], 1, |vm, info, args| {
                vm.array_live_method_dispatch(
                    stack,
                    context,
                    crate::array_prototype::ArrayMethodTag::Push,
                    info.receiver(),
                    args,
                )
            })?;
        write_register(&mut stack[frame_index], dst, result).map_err(CommittedValueError::Fatal)?;
        Ok(())
    }

    /// Both IC and lookup hits use the same rooted register packet.
    fn dispatch_array_builtin_rooted(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        tag: crate::array_prototype::ArrayMethodTag,
        recv: Value,
        registers: otter_bytecode::wordcode::ArgumentRegisters<'_>,
    ) -> Result<Value, CommittedValueError> {
        self.with_register_args(stack, recv, registers, |vm, stack, receiver, args| {
            vm.array_live_method_dispatch(stack, context, tag, receiver, args)
        })
    }

    /// §23.2.3 TypedArray prototype callback methods —
    /// `forEach` / `map` / `filter` / `find` / `findIndex` /
    /// `findLast` / `findLastIndex` / `every` / `some` / `reduce` /
    /// `reduceRight`. Same shape as the Array prototype family but
    /// element snapshots come from the TypedArray's backing buffer
    /// and `map` / `filter` allocate a fresh TypedArray of the
    /// receiver's kind.
    ///
    /// <https://tc39.es/ecma262/#sec-typedarray.prototype-objects>
    #[allow(clippy::too_many_arguments)]
    /// §23.2.3 TypedArray prototype callback methods, value-returning
    /// form for the real-native dispatch path (`bootstrap_typed_array`'s
    /// `ta_*` callback wrappers call this through `NativeCtx`). Mirrors
    /// the Array callback driver: elements are snapshot once, then each
    /// callback re-enters through `run_callable_sync`. For `map` /
    /// `filter` the species result is allocated per §23.2.3.20 / .10 and
    /// pinned on the iteration-anchor stack so a GC triggered inside a
    /// callback cannot reclaim it.
    /// Live per-iteration element read for callback-driven
    /// TypedArray methods (§23.2.3 — `Get(O, ToString(k))` each
    /// step): a buffer detached or shrunk mid-iteration yields
    /// `undefined`, and writes from earlier callbacks are observed.
    pub(crate) fn ta_live_element(
        &mut self,
        t: &crate::binary::typed_array::JsTypedArray,
        i: usize,
    ) -> Result<Value, VmError> {
        if t.buffer(&self.gc_heap).is_detached(&self.gc_heap) || i >= t.length(&self.gc_heap) {
            return Ok(Value::undefined());
        }
        t.get(&mut self.gc_heap, i).map_err(crate::oom_to_vm)
    }

    fn run_typed_array_callback(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        callee: Value,
        this_arg: Value,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        let owned: SmallVec<[Value; 8]> = args.iter().collect();
        self.run_callable_sync_rooted(stack, Some(context), &callee, this_arg, owned)
            .map_err(CommittedValueError::completed_call)
    }

    pub(crate) fn typed_array_callback_value_dispatch(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        t: &crate::binary::typed_array::JsTypedArray,
        name: &str,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        let ta_value = Value::typed_array(*t);
        // §23.2.4.4 ValidateTypedArray — a detached or out-of-bounds
        // backing buffer (a fixed-length view whose resizable buffer
        // shrank past its end) throws before the length read or any
        // callback runs.
        if t.is_out_of_bounds(&self.gc_heap) {
            return Err(CommittedValueError::JavaScript(self.err_type(
                (format!(
                    "TypedArray.prototype.{name} called on a detached or out-of-bounds ArrayBuffer"
                ))
                .into(),
            )));
        }
        let len = t.length(&self.gc_heap);
        let this_arg = args.argument(1);
        let callee =
            require_callable(args.first().as_ref()).map_err(CommittedValueError::JavaScript)?;

        // Every value reused after a callback lives in the collector-traced
        // iteration-anchor range. Callback execution may move the receiver,
        // callee, `thisArg`, the current element, or an arbitrary reduce
        // accumulator; raw `Value` / `JsTypedArray` copies must therefore be
        // re-read after every re-entry.
        const RECEIVER: usize = 0;
        const CALLEE: usize = 1;
        const THIS_ARG: usize = 2;
        const ELEMENT: usize = 3;
        const CARRIED: usize = 4;
        let anchor_base = self.iteration_anchors_for_trace().len();
        self.push_iteration_anchor(ta_value);
        self.push_iteration_anchor(callee);
        self.push_iteration_anchor(this_arg);
        self.push_iteration_anchor(Value::undefined());
        self.push_iteration_anchor(args.argument(1));

        let result = (|interp: &mut Self| -> Result<Value, CommittedValueError> {
            match name {
                "forEach" => {
                    for i in 0..len {
                        let t = interp
                            .iteration_anchor(anchor_base + RECEIVER)
                            .as_typed_array(&interp.gc_heap)
                            .ok_or(VmError::InvalidOperand)
                            .map_err(CommittedValueError::Fatal)?;
                        let value = interp
                            .ta_live_element(&t, i)
                            .map_err(CommittedValueError::JavaScript)?;
                        interp.set_iteration_anchor(anchor_base + ELEMENT, value);
                        interp.run_typed_array_callback(
                            stack,
                            context,
                            interp.iteration_anchor(anchor_base + CALLEE),
                            interp.iteration_anchor(anchor_base + THIS_ARG),
                            ValueWindow::from(&[
                                interp.iteration_anchor(anchor_base + ELEMENT),
                                Value::number(NumberValue::from_i32(i as i32)),
                                interp.iteration_anchor(anchor_base + RECEIVER),
                            ]),
                        )?;
                    }
                    Ok(Value::undefined())
                }
                "map" => {
                    // §23.2.3.20 — `A = ? TypedArraySpeciesCreate(O, « len »)`
                    // (step 5) runs before any callback. `A` is pinned on the
                    // iteration-anchor stack so it stays GC-rooted across each
                    // callback re-entry.
                    let t = interp
                        .iteration_anchor(anchor_base + RECEIVER)
                        .as_typed_array(&interp.gc_heap)
                        .ok_or(VmError::InvalidOperand)
                        .map_err(CommittedValueError::Fatal)?;
                    let a = interp.typed_array_species_create(stack, context, &t, len)?;
                    let a_value = Value::typed_array(a);
                    let target_kind = a.kind();
                    let output_anchor = interp.push_iteration_anchor(a_value) - 1;
                    for i in 0..len {
                        let t = interp
                            .iteration_anchor(anchor_base + RECEIVER)
                            .as_typed_array(&interp.gc_heap)
                            .ok_or(VmError::InvalidOperand)
                            .map_err(CommittedValueError::Fatal)?;
                        let value = interp
                            .ta_live_element(&t, i)
                            .map_err(CommittedValueError::JavaScript)?;
                        interp.set_iteration_anchor(anchor_base + ELEMENT, value);
                        let mapped = interp.run_typed_array_callback(
                            stack,
                            context,
                            interp.iteration_anchor(anchor_base + CALLEE),
                            interp.iteration_anchor(anchor_base + THIS_ARG),
                            ValueWindow::from(&[
                                interp.iteration_anchor(anchor_base + ELEMENT),
                                Value::number(NumberValue::from_i32(i as i32)),
                                interp.iteration_anchor(anchor_base + RECEIVER),
                            ]),
                        )?;
                        interp.set_iteration_anchor(anchor_base + CARRIED, mapped);
                        let mapped = interp.iteration_anchor(anchor_base + CARRIED);
                        let coerced = crate::binary::dispatch::coerce_element_for_store(
                            &mut interp.gc_heap,
                            target_kind,
                            &mapped,
                        )
                        .map_err(CommittedValueError::JavaScript)?;
                        interp.set_iteration_anchor(anchor_base + CARRIED, coerced);
                        let output = interp
                            .iteration_anchor(output_anchor)
                            .as_typed_array(&interp.gc_heap)
                            .ok_or(VmError::InvalidOperand)
                            .map_err(CommittedValueError::Fatal)?;
                        let coerced = interp.iteration_anchor(anchor_base + CARRIED);
                        output.set(&mut interp.gc_heap, i, &coerced);
                    }
                    Ok(interp.iteration_anchor(output_anchor))
                }
                "filter" => {
                    // §23.2.3.10 — run the predicate over every element,
                    // collecting kept values, then call
                    // `TypedArraySpeciesCreate(O, « captured »)` (step 9) with
                    // the kept count and copy the survivors in. The kept
                    // range itself is collector-traced so BigInt values are
                    // rewritten by a moving collection.
                    let kept_base = interp.iteration_anchors_for_trace().len();
                    for i in 0..len {
                        let t = interp
                            .iteration_anchor(anchor_base + RECEIVER)
                            .as_typed_array(&interp.gc_heap)
                            .ok_or(VmError::InvalidOperand)
                            .map_err(CommittedValueError::Fatal)?;
                        let value = interp
                            .ta_live_element(&t, i)
                            .map_err(CommittedValueError::JavaScript)?;
                        interp.set_iteration_anchor(anchor_base + ELEMENT, value);
                        let selected = interp.run_typed_array_callback(
                            stack,
                            context,
                            interp.iteration_anchor(anchor_base + CALLEE),
                            interp.iteration_anchor(anchor_base + THIS_ARG),
                            ValueWindow::from(&[
                                interp.iteration_anchor(anchor_base + ELEMENT),
                                Value::number(NumberValue::from_i32(i as i32)),
                                interp.iteration_anchor(anchor_base + RECEIVER),
                            ]),
                        )?;
                        if selected.to_boolean(&interp.gc_heap) {
                            interp.push_iteration_anchor(
                                interp.iteration_anchor(anchor_base + ELEMENT),
                            );
                        }
                    }
                    let kept_len = interp.iteration_anchors_for_trace().len() - kept_base;
                    let t = interp
                        .iteration_anchor(anchor_base + RECEIVER)
                        .as_typed_array(&interp.gc_heap)
                        .ok_or(VmError::InvalidOperand)
                        .map_err(CommittedValueError::Fatal)?;
                    let a = interp.typed_array_species_create(stack, context, &t, kept_len)?;
                    let target_kind = a.kind();
                    let output_anchor = interp.push_iteration_anchor(Value::typed_array(a)) - 1;
                    for i in 0..kept_len {
                        let kept = interp.iteration_anchor(kept_base + i);
                        let coerced = crate::binary::dispatch::coerce_element_for_store(
                            &mut interp.gc_heap,
                            target_kind,
                            &kept,
                        )
                        .map_err(CommittedValueError::JavaScript)?;
                        interp.set_iteration_anchor(anchor_base + CARRIED, coerced);
                        let output = interp
                            .iteration_anchor(output_anchor)
                            .as_typed_array(&interp.gc_heap)
                            .ok_or(VmError::InvalidOperand)
                            .map_err(CommittedValueError::Fatal)?;
                        let coerced = interp.iteration_anchor(anchor_base + CARRIED);
                        output.set(&mut interp.gc_heap, i, &coerced);
                    }
                    Ok(interp.iteration_anchor(output_anchor))
                }
                "find" => {
                    let mut found = Value::undefined();
                    for i in 0..len {
                        let t = interp
                            .iteration_anchor(anchor_base + RECEIVER)
                            .as_typed_array(&interp.gc_heap)
                            .ok_or(VmError::InvalidOperand)
                            .map_err(CommittedValueError::Fatal)?;
                        let value = interp
                            .ta_live_element(&t, i)
                            .map_err(CommittedValueError::JavaScript)?;
                        interp.set_iteration_anchor(anchor_base + ELEMENT, value);
                        let hit = interp.run_typed_array_callback(
                            stack,
                            context,
                            interp.iteration_anchor(anchor_base + CALLEE),
                            interp.iteration_anchor(anchor_base + THIS_ARG),
                            ValueWindow::from(&[
                                interp.iteration_anchor(anchor_base + ELEMENT),
                                Value::number(NumberValue::from_i32(i as i32)),
                                interp.iteration_anchor(anchor_base + RECEIVER),
                            ]),
                        )?;
                        if hit.to_boolean(&interp.gc_heap) {
                            found = interp.iteration_anchor(anchor_base + ELEMENT);
                            break;
                        }
                    }
                    Ok(found)
                }
                "findIndex" => {
                    let mut idx: i32 = -1;
                    for i in 0..len {
                        let t = interp
                            .iteration_anchor(anchor_base + RECEIVER)
                            .as_typed_array(&interp.gc_heap)
                            .ok_or(VmError::InvalidOperand)
                            .map_err(CommittedValueError::Fatal)?;
                        let value = interp
                            .ta_live_element(&t, i)
                            .map_err(CommittedValueError::JavaScript)?;
                        interp.set_iteration_anchor(anchor_base + ELEMENT, value);
                        let hit = interp.run_typed_array_callback(
                            stack,
                            context,
                            interp.iteration_anchor(anchor_base + CALLEE),
                            interp.iteration_anchor(anchor_base + THIS_ARG),
                            ValueWindow::from(&[
                                interp.iteration_anchor(anchor_base + ELEMENT),
                                Value::number(NumberValue::from_i32(i as i32)),
                                interp.iteration_anchor(anchor_base + RECEIVER),
                            ]),
                        )?;
                        if hit.to_boolean(&interp.gc_heap) {
                            idx = i as i32;
                            break;
                        }
                    }
                    Ok(Value::number_i32(idx))
                }
                "findLast" => {
                    let mut found = Value::undefined();
                    for i in (0..len).rev() {
                        let t = interp
                            .iteration_anchor(anchor_base + RECEIVER)
                            .as_typed_array(&interp.gc_heap)
                            .ok_or(VmError::InvalidOperand)
                            .map_err(CommittedValueError::Fatal)?;
                        let value = interp
                            .ta_live_element(&t, i)
                            .map_err(CommittedValueError::JavaScript)?;
                        interp.set_iteration_anchor(anchor_base + ELEMENT, value);
                        let hit = interp.run_typed_array_callback(
                            stack,
                            context,
                            interp.iteration_anchor(anchor_base + CALLEE),
                            interp.iteration_anchor(anchor_base + THIS_ARG),
                            ValueWindow::from(&[
                                interp.iteration_anchor(anchor_base + ELEMENT),
                                Value::number(NumberValue::from_i32(i as i32)),
                                interp.iteration_anchor(anchor_base + RECEIVER),
                            ]),
                        )?;
                        if hit.to_boolean(&interp.gc_heap) {
                            found = interp.iteration_anchor(anchor_base + ELEMENT);
                            break;
                        }
                    }
                    Ok(found)
                }
                "findLastIndex" => {
                    let mut idx: i32 = -1;
                    for i in (0..len).rev() {
                        let t = interp
                            .iteration_anchor(anchor_base + RECEIVER)
                            .as_typed_array(&interp.gc_heap)
                            .ok_or(VmError::InvalidOperand)
                            .map_err(CommittedValueError::Fatal)?;
                        let value = interp
                            .ta_live_element(&t, i)
                            .map_err(CommittedValueError::JavaScript)?;
                        interp.set_iteration_anchor(anchor_base + ELEMENT, value);
                        let hit = interp.run_typed_array_callback(
                            stack,
                            context,
                            interp.iteration_anchor(anchor_base + CALLEE),
                            interp.iteration_anchor(anchor_base + THIS_ARG),
                            ValueWindow::from(&[
                                interp.iteration_anchor(anchor_base + ELEMENT),
                                Value::number(NumberValue::from_i32(i as i32)),
                                interp.iteration_anchor(anchor_base + RECEIVER),
                            ]),
                        )?;
                        if hit.to_boolean(&interp.gc_heap) {
                            idx = i as i32;
                            break;
                        }
                    }
                    Ok(Value::number_i32(idx))
                }
                "every" => {
                    let mut all = true;
                    for i in 0..len {
                        let t = interp
                            .iteration_anchor(anchor_base + RECEIVER)
                            .as_typed_array(&interp.gc_heap)
                            .ok_or(VmError::InvalidOperand)
                            .map_err(CommittedValueError::Fatal)?;
                        let value = interp
                            .ta_live_element(&t, i)
                            .map_err(CommittedValueError::JavaScript)?;
                        interp.set_iteration_anchor(anchor_base + ELEMENT, value);
                        let hit = interp.run_typed_array_callback(
                            stack,
                            context,
                            interp.iteration_anchor(anchor_base + CALLEE),
                            interp.iteration_anchor(anchor_base + THIS_ARG),
                            ValueWindow::from(&[
                                interp.iteration_anchor(anchor_base + ELEMENT),
                                Value::number(NumberValue::from_i32(i as i32)),
                                interp.iteration_anchor(anchor_base + RECEIVER),
                            ]),
                        )?;
                        if !hit.to_boolean(&interp.gc_heap) {
                            all = false;
                            break;
                        }
                    }
                    Ok(Value::boolean(all))
                }
                "some" => {
                    let mut any = false;
                    for i in 0..len {
                        let t = interp
                            .iteration_anchor(anchor_base + RECEIVER)
                            .as_typed_array(&interp.gc_heap)
                            .ok_or(VmError::InvalidOperand)
                            .map_err(CommittedValueError::Fatal)?;
                        let value = interp
                            .ta_live_element(&t, i)
                            .map_err(CommittedValueError::JavaScript)?;
                        interp.set_iteration_anchor(anchor_base + ELEMENT, value);
                        let hit = interp.run_typed_array_callback(
                            stack,
                            context,
                            interp.iteration_anchor(anchor_base + CALLEE),
                            interp.iteration_anchor(anchor_base + THIS_ARG),
                            ValueWindow::from(&[
                                interp.iteration_anchor(anchor_base + ELEMENT),
                                Value::number(NumberValue::from_i32(i as i32)),
                                interp.iteration_anchor(anchor_base + RECEIVER),
                            ]),
                        )?;
                        if hit.to_boolean(&interp.gc_heap) {
                            any = true;
                            break;
                        }
                    }
                    Ok(Value::boolean(any))
                }
                "reduce" | "reduceRight" => {
                    let has_init = args.len() >= 2;
                    let reverse = name == "reduceRight";
                    if len == 0 && !has_init {
                        return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
                    }
                    let step: i64 = if reverse { -1 } else { 1 };
                    let start_idx = if has_init {
                        if reverse { len as i64 - 1 } else { 0 }
                    } else {
                        let seed = if reverse { len - 1 } else { 0 };
                        let t = interp
                            .iteration_anchor(anchor_base + RECEIVER)
                            .as_typed_array(&interp.gc_heap)
                            .ok_or(VmError::InvalidOperand)
                            .map_err(CommittedValueError::Fatal)?;
                        let seed_value = interp
                            .ta_live_element(&t, seed)
                            .map_err(CommittedValueError::JavaScript)?;
                        interp.set_iteration_anchor(anchor_base + CARRIED, seed_value);
                        seed as i64 + step
                    };
                    let mut i = start_idx;
                    while i >= 0 && (i as usize) < len {
                        let t = interp
                            .iteration_anchor(anchor_base + RECEIVER)
                            .as_typed_array(&interp.gc_heap)
                            .ok_or(VmError::InvalidOperand)
                            .map_err(CommittedValueError::Fatal)?;
                        let value = interp
                            .ta_live_element(&t, i as usize)
                            .map_err(CommittedValueError::JavaScript)?;
                        interp.set_iteration_anchor(anchor_base + ELEMENT, value);
                        let next_acc = interp.run_typed_array_callback(
                            stack,
                            context,
                            interp.iteration_anchor(anchor_base + CALLEE),
                            Value::undefined(),
                            ValueWindow::from(&[
                                interp.iteration_anchor(anchor_base + CARRIED),
                                interp.iteration_anchor(anchor_base + ELEMENT),
                                Value::number(NumberValue::from_i32(i as i32)),
                                interp.iteration_anchor(anchor_base + RECEIVER),
                            ]),
                        )?;
                        interp.set_iteration_anchor(anchor_base + CARRIED, next_acc);
                        i += step;
                    }
                    Ok(interp.iteration_anchor(anchor_base + CARRIED))
                }
                _ => Err(CommittedValueError::JavaScript(VmError::TypeMismatch)),
            }
        })(self);
        self.pop_iteration_anchors_to(anchor_base);
        result
    }

    /// §23.2.4.1 `TypedArraySpeciesCreate(exemplar, « length »)`.
    /// Resolves `SpeciesConstructor(exemplar, %DefaultConstructor%)`
    /// (§7.3.22) — observing a user `constructor` / `@@species`
    /// override — then performs `TypedArrayCreate(constructor,
    /// « length »)` (§23.2.4.2) and validates the result is a
    /// non-detached TypedArray of at least `length` elements.
    fn typed_array_species_create(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        exemplar: &crate::binary::typed_array::JsTypedArray,
        length: usize,
    ) -> Result<crate::binary::typed_array::JsTypedArray, CommittedValueError> {
        self.typed_array_create_via_species(stack, context, exemplar, ViewRequest::Length(length))
    }

    /// Whether TypedArraySpeciesCreate's constructor for `exemplar` is the
    /// intrinsic constructor of its kind, provable without running code:
    /// `constructor` resolves as data to that constructor (or is absent or
    /// `undefined`, which selects it as the default), and the constructor's
    /// `@@species` is still `%TypedArray%`'s original getter, which returns
    /// it. Only the default realm, whose intrinsics these are, qualifies.
    fn typed_array_species_is_intrinsic(&self, exemplar: crate::binary::JsTypedArray) -> bool {
        if self.active_realm_id != 0 {
            return false;
        }
        let heap = &self.gc_heap;
        let kind = exemplar.kind();
        let (Some(constructor), Some(species)) = (
            self.realm_intrinsics().typed_array_constructor(kind),
            self.realm_intrinsics().typed_array_species_getter(),
        ) else {
            return false;
        };
        if exemplar.expando(heap).is_some_and(|bag| {
            !matches!(
                crate::object::lookup_own(bag, heap, "constructor"),
                crate::object::PropertyLookup::Absent
            )
        }) {
            return false;
        }
        let prototype = match exemplar.custom_proto(heap) {
            Some(prototype) => prototype.as_object(),
            None => self.realm_intrinsics().get(
                crate::realm_intrinsics::Intrinsic::typed_array_prototype(kind),
            ),
        };
        let Some(prototype) = prototype else {
            return false;
        };
        match self.resolve_property_load(prototype, self.atomized_key("constructor")) {
            crate::property_cache::PropertyLoad::Absent(_) => return true,
            crate::property_cache::PropertyLoad::Data(resolved)
                if resolved.value.is_undefined() =>
            {
                return true;
            }
            crate::property_cache::PropertyLoad::Data(resolved)
                if resolved
                    .value
                    .as_native_function()
                    .is_some_and(|value| value.raw() == constructor.raw()) => {}
            _ => return false,
        }
        let own = constructor.own_properties_bag(heap);
        if !own.is_null()
            && crate::object::has_own_well_known_symbol(
                own,
                heap,
                crate::symbol::WellKnown::Species,
            )
        {
            return false;
        }
        let Some(parent) = constructor
            .prototype_override(heap)
            .and_then(|parent| parent.as_native_function())
        else {
            return false;
        };
        let bag = parent.own_properties_bag(heap);
        !bag.is_null()
            && matches!(
                crate::object::lookup_own_well_known_symbol(bag, heap, crate::symbol::WellKnown::Species),
                crate::object::PropertyLookup::Accessor { getter: Some(getter), .. }
                    if getter.as_native_function().is_some_and(|getter| getter.raw() == species.raw())
            )
    }

    /// Only a user-defined species constructor needs JS arguments. The
    /// intrinsic consumes the prepared length or buffer range directly.
    fn typed_array_create_via_species(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        exemplar: &crate::binary::JsTypedArray,
        request: ViewRequest<'_>,
    ) -> Result<crate::binary::JsTypedArray, CommittedValueError> {
        let kind = exemplar.kind();
        if self.typed_array_species_is_intrinsic(*exemplar) {
            return request
                .allocate(kind, self)
                .map_err(CommittedValueError::JavaScript);
        }
        let default_ctor = self
            .realm_intrinsics()
            .typed_array_constructor(kind)
            .map(Value::native_function)
            .ok_or_else(|| {
                CommittedValueError::JavaScript(
                    self.err_type(format!("%{}% intrinsic is missing", kind.name()).into()),
                )
            })?;
        let constructor = self.species_constructor_value(
            stack,
            context,
            &Value::typed_array(*exemplar),
            &default_ctor,
        )?;
        let number = |n: usize| Value::number_f64(n as f64);
        let mut args = SmallVec::new();
        let min_length = match request {
            ViewRequest::Length(n) => {
                args.push(number(n));
                Some(n)
            }
            ViewRequest::Buffer {
                buffer,
                byte_offset,
                length,
            } => {
                args.push(self.escape_scoped(buffer));
                args.push(number(byte_offset));
                if let Some(n) = length {
                    args.push(number(n));
                }
                None
            }
        };
        let result = self
            .run_construct_sync_rooted(stack, context, &constructor, constructor, args, 0)
            .map_err(CommittedValueError::completed_call)?;
        let Some(view) = result.as_typed_array(&self.gc_heap) else {
            return Err(CommittedValueError::JavaScript(self.err_type(
                "Species constructor did not return a TypedArray".into(),
            )));
        };
        if view.is_out_of_bounds(&self.gc_heap) {
            return Err(CommittedValueError::JavaScript(self.err_type(
                "Species constructor returned an out-of-bounds TypedArray".into(),
            )));
        }
        if min_length.is_some_and(|min| view.length(&self.gc_heap) < min) {
            return Err(CommittedValueError::JavaScript(self.err_type(
                "Species constructor returned a TypedArray smaller than required".into(),
            )));
        }
        if view.kind().is_bigint() != kind.is_bigint() {
            return Err(CommittedValueError::JavaScript(self.err_type(
                "Species constructor changed TypedArray content type".into(),
            )));
        }
        Ok(view)
    }

    /// §23.2.3.27 `%TypedArray%.prototype.subarray(begin, end)`,
    /// value-returning form for the real-native dispatch path. Builds a
    /// new view over the *same* buffer through `TypedArraySpeciesCreate`
    /// (the buffer form); `begin` / `end` coerce through
    /// `ToIntegerOrInfinity`, observing user `@@toPrimitive` / `valueOf`.
    pub(crate) fn typed_array_subarray_value_dispatch(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        t: &crate::binary::typed_array::JsTypedArray,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let source_handle = interp.scoped_value(scope, Value::typed_array(*t));
            let arg_handles: SmallVec<[crate::Local<'_>; 2]> = args
                .iter()
                .take(2)
                .map(|value| interp.scoped_value(scope, value))
                .collect();
            let source = interp
                .escape_scoped(source_handle)
                .as_typed_array(&interp.gc_heap)
                .ok_or(VmError::InvalidOperand)
                .map_err(CommittedValueError::Fatal)?;
            // §23.2.3.27 step 4 — `[[ArrayLength]]` is `0` for a detached
            // buffer; `subarray` does not itself throw on detachment.
            let src_len = source.length(&interp.gc_heap) as i64;
            let begin_arg = arg_handles
                .first()
                .map(|handle| interp.escape_scoped(*handle));
            let begin = interp.integer_or_infinity_for_arg(stack, context, begin_arg.as_ref())?;
            let begin_index = relative_index_clamp(begin, src_len);
            let end_arg = arg_handles
                .get(1)
                .map(|handle| interp.escape_scoped(*handle));
            let end_absent = end_arg.as_ref().is_none_or(|value| value.is_undefined());
            let relative_end = match end_arg.as_ref() {
                None => src_len as f64,
                Some(value) if value.is_undefined() => src_len as f64,
                Some(value) => interp.integer_or_infinity_for_arg(stack, context, Some(value))?,
            };
            let end_index = relative_index_clamp(relative_end, src_len);
            let new_length = (end_index - begin_index).max(0) as usize;

            // Both coercions above are observable. Refresh the source before
            // reading its buffer and construction-time internal slots.
            let source = interp
                .escape_scoped(source_handle)
                .as_typed_array(&interp.gc_heap)
                .ok_or(VmError::InvalidOperand)
                .map_err(CommittedValueError::Fatal)?;
            let buffer = source.buffer(&interp.gc_heap);
            let bpe = source.kind().bytes_per_element();
            // §23.2.3.30 step 13 — [[ByteOffset]] is the construction-time
            // slot; the `end` coercion may have detached the buffer, which
            // zeroes the public accessor but not the slot.
            let begin_byte_offset =
                source.raw_byte_offset(&interp.gc_heap) + begin_index as usize * bpe;

            let tracking = end_absent && source.is_length_tracking(&interp.gc_heap);
            let request = ViewRequest::Buffer {
                buffer: interp.scoped_value(scope, Value::array_buffer(buffer)),
                byte_offset: begin_byte_offset,
                length: (!tracking).then_some(new_length),
            };
            let a = interp.typed_array_create_via_species(stack, context, &source, request)?;
            Ok(Value::typed_array(a))
        })
    }

    /// §23.2.3.26 `%TypedArray%.prototype.slice(start, end)`,
    /// value-returning form for the real-native dispatch path. Coerces
    /// both operands through `ToIntegerOrInfinity` (observing user
    /// `@@toPrimitive` / `valueOf`), allocates the result via
    /// `TypedArraySpeciesCreate(O, « count »)`, then copies the in-range
    /// elements. The source buffer is re-checked for detachment after the
    /// (potentially re-entrant) species constructor runs; the element
    /// copy itself does not re-enter, so the result stays live as a local.
    pub(crate) fn typed_array_slice_value_dispatch(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        t: &crate::binary::typed_array::JsTypedArray,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let source_handle = interp.scoped_value(scope, Value::typed_array(*t));
            let arg_handles: SmallVec<[crate::Local<'_>; 2]> = args
                .iter()
                .take(2)
                .map(|value| interp.scoped_value(scope, value))
                .collect();
            let source = interp
                .escape_scoped(source_handle)
                .as_typed_array(&interp.gc_heap)
                .ok_or(VmError::InvalidOperand)
                .map_err(CommittedValueError::Fatal)?;
            if source.is_out_of_bounds(&interp.gc_heap) {
                return Err(CommittedValueError::JavaScript(interp.err_type(
                    ("Cannot slice a detached or out-of-bounds TypedArray".to_string()).into(),
                )));
            }
            let len = source.length(&interp.gc_heap) as i64;
            let start_arg = arg_handles
                .first()
                .map(|handle| interp.escape_scoped(*handle));
            let start = interp.integer_or_infinity_for_arg(stack, context, start_arg.as_ref())?;
            let k = relative_index_clamp(start, len);
            let end_arg = arg_handles
                .get(1)
                .map(|handle| interp.escape_scoped(*handle));
            let relative_end = match end_arg.as_ref() {
                None => len as f64,
                Some(value) if value.is_undefined() => len as f64,
                Some(value) => interp.integer_or_infinity_for_arg(stack, context, Some(value))?,
            };
            let final_index = relative_index_clamp(relative_end, len);
            let count = (final_index - k).max(0) as usize;

            // Argument coercion is observable, so refresh before resolving the
            // species constructor. The species helper roots both this source
            // and its argv across constructor lookup and construction.
            let source = interp
                .escape_scoped(source_handle)
                .as_typed_array(&interp.gc_heap)
                .ok_or(VmError::InvalidOperand)
                .map_err(CommittedValueError::Fatal)?;
            let a = interp.typed_array_species_create(stack, context, &source, count)?;
            let result_handle = interp.scoped_value(scope, Value::typed_array(a));
            if count > 0 {
                // §23.2.3.27 step 11 — the argument coercion and the species
                // constructor can both resize the source. Re-validate: an
                // out-of-bounds (or detached) source throws; otherwise clamp
                // the copy to the source's current length, leaving the tail
                // of the freshly-created (zeroed) result untouched.
                let source = interp
                    .escape_scoped(source_handle)
                    .as_typed_array(&interp.gc_heap)
                    .ok_or(VmError::InvalidOperand)
                    .map_err(CommittedValueError::Fatal)?;
                if source.is_out_of_bounds(&interp.gc_heap) {
                    return Err(CommittedValueError::JavaScript(interp.err_type(
                        ("TypedArray buffer was detached or resized out of bounds during slice"
                            .to_string())
                        .into(),
                    )));
                }
                let base = k as usize;
                let cur_len = source.length(&interp.gc_heap);
                let copy_count = count.min(cur_len.saturating_sub(base));
                let target_kind = interp
                    .escape_scoped(result_handle)
                    .as_typed_array(&interp.gc_heap)
                    .ok_or(VmError::InvalidOperand)
                    .map_err(CommittedValueError::Fatal)?
                    .kind();
                let source_kind = interp
                    .escape_scoped(source_handle)
                    .as_typed_array(&interp.gc_heap)
                    .ok_or(VmError::InvalidOperand)
                    .map_err(CommittedValueError::Fatal)?
                    .kind();
                if source_kind == target_kind {
                    // §23.2.3.27 step 15.e — a same-type transfer copies
                    // BYTES. Going through Get/Set would round every
                    // element through a JS Number, which canonicalises a
                    // non-canonical NaN and loses its bit pattern.
                    let source = interp
                        .escape_scoped(source_handle)
                        .as_typed_array(&interp.gc_heap)
                        .ok_or(VmError::InvalidOperand)
                        .map_err(CommittedValueError::Fatal)?;
                    let target = interp
                        .escape_scoped(result_handle)
                        .as_typed_array(&interp.gc_heap)
                        .ok_or(VmError::InvalidOperand)
                        .map_err(CommittedValueError::Fatal)?;
                    let bpe = source_kind.bytes_per_element();
                    let src_start = source.byte_offset(&interp.gc_heap) + base * bpe;
                    let dst_start = target.byte_offset(&interp.gc_heap);
                    let src_buffer = source.buffer(&interp.gc_heap);
                    let dst_buffer = target.buffer(&interp.gc_heap);
                    // A species constructor can hand back a view over a
                    // shrunk (or the very same) buffer, so the span is
                    // clamped to what both sides still hold.
                    let src_avail = src_buffer
                        .with_bytes(&interp.gc_heap, |b| b.len())
                        .saturating_sub(src_start);
                    let dst_avail = dst_buffer
                        .with_bytes(&interp.gc_heap, |b| b.len())
                        .saturating_sub(dst_start);
                    let span = (copy_count * bpe).min(src_avail).min(dst_avail);
                    if span > 0 {
                        if src_buffer == dst_buffer {
                            // Source and target share storage: copy byte by
                            // byte in ascending index order, exactly as the
                            // spec's GetValueFromBuffer / SetValueInBuffer
                            // loop does, so an overlap propagates.
                            dst_buffer.with_bytes_mut(&mut interp.gc_heap, |d| {
                                for i in 0..span {
                                    d[dst_start + i] = d[src_start + i];
                                }
                            });
                        } else {
                            let bytes: Vec<u8> = src_buffer.with_bytes(&interp.gc_heap, |b| {
                                b[src_start..src_start + span].to_vec()
                            });
                            dst_buffer.with_bytes_mut(&mut interp.gc_heap, |d| {
                                d[dst_start..dst_start + span].copy_from_slice(&bytes);
                            });
                        }
                    }
                    return Ok(interp.escape_scoped(result_handle));
                }
                let element_handle = interp.scoped_value(scope, Value::undefined());
                for n in 0..copy_count {
                    let source = interp
                        .escape_scoped(source_handle)
                        .as_typed_array(&interp.gc_heap)
                        .ok_or(VmError::InvalidOperand)
                        .map_err(CommittedValueError::Fatal)?;
                    let value = source
                        .get(&mut interp.gc_heap, base + n)
                        .map_err(crate::oom_to_vm)
                        .map_err(CommittedValueError::JavaScript)?;
                    interp.set_scoped(element_handle, value);
                    let value = interp.escape_scoped(element_handle);
                    let coerced = crate::binary::dispatch::coerce_element_for_store(
                        &mut interp.gc_heap,
                        target_kind,
                        &value,
                    )
                    .map_err(CommittedValueError::JavaScript)?;
                    interp.set_scoped(element_handle, coerced);
                    let target = interp
                        .escape_scoped(result_handle)
                        .as_typed_array(&interp.gc_heap)
                        .ok_or(VmError::InvalidOperand)
                        .map_err(CommittedValueError::Fatal)?;
                    let coerced = interp.escape_scoped(element_handle);
                    target.set(&mut interp.gc_heap, n, &coerced);
                }
            }
            Ok(interp.escape_scoped(result_handle))
        })
    }
}
