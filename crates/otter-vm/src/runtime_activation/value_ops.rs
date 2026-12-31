//! Value, binding, property, element, and allocation operations.
//!
//! # Contents
//! - Register-index operations for Template and fixed-value operations for SSA.
//! - Boxed call sites validate immutable operands before entering the VM.
//! - Canonical literal allocation from owned values, without VM destinations.
//! - Virtual-object materialization from deopt recipes and the published frame.
//!
//! # Invariants
//! Register-index methods own a short [`crate::ActiveFrameMut`] scope
//! internally. Fixed-value methods instead use the published frame only for
//! execution ownership and operate on explicitly rooted boxed operands. Named
//! property operations receive their source function/PC explicitly. Boxed
//! calls resolve virtual source positions from the code-owned safepoint. The
//! JIT supplies decoded inputs and receives semantic results; no borrowed
//! frame/window representation crosses the VM service boundary.
//! A virtual graph is materialized once under one VM handle scope; the JIT
//! receives only the completed identities it must publish into frame slots.
//!
//! # See also
//! `semantic_source` keeps source operations distinct from physical frame positions.

#![forbid(unsafe_code)]

use smallvec::SmallVec;

use crate::{
    CommittedValueError, NumericRuntimeOp, UnaryCoercionOp, Value, VmError,
    deopt::{VirtualMaterializationValue, VirtualObject},
};

use super::RuntimeCall;

enum CallInputs {
    Construct(usize),
    Call(usize),
    Method(Option<usize>),
}

struct CallSite<'a> {
    context: std::borrow::Cow<'a, crate::ExecutionContext>,
    argc: usize,
    name: Option<u32>,
}

impl super::BoundSource<'_> {
    /// Validate opcode, source PC and packet width together. Resolution-only
    /// method probes obtain their arity from bytecode, without actuals.
    fn call_site(
        &self,
        vm: &crate::Interpreter,
        (fid, pc): (u32, u32),
        inputs: CallInputs,
    ) -> Result<CallSite<'_>, VmError> {
        use otter_bytecode::Op;
        let context = self.owner(vm, fid)?;
        let code = context.exec_function(fid).ok_or(VmError::InvalidOperand)?;
        let instruction = code
            .instr_at_index(pc as usize)
            .filter(|ins| ins.instruction_pc == pc)
            .ok_or(VmError::InvalidOperand)?;
        let (operand, supplied, name) = match (code.op(instruction), inputs) {
            (Op::New, CallInputs::Construct(n))
            | (Op::Call | Op::TailCall, CallInputs::Call(n)) => (2, Some(n), None),
            (Op::CallWithThis, CallInputs::Call(n)) => (3, Some(n), None),
            (Op::CallMethodValue, CallInputs::Method(n)) => (
                3,
                n,
                Some(
                    code.const_index(instruction, 2)
                        .ok_or(VmError::InvalidOperand)?,
                ),
            ),
            _ => return Err(VmError::InvalidOperand),
        };
        let argc = code
            .const_index(instruction, operand)
            .ok_or(VmError::InvalidOperand)? as usize;
        if supplied.is_some_and(|count| count != argc) {
            return Err(VmError::InvalidOperand);
        }
        Ok(CallSite {
            context,
            argc,
            name,
        })
    }
}

