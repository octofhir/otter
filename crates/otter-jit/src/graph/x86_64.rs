//! Native x86-64 Graph instruction encoding over the shared SSA contracts.
//!
//! # Contents
//! - Canonical homes, parallel moves and ordinary/OSR entry publication.
//! - Target instruction modules for control, scalars, memory and calls.
//! - Source-owned field bounds and non-converting nullish comparisons.
//! - Finalized bytes and metadata through the one Graph emission owner.
//!
//! # Invariants
//! - R15 is context, R14 frame, R13 window; R10/R11 and XMM15 are scratch.
//! - Collecting transitions preserve values only in traced canonical homes.
//! - Stack staging is aligned and every slot access includes its current delta.
//! - Private JS entries and platform C calls retain their distinct shared ABIs.
//! - The shared frame admission proof may defer publication across a
//!   nonobserving body. Cold entry helpers and eager reconstruction publish
//!   the complete reserved record before accessing the VM.
//!
//! # See also
//! - `super::registers::X86_64` owns physical allocation constraints.
//! - `crate::x86_64::frame` owns native frame creation and retirement.

// Dynamic register operands are already u8; dynasm preserves an Into conversion.
#![allow(clippy::useless_conversion)]

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm, x64::Assembler};
use otter_vm::{JitCompileSnapshot, native_abi as abi, value::tag};
use rustc_hash::FxHashMap;

use super::builder::Built;
use super::call::CommittedArgument;
use super::emission::{Emission, ExitSite, Int32Projection};
use super::frame::{SlotLayout, exit_reason};
use super::ir::{BlockId, BranchKind, Condition, DeoptReason, Graph, Kind, NodeId, Repr};
use super::metadata::{self, FIRST_SITE_SAFEPOINT};
use super::regalloc::{Allocation, Location, Move};
use crate::Unsupported;
use crate::artifact::relocation::{RelocationCapture, RelocationTarget};
use crate::x86_64::values::{emit_load_symbol_u64, emit_load_u64};

mod allocation;
mod array_char_codes;
mod array_method;
mod array_mutation;
mod barriers;
mod binding;
mod calls;
mod control;
mod elements;
mod exits;
mod field_types;
mod guards;
mod homes;
mod keyed_load;
mod keyed_store;
mod memory;
mod native_leaf;
mod nullish;
mod properties;
mod scalar;
mod tail_call;
pub(crate) mod truthy;
mod typed_compare_loop;
mod typed_copy_loop;

type Deferred<'a> = Box<dyn FnOnce(&mut Codegen<'a>) + 'a>;

struct Codegen<'a> {
    ops: Assembler,
    relocations: RelocationCapture,
    view: &'a JitCompileSnapshot,
    inline_views: &'a [std::sync::Arc<JitCompileSnapshot>],
    graph: &'a Graph,
    allocation: &'a Allocation,
    layout: &'a [BlockId],
    slots: SlotLayout,
    sp_delta: u32,
    labels: FxHashMap<BlockId, DynamicLabel>,
    exits: Vec<ExitSite>,
    deferred: Vec<Deferred<'a>>,
    integer_projections: Vec<Int32Projection>,
    /// The first failure of deferred code, reported when emission ends.
    deferred_failure: Option<Unsupported>,
    returned: DynamicLabel,
    deopt: DynamicLabel,
    fatal: DynamicLabel,
    activation: crate::frame::ActivationExits,
    spill: crate::frame::SpillArea,
    entry_shape: crate::call_linkage::EntryShape,
    transitions: &'a crate::entry::TransitionTable,
    deopt_runtime: u64,
    plan: &'a crate::template::TemplatePlan,
    plan_index: metadata::OperationIndex,
    /// Shared property routines requested by Generic sites.
    /// The compiler's routine set, which generic sites call.
    routines: &'a crate::routines::RoutineRequest<'a>,
    no_direct_call_events: Option<crate::template::DirectCallEvents>,
    no_code_map: Option<crate::artifact::CodeMapCapture>,
    spliced_functions: std::collections::BTreeSet<u32>,
    node_offsets: Vec<(usize, NodeId)>,
    threw: DynamicLabel,
    committed_throw: DynamicLabel,
    propagate: DynamicLabel,
    materialize: DynamicLabel,
    /// Exact root records of the collecting boundaries emitted so far.
    sites: metadata::SitePlan<'a>,
    return_sites: Vec<abi::SafepointEntry>,
    /// The truthiness branch each fused boolean producer answers into, by
    /// producer (see [`super::emission::fused_branches`]).
    fused: FxHashMap<NodeId, NodeId>,
    /// The successors of the producer being emitted, while it is fused.
    sink: Option<BooleanSink>,
}

