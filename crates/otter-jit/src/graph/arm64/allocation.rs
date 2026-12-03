//! Native literal allocation with a canonical collecting miss.
//!
//! # Contents
//! - Object/array fit using VM-prepared geometry and declared temporaries.
//! - Direct committed span ABI with no interpreter register-window publication.
//!
//! # Invariants
//! The candidate never aliases the result; the result's previous occupant stays
//! intact until cold canonical saves. The own source realm guards the fit, and
//! the existing VM allocator selects that same source realm on a miss.
//! Literal geometry comes from that same source; each field's observation
//! record comes from the node, selected before any collecting clobber.
//! The allocation site's compiled placement selects the buffer and header; a
//! tracking site leaves before effects only when placement becomes old. A final
//! young decision keeps the same tagged births; GC ignores their final counters.
//!
//! # See also
//! `crate::arm64::allocation` owns the one LAB probe/init/publish implementation.

use super::{Codegen, CommittedArgument, DeoptReason, Kind, Location, NodeId, abi};
use crate::allocation::{AllocationValue, EmptyLiteralLayout, LabRegisters};
use crate::arm64::allocation::{
    emit_array_literal, emit_boilerplate_array, emit_empty_literal, emit_object_literal,
};
use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};
use otter_vm::jit::{
    JIT_SITE_CREATED_OFFSET, JIT_SITE_DECISION_OFFSET, JIT_SITE_TENURE, JitSiteMode,
};