impl RuntimeCall<'_> {
    /// Bind the boxed `super()` result carried by the committed-value boundary.
    pub fn bind_derived_this_value(&mut self, value: Value) -> Result<(), CommittedValueError> {
        let frame_index = self.frame_index().map_err(CommittedValueError::Fatal)?;
        let stack = self.stack.get_mut();
        let vm = self.vm.get_mut();
        vm.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Reentrant);
        vm.record_jit_derived_this_bind_transition();
        vm.bind_this_value(stack, frame_index, value)
            .map(|_| ())
            .map_err(|error| match error {
                VmError::ThisUninitialized => CommittedValueError::JavaScript(error),
                _ => CommittedValueError::Fatal(error),
            })
    }

    /// Complete the published New, using the callee as new.target.
    pub fn construct_values(&mut self, values: &[Value]) -> Result<Value, VmError> {
        let (callee, args) = values.split_first().ok_or(VmError::InvalidOperand)?;
        let source = self.semantic_source()?;
        let site =
            self.source
                .call_site(self.vm.get(), source, CallInputs::Construct(args.len()))?;
        self.vm.get_mut().jit_runtime_construct_values(
            &site.context,
            self.stack.get_mut(),
            source.0,
            source.1,
            *callee,
            SmallVec::from_slice(args),
        )
    }

    /// An ordinary call supplies undefined as its explicit receiver.
    pub fn call_with_this_values(&mut self, values: &[Value]) -> Result<Value, VmError> {
        let [callee, receiver, args @ ..] = values else {
            return Err(VmError::InvalidOperand);
        };
        let source = self.semantic_source()?;
        let site = self
            .source
            .call_site(self.vm.get(), source, CallInputs::Call(args.len()))?;
        self.vm.get_mut().jit_runtime_call_with_this_values(
            &site.context,
            self.stack.get_mut(),
            source.0,
            source.1,
            *callee,
            *receiver,
            SmallVec::from_slice(args),
        )
    }

    /// Resolve and invoke one method. Park the entire packet before lookup.
    pub fn call_method_values(&mut self, values: &[Value]) -> Result<Value, CommittedValueError> {
        let (receiver, args) = values
            .split_first()
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        self.method_packet(*receiver, Some(args))
    }

    /// Resolve only. The trampoline retains the actual arguments while
    /// method lookup roots the receiver across any getter or collection.
    pub fn resolve_method(&mut self, receiver: Value) -> Result<Value, CommittedValueError> {
        self.method_packet(receiver, None)
    }

    fn method_packet(
        &mut self,
        receiver: Value,
        args: Option<&[Value]>,
    ) -> Result<Value, CommittedValueError> {
        let fatal = CommittedValueError::Fatal;
        let source = self.semantic_source().map_err(fatal)?;
        let site = self
            .source
            .call_site(
                self.vm.get(),
                source,
                CallInputs::Method(args.map(<[Value]>::len)),
            )
            .map_err(fatal)?;
        let stack = self.stack.get_mut();
        self.vm.get_mut().with_handle_scope(|vm, scope| {
            let receiver = vm.scoped_value(scope, receiver);
            let arguments = args.map(|values| vm.scoped_values(scope, values));
            let method = vm.jit_runtime_resolve_method(
                &site.context,
                stack,
                source.0,
                source.1,
                receiver,
                site.name.ok_or(fatal(VmError::InvalidOperand))?,
                site.argc,
            )?;
            let Some(arguments) = arguments else {
                return Ok(method);
            };
            let args = arguments.map(|arg| vm.escape_scoped(arg)).collect();
            vm.run_callable_sync_rooted(
                stack,
                Some(&site.context),
                &method,
                vm.escape_scoped(receiver),
                args,
            )
            .map_err(CommittedValueError::completed_call)
        })
    }

    /// Define one object-literal data property through the current activation.
    pub fn define_data_property(
        &mut self,
        object: u16,
        key: u16,
        value: u16,
    ) -> Result<(), CommittedValueError> {
        let vm = self.vm.get_mut();
        let stack = self.stack.get_mut();
        let context = &self.source.context;
        let mut frame = self.frame.view_mut().map_err(CommittedValueError::Fatal)?;
        vm.jit_runtime_define_data_property(stack, context, &mut frame, object, key, value)
    }

    /// Apply an accessor-aware property descriptor through the current
    /// canonical activation.
    pub fn define_own_property(
        &mut self,
        target: u16,
        key: u16,
        descriptor: u16,
    ) -> Result<(), CommittedValueError> {
        let vm = self.vm.get_mut();
        let stack = self.stack.get_mut();
        let context = &self.source.context;
        let mut frame = self.frame.view_mut().map_err(CommittedValueError::Fatal)?;
        vm.jit_runtime_define_own_property(stack, context, &mut frame, target, key, descriptor)
    }

    /// Complete generic ECMAScript addition.
    pub fn add(&mut self, dst: u16, lhs: u16, rhs: u16) -> Result<(), CommittedValueError> {
        self.numeric(
            dst,
            lhs,
            NumericRuntimeOp::Binary {
                operator: crate::BinaryOperator::Add,
                rhs,
            },
        )
    }

    /// Complete one decoded numeric-family operation.
    pub fn numeric(
        &mut self,
        dst: u16,
        lhs: u16,
        operation: NumericRuntimeOp,
    ) -> Result<(), CommittedValueError> {
        let vm = self.vm.get_mut();
        let stack = self.stack.get_mut();
        let context = &self.source.context;
        let mut frame = self.frame.view_mut().map_err(CommittedValueError::Fatal)?;
        vm.jit_runtime_numeric_op(stack, context, &mut frame, dst, lhs, operation)
    }

    /// Complete one decoded unary coercion.
    pub fn coerce_unary(
        &mut self,
        dst: u16,
        src: u16,
        operation: UnaryCoercionOp,
    ) -> Result<(), CommittedValueError> {
        let vm = self.vm.get_mut();
        let stack = self.stack.get_mut();
        let context = &self.source.context;
        let mut frame = self.frame.view_mut().map_err(CommittedValueError::Fatal)?;
        vm.jit_runtime_coerce_unary(stack, context, &mut frame, dst, src, operation)
    }

    /// Validate the intrinsic index supplied by a compiled conversion.
    pub fn coerce_unary_hint(
        &mut self,
        dst: u16,
        src: u16,
        hint_index: u32,
    ) -> Result<(), CommittedValueError> {
        let hint = otter_bytecode::ToPrimitiveHint::from_index(hint_index)
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        self.coerce_unary(dst, src, UnaryCoercionOp::ToPrimitive { hint })
    }

    /// Allocate a literal from boxed values copied before collection. At an
    /// `Op::NewArrayBoilerplate` source the published instruction names the
    /// constant and the span is empty.
    pub fn new_array_value(&mut self, elements: &[Value]) -> Result<Value, VmError> {
        let (function_id, pc) = self.semantic_source()?;
        let owner = self.source.owner(self.vm.get(), function_id)?;
        let boilerplate = {
            let function = owner
                .exec_function(function_id)
                .ok_or(VmError::InvalidOperand)?;
            match function.instr_at_index(pc as usize) {
                Some(instruction)
                    if function.op(instruction) == otter_bytecode::Op::NewArrayBoilerplate =>
                {
                    Some(
                        function
                            .const_index(instruction, 1)
                            .ok_or(VmError::InvalidOperand)?,
                    )
                }
                _ => None,
            }
        };
        let vm = self.vm.get_mut();
        let placement = vm.literal_site_placement(
            owner
                .exec_function(function_id)
                .and_then(|function| function.allocation_site_at(pc as usize)),
        );
        if let Some(constant) = boilerplate {
            if !elements.is_empty() {
                return Err(VmError::InvalidOperand);
            }
            return vm.allocate_array_boilerplate_value(&owner, function_id, constant, placement);
        }
        let elements = SmallVec::<[Value; 8]>::from_slice(elements);
        vm.allocate_array_literal_value(function_id, elements, placement)
    }

    /// Read one compiler-proven activation-local arguments property.
    pub fn arguments_value(&mut self, key: Option<Value>) -> Result<Value, CommittedValueError> {
        let vm = self.vm.get_mut();
        let stack = self.stack.get_mut();
        let mut frame = self.frame.view_mut().map_err(CommittedValueError::Fatal)?;
        vm.jit_read_arguments(&self.source.context, stack, &mut frame, key)
    }

    /// Build the activation's `arguments` object and commit it to `dst`.
    ///
    /// The actual arguments come from the published incoming-argument window
    /// of a stack-owned frame or from the cold record of the materialized
    /// interpreter activation this call views.
    pub fn collect_arguments(&mut self, dst: u16) -> Result<(), VmError> {
        let vm = self.vm.get_mut();
        let stack = self.stack.get_mut();
        let context = &self.source.context;
        let mut frame = self.frame.view_mut()?;
        vm.jit_runtime_collect_arguments(context, stack, &mut frame, dst)
    }

    /// Template records only physical call sites. Bind the logical index
    /// to the active body without consulting a possibly unstamped frame PC.
    pub fn record_baseline_call_target(&self, pc: u32, callee: Value, receiver: Value) {
        if let Some(body) = self
            .source
            .context
            .exec_function(self.source.bound_function_id)
        {
            body.observe_baseline_call(pc, || self.vm.get().resolved_call_target(callee, receiver));
        }
    }

    /// Allocate the published `Op::NewObjectLiteral` object from boxed values
    /// copied before collection.
    pub fn new_object_literal_value(&mut self, values: &[Value]) -> Result<Value, VmError> {
        let (function_id, pc) = self.semantic_source()?;
        let owner = self.source.owner(self.vm.get(), function_id)?;
        let first_key = {
            let function = owner
                .exec_function(function_id)
                .ok_or(VmError::InvalidOperand)?;
            let instruction = function
                .instr_at_index(pc as usize)
                .ok_or(VmError::InvalidOperand)?;
            if function.op(instruction) != otter_bytecode::Op::NewObjectLiteral {
                return Err(VmError::InvalidOperand);
            }
            if function
                .const_index(instruction, 1)
                .ok_or(VmError::InvalidOperand)? as usize
                != values.len()
            {
                return Err(VmError::InvalidOperand);
            }
            function
                .const_index(instruction, 2)
                .ok_or(VmError::InvalidOperand)?
        };
        let vm = self.vm.get_mut();
        let placement = vm.literal_site_placement(
            owner
                .exec_function(function_id)
                .and_then(|function| function.allocation_site_at(pc as usize)),
        );
        let mut values = SmallVec::<[Value; 8]>::from_slice(values);
        vm.allocate_static_object_literal(&owner, function_id, first_key, &mut values, placement)
    }

    /// Allocate an ordinary object without an interpreter destination.
    pub fn new_object_value(&mut self) -> Result<Value, VmError> {
        // The returned handle is published by
        // generated code before the next allocating operation.
        let (function_id, _) = self.semantic_source()?;
        let vm = self.vm.get_mut();
        vm.allocate_object_literal_value(function_id)
    }

    /// An empty object whose `[[Prototype]]` is `null`.
    pub fn new_null_prototype_object_value(&mut self) -> Result<Value, VmError> {
        let vm = self.vm.get_mut();
        vm.allocate_null_prototype_object()
    }

    /// Materialize one verified dense virtual-object graph under a single GC
    /// handle scope. Every earlier object remains rooted and is re-read after
    /// each potentially moving allocation.
    pub fn materialize_virtual_objects(
        &mut self,
        recipes: &[VirtualObject<VirtualMaterializationValue>],
    ) -> Result<Vec<Value>, VmError> {
        let vm = self.vm.get_mut();
        let mut frame = self.frame.view_mut()?;
        vm.materialize_virtual_objects(
            &self.source.context,
            self.stack.get_mut(),
            &mut frame,
            recipes,
        )
    }

    /// `CreateContext dst, parent, scope` over the current activation.
    pub fn create_context(
        &mut self,
        dst: u16,
        parent: u16,
        scope_index: u32,
    ) -> Result<(), VmError> {
        let vm = self.vm.get_mut();
        let context = &self.source.context;
        let mut frame = self.frame.view_mut()?;
        vm.jit_runtime_create_context(context, &mut frame, dst, parent, scope_index)
    }

    /// `CopyContext dst, src` over the current activation.
    pub fn copy_context(&mut self, dst: u16, src: u16) -> Result<(), VmError> {
        let vm = self.vm.get_mut();
        let mut frame = self.frame.view_mut()?;
        vm.jit_runtime_copy_context(&mut frame, dst, src)
    }

    /// Complete one computed `[[Get]]` over boxed SSA values.
    ///
    /// The published frame supplies only the exact feedback identity and GC
    /// root map. Operand words are JavaScript values, never register indices,
    /// and the operation returns its value directly without frame replay.
    pub fn load_element_value(
        &mut self,
        receiver: Value,
        key: Value,
    ) -> Result<Value, CommittedValueError> {
        let function_id = self.function_id();
        let instruction_pc = self.pc();
        let vm = self.vm.get_mut();
        let stack = self.stack.get_mut();
        let context = &self.source.context;
        vm.jit_runtime_load_element_value(
            stack,
            context,
            function_id,
            instruction_pc,
            receiver,
            key,
        )
    }

    /// Load one global binding through the owning function's constant pool.
    pub fn load_global(
        &mut self,
        function_id: u32,
        dst: u16,
        name_index: u32,
    ) -> Result<(), CommittedValueError> {
        let vm = self.vm.get_mut();
        let context = &self.source.context;
        let mut frame = self.frame.view_mut().map_err(CommittedValueError::Fatal)?;
        let stack = self.stack.get_mut();
        vm.jit_runtime_load_global(stack, context, &mut frame, function_id, dst, name_index)
    }

    /// The RegExp of the regex literal at constant `index` of function
    /// `function_id`'s chunk, as a value.
    pub fn regexp_literal_value(&mut self, function_id: u32, index: u32) -> Result<Value, VmError> {
        let vm = self.vm.get_mut();
        vm.load_regexp_literal_value(&self.source.context, function_id, index)
    }

    /// Materialize a regular-expression literal.
    pub fn load_regexp(&mut self, dst: u16, index: u32) -> Result<(), VmError> {
        let vm = self.vm.get_mut();
        let context = &self.source.context;
        let mut frame = self.frame.view_mut()?;
        vm.jit_runtime_load_regexp(context, &mut frame, dst, index)
    }

    /// Run the generational write barrier for one property store.
    pub fn write_barrier(&mut self, object: u16, source: u16) -> Result<(), VmError> {
        let vm = self.vm.get_mut();
        let frame = self.frame.view()?;
        vm.jit_runtime_write_barrier(&frame, object, source)
    }

    /// Complete the named-property read identified by its explicit source site.
    ///
    /// The caller supplies one boxed receiver rather than register indices.
    /// Source identity is independent of the published activation. The VM
    /// validates the opcode and decodes the property name and feedback site
    /// from that source function, never from the enclosing native caller.
    pub fn load_property_value(
        &mut self,
        function_id: u32,
        instruction_pc: u32,
        receiver: Value,
    ) -> Result<Value, CommittedValueError> {
        let vm = self.vm.get_mut();
        let stack = self.stack.get_mut();
        let context = self
            .source
            .owner(vm, function_id)
            .map_err(CommittedValueError::Fatal)?;
        vm.jit_runtime_load_property_value(stack, &context, function_id, instruction_pc, receiver)
    }

    /// Complete the named-property write identified by its explicit source site.
    ///
    /// Success means the complete store committed exactly once.
    pub fn store_property_value(
        &mut self,
        function_id: u32,
        instruction_pc: u32,
        receiver: Value,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        let vm = self.vm.get_mut();
        let stack = self.stack.get_mut();
        let context = self
            .source
            .owner(vm, function_id)
            .map_err(CommittedValueError::Fatal)?;
        // Every tier enters the same committed store and publishes the same
        // eligible action facts for subsequent live shared-table probes.
        vm.jit_runtime_store_property_value(
            stack,
            &context,
            function_id,
            instruction_pc,
            receiver,
            value,
        )
    }

    /// Complete one computed `[[Set]]` over boxed SSA values.
    ///
    /// The fixed-value boundary covers arrays, typed arrays, proxies, and
    /// callable setters. Success means the store committed exactly once;
    /// failures are returned for the native entry to park as a throw.
    pub fn store_element_value(
        &mut self,
        receiver: Value,
        key: Value,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        let function_id = self.function_id();
        let instruction_pc = self.pc();
        let vm = self.vm.get_mut();
        let stack = self.stack.get_mut();
        let context = &self.source.context;
        vm.jit_runtime_store_element_value(
            stack,
            context,
            function_id,
            instruction_pc,
            receiver,
            key,
            value,
        )
    }

    /// Commit a value without exposing the destination window.
    pub fn commit(&mut self, dst: u16, value: Value) -> Result<(), VmError> {
        self.write(dst, value)
    }
}

