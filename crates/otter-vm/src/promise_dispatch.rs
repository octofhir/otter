//! `Promise` constructor + statics + prototype dispatch.
//!
//! Connects source-admitted capability construction, settlement and jobs:
//!
//! - Native constructor, static and prototype entries installed by bootstrap.
//! - The value-level state machine implemented by
//!   [`crate::JsPromiseHandle`].
//! - The microtask queue: settlement reactions land on the queue as plain
//!   [`crate::Microtask`]s.
//!
//! # Contents
//! - Static Promise operations and reaction methods.
//! - Iterable combinators share one iterator driver and publish their filled
//!   array only after both iteration and all element callbacks finish.
//! - [`Interpreter::new_promise_capability`] — root-aware `NewPromiseCapability`
//!   (§27.2.1.5).
//!
//! # Invariants
//! - Out-of-turn rooted allocations retain the interpreter's lazy provider,
//!   so pending compiler roots published while a pause waits are discovered
//!   after heap readers leave rather than in an earlier slot snapshot.
//! - Native `resolve` / `reject` closures retain the promise and their
//!   shared AlreadyResolved cell in collector-traced captures. They read
//!   the current promise after every collecting allocation and settle
//!   at most once per spec §27.2.1.4 / §27.2.1.7.
//! - A reaction records its admitted source Option and callable-owned
//!   realm before queue publication. Native-only work keeps source None;
//!   bytecode callbacks resolve their exact defining function owner.
//! - Settlement enqueues all pending reactions onto
//!   `Interpreter::microtasks` so the surrounding drain picks
//!   them up on the next generation.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-promise-objects>
//! - [Event loop](../../../docs/book/src/engine/event-loop.md)

#![forbid(unsafe_code)]

use crate::ValueWindow;
use crate::activation_stack::ActivationStack;
use crate::error_classes::ErrorKind;
use crate::execution_context::ExecutionContext;
use crate::native_function::{NativeError, local_native_value_with_length};
use crate::promise::{JsPromiseHandle, PromiseCapability, PromiseSettleJobs, PromiseState};
use crate::runtime_activation::CommittedValueError;
use crate::{Interpreter, Local, NativeCtx, Value};
use smallvec::{SmallVec, smallvec};
use std::cell::Cell;
use std::sync::Arc;

/// Pending elements plus one sentinel while iteration can add slots.
/// Only the native function capture list holds moving values.
struct PromiseSlots {
    remaining: Cell<usize>,
}

#[derive(Clone, Copy)]
pub(crate) struct CapabilityHandles<'scope> {
    promise: Local<'scope>,
    resolve: Local<'scope>,
    reject: Local<'scope>,
}

impl<'scope> CapabilityHandles<'scope> {
    pub(crate) fn park(
        interp: &mut Interpreter,
        scope: &'scope crate::handles::HandleScope,
        capability: &PromiseCapability,
    ) -> Self {
        Self {
            promise: interp.scoped_value(scope, capability.promise),
            resolve: interp.scoped_value(scope, capability.resolve),
            reject: interp.scoped_value(scope, capability.reject),
        }
    }

    pub(crate) fn current(self, interp: &Interpreter) -> PromiseCapability {
        PromiseCapability {
            promise: interp.escape_scoped(self.promise),
            resolve: interp.escape_scoped(self.resolve),
            reject: interp.escape_scoped(self.reject),
        }
    }
}

/// The GetCapabilitiesExecutor's shared state is an ordinary JS object
/// carried in the executor's capture list, so the native body's own
/// capture tracing covers it — no side trace hook, nothing for the GC
/// to reach outside the heap. §27.2.1.5.1 stores `[[Resolve]]` /
/// `[[Reject]]` as internal slots; two data properties on a plain
/// object express the same thing.
mod capability_executor_state {
    use super::{NativeCtx, NativeError, Value};
    use crate::ValueWindow;

    pub(super) const RESOLVE: &str = "resolve";
    pub(super) const REJECT: &str = "reject";

    /// §27.2.1.5.1 GetCapabilitiesExecutor step 2-5, against the state
    /// object in `captures[0]`.
    pub(super) fn call(
        ctx: &mut NativeCtx<'_>,
        args: ValueWindow<'_>,
        captures: ValueWindow<'_>,
    ) -> Result<Value, NativeError> {
        let state = captures
            .at(0)
            .as_object()
            .expect("capability executor state is an object");
        let heap = ctx.heap_mut();
        if crate::object::get(state, heap, RESOLVE).is_some() {
            return Err(NativeError::TypeError {
                name: "Promise",
                reason: "promise capability executor already has a resolve function".to_string(),
            });
        }
        if crate::object::get(state, heap, REJECT).is_some() {
            return Err(NativeError::TypeError {
                name: "Promise",
                reason: "promise capability executor already has a reject function".to_string(),
            });
        }
        let resolve = args.argument(0);
        let reject = args.argument(1);
        // Each store can grow the state's storage and move young values, so
        // the state and both functions ride scope handles across them.
        ctx.scope(|mut scope| {
            let state = scope.value(Value::object(state));
            let resolve = scope.value(resolve);
            let reject = scope.value(reject);
            if !scope.is_undefined(resolve) {
                scope.set(state, RESOLVE, resolve)?;
            }
            if !scope.is_undefined(reject) {
                scope.set(state, REJECT, reject)?;
            }
            Ok(Value::undefined())
        })
    }
}

impl PromiseSlots {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            remaining: Cell::new(1),
        })
    }

    /// One more pending element function.
    fn add_pending(&self) {
        self.remaining.set(self.remaining.get().saturating_add(1));
    }

    /// One element (or the iteration itself) settled; `true` when it
    /// was the last.
    fn settle_one(&self) -> bool {
        let count = self.remaining.get().saturating_sub(1);
        self.remaining.set(count);
        count == 0
    }
}

/// The array a combinator capture slot holds.
fn capture_array(value: Value) -> crate::array::JsArray {
    value
        .as_array()
        .expect("combinator capture always holds an array")
}

/// Append a hole slot to the values array and count it pending.
fn reserve_slot_scoped(
    slots: &PromiseSlots,
    interp: &mut Interpreter,
    values: Local<'_>,
) -> Result<usize, NativeError> {
    let len = crate::array::push(
        capture_array(interp.escape_scoped(values)),
        interp.gc_heap_mut(),
        Value::hole(),
    )
    .map_err(NativeError::from)?;
    slots.add_pending();
    Ok(len - 1)
}

/// Append `key` to the keys array and a hole to the values array.
fn reserve_keyed_slot_scoped(
    slots: &PromiseSlots,
    interp: &mut Interpreter,
    values: Local<'_>,
    keys: Local<'_>,
    key: Local<'_>,
) -> Result<usize, NativeError> {
    let key = interp.escape_scoped(key);
    crate::array::push(
        capture_array(interp.escape_scoped(keys)),
        interp.gc_heap_mut(),
        key,
    )
    .map_err(NativeError::from)?;
    reserve_slot_scoped(slots, interp, values)
}

/// Fill one hole slot; `true` when it was the last pending element.
fn fill_slot(
    slots: &PromiseSlots,
    heap: &mut otter_gc::GcHeap,
    values: crate::array::JsArray,
    index: usize,
    value: Value,
) -> bool {
    crate::array::fill_dense_hole(values, heap, index, value) && slots.settle_one()
}

impl Interpreter {
    /// Detached input packets must participate in collection until publication.
    /// Neither a pending nor a fulfilled promise captures a source context.
    pub(crate) fn pending_promise_on_stack(
        &mut self,
        stack: &ActivationStack,
    ) -> Result<JsPromiseHandle, otter_gc::OutOfMemory> {
        self.with_allocation_roots(stack, |vm| JsPromiseHandle::pending(vm.gc_heap_mut()))
    }

    pub(crate) fn fulfilled_promise_on_stack(
        &mut self,
        stack: &ActivationStack,
        value: Value,
    ) -> Result<JsPromiseHandle, otter_gc::OutOfMemory> {
        self.with_allocation_roots(stack, |vm| {
            JsPromiseHandle::fulfilled(vm.gc_heap_mut(), value)
        })
    }

    pub(crate) fn rejected_promise_on_stack(
        &mut self,
        stack: &ActivationStack,
        context: Option<&ExecutionContext>,
        reason: Value,
    ) -> Result<JsPromiseHandle, otter_gc::OutOfMemory> {
        self.with_allocation_roots(stack, |vm| vm.new_rejected_promise(context, reason))
    }

    pub(crate) fn new_rejected_promise(
        &mut self,
        context: Option<&ExecutionContext>,
        reason: Value,
    ) -> Result<JsPromiseHandle, otter_gc::OutOfMemory> {
        let promise = JsPromiseHandle::rejected(self.gc_heap_mut(), reason)?;
        self.note_born_rejection(promise, context);
        Ok(promise)
    }

    /// §27.2.1.5. Only the resolving closure retains its source. The active turn owns all incoming roots.
    pub(crate) fn new_promise_capability(
        &mut self,
        context: Option<ExecutionContext>,
    ) -> Result<PromiseCapability, otter_gc::OutOfMemory> {
        self.with_handle_scope(|vm, scope| {
            let promise = JsPromiseHandle::pending(vm.gc_heap_mut())?;
            let promise = vm.scoped_value(scope, Value::promise(promise));
            let (resolve, reject) = resolving_functions(vm, scope, promise, context)?;
            Ok(CapabilityHandles {
                promise,
                resolve,
                reject,
            }
            .current(vm))
        })
    }

    /// `Get(promise, "constructor")` — an ordinary read, so a user-defined
    /// accessor runs where the spec says it does.
    fn promise_resolve_constructor_of(
        &mut self,
        stack: &mut crate::activation_stack::ActivationStack,
        context: Option<&ExecutionContext>,
        value: Value,
    ) -> Result<Value, CommittedValueError> {
        self.get_value(
            stack,
            context,
            value,
            &crate::VmPropertyKey::String("constructor"),
        )
    }

