//! Source attribution and collector metadata shared by Graph instruction encoders.
//!
//! # Contents
//! - Baseline operation indexing.
//! - Source-body lookup and complete inline frame chains at collecting sites.
//! - The exact intrinsic selected by a source Array global in `instanceof`.
//! - Shared validation that baseline Generic nodes own a physical window.
//! - Checked round trips from physical homes to collector bitmaps.
//! - [`SitePlan`]: exact per-boundary root records, interned by content.
//! - [`recipe_record`]: one record per deduplicated deopt recipe.
//!
//! # Invariants
//! - Every record roots exactly the tagged homes written for live values at
//!   its boundary ([`super::regalloc::Allocation::rooted_tagged_homes`]),
//!   plus the exception scratch the prologue zeroes. No home is ever cleared;
//!   a record never names a home its boundary did not write.
//! - The entry and throw-routing record roots only the exception scratch.
//! - Active outer C helpers carry no call PC; generated JS returns and inline
//!   helpers retain their source PC and inline frame chain.
//! - Site records descend from [`FIRST_SITE_SAFEPOINT`]; recipe records
//!   continue below them. Writeback publishes its exit's recipe record.
//! - Interning borrows the allocator's immutable boundary homes only during
//!   emission. Finalized records own their encoded spill maps.
//! - These compile-time plans never read native registers or moving heap cells.
//! - Backend instruction selection does not change source or collector identity.
//! - A Generic node belongs to the outer source: inlined bodies have no
//!   independent baseline window and are abandoned by the builder.
//!
//! # See also
//! - [`super::frame`] for canonical home geometry and recovery recipes.
//! - [`super::emission`] for finalized metadata ownership.

use std::sync::Arc;

use otter_vm::JitCompileSnapshot;
use otter_vm::deopt::{DeoptFrame, DeoptLocation};
use otter_vm::native_abi::{self as abi, SafepointRecord, SpillRoots};
use rustc_hash::FxHashMap;

use super::frame::SlotLayout;
use super::ir::{Graph, Kind, NodeId};
use super::regalloc::Allocation;
use crate::template::TemplatePlan;

/// The entry record and first descending id of this code object's own sites.
pub(crate) const FIRST_SITE_SAFEPOINT: abi::SafepointId = abi::NO_SAFEPOINT - 1;

pub(super) fn array_instanceof_cell(
    view: &JitCompileSnapshot,
    inlined: &[Arc<JitCompileSnapshot>],
    graph: &Graph,
    node: NodeId,
) -> Option<u64> {
    let target = graph.node(node).inputs[1];
    let Kind::LoadGlobalBinding(byte_pc) = graph.node(target).kind else {
        return None;
    };
    let proof = source_view(view, inlined, graph, target)
        .array_instanceof
        .as_ref()?;
    proof
        .global_reads
        .contains(&byte_pc)
        .then_some(proof.constructor_cell)
}

/// Reject an invalid baseline-window recipe before either encoder creates or
/// publishes executable code. An inline source needs its own activation,
/// which the builder preserves by abandoning that candidate.
pub(crate) fn validate_generic_sources(graph: &Graph) -> Result<(), crate::Unsupported> {
    if graph
        .nodes
        .iter()
        .any(|node| node.origin != 0 && matches!(node.kind, Kind::Generic { .. }))
    {
        return Err(crate::Unsupported::OperandShape(
            "inlined Generic has no baseline register window",
        ));
    }
    Ok(())
}

/// Dense ranges of baseline operations by canonical source PC. An immediate
/// bytecode can expand to two operations. Both remain in source order.
#[derive(Default)]
pub(crate) struct OperationIndex(Box<[usize]>);

impl OperationIndex {
    pub(crate) fn new(plan: &TemplatePlan, instruction_count: usize) -> Self {
        debug_assert!(plan.instructions.is_sorted_by_key(|operation| operation.pc));
        let mut offsets = vec![0; instruction_count + 1];
        for instruction in &plan.instructions {
            offsets[instruction.pc as usize + 1] += 1;
        }
        let mut end = 0;
        for offset in &mut offsets[1..] {
            end += *offset;
            *offset = end;
        }
        Self(offsets.into_boxed_slice())
    }

