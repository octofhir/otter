//! Iterator opcode helpers.
//!
//! Built-in iterator operations can run synchronously after the dispatch loop
//! gives user-defined iterator hooks a chance to push call frames.
//!
//! # Contents
//! - Built-in iterable wrapping for `GetIterator`.
//! - Shared sync and async iterator method lookup and close on rooted receivers.
//! - Frame dispatch and reentrant steps use one snapshot to distinguish
//!   built-ins, observable indexed reads, user calls and helper callbacks.
//! - All iterator helpers share reentry checks and completion cleanup.
//! - Chunks and windows share a buffer loop. Keyed zip retains the two
//!   traced arrays during object construction, regardless of input count.
//! - String stepping and bulk expansion preserve lone UTF-16 surrogates.
//! - Zip modes share one linear round and close in reverse input order.
//! - Record and intrinsic close classify the state once. FlatMap and Zip
//!   use the same abrupt completion rules for successive closes.
//! - Synchronous stepping for VM iterator handles.
//! - Full iterator stepping for user iterators and iterator-helper wrappers.
//!
//! # Invariants
//! - String expansion retains the source and every completed element until
//!   the last character allocation. Only copied UTF-16 units span that allocation.
//! - A closing zip roots its private input array before detaching the state.
//!   Reload that array after every callback, including a throwing return.
//! - Dispatch supplies verified registers and owns the successor PC.
//! - Iterator operations return resolved calls to their driver. Only the
//!   interpreter parks a continuation. Results enter a scope before GC.
//! - No callback value survives a source step in a snapshot. Reload the
//!   callable from traced state after stepping, release the body borrow before
//!   dispatch, and retain a filter candidate across its predicate.
//! - Iterator records are reloaded from scoped handles after every property
//!   lookup or callback that may move the young generation. The `chunks` /
//!   `windows` element buffer follows the same rule: it is read back from the
//!   state slot at every use and never carried across a step.
//! - Installing a child or swapping a chunk buffer records its barrier.
//!   Each cursor update takes only a scalar or no input.
//!   Iterator bodies live in old space. Their array fields can move.
//! - Full iterator steps distinguish source VM errors from completed native
//!   failures through the existing CommittedValueError owner. Explicitly
//!   completed child calls retain that disposition before recursive cleanup.
//! - Missing generator source, disposed creation realm, and invalid resume
//!   register/site metadata are structural terminal failures. They never restore
//!   an incoming IteratorClose throw or run subordinate JavaScript cleanup.
//! - Generator body completion is classified after its published dispatch
//!   finishes. Fresh iterator-result allocation retains the current JavaScript
//!   operation's local error domain.
//! - Own data iterator-result fields on an ordinary object require no
//!   collecting or observable operations. Other records share one rooted
//!   outcome across the ordered `done` and `value` reads.
//! - IteratorClose reloads the receiver after the getter. The synchronous
//!   caller validates the result directly and the async caller awaits it first.
//!
//! # See also
//! - [`crate::executable`]
//! - [`crate::IteratorState`]

#![forbid(unsafe_code)]

use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
mod close_completion;

use crate::activation_stack::ActivationStack;
use smallvec::SmallVec;

use crate::{
    CommittedValueError, ExecutionContext, GeneratorResumeKind, Interpreter, IteratorHandle,
    IteratorState, JsString, Value, VmError, VmPropertyKey, array,
    generator::{AsyncGeneratorState, GeneratorExit},
    is_callable,
    iterator_state::ArrayIterKind,
    read_register, step_iterator, symbol, write_register,
};

/// One step either completed or selected the record's cached next method.
/// Consume a call immediately, before any allocation or reentry.
pub(crate) enum IteratorStep {
    Complete(Value, bool),
    Call { method: Value, receiver: Value },
}

/// Discard a record's outgoing edges on completion or close.
pub(crate) fn exhaust(heap: &mut otter_gc::GcHeap, iter: IteratorHandle) {
    heap.edit_current(iter, (), |body, ()| body.exhaust());
}

/// Indexed iterators share one cursor update. A reentrant close can leave
/// the iterator exhausted, in which case the update is a no-op.
pub(crate) fn advance_index(heap: &mut otter_gc::GcHeap, iter: IteratorHandle) {
    heap.edit_current(iter, (), |state, ()| match &mut **state {
        IteratorState::Array { index, .. }
        | IteratorState::ArrayKey { index, .. }
        | IteratorState::ArrayEntry { index, .. }
        | IteratorState::ArrayLike { index, .. }
        | IteratorState::TypedArray { index, .. } => *index += 1,
        _ => {}
    });
}

/// §22.1.5.1 reads exactly one code point. The source may move while the
/// result is allocated, so return the next UTF-16 index alongside the value.
pub(crate) fn string_iterator_step(
    source: JsString,
    index: u32,
    heap: &mut otter_gc::GcHeap,
) -> Result<Option<(Value, u32)>, VmError> {
    let Some(high) = source.char_code_at(index, heap) else {
        return Ok(None);
    };
    let mut units = [high, 0];
    let width = if (0xd800..0xdc00).contains(&high)
        && let Some(low @ 0xdc00..=0xdfff) = source.char_code_at(index + 1, heap)
    {
        units[1] = low;
        2
    } else {
        1
    };
    let character = JsString::from_utf16_units(&units[..width], heap)?;
    Ok(Some((Value::string(character), index + width as u32)))
}

/// Which of a `Zip` helper's traced lists an append targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ZipList {
    /// Per-input iterator records.
    Inputs,
    /// `"longest"` padding values.
    Padding,
    /// `zipKeyed` result keys.
    Keys,
    /// Scratch values for the round being assembled.
    Results,
}

/// One dispatch decision. Consume it before any further safepoint.
/// Heap-only steps stay in the frame, user calls can push a new one.
enum IteratorStateSnapshot {
    Fast,
    Indexed(Value, usize, ArrayIterKind),
    ArrayLike(Value, usize, ArrayIterKind),
    User(Value, Value),
    RegExpString {
        matcher: Value,
        input: JsString,
        global: bool,
        full_unicode: bool,
        done: bool,
    },
    Generator(crate::generator::JsGenerator),
    Helper(HelperStep),
    Running,
}

/// Iterator records are tenured. Nursery arrays, callbacks and other
/// movable fields must be obtained from the current record after a call.
enum HelperStep {
    Callback(IteratorHandle),
    Take(IteratorHandle, u64),
    Drop(IteratorHandle, u64),
    Buffered {
        source: IteratorHandle,
        width: u32,
        sliding: bool,
        partial: bool,
    },
    Concat {
        inner: IteratorHandle,
        index: usize,
    },
    Zip {
        mode: crate::iterator_state::ZipMode,
        keyed: bool,
    },
}

fn set_helper_running(body: &mut crate::iterator_state::IteratorBody, active: bool) {
    match &mut **body {
        IteratorState::Map { running, .. }
        | IteratorState::Filter { running, .. }
        | IteratorState::FlatMap { running, .. }
        | IteratorState::Take { running, .. }
        | IteratorState::Drop { running, .. }
        | IteratorState::Chunks { running, .. }
        | IteratorState::Windows { running, .. }
        | IteratorState::Concat { running, .. } => *running = active,
        IteratorState::Zip {
            running, started, ..
        } => {
            *running = active;
            *started = true;
        }
        // A partial buffer has already been detached from its helper.
        _ => debug_assert!(!active),
    }
}

impl Interpreter {
    pub(crate) fn run_get_async_iterator_regs(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        top_idx: usize,
        dst: u16,
        src: u16,
    ) -> Result<(), CommittedValueError> {
        let value = read_register(&stack[top_idx], src).map_err(CommittedValueError::Fatal)?;
        let iterator = if value
            .as_generator()
            .is_some_and(|g| g.is_async(&self.gc_heap))
        {
            value
        } else {
            self.with_handle_scope(|vm, scope| {
                let receiver = vm.scoped_value(scope, value);
                let can_have_method = value.as_object().is_some()
                    || value.as_array().is_some()
                    || value.as_map().is_some()
                    || value.as_set().is_some()
                    || value.is_proxy();
                if can_have_method {
                    let method = vm.iterator_method(
                        stack,
                        context,
                        receiver,
                        symbol::WellKnown::AsyncIterator,
                    )?;
                    if !method.is_nullish() {
                        let produced =
                            vm.call_iterator_method(stack, Some(context), receiver, method)?;
                        if produced.as_object().is_none()
                            && produced.as_generator().is_none()
                            && produced.as_iterator().is_none()
                            && produced.as_array().is_none()
                            && !produced.is_proxy()
                        {
                            return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
                        }
                        return Ok(produced);
                    }
                }

                // §27.1.4: a missing async method uses a sync iterator whose
                // yielded values must each be awaited by the adapter.
                let method =
                    vm.iterator_method(stack, context, receiver, symbol::WellKnown::Iterator)?;
                let iterator = vm.call_iterator_method(stack, Some(context), receiver, method)?;
                if !iterator.is_object_type() && !iterator.is_proxy() {
                    return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
                }
                vm.create_async_from_sync_iterator(stack, context, iterator)
            })?
        };
        write_register(&mut stack[top_idx], dst, iterator).map_err(CommittedValueError::Fatal)
    }

