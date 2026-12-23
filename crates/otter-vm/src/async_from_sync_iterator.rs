//! §27.1.4 `CreateAsyncFromSyncIterator` — the adapter `for await` puts in
//! front of an iterable that has no `@@asyncIterator`.
//!
//! # Contents
//! - [`Interpreter::create_async_from_sync_iterator`] wraps a synchronous
//!   iterator in an object whose `next` / `return` / `throw` answer with
//!   promises.
//!
//! # Invariants
//! - Each step's *value* is awaited, not just the result record: iterating
//!   a plain array of promises with `for await` yields what those promises
//!   resolve to, which is the whole point of the adapter.
//!   `done` is read before the await and travels with the awaited value.
//! - The wrapper never reaches user code — it lives in the loop's own
//!   register — so its methods sit on the object itself rather than on a
//!   shared prototype, and an abrupt step propagates as a throw rather
//!   than as a rejected promise nobody could observe.
//! - Every capture is a traced `Value`, so a collection between steps
//!   relocates the sync iterator with the wrapper that holds it.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-createasyncfromsynciterator>
//! - [`crate::iterator_ops`] — `GetAsyncIterator`, which builds the wrapper.

#![forbid(unsafe_code)]

use smallvec::SmallVec;

use crate::activation_stack::ActivationStack;
use crate::execution_context::ExecutionContext;
use crate::runtime_activation::CommittedValueError;
use crate::runtime_cx::NativeCtx;
use crate::{Interpreter, NativeError, Value, ValueWindow, VmError, VmGetOutcome, VmPropertyKey};

