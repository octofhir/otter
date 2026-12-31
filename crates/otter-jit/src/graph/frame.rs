//! Canonical Graph frame geometry and deoptimization recipes for every backend.
//!
//! # Contents
//! - [`SlotLayout`] places tagged homes, exception scratch and untagged homes.
//! - [`deopt_frames`] maps complete inline states to the VM's recovery frames.
//! - [`exit_reason`] selects the shared semantic exit and recovery action.
//! - [`allocation_exit_reason`] distinguishes receiver and value probe misses.
//! - [`allocation_fields`] resolves tagged inputs that survive a collecting miss.
//! - [`primitive_operands`] resolves boxed native inputs without a heap buffer.
//!
//! # Invariants
//! - Only initialized tagged words are collector roots; unboxed homes follow.
//! - Reconstruction reads canonical homes, constants, or the machine registers
//!   the shared exit handler saves in its register dump.
//! - A recipe lists only registers whose value is not the literal `undefined`;
//!   every other register resumes `undefined`.
//! - Byte offsets fit the signed VM recipe and the native frame's root indices.
//! - Backend encoders consume this geometry without owning a second frame map.
//! - Frame publication may be deferred only across emitted operations with no
//!   collecting, reentrant, throwing or loop-poll boundary. Eager exits publish
//!   the one reserved record before any runtime reconstruction.
//!
//! # See also
//! - [`super::regalloc`] for final physical homes and representation ownership.
//! - `otter_vm::deopt` for the one interpreter reconstruction contract.

use otter_vm::deopt::{
    DeoptFrame, DeoptFrameEntry, DeoptLocation, DeoptRepr, DeoptSlot, VirtualObject,
    VirtualObjectId,
};
use otter_vm::{
    native_abi::{self, ExitAction, ExitReason},
    value::tag::VALUE_UNDEFINED,
};

use super::ir::{DeoptReason, FrameStateId, Graph, Kind, NodeId, Repr};
use super::recipes::Event;
use super::regalloc::{Allocation, Location};
use crate::Unsupported;

/// Whether every emitted operation can execute without observing the frame
/// chain. The window and actual-cache consumers require a complete record;
/// loop backedges own a runtime poll independently of node call properties.
pub(crate) fn can_defer_frame(
    shape: crate::call_linkage::EntryShape,
    graph: &Graph,
    allocation: &Allocation,
) -> bool {
    shape.lazy_window
        && !shape.derived
        && graph.blocks.iter().all(|block| {
            block
                .phis
                .iter()
                .chain(&block.body)
                .chain(&block.control)
                .all(|&id| {
                    if allocation.node(id).skipped {
                        return true;
                    }
                    let kind = &graph.node(id).kind;
                    let properties = kind.properties();
                    !properties.call
                        && !properties.may_collect
                        && !properties.can_throw
                        && !properties.lazy_deopt
                        && !matches!(
                            kind,
                            Kind::JumpLoop(_)
                                | Kind::Generic { .. }
                                | Kind::LoadWindow(_)
                                | Kind::CheckArgumentsElided
                                | Kind::LoadActualArgument
                                | Kind::SelectArgument { .. }
                        )
                })
        })
}

/// Classify an emitted pre-effect probe by its operation, independently of the
/// source opcode: an ordinary `New` can allocate either a receiver or an Array.
pub(crate) fn allocation_exit_reason(kind: &Kind) -> ExitReason {
    match kind {
        Kind::NewReceiver(_) | Kind::MaterializeReceiver(_) => ExitReason::ReceiverAllocationMiss,
        // An operand the builtin's entry does not take: the recompile calls
        // the native instead of reducing again.
        Kind::NativeAllocLeaf(_) | Kind::StringCharCodeAt { .. } => ExitReason::TypeMismatch,
        _ => ExitReason::AllocationMiss,
    }
}

/// Frame-slot geometry shared by ordinary call and OSR entry.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SlotLayout {
    pub(crate) spill_tagged: u32,
    pub(crate) tagged: u32,
    pub(crate) untagged: u32,
}

