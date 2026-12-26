//! The bytecode dispatch loop.
//!
//! # Contents
//! `dispatch_loop_inner` commits exits. `dispatch_ticks` fetches bytecode,
//! folds register operations, dense array reads and branches, and delegates to
//! [`super::dispatch_ops`]. Both borrow the published [`DispatchFrame`].
//!
//! # Invariants
//! One run dispatches one activation: its record, owning chunk and CodeBlock
//! are resolved once, and the record's `COMPLETED` bit is the only frame test
//! between instructions. Arms that can stage a call or complete the
//! activation continue at `'activation`, which tests for both; arms that only
//! compute in registers and the PC continue at `'dispatch`. Opcode work and
//! source work are metered in registers and published when the run leaves
//! (source work also before a scheduled back-edge decision). Within a
//! dispatch run, a cold loop can accumulate source work privately until
//! its wakeup, a compiler completion, or retraining needs a decision.
//! Retraining charges only fetched interpreter opcodes, never static loop
//! spans or compiled execution. Activation-local evidence survives staged calls.
//! The fetch is shared with out-of-line handlers. Register borrows end
//! before hooks, calls or GC; only a copied value crosses an operation.
//! Completed terminal semantic failures leave through `DispatchOutcome::Fatal`;
//! ordinary source errors retain the existing `VmError` handler path.
//!
//! # See also
//! - [`super::jit_retraining`] for deopt replacement admission.
#![forbid(unsafe_code)]
use super::call_dispatch::{DispatchOutcome, EnteredActivation};
use crate::activation_stack::DispatchFrame;
use crate::*;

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
            || vm.jit_compile_queue.has_finished()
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

/// PC of the instruction an interpreter run last fetched, kept in a register
/// and published to the caller however the run leaves.
struct TickPc<'a> {
    out: &'a mut u32,
    pc: u32,
}

impl Drop for TickPc<'_> {
    #[inline]
    fn drop(&mut self) {
        *self.out = self.pc;
    }
}

/// Budget weight an interpreter run metered in a register, added to the
/// caller's count however the run leaves.
struct PendingBudgetWork<'a> {
    out: &'a mut u64,
    units: u64,
}

impl Drop for PendingBudgetWork<'_> {
    #[inline]
    fn drop(&mut self) {
        *self.out = self.out.wrapping_add(self.units);
    }
}

