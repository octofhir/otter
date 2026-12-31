//! x86 Graph block control, phi edges and interrupt polling.
//!
//! # Contents
//! - Shared edge assignments followed by native jumps and predicates.
//! - Loop polling with canonical preservation and typed continuation routing.
//!
//! # Invariants
//! - Edge moves finish before a successor observes its assigned phi registers.
//! - Float comparisons keep ECMAScript unordered results, including `!=`.
//! - NoAlloc polls never expire tagged homes; recovery remains exact-source.
//!
//! # See also
//! - `super::super::emission` owns edge and forwarding decisions.

use super::*;

impl<'a> Codegen<'a> {
    pub(super) fn edge_moves(&self, from: BlockId, to: BlockId) -> Vec<Move> {
        super::super::emission::edge_moves(self.allocation, from, to)
    }
    pub(super) fn forwarded(&self, block: BlockId) -> BlockId {
        super::super::emission::forwarded(self.graph, self.allocation, block)
    }

    /// The successor labels of the truthiness branch `control`, as its own
    /// emission would name them.
    pub(super) fn branch_sink(&self, control: NodeId, next: Option<BlockId>) -> super::BooleanSink {
        let Kind::Branch {
            if_true, if_false, ..
        } = self.graph.node(control).kind
        else {
            unreachable!("a fused producer answers a branch");
        };
        super::BooleanSink {
            if_true: self.labels[&self.forwarded(if_true)],
            if_false: self.labels[&self.forwarded(if_false)],
            next: next.map(|block| self.labels[&block]),
        }
    }

    /// Test flags for a fused two-way predicate, preserving layout fallthrough.
    pub(super) fn emit_sink_condition(&mut self, condition: Condition) {
        let Some(sink) = self.sink else { return };
        let (condition, target, otherwise) = sink.conditional(condition);
        self.emit_branch_condition(condition, false, target);
        if let Some(otherwise) = otherwise {
            dynasm!(self.ops ; .arch x64 ; jmp =>otherwise);
        }
    }