impl Interpreter {
    /// §27.1.4.1 — wrap `sync_iterator` (the object a `@@iterator` call
    /// produced) in the async iterator `for await` drives.
    ///
    /// # Errors
    /// Returns the failure behind allocating the wrapper or its methods.
    pub(crate) fn create_async_from_sync_iterator(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        sync_iterator: Value,
    ) -> Result<Value, CommittedValueError> {
        // §27.1.4.1 / GetIteratorDirect — the sync record caches its `next`
        // method once at adapter creation; every later step calls the
        // cached function instead of re-reading the property.
        //
        self.with_handle_scope(|vm, scope| {
            let iterator = vm.scoped_value(scope, sync_iterator);
            let next = vm.iterator_member(stack, Some(context), sync_iterator, "next")?;
            let next = vm.scoped_value(scope, next);
            let wrapper = vm
                .scoped_object_bare(scope)
                .map_err(CommittedValueError::JavaScript)?;
            for (name, call) in [
                (
                    "next",
                    step_next as crate::native_function::NativeCapturesFn,
                ),
                ("return", step_return),
                ("throw", step_throw),
            ] {
                let mut captures = SmallVec::from_slice(&[vm.escape_scoped(iterator)]);
                if name == "next" {
                    captures.push(vm.escape_scoped(next));
                }
                let method = crate::native_function::native_value_with_static_captures_and_roots(
                    &mut vm.gc_heap,
                    name,
                    0,
                    captures,
                    &mut |_| {},
                    call,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
                let method = vm.stamp_native_creation_realm(method);
                let mut object = vm
                    .escape_scoped(wrapper)
                    .as_object()
                    .expect("iterator wrapper");
                vm.create_data_property(&mut object, name, method)
                    .map_err(CommittedValueError::JavaScript)?;
            }
            Ok(vm.escape_scoped(wrapper))
        })
    }

    /// Read one property off a value the way an ordinary `[[Get]]` would,
    /// running an accessor when the property is one.
    fn iterator_member(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        target: Value,
        name: &str,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let target_root = interp.scoped_value(scope, target);

            match interp.ordinary_get_value(
                stack,
                context,
                target,
                target,
                &VmPropertyKey::String(name),
                0,
            )? {
                VmGetOutcome::Value(value) => Ok(value),
                VmGetOutcome::InvokeGetter { getter } => interp
                    .run_callable_sync_rooted(
                        stack,
                        context,
                        &getter,
                        interp.escape_scoped(target_root),
                        SmallVec::new(),
                    )
                    .map_err(CommittedValueError::completed_call),
            }
        })
    }

    /// §27.1.4.4 AsyncFromSyncIteratorContinuation — settle on the step's
    /// value once it resolves, carrying the `done` read before the await.
    ///
    /// `close_on_rejection` runs the sync iterator's `return` when the
    /// awaited value rejects mid-iteration, the way an abrupt body
    /// completion would.
    fn async_from_sync_continuation(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        result: Value,
        sync_iterator: Value,
        close_on_rejection: bool,
    ) -> Result<Value, CommittedValueError> {
        // The `done` and `value` reads run getters and PromiseResolve runs
        // `then` lookups: the result and the iterator are parked for them.
        self.with_handle_scope(|vm, scope| {
            let entry = vm.scoped_value(scope, result);
            let sync_root = vm.scoped_value(scope, sync_iterator);
            let done = vm.iterator_member(stack, context, vm.escape_scoped(entry), "done")?;
            let done = done.to_boolean(&vm.gc_heap);
            let value = vm.iterator_member(stack, context, vm.escape_scoped(entry), "value")?;

            // PromiseResolve(%Promise%, value): a thenable is adopted, anything
            // else settles at once.
            //
            // Every value carried across the handler / capability allocations is
            // parked in the handle arena and re-read afterwards — a stack-local
            // `Value` "updated in place" through a shared reference is not a
            // root the optimizer has to honor.
            // §27.1.4.4 step 6 — an abrupt PromiseResolve (a poisoned
            // `constructor` / `then` on the step's value) closes the sync
            // iterator first when the wrapper still drives iteration, then the
            // original abrupt value rejects the capability (IteratorClose
            // preserves the incoming throw completion).
            let inner_value = match vm.promise_resolve_value(stack, context, value) {
                Ok(inner) => inner,
                Err(error) => {
                    // An escaping engine/control failure never starts observable
                    // IteratorClose or becomes a rejected promise completion.
                    if matches!(&error, CommittedValueError::Fatal(_)) {
                        return Err(error);
                    }
                    if close_on_rejection && !done {
                        let sync_iterator = vm.escape_scoped(sync_root);
                        vm.iterator_close_discarding_completion(stack, context, &sync_iterator)?;
                    }
                    return Err(error);
                }
            };
            let base = vm.scoped_value(scope, inner_value);
            let on_fulfilled = crate::native_function::native_value_with_static_captures_and_roots(
                &mut vm.gc_heap,
                "AsyncFromSyncIteratorContinuation",
                0,
                SmallVec::from_slice(&[Value::boolean(done)]),
                &mut |_visitor| {},
                move |ctx, args, captures| {
                    let done = captures
                        .first()
                        .and_then(|value| value.as_boolean())
                        .unwrap_or(false);
                    let value = args.first().copied().unwrap_or_else(Value::undefined);
                    iter_result_object(ctx, value, done)
                },
            )
            .map_err(VmError::from)
            .map_err(CommittedValueError::JavaScript)?;
            let on_fulfilled = vm.stamp_native_creation_realm(on_fulfilled);
            let fulfilled_root = vm.scoped_value(scope, on_fulfilled);

            let rejected_root = if close_on_rejection && !done {
                let sync_iterator = vm.escape_scoped(sync_root);
                let on_rejected =
                    crate::native_function::native_value_with_static_captures_and_roots(
                        &mut vm.gc_heap,
                        "AsyncFromSyncIteratorRejected",
                        0,
                        SmallVec::from_slice(&[sync_iterator]),
                        &mut |_visitor| {},
                        move |ctx, args, captures| {
                            let context = ctx.execution_context().cloned();
                            ctx.scope(|mut scope| {
                                let iterator = scope.value(
                                    captures.first().copied().unwrap_or_else(Value::undefined),
                                );
                                let reason = scope
                                    .value(args.first().copied().unwrap_or_else(Value::undefined));
                                let value = scope.raw(reason);
                                scope
                                    .context()
                                    .interp_mut()
                                    .set_pending_uncaught_throw(value);
                                let iterator = scope.raw(iterator);
                                scope.with_turn_parts(|interp, stack| {
                                    interp
                                        .iterator_close_discarding_completion(
                                            stack,
                                            context.as_ref(),
                                            &iterator,
                                        )
                                        .map_err(|error| {
                                            error.into_native(
                                                interp,
                                                "AsyncFromSyncIteratorRejected",
                                            )
                                        })
                                })?;
                                let reason = scope.raw(reason);
                                Err(scope
                                    .context()
                                    .throw_value("AsyncFromSyncIteratorRejected", reason))
                            })
                        },
                    )
                    .map_err(VmError::from)
                    .map_err(CommittedValueError::JavaScript)?;
                let on_rejected = vm.stamp_native_creation_realm(on_rejected);
                Some(vm.scoped_value(scope, on_rejected))
            } else {
                None
            };

            let capability =
                crate::promise_dispatch::PromiseBuilder::with_context(context.cloned())
                    .capability_stack_rooted(vm, stack, &mut [], &mut [])
                    .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
            let promise_root = vm.scoped_value(scope, capability.promise);
            let inner = vm
                .escape_scoped(base)
                .as_promise()
                .ok_or(VmError::InvalidOperand)
                .map_err(CommittedValueError::Fatal)?;
            let on_fulfilled = vm.escape_scoped(fulfilled_root);
            let on_rejected = rejected_root.map(|root| vm.escape_scoped(root));
            let outcome = vm
                .register_promise_reactions(
                    inner,
                    Some(on_fulfilled),
                    on_rejected,
                    capability,
                    context.cloned(),
                )
                .map_err(CommittedValueError::JavaScript)?;
            if let Some(job) = outcome.immediate_job {
                vm.microtasks.enqueue(job);
            }
            Ok(vm.escape_scoped(promise_root))
        })
    }
}

