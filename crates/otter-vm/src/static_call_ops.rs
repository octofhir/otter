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
use crate::object_internal_ops::OwnKeySet;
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
        let excluded = OwnKeySet::exclusions(self, excluded_value)?;
        self.with_handle_scope(|vm, scope| {
            let target = vm.scoped_value(scope, target);
            vm.copy_enumerable_properties(stack, context, target, src, CopyMode::Create(excluded))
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
                |vm, key| match &mode {
                    CopyMode::Assign => true,
                    CopyMode::Create(excluded) => !excluded.contains(vm, key),
                },
                |vm, stack, handle, property, desc| {
                    if !desc.enumerable() {
                        return Ok(());
                    }
                    let value = vm.get_scoped(stack, Some(context), source, &property)?;
                    if matches!(mode, CopyMode::Assign) {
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
                |_, key| key.string_name().is_some(),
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
        self.with_handle_scope(|vm, scope| {
            let keys = if !target.is_object_type() {
                Vec::new()
            } else if symbols
                && let Some(bag) =
                    crate::object_internal_ops::byte_view_expando(&target, &vm.gc_heap)
            {
                let values = bag.map_or_else(Vec::new, |bag| {
                    object::own_symbol_key_values(bag, &vm.gc_heap)
                });
                vm.scoped_values(scope, &values).collect()
            } else {
                let mut keys = vm.scoped_own_keys(scope, stack, context, target)?;
                keys.retain(|key| vm.escape_scoped(*key).is_symbol() == symbols);
                keys
            };
            vm.scoped_array_from(scope, &keys)
                .map(|array| vm.escape_scoped(array))
                .map_err(CommittedValueError::JavaScript)
        })
    }

    /// Create a data property on the ordinary result of an iterator consumer.
    fn define_collected_property(
        &mut self,
        scope: &crate::handles::HandleScope,
        target: Local<'_>,
        key: &VmPropertyKey<'_>,
        symbol: Option<Local<'_>>,
        value: Local<'_>,
    ) -> Result<(), CommittedValueError> {
        let flags = object::PropertyFlags::data_default();
        if let Some(symbol) = symbol {
            self.scoped_define_symbol(scope, target, symbol, value, flags)
        } else {
            self.scoped_define_data(
                scope,
                target,
                key.string_name().expect("string key"),
                value,
                flags,
            )
        }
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
            let source = interp
                .select_iterator(scope, stack, context, iterable, false)?
                .ok_or(CommittedValueError::JavaScript(VmError::TypeMismatch))?;
            interp.consume_iterator(stack, context, source, |vm, stack, scope, entry, _| {
                if !vm.escape_scoped(entry).is_object_type() {
                    return Err(CommittedValueError::JavaScript(vm.err_type(
                        "Object.fromEntries: iterator value is not an entry object".into(),
                    )));
                }
                let key =
                    vm.get_scoped(stack, Some(context), entry, &VmPropertyKey::String("0"))?;
                let key = vm.scoped_value(scope, key);
                let value =
                    vm.get_scoped(stack, Some(context), entry, &VmPropertyKey::String("1"))?;
                let value = vm.scoped_value(scope, value);
                let key = vm.to_property_key_sync(stack, context, vm.escape_scoped(key))?;
                let symbol = vm.scope_key_symbol(scope, &key);
                vm.define_collected_property(scope, result, &key, symbol, value)
            })?;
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
            let result = interp
                .scoped_object_bare(scope)
                .map_err(CommittedValueError::JavaScript)?;
            let source = interp
                .select_iterator(scope, stack, context, items, false)?
                .ok_or(CommittedValueError::JavaScript(VmError::TypeMismatch))?;
            interp.consume_iterator(stack, context, source, |vm, stack, scope, item, index| {
                use CommittedValueError::{Fatal, JavaScript};
                if index as u64 >= 9_007_199_254_740_991 {
                    return Err(JavaScript(vm.err_type(
                        "Object.groupBy: iterable contains too many values".into(),
                    )));
                }
                let key = vm
                    .run_callable_sync_rooted(
                        stack,
                        Some(context),
                        &vm.escape_scoped(callback),
                        Value::undefined(),
                        smallvec::smallvec![
                            vm.escape_scoped(item),
                            Value::number_f64(index as f64)
                        ],
                    )
                    .map_err(CommittedValueError::completed_call)?;
                let key = vm.to_property_key_sync(stack, context, key)?;
                let object = vm
                    .escape_scoped(result)
                    .as_object()
                    .ok_or(Fatal(VmError::InvalidOperand))?;
                let group = match vm.lookup_own_vm_property_key(object, &key) {
                    object::PropertyLookup::Data { value, .. } => vm.scoped_value(scope, value),
                    _ => {
                        let symbol = vm.scope_key_symbol(scope, &key);
                        let group = vm.scoped_array(scope, 0).map_err(JavaScript)?;
                        vm.define_collected_property(scope, result, &key, symbol, group)?;
                        group
                    }
                };
                let len = vm.scoped_array_length(group).map_err(Fatal)?;
                vm.scoped_set_index(scope, group, len, item)
                    .map_err(JavaScript)
            })?;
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
    Create(OwnKeySet),
}