    /// Bind a producer's two answers, `yes` and `no`: fused, each jumps to
    /// its successor; otherwise each materializes its tagged boolean in
    /// `Rq(destination)` and continues at `done`.
    pub(super) fn emit_boolean_outcomes(
        &mut self,
        [yes, no]: [DynamicLabel; 2],
        destination: u8,
        done: DynamicLabel,
    ) {
        if let Some(sink) = self.sink {
            dynasm!(self.ops ; .arch x64
                ; =>yes ; jmp =>sink.if_true
                ; =>no ; jmp =>sink.if_false);
        } else {
            dynasm!(self.ops ; .arch x64 ; =>yes);
            self.load_immediate(destination, otter_vm::value::tag::VALUE_TRUE);
            dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>no);
            self.load_immediate(destination, otter_vm::value::tag::VALUE_FALSE);
            dynasm!(self.ops ; .arch x64 ; jmp =>done);
        }
    }

    /// A fused producer's answer computed into `Rq(value)` as a tagged
    /// boolean, delivered to its successors. Nothing when unfused.
    pub(super) fn emit_sink_register(&mut self, value: u8) {
        if self.sink.is_some() {
            dynasm!(self.ops ; .arch x64 ; cmp Rq(value), otter_vm::value::tag::VALUE_TRUE as i32);
            self.emit_sink_condition(Condition::Equal);
        }
    }
    pub(super) fn emit_jump(&mut self, from: BlockId, to: BlockId, next: Option<BlockId>) {
        self.emit_parallel_moves(self.edge_moves(from, to));
        let to = self.forwarded(to);
        if next != Some(to) {
            let label = self.labels[&to];
            dynasm!(self.ops ; .arch x64 ; jmp =>label);
        }
    }
    pub(super) fn emit_control(
        &mut self,
        block: BlockId,
        node: NodeId,
        next: Option<BlockId>,
    ) -> Result<(), Unsupported> {
        let allocation = self.loc(node);
        match self.graph.node(node).kind {
            Kind::Jump(target) => self.emit_jump(block, target, next),
            Kind::JumpLoop(target) => {
                self.emit_backedge_poll(node)?;
                self.emit_parallel_moves(self.edge_moves(block, target));
                let label = self.labels[&target];
                dynasm!(self.ops ; .arch x64 ; jmp =>label);
            }
            Kind::Branch {
                kind,
                if_true,
                if_false,
            } => {
                let if_true = self.forwarded(if_true);
                let if_false = self.forwarded(if_false);
                let true_label = self.labels[&if_true];
                let false_label = self.labels[&if_false];
                match kind {
                    BranchKind::BitSet(bit) => {
                        let input = Self::gp(allocation.inputs[0]);
                        dynasm!(self.ops ; .arch x64 ; test Rd(input), 1i32 << bit);
                        if next == Some(if_true) {
                            dynasm!(self.ops ; .arch x64 ; jz =>false_label);
                            return Ok(());
                        }
                        dynasm!(self.ops ; .arch x64 ; jnz =>true_label);
                    }
                    BranchKind::Int32(condition) => {
                        let a = Self::gp(allocation.inputs[0]);
                        let b = allocation.inputs[1];
                        self.emit_int32_compare(a, b);
                        if next == Some(if_true) {
                            self.emit_branch_condition(condition.negate(), false, false_label);
                            return Ok(());
                        }
                        self.emit_branch_condition(condition, false, true_label);
                    }
                    BranchKind::Float64(condition) => {
                        let a = Self::fp(allocation.inputs[0]);
                        let b = Self::fp(allocation.inputs[1]);
                        // UCOMISD sets CF and ZF on unordered. Orient ordered
                        // comparisons as above/above-equal so NaN always fails.
                        if matches!(condition, Condition::Less | Condition::LessEqual) {
                            dynasm!(self.ops ; .arch x64 ; ucomisd Rx(b), Rx(a));
                        } else {
                            dynasm!(self.ops ; .arch x64 ; ucomisd Rx(a), Rx(b));
                        }
                        let fallthrough = next == Some(if_true);
                        let target = if fallthrough { false_label } else { true_label };
                        match condition {
                            Condition::Less | Condition::Greater if fallthrough => {
                                dynasm!(self.ops ; .arch x64 ; jbe =>target)
                            }
                            Condition::Less | Condition::Greater => {
                                dynasm!(self.ops ; .arch x64 ; ja =>target)
                            }
                            Condition::LessEqual | Condition::GreaterEqual if fallthrough => {
                                dynasm!(self.ops ; .arch x64 ; jb =>target)
                            }
                            Condition::LessEqual | Condition::GreaterEqual => {
                                dynasm!(self.ops ; .arch x64 ; jae =>target)
                            }
                            Condition::Equal | Condition::NotEqual => self.emit_branch_condition(
                                if fallthrough {
                                    condition.negate()
                                } else {
                                    condition
                                },
                                true,
                                target,
                            ),
                        }
                        if fallthrough {
                            return Ok(());
                        }
                    }
                    BranchKind::Float64Truthy => {
                        // Zero compares equal and NaN unordered: both falsy.
                        let a = Self::fp(allocation.inputs[0]);
                        dynasm!(self.ops ; .arch x64
                            ; xorpd xmm15, xmm15
                            ; ucomisd Rx(a), xmm15);
                        if next == Some(if_true) {
                            dynasm!(self.ops ; .arch x64 ; je =>false_label);
                            return Ok(());
                        }
                        dynasm!(self.ops ; .arch x64 ; jne =>true_label);
                    }
                    // An equality whose true successor follows leaves for
                    // the false one on inequality.
                    BranchKind::TaggedEqual => {
                        let a = Self::gp(allocation.inputs[0]);
                        let b = Self::gp(allocation.inputs[1]);
                        dynasm!(self.ops ; .arch x64 ; cmp Rq(a), Rq(b));
                        if next == Some(if_true) {
                            dynasm!(self.ops ; .arch x64 ; jne =>false_label);
                            return Ok(());
                        }
                        dynasm!(self.ops ; .arch x64 ; je =>true_label);
                    }
                    BranchKind::WordEqual(bits) => {
                        let a = Self::gp(allocation.inputs[0]);
                        self.load_immediate(10, u64::from(bits));
                        dynasm!(self.ops ; .arch x64 ; cmp Rq(a), r10);
                        if next == Some(if_true) {
                            dynasm!(self.ops ; .arch x64 ; jne =>false_label);
                            return Ok(());
                        }
                        dynasm!(self.ops ; .arch x64 ; je =>true_label);
                    }
                    BranchKind::Nullish => {
                        let input = Self::gp(allocation.inputs[0]);
                        let sink = self.branch_sink(node, next);
                        let (condition, target, otherwise) = sink.conditional(Condition::Equal);
                        dynasm!(self.ops ; .arch x64
                            ; mov r10, Rq(input) ; or r10, tag::UNDEFINED_TAG as i32
                            ; cmp r10, tag::VALUE_UNDEFINED as i32);
                        self.emit_branch_condition(condition, false, target);
                        if let Some(otherwise) = otherwise {
                            dynasm!(self.ops ; .arch x64 ; jmp =>otherwise);
                        }
                        return Ok(());
                    }
                    BranchKind::Truthy
                        if self
                            .graph
                            .node(self.graph.node(node).inputs[0])
                            .kind
                            .produces_boolean() =>
                    {
                        let a = Self::gp(allocation.inputs[0]);
                        dynasm!(self.ops ; .arch x64 ; cmp Rq(a), tag::VALUE_TRUE as i32);
                        if next == Some(if_true) {
                            dynasm!(self.ops ; .arch x64 ; jne =>false_label);
                            return Ok(());
                        }
                        dynasm!(self.ops ; .arch x64 ; je =>true_label);
                    }
                    BranchKind::Truthy => {
                        let a = Self::gp(allocation.inputs[0]);
                        self.emit_truthy_branch(a, true_label, false_label);
                        return Ok(());
                    }
                }
                if next != Some(if_false) {
                    dynasm!(self.ops ; .arch x64 ; jmp =>false_label);
                }
            }
            Kind::Return => {
                self.emit_move(allocation.inputs[0], Location::Gp(0));
                if next.is_some() {
                    let returned = self.returned;
                    dynasm!(self.ops ; .arch x64 ; jmp =>returned);
                }
            }
            Kind::Deopt(reason) => {
                let label = self.eager_exit(node, reason);
                dynasm!(self.ops ; .arch x64 ; jmp =>label);
            }
            _ => return Err(Unsupported::OperandShape("graph x86 control")),
        }
        Ok(())
    }
    pub(super) fn emit_backedge_poll(&mut self, node: NodeId) -> Result<(), Unsupported> {
        let slow = self.ops.new_dynamic_label();
        let resume = self.ops.new_dynamic_label();
        let fuel_cell = self.view.backedge_fuel_cell;
        // A loop whose countdown lives in a register tests it here; the
        // shared cell is read again after the poll re-armed it.
        let register_fuel = self
            .loc(node)
            .inputs
            .first()
            .map(|&location| Self::gp(location));
        if let Some(fuel) = register_fuel {
            dynasm!(self.ops ; .arch x64 ; cmp Rq(fuel), 0 ; jle =>slow ; =>resume);
        } else {
            crate::x86_64::values::emit_load_backedge_fuel_cell(
                &mut self.ops,
                &mut self.relocations,
                10,
                fuel_cell,
            );
            dynasm!(self.ops ; .arch x64
                // An interrupt trip zeroes the countdown.
                ; sub QWORD [r10], 1 ; jle =>slow ; =>resume
            );
        }
        let pc = self
            .graph
            .node(node)
            .eager
            .map(|state| self.graph.frame_state(state).pc)
            .unwrap_or(0);
        let exit = self.typed_exit(node, abi::ExitReason::Interrupt, abi::ExitAction::Resume);
        let (threw, _) = self.throw_targets_at(node, pc);
        let fatal = self.fatal;
        let poll_safepoint = self.helper_safepoint(node)?;
        self.deferred.push(Box::new(move |codegen| {
            let restore_resume = codegen.ops.new_dynamic_label();
            let restore_exit = codegen.ops.new_dynamic_label();
            let restore_threw = codegen.ops.new_dynamic_label();
            dynasm!(codegen.ops ; .arch x64 ; =>slow);
            codegen.save_live_homes(node);
            codegen.emit_stamp(poll_safepoint);
            dynasm!(codegen.ops ; .arch x64
                ; mov DWORD [r14 + crate::entry::NATIVE_FRAME_PC_OFFSET as i32], pc as i32
                ; mov rdi, r15
            );
            codegen.emit_stub_call(abi::STUB_JIT_BACKEDGE_POLL);
            dynasm!(codegen.ops ; .arch x64
                ; cmp eax, abi::NativeResultStatus::Success as i32 ; je =>restore_resume
                ; cmp eax, abi::NativeResultStatus::Yield as i32 ; je =>restore_resume
                ; cmp eax, abi::NativeResultStatus::Throw as i32 ; je =>restore_threw
                ; cmp eax, abi::NativeResultStatus::SideExit as i32 ; je =>restore_exit
                ; jmp =>fatal
            );
            for (label, target) in [
                (restore_resume, resume),
                (restore_exit, exit),
                (restore_threw, threw),
            ] {
                dynasm!(codegen.ops ; .arch x64 ; =>label);
                codegen.restore_live_homes(node);
                if let Some(fuel) = register_fuel
                    && target == resume
                {
                    crate::x86_64::values::emit_load_backedge_fuel_cell(
                        &mut codegen.ops,
                        &mut codegen.relocations,
                        10,
                        fuel_cell,
                    );
                    dynasm!(codegen.ops ; .arch x64 ; mov Rq(fuel), [r10]);
                }
                dynasm!(codegen.ops ; .arch x64 ; jmp =>target);
            }
        }));
        Ok(())
    }
}
