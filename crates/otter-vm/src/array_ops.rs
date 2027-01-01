//! Rooted Array static semantics and guarded length allocation.
//!
//! # Contents
//! - Shared rooted initialization for canonical and typed-JIT length arrays.
//! - `Array.from(...)` and `Array.of(...)` static calls.
//!
//! # Invariants
//! - Guarded length-array allocation belongs to the published source realm.
//! - A length array is born with its logical length and implicit holes.
//!   Shell and prototype allocation preserve the caller's moving roots.
//! - `Array.from` roots its copied arguments for the complete observable
//!   iterator/property/callback sequence and reloads them after GC safepoints.
//!
//! - Typed iterator step/close and completed mapper calls retain terminal
//!   disposition; local array construction and property errors still throw.
//!
//! # See also
//! - [`crate::array_statics`]
//! - [`crate::executable`]

use crate::ValueWindow;
use crate::runtime_activation::CommittedValueError;
use smallvec::SmallVec;

use crate::{ExecutionContext, Interpreter, Value, VmError, VmPropertyKey, array};

impl Interpreter {
    /// Allocate a guarded length array in the source function's realm.
    pub(crate) fn array_construct_length_runtime_rooted(
        &mut self,
        function_id: u32,
        len: u32,
    ) -> Result<Value, VmError> {
        let allocate = |vm: &mut Self| {
            let mut external_visit = |_visitor: &mut otter_gc::BodyTracer<'_>| {};
            let arr = array::alloc_array_with_roots(&mut vm.gc_heap, len, &mut external_visit)?;
            let arr = vm.register_array_prototype_override(arr)?;
            Ok(Value::array(arr))
        };
        match self.foreign_function_realm(function_id) {
            Some(realm) => self.with_host_realm_id(realm, allocate),
            None => allocate(self),
        }
    }

    /// §23.1.2.1 `Array.from(items, mapFn?, thisArg?)`.
    ///
    /// `constructor` is the `this` value of the call (`C`). When it is
    /// a constructor the result `A` is `Construct(C)` (iterator path)
    /// or `Construct(C, «len»)` (array-like path); otherwise `A` is a
    /// fresh ordinary Array. Elements are installed with
    /// `CreateDataPropertyOrThrow` and the final length is written via
    /// the observable `Set(A, "length", …, true)`. A thrown `mapfn` or
    /// `CreateDataPropertyOrThrow` closes an open iterator (§7.4.11).
    ///
    /// Splits on `items`:
    /// - `@@iterator` present → drive the sync iterator protocol live
    ///   so observable mutations during `mapfn` are honoured (§7.4).
    /// - Otherwise → array-like read of `length` + indexed properties.
    ///
    /// When `mapFn` is supplied it must be callable; each value passes
    /// through `mapFn(value, index)` with `this` = `thisArg`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-array.from>
    pub(crate) fn array_from_sync(
        &mut self,
        stack: &mut crate::ActivationStack,
        context: &ExecutionContext,
        constructor: Value,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        use CommittedValueError::JavaScript;
        self.with_handle_scope(|vm, scope| {
            let constructor = vm.scoped_value(scope, constructor);
            let source = vm.scoped_value(scope, args.argument(0));
            let mapper = args.argument(1);
            let map = if mapper.is_undefined() {
                None
            } else {
                if !vm.is_callable_runtime(&mapper) {
                    return Err(JavaScript(
                        vm.err_type("Array.from mapFn must be callable".into()),
                    ));
                }
                Some((
                    vm.scoped_value(scope, mapper),
                    vm.scoped_value(scope, args.argument(2)),
                ))
            };
            if vm.escape_scoped(source).is_nullish() {
                return Err(JavaScript(
                    vm.err_type("Array.from requires an iterable or array-like".into()),
                ));
            }
            // GetMethod precedes construction. Only array-like input takes a
            // length snapshot. An iterator must observe later mutations.
            let use_ctor = crate::abstract_ops::is_constructor(
                &vm.escape_scoped(constructor),
                context,
                &vm.gc_heap,
            );
            let iterator = vm.select_iterator(scope, stack, context, source, use_ctor)?;
            let length = if iterator.is_none() {
                let length = vm.get_scoped(
                    stack,
                    Some(context),
                    source,
                    &VmPropertyKey::String("length"),
                )?;
                Some(crate::coerce::to_length_or_throw(
                    vm, stack, context, &length,
                )?)
            } else {
                None
            };
            let constructor = vm.escape_scoped(constructor);
            let target =
                vm.array_from_make_target(stack, context, use_ctor, &constructor, length)?;
            let target = vm.scoped_value(scope, target);
            let append = |vm: &mut Self,
                          stack: &mut crate::ActivationStack,
                          value: Value,
                          index: usize,
                          key: &str| {
                let value = if let Some((mapper, receiver)) = map {
                    vm.run_callable_sync_rooted(
                        stack,
                        Some(context),
                        &vm.escape_scoped(mapper),
                        vm.escape_scoped(receiver),
                        smallvec::smallvec![value, Value::number_f64(index as f64)],
                    )
                    .map_err(CommittedValueError::completed_call)?
                } else {
                    value
                };
                vm.create_data_property_or_throw(
                    stack,
                    context,
                    vm.escape_scoped(target),
                    key,
                    value,
                )
            };
            let len = if let Some(len) = length {
                for index in 0..len {
                    let key = index.to_string();
                    let value =
                        vm.get_scoped(stack, Some(context), source, &VmPropertyKey::String(&key))?;
                    append(vm, stack, value, index, &key)?;
                }
                len
            } else {
                vm.consume_iterator(
                    stack,
                    context,
                    iterator.expect("iterable source"),
                    |vm, stack, _, value, index| {
                        if index as u64 >= 9_007_199_254_740_991 {
                            return Err(JavaScript(
                                vm.err_type("Array.from input too long".into()),
                            ));
                        }
                        append(
                            vm,
                            stack,
                            vm.escape_scoped(value),
                            index,
                            &index.to_string(),
                        )
                    },
                )?
            };
            vm.finish_static_array(stack, context, target, len)
        })
    }