#[cfg(test)]
mod tests {

    use crate::CommittedValueError;

    use otter_bytecode::{
        BytecodeModule, Constant, Function, Instruction, Op, Operand, SourceKind,
    };

    use crate::{
        ExecutionContext, Interpreter, JitElementFamily, Value, VmError,
        test_support::FrameChainFixture,
    };

    fn element_context() -> ExecutionContext {
        let element_operands = vec![
            Operand::Register(0),
            Operand::Register(1),
            Operand::Register(2),
        ];
        ExecutionContext::from_module(
            BytecodeModule {
                module: "runtime-value-element-test.js".to_string(),
                template_sites: Vec::new(),
                source_kind: SourceKind::JavaScript,
                functions: vec![Function {
                    id: 0,
                    name: "elementBoundary".into(),
                    locals: 3,
                    code: vec![
                        Instruction {
                            pc: 0,
                            op: Op::LoadElement,
                            operands: element_operands.clone(),
                        },
                        Instruction {
                            pc: 1,
                            op: Op::LoadElement,
                            operands: element_operands.clone(),
                        },
                        Instruction {
                            pc: 2,
                            op: Op::StoreElement,
                            operands: element_operands.clone(),
                        },
                        Instruction {
                            pc: 3,
                            op: Op::StoreElementStrict,
                            operands: element_operands,
                        },
                        Instruction {
                            pc: 4,
                            op: Op::ReturnUndefined,
                            operands: Vec::new(),
                        },
                    ]
                    .into(),
                    ..Function::default()
                }],
                constants: Vec::new(),
                module_resolutions: Vec::new(),
                module_inits: Vec::new(),
                lazy_environments: Vec::new(),
                function_source: None,
            },
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture")
    }

    fn named_property_module() -> BytecodeModule {
        BytecodeModule {
            module: "runtime-value-property-test.js".to_string(),
            template_sites: Vec::new(),
            source_kind: SourceKind::JavaScript,
            functions: vec![Function {
                id: 0,
                name: "propertyBoundary".into(),
                locals: 4,
                code: vec![
                    Instruction {
                        pc: 0,
                        op: Op::LoadProperty,
                        operands: vec![
                            Operand::Register(0),
                            Operand::Register(1),
                            Operand::ConstIndex(0),
                        ],
                    },
                    Instruction {
                        pc: 1,
                        op: Op::LoadProperty,
                        operands: vec![
                            Operand::Register(0),
                            Operand::Register(1),
                            Operand::ConstIndex(1),
                        ],
                    },
                    Instruction {
                        pc: 2,
                        op: Op::StoreProperty,
                        operands: vec![
                            Operand::Register(1),
                            Operand::ConstIndex(0),
                            Operand::Register(2),
                            Operand::Register(3),
                        ],
                    },
                    Instruction {
                        pc: 3,
                        op: Op::ReturnUndefined,
                        operands: Vec::new(),
                    },
                ]
                .into(),
                ..Function::default()
            }],
            constants: vec![
                Constant::String {
                    utf16: "x".encode_utf16().collect(),
                },
                Constant::String {
                    utf16: "y".encode_utf16().collect(),
                },
            ],
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
            function_source: None,
        }
    }

    fn wide_method_module() -> BytecodeModule {
        BytecodeModule {
            module: "runtime-value-method-test.js".to_string(),
            template_sites: Vec::new(),
            source_kind: SourceKind::JavaScript,
            functions: vec![
                Function {
                    id: 0,
                    name: "wideMethodBoundary".into(),
                    locals: 7,
                    code: vec![
                        Instruction {
                            pc: 0,
                            op: Op::CallMethodValue,
                            operands: vec![
                                Operand::Register(0),
                                Operand::Register(1),
                                Operand::ConstIndex(0),
                                Operand::ConstIndex(5),
                                Operand::Register(2),
                                Operand::Register(3),
                                Operand::Register(4),
                                Operand::Register(5),
                                Operand::Register(6),
                            ],
                        },
                        Instruction {
                            pc: 1,
                            op: Op::ReturnUndefined,
                            operands: Vec::new(),
                        },
                    ]
                    .into(),
                    ..Function::default()
                },
                Function {
                    id: 1,
                    name: "methodTarget".into(),
                    code: vec![Instruction {
                        pc: 0,
                        op: Op::ReturnUndefined,
                        operands: Vec::new(),
                    }]
                    .into(),
                    ..Function::default()
                },
            ],
            constants: (0..=5)
                .map(|index| Constant::String {
                    utf16: if index == 0 { "run" } else { "unused" }
                        .encode_utf16()
                        .collect(),
                })
                .collect(),
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
            function_source: None,
        }
    }

    #[test]
    fn stack_owned_value_elements_use_published_feedback_identity() {
        let context = element_context();
        let mut vm = Interpreter::new().expect("fixture interpreter bootstrap");
        let array =
            crate::array::from_elements_old_for_fixture(&mut vm.gc_heap, [Value::number_f64(4.25)])
                .expect("packed array fixture");
        let receiver = Value::array(array);
        let key = Value::number_i32(0);
        let mut registers = [Value::UNDEFINED, receiver, key];
        FrameChainFixture::with_call(&mut vm, &context, 0, 1, &mut registers, |call| {
            assert_eq!(
                call.load_element_value(call.read(1).unwrap(), key)
                    .expect("value load")
                    .as_f64(),
                Some(4.25)
            );
            call.store_element_value(call.read(1).unwrap(), key, Value::number_f64(9.5))
                .expect("value store");
            assert_eq!(
                call.load_element_value(call.read(1).unwrap(), key)
                    .expect("updated value load")
                    .as_f64(),
                Some(9.5)
            );
        });

        let code_block = context.exec_function(0).expect("test function");
        assert_eq!(
            code_block
                .feedback_at(0)
                .expect("cold feedback cell")
                .element_family(),
            JitElementFamily::Unseen
        );
        assert_eq!(
            code_block
                .feedback_at(1)
                .expect("published-PC feedback cell")
                .element_family(),
            JitElementFamily::DenseFloat64
        );
        assert_eq!(code_block.feedback_epoch(), 1);
    }

    #[test]
    fn computed_store_strictness_comes_from_the_exact_published_opcode() {
        let context = element_context();
        assert!(!context.function_is_strict(0));
        let mut vm = Interpreter::new().unwrap();
        for pc in [2, 3] {
            let mut registers = [
                Value::number_i32(7),
                Value::number_i32(0),
                Value::boolean(true),
            ];
            FrameChainFixture::with_call(&mut vm, &context, 0, pc, &mut registers, |call| {
                let result = call.store_element_value(
                    call.read(0).unwrap(),
                    call.read(1).unwrap(),
                    call.read(2).unwrap(),
                );
                if pc == 3 {
                    assert!(matches!(
                        result,
                        Err(CommittedValueError::JavaScript(VmError::TypeError))
                    ));
                } else {
                    result.expect("sloppy primitive store");
                }
            });
        }
    }

    #[test]
    fn stack_owned_named_properties_use_explicit_source_without_mutating_caller() {
        let mut vm = Interpreter::new().expect("fixture interpreter bootstrap");
        let mut module = named_property_module();
        let mut outer = module.functions[0].clone();
        outer.id = 1;
        outer.name = "enclosingNativeCaller".into();
        outer.code = (0..4)
            .map(|pc| Instruction {
                pc,
                op: Op::ReturnUndefined,
                operands: Vec::new(),
            })
            .collect::<Vec<_>>()
            .into();
        module.functions.push(outer);
        let context = vm
            .link_module(module, crate::source_registry::SourceRegistry::default())
            .expect("valid bytecode fixture");
        let mut receiver = vm
            .allocate_object_literal_value(0)
            .expect("ordinary receiver");
        let mut object = receiver.as_object().expect("ordinary object");
        vm.create_data_property(&mut object, "x", Value::number_i32(11))
            .expect("x fixture");
        vm.create_data_property(&mut object, "y", Value::number_i32(22))
            .expect("y fixture");
        receiver = Value::object(object);
        let mut registers = [
            Value::undefined(),
            receiver,
            Value::number_i32(33),
            Value::undefined(),
        ];
        FrameChainFixture::with_call(&mut vm, &context, 1, 1, &mut registers, |call| {
            let y = call
                .load_property_value(0, call.pc(), call.read(1).unwrap())
                .expect("pc 1 selects y");
            assert_eq!(y.as_i32(), Some(22));

            let x = call
                .load_property_value(0, 0, call.read(1).unwrap())
                .expect("pc 0 selects x");
            assert_eq!(x.as_i32(), Some(11));
            assert_eq!(call.pc(), 1, "source lookup must not mutate the caller PC");
            call.load_property_value(0, 0, call.read(1).unwrap())
                .expect("warmed x load updates CodeBlock CacheIR");

            call.set_pc(2);
            call.store_property_value(0, call.pc(), call.read(1).unwrap(), Value::number_i32(33))
                .expect("pc 2 selects x store");
            call.store_property_value(0, call.pc(), call.read(1).unwrap(), Value::number_i32(33))
                .expect("warmed x store updates CodeBlock CacheIR");
            call.set_pc(0);
            assert_eq!(
                call.load_property_value(0, call.pc(), call.read(1).unwrap())
                    .expect("updated x")
                    .as_i32(),
                Some(33)
            );

            call.set_pc(3);
            assert!(matches!(
                call.load_property_value(0, call.pc(), call.read(1).unwrap()),
                Err(CommittedValueError::Fatal(VmError::InvalidOperand))
            ));
        });
    }

    #[test]
    fn stack_owned_wide_method_span_decodes_count_and_records_exact_target() {
        let mut vm = Interpreter::new().expect("fixture interpreter bootstrap");
        let context = vm
            .link_module(
                wide_method_module(),
                crate::source_registry::SourceRegistry::default(),
            )
            .expect("valid bytecode fixture");
        let mut receiver = vm
            .allocate_object_literal_value(0)
            .expect("ordinary method receiver");
        let mut object = receiver.as_object().expect("method receiver object");
        vm.create_data_property(&mut object, "run", Value::function(1))
            .expect("install bytecode method");
        receiver = Value::object(object);
        let mut registers = [
            Value::undefined(),
            receiver,
            Value::number_i32(10),
            Value::number_i32(20),
            Value::number_i32(30),
            Value::number_i32(40),
            Value::number_i32(50),
        ];
        FrameChainFixture::with_call(&mut vm, &context, 0, 0, &mut registers, |call| {
            let packet = [1, 2, 3, 4, 5, 6].map(|index| call.read(index).unwrap());
            assert!(
                call.call_method_values(&packet)
                    .expect("wide method completion")
                    .is_undefined()
            );
            assert!(matches!(
                call.call_method_values(&packet[..5]),
                Err(CommittedValueError::Fatal(VmError::InvalidOperand))
            ));
            call.set_pc(1);
            assert!(matches!(
                call.call_method_values(&packet),
                Err(CommittedValueError::Fatal(VmError::InvalidOperand))
            ));
        });

        let feedback_site = context
            .property_ic_site(0, 0)
            .expect("method feedback site");
        assert!(matches!(
            vm.method_target_feedback(feedback_site),
            Some(crate::MethodCallFeedback::Mono { method_fid: 1, .. })
        ));
    }

    #[test]
    fn named_store_boundary_publishes_canonical_inline_add_transition() {
        let mut vm = Interpreter::new().expect("fixture interpreter bootstrap");
        let context = vm
            .link_module(
                named_property_module(),
                crate::source_registry::SourceRegistry::default(),
            )
            .expect("valid bytecode fixture");
        let (first, second) = vm.with_handle_scope(|vm, scope| {
            let first = vm
                .allocate_object_literal_value(0)
                .expect("first ordinary receiver");
            let first = vm.scoped_value(scope, first);
            let second = vm
                .allocate_object_literal_value(0)
                .expect("second ordinary receiver");
            let second = vm.scoped_value(scope, second);
            assert!(
                vm.ordinary_set_data_property(
                    vm.escape_scoped(first).as_object().expect("first object"),
                    "anchor",
                    Value::number_i32(1),
                )
                .expect("first anchor")
            );
            assert!(
                vm.ordinary_set_data_property(
                    vm.escape_scoped(second).as_object().expect("second object"),
                    "anchor",
                    Value::number_i32(2),
                )
                .expect("second anchor")
            );
            // The fixture targets the null-prototype transition program so the
            // property key need not already be interned on `%Object.prototype%`.
            let mut first_object = vm.escape_scoped(first).as_object().expect("first object");
            assert!(
                crate::object::set_prototype(&mut first_object, vm.gc_heap_mut(), None,)
                    .expect("null-prototype fixture transition")
            );
            vm.set_scoped(first, Value::object(first_object));
            let mut second_object = vm.escape_scoped(second).as_object().expect("second object");
            assert!(
                crate::object::set_prototype(&mut second_object, vm.gc_heap_mut(), None,)
                    .expect("null-prototype fixture transition")
            );
            vm.set_scoped(second, Value::object(second_object));
            (vm.escape_scoped(first), vm.escape_scoped(second))
        });
        let parent_shape =
            crate::object::shape(first.as_object().expect("first object"), vm.gc_heap()).offset();
        assert_eq!(
            crate::object::shape(second.as_object().expect("second object"), vm.gc_heap()).offset(),
            parent_shape,
            "fresh peers must share the transition parent"
        );

        let mut registers = [first, second, Value::undefined(), Value::undefined()];
        FrameChainFixture::with_call(&mut vm, &context, 0, 2, &mut registers, |call| {
            call.store_property_value(0, call.pc(), call.read(0).unwrap(), Value::number_i32(11))
                .expect("first canonical transition");
            call.store_property_value(0, call.pc(), call.read(1).unwrap(), Value::number_i32(22))
                .expect("installed VM transition replay");
        });
        assert_eq!(
            crate::object::get_own(
                registers[1].as_object().expect("second object"),
                vm.gc_heap(),
                "x",
            )
            .and_then(Value::as_i32),
            Some(22)
        );
    }

    #[test]
    fn virtual_rest_reads_moved_actuals_after_prior_recipes() {
        use crate::deopt::{VirtualObject, VirtualObjectId, VirtualObjectKind};
        let context = element_context();
        let mut vm = Interpreter::new().unwrap();
        for stride in 1..=16 {
            vm.gc_heap_mut().set_gc_stress(stride, false);
            let marker = vm
                .allocate_array_literal_value(
                    0,
                    [Value::number_i32(717)],
                    otter_gc::SitePlacement::Young(0),
                )
                .unwrap();
            let mut actuals = [Value::number_i32(1), marker, marker, Value::number_i32(2)];
            let mut registers = [Value::undefined(); 3];
            let recipes = [
                VirtualObjectKind::FixedArray,
                VirtualObjectKind::RestArray { skip: 1 },
                VirtualObjectKind::RestArray { skip: 9 },
                VirtualObjectKind::FixedArray,
            ]
            .into_iter()
            .enumerate()
            .map(|(index, kind)| VirtualObject {
                id: VirtualObjectId(index as u32),
                kind,
                fields: Box::new([]),
            })
            .collect::<Vec<_>>();
            FrameChainFixture::with_actuals(
                &mut vm,
                &context,
                0,
                1,
                &mut registers,
                &mut actuals,
                |call| {
                    let objects = call.materialize_virtual_objects(&recipes).unwrap();
                    let rest = objects[1].as_array().unwrap();
                    let heap = call.vm.get().gc_heap();
                    let child = crate::array::get(rest, heap, 0);
                    assert_eq!(crate::array::len(rest, heap), 3);
                    assert_eq!(child, crate::array::get(rest, heap, 1));
                    assert_eq!(
                        child,
                        call.frame.view_mut().unwrap().incoming_argument(1).unwrap()
                    );
                    assert_eq!(
                        crate::array::get(child.as_array().unwrap(), heap, 0),
                        Value::number_i32(717)
                    );
                    assert_eq!(crate::array::get(rest, heap, 2), Value::number_i32(2));
                    assert_eq!(crate::array::len(objects[2].as_array().unwrap(), heap), 0);
                },
            );
        }
    }

    #[test]
    fn invalid_late_recipe_is_rejected_before_allocating_the_first_object() {
        use crate::deopt::{
            VirtualMaterializationValue as Input, VirtualObject, VirtualObjectId, VirtualObjectKind,
        };

        let context = element_context();
        let mut vm = Interpreter::new().unwrap();
        let mut registers = [Value::undefined(); 3];
        let before = vm.gc_heap_mut().gc_stats().alloc_bytes_total;
        FrameChainFixture::with_call(&mut vm, &context, 0, 1, &mut registers, |call| {
            for (id, kind, child) in [
                (1, VirtualObjectKind::FixedArray, 1),
                (1, VirtualObjectKind::RestArray { skip: 0 }, 0),
                (2, VirtualObjectKind::FixedArray, 0),
            ] {
                let recipes = [
                    VirtualObject {
                        id: VirtualObjectId(0),
                        kind: VirtualObjectKind::PlainObject,
                        fields: Box::default(),
                    },
                    VirtualObject {
                        id: VirtualObjectId(id),
                        kind,
                        fields: Box::new([Input::VirtualObject(VirtualObjectId(child))]),
                    },
                ];
                assert!(matches!(
                    call.materialize_virtual_objects(&recipes),
                    Err(crate::VmError::InvalidOperand)
                ));
            }
        });
        assert_eq!(vm.gc_heap_mut().gc_stats().alloc_bytes_total, before);
    }

    #[test]
    fn virtual_parent_oom_unwinds_the_temporary_children_and_preserves_the_frame() {
        use crate::deopt::{
            VirtualMaterializationValue, VirtualObject, VirtualObjectId, VirtualObjectKind,
        };

        let context = element_context();
        let mut vm = Interpreter::with_string_heap_cap(4 * 1024 * 1024).unwrap();
        let mut registers = [
            Value::number_i32(91),
            Value::undefined(),
            Value::undefined(),
        ];
        let child = VirtualMaterializationValue::VirtualObject(VirtualObjectId(0));
        let recipes = [
            VirtualObject {
                id: VirtualObjectId(0),
                kind: VirtualObjectKind::PlainObject,
                fields: Box::default(),
            },
            VirtualObject {
                id: VirtualObjectId(1),
                kind: VirtualObjectKind::FixedArray,
                fields: vec![child; 2048].into_boxed_slice(),
            },
        ];
        vm.gc_heap_mut().set_gc_stress(0, false);
        vm.gc_heap_mut().collect_full(&mut |_| {}).unwrap();
        let heap = vm.gc_heap_mut();
        // Admit the first object, but leave less than the parent's elements.
        let pressure = heap.max_heap_bytes() - heap.stats().allocated_bytes as u64 - 4096;
        heap.reserve_bytes_with_roots(pressure, &mut |_| {})
            .unwrap();
        heap.set_gc_stress(1, true);
        let before = heap.gc_stats().alloc_bytes_total;
        FrameChainFixture::with_call(&mut vm, &context, 0, 1, &mut registers, |call| {
            let err = call.materialize_virtual_objects(&recipes).unwrap_err();
            assert!(matches!(err, crate::VmError::OutOfMemory { .. }), "{err:?}");
            assert_eq!(call.read(0).unwrap(), Value::number_i32(91));
        });
        assert!(
            vm.gc_heap_mut().gc_stats().alloc_bytes_total > before,
            "the child was allocated"
        );
        vm.gc_heap_mut().release_bytes(pressure);
        vm.gc_heap_mut().collect_full(&mut |_| {}).unwrap();
        FrameChainFixture::with_call(&mut vm, &context, 0, 1, &mut registers, |call| {
            let objects = call.materialize_virtual_objects(&recipes).unwrap();
            assert_eq!(objects.len(), 2);
            for index in [0, 2047] {
                assert_eq!(
                    call.load_element_value(objects[1], Value::number_i32(index))
                        .unwrap(),
                    objects[0]
                );
            }
        });
    }

    #[test]
    fn virtual_materialization_roots_nested_objects_across_allocations() {
        use crate::deopt::{
            VirtualMaterializationValue, VirtualObject, VirtualObjectId, VirtualObjectKind,
        };

        let context = element_context();
        let mut vm = Interpreter::new().expect("fixture interpreter bootstrap");
        let scalar_object = vm
            .allocate_array_literal_value(
                0,
                [Value::number_i32(99)],
                otter_gc::SitePlacement::Young(0),
            )
            .expect("scalar array field");
        let mut registers = [Value::undefined(); 3];
        registers[0] = scalar_object;
        let recipes = [
            VirtualObject {
                id: VirtualObjectId(0),
                kind: VirtualObjectKind::FixedArray,
                fields: Box::new([VirtualMaterializationValue::Value(Value::number_i32(7))]),
            },
            VirtualObject {
                id: VirtualObjectId(1),
                kind: VirtualObjectKind::FixedArray,
                fields: Box::new([
                    VirtualMaterializationValue::VirtualObject(VirtualObjectId(0)),
                    VirtualMaterializationValue::Value(scalar_object),
                ]),
            },
        ];

        FrameChainFixture::with_call(&mut vm, &context, 0, 1, &mut registers, |call| {
            let objects = call
                .materialize_virtual_objects(&recipes)
                .expect("nested virtual graph");
            assert_eq!(objects.len(), 2);
            assert_eq!(
                call.load_element_value(objects[1], Value::number_i32(0))
                    .expect("parent element"),
                objects[0]
            );
            let scalar_field = call
                .load_element_value(objects[1], Value::number_i32(1))
                .expect("rooted scalar field");
            assert_eq!(
                call.load_element_value(scalar_field, Value::number_i32(0))
                    .expect("rooted scalar field contents"),
                Value::number_i32(99)
            );
            assert_eq!(
                call.load_element_value(objects[0], Value::number_i32(0))
                    .expect("child element"),
                Value::number_i32(7)
            );
        });
    }

    #[test]
    fn named_store_default_prototype_keeps_cell_rhs_on_canonical_boundary() {
        let mut vm = Interpreter::new().expect("fixture interpreter bootstrap");
        let context = vm
            .link_module(
                named_property_module(),
                crate::source_registry::SourceRegistry::default(),
            )
            .expect("valid bytecode fixture");
        let (first, second, first_rhs, second_rhs) = vm.with_handle_scope(|vm, scope| {
            let first = vm
                .allocate_object_literal_value(0)
                .expect("first ordinary peer");
            let first = vm.scoped_value(scope, first);
            let second = vm
                .allocate_object_literal_value(0)
                .expect("second ordinary peer");
            let second = vm.scoped_value(scope, second);
            let first_rhs = vm.allocate_object_literal_value(0).expect("first cell RHS");
            let first_rhs = vm.scoped_value(scope, first_rhs);
            let second_rhs = vm
                .allocate_object_literal_value(0)
                .expect("second cell RHS");
            let second_rhs = vm.scoped_value(scope, second_rhs);
            assert!(
                vm.ordinary_set_data_property(
                    vm.escape_scoped(first)
                        .as_object()
                        .expect("first ordinary peer"),
                    "anchor",
                    Value::number_i32(1),
                )
                .expect("first peer anchor")
            );
            assert!(
                vm.ordinary_set_data_property(
                    vm.escape_scoped(second)
                        .as_object()
                        .expect("second ordinary peer"),
                    "anchor",
                    Value::number_i32(2),
                )
                .expect("second peer anchor")
            );
            assert!(
                vm.ordinary_set_data_property(
                    vm.escape_scoped(first_rhs)
                        .as_object()
                        .expect("first cell RHS object"),
                    "marker",
                    Value::number_i32(41),
                )
                .expect("first RHS marker")
            );
            assert!(
                vm.ordinary_set_data_property(
                    vm.escape_scoped(second_rhs)
                        .as_object()
                        .expect("second cell RHS object"),
                    "marker",
                    Value::number_i32(42),
                )
                .expect("second RHS marker")
            );
            (
                vm.escape_scoped(first),
                vm.escape_scoped(second),
                vm.escape_scoped(first_rhs),
                vm.escape_scoped(second_rhs),
            )
        });
        let first_object = first.as_object().expect("first peer object");
        let second_object = second.as_object().expect("second peer object");
        let parent_shape = crate::object::shape(first_object, vm.gc_heap()).offset();
        assert_eq!(
            crate::object::shape(second_object, vm.gc_heap()).offset(),
            parent_shape,
            "fresh peers must share the default-prototype parent shape"
        );
        let first_prototype = crate::object::prototype(first_object, vm.gc_heap())
            .expect("ordinary object must use Object.prototype");
        assert_eq!(
            crate::object::prototype(second_object, vm.gc_heap()),
            Some(first_prototype),
            "both peers must retain the realm's ordinary Object.prototype"
        );
        assert!(
            crate::object::prototype(first_prototype, vm.gc_heap()).is_none(),
            "Object.prototype must be the terminal direct prototype"
        );

        let mut registers = [first, second, first_rhs, second_rhs];
        FrameChainFixture::with_call(&mut vm, &context, 0, 2, &mut registers, |call| {
            call.store_property_value(0, call.pc(), call.read(0).unwrap(), call.read(2).unwrap())
                .expect("first canonical Cell store");
            call.store_property_value(0, call.pc(), call.read(1).unwrap(), call.read(3).unwrap())
                .expect("second canonical Cell store");
        });

        for (receiver, rhs, marker) in [
            (registers[0], registers[2], 41),
            (registers[1], registers[3], 42),
        ] {
            let stored = crate::object::get_own(
                receiver.as_object().expect("relocated peer object"),
                vm.gc_heap(),
                "x",
            )
            .expect("transition must install x");
            assert_eq!(stored, rhs, "transition must preserve exact Cell identity");
            assert_eq!(
                crate::object::get_own(
                    stored.as_object().expect("stored Cell RHS"),
                    vm.gc_heap(),
                    "marker",
                )
                .and_then(Value::as_i32),
                Some(marker),
                "stored Cell payload must survive both transition paths"
            );
        }
    }

    #[test]
    fn named_store_transition_encodes_direct_terminal_prototype_guard() {
        let mut vm = Interpreter::new().expect("fixture interpreter bootstrap");
        let context = vm
            .link_module(
                named_property_module(),
                crate::source_registry::SourceRegistry::default(),
            )
            .expect("valid bytecode fixture");
        let (prototype, first, second) = vm.with_handle_scope(|vm, scope| {
            let prototype =
                Value::object(vm.alloc_bare_object().expect("clean terminal prototype"));
            let prototype = vm.scoped_value(scope, prototype);
            let first = vm
                .allocate_object_literal_value(0)
                .expect("first direct-prototype receiver");
            let first = vm.scoped_value(scope, first);
            let second = vm
                .allocate_object_literal_value(0)
                .expect("second direct-prototype receiver");
            let second = vm.scoped_value(scope, second);
            for receiver in [first, second] {
                let mut object = vm.escape_scoped(receiver).as_object().expect("receiver");
                let parent = vm.escape_scoped(prototype).as_object().expect("prototype");
                assert!(
                    crate::object::set_prototype(&mut object, vm.gc_heap_mut(), Some(parent))
                        .expect("fixture prototype transition")
                );
                vm.set_scoped(receiver, Value::object(object));
            }
            (
                vm.escape_scoped(prototype),
                vm.escape_scoped(first),
                vm.escape_scoped(second),
            )
        });
        let mut registers = [prototype, first, second, Value::undefined()];
        FrameChainFixture::with_call(&mut vm, &context, 0, 2, &mut registers, |call| {
            call.store_property_value(0, call.pc(), call.read(1).unwrap(), Value::number_i32(7))
                .expect("first direct-prototype transition");
            call.store_property_value(0, call.pc(), call.read(2).unwrap(), Value::number_i32(9))
                .expect("transition replay");
        });
    }

    #[test]
    fn strict_named_store_boundary_rejects_non_extensible_receiver() {
        let mut vm = Interpreter::new().expect("fixture interpreter bootstrap");
        let mut module = named_property_module();
        module.functions[0].is_strict = true;
        let context = vm
            .link_module(module, crate::source_registry::SourceRegistry::default())
            .expect("valid bytecode fixture");
        let receiver = vm
            .allocate_object_literal_value(0)
            .expect("ordinary receiver");
        let mut receiver_object = receiver.as_object().expect("receiver object");
        crate::object::prevent_extensions(&mut receiver_object, vm.gc_heap_mut())
            .expect("non-extensible fixture transition");
        let receiver = Value::object(receiver_object);

        let mut registers = [
            receiver,
            Value::undefined(),
            Value::undefined(),
            Value::undefined(),
        ];
        FrameChainFixture::with_call(&mut vm, &context, 0, 2, &mut registers, |call| {
            assert!(
                call.store_property_value(
                    0,
                    call.pc(),
                    call.read(0).unwrap(),
                    Value::number_i32(1)
                )
                .is_err(),
                "strict StoreProperty must throw instead of using construction-time set"
            );
        });
        assert_eq!(
            crate::object::get_own(
                registers[0].as_object().expect("rooted receiver"),
                vm.gc_heap(),
                "x",
            ),
            None,
            "the rejected store must not mutate the receiver"
        );
    }
}