/// IfAbruptRejectPromise — every one of the adapter's methods answers with
/// a promise. Catchable source failures become rejections; completed terminal
/// failures leave before rejection materialization.
fn rejected_promise(
    ctx: &mut NativeCtx<'_>,
    context: Option<&ExecutionContext>,
    error: CommittedValueError,
    name: &'static str,
) -> Result<Value, NativeError> {
    let err = match error {
        CommittedValueError::Fatal(error) => {
            return Err(CommittedValueError::Fatal(error).into_native(ctx.interp_mut(), name));
        }
        CommittedValueError::JavaScript(error) => error,
    };
    let reason = ctx.with_turn_parts(|interp, stack| {
        interp
            .vm_error_to_throwable_with_stack_roots(context, stack, &err)
            .map_err(|error| crate::native_function::vm_to_native_error(interp, error, name))
    })?;
    reject_with(ctx, context, reason, name)
}

/// A promise already rejected with `reason`.
fn reject_with(
    ctx: &mut NativeCtx<'_>,
    context: Option<&ExecutionContext>,
    mut reason: Value,
    name: &'static str,
) -> Result<Value, NativeError> {
    ctx.with_turn_parts(|interp, stack| {
        crate::promise_dispatch::PromiseBuilder::with_context(context.cloned())
            .rejected_stack_rooted(interp, stack, reason, &mut [&mut reason], &mut [])
            .map(Value::promise)
            .map_err(|error| {
                CommittedValueError::JavaScript(VmError::from(error)).into_native(interp, name)
            })
    })
}