    /// §27.2.4.7 `PromiseResolve(%Promise%, value)` — the promise a value
    /// stands for.
    ///
    /// A pristine native promise is its own answer without a `constructor`
    /// read; any other promise is returned when its `constructor` is
    /// `%Promise%`. Everything else gets a fresh promise resolved by the
    /// promise resolve operation, so a thenable is adopted exactly once.
    ///
    /// # Errors
    /// Propagates whatever the value's `constructor` read threw.
    pub(crate) fn promise_resolve_value(
        &mut self,
        stack: &mut crate::activation_stack::ActivationStack,
        context: Option<&ExecutionContext>,
        value: Value,
    ) -> Result<Value, CommittedValueError> {
        if self.pristine_promise(value).is_some() {
            return Ok(value);
        }
        self.with_handle_scope(|interp, scope| {
            let value = interp.scoped_value(scope, value);
            if interp.escape_scoped(value).is_promise() {
                let constructor = interp.promise_resolve_constructor_of(
                    stack,
                    context,
                    interp.escape_scoped(value),
                )?;
                if interp.is_intrinsic_promise(&constructor) {
                    return Ok(interp.escape_scoped(value));
                }
            }
            let promise = interp
                .pending_promise_on_stack(stack)
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
            let promise = interp.scoped_value(scope, Value::promise(promise));
            let handle = interp
                .escape_scoped(promise)
                .as_promise()
                .expect("fresh promise remains rooted");
            resolve_promise(interp, stack, handle, interp.escape_scoped(value), context)
                .map_err(CommittedValueError::completed_call)?;
            Ok(interp.escape_scoped(promise))
        })
    }
}

/// Allocate a pending promise against the active heap.
pub fn pending_runtime_rooted(
    interp: &mut Interpreter,
) -> Result<JsPromiseHandle, otter_gc::OutOfMemory> {
    JsPromiseHandle::pending(interp.gc_heap_mut())
}

fn promise_element_function<F>(
    interp: &mut Interpreter,
    name: &'static str,
    length: u8,
    captures: smallvec::SmallVec<[Value; 4]>,
    call: F,
) -> Result<Value, otter_gc::OutOfMemory>
where
    F: for<'rt> Fn(
            &mut NativeCtx<'rt>,
            ValueWindow<'_>,
            ValueWindow<'_>,
        ) -> Result<Value, NativeError>
        + 'static,
{
    let mut no_extra_roots = |_visitor: &mut otter_gc::BodyTracer<'_>| {};
    let value = local_native_value_with_length(
        interp.gc_heap_mut(),
        name,
        length,
        captures,
        &mut no_extra_roots,
        call,
    )?;
    Ok(interp.stamp_native_creation_realm(value))
}

/// The installed native entry already identifies the operation. Only
/// resolve, reject and withResolvers specialize the built-in constructor.
fn with_constructor(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    operation: impl FnOnce(
        &mut Interpreter,
        &mut ActivationStack,
        Option<ExecutionContext>,
        Value,
        ValueWindow<'_>,
    ) -> Result<Value, NativeError>,
) -> Result<Value, NativeError> {
    let constructor = ctx.this_value().get();
    let context = ctx.context_ref().cloned();
    ctx.with_turn_parts(|vm, stack| operation(vm, stack, context, constructor, args))
}

pub(crate) fn promise_static_resolve(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    with_constructor(ctx, args, |vm, stack, context, ctor, args| {
        if is_builtin_promise_constructor(vm, &ctor) {
            static_resolve(vm, stack, context, args)
        } else {
            static_resolve_generic(vm, stack, context, ctor, args)
        }
    })
}

pub(crate) fn promise_static_reject(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    with_constructor(ctx, args, |vm, stack, context, ctor, args| {
        if is_builtin_promise_constructor(vm, &ctor) {
            static_reject(vm, context, args).map(Value::promise)
        } else {
            static_reject_generic(vm, stack, context, ctor, args)
        }
    })
}

pub(crate) fn promise_static_with_resolvers(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    with_constructor(ctx, args, |vm, stack, context, ctor, _| {
        if is_builtin_promise_constructor(vm, &ctor) {
            static_with_resolvers(vm, context)
        } else {
            static_with_resolvers_generic(vm, stack, context, ctor)
        }
    })
}

pub(crate) fn promise_static_all(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    combine(ctx, args, Combinator::All)
}

pub(crate) fn promise_static_race(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    combine(ctx, args, Combinator::Race)
}

pub(crate) fn promise_static_all_settled(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    combine(ctx, args, Combinator::AllSettled)
}

pub(crate) fn promise_static_any(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    combine(ctx, args, Combinator::Any)
}

pub(crate) fn promise_static_try(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    with_constructor(ctx, args, static_try_generic)
}

pub(crate) fn promise_static_all_keyed(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    with_constructor(ctx, args, |vm, stack, context, ctor, args| {
        static_all_keyed_generic(vm, stack, context, ctor, args, KeyedVariant::All)
    })
}

pub(crate) fn promise_static_all_settled_keyed(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    with_constructor(ctx, args, |vm, stack, context, ctor, args| {
        static_all_keyed_generic(vm, stack, context, ctor, args, KeyedVariant::AllSettled)
    })
}

/// §27.2.5.1 / §27.2.5.3 helper — `Invoke(receiver, "then", « on_fulfilled,
/// on_rejected »)`. Reads `.then` via ordinary property semantics
/// (firing accessor `[[Get]]` if present) and calls it with the
/// supplied receiver. Used by `Promise.prototype.catch` and
/// `Promise.prototype.finally` so user-supplied `.then` overrides
/// (including monkey-patches on plain thenables) are observable.
/// `Invoke(receiver, "then", args)` passing exactly the given arguments —
/// the §27.2.5.3.1/.2 finally closures pass only their thunk, `catch`
/// passes « undefined, onRejected », and a patched `then` can observe
/// `arguments.length`.
pub fn invoke_then(
    ctx: &mut NativeCtx<'_>,
    receiver: Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    const NAME: &str = "Promise.prototype";
    let exec = ctx.execution_context().cloned();
    ctx.scope(|mut scope| {
        let receiver = scope.value(receiver);
        let args: SmallVec<[_; 2]> = args.iter().map(|arg| scope.value(arg)).collect();
        let receiver_raw = scope.raw(receiver);
        let args_raw: SmallVec<[Value; 2]> = args.iter().map(|arg| scope.raw(*arg)).collect();
        let result = scope.with_turn_parts(|interp, stack| {
            interp.with_handle_scope(|interp, scope| {
                let receiver = interp.scoped_value(scope, receiver_raw);
                let args: SmallVec<[_; 2]> = args_raw
                    .iter()
                    .map(|arg| interp.scoped_value(scope, *arg))
                    .collect();
                let receiver_raw = interp.escape_scoped(receiver);
                let then = get_callable_property(
                    interp,
                    stack,
                    exec.as_ref(),
                    receiver_raw,
                    "then",
                    NAME,
                )?;
                let then = interp.scoped_value(scope, then);
                let then = interp.escape_scoped(then);
                let receiver = interp.escape_scoped(receiver);
                let args: SmallVec<[Value; 8]> =
                    args.iter().map(|arg| interp.escape_scoped(*arg)).collect();
                interp
                    .run_callable_sync_rooted(stack, exec.as_ref(), &then, receiver, args)
                    .map_err(|err| crate::native_function::vm_to_native_error(interp, err, NAME))
            })
        })?;
        let result = scope.value(result);
        Ok(scope.finish(result))
    })
}

fn invoke_then_interp(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    exec: Option<&ExecutionContext>,
    receiver: Value,
    on_fulfilled: Value,
    on_rejected: Value,
) -> Result<Value, NativeError> {
    const NAME: &str = "Promise.prototype";
    interp.with_handle_scope(|interp, scope| {
        let receiver = interp.scoped_value(scope, receiver);
        let on_fulfilled = interp.scoped_value(scope, on_fulfilled);
        let on_rejected = interp.scoped_value(scope, on_rejected);
        let receiver_raw = interp.escape_scoped(receiver);
        let then = get_callable_property(interp, stack, exec, receiver_raw, "then", NAME)?;
        let then = interp.scoped_value(scope, then);
        let then = interp.escape_scoped(then);
        let receiver = interp.escape_scoped(receiver);
        let on_fulfilled = interp.escape_scoped(on_fulfilled);
        let on_rejected = interp.escape_scoped(on_rejected);
        interp
            .run_callable_sync_rooted(
                stack,
                exec,
                &then,
                receiver,
                smallvec![on_fulfilled, on_rejected],
            )
            .map_err(|err| crate::native_function::vm_to_native_error(interp, err, NAME))
    })
}

/// §27.2.5.3 `Promise.prototype.finally(onFinally)`.
///
/// 1. Let promise be the this value.
/// 2. If Type(promise) is not Object, throw TypeError.
/// 3. Let C = SpeciesConstructor(promise, %Promise%).
/// 4. If IsCallable(onFinally) is false, thenFinally = catchFinally = onFinally.
///    Else build the spec'd thenFinally / catchFinally closures.
/// 5. Return ? Invoke(promise, "then", « thenFinally, catchFinally »).
///
/// The catchFinally closure has to *throw* the original rejection
/// reason verbatim (per spec a `thrower` function). It does so by
/// stashing the value on [`Interpreter::set_pending_uncaught_throw`]
/// and returning `NativeError::Thrown`; the surrounding microtask
/// drain consumes that slot to settle the downstream promise with
/// identity preserved.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-promise.prototype.finally>
///
/// Public entry point for `Promise.prototype.finally` invoked via
/// ordinary native dispatch (`Promise.prototype.finally.call(obj,
/// ...)`). Threads through to [`method_finally_value`] so any
/// receiver, not just a `Value::Promise`, can be processed.
pub fn method_finally_invoke(
    ctx: &mut NativeCtx<'_>,
    receiver: Value,
    on_finally: Value,
) -> Result<Value, NativeError> {
    let context = ctx.execution_context().cloned();
    ctx.scope(|mut scope| {
        let receiver = scope.value(receiver);
        let on_finally = scope.value(on_finally);
        let receiver_raw = scope.raw(receiver);
        let on_finally_raw = scope.raw(on_finally);
        let result = scope.with_turn_parts(|interp, stack| {
            method_finally_value(interp, stack, context, receiver_raw, on_finally_raw)
        })?;
        let result = scope.value(result);
        Ok(scope.finish(result))
    })
}

