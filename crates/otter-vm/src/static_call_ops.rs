//! Object operations and property descriptor handling.
//!
//! # Contents
//! - Enumeration, property copies and definitions.
//! - Literal data and class members use one definition algorithm on values.
//! - Object enumeration, assignment and rest share a single rooted own-key snapshot.
//! - Assign invokes setters. Rest and spread define own data properties.
//! - Scoped descriptor batches shared by Object.create and defineProperties.
//!
//! # Invariants
//! - String-only visitors skip symbols before descriptor traps.
//! - Result objects that remain live across iterator protocol calls, callback
//!   re-entry, coercion, or allocation are held in canonical scope handles;
//!   builders never continue mutating a copied pre-collection receiver.
//!
//! - Object descriptor batches collect every own enumerable String/Symbol
//!   descriptor before the first definition, with keys and payloads scoped.
//! - Object iterator consumers preserve typed step/close and completed
//!   callback failures. Local construction/coercion errors remain source
//!   failures; mixed ordinary Get retains its existing separate contract.
//!
//! # See also
//! - [`crate::executable`]

mod define_properties;

use crate::ValueWindow;
use crate::activation_stack::ActivationStack;
use crate::runtime_activation::CommittedValueError;

use crate::{
    ActiveFrameMut, ExecutionContext, Interpreter, Local, Value, VmError, VmPropertyKey, object,
};