/// A `TypeError` instance, as a value.
fn type_error_value(ctx: &mut NativeCtx<'_>, message: &str) -> Result<Value, NativeError> {
    let message = message.to_string();
    ctx.with_turn_parts(|interp, stack| {
        interp
            .make_error_instance_with_stack_roots(
                stack,
                crate::error_classes::ErrorKind::TypeError,
                Some(message),
            )
            .map(Value::object)
            .map_err(|error| {
                crate::native_function::vm_to_native_error(interp, error, "AsyncFromSyncIterator")
            })
    })
}

/// `{ value, done }`, freshly allocated per step.
fn iter_result_object(
    ctx: &mut NativeCtx<'_>,
    value: Value,
    done: bool,
) -> Result<Value, NativeError> {
    ctx.scope(|mut scope| {
        let value = scope.value(value);
        let result = scope.object()?;
        scope.set(result, "value", value)?;
        let done = scope.boolean(done);
        scope.set(result, "done", done)?;
        Ok(scope.finish(result))
    })
}

/// §27.1.4.2.1 `%AsyncFromSyncIteratorPrototype%.next`.
fn step_next(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    captures: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let sync_iterator = captures.first().copied().expect("sync iterator capture");
    let argument = args.first().copied();
    step(
        ctx,
        sync_iterator,
        "next",
        captures.get(1).copied(),
        argument,
        true,
        |_, _, _| {
            // `next` is required: an iterator without one is not one.
            None
        },
    )
}

/// §27.1.4.2.2 `%AsyncFromSyncIteratorPrototype%.return`.
fn step_return(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    captures: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let sync_iterator = captures.first().copied().expect("sync iterator capture");
    let argument = args.first().copied();
    step(
        ctx,
        sync_iterator,
        "return",
        None,
        argument,
        false,
        |ctx, _, arg| {
            // A sync iterator with no `return` is already finished, and the
            // answer is still a promise.
            let context = ctx.execution_context().cloned();
            let mut record =
                match iter_result_object(ctx, arg.unwrap_or_else(Value::undefined), true) {
                    Ok(record) => record,
                    Err(err) => return Some(Err(err)),
                };
            Some(ctx.with_turn_parts(|interp, stack| {
                crate::promise_dispatch::PromiseBuilder::with_context(context)
                    .fulfilled_stack_rooted(interp, stack, record, &mut [&mut record], &mut [])
                    .map(Value::promise)
                    .map_err(|error| {
                        CommittedValueError::JavaScript(VmError::from(error))
                            .into_native(interp, "AsyncFromSyncIterator.return")
                    })
            }))
        },
    )
}

/// §27.1.4.2.3 `%AsyncFromSyncIteratorPrototype%.throw`.
fn step_throw(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    captures: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let sync_iterator = captures.first().copied().expect("sync iterator capture");
    let argument = args.first().copied();
    step(
        ctx,
        sync_iterator,
        "throw",
        None,
        argument,
        true,
        |ctx, sync_iterator, _arg| {
            // §27.1.4.2.3 — a sync iterator with no `throw` is closed, and the
            // caller learns that the protocol was not there, not what it tried
            // to throw. A THROWING close wins, though: IteratorClose step 6
            // returns its own abrupt completion (e.g. a poisoned `return`
            // getter), and that value rejects the promise instead of the
            // protocol TypeError.
            let context = ctx.execution_context().cloned();
            let close_error = ctx.with_turn_parts(|interp, stack| {
                match interp.iterator_close_sync(stack, context.as_ref(), &sync_iterator) {
                    Ok(()) => Ok(None),
                    Err(error @ CommittedValueError::Fatal(_)) => {
                        Err(error.into_native(interp, "AsyncFromSyncIterator.throw"))
                    }
                    Err(CommittedValueError::JavaScript(error)) => interp
                        .vm_error_to_throwable_with_stack_roots(context.as_ref(), stack, &error)
                        .map(Some)
                        .map_err(|error| {
                            crate::native_function::vm_to_native_error(
                                interp,
                                error,
                                "AsyncFromSyncIterator.throw",
                            )
                        }),
                }
            });
            let reason = match close_error {
                Err(error) => return Some(Err(error)),
                Ok(Some(reason)) => reason,
                Ok(None) => match type_error_value(ctx, "iterator has no 'throw' method") {
                    Ok(reason) => reason,
                    Err(error) => return Some(Err(error)),
                },
            };
            Some(reject_with(
                ctx,
                context.as_ref(),
                reason,
                "AsyncFromSyncIterator.throw",
            ))
        },
    )
}