    pub(crate) fn positions(&self, pc: u32) -> std::ops::Range<usize> {
        let index = pc as usize;
        self.0
            .get(index..index + 2)
            .map_or(0..0, |offsets| offsets[0]..offsets[1])
    }
}

#[cfg(any(debug_assertions, test))]
fn exact_roots(bitmap: &SpillRoots, homes: &[u32], scratch: u32) -> bool {
    homes.iter().all(|&home| home < scratch)
        && bitmap
            .iter()
            .map(u32::from)
            .eq(homes.iter().copied().chain([scratch]))
}

fn spill_roots(homes: &[u32], scratch: u32) -> SpillRoots {
    let bitmap = SpillRoots::from_slots(
        homes
            .iter()
            .copied()
            .chain([scratch])
            .map(|slot| u16::try_from(slot).expect("validated tagged spill region")),
    );
    #[cfg(any(debug_assertions, test))]
    assert!(
        exact_roots(&bitmap, homes, scratch),
        "invalid spill bitmap for {homes:?} with exception scratch {scratch}"
    );
    bitmap
}

/// The entry and throw-routing record: only the zeroed exception scratch.
pub(crate) fn entry_safepoint(scratch: u32) -> SafepointRecord {
    SafepointRecord {
        id: FIRST_SITE_SAFEPOINT,
        frame_state: abi::NO_FRAME_STATE,
        spill_roots: spill_roots(&[], scratch),
        call_pc: abi::NO_CALL_PC,
        inline_frames: Box::default(),
    }
}

/// Interning key: `None` source for an active outer helper.
type SiteKey<'a> = (Option<(u16, u32)>, &'a [u32]);

/// Exact root records of one code object's collecting boundaries.
pub(crate) struct SitePlan<'a> {
    records: Vec<SafepointRecord>,
    ids: FxHashMap<SiteKey<'a>, abi::SafepointId>,
    scratch: u32,
    slots: SlotLayout,
}

impl<'a> SitePlan<'a> {
    pub(crate) fn new(slots: SlotLayout) -> Self {
        Self {
            records: vec![entry_safepoint(slots.spill_tagged)],
            ids: FxHashMap::default(),
            scratch: slots.spill_tagged,
            slots,
        }
    }

    pub(crate) fn into_records(self) -> Vec<SafepointRecord> {
        self.records
    }