use super::emission::BooleanSink;

/// Encode the production graph, with one entry and one recovery contract.
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit(
    view: &JitCompileSnapshot,
    built: &Built,
    allocation: &Allocation,
    transitions: &crate::entry::TransitionTable,
    routines: &crate::routines::RoutineRequest<'_>,
    code_object_id: u64,
    deopt_runtime: *const otter_vm::deopt::DeoptRuntime,
    plan: &crate::template::TemplatePlan,
    slots: SlotLayout,
    capture_relocations: bool,
) -> Result<Emission, Unsupported> {
    metadata::validate_generic_sources(&built.graph)?;
    slots.validate(view.code_block.register_count)?;
    let mut ops = Assembler::new()
        .map_err(|_| Unsupported::Backend(crate::BackendFailure::AssemblerAllocation))?;
    let labels = built
        .layout
        .iter()
        .map(|&id| (id, ops.new_dynamic_label()))
        .collect();
    let returned = ops.new_dynamic_label();
    let deopt = ops.new_dynamic_label();
    let fatal = ops.new_dynamic_label();
    let activation = crate::frame::ActivationExits {
        construct: ops.new_dynamic_label(),
        side_exit: ops.new_dynamic_label(),
    };
    let threw = ops.new_dynamic_label();
    let committed_throw = ops.new_dynamic_label();
    let propagate = ops.new_dynamic_label();
    let materialize = ops.new_dynamic_label();
    let lazy_window = !built
        .graph
        .nodes
        .iter()
        .any(|node| matches!(node.kind, Kind::Generic { .. } | Kind::LoadWindow(_)));
    let shape = crate::call_linkage::EntryShape::of(
        view,
        code_object_id,
        abi::NativeFrameKind::Optimizing,
        true,
    )?
    .with_lazy_window(lazy_window);
    // Publication initializes the exception scratch. Every other home is
    // rooted only by a boundary that wrote it.
    let spill = crate::frame::SpillArea {
        bytes: slots.bytes(),
        scratch_slot: Some(slots.spill_tagged),
        safepoint: FIRST_SITE_SAFEPOINT,
        saved_pairs: 0,
        deferred_frame: super::frame::can_defer_frame(shape, &built.graph, allocation),
    };
    let mut codegen = Codegen {
        ops,
        relocations: RelocationCapture::new(capture_relocations),
        view,
        inline_views: &built.inline_views,
        graph: &built.graph,
        allocation,
        layout: &built.layout,
        slots,
        sp_delta: 0,
        labels,
        exits: Vec::new(),
        deferred: Vec::new(),
        integer_projections: Vec::new(),
        deferred_failure: None,
        returned,
        deopt,
        fatal,
        activation,
        spill,
        entry_shape: shape,
        transitions,
        deopt_runtime: deopt_runtime as u64,
        plan,
        plan_index: metadata::OperationIndex::new(plan, view.instructions.len()),
        routines,
        no_direct_call_events: None,
        no_code_map: None,
        spliced_functions: std::collections::BTreeSet::new(),
        node_offsets: Vec::new(),
        threw,
        committed_throw,
        propagate,
        materialize,
        sites: metadata::SitePlan::new(slots),
        return_sites: Vec::new(),
        fused: super::emission::fused_branches(&built.graph, allocation),
        sink: None,
    };
    let tier_entry = codegen.ops.offset().0;
    let body = codegen.ops.new_dynamic_label();
    crate::x86_64::frame::emit_tier_prologue(&mut codegen.ops, shape.kind, spill);
    let osr_dispatch_end = if let Some(osr) = built.osr_entry {
        let osr_label = codegen.labels[&osr];
        let dispatch = codegen.ops.new_dynamic_label();
        dynasm!(codegen.ops ; .arch x64
            ; test BYTE [r14 + crate::entry::NATIVE_FRAME_FLAGS_OFFSET as i32], abi::NativeFrameFlags::OSR_ENTRY as i8
            ; jnz =>dispatch ; jmp =>body ; =>dispatch
            ; and BYTE [r14 + crate::entry::NATIVE_FRAME_FLAGS_OFFSET as i32], !(abi::NativeFrameFlags::OSR_ENTRY as i8)
            ; jmp =>osr_label
        );
        Some(codegen.ops.offset().0)
    } else {
        dynasm!(codegen.ops ; .arch x64 ; jmp =>body);
        None
    };
    let cold = crate::frame::CallEntryCold::new(&mut codegen.ops, shape);
    crate::x86_64::frame::emit_call_entry_cold(
        &mut codegen.ops,
        &mut codegen.relocations,
        transitions,
        view,
        shape,
        activation,
        spill,
        cold,
    );
    let (call_entry, receiver_entry) = crate::x86_64::frame::emit_call_entry(
        &mut codegen.ops,
        &mut codegen.relocations,
        view,
        shape,
        spill,
        cold,
    );
    let (call_entry, receiver_entry) = (call_entry.0, receiver_entry.0);
    dynasm!(codegen.ops ; .arch x64 ; =>body);
    codegen.emit_body()?;
    let body_end = codegen.ops.offset().0;
    codegen.emit_return_path();
    codegen.flush_integer_projections();
    crate::x86_64::frame::emit_exits(
        &mut codegen.ops,
        &mut codegen.relocations,
        transitions,
        view,
        shape,
        activation,
        spill,
    );
    codegen.emit_exit_stubs();
    if let Some(failure) = codegen.deferred_failure.take() {
        return Err(failure);
    }
    codegen
        .return_sites
        .sort_by_key(|site| site.native_return_offset);
    let Codegen {
        ops,
        relocations,
        exits,
        node_offsets,
        sites,
        return_sites,
        spliced_functions,
        ..
    } = codegen;
    Ok(Emission {
        buffer: crate::entry::finalize_assembler(ops)?,
        tier_entry,
        call_entry,
        receiver_entry: (receiver_entry != call_entry).then_some(receiver_entry),
        exits,
        relocations,
        node_offsets,
        body_end,
        osr_dispatch_end,
        site_records: sites.into_records(),
        return_sites,
        spliced_functions,
    })
}