fn method_finally_value(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<ExecutionContext>,
    receiver: Value,
    on_finally: Value,
) -> Result<Value, NativeError> {
    const NAME: &str = "Promise.prototype.finally";
    if !receiver.is_object_type() {
        return Err(NativeError::TypeError {
            name: NAME,
            reason: "`this` is not an Object".to_string(),
        });
    }
    let exec = context.clone();
    let default_ctor = builtin_promise_constructor(interp)?;
    interp.with_handle_scope(|interp, scope| {
        let receiver = interp.scoped_value(scope, receiver);
        let on_finally = interp.scoped_value(scope, on_finally);
        let default_ctor = interp.scoped_value(scope, default_ctor);
        if !crate::is_callable_value(&interp.escape_scoped(on_finally)) {
            let receiver = interp.escape_scoped(receiver);
            let on_finally = interp.escape_scoped(on_finally);
            return invoke_then_interp(
                interp,
                stack,
                exec.as_ref(),
                receiver,
                on_finally,
                on_finally,
            );
        }
        let receiver_raw = interp.escape_scoped(receiver);
        let default_ctor_raw = interp.escape_scoped(default_ctor);
        let constructor = species_constructor_runtime(
            interp,
            stack,
            exec.as_ref(),
            &receiver_raw,
            &default_ctor_raw,
            NAME,
        )?;
        let constructor = interp.scoped_value(scope, constructor);
        let then_finally = make_then_finally(
            interp,
            exec.as_ref(),
            interp.escape_scoped(constructor),
            interp.escape_scoped(on_finally),
        )?;
        let then_finally = interp.scoped_value(scope, then_finally);
        let catch_finally = make_catch_finally(
            interp,
            exec.as_ref(),
            interp.escape_scoped(constructor),
            interp.escape_scoped(on_finally),
        )?;
        let catch_finally = interp.scoped_value(scope, catch_finally);
        invoke_then_interp(
            interp,
            stack,
            exec.as_ref(),
            interp.escape_scoped(receiver),
            interp.escape_scoped(then_finally),
            interp.escape_scoped(catch_finally),
        )
    })
}

fn make_then_finally(
    interp: &mut Interpreter,
    exec: Option<&ExecutionContext>,
    constructor: Value,
    on_finally: Value,
) -> Result<Value, NativeError> {
    let captures: SmallVec<[Value; 4]> = smallvec![constructor, on_finally];
    let exec_for_call = exec.cloned();
    Ok(promise_element_function(
        interp,
        "",
        1,
        captures,
        move |ctx, args, captures| {
            ctx.scope(|mut scope| {
                let c = scope.value(captures.at(0));
                let on_finally = scope.value(captures.at(1));
                let value = scope.argument(args, 0);
                let undefined = scope.undefined();
                let result = scope.call(on_finally, undefined, &[])?;
                let c_raw = scope.raw(c);
                let resolve_fn = scope.with_turn_parts(|interp, stack| {
                    get_promise_resolve(interp, stack, exec_for_call.as_ref(), &c_raw)
                })?;
                let resolve_fn = scope.value(resolve_fn);
                let resolved = scope.call(resolve_fn, c, &[result])?;
                let value_raw = scope.raw(value);
                let value_thunk = make_value_thunk(scope.context(), value_raw)?;
                let value_thunk = scope.value(value_thunk);
                let resolved_raw = scope.raw(resolved);
                let value_thunk_raw = scope.raw(value_thunk);
                let result = invoke_then(
                    scope.context(),
                    resolved_raw,
                    ValueWindow::from(&[value_thunk_raw]),
                )?;
                let result = scope.value(result);
                Ok(scope.finish(result))
            })
        },
    )?)
}

fn make_catch_finally(
    interp: &mut Interpreter,
    exec: Option<&ExecutionContext>,
    constructor: Value,
    on_finally: Value,
) -> Result<Value, NativeError> {
    let captures: SmallVec<[Value; 4]> = smallvec![constructor, on_finally];
    let exec_for_call = exec.cloned();
    Ok(promise_element_function(
        interp,
        "",
        1,
        captures,
        move |ctx, args, captures| {
            ctx.scope(|mut scope| {
                let c = scope.value(captures.at(0));
                let on_finally = scope.value(captures.at(1));
                let reason = scope.argument(args, 0);
                let undefined = scope.undefined();
                let result = scope.call(on_finally, undefined, &[])?;
                let c_raw = scope.raw(c);
                let resolve_fn = scope.with_turn_parts(|interp, stack| {
                    get_promise_resolve(interp, stack, exec_for_call.as_ref(), &c_raw)
                })?;
                let resolve_fn = scope.value(resolve_fn);
                let resolved = scope.call(resolve_fn, c, &[result])?;
                let reason_raw = scope.raw(reason);
                let thrower = make_thrower(scope.context(), reason_raw)?;
                let thrower = scope.value(thrower);
                let resolved_raw = scope.raw(resolved);
                let thrower_raw = scope.raw(thrower);
                let result = invoke_then(
                    scope.context(),
                    resolved_raw,
                    ValueWindow::from(&[thrower_raw]),
                )?;
                let result = scope.value(result);
                Ok(scope.finish(result))
            })
        },
    )?)
}

fn make_value_thunk(ctx: &mut NativeCtx<'_>, value: Value) -> Result<Value, NativeError> {
    let captures: SmallVec<[Value; 4]> = smallvec![value];
    let value = crate::native_function::native_value_with_static_captures_and_roots(
        ctx.interp_mut().gc_heap_mut(),
        "",
        0,
        captures,
        &mut |_| {},
        move |_ctx, _args, captures| Ok(captures.at(0)),
    )?;
    Ok(ctx.interp_mut().stamp_native_creation_realm(value))
}

fn make_thrower(ctx: &mut NativeCtx<'_>, reason: Value) -> Result<Value, NativeError> {
    let captures: SmallVec<[Value; 4]> = smallvec![reason];
    let value = crate::native_function::native_value_with_static_captures_and_roots(
        ctx.interp_mut().gc_heap_mut(),
        "",
        0,
        captures,
        &mut |_| {},
        move |ctx, _args, captures| {
            let reason = captures.at(0);
            // Stash the original Value so the microtask drain can
            // settle the chained promise with identity preserved.
            // NativeError::Thrown alone would render the reason as
            // a string and lose object/Symbol identity.
            ctx.interp_mut().set_pending_uncaught_throw(reason);
            Err(NativeError::Thrown {
                name: "Promise.prototype.finally",
                message: String::new(),
            })
        },
    )?;
    Ok(ctx.interp_mut().stamp_native_creation_realm(value))
}

// -- statics --------------------------------------------------------

fn is_builtin_promise_constructor(interp: &Interpreter, constructor: &Value) -> bool {
    interp.is_intrinsic_promise(constructor)
}

fn builtin_promise_constructor(interp: &Interpreter) -> Result<Value, NativeError> {
    interp
        .intrinsic_promise()
        .ok_or_else(|| NativeError::TypeError {
            name: "Promise",
            reason: "Promise constructor is not installed".to_string(),
        })
}

/// §27.2.1.5 `NewPromiseCapability(C)` for non-intrinsic
/// constructors.
///
/// The built-in `%Promise%` fast path still uses [`Interpreter::new_promise_capability`]
/// directly. This path preserves the observable constructor/executor
/// protocol for `Promise.<static>.call(C, ...)`: validate
/// `IsConstructor(C)`, construct with a single executor argument,
/// reject duplicate executor calls with non-`undefined` resolve /
/// reject values, and require callable captured functions.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-newpromisecapability>
fn new_generic_promise_capability(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<&ExecutionContext>,
    constructor: Value,
) -> Result<PromiseCapability, NativeError> {
    let exec = context.ok_or(NativeError::InvalidOperand)?;
    if !crate::is_constructor_runtime(&constructor, exec, interp.gc_heap()) {
        return Err(NativeError::TypeError {
            name: "Promise",
            reason: "this value is not a constructor".to_string(),
        });
    }
    interp.with_handle_scope(|interp, scope| {
        let constructor_handle = interp.scoped_value(scope, constructor);
        // The executor's shared state is a plain object in its capture
        // list; the native body traces it, so no side hook is needed.
        let state_obj = {
            let mut no_roots = |_visitor: &mut otter_gc::BodyTracer<'_>| {};
            crate::object::alloc_dictionary_object_with_roots(interp.gc_heap_mut(), &mut no_roots)?
        };
        let state_handle = interp.scoped_value(scope, Value::object(state_obj));
        let state_raw = interp.escape_scoped(state_handle);
        let mut no_extra_roots = |_visitor: &mut otter_gc::BodyTracer<'_>| {};
        // §27.2.1.5.1 — the GetCapabilitiesExecutor has length 2. The
        // state value rides the capture list, which the allocation
        // itself roots.
        let executor = crate::native_function::local_native_value_with_length(
            interp.gc_heap_mut(),
            "",
            2,
            smallvec![state_raw],
            &mut no_extra_roots,
            capability_executor_state::call,
        )?;
        let executor = interp.stamp_native_creation_realm(executor);
        let executor = interp.scoped_value(scope, executor);
        let constructor_raw = interp.escape_scoped(constructor_handle);
        let executor_raw = interp.escape_scoped(executor);
        let promise = interp
            .run_construct_sync_rooted(
                stack,
                exec,
                &constructor_raw,
                constructor_raw,
                smallvec![executor_raw],
                0,
            )
            .map_err(|err| crate::native_function::vm_to_native_error(interp, err, "Promise"))?;
        let promise = interp.scoped_value(scope, promise);
        let state = interp
            .escape_scoped(state_handle)
            .as_object()
            .expect("capability executor state is an object");
        let resolve =
            crate::object::get(state, interp.gc_heap(), capability_executor_state::RESOLVE)
                .unwrap_or(Value::undefined());
        let reject = crate::object::get(state, interp.gc_heap(), capability_executor_state::REJECT)
            .unwrap_or(Value::undefined());
        if !crate::is_callable_value(&resolve) {
            return Err(NativeError::TypeError {
                name: "Promise",
                reason: "promise capability resolve is not callable".to_string(),
            });
        }
        if !crate::is_callable_value(&reject) {
            return Err(NativeError::TypeError {
                name: "Promise",
                reason: "promise capability reject is not callable".to_string(),
            });
        }
        Ok(PromiseCapability {
            promise: interp.escape_scoped(promise),
            resolve,
            reject,
        })
    })
}

fn invoke_settler(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<&ExecutionContext>,
    function: Value,
    value: Value,
) -> Result<(), NativeError> {
    interp
        .run_callable_sync_rooted(
            stack,
            context,
            &function,
            Value::undefined(),
            smallvec![value],
        )
        .map(|_| ())
        .map_err(|err| crate::native_function::vm_to_native_error(interp, err, "Promise"))
}

/// Materialize a native abrupt completion with the current rooted turn.
/// Existing thrown values are consumed by the one VM throwable owner.
fn native_error_rejection_value(
    interp: &mut Interpreter,
    stack: &ActivationStack,
    err: NativeError,
) -> Result<Value, NativeError> {
    crate::error_ops::native_error_to_throwable_with_stack(interp, stack, None, err)
        .map_err(|error| crate::native_function::vm_to_native_error(interp, error, "Promise"))
}

