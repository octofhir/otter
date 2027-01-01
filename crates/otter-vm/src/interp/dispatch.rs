//! Activation driver and effect boundaries of the bytecode interpreter.
//!
//! # Contents
//! - [Transfer] is the direct exit to the trampoline. [OpStep] covers
//!   successful handlers. [Failure] keeps explicit throws separate from VM errors.
//! - Each JS invocation runs on its published activation until transfer or return.
//! - One exhaustive opcode match serves ordinary execution, observation and OSR.
//! - Literal arms select the allocator before borrowing its source registers.
//! - [OpRun] owns one activation run and its weighted charge.
//! - [scalar] evaluates numeric operands and branch predicates on the live register bank.
//! - [calls] consumes register arguments under the current run policy.
//! - [properties] resolves each property probe through its remaining effects.
//! - [registers] owns frame inputs, conversions and lexical slot access.
//! - [super::dispatch_ops] owns reentrant operations and child continuations.
//!
//! # Invariants
//! The source PC is visible before any observer or effect. Register hits and
//! effectful instructions share the same work charge and branch policy.
//! The trampoline turn supplies the owning chunk, admitted body and active
//! frame index. Restored callers waiting for a child never enter this loop.
//! A pending call keeps its source PC until successful delivery.
//! Only a successful register operation advances its PC. A taken backedge
//! polls before changing PC, including a self-loop. Only published activations
//! enter the VM, OSR or a collecting operation. Operand registers stay rooted
//! until the handler commits or stages its continuation.
//!
//! # See also
//! - [super::jit_retraining] for deopt replacement admission.
//! - [crate::arithmetic_dispatch] for primitive kernels and guest conversion.
#![forbid(unsafe_code)]
mod bindings;
mod calls;
mod properties;
mod registers;
mod scalar;
use super::call_dispatch::Failure::{self, Operation};
use super::dispatch_ops::OpStep;
use crate::activation_stack::{DispatchFrame, Transfer};
use crate::literal_allocation::{LiteralFields, LiteralRegisters};
use crate::native_abi::NativeResultPair;
use crate::runtime_activation::CommittedValueError::{Fatal, JavaScript};
use crate::*;
use otter_bytecode::wordcode::Instruction as WordInstruction;

/// The dispatch policy is fixed from entry to the next transfer or unwind.
/// Unobserved instructions keep the PC local until an effect. Observation
/// publishes it before the instruction. Enforcement also commits its weight
/// before the operation so a rejected instruction has no guest effects.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StepMode {
    Plain,
    Observe,
    Enforce,
}

/// A view of one admitted source and its executing activation. An optional
/// tier consumer is the sole reason to collect compilation feedback.
pub(super) struct OpRun<'c, 's> {
    pub(super) context: &'c ExecutionContext,
    pub(super) activation: &'c mut DispatchFrame<'s>,
    pub(super) top_idx: usize,
    pub(super) function: &'c CodeBlock,
    pub(super) function_id: u32,
    pub(super) tier: Option<&'c CodeBlock>,
    mode: StepMode,
    trace_name: Option<&'c str>,
    work: u64,
}

impl<'c, 's> OpRun<'c, 's> {
    pub(super) fn new(
        vm: &Interpreter,
        context: &'c ExecutionContext,
        function: &'c CodeBlock,
        activation: &'c mut DispatchFrame<'s>,
        top_idx: usize,
    ) -> Self {
        let mode = if vm.work_budget.enforces_on_exceedance() {
            StepMode::Enforce
        } else if vm.cpu_profiler.is_some() || vm.tracer.is_some() {
            StepMode::Observe
        } else {
            StepMode::Plain
        };
        let function_id = activation.frame().function_id;
        let trace_name = vm
            .tracer
            .as_ref()
            .and_then(|_| context.function(function_id))
            .map(|source| source.name.as_str());
        Self {
            context,
            activation,
            top_idx,
            function,
            function_id,
            mode,
            trace_name,
            tier: vm.jit_hook.as_ref().map(|_| function),
            work: 0,
        }
    }

    /// Both passive native calls and constructor prefixes require an
    /// uninterrupted interpreter run with no individual step observers.
    fn allows_unobserved_call(&self, vm: &Interpreter) -> bool {
        self.tier.is_none()
            && self.mode == StepMode::Plain
            && !vm.optimizing_tier_policy.has_retraining()
    }

    /// A hook has already published this instruction. Only the plain run
    /// can still owe its source PC to a collecting or reentrant operation.
    pub(super) fn publish(&mut self, pc: u32) -> &mut Self {
        if self.mode == StepMode::Plain {
            self.activation.frame_mut().pc = pc;
        }
        self
    }

    /// Cold convergence of already published effects and register-only
    /// failures. A pending getter can likewise come from a hit or a miss.
    pub(super) fn ensure_pc(&mut self, pc: u32) {
        if self.activation.frame().pc != pc {
            self.activation.frame_mut().pc = pc;
        }
    }

    /// Reborrow after any guest calls and commit before advancing.
    pub(super) fn write_result(
        &mut self,
        dst: u16,
        value: Value,
    ) -> Result<OpStep, CommittedValueError> {
        write_register(self.activation.frame_mut(), dst, value).map_err(Fatal)?;
        Ok(OpStep::Next)
    }

    /// Budget enforcement precedes sampling and tracing. The tracer sees
    /// the incoming register bank and canonical byte position.
    fn observe(
        &mut self,
        vm: &mut Interpreter,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<(), VmError> {
        self.activation.frame_mut().pc = instr.instruction_pc;
        if self.mode == StepMode::Enforce {
            vm.work_budget_stats
                .record_work(u64::from(instr.work_units()));
            vm.check_enforced_slice()?;
        } else {
            self.work = self.work.wrapping_add(u64::from(instr.work_units()));
        }
        if let Some(mut profiler) = vm.cpu_profiler.take() {
            profiler.maybe_sample_dispatch(vm, self.context);
            vm.cpu_profiler = Some(profiler);
        }
        if let Some(tracer) = vm.tracer.as_deref_mut() {
            tracer.on_step(&inspect::StepEvent {
                frame_depth: self.top_idx + 1,
                function_id: self.function_id,
                function_name: self.trace_name.unwrap_or("<unknown>"),
                byte_pc: self
                    .function
                    .instruction_byte_pc(instr.instruction_pc as usize)
                    .ok_or(VmError::MissingReturn)?,
                op: instr.op,
                operands: self.function.operand_view(instr),
                registers: self.activation.frame().registers.cells(),
            });
        }
        Ok(())
    }
}

/// Source opcodes an interpreter run entered but has not yet charged to its
/// CodeBlock's tier-policy cell. Publishing on drop covers every way a run
/// leaves; the cell outlives the run because its CodeBlock does.
pub(super) struct PendingSourceWork<'a> {
    cell: &'a crate::native_abi::SourceWork,
    pending: u64,
    osr_header: u32,
    osr_wakeup: u64,
}