impl<'a> Codegen<'a> {
    fn emit_literal_cell(
        &mut self,
        source_node: NodeId,
        byte_pc: u32,
        dst: u8,
    ) -> Result<(), Unsupported> {
        let source = self.view_of(source_node);
        let cell = source
            .literal_cells
            .get(&byte_pc)
            .ok_or(Unsupported::OperandShape("graph string cell"))?
            .cell_addr;
        emit_load_symbol_u64(
            &mut self.ops,
            &mut self.relocations,
            dst,
            cell as u64,
            RelocationTarget::LiteralCell {
                function_id: source.code_block.id,
                byte_pc,
            },
        );
        dynasm!(self.ops ; .arch x64 ; mov Rq(dst), [Rq(dst)]);
        Ok(())
    }

    fn view_of(&self, node: NodeId) -> &'a JitCompileSnapshot {
        metadata::source_view(self.view, self.inline_views, self.graph, node)
    }
    fn gp(location: Location) -> u8 {
        match location {
            Location::Gp(r) => r,
            other => unreachable!("expected GP: {other:?}"),
        }
    }
    fn fp(location: Location) -> u8 {
        match location {
            Location::Fp(r) => r,
            other => unreachable!("expected FP: {other:?}"),
        }
    }
    fn load_immediate(&mut self, register: u8, bits: u64) {
        emit_load_u64(&mut self.ops, register, bits);
    }
    /// Retain this JS site's exact roots and source.
    fn node_safepoint(&mut self, node: NodeId) -> Result<abi::SafepointId, Unsupported> {
        self.sites.source(
            self.view,
            self.inline_views,
            self.graph,
            self.allocation,
            node,
        )
    }
    /// The exact record of an active C helper at `node`.
    fn helper_safepoint(&mut self, node: NodeId) -> Result<abi::SafepointId, Unsupported> {
        self.sites.helper(
            self.view,
            self.inline_views,
            self.graph,
            self.allocation,
            node,
        )
    }
    fn emit_stamp(&mut self, id: abi::SafepointId) {
        dynasm!(self.ops ; .arch x64 ; mov DWORD [r14+abi::NATIVE_FRAME_CALL_SITE_OFFSET as i32],id as i32);
    }
    fn stamp_node_safepoint(&mut self, node: NodeId) -> Result<abi::SafepointId, Unsupported> {
        let id = self.helper_safepoint(node)?;
        self.emit_stamp(id);
        Ok(id)
    }
    fn record_js_return(
        &mut self,
        node: NodeId,
        offset: dynasmrt::AssemblyOffset,
    ) -> Result<(), Unsupported> {
        let safepoint_id = self.node_safepoint(node)?;
        crate::return_sites::ReturnSiteRecorder {
            entries: &mut self.return_sites,
            safepoint_id,
            logical_pc: self.graph.outer_pc(node),
        }
        .record(offset)
    }

    fn stamp_pc(&mut self, node: NodeId) {
        let pc = self.graph.outer_pc(node);
        dynasm!(self.ops ; .arch x64
            ; mov DWORD [r14 + crate::entry::NATIVE_FRAME_PC_OFFSET as i32], pc as i32
        );
    }
    fn loc(&self, node: NodeId) -> &'a super::regalloc::NodeAllocation {
        self.allocation.node(node)
    }

    fn emit_body(&mut self) -> Result<(), Unsupported> {
        let entry = self.layout.first().copied();
        let mut forwarders: FxHashMap<BlockId, Vec<BlockId>> = FxHashMap::default();
        let mut order = Vec::new();
        for &block in self.layout {
            let target = super::emission::forwarded(self.graph, self.allocation, block);
            if target != block && Some(block) != entry && !self.graph.block(block).is_loop {
                forwarders.entry(target).or_default().push(block);
            } else {
                order.push(block);
            }
        }
        for (position, &block) in order.iter().enumerate() {
            let next = order.get(position + 1).copied();
            let label = self.labels[&block];
            dynasm!(self.ops ; .arch x64 ; =>label);
            for alias in forwarders.remove(&block).unwrap_or_default() {
                let label = self.labels[&alias];
                dynasm!(self.ops ; .arch x64 ; =>label);
            }
            let data = self.graph.block(block);
            for &phi in &data.phis {
                if !self.allocation.node(phi).skipped {
                    self.spill_definition(phi);
                }
            }
            let mut fused_control = None;
            for &node in &data.body {
                if self.allocation.node(node).skipped {
                    continue;
                }
                self.node_offsets.push((self.ops.offset().0, node));
                for mov in self.allocation.node(node).moves.clone() {
                    self.emit_move(mov.from, mov.to);
                }
                if let Some(&control) = self.fused.get(&node) {
                    self.sink = Some(self.branch_sink(control, next));
                    let emitted = self.audited(node, |codegen| codegen.emit_node(node));
                    self.sink = None;
                    emitted?;
                    fused_control = Some(control);
                    continue;
                }
                self.audited(node, |codegen| codegen.emit_node(node))?;
                self.spill_definition(node);
            }
            let control = data.control.expect("terminated block");
            self.node_offsets.push((self.ops.offset().0, control));
            if fused_control == Some(control) {
                // The producer already selected the branch's successor.
                continue;
            }
            for mov in self.allocation.node(control).moves.clone() {
                self.emit_move(mov.from, mov.to);
            }
            self.audited(control, |codegen| {
                codegen.emit_control(block, control, next)
            })?;
        }
        debug_assert!(forwarders.is_empty());
        Ok(())
    }

    /// Run `emit` for `node`. Debug builds check that every runtime stub it
    /// calls, and every stub of the deferred code it queues, is one of the
    /// node's [`Kind::slow_path_stubs`]. Deferred code runs after the body,
    /// so the entries `emit` queues are the ones past the queue's length
    /// before it.
    fn audited<T>(
        &mut self,
        #[cfg_attr(not(debug_assertions), allow(unused_variables))] node: NodeId,
        emit: impl FnOnce(&mut Self) -> T,
    ) -> T {
        #[cfg(debug_assertions)]
        {
            let outer = self.relocations.begin_stub_audit();
            let queued = self.deferred.len();
            let result = emit(self);
            for index in queued..self.deferred.len() {
                let deferred: Deferred<'a> =
                    std::mem::replace(&mut self.deferred[index], Box::new(|_: &mut Self| {}));
                self.deferred[index] =
                    Box::new(move |codegen: &mut Codegen<'a>| codegen.audited(node, deferred));
            }
            let called = self.relocations.end_stub_audit(outer);
            self.graph.node(node).kind.audit_stub_calls(&called);
            result
        }
        #[cfg(not(debug_assertions))]
        emit(self)
    }
    /// Queue `emit` as deferred code, out of the body's line. It runs with
    /// the stack depth of this point; its failure is reported when emission
    /// ends.
    fn defer(&mut self, emit: impl FnOnce(&mut Codegen<'a>) -> Result<(), Unsupported> + 'a) {
        let sp_delta = self.sp_delta;
        self.deferred
            .push(Box::new(move |codegen: &mut Codegen<'a>| {
                let outer = std::mem::replace(&mut codegen.sp_delta, sp_delta);
                if let Err(failure) = emit(codegen) {
                    codegen.deferred_failure.get_or_insert(failure);
                }
                codegen.sp_delta = outer;
            }));
    }
    fn spill_definition(&mut self, node: NodeId) {
        if let (Some(result), Some(&home)) = (
            self.allocation.node(node).result,
            self.allocation.spill.get(&node),
        ) && result != home
            && self.allocation.definition_spills.contains(&node)
        {
            self.emit_move(result, home);
        }
    }
    fn emit_node(&mut self, node: NodeId) -> Result<(), Unsupported> {
        if self.emit_guard(node)? || self.emit_memory(node)? || self.emit_scalar(node)? {
            return Ok(());
        }
        match &self.graph.node(node).kind {
            Kind::InitialRegister(register) | Kind::LoadWindow(register) => {
                let dst = Self::gp(self.loc(node).result.expect("result"));
                dynasm!(self.ops ; .arch x64 ; mov Rq(dst), [r13 + i32::from(*register) * 8]);
            }
            Kind::CheckDependencies => self.emit_dependency_check(node),
            Kind::CheckStableShapes(_)
            | Kind::CheckFieldTypes(_)
            | Kind::CheckContextSlot { .. }
            | Kind::CheckClosureContext(_) => {
                return Err(Unsupported::OperandShape(
                    "graph shape-fact proof outside a dependency test",
                ));
            }
            Kind::CheckNotNullish { mask } => {
                self.emit_not_nullish(node, *mask);
            }
            Kind::LoadThis | Kind::LoadClosure | Kind::LoadNewTarget => {
                let dst = Self::gp(self.loc(node).result.expect("result"));
                let offset = if self.graph.node(node).kind == Kind::LoadThis {
                    crate::entry::NATIVE_FRAME_THIS_OFFSET
                } else if self.graph.node(node).kind == Kind::LoadNewTarget {
                    crate::entry::NATIVE_FRAME_NEW_TARGET_OFFSET
                } else {
                    crate::entry::NATIVE_FRAME_SELF_OFFSET
                };
                dynasm!(self.ops ; .arch x64 ; mov Rq(dst), [r14 + offset as i32]);
            }
            Kind::LoadGlobalBinding(byte_pc) => self.emit_global_binding(node, *byte_pc)?,
            Kind::LoadGlobalThis => self.emit_global_this(node),
            Kind::LoadLiteral { byte_pc, .. } => {
                self.emit_literal_cell(
                    node,
                    *byte_pc,
                    Self::gp(self.loc(node).result.expect("literal result")),
                )?;
            }
            Kind::AllocationGroup(index) => self.emit_allocation_group(node, *index)?,
            Kind::AllocationProjection(byte) => self.emit_allocation_projection(node, *byte),
            Kind::NativeLeaf(stub) => self.emit_native_leaf(node, *stub)?,
            Kind::ParseDecimalInt => self.emit_parse_decimal_int(node),
            Kind::ArrayCharCodeSpan => self.emit_array_char_code_span(node),
            Kind::AppendArrayCharCodes => self.emit_primitive_add(node, [true, true])?,
            Kind::PrimitiveAdd { input_strings } => {
                self.emit_primitive_add(node, *input_strings)?
            }
            Kind::NumberToString => self.emit_number_to_string(node)?,
            Kind::NativeAllocLeaf(stub) => self.emit_native_alloc_leaf(node, *stub)?,
            Kind::BigIntBinary(operator) => self.emit_bigint_binary(node, *operator)?,
            Kind::PrimitiveCompare(condition) => self.emit_primitive_compare(node, *condition)?,
            Kind::NewRegExp(_) => self.emit_regexp_allocation(node)?,
            Kind::NewObject | Kind::NewNullPrototypeObject | Kind::NewArrayEmpty => {
                self.emit_empty_allocation(node)?
            }
            Kind::NewObjectLiteral { .. } | Kind::NewArrayLiteral => {
                self.emit_literal_allocation(node)?
            }
            Kind::NewReceiver(_) | Kind::MaterializeReceiver(_) => {
                self.emit_receiver_cells(node)?
            }
            Kind::CheckReceiverPlan(plan) => self.emit_check_receiver_plan(node, *plan),
            Kind::NativeNewContext(_)
            | Kind::CopyContext
            | Kind::NewClosure
            | Kind::NewArrayWithLength
            | Kind::NewRestArray(_) => {
                let dst = Self::gp(self.loc(node).result.expect("lexical allocation result"));
                self.emit_lexical_allocation(node, dst)?;
            }
            Kind::CallJs {
                pc,
                plan,
                construct,
                receiver,
                receiver_object,
                allocation,
                tail,
            } => {
                if *tail {
                    self.emit_tail_call(node, *plan)?;
                }
                self.emit_call_js(
                    node,
                    *pc,
                    *plan,
                    *construct,
                    *receiver,
                    *receiver_object,
                    *allocation,
                )?;
            }
            Kind::CallForward {
                pc,
                plan,
                bindings,
                skip,
            } => self.emit_call_forward(node, *pc, *plan, bindings, *skip)?,
            Kind::CallApplyArray { .. } => self.emit_call_apply_array(node)?,
            Kind::Generic { pc, registers } => self.emit_generic(node, *pc, registers)?,
            Kind::ConstTagged(_) | Kind::ConstInt32(_) | Kind::ConstFloat64(_) | Kind::Phi => {}
            _ => return Err(Unsupported::OperandShape("graph x86 node")),
        }
        Ok(())
    }
}