impl Interpreter {
    /// `Op::CopyDataProperties` — §7.3.31 CopyDataProperties applied
    /// to `target` from `src`, skipping the property keys listed in the
    /// third operand (undefined, a single excluded key or a key array).
    /// Excluded keys are filtered BEFORE `[[GetOwnProperty]]`, so a Proxy
    /// source never sees a trap for them. No return value (the compiler
    /// discards it). Routes around any user shadow of `Object.assign`.
    pub(crate) fn copy_data_properties(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        target: Value,
        src: Value,
        excluded_value: Value,
    ) -> Result<(), CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let target = vm.scoped_value(scope, target);
            vm.copy_enumerable_properties(
                stack,
                context,
                target,
                src,
                CopyMode::Create(excluded_value),
            )
        })
    }

    /// `Op::DefineMember` — a data property (§10.2.8 DefineMethodProperty,
    /// §7.3.7 for a field) or one accessor half of a `get` / `set` definition
    /// (§15.4.5). The descriptor is built
    /// here from the definition, so no descriptor object is allocated or read.
    pub(crate) fn define_member(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        target: Value,
        key_value: Value,
        value: Value,
        definition: otter_bytecode::MemberDefinition,
    ) -> Result<(), CommittedValueError> {
        if !target.is_object_type() {
            return Err(CommittedValueError::Fatal(VmError::InvalidOperand));
        }
        if definition.kind == otter_bytecode::MemberKind::PrivateField {
            return self.initialize_private_field(context, stack, target, key_value, value);
        }
        self.with_handle_scope(|interp, scope| {
            let target = interp.scoped_value(scope, target);
            let value = interp.scoped_value(scope, value);
            let key = interp.to_property_key_sync(stack, context, key_value)?;
            let value = interp.escape_scoped(value);
            let mut descriptor = object::PartialPropertyDescriptor {
                enumerable: Some(definition.enumerable),
                configurable: Some(true),
                ..object::PartialPropertyDescriptor::default()
            };
            match definition.kind {
                otter_bytecode::MemberKind::Value => {
                    descriptor.value = Some(value);
                    descriptor.writable = Some(!definition.read_only);
                }
                otter_bytecode::MemberKind::Getter => descriptor.get = Some(value),
                otter_bytecode::MemberKind::Setter => descriptor.set = Some(value),
                otter_bytecode::MemberKind::PrivateField => unreachable!("handled at entry"),
            }
            let target = interp.escape_scoped(target);
            if !interp.define_own_property_value(stack, context, &target, &key, descriptor)? {
                return Err(CommittedValueError::JavaScript(
                    interp.err_type(("Cannot define property".to_string()).into()),
                ));
            }
            Ok(())
        })
    }

    /// Apply a property descriptor through the canonical activation.
    ///
    /// The source values and a symbol key stay in the handle arena while key
    /// coercion and descriptor getters can allocate or re-enter JavaScript.
    /// String keys are converted to owned text so no moving heap handle spans
    /// the descriptor conversion.
    pub(crate) fn run_define_own_property_active(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        frame: &mut ActiveFrameMut<'_>,
        target_reg: u16,
        key_reg: u16,
        descriptor_reg: u16,
    ) -> Result<(), CommittedValueError> {
        let target = frame.read(target_reg).map_err(CommittedValueError::Fatal)?;
        let key_value = frame.read(key_reg).map_err(CommittedValueError::Fatal)?;
        let desc_value = frame
            .read(descriptor_reg)
            .map_err(CommittedValueError::Fatal)?;
        self.define_property_or_throw(stack, context, target, key_value, desc_value)
            .map(|_| ())
    }

    /// §20.1.2.2 Object.create(O, Properties).
    ///
    /// Object.create and Object.defineProperties both use
    /// ObjectDefineProperties when a descriptor source is supplied.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-object.create>
    /// - <https://tc39.es/ecma262/#sec-topropertydescriptor>
    pub(crate) fn do_object_create_with_descriptors(
        &mut self,
        context: Option<&ExecutionContext>,
        stack: &mut ActivationStack,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        let proto = args.argument(0);
        if !proto.is_object_type() && !proto.is_null() {
            return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
        }
        // The prototype is part of the initial shape. Read the descriptor
        // source from the live argument window only after allocation.
        let obj = self
            .with_allocation_roots(stack, |vm| vm.alloc_object_with_prototype(proto))
            .map_err(CommittedValueError::JavaScript)?;
        if let Some(props_arg) = args.get(1)
            && !props_arg.is_undefined()
        {
            let context = context.ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
            return self.define_properties_from_source(
                stack,
                context,
                Value::object(obj),
                props_arg,
            );
        }
        Ok(Value::object(obj))
    }

    /// §20.1.2.3 Object.defineProperties(O, Properties).
    ///
    /// Routes through `evaluate_to_property_descriptor` (§6.2.5.5) so
    /// each descriptor source is read with full `[[Get]]` semantics
    /// — accessor getters observe, prototype chain walks. Accepts
    /// arbitrary object-typed descriptor sources (functions, arrays,
    /// regexps, …) since `Type(desc)` is the only spec restriction.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-object.defineproperties>
    pub(crate) fn do_object_define_properties(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        let target_value = args.argument(0);
        // §20.1.2.3 step 1 — `Type(O)` must be Object.
        if !target_value.is_object_type() {
            return Err(CommittedValueError::JavaScript(self.err_type(
                ("Object.defineProperties target must be an object".to_string()).into(),
            )));
        }
        self.define_properties_from_source(stack, context, target_value, args.argument(1))
    }

    /// §20.1.2.1 Object.assign(target, ...sources).
    ///
    /// 1. `target = ? ToObject(target)` — primitive targets coerce to
    ///    their wrapper objects per §7.1.18.
    /// 2. Copy each enumerable own string or symbol with Get and Set.
    ///    Skip nullish sources and throw on a rejected write.
    /// 3. Return the original boxed target.
    pub(crate) fn do_object_assign(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        let target = args.argument(0);
        if target.is_nullish() {
            return Err(CommittedValueError::JavaScript(
                self.err_type("Object.assign called on null or undefined".into()),
            ));
        }
        self.with_handle_scope(|vm, scope| {
            let target = if target.is_object_type() {
                target
            } else {
                vm.with_allocation_roots(stack, |vm| vm.box_primitive(target))
                    .map_err(CommittedValueError::JavaScript)?
            };
            let target = vm.scoped_value(scope, target);
            for source in args.iter().skip(1) {
                vm.copy_enumerable_properties(stack, context, target, source, CopyMode::Assign)?;
            }
            Ok(vm.escape_scoped(target))
        })
    }

    /// Object.assign uses Set. Rest and spread create own data properties,
    /// including "__proto__" and names with inherited setters.
    fn copy_enumerable_properties(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Local<'_>,
        source: Value,
        mode: CopyMode,
    ) -> Result<(), CommittedValueError> {
        if !source.is_object_type() && !source.is_string() {
            return Ok(());
        }
        self.with_handle_scope(|vm, scope| {
            let excluded = match mode {
                CopyMode::Assign => None,
                CopyMode::Create(keys) => Some(vm.scoped_value(scope, keys)),
            };
            let source = if source.is_string() {
                vm.box_primitive(source)
                    .map_err(CommittedValueError::JavaScript)?
            } else {
                source
            };
            let source = vm.scoped_value(scope, source);
            vm.visit_own_descriptors(
                scope,
                context,
                stack,
                source,
                |vm, key| {
                    excluded.is_none_or(|keys| !excluded_key(vm, vm.escape_scoped(keys), key))
                },
                |vm, stack, handle, property, desc| {
                    if !desc.enumerable() {
                        return Ok(());
                    }
                    let value = vm.get_scoped(stack, Some(context), source, &property)?;
                    if excluded.is_none() {
                        let key = vm.property_key_after_call(&property, handle)?;
                        return vm.assign_property(
                            context,
                            stack,
                            vm.escape_scoped(target),
                            &key,
                            value,
                            true,
                        );
                    }
                    vm.with_handle_scope(|vm, item| {
                        let value = vm.scoped_value(item, value);
                        let flags = object::PropertyFlags::data_default();
                        if let Some(name) = property.string_name() {
                            vm.scoped_define_data(item, target, name, value, flags)
                        } else {
                            vm.scoped_define_symbol(item, target, handle, value, flags)
                        }
                    })
                    .map_err(CommittedValueError::JavaScript)
                },
            )
        })
    }

    pub(crate) fn object_keys(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        target: Value,
    ) -> Result<Value, CommittedValueError> {
        let names = if let Some(s) = target.as_string(&self.gc_heap) {
            (0..s.len()).map(|i| i.to_string()).collect()
        } else if target.is_object_type() {
            self.enumerable_own_string_keys(stack, context, target)?
        } else {
            Vec::new()
        };
        self.scoped_key_strings(&names)
            .map_err(CommittedValueError::JavaScript)
    }

    pub(crate) fn object_enumerable_values(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        target: Value,
        entries: bool,
    ) -> Result<Value, CommittedValueError> {
        if let Some(s) = target.as_string(&self.gc_heap) {
            let units = s.to_utf16_vec(&self.gc_heap);
            if !entries {
                return self
                    .scoped_code_unit_strings(&units)
                    .map_err(CommittedValueError::JavaScript);
            }
            return self
                .with_handle_scope(|vm, scope| {
                    let result = vm.scoped_array(scope, units.len())?;
                    for (i, unit) in units.into_iter().enumerate() {
                        vm.with_handle_scope(|vm, pair| {
                            let key = vm.scoped_key_string(pair, &i.to_string())?;
                            let ch = crate::string::JsString::from_utf16_units(
                                &[unit],
                                vm.gc_heap_mut(),
                            )?;
                            let value = vm.scoped_value(pair, Value::string(ch));
                            let item = vm.scoped_array_from(pair, &[key, value])?;
                            vm.scoped_set_index(pair, result, i, item)
                        })?;
                    }
                    Ok(vm.escape_scoped(result))
                })
                .map_err(CommittedValueError::JavaScript);
        }
        self.with_handle_scope(|vm, scope| {
            let target = vm.scoped_value(scope, target);
            let array = vm
                .scoped_array(scope, 0)
                .map_err(CommittedValueError::JavaScript)?;
            vm.visit_own_descriptors(
                scope,
                context,
                stack,
                target,
                |_, key| key.is_string(),
                |vm, stack, key, property, desc| {
                    if !desc.enumerable() {
                        return Ok(());
                    }
                    let value = vm.get_scoped(stack, Some(context), target, &property)?;
                    let value = if entries {
                        vm.with_handle_scope(|vm, pair_scope| {
                            let value = vm.scoped_value(pair_scope, value);
                            vm.scoped_array_from(pair_scope, &[key, value])
                                .map(|p| vm.escape_scoped(p))
                        })
                        .map_err(CommittedValueError::JavaScript)?
                    } else {
                        value
                    };
                    let result = vm
                        .escape_scoped(array)
                        .as_array()
                        .expect("result is an array");
                    crate::array::push(result, vm.gc_heap_mut(), value)
                        .map_err(|err| CommittedValueError::JavaScript(err.into()))?;
                    Ok(())
                },
            )?;
            Ok(vm.escape_scoped(array))
        })
    }

    pub(crate) fn object_descriptors(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        target: Value,
    ) -> Result<Value, CommittedValueError> {
        let target = if target.is_string() {
            self.box_primitive(target)
                .map_err(CommittedValueError::JavaScript)?
        } else {
            target
        };
        self.with_handle_scope(|vm, scope| {
            let target = vm.scoped_value(scope, target);
            let result = vm
                .scoped_object(scope)
                .map_err(CommittedValueError::JavaScript)?;
            vm.visit_own_descriptors(
                scope,
                context,
                stack,
                target,
                |_, _| true,
                |vm, _, key, property, desc| {
                    vm.with_handle_scope(|vm, item| {
                        let desc = vm.scoped_descriptor_object(item, &desc)?;
                        let flags = object::PropertyFlags::data_default();
                        if let Some(name) = property.string_name() {
                            vm.scoped_define_data(item, result, name, desc, flags)
                        } else {
                            vm.scoped_define_symbol(item, result, key, desc, flags)
                        }
                    })
                    .map_err(CommittedValueError::JavaScript)
                },
            )?;
            Ok(vm.escape_scoped(result))
        })
    }

    pub(crate) fn object_own_keys(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        target: Value,
        symbols: bool,
    ) -> Result<Value, CommittedValueError> {
        if !symbols && let Some(s) = target.as_string(&self.gc_heap) {
            let mut names: Vec<_> = (0..s.len()).map(|index| index.to_string()).collect();
            names.push("length".to_owned());
            return self
                .scoped_key_strings(&names)
                .map_err(CommittedValueError::JavaScript);
        }
        let keys = if !target.is_object_type() {
            Vec::new()
        } else if symbols
            && let Some(bag) = crate::object_internal_ops::byte_view_expando(&target, &self.gc_heap)
        {
            // Element indices of byte views cannot be symbols.
            match bag {
                Some(bag) => object::with_properties(bag, &self.gc_heap, |p| {
                    p.symbol_keys()
                        .filter(|s| !s.is_private_name())
                        .map(Value::symbol)
                        .collect()
                }),
                None => Vec::new(),
            }
        } else {
            let mut keys = self.own_property_keys_value(stack, context, &target)?;
            keys.retain(|key| key.is_symbol() == symbols);
            keys
        };
        self.alloc_stack_array(stack, keys)
            .map(Value::array)
            .map_err(CommittedValueError::JavaScript)
    }

    pub(crate) fn object_from_entries(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        iter: Value,
    ) -> Result<Value, CommittedValueError> {
        // §20.1.2.7 Object.fromEntries(iterable). Spec iterator
        // protocol with IteratorClose on abrupt completion per
        // the AddEntriesFromIterable analogue used in step 4.
        // <https://tc39.es/ecma262/#sec-object.fromentries>
        if iter.is_nullish() {
            return Err(CommittedValueError::JavaScript(self.err_type(
                ("Object.fromEntries: iterable must not be null or undefined".to_string()).into(),
            )));
        }
        self.with_handle_scope(|interp, scope| {
            let iterable = interp.scoped_value(scope, iter);
            // §20.1.2.7 step 2 — OrdinaryObjectCreate(%Object.prototype%).
            let result = interp
                .scoped_object(scope)
                .map_err(CommittedValueError::JavaScript)?;
            let (iterator, next_method) =
                interp.get_iterator_sync(stack, context, &interp.escape_scoped(iterable))?;
            let iterator = interp.scoped_value(scope, iterator);
            let next_method = interp.scoped_value(scope, next_method);

            loop {
                let has_entry = interp.with_handle_scope(
                    |interp, item_scope| -> Result<bool, CommittedValueError> {
                        // IteratorStepValue abrupt completions propagate directly:
                        // IteratorClose is reserved for abrupt work performed after a
                        // successful step by AddEntriesFromIterable.
                        let stepped = interp.iterator_step_sync(
                            stack,
                            context,
                            &interp.escape_scoped(iterator),
                            &interp.escape_scoped(next_method),
                        )?;
                        let Some(entry) = stepped else {
                            return Ok(false);
                        };
                        let entry = interp.scoped_value(item_scope, entry);

                        if !interp.escape_scoped(entry).is_object_type() {
                            let err = interp.err_type(
                                ("Object.fromEntries: iterator value is not an entry object"
                                    .to_string())
                                .into(),
                            );
                            return close_scoped_iterator_preserving_abrupt(
                                interp,
                                item_scope,
                                stack,
                                context,
                                iterator,
                                CommittedValueError::JavaScript(err),
                            );
                        }

                        let key = match interp.get_scoped(
                            stack,
                            Some(context),
                            entry,
                            &VmPropertyKey::String("0"),
                        ) {
                            Ok(key) => interp.scoped_value(item_scope, key),
                            Err(err) => {
                                return close_scoped_iterator_preserving_abrupt(
                                    interp, item_scope, stack, context, iterator, err,
                                );
                            }
                        };
                        let value = match interp.get_scoped(
                            stack,
                            Some(context),
                            entry,
                            &VmPropertyKey::String("1"),
                        ) {
                            Ok(value) => interp.scoped_value(item_scope, value),
                            Err(err) => {
                                return close_scoped_iterator_preserving_abrupt(
                                    interp, item_scope, stack, context, iterator, err,
                                );
                            }
                        };

                        let key = match interp.to_property_key_sync(
                            stack,
                            context,
                            interp.escape_scoped(key),
                        ) {
                            Ok(key) => key,
                            Err(err) => {
                                return close_scoped_iterator_preserving_abrupt(
                                    interp, item_scope, stack, context, iterator, err,
                                );
                            }
                        };
                        let define = match key {
                            VmPropertyKey::Symbol(symbol) => {
                                // The symbol itself is GC-managed; park it before the
                                // descriptor write can allocate or collect.
                                let key = interp.scoped_value(item_scope, Value::symbol(symbol));
                                interp.scoped_define_symbol(
                                    item_scope,
                                    result,
                                    key,
                                    value,
                                    object::PropertyFlags::data_default(),
                                )
                            }
                            key => interp.scoped_define_data(
                                item_scope,
                                result,
                                key.string_name()
                                    .expect("non-symbol property key has string spelling"),
                                value,
                                object::PropertyFlags::data_default(),
                            ),
                        };
                        if let Err(err) = define {
                            return close_scoped_iterator_preserving_abrupt(
                                interp,
                                item_scope,
                                stack,
                                context,
                                iterator,
                                CommittedValueError::JavaScript(err),
                            );
                        }
                        Ok(true)
                    },
                )?;
                if !has_entry {
                    break;
                }
            }

            Ok(interp.escape_scoped(result))
        })
    }

    pub(crate) fn do_object_group_by(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        let items = args.argument(0);
        let callback = args.argument(1);
        if items.is_nullish() {
            return Err(CommittedValueError::JavaScript(self.err_type(
                ("Object.groupBy: items must be iterable".to_string()).into(),
            )));
        }
        if !self.is_callable_runtime(&callback) {
            return Err(CommittedValueError::JavaScript(self.err_type(
                ("Object.groupBy: callback must be a function".to_string()).into(),
            )));
        }
        self.with_handle_scope(|interp, scope| {
            let items = interp.scoped_value(scope, items);
            let callback = interp.scoped_value(scope, callback);
            let (iterator, next_method) =
                interp.get_iterator_sync(stack, context, &interp.escape_scoped(items))?;
            let iterator = interp.scoped_value(scope, iterator);
            let next_method = interp.scoped_value(scope, next_method);
            let result = interp
                .scoped_object_bare(scope)
                .map_err(CommittedValueError::JavaScript)?;
            let mut index = 0_u64;

            loop {
                let has_item = interp.with_handle_scope(
                    |interp, item_scope| -> Result<bool, CommittedValueError> {
                        // A failure produced by IteratorStepValue itself does not run
                        // IteratorClose. Once an item exists, every abrupt callback,
                        // coercion, or result mutation closes the iterator exactly once.
                        let stepped = interp.iterator_step_sync(
                            stack,
                            context,
                            &interp.escape_scoped(iterator),
                            &interp.escape_scoped(next_method),
                        )?;
                        let Some(item) = stepped else {
                            return Ok(false);
                        };
                        let item = interp.scoped_value(item_scope, item);
                        if index >= 9_007_199_254_740_991 {
                            let err = interp.err_type(
                                ("Object.groupBy: iterable contains too many values".to_string())
                                    .into(),
                            );
                            return close_scoped_iterator_preserving_abrupt(
                                interp,
                                item_scope,
                                stack,
                                context,
                                iterator,
                                CommittedValueError::JavaScript(err),
                            );
                        }
                        let callback_args = smallvec::smallvec![
                            interp.escape_scoped(item),
                            Value::number(crate::number::NumberValue::from_f64(index as f64)),
                        ];
                        let key = match interp.run_callable_sync_rooted(
                            stack,
                            Some(context),
                            &interp.escape_scoped(callback),
                            Value::undefined(),
                            callback_args,
                        ) {
                            Ok(key) => interp.scoped_value(item_scope, key),
                            Err(err) => {
                                let error = CommittedValueError::completed_call(err);
                                return close_scoped_iterator_preserving_abrupt(
                                    interp, item_scope, stack, context, iterator, error,
                                );
                            }
                        };
                        let key = match interp.to_property_key_sync(
                            stack,
                            context,
                            interp.escape_scoped(key),
                        ) {
                            Ok(key) => key,
                            Err(err) => {
                                return close_scoped_iterator_preserving_abrupt(
                                    interp, item_scope, stack, context, iterator, err,
                                );
                            }
                        };

                        let group = match key {
                            VmPropertyKey::Symbol(symbol) => {
                                let symbol = interp.scoped_value(item_scope, Value::symbol(symbol));
                                let existing =
                                    interp.escape_scoped(result).as_object().and_then(|result| {
                                        let symbol = interp
                                            .escape_scoped(symbol)
                                            .as_symbol(interp.gc_heap())?;
                                        object::get_symbol(result, interp.gc_heap(), symbol)
                                    });
                                if let Some(group) = existing.filter(|value| value.is_array()) {
                                    interp.scoped_value(item_scope, group)
                                } else {
                                    let group = match interp.scoped_array(item_scope, 0) {
                                        Ok(group) => group,
                                        Err(err) => {
                                            return close_scoped_iterator_preserving_abrupt(
                                                interp,
                                                item_scope,
                                                stack,
                                                context,
                                                iterator,
                                                CommittedValueError::JavaScript(err),
                                            );
                                        }
                                    };
                                    if let Err(err) = interp.scoped_define_symbol(
                                        item_scope,
                                        result,
                                        symbol,
                                        group,
                                        object::PropertyFlags::data_default(),
                                    ) {
                                        return close_scoped_iterator_preserving_abrupt(
                                            interp,
                                            item_scope,
                                            stack,
                                            context,
                                            iterator,
                                            CommittedValueError::JavaScript(err),
                                        );
                                    }
                                    group
                                }
                            }
                            key => {
                                let name = key
                                    .string_name()
                                    .expect("non-symbol property key has string spelling");
                                let existing = interp
                                    .escape_scoped(result)
                                    .as_object()
                                    .and_then(|result| object::get(result, interp.gc_heap(), name));
                                if let Some(group) = existing.filter(|value| value.is_array()) {
                                    interp.scoped_value(item_scope, group)
                                } else {
                                    let group = match interp.scoped_array(item_scope, 0) {
                                        Ok(group) => group,
                                        Err(err) => {
                                            return close_scoped_iterator_preserving_abrupt(
                                                interp,
                                                item_scope,
                                                stack,
                                                context,
                                                iterator,
                                                CommittedValueError::JavaScript(err),
                                            );
                                        }
                                    };
                                    if let Err(err) = interp.scoped_define_data(
                                        item_scope,
                                        result,
                                        name,
                                        group,
                                        object::PropertyFlags::data_default(),
                                    ) {
                                        return close_scoped_iterator_preserving_abrupt(
                                            interp,
                                            item_scope,
                                            stack,
                                            context,
                                            iterator,
                                            CommittedValueError::JavaScript(err),
                                        );
                                    }
                                    group
                                }
                            }
                        };

                        let group_len = match interp.scoped_array_length(group) {
                            Ok(len) => len,
                            Err(err) => {
                                return close_scoped_iterator_preserving_abrupt(
                                    interp,
                                    item_scope,
                                    stack,
                                    context,
                                    iterator,
                                    CommittedValueError::Fatal(err),
                                );
                            }
                        };
                        if let Err(err) =
                            interp.scoped_set_index(item_scope, group, group_len, item)
                        {
                            return close_scoped_iterator_preserving_abrupt(
                                interp,
                                item_scope,
                                stack,
                                context,
                                iterator,
                                CommittedValueError::JavaScript(err),
                            );
                        }
                        Ok(true)
                    },
                )?;
                if !has_item {
                    break;
                }
                index += 1;
            }

            Ok(interp.escape_scoped(result))
        })
    }
}