impl Codegen<'_> {
    pub(super) fn emit_literal_allocation(
        &mut self,
        node: NodeId,
        destination: u8,
    ) -> Result<(), crate::Unsupported> {
        let data = self.graph.node(node);
        let source = self.view_of(node);
        let realm = source.literal_allocations.realm_id;
        let cage_base = source.cage_base as u64;
        let object = source.literal_allocations.objects.get(&data.pc).cloned();
        // A spliced body's rest list has no instruction of its own to plan;
        // its geometry is its count's.
        let array = source
            .literal_allocations
            .arrays
            .get(&data.pc)
            .copied()
            .or_else(|| {
                (data.kind == Kind::NewArrayLiteral
                    && !source
                        .literal_allocations
                        .boilerplates
                        .contains_key(&data.pc))
                .then(|| otter_vm::jit::JitArrayLiteralAllocationPlan::new(data.inputs.len()))
                .flatten()
            });
        let boilerplate = source
            .literal_allocations
            .boilerplates
            .get(&data.pc)
            .copied();
        let site = source
            .literal_allocations
            .sites
            .get(&data.pc)
            .copied()
            .unwrap_or_default();
        let kind = data.kind.clone();
        let allocation = self.allocation.node(node);
        let values = allocation.inputs.clone();
        let inputs = values
            .iter()
            .map(|location| match *location {
                Location::TaggedSlot(_) => Ok(AllocationValue::StackByte(
                    self.slots.offset(*location) + self.sp_delta,
                )),
                Location::Constant(value) => match self.graph.node(value).kind {
                    Kind::ConstTagged(bits) => Ok(AllocationValue::Constant(bits)),
                    _ => Err(crate::Unsupported::OperandShape(
                        "literal input is not tagged",
                    )),
                },
                _ => Err(crate::Unsupported::OperandShape(
                    "literal input needs a canonical tagged home",
                )),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let regs = LabRegisters {
            buffer: allocation.gp_temps[0],
            candidate: allocation.gp_temps[1],
            end: allocation.gp_temps[2],
            scratch: allocation.gp_temps[3],
            size: 17,
        };
        debug_assert!(!allocation.gp_temps.contains(&destination));
        let slow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let fitted = self.ops.new_dynamic_label();
        let fits = match &kind {
            Kind::NewObjectLiteral { fields } => object.is_some() && fields.is_some(),
            Kind::NewArrayLiteral => array.is_some() || boilerplate.is_some(),
            _ => unreachable!("literal allocation kind"),
        };
        if fits && site.mode == JitSiteMode::Track {
            // Only a change of placement needs reconstruction and recompilation.
            // DontTenure still accepts this young header and its site tag; final
            // records ignore survival feedback and reset counters every scavenge.
            let exit = self.eager_exit(node, DeoptReason::AllocationSiteDecided);
            self.load_immediate(16, site.record);
            dynasm!(self.ops ; .arch aarch64
                ; ldrb w17, [x16, JIT_SITE_DECISION_OFFSET]
                ; cmp w17, u32::from(JIT_SITE_TENURE) ; b.eq =>exit);
        }
        let stub = match kind {
            Kind::NewObjectLiteral { fields } => {
                if let Some((plan, fields)) = object.zip(fields) {
                    emit_object_literal(
                        &mut self.ops,
                        &mut self.relocations,
                        self.routines,
                        source,
                        20,
                        realm,
                        &plan,
                        site,
                        &fields,
                        &inputs,
                        regs,
                        slow,
                    );
                    dynasm!(self.ops ; .arch aarch64 ; b =>fitted);
                }
                abi::STUB_JIT_NEW_OBJECT_LITERAL
            }
            Kind::NewArrayLiteral => {
                if let Some(plan) = boilerplate {
                    emit_boilerplate_array(
                        &mut self.ops,
                        &mut self.relocations,
                        20,
                        realm,
                        cage_base,
                        plan,
                        site,
                        regs,
                        slow,
                    );
                    dynasm!(self.ops ; .arch aarch64 ; b =>fitted);
                } else if let Some(plan) = array {
                    emit_array_literal(
                        &mut self.ops,
                        &mut self.relocations,
                        20,
                        realm,
                        cage_base,
                        plan,
                        site,
                        &inputs,
                        regs,
                        slow,
                    );
                    dynasm!(self.ops ; .arch aarch64 ; b =>fitted);
                }
                abi::STUB_JIT_NEW_ARRAY
            }
            _ => unreachable!("literal allocation kind"),
        };
        if fits {
            dynasm!(self.ops ; .arch aarch64 ; =>fitted);
            if site.mode == JitSiteMode::Track {
                // The tagged birth counts toward the site's survival ratio.
                self.load_immediate(16, site.record);
                dynasm!(self.ops ; .arch aarch64
                    ; ldr w17, [x16, JIT_SITE_CREATED_OFFSET]
                    ; add w17, w17, #1
                    ; str w17, [x16, JIT_SITE_CREATED_OFFSET]);
            }
            dynasm!(self.ops ; .arch aarch64 ; mov X(destination), X(regs.candidate) ; b =>done);
        }
        dynasm!(self.ops ; .arch aarch64 ; =>slow);
        self.emit_committed_span_call(node, stub, &values, destination)?;
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        Ok(())
    }

    pub(super) fn emit_empty_allocation(
        &mut self,
        node: NodeId,
        destination: u8,
    ) -> Result<(), crate::Unsupported> {
        let plans = &self.view_of(node).literal_allocations;
        let realm_id = plans.realm_id;
        let allocation = self.allocation.node(node);
        let regs = LabRegisters {
            buffer: allocation.gp_temps[0],
            candidate: allocation.gp_temps[1],
            end: allocation.gp_temps[2],
            scratch: allocation.gp_temps[3],
            size: 17,
        };
        debug_assert!(!allocation.gp_temps.contains(&destination));
        let slow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let (layout, stub) = match self.graph.node(node).kind {
            Kind::NewObject => (
                crate::graph::allocation_groups::empty_object(self.view_of(node), self.graph, node),
                abi::STUB_JIT_NEW_OBJECT,
            ),
            Kind::NewNullPrototypeObject => (
                plans.null_object.map(EmptyLiteralLayout::Object),
                abi::STUB_JIT_NEW_NULL_PROTOTYPE_OBJECT,
            ),
            Kind::NewArrayEmpty => (
                Some(EmptyLiteralLayout::Array(plans.array)),
                abi::STUB_JIT_NEW_ARRAY,
            ),
            _ => unreachable!("empty allocation kind"),
        };
        if let Some(layout) = layout {
            emit_empty_literal(&mut self.ops, 20, realm_id, layout, regs, slow);
            dynasm!(self.ops ; .arch aarch64 ; mov X(destination), X(regs.candidate) ; b =>done);
        }
        dynasm!(self.ops ; .arch aarch64 ; =>slow);
        self.emit_committed_call(
            node,
            stub,
            &[CommittedArgument::Scalar(0), CommittedArgument::Scalar(0)],
            Some(destination),
        )?;
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        Ok(())
    }
}

impl Codegen<'_> {
    /// A regex literal's young birth from its baked image; the committed
    /// miss makes the RegExp in the runtime.
    pub(super) fn emit_regexp_allocation(
        &mut self,
        node: NodeId,
        destination: u8,
    ) -> Result<(), crate::Unsupported> {
        let Kind::NewRegExp(byte_pc) = self.graph.node(node).kind else {
            unreachable!("regexp allocation kind");
        };
        let source = self.view_of(node);
        let realm = source.literal_allocations.realm_id;
        let plan = *source.literal_allocations.regexps.get(&byte_pc).ok_or(
            crate::Unsupported::OperandShape("graph regexp literal plan"),
        )?;
        let allocation = self.allocation.node(node);
        let regs = LabRegisters {
            buffer: allocation.gp_temps[0],
            candidate: allocation.gp_temps[1],
            end: allocation.gp_temps[2],
            scratch: allocation.gp_temps[3],
            size: 17,
        };
        debug_assert!(!allocation.gp_temps.contains(&destination));
        let slow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        crate::arm64::allocation::emit_regexp_literal(&mut self.ops, 20, realm, &plan, regs, slow);
        dynasm!(self.ops ; .arch aarch64 ; mov X(destination), X(regs.candidate) ; b =>done ; =>slow);
        self.emit_committed_call(
            node,
            abi::STUB_JIT_REGEXP_LITERAL,
            &[
                CommittedArgument::Scalar(u64::from(plan.constant)),
                CommittedArgument::Scalar(u64::from(source.code_block.id)),
            ],
            Some(destination),
        )?;
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        Ok(())
    }
}

mod lexical;

mod concat_cache;
mod primitive;

mod group;

mod receiver;