    fn rooted(allocation: &'a Allocation, node: NodeId) -> Result<&'a [u32], crate::Unsupported> {
        allocation
            .rooted_tagged_homes(node)
            .ok_or(crate::Unsupported::OperandShape(
                "graph safepoint at a boundary without a root plan",
            ))
    }

    fn intern(
        &mut self,
        key: SiteKey<'a>,
        call_pc: u32,
        inline_frames: impl FnOnce() -> Box<[DeoptFrame]>,
    ) -> abi::SafepointId {
        if let Some(&id) = self.ids.get(&key) {
            return id;
        }
        let id = FIRST_SITE_SAFEPOINT - self.records.len() as abi::SafepointId;
        let spill_roots = spill_roots(key.1, self.scratch);
        self.records.push(SafepointRecord {
            id,
            frame_state: abi::NO_FRAME_STATE,
            spill_roots,
            call_pc,
            inline_frames: inline_frames(),
        });
        self.ids.insert(key, id);
        id
    }

    /// Collector identity for an active C helper: the exact boundary roots,
    /// with the outer source or the exact inline source.
    pub(crate) fn helper(
        &mut self,
        view: &JitCompileSnapshot,
        inline_views: &[Arc<JitCompileSnapshot>],
        graph: &Graph,
        allocation: &'a Allocation,
        node: NodeId,
    ) -> Result<abi::SafepointId, crate::Unsupported> {
        if graph.node(node).origin == 0 {
            let rooted = Self::rooted(allocation, node)?;
            Ok(self.intern((None, rooted), abi::NO_CALL_PC, Box::default))
        } else {
            self.source(view, inline_views, graph, allocation, node)
        }
    }

    /// Each JS return has source-bearing state, including outermost call sites.
    pub(crate) fn source(
        &mut self,
        view: &JitCompileSnapshot,
        inline_views: &[Arc<JitCompileSnapshot>],
        graph: &Graph,
        allocation: &'a Allocation,
        node: NodeId,
    ) -> Result<abi::SafepointId, crate::Unsupported> {
        let rooted = Self::rooted(allocation, node)?;
        let data = graph.node(node);
        let key = (Some((data.origin, data.pc)), rooted);
        let slots = self.slots;
        Ok(self.intern(key, graph.outer_pc(node), || {
            // A suspended JS call holds every value of its lazy state in a
            // home or as a constant: each inlined activation's binding and
            // actual arguments read from there.
            let described: Vec<DeoptFrame> = data
                .lazy
                .filter(|_| data.origin != 0)
                .map(|state| {
                    // A lazy state names no scalar-replaced object: escape
                    // analysis keeps every object such a state reads.
                    let (frames, virtual_objects) = super::frame::deopt_frames(
                        graph,
                        slots,
                        state,
                        allocation.lazy_locations(node),
                    );
                    debug_assert!(virtual_objects.is_empty());
                    frames.into_vec()
                })
                .unwrap_or_default();
            let mut frames = Vec::new();
            let mut origin = data.origin;
            let mut depth = described.len();
            let mut resume_pc = data.pc;
            let mut byte_pc = source_view(view, inline_views, graph, node)
                .instructions
                .get(data.pc as usize)
                .map_or(0, |instruction| instruction.byte_pc);
            while origin != 0 {
                let body = graph.inlined[usize::from(origin) - 1];
                depth = depth.saturating_sub(1);
                let activation = described
                    .get(depth)
                    .filter(|frame| frame.function_id == body.function_id);
                frames.push(DeoptFrame {
                    function_id: body.function_id,
                    resume_pc,
                    byte_pc,
                    entry: activation
                        .and_then(|frame| frame.entry)
                        .filter(|entry| readable(&entry.closure)),
                    register_count: 0,
                    slots: Box::new([]),
                    arguments: activation
                        .and_then(|frame| frame.arguments.clone())
                        .filter(|arguments| arguments.iter().all(readable)),
                });
                byte_pc = body.call_byte_pc;
                resume_pc = body.call_pc;
                origin = body.parent;
            }
            frames.reverse();
            frames.into_boxed_slice()
        }))
    }
}

/// Whether a suspended frame can read `slot` back: a home or a constant,
/// never a register the call clobbered or a scalar-replaced object.
fn readable(slot: &otter_vm::deopt::DeoptSlot) -> bool {
    matches!(
        slot.location,
        DeoptLocation::StackSlot(_) | DeoptLocation::Literal(_)
    )
}

/// The record of one deopt recipe: the recipe's tagged homes, which every
/// exit using it wrote with its cold moves, and the exception scratch.
/// Writeback publishes it before anything may collect.
pub(crate) fn recipe_record(
    id: abi::SafepointId,
    locations: &[super::regalloc::Location],
    scratch: u32,
) -> SafepointRecord {
    SafepointRecord {
        id,
        frame_state: abi::NO_FRAME_STATE,
        spill_roots: spill_roots(&Allocation::recipe_tagged_homes(locations), scratch),
        call_pc: abi::NO_CALL_PC,
        inline_frames: Box::default(),
    }
}

/// The one snapshot that owns this node's semantic source and realm.
pub(crate) fn source_view<'a>(
    view: &'a JitCompileSnapshot,
    inline_views: &'a [Arc<JitCompileSnapshot>],
    graph: &Graph,
    node: NodeId,
) -> &'a JitCompileSnapshot {
    match graph.node(node).origin {
        0 => view,
        origin => &inline_views[usize::from(origin) - 1],
    }
}

#[test]
fn collector_bitmap_covers_exactly_live_tagged_homes_and_exception_scratch() {
    let expected = [1, 63, 64, 128];
    let valid = |slots: &[u16]| {
        exact_roots(
            &SpillRoots::from_slots(slots.iter().copied()),
            &expected,
            129,
        )
    };
    assert!(valid(&[1, 63, 64, 128, 129]));
    assert!(!valid(&[1, 63, 128, 129]));
    assert!(!valid(&[1, 63, 64, 128]));
    assert!(!valid(&[1, 63, 64, 128, 129, 130]));
    assert!(!exact_roots(
        &SpillRoots::from_slots([1, 129]),
        &[1, 129],
        129
    ));
    assert!(exact_roots(&entry_safepoint(129).spill_roots, &[], 129));
}