impl SlotLayout {
    pub(crate) fn of(allocation: &Allocation) -> Result<Self, Unsupported> {
        let tagged = allocation
            .tagged_slots
            .checked_add(1)
            .ok_or(Unsupported::OperandShape(
                "graph spill region exceeds frame metadata",
            ))?;
        let layout = Self {
            spill_tagged: allocation.tagged_slots,
            tagged,
            untagged: allocation.untagged_slots,
        };
        layout.validate(0)?;
        Ok(layout)
    }

    /// Validate the whole reservation before emission or root publication.
    pub(crate) fn validate(self, register_count: u16) -> Result<(), Unsupported> {
        if self.tagged > u32::from(u16::MAX)
            || self
                .tagged
                .checked_add(self.untagged)
                .and_then(|words| words.checked_mul(8))
                .and_then(|bytes| {
                    bytes.checked_add(
                        31 + u32::from(register_count) * 8
                            + std::mem::size_of::<native_abi::Frame>() as u32,
                    )
                })
                .is_none_or(|bytes| bytes > i32::MAX as u32)
        {
            return Err(Unsupported::OperandShape(
                "graph spill region exceeds frame metadata",
            ));
        }
        Ok(())
    }

    /// Aligned canonical homes followed by the saved interpreter root words.
    pub(crate) fn bytes(self) -> u32 {
        ((self.tagged + self.untagged) * 8).next_multiple_of(16) + 16
    }

    pub(crate) fn offset(self, location: Location) -> u32 {
        match location {
            Location::TaggedSlot(index) => {
                debug_assert!(index < self.tagged);
                index * 8
            }
            Location::UntaggedSlot(index) => {
                debug_assert!(index < self.untagged);
                (self.tagged + index) * 8
            }
            _ => unreachable!("not a canonical frame slot"),
        }
    }

    pub(crate) fn exception_scratch(self) -> Location {
        Location::TaggedSlot(self.spill_tagged)
    }
}

/// A collecting allocation may reload these words after a refill. Its
/// inputs are always immutable constants or collector-updated tagged homes.
pub(super) fn allocation_fields(
    graph: &Graph,
    slots: SlotLayout,
    inputs: &[Location],
    sp_delta: u32,
) -> Result<smallvec::SmallVec<[crate::allocation::AllocationValue; 4]>, Unsupported> {
    use crate::allocation::AllocationValue;
    inputs
        .iter()
        .map(|&location| match location {
            Location::TaggedSlot(_) => Ok(AllocationValue::StackByte(
                slots.offset(location) + sp_delta,
            )),
            Location::Constant(id) => match graph.node(id).kind {
                Kind::ConstTagged(bits) => Ok(AllocationValue::Constant(bits)),
                _ => Err(Unsupported::OperandShape("allocation field must be tagged")),
            },
            _ => Err(Unsupported::OperandShape(
                "allocation field needs a canonical tagged home",
            )),
        })
        .collect()
}

/// Load an operation's collecting Probe operands from canonical homes.
/// Int32 arguments stay unboxed until the ABI call.
pub(crate) fn probe_operands<const N: usize>(
    graph: &Graph,
    allocation: &Allocation,
    slots: SlotLayout,
    inputs: [NodeId; N],
    sp_delta: u32,
) -> [crate::allocation::AllocationValue; N] {
    use crate::allocation::AllocationValue;
    inputs.map(|value| {
        let node = graph.node(value);
        let byte = || slots.offset(allocation.spill[&value]) + sp_delta;
        match node.kind {
            Kind::ConstTagged(bits) => AllocationValue::Constant(bits),
            Kind::ConstInt32(value) => {
                AllocationValue::Constant(otter_vm::Value::number_i32(value).to_bits())
            }
            _ => match node.repr {
                Repr::Int32 => AllocationValue::StackInt32(byte()),
                Repr::Tagged => AllocationValue::StackByte(byte()),
                _ => unreachable!("value ABI operand"),
            },
        }
    })
}