fn reject_capability_error(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: &ExecutionContext,
    handles: CapabilityHandles<'_>,
    err: NativeError,
) -> Result<Value, NativeError> {
    if err.is_fatal() {
        return Err(err);
    }
    let reason = native_error_rejection_value(interp, stack, err)?;
    invoke_settler(
        interp,
        stack,
        Some(context),
        interp.escape_scoped(handles.reject),
        reason,
    )?;
    Ok(interp.escape_scoped(handles.promise))
}

/// Read an own/inherited property by string key without callability check.
///
/// Invokes any accessor `[[Get]]` exactly once per §10.1.8.1.
fn get_property_runtime(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<&ExecutionContext>,
    receiver: Value,
    key: &'static str,
    name: &'static str,
) -> Result<Value, NativeError> {
    keyed_get(
        interp,
        stack,
        context,
        receiver,
        &crate::VmPropertyKey::String(key),
        name,
    )
}

/// Read an own/inherited property by symbol key without callability check.
fn get_symbol_property_runtime(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<&ExecutionContext>,
    receiver: Value,
    sym: crate::symbol::JsSymbol,
    name: &'static str,
) -> Result<Value, NativeError> {
    keyed_get(
        interp,
        stack,
        context,
        receiver,
        &crate::VmPropertyKey::Symbol(sym),
        name,
    )
}

/// §7.3.21 `SpeciesConstructor(O, defaultConstructor)` — picks the
/// constructor to use when an algorithm needs a fresh instance derived
/// from `O`. Returns `defaultConstructor` when `O.constructor` is
/// `undefined`, throws `TypeError` if `constructor` is a non-object,
/// returns `defaultConstructor` when `C[@@species]` is `null`/`undefined`, and otherwise
/// returns `C[@@species]` after validating it is a constructor.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-speciesconstructor>
fn species_constructor_runtime(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<&ExecutionContext>,
    obj: &Value,
    default_ctor: &Value,
    name: &'static str,
) -> Result<Value, NativeError> {
    interp.with_handle_scope(|interp, scope| {
        let obj = interp.scoped_value(scope, *obj);
        let default_ctor = interp.scoped_value(scope, *default_ctor);
        let obj_raw = interp.escape_scoped(obj);
        let c = get_property_runtime(interp, stack, context, obj_raw, "constructor", name)?;
        let c = interp.scoped_value(scope, c);
        let c_raw = interp.escape_scoped(c);
        if c_raw.is_undefined() {
            return Ok(interp.escape_scoped(default_ctor));
        }
        if !c_raw.is_object_type() {
            return Err(NativeError::TypeError {
                name,
                reason: "constructor is not an Object".to_string(),
            });
        }
        let species_sym = interp
            .well_known_symbols()
            .get(crate::symbol::WellKnown::Species);
        let s = get_symbol_property_runtime(interp, stack, context, c_raw, species_sym, name)?;
        let s = interp.scoped_value(scope, s);
        let s_raw = interp.escape_scoped(s);
        if s_raw.is_undefined() || s_raw.is_null() {
            return Ok(interp.escape_scoped(default_ctor));
        }
        if is_builtin_promise_constructor(interp, &s_raw) {
            return Ok(s_raw);
        }
        let source = interp
            .callable_context(context, s_raw)
            .map_err(|error| crate::native_function::vm_to_native_error(interp, error, name))?;
        let source = source.ok_or(NativeError::InvalidOperand)?;
        if crate::is_constructor_runtime(&s_raw, &source, interp.gc_heap()) {
            return Ok(s_raw);
        }
        Err(NativeError::TypeError {
            name,
            reason: "Symbol.species is not a constructor".to_string(),
        })
    })
}

fn get_callable_property(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<&ExecutionContext>,
    receiver: Value,
    key: &'static str,
    name: &'static str,
) -> Result<Value, NativeError> {
    let value = get_property_runtime(interp, stack, context, receiver, key, name)?;
    if !interp.is_callable_runtime(&value) {
        return Err(NativeError::TypeError {
            name,
            reason: format!("{key} is not callable"),
        });
    }
    Ok(value)
}

fn get_promise_resolve(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<&ExecutionContext>,
    constructor: &Value,
) -> Result<Value, NativeError> {
    get_callable_property(
        interp,
        stack,
        context,
        *constructor,
        "resolve",
        "Promise.resolve",
    )
}

fn call_promise_resolve(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<&ExecutionContext>,
    resolve_fn: &Value,
    constructor: &Value,
    value: Value,
) -> Result<Value, NativeError> {
    interp
        .run_callable_sync_rooted(stack, context, resolve_fn, *constructor, smallvec![value])
        .map_err(|err| crate::native_function::vm_to_native_error(interp, err, "Promise.resolve"))
}

fn static_resolve(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<ExecutionContext>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let value = args.argument(0);
    interp
        .promise_resolve_value(stack, context.as_ref(), value)
        .map_err(|error| error.into_native(interp, "Promise.resolve"))
}

fn static_reject(
    interp: &mut Interpreter,
    context: Option<ExecutionContext>,
    args: ValueWindow<'_>,
) -> Result<JsPromiseHandle, NativeError> {
    let reason = args.argument(0);
    Ok(interp.new_rejected_promise(context.as_ref(), reason)?)
}

fn static_resolve_generic(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<ExecutionContext>,
    constructor: Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let value = args.argument(0);
    // §27.2.4.7 step 1 — a non-object receiver throws before the
    // pass-through check can compare against it.
    if !constructor.is_object_type() {
        return Err(NativeError::TypeError {
            name: "Promise.resolve",
            reason: "`this` is not an Object".to_string(),
        });
    }
    interp.with_handle_scope(|interp, scope| {
        let value = interp.scoped_value(scope, value);
        let constructor_handle = interp.scoped_value(scope, constructor);
        // §27.2.4.7 PromiseResolve step 2 — a promise whose `constructor`
        // is C passes through unchanged: no fresh capability, no extra
        // `then` tick.
        if interp.escape_scoped(value).is_promise() {
            let value_raw = interp.escape_scoped(value);
            let value_constructor = get_property_runtime(
                interp,
                stack,
                context.as_ref(),
                value_raw,
                "constructor",
                "Promise.resolve",
            )?;
            let value_constructor = interp.scoped_value(scope, value_constructor);
            if crate::abstract_ops::same_value(
                &interp.escape_scoped(value_constructor),
                &interp.escape_scoped(constructor_handle),
                interp.gc_heap(),
            ) {
                return Ok(interp.escape_scoped(value));
            }
        }
        let constructor = interp.escape_scoped(constructor_handle);
        let cap = new_generic_promise_capability(interp, stack, context.as_ref(), constructor)?;
        let cap_handles = CapabilityHandles::park(interp, scope, &cap);
        let value = interp.escape_scoped(value);
        invoke_settler(
            interp,
            stack,
            context.as_ref(),
            interp.escape_scoped(cap_handles.resolve),
            value,
        )?;
        Ok(interp.escape_scoped(cap_handles.promise))
    })
}

fn static_reject_generic(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<ExecutionContext>,
    constructor: Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let reason = args.argument(0);
    interp.with_handle_scope(|interp, scope| {
        let reason = interp.scoped_value(scope, reason);
        let constructor_handle = interp.scoped_value(scope, constructor);
        let constructor = interp.escape_scoped(constructor_handle);
        let cap = new_generic_promise_capability(interp, stack, context.as_ref(), constructor)?;
        let cap_handles = CapabilityHandles::park(interp, scope, &cap);
        let reason = interp.escape_scoped(reason);
        invoke_settler(
            interp,
            stack,
            context.as_ref(),
            interp.escape_scoped(cap_handles.reject),
            reason,
        )?;
        Ok(interp.escape_scoped(cap_handles.promise))
    })
}

/// §27.2.4.6 `Promise.try(callbackfn, ...args)`.
///
/// 1. Let C be the this value.
/// 2. If C is not an Object, throw TypeError.
/// 3. Let promiseCapability = NewPromiseCapability(C).
/// 4. Let status = Completion(Call(callbackfn, undefined, args)).
/// 5. If status is an abrupt completion: Call(reject, undefined,
///    «status.value»).
/// 6. Else: Call(resolve, undefined, «status.value»).
/// 7. Return promiseCapability.[[Promise]].
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-promise.try>
fn static_try_generic(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<ExecutionContext>,
    constructor: Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    const NAME: &str = "Promise.try";
    if !constructor.is_object_type() {
        return Err(NativeError::TypeError {
            name: NAME,
            reason: "Promise.try `this` is not an Object".to_string(),
        });
    }
    let exec = context.clone().ok_or(NativeError::InvalidOperand)?;
    interp.with_handle_scope(|interp, scope| {
        let constructor_handle = interp.scoped_value(scope, constructor);
        let callback = interp.scoped_value(scope, args.argument(0));
        let forwarded = args
            .iter()
            .skip(1)
            .map(|value| interp.scoped_value(scope, value))
            .collect::<Vec<_>>();
        let constructor = interp.escape_scoped(constructor_handle);
        let cap = new_generic_promise_capability(interp, stack, Some(&exec), constructor)?;
        let cap_handles = CapabilityHandles::park(interp, scope, &cap);
        let callback = interp.escape_scoped(callback);
        let forwarded: SmallVec<[Value; 8]> = forwarded
            .into_iter()
            .map(|value| interp.escape_scoped(value))
            .collect();
        let call_result = interp.run_callable_sync_rooted(
            stack,
            Some(&exec),
            &callback,
            Value::undefined(),
            forwarded,
        );
        match call_result {
            Ok(value) => invoke_settler(
                interp,
                stack,
                Some(&exec),
                interp.escape_scoped(cap_handles.resolve),
                value,
            )?,
            Err(other) => {
                // Call has already exhausted the callback's source handlers.
                // A completed engine/control failure cannot start rejection
                // work or be projected as a direct-source catchable OOM.
                if other.is_fatal() || matches!(other, crate::VmError::OutOfMemory { .. }) {
                    return Err(crate::native_function::vm_to_native_error(
                        interp,
                        other,
                        "Promise.try",
                    ));
                }
                let reason = interp
                    .vm_error_to_throwable_with_stack_roots(Some(&exec), stack, &other)
                    .map_err(|error| {
                        crate::native_function::vm_to_native_error(interp, error, "Promise.try")
                    })?;
                // Rendering the reason allocates; re-read the capability.
                invoke_settler(
                    interp,
                    stack,
                    Some(&exec),
                    interp.escape_scoped(cap_handles.reject),
                    reason,
                )?;
            }
        }
        Ok(interp.escape_scoped(cap_handles.promise))
    })
}