impl<'a> PendingSourceWork<'a> {
    #[inline]
    pub(super) fn new(cell: &'a crate::native_abi::SourceWork) -> Self {
        Self {
            cell,
            pending: 0,
            osr_header: 0,
            osr_wakeup: 0,
        }
    }

    #[inline]
    pub(super) fn count(&mut self) {
        self.pending += 1;
    }

    #[inline]
    pub(super) fn publish(&mut self) {
        if self.pending != 0 {
            self.cell.charge(std::mem::take(&mut self.pending));
        }
    }

    /// A different loop may have its own installed entry. Retraining needs
    /// the exact interpreted backedges; a finished worker bypasses the
    /// pending work window so its result is visible on this backedge.
    #[inline]
    pub(super) fn osr_due(&self, header: u32, vm: &Interpreter) -> bool {
        self.osr_header != header
            || self.pending >= self.osr_wakeup
            || vm.optimizing_tier_policy.has_retraining()
            || vm.jit_compile_queue().has_finished()
    }

    pub(super) fn defer_osr(&mut self, header: u32, additional_work: u64) {
        self.osr_header = header;
        self.osr_wakeup = self.pending + additional_work;
    }
}

impl Drop for PendingSourceWork<'_> {
    #[inline]
    fn drop(&mut self) {
        self.publish();
    }
}

impl Interpreter {
    /// Own both normal and abrupt exits. A non-enforcing run hands off one
    /// weight to the isolate, including the last attempted opcode on error.
    pub(super) fn dispatch_ticks(
        &mut self,
        context: &ExecutionContext,
        function: &CodeBlock,
        activation: &mut DispatchFrame<'_>,
        top_idx: usize,
    ) -> Result<Transfer, Failure> {
        let mut run = OpRun::new(self, context, function, activation, top_idx);
        let result = self.execute_words(&mut run);
        if run.mode != StepMode::Enforce {
            self.work_budget_stats.record_work(run.work);
        }
        result
    }

