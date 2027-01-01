//! Synchronous iteration into array literals and value lists.
//!
//! # Contents
//! - [Interpreter::spread_append] copies a dense source into the final array.
//! - [Interpreter::iterator_to_list_sync] returns owned values to built-ins.
//! - Both consume one protocol proof and the same observable fallback.
//! - [Interpreter::consume_iterator] scopes each item for Array.from and
//!   Object static methods, closing only on failures after a successful step.
//!
//! # Invariants
//! A bulk miss has no effects. Never repeat a proof or rescan a failed dense
//! prefix. Root each yielded value before another call. A failing step
//! propagates without closing the source.
//!
//! # See also
//! [crate::iteration_protocol] owns the proof for each realm.

#![forbid(unsafe_code)]

use super::{
    ActivationStack, CommittedValueError, DispatchFrame, ExecutionContext, GeneratorResumeKind,
    Interpreter, SmallVec, Value, VmError, array, read_register, string_iterator_step,
};
use CommittedValueError::{Fatal, JavaScript};

/// A user constructor may mutate next, so only the selected method can
/// cross construction. With no intervening code a proven record is ready.
pub(crate) enum IteratorSource<'s> {
    Record(crate::Local<'s>),
    Method {
        receiver: crate::Local<'s>,
        method: crate::Local<'s>,
    },
}

impl Interpreter {
    pub(crate) fn select_iterator<'s>(
        &mut self,
        scope: &'s crate::handles::HandleScope,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: crate::Local<'s>,
        construct: bool,
    ) -> Result<Option<IteratorSource<'s>>, CommittedValueError> {
        if !construct
            && let Some(record) = self
                .unobservable_iterator_record(stack, self.escape_scoped(receiver), false)
                .map_err(JavaScript)?
        {
            return Ok(Some(IteratorSource::Record(
                self.scoped_value(scope, record),
            )));
        }
        let symbol = self
            .well_known_symbols()
            .get(crate::symbol::WellKnown::Iterator);
        let method = self.get_scoped(
            stack,
            Some(context),
            receiver,
            &crate::VmPropertyKey::Symbol(symbol),
        )?;
        if method.is_nullish() {
            return Ok(None);
        }
        if !self.is_callable_runtime(&method) {
            return Err(JavaScript(
                self.err_type("iterator method is not callable".into()),
            ));
        }
        Ok(Some(IteratorSource::Method {
            receiver,
            method: self.scoped_value(scope, method),
        }))
    }

    /// A source method selected before construction must survive construction.
    /// IteratorStepValue failures propagate directly,
    /// while an abrupt consumer closes exactly once with the original throw.
    pub(crate) fn consume_iterator(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        source: IteratorSource<'_>,
        mut visit: impl for<'s> FnMut(
            &mut Self,
            &mut ActivationStack,
            &'s crate::handles::HandleScope,
            crate::Local<'s>,
            usize,
        ) -> Result<(), CommittedValueError>,
    ) -> Result<usize, CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let iterator = match source {
                IteratorSource::Record(record) => record,
                IteratorSource::Method { receiver, method } => {
                    let raw = vm.call_iterator_method(
                        stack,
                        Some(context),
                        receiver,
                        vm.escape_scoped(method),
                    )?;
                    let record = vm.wrap_iterator_method_result(context, stack, raw, false)?;
                    vm.scoped_value(scope, record)
                }
            };
            let mut index = 0;
            loop {
                let handle = vm
                    .escape_scoped(iterator)
                    .as_iterator()
                    .ok_or(Fatal(VmError::InvalidOperand))?;
                let (value, done) = vm.iterator_next_full(context, stack, &handle)?;
                if done {
                    return Ok(index);
                }
                let result = vm.with_handle_scope(|vm, item| {
                    let value = vm.scoped_value(item, value);
                    visit(vm, stack, item, value, index)
                });
                if let Err(error) = result {
                    if matches!(error, JavaScript(_)) {
                        vm.iterator_close_discarding_completion(
                            stack,
                            Some(context),
                            &vm.escape_scoped(iterator),
                        )?;
                    }
                    return Err(error);
                }
                index += 1;
            }
        })
    }

    /// `Op::SpreadAppend` — §13.2.4.1 ArrayAccumulation for one
    /// SpreadElement: append IteratorToList(GetIterator(iterable)) to the
    /// array in `array_reg`. A spread never closes its iterator.
    pub(crate) fn spread_append(
        &mut self,
        context: &ExecutionContext,
        active: &mut DispatchFrame<'_>,
        primordial: bool,
        array_reg: u16,
        iterable_reg: u16,
    ) -> Result<(), CommittedValueError> {
        let source =
            |active: &DispatchFrame<'_>| read_register(active.frame(), iterable_reg).map_err(Fatal);
        let destination = |active: &DispatchFrame<'_>| {
            read_register(active.frame(), array_reg)
                .map_err(Fatal)?
                .as_array()
                .ok_or(Fatal(VmError::InvalidOperand))
        };
        let proven = self.intrinsic_iteration(source(active)?, primordial);
        // Installing prototype roles may move both inputs. Reload them from
        // the frame. A failed bulk copy leaves both arrays untouched.
        let iterable = source(active)?;
        if proven
            && let Some(array) = iterable.as_array()
            && array::append_plain_dense(
                destination(active)?,
                array,
                &mut self.gc_heap,
                &mut |_| {},
            )
            .map_err(|error| JavaScript(error.into()))?
        {
            return Ok(());
        }
        let iterable = source(active)?;
        let mut values =
            self.collect_iterable(context, active.stack(), iterable, primordial, proven)?;
        let array = destination(active)?;
        let start = array::len(array, &self.gc_heap);
        array::write_dense_range(array, &mut self.gc_heap, start, &mut values)
            .map_err(|error| JavaScript(error.into()))?;
        Ok(())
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
        let primordial = self.caller_iterates_primordially(context, stack);
        let (iterable, proven) = self.with_handle_scope(|vm, scope| {
            let root = vm.scoped_value(scope, *iterable);
            let proven = vm.intrinsic_iteration(*iterable, primordial);
            (vm.escape_scoped(root), proven)
        });
        if proven
            && let Some(array) = iterable.as_array()
            && let Some(values) = array::plain_dense_prefix_values(
                array,
                &self.gc_heap,
                array::len(array, &self.gc_heap),
            )
        {
            return Ok(values);
        }
        self.collect_iterable(context, stack, iterable, primordial, proven)
    }

    /// The caller tried its dense destination once. A hole or accessor
    /// continues with a real iterator under the original protocol proof.
    fn collect_iterable(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        iterable: Value,
        primordial: bool,
        proven: bool,
    ) -> Result<Vec<Value>, CommittedValueError> {
        if proven {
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
            if iterable.is_generator() && (primordial || vm.proven_generator_iterable(iterable)) {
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
                } else if vm.proven_self_iterator(iterable) {
                    (input, None)
                } else {
                    let (iterator, method) =
                        vm.get_iterator_sync(stack, context, &vm.escape_scoped(input))?;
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
}