/// Drive one step of the sync iterator and hand its result to the
/// continuation. `missing` supplies the answer when the sync iterator has
/// no such method.
fn step(
    ctx: &mut NativeCtx<'_>,
    sync_iterator: Value,
    name: &'static str,
    cached_method: Option<Value>,
    argument: Option<Value>,
    close_on_rejection: bool,
    missing: impl FnOnce(&mut NativeCtx<'_>, Value, Option<Value>) -> Option<Result<Value, NativeError>>,
) -> Result<Value, NativeError> {
    ctx.scope(|mut scope| {
        let iterator = scope.value(sync_iterator);
        let argument = argument.map(|value| scope.value(value));
        let ctx = scope.context();
        let context = ctx.execution_context().cloned();
        let method = match cached_method {
            // The sync record cached this method at adapter creation
            // (GetIteratorDirect); no per-step property read.
            Some(method) => Ok(method),
            None => ctx.with_turn_parts(|interp, stack| {
                let sync_iterator = interp.escape_scoped(iterator);
                interp.iterator_member(stack, context.as_ref(), sync_iterator, name)
            }),
        };
        let method = match method {
            Ok(method) => method,
            Err(err) => return rejected_promise(ctx, context.as_ref(), err, name),
        };
        if method.is_nullish() {
            let iterator = ctx.interp_mut().escape_scoped(iterator);
            let argument = argument.map(|root| ctx.interp_mut().escape_scoped(root));
            return match missing(ctx, iterator, argument) {
                Some(answer) => answer,
                None => {
                    let reason = type_error_value(ctx, "iterator has no 'next' method")?;
                    reject_with(ctx, context.as_ref(), reason, name)
                }
            };
        }

        let result = ctx.with_turn_parts(|interp, stack| {
            let mut args: SmallVec<[Value; 8]> = SmallVec::new();
            if let Some(root) = argument {
                args.push(interp.escape_scoped(root));
            }
            let sync_iterator = interp.escape_scoped(iterator);
            interp.run_callable_sync_rooted(stack, context.as_ref(), &method, sync_iterator, args)
        });
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                return rejected_promise(
                    ctx,
                    context.as_ref(),
                    CommittedValueError::completed_call(error),
                    name,
                );
            }
        };
        if !is_object_like(&result) {
            let reason = type_error_value(ctx, "iterator result is not an object")?;
            return reject_with(ctx, context.as_ref(), reason, name);
        }
        let outcome = ctx.with_turn_parts(|interp, stack| {
            let sync_iterator = interp.escape_scoped(iterator);
            interp.async_from_sync_continuation(
                stack,
                context.as_ref(),
                result,
                sync_iterator,
                close_on_rejection,
            )
        });
        match outcome {
            Ok(promise) => Ok(promise),
            Err(error @ CommittedValueError::Fatal(_)) => {
                Err(error.into_native(ctx.interp_mut(), name))
            }
            Err(CommittedValueError::JavaScript(error)) => rejected_promise(
                ctx,
                context.as_ref(),
                CommittedValueError::JavaScript(error),
                name,
            ),
        }
    })
}

/// Whether an iterator step answered with something that can carry
/// `value` / `done`.
fn is_object_like(value: &Value) -> bool {
    value.is_object_type() || value.is_proxy()
}