/// Boxed operands at their native instruction locations. A primitive Add
/// uses its first two operands here; its remaining inputs carry proofs.
pub(crate) fn primitive_operands<const N: usize>(
    graph: &Graph,
    allocation: &Allocation,
    slots: SlotLayout,
    node: NodeId,
    sp_delta: u32,
) -> Result<[crate::allocation::AllocationValue; N], Unsupported> {
    use crate::allocation::AllocationValue;

    let inputs = &allocation.node(node).inputs;
    let inputs = if N == 2
        && matches!(
            graph.node(node).kind,
            Kind::PrimitiveAdd { .. } | Kind::AppendArrayCharCodes
        ) {
        inputs.get(..2).unwrap_or_default()
    } else {
        inputs.as_slice()
    };
    if inputs.len() != N {
        return Err(Unsupported::OperandShape("primitive operand arity"));
    }
    let mut values = [AllocationValue::Constant(VALUE_UNDEFINED); N];
    for (value, &location) in values.iter_mut().zip(inputs) {
        *value = match location {
            Location::Gp(register) => AllocationValue::Register(register),
            Location::TaggedSlot(_) => {
                AllocationValue::StackByte(slots.offset(location) + sp_delta)
            }
            Location::Constant(node) => match graph.node(node).kind {
                Kind::ConstTagged(bits) => AllocationValue::Constant(bits),
                _ => return Err(Unsupported::OperandShape("primitive input must be tagged")),
            },
            _ => return Err(Unsupported::OperandShape("primitive input must be boxed")),
        };
    }
    Ok(values)
}

/// Lower the complete inline chain, outermost first, with values in
/// [`Graph::all_state_values`] order.
pub(crate) fn deopt_frames(
    graph: &Graph,
    slots: SlotLayout,
    state: FrameStateId,
    locations: &[Location],
) -> (Box<[DeoptFrame]>, Box<[VirtualObject<DeoptSlot>]>) {
    let mut locations = locations.iter().copied();
    let mut recipes = RecipeSlots::default();
    let mut slot = |value: NodeId| {
        recipes.slot(graph, value, |operand| {
            let location = locations.next().expect("a location per state value");
            deopt_slot(graph, slots, operand, location)
        })
    };
    let frames = graph
        .state_chain(state)
        .into_iter()
        .map(|state| {
            let data = graph.frame_state(state);
            let entry = data.caller.as_ref().map(|caller| DeoptFrameEntry {
                return_register: caller.return_register,
                this: slot(caller.this),
                closure: slot(caller.closure),
                new_target: slot(caller.new_target),
            });
            let arguments = data
                .caller
                .as_ref()
                .and_then(|caller| caller.arguments.as_ref())
                .map(|arguments| arguments.iter().map(|&value| slot(value)).collect());
            // Each value consumes its location in state order; a later write
            // to a register replaces an earlier one, and a literal `undefined`
            // is the window's resumption default, which the recipe omits.
            let undefined =
                DeoptSlot::physical(DeoptLocation::Literal(VALUE_UNDEFINED), DeoptRepr::Tagged);
            let mut registers = std::collections::BTreeMap::new();
            for &(register, value) in &data.registers {
                registers.insert(register, slot(value));
            }
            DeoptFrame {
                function_id: data.function_id,
                resume_pc: data.pc,
                byte_pc: data.byte_pc,
                entry,
                register_count: data.register_count,
                slots: registers
                    .into_iter()
                    .filter(|(_, slot)| *slot != undefined)
                    .collect(),
                arguments,
            }
        })
        .collect();
    assert!(
        locations.next().is_none(),
        "one canonical location per reconstruction value"
    );
    (frames, recipes.objects.into_boxed_slice())
}

/// One identity map spans all inline callers, arguments and registers.
/// Pending fields form a stack. Completing a recipe replaces its fields
/// with one reference to the newly assigned id.
#[derive(Default)]
struct RecipeSlots {
    ids: rustc_hash::FxHashMap<NodeId, Option<VirtualObjectId>>,
    objects: Vec<VirtualObject<DeoptSlot>>,
    fields: smallvec::SmallVec<[DeoptSlot; 4]>,
}

