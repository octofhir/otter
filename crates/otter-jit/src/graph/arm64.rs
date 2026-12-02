//! AArch64 code generation for the graph tier: every node on the locations
//! the allocator chose, slow paths and exits out of line.
//!
//! # Contents
//! - [`emit`] — the whole code object: the tier entry over a published
//!   interpreter frame, the JavaScript call entry, the body in layout order,
//!   deferred slow paths, deopt exits and the shared deopt handler.
//! - Sequential gap moves and target encoding of the shared parallel edge/exit
//!   assignments in [`super::moves`].
//! - Source-owned global binding reads with eager guards shared with Template.
//! - Named loads through selected source-program indices and live shape proofs.
//! - Array lengths skip receiver guards only with an immutable body proof;
//!   every length retains its full-width int32-range guard.
//! - Defining field-summary observation after own stores and shape publication.
//! - Numeric stores encode SSA directly into Value-valid field words.
//! - Non-converting nullish comparisons preserve shape and field facts.
//! - Node emitters for frame, arithmetic, conversion, check, memory, generic
//!   and control nodes.
//! - Number boxing proves the Int32 encoding with one `FJCVTZS` where the CPU
//!   implements it, a convert-and-compare otherwise.
//!
//! # Invariants
//! - Pinned registers: `x19` register window, `x20` context, `x21` reserved
//!   frame record, `x29` frame pointer. The only emitter scratch is `x16`,
//!   `x17` and `d31`; no node writes an allocatable register other than its
//!   result and declared temporaries.
//! - Spill slots live at `sp`: tagged homes first, then untagged homes. Each
//!   safepoint record roots exactly the tagged homes written for live values
//!   at its boundary ([`metadata::SitePlan`]), plus the exception scratch both
//!   entry forms zero before publishing the frame. A proved nonobserving body
//!   defers that publication until an eager exit or semantic entry helper.
//! - Memory spills are stored at definitions. Register-only values populate
//!   canonical homes in collecting slow paths or cold exits.
//! - Actual collecting calls expire tagged homes no live value or frame
//!   state can read, after live-register saves. The full tagged root region
//!   remains fixed; NoAlloc polls and leaf paths do not expire homes.
//! - Field-summary membership misses preserve live registers through a
//!   noncollecting leaf after the store and any child-shape publication.
//! - Static stores use their source snapshot's captured membership only for
//!   the defining owner selected by the destination shape and logical field.
//! - Selected append programs retain descriptor, prototype and capacity guards
//!   before effects. Their FP RHS is encoded into a separate GP word, preserving
//!   canonical recovery and other live uses without a representation transition.
//! - Cold exits materialize their selected canonical recipe, expire homes
//!   outside it, then pass its index to writeback. Throw routing expires all
//!   allocator homes after catch writeback; the rooted window and reserved
//!   exception scratch own recovery and the exception payload.
//! - Exact finalized shapes prove ordinary lookup state. Dynamic shared-cache
//!   guards read the sole current ShapeState byte and permit provisional
//!   runtime feedback; stores reject prototype role before any effect.
//! - Shape transitions clear the source shape's stability byte before
//!   publishing the child shape, through the VM when code subscribed to it;
//!   allocation stores establish the initial shape. A published shape is a
//!   strong root of the installed code, so its edge owes no barrier.
//! - Named loads omit only a receiver shape guard matching their live exact
//!   proof. Holder, prototype-validity and dictionary guards remain intact;
//!   an inherited method load relies on its chain proof as a code dependency.
//! - A far body places an island of veneers, slow paths and exit stubs
//!   after every 16 KiB segment, so a `tbz`/`tbnz` of a cell test reaches
//!   the exit it names; `b.cond` and `cbz` reach ±1 MiB.
//!
//! # See also
//! - [`super::regalloc`] — the locations consumed here.
//! - [`crate::arm64::activation`] — the call-entry and exit protocol shared
//!   with the baseline tier.

#![allow(clippy::useless_conversion)]

use crate::call_linkage::ForwardedBinding;
use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, aarch64::Assembler, dynasm};
use otter_vm::jit::{
    JIT_MAP_WORD_BYTE, JitBodyGuard, JitElementRepr, JitGuardWidth, JitHoleBitmap,
};
use otter_vm::native_abi::{self as abi, ExitAction, ExitReason, NativeResultStatus};
use otter_vm::value::tag;
use otter_vm::{JitCompileSnapshot, ObjectProtocolValueOp, object::ShapeState};
use rustc_hash::FxHashMap;

use super::builder::Built;
use super::call::{CommittedArgument, IntrinsicMethod};
use super::emission::{Emission, ExitSite, Int32Projection};
use super::frame::{SlotLayout, exit_reason};
use super::ir::{
    BlockId, BranchKind, Condition, DeoptReason, Graph, Kind, MathOp, NamedPropertyReceiver,
    NamedStorePlan, NodeId, Repr,
};
use super::metadata::{self, FIRST_SITE_SAFEPOINT};
use super::regalloc::{Allocation, Location, Move};
use crate::Unsupported;
use crate::artifact::relocation::{RelocationCapture, RelocationTarget};
use crate::entry::{
    NATIVE_FRAME_SELF_OFFSET, NATIVE_FRAME_THIS_OFFSET, THREAD_OFFSET, VALUE_HOLE,
    VM_THREAD_GC_HEAP_OFFSET,
};
use crate::field_store::FieldStoreOwner;
use crate::template::arm64::values::{emit_load_symbol_u64, emit_load_u64};

mod allocation;
mod array_char_codes;
mod array_method;
mod array_mutation;
mod binding;
mod builtin_predicates;
mod committed_call;
mod conversions;
mod equality;
mod field_types;
mod keyed_load;
mod keyed_store;
mod native_leaf;
mod nullish;
mod own_fields;
mod tail_call;
pub(crate) mod truthy;
mod typed_compare_loop;
mod typed_copy_loop;

const NUMBER_TAG: u64 = tag::NUMBER_TAG;
const NOT_CELL_MASK: u64 = tag::NOT_CELL_MASK;
/// Every immediate sets bit 1 and every cell is 8-aligned, so a value is a
/// cell exactly when none of these bits is set. Unlike [`NOT_CELL_MASK`],
/// the high Number run and the low three bits form one logical immediate:
/// `tst X(value), #0xfffe_0000_0000_0007` needs no constant register.
const CELL_TEST_MASK: u64 = 0xfffe_0000_0000_0007;
const _: () = assert!(CELL_TEST_MASK & NOT_CELL_MASK == NOT_CELL_MASK);
const VALUE_TRUE: u64 = tag::VALUE_TRUE;
const VALUE_FALSE: u64 = tag::VALUE_FALSE;
const VALUE_UNDEFINED: u64 = tag::VALUE_UNDEFINED;
const VALUE_NULL: u64 = tag::VALUE_NULL;
const DOUBLE_OFFSET: u64 = tag::DOUBLE_ENCODE_OFFSET;
const DETACH_PROTECTOR: u32 = crate::entry::VM_THREAD_ARRAY_BUFFER_DETACH_PROTECTOR_CELL_OFFSET;
const ARRAY_INDEX_PROTECTOR: u32 = crate::entry::VM_THREAD_ARRAY_INDEX_PROTECTOR_CELL_OFFSET;

/// A slow path emitted after the body.
type Deferred<'a> = Box<dyn FnOnce(&mut Codegen<'a>) + 'a>;

/// The flag condition a select picks its first value under.
#[derive(Debug, Clone, Copy)]
enum SelectCondition {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Mi,
    Ls,
}

impl SelectCondition {
    /// Where `condition` holds after an int32 compare, or after a float64
    /// one, whose unordered result satisfies only `!=`.
    fn of(condition: Condition, float: bool) -> Self {
        match (condition, float) {
            (Condition::Equal, _) => Self::Eq,
            (Condition::NotEqual, _) => Self::Ne,
            (Condition::Less, false) => Self::Lt,
            (Condition::Less, true) => Self::Mi,
            (Condition::LessEqual, false) => Self::Le,
            (Condition::LessEqual, true) => Self::Ls,
            (Condition::Greater, _) => Self::Gt,
            (Condition::GreaterEqual, _) => Self::Ge,
        }
    }
}

struct Codegen<'a> {
    ops: Assembler,
    /// Literal-pool label of each float64 constant a move loads, emitted
    /// after the code.
    float_pool: FxHashMap<u64, DynamicLabel>,
    relocations: RelocationCapture,
    view: &'a JitCompileSnapshot,
    /// The snapshot of each inlined body, by origin minus one.
    inline_views: &'a [std::sync::Arc<JitCompileSnapshot>],
    graph: &'a Graph,
    allocation: &'a Allocation,
    layout: &'a [BlockId],
    slots: SlotLayout,
    /// Bytes pushed below the slot base during a call sequence.
    sp_delta: u32,
    labels: FxHashMap<BlockId, DynamicLabel>,
    exits: Vec<ExitSite>,
    /// Deferred slow paths, emitted after the body.
    deferred: Vec<Deferred<'a>>,
    /// Scalar paths with only register effects, emitted in the same islands.
    integer_projections: Vec<Int32Projection>,
    /// The first failure of deferred code, reported when emission ends.
    deferred_failure: Option<Unsupported>,
    /// Shared labels.
    returned: DynamicLabel,
    deopt: DynamicLabel,
    fatal: DynamicLabel,
    activation: crate::frame::ActivationExits,
    spill: crate::frame::SpillArea,
    entry_shape: crate::call_linkage::EntryShape,
    transitions: &'a crate::entry::TransitionTable,
    deopt_runtime: u64,
    /// The baseline operations generic nodes run, one sequence per PC.
    plan: &'a crate::template::TemplatePlan,
    plan_index: metadata::OperationIndex,
    /// Shared property subroutines requested by Generic sites.
    /// The compiler's routine set, which generic sites call.
    routines: &'a crate::routines::RoutineRequest<'a>,
    no_direct_call_events: Option<crate::template::DirectCallEvents>,
    no_code_map: Option<crate::artifact::CodeMapCapture>,
    spliced_functions: std::collections::BTreeSet<u32>,
    node_offsets: Vec<(usize, NodeId)>,
    /// Status-word error parked in the context: finish and route it.
    threw: DynamicLabel,
    /// Exception value in `x0`: route it.
    committed_throw: DynamicLabel,
    /// Exception value in `x0` leaves this frame.
    propagate: DynamicLabel,
    /// Subroutine rebuilding the interpreter frame of the exit in `w17`
    /// without leaving; returns through `x30`.
    materialize: DynamicLabel,
    /// A body past conditional-branch reach is emitted in segments: each
    /// conditional branch to a block or a shared label leaves through a
    /// veneer of its segment, and an island after the segment holds the
    /// segment's slow paths, exit stubs and veneers.
    far: bool,
    island_base: usize,
    exits_flushed: usize,
    veneers: Vec<(DynamicLabel, DynamicLabel)>,
    /// Exact root records of the collecting boundaries emitted so far.
    sites: metadata::SitePlan<'a>,
    return_sites: Vec<abi::SafepointEntry>,
    /// The truthiness branch each fused boolean producer answers into, by
    /// producer (see [`super::emission::fused_branches`]).
    fused: FxHashMap<NodeId, NodeId>,
    /// The successors of the producer being emitted, while it is fused.
    sink: Option<BooleanSink>,
    /// Debug builds: how many entries at the front of `deferred` already
    /// audit their stubs against the node that queued them.
    #[cfg(debug_assertions)]
    deferred_audited: usize,
}

use super::emission::BooleanSink;

/// Body bytes between islands: a segment plus its island stays inside the
/// ±32 KiB a `tbz`/`tbnz` reaches, which cell tests branch to exits with.
const ISLAND_INTERVAL: usize = 16 * 1024;

/// The right operand of an int32 operation.
#[derive(Debug, Clone, Copy)]
enum Int32Operand {
    Register(u8),
    Constant(i32),
}

/// Whether `value` is an AArch64 32-bit logical immediate: a rotated run of
/// ones, repeated in an element of 2, 4, 8, 16 or 32 bits.
fn logical_immediate32(value: u32) -> bool {
    if value == 0 || value == u32::MAX {
        return false;
    }
    let mut size = 32u32;
    // The smallest element the value repeats.
    while size > 2 {
        let half = size / 2;
        let mask = (1u64 << half) - 1;
        if u64::from(value) & mask != (u64::from(value) >> half) & mask {
            break;
        }
        size = half;
    }
    let element = if size == 32 {
        value
    } else {
        value & ((1u32 << size) - 1)
    };
    (0..size).any(|rotation| {
        let rotated = if rotation == 0 {
            element
        } else {
            ((element >> rotation) | (element << (size - rotation)))
                & if size == 32 {
                    u32::MAX
                } else {
                    (1u32 << size) - 1
                }
        };
        rotated != 0 && rotated & rotated.wrapping_add(1) == 0
    })
}

/// An int32 word shifted arithmetically right by this is -1: its top 15
/// bits are all set, and no other word has them so.
const INT32_TAG_SHIFT: u32 = NUMBER_TAG.trailing_zeros();
const _: () = assert!(NUMBER_TAG == 0xfffe_0000_0000_0000);

