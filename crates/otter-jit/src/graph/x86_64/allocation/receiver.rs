//! Inline constructor receivers over the shared nursery buffer.
//!
//! # Contents
//! - Live family/prototype proof of the new.target, then one LAB fit.
//! - The same proof alone for a receiver escape analysis removed.
//! - One fit and one publication for a DAG of deferred receivers.
//! - Prior children use backward offsets and leaves reload canonical homes.
//! - A collecting buffer refill and one retried fit on a space miss.
//!
//! # Invariants
//! A proof miss resumes the construct. Deferred allocations already have
//! that proof and resume the observable use on a refill miss. The
//! proof is not repeated after the refill: the collector changes no family,
//! prototype or shape, and the fit reads only the plan and the context.
//! Every cell is initialized before the bump. The final cell is the result.
//! Refill and retry misses carry the receiver operation's exact exit reason.
//!
//! # See also
//! - `crate::x86_64::allocation::receiver` owns the proof and fit encoders.
//! - `super::group` owns the same refill boundary for literal shells.

use super::*;
use crate::graph::ir::DeoptReason;

impl Codegen<'_> {
    /// The proofs of `plan` with no allocation: a scalar-replaced receiver
    /// still needs its family and prototype.
    pub(in crate::graph::x86_64) fn emit_check_receiver_plan(
        &mut self,
        node: NodeId,
        plan: otter_vm::jit::JitReceiverAllocationPlan,
    ) {
        let view = self.view_of(node);
        let guard_miss = self.eager_exit(node, DeoptReason::WrongValue);
        crate::x86_64::allocation::emit_receiver_guards(
            &mut self.ops,
            &mut self.relocations,
            view,
            plan,
            guard_miss,
        );
    }

    pub(in crate::graph::x86_64) fn emit_receiver_cells(
        &mut self,
        node: NodeId,
    ) -> Result<(), crate::Unsupported> {
        use crate::graph::receiver_group::{Reservation, Write};

        let view = self.view_of(node);
        let reservation = Reservation::prepare(
            self.graph,
            view,
            node,
            self.slots,
            &self.loc(node).inputs,
            self.sp_delta,
        )?;
        if let Reservation::New { layout, .. } = reservation {
            self.emit_check_receiver_plan(node, layout);
        }
        let bytes = reservation.bytes();
        let refill = self.ops.new_dynamic_label();
        let initialize = self.ops.new_dynamic_label();
        crate::x86_64::allocation::emit_receiver_probe(&mut self.ops, bytes, 15, refill);
        dynasm!(self.ops ; .arch x64 ; jmp =>initialize ; =>refill);
        self.emit_probe_allocation(
            node,
            abi::STUB_ALLOC_GROUP_ENSURE,
            [
                AllocationValue::Constant(otter_vm::Value::number_i32(bytes as i32).to_bits()),
                AllocationValue::Constant(crate::entry::VALUE_UNDEFINED),
                AllocationValue::Constant(crate::entry::VALUE_UNDEFINED),
            ],
            None,
        )?;
        let miss = self.typed_exit(
            node,
            crate::graph::frame::allocation_exit_reason(&self.graph.node(node).kind),
            abi::ExitAction::Resume,
        );
        crate::x86_64::allocation::emit_receiver_probe(&mut self.ops, bytes, 15, miss);
        dynasm!(self.ops ; .arch x64 ; =>initialize);
        // The entire range fits. Advance only the unpublished candidate,
        // never the LAB top. All child references point to initialized cells.
        reservation.initialize(view, |write| match write {
            Write::Begin { delta, layout, supplied } => {
                if delta != 0 {
                    dynasm!(self.ops ; .arch x64 ; add r9,delta as i32);
                }
                crate::x86_64::allocation::emit_receiver_init(&mut self.ops, view, layout, supplied);
            }
            Write::Input { byte, value } => {
                crate::x86_64::allocation::emit_value(&mut self.ops, 10, value);
                dynasm!(self.ops ; .arch x64 ; mov [r9 + byte as i32], r10);
            }
            Write::Child { byte, distance } => {
                dynasm!(self.ops ; .arch x64 ; lea r10,[r9 - distance as i32] ; mov [r9 + byte as i32], r10);
            }
        });
        crate::x86_64::allocation::emit_receiver_bump(&mut self.ops);
        Ok(())
    }
}