    /// §7.4.2 GetIteratorDirect — wrap the object returned by
    /// `[@@iterator]()` into an iterator record, reading `next` exactly
    /// once and caching it unless it is the built-in step of a built-in
    /// iterator. Shared by the interpreter's
    /// frame-push resume path and the synchronous [`Self::get_iterator_full`]
    /// reentrant transition, so both tiers observe identical accessor and
    /// prototype effects.
    pub(crate) fn wrap_iterator_method_result(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        produced: Value,
        primordial: bool,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let produced_root = interp.scoped_value(scope, produced);

            // A built-in iterator whose `next` is proven built-in (or that
            // runtime-internal code steps intrinsically) is its own record.
            if produced.is_iterator()
                && (primordial && interp.plain_iterator_origin(produced).is_some()
                    || interp.builtin_next_proven(produced))
            {
                return Ok(interp.escape_scoped(produced_root));
            }
            if produced.is_generator()
                && (primordial || interp.proven_generator_next(interp.escape_scoped(produced_root)))
            {
                let produced = interp.escape_scoped(produced_root);
                let handle = produced
                    .as_generator()
                    .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
                let iter = interp
                    .alloc_stack_iterator(stack, IteratorState::Generator { handle })
                    .map_err(CommittedValueError::JavaScript)?;
                return Ok(Value::iterator(iter));
            }
            let produced = interp.escape_scoped(produced_root);
            // §7.4.3 step 2 — `[@@iterator]()` must return an Object.
            let iter_state = if produced.is_object_type() {
                // `next` is read ONCE here; later `IteratorNext` ticks must not
                // re-read it (observable via an accessor-defined `next`).
                let next_method = interp.get_scoped(
                    stack,
                    Some(context),
                    produced_root,
                    &VmPropertyKey::String("next"),
                )?;
                if interp.is_builtin_next(interp.escape_scoped(produced_root), next_method) {
                    return Ok(interp.escape_scoped(produced_root));
                }
                if let Some(handle) = interp.escape_scoped(produced_root).as_generator()
                    && interp.is_generator_next(next_method)
                {
                    IteratorState::Generator { handle }
                } else {
                    IteratorState::User {
                        iterator: interp.escape_scoped(produced_root),
                        next_method,
                    }
                }
            } else {
                return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
            };
            let iter = interp
                .alloc_stack_iterator(stack, iter_state)
                .map_err(CommittedValueError::JavaScript)?;
            Ok(Value::iterator(iter))
        })
    }

    /// Open a built-in record or return the already resolved method and
    /// receiver for the caller to invoke. No lookup repeats after reentry.
    pub(crate) fn prepare_iterator_record(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        top: usize,
        dst: u16,
        src: u16,
        primordial: bool,
    ) -> Result<Option<(Value, Value)>, CommittedValueError> {
        let fatal = CommittedValueError::Fatal;
        let value = read_register(&stack[top], src).map_err(fatal)?;
        if value.is_array() {
            // The array proof covers both @@iterator and next. A miss
            // requires the observable lookup, never a second proof.
            if self.fast_array_iterable(value, primordial) {
                // Installing prototype roles can move the source.
                let frame = &mut stack[top];
                let array = read_register(frame, src).map_err(fatal)?;
                write_register(frame, dst, array).map_err(fatal)?;
                write_register(frame, dst + 1, Value::number_i32(0)).map_err(fatal)?;
                return Ok(None);
            }
        } else if let Some(record) = self
            .unobservable_iterator_record(stack, value, primordial)
            .map_err(CommittedValueError::JavaScript)?
        {
            Self::write_iterator_record(&mut stack[top], dst, record)
                .map_err(CommittedValueError::Fatal)?;
            return Ok(None);
        }
        self.with_handle_scope(|vm, scope| {
            let value = read_register(&stack[top], src).map_err(CommittedValueError::Fatal)?;
            let receiver = vm.scoped_value(scope, value);
            let callee =
                vm.iterator_method(stack, context, receiver, symbol::WellKnown::Iterator)?;
            Ok(Some((callee, vm.escape_scoped(receiver))))
        })
    }

    /// A compiled activation completes the same lookup and wrapping synchronously.
    pub(crate) fn get_iterator_full(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        top: usize,
        dst: u16,
        src: u16,
    ) -> Result<(), CommittedValueError> {
        let primordial = self.frame_iterates_primordially(context, stack, top);
        if let Some((method, receiver)) =
            self.prepare_iterator_record(context, stack, top, dst, src, primordial)?
        {
            let result = self
                .run_callable_sync_rooted(stack, Some(context), &method, receiver, SmallVec::new())
                .map_err(CommittedValueError::completed_call)?;
            let record = self.wrap_iterator_method_result(context, stack, result, primordial)?;
            Self::write_iterator_record(&mut stack[top], dst, record)
                .map_err(CommittedValueError::Fatal)?;
        }
        Ok(())
    }

    /// GetMethod for either iterator symbol. A missing async method permits
    /// fallback. Any other non-callable value is a TypeError.
    fn iterator_method(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: crate::Local<'_>,
        symbol: symbol::WellKnown,
    ) -> Result<Value, CommittedValueError> {
        let key = VmPropertyKey::Symbol(self.well_known_symbols().get(symbol));
        let method = self.get_scoped(stack, Some(context), receiver, &key)?;
        let missing_async = symbol == symbol::WellKnown::AsyncIterator && method.is_nullish();
        if !(missing_async || is_callable(&method)) {
            return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
        }
        Ok(method)
    }

    /// Reload the receiver after observable property access, including
    /// getters that allocated or ran a collection.
    fn call_iterator_method(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        receiver: crate::Local<'_>,
        callee: Value,
    ) -> Result<Value, CommittedValueError> {
        self.run_callable_sync_rooted(
            stack,
            context,
            &callee,
            self.escape_scoped(receiver),
            SmallVec::new(),
        )
        .map_err(CommittedValueError::completed_call)
    }

    /// A failure from the source itself completes the helper directly.
    /// Failures inside the helper additionally close the outer source.
    fn step_callback_iterator(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        iter: IteratorHandle,
        source: IteratorHandle,
    ) -> Result<(Value, bool), CommittedValueError> {
        enum Action {
            Map,
            Filter,
            FlatMap,
        }
        let mut inner = self.gc_heap.read_payload(iter, |body| match &**body {
            IteratorState::FlatMap { inner, .. } => *inner,
            _ => IteratorHandle::null(),
        });
        let failure = loop {
            if !inner.is_null() {
                let active = std::mem::take(&mut inner);
                match self.iterator_next_full(context, stack, &active) {
                    Ok((value, false)) => return Ok((value, false)),
                    Ok((_, true)) => self.gc_heap.edit_current(iter, (), |body, ()| {
                        if let IteratorState::FlatMap { inner, .. } = &mut **body {
                            *inner = IteratorHandle::null();
                        }
                    }),
                    Err(err) => break err,
                }
            }
            let (input, done) = self.iterator_next_full(context, stack, &source)?;
            if done {
                return Ok((Value::undefined(), true));
            }
            // A user-defined next() may move the callable or exhaust this
            // helper. Never use a pre-step copy as a fallback.
            let next = self.gc_heap.edit_current(iter, (), |body, ()| {
                let (action, callback, counter) = match &mut **body {
                    IteratorState::Map {
                        mapper, counter, ..
                    } => (Action::Map, *mapper, counter),
                    IteratorState::Filter {
                        predicate, counter, ..
                    } => (Action::Filter, *predicate, counter),
                    IteratorState::FlatMap {
                        mapper, counter, ..
                    } => (Action::FlatMap, *mapper, counter),
                    _ => return None,
                };
                let index = Value::number_f64(*counter as f64);
                *counter += 1;
                Some((action, callback, index))
            });
            let Some((action, callback, index)) = next else {
                return Ok((Value::undefined(), true));
            };
            let mut invoke = |vm: &mut Self| {
                vm.run_callable_sync_rooted(
                    stack,
                    Some(context),
                    &callback,
                    Value::undefined(),
                    smallvec::smallvec![input, index],
                )
                .map_err(CommittedValueError::completed_call)
            };
            let result = if matches!(action, Action::Filter) {
                self.with_handle_scope(|vm, scope| {
                    let candidate = vm.scoped_value(scope, input);
                    invoke(vm).map(|keep| {
                        keep.to_boolean(&vm.gc_heap)
                            .then(|| vm.escape_scoped(candidate))
                    })
                })
            } else {
                invoke(self).map(Some)
            };
            let output = match result {
                Ok(Some(value)) => value,
                Ok(None) => continue,
                Err(err) => break err,
            };
            if !matches!(action, Action::FlatMap) {
                return Ok((output, false));
            }
            let child = match self.open_flat_map_inner(context, stack, iter, output) {
                Ok(child) => child,
                Err(err) => break err,
            };
            // Direct iterator returns and newly allocated records share the
            // same barrier, even when the callback supplied the child.
            self.gc_heap.store_with(iter, child, (), |body, child, ()| {
                if let IteratorState::FlatMap { inner, .. } = &mut **body {
                    *inner = child;
                }
            });
            inner = child;
        };
        if !matches!(failure, CommittedValueError::Fatal(_)) {
            exhaust(&mut self.gc_heap, iter);
            self.close_iterator_preserving_throw(stack, Some(context), &source)?;
        }
        Err(failure)
    }

    /// GetIteratorFlattenable. Keep the mapper result rooted until its
    /// iterator method returns, then root that receiver across the next getter.
    fn open_flat_map_inner(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        parent: IteratorHandle,
        mapped: Value,
    ) -> Result<IteratorHandle, CommittedValueError> {
        let invalid = |vm: &mut Self| {
            CommittedValueError::JavaScript(vm.err_type(
                ("Iterator.prototype.flatMap mapper return must be iterable".to_string()).into(),
            ))
        };
        let state = if let Some(array) = mapped.as_array() {
            IteratorState::Array {
                array,
                index: 0,
                origin: crate::BuiltinIteratorOrigin::Array,
            }
        } else {
            let opened = if mapped.is_set() || mapped.is_map() || mapped.is_object() {
                self.with_handle_scope(|vm, scope| {
                    let receiver = vm.scoped_value(scope, mapped);
                    let key = VmPropertyKey::Symbol(
                        vm.well_known_symbols().get(symbol::WellKnown::Iterator),
                    );
                    let method = vm.get_scoped(stack, Some(context), receiver, &key)?;
                    if method.is_nullish() {
                        Ok(vm.escape_scoped(receiver))
                    } else if vm.is_callable_runtime(&method) {
                        vm.call_iterator_method(stack, Some(context), receiver, method)
                    } else {
                        Err(invalid(vm))
                    }
                })?
            } else if mapped.is_iterator() || mapped.is_generator() {
                mapped
            } else {
                return Err(invalid(self));
            };
            if let Some(existing) = opened.as_iterator() {
                return Ok(existing);
            }
            if let Some(handle) = opened.as_generator() {
                IteratorState::Generator { handle }
            } else {
                self.with_handle_scope(|vm, scope| {
                    let receiver = vm.scoped_value(scope, opened);
                    let method = vm.get_scoped(
                        stack,
                        Some(context),
                        receiver,
                        &VmPropertyKey::String("next"),
                    )?;
                    if !vm.is_callable_runtime(&method) {
                        return Err(invalid(vm));
                    }
                    Ok(IteratorState::User {
                        iterator: vm.escape_scoped(receiver),
                        next_method: method,
                    })
                })?
            }
        };
        self.alloc_child_iterator(parent, state)
            .map_err(CommittedValueError::JavaScript)
    }

    /// Synchronously advance an iterator one step, with full
    /// interpreter access so user-iterator `next()` calls and
    /// helper-wrapper callbacks can run inline. Mirrors the
    /// fast-path [`step_iterator`] helper but also handles the
    /// `User` / `Map` / `Filter` / `Take` / `Drop` / `FlatMap`
    /// variants by driving callbacks through
    /// [`Self::run_callable_sync`].
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-iteratornext>
    /// - <https://tc39.es/proposal-iterator-helpers/>
    pub(crate) fn iterator_next_full(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        iter: &IteratorHandle,
    ) -> Result<(Value, bool), CommittedValueError> {
        match self.iterator_step(context, stack, iter)? {
            IteratorStep::Complete(value, done) => Ok((value, done)),
            IteratorStep::Call { method, receiver } => {
                let result = self
                    .run_callable_sync_rooted(
                        stack,
                        Some(context),
                        &method,
                        receiver,
                        SmallVec::new(),
                    )
                    .map_err(CommittedValueError::completed_call)?;
                self.finish_iterator_step(stack, context, *iter, result)
            }
        }
    }

    /// One §23.1.5.1 CreateArrayIterator step over a generic array-like.
    ///
    /// The receiver is anchored across every observable read: both the
    /// `length` coercion and the element [[Get]] can run user code and
    /// move the heap.
    fn array_like_iterator_step(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        iter: &IteratorHandle,
        object: Value,
        index: usize,
        kind: ArrayIterKind,
    ) -> Result<(Value, bool), CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let root = interp.scoped_value(scope, object);
            let receiver = object;
            let length = interp.load_property_value(context, stack, receiver, "length")?;
            let len = crate::coerce::to_length_or_throw(interp, stack, context, &length)?;
            if index >= len {
                exhaust(&mut interp.gc_heap, *iter);
                return Ok((Value::undefined(), true));
            }
            let receiver = interp.escape_scoped(root);
            interp.indexed_iterator_step(stack, context, *iter, receiver, index, kind)
        })
    }

    /// Advance before Get so a reentrant next observes the following index.
    fn indexed_iterator_step(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        iter: IteratorHandle,
        receiver: Value,
        index: usize,
        kind: ArrayIterKind,
    ) -> Result<(Value, bool), CommittedValueError> {
        advance_index(&mut self.gc_heap, iter);
        let index_value = Value::number_f64(index as f64);
        if matches!(kind, ArrayIterKind::Key) {
            return Ok((index_value, false));
        }
        let value = self.load_property_value(context, stack, receiver, &index.to_string())?;
        if matches!(kind, ArrayIterKind::Entry) {
            let pair = self
                .alloc_array_from_pending(&mut [index_value, value])
                .map_err(CommittedValueError::JavaScript)?;
            return Ok((Value::array(pair), false));
        }
        Ok((value, false))
    }

    fn iterator_step_snapshot(&self, iter: IteratorHandle) -> IteratorStateSnapshot {
        use IteratorStateSnapshot as Step;
        let indexed = |array, index, kind| {
            // A hole, sparse element or accessor needs an observable Get.
            if index < array::len(array, &self.gc_heap)
                && array::plain_dense_element(array, &self.gc_heap, index).is_none()
            {
                Step::Indexed(Value::array(array), index, kind)
            } else {
                Step::Fast
            }
        };
        let helper = |running: bool, action| {
            if running {
                Step::Running
            } else {
                Step::Helper(action)
            }
        };
        self.gc_heap.read_payload(iter, |state| match &**state {
            IteratorState::Array { array, index, .. } => {
                indexed(*array, *index, ArrayIterKind::Value)
            }
            IteratorState::ArrayEntry { array, index } => {
                indexed(*array, *index, ArrayIterKind::Entry)
            }
            IteratorState::ArrayLike {
                object,
                index,
                kind,
            } => Step::ArrayLike(*object, *index, *kind),
            IteratorState::User {
                iterator,
                next_method,
            } => Step::User(*iterator, *next_method),
            IteratorState::RegExpString {
                matcher,
                input,
                global,
                full_unicode,
                done,
            } => Step::RegExpString {
                matcher: *matcher,
                input: *input,
                global: *global,
                full_unicode: *full_unicode,
                done: *done,
            },
            IteratorState::Generator { handle } => Step::Generator(*handle),
            IteratorState::Map {
                source, running, ..
            }
            | IteratorState::Filter {
                source, running, ..
            }
            | IteratorState::FlatMap {
                source, running, ..
            } => helper(*running, HelperStep::Callback(*source)),
            IteratorState::Take {
                source,
                remaining,
                running,
            } => helper(*running, HelperStep::Take(*source, *remaining)),
            IteratorState::Drop {
                source,
                to_drop,
                running,
            } => helper(*running, HelperStep::Drop(*source, *to_drop)),
            IteratorState::Chunks {
                source,
                chunk_size,
                running,
                ..
            } => helper(
                *running,
                HelperStep::Buffered {
                    source: *source,
                    width: *chunk_size,
                    sliding: false,
                    partial: true,
                },
            ),
            IteratorState::Windows {
                source,
                window_size,
                allow_partial,
                running,
                ..
            } => helper(
                *running,
                HelperStep::Buffered {
                    source: *source,
                    width: *window_size,
                    sliding: true,
                    partial: *allow_partial,
                },
            ),
            IteratorState::Concat {
                inner,
                index,
                running,
                ..
            } => helper(
                *running,
                HelperStep::Concat {
                    inner: *inner,
                    index: *index,
                },
            ),
            IteratorState::Zip {
                mode,
                keyed,
                running,
                ..
            } => helper(
                *running,
                HelperStep::Zip {
                    mode: *mode,
                    keyed: *keyed,
                },
            ),
            IteratorState::ArrayKey { .. }
            | IteratorState::TypedArray { .. }
            | IteratorState::String { .. }
            | IteratorState::MapCollection { .. }
            | IteratorState::SetCollection { .. }
            | IteratorState::Exhausted { .. } => Step::Fast,
        })
    }

    pub(crate) fn iterator_step(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        iter: &IteratorHandle,
    ) -> Result<IteratorStep, CommittedValueError> {
        let (value, done) = match self.iterator_step_snapshot(*iter) {
            IteratorStateSnapshot::Fast => {
                step_iterator(*iter, &mut self.gc_heap).map_err(CommittedValueError::JavaScript)
            }
            IteratorStateSnapshot::Indexed(receiver, index, kind) => {
                self.indexed_iterator_step(stack, context, *iter, receiver, index, kind)
            }
            IteratorStateSnapshot::ArrayLike(object, index, kind) => {
                self.array_like_iterator_step(stack, context, iter, object, index, kind)
            }
            IteratorStateSnapshot::Generator(handle) => {
                let result = self.resume_generator(
                    stack,
                    Some(context),
                    &handle,
                    GeneratorResumeKind::Next(Value::undefined()),
                )?;
                let Some(record) = result.as_object() else {
                    return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
                };
                let (value, done) = self.iterator_result_parts(record);
                if done {
                    exhaust(&mut self.gc_heap, *iter);
                }
                Ok((value, done))
            }
            IteratorStateSnapshot::User(receiver, method) => {
                if !self.is_callable_runtime(&method) {
                    return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
                }
                return Ok(IteratorStep::Call { method, receiver });
            }
            IteratorStateSnapshot::RegExpString {
                matcher,
                input,
                global,
                full_unicode,
                done,
            } => {
                if done {
                    return Ok(IteratorStep::Complete(Value::undefined(), true));
                }
                let result = crate::regexp_prototype::regexp_string_iterator_next_runtime(
                    self,
                    stack,
                    context,
                    &matcher,
                    input,
                    global,
                    full_unicode,
                )?;
                if result.is_none() || !global {
                    self.gc_heap.edit_current(*iter, (), |state, ()| {
                        if let IteratorState::RegExpString { done, .. } = &mut **state {
                            *done = true;
                        }
                    });
                }
                Ok((result.unwrap_or_else(Value::undefined), result.is_none()))
            }
            IteratorStateSnapshot::Running => Err(CommittedValueError::JavaScript(
                self.err_type(("Iterator helper is already running".to_string()).into()),
            )),
            IteratorStateSnapshot::Helper(action) => {
                // GeneratorValidate spans source.next(), getters and callbacks.
                // Even abrupt completion must leave the helper exhausted.
                self.gc_heap.edit_current(*iter, true, set_helper_running);
                let step = self.advance_helper(context, stack, *iter, action);
                self.gc_heap.edit_current(
                    *iter,
                    matches!(step, Ok((_, false))),
                    |body, yielded| {
                        if yielded {
                            set_helper_running(body, false);
                        } else {
                            body.exhaust();
                        }
                    },
                );
                step
            }
        }?;
        Ok(IteratorStep::Complete(value, done))
    }

    fn advance_helper(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        iter: IteratorHandle,
        action: HelperStep,
    ) -> Result<(Value, bool), CommittedValueError> {
        let done = (Value::undefined(), true);
        match action {
            HelperStep::Callback(source) => {
                self.step_callback_iterator(context, stack, iter, source)
            }
            HelperStep::Take(source, 0) => {
                exhaust(&mut self.gc_heap, iter);
                self.iterator_close_value_sync(stack, Some(context), Value::iterator(source))?;
                Ok(done)
            }
            HelperStep::Take(source, _) => {
                let (value, finished) = self.iterator_next_full(context, stack, &source)?;
                if finished {
                    return Ok(done);
                }
                self.gc_heap.edit_current(iter, (), |body, ()| {
                    if let IteratorState::Take { remaining, .. } = &mut **body {
                        *remaining = remaining.saturating_sub(1);
                    }
                });
                Ok((value, false))
            }
            HelperStep::Drop(source, count) => {
                for _ in 0..count {
                    if self.iterator_next_full(context, stack, &source)?.1 {
                        return Ok(done);
                    }
                }
                if count != 0 {
                    self.gc_heap.edit_current(iter, (), |body, ()| {
                        if let IteratorState::Drop { to_drop, .. } = &mut **body {
                            *to_drop = 0;
                        }
                    });
                }
                let (value, finished) = self.iterator_next_full(context, stack, &source)?;
                Ok(if finished { done } else { (value, false) })
            }
            HelperStep::Buffered {
                source,
                width,
                sliding,
                partial,
            } => {
                loop {
                    let (value, finished) = self.iterator_next_full(context, stack, &source)?;
                    let Some(buffer) = self.iterator_helper_buffer(iter) else {
                        return Ok(done);
                    };
                    let len = array::len(buffer, &self.gc_heap);
                    if finished {
                        // A full window has already been yielded. A partial one
                        // is possible only if the source never reached width.
                        if !partial || len == 0 || len >= width as usize {
                            return Ok(done);
                        }
                        // No subsequent step needs this array. Transfer the final
                        // buffer directly, as previous windows were copied.
                        exhaust(&mut self.gc_heap, iter);
                        return Ok((Value::array(buffer), false));
                    }
                    if sliding && len >= width as usize {
                        let _evicted = array::dense_shift(buffer, &mut self.gc_heap);
                    }
                    self.append_iterator_value(iter, buffer, value)
                        .map_err(CommittedValueError::JavaScript)?;
                    let Some(buffer) = self.iterator_helper_buffer(iter) else {
                        return Ok(done);
                    };
                    if array::len(buffer, &self.gc_heap) < width as usize {
                        continue;
                    }
                    if sliding {
                        let window = self
                            .copy_iterator_buffer(buffer)
                            .map_err(CommittedValueError::JavaScript)?;
                        return Ok((window, false));
                    }
                    // The owner traces its old buffer across allocation. Swap and
                    // return the relocated buffer without saving a nursery handle.
                    return self.with_handle_scope(|vm, scope| {
                        let _owner = vm.scoped_value(scope, Value::iterator(iter));
                        let fresh = vm
                            .alloc_array_from_pending(&mut [])
                            .map_err(CommittedValueError::JavaScript)?;
                        Ok(vm.gc_heap.store_with(iter, fresh, (), |state, fresh, ()| {
                            match &mut **state {
                                IteratorState::Chunks { buffer, .. } => {
                                    (Value::array(std::mem::replace(buffer, fresh)), false)
                                }
                                _ => (Value::undefined(), true),
                            }
                        }))
                    });
                }
            }
            HelperStep::Concat {
                mut inner,
                mut index,
            } => loop {
                if !inner.is_null() {
                    let (v, done) = self.iterator_next_full(context, stack, &inner)?;
                    if !done {
                        return Ok((v, false));
                    }
                    self.gc_heap.edit_current(iter, (), |state, ()| {
                        if let IteratorState::Concat { inner: slot, .. } = &mut **state {
                            *slot = IteratorHandle::null();
                        }
                    });
                }
                // Open the next captured `(iterable, method)`
                // pair. The sources array is re-read every time:
                // driving the previous inner iterator can have
                // moved it.
                let Some(sources) = self.iterator_concat_sources(iter) else {
                    return Ok((Value::undefined(), true));
                };
                let slot = index.saturating_mul(2);
                if slot >= array::len(sources, &self.gc_heap) {
                    return Ok((Value::undefined(), true));
                }
                let iterable = array::get(sources, &self.gc_heap, slot);
                let method = array::get(sources, &self.gc_heap, slot + 1);
                index += 1;
                self.gc_heap.edit_current(iter, index, |state, index| {
                    if let IteratorState::Concat { index: slot, .. } = &mut **state {
                        *slot = index;
                    }
                });
                let opened = self
                    .run_callable_sync_rooted(
                        stack,
                        Some(context),
                        &method,
                        iterable,
                        SmallVec::new(),
                    )
                    .map_err(CommittedValueError::completed_call)?;
                // Built-in iterators are their own value family,
                // so "is an Object" is the primitive test, not
                // `as_object`.
                if crate::abstract_ops::is_primitive(&opened) {
                    return Err(CommittedValueError::JavaScript(
                        self.err_type(
                            ("Iterator.concat: iterator method did not return an object"
                                .to_string())
                            .into(),
                        ),
                    ));
                }
                // §7.4.4 GetIteratorDirect — `next` is cached
                // once per opened iterator.

                let state = self.with_handle_scope(|vm, scope| {
                    let receiver = vm.scoped_value(scope, opened);
                    let next = vm.get_scoped(
                        stack,
                        Some(context),
                        receiver,
                        &VmPropertyKey::String("next"),
                    )?;
                    Ok::<_, CommittedValueError>(IteratorState::User {
                        iterator: vm.escape_scoped(receiver),
                        next_method: next,
                    })
                })?;
                let child = self
                    .alloc_child_iterator(iter, state)
                    .map_err(CommittedValueError::JavaScript)?;
                self.gc_heap
                    .store_with(iter, child, (), |state, child, ()| {
                        if let IteratorState::Concat { inner, .. } = &mut **state {
                            *inner = child;
                        }
                    });
                inner = child;
            },
            HelperStep::Zip { mode, keyed } => {
                if !self.iterator_zip_step(stack, context, iter, mode)? {
                    return Ok(done);
                }
                let value = self
                    .iterator_zip_finish(iter, keyed)
                    .map_err(CommittedValueError::JavaScript)?;
                Ok((value, false))
            }
        }
    }

    /// Captured `(iterable, method)` pairs of an `Iterator.concat`
    /// sequence. Re-read from the traced state slot at every use for the
    /// same reason as [`Self::iterator_helper_buffer`].
    fn iterator_concat_sources(&self, iter: IteratorHandle) -> Option<array::JsArray> {
        self.gc_heap.read_payload(iter, |state| match &**state {
            IteratorState::Concat { sources, .. } => Some(*sources),
            _ => None,
        })
    }

    /// Which list a `Zip` helper is being filled into while it is built.
    pub(crate) fn zip_append(
        &mut self,
        iter: IteratorHandle,
        list: ZipList,
        value: Value,
    ) -> Result<(), VmError> {
        let Some(target) = self.zip_list(iter, list) else {
            return Ok(());
        };
        self.append_iterator_value(iter, target, value)
    }

    /// The iterator owns the source and its list. The array allocator
    /// independently traces its mutable receiver and pending element.
    fn append_iterator_value(
        &mut self,
        iter: IteratorHandle,
        target: array::JsArray,
        value: Value,
    ) -> Result<(), VmError> {
        self.with_handle_scope(|vm, scope| {
            let _owner = vm.scoped_value(scope, Value::iterator(iter));
            array::push(target, &mut vm.gc_heap, value)?;
            Ok(())
        })
    }

    /// Length of one of a `Zip` helper's traced lists.
    pub(crate) fn zip_list_len(&self, iter: IteratorHandle, list: ZipList) -> usize {
        self.zip_list(iter, list)
            .map_or(0, |array| array::len(array, &self.gc_heap))
    }

    /// One entry of a `Zip` helper's traced list.
    pub(crate) fn zip_list_entry(
        &self,
        iter: IteratorHandle,
        list: ZipList,
        index: usize,
    ) -> Value {
        self.zip_list(iter, list)
            .map_or(Value::undefined(), |array| {
                array::get(array, &self.gc_heap, index)
            })
    }

    fn zip_list(&self, iter: IteratorHandle, list: ZipList) -> Option<array::JsArray> {
        self.gc_heap.read_payload(iter, |state| match &**state {
            IteratorState::Zip {
                iters,
                padding,
                keys,
                results,
                ..
            } => Some(match list {
                ZipList::Inputs => *iters,
                ZipList::Padding => *padding,
                ZipList::Keys => *keys,
                ZipList::Results => *results,
            }),
            _ => None,
        })
    }

    /// Close every input a partially built `Zip` helper has collected.
    pub(crate) fn zip_close_inputs(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        iter: IteratorHandle,
    ) -> Result<(), CommittedValueError> {
        self.preserving_iterator_throw_completion(|vm| {
            vm.iterator_zip_close_all(stack, context, iter, false)
        })
    }

    /// IteratorCloseAll over one rooted private array. From suspended-start
    /// complete the helper before the first observable return. From a running
    /// step its guard prevents mutation of this list until cleanup finishes.
    fn iterator_zip_close_all(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        iter: IteratorHandle,
        detach: bool,
    ) -> Result<(), CommittedValueError> {
        let Some(inputs) = self.zip_list(iter, ZipList::Inputs) else {
            return Ok(());
        };
        self.with_handle_scope(|vm, scope| {
            let count = array::len(inputs, &vm.gc_heap);
            let open = vm.scoped_value(scope, Value::array(inputs));
            if detach {
                exhaust(&mut vm.gc_heap, iter);
            }
            let mut outcome = Ok(());
            for index in (0..count).rev() {
                let inputs = vm.escape_scoped(open).as_array().expect("zip inputs");
                let entry = array::get(inputs, &vm.gc_heap, index);
                if entry.is_null() || entry.is_undefined() {
                    continue;
                }
                vm.close_iterator_input(stack, context, entry, &mut outcome)?;
            }
            outcome
        })
    }

    /// Step each input at most once. Strict mode compares each completion
    /// with the first. In longest mode any yielded value keeps the round
    /// alive, without rescanning all inputs each time one finishes.
    fn iterator_zip_step(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        iter: IteratorHandle,
        mode: crate::iterator_state::ZipMode,
    ) -> Result<bool, CommittedValueError> {
        use crate::iterator_state::ZipMode;
        let count = self.zip_list_len(iter, ZipList::Inputs);
        let Some(results) = self.zip_list(iter, ZipList::Results) else {
            return Ok(false);
        };
        array::set_length(results, &mut self.gc_heap, 0)
            .map_err(VmError::from)
            .map_err(CommittedValueError::JavaScript)?;

        let mut produced = false;
        for index in 0..count {
            let entry = self.zip_list_entry(iter, ZipList::Inputs, index);
            let yielded = if entry.is_null() {
                // Only a longest-mode round can revisit a finished input.
                None
            } else {
                let Some(handle) = entry.as_iterator() else {
                    return Ok(false);
                };
                let stepped = self.iterator_next_full(context, stack, &handle);
                // The private input array is movable, so reload after next.
                let Some(inputs) = self.zip_list(iter, ZipList::Inputs) else {
                    return Ok(false);
                };
                match stepped {
                    Ok((value, false)) => Some(value),
                    completed => {
                        // A completed or throwing input must not be closed again.
                        let _stored = array::set(inputs, &mut self.gc_heap, index, Value::null());
                        if let Err(err) = completed {
                            if !matches!(&err, CommittedValueError::Fatal(_)) {
                                self.zip_close_inputs(stack, Some(context), iter)?;
                            }
                            return Err(err);
                        }
                        None
                    }
                }
            };
            if mode == ZipMode::Strict && index != 0 && produced != yielded.is_some() {
                let error = self.err_type(
                    ("Iterator.zip: inputs of unequal length in strict mode".to_string()).into(),
                );
                self.zip_close_inputs(stack, Some(context), iter)?;
                return Err(CommittedValueError::JavaScript(error));
            }
            let value = match yielded {
                Some(value) => {
                    produced = true;
                    value
                }
                None => match mode {
                    ZipMode::Shortest => {
                        self.iterator_zip_close_all(stack, Some(context), iter, false)?;
                        return Ok(false);
                    }
                    ZipMode::Strict => continue,
                    ZipMode::Longest if !produced && index + 1 == count => return Ok(false),
                    ZipMode::Longest => self.zip_list_entry(iter, ZipList::Padding, index),
                },
            };
            // Publish into the traced scratch list before driving another input.
            self.zip_append(iter, ZipList::Results, value)
                .map_err(CommittedValueError::JavaScript)?;
        }
        Ok(produced)
    }

    /// `finishResults` — an Array for `Iterator.zip`, an object keyed by
    /// the captured property keys for `Iterator.zipKeyed`.
    fn iterator_zip_finish(&mut self, iter: IteratorHandle, keyed: bool) -> Result<Value, VmError> {
        let Some(scratch) = self.zip_list(iter, ZipList::Results) else {
            return Ok(Value::undefined());
        };
        if !keyed {
            return self.copy_iterator_buffer(scratch);
        }
        let Some(keys) = self.zip_list(iter, ZipList::Keys) else {
            return Ok(Value::undefined());
        };
        // Root the two arrays once. Receiver growth can move either array
        // between definitions. Only the current pair is needed by the store.
        let count = array::len(keys, &self.gc_heap).min(array::len(scratch, &self.gc_heap));
        self.with_handle_scope(|interp, scope| {
            let keys = interp.scoped_value(scope, Value::array(keys));
            let results = interp.scoped_value(scope, Value::array(scratch));
            let object = interp.alloc_bare_object()?;
            let object = interp.scoped_value(scope, Value::object(object));
            for index in 0..count {
                let key = array::get(
                    interp.escape_scoped(keys).as_array().expect("keys"),
                    &interp.gc_heap,
                    index,
                );
                let value = array::get(
                    interp.escape_scoped(results).as_array().expect("results"),
                    &interp.gc_heap,
                    index,
                );
                let mut target = interp
                    .escape_scoped(object)
                    .as_object()
                    .ok_or(VmError::TypeMismatch)?;
                let descriptor = crate::object::PropertyDescriptor::data(value, true, true, true);
                let heap = &mut interp.gc_heap;
                if let Some(text) = key.as_string(heap) {
                    let text = text.to_lossy_string(heap);
                    crate::object::define_own_property_in_place(
                        &mut target,
                        heap,
                        &text,
                        descriptor,
                    )?;
                } else if let Some(symbol) = key.as_symbol(heap) {
                    crate::object::define_own_symbol_property(target, heap, symbol, descriptor)?;
                }
            }
            Ok(interp.escape_scoped(object))
        })
    }

    /// Current element buffer of a lazy `chunks` / `windows` helper.
    ///
    /// The buffer is a nursery array: any user callback driven between
    /// two uses can move it, and only the traced state slot is updated.
    /// Every use therefore re-reads it here instead of caching a handle.
    /// `None` means the helper is no longer collecting (a re-entrant
    /// close folded it to `Exhausted`).
    fn iterator_helper_buffer(&self, iter: IteratorHandle) -> Option<array::JsArray> {
        self.gc_heap.read_payload(iter, |state| match &**state {
            IteratorState::Chunks { buffer, .. } | IteratorState::Windows { buffer, .. } => {
                Some(*buffer)
            }
            _ => None,
        })
    }

    /// CreateArrayFromList over a helper's retained buffer — the copy is
    /// what the helper yields, so later slides cannot mutate a window a
    /// consumer already holds.
    fn copy_iterator_buffer(&mut self, buffer: array::JsArray) -> Result<Value, VmError> {
        let len = array::len(buffer, &self.gc_heap);
        let mut elements: Vec<Value> = (0..len)
            .map(|index| array::get(buffer, &self.gc_heap, index))
            .collect();
        self.alloc_array_from_pending(&mut elements)
            .map(Value::array)
    }

    pub(crate) fn get_iterator_sync(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        iterable: &Value,
    ) -> Result<(Value, Value), CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let iterable_root = interp.scoped_value(scope, *iterable);
            let iterator_sym = interp.well_known_symbols().get(symbol::WellKnown::Iterator);
            let method = interp.get_scoped(
                stack,
                Some(context),
                iterable_root,
                &VmPropertyKey::Symbol(iterator_sym),
            )?;
            interp.get_iterator_from_method_sync(
                stack,
                context,
                &interp.escape_scoped(iterable_root),
                &method,
            )
        })
    }

    /// §7.4.3 GetIteratorFromMethod — the caller already performed
    /// `GetMethod(obj, @@iterator)`, which the spec runs exactly once.
    pub(crate) fn get_iterator_from_method_sync(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        iterable: &Value,
        method: &Value,
    ) -> Result<(Value, Value), CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let iterable_root = interp.scoped_value(scope, *iterable);
            let method = *method;
            if method.is_undefined() || method.is_null() || !interp.is_callable_runtime(&method) {
                return Err(CommittedValueError::JavaScript(
                    interp.err_type(("iterator method is not callable".to_string()).into()),
                ));
            }
            let iterable = interp.escape_scoped(iterable_root);
            let iterator = interp
                .run_callable_sync_rooted(stack, Some(context), &method, iterable, SmallVec::new())
                .map_err(CommittedValueError::completed_call)?;
            if !(iterator.is_object()
                || iterator.is_proxy()
                || iterator.is_array()
                || iterator.is_iterator()
                || iterator.is_map()
                || iterator.is_set()
                || iterator.is_generator())
            {
                return Err(CommittedValueError::JavaScript(interp.err_type(
                    ("iterator method did not return an object".to_string()).into(),
                )));
            }
            let iterator_root = interp.scoped_value(scope, iterator);
            let next_method = interp.get_scoped(
                stack,
                Some(context),
                iterator_root,
                &VmPropertyKey::String("next"),
            )?;
            Ok((interp.escape_scoped(iterator_root), next_method))
        })
    }

    /// §7.4.6 IteratorStep — invoke `next` and read the result.
    ///
    /// Returns `Some(value)` when the iterator yielded a value,
    /// `None` when it signalled completion. Caller is responsible
    /// for tracking the IteratorRecord `[[Done]]` bit (it should
    /// flip to `true` on `None` or on any abrupt completion).
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-iteratorstep>
    /// - <https://tc39.es/ecma262/#sec-iteratornext>
    /// - <https://tc39.es/ecma262/#sec-iteratorvalue>
    pub(crate) fn iterator_step_sync(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        iterator: &Value,
        next_method: &Value,
    ) -> Result<Option<Value>, CommittedValueError> {
        let result = self
            .run_callable_sync_rooted(
                stack,
                Some(context),
                next_method,
                *iterator,
                SmallVec::new(),
            )
            .map_err(CommittedValueError::completed_call)?;
        if !result.is_object() && !result.is_proxy() {
            return Err(CommittedValueError::JavaScript(
                self.err_type(("iterator result is not an object".to_string()).into()),
            ));
        }
        iterator_step_read(self, stack, context, &result)
    }

    /// IteratorClose while preserving an incoming abrupt completion.
    /// Catchable cleanup failures are suppressed according to the caller's
    /// throw-completion domain. Structural/control or actual allocation
    /// failure escapes with its own provenance. The incoming exception and
    /// iterator are scoped roots throughout observable Get/Call.
    pub(crate) fn iterator_close_discarding_completion(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        iterator: &Value,
    ) -> Result<(), CommittedValueError> {
        self.close_record_preserving_throw(stack, context, *iterator, false)
    }

    fn close_record_preserving_throw(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        iterator: Value,
        primordial: bool,
    ) -> Result<(), CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let root = vm.scoped_value(scope, iterator);
            vm.preserving_iterator_throw_completion(|vm| {
                vm.iterator_close_record(stack, context, vm.escape_scoped(root), primordial)
            })
        })
    }

    /// Keep the first catchable error across an ordered sequence of closes.
    /// A terminal failure always stops the sequence, including during cleanup.
    fn close_iterator_input(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        input: Value,
        outcome: &mut Result<(), CommittedValueError>,
    ) -> Result<(), CommittedValueError> {
        if outcome.is_err() {
            return self.iterator_close_discarding_completion(stack, context, &input);
        }
        match self.iterator_close_value_sync(stack, context, input) {
            Err(error @ CommittedValueError::Fatal(_)) => Err(error),
            result => {
                *outcome = result;
                Ok(())
            }
        }
    }

    /// §7.4.8 IteratorClose — invoke `return` if present.
    ///
    /// The `completion` semantics are caller-owned: pass `Ok(())` to
    /// run the close because the surrounding loop finished
    /// successfully; on an abrupt completion the caller should
    /// use `iterator_close_discarding_completion`: catchable cleanup is
    /// suppressed while a completed terminal failure propagates with its own provenance.
    /// Local allocation/validation errors keep their source disposition.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-iteratorclose>
    pub(crate) fn iterator_close_sync(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        iterator: &Value,
    ) -> Result<(), CommittedValueError> {
        if let Some(result) = self.iterator_return_call(stack, context, *iterator)?
            && !result.is_object()
            && !result.is_proxy()
        {
            return Err(CommittedValueError::JavaScript(self.err_type(
                ("iterator `return` did not yield an object".to_string()).into(),
            )));
        }
        Ok(())
    }

    /// IteratorClose and AsyncIteratorClose share GetMethod and Call.
    /// A missing method leaves nothing to validate. Async callers await
    /// the result before testing whether it is an object.
    pub(crate) fn iterator_return_call(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        iterator: Value,
    ) -> Result<Option<Value>, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let receiver = interp.scoped_value(scope, iterator);
            let method =
                interp.get_scoped(stack, context, receiver, &VmPropertyKey::String("return"))?;
            if method.is_nullish() {
                return Ok(None);
            }
            if !interp.is_callable_runtime(&method) {
                return Err(CommittedValueError::JavaScript(interp.err_type(
                    ("iterator `return` is not callable".to_string()).into(),
                )));
            }
            interp
                .call_iterator_method(stack, context, receiver, method)
                .map(Some)
        })
    }

    /// Set an iterator record's `[[Done]]`: a later close is a no-op.
    pub(crate) fn iterator_mark_done(&mut self, iterator: Value) {
        if let Some(handle) = iterator.as_iterator() {
            exhaust(&mut self.gc_heap, handle);
        }
    }

    /// §7.4.11 IteratorClose(iterator, normal completion).
    pub(crate) fn iterator_close_value_sync(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        iterator: Value,
    ) -> Result<(), CommittedValueError> {
        self.iterator_close_record(stack, context, iterator, false)
    }

    /// `Op::IteratorClose`: a throw completion keeps its own value over the
    /// close's catchable failures.
    pub(crate) fn iterator_close_op(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        primordial: bool,
        iterator: Value,
        throw: bool,
    ) -> Result<(), CommittedValueError> {
        if !throw {
            return self.iterator_close_record(stack, Some(context), iterator, primordial);
        }
        self.close_record_preserving_throw(stack, Some(context), iterator, primordial)
    }

    /// An intrinsic `return` already performed the protocol lookup.
    pub(crate) fn close_iterator_state(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        iterator: Value,
    ) -> Result<(), CommittedValueError> {
        self.iterator_close_record(stack, context, iterator, true)
    }

    /// GetMethod is observable only for ordinary closes whose built-in
    /// `return` cannot be proven. A wrapper closes the underlying receiver.
    fn iterator_close_record(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        iterator: Value,
        primordial: bool,
    ) -> Result<(), CommittedValueError> {
        enum Close {
            User(Value),
            Generator(crate::generator::JsGenerator),
            Helper(IteratorHandle, IteratorHandle),
            Concat(IteratorHandle),
            Zip { started: bool },
            Running,
            Builtin,
            Done,
        }
        let Some(record) = iterator.as_iterator() else {
            return self.iterator_close_sync(stack, context, &iterator);
        };
        let action = self.gc_heap.read_payload(record, |state| match &**state {
            IteratorState::User { iterator, .. } => Close::User(*iterator),
            IteratorState::Generator { handle } => Close::Generator(*handle),
            IteratorState::Map { source, .. }
            | IteratorState::Filter { source, .. }
            | IteratorState::Take { source, .. }
            | IteratorState::Drop { source, .. }
            | IteratorState::Chunks { source, .. }
            | IteratorState::Windows { source, .. } => {
                Close::Helper(*source, IteratorHandle::null())
            }
            IteratorState::FlatMap { source, inner, .. } => Close::Helper(*source, *inner),
            IteratorState::Concat { running: true, .. }
            | IteratorState::Zip { running: true, .. } => Close::Running,
            IteratorState::Concat { inner, .. } => Close::Concat(*inner),
            IteratorState::Zip { started, .. } => Close::Zip { started: *started },
            IteratorState::Exhausted { .. } => Close::Done,
            _ => Close::Builtin,
        });
        if matches!(action, Close::Done) {
            return Ok(());
        }
        self.with_handle_scope(|vm, scope| {
            // While a proof or callback runs the tenured record keeps its
            // children alive. Only the User and Generator cases carry a
            // movable receiver, which they consume or root before any proof.
            let _owner = vm.scoped_value(scope, iterator);
            match action {
                Close::User(receiver) => {
                    vm.iterator_mark_done(iterator);
                    vm.iterator_close_sync(stack, context, &receiver)
                }
                Close::Generator(handle) => {
                    let generator = vm.scoped_value(scope, Value::generator(handle));
                    let observable =
                        !primordial && !vm.proven_generator_return(Value::generator(handle));
                    vm.iterator_mark_done(iterator);
                    let receiver = vm.escape_scoped(generator);
                    if observable {
                        return vm.iterator_close_sync(stack, context, &receiver);
                    }
                    let handle = receiver.as_generator().expect("rooted generator");
                    let (done, function_id) = handle.with_body(&vm.gc_heap, |body| {
                        (
                            body.done,
                            body.frame.as_ref().map(|frame| frame.header.function_id),
                        )
                    });
                    if done {
                        return Ok(());
                    }
                    let owner = match function_id {
                        Some(id) => vm.function_context(context, id),
                        None => context.cloned().ok_or(VmError::InvalidOperand),
                    }
                    .map_err(CommittedValueError::Fatal)?;
                    vm.resume_generator(
                        stack,
                        Some(&owner),
                        &handle,
                        GeneratorResumeKind::Return(Value::undefined()),
                    )?;
                    Ok(())
                }
                _ if !primordial && !vm.builtin_return_proven(iterator) => {
                    vm.iterator_close_sync(stack, context, &iterator)
                }
                Close::Helper(source, inner) => {
                    // Detach before forwarding. Keep the source rooted while
                    // closing an active FlatMap child, even if it throws.
                    vm.iterator_mark_done(iterator);
                    if inner.is_null() {
                        return vm.iterator_close_value_sync(
                            stack,
                            context,
                            Value::iterator(source),
                        );
                    }
                    let source = vm.scoped_value(scope, Value::iterator(source));
                    let mut outcome = Ok(());
                    vm.close_iterator_input(stack, context, Value::iterator(inner), &mut outcome)?;
                    vm.close_iterator_input(
                        stack,
                        context,
                        vm.escape_scoped(source),
                        &mut outcome,
                    )?;
                    outcome
                }
                // From suspended-start Zip detaches all inputs before the first
                // close. Otherwise a reentrant close must see a running helper.
                Close::Zip { started: false } => {
                    vm.iterator_zip_close_all(stack, context, record, true)
                }
                Close::Running => Err(CommittedValueError::JavaScript(
                    vm.err_type(("Iterator helper is already running".to_string()).into()),
                )),
                Close::Builtin | Close::Done => Ok(()),
                Close::Concat(_) | Close::Zip { started: true } => {
                    vm.gc_heap.edit_current(record, true, set_helper_running);
                    let result = match action {
                        Close::Concat(inner) if !inner.is_null() => {
                            vm.iterator_close_value_sync(stack, context, Value::iterator(inner))
                        }
                        Close::Concat(_) => Ok(()),
                        _ => vm.iterator_zip_close_all(stack, context, record, false),
                    };
                    vm.iterator_mark_done(iterator);
                    result
                }
            }
        })
    }

    /// Close a built-in iterator record for an incoming throw through the
    /// same scoped completion owner as ordinary iterators.
    pub(crate) fn close_iterator_preserving_throw(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        handle: &IteratorHandle,
    ) -> Result<(), CommittedValueError> {
        self.iterator_close_discarding_completion(stack, context, &Value::iterator(*handle))
    }

    /// `Op::SpreadAppend` — §13.2.4.1 ArrayAccumulation for one
    /// SpreadElement: append IteratorToList(GetIterator(iterable)) to the
    /// array in `array_reg`. A spread never closes its iterator.
    pub(crate) fn spread_append(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame_index: usize,
        array_reg: u16,
        iterable_reg: u16,
    ) -> Result<(), CommittedValueError> {
        let iterable =
            read_register(&stack[frame_index], iterable_reg).map_err(CommittedValueError::Fatal)?;
        let operands = |stack: &ActivationStack| -> Result<(Value, Value), CommittedValueError> {
            let frame = &stack[frame_index];
            Ok((
                read_register(frame, array_reg).map_err(CommittedValueError::Fatal)?,
                read_register(frame, iterable_reg).map_err(CommittedValueError::Fatal)?,
            ))
        };
        // A proven plain dense array copies straight across. Proving may
        // move both operands; their registers are roots.
        if iterable.is_array() && self.intrinsic_iterable(context, stack, iterable) {
            let (array, source) = operands(stack)?;
            let (Some(array), Some(source)) = (array.as_array(), source.as_array()) else {
                return Err(CommittedValueError::Fatal(VmError::InvalidOperand));
            };
            if self
                .with_allocation_roots(stack, |vm| {
                    array::append_plain_dense(array, source, &mut vm.gc_heap, &mut |_| {})
                })
                .map_err(|error| CommittedValueError::JavaScript(VmError::from(error)))?
            {
                return Ok(());
            }
        }
        let (_, iterable) = operands(stack)?;
        let mut values = self.iterator_to_list_sync(context, stack, &iterable)?;
        let array = read_register(&stack[frame_index], array_reg)
            .map_err(CommittedValueError::Fatal)?
            .as_array()
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        self.with_allocation_roots(stack, |vm| {
            let start = array::len(array, &vm.gc_heap);
            array::write_dense_range(array, &mut vm.gc_heap, start, &mut values)
                .map_err(|error| CommittedValueError::JavaScript(VmError::from(error)))?;
            Ok(())
        })
    }

    /// §7.4.13 IteratorToList(GetIterator(iterable, sync)).
    ///
    /// A built-in iterable or iterator whose protocol is proven unmodified
    /// (see [`crate::iteration_protocol`]), or a built-in iterable that
    /// runtime-internal code passed, is read directly; a generator and a
    /// built-in iterator stepped by its built-in `next` run their states.
    /// Everything else runs `GetIterator` + `IteratorStepValue`. Values
    /// collected across steps that can run code are parked in a handle
    /// scope. As the spec's IteratorToList, a throwing step propagates
    /// without closing the iterator.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-iteratortolist>
    pub(crate) fn iterator_to_list_sync(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        iterable: &Value,
    ) -> Result<Vec<Value>, CommittedValueError> {
        let (iterable, proven, self_iterator) = self.with_handle_scope(|interp, scope| {
            let root = interp.scoped_value(scope, *iterable);
            let proven = interp.intrinsic_iterable(context, stack, *iterable);
            let self_iterator = !proven && interp.proven_self_iterator(interp.escape_scoped(root));
            (interp.escape_scoped(root), proven, self_iterator)
        });
        if proven {
            if let Some(arr) = iterable.as_array() {
                // Bulk reads are exact only for a plain dense array: holes
                // resolve through the prototype and accessors run, so
                // anything else steps the built-in iterator below.
                let len = array::len(arr, &self.gc_heap);
                if let Some(values) = array::plain_dense_prefix_values(arr, &self.gc_heap, len) {
                    return Ok(values);
                }
            }
            if iterable.is_string() {
                return self.with_allocation_roots(stack, |vm| {
                    vm.with_handle_scope(|vm, scope| {
                        let source = vm.scoped_value(scope, iterable);
                        let mut characters = SmallVec::<[crate::Local; 16]>::new();
                        let mut index = 0;
                        loop {
                            let string = vm
                                .escape_scoped(source)
                                .as_string(&vm.gc_heap)
                                .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
                            let Some((value, next)) =
                                string_iterator_step(string, index, &mut vm.gc_heap)
                                    .map_err(CommittedValueError::JavaScript)?
                            else {
                                break;
                            };
                            characters.push(vm.scoped_value(scope, value));
                            index = next;
                        }
                        Ok(characters
                            .into_iter()
                            .map(|root| vm.escape_scoped(root))
                            .collect())
                    })
                });
            }
            if let Some(s) = iterable.as_set() {
                return Ok(crate::collections::set_values(s, &self.gc_heap));
            }
            if let Some(map) = iterable.as_map() {
                // Only the source and finished pairs need roots. No user
                // code runs during entry construction, so the insertion
                // cursor remains valid even when the backing table moves.
                let count = crate::collections::map_len(map, &self.gc_heap);
                return self.with_handle_scope(|vm, scope| {
                    let source = vm.scoped_value(scope, iterable);
                    let mut cursor = 0;
                    let mut out = Vec::with_capacity(count);
                    loop {
                        let map = vm
                            .escape_scoped(source)
                            .as_map()
                            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
                        let Some((key, value)) =
                            crate::collections::map_next(map, &vm.gc_heap, &mut cursor)
                        else {
                            break;
                        };
                        let entry = vm
                            .with_handle_scope(|vm, step| {
                                let key = vm.scoped_value(step, key);
                                let value = vm.scoped_value(step, value);
                                vm.scoped_array_from(step, &[key, value])
                                    .map(|entry| vm.escape_scoped(entry))
                            })
                            .map_err(CommittedValueError::JavaScript)?;
                        out.push(vm.scoped_value(scope, entry));
                    }
                    Ok(out
                        .into_iter()
                        .map(|entry| vm.escape_scoped(entry))
                        .collect())
                });
            }
        }
        self.with_handle_scope(|vm, scope| {
            let input = vm.scoped_value(scope, iterable);
            let mut values = SmallVec::<[crate::Local; 16]>::new();
            if iterable.is_generator()
                && (vm.caller_iterates_primordially(context, stack)
                    || vm.proven_generator_iterable(iterable))
            {
                loop {
                    let handle = vm
                        .escape_scoped(input)
                        .as_generator()
                        .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
                    let result = vm.resume_generator(
                        stack,
                        Some(context),
                        &handle,
                        GeneratorResumeKind::Next(Value::undefined()),
                    )?;
                    let Some(record) = result.as_object() else {
                        return Err(CommittedValueError::JavaScript(vm.err_type(
                            ("generator next did not return an object".to_string()).into(),
                        )));
                    };
                    let (value, done) = vm.iterator_result_parts(record);
                    if done {
                        break;
                    }
                    values.push(vm.scoped_value(scope, value));
                }
            } else {
                let iterable = vm.escape_scoped(input);
                let (record, next) = if proven {
                    let state =
                        crate::iteration_protocol::proven_iterator_state(iterable, &vm.gc_heap)
                            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
                    let handle = vm
                        .alloc_stack_iterator(stack, state)
                        .map_err(CommittedValueError::JavaScript)?;
                    (vm.scoped_value(scope, Value::iterator(handle)), None)
                } else if self_iterator {
                    (input, None)
                } else {
                    let (iterator, method) = vm.get_iterator_sync(stack, context, &iterable)?;
                    let next = (!vm.is_builtin_next(iterator, method))
                        .then(|| vm.scoped_value(scope, method));
                    (vm.scoped_value(scope, iterator), next)
                };
                loop {
                    let iterator = vm.escape_scoped(record);
                    let value = if let Some(method) = next {
                        let next = vm.escape_scoped(method);
                        let Some(value) =
                            vm.iterator_step_sync(stack, context, &iterator, &next)?
                        else {
                            break;
                        };
                        value
                    } else {
                        let handle = iterator
                            .as_iterator()
                            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
                        let (value, done) = vm.iterator_next_full(context, stack, &handle)?;
                        if done {
                            break;
                        }
                        value
                    };
                    values.push(vm.scoped_value(scope, value));
                }
            }
            Ok(values
                .into_iter()
                .map(|value| vm.escape_scoped(value))
                .collect())
        })
    }

    /// §27.6.3.8 AsyncGeneratorYield step 5 — `Set value to ? Await(value)`.
    ///
    /// A yielded thenable is adopted before the request settles, so
    /// `yield somePromise` hands the consumer what it resolves to; a plain
    /// value still costs the one tick the await takes. A rejection is
    /// delivered back into the body as a throw at the `yield`, which is
    /// where the `?` in that step leads.
    ///
    /// # Errors
    /// Returns the failure behind allocating the promise or its reactions.
    pub(crate) fn async_generator_yield_awaited(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        owner: &crate::generator::JsGenerator,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let owner_root = vm.scoped_value(scope, Value::generator(*owner));
            // Values carried across the two handler allocations are parked in
            // the handle arena and re-read afterwards — a stack-local `Value`
            // "updated in place" through a shared reference is not a root the
            // optimizer has to honor.
            let inner_value = vm.promise_resolve_value(stack, Some(context), value)?;
            let inner_root = vm.scoped_value(scope, inner_value);

            let owner_value = vm.escape_scoped(owner_root);
            let on_fulfilled =
                crate::native_function::native_value_with_captures_unchecked_with_roots(
                    &mut vm.gc_heap,
                    "AsyncGeneratorYield",
                    smallvec::smallvec![owner_value],
                    &mut |_visitor| {},
                    move |ctx, args, captures| {
                        let context = ctx.execution_context().cloned().ok_or_else(|| {
                            crate::native_function::vm_to_native_error(
                                ctx.interp_mut(),
                                VmError::InvalidOperand,
                                "AsyncGeneratorYield",
                            )
                        })?;
                        ctx.scope(|mut scope| {
                            let owner =
                                captures.first().ok_or(crate::NativeError::InvalidOperand)?;
                            let owner = scope.value(owner);
                            let value = scope.value(args.argument(0));
                            let current_owner = scope
                                .raw(owner)
                                .as_generator()
                                .ok_or(crate::NativeError::InvalidOperand)?;
                            let current_value = scope.raw(value);
                            scope.with_turn_parts(|interp, _| {
                                interp
                                    .async_generator_complete_step(
                                        Some(&context),
                                        &current_owner,
                                        Ok(current_value),
                                        false,
                                    )
                                    .map_err(|error| {
                                        crate::native_function::vm_to_native_error(
                                            interp,
                                            error,
                                            "AsyncGeneratorYield",
                                        )
                                    })
                            })?;
                            let current_owner = scope
                                .raw(owner)
                                .as_generator()
                                .ok_or(crate::NativeError::InvalidOperand)?;
                            scope.with_turn_parts(|interp, stack| {
                                interp
                                    .async_generator_resume_next(
                                        stack,
                                        Some(&context),
                                        &current_owner,
                                    )
                                    .map_err(|error| {
                                        error.into_native(interp, "AsyncGeneratorYield")
                                    })
                            })?;
                            Ok(Value::undefined())
                        })
                    },
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
            let on_fulfilled = vm.stamp_native_creation_realm(on_fulfilled);
            let fulfilled_root = vm.scoped_value(scope, on_fulfilled);
            let owner_value = vm.escape_scoped(owner_root);
            let on_rejected =
                crate::native_function::native_value_with_captures_unchecked_with_roots(
                    &mut vm.gc_heap,
                    "AsyncGeneratorYieldRejected",
                    smallvec::smallvec![owner_value],
                    &mut |_visitor| {},
                    move |ctx, args, captures| {
                        let context = ctx.execution_context().cloned().ok_or_else(|| {
                            crate::native_function::vm_to_native_error(
                                ctx.interp_mut(),
                                VmError::InvalidOperand,
                                "AsyncGeneratorYieldRejected",
                            )
                        })?;
                        ctx.scope(|mut scope| {
                            let owner =
                                captures.first().ok_or(crate::NativeError::InvalidOperand)?;
                            let owner = scope.value(owner);
                            let value = scope.value(args.argument(0));
                            let current_owner = scope
                                .raw(owner)
                                .as_generator()
                                .ok_or(crate::NativeError::InvalidOperand)?;
                            let current_value = scope.raw(value);
                            let reason =
                                scope.with_turn_parts(|interp, stack| {
                                    match interp.resume_generator(
                                        stack,
                                        Some(&context),
                                        &current_owner,
                                        crate::GeneratorResumeKind::Throw(current_value),
                                    ) {
                                        Ok(_) => Ok(None),
                                        Err(error @ CommittedValueError::Fatal(_)) => Err(error
                                            .into_native(interp, "AsyncGeneratorYieldRejected")),
                                        Err(CommittedValueError::JavaScript(error)) => interp
                                            .vm_error_to_throwable_with_stack_roots(
                                                Some(&context),
                                                stack,
                                                &error,
                                            )
                                            .map(Some)
                                            .map_err(|error| {
                                                crate::native_function::vm_to_native_error(
                                                    interp,
                                                    error,
                                                    "AsyncGeneratorYieldRejected",
                                                )
                                            }),
                                    }
                                })?;
                            if let Some(reason) = reason {
                                let reason = scope.value(reason);
                                let current_owner = scope
                                    .raw(owner)
                                    .as_generator()
                                    .ok_or(crate::NativeError::InvalidOperand)?;
                                let reason = scope.raw(reason);
                                scope.with_turn_parts(|interp, _| {
                                    interp
                                        .async_generator_complete_step(
                                            Some(&context),
                                            &current_owner,
                                            Err(reason),
                                            true,
                                        )
                                        .map_err(|error| {
                                            crate::native_function::vm_to_native_error(
                                                interp,
                                                error,
                                                "AsyncGeneratorYieldRejected",
                                            )
                                        })
                                })?;
                                let current_owner = scope
                                    .raw(owner)
                                    .as_generator()
                                    .ok_or(crate::NativeError::InvalidOperand)?;
                                scope.with_turn_parts(|interp, stack| {
                                    interp
                                        .async_generator_drain_done(
                                            stack,
                                            Some(&context),
                                            &current_owner,
                                        )
                                        .map_err(|error| {
                                            error.into_native(interp, "AsyncGeneratorYieldRejected")
                                        })
                                })?;
                            }
                            Ok(Value::undefined())
                        })
                    },
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
            let on_rejected = vm.stamp_native_creation_realm(on_rejected);
            let rejected_root = vm.scoped_value(scope, on_rejected);
            let capability = vm
                .pending_promise_on_stack(stack)
                .map(crate::PromiseCapability::bare)
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
            let inner = vm
                .escape_scoped(inner_root)
                .as_promise()
                .ok_or(VmError::InvalidOperand)
                .map_err(CommittedValueError::Fatal)?;
            let on_fulfilled = vm.escape_scoped(fulfilled_root);
            let on_rejected = vm.escape_scoped(rejected_root);
            vm.register_promise_reactions(
                inner,
                Some(on_fulfilled),
                Some(on_rejected),
                capability,
                Some(context.clone()),
            )
            .map_err(CommittedValueError::JavaScript)?;
            Ok(())
        })
    }

    /// Enqueue a request for an already brand-checked async generator.
    /// The source frame selects the promise realm until the body completes.
    pub(crate) fn generator_resume_request(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        g: crate::generator::JsGenerator,
        kind: GeneratorResumeKind,
    ) -> Result<Value, CommittedValueError> {
        let source_function = g.with_body(&self.gc_heap, |body| {
            debug_assert!(body.is_async);
            body.frame.as_ref().map(|frame| frame.header.function_id)
        });
        let source = match source_function {
            Some(function_id) => Some(
                self.function_context(context, function_id)
                    .map_err(CommittedValueError::Fatal)?,
            ),
            None => context.cloned(),
        };
        let context = source.as_ref();
        self.with_handle_scope(|vm, scope| {
            let receiver = vm.scoped_value(scope, Value::generator(g));
            let arg = match &kind {
                GeneratorResumeKind::Next(v)
                | GeneratorResumeKind::Return(v)
                | GeneratorResumeKind::Throw(v) => vm.scoped_value(scope, *v),
            };
            let result = vm
                .pending_promise_on_stack(stack)
                .map_err(|err| CommittedValueError::JavaScript(err.into()))?;
            let arg = vm.escape_scoped(arg);
            let kind = match kind {
                GeneratorResumeKind::Next(_) => GeneratorResumeKind::Next(arg),
                GeneratorResumeKind::Return(_) => GeneratorResumeKind::Return(arg),
                GeneratorResumeKind::Throw(_) => GeneratorResumeKind::Throw(arg),
            };
            let promise = vm.scoped_value(scope, Value::promise(result));
            let generator = vm
                .escape_scoped(receiver)
                .as_generator()
                .expect("rooted generator");
            // Only the queue front drives ResumeNext. Later requests wait
            // for the active request's settlement chain.
            if generator.enqueue_async_request(&mut vm.gc_heap, kind, result) == 1 {
                vm.async_generator_resume_next(stack, context, &generator)?;
            }
            Ok(vm.escape_scoped(promise))
        })
    }

    /// §27.6.3.5.2 AsyncGeneratorResumeNext — drive the front queued
    /// request when the generator is not executing or awaiting. `next` and
    /// `throw` resume the suspended body directly (a `throw` at
    /// suspended-start closes without resuming, and a done body answers
    /// from the queue); `return` routes through
    /// [`Self::async_generator_await_return`] so its value is awaited
    /// before anything resumes (§27.6.3.5.1).
    pub(crate) fn async_generator_resume_next(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        handle: &crate::generator::JsGenerator,
    ) -> Result<(), CommittedValueError> {
        use AsyncGeneratorState::{Completed, SuspendedStart, SuspendedYield};
        while let Some((state, resume)) = handle.next_async_resume(&self.gc_heap) {
            let completion = match resume {
                GeneratorResumeKind::Next(_) if state == Completed => Ok(Value::undefined()),
                GeneratorResumeKind::Throw(reason)
                    if matches!(state, Completed | SuspendedStart) =>
                {
                    if state == SuspendedStart {
                        handle.mark_done(&mut self.gc_heap);
                        handle.set_async_state(&mut self.gc_heap, Completed);
                    }
                    Err(reason)
                }
                GeneratorResumeKind::Return(value) => {
                    return self.async_generator_await_return(
                        stack,
                        context,
                        handle,
                        value,
                        state == SuspendedYield,
                    );
                }
                resume => {
                    return self
                        .resume_generator(stack, context, handle, resume)
                        .map(|_| ());
                }
            };
            self.async_generator_complete_step(context, handle, completion, true)
                .map_err(CommittedValueError::JavaScript)?;
        }
        Ok(())
    }

    /// §27.6.3.5.1 AsyncGeneratorAwaitReturn — await the front `return`
    /// request's value before delivering it. A fulfilled await resumes a
    /// suspended-yield body with a return completion (or settles the
    /// request when the body never ran / already finished); a rejection —
    /// including an abrupt `PromiseResolve` on a poisoned thenable —
    /// delivers a throw completion the same way.
    fn async_generator_await_return(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        handle: &crate::generator::JsGenerator,
        value: Value,
        resume_body: bool,
    ) -> Result<(), CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let owner_root = vm.scoped_value(scope, Value::generator(*handle));
            handle.set_async_state(&mut vm.gc_heap, AsyncGeneratorState::AwaitingReturn);
            let inner_value = match vm.promise_resolve_value(stack, context, value) {
                Ok(inner) => inner,
                Err(CommittedValueError::Fatal(error)) => {
                    return Err(CommittedValueError::Fatal(error));
                }
                Err(CommittedValueError::JavaScript(error)) => {
                    let reason = vm
                        .vm_error_to_throwable_with_stack_roots(context, stack, &error)
                        .map_err(CommittedValueError::Fatal)?;
                    return vm.async_generator_deliver_return_completion(
                        stack,
                        context,
                        &vm.escape_scoped(owner_root)
                            .as_generator()
                            .ok_or(VmError::InvalidOperand)
                            .map_err(CommittedValueError::Fatal)?,
                        resume_body,
                        Err(reason),
                    );
                }
            };
            let resume_body_value = Value::boolean(resume_body);
            // Values carried across the two handler allocations are parked in
            // the handle arena and re-read afterwards — a stack-local `Value`
            // "updated in place" through a shared reference is not a root the
            // optimizer has to honor.
            let inner_root = vm.scoped_value(scope, inner_value);
            let owner_value = vm.escape_scoped(owner_root);
            let on_fulfilled =
                crate::native_function::native_value_with_captures_unchecked_with_roots(
                    &mut vm.gc_heap,
                    "AsyncGeneratorAwaitReturnFulfilled",
                    smallvec::smallvec![owner_value, resume_body_value],
                    &mut |_visitor| {},
                    move |ctx, args, captures| {
                        let context = ctx.execution_context().cloned();
                        ctx.scope(|mut scope| {
                            let owner =
                                captures.first().ok_or(crate::NativeError::InvalidOperand)?;
                            let owner = scope.value(owner);
                            let value = scope.value(args.argument(0));
                            let resume_body =
                                captures.get(1).and_then(|value| value.as_boolean()) == Some(true);
                            let current_owner = scope
                                .raw(owner)
                                .as_generator()
                                .ok_or(crate::NativeError::InvalidOperand)?;
                            let value = scope.raw(value);
                            scope.with_turn_parts(|interp, stack| {
                                interp
                                    .async_generator_deliver_return_completion(
                                        stack,
                                        context.as_ref(),
                                        &current_owner,
                                        resume_body,
                                        Ok(value),
                                    )
                                    .map_err(|error| {
                                        error.into_native(
                                            interp,
                                            "AsyncGeneratorAwaitReturnFulfilled",
                                        )
                                    })
                            })?;
                            Ok(Value::undefined())
                        })
                    },
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
            let on_fulfilled = vm.stamp_native_creation_realm(on_fulfilled);
            let fulfilled_root = vm.scoped_value(scope, on_fulfilled);
            let owner_value = vm.escape_scoped(owner_root);
            let on_rejected =
                crate::native_function::native_value_with_captures_unchecked_with_roots(
                    &mut vm.gc_heap,
                    "AsyncGeneratorAwaitReturnRejected",
                    smallvec::smallvec![owner_value, resume_body_value],
                    &mut |_visitor| {},
                    move |ctx, args, captures| {
                        let context = ctx.execution_context().cloned();
                        ctx.scope(|mut scope| {
                            let owner =
                                captures.first().ok_or(crate::NativeError::InvalidOperand)?;
                            let owner = scope.value(owner);
                            let value = scope.value(args.argument(0));
                            let resume_body =
                                captures.get(1).and_then(|value| value.as_boolean()) == Some(true);
                            let current_owner = scope
                                .raw(owner)
                                .as_generator()
                                .ok_or(crate::NativeError::InvalidOperand)?;
                            let value = scope.raw(value);
                            scope.with_turn_parts(|interp, stack| {
                                interp
                                    .async_generator_deliver_return_completion(
                                        stack,
                                        context.as_ref(),
                                        &current_owner,
                                        resume_body,
                                        Err(value),
                                    )
                                    .map_err(|error| {
                                        error.into_native(
                                            interp,
                                            "AsyncGeneratorAwaitReturnRejected",
                                        )
                                    })
                            })?;
                            Ok(Value::undefined())
                        })
                    },
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
            let on_rejected = vm.stamp_native_creation_realm(on_rejected);
            let rejected_root = vm.scoped_value(scope, on_rejected);
            let capability = vm
                .pending_promise_on_stack(stack)
                .map(crate::PromiseCapability::bare)
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
            let inner = vm
                .escape_scoped(inner_root)
                .as_promise()
                .ok_or(VmError::InvalidOperand)
                .map_err(CommittedValueError::Fatal)?;
            let on_fulfilled = vm.escape_scoped(fulfilled_root);
            let on_rejected = vm.escape_scoped(rejected_root);
            vm.register_promise_reactions(
                inner,
                Some(on_fulfilled),
                Some(on_rejected),
                capability,
                context.cloned(),
            )
            .map_err(CommittedValueError::JavaScript)?;
            Ok(())
        })
    }

    /// Deliver an awaited `return` completion: a suspended-yield body is
    /// resumed with it (finally blocks run and may override); a body that
    /// never ran or already finished settles the front request directly.
    fn async_generator_deliver_return_completion(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        handle: &crate::generator::JsGenerator,
        resume_body: bool,
        completion: Result<Value, Value>,
    ) -> Result<(), CommittedValueError> {
        if resume_body && handle.with_body(&self.gc_heap, |body| body.frame.is_some() && !body.done)
        {
            handle.set_async_state(&mut self.gc_heap, AsyncGeneratorState::SuspendedYield);
            let kind = match completion {
                Ok(value) => crate::GeneratorResumeKind::Return(value),
                Err(reason) => crate::GeneratorResumeKind::Throw(reason),
            };
            return self
                .resume_generator(stack, context, handle, kind)
                .map(|_| ());
        }
        handle.mark_done(&mut self.gc_heap);
        handle.set_async_state(&mut self.gc_heap, AsyncGeneratorState::Completed);
        self.async_generator_complete_step(context, handle, completion, true)
            .map_err(CommittedValueError::JavaScript)?;
        self.async_generator_resume_next(stack, context, handle)
    }

    /// Complete the front async-generator request.
    pub(crate) fn async_generator_complete_step(
        &mut self,
        context: Option<&ExecutionContext>,
        handle: &crate::generator::JsGenerator,
        completion: Result<Value, Value>,
        done: bool,
    ) -> Result<(), VmError> {
        let Some(req) = handle.pop_async_request(&mut self.gc_heap) else {
            return Ok(());
        };
        self.with_handle_scope(|interp, scope| {
            let promise = interp.scoped_value(scope, Value::promise(req.promise));
            let jobs = match completion {
                Ok(value) => {
                    let record = interp.make_iterator_result(value, done)?;
                    interp
                        .escape_scoped(promise)
                        .as_promise()
                        .ok_or(VmError::InvalidOperand)?
                        .fulfill(&mut interp.gc_heap, record)
                }
                Err(reason) => req.promise.reject(&mut interp.gc_heap, reason),
            };
            interp.note_settle_rejection(&jobs, context);
            for job in jobs.jobs {
                interp.microtasks_mut().enqueue(job);
            }
            Ok(())
        })
    }

    /// Drain queued async-generator requests after the body is done.
    /// `next` answers `{undefined, true}`, `throw` rejects, and `return`
    /// awaits its value first (§27.6.3.5.1) — all through the shared
    /// resume-next walk.
    pub(crate) fn async_generator_drain_done(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        handle: &crate::generator::JsGenerator,
    ) -> Result<(), CommittedValueError> {
        handle.set_async_state(&mut self.gc_heap, AsyncGeneratorState::Completed);
        self.async_generator_resume_next(stack, context, handle)
    }

    /// Resume a generator object above a floor on the current activation stack
    /// until either an [`otter_bytecode::Op::Yield`] pauses it (returning
    /// `{value, done: false}`) or the body runs to completion (returning
    /// `{value: returnValue, done: true}`).
    ///
    /// `kind` selects the entry behaviour per §27.5.3. A body suspended at a
    /// yield receives the kind code and argument in the yield's registers
    /// and its compiled code continues, throws, or returns. A body that has
    /// not started discards a `next` argument, completes on `return`, and
    /// throws a `throw` reason without running.
    ///
    /// A completed body failure preserves the terminal disposition of its
    /// existing dispatch result. Source/realm and resume-register admission are
    /// structural terminal errors. Fresh `{value, done}` allocation remains a
    /// failure of the current JavaScript operation.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-generator.prototype.next>
    /// - <https://tc39.es/ecma262/#sec-generator.prototype.return>
    /// - <https://tc39.es/ecma262/#sec-generator.prototype.throw>
    pub fn resume_generator(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        handle: &crate::generator::JsGenerator,
        kind: GeneratorResumeKind,
    ) -> Result<Value, CommittedValueError> {
        let (source_function, done) = handle.with_body(&self.gc_heap, |body| {
            (
                body.frame.as_ref().map(|frame| frame.header.function_id),
                body.done,
            )
        });
        let Some(function_id) = source_function else {
            // §27.5.3.2 Reentry observes the executing generator but
            // must leave its outer activation running.
            if !done {
                return Err(CommittedValueError::JavaScript(
                    self.err_type(("Generator is already running".to_string()).into()),
                ));
            }
            // Completed (§27.5.3.3/.4): `next` yields {undefined, true},
            // `return` echoes its argument, `throw` re-raises.
            return match kind {
                GeneratorResumeKind::Next(_) => self
                    .make_iterator_result(Value::undefined(), true)
                    .map_err(CommittedValueError::JavaScript),
                GeneratorResumeKind::Return(arg) => self
                    .make_iterator_result(arg, true)
                    .map_err(CommittedValueError::JavaScript),
                GeneratorResumeKind::Throw(reason) => {
                    self.set_pending_uncaught_throw(reason);
                    Err(CommittedValueError::JavaScript(
                        self.err_uncaught((self.render_thrown(&reason)).into()),
                    ))
                }
            };
        };
        let source = self
            .function_context(context, function_id)
            .map_err(CommittedValueError::Fatal)?;
        let realm = self.function_realm_id(function_id);
        if !self.job_realm_is_live(realm) {
            return Err(CommittedValueError::Fatal(VmError::InvalidOperand));
        }
        if realm != self.active_realm_id {
            return self
                .with_host_realm_id(realm, |interp| {
                    Ok(interp.resume_generator(stack, Some(&source), handle, kind))
                })
                // The live-id admission above and this lookup have no
                // intervening callback/collection. The closure always
                // returns Ok(typed body result); an outer failure is malformed
                // realm metadata, not a source TypeError from the body.
                .map_err(|_| CommittedValueError::Fatal(VmError::InvalidOperand))?;
        }
        let context = &source;
        // Admission above read a frame and cannot invoke user code.
        let crate::generator::ResumeFrame {
            frame,
            cold,
            registers,
            is_async,
        } = handle
            .take_frame(&mut self.gc_heap)
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        // Only a request that dispatches needs a live cold slot.
        let mut frame = frame.into_prepared();
        // §27.5.3.7 — a frame parked on a yield receives every resume kind
        // as data (kind code + argument): the compiled code after the
        // suspension continues, throws the argument, or returns it through
        // its finally blocks and open iterators, and a `yield*` forwards it
        // to the inner iterator.
        if let Some((kind_dst, resume_dst)) = registers {
            let (code, arg) = match &kind {
                GeneratorResumeKind::Next(v) => (0, *v),
                GeneratorResumeKind::Throw(v) => (1, *v),
                GeneratorResumeKind::Return(v) => (2, *v),
            };
            frame
                .seed_register(kind_dst, Value::number_i32(code))
                .map_err(CommittedValueError::Fatal)?;
            frame
                .seed_register(resume_dst, arg)
                .map_err(CommittedValueError::Fatal)?;
        } else {
            // Suspended at the start (§27.5.3.3/.4): the body has not run, so
            // the value of a first `next()` is discarded, a `return` completes
            // without resuming, and a `throw` leaves the body at once.
            match &kind {
                GeneratorResumeKind::Next(_) => {}
                GeneratorResumeKind::Return(arg) => {
                    handle.mark_done(&mut self.gc_heap);
                    // An async generator answers through the request its caller
                    // queued, not through this return value — the caller was
                    // handed that request's promise and has already gone. The
                    // whole queue completes the way a finished body completes
                    // it: the front request with the value `return` carried,
                    // and every request behind it as done.
                    if is_async {
                        self.async_generator_complete_step(Some(context), handle, Ok(*arg), true)
                            .map_err(CommittedValueError::JavaScript)?;
                        self.async_generator_drain_done(stack, Some(context), handle)?;
                        return Ok(Value::undefined());
                    }
                    return self
                        .make_iterator_result(*arg, true)
                        .map_err(CommittedValueError::JavaScript);
                }
                GeneratorResumeKind::Throw(reason) => {
                    frame.resume = crate::prepared_call::ResumeInput::Throw(*reason);
                }
            }
        }
        if let Some(cold) = cold {
            self.prepared_attach_cold(&mut frame, *cold);
        }
        stack.push(frame);
        if is_async {
            handle.set_async_state(&mut self.gc_heap, AsyncGeneratorState::Executing);
        }
        self.finish_generator_dispatch(stack, context, handle, is_async)
    }

    /// Run the resumed generator frame to its next suspension or
    /// completion and shape the `.next()` result. Shared by the
    /// ordinary resume path and the §27.5.3.7 delegating resume.
    pub(crate) fn finish_generator_dispatch(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        handle: &crate::generator::JsGenerator,
        is_async: bool,
    ) -> Result<Value, CommittedValueError> {
        match self.execute_prepared_call(Some(context), stack) {
            Ok(value) => {
                match handle.finish_dispatch(&mut self.gc_heap) {
                    // Async yield settles the request inside Op::Yield.
                    GeneratorExit::Await => return Ok(Value::undefined()),
                    GeneratorExit::Yield { .. } if is_async => return Ok(Value::undefined()),
                    GeneratorExit::Yield {
                        value,
                        delegating: true,
                    } => return Ok(value),
                    GeneratorExit::Yield { value, .. } => {
                        return self
                            .make_iterator_result(value, false)
                            .map_err(CommittedValueError::JavaScript);
                    }
                    GeneratorExit::Complete => {}
                }
                if is_async {
                    self.async_generator_complete_step(Some(context), handle, Ok(value), true)
                        .map_err(CommittedValueError::JavaScript)?;
                    self.async_generator_drain_done(stack, Some(context), handle)?;
                    return Ok(Value::undefined());
                }
                self.make_iterator_result(value, true)
                    .map_err(CommittedValueError::JavaScript)
            }
            Err(err) => {
                handle.mark_done(&mut self.gc_heap);
                let error = CommittedValueError::completed_call(err);
                let CommittedValueError::JavaScript(err) = error else {
                    return Err(error);
                };
                if is_async {
                    let reason = self
                        .vm_error_to_throwable_with_stack_roots(Some(context), stack, &err)
                        .map_err(CommittedValueError::Fatal)?;
                    {
                        self.async_generator_complete_step(
                            Some(context),
                            handle,
                            Err(reason),
                            true,
                        )
                        .map_err(CommittedValueError::JavaScript)?;
                        self.async_generator_drain_done(stack, Some(context), handle)?;
                        return Ok(Value::undefined());
                    }
                }
                Err(CommittedValueError::JavaScript(err))
            }
        }
    }

    /// Both synchronous and resumed next calls use the same result protocol.
    pub(crate) fn finish_iterator_step(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        iter: IteratorHandle,
        result: Value,
    ) -> Result<(Value, bool), CommittedValueError> {
        if !result.is_object_type() {
            return Err(CommittedValueError::JavaScript(
                self.err_type("iterator result is not an object".into()),
            ));
        }
        if let Some(value) = iterator_step_read(self, stack, context, &result)? {
            return Ok((value, false));
        }
        exhaust(&mut self.gc_heap, iter);
        Ok((Value::undefined(), true))
    }
}