    /// Set can invoke a proxy trap or setter. Reload the target afterwards.
    fn finish_static_array(
        &mut self,
        stack: &mut crate::ActivationStack,
        context: &ExecutionContext,
        target: crate::Local<'_>,
        len: usize,
    ) -> Result<Value, CommittedValueError> {
        self.array_set_property_throwing(
            stack,
            context,
            self.escape_scoped(target),
            "length",
            Value::number_f64(len as f64),
        )?;
        Ok(self.escape_scoped(target))
    }

    /// Allocate the Array.from result object: `Construct(C)` (optionally
    /// with a forwarded `len`) when `C` is a constructor, else a fresh
    /// ordinary Array.
    fn array_from_make_target(
        &mut self,
        stack: &mut crate::ActivationStack,
        context: &ExecutionContext,
        use_ctor: bool,
        constructor: &Value,
        len: Option<usize>,
    ) -> Result<Value, CommittedValueError> {
        if use_ctor {
            let mut ctor_args: SmallVec<[Value; 8]> = SmallVec::new();
            if let Some(len) = len {
                ctor_args.push(Value::number_f64(len as f64));
            }
            self.run_construct_sync_rooted(stack, context, constructor, *constructor, ctor_args, 0)
                .map_err(CommittedValueError::completed_call)
        } else {
            // §23.1.2.1 step 6.b — the non-constructor branch is
            // `ArrayCreate(len)`, which rejects a length past 2^32 - 1
            // before a single element is read.
            if let Some(len) = len
                && len > u32::MAX as usize
            {
                return Err(CommittedValueError::JavaScript(
                    self.err_range(("Invalid array length".to_string()).into()),
                ));
            }
            Ok(Value::array(
                self.alloc_array_from_pending(&mut [])
                    .map_err(CommittedValueError::JavaScript)?,
            ))
        }
    }