/// Emit the code object for `built` allocated by `allocation`.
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
    far: bool,
) -> Result<Emission, Unsupported> {
    metadata::validate_generic_sources(&built.graph)?;
    slots.validate(view.code_block.register_count)?;
    let mut ops = Assembler::new()
        .map_err(|_| Unsupported::Backend(crate::BackendFailure::AssemblerAllocation))?;
    let labels = built
        .layout
        .iter()
        .map(|&block| (block, ops.new_dynamic_label()))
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
    let shape = crate::arm64::frame::EntryShape::of(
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
        saved_pairs: crate::frame::SpillArea::saved_pairs_for(allocation.used_gp()),
        deferred_frame: super::frame::can_defer_frame(shape, &built.graph, allocation),
    };
    // A body that never runs a baseline operation on the window leaves it
    // to the exits that rebuild the interpreter frame.
    let mut codegen = Codegen {
        ops,
        relocations: crate::arm64::literal_pool_capture(capture_relocations, view),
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
        sites: metadata::SitePlan::new(slots),
        return_sites: Vec::new(),
        node_offsets: Vec::new(),
        threw,
        committed_throw,
        propagate,
        materialize,
        far,
        island_base: 0,
        exits_flushed: 0,
        float_pool: FxHashMap::default(),
        veneers: Vec::new(),
        fused: FxHashMap::default(),
        sink: None,
        #[cfg(debug_assertions)]
        deferred_audited: 0,
    };
    codegen.fused = super::emission::fused_branches(&built.graph, allocation);
    let tier_entry = codegen.ops.offset().0;
    let body = codegen.ops.new_dynamic_label();
    crate::arm64::frame::emit_tier_prologue(&mut codegen.ops, spill);
    let mut osr_dispatch_end = None;
    if let Some(osr) = built.osr_entry {
        // An OSR entry carries the frame flag; the dispatch consumes it so
        // the frame continues as an ordinary optimizing frame.
        let osr_label = codegen.labels[&osr];
        let dispatch = codegen.ops.new_dynamic_label();
        dynasm!(codegen.ops
            ; .arch aarch64
            ; ldrb w16, [x21, crate::entry::NATIVE_FRAME_FLAGS_OFFSET]
            ; tst w16, u32::from(abi::NativeFrameFlags::OSR_ENTRY)
            ; b.ne =>dispatch
            ; b =>body
            ; =>dispatch
            ; and w16, w16, !u32::from(abi::NativeFrameFlags::OSR_ENTRY)
            ; strb w16, [x21, crate::entry::NATIVE_FRAME_FLAGS_OFFSET]
            ; b =>osr_label
        );
        osr_dispatch_end = Some(codegen.ops.offset().0);
    } else {
        dynasm!(codegen.ops ; .arch aarch64 ; b =>body);
    }
    let call_entry_cold = crate::frame::CallEntryCold::new(&mut codegen.ops, shape);
    crate::arm64::frame::emit_call_entry_cold(
        &mut codegen.ops,
        &mut codegen.relocations,
        transitions,
        view,
        activation,
        shape,
        spill,
        call_entry_cold,
    );
    let (call_entry, receiver_entry) = crate::arm64::frame::emit_call_entry(
        &mut codegen.ops,
        &mut codegen.relocations,
        view,
        shape,
        spill,
        call_entry_cold,
    );
    let (call_entry, receiver_entry) = (call_entry.0, receiver_entry.0);
    dynasm!(codegen.ops ; .arch aarch64 ; =>body);
    codegen.emit_body()?;
    let body_end = codegen.ops.offset().0;
    // Near code returns by falling out of its last block, into the return
    // path and the shared exits its epilogue branches to (`tbnz` reaches
    // 32 KiB); a far body keeps them all after its islands.
    let emit_shared_exits = |codegen: &mut Codegen<'_>| {
        crate::arm64::frame::emit_exits(
            &mut codegen.ops,
            &mut codegen.relocations,
            transitions,
            view,
            shape.derived,
            activation,
            spill,
        );
    };
    if !codegen.far {
        codegen.emit_return_path();
        emit_shared_exits(&mut codegen);
    }
    codegen.flush_segment();
    codegen.emit_exit_stubs();
    if codegen.far {
        emit_shared_exits(&mut codegen);
    }
    if let Some(failure) = codegen.deferred_failure.take() {
        return Err(failure);
    }
    codegen.emit_float_pool();
    codegen.relocations.emit_literal_pool(&mut codegen.ops);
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
    let buffer = crate::entry::finalize_assembler(ops)?;
    Ok(Emission {
        buffer,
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
    // ------------------------------------------------------------------
    // Slots and moves
    // ------------------------------------------------------------------

    /// Run `access(ops, base, offset)` against `sp + offset`, materializing
    /// the address in `x17` when the offset does not encode.
    fn emit_literal_cell(
        &mut self,
        source_node: NodeId,
        byte_pc: u32,
        destination: u8,
    ) -> Result<(), Unsupported> {
        let cell = self
            .view_of(source_node)
            .literal_cells
            .get(&byte_pc)
            .ok_or(Unsupported::OperandShape("graph LoadString cell"))?
            .cell_addr;
        let function_id = self.view_of(source_node).code_block.id;
        emit_load_symbol_u64(
            &mut self.ops,
            &mut self.relocations,
            destination,
            cell as u64,
            RelocationTarget::LiteralCell {
                function_id,
                byte_pc,
            },
        );
        dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [X(destination)]);
        Ok(())
    }

    fn emit_sp_access(&mut self, offset: u32, access: impl FnOnce(&mut Assembler, u8, u32)) {
        let offset = offset + self.sp_delta;
        if offset <= 32760 && offset.is_multiple_of(8) {
            access(&mut self.ops, 31, offset);
        } else {
            emit_load_u64(&mut self.ops, 17, u64::from(offset));
            dynasm!(self.ops ; .arch aarch64 ; add x17, sp, x17);
            access(&mut self.ops, 17, 0);
        }
    }

    fn load_slot_gp(&mut self, register: u8, slot: Location) {
        let offset = self.slots.offset(slot);
        self.emit_sp_access(offset, |ops, base, off| {
            dynasm!(ops ; .arch aarch64 ; ldr X(register), [XSP(base), off]);
        });
    }

    fn store_slot_gp(&mut self, register: u8, slot: Location) {
        let offset = self.slots.offset(slot);
        self.emit_sp_access(offset, |ops, base, off| {
            dynasm!(ops ; .arch aarch64 ; str X(register), [XSP(base), off]);
        });
    }

    fn load_slot_fp(&mut self, register: u8, slot: Location) {
        let offset = self.slots.offset(slot);
        self.emit_sp_access(offset, |ops, base, off| {
            dynasm!(ops ; .arch aarch64 ; ldr D(register), [XSP(base), off]);
        });
    }

    fn store_slot_fp(&mut self, register: u8, slot: Location) {
        let offset = self.slots.offset(slot);
        self.emit_sp_access(offset, |ops, base, off| {
            dynasm!(ops ; .arch aarch64 ; str D(register), [XSP(base), off]);
        });
    }

    /// The bits a constant node materializes as, and whether it belongs in
    /// a floating-point register.
    fn constant_bits(&self, node: NodeId) -> (u64, bool) {
        match self.graph.node(node).kind {
            Kind::ConstTagged(bits) => (bits, false),
            Kind::ConstInt32(value) => (u64::from(value as u32), false),
            Kind::ConstFloat64(bits) => (bits, true),
            _ => unreachable!("not a constant"),
        }
    }

    /// The float64 literal pool, after every instruction of the function.
    fn emit_float_pool(&mut self) {
        if self.float_pool.is_empty() {
            return;
        }
        let mut pool: Vec<(u64, DynamicLabel)> = self.float_pool.drain().collect();
        pool.sort_unstable_by_key(|&(bits, _)| bits);
        dynasm!(self.ops ; .arch aarch64 ; .align 8);
        let start = self.ops.offset().0;
        for (bits, label) in pool {
            dynasm!(self.ops ; .arch aarch64 ; =>label ; .u64 bits);
        }
        self.relocations.record_data(start, self.ops.offset().0);
    }

    /// Materialize `bits` into general register `register`.
    /// `X(register)` = `bits`: one `MOVZ`/`MOVN`/`ORR` when that encodes
    /// it, else one load of its literal-pool word.
    fn load_immediate(&mut self, register: u8, bits: u64) {
        if crate::template::arm64::values::load_u64_instructions(bits) == 1
            || !self
                .relocations
                .emit_constant_load(&mut self.ops, register, bits)
        {
            emit_load_u64(&mut self.ops, register, bits);
        }
    }

    fn add_loop_index_offset(&mut self, offset: i64) {
        match offset {
            0 => {}
            1..=4095 => dynasm!(self.ops ; .arch aarch64 ; add x16, x16, offset as u32),
            -4095..=-1 => dynasm!(self.ops ; .arch aarch64 ; sub x16, x16, (-offset) as u32),
            _ => {
                self.load_immediate(17, offset as u64);
                dynasm!(self.ops ; .arch aarch64 ; add x16, x16, x17);
            }
        }
    }

    /// The int32 constant at `location`, if it is one.
    /// The value of `node`'s input `index` when it is an int32 constant.
    /// `w16` = `W(dividend)` / `divisor` truncated toward zero
    /// (`super::division`): shifts for a power-of-two magnitude, otherwise
    /// its magic number, negated for a negative divisor. Clobbers `x17`. The
    /// divisor is neither `0` nor `±1`.
    fn emit_constant_quotient(&mut self, dividend: u8, divisor: i32) {
        let (form, negate) = super::division::quotient_by(divisor);
        match form {
            super::division::Quotient::Shift(k) if k > 1 => {
                let round = 32 - k;
                dynasm!(self.ops
                    ; .arch aarch64
                    ; asr w17, W(dividend), #31
                    ; add w16, W(dividend), w17, lsr round
                    ; asr w16, w16, k
                );
            }
            super::division::Quotient::Shift(_) => {
                dynasm!(self.ops
                    ; .arch aarch64
                    ; add w16, W(dividend), W(dividend), lsr #31
                    ; asr w16, w16, #1
                );
            }
            super::division::Quotient::Magic {
                multiplier,
                add,
                shift,
            } => {
                self.load_immediate(17, u64::from(multiplier as u32));
                dynasm!(self.ops
                    ; .arch aarch64
                    ; smull x16, W(dividend), w17
                    ; asr x16, x16, #32
                );
                if add {
                    dynasm!(self.ops ; .arch aarch64 ; add w16, w16, W(dividend));
                }
                if shift != 0 {
                    dynasm!(self.ops ; .arch aarch64 ; asr w16, w16, shift);
                }
                dynasm!(self.ops ; .arch aarch64 ; add w16, w16, W(dividend), lsr #31);
            }
        }
        if negate {
            dynasm!(self.ops ; .arch aarch64 ; neg w16, w16);
        }
    }

    fn input_int32_constant(&self, node: NodeId, index: usize) -> Option<i32> {
        match self.graph.node(self.graph.node(node).inputs[index]).kind {
            Kind::ConstInt32(value) => Some(value),
            _ => None,
        }
    }

    fn int32_constant(&self, location: Location) -> Option<i32> {
        match location {
            Location::Constant(node) => match self.graph.node(node).kind {
                Kind::ConstInt32(value) => Some(value),
                _ => None,
            },
            _ => None,
        }
    }

    /// The right int32 operand at `location`: a constant stays one; a slot
    /// is read into `x17`.
    fn int32_operand(&mut self, location: Location) -> Int32Operand {
        match location {
            Location::Gp(register) => Int32Operand::Register(register),
            Location::Constant(node) => match self.graph.node(node).kind {
                Kind::ConstInt32(value) => Int32Operand::Constant(value),
                _ => {
                    self.emit_move(location, Location::Gp(17));
                    Int32Operand::Register(17)
                }
            },
            _ => {
                self.emit_move(location, Location::Gp(17));
                Int32Operand::Register(17)
            }
        }
    }

    /// The register holding `operand`, a constant materialized in `x17`.
    fn int32_register(&mut self, operand: Int32Operand) -> u8 {
        match operand {
            Int32Operand::Register(register) => register,
            Int32Operand::Constant(value) => {
                self.load_word32(17, value as u32);
                17
            }
        }
    }

    /// `cmp W(a), operand`, an immediate when it fits.
    /// Consume the shifted operand without a separate word or lifetime.
    /// The overflow edge must still see its original frame values.
    fn emit_int32_with_shift(
        &mut self,
        node: NodeId,
        op: super::ir::ShiftedIntOp,
        shift: super::ir::ShiftedIntValue,
        amount: u8,
    ) {
        use super::ir::{ShiftedIntOp as Op, ShiftedIntValue as Shift};
        let allocation = self.allocation.node(node);
        let a = Self::gp(allocation.inputs[0]);
        let b = Self::gp(allocation.inputs[1]);
        let result = Self::gp(allocation.result.expect("integer arithmetic result"));
        let overflow = op
            .checked()
            .then(|| self.eager_exit(node, DeoptReason::Overflow));
        let out = if overflow.is_some() && self.exit_reads_gp(node, result) {
            16
        } else {
            result
        };
        let amount = u32::from(amount);
        macro_rules! emit {
            ($shift:ident) => {
                match op {
                    Op::Add => dynasm!(self.ops ; .arch aarch64 ; add W(out), W(a), W(b), $shift amount),
                    Op::Sub => dynasm!(self.ops ; .arch aarch64 ; sub W(out), W(a), W(b), $shift amount),
                    Op::AddChecked => dynasm!(self.ops ; .arch aarch64 ; adds W(out), W(a), W(b), $shift amount),
                    Op::SubChecked => dynasm!(self.ops ; .arch aarch64 ; subs W(out), W(a), W(b), $shift amount),
                    Op::And => dynasm!(self.ops ; .arch aarch64 ; and W(out), W(a), W(b), $shift amount),
                    Op::Or => dynasm!(self.ops ; .arch aarch64 ; orr W(out), W(a), W(b), $shift amount),
                    Op::Xor => dynasm!(self.ops ; .arch aarch64 ; eor W(out), W(a), W(b), $shift amount),
                }
            };
        }
        match shift {
            Shift::Left => emit!(lsl),
            Shift::SignedRight => emit!(asr),
        }
        if let Some(exit) = overflow {
            dynasm!(self.ops ; .arch aarch64 ; b.vs =>exit);
            if out != result {
                dynasm!(self.ops ; .arch aarch64 ; mov W(result), W(out));
            }
        }
    }

    fn emit_int32_compare(&mut self, a: u8, operand: Int32Operand) {
        match operand {
            Int32Operand::Constant(value) if (0..=4095).contains(&value) => {
                dynasm!(self.ops ; .arch aarch64 ; cmp WSP(a), value as u32);
            }
            Int32Operand::Constant(value) if (-4095..0).contains(&value) => {
                dynasm!(self.ops ; .arch aarch64 ; cmn WSP(a), (-value) as u32);
            }
            other => {
                let b = self.int32_register(other);
                dynasm!(self.ops ; .arch aarch64 ; cmp W(a), W(b));
            }
        }
    }

    /// `W(register)` = `value`, in one instruction when the value or its
    /// complement fits sixteen bits.
    fn load_word32(&mut self, register: u8, value: u32) {
        if value <= 0xffff {
            dynasm!(self.ops ; .arch aarch64 ; movz W(register), value);
        } else if !value <= 0xffff {
            dynasm!(self.ops ; .arch aarch64 ; movn W(register), !value);
        } else {
            dynasm!(self.ops
                ; .arch aarch64
                ; movz W(register), value & 0xffff
                ; movk W(register), value >> 16, lsl #16
            );
        }
    }

    fn emit_move(&mut self, from: Location, to: Location) {
        if from == to {
            return;
        }
        match (from, to) {
            (Location::Gp(a), Location::Gp(b)) => {
                dynasm!(self.ops ; .arch aarch64 ; mov X(b), X(a))
            }
            (Location::Fp(a), Location::Fp(b)) => {
                dynasm!(self.ops ; .arch aarch64 ; fmov D(b), D(a))
            }
            (Location::Gp(a), slot @ (Location::TaggedSlot(_) | Location::UntaggedSlot(_))) => {
                self.store_slot_gp(a, slot);
            }
            (Location::Fp(a), slot @ (Location::TaggedSlot(_) | Location::UntaggedSlot(_))) => {
                self.store_slot_fp(a, slot);
            }
            (slot @ (Location::TaggedSlot(_) | Location::UntaggedSlot(_)), Location::Gp(b)) => {
                self.load_slot_gp(b, slot);
            }
            (slot @ (Location::TaggedSlot(_) | Location::UntaggedSlot(_)), Location::Fp(b)) => {
                self.load_slot_fp(b, slot);
            }
            (
                from @ (Location::TaggedSlot(_) | Location::UntaggedSlot(_)),
                to @ (Location::TaggedSlot(_) | Location::UntaggedSlot(_)),
            ) => {
                self.load_slot_gp(16, from);
                self.store_slot_gp(16, to);
            }
            (Location::Constant(node), Location::Gp(b)) => {
                let (bits, _) = self.constant_bits(node);
                self.load_immediate(b, bits);
            }
            (Location::Constant(node), Location::Fp(b)) => {
                let (bits, _) = self.constant_bits(node);
                if bits == 0 {
                    dynasm!(self.ops ; .arch aarch64 ; fmov D(b), xzr);
                } else if let Some(value) = fmov_immediate(bits) {
                    dynasm!(self.ops ; .arch aarch64 ; fmov D(b), value as f32);
                } else {
                    // One PC-relative load from the pool after the code.
                    let label = *self
                        .float_pool
                        .entry(bits)
                        .or_insert_with(|| self.ops.new_dynamic_label());
                    dynasm!(self.ops ; .arch aarch64 ; ldr D(b), =>label);
                }
            }
            (Location::Constant(node), slot) => {
                let (bits, _) = self.constant_bits(node);
                self.load_immediate(16, bits);
                self.store_slot_gp(16, slot);
            }
            (from, to) => unreachable!("move {from:?} -> {to:?}"),
        }
    }

    /// Emit the shared parallel assignment on this target's value homes.
    fn emit_parallel_moves(&mut self, moves: Vec<Move>) {
        super::moves::emit(self, moves);
    }

    /// Push `source` below the stack pointer, keeping slot offsets exact.
    fn emit_park(&mut self, source: Location) {
        match source {
            Location::Gp(register) => {
                dynasm!(self.ops ; .arch aarch64 ; str X(register), [sp, #-16]!);
            }
            Location::Fp(register) => {
                dynasm!(self.ops ; .arch aarch64 ; str D(register), [sp, #-16]!);
            }
            slot @ (Location::TaggedSlot(_) | Location::UntaggedSlot(_)) => {
                self.load_slot_gp(16, slot);
                dynasm!(self.ops ; .arch aarch64 ; str x16, [sp, #-16]!);
            }
            Location::Constant(_) => unreachable!("a constant is never a move destination"),
        }
        self.sp_delta += 16;
    }

    /// Pop the parked value into `to`.
    fn emit_unpark(&mut self, to: Location) {
        self.sp_delta -= 16;
        match to {
            Location::Gp(register) => {
                dynasm!(self.ops ; .arch aarch64 ; ldr X(register), [sp], #16);
            }
            Location::Fp(register) => {
                dynasm!(self.ops ; .arch aarch64 ; ldr D(register), [sp], #16);
            }
            slot @ (Location::TaggedSlot(_) | Location::UntaggedSlot(_)) => {
                dynasm!(self.ops ; .arch aarch64 ; ldr x16, [sp], #16);
                self.store_slot_gp(16, slot);
            }
            Location::Constant(_) => unreachable!("a constant is never a move destination"),
        }
    }

    fn gp(location: Location) -> u8 {
        match location {
            Location::Gp(register) => register,
            other => unreachable!("expected a general register, got {other:?}"),
        }
    }

    fn fp(location: Location) -> u8 {
        match location {
            Location::Fp(register) => register,
            other => unreachable!("expected a floating-point register, got {other:?}"),
        }
    }

    // ------------------------------------------------------------------
    // Deopt exits
    // ------------------------------------------------------------------

    /// A label that leaves through `node`'s eager deopt.
    /// Whether `node`'s eager exits read general register `register`: a
    /// frame-state location or the source of a cold home materialization.
    /// The allocator gives a result the register of a dying input only when
    /// no exit reads that input, so such a result can be written before the
    /// node's checks.
    fn exit_reads_gp(&self, node: NodeId, register: u8) -> bool {
        let allocation = self.allocation.node(node);
        allocation.eager.contains(&Location::Gp(register))
            || allocation
                .eager_spills
                .iter()
                .any(|movement| movement.from == Location::Gp(register))
    }

    fn eager_exit(&mut self, node: NodeId, reason: DeoptReason) -> DynamicLabel {
        let (reason, action) = exit_reason(reason);
        self.typed_exit(node, reason, action)
    }

    /// A label that leaves through `node`'s eager deopt with this reason and
    /// action.
    fn typed_exit(&mut self, node: NodeId, reason: ExitReason, action: ExitAction) -> DynamicLabel {
        if let Some(site) = self
            .exits
            .iter()
            .find(|site| site.node == node && !site.lazy && site.reason == reason)
        {
            return site.label;
        }
        let label = self.ops.new_dynamic_label();
        self.exits.push(ExitSite {
            label,
            node,
            lazy: false,
            reason,
            action,
        });
        label
    }

    // ------------------------------------------------------------------
    // Body
    // ------------------------------------------------------------------

    /// The label a conditional branch to `target` names: `target` itself,
    /// or in a far body the veneer of the current segment that jumps there.
    fn cond_target(&mut self, target: DynamicLabel) -> DynamicLabel {
        if !self.far {
            return target;
        }
        if let Some(&(_, veneer)) = self.veneers.iter().find(|(known, _)| *known == target) {
            return veneer;
        }
        let veneer = self.ops.new_dynamic_label();
        self.veneers.push((target, veneer));
        veneer
    }

    /// Close the current segment with an island once it is long enough.
    ///
    /// An island is a jump over veneers, exit stubs and deferred slow paths:
    /// it reads and writes no register or flag, so any instruction boundary
    /// outside a parked-stack window may hold one. Block starts and edge moves
    /// check too, so a run of phi-only blocks cannot outgrow conditional reach.
    fn maybe_island(&mut self) {
        if !self.far
            || self.sp_delta != 0
            || self.ops.offset().0 - self.island_base < ISLAND_INTERVAL
        {
            return;
        }
        let skip = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch aarch64 ; b =>skip);
        self.flush_segment();
        dynasm!(self.ops ; .arch aarch64 ; =>skip);
        self.island_base = self.ops.offset().0;
    }

    /// The slow paths, exit stubs and veneers the segment so far named.
    ///
    /// Veneers come first: they are the only targets of the segment's
    /// conditional branches, so they must sit nearest to them however much
    /// slow-path and exit code follows. Deferred code's own veneers follow it.
    fn flush_segment(&mut self) {
        self.flush_veneers();
        self.flush_integer_projections();
        while let Some(deferred) = self.deferred.pop() {
            deferred(self);
        }
        #[cfg(debug_assertions)]
        {
            self.deferred_audited = 0;
        }
        self.flush_veneers();
        let deopt = self.deopt;
        for index in self.exits_flushed..self.exits.len() {
            let site = self.exits[index].clone();
            dynasm!(self.ops ; .arch aarch64 ; =>site.label);
            let allocation = self.allocation.node(site.node);
            let spills = if site.lazy {
                &allocation.lazy_spills
            } else {
                &allocation.eager_spills
            };
            self.emit_parallel_moves(spills.clone());
            dynasm!(self.ops ; .arch aarch64 ; movz w17, index as u32 ; b =>deopt);
        }
        self.exits_flushed = self.exits.len();
        self.flush_veneers();
    }

    fn flush_veneers(&mut self) {
        for (target, veneer) in std::mem::take(&mut self.veneers) {
            dynasm!(self.ops ; .arch aarch64 ; =>veneer ; b =>target);
        }
    }

    fn emit_body(&mut self) -> Result<(), Unsupported> {
        // A block that only jumps on emits nothing: its label names the
        // block it forwards to.
        let entry = self.layout.first().copied();
        let mut forwarders: FxHashMap<BlockId, Vec<BlockId>> = FxHashMap::default();
        let mut order = Vec::with_capacity(self.layout.len());
        for &block in self.layout {
            let target = self.forwarded(block);
            if !self.far
                && target != block
                && Some(block) != entry
                && !self.graph.block(block).is_loop
            {
                forwarders.entry(target).or_default().push(block);
            } else {
                order.push(block);
            }
        }
        for (position, &block) in order.iter().enumerate() {
            let next = order.get(position + 1).copied();
            self.maybe_island();
            let label = self.labels[&block];
            dynasm!(self.ops ; .arch aarch64 ; =>label);
            for forwarder in forwarders.remove(&block).unwrap_or_default() {
                let label = self.labels[&forwarder];
                dynasm!(self.ops ; .arch aarch64 ; =>label);
            }
            let data = self.graph.block(block);
            for &phi in &data.phis {
                let allocation = self.allocation.node(phi);
                if allocation.skipped {
                    continue;
                }
                if let (Some(result), Some(&slot)) =
                    (allocation.result, self.allocation.spill.get(&phi))
                    && result != slot
                    && self.allocation.definition_spills.contains(&phi)
                {
                    self.emit_move(result, slot);
                }
            }
            let mut fused_control = None;
            for &node in &data.body {
                let allocation = self.allocation.node(node);
                if allocation.skipped {
                    continue;
                }
                self.maybe_island();
                self.node_offsets.push((self.ops.offset().0, node));
                for m in allocation.moves.clone() {
                    self.emit_move(m.from, m.to);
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
                if let (Some(result), Some(&slot)) =
                    (allocation.result, self.allocation.spill.get(&node))
                    && result != slot
                    && self.allocation.definition_spills.contains(&node)
                {
                    self.emit_move(result, slot);
                }
            }
            let control = data.control.expect("a terminated block");
            self.node_offsets.push((self.ops.offset().0, control));
            if fused_control == Some(control) {
                // The producer already selected the branch's successor.
                continue;
            }
            for m in self.allocation.node(control).moves.clone() {
                self.emit_move(m.from, m.to);
            }
            self.audited(control, |codegen| {
                codegen.emit_control(block, control, next)
            })?;
        }
        debug_assert!(forwarders.is_empty(), "every forwarding target is emitted");
        Ok(())
    }

    /// Run `emit` for `node`. Debug builds check that every runtime stub it
    /// calls, and every stub of the deferred code it queues, is one of the
    /// node's [`Kind::slow_path_stubs`].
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
            // A flush during `emit` ran everything queued before it.
            for index in queued.min(self.deferred_audited)..self.deferred.len() {
                let deferred: Deferred<'a> =
                    std::mem::replace(&mut self.deferred[index], Box::new(|_: &mut Self| {}));
                self.deferred[index] =
                    Box::new(move |codegen: &mut Codegen<'a>| codegen.audited(node, deferred));
            }
            self.deferred_audited = self.deferred.len();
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

    fn emit_node(&mut self, node: NodeId) -> Result<(), Unsupported> {
        let data = self.graph.node(node);
        let allocation = self.allocation.node(node);
        let input = |index: usize| allocation.inputs[index];
        let result = allocation.result;
        match &data.kind {
            Kind::InitialRegister(register) | Kind::LoadWindow(register) => {
                let destination = Self::gp(result.expect("a result"));
                let offset = u32::from(*register) * 8;
                dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [x19, offset]);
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
            Kind::LoadCellValue(cell) => {
                let destination = Self::gp(result.expect("a result"));
                let source = self.view_of(node);
                let target = if source.unique_closure_context == Some(*cell) {
                    RelocationTarget::ClosureContextCell {
                        function_id: source.code_block.id,
                    }
                } else {
                    RelocationTarget::CalleeIdentityCell {
                        function_id: source.code_block.id,
                        call_pc: self.graph.node(node).pc,
                    }
                };
                emit_load_symbol_u64(
                    &mut self.ops,
                    &mut self.relocations,
                    destination,
                    *cell,
                    target,
                );
                dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [X(destination)]);
            }
            Kind::NoteContextWrite(slot) => {
                let context = Self::gp(input(0));
                self.emit_note_context_write(node, context, *slot);
            }
            Kind::CheckNotNullish { mask } => {
                self.emit_not_nullish(node, *mask);
            }
            Kind::LoadThis => {
                let destination = Self::gp(result.expect("a result"));
                dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [x21, NATIVE_FRAME_THIS_OFFSET]);
            }
            Kind::LoadNewTarget => {
                let destination = Self::gp(result.expect("new.target result"));
                dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [x21, crate::entry::NATIVE_FRAME_NEW_TARGET_OFFSET]);
            }
            Kind::LoadClosure => {
                let destination = Self::gp(result.expect("a result"));
                dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [x21, NATIVE_FRAME_SELF_OFFSET]);
            }
            Kind::LoadGlobalBinding(byte_pc) => {
                let destination = Self::gp(result.expect("binding read result"));
                let temps = [allocation.gp_temps[0], allocation.gp_temps[1]];
                self.emit_global_binding(node, *byte_pc, destination, temps)?;
            }
            Kind::LoadGlobalThis => {
                let destination = Self::gp(result.expect("global object result"));
                self.emit_global_this(node, destination);
            }
            Kind::LoadLiteral { byte_pc, .. } => {
                self.emit_literal_cell(node, *byte_pc, Self::gp(result.expect("literal result")))?;
            }
            Kind::TypeOfCode | Kind::TestTypeOf { .. } => {
                let test = if let Kind::TestTypeOf { test } = data.kind {
                    Some(test)
                } else {
                    None
                };
                let value = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                self.emit_typeof(node, value, destination, allocation.gp_temps[0], test)?;
            }
            Kind::TypeOfName => {
                let index = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let table = self.view_of(node).typeof_string_table;
                let miss = self.eager_exit(node, DeoptReason::WrongValue);
                let miss = self.cond_target(miss);
                emit_load_symbol_u64(
                    &mut self.ops,
                    &mut self.relocations,
                    16,
                    table as u64,
                    RelocationTarget::TypeofStringTable,
                );
                dynasm!(self.ops ; .arch aarch64 ; ldr x16, [x16, W(index), uxtw #3]
                    ; cmp x16, tag::VALUE_UNDEFINED as u32 ; b.eq =>miss
                    ; mov X(destination), x16);
            }
            Kind::ToBoolean | Kind::LogicalNot => {
                let value = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let negate = data.kind == Kind::LogicalNot;
                if self.graph.node(data.inputs[0]).kind.produces_boolean() {
                    if negate {
                        dynasm!(self.ops ; .arch aarch64 ; eor XSP(destination), X(value), 1);
                    } else if destination != value {
                        dynasm!(self.ops ; .arch aarch64 ; mov X(destination), X(value));
                    }
                } else {
                    self.emit_to_boolean(value, destination, negate);
                }
            }
            Kind::Int32WithShift { op, shift, amount } => {
                self.emit_int32_with_shift(node, *op, *shift, *amount);
            }
            Kind::Int32AddWrapping | Kind::Int32SubWrapping => {
                let a = Self::gp(input(0));
                let operand = self.int32_operand(input(1));
                let destination = Self::gp(result.expect("a result"));
                let add = data.kind == Kind::Int32AddWrapping;
                match operand {
                    Int32Operand::Constant(value) if (-4095..=4095).contains(&value) => {
                        let (add, magnitude) = if value < 0 {
                            (!add, (-value) as u32)
                        } else {
                            (add, value as u32)
                        };
                        if add {
                            dynasm!(self.ops ; .arch aarch64 ; add WSP(destination), WSP(a), magnitude);
                        } else {
                            dynasm!(self.ops ; .arch aarch64 ; sub WSP(destination), WSP(a), magnitude);
                        }
                    }
                    other => {
                        let b = self.int32_register(other);
                        if add {
                            dynasm!(self.ops ; .arch aarch64 ; add W(destination), W(a), W(b));
                        } else {
                            dynasm!(self.ops ; .arch aarch64 ; sub W(destination), W(a), W(b));
                        }
                    }
                }
            }
            Kind::Int32Add | Kind::Int32Sub => {
                let a = Self::gp(input(0));
                let operand = self.int32_operand(input(1));
                let destination = Self::gp(result.expect("a result"));
                let exit = self.eager_exit(node, DeoptReason::Overflow);
                // The result goes straight to its register unless the exit
                // still reads that register.
                let direct = !self.exit_reads_gp(node, destination);
                let target = if direct { destination } else { 16 };
                let add = data.kind == Kind::Int32Add;
                match operand {
                    Int32Operand::Constant(value) if (-4095..=4095).contains(&value) => {
                        // Adding a negative constant subtracts its magnitude.
                        let (add, magnitude) = if value < 0 {
                            (!add, (-value) as u32)
                        } else {
                            (add, value as u32)
                        };
                        if add {
                            dynasm!(self.ops ; .arch aarch64 ; adds W(target), WSP(a), magnitude);
                        } else {
                            dynasm!(self.ops ; .arch aarch64 ; subs W(target), WSP(a), magnitude);
                        }
                    }
                    other => {
                        let b = self.int32_register(other);
                        if add {
                            dynasm!(self.ops ; .arch aarch64 ; adds W(target), W(a), W(b));
                        } else {
                            dynasm!(self.ops ; .arch aarch64 ; subs W(target), W(a), W(b));
                        }
                    }
                }
                dynasm!(self.ops ; .arch aarch64 ; b.vs =>exit);
                if !direct {
                    dynasm!(self.ops ; .arch aarch64 ; mov W(destination), w16);
                }
            }
            // A positive constant factor never makes `-0`: a zero product
            // has a zero, not a negative, other factor.
            Kind::Int32Mul
                if self.input_int32_constant(node, 0).is_some_and(|c| c > 0)
                    || self.input_int32_constant(node, 1).is_some_and(|c| c > 0) =>
            {
                let (a, b) = (Self::gp(input(0)), Self::gp(input(1)));
                let destination = Self::gp(result.expect("a result"));
                let overflow = self.eager_exit(node, DeoptReason::Overflow);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; smull x16, W(a), W(b)
                    ; cmp x16, w16, sxtw
                    ; b.ne =>overflow
                    ; mov W(destination), w16
                );
            }
            Kind::Int32Mul => {
                let (a, b) = (Self::gp(input(0)), Self::gp(input(1)));
                let destination = Self::gp(result.expect("a result"));
                let overflow = self.eager_exit(node, DeoptReason::Overflow);
                let minus_zero = self.eager_exit(node, DeoptReason::MinusZero);
                let done = self.ops.new_dynamic_label();
                dynasm!(self.ops
                    ; .arch aarch64
                    ; smull x16, W(a), W(b)
                    ; cmp x16, w16, sxtw
                    ; b.ne =>overflow
                    ; cbnz w16, =>done
                    ; orr w17, W(a), W(b)
                    ; cmp w17, #0
                    ; b.lt =>minus_zero
                    ; =>done
                    ; mov W(destination), w16
                );
            }
            Kind::Int32MulWrapping => {
                let (a, b) = (Self::gp(input(0)), Self::gp(input(1)));
                let destination = Self::gp(result.expect("a result"));
                dynasm!(self.ops ; .arch aarch64 ; mul W(destination), W(a), W(b));
            }
            Kind::Int32MulIdentifyZeros => {
                let (a, b) = (Self::gp(input(0)), Self::gp(input(1)));
                let destination = Self::gp(result.expect("a result"));
                let overflow = self.eager_exit(node, DeoptReason::Overflow);
                let target = if self.exit_reads_gp(node, destination) {
                    16
                } else {
                    destination
                };
                dynasm!(self.ops
                    ; .arch aarch64
                    ; smull X(target), W(a), W(b)
                    ; cmp XSP(target), W(target), sxtw
                    ; b.ne =>overflow
                );
                if target != destination {
                    dynasm!(self.ops ; .arch aarch64 ; mov W(destination), w16);
                }
            }
            Kind::Int32Div
                if self
                    .input_int32_constant(node, 1)
                    .is_some_and(|divisor| !matches!(divisor, -1..=1)) =>
            {
                // A constant divisor other than 0 and ±1: the quotient by
                // shifts or a multiply-high, exact only when the remainder
                // is zero; it never overflows.
                let (a, b) = (Self::gp(input(0)), Self::gp(input(1)));
                let destination = Self::gp(result.expect("a result"));
                let divisor = self
                    .input_int32_constant(node, 1)
                    .expect("a constant divisor");
                let exit = self.eager_exit(node, DeoptReason::LostPrecision);
                if divisor < 0 {
                    // 0 / negative is -0.
                    let minus_zero = self.eager_exit(node, DeoptReason::MinusZero);
                    dynasm!(self.ops ; .arch aarch64 ; cbz W(a), =>minus_zero);
                }
                self.emit_constant_quotient(a, divisor);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; msub w17, w16, W(b), W(a)
                    ; cbnz w17, =>exit
                    ; mov W(destination), w16
                );
            }
            Kind::Int32Div => {
                let (a, b) = (Self::gp(input(0)), Self::gp(input(1)));
                let destination = Self::gp(result.expect("a result"));
                let exit = self.eager_exit(node, DeoptReason::LostPrecision);
                let minus_zero = self.eager_exit(node, DeoptReason::MinusZero);
                let overflow = self.eager_exit(node, DeoptReason::Overflow);
                let nonzero = self.ops.new_dynamic_label();
                let no_overflow = self.ops.new_dynamic_label();
                dynasm!(self.ops
                    ; .arch aarch64
                    ; cmp WSP(b), #0
                    ; b.eq =>exit
                    // 0 / negative is -0.
                    ; cbnz W(a), =>nonzero
                    ; cmp WSP(b), #0
                    ; b.lt =>minus_zero
                    ; =>nonzero
                    // i32::MIN / -1 overflows.
                    ; cmn WSP(b), #1
                    ; b.ne =>no_overflow
                    ; movz w16, #0x8000, lsl #16
                    ; cmp W(a), w16
                    ; b.eq =>overflow
                    ; =>no_overflow
                    ; sdiv w16, W(a), W(b)
                    ; msub w17, w16, W(b), W(a)
                    ; cmp w17, #0
                    ; b.ne =>exit
                    ; mov W(destination), w16
                );
            }
            Kind::Int32Mod
                if self
                    .input_int32_constant(node, 1)
                    .is_some_and(|divisor| divisor != 0) =>
            {
                // A nonzero constant divisor: no divide. `n % ±2^k` keeps the
                // low bits of `|n|` with the sign of `n`; any other divisor
                // subtracts the multiple of the quotient by its magnitude.
                let a = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let divisor = self
                    .input_int32_constant(node, 1)
                    .expect("a constant divisor");
                let minus_zero = self.eager_exit(node, DeoptReason::MinusZero);
                let done = self.ops.new_dynamic_label();
                let magnitude = divisor.unsigned_abs();
                if magnitude == 1 {
                    dynasm!(self.ops ; .arch aarch64 ; mov w16, wzr);
                } else if magnitude.is_power_of_two() {
                    let mask = magnitude - 1;
                    dynasm!(self.ops
                        ; .arch aarch64
                        ; and w16, W(a), mask
                        ; neg w17, W(a)
                        ; and w17, w17, mask
                        ; neg w17, w17
                        ; cmp WSP(a), #0
                        ; csel w16, w16, w17, ge
                    );
                } else {
                    self.emit_constant_quotient(a, magnitude as i32);
                    self.load_immediate(17, u64::from(magnitude));
                    dynasm!(self.ops ; .arch aarch64 ; msub w16, w16, w17, W(a));
                }
                dynasm!(self.ops
                    ; .arch aarch64
                    ; cbnz w16, =>done
                    // A zero remainder of a negative dividend is -0.
                    ; cmp WSP(a), #0
                    ; b.lt =>minus_zero
                    ; =>done
                    ; mov W(destination), w16
                );
            }
            Kind::Int32Mod => {
                let (a, b) = (Self::gp(input(0)), Self::gp(input(1)));
                let destination = Self::gp(result.expect("a result"));
                let minus_zero = self.eager_exit(node, DeoptReason::MinusZero);
                let done = self.ops.new_dynamic_label();
                // A nonzero constant divisor needs no zero test.
                if self.input_int32_constant(node, 1).is_none_or(|c| c == 0) {
                    let exit = self.eager_exit(node, DeoptReason::LostPrecision);
                    dynasm!(self.ops ; .arch aarch64 ; cmp WSP(b), #0 ; b.eq =>exit);
                }
                dynasm!(self.ops
                    ; .arch aarch64
                    ; sdiv w16, W(a), W(b)
                    ; msub w16, w16, W(b), W(a)
                    ; cbnz w16, =>done
                    // A zero remainder of a negative dividend is -0.
                    ; cmp WSP(a), #0
                    ; b.lt =>minus_zero
                    ; =>done
                    ; mov W(destination), w16
                );
            }
            Kind::Int32Negate => {
                let a = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let minus_zero = self.eager_exit(node, DeoptReason::MinusZero);
                let overflow = self.eager_exit(node, DeoptReason::Overflow);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; cmp WSP(a), #0
                    ; b.eq =>minus_zero
                    ; negs w16, W(a)
                    ; b.vs =>overflow
                    ; mov W(destination), w16
                );
            }
            Kind::Int32ShiftLeft | Kind::Int32ShiftRight
                if self.int32_constant(input(1)).is_some() =>
            {
                // A constant count is taken modulo 32, as the operator does.
                let a = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let count = self.int32_constant(input(1)).expect("a constant count");
                let count = (count & 31) as u32;
                if data.kind == Kind::Int32ShiftLeft {
                    dynasm!(self.ops ; .arch aarch64 ; lsl W(destination), W(a), count);
                } else {
                    dynasm!(self.ops ; .arch aarch64 ; asr W(destination), W(a), count);
                }
            }
            Kind::TaggedInt32Bit { bit, set } => {
                let src = Self::gp(input(0));
                let dst = Self::gp(result.expect("a tagged result"));
                let mask = 1u64 << bit;
                if *set {
                    dynasm!(self.ops ; .arch aarch64 ; orr XSP(dst), X(src), mask);
                } else {
                    dynasm!(self.ops ; .arch aarch64 ; and XSP(dst), X(src), !mask);
                }
            }
            Kind::Int32BitAnd | Kind::Int32BitOr | Kind::Int32BitXor
                if self
                    .int32_constant(input(1))
                    .is_some_and(|value| logical_immediate32(value as u32)) =>
            {
                let a = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let value = self.int32_constant(input(1)).expect("a constant operand") as u32;
                match data.kind {
                    Kind::Int32BitAnd => {
                        dynasm!(self.ops ; .arch aarch64 ; and WSP(destination), W(a), value)
                    }
                    Kind::Int32BitOr => {
                        dynasm!(self.ops ; .arch aarch64 ; orr WSP(destination), W(a), value)
                    }
                    _ => dynasm!(self.ops ; .arch aarch64 ; eor WSP(destination), W(a), value),
                }
            }
            Kind::Int32BitAnd
            | Kind::Int32BitOr
            | Kind::Int32BitXor
            | Kind::Int32ShiftLeft
            | Kind::Int32ShiftRight => {
                let a = Self::gp(input(0));
                let operand = self.int32_operand(input(1));
                let b = self.int32_register(operand);
                let destination = Self::gp(result.expect("a result"));
                match data.kind {
                    Kind::Int32BitAnd => {
                        dynasm!(self.ops ; .arch aarch64 ; and W(destination), W(a), W(b))
                    }
                    Kind::Int32BitOr => {
                        dynasm!(self.ops ; .arch aarch64 ; orr W(destination), W(a), W(b))
                    }
                    Kind::Int32BitXor => {
                        dynasm!(self.ops ; .arch aarch64 ; eor W(destination), W(a), W(b))
                    }
                    Kind::Int32ShiftLeft => {
                        dynasm!(self.ops ; .arch aarch64 ; lsl W(destination), W(a), W(b))
                    }
                    _ => dynasm!(self.ops ; .arch aarch64 ; asr W(destination), W(a), W(b)),
                }
            }
            Kind::Int32ShiftRightLogical => {
                let a = Self::gp(input(0));
                let operand = self.int32_operand(input(1));
                let destination = Self::gp(result.expect("a result"));
                match operand {
                    // A count past zero clears the sign bit: no check.
                    Int32Operand::Constant(count) if count & 31 != 0 => {
                        let count = (count & 31) as u32;
                        dynasm!(self.ops ; .arch aarch64 ; lsr W(destination), W(a), count);
                    }
                    // `x >>> 0` is `x` unless its sign bit makes it a uint32
                    // past the int32 range.
                    Int32Operand::Constant(_) => {
                        let exit = self.eager_exit(node, DeoptReason::LostPrecision);
                        // `b.cond` reaches a far exit; `tbnz` cannot.
                        dynasm!(self.ops ; .arch aarch64 ; tst W(a), 0x8000_0000 ; b.ne =>exit);
                        if destination != a {
                            dynasm!(self.ops ; .arch aarch64 ; mov W(destination), W(a));
                        }
                    }
                    other => {
                        let b = self.int32_register(other);
                        let exit = self.eager_exit(node, DeoptReason::LostPrecision);
                        dynasm!(self.ops
                            ; .arch aarch64
                            ; lsr w16, W(a), W(b)
                            ; cmp w16, #0
                            ; b.lt =>exit
                            ; mov W(destination), w16
                        );
                    }
                }
            }
            Kind::Uint32ShiftRightToFloat64 => {
                let (a, b) = (Self::gp(input(0)), Self::gp(input(1)));
                let destination = Self::fp(result.expect("a result"));
                dynasm!(self.ops
                    ; .arch aarch64
                    ; lsr w16, W(a), W(b)
                    ; ucvtf D(destination), w16
                );
            }
            Kind::Int32BitNot => {
                let a = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                dynasm!(self.ops ; .arch aarch64 ; mvn W(destination), W(a));
            }
            Kind::Int32Compare(condition) => {
                let a = Self::gp(input(0));
                let operand = self.int32_operand(input(1));
                let destination = Self::gp(result.expect("a result"));
                let condition = *condition;
                self.emit_int32_compare(a, operand);
                self.emit_cset_bool(destination, condition, false);
            }
            Kind::Select(kind) => {
                let kind = *kind;
                let operands = kind.operands();
                let condition = self.emit_select_test(kind, &allocation.inputs[..operands])?;
                let (picked, other) = (input(operands), input(operands + 1));
                let float = data.repr == Repr::Float64;
                self.emit_select(condition, float, result.expect("a result"), picked, other);
            }
            Kind::Float64Add | Kind::Float64Sub | Kind::Float64Mul | Kind::Float64Div => {
                let (a, b) = (Self::fp(input(0)), Self::fp(input(1)));
                let destination = Self::fp(result.expect("a result"));
                match data.kind {
                    Kind::Float64Add => {
                        dynasm!(self.ops ; .arch aarch64 ; fadd D(destination), D(a), D(b))
                    }
                    Kind::Float64Sub => {
                        dynasm!(self.ops ; .arch aarch64 ; fsub D(destination), D(a), D(b))
                    }
                    Kind::Float64Mul => {
                        dynasm!(self.ops ; .arch aarch64 ; fmul D(destination), D(a), D(b))
                    }
                    _ => dynasm!(self.ops ; .arch aarch64 ; fdiv D(destination), D(a), D(b)),
                }
            }
            Kind::Float64Mod => {
                let (a, b) = (Self::fp(input(0)), Self::fp(input(1)));
                let destination = Self::fp(result.expect("a result"));
                // `fmod` through the VM's typed leaf, every live register
                // saved around it: the leaf follows the platform ABI.
                let live = self.allocation.live_registers(node);
                let saved = self.emit_save_registers(live);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; fmov d31, D(b)
                    ; fmov d0, D(a)
                    ; fmov d1, d31
                );
                emit_load_symbol_u64(
                    &mut self.ops,
                    &mut self.relocations,
                    16,
                    otter_vm::runtime_stubs::NUMBER_REM_F64_LEAF.entry_addr() as u64,
                    RelocationTarget::runtime_stub(abi::STUB_NUMBER_REM_F64_LEAF),
                );
                dynasm!(self.ops ; .arch aarch64 ; blr x16 ; fmov d31, d0);
                self.emit_restore_registers(live, saved);
                dynasm!(self.ops ; .arch aarch64 ; fmov D(destination), d31);
            }
            Kind::Float64Negate => {
                let a = Self::fp(input(0));
                let destination = Self::fp(result.expect("a result"));
                dynasm!(self.ops ; .arch aarch64 ; fneg D(destination), D(a));
            }
            Kind::Float64Math(op) => {
                let op = *op;
                let a = Self::fp(input(0));
                let destination = Self::fp(result.expect("a result"));
                // The instructions round and select exactly as the `Math`
                // methods do: NaN in gives NaN out, `-0` keeps its sign, and
                // `fmin`/`fmax` order `-0` below `+0`.
                match op {
                    MathOp::Abs => dynasm!(self.ops ; .arch aarch64 ; fabs D(destination), D(a)),
                    MathOp::Sqrt => dynasm!(self.ops ; .arch aarch64 ; fsqrt D(destination), D(a)),
                    MathOp::Floor => {
                        dynasm!(self.ops ; .arch aarch64 ; frintm D(destination), D(a))
                    }
                    MathOp::Ceil => dynasm!(self.ops ; .arch aarch64 ; frintp D(destination), D(a)),
                    MathOp::Trunc => {
                        dynasm!(self.ops ; .arch aarch64 ; frintz D(destination), D(a))
                    }
                    MathOp::Min => {
                        let b = Self::fp(input(1));
                        dynasm!(self.ops ; .arch aarch64 ; fmin D(destination), D(a), D(b));
                    }
                    MathOp::Max => {
                        let b = Self::fp(input(1));
                        dynasm!(self.ops ; .arch aarch64 ; fmax D(destination), D(a), D(b));
                    }
                    _ => {
                        // The shared typed leaf, every live register saved
                        // around it: it follows the platform ABI.
                        let live = self.allocation.live_registers(node);
                        let saved = self.emit_save_registers(live);
                        if op.arity() == 2 {
                            let b = Self::fp(input(1));
                            dynasm!(self.ops
                                ; .arch aarch64
                                ; fmov d31, D(b)
                                ; fmov d0, D(a)
                                ; fmov d1, d31
                            );
                        } else {
                            dynasm!(self.ops ; .arch aarch64 ; fmov d0, D(a));
                        }
                        let method = op.method().as_u32();
                        dynasm!(self.ops ; .arch aarch64 ; movz w0, method);
                        emit_load_symbol_u64(
                            &mut self.ops,
                            &mut self.relocations,
                            16,
                            otter_vm::runtime_stubs::MATH_F64_LEAF.entry_addr() as u64,
                            RelocationTarget::runtime_stub(abi::STUB_MATH_F64_LEAF),
                        );
                        dynasm!(self.ops ; .arch aarch64 ; blr x16 ; fmov d31, d0);
                        self.emit_restore_registers(live, saved);
                        dynasm!(self.ops ; .arch aarch64 ; fmov D(destination), d31);
                    }
                }
            }
            Kind::Float64Compare(condition) => {
                let (a, b) = (Self::fp(input(0)), Self::fp(input(1)));
                let destination = Self::gp(result.expect("a result"));
                dynasm!(self.ops ; .arch aarch64 ; fcmp D(a), D(b));
                self.emit_cset_bool(destination, *condition, true);
            }
            Kind::CheckedNumberToInt32 | Kind::CheckedTaggedToIndex => {
                let a = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let double = allocation.fp_temps[0];
                let index = data.kind == Kind::CheckedTaggedToIndex;
                self.emit_integer_projection(node, a, destination, double, index);
            }
            Kind::CheckedTaggedToFloat64 => {
                let a = Self::gp(input(0));
                let destination = Self::fp(result.expect("a result"));
                let exit = self.eager_exit(node, DeoptReason::WrongType);
                self.emit_tagged_to_float(a, destination, exit);
            }
            Kind::Int32ToTagged => {
                let a = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                // These producers write a W register on every path. Other
                // Int32 producers can retain arbitrary upper bits.
                let payload = if matches!(
                    self.graph.node(data.inputs[0]).kind,
                    Kind::Int32Add
                        | Kind::Int32Sub
                        | Kind::Int32AddWrapping
                        | Kind::Int32SubWrapping
                        | Kind::Int32WithShift { .. }
                        | Kind::StringCharCodeAt { .. }
                ) {
                    a
                } else {
                    dynasm!(self.ops ; .arch aarch64 ; mov W(destination), W(a));
                    destination
                };
                dynasm!(self.ops ; .arch aarch64 ; orr XSP(destination), X(payload), NUMBER_TAG);
            }
            Kind::Float64ToTagged => {
                let a = Self::fp(input(0));
                let destination = Self::gp(result.expect("a result"));
                self.emit_box_float64(a, destination);
            }
            Kind::Int32ToFloat64 => {
                let a = Self::gp(input(0));
                let destination = Self::fp(result.expect("a result"));
                dynasm!(self.ops ; .arch aarch64 ; scvtf D(destination), W(a));
            }
            Kind::TruncateFloat64ToInt32 => {
                let a = Self::fp(input(0));
                let destination = Self::gp(result.expect("a result"));
                if crate::arm64::has_javascript_conversion() {
                    crate::arm64::emit_fjcvtzs(&mut self.ops, a, destination);
                } else {
                    let live = self.allocation.live_registers(node);
                    let saved = self.emit_save_registers(live);
                    dynasm!(self.ops ; .arch aarch64 ; fmov d0,D(a));
                    emit_load_symbol_u64(
                        &mut self.ops,
                        &mut self.relocations,
                        16,
                        otter_vm::runtime_stubs::NUMBER_TO_INT32_F64_LEAF.entry_addr() as u64,
                        RelocationTarget::runtime_stub(abi::STUB_NUMBER_TO_INT32_F64_LEAF),
                    );
                    dynasm!(self.ops ; .arch aarch64 ; blr x16 ; mov w16,w0);
                    self.emit_restore_registers(live, saved);
                    dynasm!(self.ops ; .arch aarch64 ; mov W(destination),w16);
                }
            }
            Kind::CheckedFloat64ToInt32 => {
                let a = Self::fp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let exit = self.eager_exit(node, DeoptReason::LostPrecision);
                let minus_zero = self.eager_exit(node, DeoptReason::MinusZero);
                if crate::arm64::has_javascript_conversion() {
                    // FJCVTZS sets Z exactly for an int32 that is not -0:
                    // one test on the hot path, the exit's reason out of line.
                    let inexact = self.ops.new_dynamic_label();
                    // The inexact path recomputes from the input alone.
                    let direct = !self.exit_reads_gp(node, destination);
                    crate::arm64::emit_fjcvtzs(
                        &mut self.ops,
                        a,
                        if direct { destination } else { 16 },
                    );
                    dynasm!(self.ops ; .arch aarch64 ; b.ne =>inexact);
                    if !direct {
                        dynasm!(self.ops ; .arch aarch64 ; mov W(destination), w16);
                    }
                    self.deferred
                        .push(Box::new(move |codegen: &mut Codegen<'a>| {
                            dynasm!(codegen.ops
                                ; .arch aarch64
                                ; =>inexact
                                ; fcvtzs w16, D(a)
                                ; scvtf d31, w16
                                ; fcmp D(a), d31
                                ; b.ne =>exit
                                ; b =>minus_zero
                            );
                        }));
                } else {
                    let done = self.ops.new_dynamic_label();
                    dynasm!(self.ops
                        ; .arch aarch64
                        ; fcvtzs w16, D(a)
                        ; scvtf d31, w16
                        ; fcmp D(a), d31
                        ; b.ne =>exit
                        ; cbnz w16, =>done
                        ; fmov x17, D(a)
                        ; cmp x17, #0
                        ; b.lt =>minus_zero
                        ; =>done
                        ; mov W(destination), w16
                    );
                }
            }
            Kind::CheckedFloat64ToIndex => {
                let a = Self::fp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let exit = self.eager_exit(node, DeoptReason::InvalidIndex);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; fcvtzs w16, D(a)
                    ; scvtf d31, w16
                    ; fcmp D(a), d31
                    ; b.ne =>exit
                    ; mov W(destination), w16
                );
            }
            Kind::StringEqualsLiteral { .. } => self.emit_string_literal_equality(node),
            Kind::StringLengthOrSentinel => self.emit_string_length_or_sentinel(
                Self::gp(input(0)),
                Self::gp(result.expect("string length")),
            ),
            Kind::StrictEqual { negate, same_value } => {
                let same_value = *same_value;
                let (a, b) = (Self::gp(input(0)), Self::gp(input(1)));
                let destination = Self::gp(result.expect("a result"));
                let condition = if *negate {
                    Condition::NotEqual
                } else {
                    Condition::Equal
                };
                let oddball = |input: NodeId| match self.graph.node(input).kind {
                    Kind::ConstTagged(bits) => !tag::is_number_bits(bits),
                    _ => false,
                };
                if oddball(data.inputs[0]) || oddball(data.inputs[1]) {
                    dynasm!(self.ops ; .arch aarch64 ; cmp X(a), X(b));
                    self.emit_cset_bool(destination, condition, false);
                    self.emit_sink_register(destination);
                } else {
                    let double = allocation.fp_temps[0];
                    self.emit_strict_equal(
                        node,
                        [a, b],
                        double,
                        destination,
                        condition,
                        same_value,
                    );
                }
            }
            Kind::NumberTest(test) => {
                let test = *test;
                let value = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let double = allocation.fp_temps[0];
                self.emit_number_test(value, destination, double, test);
            }
            Kind::IsArray => {
                let value = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let exit = self.eager_exit(node, DeoptReason::WrongType);
                self.emit_is_array(value, destination, exit);
            }
            Kind::LooseEqual { negate } => {
                let (a, b) = (Self::gp(input(0)), Self::gp(input(1)));
                let destination = Self::gp(result.expect("a result"));
                let double = allocation.fp_temps[0];
                self.emit_loose_equal(node, [a, b], double, destination, *negate)?;
            }
            Kind::NullishEqual {
                negate,
                object_or_nullish,
            } => self.emit_nullish_equal(node, *negate, *object_or_nullish),
            Kind::CheckNumber => {
                let a = Self::gp(input(0));
                let exit = self.eager_exit(node, DeoptReason::WrongType);
                self.load_immediate(16, NUMBER_TAG);
                dynasm!(self.ops ; .arch aarch64 ; tst X(a), x16 ; b.eq =>exit);
            }
            Kind::CheckString => {
                let value = Self::gp(input(0));
                let exit = self.eager_exit(node, DeoptReason::WrongType);
                let type_tag = self.view_of(node).string_layout.string_type_tag;
                self.emit_cell_receiver(value, exit);
                dynasm!(self.ops ; .arch aarch64
                    ; ldrb w16, [X(value)]
                    ; cmp w16, u32::from(type_tag)
                    ; b.ne =>exit);
            }
            // A writable site's shapes come from store handlers, which no
            // prototype shape receives; a shape's state never changes, and
            // this code keeps its shapes alive, so an exact match proves the
            // receiver's role too.
            Kind::CheckShapes {
                shapes,
                cell_proved,
                ..
            } => {
                let a = Self::gp(input(0));
                let exit = self.eager_exit(node, DeoptReason::WrongShape);
                let (shapes, cell_proved) = (shapes.clone(), *cell_proved);
                self.emit_check_shapes(a, &shapes, cell_proved, exit);
            }
            Kind::CheckBounds => {
                let (index, length) = (Self::gp(input(0)), Self::gp(input(1)));
                let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                // Sign-extended, a negative index is above every length.
                dynasm!(self.ops
                    ; .arch aarch64
                    ; cmp XSP(length), W(index), sxtw
                    ; b.ls =>exit
                );
            }
            Kind::CheckLoopTripCount { inclusive } => {
                let inclusive = *inclusive;
                let (first, limit) = (Self::gp(input(0)), Self::gp(input(1)));
                let trips = Self::gp(result.expect("a loop trip count"));
                if inclusive {
                    let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                    dynasm!(self.ops ; .arch aarch64
                        ; cmn WSP(limit), #1 ; b.vs =>exit);
                }
                dynasm!(self.ops ; .arch aarch64
                    ; sxtw x16, W(limit) ; sub XSP(trips), x16, W(first), sxtw);
                if inclusive {
                    dynasm!(self.ops ; .arch aarch64 ; add XSP(trips), XSP(trips), #1);
                }
            }
            Kind::CheckLoopIndexRange {
                min_offset,
                max_offset,
            } => {
                let (first, trips, length) =
                    (Self::gp(input(0)), Self::gp(input(1)), Self::gp(input(2)));
                let (min_offset, max_offset) = (*min_offset, *max_offset);
                let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                let done = self.ops.new_dynamic_label();
                dynasm!(self.ops ; .arch aarch64
                    ; cmp XSP(trips), #0 ; b.le =>done
                    ; sxtw x16, W(first));
                self.add_loop_index_offset(min_offset);
                dynasm!(self.ops ; .arch aarch64
                    ; cmp x16, #0 ; b.lt =>exit
                    ; add x16, XSP(trips), W(first), sxtw
                    ; cmp x16, w16, sxtw ; b.ne =>exit);
                self.add_loop_index_offset(max_offset - 1);
                if max_offset > 1 {
                    dynasm!(self.ops ; .arch aarch64 ; cmp x16, w16, sxtw ; b.ne =>exit);
                }
                dynasm!(self.ops ; .arch aarch64
                    ; cmp x16, X(length) ; b.hs =>exit ; =>done);
            }
            Kind::CheckArrayIteration(realm) => {
                let iteration = self
                    .view_of(node)
                    .array_iteration
                    .ok_or(Unsupported::OperandShape("array iteration proof"))?;
                let miss = self.eager_exit(node, DeoptReason::WrongValue);
                let miss = self.cond_target(miss);
                let receiver = Self::gp(input(0));
                crate::template::arm64::values::emit_cell_test(
                    &mut self.ops,
                    receiver,
                    crate::template::arm64::values::CellTest::IsNotCell,
                    miss,
                );
                dynasm!(self.ops ; .arch aarch64 ; cbz X(receiver), =>miss
                    ; ldrb w16, [X(receiver)] ; cmp w16, u32::from(iteration.array_type_tag) ; b.ne =>miss);
                self.emit_body_guard(receiver, iteration.receiver_guard, miss);
                dynasm!(self.ops ; .arch aarch64 ; ldr x16, [x20, THREAD_OFFSET]
                    ; ldr x16, [x16, crate::entry::VM_THREAD_ACTIVE_REALM_CELL_OFFSET]
                    ; cbz x16, =>miss ; ldr w16, [x16]);
                self.load_immediate(17, u64::from(*realm));
                dynasm!(self.ops ; .arch aarch64 ; cmp w16, w17 ; b.ne =>miss);
                for validity in [iteration.iterable, iteration.iterator] {
                    crate::template::arm64::values::emit_prototype_validity_guard(
                        &mut self.ops,
                        &mut self.relocations,
                        validity,
                        16,
                        miss,
                    );
                }
            }
            Kind::CheckArrayBufferProtector | Kind::CheckArrayIndexProtector => {
                let exit = self.eager_exit(node, DeoptReason::WrongShape);
                let offset = if data.kind == Kind::CheckArrayIndexProtector {
                    crate::entry::VM_THREAD_ARRAY_INDEX_PROTECTOR_CELL_OFFSET
                } else {
                    DETACH_PROTECTOR
                };
                dynasm!(self.ops ; .arch aarch64
                    ; ldr x16, [x20, THREAD_OFFSET]
                    ; ldr x16, [x16, offset]
                    ; cbz x16, =>exit
                    ; ldrb w16, [x16]
                    ; cbnz w16, =>exit);
            }
            Kind::CheckElements {
                receiver: layout,
                guards,
                holes,
                cached_base,
            } => {
                let receiver = Self::gp(input(0));
                let exit = self.eager_exit(node, DeoptReason::WrongShape);
                let (guards, holes, cached_base) = (*guards, *holes, *cached_base);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; tst X(receiver), #0xfffe_0000_0000_0007
                    ; b.ne =>exit
                );
                self.emit_body_guard(receiver, layout.guard(), exit);
                for guard in guards.iter().flatten() {
                    self.emit_body_guard(receiver, *guard, exit);
                }
                if let Some(cached) = cached_base {
                    let destination = Self::gp(result.expect("checked typed element base"));
                    // The protector check already established backing liveness.
                    dynasm!(self.ops
                        ; .arch aarch64
                        ; ldr x16, [X(receiver), cached]
                        ; cbz x16, =>exit
                        ; mov X(destination), x16
                    );
                }
                if let Some(holes) = holes {
                    let kind = holes.kind_byte;
                    dynasm!(self.ops
                        ; .arch aarch64
                        ; ldrb w17, [X(receiver), kind]
                        ; cmp w17, u32::from(holes.packed_kind)
                        ; ccmp w17, u32::from(holes.holey_kind), 4, ne
                        ; b.ne =>exit
                    );
                }
            }
            Kind::ProbeTypedView(view) => {
                let receiver = Self::gp(input(0));
                let destination = Self::gp(result.expect("typed view count"));
                let no = self.ops.new_dynamic_label();
                let done = self.ops.new_dynamic_label();
                let layout = otter_vm::jit::JitElementReceiver::Map(view.map);
                let base = view.cached_base;
                let length = view.length;
                dynasm!(self.ops ; .arch aarch64
                    ; tst X(receiver), #0xfffe_0000_0000_0007
                    ; b.ne =>no ; cbz X(receiver), =>no);
                self.emit_body_guard(receiver, layout.guard(), no);
                dynasm!(self.ops ; .arch aarch64
                    ; ldr x16, [X(receiver), base] ; cbz x16, =>no
                    ; ldr X(destination), [X(receiver), length] ; b =>done ; =>no);
                self.load_immediate(destination, u64::MAX);
                dynasm!(self.ops ; .arch aarch64 ; =>done);
            }
            Kind::CheckElementPresent => {
                let (base, index) = (Self::gp(input(0)), Self::gp(input(1)));
                let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                dynasm!(self.ops ; .arch aarch64 ; ldr x16, [X(base), W(index), uxtw #3]);
                dynasm!(self.ops ; .arch aarch64 ; cmp x16, VALUE_HOLE as u32 ; b.eq =>exit);
            }
            Kind::LoadPresentElement { exact_int32 } => {
                let (base, index) = (Self::gp(input(0)), Self::gp(input(1)));
                let destination = Self::gp(result.expect("a result"));
                let exact_int32 = *exact_int32;
                let exit = self.eager_exit(
                    node,
                    if exact_int32 {
                        DeoptReason::WrongType
                    } else {
                        DeoptReason::OutOfBounds
                    },
                );
                // The result lands only after the check: the exit may still
                // read either input's register.
                dynasm!(self.ops ; .arch aarch64 ; ldr x16, [X(base), W(index), uxtw #3]);
                if exact_int32 {
                    dynasm!(self.ops ; .arch aarch64 ; asr x17, x16, #49
                        ; cmn x17, #1 ; b.ne =>exit ; mov W(destination), w16);
                } else {
                    dynasm!(self.ops ; .arch aarch64 ; cmp x16, VALUE_HOLE as u32 ; b.eq =>exit
                        ; mov X(destination), x16);
                }
            }
            Kind::LoadElementOrUndefined => {
                let (base, index, length) =
                    (Self::gp(input(0)), Self::gp(input(1)), Self::gp(input(2)));
                let destination = Self::gp(result.expect("a result"));
                let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                let absent = self.ops.new_dynamic_label();
                let done = self.ops.new_dynamic_label();
                // Unsigned, so a negative index takes the absent path too and
                // leaves there; the element is read only below the count.
                dynasm!(self.ops
                    ; .arch aarch64
                    ; cmp W(index), W(length)
                    ; b.hs =>absent
                    ; ldr x16, [X(base), W(index), uxtw #3]
                );
                dynasm!(self.ops
                    ; .arch aarch64
                    ; cmp x16, VALUE_HOLE as u32
                    ; b.eq =>absent
                    ; mov X(destination), x16
                    ; =>done
                );
                self.deferred
                    .push(Box::new(move |codegen: &mut Codegen<'a>| {
                        dynasm!(codegen.ops
                            ; .arch aarch64
                            ; =>absent
                            ; tbnz W(index), #31, =>exit
                            ; ldr x16, [x20, THREAD_OFFSET]
                            ; ldr x16, [x16, ARRAY_INDEX_PROTECTOR]
                            ; ldrb w16, [x16]
                            ; cbnz w16, =>exit
                        );
                        codegen.load_immediate(destination, VALUE_UNDEFINED);
                        dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
                    }));
            }
            Kind::LoadElementsLength { byte, width } => {
                let receiver = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let byte = *byte;
                match width {
                    JitGuardWidth::Byte => {
                        dynasm!(self.ops ; .arch aarch64 ; ldrb W(destination), [X(receiver), byte])
                    }
                    JitGuardWidth::Word32 => {
                        dynasm!(self.ops ; .arch aarch64 ; ldr W(destination), [X(receiver), byte])
                    }
                    JitGuardWidth::Word64 => {
                        dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [X(receiver), byte])
                    }
                }
            }
            Kind::LoadElementsBase { byte } => {
                let receiver = Self::gp(input(0));
                let destination = Self::gp(result.expect("element base"));
                let byte = *byte;
                dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [X(receiver), byte]);
            }
            Kind::LoadTypedElementsBase { byte, view_length } => {
                let receiver = Self::gp(input(0));
                let destination = Self::gp(result.expect("checked typed base"));
                let byte = *byte;
                let exit = self.eager_exit(node, DeoptReason::WrongShape);
                if *view_length {
                    let length = Self::gp(input(1));
                    dynasm!(self.ops ; .arch aarch64
                        ; tbnz X(length), #63, =>exit
                        ; ldr X(destination), [X(receiver), byte]);
                } else {
                    dynasm!(self.ops ; .arch aarch64 ; ldr x16, [X(receiver), byte]
                        ; cbz x16, =>exit ; mov X(destination), x16);
                }
            }
            Kind::LoadElement(element) => {
                let (base, index) = (Self::gp(input(0)), Self::gp(input(1)));
                let element = *element;
                let result = result.expect("a result");
                self.emit_load_element(node, element, base, index, result);
            }
            Kind::LoadHoleyNumericElement { element, holes } => {
                let operands = [Self::gp(input(0)), Self::gp(input(1))];
                let destination = Self::gp(result.expect("a result"));
                self.emit_load_holey_numeric(node, *element, *holes, operands, destination);
            }
            Kind::CheckHoleyElementPresent(holes) => {
                let (base, index) = (Self::gp(input(0)), Self::gp(input(1)));
                let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                let holes = *holes;
                self.emit_hole_bit(holes, base, index);
                dynasm!(self.ops ; .arch aarch64 ; b.ne =>exit);
            }
            Kind::LoadElementUint32ToFloat64 => {
                let (base, index) = (Self::gp(input(0)), Self::gp(input(1)));
                let destination = Self::fp(result.expect("a result"));
                dynasm!(self.ops
                    ; .arch aarch64
                    ; ldr w16, [X(base), W(index), uxtw #2]
                    ; ucvtf D(destination), w16
                );
            }
            Kind::StoreElement(element) => {
                let (base, index) = (Self::gp(input(0)), Self::gp(input(1)));
                let element = *element;
                self.emit_store_element(element, base, index, input(2))?;
            }
            Kind::CopyUint8Step { within } => self.emit_copy_uint8_step(node, *within),
            Kind::Uint8EqualSumStep => self.emit_uint8_equal_sum(node),
            Kind::LoadOwnField { field, .. } => {
                let field = *field;
                let object = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                own_fields::emit(
                    &mut self.ops,
                    self.view.field_layout,
                    object,
                    destination,
                    field,
                    if data.repr == Repr::Int32 {
                        crate::field_access::FieldAccess::LoadInt32
                    } else {
                        crate::field_access::FieldAccess::LoadTagged
                    },
                );
            }
            Kind::LoadNumberOwnField {
                field, double_only, ..
            } => {
                let field = *field;
                let object = Self::gp(input(0));
                let destination = Self::fp(result.expect("numeric own-field result"));
                let double_only = *double_only;
                own_fields::emit(
                    &mut self.ops,
                    self.view.field_layout,
                    object,
                    16,
                    field,
                    crate::field_access::FieldAccess::LoadTagged,
                );
                crate::arm64::field_word::emit_decode_number(
                    &mut self.ops,
                    16,
                    destination,
                    17,
                    double_only,
                );
            }
            Kind::StoreOwnField { field, owners, .. }
            | Kind::StoreDoubleOwnField { field, owners, .. } => {
                let field = *field;
                let owners = owners.as_ref();
                let object = Self::gp(input(0));
                let value = match &data.kind {
                    Kind::StoreDoubleOwnField { .. } => {
                        let physical = allocation.gp_temps[usize::from(!owners.is_empty())];
                        crate::arm64::field_word::emit_encode_double(
                            &mut self.ops,
                            Self::fp(input(1)),
                            physical,
                            16,
                        );
                        physical
                    }
                    Kind::StoreOwnField { .. } => Self::gp(input(1)),
                    _ => unreachable!(),
                };
                own_fields::emit(
                    &mut self.ops,
                    self.view.field_layout,
                    object,
                    value,
                    field,
                    crate::field_access::FieldAccess::Store,
                );
                if !owners.is_empty() {
                    let owner = allocation.gp_temps[0];
                    let first = &owners[0].1;
                    if first.observes() && owners.iter().all(|(_, arm)| arm == first) {
                        crate::arm64::field_type::emit_observe_known(
                            &mut self.ops,
                            &mut self.relocations,
                            self.routines,
                            self.view,
                            owner,
                            value,
                            first,
                        );
                    } else {
                        let done = self.ops.new_dynamic_label();
                        dynasm!(self.ops ; .arch aarch64
                            ; ldr w16, [X(object), self.view.object_shape_byte]);
                        for (receiver_shape, authority) in
                            owners.iter().filter(|(_, arm)| arm.observes())
                        {
                            let next = self.ops.new_dynamic_label();
                            self.load_immediate(owner, u64::from(*receiver_shape));
                            dynasm!(self.ops ; .arch aarch64
                                ; cmp w16, W(owner) ; b.ne =>next);
                            crate::arm64::field_type::emit_observe_known(
                                &mut self.ops,
                                &mut self.relocations,
                                self.routines,
                                self.view,
                                owner,
                                value,
                                authority,
                            );
                            dynasm!(self.ops ; .arch aarch64 ; b =>done ; =>next);
                        }
                        dynasm!(self.ops ; .arch aarch64 ; =>done);
                    }
                }
            }
            Kind::LoadTaggedField(offset) | Kind::LoadContextSlot(offset) => {
                let base = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let offset = *offset;
                if (0..=32760).contains(&offset) && offset % 8 == 0 {
                    dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [X(base), offset as u32]);
                } else {
                    self.load_immediate(16, offset as i64 as u64);
                    dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [X(base), x16]);
                }
            }
            Kind::StoreContextSlot(offset) => {
                let (base, value) = (Self::gp(input(0)), Self::gp(input(1)));
                let offset = *offset;
                if (0..=32760).contains(&offset) && offset % 8 == 0 {
                    dynasm!(self.ops ; .arch aarch64 ; str X(value), [X(base), offset as u32]);
                } else {
                    self.load_immediate(16, offset as i64 as u64);
                    dynasm!(self.ops ; .arch aarch64 ; str X(value), [X(base), x16]);
                }
            }
            Kind::LoadClosureContext => {
                // A running function is a closure, or a function-id
                // immediate that closes over no context.
                let closure = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let context = self.view.closure_call_layout.context_byte;
                let bare = self.ops.new_dynamic_label();
                let done = self.ops.new_dynamic_label();
                dynasm!(self.ops
                    ; .arch aarch64
                    ; and w16, W(closure), 0xffff
                    ; cmp w16, tag::FUNCTION_ID_TAG as u32
                    ; b.eq =>bare
                    ; ldr X(destination), [X(closure), context]
                    ; b =>done
                    ; =>bare
                );
                self.load_immediate(destination, VALUE_UNDEFINED);
                dynasm!(self.ops ; .arch aarch64 ; =>done);
            }
            Kind::LoadArrayExpando(layout) => {
                let exit = self.eager_exit(node, DeoptReason::WrongShape);
                crate::arm64::property_ic::emit_array_expando(
                    &mut self.ops,
                    *layout,
                    Self::gp(input(0)),
                    Self::gp(result.expect("array storage result")),
                    exit,
                );
            }
            Kind::LoadStringLength => {
                let (receiver, destination) =
                    (Self::gp(input(0)), Self::gp(result.expect("a result")));
                let exit = self.eager_exit(node, DeoptReason::WrongType);
                let p = self.view.string_layout;
                self.emit_cell_receiver(receiver, exit);
                dynasm!(self.ops ; .arch aarch64 ; ldr w16, [X(receiver), JIT_MAP_WORD_BYTE]);
                crate::arm64::shape_compare::compare(&mut self.ops, p.map_atom_word as u32);
                dynasm!(self.ops ; .arch aarch64
                    ; b.ne =>exit
                    ; ldr W(destination), [X(receiver), p.string_len_byte]
                );
            }
            Kind::StringFromCharCode => {
                let code = Self::gp(input(0));
                let dst = Self::gp(result.expect("unit string result"));
                let exit = self.eager_exit(node, DeoptReason::WrongType);
                let index = if self.graph.is_utf16_unit(self.graph.node(node).inputs[0]) {
                    code
                } else {
                    dynasm!(self.ops ; .arch aarch64 ; and w17, W(code), #0xffff);
                    17
                };
                dynasm!(self.ops ; .arch aarch64 ; cmp WSP(index), #255 ; b.hi =>exit);
                crate::arm64::string_unit::emit_cached_unit(
                    &mut self.ops,
                    &mut self.relocations,
                    self.view,
                    index,
                    dst,
                    exit,
                );
            }
            Kind::StringFromLatin1Packet(count) => self.emit_string_latin1_packet(node, *count)?,
            Kind::StringUnitOrSentinel => {
                let receiver = Self::gp(input(0));
                let destination = Self::gp(result.expect("first unit"));
                let [index, base] = [allocation.gp_temps[0], allocation.gp_temps[1]];
                let miss = self.ops.new_dynamic_label();
                let wide_or_slice = self.ops.new_dynamic_label();
                let done = self.ops.new_dynamic_label();
                let p = self.view.string_layout;
                self.emit_cell_receiver(receiver, miss);
                dynasm!(self.ops ; .arch aarch64
                    ; ldrb w16, [X(receiver)] ; cmp w16, u32::from(p.string_type_tag) ; b.ne =>miss
                    ; ldr w16, [X(receiver), p.string_len_byte] ; cmp w16, #1 ; b.ne =>miss
                    ; ldrb w16, [X(receiver), p.string_repr_byte]
                    ; cmp w16, u32::from(p.seq_latin1_tag) ; b.ne =>wide_or_slice
                    ; ldrb W(destination), [X(receiver), p.string_body_size] ; b =>done
                    ; =>wide_or_slice ; mov W(index), wzr);
                crate::arm64::string_unit::emit_in_bounds_code_unit(
                    &mut self.ops,
                    self.view,
                    [receiver, index, base],
                    destination,
                    miss,
                );
                dynasm!(self.ops ; .arch aarch64
                    ; b =>done ; =>miss ; movn W(destination), #0 ; =>done);
            }
            Kind::StringCharCodeAt {
                code_point,
                string_proved,
            } => {
                self.emit_string_code_at(node, *code_point, *string_proved)?;
            }
            Kind::LoadFunctionBagCell(cell) => {
                let exit = self.eager_exit(node, DeoptReason::WrongShape);
                let destination = Self::gp(result.expect("function bag result"));
                dynasm!(self.ops ; .arch aarch64
                    ; ldr x17, [x20, THREAD_OFFSET]
                    ; ldr x17, [x17, crate::entry::VM_THREAD_ACTIVE_REALM_CELL_OFFSET]
                    ; cbz x17, =>exit
                    ; ldr w17, [x17]
                    ; cbnz w17, =>exit);
                let target = RelocationTarget::CalleeIdentityCell {
                    function_id: self.view_of(node).code_block.id,
                    call_pc: self.graph.node(node).pc,
                };
                emit_load_symbol_u64(
                    &mut self.ops,
                    &mut self.relocations,
                    destination,
                    *cell,
                    target,
                );
                dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [X(destination)]);
            }
            Kind::LoadFunctionBag => {
                let exit = self.eager_exit(node, DeoptReason::WrongShape);
                self.emit_function_bag(
                    Self::gp(input(0)),
                    Self::gp(result.expect("function bag result")),
                    exit,
                );
            }
            Kind::LoadShapedProperty { atom } => {
                let atom = *atom;
                let exit = self.eager_exit(node, DeoptReason::OwnDataMiss);
                let view = self.view_of(node);
                // The load's own named site, whose cache serves its shapes.
                let site = self.property_site_slot(node, self.graph.node(node).pc).ok();
                crate::arm64::shape_lookup::emit_load(
                    &mut self.ops,
                    &mut self.relocations,
                    view,
                    atom,
                    Self::gp(input(0)),
                    allocation.gp_temps[..4].try_into().unwrap(),
                    Self::gp(result.expect("shape lookup result")),
                    site,
                    exit,
                );
            }
            Kind::LoadNamedProperty { dictionary, .. } => {
                let receiver = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let temps = &allocation.gp_temps;
                let [holder, scratch] = [temps[0], temps[1]];
                let table = dictionary.then(|| [temps[2], temps[3]]);
                self.emit_load_named_property(
                    node,
                    receiver,
                    [holder, scratch],
                    table,
                    destination,
                )?;
            }
            Kind::StoreNamedProperty {
                byte_pc,
                owners,
                receiver: receiver_proof,
                fresh,
                plan,
                proved,
            } => {
                let receiver = Self::gp(input(0));
                let value = if plan.is_double() {
                    Self::fp(input(1))
                } else {
                    Self::gp(input(1))
                };
                let [holder, scratch] = [allocation.gp_temps[0], allocation.gp_temps[1]];
                let (byte_pc, owners, receiver_proof, fresh, plan, proved) = (
                    *byte_pc,
                    owners.as_ref(),
                    *receiver_proof,
                    *fresh,
                    *plan,
                    *proved,
                );
                self.emit_store_named_property(
                    node,
                    (byte_pc, receiver_proof, fresh, plan, proved),
                    owners,
                    [receiver, value],
                    [holder, scratch],
                )?;
            }
            Kind::StoreBodySlot(slot) => {
                let (receiver, value) = (Self::gp(input(0)), Self::gp(input(1)));
                let slot = *slot;
                if !slot.is_generated(true) {
                    return Err(Unsupported::OperandShape("graph body slot store"));
                }
                let exit = self.eager_exit(node, DeoptReason::WrongShape);
                self.emit_body_slot_receiver(receiver, slot, exit);
                dynasm!(self.ops ; .arch aarch64 ; str X(value), [X(receiver), slot.byte]);
            }
            Kind::LoadPropertyCached { pc, length } => {
                let receiver = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let (pc, length) = (*pc, *length);
                let have_length =
                    length.then(|| self.emit_exotic_length(node, receiver, destination));
                self.emit_property_probe_load(node, pc, receiver, destination)?;
                if let Some(have_length) = have_length {
                    dynasm!(self.ops ; .arch aarch64 ; =>have_length);
                }
            }
            Kind::StorePropertyCached { pc } => {
                let (receiver, value) = (Self::gp(input(0)), Self::gp(input(1)));
                self.emit_property_routine_store(node, *pc, [receiver, value])?;
            }
            Kind::CheckPackedAppendEntry => {
                self.emit_check_packed_append_entry(node, Self::gp(input(0)), Self::gp(input(1)))
            }
            Kind::StorePackedAppend => self.emit_store_packed_append(node)?,
            Kind::StoreKeyedCached { .. } => {
                let (receiver, key, value) =
                    (Self::gp(input(0)), Self::gp(input(1)), Self::gp(input(2)));
                let temps = [
                    allocation.gp_temps[0],
                    allocation.gp_temps[1],
                    allocation.gp_temps[2],
                ];
                self.emit_store_keyed_cached(node, [receiver, key, value], temps)?;
            }
            Kind::RegExpCaptureLengthSum => {
                self.emit_isolate_leaf_method(
                    node,
                    otter_vm::runtime_stubs::REGEXP_CAPTURE_LENGTH_SUM,
                    abi::STUB_REGEXP_CAPTURE_LENGTH_SUM_ALLOC,
                    [Self::gp(input(0)), Self::gp(input(1))],
                    Self::gp(result.expect("capture sum")),
                );
            }
            Kind::RegExpDeleteLength => self.emit_isolate_leaf_method(
                node,
                otter_vm::runtime_stubs::REGEXP_DELETE_LENGTH,
                abi::STUB_REGEXP_DELETE_LENGTH_ALLOC,
                [Self::gp(input(0)), Self::gp(input(1))],
                Self::gp(result.expect("deletion length result")),
            ),
            Kind::BuiltinMethod(form) => {
                let destination = Self::gp(result.expect("a result"));
                if let crate::intrinsic_calls::IntrinsicMethodForm::ArraySpliceDiscard {
                    inline_delete: Some(delete),
                    ..
                } = *form
                {
                    return self.emit_array_splice(node, delete);
                }
                if matches!(
                    form,
                    crate::intrinsic_calls::IntrinsicMethodForm::ArraySpliceDiscard { .. }
                ) {
                    let values: smallvec::SmallVec<[Location; 6]> =
                        (0..=form.arity()).map(input).collect();
                    self.emit_committed_span_call(node, form.stub(), &values, destination)?;
                    return Ok(());
                }
                let stub = form.stub();
                if let Some(leaf) = form.leaf() {
                    self.emit_isolate_leaf_method(
                        node,
                        leaf,
                        stub,
                        [Self::gp(input(0)), Self::gp(input(1))],
                        destination,
                    );
                    return Ok(());
                }
                let mut arguments: smallvec::SmallVec<[CommittedArgument; 4]> = (0..=form.arity())
                    .map(|index| CommittedArgument::Value(Self::gp(input(index))))
                    .collect();
                if stub.id == abi::STUB_JIT_STRING_METHOD.id {
                    // The entry reads two arguments and the kind.
                    while arguments.len() < 3 {
                        arguments.push(CommittedArgument::Scalar(
                            otter_vm::value::tag::VALUE_UNDEFINED,
                        ));
                    }
                    arguments.push(CommittedArgument::Scalar(u64::from(
                        form.kind().feedback_payload(),
                    )));
                }
                self.emit_committed_call(node, stub, &arguments, Some(destination))?;
            }
            Kind::LoadOwnInt32Element => self.emit_load_own_int32_element(node),
            Kind::DenseInt32ReadMode => self.emit_dense_int32_read_mode(node),
            Kind::PrivateArraySlice => self.emit_private_array_slice(node),
            Kind::CanReuseArraySlice(cell) => self.emit_slice_fit(node, *cell),
            Kind::LoadKeyedCached { .. } => {
                let (receiver, key) = (Self::gp(input(0)), Self::gp(input(1)));
                let destination = Self::gp(result.expect("a result"));
                let temps = [
                    allocation.gp_temps[0],
                    allocation.gp_temps[1],
                    allocation.gp_temps[2],
                ];
                let double = allocation.fp_temps[0];
                self.emit_load_keyed_cached(node, [receiver, key], temps, double, destination)?;
            }
            Kind::LoadArrayLength { array_proved } => {
                let receiver = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let exit = self.eager_exit(node, DeoptReason::WrongShape);
                let storage = otter_vm::jit::JitArrayStorage::current();
                if !array_proved {
                    dynasm!(self.ops
                        ; .arch aarch64
                        ; tst X(receiver), #0xfffe_0000_0000_0007
                        ; b.ne =>exit
                        ; cbz X(receiver), =>exit
                        ; ldrb w16, [X(receiver)]
                        ; cmp w16, u32::from(storage.type_tag)
                        ; b.ne =>exit
                    );
                }
                dynasm!(self.ops
                    ; .arch aarch64
                    ; ldr w16, [X(receiver), storage.logical_length_byte]
                    ; tbnz w16, #31, =>exit
                    ; mov W(destination), w16
                );
            }
            Kind::LoadBackedgeFuel => {
                let destination = Self::gp(result.expect("a result"));
                crate::arm64::emit_load_backedge_fuel_cell(
                    &mut self.ops,
                    &mut self.relocations,
                    16,
                    self.view.backedge_fuel_cell,
                );
                dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [x16]);
            }
            Kind::DecrementBackedgeFuel => {
                let (fuel, destination) = (Self::gp(input(0)), Self::gp(result.expect("a result")));
                if allocation.inputs.len() == 2 {
                    let step = Self::gp(input(1));
                    dynasm!(self.ops ; .arch aarch64 ; sub XSP(destination), XSP(fuel), W(step), uxtw);
                } else {
                    dynasm!(self.ops ; .arch aarch64 ; sub XSP(destination), XSP(fuel), #1);
                }
            }
            Kind::StoreBackedgeFuel => {
                let fuel = Self::gp(input(0));
                let status = allocation.gp_temps[0];
                crate::arm64::emit_load_backedge_fuel_cell(
                    &mut self.ops,
                    &mut self.relocations,
                    16,
                    self.view.backedge_fuel_cell,
                );
                // The interrupt thread can zero the counter while the loop
                // holds a private value. Publish only while it is nonzero.
                dynasm!(self.ops ; .arch aarch64
                    ; retry: ; ldxr x17, [x16] ; cbz x17, >tripped
                    ; stxr W(status), X(fuel), [x16] ; cbnz W(status), <retry ; b >done
                    ; tripped: ; clrex
                    ; done:);
            }
            Kind::LoadTypedArrayLength => {
                let receiver = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let exit = self.eager_exit(node, DeoptReason::WrongShape);
                let view = metadata::source_view(self.view, self.inline_views, self.graph, node);
                let typed_tag = u32::from(view.typed_array_length.type_tag);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; tst X(receiver), #0xfffe_0000_0000_0007
                    ; b.ne =>exit
                    ; cbz X(receiver), =>exit
                    ; ldrb w17, [X(receiver)]
                    ; cmp w17, typed_tag
                    ; b.ne =>exit
                );
                crate::template::arm64::ic_probe::emit_typed_view_length(
                    &mut self.ops,
                    view,
                    receiver,
                    17,
                    exit,
                );
                self.load_immediate(16, i32::MAX as u64);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; cmp x17, x16
                    ; b.hi =>exit
                    ; mov W(destination), w17
                );
            }
            Kind::LoadContextParent => {
                let context = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let parent = self.view.context_layout.parent_byte;
                dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [X(context), parent]);
            }
            Kind::WriteBarrier => {
                let (object, value) = (Self::gp(input(0)), Self::gp(input(1)));
                self.emit_write_barrier(node, object, value);
            }
            Kind::ElementWriteBarrier => {
                let (base, index, value) =
                    (Self::gp(input(0)), Self::gp(input(1)), Self::gp(input(2)));
                self.emit_element_write_barrier(node, base, index, value, &[]);
            }
            Kind::Generic { pc, registers } => {
                let (pc, registers) = (*pc, registers.clone());
                self.emit_generic(node, pc, &registers)?;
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
                let (pc, plan, construct, receiver, receiver_object, allocation) = (
                    *pc,
                    *plan,
                    *construct,
                    *receiver,
                    *receiver_object,
                    *allocation,
                );
                self.emit_call_js(
                    node,
                    pc,
                    plan,
                    construct,
                    receiver,
                    receiver_object,
                    allocation,
                )?;
            }
            Kind::CallForward {
                plan,
                bindings,
                skip,
                ..
            } => {
                let (plan, bindings, skip) = (*plan, bindings.clone(), *skip);
                let temps = [allocation.gp_temps[0], allocation.gp_temps[1]];
                self.emit_call_forward(node, plan, &bindings, temps, skip)?;
            }
            Kind::CallApplyArray { .. } => {
                let temps = [
                    allocation.gp_temps[0],
                    allocation.gp_temps[1],
                    allocation.gp_temps[2],
                ];
                self.emit_call_apply_array(node, temps)?;
            }
            Kind::NativeLeaf(stub) => self.emit_native_leaf(node, *stub)?,
            Kind::ParseDecimalInt => self.emit_parse_decimal_int(node),
            Kind::CheckNative(native_ref, reason) => {
                let value = Self::gp(input(0));
                let (native_ref, reason) = (*native_ref, *reason);
                let exit = self.eager_exit(node, reason);
                self.emit_native_identity(value, native_ref, exit);
            }
            Kind::CountInlineCall => {
                let done = self.ops.new_dynamic_label();
                let source = &self.view_of(node).code_block;
                let address = source.source_work().native_address() as u64;
                let target = RelocationTarget::SourceWorkCell {
                    function_id: source.id,
                };
                emit_load_symbol_u64(&mut self.ops, &mut self.relocations, 16, address, target);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; ldr x17, [x16, abi::INLINE_CALL_BUDGET_OFFSET as u32]
                    ; subs x17, x17, 1
                    ; b.mi =>done
                    ; str x17, [x16, abi::INLINE_CALL_BUDGET_OFFSET as u32]
                    ; b.ne =>done
                    ; ldr x16, [x20, crate::entry::THREAD_OFFSET]
                    ; ldr x16, [x16, std::mem::offset_of!(abi::VmThread, inline_calls_ready) as u32]
                    ; cbz x16, =>done
                    ; movz w17, 1
                    ; strb w17, [x16]
                    ; =>done
                );
            }
            Kind::CheckArgumentsElided => {
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; ldr w16, [x21, abi::NATIVE_FRAME_ARGUMENTS_OBJECT_OFFSET]
                    ; cbnz w16, =>exit
                );
            }
            Kind::CheckStackHeadroom => {
                let exit = self.eager_exit(node, DeoptReason::Unsupported);
                self.load_immediate(17, u64::from(crate::graph::ir::TAIL_CALL_STACK_RESERVE));
                dynasm!(self.ops
                    ; .arch aarch64
                    ; mov x16, sp
                    ; sub x16, x16, x17
                    ; ldr x17, [x20, crate::entry::NATIVE_STACK_LIMIT_OFFSET]
                    ; cmp x16, x17
                    ; b.lo =>exit
                );
            }
            Kind::LoadArgumentCount => {
                let destination = Self::gp(result.expect("a result"));
                dynasm!(self.ops
                    ; .arch aarch64
                    ; ldr W(destination), [x21, abi::NATIVE_FRAME_ARGUMENT_COUNT_OFFSET]
                );
            }
            Kind::LoadActualArgument => {
                let index = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                // The actual window answers while no arguments object
                // exists; the index compares unsigned, so a negative one
                // is out of range too.
                dynasm!(self.ops
                    ; .arch aarch64
                    ; ldr w16, [x21, abi::NATIVE_FRAME_ARGUMENTS_OBJECT_OFFSET]
                    ; cbnz w16, =>exit
                    ; ldr w16, [x21, abi::NATIVE_FRAME_ARGUMENT_COUNT_OFFSET]
                    ; cmp W(index), w16
                    ; b.hs =>exit
                    ; ldr x16, [x21, abi::NATIVE_FRAME_ACTUALS_OFFSET]
                    ; ldr X(destination), [x16, W(index), uxtw #3]
                );
            }
            Kind::SelectArgument { count } => {
                let index = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; cmp WSP(index), u32::from(*count)
                    ; b.hs =>exit
                    ; mov x16, X(Self::gp(input(1)))
                );
                for argument in 1..*count {
                    let value = Self::gp(input(1 + usize::from(argument)));
                    dynasm!(self.ops
                        ; .arch aarch64
                        ; cmp WSP(index), u32::from(argument)
                        ; csel x16, X(value), x16, eq
                    );
                }
                dynasm!(self.ops ; .arch aarch64 ; mov X(destination), x16);
            }
            Kind::CheckFunction { function_id, cell } => {
                let value = Self::gp(input(0));
                let (function_id, cell) = (*function_id, *cell);
                self.emit_check_function(node, function_id, cell, value);
            }
            Kind::LoadClassConstructor => {
                let value = Self::gp(input(0));
                let destination = Self::gp(result.expect("a class constructor result"));
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                let class = self.view_of(node).class_constructor_layout;
                self.emit_cell_receiver(value, exit);
                dynasm!(self.ops ; .arch aarch64
                    ; ldrb w16, [X(value)]
                    ; cmp w16, u32::from(class.type_tag) ; b.ne =>exit
                    ; ldr X(destination), [X(value), class.ctor_byte]);
            }
            Kind::AllocationGroup(index) => self.emit_allocation_group(node, *index)?,
            Kind::AllocationProjection(byte) => self.emit_allocation_projection(node, *byte),
            Kind::ArrayCharCodeSpan => self.emit_array_char_code_span(node),
            Kind::AppendArrayCharCodes => self.emit_primitive_add(node, [true, true])?,
            Kind::PrimitiveAdd { input_strings } => {
                self.emit_primitive_add(node, *input_strings)?
            }
            Kind::NumberToString => self.emit_number_to_string(node)?,
            Kind::NativeAllocLeaf(stub) => self.emit_native_alloc_leaf(node, *stub)?,
            Kind::BigIntBinary(operator) => self.emit_bigint_binary(node, *operator)?,
            Kind::PrimitiveCompare(condition) => self.emit_primitive_compare(node, *condition)?,
            Kind::NewObject | Kind::NewNullPrototypeObject | Kind::NewArrayEmpty => {
                let destination = Self::gp(result.expect("an allocation result"));
                self.emit_empty_allocation(node, destination)?;
            }
            Kind::NewRegExp(_) => {
                let destination = Self::gp(result.expect("an allocation result"));
                self.emit_regexp_allocation(node, destination)?;
            }
            Kind::NewObjectLiteral { .. } | Kind::NewArrayLiteral => {
                let destination = Self::gp(result.expect("an allocation result"));
                self.emit_literal_allocation(node, destination)?;
            }
            Kind::NewReceiver(plan) => self.emit_new_receiver(node, *plan)?,
            Kind::CheckReceiverPlan(plan) => self.emit_check_receiver_plan(node, *plan),
            Kind::CheckFloat64Bits(bits) => {
                let value = Self::fp(input(0));
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                self.load_immediate(17, *bits);
                dynasm!(self.ops ; .arch aarch64 ; fmov x16, D(value) ; cmp x16, x17 ; b.ne =>exit);
            }
            Kind::CheckTaggedBits(bits) => {
                let value = Self::gp(input(0));
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                self.load_immediate(16, *bits);
                dynasm!(self.ops ; .arch aarch64 ; cmp X(value), x16 ; b.ne =>exit);
            }
            Kind::CheckBoolean => {
                let value = Self::gp(input(0));
                let exit = self.eager_exit(node, DeoptReason::WrongType);
                dynasm!(self.ops ; .arch aarch64
                    ; and x16, X(value), !1u64 ; cmp x16, tag::VALUE_FALSE as u32 ; b.ne =>exit);
            }
            Kind::CheckSymbolAtom(atom) => {
                let value = Self::gp(input(0));
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                let symbol = self.view.symbol_layout;
                dynasm!(self.ops
                    ; .arch aarch64
                    ; tst X(value), #0xfffe_0000_0000_0007
                    ; b.ne =>exit
                    ; cbz X(value), =>exit
                    ; ldrb w16, [X(value)]
                    ; cmp w16, u32::from(symbol.type_tag)
                    ; b.ne =>exit
                    ; ldr w16, [X(value), symbol.atom_byte]
                );
                self.load_immediate(17, u64::from(*atom));
                dynasm!(self.ops ; .arch aarch64 ; cmp w16, w17 ; b.ne =>exit);
            }
            Kind::CheckCellValue(cell) => {
                let value = Self::gp(input(0));
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                let target = RelocationTarget::CalleeIdentityCell {
                    function_id: self.view_of(node).code_block.id,
                    call_pc: self.graph.node(node).pc,
                };
                emit_load_symbol_u64(&mut self.ops, &mut self.relocations, 16, *cell, target);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; ldr x16, [x16]
                    ; cmp X(value), x16
                    ; b.ne =>exit
                );
            }
            Kind::NativeNewContext(_)
            | Kind::CopyContext
            | Kind::NewClosure
            | Kind::NewArrayWithLength
            | Kind::NewRestArray(_) => {
                let destination = Self::gp(result.expect("lexical allocation result"));
                self.emit_lexical_allocation(node, destination)?;
            }
            Kind::ArrayPush(byte_pc) => {
                let (receiver, value) = (Self::gp(input(0)), Self::gp(input(1)));
                let destination = Self::gp(result.expect("a result"));
                let temps: [u8; 6] = allocation.gp_temps[..6]
                    .try_into()
                    .expect("six append temporaries");
                self.emit_array_push(node, *byte_pc, [receiver, value], temps, destination)?;
            }
            Kind::ArrayPushMany(byte_pc) => self.emit_array_push_many(node, *byte_pc)?,
            Kind::ArrayAppendCodeUnits { indexed } => {
                self.emit_array_append_code_units(node, *indexed)?
            }
            Kind::ArrayPop(byte_pc) => {
                let receiver = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let temps = [
                    allocation.gp_temps[0],
                    allocation.gp_temps[1],
                    allocation.gp_temps[2],
                ];
                self.emit_array_pop(node, *byte_pc, receiver, temps, destination)?;
            }
            Kind::Instanceof => {
                let (value, target) = (Self::gp(input(0)), Self::gp(input(1)));
                let destination = Self::gp(result.expect("a result"));
                self.emit_instanceof(node, [value, target], destination)?;
            }
            Kind::CheckNotHole => {
                let value = Self::gp(input(0));
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                self.load_immediate(16, tag::VALUE_HOLE);
                dynasm!(self.ops ; .arch aarch64 ; cmp X(value), x16 ; b.eq =>exit);
            }
            Kind::CheckFunctionPrototypeCall(byte_pc) => {
                let value = Self::gp(input(0));
                let temp = allocation.gp_temps[0];
                let byte_pc = *byte_pc;
                self.emit_check_function_prototype_call(node, byte_pc, value, temp)?;
            }
            Kind::CheckGuardedMethod(byte_pc) => {
                let value = Self::gp(input(0));
                let temp = allocation.gp_temps[0];
                let byte_pc = *byte_pc;
                let (method, site) =
                    super::call::guarded_intrinsic_method(self.view_of(node), byte_pc)?;
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                self.emit_intrinsic_method_identity(method, site, value, temp, exit);
            }
            Kind::LoadGuardedMethod {
                byte_pc,
                target,
                receiver_proved,
                ..
            } => {
                let destination = Self::gp(result.expect("a result"));
                // A proved receiver's cell read takes no input.
                let receiver = if allocation.inputs.is_empty() {
                    destination
                } else {
                    Self::gp(input(0))
                };
                let holder = allocation.gp_temps[0];
                let (byte_pc, target, receiver_proved) = (*byte_pc, *target, *receiver_proved);
                self.emit_load_guarded_method(
                    node,
                    (byte_pc, target),
                    receiver_proved,
                    receiver,
                    holder,
                    destination,
                )?;
            }
            Kind::BooleanToInt32 => {
                // `true` and `false` differ in the low bit alone.
                let value = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                dynasm!(self.ops ; .arch aarch64 ; and WSP(destination), W(value), 1);
            }
            Kind::LoadReceiverShape => {
                let receiver = Self::gp(input(0));
                let destination = Self::gp(result.expect("a result"));
                let other = self.ops.new_dynamic_label();
                let done = self.ops.new_dynamic_label();
                // Every compared shape is baked, so neither dictionary nor
                // opaque, and a shape's state never changes: the map word
                // alone selects the arm, and no other cell's word matches.
                let miss = self.cond_target(other);
                self.emit_cell_receiver(receiver, miss);
                dynasm!(self.ops ; .arch aarch64
                    ; ldr W(destination), [X(receiver), JIT_MAP_WORD_BYTE]
                    ; =>done
                );
                self.deferred.push(Box::new(move |codegen| {
                    dynasm!(codegen.ops ; .arch aarch64
                        ; =>other
                        ; mov X(destination), xzr
                        ; b =>done
                    );
                }));
            }
            other => {
                return Err(Unsupported::OperandShape(node_name(other)));
            }
        }
        Ok(())
    }

    /// Classify once into TypeOfKind, optionally testing the result immediately.
    /// Common values need only immediates and the cell header. Opaque cases
    /// share the VM classifier and never collect.
    fn emit_typeof(
        &mut self,
        node: NodeId,
        value: u8,
        destination: u8,
        scratch: u8,
        test: Option<i32>,
    ) -> Result<(), Unsupported> {
        let slow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let view = self.view_of(node);
        crate::template::arm64::values::emit_typeof_kind(
            &mut self.ops,
            view,
            value,
            destination,
            scratch,
            slow,
        );
        if let Some(word) = test {
            let decoded = otter_bytecode::TypeOfTest::decode(word)
                .ok_or(Unsupported::OperandShape("graph TestTypeOf"))?;
            dynasm!(self.ops ; .arch aarch64 ; cmp WSP(destination), decoded.kind as u32);
            let condition = if decoded.negate {
                Condition::NotEqual
            } else {
                Condition::Equal
            };
            self.emit_cset_bool(destination, condition, false);
        }
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        let live = self.allocation.live_registers(node);
        self.deferred
            .push(Box::new(move |codegen: &mut Codegen<'a>| {
                dynasm!(codegen.ops ; .arch aarch64 ; =>slow);
                let saved = codegen.emit_save_registers(live);
                // The probe reads the cell and allocates nothing; its only
                // miss is a null heap, which generated code never passes.
                dynasm!(codegen.ops
                    ; .arch aarch64
                    ; mov x16, X(value)
                    ; ldr x0, [x20, THREAD_OFFSET]
                    ; ldr x0, [x0, VM_THREAD_GC_HEAP_OFFSET]
                    ; mov x1, x16
                );
                codegen.load_immediate(2, u64::from(test.unwrap_or(0) as u32));
                let stub = if test.is_some() {
                    otter_vm::runtime_stubs::TYPEOF_TEST_LEAF
                } else {
                    otter_vm::runtime_stubs::TYPEOF_KIND_LEAF
                };
                emit_load_symbol_u64(
                    &mut codegen.ops,
                    &mut codegen.relocations,
                    16,
                    stub.entry_addr() as u64,
                    RelocationTarget::runtime_stub(stub.descriptor),
                );
                dynasm!(codegen.ops ; .arch aarch64 ; blr x16 ; mov x16, x0);
                codegen.emit_restore_registers(live, saved);
                if test.is_some() {
                    dynasm!(codegen.ops ; .arch aarch64 ; mov X(destination), x16);
                } else {
                    dynasm!(codegen.ops ; .arch aarch64 ; mov W(destination), w16);
                }
                dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
            }));
        Ok(())
    }

    /// `X(destination)` = the tagged boolean of the flags under `condition`.
    fn emit_cset_bool(&mut self, destination: u8, condition: Condition, float: bool) {
        match (condition, float) {
            (Condition::Equal, _) => dynasm!(self.ops ; .arch aarch64 ; cset W(destination), eq),
            (Condition::NotEqual, _) => dynasm!(self.ops ; .arch aarch64 ; cset W(destination), ne),
            (Condition::Less, false) => dynasm!(self.ops ; .arch aarch64 ; cset W(destination), lt),
            (Condition::Less, true) => dynasm!(self.ops ; .arch aarch64 ; cset W(destination), mi),
            (Condition::LessEqual, false) => {
                dynasm!(self.ops ; .arch aarch64 ; cset W(destination), le)
            }
            (Condition::LessEqual, true) => {
                dynasm!(self.ops ; .arch aarch64 ; cset W(destination), ls)
            }
            (Condition::Greater, _) => dynasm!(self.ops ; .arch aarch64 ; cset W(destination), gt),
            (Condition::GreaterEqual, _) => {
                dynasm!(self.ops ; .arch aarch64 ; cset W(destination), ge)
            }
        }
        dynasm!(self.ops ; .arch aarch64 ; orr XSP(destination), X(destination), VALUE_FALSE);
    }

    fn emit_tagged_to_float(&mut self, a: u8, destination: u8, exit: DynamicLabel) {
        let int = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch aarch64
            ; asr x16, X(a), INT32_TAG_SHIFT
            ; cmn x16, 1
            ; b.eq =>int
            ; tst X(a), NUMBER_TAG
            ; b.eq =>exit
        );
        self.load_immediate(17, DOUBLE_OFFSET);
        dynasm!(self.ops
            ; .arch aarch64
            ; sub x16, X(a), x17
            ; fmov D(destination), x16
            ; b =>done
            ; =>int
            ; scvtf D(destination), W(a)
            ; =>done
        );
    }

    /// Encode a Value-valid Double, preserving the source FP register.
    fn emit_box_float64(&mut self, source: u8, destination: u8) {
        let scratch = if destination == 16 { 17 } else { 16 };
        crate::arm64::field_word::emit_encode_double(&mut self.ops, source, destination, scratch);
    }

    /// Prove an eligible baked shape. Shape identity fixes descriptor and
    /// lookup state; writable paths additionally reject prototype role because
    /// their stores do not enter the semantic invalidation owner. The compare
    /// reads the cell's map word, which only an object of that shape holds.
    fn emit_check_shapes(
        &mut self,
        object: u8,
        shapes: &[u32],
        cell_proved: bool,
        exit: DynamicLabel,
    ) {
        let matched = self.ops.new_dynamic_label();
        if !cell_proved {
            self.emit_cell_receiver(object, exit);
        }
        let base = crate::arm64::shape_compare::load(&mut self.ops, object, shapes);
        for (index, &shape) in shapes.iter().enumerate() {
            crate::arm64::shape_compare::compare(&mut self.ops, shape - base);
            if index + 1 == shapes.len() {
                dynasm!(self.ops ; .arch aarch64 ; b.ne =>exit);
            } else {
                dynasm!(self.ops ; .arch aarch64 ; b.eq =>matched);
            }
        }
        if shapes.is_empty() {
            dynasm!(self.ops ; .arch aarch64 ; b =>exit);
        }
        dynasm!(self.ops ; .arch aarch64 ; =>matched);
    }

    /// The generational barrier for storing `X(value)` into `X(object)`. The
    /// slow path preserves every live register itself.
    /// Branch to `miss` unless `X(value)` is a native function whose
    /// external reference is `native_ref`.
    fn emit_native_identity(&mut self, value: u8, native_ref: u32, miss: DynamicLabel) {
        let native_type_tag = u32::from(self.view.collection_layout.native_function_type_tag);
        let identity_byte = self.view.native_call_layout.identity_byte;
        dynasm!(self.ops
            ; .arch aarch64
            ; tst X(value), #0xfffe_0000_0000_0007
            ; b.ne =>miss
            ; cbz X(value), =>miss
            ; ldrb w16, [X(value)]
            ; cmp w16, native_type_tag
            ; b.ne =>miss
            ; ldr w16, [X(value), identity_byte]
        );
        self.load_immediate(17, u64::from(native_ref));
        dynasm!(self.ops ; .arch aarch64 ; cmp w16, w17 ; b.ne =>miss);
    }

    /// Prove the callee of the `f.call` site at `byte_pc` is
    /// `%Function.prototype.call%`: `X(value)` itself, or the `call` slot
    /// the closure receiver `X(value)` reads through the pinned
    /// `%Function.prototype%`.
    fn emit_check_function_prototype_call(
        &mut self,
        node: NodeId,
        byte_pc: u32,
        value: u8,
        temp: u8,
    ) -> Result<(), Unsupported> {
        let site = self
            .view_of(node)
            .function_prototype_calls
            .get(&byte_pc)
            .ok_or(Unsupported::OperandShape("graph f.call site"))?;
        let native_ref = site.proof.call_native_ref;
        let lookup = site.proof.lookup;
        let exit = self.eager_exit(node, DeoptReason::WrongValue);
        let Some(lookup) = lookup else {
            self.emit_native_identity(value, native_ref, exit);
            return Ok(());
        };
        self.emit_intrinsic_method_identity(
            IntrinsicMethod {
                receiver: lookup.receiver,
                holder: super::call::IntrinsicHolder::Shape(lookup.holder_shape),
                field: lookup.call_field,
                native_ref,
            },
            (byte_pc, abi::STUB_JIT_RESOLVE_METHOD.id),
            value,
            temp,
            exit,
        );
        Ok(())
    }

    /// Branch to `miss` unless `X(value)` is `method`'s receiver and reads
    /// its builtin from the pinned prototype, whose reference the site
    /// `(byte_pc, stub id)` names. Clobbers `X(temp)`, `x16` and `x17`.
    fn emit_intrinsic_method_identity(
        &mut self,
        method: IntrinsicMethod,
        (byte_pc, stub_id): (u32, u32),
        value: u8,
        temp: u8,
        miss: DynamicLabel,
    ) {
        self.emit_intrinsic_receiver(method.receiver, value, miss);
        let target = method.receiver;
        let view = self.view;
        // The pinned prototype, its shape, and the native in the slot.
        emit_load_symbol_u64(
            &mut self.ops,
            &mut self.relocations,
            temp,
            u64::from(target.proto_offset),
            RelocationTarget::GuardedHeapReference {
                component: crate::artifact::relocation::GuardedHeapComponent::Prototype,
                byte_pc,
                runtime_stub_id: stub_id,
            },
        );
        dynasm!(self.ops
            ; .arch aarch64
            ; and x16, X(value), #0xffff_ffff_0000_0000
            ; add X(temp), X(temp), x16
            ; ldr w16, [X(temp), view.object_shape_byte]
        );
        match method.holder {
            super::call::IntrinsicHolder::Shape(shape) => {
                self.load_immediate(17, u64::from(shape));
                dynasm!(self.ops ; .arch aarch64 ; cmp w16, w17 ; b.ne =>miss);
            }
            // A dictionary-mode holder keeps every existing key's slot while
            // its layout epoch is unchanged.
            super::call::IntrinsicHolder::Dictionary(layout) => {
                dynasm!(self.ops
                    ; .arch aarch64
                    ; and x17, X(temp), #0xffff_ffff_0000_0000
                    ; add x16, x17, x16
                    ; ldrb w16, [x16, view.shape_state_byte]
                    ; tst w16, u32::from(otter_vm::object::ShapeState::DICTIONARY_MASK)
                    ; b.eq =>miss
                    ; ldr w16, [X(temp), view.object_exotic_handle_byte]
                    ; cbz w16, =>miss
                    ; add x16, x17, x16
                    ; ldr w16, [x16, view.exotic_dictionary_layout_byte]
                );
                self.load_immediate(17, layout);
                dynasm!(self.ops ; .arch aarch64 ; cmp w16, w17 ; b.ne =>miss);
            }
        }
        own_fields::emit(
            &mut self.ops,
            view.field_layout,
            temp,
            temp,
            method.field,
            crate::field_access::FieldAccess::LoadTagged,
        );
        self.emit_native_identity(temp, method.native_ref, miss);
    }

    /// Branch to `miss` unless `X(value)` is a body of `target`'s family whose
    /// named lookup starts at its pinned prototype, in the realm the proof
    /// names. Clobbers only `x16` and `x17`.
    fn emit_intrinsic_receiver(
        &mut self,
        target: otter_vm::jit::JitIntrinsicPrototype,
        value: u8,
        miss: DynamicLabel,
    ) {
        dynasm!(self.ops
            ; .arch aarch64
            ; tst X(value), #0xfffe_0000_0000_0007
            ; b.ne =>miss
            ; cbz X(value), =>miss
            ; ldrb w16, [X(value)]
            ; cmp w16, u32::from(target.type_tag)
            ; b.ne =>miss
        );
        if let Some(guard) = target.guard {
            self.emit_body_guard(value, guard, miss);
        }
        if let Some(realm) = target.active_realm {
            dynasm!(self.ops
                ; .arch aarch64
                ; ldr x16, [x20, THREAD_OFFSET]
                ; ldr x16, [x16, crate::entry::VM_THREAD_ACTIVE_REALM_CELL_OFFSET]
                ; cbz x16, =>miss
                ; ldr w16, [x16]
            );
            self.load_immediate(17, u64::from(realm));
            dynasm!(self.ops ; .arch aarch64 ; cmp w16, w17 ; b.ne =>miss);
        }
    }

    /// The method of the guarded method call at `byte_pc` into
    /// `X(destination)`: the receiver `X(receiver)` has the guarded shape,
    /// the prototype chain proof holds, and the method is the holder's slot.
    /// Eager deopt unless `X(value)` is the function `function_id`: its
    /// function-id immediate, or a closure of it that needs no runtime
    /// setup.
    fn emit_check_function(&mut self, node: NodeId, function_id: u32, cell: u64, value: u8) {
        let exit = self.eager_exit(node, DeoptReason::WrongValue);
        let pc = self.graph.node(node).pc;
        self.emit_function_identity(function_id, cell, pc, value, exit);
    }

    /// Branch to `miss` unless `X(value)` is the function `function_id`:
    /// its function-id immediate, or a closure of it that needs no runtime
    /// setup. `cell`, when not zero, holds the last value proved here, and
    /// a new proof is stored there. The comparisons with the cell and the
    /// immediate stay inline; the closure proof is deferred out of line.
    /// Clobbers only `x16` and `x17`.
    fn emit_function_identity(
        &mut self,
        function_id: u32,
        cell: u64,
        call_pc: u32,
        value: u8,
        exit: DynamicLabel,
    ) {
        let proved = self.ops.new_dynamic_label();
        let prove = self.ops.new_dynamic_label();
        let layout = self.view.closure_call_layout;
        let cell_target = RelocationTarget::CalleeIdentityCell {
            function_id,
            call_pc,
        };
        if cell != 0 {
            emit_load_symbol_u64(
                &mut self.ops,
                &mut self.relocations,
                16,
                cell,
                cell_target.clone(),
            );
            dynasm!(self.ops ; .arch aarch64 ; ldr x16, [x16] ; cmp X(value), x16 ; b.eq =>proved);
        }
        self.load_immediate(16, tag::box_function_id(function_id));
        dynasm!(self.ops ; .arch aarch64
            ; cmp X(value), x16
            ; b.ne =>prove
            ; =>proved
        );
        self.deferred
            .push(Box::new(move |codegen: &mut Codegen<'a>| {
                dynasm!(codegen.ops
                    ; .arch aarch64
                    ; =>prove
                    ; tst X(value), #0xfffe_0000_0000_0007
                    ; b.ne =>exit
                    ; cbz X(value), =>exit
                    ; ldrb w16, [X(value)]
                    ; cmp w16, otter_vm::closure::JS_CLOSURE_BODY_TYPE_TAG as u32
                    ; b.ne =>exit
                );
                if layout.runtime_setup_flags != 0 {
                    dynasm!(codegen.ops ; .arch aarch64 ; ldr w16, [X(value), layout.flags_byte]);
                    codegen.load_immediate(17, u64::from(layout.runtime_setup_flags));
                    dynasm!(codegen.ops ; .arch aarch64 ; tst w16, w17 ; b.ne =>exit);
                }
                dynasm!(codegen.ops ; .arch aarch64 ; ldr w16, [X(value), layout.function_id_byte]);
                codegen.load_immediate(17, u64::from(function_id));
                dynasm!(codegen.ops ; .arch aarch64 ; cmp w16, w17 ; b.ne =>exit);
                if cell != 0 {
                    // The proved value is the one the next check compares first.
                    emit_load_symbol_u64(
                        &mut codegen.ops,
                        &mut codegen.relocations,
                        16,
                        cell,
                        cell_target,
                    );
                    dynasm!(codegen.ops ; .arch aarch64 ; str X(value), [x16]);
                }
                dynasm!(codegen.ops ; .arch aarch64 ; b =>proved);
            }));
    }

    fn emit_load_guarded_method(
        &mut self,
        node: NodeId,
        (byte_pc, target): (u32, u8),
        receiver_proved: bool,
        receiver: u8,
        holder: u8,
        destination: u8,
    ) -> Result<(), Unsupported> {
        let guard = self
            .view_of(node)
            .method_targets
            .get(&byte_pc)
            .and_then(|methods| methods.get(usize::from(target)))
            .map(|method| method.guard.clone())
            .ok_or(Unsupported::OperandShape("graph guarded method"))?;
        let view = self.view;
        if !receiver_proved {
            let exit = self.eager_exit(node, DeoptReason::WrongShape);
            self.emit_cell_receiver(receiver, exit);
            dynasm!(self.ops ; .arch aarch64 ; ldr w16, [X(receiver), JIT_MAP_WORD_BYTE]);
            crate::arm64::shape_compare::compare(&mut self.ops, guard.recv_shape);
            dynasm!(self.ops ; .arch aarch64 ; b.ne =>exit);
        }
        // The chain proof is a code dependency, tested before this load: it
        // fixes the holder slot, and the code-retained cell holds the closure
        // read there when the guard was baked.
        if guard.method_cell != 0 && guard.accessor_byte.is_none() {
            emit_load_symbol_u64(
                &mut self.ops,
                &mut self.relocations,
                destination,
                guard.method_cell,
                RelocationTarget::CalleeIdentityCell {
                    function_id: guard.method_fid,
                    call_pc: byte_pc,
                },
            );
            dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [X(destination)]);
            return Ok(());
        }
        if guard.holder_root == 0 {
            dynasm!(self.ops ; .arch aarch64 ; mov X(holder), X(receiver));
        } else {
            self.load_immediate(17, u64::from(guard.holder_root));
            dynasm!(self.ops
                ; .arch aarch64
                ; and x16, X(receiver), #0xffff_ffff_0000_0000
                ; add x17, x16, x17
                ; ldr W(holder), [x17, view.shape_prototype_byte]
                ; add X(holder), x16, X(holder)
            );
        }
        own_fields::emit(
            &mut self.ops,
            view.field_layout,
            holder,
            destination,
            guard.method_field,
            crate::field_access::FieldAccess::LoadTagged,
        );
        // An accessor's slot holds its cell; the method is the cell's getter
        // or setter. A cell value is its header's full address.
        if let Some(byte) = guard.accessor_byte {
            dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [X(destination), byte]);
        }

        Ok(())
    }

    /// The named store at `byte_pc` through its feedback programs. The
    /// receiver in `X(receiver)` must be an ordinary object that no chain
    /// proof subscribes to; each program then proves its shape and chain and
    /// writes a boxed GP value or encodes a certified Double FP value into
    /// its slot, then publishes an append's child shape. The source program's
    /// ordinary descriptor and geometry guards precede every effect.
    fn emit_store_named_property(
        &mut self,
        node: NodeId,
        (byte_pc, receiver_proof, fresh, plan, proved): (
            u32,
            NamedPropertyReceiver,
            bool,
            NamedStorePlan,
            bool,
        ),
        owners: &[FieldStoreOwner],
        [receiver, value]: [u8; 2],
        [holder, scratch]: [u8; 2],
    ) -> Result<(), Unsupported> {
        use otter_vm::JitCacheIrOp as Op;
        let receiver_shape = receiver_proof.exact();
        let programs = super::feedback::store_node_programs(
            self.view_of(node),
            byte_pc,
            receiver_shape,
            proved,
        )
        .ok_or(Unsupported::OperandShape("graph named store programs"))?
        .to_vec();
        let selected = plan.program().map(usize::from);
        if selected.is_some_and(|index| {
            programs
                .get(index)
                .is_none_or(|program| !super::feedback::inline_store_transition(program))
        }) {
            return Err(Unsupported::OperandShape("graph selected store program"));
        }
        let exit = self.eager_exit(node, DeoptReason::WrongShape);
        let done = self.ops.new_dynamic_label();
        // A proved receiver that lacks the suffix storage an append needs.
        let grow = plan.grows().then(|| self.ops.new_dynamic_label());
        let view = self.view;
        let stored_value = if plan.is_double() {
            self.allocation.node(node).gp_temps[2]
        } else {
            value
        };
        // The validity cell a fresh receiver's allocation checked still holds:
        // no code ran since.
        let allocation = self.graph.node(node).inputs[0];
        let allocation_validity = match &self.graph.node(allocation).kind {
            Kind::NewReceiver(plan) if fresh => plan.prototype_validity.map(|cell| cell.address),
            _ => None,
        };
        // Each successful ordinary program proves its exact finalized shape
        // before its field/effect, unless the receiver is already proved to
        // have it. Prototype-role writes require the canonical invalidation
        // owner and cannot commit this direct store. The baker exports no
        // store program for a prototype-role shape, nor an append for one
        // that cannot grow, so when every program guards the receiver's
        // exact shape, that guard alone proves both, and the map word it
        // compares rules out every other cell kind.
        let shape_guarded = super::feedback::store_programs_guard_receiver(
            programs
                .iter()
                .enumerate()
                .filter(|&(index, _)| selected.is_none_or(|selected| selected == index))
                .map(|(_, program)| program),
        );
        if receiver_shape.is_none() {
            if shape_guarded {
                if !receiver_proof.cell_proved() {
                    self.emit_cell_receiver(receiver, exit);
                }
            } else {
                self.emit_object_receiver(receiver, exit);
            }
        }
        // A fresh receiver ran no code since its allocation, so it has no
        // prototype role.
        if !fresh && !shape_guarded {
            self.emit_shape_state(receiver);
            dynasm!(self.ops ; .arch aarch64
                ; tst w16, u32::from(ShapeState::PROTOTYPE_MASK)
                ; b.ne =>exit);
        }
        if owners.len() != programs.len() {
            return Err(Unsupported::OperandShape("graph named store owner records"));
        }
        let guard_of = |program: &otter_vm::JitCacheIrProgram| {
            program.ops.iter().find_map(|op| match *op {
                Op::GuardShape { object: 0, shape } => Some(shape),
                _ => None,
            })
        };
        // A proved receiver matches only the programs that guard its shape.
        let emitted = |index: usize, program: &otter_vm::JitCacheIrProgram| {
            selected.is_none_or(|selected| selected == index)
                && (receiver_shape.is_none() || guard_of(program) == receiver_shape)
        };
        let last = programs
            .iter()
            .enumerate()
            .rev()
            .find(|&(index, program)| emitted(index, program))
            .map(|(index, _)| index);
        let dispatch = super::feedback::dispatch_receiver_shapes(
            programs
                .iter()
                .enumerate()
                .filter(|&(index, program)| emitted(index, program))
                .map(|(_, program)| program),
        );
        let map_base = dispatch
            .as_deref()
            .map(|shapes| crate::arm64::shape_compare::load(&mut self.ops, receiver, shapes));
        for (index, (program, authority)) in programs.iter().zip(owners).enumerate() {
            if !emitted(index, program) {
                continue;
            }
            // The last program's misses leave; it falls through to `done`.
            let final_program = Some(index) == last;
            let receiver_guard = guard_of(program);
            let expando = matches!(
                program.ops.first(),
                Some(Op::LoadArrayExpando {
                    object: 0,
                    result: 1,
                    ..
                })
            );
            let mut owner = authority.owner_shape;
            let next_program = if final_program {
                exit
            } else {
                self.ops.new_dynamic_label()
            };
            let mut ops = program.ops.as_ref();
            let next = if let Some(base) = map_base {
                if !final_program || receiver_proof != NamedPropertyReceiver::Covered {
                    crate::arm64::shape_compare::compare(
                        &mut self.ops,
                        receiver_guard.expect("leading receiver shape") - base,
                    );
                    dynasm!(self.ops ; .arch aarch64 ; b.ne =>next_program);
                }
                ops = &ops[1..];
                exit
            } else {
                next_program
            };
            let mut stored = false;
            for op in ops {
                let object = |operand: u8| {
                    if operand == 0 || expando {
                        receiver
                    } else {
                        holder
                    }
                };
                match *op {
                    Op::LoadArrayExpando { .. } if expando => {}
                    Op::LoadPrototypeHolder { root, .. } => {
                        self.load_immediate(17, u64::from(root));
                        dynasm!(self.ops
                            ; .arch aarch64
                            ; and x16, X(receiver), #0xffff_ffff_0000_0000
                            ; add x17, x16, x17
                            ; ldr W(holder), [x17, view.shape_prototype_byte]
                            ; add X(holder), x16, X(holder)
                        );
                    }
                    Op::GuardPrototypeValidity { validity }
                        if allocation_validity != Some(validity.address) =>
                    {
                        crate::template::arm64::values::emit_prototype_validity_guard(
                            &mut self.ops,
                            &mut self.relocations,
                            validity,
                            scratch,
                            next,
                        );
                    }
                    Op::GuardPrototypeValidity { .. } => {}
                    Op::GuardShape {
                        object: operand,
                        shape,
                    } => {
                        if operand == 0 && receiver_shape == Some(shape) {
                            continue;
                        }
                        let header = object(operand);
                        // The central baker validated this immutable shape's
                        // ordinary finalized state before publishing the program.
                        dynasm!(self.ops
                            ; .arch aarch64
                            ; ldr w16, [X(header), view.object_shape_byte]
                            ; cbz w16, =>next
                        );
                        self.load_immediate(17, u64::from(shape));
                        dynasm!(self.ops ; .arch aarch64 ; cmp w16, w17 ; b.ne =>next);
                    }
                    Op::GuardPrototypeNull { object: operand } => {
                        let header = object(operand);
                        dynasm!(self.ops
                            ; .arch aarch64
                            ; and x17, X(header), #0xffff_ffff_0000_0000
                            ; ldr w16, [X(header), view.object_shape_byte]
                            ; add x16, x17, x16
                            ; ldr w16, [x16, view.shape_prototype_byte]
                            ; cbnz w16, =>next
                        );
                    }
                    Op::GuardAtomSlot { .. } => {
                        // The exact shape proves descriptor authority and
                        // the immutable atom/slot mapping.
                    }
                    Op::GuardExtensible { field, .. } => {
                        // The appended slot fits the storage the receiver
                        // already has, and the receiver may still grow.
                        // Storage it lacks the committed store allocates.
                        if !field.is_inline() {
                            let short = grow.unwrap_or(next);
                            dynasm!(self.ops ; .arch aarch64
                                ; ldr w16, [X(receiver), view.field_layout.slab_handle_byte]
                                ; cbz w16, =>short
                                ; and x17, X(receiver), #0xffff_ffff_0000_0000
                                ; add x16, x17, x16
                                ; ldr w16, [x16, view.field_layout.slab_capacity_byte]);
                            self.load_immediate(17, u64::from(field.index()));
                            dynasm!(self.ops ; .arch aarch64 ; cmp w17, w16 ; b.hs =>short);
                        }
                        // A fresh receiver ran no code since its allocation,
                        // so it is still extensible; an exact guarded shape
                        // was exported extensible.
                        if !fresh && !shape_guarded {
                            self.emit_shape_state(receiver);
                            dynasm!(self.ops ; .arch aarch64
                                ; tst w16, u32::from(ShapeState::EXTENSIBLE_MASK)
                                ; b.eq =>next);
                        }
                    }
                    Op::StoreField { field, .. } => {
                        let physical = stored_value;
                        if plan.is_double() {
                            crate::arm64::field_word::emit_encode_double(
                                &mut self.ops,
                                value,
                                physical,
                                16,
                            );
                        }
                        own_fields::emit(
                            &mut self.ops,
                            view.field_layout,
                            receiver,
                            physical,
                            field,
                            crate::field_access::FieldAccess::Store,
                        );
                        stored = true;
                    }
                    Op::PublishShape { shape, .. } => {
                        // The object leaves its shape. One some object had
                        // already left when the generation compiled stays
                        // unstable; any other is retired here.
                        if !receiver_guard.is_some_and(|parent| view.left_shapes.contains(&parent))
                        {
                            self.emit_leave_receiver_shape(node, receiver, stored_value);
                        }
                        // The source program's baker retains this pinned shape
                        // through physical retirement; compressed immediates
                        // therefore never outlive their nonmoving shape owner.
                        self.load_immediate(16, u64::from(shape));
                        dynasm!(self.ops
                            ; .arch aarch64
                            ; str w16, [X(receiver), view.object_shape_byte]
                        );
                        if owner != 0 {
                            crate::arm64::field_type::emit_observe_known(
                                &mut self.ops,
                                &mut self.relocations,
                                self.routines,
                                view,
                                holder,
                                stored_value,
                                authority,
                            );
                            owner = 0;
                        }
                        // The published shape is an old, nonmoving cell the
                        // installed code retains as a strong root, which every
                        // marking cycle shades at its start and finish: the
                        // edge owes neither barrier half.
                    }
                    _ => return Err(Unsupported::OperandShape("graph named store operation")),
                }
            }
            if !stored {
                return Err(Unsupported::OperandShape(
                    "graph named store without a store",
                ));
            }
            if owner != 0 {
                crate::arm64::field_type::emit_observe_known(
                    &mut self.ops,
                    &mut self.relocations,
                    self.routines,
                    view,
                    holder,
                    stored_value,
                    authority,
                );
            }
            if !final_program {
                dynasm!(self.ops ; .arch aarch64 ; b =>done ; =>next_program);
            }
        }
        if last.is_none() {
            dynasm!(self.ops ; .arch aarch64 ; b =>exit);
        }
        if let Some(grow) = grow {
            // Every guard before the append held, so the committed store
            // makes the same append, allocating the storage, and runs no
            // JavaScript.
            let slot = self.property_ic_slot(node, byte_pc)?;
            self.defer(move |codegen| {
                dynasm!(codegen.ops ; .arch aarch64 ; =>grow);
                codegen.emit_committed_call(
                    node,
                    abi::STUB_JIT_STORE_PROPERTY,
                    &[
                        CommittedArgument::Value(receiver),
                        CommittedArgument::Value(value),
                        CommittedArgument::Address(slot.0, slot.1),
                    ],
                    None,
                )?;
                dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
                Ok(())
            });
        }
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        Ok(())
    }

    /// The IC slot of the property site at `byte_pc` in `node`'s function.
    fn property_ic_slot(
        &self,
        node: NodeId,
        byte_pc: u32,
    ) -> Result<(u64, RelocationTarget), Unsupported> {
        let view = self.view_of(node);
        let slot = view
            .property_accesses
            .get(&byte_pc)
            .map(|access| access.ic_slot)
            .filter(|&slot| slot != 0)
            .ok_or(Unsupported::OperandShape(
                "graph property site without an IC slot",
            ))?;
        Ok((
            slot,
            RelocationTarget::PropertyIcSlot {
                function_id: view.code_block.id,
                byte_pc,
            },
        ))
    }

    /// `W(destination)` = the code unit of the string `X(receiver)` at the
    /// int32 index `W(index)`: a flat string (inline or sequential, Latin-1
    /// or UTF-16) or a slice of one, with the index inside it. Anything else
    /// branches to `miss` before `W(destination)` changes. Clobbers
    /// `X(base)`, x16 and x17.
    fn emit_string_char_code_at(
        &mut self,
        [receiver, index, base]: [u8; 3],
        destination: u8,
        miss: DynamicLabel,
        string_proved: bool,
    ) {
        if !string_proved {
            let map = self.view.string_layout.map_atom_word as u32;
            self.emit_cell_receiver(receiver, miss);
            dynasm!(self.ops ; .arch aarch64 ; ldr w16, [X(receiver), JIT_MAP_WORD_BYTE]);
            crate::arm64::shape_compare::compare(&mut self.ops, map);
            dynasm!(self.ops ; .arch aarch64 ; b.ne =>miss);
        }
        crate::arm64::string_unit::emit_code_unit(
            &mut self.ops,
            self.view,
            [receiver, index, base],
            destination,
            miss,
        );
    }

    /// `X(destination)` = the own-property bag of the closure or native
    /// function `X(receiver)`, or the statics of the class constructor, whose
    /// named lookup starts there: the bag exists, a native has no
    /// `[[Prototype]]` override and the default realm is active. Anything else branches to `miss` before `X(destination)`
    /// changes. Clobbers x16 and x17.
    fn emit_function_bag(&mut self, receiver: u8, destination: u8, miss: DynamicLabel) {
        let layout = self.view.closure_call_layout;
        let native = self.view.native_call_layout;
        // A closure's bag mirrors its [[Prototype]], override or not.
        const OWN_PROPS_BIT: u32 = otter_vm::closure::CLOSURE_LOOKUP_OWN_PROPS.trailing_zeros();
        let class = self.view.class_constructor_layout;
        let native_bag = self.ops.new_dynamic_label();
        let class_statics = self.ops.new_dynamic_label();
        let bag = self.ops.new_dynamic_label();
        self.emit_cell_receiver(receiver, miss);
        dynasm!(self.ops ; .arch aarch64
            ; ldrb w16, [X(receiver)]
            ; cmp w16, u32::from(otter_vm::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG)
            ; b.eq =>native_bag
            ; cmp w16, u32::from(class.type_tag)
            ; b.eq =>class_statics
            ; cmp w16, u32::from(otter_vm::closure::JS_CLOSURE_BODY_TYPE_TAG)
            ; b.ne =>miss
            ; ldrb w16, [X(receiver), otter_vm::closure::CLOSURE_NAMED_LOOKUP_BYTE]
            ; tbz w16, OWN_PROPS_BIT, =>miss
            ; ldr w16, [X(receiver), layout.rare_byte]
            ; cbz w16, =>miss
            ; and x17, X(receiver), #0xffff_ffff_0000_0000
            ; add x16, x17, x16
            ; ldr w16, [x16, layout.own_props_byte]
            ; b =>bag
            ; =>class_statics
            ; ldr w16, [X(receiver), class.statics_byte]
            ; b =>bag
            ; =>native_bag
            ; ldrb w16, [X(receiver), native.flags_byte]
            ; tst w16, u32::from(native.prototype_override_flag)
            ; b.ne =>miss
            ; ldr w16, [X(receiver), native.own_props_byte]
            ; =>bag
            ; cbz w16, =>miss
            ; ldr x17, [x20, THREAD_OFFSET]
            ; ldr x17, [x17, crate::entry::VM_THREAD_ACTIVE_REALM_CELL_OFFSET]
            ; cbz x17, =>miss
            ; ldr w17, [x17]
            ; cbnz w17, =>miss
            ; and x17, X(receiver), #0xffff_ffff_0000_0000
            ; add X(destination), x17, x16
        );
    }

    /// Prove a heap cell, whose map word may then be read.
    fn emit_cell_receiver(&mut self, receiver: u8, miss: DynamicLabel) {
        const _: () = assert!(CELL_TEST_MASK == 0xfffe_0000_0000_0007);
        dynasm!(self.ops ; .arch aarch64
            ; tst X(receiver), #0xfffe_0000_0000_0007 ; b.ne =>miss
            ; cbz X(receiver), =>miss);
    }

    /// Prove a published ordinary object cell; exact static shape guards
    /// supply its lookup-state proof before any field/effect.
    fn emit_object_receiver(&mut self, receiver: u8, miss: DynamicLabel) {
        const _: () = assert!(CELL_TEST_MASK == 0xfffe_0000_0000_0007);
        dynasm!(self.ops ; .arch aarch64
            ; tst X(receiver), #0xfffe_0000_0000_0007 ; b.ne =>miss
            ; cbz X(receiver), =>miss
            ; ldrb w16, [X(receiver)]
            ; cmp w16, crate::entry::OBJECT_BODY_TYPE_TAG ; b.ne =>miss);
    }

    /// Current immutable ShapeState in w16, clobbering x16/x17 only.
    /// Published objects own non-null shapes; the receiver stays unchanged.
    fn emit_shape_state(&mut self, receiver: u8) {
        let view = self.view;
        dynasm!(self.ops ; .arch aarch64
            ; and x17, X(receiver), #0xffff_ffff_0000_0000
            ; ldr w16, [X(receiver), view.object_shape_byte]
            ; add x16, x17, x16
            ; ldrb w16, [x16, view.shape_state_byte]);
    }

    /// A named load probes the one live action table, then completes its
    /// actual source once through the committed runtime owner on a miss.
    /// An ordinary array's, a string's or a plain typed view's `length` as a
    /// tagged int32, then a jump to the returned label, bound after the node;
    /// any other receiver, or a length past int32, falls through to the
    /// property load emitted after it.
    fn emit_exotic_length(&mut self, node: NodeId, receiver: u8, destination: u8) -> DynamicLabel {
        let view = metadata::source_view(self.view, self.inline_views, self.graph, node);
        let array_tag = u32::from(view.array_layout.type_tag);
        let array_length_byte = view.array_layout.length_byte;
        let string_tag = u32::from(view.string_layout.string_type_tag);
        let string_length_byte = view.string_layout.string_len_byte;
        let typed_tag = u32::from(view.typed_array_length.type_tag);
        let (string, typed, boxed, other) = (
            self.ops.new_dynamic_label(),
            self.ops.new_dynamic_label(),
            self.ops.new_dynamic_label(),
            self.ops.new_dynamic_label(),
        );
        dynasm!(self.ops
            ; .arch aarch64
            ; tst X(receiver), #0xfffe_0000_0000_0007
            ; b.ne =>other
            ; cbz X(receiver), =>other
            ; ldrb w17, [X(receiver)]
            ; cmp w17, array_tag
            ; b.ne =>string
            ; ldr w16, [X(receiver), array_length_byte]
            ; b =>boxed
            ; =>string
            ; cmp w17, string_tag
            ; b.ne =>typed
            ; ldr w16, [X(receiver), string_length_byte]
            ; b =>boxed
            ; =>typed
        );
        if typed_tag == 0 {
            dynasm!(self.ops ; .arch aarch64 ; b =>other);
        } else {
            dynasm!(self.ops ; .arch aarch64 ; cmp w17, typed_tag ; b.ne =>other);
            crate::template::arm64::ic_probe::emit_typed_view_length(
                &mut self.ops,
                view,
                receiver,
                16,
                other,
            );
        }
        dynasm!(self.ops ; .arch aarch64 ; =>boxed);
        // A length past int32 is a Number the property load boxes.
        self.load_immediate(17, i32::MAX as u64);
        let done = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch aarch64
            ; cmp x16, x17
            ; b.hi =>other
            ; mov W(destination), w16
            ; orr XSP(destination), X(destination), NUMBER_TAG
            ; b =>done
            ; =>other
        );
        done
    }

    /// The IC slot of the named-property site at `pc` of the body `node`
    /// belongs to, with its relocation.
    /// The IC slot address of the keyed element site `node` belongs to.
    fn element_site_slot(&self, node: NodeId) -> Option<(u64, RelocationTarget)> {
        let view = self.view_of(node);
        let byte_pc = view
            .instructions
            .get(self.graph.node(node).pc as usize)?
            .byte_pc;
        let slot = *view.element_ic_slots.get(&byte_pc)?;
        Some((
            slot,
            RelocationTarget::PropertyIcSlot {
                function_id: view.code_block.id,
                byte_pc,
            },
        ))
    }

    fn property_site_slot(
        &self,
        node: NodeId,
        pc: u32,
    ) -> Result<(u64, RelocationTarget), Unsupported> {
        let byte_pc = self
            .view_of(node)
            .instructions
            .get(pc as usize)
            .map(|instruction| instruction.byte_pc)
            .ok_or(Unsupported::OperandShape("graph property site pc"))?;
        self.property_ic_slot(node, byte_pc)
    }

    /// `X(destination)` = the named property at `pc` of `X(receiver)`, both
    /// in the probe routine's fixed words: the routine's selection, which
    /// writes only its declared clobbers, and on its miss the committed runtime
    /// operation with every live register kept in its canonical home.
    fn emit_property_probe_load(
        &mut self,
        node: NodeId,
        pc: u32,
        receiver: u8,
        destination: u8,
    ) -> Result<(), Unsupported> {
        use crate::template::arm64::shared_property::{
            PROBE_LOAD_CLOBBERS, PROBE_RECEIVER, PROBE_SLOT,
        };
        debug_assert_eq!(receiver, PROBE_RECEIVER);
        debug_assert_eq!(destination, super::registers::AARCH64.property_probe.result);
        debug_assert_eq!(
            super::registers::AARCH64.property_probe.clobbers,
            PROBE_LOAD_CLOBBERS
        );
        let (slot, target) = self.property_site_slot(node, pc)?;
        let done = self.ops.new_dynamic_label();
        let shared = self.ops.new_dynamic_label();
        emit_load_symbol_u64(
            &mut self.ops,
            &mut self.relocations,
            PROBE_SLOT,
            slot,
            target.clone(),
        );
        // The site's own cache first, then the shared table's probe.
        let view = self.view_of(node);
        crate::arm64::property_actions::emit_site_cache_load(
            &mut self.ops,
            view,
            receiver,
            PROBE_SLOT,
            [13, 14, 11],
            destination,
            shared,
        );
        dynasm!(self.ops ; .arch aarch64 ; b =>done ; =>shared);
        crate::template::arm64::shared_property::emit_call(
            &mut self.ops,
            &mut self.relocations,
            self.routines,
            crate::routines::Routine::ProbeLoad,
        );
        dynasm!(self.ops ; .arch aarch64 ; cbz x17, =>done);
        self.emit_committed_call(
            node,
            abi::STUB_JIT_LOAD_PROPERTY,
            &[
                CommittedArgument::Value(receiver),
                CommittedArgument::Address(slot, target),
            ],
            Some(destination),
        )?;
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        Ok(())
    }

    /// The named store at `pc` of `X(value)` into `X(receiver)`, both in the
    /// store probe's fixed words: the probe's selection, which writes only
    /// its declared clobbers, and on its miss the committed runtime operation
    /// with every live register kept in its canonical home. A throw leaves
    /// through the node's throw routing.
    fn emit_property_routine_store(
        &mut self,
        node: NodeId,
        pc: u32,
        [receiver, value]: [u8; 2],
    ) -> Result<(), Unsupported> {
        use crate::template::arm64::shared_property::{
            PROBE_STORE_CLOBBERS, PROBE_STORE_RECEIVER, PROBE_STORE_SLOT, PROBE_STORE_VALUE,
        };
        let probe = super::registers::AARCH64.property_store_probe;
        debug_assert_eq!((receiver, value), (PROBE_STORE_RECEIVER, PROBE_STORE_VALUE));
        debug_assert_eq!((probe.receiver, probe.value), (receiver, value));
        debug_assert_eq!(probe.clobbers, PROBE_STORE_CLOBBERS);
        let (slot, target) = self.property_site_slot(node, pc)?;
        let done = self.ops.new_dynamic_label();
        emit_load_symbol_u64(
            &mut self.ops,
            &mut self.relocations,
            PROBE_STORE_SLOT,
            slot,
            target.clone(),
        );
        crate::template::arm64::shared_property::emit_call(
            &mut self.ops,
            &mut self.relocations,
            self.routines,
            crate::routines::Routine::ProbeStore,
        );
        dynasm!(self.ops ; .arch aarch64 ; cbz x17, =>done);
        self.emit_committed_call(
            node,
            abi::STUB_JIT_STORE_PROPERTY,
            &[
                CommittedArgument::Value(receiver),
                CommittedArgument::Value(value),
                CommittedArgument::Address(slot, target),
            ],
            None,
        )?;
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        Ok(())
    }

    /// Inline the direct receiver-shape proof. The shared walk and the
    /// canonical runtime operation execute out of line with both operands.
    fn emit_instanceof(
        &mut self,
        node: NodeId,
        [value, target]: [u8; 2],
        destination: u8,
    ) -> Result<(), Unsupported> {
        let view = self.view_of(node);
        let string_map = view.string_layout.map_atom_word as u32;
        let yes = self.ops.new_dynamic_label();
        let no = self.ops.new_dynamic_label();
        let miss = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let pc = self.graph.node(node).pc;
        let byte_pc = view
            .instructions
            .get(pc as usize)
            .map(|instruction| instruction.byte_pc);
        let cell = byte_pc.and_then(|byte_pc| {
            view.instanceof_cells.get(&byte_pc).map(|&address| {
                (
                    address,
                    RelocationTarget::InstanceofCell {
                        function_id: view.code_block.id,
                        byte_pc,
                    },
                )
            })
        });
        if let Some(constructor) =
            metadata::array_instanceof_cell(self.view, self.inline_views, self.graph, node)
        {
            let other = self.ops.new_dynamic_label();
            let array = otter_vm::jit::JitArrayStorage::current();
            let native = view.native_call_layout;
            let string = view.string_layout;
            let relocation = RelocationTarget::CalleeIdentityCell {
                function_id: view.code_block.id,
                call_pc: pc,
            };
            emit_load_symbol_u64(
                &mut self.ops,
                &mut self.relocations,
                16,
                constructor,
                relocation,
            );
            dynasm!(self.ops ; .arch aarch64
                ; ldr x16, [x16] ; cmp X(target), x16 ; b.ne =>other
                ; ldrb w16, [X(target), native.flags_byte]
                ; mov w17, u32::from(native.nondefault_instanceof_flags)
                ; tst w16, w17 ; b.ne =>other
                ; asr x16, X(value), #49 ; cmn x16, #1 ; b.eq =>no);
            self.emit_cell_receiver(value, other);
            dynasm!(self.ops ; .arch aarch64
                ; ldrb w16, [X(value)]
                ; cmp w16, u32::from(string.string_type_tag) ; b.eq =>no
                ; cmp w16, u32::from(array.type_tag) ; b.ne =>other
                ; ldr w16, [X(value), array.exotic_byte] ; cbz w16, =>yes
                ; =>other);
        }
        if let Some((address, relocation)) = &cell {
            emit_load_symbol_u64(
                &mut self.ops,
                &mut self.relocations,
                16,
                *address,
                relocation.clone(),
            );
            crate::arm64::instanceof::emit_cached_receiver(
                &mut self.ops,
                16,
                string_map,
                [value, target],
                [yes, no, miss],
            );
        } else {
            dynasm!(self.ops ; .arch aarch64 ; b =>miss);
        }
        self.emit_boolean_outcomes([yes, no], destination, done);
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        self.emit_sink_register(destination);

        let saved = self.slow_path_registers(node, &[value, target]);
        self.defer(move |codegen| {
            use crate::arm64::instanceof::{ROUTINE_CACHE, ROUTINE_TARGET, ROUTINE_VALUE};
            let answered = codegen.ops.new_dynamic_label();
            let runtime = codegen.ops.new_dynamic_label();
            dynasm!(codegen.ops ; .arch aarch64 ; =>miss);
            let bytes = codegen.emit_save_registers(&saved);
            dynasm!(codegen.ops ; .arch aarch64
                ; mov x16, X(value) ; mov x17, X(target)
                ; mov X(ROUTINE_VALUE), x16 ; mov X(ROUTINE_TARGET), x17);
            if let Some((address, relocation)) = cell {
                emit_load_symbol_u64(
                    &mut codegen.ops,
                    &mut codegen.relocations,
                    ROUTINE_CACHE,
                    address,
                    relocation,
                );
            } else {
                dynasm!(codegen.ops ; .arch aarch64 ; mov X(ROUTINE_CACHE), xzr);
            }
            crate::template::arm64::shared_property::emit_call(
                &mut codegen.ops,
                &mut codegen.relocations,
                codegen.routines,
                crate::routines::Routine::Instanceof,
            );
            // The shared procedure preserves both operands for the native
            // leaf and both calls run without collecting or executing JS.
            dynasm!(codegen.ops ; .arch aarch64
                ; cbz x17, =>answered
                ; ldr x0, [x20, THREAD_OFFSET]
                ; mov x1, X(ROUTINE_VALUE) ; mov x2, X(ROUTINE_TARGET));
            emit_load_symbol_u64(
                &mut codegen.ops,
                &mut codegen.relocations,
                16,
                otter_vm::runtime_stubs::INSTANCEOF_LEAF.entry_addr() as u64,
                RelocationTarget::runtime_stub(abi::STUB_INSTANCEOF_LEAF),
            );
            dynasm!(codegen.ops ; .arch aarch64 ; blr x16 ; mov x16, x0 ; mov x17, x1 ; =>answered);
            codegen.emit_restore_registers(&saved, bytes);
            dynasm!(codegen.ops ; .arch aarch64
                ; cbnz x17, =>runtime ; mov X(destination), x16 ; b =>done ; =>runtime);
            codegen.emit_committed_call(
                node,
                abi::STUB_JIT_OBJECT_PROTOCOL_VALUE,
                &[
                    CommittedArgument::Value(value),
                    CommittedArgument::Value(target),
                    CommittedArgument::Scalar(ObjectProtocolValueOp::Instanceof.encode_abi()),
                ],
                Some(destination),
            )?;
            dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
            Ok(())
        });
        Ok(())
    }

    /// The receiver is leaving its current shape: clear the shape's stable
    /// byte, or, when generations subscribe to the shape, have the VM clear
    /// it and fire them. `receiver` and `value` survive the cold call.
    fn emit_leave_receiver_shape(&mut self, node: NodeId, receiver: u8, value: u8) {
        let watched = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let view = self.view;
        dynasm!(self.ops
            ; .arch aarch64
            ; and x17, X(receiver), #0xffff_ffff_0000_0000
            ; ldr w16, [X(receiver), view.object_shape_byte]
            ; add x16, x17, x16
            ; ldrb w17, [x16, view.shape_watched_byte]
            ; tbnz w17, otter_vm::code_dependencies::ShapeFact::Stable.bit(), =>watched
            ; strb wzr, [x16, view.shape_stable_byte]
            ; =>done
        );
        let live = self.slow_path_registers(node, &[receiver, value]);
        self.deferred
            .push(Box::new(move |codegen: &mut Codegen<'a>| {
                dynasm!(codegen.ops ; .arch aarch64 ; =>watched);
                let saved = codegen.emit_save_registers(&live);
                dynasm!(codegen.ops
                    ; .arch aarch64
                    ; mov x1, x16
                    ; mov x2, xzr
                    ; ldr x0, [x20, THREAD_OFFSET]
                    ; ldr x0, [x0, VM_THREAD_GC_HEAP_OFFSET]
                );
                emit_load_symbol_u64(
                    &mut codegen.ops,
                    &mut codegen.relocations,
                    16,
                    otter_vm::runtime_stubs::SHAPE_LEFT.entry_addr() as u64,
                    RelocationTarget::runtime_stub(abi::STUB_SHAPE_LEFT),
                );
                dynasm!(codegen.ops ; .arch aarch64 ; blr x16);
                codegen.emit_restore_registers(&live, saved);
                dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
            }));
    }

    /// A store just wrote slot `slot` of `context`: when the context's watch
    /// covers the slot, fire its subscribers through the VM. `context`
    /// survives the cold call.
    fn emit_note_context_write(&mut self, node: NodeId, context: u8, slot: u16) {
        let watched = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let watch = self.view.context_layout.watch_byte;
        let bit = u32::from(slot);
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr x16, [X(context), watch]
            ; cbz x16, =>done
            ; ldr x17, [x16]
            ; tbnz x17, bit, =>watched
            ; =>done
        );
        let live = self.slow_path_registers(node, &[context]);
        self.deferred
            .push(Box::new(move |codegen: &mut Codegen<'a>| {
                dynasm!(codegen.ops ; .arch aarch64 ; =>watched);
                let saved = codegen.emit_save_registers(&live);
                dynasm!(codegen.ops
                    ; .arch aarch64
                    ; mov x1, x16
                    ; movz x2, bit
                    ; ldr x0, [x20, THREAD_OFFSET]
                    ; ldr x0, [x0, VM_THREAD_GC_HEAP_OFFSET]
                );
                emit_load_symbol_u64(
                    &mut codegen.ops,
                    &mut codegen.relocations,
                    16,
                    otter_vm::runtime_stubs::CONTEXT_SLOT_WRITTEN.entry_addr() as u64,
                    RelocationTarget::runtime_stub(abi::STUB_CONTEXT_SLOT_WRITTEN),
                );
                dynasm!(codegen.ops ; .arch aarch64 ; blr x16);
                codegen.emit_restore_registers(&live, saved);
                dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
            }));
    }

    /// Read through the node's selected source programs. A matching live
    /// receiver proof removes its guard; all holder and chain guards remain.
    /// The first matching program supplies the result, else the load deopts.
    fn emit_load_named_property(
        &mut self,
        node: NodeId,
        receiver: u8,
        [holder, scratch]: [u8; 2],
        table: Option<[u8; 2]>,
        destination: u8,
    ) -> Result<(), Unsupported> {
        use otter_vm::JitCacheIrOp as Op;
        let Kind::LoadNamedProperty {
            byte_pc,
            programs: selected,
            receiver: receiver_proof,
            ..
        } = self.graph.node(node).kind.clone()
        else {
            return Err(Unsupported::OperandShape("graph named load plan"));
        };
        let programs = self
            .view_of(node)
            .property_programs
            .get(&byte_pc)
            .ok_or(Unsupported::OperandShape("graph named load programs"))?
            .clone();
        let exit = self.eager_exit(node, DeoptReason::WrongShape);
        let done = self.ops.new_dynamic_label();
        let last = selected.last().copied();
        let dispatch = super::feedback::dispatch_receiver_shapes(
            selected
                .iter()
                .filter_map(|&index| programs.get(index as usize)),
        );
        let map_base = dispatch.as_deref().map(|shapes| {
            if !receiver_proof.cell_proved() {
                self.emit_cell_receiver(receiver, exit);
            }
            crate::arm64::shape_compare::load(&mut self.ops, receiver, shapes)
        });
        for index in selected {
            let program = programs
                .get(index as usize)
                .ok_or(Unsupported::OperandShape("graph named load program index"))?;
            // The last program's misses leave; it falls through to `done`.
            let final_program = Some(index) == last;
            let next_program = if final_program {
                exit
            } else {
                self.ops.new_dynamic_label()
            };
            let mut ops = program.ops.as_ref();
            let next = if let Some(base) = map_base {
                let Op::GuardShape { shape, .. } = ops[0] else {
                    unreachable!("leading receiver shape");
                };
                if !final_program || receiver_proof != NamedPropertyReceiver::Covered {
                    crate::arm64::shape_compare::compare(&mut self.ops, shape - base);
                    dynasm!(self.ops ; .arch aarch64 ; b.ne =>next_program);
                }
                ops = &ops[1..];
                exit
            } else {
                next_program
            };
            for op in ops {
                let object = |operand: u8| if operand == 0 { receiver } else { holder };
                match *op {
                    Op::LoadArrayExpando {
                        object: 0,
                        result: 1,
                        layout,
                    } => {
                        crate::arm64::property_ic::emit_array_expando(
                            &mut self.ops,
                            layout,
                            receiver,
                            holder,
                            next,
                        );
                    }
                    Op::LoadNumberPrototype {
                        proto_offset,
                        active_realm,
                    } => {
                        // Every primitive Number has a high number-tag bit;
                        // no other value class does. Do not dereference it.
                        dynasm!(self.ops ; .arch aarch64
                            ; tst X(receiver), #0xfffe_0000_0000_0000
                            ; b.eq =>next
                            ; ldr x16, [x20, THREAD_OFFSET]
                            ; ldr x16, [x16, crate::entry::VM_THREAD_ACTIVE_REALM_CELL_OFFSET]
                            ; cbz x16, =>next
                            ; ldr w16, [x16]
                        );
                        self.load_immediate(17, u64::from(active_realm));
                        dynasm!(self.ops ; .arch aarch64 ; cmp w16, w17 ; b.ne =>next);
                        emit_load_symbol_u64(
                            &mut self.ops,
                            &mut self.relocations,
                            holder,
                            u64::from(proto_offset),
                            RelocationTarget::GuardedHeapReference {
                                component:
                                    crate::artifact::relocation::GuardedHeapComponent::Prototype,
                                byte_pc,
                                runtime_stub_id: abi::STUB_JIT_LOAD_PROPERTY.id,
                            },
                        );
                        emit_load_symbol_u64(
                            &mut self.ops,
                            &mut self.relocations,
                            16,
                            self.view.cage_base as u64,
                            RelocationTarget::GcCageBase,
                        );
                        dynasm!(self.ops ; .arch aarch64 ; add X(holder), X(holder), x16);
                    }
                    Op::LoadIntrinsicPrototype { target, .. } => {
                        dynasm!(self.ops
                            ; .arch aarch64
                            ; tst X(receiver), #0xfffe_0000_0000_0007
                            ; b.ne =>next
                            ; cbz X(receiver), =>next
                            ; ldrb w16, [X(receiver)]
                            ; cmp w16, u32::from(target.type_tag)
                            ; b.ne =>next
                        );
                        if let Some(guard) = target.guard {
                            self.emit_body_guard(receiver, guard, next);
                        }
                        if let Some(realm) = target.active_realm {
                            dynasm!(self.ops
                                ; .arch aarch64
                                ; ldr x16, [x20, THREAD_OFFSET]
                                ; ldr x16, [x16, crate::entry::VM_THREAD_ACTIVE_REALM_CELL_OFFSET]
                                ; cbz x16, =>next
                                ; ldr w16, [x16]
                            );
                            self.load_immediate(17, u64::from(realm));
                            dynasm!(self.ops ; .arch aarch64 ; cmp w16, w17 ; b.ne =>next);
                        }
                        // The pinned prototype: cage base plus its offset.
                        emit_load_symbol_u64(
                            &mut self.ops,
                            &mut self.relocations,
                            holder,
                            u64::from(target.proto_offset),
                            RelocationTarget::GuardedHeapReference {
                                component:
                                    crate::artifact::relocation::GuardedHeapComponent::Prototype,
                                byte_pc,
                                runtime_stub_id: abi::STUB_JIT_LOAD_PROPERTY.id,
                            },
                        );
                        dynasm!(self.ops
                            ; .arch aarch64
                            ; and x16, X(receiver), #0xffff_ffff_0000_0000
                            ; add X(holder), X(holder), x16
                        );
                    }
                    Op::LoadTypedArrayStart {
                        object: 0,
                        result: 1,
                    } => {
                        // A typed view whose body records its lookup start.
                        let typed = self.view.typed_array_length;
                        if typed.lookup_start_byte == 0 {
                            return Err(Unsupported::OperandShape(
                                "graph typed array start layout",
                            ));
                        }
                        dynasm!(self.ops
                            ; .arch aarch64
                            ; tst X(receiver), #0xfffe_0000_0000_0007
                            ; b.ne =>next
                            ; cbz X(receiver), =>next
                            ; ldrb w16, [X(receiver)]
                            ; cmp w16, u32::from(typed.type_tag)
                            ; b.ne =>next
                            ; ldr W(holder), [X(receiver), typed.lookup_start_byte]
                            ; cbz W(holder), =>next
                            ; and x16, X(receiver), #0xffff_ffff_0000_0000
                            ; add X(holder), X(holder), x16
                        );
                    }
                    Op::LoadPrototypeHolder { root, .. } => {
                        // The holder the pinned instance-root shape names.
                        self.load_immediate(17, u64::from(root));
                        let prototype = self.view.shape_prototype_byte;
                        dynasm!(self.ops
                            ; .arch aarch64
                            ; and x16, X(receiver), #0xffff_ffff_0000_0000
                            ; add x17, x16, x17
                            ; ldr W(holder), [x17, prototype]
                            ; add X(holder), x16, X(holder)
                        );
                    }
                    Op::GuardPrototypeValidity { validity } => {
                        crate::template::arm64::values::emit_prototype_validity_guard(
                            &mut self.ops,
                            &mut self.relocations,
                            validity,
                            scratch,
                            next,
                        );
                    }
                    Op::GuardShape {
                        object: operand,
                        shape,
                    } => {
                        if operand == 0 && receiver_proof.exact() == Some(shape) {
                            continue;
                        }
                        let header = object(operand);
                        // A baked shape is never null, and only an object of
                        // that shape holds it as its map word.
                        if operand == 0 && !receiver_proof.cell_proved() {
                            self.emit_cell_receiver(header, next);
                        }
                        dynasm!(self.ops ; .arch aarch64 ; ldr w16, [X(header), JIT_MAP_WORD_BYTE]);
                        crate::arm64::shape_compare::compare(&mut self.ops, shape);
                        dynasm!(self.ops ; .arch aarch64 ; b.ne =>next);
                    }
                    Op::GuardDictionaryLayout { layout, .. } => {
                        let shape_byte = self.view.object_shape_byte;
                        let state_byte = self.view.shape_state_byte;
                        let exotic_byte = self.view.object_exotic_handle_byte;
                        let layout_byte = self.view.exotic_dictionary_layout_byte;
                        dynasm!(self.ops
                            ; .arch aarch64
                            ; and x17, X(holder), #0xffff_ffff_0000_0000
                            ; ldr w16, [X(holder), shape_byte]
                            ; add x16, x17, x16
                            ; ldrb w16, [x16, state_byte]
                            ; tst w16, u32::from(ShapeState::DICTIONARY_MASK)
                            ; b.eq =>next
                            ; ldr w16, [X(holder), exotic_byte]
                            ; cbz w16, =>next
                            ; add x16, x17, x16
                            ; ldr w16, [x16, layout_byte]
                        );
                        self.load_immediate(17, layout);
                        dynasm!(self.ops ; .arch aarch64 ; cmp w16, w17 ; b.ne =>next);
                    }
                    Op::GuardAtomSlot { .. } => {
                        // The exact eligible shape before it proves ordinary
                        // descriptor authority and the immutable atom/slot map.
                    }
                    Op::LoadField {
                        object: operand,
                        field,
                    } => {
                        own_fields::emit(
                            &mut self.ops,
                            self.view.field_layout,
                            object(operand),
                            destination,
                            field,
                            crate::field_access::FieldAccess::LoadTagged,
                        );

                        if !final_program {
                            dynasm!(self.ops ; .arch aarch64 ; b =>done);
                        }
                    }
                    Op::LoadClosurePrototype { object: 0 } => {
                        crate::template::arm64::ic_probe::emit_closure_prototype_load(
                            &mut self.ops,
                            self.view,
                            receiver,
                            destination,
                            next,
                        );
                        if !final_program {
                            dynasm!(self.ops ; .arch aarch64 ; b =>done);
                        }
                    }
                    Op::LoadDictionaryField { object: 0, atom } => {
                        let [entries, metas] = table.ok_or(Unsupported::OperandShape(
                            "graph dictionary load temporaries",
                        ))?;
                        self.emit_dictionary_field(
                            receiver,
                            atom,
                            [holder, scratch, entries, metas],
                            destination,
                            next,
                        );
                        if !final_program {
                            dynasm!(self.ops ; .arch aarch64 ; b =>done);
                        }
                    }
                    Op::GuardDictionaryAbsent { object: 0, atom } => {
                        let [entries, metas] = table.ok_or(Unsupported::OperandShape(
                            "graph dictionary absence temporaries",
                        ))?;
                        self.emit_dictionary_absent(
                            receiver,
                            atom,
                            [holder, scratch, entries, metas],
                            next,
                        );
                    }
                    Op::LoadUndefined => {
                        self.load_immediate(destination, VALUE_UNDEFINED);
                        if !final_program {
                            dynasm!(self.ops ; .arch aarch64 ; b =>done);
                        }
                    }
                    Op::LoadBodySlot { object: 0, slot } if slot.is_generated(false) => {
                        self.emit_body_slot_receiver(receiver, slot, next);
                        dynasm!(self.ops
                            ; .arch aarch64
                            ; ldr X(destination), [X(receiver), slot.byte]
                        );

                        if !final_program {
                            dynasm!(self.ops ; .arch aarch64 ; b =>done);
                        }
                    }
                    _ => return Err(Unsupported::OperandShape("graph named load operation")),
                }
            }
            if !final_program {
                dynasm!(self.ops ; .arch aarch64 ; =>next_program);
            }
        }
        if last.is_none() {
            dynasm!(self.ops ; .arch aarch64 ; b =>exit);
        }
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        Ok(())
    }

    /// `X(destination)` = the own data property `atom` names on the
    /// dictionary-mode object in `X(receiver)`, whose shape a guard proved;
    /// `miss` for an absent key or an accessor. The bucket of a constant atom
    /// is fixed but for the table's mask; the chain compares atoms in `w17`.
    /// Writes only the four temporaries, `x16`, `x17` and, on a hit,
    /// `destination`.
    fn emit_dictionary_field(
        &mut self,
        receiver: u8,
        atom: u32,
        [entry, index, base, metas]: [u8; 4],
        destination: u8,
        miss: DynamicLabel,
    ) {
        let layout = otter_vm::object::DictionaryLayout::current();
        let field = otter_vm::object::FieldLayout::current();
        let hash = (u64::from(atom).wrapping_mul(layout.hash_multiplier) >> 32) as u32;
        let chain = self.ops.new_dynamic_label();
        let found = self.ops.new_dynamic_label();
        let suffix = self.ops.new_dynamic_label();
        let loaded = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch aarch64
            ; and x17, X(receiver), #0xffff_ffff_0000_0000
            ; ldr W(metas), [X(receiver), layout.exotic_byte]
            ; cbz W(metas), =>miss
            ; add X(metas), x17, X(metas)
            ; ldr W(entry), [X(metas), layout.keys_byte]
            ; cbz W(entry), =>miss
            ; add X(entry), x17, X(entry)
            ; ldr W(metas), [X(metas), layout.metas_byte]
            ; cbz W(metas), =>miss
            ; add X(metas), x17, X(metas)
        );
        self.load_immediate(index, u64::from(hash));
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr w16, [X(entry), layout.mask_byte]
            ; and W(index), W(index), w16
            ; add XSP(base), XSP(entry), layout.buckets_byte
            ; ldr W(index), [X(base), X(index), lsl #2]
            // The entry records follow the `mask + 1` buckets.
            ; add w16, w16, #1
            ; add X(base), X(base), x16, lsl #2
        );
        self.load_immediate(17, u64::from(atom));
        dynasm!(self.ops
            ; .arch aarch64
            ; =>chain
            ; cmn WSP(index), #1
            ; b.eq =>miss
            ; add X(entry), X(base), X(index), lsl layout.entry_shift
            ; ldr w16, [X(entry), layout.entry_atom_byte]
            ; cmp w16, w17
            ; b.eq =>found
            ; ldr W(index), [X(entry), layout.entry_next_byte]
            ; b =>chain
            ; =>found
            // The entry index is the slot index; its metadata says data or
            // accessor.
            ; mov w16, layout.meta_bytes
            ; madd x16, X(index), x16, X(metas)
            ; ldrb w16, [x16, layout.metas_records_byte + layout.meta_accessor_byte]
            ; cbnz w16, =>miss
            ; and x17, X(receiver), #0xffff_ffff_0000_0000
            ; ldr w16, [X(receiver), self.view.object_shape_byte]
            ; add x16, x17, x16
            ; ldrb w16, [x16, self.view.shape_inline_capacity_byte]
            ; cmp W(index), w16
            ; b.hs =>suffix
            ; add X(entry), X(receiver), X(index), lsl #3
            ; add XSP(entry), XSP(entry), field.inline_values_byte
            ; ldr X(destination), [X(entry)]
            ; b =>loaded
            ; =>suffix
            ; sub W(index), W(index), w16
            ; ldr w16, [X(receiver), field.slab_handle_byte]
            ; cbz w16, =>miss
            ; add x16, x17, x16
            ; add X(entry), x16, X(index), lsl #3
            ; add XSP(entry), XSP(entry), field.slab_words_byte
            ; ldr X(destination), [X(entry)]
            ; =>loaded
        );
    }

    /// Fall through when the key table of the dictionary-mode object in
    /// `X(receiver)`, whose shape a guard proved, lacks `atom`; branch to
    /// `present` when it holds the key (data or accessor) or has no table.
    /// Writes only the four temporaries, `x16` and `x17`.
    fn emit_dictionary_absent(
        &mut self,
        receiver: u8,
        atom: u32,
        [entry, index, base, keys]: [u8; 4],
        present: DynamicLabel,
    ) {
        let layout = otter_vm::object::DictionaryLayout::current();
        let hash = (u64::from(atom).wrapping_mul(layout.hash_multiplier) >> 32) as u32;
        let chain = self.ops.new_dynamic_label();
        let absent = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch aarch64
            ; and x17, X(receiver), #0xffff_ffff_0000_0000
            ; ldr W(keys), [X(receiver), layout.exotic_byte]
            ; cbz W(keys), =>present
            ; add X(keys), x17, X(keys)
            ; ldr W(keys), [X(keys), layout.keys_byte]
            ; cbz W(keys), =>present
            ; add X(keys), x17, X(keys)
        );
        self.load_immediate(index, u64::from(hash));
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr w16, [X(keys), layout.mask_byte]
            ; and W(index), W(index), w16
            ; add XSP(base), XSP(keys), layout.buckets_byte
            ; ldr W(index), [X(base), X(index), lsl #2]
            // The entry records follow the `mask + 1` buckets.
            ; add w16, w16, #1
            ; add X(base), X(base), x16, lsl #2
        );
        self.load_immediate(17, u64::from(atom));
        dynasm!(self.ops
            ; .arch aarch64
            ; =>chain
            ; cmn WSP(index), #1
            ; b.eq =>absent
            ; add X(entry), X(base), X(index), lsl layout.entry_shift
            ; ldr w16, [X(entry), layout.entry_atom_byte]
            ; cmp w16, w17
            ; b.eq =>present
            ; ldr W(index), [X(entry), layout.entry_next_byte]
            ; b =>chain
            ; =>absent
        );
    }

    /// Branch to `miss` unless `receiver` is a cell of the slot's type whose
    /// guard word holds.
    fn emit_body_slot_receiver(
        &mut self,
        receiver: u8,
        slot: otter_vm::jit::JitBodySlot,
        miss: DynamicLabel,
    ) {
        dynasm!(self.ops
            ; .arch aarch64
            ; tst X(receiver), #0xfffe_0000_0000_0007
            ; b.ne =>miss
            ; cbz X(receiver), =>miss
            ; ldrb w16, [X(receiver)]
            ; cmp w16, u32::from(slot.type_tag)
            ; b.ne =>miss
        );
        if let Some(guard) = slot.guard {
            self.emit_body_guard(receiver, guard, miss);
        }
    }

    /// Branch to `exit` unless the body word `guard` names holds its
    /// expected value.
    fn emit_body_guard(&mut self, receiver: u8, guard: JitBodyGuard, exit: DynamicLabel) {
        let byte = guard.byte;
        match guard.width {
            JitGuardWidth::Byte => {
                dynasm!(self.ops ; .arch aarch64 ; ldrb w17, [X(receiver), byte])
            }
            JitGuardWidth::Word32 => {
                dynasm!(self.ops ; .arch aarch64 ; ldr w17, [X(receiver), byte])
            }
            JitGuardWidth::Word64 => {
                dynasm!(self.ops ; .arch aarch64 ; ldr x17, [X(receiver), byte])
            }
        }
        if let Some(bit) = guard.tested_bit() {
            debug_assert_eq!(guard.expect, 0);
            dynasm!(self.ops ; .arch aarch64 ; tbnz x17, bit, =>exit);
        } else if guard.expect == 0 {
            dynasm!(self.ops ; .arch aarch64 ; cbnz x17, =>exit);
        } else if guard.expect < 4096 {
            dynasm!(self.ops ; .arch aarch64 ; cmp x17, guard.expect ; b.ne =>exit);
        } else {
            self.load_immediate(16, u64::from(guard.expect));
            dynasm!(self.ops ; .arch aarch64 ; cmp x17, x16 ; b.ne =>exit);
        }
    }

    /// Set the flags `ne` exactly when the hole bitmap of the numeric storage
    /// at `X(base)` marks `W(index)`. Clobbers `x16`, `x17`.
    fn emit_hole_bit(&mut self, holes: JitHoleBitmap, base: u8, index: u8) {
        let capacity = holes.capacity_byte;
        dynasm!(self.ops
            ; .arch aarch64
            ; ldur w16, [X(base), capacity]
            ; add x16, X(base), x16, lsl #3
            ; lsr w17, W(index), #6
            ; ldr x16, [x16, x17, lsl #3]
            // The shift reads the index's low six bits: its bit in the word.
            ; lsr x16, x16, X(index)
            ; tst x16, #1
        );
    }

    /// The numeric element at `[X(base) + W(index) << 3]` boxed into
    /// `X(destination)`, or `undefined` for a hole while the array-index
    /// protector holds.
    fn emit_load_holey_numeric(
        &mut self,
        node: NodeId,
        element: JitElementRepr,
        holes: JitHoleBitmap,
        [base, index]: [u8; 2],
        destination: u8,
    ) {
        let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
        let hole = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        self.emit_hole_bit(holes, base, index);
        dynasm!(self.ops ; .arch aarch64 ; b.ne =>hole);
        match element {
            JitElementRepr::PackedInt32 => {
                dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [X(base), W(index), uxtw #3]);
                crate::template::arm64::values::emit_box_int32(&mut self.ops, destination, 16);
            }
            JitElementRepr::Float64 => {
                dynasm!(self.ops ; .arch aarch64 ; ldr d31, [X(base), W(index), uxtw #3]);
                self.emit_box_float64(31, destination);
            }
            _ => unreachable!("bitmap-backed numeric element"),
        }
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        self.deferred
            .push(Box::new(move |codegen: &mut Codegen<'a>| {
                dynasm!(codegen.ops
                    ; .arch aarch64
                    ; =>hole
                    ; ldr x16, [x20, THREAD_OFFSET]
                    ; ldr x16, [x16, ARRAY_INDEX_PROTECTOR]
                    ; ldrb w16, [x16]
                    ; cbnz w16, =>exit
                );
                codegen.load_immediate(destination, VALUE_UNDEFINED);
                dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
            }));
    }

    /// The element at `[X(base) + W(index) << stride]` into `result`.
    fn emit_load_element(
        &mut self,
        node: NodeId,
        element: JitElementRepr,
        base: u8,
        index: u8,
        result: Location,
    ) {
        use JitElementRepr as E;
        match element {
            E::Boxed => {
                let destination = Self::gp(result);
                let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                let hole = self.ops.new_dynamic_label();
                let done = self.ops.new_dynamic_label();
                dynasm!(self.ops ; .arch aarch64 ; ldr x16, [X(base), W(index), uxtw #3]);
                self.load_immediate(17, VALUE_HOLE);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; cmp x16, x17
                    ; b.eq =>hole
                    ; mov X(destination), x16
                    ; =>done
                );
                // A hole of a plain array reads `undefined` while no indexed
                // property exists on the realm's element prototypes and no
                // indexed accessor exists anywhere.
                self.deferred
                    .push(Box::new(move |codegen: &mut Codegen<'a>| {
                        dynasm!(codegen.ops
                            ; .arch aarch64
                            ; =>hole
                            ; ldr x16, [x20, THREAD_OFFSET]
                            ; ldr x16, [x16, ARRAY_INDEX_PROTECTOR]
                            ; ldrb w16, [x16]
                            ; cbnz w16, =>exit
                        );
                        codegen.load_immediate(destination, VALUE_UNDEFINED);
                        dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
                    }));
            }
            E::Int8 => {
                let destination = Self::gp(result);
                dynasm!(self.ops ; .arch aarch64 ; ldrsb W(destination), [X(base), W(index), uxtw]);
            }
            E::Uint8 | E::Uint8Clamped => {
                let destination = Self::gp(result);
                dynasm!(self.ops ; .arch aarch64 ; ldrb W(destination), [X(base), W(index), uxtw]);
            }
            E::Int16 => {
                let destination = Self::gp(result);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; ldrsh W(destination), [X(base), W(index), uxtw #1]
                );
            }
            E::Uint16 => {
                let destination = Self::gp(result);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; ldrh W(destination), [X(base), W(index), uxtw #1]
                );
            }
            E::Int32 => {
                let destination = Self::gp(result);
                dynasm!(self.ops ; .arch aarch64 ; ldr W(destination), [X(base), W(index), uxtw #2]);
            }
            E::PackedInt32 => {
                let destination = Self::gp(result);
                dynasm!(self.ops ; .arch aarch64 ; ldr X(destination), [X(base), W(index), uxtw #3]);
            }
            E::Uint32 => {
                let destination = Self::gp(result);
                let exit = self.eager_exit(node, DeoptReason::LostPrecision);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; ldr w16, [X(base), W(index), uxtw #2]
                    ; cmp w16, #0
                    ; b.lt =>exit
                    ; mov W(destination), w16
                );
            }
            E::Float32 => {
                let destination = Self::fp(result);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; ldr s31, [X(base), W(index), uxtw #2]
                    ; fcvt D(destination), s31
                );
            }
            E::Float64 => {
                let destination = Self::fp(result);
                dynasm!(self.ops ; .arch aarch64 ; ldr D(destination), [X(base), W(index), uxtw #3]);
            }
        }
    }

    /// Store `value` at `[X(base) + W(index) << stride]`; the builder already
    /// converted it to the element's representation.
    fn emit_store_element(
        &mut self,
        element: JitElementRepr,
        base: u8,
        index: u8,
        value: Location,
    ) -> Result<(), Unsupported> {
        use JitElementRepr as E;
        match (element, value) {
            (E::Boxed, Location::Gp(value)) => {
                dynasm!(self.ops ; .arch aarch64 ; str X(value), [X(base), W(index), uxtw #3]);
            }
            (E::Int8 | E::Uint8, Location::Gp(value)) => {
                dynasm!(self.ops ; .arch aarch64 ; strb W(value), [X(base), W(index), uxtw]);
            }
            (E::Int16 | E::Uint16, Location::Gp(value)) => {
                dynasm!(self.ops ; .arch aarch64 ; strh W(value), [X(base), W(index), uxtw #1]);
            }
            (E::Int32 | E::Uint32, Location::Gp(value)) => {
                dynasm!(self.ops ; .arch aarch64 ; str W(value), [X(base), W(index), uxtw #2]);
            }
            (E::PackedInt32, Location::Gp(value)) => dynasm!(self.ops ; .arch aarch64
                ; mov w16, W(value) ; str x16, [X(base), W(index), uxtw #3]),
            (E::Uint8Clamped, Location::Gp(value)) => dynasm!(self.ops
                ; .arch aarch64
                ; cmp WSP(value), #0
                ; csel w16, wzr, W(value), lt
                ; mov w17, #255
                ; cmp w16, w17
                ; csel w16, w17, w16, gt
                ; strb w16, [X(base), W(index), uxtw]
            ),
            // §7.1.12 ToUint8Clamp of a double: round half to even, NaN and
            // negatives to 0, saturated to 255.
            (E::Uint8Clamped, Location::Fp(value)) => dynasm!(self.ops
                ; .arch aarch64
                ; fcvtnu w16, D(value)
                ; mov w17, #255
                ; cmp w16, w17
                ; csel w16, w17, w16, hi
                ; strb w16, [X(base), W(index), uxtw]
            ),
            (E::Float32, Location::Fp(value)) => dynasm!(self.ops
                ; .arch aarch64
                ; fcvt s31, D(value)
                ; str s31, [X(base), W(index), uxtw #2]
            ),
            (E::Float64, Location::Fp(value)) => {
                dynasm!(self.ops ; .arch aarch64 ; str D(value), [X(base), W(index), uxtw #3]);
            }
            _ => return Err(Unsupported::OperandShape("graph element store operand")),
        }
        Ok(())
    }

    /// The barrier after storing `X(value)` at `W(index)` of the tagged slab
    /// whose element base is `X(base)`: a non-cell or an old cell needs
    /// nothing; a young cell widens the slab's dirty interval, which is the
    /// whole barrier for a young or already remembered slab. A cell while
    /// marking, or a young cell in an old slab not yet remembered, reaches
    /// the slab barrier, which also preserves the registers in `keep`.
    fn emit_element_write_barrier(
        &mut self,
        node: NodeId,
        base: u8,
        index: u8,
        value: u8,
        keep: &[u8],
    ) {
        let storage = otter_vm::jit::JitArrayStorage::current();
        let flags_byte = self.view.gc_barrier.header_flags_byte;
        let young = self.view.gc_barrier.young_flag;
        let settled = young | self.view.gc_barrier.remembered_flag;
        let slab_flags = storage.slab_header_from_base + flags_byte as i32;
        let (dirty_start, dirty_end) = (
            storage.slab_dirty_start_from_base,
            storage.slab_dirty_end_from_base,
        );
        let slow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        crate::template::arm64::values::emit_cell_test(
            &mut self.ops,
            value,
            crate::template::arm64::values::CellTest::IsNotCell,
            done,
        );
        crate::arm64::gc_barrier::emit_young_edge(
            &mut self.ops,
            self.view.gc_barrier,
            [20, value, 16],
            [done, slow],
        );
        dynasm!(self.ops ; .arch aarch64
            // The slot joins the interval the slab's next scavenge re-traces;
            // an empty interval is `[u32::MAX, 0)`.
            ; ldur w16, [X(base), dirty_start]
            ; cmp w16, W(index)
            ; csel w16, w16, W(index), ls
            ; stur w16, [X(base), dirty_start]
            ; ldur w16, [X(base), dirty_end]
            ; add w17, WSP(index), #1
            ; cmp w16, w17
            ; csel w16, w16, w17, hs
            ; stur w16, [X(base), dirty_end]
            ; ldurb w16, [X(base), slab_flags]
            ; movz w17, u32::from(settled)
            ; tst w16, w17
            ; b.eq =>slow
            ; =>done
        );
        let live = self.slow_path_registers(node, keep);
        self.deferred
            .push(Box::new(move |codegen: &mut Codegen<'a>| {
                dynasm!(codegen.ops ; .arch aarch64 ; =>slow);
                let saved = codegen.emit_save_registers(&live);
                // The operands may sit in any argument register: park them
                // before the arguments are written.
                dynasm!(codegen.ops
                    ; .arch aarch64
                    ; stp X(base), X(index), [sp, #-16]!
                    ; mov x17, X(value)
                    ; ldr x0, [x20, THREAD_OFFSET]
                    ; ldr x0, [x0, VM_THREAD_GC_HEAP_OFFSET]
                    ; ldp x1, x2, [sp], #16
                    ; mov w2, w2
                    ; mov x3, x17
                );
                emit_load_symbol_u64(
                    &mut codegen.ops,
                    &mut codegen.relocations,
                    16,
                    otter_vm::runtime_stubs::ELEMENT_WRITE_BARRIER_MUTATING.entry_addr() as u64,
                    RelocationTarget::runtime_stub(abi::STUB_ELEMENT_WRITE_BARRIER),
                );
                dynasm!(codegen.ops ; .arch aarch64 ; blr x16);
                codegen.emit_restore_registers(&live, saved);
                dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
            }));
    }

    fn emit_write_barrier(&mut self, node: NodeId, object: u8, value: u8) {
        self.emit_write_barrier_keeping(node, object, value, &[]);
    }

    /// [`Self::emit_write_barrier`] whose slow path also preserves the
    /// registers in `keep`.
    fn emit_write_barrier_keeping(&mut self, node: NodeId, object: u8, value: u8, keep: &[u8]) {
        let flags_byte = self.view.gc_barrier.header_flags_byte;
        let young = self.view.gc_barrier.young_flag;
        let settled = young | self.view.gc_barrier.remembered_flag;
        let old_child = self.ops.new_dynamic_label();
        let slow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        crate::template::arm64::values::emit_cell_test(
            &mut self.ops,
            value,
            crate::template::arm64::values::CellTest::IsNotCell,
            done,
        );
        // Keep nursery stores on the fallthrough path. The parent was just
        // written, and its flag load is independent of the child's load.
        dynasm!(self.ops ; .arch aarch64
            ; ldrb w16, [X(value), flags_byte]
            ; tbz w16, young.trailing_zeros(), =>old_child
            ; ldrb w17, [X(object), flags_byte]
        );
        // Only a byte was loaded. Repeating its mask can make two
        // nonadjacent bits encodable as one ARM logical immediate.
        let repeated = u32::from(settled) * 0x0101_0101;
        if logical_immediate32(repeated) {
            dynasm!(self.ops ; .arch aarch64 ; tst w17, repeated);
        } else {
            dynasm!(self.ops ; .arch aarch64 ; movz w16, u32::from(settled) ; tst w17, w16);
        }
        dynasm!(self.ops ; .arch aarch64 ; b.eq =>slow ; =>done);
        let live = self.slow_path_registers(node, keep);
        self.deferred
            .push(Box::new(move |codegen: &mut Codegen<'a>| {
                dynasm!(codegen.ops ; .arch aarch64 ; =>old_child);
                crate::arm64::gc_barrier::emit_old_edge(
                    &mut codegen.ops,
                    codegen.view.gc_barrier,
                    20,
                    16,
                    done,
                    slow,
                );
                dynasm!(codegen.ops ; .arch aarch64 ; =>slow);
                let saved = codegen.emit_save_registers(&live);
                // The operands may sit in any argument register: park them
                // in the scratch pair before the arguments are written.
                dynasm!(codegen.ops
                    ; .arch aarch64
                    ; mov x16, X(object)
                    ; mov x17, X(value)
                    ; ldr x0, [x20, THREAD_OFFSET]
                    ; ldr x0, [x0, VM_THREAD_GC_HEAP_OFFSET]
                    ; mov x1, x16
                    ; mov x2, x17
                );
                emit_load_symbol_u64(
                    &mut codegen.ops,
                    &mut codegen.relocations,
                    16,
                    otter_vm::runtime_stubs::WRITE_BARRIER_MUTATING.entry_addr() as u64,
                    RelocationTarget::runtime_stub(abi::STUB_WRITE_BARRIER),
                );
                dynasm!(codegen.ops ; .arch aarch64 ; blr x16);
                codegen.emit_restore_registers(&live, saved);
                dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
            }));
    }

    /// The registers a non-collecting slow path of `node` saves: the values
    /// live across it and the operands in `keep` the node still reads.
    fn slow_path_registers(
        &self,
        node: NodeId,
        keep: &[u8],
    ) -> smallvec::SmallVec<[(Location, Repr); 8]> {
        let mut live = smallvec::SmallVec::<[(Location, Repr); 8]>::from_slice(
            self.allocation.live_registers(node),
        );
        for &register in keep {
            if !live
                .iter()
                .any(|&(location, _)| location == Location::Gp(register))
            {
                live.push((Location::Gp(register), Repr::Word));
            }
        }
        live
    }

    /// Push every live caller-saved register; returns the bytes pushed.
    /// Only for slow paths that cannot collect garbage.
    fn emit_save_registers(&mut self, live: &[(Location, Repr)]) -> u32 {
        let bytes = (live.len() as u32 * 8).next_multiple_of(16);
        if bytes != 0 {
            dynasm!(self.ops ; .arch aarch64 ; sub sp, sp, bytes);
            self.transfer_saved_registers::<false>(live);
        }
        bytes
    }

    fn emit_restore_registers(&mut self, live: &[(Location, Repr)], bytes: u32) {
        if bytes != 0 {
            self.transfer_saved_registers::<true>(live);
            dynasm!(self.ops ; .arch aarch64 ; add sp, sp, bytes);
        }
    }

    /// Consecutive registers of the same class share one instruction. Pair
    /// transfers keep the existing slot offsets for all callers.
    fn transfer_saved_registers<const RESTORE: bool>(&mut self, live: &[(Location, Repr)]) {
        for (index, pair) in live.chunks(2).enumerate() {
            let offset = (index * 16) as i32;
            match pair {
                [(Location::Gp(a), _), (Location::Gp(b), _)] => {
                    if RESTORE {
                        dynasm!(self.ops ; .arch aarch64 ; ldp X(*a), X(*b), [sp, offset]);
                    } else {
                        dynasm!(self.ops ; .arch aarch64 ; stp X(*a), X(*b), [sp, offset]);
                    }
                }
                [(Location::Fp(a), _), (Location::Fp(b), _)] => {
                    if RESTORE {
                        dynasm!(self.ops ; .arch aarch64 ; ldp D(*a), D(*b), [sp, offset]);
                    } else {
                        dynasm!(self.ops ; .arch aarch64 ; stp D(*a), D(*b), [sp, offset]);
                    }
                }
                _ => {
                    for (index, &(location, _)) in pair.iter().enumerate() {
                        let offset = offset as u32 + index as u32 * 8;
                        match location {
                            Location::Gp(register) if RESTORE => {
                                dynasm!(self.ops ; .arch aarch64 ; ldr X(register), [sp, offset])
                            }
                            Location::Gp(register) => {
                                dynasm!(self.ops ; .arch aarch64 ; str X(register), [sp, offset])
                            }
                            Location::Fp(register) if RESTORE => {
                                dynasm!(self.ops ; .arch aarch64 ; ldr D(register), [sp, offset])
                            }
                            Location::Fp(register) => {
                                dynasm!(self.ops ; .arch aarch64 ; str D(register), [sp, offset])
                            }
                            _ => unreachable!("only registers use a transient save span"),
                        }
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Generic operations
    // ------------------------------------------------------------------

    /// Whether a throw at `pc` may be caught in this frame.
    fn in_exception_region(&self, pc: u32) -> bool {
        self.view.code_block.control_flow().handler_at(pc).is_some()
    }

    /// Retain this JS site's exact roots and source.
    /// This compile-time operation emits no hot frame publication.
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
        self.load_word32(16, id);
        dynasm!(self.ops ; .arch aarch64 ; str w16,[x21,abi::NATIVE_FRAME_CALL_SITE_OFFSET]);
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

    /// The snapshot of the body `node` belongs to.
    fn view_of(&self, node: NodeId) -> &'a JitCompileSnapshot {
        metadata::source_view(self.view, self.inline_views, self.graph, node)
    }

    /// `[[Call]]` of the callee in `x1` (its `[[Construct]]` with itself as
    /// `new.target` when `construct`), the node's other inputs its
    /// arguments, with the result in `x0`. The actual span is pushed first,
    /// so the identity proof's scratch cannot overwrite an argument; a callee
    /// the proof refuses takes the generic entry with the same span. A callee
    /// that retired itself for a tail call it staged returns `Continue`, and
    /// the staged call is entered in its place.
    #[allow(clippy::too_many_arguments)]
    fn emit_call_js(
        &mut self,
        node: NodeId,
        pc: u32,
        plan: crate::call_linkage::CallPlan,
        construct: bool,
        receiver: bool,
        receiver_object: bool,
        allocation: Option<otter_vm::jit::JitReceiverAllocationPlan>,
    ) -> Result<(), Unsupported> {
        // `new.target` is the callee itself, already in `x1`; an explicit
        // receiver is in `x2`.
        let new_target = construct.then_some(1);
        let receiver_register = receiver.then_some(2);
        let first_argument = if receiver { 2 } else { 1 };
        use crate::arm64::js_call::{CallTarget, emit_call};
        self.node_safepoint(node)?;
        let inputs = self.allocation.node(node).inputs.clone();
        let arguments = &inputs[first_argument..];
        let count = u32::try_from(arguments.len())
            .map_err(|_| Unsupported::OperandShape("call actual count"))?;
        let bytes = self.emit_push_actuals(arguments)?;
        // Construction must clear the request before receiver preparation.
        // Ordinary calls are cleared by the shared call emitter on every target.
        if construct {
            crate::arm64::js_call::emit_clear_construct_ticket(&mut self.ops, 20);
        }
        let generic = self.ops.new_dynamic_label();
        let returned = self.ops.new_dynamic_label();
        if let crate::call_linkage::CallPlan::Bytecode(plan) = plan {
            let callee = self.graph.node(node).inputs[0];
            let proven = crate::graph::call::proves_direct_target(
                self.graph.node(callee),
                self.view_of(callee),
                plan.function_id,
            );
            if !proven {
                self.emit_function_identity(plan.function_id, plan.callee_cell, pc, 1, generic);
            }
            // The proven constructor's receiver, allocated before it is
            // entered; a probe miss leaves it to the constructor. The callee
            // stays in `x9`, which the probe does not touch, and nothing
            // between allocation and the call can collect.
            let source_view = self.view_of(node);
            let known_receiver = if let Some(allocation) = allocation {
                let missed = self.ops.new_dynamic_label();
                let allocated = self.ops.new_dynamic_label();
                dynasm!(self.ops ; .arch aarch64 ; mov x9, x1 ; mov x2, x9);
                crate::arm64::emit_receiver_candidate_probe(
                    &mut self.ops,
                    &mut self.relocations,
                    source_view,
                    allocation,
                    20,
                );
                dynasm!(self.ops ; .arch aarch64 ; cbz x1, =>missed);
                crate::arm64::emit_receiver_publication_effect(&mut self.ops, 20);
                dynasm!(self.ops ; .arch aarch64 ; b =>allocated ; =>missed);
                self.load_immediate(0, VALUE_UNDEFINED);
                dynasm!(self.ops
                    ; .arch aarch64
                    ; =>allocated
                    ; mov x2, x0
                    ; mov x1, x9
                );
                Some(2)
            } else {
                receiver_register
            };
            let return_pc = emit_call(
                &mut self.ops,
                &mut self.relocations,
                self.transitions,
                20,
                1,
                known_receiver,
                new_target,
                Some(count),
                CallTarget::Known {
                    entry_cell: plan.entry_cell,
                    function_id: plan.function_id,
                    receiver_ready: receiver_object,
                },
            );
            self.record_js_return(node, return_pc)?;
            if proven {
                self.emit_pop_actuals(bytes);
                return self.emit_call_completion(node);
            }
            dynasm!(self.ops ; .arch aarch64 ; b =>returned);
        }
        if matches!(plan, crate::call_linkage::CallPlan::Native) {
            crate::arm64::js_call::emit_native_kind_guard(&mut self.ops, 1, generic);

            let return_pc = emit_call(
                &mut self.ops,
                &mut self.relocations,
                self.transitions,
                20,
                1,
                receiver_register,
                new_target,
                Some(count),
                CallTarget::Native,
            );
            self.record_js_return(node, return_pc)?;
            dynasm!(self.ops ; .arch aarch64 ; b =>returned);
        }
        let generic_call = move |codegen: &mut Codegen<'a>| {
            dynasm!(codegen.ops ; .arch aarch64 ; =>generic);
            let return_pc = emit_call(
                &mut codegen.ops,
                &mut codegen.relocations,
                codegen.transitions,
                20,
                1,
                receiver_register,
                new_target,
                Some(count),
                CallTarget::Generic,
            );
            codegen.record_js_return(node, return_pc)
        };
        if matches!(plan, crate::call_linkage::CallPlan::Generic) {
            generic_call(self)?;
        } else {
            // A proved target makes the generic entry the cold path.
            self.defer(move |codegen| {
                generic_call(codegen)?;
                dynasm!(codegen.ops ; .arch aarch64 ; b =>returned);
                Ok(())
            });
        }
        dynasm!(self.ops ; .arch aarch64 ; =>returned);
        self.emit_pop_actuals(bytes);
        self.emit_call_completion(node)?;
        Ok(())
    }

    /// The call of `CallForward` `node`: the activation's actual arguments,
    /// in a span below `sp`, each mapped formal in `bindings` replaced by its
    /// current value; then the call with the activation's argument count.
    /// `temps` keep the old stack pointer and the actuals' source across the
    /// copy.
    fn emit_call_forward(
        &mut self,
        node: NodeId,
        plan: crate::call_linkage::CallPlan,
        bindings: &[u16],
        temps: [u8; 2],
        skip: u16,
    ) -> Result<(), Unsupported> {
        use crate::arm64::js_call::{
            CallTarget, emit_call, emit_pop_forwarded, emit_push_forwarded,
        };
        let overflow = self.eager_exit(node, DeoptReason::WrongValue);
        self.node_safepoint(node)?;
        let inputs = self.allocation.node(node).inputs.clone();
        let old_sp = temps[0];
        let sources: Vec<(u16, ForwardedBinding)> = bindings
            .iter()
            .zip(&inputs[2..])
            .map(|(&index, &location)| {
                let binding = match location {
                    Location::Gp(register) => ForwardedBinding::Register(register),
                    // Slots are addressed from the stack pointer the span
                    // moves.
                    Location::TaggedSlot(_) | Location::UntaggedSlot(_) => ForwardedBinding::Load {
                        base: old_sp,
                        offset: self.slots.offset(location) + self.sp_delta,
                    },
                    Location::Constant(constant) => {
                        ForwardedBinding::Immediate(self.constant_bits(constant).0)
                    }
                    Location::Fp(_) => unreachable!("a forwarded actual is tagged"),
                };
                (index, binding)
            })
            .collect();
        emit_push_forwarded(&mut self.ops, 21, temps, overflow, &sources, skip);
        let generic = self.ops.new_dynamic_label();
        let returned = self.ops.new_dynamic_label();
        if let crate::call_linkage::CallPlan::Bytecode(plan) = plan {
            let pc = self.graph.node(node).pc;
            self.emit_function_identity(plan.function_id, plan.callee_cell, pc, 1, generic);
            let return_pc = emit_call(
                &mut self.ops,
                &mut self.relocations,
                self.transitions,
                20,
                1,
                Some(2),
                None,
                None,
                CallTarget::Known {
                    entry_cell: plan.entry_cell,
                    function_id: plan.function_id,
                    receiver_ready: false,
                },
            );
            self.record_js_return(node, return_pc)?;
            dynasm!(self.ops ; .arch aarch64 ; b =>returned);
        }
        if matches!(plan, crate::call_linkage::CallPlan::Native) {
            crate::arm64::js_call::emit_native_kind_guard(&mut self.ops, 1, generic);

            let return_pc = emit_call(
                &mut self.ops,
                &mut self.relocations,
                self.transitions,
                20,
                1,
                Some(2),
                None,
                None,
                CallTarget::Native,
            );
            self.record_js_return(node, return_pc)?;
            dynasm!(self.ops ; .arch aarch64 ; b =>returned);
        }
        dynasm!(self.ops ; .arch aarch64 ; =>generic);
        let return_pc = emit_call(
            &mut self.ops,
            &mut self.relocations,
            self.transitions,
            20,
            1,
            Some(2),
            None,
            None,
            CallTarget::Generic,
        );
        self.record_js_return(node, return_pc)?;
        dynasm!(self.ops ; .arch aarch64 ; =>returned);
        emit_pop_forwarded(&mut self.ops, 21, skip);
        self.emit_call_completion(node)?;
        Ok(())
    }

    /// The call of `CallApplyArray` `node`: the callee in `x1` with the
    /// receiver in `x2` and the elements of its list as actual arguments,
    /// copied into a span of [`APPLY_ARRAY_MAX`] slots. Every proof about
    /// the list precedes the span: a list that is not a plain dense Array
    /// of at most that many present elements in tagged or packed numeric
    /// storage deopts before any effect.
    fn emit_call_apply_array(
        &mut self,
        node: NodeId,
        [list, base, count]: [u8; 3],
    ) -> Result<(), Unsupported> {
        use crate::arm64::js_call::{CallTarget, emit_call};
        use otter_vm::jit::JitArrayStorage;
        const SPAN_BYTES: u32 = super::ir::APPLY_ARRAY_MAX * 8;
        let storage = JitArrayStorage::current();
        let numeric = storage.numeric;
        let exit = self.eager_exit(node, DeoptReason::WrongValue);
        self.node_safepoint(node)?;
        let inputs = self.allocation.node(node).inputs.clone();
        match inputs[2] {
            Location::Gp(register) => {
                dynasm!(self.ops ; .arch aarch64 ; mov X(list), X(register));
            }
            slot @ (Location::TaggedSlot(_) | Location::UntaggedSlot(_)) => {
                self.load_slot_gp(list, slot);
            }
            Location::Constant(constant) => {
                let bits = self.constant_bits(constant).0;
                self.load_immediate(list, bits);
            }
            Location::Fp(_) => unreachable!("an apply list is tagged"),
        }
        let tagged = self.ops.new_dynamic_label();
        let scan = self.ops.new_dynamic_label();
        let push_tagged = self.ops.new_dynamic_label();
        let push_packed = self.ops.new_dynamic_label();
        let call = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch aarch64
            ; tst X(list), #0xfffe_0000_0000_0007
            ; b.ne =>exit
            ; cbz X(list), =>exit
            ; ldrb w16, [X(list)]
            ; cmp w16, u32::from(storage.type_tag)
            ; b.ne =>exit
            ; ldrb w16, [X(list), storage.own_guard_byte]
            ; cbnz w16, =>exit
            // Every element below the length is in the dense prefix.
            ; ldr W(count), [X(list), storage.length_byte]
            ; ldr w16, [X(list), storage.logical_length_byte]
            ; cmp w16, W(count)
            ; b.ne =>exit
            ; cmp WSP(count), super::ir::APPLY_ARRAY_MAX
            ; b.hi =>exit
            ; ldr X(base), [X(list), storage.base_byte]
            ; ldrb w16, [X(list), numeric.kind_byte]
            ; cmp w16, u32::from(storage.tagged_kind)
            ; b.eq =>tagged
            ; cmp w16, u32::from(numeric.packed_kind)
            ; b.ne =>exit
            ; b =>push_packed
            // A hole reads through the prototype chain.
            ; =>tagged
            ; mov w17, W(count)
        );
        self.load_immediate(list, VALUE_HOLE);
        dynasm!(self.ops
            ; .arch aarch64
            ; =>scan
            ; cbz w17, =>push_tagged
            ; sub w17, w17, #1
            ; ldr x16, [X(base), x17, lsl #3]
            ; cmp x16, X(list)
            ; b.eq =>exit
            ; b =>scan
        );
        // Each arm reserves the span past the stack limit check, before which
        // nothing has an effect, then copies the elements; `list` is the
        // copy's index.
        for (arm, packed) in [(push_tagged, false), (push_packed, true)] {
            let copy = self.ops.new_dynamic_label();
            dynasm!(self.ops
                ; .arch aarch64
                ; =>arm
                ; mov x17, sp
                ; sub x16, x17, SPAN_BYTES
                ; ldr x17, [x20, crate::entry::NATIVE_STACK_LIMIT_OFFSET]
                ; cmp x16, x17
                ; b.lo =>exit
                ; mov sp, x16
                ; mov W(list), wzr
                ; =>copy
                ; cmp W(list), W(count)
                ; b.hs =>call
            );
            if packed {
                dynasm!(self.ops ; .arch aarch64 ; ldr d31, [X(base), X(list), lsl #3]);
                self.emit_box_float64(31, 16);
            } else {
                dynasm!(self.ops ; .arch aarch64 ; ldr x16, [X(base), X(list), lsl #3]);
            }
            dynasm!(self.ops
                ; .arch aarch64
                ; str x16, [sp, X(list), lsl #3]
                ; add WSP(list), WSP(list), #1
                ; b =>copy
            );
        }
        dynasm!(self.ops ; .arch aarch64 ; =>call ; mov w4, W(count));
        let return_pc = emit_call(
            &mut self.ops,
            &mut self.relocations,
            self.transitions,
            20,
            1,
            Some(2),
            None,
            None,
            CallTarget::Generic,
        );
        self.record_js_return(node, return_pc)?;
        dynasm!(self.ops ; .arch aarch64 ; add sp, sp, SPAN_BYTES);
        self.emit_call_completion(node)
    }

    /// Route the completion of the JavaScript call `node` made: success
    /// leaves the result in `x0`; a staged request is entered in its place;
    /// a throw or a parked error goes where `node` throws to.
    fn emit_call_completion(&mut self, node: NodeId) -> Result<(), Unsupported> {
        let (threw, committed_throw) = self.throw_targets(node);
        // A callee's Fatal is final: no handler may observe it and its parked
        // error must not be projected into an exception again.
        let fatal = self.fatal;
        let abrupt = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch aarch64 ; cbnz x1, =>abrupt ; =>done);
        // Every status but success leaves the hot path: a callee that retired
        // itself for a tail call it staged is entered in its place, anything
        // else is routed to its handler.
        self.defer(move |codegen| {
            codegen.emit_abrupt_completion(node, abrupt, done, (threw, committed_throw, fatal))
        });
        Ok(())
    }

    /// The out-of-line part of a call's completion from `abrupt`, with a
    /// nonzero status in `x1`: staged tail calls until one completes, then
    /// success back to `done` or the status's handler.
    fn emit_abrupt_completion(
        &mut self,
        node: NodeId,
        abrupt: DynamicLabel,
        done: DynamicLabel,
        (threw, committed_throw, fatal): (DynamicLabel, DynamicLabel, DynamicLabel),
    ) -> Result<(), Unsupported> {
        let threw = self.cond_target(threw);
        let committed_throw = self.cond_target(committed_throw);
        let fatal = self.cond_target(fatal);
        let error = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch aarch64
            ; =>abrupt
            ; cmp x1, abi::NativeResultStatus::Continue as u32
            ; b.ne =>error
        );
        let return_pc = crate::arm64::js_call::emit_enter_staged(
            &mut self.ops,
            &mut self.relocations,
            self.transitions,
            20,
        );
        self.record_js_return(node, return_pc)?;
        dynasm!(self.ops
            ; .arch aarch64
            ; cbnz x1, =>abrupt
            ; b =>done
            ; =>error
        );
        self.stamp_node_safepoint(node)?;
        self.load_word32(16, self.graph.outer_pc(node));
        dynasm!(self.ops ; .arch aarch64 ; str w16,[x21,crate::entry::NATIVE_FRAME_PC_OFFSET]);
        dynasm!(self.ops ; .arch aarch64
            ; cmp x1, abi::NativeResultStatus::Throw as u32
            ; b.eq =>committed_throw
            ; cmp x1, abi::NativeResultStatus::Fatal as u32
            ; b.eq =>fatal
            ; b =>threw
        );
        Ok(())
    }

    /// Reserve and fill only the actual arguments below `sp`.
    fn emit_push_actuals(&mut self, arguments: &[Location]) -> Result<u32, Unsupported> {
        let bytes = crate::call_linkage::pushed_argument_bytes(arguments.len())?;
        if bytes == 0 {
            return Ok(0);
        }
        if bytes == 16 {
            // One or two words: one pre-indexed store reserves and fills.
            let word = |codegen: &mut Self, index: usize, scratch: u8| -> u8 {
                match arguments[index] {
                    Location::Gp(register) => register,
                    location => {
                        codegen.emit_move(location, Location::Gp(scratch));
                        scratch
                    }
                }
            };
            let first = word(self, 0, 16);
            if arguments.len() == 2 {
                let second = word(self, 1, 17);
                dynasm!(self.ops ; .arch aarch64 ; stp X(first), X(second), [sp, #-16]!);
            } else {
                dynasm!(self.ops ; .arch aarch64 ; str X(first), [sp, #-16]!);
            }
            self.sp_delta += bytes;
            return Ok(bytes);
        }
        dynasm!(self.ops ; .arch aarch64 ; sub sp, sp, bytes);
        self.sp_delta += bytes;
        for (index, &location) in arguments.iter().enumerate() {
            self.emit_move(location, Location::Gp(16));
            let offset = (index * 8) as u32;
            dynasm!(self.ops ; .arch aarch64 ; str x16, [sp, offset]);
        }
        Ok(bytes)
    }

    /// Release a span [`Self::emit_push_actuals`] reserved.
    fn emit_pop_actuals(&mut self, bytes: u32) {
        if bytes != 0 {
            dynasm!(self.ops ; .arch aarch64 ; add sp, sp, bytes);
            self.sp_delta -= bytes;
        }
    }

    /// Where a throw at `node` goes: the shared throw paths, or, inside a
    /// region the frame may catch, paths that first rebuild the interpreter
    /// frame so the interpreter enters the handler. The first label takes a
    /// parked error, the second an exception in `x0`.
    fn throw_targets(&mut self, node: NodeId) -> (DynamicLabel, DynamicLabel) {
        if self.in_exception_region(self.graph.outer_pc(node)) {
            let index = self.exit_index(node, ExitReason::RuntimeTransition, ExitAction::Resume);
            let threw = self.ops.new_dynamic_label();
            let committed_throw = self.ops.new_dynamic_label();
            let shared_threw = self.threw;
            let shared_committed = self.committed_throw;
            let materialize = self.materialize;
            let scratch = self.slots.exception_scratch();
            self.deferred
                .push(Box::new(move |codegen: &mut Codegen<'a>| {
                    dynasm!(codegen.ops
                        ; .arch aarch64
                        ; =>threw
                        ; movz w17, index
                        ; bl =>materialize
                        ; b =>shared_threw
                        ; =>committed_throw
                    );
                    codegen.store_slot_gp(0, scratch);
                    dynasm!(codegen.ops ; .arch aarch64 ; movz w17, index ; bl =>materialize);
                    codegen.load_slot_gp(0, scratch);
                    dynasm!(codegen.ops ; .arch aarch64 ; b =>shared_committed);
                }));
            (threw, committed_throw)
        } else {
            (self.threw, self.committed_throw)
        }
    }

    fn emit_generic(
        &mut self,
        node: NodeId,
        pc: u32,
        registers: &[u16],
    ) -> Result<(), Unsupported> {
        debug_assert_eq!(
            self.graph.node(node).origin,
            0,
            "validated baseline window/source owner"
        );
        debug_assert_eq!(
            pc,
            self.graph.outer_pc(node),
            "Generic physical source is outermost"
        );
        let call_safepoint = self.node_safepoint(node)?;
        let inputs = self.allocation.node(node).inputs.clone();
        for (&register, &location) in registers.iter().zip(&inputs) {
            let offset = u32::from(register) * 8;
            let source = match location {
                Location::Gp(source) => source,
                other => {
                    self.emit_move(other, Location::Gp(16));
                    16
                }
            };
            if offset <= 32760 {
                dynasm!(self.ops ; .arch aarch64 ; str X(source), [x19, offset]);
            } else {
                self.load_immediate(17, u64::from(offset));
                dynasm!(self.ops ; .arch aarch64 ; str X(source), [x19, x17]);
            }
        }
        let (threw, committed_throw) = self.throw_targets(node);
        let exit = |codegen: &mut Self, reason: ExitReason, action: ExitAction| {
            codegen.typed_exit(node, reason, action)
        };
        let runtime_transition = exit(self, ExitReason::RuntimeTransition, ExitAction::Resume);
        // The baseline operation branches to these conditionally.
        let threw = self.cond_target(threw);
        let committed_throw = self.cond_target(committed_throw);
        let (returned, propagate, fatal) = (self.returned, self.propagate, self.fatal);
        let returned = self.cond_target(returned);
        let propagate = self.cond_target(propagate);
        let fatal = self.cond_target(fatal);
        let exits = crate::template::operation::OperationExits {
            type_mismatch_exit: exit(self, ExitReason::TypeMismatch, ExitAction::Recompile),
            identity_guard_exit: exit(self, ExitReason::IdentityGuard, ExitAction::Recompile),
            allocation_miss_exit: exit(self, ExitReason::AllocationMiss, ExitAction::Resume),
            unsupported_exit: exit(
                self,
                ExitReason::UnsupportedOperation,
                ExitAction::Recompile,
            ),
            runtime_transition_exit: runtime_transition,
            backedge_relink_exit: exit(self, ExitReason::Interrupt, ExitAction::Resume),
            bail: runtime_transition,
            returned,
            committed_throw,
            threw,
            propagate_throw: propagate,
            fatal,
        };
        let positions = self.plan_index.positions(pc);
        let labels = std::collections::BTreeMap::new();
        let mut numeric_slow_paths = Vec::new();
        let mut coercion_slow_paths = Vec::new();
        // Values live across the operation sit in this body's tagged homes,
        // not in the register window, so an allocating stub call inside it
        // publishes the boundary's record over the homes — the record the
        // frame is stamped with — rather than the operation's window record.
        let alloc_roots = crate::template::operation::AllocRoots::Optimized {
            safepoint: self.helper_safepoint(node)?,
            tagged_slots: u16::try_from(self.slots.tagged)
                .map_err(|_| Unsupported::OperandShape("graph tagged home count"))?,
        };
        for position in positions {
            let operation = self.plan.instructions[position].op;
            self.stamp_node_safepoint(node)?;
            if !crate::template::operation_is_js_call(operation) {
                self.load_word32(16, self.graph.outer_pc(node));
                dynasm!(self.ops ; .arch aarch64 ; str w16,[x21,crate::entry::NATIVE_FRAME_PC_OFFSET]);
            }

            crate::template::arm64::emit_operation(
                crate::template::arm64::OperationContext {
                    ops: &mut self.ops,
                    relocations: &mut self.relocations,
                    return_sites: &mut self.return_sites,
                    call_safepoint,
                    alloc_roots,
                    transitions: self.transitions,
                    view: self.view,
                    plan: self.plan,
                    spliced_functions: &mut self.spliced_functions,
                    labels: &labels,
                    exits,
                    poll_entry: self.transitions.entry(abi::STUB_JIT_BACKEDGE_POLL),
                    far_branches: true,
                    shared_property: self.routines,
                    numeric_slow_paths: &mut numeric_slow_paths,
                    coercion_slow_paths: &mut coercion_slow_paths,
                    direct_call_events: &mut self.no_direct_call_events,
                    code_map: &mut self.no_code_map,
                    saved_pairs: self.spill.saved_pairs,
                },
                &self.plan.instructions[position],
                false,
            )?;
        }
        if !numeric_slow_paths.is_empty() || !coercion_slow_paths.is_empty() {
            let fatal = self.cond_target(self.fatal);
            let transitions = self.transitions;
            self.deferred
                .push(Box::new(move |codegen: &mut Codegen<'a>| {
                    crate::template::arm64::arith::emit_numeric_slow_paths(
                        &mut codegen.ops,
                        &mut codegen.relocations,
                        transitions,
                        numeric_slow_paths,
                        threw,
                        fatal,
                    );
                    crate::template::arm64::arith::emit_coercion_slow_paths(
                        &mut codegen.ops,
                        &mut codegen.relocations,
                        transitions,
                        coercion_slow_paths,
                        threw,
                        fatal,
                    );
                }));
        }
        Ok(())
    }

    /// An exit recipe for `node`'s eager state that no branch leaves
    /// through: the frame is rebuilt and the code continues.
    /// An exit a continuation materializes with `bl`, after the runtime ran:
    /// its recipe reads homes and constants only.
    fn exit_index(&mut self, node: NodeId, reason: ExitReason, action: ExitAction) -> u32 {
        debug_assert!(
            self.allocation
                .node(node)
                .eager
                .iter()
                .all(|location| !matches!(location, Location::Gp(_) | Location::Fp(_))),
            "a materialized exit reads homes and constants"
        );
        let label = self.ops.new_dynamic_label();
        self.exits.push(ExitSite {
            label,
            node,
            lazy: false,
            reason,
            action,
        });
        (self.exits.len() - 1) as u32
    }

    // ------------------------------------------------------------------
    // Control
    // ------------------------------------------------------------------

    fn edge_moves(&self, from: BlockId, to: BlockId) -> Vec<Move> {
        super::emission::edge_moves(self.allocation, from, to)
    }

    fn emit_jump(&mut self, from: BlockId, to: BlockId, next: Option<BlockId>) {
        self.maybe_island();
        let moves = self.edge_moves(from, to);
        self.emit_parallel_moves(moves);
        let to = self.forwarded(to);
        if next != Some(to) {
            let label = self.labels[&to];
            dynasm!(self.ops ; .arch aarch64 ; b =>label);
        }
    }

    /// The block control reaching `block` really continues in: past every
    /// block that only jumps on, with no phi, node or move of its own.
    fn forwarded(&self, block: BlockId) -> BlockId {
        super::emission::forwarded(self.graph, self.allocation, block)
    }

    /// The successor labels of the truthiness branch `control`, as its own
    /// emission would name them.
    fn branch_sink(&self, control: NodeId, next: Option<BlockId>) -> BooleanSink {
        let Kind::Branch {
            if_true, if_false, ..
        } = self.graph.node(control).kind
        else {
            unreachable!("a fused producer answers a branch");
        };
        let (if_true, if_false) = if self.far {
            (if_true, if_false)
        } else {
            (self.forwarded(if_true), self.forwarded(if_false))
        };
        BooleanSink {
            if_true: self.labels[&if_true],
            if_false: self.labels[&if_false],
            next: next.map(|block| self.labels[&block]),
        }
    }

    /// Branch on a single bit, using the same fallthrough and veneer layout
    /// as other boolean branches. An out-of-range near branch retries far emission.
    fn emit_bit_branch(&mut self, input: u8, bit: u8, set_is_true: bool, sink: BooleanSink) {
        let condition = if set_is_true {
            Condition::NotEqual
        } else {
            Condition::Equal
        };
        let (condition, target, otherwise) = sink.conditional(condition);
        let target = self.cond_target(target);
        let bit = u32::from(bit);
        if condition == Condition::NotEqual {
            dynasm!(self.ops ; .arch aarch64 ; tbnz W(input), bit, =>target);
        } else {
            dynasm!(self.ops ; .arch aarch64 ; tbz W(input), bit, =>target);
        }
        if let Some(otherwise) = otherwise {
            dynasm!(self.ops ; .arch aarch64 ; b =>otherwise);
        }
    }

    /// Test flags for a fused two-way predicate, preserving layout fallthrough.
    fn emit_sink_condition(&mut self, condition: Condition) {
        let Some(sink) = self.sink else { return };
        let (condition, target, otherwise) = sink.conditional(condition);
        let target = self.cond_target(target);
        self.emit_branch_condition(condition, false, target);
        if let Some(otherwise) = otherwise {
            dynasm!(self.ops ; .arch aarch64 ; b =>otherwise);
        }
    }

    /// Bind a producer's two answers, `yes` and `no`: fused, each jumps to
    /// its successor; otherwise each materializes its tagged boolean in
    /// `X(destination)` and continues at `done`.
    fn emit_boolean_outcomes(
        &mut self,
        [yes, no]: [DynamicLabel; 2],
        destination: u8,
        done: DynamicLabel,
    ) {
        if let Some(sink) = self.sink {
            dynasm!(self.ops
                ; .arch aarch64
                ; =>yes
                ; b =>sink.if_true
                ; =>no
                ; b =>sink.if_false
            );
        } else {
            dynasm!(self.ops ; .arch aarch64 ; =>yes);
            self.load_immediate(destination, VALUE_TRUE);
            dynasm!(self.ops ; .arch aarch64 ; b =>done ; =>no);
            self.load_immediate(destination, VALUE_FALSE);
            dynasm!(self.ops ; .arch aarch64 ; b =>done);
        }
    }

    /// A fused producer's answer computed into `X(value)` as a tagged
    /// boolean, delivered to its successors. Nothing when unfused.
    fn emit_sink_register(&mut self, value: u8) {
        if self.sink.is_some() {
            dynasm!(self.ops ; .arch aarch64 ; cmp XSP(value), VALUE_TRUE as u32);
            self.emit_sink_condition(Condition::Equal);
        }
    }

    fn emit_control(
        &mut self,
        block: BlockId,
        control: NodeId,
        next: Option<BlockId>,
    ) -> Result<(), Unsupported> {
        let data = self.graph.node(control);
        let allocation = self.allocation.node(control);
        match data.kind {
            Kind::Jump(target) => self.emit_jump(block, target, next),
            Kind::JumpLoop(target) => {
                self.emit_backedge_poll(control)?;
                self.maybe_island();
                let moves = self.edge_moves(block, target);
                self.emit_parallel_moves(moves);
                let label = self.labels[&target];
                dynasm!(self.ops ; .arch aarch64 ; b =>label);
            }
            Kind::Branch {
                kind,
                if_true,
                if_false,
            } => {
                // A far body keeps each conditional target next to its
                // branch: a forwarded block may lie past conditional reach.
                let (if_true, if_false) = if self.far {
                    (if_true, if_false)
                } else {
                    (self.forwarded(if_true), self.forwarded(if_false))
                };
                let false_label = self.labels[&if_false];
                let true_label = self.labels[&if_true];
                let true_target = self.cond_target(true_label);
                match kind {
                    BranchKind::BitSet(bit) => {
                        let sink = self.branch_sink(control, next);
                        self.emit_bit_branch(Self::gp(allocation.inputs[0]), bit, true, sink);
                        return Ok(());
                    }
                    BranchKind::Int32(condition) if next == Some(if_true) => {
                        // The true successor follows: leave for the false one.
                        let a = Self::gp(allocation.inputs[0]);
                        let operand = self.int32_operand(allocation.inputs[1]);
                        let false_target = self.cond_target(false_label);
                        self.emit_int32_compare(a, operand);
                        self.emit_branch_condition(condition.negate(), false, false_target);
                        return Ok(());
                    }
                    BranchKind::Int32(condition) => {
                        let a = Self::gp(allocation.inputs[0]);
                        let operand = self.int32_operand(allocation.inputs[1]);
                        self.emit_int32_compare(a, operand);
                        self.emit_branch_condition(condition, false, true_target);
                    }
                    // An equality whose true successor follows leaves for
                    // the false one on inequality.
                    BranchKind::TaggedEqual if next == Some(if_true) => {
                        let (a, b) = (
                            Self::gp(allocation.inputs[0]),
                            Self::gp(allocation.inputs[1]),
                        );
                        let false_target = self.cond_target(false_label);
                        dynasm!(self.ops ; .arch aarch64 ; cmp X(a), X(b) ; b.ne =>false_target);
                        return Ok(());
                    }
                    BranchKind::WordEqual(constant) if next == Some(if_true) => {
                        let a = Self::gp(allocation.inputs[0]);
                        let false_target = self.cond_target(false_label);
                        self.emit_word_compare(a, constant);
                        dynasm!(self.ops ; .arch aarch64 ; b.ne =>false_target);
                        return Ok(());
                    }
                    BranchKind::Truthy
                        if next == Some(if_true)
                            && self.graph.node(data.inputs[0]).kind.produces_boolean() =>
                    {
                        let a = Self::gp(allocation.inputs[0]);
                        let false_target = self.cond_target(false_label);
                        dynasm!(self.ops
                            ; .arch aarch64
                            ; cmp XSP(a), VALUE_TRUE as u32
                            ; b.ne =>false_target
                        );
                        return Ok(());
                    }
                    BranchKind::Float64(condition) => {
                        let (a, b) = (
                            Self::fp(allocation.inputs[0]),
                            Self::fp(allocation.inputs[1]),
                        );
                        dynasm!(self.ops ; .arch aarch64 ; fcmp D(a), D(b));
                        self.emit_branch_condition(condition, true, true_target);
                    }
                    BranchKind::Float64Truthy => {
                        // Zero compares equal and NaN unordered: both falsy.
                        let a = Self::fp(allocation.inputs[0]);
                        let false_target = self.cond_target(false_label);
                        dynasm!(self.ops
                            ; .arch aarch64
                            ; fcmp D(a), 0.0
                            ; b.eq =>false_target
                            ; b.vs =>false_target
                            ; b =>true_label
                        );
                    }
                    BranchKind::TaggedEqual => {
                        let (a, b) = (
                            Self::gp(allocation.inputs[0]),
                            Self::gp(allocation.inputs[1]),
                        );
                        dynasm!(self.ops ; .arch aarch64 ; cmp X(a), X(b) ; b.eq =>true_target);
                    }
                    BranchKind::WordEqual(constant) => {
                        let a = Self::gp(allocation.inputs[0]);
                        self.emit_word_compare(a, constant);
                        dynasm!(self.ops ; .arch aarch64 ; b.eq =>true_target);
                    }
                    BranchKind::Nullish => {
                        let input = Self::gp(allocation.inputs[0]);
                        let sink = self.branch_sink(control, next);
                        let (condition, target, otherwise) = sink.conditional(Condition::Equal);
                        let target = self.cond_target(target);
                        dynasm!(self.ops ; .arch aarch64
                            ; orr x16, X(input), tag::UNDEFINED_TAG
                            ; cmp x16, VALUE_UNDEFINED as u32);
                        self.emit_branch_condition(condition, false, target);
                        if let Some(otherwise) = otherwise {
                            dynasm!(self.ops ; .arch aarch64 ; b =>otherwise);
                        }
                        return Ok(());
                    }
                    BranchKind::Truthy
                        if self.graph.node(data.inputs[0]).kind.produces_boolean() =>
                    {
                        let a = Self::gp(allocation.inputs[0]);
                        dynasm!(self.ops
                            ; .arch aarch64
                            ; cmp XSP(a), VALUE_TRUE as u32
                            ; b.eq =>true_target
                        );
                    }
                    BranchKind::Truthy => {
                        let a = Self::gp(allocation.inputs[0]);
                        self.emit_truthy_branch(a, true_label, false_label);
                    }
                }
                if next != Some(if_false) {
                    dynasm!(self.ops ; .arch aarch64 ; b =>false_label);
                }
            }
            Kind::Return => {
                // In near code the return path follows the last block.
                let returned = self.returned;
                if next.is_some() || self.far {
                    dynasm!(self.ops ; .arch aarch64 ; b =>returned);
                }
            }
            Kind::Deopt(reason) => {
                let exit = self.eager_exit(control, reason);
                dynasm!(self.ops ; .arch aarch64 ; b =>exit);
            }
            ref other => return Err(Unsupported::OperandShape(node_name(other))),
        }
        Ok(())
    }

    /// Set the flags for `kind`'s condition over `operands`; answers the flag
    /// condition under which it holds.
    fn emit_select_test(
        &mut self,
        kind: BranchKind,
        operands: &[Location],
    ) -> Result<SelectCondition, Unsupported> {
        Ok(match kind {
            BranchKind::BitSet(bit) => {
                let input = Self::gp(operands[0]);
                dynasm!(self.ops ; .arch aarch64 ; tst W(input), 1u32 << bit);
                SelectCondition::Ne
            }
            BranchKind::Int32(condition) => {
                let a = Self::gp(operands[0]);
                let operand = self.int32_operand(operands[1]);
                self.emit_int32_compare(a, operand);
                SelectCondition::of(condition, false)
            }
            BranchKind::Float64(condition) => {
                let (a, b) = (Self::fp(operands[0]), Self::fp(operands[1]));
                dynasm!(self.ops ; .arch aarch64 ; fcmp D(a), D(b));
                SelectCondition::of(condition, true)
            }
            BranchKind::TaggedEqual => {
                let (a, b) = (Self::gp(operands[0]), Self::gp(operands[1]));
                dynasm!(self.ops ; .arch aarch64 ; cmp X(a), X(b));
                SelectCondition::Eq
            }
            BranchKind::WordEqual(constant) => {
                let a = Self::gp(operands[0]);
                self.load_immediate(16, u64::from(constant));
                dynasm!(self.ops ; .arch aarch64 ; cmp X(a), x16);
                SelectCondition::Eq
            }
            // A select tests only a boolean's truth.
            BranchKind::Truthy => {
                let a = Self::gp(operands[0]);
                dynasm!(self.ops ; .arch aarch64 ; cmp XSP(a), VALUE_TRUE as u32);
                SelectCondition::Eq
            }
            BranchKind::Float64Truthy | BranchKind::Nullish => {
                return Err(Unsupported::OperandShape("graph select test"));
            }
        })
    }

    /// `destination = condition ? picked : other` on the flags just set.
    fn emit_select(
        &mut self,
        condition: SelectCondition,
        float: bool,
        destination: Location,
        picked: Location,
        other: Location,
    ) {
        use SelectCondition as C;
        if float {
            let (d, a, b) = (Self::fp(destination), Self::fp(picked), Self::fp(other));
            match condition {
                C::Eq => dynasm!(self.ops ; .arch aarch64 ; fcsel D(d), D(a), D(b), eq),
                C::Ne => dynasm!(self.ops ; .arch aarch64 ; fcsel D(d), D(a), D(b), ne),
                C::Lt => dynasm!(self.ops ; .arch aarch64 ; fcsel D(d), D(a), D(b), lt),
                C::Le => dynasm!(self.ops ; .arch aarch64 ; fcsel D(d), D(a), D(b), le),
                C::Gt => dynasm!(self.ops ; .arch aarch64 ; fcsel D(d), D(a), D(b), gt),
                C::Ge => dynasm!(self.ops ; .arch aarch64 ; fcsel D(d), D(a), D(b), ge),
                C::Mi => dynasm!(self.ops ; .arch aarch64 ; fcsel D(d), D(a), D(b), mi),
                C::Ls => dynasm!(self.ops ; .arch aarch64 ; fcsel D(d), D(a), D(b), ls),
            }
        } else {
            let (d, a, b) = (Self::gp(destination), Self::gp(picked), Self::gp(other));
            match condition {
                C::Eq => dynasm!(self.ops ; .arch aarch64 ; csel X(d), X(a), X(b), eq),
                C::Ne => dynasm!(self.ops ; .arch aarch64 ; csel X(d), X(a), X(b), ne),
                C::Lt => dynasm!(self.ops ; .arch aarch64 ; csel X(d), X(a), X(b), lt),
                C::Le => dynasm!(self.ops ; .arch aarch64 ; csel X(d), X(a), X(b), le),
                C::Gt => dynasm!(self.ops ; .arch aarch64 ; csel X(d), X(a), X(b), gt),
                C::Ge => dynasm!(self.ops ; .arch aarch64 ; csel X(d), X(a), X(b), ge),
                C::Mi => dynasm!(self.ops ; .arch aarch64 ; csel X(d), X(a), X(b), mi),
                C::Ls => dynasm!(self.ops ; .arch aarch64 ; csel X(d), X(a), X(b), ls),
            }
        }
    }

    fn emit_branch_condition(&mut self, condition: Condition, float: bool, target: DynamicLabel) {
        match (condition, float) {
            (Condition::Equal, _) => dynasm!(self.ops ; .arch aarch64 ; b.eq =>target),
            (Condition::NotEqual, _) => dynasm!(self.ops ; .arch aarch64 ; b.ne =>target),
            (Condition::Less, false) => dynasm!(self.ops ; .arch aarch64 ; b.lt =>target),
            (Condition::Less, true) => dynasm!(self.ops ; .arch aarch64 ; b.mi =>target),
            (Condition::LessEqual, false) => dynasm!(self.ops ; .arch aarch64 ; b.le =>target),
            (Condition::LessEqual, true) => dynasm!(self.ops ; .arch aarch64 ; b.ls =>target),
            (Condition::Greater, _) => dynasm!(self.ops ; .arch aarch64 ; b.gt =>target),
            (Condition::GreaterEqual, _) => dynasm!(self.ops ; .arch aarch64 ; b.ge =>target),
        }
    }

    /// `X(destination)` = the tagged boolean `ToBoolean(X(value))`, negated
    /// for `!`: immediates, Numbers, strings and objects inline, native
    /// functions, BigInts and other immediates through the VM's leaf
    /// predicate with live registers saved.
    fn emit_to_boolean(&mut self, value: u8, destination: u8, negate: bool) {
        let truthy = self.ops.new_dynamic_label();
        let falsy = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        self.emit_truthiness(value, truthy, falsy);
        let (when_truthy, when_falsy) = if negate {
            (VALUE_FALSE, VALUE_TRUE)
        } else {
            (VALUE_TRUE, VALUE_FALSE)
        };
        dynasm!(self.ops ; .arch aarch64 ; =>truthy);
        self.load_immediate(destination, when_truthy);
        dynasm!(self.ops ; .arch aarch64 ; b =>done ; =>falsy);
        self.load_immediate(destination, when_falsy);
        dynasm!(self.ops ; .arch aarch64 ; =>done);
    }

    /// Branch on `ToBoolean(X(value))`: booleans, `null`, `undefined`, int32
    /// Numbers, ordinary objects, arrays and closures inline, every other
    /// value through the compiler's truthiness routine, which preserves
    /// every allocatable register.
    fn emit_truthy_branch(&mut self, value: u8, if_true: DynamicLabel, if_false: DynamicLabel) {
        let true_target = self.cond_target(if_true);
        let false_target = self.cond_target(if_false);
        self.emit_truthiness(value, true_target, false_target);
    }

    /// Compare a complete value word, encoding small constants directly.
    fn emit_word_compare(&mut self, value: u8, constant: u32) {
        if constant <= 0xfff {
            dynasm!(self.ops ; .arch aarch64 ; cmp XSP(value), constant);
        } else {
            self.load_immediate(16, u64::from(constant));
            dynasm!(self.ops ; .arch aarch64 ; cmp X(value), x16);
        }
    }

    /// Jump to `truthy` or `falsy` by `ToBoolean(X(value))`; both may be
    /// conditional-branch targets.
    fn emit_truthiness(&mut self, value: u8, truthy: DynamicLabel, falsy: DynamicLabel) {
        use truthy::TRUTHY_VALUE;
        dynasm!(self.ops
            ; .arch aarch64
            ; tst X(value), #0xfffe_0000_0000_0007
            ; b.ne >scalar
            ; cbz X(value), >routine
            ; ldrb w16, [X(value)]
            ; cmp w16, crate::entry::OBJECT_BODY_TYPE_TAG
            ; b.eq =>truthy
            ; cmp w16, u32::from(self.view.array_layout.type_tag)
            ; b.eq =>truthy
            ; cmp w16, u32::from(otter_vm::closure::JS_CLOSURE_BODY_TYPE_TAG)
            ; b.eq =>truthy
            ; b >routine
            ; scalar:
            ; cmp XSP(value), VALUE_TRUE as u32
            ; b.eq =>truthy
            ; cmp XSP(value), VALUE_FALSE as u32
            ; b.eq =>falsy
            ; orr x16, X(value), tag::UNDEFINED_TAG
            ; cmp x16, VALUE_UNDEFINED as u32
            ; b.eq =>falsy
        );
        self.load_immediate(16, NUMBER_TAG);
        dynasm!(self.ops
            ; .arch aarch64
            ; cmp X(value), x16
            ; b.lo >routine
            ; cmp WSP(value), #0
            ; b.eq =>falsy
            ; b =>truthy
            ; routine:
            ; mov X(TRUTHY_VALUE), X(value)
        );
        crate::template::arm64::shared_property::emit_call(
            &mut self.ops,
            &mut self.relocations,
            self.routines,
            crate::routines::Routine::Truthy,
        );
        dynasm!(self.ops
            ; .arch aarch64
            ; cbnz X(TRUTHY_VALUE), =>truthy
            ; b =>falsy
        );
    }

    /// The interrupt and work-budget poll of a loop back edge, before the
    /// edge's moves. The NoAlloc poll preserves exact-live registers through
    /// their canonical homes before returning or taking its cold exit.
    fn emit_backedge_poll(&mut self, control: NodeId) -> Result<(), Unsupported> {
        let slow = self.ops.new_dynamic_label();
        let resume = self.ops.new_dynamic_label();
        let fuel_cell = self.view.backedge_fuel_cell;
        // A loop whose countdown lives in a register tests it here; the
        // shared cell is read again after the poll re-armed it.
        let register_fuel = self
            .allocation
            .node(control)
            .inputs
            .first()
            .map(|&location| Self::gp(location));
        if let Some(fuel) = register_fuel {
            dynasm!(self.ops
                ; .arch aarch64
                ; cmp XSP(fuel), #0
                ; b.le =>slow
                ; =>resume
            );
        } else {
            crate::arm64::emit_load_backedge_fuel_cell(
                &mut self.ops,
                &mut self.relocations,
                16,
                fuel_cell,
            );
            dynasm!(self.ops
                ; .arch aarch64
                // An interrupt trip zeroes the countdown.
                ; ldr x17, [x16]
                ; subs x17, x17, #1
                ; str x17, [x16]
                ; b.le =>slow
                ; =>resume
            );
        }
        let live = self.allocation.live_homes(control);
        let header_pc = self
            .graph
            .node(control)
            .eager
            .map(|state| self.graph.frame_state(state).pc)
            .unwrap_or(0);
        let exit = self.typed_exit(control, ExitReason::Interrupt, ExitAction::Resume);
        let threw = if self.in_exception_region(header_pc) {
            let index = self.exit_index(control, ExitReason::RuntimeTransition, ExitAction::Resume);
            let threw = self.ops.new_dynamic_label();
            let shared = self.threw;
            let materialize = self.materialize;
            self.deferred
                .push(Box::new(move |codegen: &mut Codegen<'a>| {
                    dynasm!(codegen.ops
                        ; .arch aarch64
                        ; =>threw
                        ; movz w17, index
                        ; bl =>materialize
                        ; b =>shared
                    );
                }));
            threw
        } else {
            self.threw
        };
        let fatal = self.fatal;
        let poll = self.transitions.entry(abi::STUB_JIT_BACKEDGE_POLL);
        let poll_safepoint = self.helper_safepoint(control)?;
        self.deferred
            .push(Box::new(move |codegen: &mut Codegen<'a>| {
                let restore_resume = codegen.ops.new_dynamic_label();
                let restore_exit = codegen.ops.new_dynamic_label();
                let restore_threw = codegen.ops.new_dynamic_label();
                dynasm!(codegen.ops ; .arch aarch64 ; =>slow);
                for &(location, home) in live {
                    if !matches!(home, Location::Constant(_)) {
                        codegen.emit_move(location, home);
                    }
                }
                codegen.emit_stamp(poll_safepoint);
                codegen.load_immediate(16, u64::from(header_pc));
                dynasm!(codegen.ops
                    ; .arch aarch64
                    ; str w16, [x21, crate::entry::NATIVE_FRAME_PC_OFFSET]
                    ; mov x0, x20
                );
                emit_load_symbol_u64(
                    &mut codegen.ops,
                    &mut codegen.relocations,
                    16,
                    poll,
                    RelocationTarget::runtime_stub(abi::STUB_JIT_BACKEDGE_POLL),
                );
                dynasm!(codegen.ops
                    ; .arch aarch64
                    ; blr x16
                    ; cmp x0, NativeResultStatus::Success as u32
                    ; b.eq =>restore_resume
                    ; cmp x0, NativeResultStatus::Yield as u32
                    ; b.eq =>restore_resume
                    ; cmp x0, NativeResultStatus::Throw as u32
                    ; b.eq =>restore_threw
                    ; cmp x0, NativeResultStatus::SideExit as u32
                    ; b.eq =>restore_exit
                    ; b =>fatal
                );
                for (label, target) in [
                    (restore_resume, resume),
                    (restore_exit, exit),
                    (restore_threw, threw),
                ] {
                    dynasm!(codegen.ops ; .arch aarch64 ; =>label);
                    for &(location, home) in live {
                        codegen.emit_move(home, location);
                    }
                    if let Some(fuel) = register_fuel
                        && target == resume
                    {
                        crate::arm64::emit_load_backedge_fuel_cell(
                            &mut codegen.ops,
                            &mut codegen.relocations,
                            16,
                            fuel_cell,
                        );
                        dynasm!(codegen.ops ; .arch aarch64 ; ldr X(fuel), [x16]);
                    }
                    dynasm!(codegen.ops ; .arch aarch64 ; b =>target);
                }
            }));
        Ok(())
    }

    // ------------------------------------------------------------------
    // Exits
    // ------------------------------------------------------------------

    /// The return path, right after the body's last block.
    fn emit_return_path(&mut self) {
        let returned = self.returned;
        dynasm!(self.ops
            ; .arch aarch64
            ; =>returned
            ; movz x1, NativeResultStatus::Success as u32
        );
        crate::arm64::frame::emit_epilogue(&mut self.ops, self.activation, self.spill);
    }

    fn emit_exit_stubs(&mut self) {
        if self.far {
            self.emit_return_path();
        }
        let fatal = self.fatal;
        let activation = self.activation;
        let spill = self.spill;
        dynasm!(self.ops ; .arch aarch64 ; =>fatal);
        self.load_immediate(0, VALUE_UNDEFINED);
        dynasm!(self.ops ; .arch aarch64 ; movz x1, NativeResultStatus::Fatal as u32);
        crate::arm64::frame::emit_epilogue(&mut self.ops, activation, spill);
        self.emit_throw_handlers();
        self.emit_materialize();
        // The handlers above may name exits of their own.
        self.flush_segment();
        self.emit_deopt_handler();
    }

    /// Route a parked error (`threw`) or an exception value in `x0`
    /// (`committed_throw`): a handler of this frame resumes the interpreter
    /// at its entry, otherwise the exception leaves the frame.
    fn emit_throw_handlers(&mut self) {
        let (threw, committed, propagate) = (self.threw, self.committed_throw, self.propagate);
        let (fatal, side_exit) = (self.fatal, self.activation.side_exit);
        let (activation, spill) = (self.activation, self.spill);
        dynasm!(self.ops ; .arch aarch64 ; =>threw);
        // The body cannot resume: only the exception scratch stays rooted.
        self.emit_stamp(FIRST_SITE_SAFEPOINT);
        dynasm!(self.ops ; .arch aarch64 ; mov x0, x20);
        emit_load_symbol_u64(
            &mut self.ops,
            &mut self.relocations,
            16,
            self.transitions.entry(abi::STUB_JIT_FINISH_ERROR),
            RelocationTarget::runtime_stub(abi::STUB_JIT_FINISH_ERROR),
        );
        let dispatch = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch aarch64
            ; blr x16
            ; b =>dispatch
            ; =>committed
        );
        // A pure thrown heap value may exist only in x0. Root it in the
        // scratch, the only home the routing record names.
        self.store_slot_gp(0, self.slots.exception_scratch());
        self.emit_stamp(FIRST_SITE_SAFEPOINT);
        dynasm!(self.ops ; .arch aarch64 ; mov x1, x0 ; mov x0, x20);
        emit_load_symbol_u64(
            &mut self.ops,
            &mut self.relocations,
            16,
            self.transitions.entry(abi::STUB_JIT_ROUTE_THROW),
            RelocationTarget::runtime_stub(abi::STUB_JIT_ROUTE_THROW),
        );
        dynasm!(self.ops
            ; .arch aarch64
            ; blr x16
            ; =>dispatch
            ; cmp x1, NativeResultStatus::SideExit as u32
            ; b.eq =>side_exit
            ; cmp x1, NativeResultStatus::Throw as u32
            ; b.ne =>fatal
            ; =>propagate
            ; movz x1, NativeResultStatus::Throw as u32
        );
        crate::arm64::frame::emit_epilogue(&mut self.ops, activation, spill);
    }

    /// Rebuild the interpreter frame of the exit in `w17` and return to the
    /// caller (`bl`). Values live only in slots and constants at every user
    /// of this subroutine.
    fn emit_materialize(&mut self) {
        let materialize = self.materialize;
        let fatal = self.fatal;
        dynasm!(self.ops
            ; .arch aarch64
            ; =>materialize
            ; str x30, [sp, #-16]!
            ; mov w1, w17
        );
        crate::arm64::frame::emit_publish_deferred_frame(
            &mut self.ops,
            &mut self.relocations,
            self.entry_shape,
            self.spill,
        );
        crate::arm64::frame::emit_publish_lazy_window(
            &mut self.ops,
            self.view.code_block.register_count,
            self.spill.saved_pairs,
        );
        dynasm!(self.ops ; .arch aarch64 ; mov x0, x20);
        emit_load_symbol_u64(
            &mut self.ops,
            &mut self.relocations,
            2,
            self.deopt_runtime,
            RelocationTarget::DeoptRuntimeData,
        );
        dynasm!(self.ops
            ; .arch aarch64
            ; add x3, sp, #16
            ; mov x4, x19
            ; mov x5, xzr
        );
        emit_load_symbol_u64(
            &mut self.ops,
            &mut self.relocations,
            16,
            self.transitions
                .variadic_entry(abi::STUB_JIT_DEOPT_WRITEBACK),
            RelocationTarget::runtime_stub(abi::STUB_JIT_DEOPT_WRITEBACK),
        );
        dynasm!(self.ops
            ; .arch aarch64
            ; blr x16
            ; ldr x30, [sp], #16
            ; cmp x1, NativeResultStatus::SideExit as u32
            ; b.ne =>fatal
            ; ret
        );
    }

    /// The shared deopt handler saves every allocatable register in the
    /// register dump guard recipes name, rebuilds the interpreter frame from
    /// that dump, canonical homes and literals, then resumes its interpreter
    /// continuation. The exit index is in `w17`.
    fn emit_deopt_handler(&mut self) {
        let deopt = self.deopt;
        dynasm!(self.ops ; .arch aarch64 ; =>deopt ; sub sp, sp, DEOPT_DUMP_BYTES);
        emit_register_dump(&mut self.ops, super::registers::AARCH64.general, 0);
        emit_register_dump(
            &mut self.ops,
            super::registers::AARCH64.floating,
            otter_vm::deopt::DEOPT_FLOAT_REGISTER_BASE,
        );
        dynasm!(self.ops ; .arch aarch64 ; mov w1, w17);
        crate::arm64::frame::emit_publish_deferred_frame(
            &mut self.ops,
            &mut self.relocations,
            self.entry_shape,
            self.spill,
        );
        crate::arm64::frame::emit_publish_lazy_window(
            &mut self.ops,
            self.view.code_block.register_count,
            self.spill.saved_pairs,
        );
        dynasm!(self.ops ; .arch aarch64 ; mov x0, x20);
        emit_load_symbol_u64(
            &mut self.ops,
            &mut self.relocations,
            2,
            self.deopt_runtime,
            RelocationTarget::DeoptRuntimeData,
        );
        dynasm!(self.ops
            ; .arch aarch64
            ; add x3, sp, DEOPT_DUMP_BYTES
            ; mov x4, x19
            ; mov x5, sp
        );
        emit_load_symbol_u64(
            &mut self.ops,
            &mut self.relocations,
            16,
            self.transitions
                .variadic_entry(abi::STUB_JIT_DEOPT_WRITEBACK),
            RelocationTarget::runtime_stub(abi::STUB_JIT_DEOPT_WRITEBACK),
        );
        let side_exit = self.activation.side_exit;
        let activation = self.activation;
        let spill = self.spill;
        dynasm!(self.ops
            ; .arch aarch64
            ; blr x16
            ; add sp, sp, DEOPT_DUMP_BYTES
            ; cmp x1, NativeResultStatus::SideExit as u32
            ; b.eq =>side_exit
        );
        // An inline chain already completed, or the writeback failed.
        crate::arm64::frame::emit_epilogue(&mut self.ops, activation, spill);
    }
}

/// Bytes of the register dump the shared deopt handler saves below the
/// canonical homes.
const DEOPT_DUMP_BYTES: u32 = (otter_vm::deopt::DEOPT_REGISTER_DUMP_WORDS * 8) as u32;

/// Store `registers` at `[sp + 8 * (base + register)]`, pairing neighbours.
/// `base` zero dumps general registers, otherwise floating-point ones.
fn emit_register_dump(ops: &mut Assembler, registers: &[u8], base: u8) {
    let mut index = 0;
    while index < registers.len() {
        let register = registers[index];
        let offset = u32::from(base + register) * 8;
        let paired = registers.get(index + 1) == Some(&(register + 1));
        match (base, paired) {
            (0, true) => {
                dynasm!(ops ; .arch aarch64 ; stp X(register), X(register + 1), [sp, offset as i32])
            }
            (0, false) => dynasm!(ops ; .arch aarch64 ; str X(register), [sp, offset]),
            (_, true) => {
                dynasm!(ops ; .arch aarch64 ; stp D(register), D(register + 1), [sp, offset as i32])
            }
            (_, false) => dynasm!(ops ; .arch aarch64 ; str D(register), [sp, offset]),
        }
        index += if paired { 2 } else { 1 };
    }
}

fn node_name(kind: &Kind) -> &'static str {
    match kind {
        Kind::Generic { .. } => "graph Generic",
        _ => "graph node",
    }
}

#[cfg(test)]
#[path = "frame_region_tests.rs"]
mod frame_region_tests;

impl super::moves::Emitter for Codegen<'_> {
    fn move_value(&mut self, from: Location, to: Location) {
        self.emit_move(from, to);
    }

    fn park(&mut self, from: Location) {
        self.emit_park(from);
    }

    fn unpark(&mut self, to: Location) {
        self.emit_unpark(to);
    }
}

/// The float64 `bits` as an `fmov` immediate: `±(1 + m/16) × 2^e` with
/// `m` in 0..=15 and `e` in -3..=4.
fn fmov_immediate(bits: u64) -> Option<f64> {
    let value = f64::from_bits(bits);
    let exponent = ((bits >> 52) & 0x7ff) as i64 - 1023;
    let fraction = bits & ((1 << 52) - 1);
    ((-3..=4).contains(&exponent) && fraction & ((1 << 48) - 1) == 0).then_some(value)
}