    fn execute_words(&mut self, run: &mut OpRun<'_, '_>) -> Result<Transfer, Failure> {
        use crate::arithmetic_dispatch::{UnaryNumeric, compare_numbers, fold_numbers};
        use BinaryOperator as B;
        let context = run.context;
        let function_id = run.function_id;
        let code = &run.function.code;
        let tier = run.tier;
        let mut source_work = tier.map(|body| PendingSourceWork::new(body.source_work()));
        let mut pc = run.activation.frame().pc;
        // A proven constructor prefix accounts for its stores only. Its
        // terminal ReturnUndefined enters the ordinary return arm once.
        if pc == 0
            && run.activation.frame().is_construct()
            && run.allows_unobserved_call(self)
            && !code
                .wordcode()
                .instructions()
                .first()
                .is_some_and(|word| word.op == Op::ReturnUndefined)
            && let Some((terminal, units)) =
                self.initialize_constructed_fields(run.activation.frame())
        {
            pc = terminal;
            run.work = units;
            debug_assert!(
                code.get(pc as usize)
                    .is_some_and(|word| word.op == Op::ReturnUndefined)
            );
        }

        loop {
            debug_assert!(run.activation.is_current());
            let index = pc as usize;
            let Some(view) = code.get(index) else {
                run.ensure_pc(pc);
                return Err(Operation(JavaScript(VmError::MissingReturn)));
            };
            if let Some(source) = &mut source_work {
                source.count();
            }
            if run.mode == StepMode::Plain {
                run.work = run.work.wrapping_add(u64::from(view.work_units()));
            } else {
                run.observe(self, view).map_err(JavaScript)?;
            }

            // Direct operations borrow the bank only for this word. Every
            // collecting or reentrant operation publishes the source first.
            let registers = run.activation.frame().registers.cells();
            // Keep the operation constant through the Number kernel. Only a
            // coercion miss needs a runtime operator. The tier observes inputs
            // for comparisons and immediates, plus the result for register math.
            macro_rules! binary {
                ($op:ident) => {{
                    const OP: B = B::from_opcode(Op::$op).expect("binary dispatch");
                    const IMM: bool =
                        otter_bytecode::scalar_semantics::register_variant(Op::$op).is_some();
                    const RESULT: bool = !IMM && !OP.is_comparison();
                    let inputs @ (dst, lhs, rhs) = scalar::operands::<IMM>(&view, registers);
                    if let (Some(a), Some(b)) = (lhs.as_number(), rhs.as_number()) {
                        let cell = tier.and_then(|f| f.feedback_recorder_at(index));
                        let value = if OP.is_comparison() {
                            if let Some(cell) = cell {
                                cell.record_numeric(a, b, None);
                            }
                            Value::boolean(compare_numbers(OP, a, b))
                        } else {
                            let result = fold_numbers(OP, a, b);
                            if let Some(cell) = cell {
                                cell.record_numeric(a, b, RESULT.then_some(result));
                            }
                            Value::number(result)
                        };
                        registers[dst as usize].set(value);
                        Ok(OpStep::Next)
                    } else {
                        self.binary_miss(run, view, OP, inputs, RESULT)
                    }
                }};
            }
            let step = match view.op {
                Op::Move => run.write_result(
                    view.first_register(),
                    registers[view.direct_word(1) as usize].get(),
                ),
                Op::LoadUndefined => run.write_result(view.first_register(), Value::UNDEFINED),
                Op::LoadHole => run.write_result(view.first_register(), Value::hole()),
                Op::LoadInt32 => run.write_result(
                    view.first_register(),
                    Value::number_i32(view.direct_word(1) as i32),
                ),
                Op::LoadPrimitive => run.write_result(
                    view.first_register(),
                    Value::from_abi_bits(u64::from(view.direct_word(1))),
                ),
                Op::ToNumber | Op::ToNumeric | Op::ToObject | Op::ToPropertyKey | Op::TypeOf => {
                    self.convert_register(run, view)
                }
                Op::ToPrimitive => self.primitive_register(run, view),
                Op::Neg | Op::BitwiseNot => {
                    let op = if view.op == Op::Neg {
                        UnaryNumeric::Neg
                    } else {
                        UnaryNumeric::BitwiseNot
                    };
                    self.unary_registers(
                        run,
                        pc,
                        view.first_register(),
                        view.direct_word(1) as u16,
                        op,
                    )
                }
                Op::Increment => {
                    let (dst, src, delta) = view.triple();
                    self.unary_registers(run, pc, dst, src, UnaryNumeric::Increment(delta as i32))
                }
                Op::Add => binary!(Add),
                Op::AddImm => binary!(AddImm),
                Op::Sub => binary!(Sub),
                Op::SubImm => binary!(SubImm),
                Op::Mul => binary!(Mul),
                Op::Div => binary!(Div),
                Op::Rem => binary!(Rem),
                Op::Pow => binary!(Pow),
                Op::BitwiseAnd => binary!(BitwiseAnd),
                Op::BitwiseAndImm => binary!(BitwiseAndImm),
                Op::BitwiseOr => binary!(BitwiseOr),
                Op::BitwiseXor => binary!(BitwiseXor),
                Op::Shl => binary!(Shl),
                Op::Shr => binary!(Shr),
                Op::Ushr => binary!(Ushr),
                Op::LessThan => binary!(LessThan),
                Op::LessThanImm => binary!(LessThanImm),
                Op::LessEq => binary!(LessEq),
                Op::GreaterThan => binary!(GreaterThan),
                Op::GreaterEq => binary!(GreaterEq),
                Op::Equal | Op::NotEqual | Op::LooseEqual | Op::LooseNotEqual => {
                    self.equality_registers(run, view, scalar::operands::<false>(&view, registers))
                }
                Op::EqualImm | Op::NotEqualImm => {
                    self.equality_registers(run, view, scalar::operands::<true>(&view, registers))
                }
                Op::Jump | Op::JumpIfTrue | Op::JumpIfFalse | Op::JumpIfNullish => {
                    if !scalar::branch_taken(self, &view, registers, index, tier) {
                        pc += 1;
                        continue;
                    }
                    let offset = view.direct_word(0) as i32;
                    let target = i64::from(pc) + 1 + i64::from(offset);
                    let Ok(target) = u32::try_from(target) else {
                        run.publish(pc);
                        return Err(Operation(JavaScript(VmError::InvalidOperand)));
                    };
                    if offset < 0 {
                        if self.interrupt.is_set() {
                            run.publish(pc);
                            return Err(Operation(JavaScript(VmError::Interrupted)));
                        }
                        if let Some(source) = &mut source_work
                            && source.osr_due(target, self)
                        {
                            // OSR observes the destination, even with step hooks.
                            run.activation.frame_mut().pc = target;
                            if let Some(entry) = self
                                .note_backedge_and_maybe_osr(
                                    run.activation.stack(),
                                    context,
                                    run.top_idx,
                                    source,
                                )
                                .map_err(JavaScript)?
                            {
                                return Ok(Transfer::Tier(entry));
                            }
                        }
                    }
                    pc = target;
                    continue;
                }
                Op::LoadElement => self.op_load_element(run, view),
                Op::StoreElement | Op::StoreElementStrict => self.op_store_element(run, view),
                Op::LoadProperty => self.op_load_property(run, view),
                Op::StoreProperty | Op::StorePropertyStrict => self.op_store_property(run, view),
                Op::HasProperty | Op::HasNamedProperty => self.op_has_property(run, view),
                Op::LoadContextSlot | Op::LoadContextSlotChecked => self.read_slot(run, view),
                Op::StoreContextSlot | Op::StoreContextSlotChecked | Op::BindThisContextSlot => {
                    self.write_slot(run, view)
                }
                Op::IteratorNext => self.op_iterator_next(run, view),
                Op::LoadArgumentsLength | Op::LoadMappedArgument | Op::LoadArgumentsElement => {
                    self.read_argument(run, view)
                }
                Op::LoadGlobalOrThrow => self.read_global(
                    run,
                    view,
                    otter_bytecode::opcode_schema::BindingMissing::Throw,
                ),
                Op::LoadGlobalOrUndefined => self.read_global(
                    run,
                    view,
                    otter_bytecode::opcode_schema::BindingMissing::Undefined,
                ),
                Op::GlobalBindingExists | Op::StoreGlobalBinding | Op::StoreGlobalChecked => {
                    self.global_binding(run, view)
                }
                Op::CreateContext | Op::CopyContext => {
                    self.op_allocate_context(run.publish(pc), view)
                }
                Op::NewObject => {
                    run.publish(pc);
                    self.allocate_object_literal_value(function_id)
                        .map_err(JavaScript)
                        .and_then(|object| run.write_result(view.reg(0), object))
                }
                Op::NewObjectLiteral => {
                    self.op_literal(run.publish(pc), view, |vm, activation, site| {
                        let (first, sources) = view.object_registers();
                        let shape = vm.literal_shape(
                            context,
                            function_id,
                            first,
                            LiteralFields::Registers(sources.len()),
                        )?;
                        let fields =
                            LiteralRegisters::new(activation.frame().registers.cells(), sources);
                        object::alloc_register_object(&mut vm.gc_heap, shape, fields, site)
                            .map(Value::object)
                    })
                }
                Op::NewArray => self.op_literal(run.publish(pc), view, |vm, activation, site| {
                    let elements = LiteralRegisters::new(
                        activation.frame().registers.cells(),
                        view.array_registers(),
                    );
                    vm.alloc_array_at_site(array::DenseInput::Registers(elements), site)
                        .map(Value::array)
                }),
                Op::NewArrayBoilerplate => self.op_literal(run.publish(pc), view, |vm, _, site| {
                    vm.allocate_boilerplate_in_active_realm(
                        context,
                        function_id,
                        view.const_word(1),
                        site,
                    )
                }),
                Op::LoadString | Op::LoadBigInt => self.read_literal(run, view),
                Op::LogicalNot
                | Op::IsEvalIntrinsic
                | Op::LoadGlobalThis
                | Op::TestTypeOf
                | Op::LoadNumber
                | Op::LoadThis
                | Op::LoadNewTarget
                | Op::LoadSelf
                | Op::LoadClosureContext
                | Op::SymbolLoad => self.load_value(run, view),
                Op::Call
                | Op::CallWithThis
                | Op::New
                | Op::TailCall
                | Op::CallSpread
                | Op::SuperConstruct
                | Op::NewSpread
                | Op::SuperConstructSpread
                | Op::CallForwardArguments => self.op_call(run.publish(pc), view),
                Op::CallMethodValue => self.op_call_method_value(run.publish(pc), view),
                Op::Throw => {
                    let value = registers[view.first_register() as usize].get();
                    run.publish(pc);
                    return Err(Failure::Throw { value, pc });
                }
                Op::Return | Op::ReturnUndefined => {
                    let value = if view.op == Op::Return {
                        registers[view.first_register() as usize].get()
                    } else {
                        Value::UNDEFINED
                    };
                    run.publish(pc);
                    return self
                        .complete_activation(run.activation, value, None)
                        .map(|value| Transfer::Complete(NativeResultPair::success(value)))
                        .map_err(|error| Operation(JavaScript(error)));
                }
                Op::ReturnDerived => self.op_return_derived(run.publish(pc), view),
                Op::Await => self.op_await(run.publish(pc), view),
                Op::YieldDelegate | Op::Yield | Op::GeneratorStart => {
                    self.op_suspend_generator(run.publish(pc), view)
                }
                Op::Instanceof | Op::GetPrototype | Op::SetPrototype => {
                    self.op_object_protocol(run.publish(pc), view)
                }
                Op::GetIterator
                | Op::IteratorClose
                | Op::GetAsyncIterator
                | Op::AsyncIteratorReturn
                | Op::CheckIteratorResult => self.op_iterator_record(run.publish(pc), view),
                Op::LoadSuperProperty
                | Op::SetSuperProperty
                | Op::LoadSuperElement
                | Op::SetSuperElement => self.op_super_access(run.publish(pc), view),
                Op::DeleteProperty | Op::DeleteElement => self.op_delete(run.publish(pc), view),
                Op::Eval => self.op_eval(run.publish(pc), view),
                Op::CollectArguments | Op::CollectRest => {
                    self.op_collect_arguments(run.publish(pc), view)
                }
                Op::MakeFunction
                | Op::MakeClosure
                | Op::LoadRegExp
                | Op::GetTemplateObject
                | Op::NewPrivateName
                | Op::EvaluateModule => self.op_load_constant(run.publish(pc), view),
                Op::NewError => self.op_new_error(run.publish(pc), view),
                Op::MakeClass | Op::ClassCheck | Op::SetFunctionName | Op::BindThisValue => {
                    self.op_class_initialization(run.publish(pc), view)
                }
                Op::LoadLookupSlot
                | Op::LoadLookupGlobal
                | Op::TypeofLookupGlobal
                | Op::ResolveExtension
                | Op::LoadExtension
                | Op::StoreExtension
                | Op::DeleteExtension
                | Op::DeleteGlobalBinding
                | Op::DeclareEvalVar
                | Op::StoreVarScope
                | Op::DeclareGlobalVar
                | Op::DeclareGlobalLex
                | Op::DefineGlobalVar
                | Op::DefineGlobalFunction
                | Op::ValidateGlobalDecl
                | Op::InitGlobalLex => self.op_binding(run.publish(pc), view),
                Op::DefineDataProperty
                | Op::DefineMember
                | Op::DefineOwnProperty
                | Op::CopyDataProperties => self.op_property_effect(run.publish(pc), view),
                Op::PrivateGet
                | Op::PrivateSet
                | Op::PrivateBrandCheck
                | Op::ImportNamespace
                | Op::LoadImportBinding
                | Op::MarkModuleEvaluated
                | Op::StarReexport
                | Op::ImportMetaResolve => self.op_private_or_module(run.publish(pc), view),
                Op::ArrayPush | Op::SpreadAppend => self.op_array_append(run.publish(pc), view),
                Op::TdzError => Err(JavaScript(VmError::TemporalDeadZone {
                    local_index: view.const_word(0),
                })),
                Op::ImportNamespaceDynamic => self.op_dynamic_import(run.publish(pc), view),
                Op::ForInKeys => self.op_for_in_keys(run.publish(pc), view),
            };
            match step {
                Ok(OpStep::Next) => {
                    debug_assert!(run.activation.is_current());
                    debug_assert!(!run.activation.stack().has_pending_call());
                    debug_assert!(
                        !run.activation
                            .frame()
                            .header
                            .flags
                            .contains(crate::native_abi::NativeFrameFlags::COMPLETED)
                    );
                    pc += 1;
                }
                Ok(OpStep::Call) => {
                    debug_assert_eq!(run.activation.frame().pc, pc);
                    return Ok(Transfer::Call);
                }
                Ok(OpStep::Return(value)) => {
                    return Ok(Transfer::Complete(NativeResultPair::success(value)));
                }
                Err(error) => {
                    if run.activation.is_current() {
                        run.ensure_pc(pc);
                    }
                    return Err(Operation(error));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_bytecode::Operand;

    #[test]
    fn context_load_can_replace_its_base_before_warm_typeof() {
        use otter_bytecode::{
            ContextCoord, FunctionCodeBuilder,
            Operand::{Imm32, Register},
            ScopeDescriptor, ScopeKind, SlotDescriptor, SlotKind,
        };
        let mut vm = Interpreter::new().unwrap();
        let mut module = crate::test_support::minimal_bytecode_module("context-load.js");
        let function = &mut module.functions[0];
        function.scopes = vec![ScopeDescriptor {
            kind: ScopeKind::Body,
            flags: Default::default(),
            slots: vec![SlotDescriptor {
                name: "x".into(),
                kind: SlotKind::Let,
                exported: false,
            }],
        }]
        .into();
        let mut code = FunctionCodeBuilder::new();
        let coordinate = ContextCoord::new(0, 0).unwrap().to_imm32();
        code.push(Op::LoadUndefined, &[Register(0)]);
        code.push(Op::CreateContext, &[Register(1), Register(0), Imm32(0)]);
        code.push(Op::LoadInt32, &[Register(0), Imm32(71)]);
        code.push(
            Op::StoreContextSlot,
            &[Register(0), Register(1), Imm32(coordinate)],
        );
        code.push(
            Op::LoadContextSlot,
            &[Register(0), Register(1), Imm32(coordinate)],
        );
        // The conditional consumes the value from the preceding load.
        code.push(Op::JumpIfTrue, &[Imm32(1), Register(0)]);
        code.push(Op::ReturnUndefined, &[]);
        code.push(
            Op::StoreContextSlotChecked,
            &[Register(0), Register(1), Imm32(coordinate)],
        );
        code.push(Op::TypeOf, &[Register(0), Register(0)]);
        code.push(
            Op::LoadContextSlotChecked,
            &[Register(1), Register(1), Imm32(coordinate)],
        );
        code.push(Op::TypeOf, &[Register(1), Register(1)]);
        code.push(Op::Return, &[Register(1)]);
        function.code = code.finish();
        let context = vm.link_module(module, Default::default()).unwrap();
        let value = vm.run(&context).unwrap();
        assert_eq!(
            value
                .as_string(vm.gc_heap())
                .unwrap()
                .to_lossy_string(vm.gc_heap()),
            "number"
        );
    }

    #[test]
    fn context_numeric_consumers_select_the_correct_operand_and_charge_once() {
        use otter_bytecode::{
            ContextCoord, FunctionCodeBuilder,
            Operand::{Imm32, Register},
            ScopeDescriptor, ScopeKind, SlotDescriptor, SlotKind,
        };
        let mut vm = Interpreter::new().unwrap();
        let mut module = crate::test_support::minimal_bytecode_module("context-numeric.js");
        let function = &mut module.functions[0];
        function.locals = 4;
        function.scopes = vec![ScopeDescriptor {
            kind: ScopeKind::Body,
            flags: Default::default(),
            slots: vec![SlotDescriptor {
                name: "mask".into(),
                kind: SlotKind::Let,
                exported: false,
            }],
        }]
        .into();
        let mut code = FunctionCodeBuilder::new();
        let coord = Imm32(ContextCoord::new(0, 0).unwrap().to_imm32());
        code.push(Op::LoadUndefined, &[Register(0)]);
        code.push(Op::CreateContext, &[Register(1), Register(0), Imm32(0)]);
        code.push(Op::LoadInt32, &[Register(0), Imm32(15)]);
        code.push(Op::StoreContextSlot, &[Register(0), Register(1), coord]);
        code.push(
            Op::LoadContextSlotChecked,
            &[Register(2), Register(1), coord],
        );
        code.push(Op::SubImm, &[Register(3), Register(2), Imm32(-1)]);
        // The immediate equals the destination register index of the load,
        // but its left operand is unrelated.
        code.push(Op::LoadContextSlot, &[Register(2), Register(1), coord]);
        code.push(Op::AddImm, &[Register(0), Register(3), Imm32(2)]);
        code.push(Op::LoadContextSlot, &[Register(1), Register(1), coord]);
        code.push(Op::BitwiseAnd, &[Register(1), Register(0), Register(1)]);
        code.push(Op::Return, &[Register(1)]);
        function.code = code.finish();
        let context = vm.link_module(module, Default::default()).unwrap();
        let expected = context
            .exec_function(context.function_base())
            .unwrap()
            .code
            .wordcode()
            .instructions()
            .iter()
            .map(|i| u64::from(i.work_units()))
            .sum::<u64>();
        let before = vm.work_budget_stats();
        assert_eq!(vm.run(&context).unwrap(), Value::number_i32(2));
        let after = vm.work_budget_stats();
        assert_eq!(
            after.work_units_executed - before.work_units_executed,
            expected + after.gc_work_units - before.gc_work_units
        );
    }

    #[test]
    fn cached_global_load_uses_the_live_lexical_cell() {
        use otter_bytecode::{
            Constant, FunctionCodeBuilder,
            Operand::{ConstIndex, Register},
        };

        let mut vm = Interpreter::new().unwrap();
        let mut module = crate::test_support::minimal_bytecode_module("global-load.js");
        module.constants = vec![Constant::String {
            utf16: "cachedLexical".encode_utf16().collect(),
        }];
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LoadGlobalOrThrow, &[Register(0), ConstIndex(0)]);
        code.push(Op::Return, &[Register(0)]);
        module.functions[0].code = code.finish();
        let context = vm.link_module(module, Default::default()).unwrap();
        let fid = context.function_base();
        vm.declare_global_lex_value(context.string_constant_str(0).unwrap(), false)
            .unwrap();
        // A TDZ miss cannot install a ready value for the later read.
        assert!(vm.run(&context).is_err());
        vm.init_global_lex_value(
            context.string_constant_str(0).unwrap(),
            Value::number_i32(1),
        )
        .unwrap();
        assert_eq!(vm.run(&context).unwrap(), Value::number_i32(1));
        vm.store_global_binding(
            &mut ActivationStack::new(),
            crate::binding_dispatch::BindingName::new(&context, fid, 0).unwrap(),
            Value::number_i32(2),
            crate::global_ops::GlobalWrite::Sloppy,
        )
        .unwrap();
        assert_eq!(
            vm.probe_global_identifier(fid, 0).ok(),
            Some(Value::number_i32(2))
        );
        assert_eq!(vm.run(&context).unwrap(), Value::number_i32(2));
    }

    #[test]
    fn cached_binding_branches_distinguish_nullish_from_falsy() {
        use otter_bytecode::{
            Constant, FunctionCodeBuilder,
            Operand::{ConstIndex, Imm32, Register},
        };

        let mut vm = Interpreter::new().unwrap();
        let mut module = crate::test_support::minimal_bytecode_module("branch-load.js");
        module.constants = vec![Constant::String {
            utf16: "branchValue".encode_utf16().collect(),
        }];
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LoadGlobalOrThrow, &[Register(0), ConstIndex(0)]);
        code.push(Op::JumpIfNullish, &[Imm32(4), Register(0)]);
        code.push(Op::LoadGlobalOrThrow, &[Register(0), ConstIndex(0)]);
        code.push(Op::JumpIfFalse, &[Imm32(1), Register(0)]);
        code.push(Op::Return, &[Register(0)]);
        code.push(Op::ReturnUndefined, &[]);
        code.push(Op::LoadInt32, &[Register(0), Imm32(73)]);
        code.push(Op::Return, &[Register(0)]);
        module.functions[0].code = code.finish();
        let context = vm.link_module(module, Default::default()).unwrap();
        let fid = context.function_base();
        vm.declare_global_lex_value(context.string_constant_str(0).unwrap(), false)
            .unwrap();
        vm.init_global_lex_value(context.string_constant_str(0).unwrap(), Value::null())
            .unwrap();
        for (value, expected) in [
            (Value::null(), Value::number_i32(73)),
            (Value::undefined(), Value::number_i32(73)),
            (Value::number_i32(0), Value::undefined()),
            (Value::boolean(false), Value::undefined()),
            (Value::number_i32(41), Value::number_i32(41)),
        ] {
            vm.store_global_binding(
                &mut ActivationStack::new(),
                crate::binding_dispatch::BindingName::new(&context, fid, 0).unwrap(),
                value,
                crate::global_ops::GlobalWrite::Sloppy,
            )
            .unwrap();
            assert_eq!(vm.run(&context).unwrap(), expected);
            assert_eq!(vm.probe_global_identifier(fid, 0).ok(), Some(value));
        }
    }

    #[test]
    fn cached_global_assignment_uses_current_record_and_prior_existence() {
        use otter_bytecode::{
            Constant, FunctionCodeBuilder,
            Operand::{ConstIndex, Imm32, Register},
        };
        for (store, is_const, missing) in [
            (Op::StoreGlobalBinding, false, false),
            (Op::StoreGlobalChecked, false, false),
            (Op::StoreGlobalChecked, true, false),
            (Op::StoreGlobalChecked, false, true),
        ] {
            let mut vm = Interpreter::new().unwrap();
            let mut module = crate::test_support::minimal_bytecode_module("cached-global.js");
            module.constants = (0..33)
                .map(|i| Constant::String {
                    utf16: format!("cachedName{i}").encode_utf16().collect(),
                })
                .collect();
            let mut code = FunctionCodeBuilder::new();
            code.push(
                Op::GlobalBindingExists,
                &[Register(1), ConstIndex(if missing { 1 } else { 0 })],
            );
            code.push(Op::LoadGlobalOrThrow, &[Register(0), ConstIndex(0)]);
            code.push(Op::Increment, &[Register(0), Register(0), Imm32(1)]);
            let policy = if store == Op::StoreGlobalChecked {
                Register(1)
            } else {
                Imm32(1)
            };
            code.push(store, &[Register(0), ConstIndex(0), policy]);
            code.push(Op::LoadGlobalOrThrow, &[Register(0), ConstIndex(0)]);
            code.push(Op::Return, &[Register(0)]);
            module.functions[0].code = code.finish();
            let context = vm.link_module(module, Default::default()).unwrap();
            let fid = context.function_base();
            vm.declare_global_lex_value(context.string_constant_str(0).unwrap(), is_const)
                .unwrap();
            vm.init_global_lex_value(
                context.string_constant_str(0).unwrap(),
                Value::number_i32(41),
            )
            .unwrap();
            for pass in 0..2 {
                let result = vm.run(&context);
                let expected = if is_const || missing { 41 } else { 42 + pass };
                if is_const || missing {
                    assert!(result.is_err());
                } else {
                    assert_eq!(result.unwrap(), Value::number_i32(expected));
                }
                assert!(vm.cached_global_exists(fid, 0));
                assert_eq!(
                    vm.probe_global_identifier(fid, 0).ok(),
                    Some(Value::number_i32(expected))
                );
                if pass == 0 {
                    // Force growth between the first read and the next store.
                    for name in 2..33 {
                        vm.declare_global_lex_value(
                            context.string_constant_str(name).unwrap(),
                            false,
                        )
                        .unwrap();
                    }
                }
            }
        }
    }

    #[test]
    fn typeof_global_caches_only_resolved_slots_and_respects_lexical_shadowing() {
        use otter_bytecode::{
            Constant, FunctionCodeBuilder,
            Operand::{ConstIndex, Register},
        };
        let mut vm = Interpreter::new().unwrap();
        let mut module = crate::test_support::minimal_bytecode_module("typeof-global.js");
        module.constants = vec![Constant::String {
            utf16: "shadowedGlobal".encode_utf16().collect(),
        }];
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LoadGlobalOrUndefined, &[Register(0), ConstIndex(0)]);
        code.push(Op::Return, &[Register(0)]);
        module.functions[0].code = code.finish();
        let context = vm.link_module(module, Default::default()).unwrap();
        let fid = context.function_base();

        assert_eq!(vm.run(&context).unwrap(), Value::undefined());
        assert!(vm.probe_global_identifier(fid, 0).is_err());
        let property = Value::number_i32(13);
        vm.define_global_var_value(
            &context,
            &mut ActivationStack::new(),
            context.string_constant_str(0).unwrap(),
            property,
        )
        .unwrap();
        assert_eq!(vm.run(&context).unwrap(), property);
        assert_eq!(vm.probe_global_identifier(fid, 0).ok(), Some(property));

        vm.declare_global_lex_value(context.string_constant_str(0).unwrap(), false)
            .unwrap();
        assert!(vm.probe_global_identifier(fid, 0).is_err());
        assert!(vm.run(&context).is_err());
        let lexical = Value::number_i32(27);
        vm.init_global_lex_value(context.string_constant_str(0).unwrap(), lexical)
            .unwrap();
        assert_eq!(vm.run(&context).unwrap(), lexical);
        assert_eq!(vm.probe_global_identifier(fid, 0).ok(), Some(lexical));
    }

    #[test]
    fn element_then_named_load_preserves_aliases_and_meters_both_sites() {
        use otter_bytecode::{
            Constant, FunctionCodeBuilder,
            Operand::{ConstIndex, Imm32, Register},
        };
        let mut vm = Interpreter::new().unwrap();
        let mut module = crate::test_support::minimal_bytecode_module("element-field.js");
        module.constants = vec![Constant::String {
            utf16: "field".encode_utf16().collect(),
        }];
        module.functions[0].locals = 4;
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::NewObject, &[Register(0)]);
        code.push(Op::LoadInt32, &[Register(1), Imm32(42)]);
        code.push(
            Op::StoreProperty,
            &[Register(0), ConstIndex(0), Register(1), Register(2)],
        );
        code.push(Op::NewArray, &[Register(3), ConstIndex(1), Register(0)]);
        code.push(Op::LoadInt32, &[Register(1), Imm32(0)]);
        // The named load must use the object just written over the array.
        code.push(Op::LoadElement, &[Register(3), Register(3), Register(1)]);
        code.push(Op::LoadProperty, &[Register(3), Register(3), ConstIndex(0)]);
        // An unrelated receiver cannot be replaced by a forwarded element.
        code.push(Op::NewArray, &[Register(2), ConstIndex(1), Register(3)]);
        code.push(Op::LoadElement, &[Register(1), Register(2), Register(1)]);
        code.push(Op::LoadProperty, &[Register(0), Register(0), ConstIndex(0)]);
        code.push(Op::Add, &[Register(0), Register(0), Register(1)]);
        code.push(Op::Return, &[Register(0)]);
        module.functions[0].code = code.finish();
        let context = vm.link_module(module, Default::default()).unwrap();
        let expected = context
            .exec_function(context.function_base())
            .unwrap()
            .code
            .wordcode()
            .instructions()
            .iter()
            .map(|instruction| u64::from(instruction.work_units()))
            .sum::<u64>();
        vm.gc_heap_mut().set_gc_stress(1, false);
        for _ in 0..3 {
            let before = vm.work_budget_stats();
            assert_eq!(vm.run(&context).unwrap(), Value::number_i32(84));
            let after = vm.work_budget_stats();
            // Stress collections share the same ledger as opcode charges.
            assert_eq!(
                after.work_units_executed - before.work_units_executed,
                expected + (after.gc_work_units - before.gc_work_units)
            );
        }
    }