#[derive(Clone, Copy)]
enum KeyedVariant {
    All,
    AllSettled,
}

impl KeyedVariant {
    const fn name(self) -> &'static str {
        match self {
            Self::All => "Promise.allKeyed",
            Self::AllSettled => "Promise.allSettledKeyed",
        }
    }
}

fn static_all_keyed_generic(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<ExecutionContext>,
    constructor: Value,
    args: ValueWindow<'_>,
    variant: KeyedVariant,
) -> Result<Value, NativeError> {
    let name = variant.name();
    let exec = context.clone().ok_or(NativeError::InvalidOperand)?;
    let promises = args.argument(0);
    interp.with_handle_scope(|interp, scope| {
        let constructor = interp.scoped_value(scope, constructor);
        let promises = interp.scoped_value(scope, promises);
        let cap = new_generic_promise_capability(
            interp,
            stack,
            context.as_ref(),
            interp.escape_scoped(constructor),
        )?;
        let cap_handles = CapabilityHandles::park(interp, scope, &cap);
        if !interp.escape_scoped(promises).is_object_type() {
            return reject_capability_error(
                interp,
                stack,
                &exec,
                cap_handles,
                NativeError::TypeError {
                    name,
                    reason: "promises argument is not an Object".to_string(),
                },
            );
        }
        let constructor_raw = interp.escape_scoped(constructor);
        let promise_resolve =
            match get_promise_resolve(interp, stack, Some(&exec), &constructor_raw) {
                Ok(value) => interp.scoped_value(scope, value),
                Err(err) => {
                    return reject_capability_error(interp, stack, &exec, cap_handles, err);
                }
            };
        let promises_raw = interp.escape_scoped(promises);
        let all_keys = match interp.own_property_keys_value(stack, &exec, &promises_raw) {
            Ok(keys) => keys
                .into_iter()
                .map(|key| interp.scoped_value(scope, key))
                .collect::<Vec<_>>(),
            Err(err) => {
                let native = err.into_native(interp, name);
                return reject_capability_error(interp, stack, &exec, cap_handles, native);
            }
        };
        let slots = PromiseSlots::new();
        let slots_handle = interp.scoped_array(scope, 0).map_err(|error| {
            CommittedValueError::JavaScript(error).into_native(interp, "Promise keyed combinator")
        })?;
        let keys_handle = interp.scoped_array(scope, 0).map_err(|error| {
            CommittedValueError::JavaScript(error).into_native(interp, "Promise keyed combinator")
        })?;

        for key in all_keys {
            let key_raw = interp.escape_scoped(key);
            let Some(vm_key) = vm_property_key_from_value(&key_raw, interp.gc_heap()) else {
                continue;
            };
            let promises_raw = interp.escape_scoped(promises);
            let desc = match interp.ordinary_get_own_property_descriptor_value(
                stack,
                Some(&exec),
                promises_raw,
                &vm_key,
                0,
            ) {
                Ok(desc) => desc,
                Err(err) => {
                    let native = err.into_native(interp, name);
                    return reject_capability_error(interp, stack, &exec, cap_handles, native);
                }
            };
            if !desc.as_ref().is_some_and(|desc| desc.enumerable()) {
                continue;
            }
            let promises_raw = interp.escape_scoped(promises);
            let next_value =
                match keyed_get(interp, stack, Some(&exec), promises_raw, &vm_key, name) {
                    Ok(value) => interp.scoped_value(scope, value),
                    Err(err) => {
                        return reject_capability_error(interp, stack, &exec, cap_handles, err);
                    }
                };
            let i = reserve_keyed_slot_scoped(&slots, interp, slots_handle, keys_handle, key)?;
            let promise_resolve_raw = interp.escape_scoped(promise_resolve);
            let constructor_raw = interp.escape_scoped(constructor);
            let next_value_raw = interp.escape_scoped(next_value);
            let entry_promise = match call_promise_resolve(
                interp,
                stack,
                Some(&exec),
                &promise_resolve_raw,
                &constructor_raw,
                next_value_raw,
            ) {
                Ok(value) => interp.scoped_value(scope, value),
                Err(err) => {
                    return reject_capability_error(interp, stack, &exec, cap_handles, err);
                }
            };
            let mut element = |action| {
                let handler = element_function(
                    interp,
                    slots.clone(),
                    exec.clone(),
                    cap_handles.resolve,
                    slots_handle,
                    i,
                    action,
                    Some((variant, keys_handle)),
                )?;
                Ok::<_, NativeError>(interp.scoped_value(scope, handler))
            };
            let (on_fulfill, on_reject) = match variant {
                KeyedVariant::All => (element(Element::Value)?, cap_handles.reject),
                KeyedVariant::AllSettled => (
                    element(Element::Settled(true))?,
                    element(Element::Settled(false))?,
                ),
            };
            let entry_promise_raw = interp.escape_scoped(entry_promise);
            let on_fulfill_raw = interp.escape_scoped(on_fulfill);
            let on_reject_raw = interp.escape_scoped(on_reject);
            if let Err(err) = attach_then_value(
                interp,
                stack,
                Some(&exec),
                entry_promise_raw,
                on_fulfill_raw,
                on_reject_raw,
            ) {
                return reject_capability_error(interp, stack, &exec, cap_handles, err);
            }
        }
        if slots.settle_one() {
            let values_raw = interp.escape_scoped(slots_handle);
            let keys_raw = interp.escape_scoped(keys_handle);
            // IfAbruptRejectPromise — a throwing capability resolve (or an
            // abrupt result build) rejects the capability instead of
            // escaping the combinator.
            if let Err(error) = create_keyed_result(
                interp,
                name,
                capture_array(values_raw),
                capture_array(keys_raw),
            )
            .and_then(|result| {
                invoke_settler(
                    interp,
                    stack,
                    Some(&exec),
                    interp.escape_scoped(cap_handles.resolve),
                    result,
                )
            }) {
                return reject_capability_error(interp, stack, &exec, cap_handles, error);
            }
        }
        Ok(interp.escape_scoped(cap_handles.promise))
    })
}

fn vm_property_key_from_value(
    key: &Value,
    heap: &otter_gc::GcHeap,
) -> Option<crate::VmPropertyKey<'static>> {
    if let Some(s) = key.as_string(heap) {
        return Some(crate::VmPropertyKey::OwnedString(s.to_key_spelling(heap)));
    }
    if let Some(sym) = key.as_symbol(heap) {
        return Some(crate::VmPropertyKey::Symbol(sym));
    }
    None
}

fn keyed_get(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<&ExecutionContext>,
    receiver: Value,
    key: &crate::VmPropertyKey<'_>,
    name: &'static str,
) -> Result<Value, NativeError> {
    interp
        .get_value(stack, context, receiver, key)
        .map_err(|e| e.into_native(interp, name))
}

/// One function per observed side of then. The shared count includes
/// iteration itself until the iterator is exhausted. A filled array may
/// escape to JS only at zero, after which callbacks must never inspect it.
#[derive(Clone, Copy)]
enum Element {
    Value,
    Settled(bool),
    Reason,
}

fn element_function(
    interp: &mut Interpreter,
    slots: Arc<PromiseSlots>,
    exec: ExecutionContext,
    target: Local<'_>,
    values: Local<'_>,
    index: usize,
    action: Element,
    keyed: Option<(KeyedVariant, Local<'_>)>,
) -> Result<Value, NativeError> {
    let mut captures = smallvec![interp.escape_scoped(target), interp.escape_scoped(values)];
    if let Some((_, keys)) = keyed {
        captures.push(interp.escape_scoped(keys));
    } else if matches!(action, Element::Reason) {
        captures.push(Value::object(
            interp.error_classes().prototype(ErrorKind::AggregateError),
        ));
    }
    let keyed = keyed.map(|(variant, _)| variant);
    promise_element_function(interp, "", 1, captures, move |ctx, args, captures| {
        if slots.remaining.get() == 0 {
            return Ok(Value::undefined());
        }
        let payload = args.argument(0);
        let value = match action {
            Element::Settled(fulfilled) => build_settled_record(fulfilled, payload, ctx)?,
            _ => payload,
        };
        let values = capture_array(captures.at(1));
        if fill_slot(&slots, ctx.heap_mut(), values, index, value) {
            ctx.with_turn_parts(|vm, stack| {
                let result = if let Some(variant) = keyed {
                    create_keyed_result(vm, variant.name(), values, capture_array(captures.at(2)))?
                } else if matches!(action, Element::Reason) {
                    make_aggregate_error(vm, Value::array(values), captures.at(2))?
                } else {
                    Value::array(values)
                };
                // Result construction can relocate the capability function.
                invoke_settler(vm, stack, Some(&exec), captures.at(0), result)
            })?;
        }
        Ok(Value::undefined())
    })
    .map_err(NativeError::from)
}

/// The await-dictionary result: `OrdinaryObjectCreate(null)` with one data
/// property per settled key, in key order.
fn create_keyed_result(
    interp: &mut Interpreter,
    name: &'static str,
    values: crate::array::JsArray,
    keys: crate::array::JsArray,
) -> Result<Value, NativeError> {
    interp.with_handle_scope(|interp, scope| {
        let len = crate::array::len(keys, interp.gc_heap());
        debug_assert_eq!(len, crate::array::len(values, interp.gc_heap()));
        let keys = interp.scoped_value(scope, Value::array(keys));
        let values = interp.scoped_value(scope, Value::array(values));
        let object = interp
            .scoped_object(scope)
            .map_err(|error| crate::native_function::vm_to_native_error(interp, error, name))?;
        let mut raw = interp
            .escape_scoped(object)
            .as_object()
            .expect("keyed result is an object");
        if !crate::object::set_prototype(&mut raw, interp.gc_heap_mut(), None)? {
            return Err(NativeError::TypeError {
                name,
                reason: "result prototype rejected".to_owned(),
            });
        }
        for index in 0..len {
            // Each definition may move both arrays. Reload only this pair.
            let key = crate::array::get(
                capture_array(interp.escape_scoped(keys)),
                interp.gc_heap(),
                index,
            );
            let value = crate::array::get(
                capture_array(interp.escape_scoped(values)),
                interp.gc_heap(),
                index,
            );
            let raw = interp
                .escape_scoped(object)
                .as_object()
                .expect("keyed result is an object");
            let heap = interp.gc_heap_mut();
            let desc = crate::object::PropertyDescriptor::data(value, true, true, true);
            let ok = if let Some(s) = key.as_string(heap) {
                let key = s.to_key_spelling(heap);
                crate::object::define_own_property(raw, heap, &key, desc)?
            } else if let Some(sym) = key.as_symbol(heap) {
                crate::object::define_own_symbol_property(raw, heap, sym, desc)?
            } else {
                true
            };
            if !ok {
                return Err(NativeError::TypeError {
                    name,
                    reason: "failed to define keyed result property".to_string(),
                });
            }
        }
        Ok(interp.escape_scoped(object))
    })
}

/// Iterable combinators share capability creation, iterator lifetime, and
/// abrupt completion. Only the element reactions and final result differ.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Combinator {
    All,
    AllSettled,
    Any,
    Race,
}