impl RecipeSlots {
    fn slot(
        &mut self,
        graph: &Graph,
        value: NodeId,
        mut physical: impl FnMut(NodeId) -> DeoptSlot,
    ) -> DeoptSlot {
        use std::collections::hash_map::Entry;

        if !graph.node(value).kind.is_virtual_recipe() {
            return physical(value);
        }
        graph
            .walk_recipe(value, |event| {
                match event {
                    Event::Enter(node) => match self.ids.entry(node) {
                        Entry::Vacant(entry) => {
                            entry.insert(None);
                        }
                        Entry::Occupied(entry) => {
                            let id = entry.get().expect("acyclic virtual object graph");
                            self.fields.push(DeoptSlot::virtual_object(id));
                            return Ok(false);
                        }
                    },
                    Event::Operand(id) => self.fields.push(physical(id)),
                    Event::Finish(node, kind, arity) => {
                        let id = VirtualObjectId(self.objects.len() as u32);
                        let fields = self.fields.drain(self.fields.len() - arity..).collect();
                        self.objects.push(VirtualObject { id, kind, fields });
                        self.ids.insert(node, Some(id));
                        self.fields.push(DeoptSlot::virtual_object(id));
                    }
                }
                Ok::<_, std::convert::Infallible>(true)
            })
            .unwrap();
        debug_assert_eq!(self.fields.len(), 1);
        self.fields.pop().expect("one slot per state value")
    }
}

fn deopt_slot(graph: &Graph, slots: SlotLayout, value: NodeId, location: Location) -> DeoptSlot {
    let repr = match graph.node(value).repr {
        Repr::Int32 => DeoptRepr::Int32,
        Repr::Float64 => DeoptRepr::Float64,
        _ => DeoptRepr::Tagged,
    };
    let location = match location {
        Location::Gp(register) => DeoptLocation::Register(register),
        Location::Fp(register) => {
            DeoptLocation::Register(otter_vm::deopt::DEOPT_FLOAT_REGISTER_BASE + register)
        }
        Location::TaggedSlot(_) | Location::UntaggedSlot(_) => {
            DeoptLocation::StackSlot(slots.offset(location) as i32)
        }
        Location::Constant(node) => match graph.node(node).kind {
            Kind::ConstTagged(bits) | Kind::ConstFloat64(bits) => DeoptLocation::Literal(bits),
            Kind::ConstInt32(int) => DeoptLocation::Literal(u64::from(int as u32)),
            _ => unreachable!("a constant"),
        },
    };
    DeoptSlot::physical(location, repr)
}

pub(crate) fn exit_reason(reason: DeoptReason) -> (ExitReason, ExitAction) {
    match reason {
        DeoptReason::WrongType => (ExitReason::TypeMismatch, ExitAction::Recompile),
        DeoptReason::WrongShape => (ExitReason::ShapeGuard, ExitAction::Recompile),
        DeoptReason::OwnDataMiss => (ExitReason::OwnDataMiss, ExitAction::Recompile),
        DeoptReason::WrongValue => (ExitReason::IdentityGuard, ExitAction::Recompile),
        DeoptReason::Overflow => (ExitReason::Int32Overflow, ExitAction::Recompile),
        DeoptReason::MinusZero => (ExitReason::NegativeZero, ExitAction::Recompile),
        DeoptReason::OutOfBounds => (ExitReason::BoundsGuard, ExitAction::Recompile),
        DeoptReason::InvalidIndex => (ExitReason::InvalidElementIndex, ExitAction::Recompile),
        DeoptReason::LostPrecision => (ExitReason::TypeMismatch, ExitAction::Recompile),
        DeoptReason::InsufficientFeedback => {
            (ExitReason::InsufficientFeedback, ExitAction::Recompile)
        }
        DeoptReason::Unsupported => (ExitReason::UnsupportedOperation, ExitAction::Resume),
        DeoptReason::DependencyChanged => (ExitReason::DependencyChanged, ExitAction::Recompile),
        DeoptReason::AllocationSiteDecided => {
            (ExitReason::AllocationSiteDecided, ExitAction::Recompile)
        }
    }
}