fn property_key_label(key: &VmPropertyKey<'_>, heap: &otter_gc::GcHeap) -> String {
    match key {
        VmPropertyKey::Symbol(sym) => sym.descriptive_string(heap),
        _ => key
            .string_name()
            .expect("non-symbol key has string spelling")
            .to_string(),
    }
}

enum CopyMode {
    Assign,
    Create(Value),
}

/// Computed keys were already coerced by the compiler. A canonical index
/// can still be represented as a number in a property-key register.
fn excluded_key(vm: &Interpreter, excluded: Value, key: Value) -> bool {
    let heap = vm.gc_heap();
    let matches = |candidate: Value| {
        if let Some(index) = candidate.as_number() {
            return key
                .as_string(heap)
                .is_some_and(|s| s.to_key_spelling(heap) == index.to_display_string());
        }
        crate::abstract_ops::same_value(&candidate, &key, heap)
    };
    if let Some(keys) = excluded.as_array() {
        crate::array::with_elements(keys, heap, |items| items.iter().any(matches))
    } else {
        !excluded.is_undefined() && matches(excluded)
    }
}

/// Close a successfully-stepped iterator after later JavaScript work completes
/// abruptly, keeping the original throw canonical and dominant over `return`.
/// Completed terminal failures bypass observable close and retain their origin.
fn close_scoped_iterator_preserving_abrupt<T>(
    interp: &mut Interpreter,
    _scope: &crate::handles::HandleScope,
    stack: &mut ActivationStack,
    context: &ExecutionContext,
    iterator: Local<'_>,
    err: CommittedValueError,
) -> Result<T, CommittedValueError> {
    match err {
        CommittedValueError::Fatal(error) => Err(CommittedValueError::Fatal(error)),
        CommittedValueError::JavaScript(error) => {
            interp.iterator_close_discarding_completion(
                stack,
                Some(context),
                &interp.escape_scoped(iterator),
            )?;
            Err(CommittedValueError::JavaScript(error))
        }
    }
}