impl Combinator {
    fn name(self) -> &'static str {
        match self {
            Self::All => "Promise.all",
            Self::AllSettled => "Promise.allSettled",
            Self::Any => "Promise.any",
            Self::Race => "Promise.race",
        }
    }
}

fn combine(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    kind: Combinator,
) -> Result<Value, NativeError> {
    let name = kind.name();
    let exec = ctx.context_ref().ok_or(NativeError::InvalidOperand)?;
    let constructor = ctx.this_value().get();
    let iterable = args.argument(0);
    ctx.with_turn_parts(|interp, stack| {
        interp.with_handle_scope(|interp, scope| {
            let constructor = interp.scoped_value(scope, constructor);
            let iterable = interp.scoped_value(scope, iterable);
            let cap = new_generic_promise_capability(
                interp,
                stack,
                Some(exec),
                interp.escape_scoped(constructor),
            )?;
            let handles = CapabilityHandles::park(interp, scope, &cap);
            let reject =
                |interp: &mut Interpreter, stack: &mut ActivationStack, err: NativeError| {
                    reject_capability_error(interp, stack, exec, handles, err)
                };
            let resolve = match get_promise_resolve(
                interp,
                stack,
                Some(exec),
                &interp.escape_scoped(constructor),
            ) {
                Ok(resolve) => interp.scoped_value(scope, resolve),
                Err(err) => return reject(interp, stack, err),
            };
            let (iterator, next) =
                match interp.get_iterator_sync(stack, exec, &interp.escape_scoped(iterable)) {
                    Ok((iter, next)) => (
                        interp.scoped_value(scope, iter),
                        interp.scoped_value(scope, next),
                    ),
                    Err(err) => {
                        let err = err.into_native(interp, name);
                        return reject(interp, stack, err);
                    }
                };
            // Race hands both capability functions to then directly.
            let pending = if kind == Combinator::Race {
                None
            } else {
                let values = interp.scoped_array(scope, 0).map_err(|error| {
                    CommittedValueError::JavaScript(error).into_native(interp, name)
                })?;
                Some((PromiseSlots::new(), values))
            };
            loop {
                let value = match interp.iterator_step_sync(
                    stack,
                    exec,
                    &interp.escape_scoped(iterator),
                    &interp.escape_scoped(next),
                ) {
                    Ok(Some(value)) => value,
                    Ok(None) => break,
                    Err(err) => {
                        // IteratorStepValue already marked the record done.
                        let err = err.into_native(interp, name);
                        return reject(interp, stack, err);
                    }
                };
                let step = interp.with_handle_scope(|interp, inner| {
                    let value = interp.scoped_value(inner, value);
                    let slot = match &pending {
                        Some((slots, values)) => {
                            Some((slots, *values, reserve_slot_scoped(slots, interp, *values)?))
                        }
                        None => None,
                    };
                    let entry = call_promise_resolve(
                        interp,
                        stack,
                        Some(exec),
                        &interp.escape_scoped(resolve),
                        &interp.escape_scoped(constructor),
                        interp.escape_scoped(value),
                    )?;
                    let entry = interp.scoped_value(inner, entry);
                    let mut fulfilled = handles.resolve;
                    let mut rejected = handles.reject;
                    if let Some((slots, values, index)) = slot {
                        let mut element = |action| {
                            let target = if kind == Combinator::Any {
                                handles.reject
                            } else {
                                handles.resolve
                            };
                            let f = element_function(
                                interp,
                                slots.clone(),
                                exec.clone(),
                                target,
                                values,
                                index,
                                action,
                                None,
                            )?;
                            Ok::<_, NativeError>(interp.scoped_value(inner, f))
                        };
                        match kind {
                            Combinator::All => fulfilled = element(Element::Value)?,
                            Combinator::AllSettled => {
                                fulfilled = element(Element::Settled(true))?;
                                rejected = element(Element::Settled(false))?;
                            }
                            Combinator::Any => rejected = element(Element::Reason)?,
                            Combinator::Race => unreachable!(),
                        }
                    }
                    attach_then_value(
                        interp,
                        stack,
                        Some(exec),
                        interp.escape_scoped(entry),
                        interp.escape_scoped(fulfilled),
                        interp.escape_scoped(rejected),
                    )
                });
                if let Err(err) = step {
                    if err.is_fatal() {
                        return Err(err);
                    }
                    interp
                        .iterator_close_discarding_completion(
                            stack,
                            Some(exec),
                            &interp.escape_scoped(iterator),
                        )
                        .map_err(|error| error.into_native(interp, name))?;
                    return reject(interp, stack, err);
                }
            }
            if let Some((slots, values)) = pending
                && slots.settle_one()
            {
                let result = if kind == Combinator::Any {
                    make_aggregate_error(
                        interp,
                        interp.escape_scoped(values),
                        Value::object(interp.error_classes().prototype(ErrorKind::AggregateError)),
                    )?
                } else {
                    interp.escape_scoped(values)
                };
                if kind == Combinator::Any {
                    invoke_settler(
                        interp,
                        stack,
                        Some(exec),
                        interp.escape_scoped(handles.reject),
                        result,
                    )?;
                } else if let Err(err) = invoke_settler(
                    interp,
                    stack,
                    Some(exec),
                    interp.escape_scoped(handles.resolve),
                    result,
                ) {
                    return reject(interp, stack, err);
                }
            }
            Ok(interp.escape_scoped(handles.promise))
        })
    })
}

fn build_settled_record(
    fulfilled: bool,
    payload: Value,
    ctx: &mut NativeCtx<'_>,
) -> Result<Value, NativeError> {
    let status_text = if fulfilled { "fulfilled" } else { "rejected" };
    let key = if fulfilled { "value" } else { "reason" };
    ctx.scope(|mut scope| {
        let payload = scope.value(payload);
        let status = scope.string(status_text)?;
        let object = scope.object()?;
        scope.set(object, "status", status)?;
        scope.set(object, key, payload)?;
        Ok(scope.finish(object))
    })
}

fn make_aggregate_error(
    interp: &mut Interpreter,
    errors: Value,
    prototype: Value,
) -> Result<Value, NativeError> {
    interp.with_handle_scope(|interp, scope| {
        let errors_array = interp.scoped_value(scope, errors);
        let prototype = interp.scoped_value(scope, prototype);
        let message = interp
            .scoped_string(scope, "All promises were rejected")
            .map_err(|error| {
                crate::native_function::vm_to_native_error(interp, error, "Promise.any")
            })?;
        let object = interp.scoped_object(scope).map_err(|error| {
            crate::native_function::vm_to_native_error(interp, error, "Promise.any")
        })?;
        interp
            .scoped_set_prototype(scope, object, Some(prototype))
            .map_err(|error| {
                crate::native_function::vm_to_native_error(interp, error, "Promise.any")
            })?;
        let flags = crate::object::PropertyFlags::new(true, false, true);
        for (key, value) in [("message", message), ("errors", errors_array)] {
            interp
                .scoped_define_data(scope, object, key, value, flags)
                .map_err(|error| {
                    crate::native_function::vm_to_native_error(interp, error, "Promise.any")
                })?;
        }
        Ok(interp.escape_scoped(object))
    })
}

fn capability_record_scoped(
    interp: &mut Interpreter,
    cap: &PromiseCapability,
    name: &'static str,
) -> Result<Value, NativeError> {
    interp.with_handle_scope(|interp, scope| {
        let cap = CapabilityHandles::park(interp, scope, cap);
        let object = interp
            .scoped_object(scope)
            .map_err(|error| crate::native_function::vm_to_native_error(interp, error, name))?;
        interp
            .scoped_set(scope, object, "promise", cap.promise)
            .map_err(|error| crate::native_function::vm_to_native_error(interp, error, name))?;
        interp
            .scoped_set(scope, object, "resolve", cap.resolve)
            .map_err(|error| crate::native_function::vm_to_native_error(interp, error, name))?;
        interp
            .scoped_set(scope, object, "reject", cap.reject)
            .map_err(|error| crate::native_function::vm_to_native_error(interp, error, name))?;
        Ok(interp.escape_scoped(object))
    })
}

/// §27.2.4.6 `Promise.withResolvers()` — returns
/// `{ promise, resolve, reject }` over a fresh pending promise.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-promise.withResolvers>
fn static_with_resolvers(
    interp: &mut Interpreter,
    context: Option<ExecutionContext>,
) -> Result<Value, NativeError> {
    let cap = interp.new_promise_capability(context)?;
    capability_record_scoped(interp, &cap, "Promise.withResolvers")
}

fn static_with_resolvers_generic(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<ExecutionContext>,
    constructor: Value,
) -> Result<Value, NativeError> {
    let cap = new_generic_promise_capability(interp, stack, context.as_ref(), constructor)?;
    capability_record_scoped(interp, &cap, "Promise.withResolvers")
}

// -- prototype methods ---------------------------------------------