    /// §23.1.2.2 `Array.of(...items)` honouring the `this` constructor
    /// `C`: when `C` is a constructor the result is `Construct(C,
    /// «len»)`, else a fresh ordinary Array. Each item is installed via
    /// `CreateDataPropertyOrThrow` and the length written through the
    /// observable `Set(A, "length", len, true)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-array.of>
    pub(crate) fn array_of_sync(
        &mut self,
        stack: &mut crate::ActivationStack,
        context: &ExecutionContext,
        constructor: Value,
        items: crate::ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        let use_ctor = !constructor.is_undefined()
            && crate::abstract_ops::is_constructor(&constructor, context, &self.gc_heap);
        let len = items.len();
        let target =
            self.array_from_make_target(stack, context, use_ctor, &constructor, Some(len))?;
        self.with_handle_scope(|interp, scope| {
            let target = interp.scoped_value(scope, target);
            for (k, value) in items.iter().enumerate() {
                interp.create_data_property_or_throw(
                    stack,
                    context,
                    interp.escape_scoped(target),
                    &k.to_string(),
                    value,
                )?;
            }
            interp.finish_static_array(stack, context, target, len)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap_read::CurrentPayload as _;
    use otter_bytecode::{
        BytecodeModule, Function, Instruction, Op, SourceKind as BcSourceKind, SpanEntry,
    };

    fn empty_context() -> ExecutionContext {
        ExecutionContext::from_module(
            empty_module(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture")
    }

    fn empty_module() -> BytecodeModule {
        BytecodeModule {
            module: "array-ops-test.ts".to_string(),
            template_sites: Vec::new(),
            source_kind: BcSourceKind::TypeScript,
            functions: vec![Function {
                id: 0,
                name: "<main>".into(),
                span: (0, 0),
                locals: 0,
                scratch: 1,
                param_count: 0,
                length: 0,
                scopes: Vec::new(),
                is_strict: false,
                is_arrow: false,
                is_method: false,
                has_rest: false,
                is_async: false,
                is_generator: false,
                is_async_generator: false,
                is_derived_constructor: false,
                is_module: false,
                needs_arguments: false,
                arguments_object_kind: crate::ArgumentsObjectKind::Unmapped,
                source_text_range: None,
                source_text_span: None,
                module_url: Default::default(),
                contains_direct_eval: false,
                primordial_iteration: false,
                ignores_this: false,
                asm_module: false,
                lazy: None,
                preparse: None,
                code: vec![Instruction {
                    pc: 0,
                    op: Op::ReturnUndefined,
                    operands: vec![],
                }]
                .into(),
                spans: otter_bytecode::SpanTable::new(&[SpanEntry {
                    pc: 0,
                    span: (0, 0),
                }]),
                handlers: Vec::new(),
                number_hint_sites: Vec::new(),
                class_hint_sites: Vec::new(),
            }],
            constants: Vec::new(),
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
            function_source: None,
        }
    }

    #[test]
    fn array_from_sync_uses_runtime_rooted_result_allocation() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let source = crate::array::from_elements_old_for_fixture(
            interp.gc_heap_mut(),
            [Value::number_i32(7)],
        )
        .expect("source");
        let context = empty_context();
        let module = empty_module();
        let mut stack = crate::test_support::FrameChainFixture::new();
        stack.push(
            interp
                .test_frame_for_function(&module.functions[0])
                .expect("frame"),
        );
        let before = interp.gc_heap().stats().new_allocated_bytes;

        let result = interp
            .array_from_sync(
                &mut stack,
                &context,
                Value::undefined(),
                ValueWindow::from(&[Value::array(source)]),
            )
            .expect("Array.from");

        let after = interp.gc_heap().stats().new_allocated_bytes;
        assert!(
            after > before,
            "Array.from should allocate its result array in young space"
        );
        assert!(result.is_array());
    }

    #[test]
    fn array_of_uses_stack_rooted_result_allocation() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let module = empty_module();
        let mut stack: crate::test_support::FrameChainFixture =
            crate::test_support::FrameChainFixture::new();
        stack.push(
            interp
                .test_frame_for_function(&module.functions[0])
                .unwrap(),
        );
        let before = interp.gc_heap().stats().new_allocated_bytes;

        let result = interp
            .array_of_sync(
                &mut stack,
                &empty_context(),
                Value::undefined(),
                (&[Value::number_i32(1), Value::number_i32(2)]).into(),
            )
            .expect("Array.of");

        let after = interp.gc_heap().stats().new_allocated_bytes;
        assert!(
            after > before,
            "Array.of should allocate its result array in young space"
        );
        let Some(array) = result.as_array() else {
            panic!("expected array");
        };
        assert_eq!(crate::array::len(array, interp.gc_heap()), 2);
    }

    #[test]
    fn array_construct_length_uses_stack_rooted_shell() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let module = empty_module();
        let mut stack: crate::test_support::FrameChainFixture =
            crate::test_support::FrameChainFixture::new();
        stack.push(
            interp
                .test_frame_for_function(&module.functions[0])
                .unwrap(),
        );
        let before_alloc = interp.gc_heap().stats().new_allocated_bytes;

        let result = interp
            .array_construct_length_runtime_rooted(0, 8)
            .expect("Array constructor");

        let after_alloc = interp.gc_heap().stats().new_allocated_bytes;
        assert!(
            after_alloc > before_alloc,
            "Array(length) should allocate the array shell in young space"
        );
        let Some(array) = result.as_array() else {
            panic!("expected array");
        };
        assert_eq!(crate::array::len(array, interp.gc_heap()), 8);
        assert!(!crate::array::has_own_element(array, interp.gc_heap(), 0));
        assert!(!crate::array::has_own_element(array, interp.gc_heap(), 7));
    }

    #[test]
    fn array_construct_moderate_length_keeps_implicit_holes() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let module = empty_module();
        let mut stack: crate::test_support::FrameChainFixture =
            crate::test_support::FrameChainFixture::new();
        stack.push(
            interp
                .test_frame_for_function(&module.functions[0])
                .unwrap(),
        );

        let result = interp
            .array_construct_length_runtime_rooted(0, 20_000)
            .expect("Array constructor");

        let Some(array) = result.as_array() else {
            panic!("expected array");
        };
        assert_eq!(crate::array::len(array, interp.gc_heap()), 20_000);
        assert_eq!(
            interp
                .gc_heap()
                .read_payload(array, |body| body.dense_kind()),
            array::DenseElementKind::Empty,
        );
        assert!(!crate::array::has_own_element(array, interp.gc_heap(), 0));
        assert!(!crate::array::has_own_element(
            array,
            interp.gc_heap(),
            19_999
        ));
    }
}