impl Interpreter {
    /// Deliver one step event to an installed tracer.
    ///
    /// Out of line by design: the dispatch loop guards this with a
    /// loop-invariant bool, and building the event inline would spend hot-loop
    /// registers and instruction cache on every run that installs no tracer.
    #[inline(never)]
    fn emit_step_trace(
        &mut self,
        context: &ExecutionContext,
        stack: &ActivationStack,
        top_idx: usize,
        function: &CodeBlock,
        function_id: u32,
        idx: usize,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<(), VmError> {
        let function_name = context
            .function(function_id)
            .map(|f| f.name.as_str())
            .unwrap_or("<unknown>");
        let event = inspect::StepEvent {
            frame_depth: stack.len(),
            function_id,
            function_name,
            byte_pc: function
                .instruction_byte_pc(idx)
                .ok_or(VmError::MissingReturn)?,
            op: function.op(instr),
            operands: function.operand_view(instr),
            registers: stack[top_idx].registers.cells(),
        };
        if let Some(tracer) = self.tracer.as_deref_mut() {
            tracer.on_step(&event);
        }
        Ok(())
    }

    /// Run the activation above `floor` until it returns, stages a call, or
    /// fails.
    ///
    /// On a failure the activation's PC is the failing instruction, and
    /// while a staged call runs it is the staging instruction, whatever the
    /// instruction had already done to the PC: the handler table is keyed by
    /// those instructions.
    /// `entered` is the activation as its entry already resolved it in
    /// `entry_context`.
    #[inline(always)]
    pub(crate) fn dispatch_loop_inner(
        &mut self,
        entry_context: &ExecutionContext,
        entered: Option<EnteredActivation<'_>>,
        stack: &mut ActivationStack,
        floor: ActivationFloor,
    ) -> Result<DispatchOutcome, VmError> {
        let mut tick_pc = u32::MAX;
        let mut work_units = 0;
        let outcome = self.dispatch_ticks(
            entry_context,
            entered,
            stack,
            floor,
            &mut tick_pc,
            &mut work_units,
        );
        self.work_budget_stats.record_work(work_units);
        let staged = matches!(outcome, Ok(DispatchOutcome::Call));
        if (staged || outcome.is_err() || matches!(outcome, Ok(DispatchOutcome::Fatal(_))))
            && tick_pc != u32::MAX
            && let Some(mut activation) = DispatchFrame::current(stack)
            && activation.depth() > floor.depth()
            && activation.frame().pc != tick_pc
        {
            let frame = activation.frame_mut();
            if staged {
                frame.header.flags = frame
                    .header
                    .flags
                    .with(crate::native_abi::NativeFrameFlags::ADVANCE_ON_RESUME);
            }
            frame.pc = tick_pc;
        }
        outcome
    }

    fn dispatch_ticks(
        &mut self,
        entry_context: &ExecutionContext,
        entered: Option<EnteredActivation<'_>>,
        stack: &mut ActivationStack,
        floor: ActivationFloor,
        tick_pc: &mut u32,
        work_units: &mut u64,
    ) -> Result<DispatchOutcome, VmError> {
        // Hoisted once per turn: the budget config does not change mid-turn,
        // so the per-op checkpoint only needs to run when enforcement is on.
        // In the default Observe mode this collapses to a not-taken branch.
        let enforce_budget = self.work_budget.enforces_on_exceedance();
        // Like `enforce_budget`, these installation states are fixed for the
        // duration of a dispatch run — a JIT hook, CPU profiler, or step tracer
        // is attached between turns, never mid-loop. Hoisting the `is_some`
        // probes into loop-invariant bools turns three per-instruction
        // `self`-field loads into register-resident branches that collapse to
        // not-taken in the common (no hook / no profiler / no tracer) case.
        let jit_installed = self.jit_hook.is_some();
        let has_profiler = self.cpu_profiler.is_some();
        let has_tracer = self.tracer.is_some();
        // Union of the per-instruction hooks, tested once per dispatched
        // instruction in place of three separate not-taken branches.
        let has_hooks = enforce_budget || has_profiler || has_tracer;
        // Cooperative cancellation is polled where execution can repeat: this
        // entry, every back-edge (`apply_branch`), and `Op::TailCall`. A run
        // that reaches none of them is bounded by the instruction stream and the
        // stack-depth limit, so the per-instruction poll it replaces bought no
        // extra termination guarantee.
        if self.interrupt.is_set() {
            return Err(VmError::Interrupted);
        }
        // An interpreter turn dispatches exactly one activation: its floor is
        // the activation's caller, a call stages a request and leaves, and a
        // nested synchronous run restores the published frame before its
        // handler returns. The top frame, the chunk that owns its function and
        // the executable CodeBlock are therefore invariants of this whole run
        // and are resolved here once. The frame leaves the chain only by
        // completing (return, unwind past its handlers, suspension), which
        // sets its `COMPLETED` bit; that bit is the only per-instruction frame
        // test.
        let Some((activation, depth)) = DispatchFrame::current(stack).and_then(|mut activation| {
            let depth = activation.depth();
            (depth > floor.depth()).then_some((activation, depth))
        }) else {
            // Unwind paths (throw / finally) can complete the activation
            // without writing back to a caller register. An async activation
            // that absorbed its throw completes with its rejected result
            // promise.
            let result = self.take_activation_result();
            return Ok(DispatchOutcome::Returned(result));
        };
        let entered_function = entered
            .filter(|entry| std::ptr::eq(entry.frame, activation.frame()))
            .map(|entry| entry.function);
        let top_idx = depth - 1;
        let function_id = activation.frame().function_id;
        // One stack can interleave frames from several code chunks (closures
        // escaped from `eval` / `new Function` / sibling scripts): constants,
        // atoms, and module resolutions are chunk-local, so the activation
        // dispatches against the chunk owning its function.
        let foreign_context: Option<ExecutionContext>;
        let context: &ExecutionContext =
            if entered_function.is_some() || entry_context.covers_function(function_id) {
                entry_context
            } else {
                foreign_context = match entry_context.for_function(function_id) {
                    Ok(code_space::ResolvedCtx::Owned(owned)) => Some(owned),
                    _ => None,
                };
                foreign_context
                    .as_ref()
                    .ok_or_else(|| VmError::InvalidOperand)?
            };
        // SAFETY: compiled code is never GC-managed and never moves, and the
        // owning context outlives this run, so the CodeBlock borrow is valid
        // for every instruction of it.
        let function: &CodeBlock = match entered_function {
            Some(function) if function.id == function_id => function,
            _ => context
                .exec_function(function_id)
                .ok_or_else(|| VmError::InvalidOperand)?,
        };
        // Each activation is entered at a fresh depth, so the maximum is
        // sampled once per run rather than on every instruction.
        let depth32 = u32::try_from(depth).unwrap_or(u32::MAX);
        if depth32 > self.work_budget_stats.max_stack_depth_observed {
            self.work_budget_stats.max_stack_depth_observed = depth32;
        }
        // Opcode work is metered in registers and published when the run
        // leaves: the budget weight through `work_units`, which the caller
        // records, and the tier policy's source work through this charge,
        // which also publishes before every back-edge decision. Only a
        // rejecting budget reads the ledger mid-run, and its checkpoint
        // publishes first.
        let mut source_work = PendingSourceWork::new(function.source_work());
        let mut budget_work = PendingBudgetWork {
            out: work_units,
            units: 0,
        };
        let mut tick = TickPc {
            out: tick_pc,
            pc: u32::MAX,
        };
        let code = function.code.wordcode().instructions();
        let mut run = super::dispatch_ops::OpRun {
            context,
            activation,
            top_idx,
            depth,
            floor,
            function,
            function_id,
            jit_installed,
            source_work: &mut source_work,
        };
        // An opcode that can stage a call or complete the activation
        // continues at `'activation`, which tests both; an opcode that only
        // computes in registers and the PC continues straight at `'dispatch`.
        'activation: loop {
            if run.activation.stack().has_pending_call() {
                return Ok(DispatchOutcome::Call);
            }
            if run
                .activation
                .frame()
                .header
                .flags
                .contains(crate::native_abi::NativeFrameFlags::COMPLETED)
            {
                let result = self.take_activation_result();
                return Ok(DispatchOutcome::Returned(result));
            }
            // The PC lives in a register while opcodes only compute: an
            // opcode's handler runs with it published and the loop reloads
            // it after.
            let mut pc = run.activation.frame().pc;
            'dispatch: loop {
                debug_assert!(run.activation.is_current());
                let idx = pc as usize;
                let Some(instruction) = function.instr_at_index(idx) else {
                    tick.pc = pc;
                    return Err(VmError::MissingReturn);
                };
                let op = instruction.op;
                // Interpreter-only execution charges no source work and
                // records no feedback.
                if jit_installed {
                    run.source_work.count();
                }
                // Every opcode has a static base work charge; the checkpoint stays
                // gated on `enforce_budget` in the default Observe mode.
                budget_work.units = budget_work
                    .units
                    .wrapping_add(u64::from(instruction.work_units()));
                // Budget enforcement, CPU sampling and step tracing are each
                // installed between turns, never mid-loop, and run out of line.
                if has_hooks {
                    run.activation.frame_mut().pc = pc;
                    tick.pc = pc;
                    if self.run_step_hooks(
                        &mut run,
                        instruction,
                        idx,
                        budget_work.units,
                        enforce_budget,
                    )? {
                        budget_work.units = 0;
                    }
                }
                let word = |index: usize| instruction.inline_word(index);
                let registers = run.activation.frame().registers.cells();
                let read = |register: u32| registers[register as usize].get();
                let write = |register: u32, value: Value| registers[register as usize].set(value);
                // Take the branch at operand 0: a back edge polls for
                // interruption. A scheduled JIT wakeup publishes source work
                // and can enter compiled code. Anything apply_branch would
                // reject runs the opcode's handler.
                macro_rules! take_branch {
                    () => {{
                        let offset = word(0) as i32;
                        let target = i64::from(pc) + 1 + i64::from(offset);
                        if (0..=i64::from(u32::MAX)).contains(&target)
                            && (offset >= 0 || !self.interrupt.is_set())
                        {
                            pc = target as u32;
                            if jit_installed && offset < 0 && run.source_work.osr_due(pc, self) {
                                run.activation.frame_mut().pc = pc;
                                tick.pc = pc;
                                if let Some(entry) = self.note_backedge_and_maybe_osr(
                                    run.activation.stack(),
                                    context,
                                    top_idx,
                                    run.source_work,
                                )? {
                                    return Ok(DispatchOutcome::Tier(entry));
                                }
                            }
                            continue 'dispatch;
                        }
                    }};
                }
                // An int32 pair takes the opcode's own int32 form when it has
                // one and the result stays int32; any other Number pair folds
                // as the opcode's handler does; anything else runs it.
                // Feedback mirrors the handler: arithmetic also records the
                // result's representation, an immediate form and a comparison
                // only their operands.
                macro_rules! binary {
                    ($lhs:expr, $rhs:expr, $fold_op:expr, $records_result:expr, |$a:ident, $b:ident| $int:expr) => {{
                        let (lhs, rhs): (Value, Value) = ($lhs, $rhs);
                        let int = match (lhs.as_i32(), rhs.as_i32()) {
                            (Some($a), Some($b)) => ($int).map(Value::number_i32),
                            _ => None,
                        };
                        if let Some(result) = int.or_else(|| {
                            crate::arithmetic_dispatch::fold_numbers($fold_op, lhs, rhs)
                        }) {
                            if jit_installed
                                && let Some(feedback) = function.feedback_recorder_at(idx)
                            {
                                feedback.record_arith(lhs, rhs);
                                if $records_result {
                                    feedback.record_arith(result, result);
                                }
                            }
                            write(word(0), result);
                            pc += 1;
                            continue 'dispatch;
                        }
                    }};
                }
                macro_rules! compare {
                    ($lhs:expr, $rhs:expr, $compare_op:expr, |$a:ident, $b:ident| $int:expr) => {{
                        let (lhs, rhs): (Value, Value) = ($lhs, $rhs);
                        let int = match (lhs.as_i32(), rhs.as_i32()) {
                            (Some($a), Some($b)) => Some(Value::boolean($int)),
                            _ => None,
                        };
                        if let Some(result) = int.or_else(|| {
                            crate::arithmetic_dispatch::compare_numbers($compare_op, lhs, rhs)
                        }) {
                            if jit_installed
                                && let Some(feedback) = function.feedback_recorder_at(idx)
                            {
                                feedback.record_arith(lhs, rhs);
                            }
                            write(word(0), result);
                            // A comparison followed by an untaken conditional
                            // jump needs no second dispatch. Keep the Boolean
                            // visible and charge both instructions. Taken edges
                            // still use the normal interrupt and OSR path.
                            if !has_hooks
                                && !jit_installed
                                && let Some(branch) = code.get(idx + 1)
                                && matches!(branch.op, Op::JumpIfTrue | Op::JumpIfFalse)
                                && branch.inline_word(1) == word(0)
                                && result == Value::boolean(branch.op == Op::JumpIfFalse)
                            {
                                budget_work.units = budget_work
                                    .units
                                    .wrapping_add(u64::from(branch.work_units()));
                                pc += 2;
                                continue 'dispatch;
                            }
                            pc += 1;
                            continue 'dispatch;
                        }
                    }};
                }
                macro_rules! next {
                    () => {{
                        pc += 1;
                        continue 'dispatch;
                    }};
                }
                macro_rules! commit {
                    ($effect:expr) => {{
                        $effect;
                        next!();
                    }};
                }
                // Opcodes that only compute commit here when their operands
                // allow; every other opcode, and every operand a committed
                // form refuses, runs the opcode's handler.
                match op {
                    Op::Nop => next!(),
                    Op::LoadUndefined => commit!(write(word(0), Value::undefined())),
                    Op::LoadHole => commit!(write(word(0), Value::hole())),
                    Op::LoadTrue => commit!(write(word(0), Value::boolean(true))),
                    Op::LoadFalse => commit!(write(word(0), Value::boolean(false))),
                    Op::LoadNull => commit!(write(word(0), Value::null())),
                    Op::LoadInt32 => {
                        commit!(write(
                            word(0),
                            Value::number(NumberValue::Smi(word(1) as i32))
                        ))
                    }
                    Op::Move => commit!(write(word(0), read(word(1)))),
                    Op::Jump => take_branch!(),
                    Op::JumpIfTrue | Op::JumpIfFalse => {
                        let taken =
                            read(word(1)).to_boolean(&self.gc_heap) == (op == Op::JumpIfTrue);
                        if jit_installed && let Some(cell) = function.feedback_recorder_at(idx) {
                            cell.record_branch(taken);
                        }
                        if !taken {
                            next!();
                        }
                        take_branch!();
                    }
                    Op::JumpIfNullish => {
                        if !read(word(1)).is_nullish() {
                            next!();
                        }
                        take_branch!();
                    }
                    Op::Increment => {
                        let value = read(word(1));
                        let delta = if instruction.operand_count() > 2 {
                            word(2) as i32
                        } else {
                            1
                        };
                        if let Some(result) = crate::arithmetic_dispatch::step_number(value, delta)
                        {
                            if jit_installed
                                && let Some(feedback) = function.feedback_recorder_at(idx)
                            {
                                feedback.record_arith(value, Value::number_i32(delta));
                                feedback.record_arith(result, result);
                            }
                            commit!(write(word(0), result));
                        }
                    }
                    Op::Add => binary!(read(word(1)), read(word(2)), Op::Add, true, |a, b| a
                        .checked_add(b)),
                    Op::Sub => binary!(read(word(1)), read(word(2)), Op::Sub, true, |a, b| a
                        .checked_sub(b)),
                    // An int32 product of zero with a negative factor is `-0`, a double.
                    Op::Mul => binary!(read(word(1)), read(word(2)), Op::Mul, true, |a, b| a
                        .checked_mul(b)
                        .filter(|&product| product != 0 || (a >= 0 && b >= 0))),
                    Op::Div => binary!(read(word(1)), read(word(2)), Op::Div, true, |_a, _b| None),
                    Op::Rem => binary!(read(word(1)), read(word(2)), Op::Rem, true, |_a, _b| None),
                    Op::Pow => binary!(read(word(1)), read(word(2)), Op::Pow, true, |_a, _b| None),
                    Op::BitwiseAnd => binary!(
                        read(word(1)),
                        read(word(2)),
                        Op::BitwiseAnd,
                        true,
                        |a, b| Some(a & b)
                    ),
                    Op::BitwiseOr => {
                        binary!(read(word(1)), read(word(2)), Op::BitwiseOr, true, |a, b| {
                            Some(a | b)
                        })
                    }
                    Op::BitwiseXor => binary!(
                        read(word(1)),
                        read(word(2)),
                        Op::BitwiseXor,
                        true,
                        |a, b| Some(a ^ b)
                    ),
                    Op::Shl => binary!(read(word(1)), read(word(2)), Op::Shl, true, |a, b| Some(
                        a.wrapping_shl(b as u32 & 31)
                    )),
                    Op::Shr => binary!(read(word(1)), read(word(2)), Op::Shr, true, |a, b| Some(
                        a.wrapping_shr(b as u32 & 31)
                    )),
                    Op::AddImm => binary!(
                        read(word(1)),
                        Value::number_i32(word(2) as i32),
                        Op::Add,
                        false,
                        |a, b| a.checked_add(b)
                    ),
                    Op::SubImm => binary!(
                        read(word(1)),
                        Value::number_i32(word(2) as i32),
                        Op::Sub,
                        false,
                        |a, b| a.checked_sub(b)
                    ),
                    Op::BitwiseAndImm => binary!(
                        read(word(1)),
                        Value::number_i32(word(2) as i32),
                        Op::BitwiseAnd,
                        false,
                        |a, b| Some(a & b)
                    ),
                    Op::Instanceof => {
                        // Only an immediate, ordinary prototype hit is pure.
                        // A miss must publish the PC before any getter or trap.
                        if let Some(receiver) = read(word(1)).as_object()
                            && let Some(constructor) = read(word(2)).as_closure(&self.gc_heap)
                            && let Some(prototype) =
                                constructor.ordinary_instance_prototype(&self.gc_heap)
                            && crate::object::has_direct_instance_prototype(
                                receiver,
                                &self.gc_heap,
                                prototype,
                            )
                        {
                            commit!(write(word(0), Value::boolean(true)));
                        }
                    }
                    Op::LessThan => {
                        compare!(read(word(1)), read(word(2)), Op::LessThan, |a, b| a < b)
                    }
                    Op::LessEq => compare!(read(word(1)), read(word(2)), Op::LessEq, |a, b| a <= b),
                    Op::GreaterThan => {
                        compare!(read(word(1)), read(word(2)), Op::GreaterThan, |a, b| a > b)
                    }
                    Op::GreaterEq => {
                        compare!(read(word(1)), read(word(2)), Op::GreaterEq, |a, b| a >= b)
                    }
                    Op::LessThanImm => compare!(
                        read(word(1)),
                        Value::number_i32(word(2) as i32),
                        Op::LessThan,
                        |a, b| a < b
                    ),
                    _ => {}
                }
                run.activation.frame_mut().pc = pc;
                tick.pc = pc;
                let step = match op {
                    Op::Nop
                    | Op::LoadUndefined
                    | Op::LoadHole
                    | Op::LoadTrue
                    | Op::LoadFalse
                    | Op::LoadNull
                    | Op::LoadInt32
                    | Op::Move => unreachable!("committed inline"),
                    Op::Return => self.op_return_value(&mut run, instruction),
                    Op::ReturnUndefined => self.op_return_undefined(&mut run, instruction),
                    Op::ReturnDerived => self.op_return_derived(&mut run, instruction),
                    Op::Call | Op::CallWithThis => self.op_call(&mut run, instruction),
                    Op::TailCall => self.op_tail_call(&mut run, instruction),
                    Op::CallForwardArguments => {
                        self.op_call_forward_arguments(&mut run, instruction)
                    }
                    Op::CallMethodValue => self.op_call_method_value(&mut run, instruction),
                    Op::CallSpread => self.op_call_spread(&mut run, instruction),
                    Op::New => self.op_new(&mut run, instruction),
                    Op::SuperConstruct => self.op_super_construct(&mut run, instruction),
                    Op::NewSpread => self.op_new_spread(&mut run, instruction),
                    Op::SuperConstructSpread => {
                        self.op_super_construct_spread(&mut run, instruction)
                    }
                    Op::BindThisValue => self.op_bind_this_value(&mut run, instruction),
                    Op::Throw => self.op_throw(&mut run, instruction),
                    Op::Await => self.op_await(&mut run, instruction),
                    Op::YieldDelegate => self.op_yield_delegate(&mut run, instruction),
                    Op::Yield => self.op_yield(&mut run, instruction),
                    Op::GeneratorStart => self.op_generator_start(&mut run, instruction),
                    Op::ToNumber => self.op_to_number(&mut run, instruction),
                    Op::ToPrimitive => self.op_to_primitive(&mut run, instruction),
                    Op::GetIterator => self.op_get_iterator(&mut run, instruction),
                    Op::GetAsyncIterator => self.op_get_async_iterator(&mut run, instruction),
                    Op::IteratorNext => self.op_iterator_next(&mut run, instruction),
                    Op::IteratorClose => self.op_iterator_close(&mut run, instruction),
                    Op::IteratorCloseThrow => self.op_iterator_close_throw(&mut run, instruction),
                    Op::AsyncIteratorReturn => self.op_async_iterator_return(&mut run, instruction),
                    Op::CheckIteratorResult => self.op_check_iterator_result(&mut run, instruction),
                    Op::HasNamedProperty => self.op_has_named_property(&mut run, instruction),
                    Op::LoadProperty => self.op_load_property(&mut run, instruction),
                    Op::LoadElement => {
                        let (dst, base, index) = instruction.reg3();
                        let registers = run.activation.frame().registers.cells();
                        let receiver = registers[usize::from(base)].get();
                        let key = registers[usize::from(index)].get();
                        if jit_installed && let Some(feedback) = function.feedback_recorder_at(idx)
                        {
                            self.record_element_access_feedback(feedback, op, receiver, key);
                        }
                        // A present own element cannot call JavaScript. A hole
                        // still needs prototype lookup with the original receiver.
                        if let Some(array) = receiver.as_array()
                            && let Some(index) = key.as_i32().and_then(|n| usize::try_from(n).ok())
                            && let Some(value) =
                                crate::array::plain_dense_element(array, &self.gc_heap, index)
                        {
                            registers[usize::from(dst)].set(value);
                            next!();
                        }
                        super::dispatch_ops::OpStep::activation(self.drive_load_element(
                            run.activation.stack(),
                            context,
                            function_id,
                            dst,
                            receiver,
                            key,
                        ))
                    }
                    Op::LoadSuperProperty => self.op_load_super_property(&mut run, instruction),
                    Op::LoadSuperElement => self.op_load_super_element(&mut run, instruction),
                    Op::SetSuperProperty => self.op_set_super_property(&mut run, instruction),
                    Op::SetSuperElement => self.op_set_super_element(&mut run, instruction),
                    Op::StoreProperty => self.op_store_property(&mut run, instruction),
                    Op::StorePropertyStrict => self.op_store_property_strict(&mut run, instruction),
                    Op::StoreElement | Op::StoreElementStrict => {
                        self.op_store_element(&mut run, instruction)
                    }
                    Op::Instanceof => self.op_instanceof(&mut run, instruction),
                    Op::HasProperty => self.op_has_property(&mut run, instruction),
                    Op::DeleteProperty => self.op_delete_property(&mut run, instruction),
                    Op::DeleteElement => self.op_delete_element(&mut run, instruction),
                    Op::GetPrototype => self.op_get_prototype(&mut run, instruction),
                    Op::SetPrototype => self.op_set_prototype(&mut run, instruction),
                    Op::Eval => self.op_eval(&mut run, instruction),
                    Op::LoadArgumentsLength | Op::LoadArgumentsElement => {
                        self.op_load_arguments_length(&mut run, instruction)
                    }
                    Op::CollectArguments => self.op_collect_arguments(&mut run, instruction),
                    Op::LoadNumber => self.op_load_number(&mut run, instruction),
                    Op::LoadString => self.op_load_string(&mut run, instruction),
                    Op::LogicalNot => self.op_logical_not(&mut run, instruction),
                    Op::TypeOf => self.op_type_of(&mut run, instruction),
                    Op::TestTypeOf => self.op_test_type_of(&mut run, instruction),
                    Op::LoadThis => self.op_load_this(&mut run, instruction),
                    Op::LoadNewTarget => self.op_load_new_target(&mut run, instruction),
                    Op::NewObject => self.op_new_object(&mut run, instruction),
                    Op::NewArray => self.op_new_array(&mut run, instruction),
                    Op::NewArrayBoilerplate => self.op_new_array_boilerplate(&mut run, instruction),
                    Op::NewObjectLiteral => self.op_new_object_literal(&mut run, instruction),
                    Op::LoadRegExp => self.op_load_reg_exp(&mut run, instruction),
                    Op::LoadBigInt => self.op_load_big_int(&mut run, instruction),
                    Op::LoadClosureContext => self.op_load_closure_context(&mut run, instruction),
                    Op::LoadSelf => self.op_load_self(&mut run, instruction),
                    Op::CreateContext => self.op_create_context(&mut run, instruction),
                    Op::CopyContext => self.op_copy_context(&mut run, instruction),
                    Op::LoadContextSlot | Op::LoadContextSlotChecked => {
                        self.op_load_context_slot(&mut run, instruction)
                    }
                    Op::StoreContextSlot | Op::StoreContextSlotChecked => {
                        self.op_store_context_slot(&mut run, instruction)
                    }
                    Op::BindThisContextSlot => {
                        self.op_bind_this_context_slot(&mut run, instruction)
                    }
                    Op::CollectRest => self.op_collect_rest(&mut run, instruction),
                    Op::MakeFunction => self.op_make_function(&mut run, instruction),
                    Op::MakeClass => self.op_make_class(&mut run, instruction),
                    Op::NewError => self.op_new_error(&mut run, instruction),
                    Op::LoadGlobalThis => self.op_load_global_this(&mut run, instruction),
                    Op::LoadGlobalOrThrow => self.op_load_global_or_throw(&mut run, instruction),
                    Op::LoadGlobalOrUndefined => {
                        self.op_load_global_or_undefined(&mut run, instruction)
                    }
                    Op::DeclareGlobalVar => self.op_declare_global_var(&mut run, instruction),
                    Op::GetTemplateObject => self.op_get_template_object(&mut run, instruction),
                    Op::LoadLookupSlot => self.op_load_lookup_slot(&mut run, instruction),
                    Op::StoreLookupSlot => self.op_store_lookup_slot(&mut run, instruction),
                    Op::DeleteLookupSlot => self.op_delete_lookup_slot(&mut run, instruction),
                    Op::LoadLookupGlobal | Op::TypeofLookupGlobal => {
                        self.op_load_lookup_global(&mut run, instruction)
                    }
                    Op::StoreLookupGlobal => self.op_store_lookup_global(&mut run, instruction),
                    Op::DeleteLookupGlobal => self.op_delete_lookup_global(&mut run, instruction),
                    Op::ResolveLookupRef => self.op_resolve_lookup_ref(&mut run, instruction),
                    Op::StoreRef => self.op_store_ref(&mut run, instruction),
                    Op::DeclareEvalVar => self.op_declare_eval_var(&mut run, instruction),
                    Op::StoreVarScope => self.op_store_var_scope(&mut run, instruction),
                    Op::NewPrivateName => self.op_new_private_name(&mut run, instruction),
                    Op::DefineGlobalFunction => {
                        self.op_define_global_function(&mut run, instruction)
                    }
                    Op::DeclareGlobalLex => self.op_declare_global_lex(&mut run, instruction),
                    Op::StoreGlobalBinding => self.op_store_global_binding(&mut run, instruction),
                    Op::InitGlobalLex => self.op_init_global_lex(&mut run, instruction),
                    Op::ClassCheck => self.op_class_check(&mut run, instruction),
                    Op::DefineDataProperty => self.op_define_data_property(&mut run, instruction),
                    Op::SetFunctionName => self.op_set_function_name(&mut run, instruction),
                    Op::PrivateGet => self.op_private_get(&mut run, instruction),
                    Op::PrivateSet => self.op_private_set(&mut run, instruction),
                    Op::ToNumeric => self.op_to_numeric(&mut run, instruction),
                    Op::ToObject => self.op_to_object(&mut run, instruction),
                    Op::ToPropertyKey => self.op_to_property_key(&mut run, instruction),
                    Op::PrivateBrandCheck => self.op_private_brand_check(&mut run, instruction),
                    Op::Increment => self.op_increment(&mut run, instruction),
                    Op::ValidateGlobalDecl => self.op_validate_global_decl(&mut run, instruction),
                    Op::DefineGlobalVar => self.op_define_global_var(&mut run, instruction),
                    Op::ImportNamespace => self.op_import_namespace(&mut run, instruction),
                    Op::ImportNamespaceDeferred => {
                        self.op_import_namespace_deferred(&mut run, instruction)
                    }
                    Op::ModuleNamespaceObject => {
                        self.op_module_namespace_object(&mut run, instruction)
                    }
                    Op::LoadImportBinding => self.op_load_import_binding(&mut run, instruction),
                    Op::EvaluateModule => self.op_evaluate_module(&mut run, instruction),
                    Op::MarkModuleEvaluated => self.op_mark_module_evaluated(&mut run, instruction),
                    Op::ImportMetaResolve => self.op_import_meta_resolve(&mut run, instruction),
                    Op::PromiseFulfilledOf => self.op_promise_fulfilled_of(&mut run, instruction),
                    Op::ArrayPush => self.op_array_push(&mut run, instruction),
                    Op::SpreadAppend => self.op_spread_append(&mut run, instruction),
                    Op::NewWeakRef => self.op_new_weak_ref(&mut run, instruction),
                    Op::NewFinalizationRegistry => {
                        self.op_new_finalization_registry(&mut run, instruction)
                    }
                    Op::NewCollection => self.op_new_collection(&mut run, instruction),
                    Op::SymbolLoad => self.op_symbol_load(&mut run, instruction),
                    Op::GlobalBindingExists => self.op_global_binding_exists(&mut run, instruction),
                    Op::StoreGlobalChecked => self.op_store_global_checked(&mut run, instruction),
                    Op::Jump => self.op_jump(&mut run, instruction),
                    Op::JumpIfTrue => self.op_jump_if_true(&mut run, instruction),
                    Op::JumpIfFalse => self.op_jump_if_false(&mut run, instruction),
                    Op::JumpIfNullish => self.op_jump_if_nullish(&mut run, instruction),
                    Op::TdzError => self.op_tdz_error(&mut run, instruction),
                    Op::Add => self.op_add(&mut run, instruction),
                    Op::AddImm => self.op_add_imm(&mut run, instruction),
                    Op::SubImm => self.op_sub_imm(&mut run, instruction),
                    Op::BitwiseAndImm => self.op_bitwise_and_imm(&mut run, instruction),
                    Op::LessThanImm => self.op_less_than_imm(&mut run, instruction),
                    Op::EqualImm => self.op_equal_imm(&mut run, instruction),
                    Op::NotEqualImm => self.op_not_equal_imm(&mut run, instruction),
                    Op::Sub | Op::Mul | Op::Div | Op::Rem | Op::Pow => {
                        self.op_sub(&mut run, instruction)
                    }
                    Op::BitwiseAnd => self.op_bitwise_and(&mut run, instruction),
                    Op::BitwiseOr => self.op_bitwise_or(&mut run, instruction),
                    Op::BitwiseXor => self.op_bitwise_xor(&mut run, instruction),
                    Op::Shl => self.op_shl(&mut run, instruction),
                    Op::Shr => self.op_shr(&mut run, instruction),
                    Op::LessThan | Op::LessEq | Op::GreaterThan | Op::GreaterEq => {
                        self.op_less_than(&mut run, instruction)
                    }
                    Op::Ushr => self.op_ushr(&mut run, instruction),
                    Op::Neg => self.op_neg(&mut run, instruction),
                    Op::BitwiseNot => self.op_bitwise_not(&mut run, instruction),
                    Op::Equal
                    | Op::NotEqual
                    | Op::LooseEqual
                    | Op::LooseNotEqual
                    | Op::SameValue => self.op_equal(&mut run, instruction),
                    Op::IsEvalIntrinsic => self.op_is_eval_intrinsic(&mut run, instruction),
                    Op::MakeClosure => self.op_make_closure(&mut run, instruction),
                    Op::ArrayBufferCall => self.op_array_buffer_call(&mut run, instruction),
                    Op::SharedArrayBufferCall => {
                        self.op_shared_array_buffer_call(&mut run, instruction)
                    }
                    Op::BigIntCall | Op::DataViewCall => {
                        self.op_big_int_call(&mut run, instruction)
                    }
                    Op::ForInKeys => self.op_for_in_keys(&mut run, instruction),
                    Op::CopyDataProperties => self.op_copy_data_properties(&mut run, instruction),
                    Op::StarReexport => self.op_star_reexport(&mut run, instruction),
                    Op::DefineOwnProperty => self.op_define_own_property(&mut run, instruction),
                    Op::DefineMember => self.op_define_member(&mut run, instruction),
                    Op::PromiseNew => self.op_promise_new(&mut run, instruction),
                    Op::PromiseCall => self.op_promise_call(&mut run, instruction),
                    Op::ImportNamespaceDynamic => {
                        self.op_import_namespace_dynamic(&mut run, instruction)
                    }
                    Op::BindFunction => self.op_bind_function(&mut run, instruction),
                }?;
                match step {
                    super::dispatch_ops::OpStep::Dispatch => pc = run.activation.frame().pc,
                    super::dispatch_ops::OpStep::Activation => continue 'activation,
                    super::dispatch_ops::OpStep::Leave(outcome) => return Ok(outcome),
                }
            }
        }
    }

    /// The per-opcode hooks of a hooked run: the budget checkpoint over the
    /// run's `units` so far, CPU sampling and step tracing. Returns whether
    /// the units were recorded.
    #[cold]
    #[inline(never)]
    fn run_step_hooks(
        &mut self,
        run: &mut super::dispatch_ops::OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
        idx: usize,
        units: u64,
        enforce_budget: bool,
    ) -> Result<bool, VmError> {
        if enforce_budget {
            self.work_budget_stats.record_work(units);
            self.enforce_work_budget_checkpoint()?;
        }
        if let Some(mut profiler) = self.cpu_profiler.take() {
            profiler.maybe_sample_dispatch(self, run.context);
            self.cpu_profiler = Some(profiler);
        }
        if self.tracer.is_some() {
            let function = run.function;
            self.emit_step_trace(
                run.context,
                run.activation.stack(),
                run.top_idx,
                function,
                run.function_id,
                idx,
                instr,
            )?;
        }
        Ok(enforce_budget)
    }
}