/// IteratorComplete followed by IteratorValue. A plain record with own data
/// fields completes without publishing a handle or calling JavaScript.
fn iterator_step_read(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: &ExecutionContext,
    result: &Value,
) -> Result<Option<Value>, CommittedValueError> {
    if let Some(object) = result.as_object()
        && !crate::object::state(object, interp.gc_heap()).is_opaque()
        && let crate::object::PropertyLookup::Data { value: done, .. } =
            interp.lookup_own_vm_property_key(object, &VmPropertyKey::String("done"))
    {
        if done.to_boolean(interp.gc_heap()) {
            return Ok(None);
        }
        if let crate::object::PropertyLookup::Data { value, .. } =
            interp.lookup_own_vm_property_key(object, &VmPropertyKey::String("value"))
        {
            return Ok(Some(value));
        }
    }
    interp.with_handle_scope(|interp, scope| {
        let result = interp.scoped_value(scope, *result);
        let done =
            interp.get_scoped(stack, Some(context), result, &VmPropertyKey::String("done"))?;
        if done.to_boolean(interp.gc_heap()) {
            return Ok(None);
        }
        let value = interp.get_scoped(
            stack,
            Some(context),
            result,
            &VmPropertyKey::String("value"),
        )?;
        Ok(Some(value))
    })
}