    #[test]
    fn named_arithmetic_consumers_keep_the_loaded_slot_and_charge_once() {
        use otter_bytecode::{
            Constant, FunctionCodeBuilder,
            Operand::{ConstIndex, Imm32, Register},
        };
        let mut vm = Interpreter::new().unwrap();
        let mut module = crate::test_support::minimal_bytecode_module("named-consumer.js");
        module.constants = vec![Constant::String {
            utf16: "field".encode_utf16().collect(),
        }];
        module.functions[0].locals = 4;
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::NewObject, &[Register(0)]);
        code.push(Op::LoadInt32, &[Register(1), Imm32(i32::MAX)]);
        code.push(
            Op::StoreProperty,
            &[Register(0), ConstIndex(0), Register(1), Register(2)],
        );
        code.push(Op::LoadProperty, &[Register(1), Register(0), ConstIndex(0)]);
        // Both inputs alias the loaded value and overflow the integer range.
        code.push(Op::Add, &[Register(2), Register(1), Register(1)]);
        // A nonnumeric right operand must receive ordinary ToNumeric.
        code.push(Op::LoadUndefined, &[Register(3)]);
        code.push(
            Op::StoreProperty,
            &[Register(0), ConstIndex(0), Register(3), Register(3)],
        );
        code.push(Op::LoadProperty, &[Register(0), Register(0), ConstIndex(0)]);
        code.push(Op::BitwiseOr, &[Register(0), Register(1), Register(0)]);
        code.push(Op::Sub, &[Register(2), Register(2), Register(0)]);
        code.push(Op::Return, &[Register(2)]);
        module.functions[0].code = code.finish();
        let context = vm.link_module(module, Default::default()).unwrap();
        let expected = context
            .exec_function(context.function_base())
            .unwrap()
            .code
            .wordcode()
            .instructions()
            .iter()
            .map(|i| u64::from(i.work_units()))
            .sum::<u64>();
        for _ in 0..4 {
            let before = vm.work_budget_stats();
            assert_eq!(vm.run(&context).unwrap(), Value::number_i32(i32::MAX));
            let after = vm.work_budget_stats();
            assert_eq!(
                after.work_units_executed - before.work_units_executed,
                expected + after.gc_work_units - before.gc_work_units
            );
        }
    }

    #[test]
    fn cached_named_store_continues_at_the_next_instruction() {
        use otter_bytecode::{
            Constant, FunctionCodeBuilder,
            Operand::{ConstIndex, Imm32, Register},
        };
        for store in [Op::StoreProperty, Op::StorePropertyStrict] {
            let mut vm = Interpreter::new().unwrap();
            let mut module = crate::test_support::minimal_bytecode_module("store-next.js");
            module.constants = vec![Constant::String {
                utf16: "field".encode_utf16().collect(),
            }];
            module.functions[0].locals = 3;
            let mut code = FunctionCodeBuilder::new();
            code.push(Op::NewObject, &[Register(0)]);
            code.push(Op::LoadInt32, &[Register(1), Imm32(32)]);
            let operands = [Register(0), ConstIndex(0), Register(1), Register(2)];
            code.push(store, &operands);
            code.push(Op::LoadInt32, &[Register(1), Imm32(41)]);
            code.push(store, &operands);
            code.push(Op::LoadProperty, &[Register(0), Register(0), ConstIndex(0)]);
            code.push(Op::AddImm, &[Register(1), Register(0), Imm32(1)]);
            code.push(Op::Return, &[Register(1)]);
            module.functions[0].code = code.finish();
            let context = vm.link_module(module, Default::default()).unwrap();
            for _ in 0..3 {
                assert_eq!(vm.run(&context).unwrap(), Value::number_i32(42));
            }
        }
    }

    #[test]
    fn primitive_store_honors_forced_strictness_in_a_sloppy_frame() {
        use otter_bytecode::{
            Constant, FunctionCodeBuilder,
            Operand::{ConstIndex, Imm32, Register},
        };
        for store in [Op::StoreProperty, Op::StorePropertyStrict] {
            let mut vm = Interpreter::new().unwrap();
            let mut module = crate::test_support::minimal_bytecode_module("primitive-store.js");
            module.constants = vec![Constant::String {
                utf16: "ownField".encode_utf16().collect(),
            }];
            module.functions[0].locals = 3;
            let mut code = FunctionCodeBuilder::new();
            code.push(Op::LoadInt32, &[Register(0), Imm32(12)]);
            code.push(Op::LoadInt32, &[Register(1), Imm32(34)]);
            code.push(
                store,
                &[Register(0), ConstIndex(0), Register(1), Register(2)],
            );
            code.push(Op::LoadProperty, &[Register(0), Register(0), ConstIndex(0)]);
            code.push(Op::Return, &[Register(0)]);
            module.functions[0].code = code.finish();
            let context = vm.link_module(module, Default::default()).unwrap();
            let result = vm.run(&context);
            if store == Op::StorePropertyStrict {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap(), Value::undefined());
            }
        }
    }

    #[test]
    fn loose_identity_and_nullish_branches_preserve_aliased_results() {
        use otter_bytecode::{
            FunctionCodeBuilder,
            Operand::{Imm32, Register},
        };
        let mut vm = Interpreter::new().unwrap();
        let mut module = crate::test_support::minimal_bytecode_module("loose-branch.js");
        module.functions[0].locals = 2;
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::NewObject, &[Register(0)]);
        code.push(Op::LoadUndefined, &[Register(1)]);
        code.push(Op::LooseNotEqual, &[Register(1), Register(1), Register(0)]);
        code.push(Op::JumpIfTrue, &[Imm32(1), Register(1)]);
        code.push(Op::ReturnUndefined, &[]);
        code.push(Op::LooseEqual, &[Register(0), Register(0), Register(0)]);
        code.push(Op::JumpIfTrue, &[Imm32(1), Register(0)]);
        code.push(Op::LogicalNot, &[Register(0), Register(0)]);
        code.push(Op::Return, &[Register(0)]);
        module.functions[0].code = code.finish();
        let context = vm.link_module(module, Default::default()).unwrap();
        assert_eq!(vm.run(&context).unwrap(), Value::boolean(true));
    }

    #[test]
    fn literal_consumers_preserve_aliases_misses_and_work() {
        use otter_bytecode::{
            Constant, FunctionCodeBuilder,
            Operand::{ConstIndex, Imm32, Register},
        };
        let mut vm = Interpreter::new().unwrap();
        let mut module = crate::test_support::minimal_bytecode_module("literal-consumer.js");
        module.constants = vec![Constant::Number {
            bits: 0.5_f64.to_bits(),
        }];
        module.functions[0].locals = 3;
        let mut code = FunctionCodeBuilder::new();
        // Both operands and the destination alias the just-loaded slot.
        code.push(Op::LoadInt32, &[Register(0), Imm32(3)]);
        code.push(Op::Mul, &[Register(0), Register(0), Register(0)]);
        code.push(Op::LoadNumber, &[Register(1), ConstIndex(0)]);
        code.push(Op::Mul, &[Register(1), Register(0), Register(1)]);
        // A different right operand must still come from its register.
        code.push(Op::LoadInt32, &[Register(2), Imm32(1)]);
        code.push(Op::Sub, &[Register(0), Register(0), Register(1)]);
        // ToInt32(undefined) takes the original coercion path exactly once.
        code.push(Op::LoadUndefined, &[Register(1)]);
        code.push(Op::LoadInt32, &[Register(2), Imm32(2)]);
        code.push(Op::BitwiseOr, &[Register(1), Register(1), Register(2)]);
        code.push(Op::Add, &[Register(0), Register(0), Register(1)]);
        code.push(Op::Return, &[Register(0)]);
        module.functions[0].code = code.finish();
        let context = vm.link_module(module, Default::default()).unwrap();
        let expected = context
            .exec_function(context.function_base())
            .unwrap()
            .code
            .wordcode()
            .instructions()
            .iter()
            .map(|instruction| u64::from(instruction.work_units()))
            .sum::<u64>();
        let before = vm.work_budget_stats();
        assert_eq!(vm.run(&context).unwrap(), Value::number_f64(6.5));
        let after = vm.work_budget_stats();
        assert_eq!(
            after.work_units_executed - before.work_units_executed,
            expected + (after.gc_work_units - before.gc_work_units)
        );
    }

    #[test]
    fn toggling_step_tracing_preserves_folded_branch_work() {
        use otter_bytecode::{
            FunctionCodeBuilder,
            Operand::{Imm32, Register},
        };
        use std::{cell::Cell, rc::Rc};
        struct Steps(Rc<Cell<usize>>);
        impl inspect::StepTracer for Steps {
            fn on_step(&mut self, event: &inspect::StepEvent<'_>) {
                let i = self.0.get();
                assert_eq!(
                    event.op,
                    [Op::LoadInt32, Op::LogicalNot, Op::JumpIfFalse, Op::Return][i]
                );
                self.0.set(i + 1);
            }
        }

        let mut vm = Interpreter::new().unwrap();
        let mut module = crate::test_support::minimal_bytecode_module("trace-toggle.js");
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LoadInt32, &[Register(0), Imm32(1)]);
        code.push(Op::LogicalNot, &[Register(0), Register(0)]);
        code.push(Op::JumpIfFalse, &[Imm32(1), Register(0)]);
        code.push(Op::ReturnUndefined, &[]);
        code.push(Op::Return, &[Register(0)]);
        module.functions[0].code = code.finish();
        let context = vm.link_module(module, Default::default()).unwrap();
        let steps = Rc::new(Cell::new(0));
        let mut expected = None;
        for traced in [false, true, false] {
            vm.set_tracer(
                traced.then(|| Box::new(Steps(steps.clone())) as Box<dyn inspect::StepTracer>),
            );
            let before = vm.work_budget_stats();
            assert_eq!(vm.run(&context).unwrap(), Value::boolean(false));
            let after = vm.work_budget_stats();
            let work = after.work_units_executed
                - before.work_units_executed
                - (after.gc_work_units - before.gc_work_units);
            assert!(work > 0);
            assert_eq!(work, *expected.get_or_insert(work));
            assert_eq!(steps.replace(0), if traced { 4 } else { 0 });
        }
    }

    #[test]
    fn eval_guard_branches_on_aliased_operand() {
        use otter_bytecode::{
            FunctionCodeBuilder,
            Operand::{Imm32, Register},
        };
        let mut vm = Interpreter::new().unwrap();
        let mut module = crate::test_support::minimal_bytecode_module("eval-guard.js");
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LoadInt32, &[Register(0), Imm32(42)]);
        code.push(Op::IsEvalIntrinsic, &[Register(0), Register(0)]);
        code.push(Op::JumpIfFalse, &[Imm32(1), Register(0)]);
        code.push(Op::LogicalNot, &[Register(0), Register(0)]);
        code.push(Op::Return, &[Register(0)]);
        module.functions[0].code = code.finish();
        let context = vm.link_module(module, Default::default()).unwrap();
        assert_eq!(vm.run(&context).unwrap(), Value::boolean(false));
    }

    #[test]
    fn dense_iterator_step_branches_on_done_and_keeps_exhausted_cursor() {
        use otter_bytecode::{
            FunctionCodeBuilder,
            Operand::{ConstIndex, Imm32, Register},
        };
        let mut vm = Interpreter::new().unwrap();
        let mut module = crate::test_support::minimal_bytecode_module("dense-iteration.js");
        module.functions[0].locals = 5;
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LoadInt32, &[Register(4), Imm32(73)]);
        code.push(Op::NewArray, &[Register(0), ConstIndex(1), Register(4)]);
        code.push(Op::LoadInt32, &[Register(1), Imm32(0)]);
        code.push(Op::IteratorNext, &[Register(2), Register(3), Register(0)]);
        code.push(Op::JumpIfFalse, &[Imm32(1), Register(3)]);
        code.push(Op::ReturnUndefined, &[]);
        code.push(Op::IteratorNext, &[Register(4), Register(3), Register(0)]);
        code.push(Op::JumpIfTrue, &[Imm32(1), Register(3)]);
        code.push(Op::ReturnUndefined, &[]);
        // Replacing the receiver cannot restart an exhausted iterator.
        code.push(Op::LoadUndefined, &[Register(0)]);
        code.push(Op::IteratorNext, &[Register(4), Register(3), Register(0)]);
        code.push(Op::JumpIfTrue, &[Imm32(1), Register(3)]);
        code.push(Op::ReturnUndefined, &[]);
        code.push(Op::Return, &[Register(2)]);
        module.functions[0].code = code.finish();
        let context = vm.link_module(module, Default::default()).unwrap();
        vm.gc_heap_mut().set_gc_stress(1, false);
        assert_eq!(vm.run(&context).unwrap(), Value::number_i32(73));
    }

    #[test]
    fn computed_presence_branches_preserve_aliased_key_and_receiver() {
        use otter_bytecode::{
            FunctionCodeBuilder,
            Operand::{ConstIndex, Imm32, Register},
        };
        let mut vm = Interpreter::new().unwrap();
        let mut module = crate::test_support::minimal_bytecode_module("computed-presence.js");
        module.functions[0].locals = 2;
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LoadInt32, &[Register(0), Imm32(0)]);
        code.push(Op::NewArray, &[Register(1), ConstIndex(1), Register(0)]);
        code.push(Op::HasProperty, &[Register(0), Register(0), Register(1)]);
        code.push(Op::JumpIfTrue, &[Imm32(1), Register(0)]);
        code.push(Op::ReturnUndefined, &[]);
        code.push(Op::LoadInt32, &[Register(0), Imm32(1)]);
        code.push(Op::HasProperty, &[Register(1), Register(0), Register(1)]);
        code.push(Op::JumpIfFalse, &[Imm32(1), Register(1)]);
        code.push(Op::ReturnUndefined, &[]);
        code.push(Op::Return, &[Register(1)]);
        module.functions[0].code = code.finish();
        let context = vm.link_module(module, Default::default()).unwrap();
        vm.gc_heap_mut().set_gc_stress(1, false);
        assert_eq!(vm.run(&context).unwrap(), Value::boolean(false));
        // Without the absence proof the second check must walk prototypes.
        vm.array_index_accessor_protector = true;
        assert_eq!(vm.run(&context).unwrap(), Value::boolean(false));
    }

    #[test]
    fn named_presence_branch_preserves_aliased_boolean_on_miss_and_hit() {
        use otter_bytecode::{
            Constant, FunctionCodeBuilder,
            Operand::{ConstIndex, Imm32, Register},
        };
        let mut vm = Interpreter::new().unwrap();
        let mut module = crate::test_support::minimal_bytecode_module("named-presence.js");
        module.constants = vec![Constant::String {
            utf16: "absent".encode_utf16().collect(),
        }];
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::NewObject, &[Register(0)]);
        code.push(
            Op::HasNamedProperty,
            &[Register(0), Register(0), ConstIndex(0)],
        );
        code.push(Op::JumpIfFalse, &[Imm32(1), Register(0)]);
        code.push(Op::LogicalNot, &[Register(0), Register(0)]);
        code.push(Op::Return, &[Register(0)]);
        module.functions[0].code = code.finish();
        let context = vm.link_module(module, Default::default()).unwrap();
        for _ in 0..2 {
            assert_eq!(vm.run(&context).unwrap(), Value::boolean(false));
        }
    }

    #[test]
    fn observed_numeric_branches_see_the_boxed_value_and_exact_site() {
        use crate::jit::JitTestInstruction;
        use NumberValue::{Double, Smi};
        use Operand::{Imm32, Register};
        let vm = Interpreter::new().unwrap();
        let function = CodeBlock::jit_test_stub(
            0,
            0,
            1,
            &[
                JitTestInstruction::new(Op::JumpIfTrue, 0, 0, vec![Imm32(1), Register(0)]),
                JitTestInstruction::new(Op::ReturnUndefined, 1, 10, vec![]),
                JitTestInstruction::new(Op::ReturnUndefined, 2, 20, vec![]),
            ],
            &[],
        );
        for number in [
            Smi(-1),
            Smi(0),
            Double(-0.0),
            Double(f64::NAN),
            Double(f64::INFINITY),
        ] {
            let value = Value::number(number);
            let taken = scalar::branch_taken(
                &vm,
                &function.code.wordcode()[0],
                &[std::cell::Cell::new(value)],
                0,
                Some(&function),
            );
            assert_eq!(taken, value.to_boolean_pure().unwrap());
        }
        assert_eq!(function.feedback_epoch(), 2);
        assert_eq!(
            function.feedback_at(0).unwrap().branch_directions(),
            (true, true)
        );
    }
}