/// §27.2.5.4 `Promise.prototype.then(onFulfilled, onRejected)`.
///
/// 1. Let promise be the this value.
/// 2. If IsPromise(promise) is false, throw TypeError.
/// 3. Let C = SpeciesConstructor(promise, %Promise%).
/// 4. Let resultCapability = NewPromiseCapability(C).
/// 5. Return PerformPromiseThen(promise, onFulfilled, onRejected,
///    resultCapability).
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-promise.prototype.then>
pub(crate) fn method_then(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<ExecutionContext>,
    promise: &JsPromiseHandle,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    const NAME: &str = "Promise.prototype.then";
    let on_fulfilled = args.first().filter(crate::is_callable_value);
    let on_rejected = args.get(1).filter(crate::is_callable_value);
    // §27.2.5.4 step 3 — SpeciesConstructor(promise, %Promise%) is
    // %Promise% without a read for a pristine receiver.
    if interp.pristine_promise(Value::promise(*promise)).is_some() {
        return perform_then_with_handlers(interp, context, promise, on_fulfilled, on_rejected);
    }
    let exec = context.clone();
    let default_ctor = builtin_promise_constructor(interp)?;
    interp.with_handle_scope(|interp, scope| {
        let promise = interp.scoped_value(scope, Value::promise(*promise));
        let on_fulfilled = on_fulfilled.map(|value| interp.scoped_value(scope, value));
        let on_rejected = on_rejected.map(|value| interp.scoped_value(scope, value));
        let promise_raw = interp.escape_scoped(promise);
        let c = species_constructor_runtime(
            interp,
            stack,
            exec.as_ref(),
            &promise_raw,
            &default_ctor,
            NAME,
        )?;
        let promise_handle = |interp: &Interpreter| {
            interp
                .escape_scoped(promise)
                .as_promise()
                .expect("Promise.prototype.then receiver remains a promise")
        };
        if is_builtin_promise_constructor(interp, &c) {
            let on_fulfilled = on_fulfilled.map(|value| interp.escape_scoped(value));
            let on_rejected = on_rejected.map(|value| interp.escape_scoped(value));
            return perform_then_with_handlers(
                interp,
                context,
                &promise_handle(interp),
                on_fulfilled,
                on_rejected,
            );
        }
        let constructor = c;
        let capability =
            new_generic_promise_capability(interp, stack, context.as_ref(), constructor)?;
        let capability_handles = CapabilityHandles::park(interp, scope, &capability);
        let on_fulfilled = on_fulfilled.map(|value| interp.escape_scoped(value));
        let on_rejected = on_rejected.map(|value| interp.escape_scoped(value));
        let capability = capability_handles.current(interp);
        interp
            .register_promise_reactions(
                promise_handle(interp),
                on_fulfilled,
                on_rejected,
                capability,
                context.clone(),
            )
            .map_err(|error| {
                crate::native_function::vm_to_native_error(interp, error, "Promise.prototype")
            })?;
        Ok(interp.escape_scoped(capability_handles.promise))
    })
}

// -- helpers -------------------------------------------------------

/// PerformPromiseThen(promise, onFulfilled, onRejected, resultCapability)
/// with `NewPromiseCapability(%Promise%)` as the result: a fresh native
/// promise under a bare capability, since its resolving functions are never
/// observable.
fn perform_then_with_handlers(
    interp: &mut Interpreter,
    context: Option<ExecutionContext>,
    promise: &JsPromiseHandle,
    on_fulfilled: Option<Value>,
    on_rejected: Option<Value>,
) -> Result<Value, NativeError> {
    interp.with_handle_scope(|interp, scope| {
        let promise = interp.scoped_value(scope, Value::promise(*promise));
        let on_fulfilled = on_fulfilled.map(|value| interp.scoped_value(scope, value));
        let on_rejected = on_rejected.map(|value| interp.scoped_value(scope, value));
        let derived = JsPromiseHandle::pending(interp.gc_heap_mut())?;
        let derived = interp.scoped_value(scope, Value::promise(derived));
        let promise = interp
            .escape_scoped(promise)
            .as_promise()
            .expect("then receiver remains rooted");
        let derived_handle = interp
            .escape_scoped(derived)
            .as_promise()
            .expect("derived promise remains rooted");
        let on_fulfilled = on_fulfilled.map(|value| interp.escape_scoped(value));
        let on_rejected = on_rejected.map(|value| interp.escape_scoped(value));
        let capability = PromiseCapability::bare(derived_handle);
        interp
            .register_promise_reactions(promise, on_fulfilled, on_rejected, capability, context)
            .map_err(|error| {
                crate::native_function::vm_to_native_error(interp, error, "Promise.prototype")
            })?;
        Ok(interp.escape_scoped(derived))
    })
}

fn attach_then_value(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<&ExecutionContext>,
    promise: Value,
    on_fulfilled: Value,
    on_rejected: Value,
) -> Result<(), NativeError> {
    interp.with_handle_scope(|interp, scope| {
        let promise = interp.scoped_value(scope, promise);
        let on_fulfilled = interp.scoped_value(scope, on_fulfilled);
        let on_rejected = interp.scoped_value(scope, on_rejected);
        let promise_raw = interp.escape_scoped(promise);
        let then = get_callable_property(
            interp,
            stack,
            context,
            promise_raw,
            "then",
            "Promise combinator",
        )?;
        let then = interp.scoped_value(scope, then);
        let then = interp.escape_scoped(then);
        let promise = interp.escape_scoped(promise);
        let on_fulfilled = interp.escape_scoped(on_fulfilled);
        let on_rejected = interp.escape_scoped(on_rejected);
        interp
            .run_callable_sync_rooted(
                stack,
                context,
                &then,
                promise,
                smallvec![on_fulfilled, on_rejected],
            )
            .map_err(|err| {
                crate::native_function::vm_to_native_error(interp, err, "Promise combinator")
            })?;
        Ok(())
    })
}

/// Read the settled promise handle from a settle-native's GC-traced captures.
///
/// The promise is stored as `captures[0]` (a `Value::promise`) so the moving
/// collector rewrites its offset when the young promise body relocates. The
/// resolve/reject pair is built by allocating two native-function bodies, each
/// of which scavenges; a handle closed over by value at construction time would
/// be left pointing at the body's pre-move slot — since reused by another young
/// object — so settling it would fault on a foreign payload. Reading the handle
/// back from the traced capture keeps it current.
fn settle_native_promise(captures: ValueWindow<'_>) -> JsPromiseHandle {
    captures
        .first()
        .and_then(Value::as_promise)
        .expect("promise settle native function captures the promise handle at index 0")
}

/// §27.2.1.3 `[[AlreadyResolved]]` — one shared boolean cell per resolving-
/// function pair, packed as an opaque GC value so both natives trace it
/// through their captures. A fresh pair (Promise constructor, capability
/// executor, or PromiseResolveThenableJob) always gets its own cell.
fn alloc_already_resolved_cell(
    heap: &mut otter_gc::GcHeap,
) -> Result<Value, otter_gc::OutOfMemory> {
    let cell = crate::alloc_upvalue(heap, Value::boolean(false))?;
    Ok(Value::from_cell(cell.raw()))
}

/// Consume the pair's `[[AlreadyResolved]]` flag from `captures[1]`.
///
/// Returns `true` exactly once per cell — the call that flips it — so a
/// resolve or reject function whose pair already ran becomes a no-op even
/// while the promise is still pending on an in-flight thenable job.
fn consume_already_resolved(interp: &mut Interpreter, captures: ValueWindow<'_>) -> bool {
    let cell = captures
        .get(1)
        .and_then(|flag| flag.as_cell::<crate::UpvalueCellBody>())
        .expect("resolving pair captures its [[AlreadyResolved]] cell at index 1");
    if crate::read_upvalue(interp.gc_heap(), cell)
        .as_boolean()
        .unwrap_or(false)
    {
        return false;
    }
    crate::store_upvalue(interp.gc_heap_mut(), cell, Value::boolean(true));
    true
}

/// Each pair has a fresh settlement flag and a single immutable capture
/// slab. The flag lives in a separate traced cell, not a mutable window.
fn resolving_functions<'s>(
    interp: &mut Interpreter,
    scope: &'s crate::handles::HandleScope,
    promise: Local<'s>,
    context: Option<ExecutionContext>,
) -> Result<(Local<'s>, Local<'s>), otter_gc::OutOfMemory> {
    let flag = alloc_already_resolved_cell(interp.gc_heap_mut())?;
    let resolve = promise_element_function(
        interp,
        "",
        1,
        smallvec![interp.escape_scoped(promise), flag],
        move |ctx, args, captures| resolve_native_body(ctx, args, captures, &context),
    )?;
    let first = resolve
        .as_native_function()
        .expect("native promise resolver");
    let resolve = interp.scoped_value(scope, resolve);
    let reject = Value::native_function(first.paired_builtin(
        interp.gc_heap_mut(),
        1,
        |ctx, args, captures| Ok(reject_native_body(ctx, args, captures)),
    )?);
    let reject = interp.stamp_native_creation_realm(reject);
    Ok((resolve, interp.scoped_value(scope, reject)))
}

/// §27.2.1.3.2 Promise Resolve Functions. The pair's `[[AlreadyResolved]]`
/// flag is consumed first, so a second call — or the constructor's
/// throw-after-resolve reject — is a no-op even while a thenable job for the
/// first resolution is still in flight.
fn resolve_native_body(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    captures: ValueWindow<'_>,
    captured_context: &Option<ExecutionContext>,
) -> Result<Value, NativeError> {
    let promise = settle_native_promise(captures);
    if !consume_already_resolved(ctx.interp_mut(), captures) {
        return Ok(Value::undefined());
    }
    let context = ctx
        .execution_context()
        .cloned()
        .or_else(|| captured_context.clone());
    let resolution = args.argument(0);
    ctx.cx
        .with_parts(|interp, stack| {
            resolve_promise(interp, stack, promise, resolution, context.as_ref()).map_err(|error| {
                crate::native_function::vm_to_native_error(interp, error, "Promise resolve")
            })
        })
        .map(|()| Value::undefined())
}

/// §27.2.1.3.2 steps 7-16: resolve the native `promise` with `resolution`.
///
/// The one resolution operation behind the resolve functions, bare
/// capabilities, async-function completion and `await`. A non-object
/// fulfills at once; an object's `then` is read (a pristine native promise
/// answers `%Promise.prototype.then%` without a lookup) and a callable one
/// is adopted through a [`crate::microtask::MicrotaskKind::ResolveThenable`]
/// job. Settling an already-settled promise does nothing.
///
/// # Errors
/// Only a terminal failure; an abrupt `then` read rejects the promise.
pub(crate) fn resolve_promise(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    promise: JsPromiseHandle,
    resolution: Value,
    context: Option<&ExecutionContext>,
) -> Result<(), crate::VmError> {
    if !matches!(promise.state(interp.gc_heap()), PromiseState::Pending) {
        return Ok(());
    }
    // §27.2.1.3.2 step 8 — a non-object fulfills.
    if !resolution.is_object_type() {
        let jobs = promise.fulfill(interp.gc_heap_mut(), resolution);
        drain_jobs(interp, jobs, context);
        return Ok(());
    }
    interp.with_handle_scope(|interp, scope| {
        let promise = interp.scoped_value(scope, Value::promise(promise));
        let resolution = interp.scoped_value(scope, resolution);
        let current = |interp: &Interpreter| {
            interp
                .escape_scoped(promise)
                .as_promise()
                .expect("resolved promise remains rooted")
        };

        // §27.2.1.3.2 step 7 — resolving a promise with itself is a
        // TypeError, not a wait for something that can never arrive.
        if interp.escape_scoped(resolution) == interp.escape_scoped(promise) {
            let reason = interp
                .make_error_instance_with_stack_roots(
                    stack,
                    crate::error_classes::ErrorKind::TypeError,
                    Some("Chaining cycle detected for promise".to_string()),
                )
                .map(Value::object)?;
            reject_promise(interp, current(interp), reason, context);
            return Ok(());
        }

        // Steps 9-12 — `then`, read observably unless the resolution is a
        // pristine native promise.
        let then = if interp
            .pristine_promise(interp.escape_scoped(resolution))
            .is_some()
        {
            interp
                .realm_intrinsics()
                .promise_then()
                .map(Value::native_function)
                .ok_or(crate::VmError::InvalidOperand)?
        } else {
            let raw = interp.escape_scoped(resolution);
            match get_property_runtime(interp, stack, context, raw, "then", "Promise resolve") {
                Ok(then) => then,
                Err(err) => {
                    let reason = native_error_rejection_value(interp, stack, err)
                        .map_err(|error| crate::native_to_vm_error(interp, error))?;
                    reject_promise(interp, current(interp), reason, context);
                    return Ok(());
                }
            }
        };
        let then = interp.scoped_value(scope, then);
        if !interp.is_callable_runtime(&interp.escape_scoped(then)) {
            let resolution = interp.escape_scoped(resolution);
            let jobs = current(interp).fulfill(interp.gc_heap_mut(), resolution);
            drain_jobs(interp, jobs, context);
            return Ok(());
        }
        // Steps 13-15 — NewPromiseResolveThenableJob in `then`'s realm.
        let then_raw = interp.escape_scoped(then);
        let job_context = interp.callable_context(context, then_raw)?;
        let realm_id = interp.reaction_realm(Some(then_raw), interp.active_realm_id)?;
        let async_context = interp.async_context();
        let job = crate::microtask::Microtask {
            callee: then_raw,
            this_value: interp.escape_scoped(resolution),
            args: smallvec![interp.escape_scoped(promise)],
            context: job_context,
            realm_id,
            result_capability: None,
            kind: crate::microtask::MicrotaskKind::ResolveThenable,
            async_context,
        };
        interp.microtasks_mut().enqueue(job);
        Ok(())
    })
}

/// §27.2.1.7 RejectPromise of a still-pending native promise.
pub(crate) fn reject_promise(
    interp: &mut Interpreter,
    promise: JsPromiseHandle,
    reason: Value,
    context: Option<&ExecutionContext>,
) {
    let jobs = promise.reject(interp.gc_heap_mut(), reason);
    drain_jobs(interp, jobs, context);
}

/// §27.2.2.2 PromiseResolveThenableJob — `then.call(thenable, resolve,
/// reject)` with fresh resolving functions for `promise`; an abrupt call
/// rejects through them.
///
/// When `then` is `%Promise.prototype.then%` and the thenable a pristine
/// native promise, that call would only register reactions whose handlers
/// are those resolving functions on a derived promise no one can observe,
/// so the thenable's reactions settle `promise` directly instead.
pub(crate) fn run_resolve_thenable_job(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<&ExecutionContext>,
    promise: Value,
    thenable: Value,
    then: Value,
) -> Result<(), crate::VmError> {
    interp.with_handle_scope(|interp, scope| {
        let promise = interp.scoped_value(scope, promise);
        let thenable = interp.scoped_value(scope, thenable);
        let then = interp.scoped_value(scope, then);
        let target = |interp: &Interpreter| {
            interp
                .escape_scoped(promise)
                .as_promise()
                .ok_or(crate::VmError::InvalidOperand)
        };
        if interp.is_intrinsic_promise_then(&interp.escape_scoped(then))
            && interp
                .pristine_promise(interp.escape_scoped(thenable))
                .is_some()
        {
            let source = interp
                .escape_scoped(thenable)
                .as_promise()
                .ok_or(crate::VmError::InvalidOperand)?;
            let capability = PromiseCapability::bare(target(interp)?);
            interp.register_promise_reactions(source, None, None, capability, context.cloned())?;
            return Ok(());
        }
        let (on_fulfill, on_reject) = resolving_functions(interp, scope, promise, context.cloned())
            .map_err(crate::oom_to_vm)?;
        let call = interp.run_callable_sync_rooted(
            stack,
            context,
            &interp.escape_scoped(then),
            interp.escape_scoped(thenable),
            smallvec![
                interp.escape_scoped(on_fulfill),
                interp.escape_scoped(on_reject)
            ],
        );
        match call {
            Ok(_) => Ok(()),
            Err(error)
                if error.is_fatal() || matches!(error, crate::VmError::OutOfMemory { .. }) =>
            {
                Err(error)
            }
            Err(error) => {
                // §27.2.2.2 step 1.c — an abrupt `then` call rejects through
                // the fresh reject function, keeping the thrown value.
                let reason =
                    interp.vm_error_to_throwable_with_stack_roots(context, stack, &error)?;
                interp
                    .run_callable_sync_rooted(
                        stack,
                        context,
                        &interp.escape_scoped(on_reject),
                        Value::undefined(),
                        smallvec![reason],
                    )
                    .map(|_| ())
            }
        }
    })
}

/// §27.2.1.3.1 Promise Reject Functions — consume the pair's
/// `[[AlreadyResolved]]` flag, then reject the captured promise.
fn reject_native_body(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    captures: ValueWindow<'_>,
) -> Value {
    let context = ctx.execution_context().cloned();
    let promise = settle_native_promise(captures);
    if !consume_already_resolved(ctx.interp_mut(), captures) {
        return Value::undefined();
    }
    let interp = ctx.interp_mut();
    if matches!(promise.state(interp.gc_heap()), PromiseState::Pending) {
        let reason = args.argument(0);
        let jobs = promise.reject(interp.gc_heap_mut(), reason);
        drain_jobs(interp, jobs, context.as_ref());
    }
    Value::undefined()
}

fn drain_jobs(
    interp: &mut Interpreter,
    jobs: PromiseSettleJobs,
    context: Option<&ExecutionContext>,
) {
    interp.note_settle_rejection(&jobs, context);
    for j in jobs.jobs {
        interp.microtasks_mut().enqueue(j);
    }
}

#[cfg(test)]
#[path = "promise_dispatch/completed_tests.rs"]
mod completed_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NumberValue;
    use crate::runtime_cx::NativeCallInfo;

    /// Explicit verifier-valid source fixture for tests that exercise admitted
    /// settlement. Native-only capabilities use None through the same owner.
    fn empty_context() -> ExecutionContext {
        ExecutionContext::from_module(
            crate::test_support::minimal_bytecode_module("promise-dispatch-test"),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture")
    }

    #[test]
    fn aggregate_error_keeps_the_collected_array_across_allocations() {
        let mut vm = Interpreter::new().expect("fixture interpreter bootstrap");
        vm.with_handle_scope(|vm, scope| {
            let errors = vm.scoped_array(scope, 0).unwrap();
            let prototype = Value::object(vm.error_classes().prototype(ErrorKind::AggregateError));
            let result = make_aggregate_error(vm, vm.escape_scoped(errors), prototype).unwrap();
            let actual =
                crate::object::get(result.as_object().unwrap(), vm.gc_heap(), "errors").unwrap();
            assert!(crate::abstract_ops::same_value(
                &actual,
                &vm.escape_scoped(errors),
                vm.gc_heap()
            ));
        })
    }

    #[test]
    fn promise_static_resolve_fulfills_a_fresh_promise() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let args = [Value::number_i32(7)];

        let mut stack = ActivationStack::new();
        let promise_value = interp
            .with_runtime_turn(&mut stack, |mut turn| {
                turn.with_parts(|interp, stack| {
                    static_resolve(
                        interp,
                        stack,
                        Some(empty_context()),
                        ValueWindow::from(&args),
                    )
                })
            })
            .expect("Promise.resolve");

        let Some(promise) = promise_value.as_promise() else {
            panic!("expected promise");
        };
        let state = promise.state(interp.gc_heap());
        match state {
            PromiseState::Fulfilled(v) => assert!(v.is_number()),
            _ => panic!("expected fulfilled with number, got {state:?}"),
        }
    }

    #[test]
    fn promise_capability_uses_runtime_rooted_young_allocation() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let before = interp.gc_heap().stats().new_allocated_bytes;

        let cap = interp.new_promise_capability(None).expect("capability");

        let after = interp.gc_heap().stats().new_allocated_bytes;
        if std::env::var_os("OTTER_GC_STRESS").is_none() {
            assert!(
                after > before,
                "Promise capability creation should allocate promise and closures through runtime roots"
            );
        }
        assert!(cap.promise.is_promise());
        assert!(cap.resolve.is_native_function());
        assert!(cap.reject.is_native_function());
        assert_ne!(
            cap.resolve, cap.reject,
            "moving collection must not alias resolve and reject closures"
        );
    }

    #[test]
    fn promise_constructor_builder_uses_native_rooted_young_allocation() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let before = interp.gc_heap().stats().new_allocated_bytes;
        let capability = NativeCtx::with_host_context(
            &mut interp,
            NativeCallInfo::construct(
                Value::number(NumberValue::from_i32(1)),
                Some(Value::number(NumberValue::from_i32(2))),
            ),
            None,
            |ctx| {
                ctx.interp_mut()
                    .new_promise_capability(None)
                    .expect("native-rooted promise constructor plumbing")
            },
        );

        let handle = capability.promise.as_promise().unwrap();
        let resolve = capability.resolve;
        let reject = capability.reject;
        let after = interp.gc_heap().stats().new_allocated_bytes;
        if std::env::var_os("OTTER_GC_STRESS").is_none() {
            assert!(
                after > before,
                "native Promise constructor plumbing should allocate through root-aware young allocation"
            );
        }
        assert!(matches!(
            handle.state(interp.gc_heap()),
            PromiseState::Pending
        ));
        assert!(interp.is_callable_runtime(&resolve));
        assert!(interp.is_callable_runtime(&reject));
    }
}
