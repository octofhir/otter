//! Symbolically relocate the live machine state at every collecting boundary.
//!
//! # Contents
//! - Canonical save and reload checks for out-of-line helpers and polls.
//! - Root selection for suspended callers and values needed only on exit.
//!
//! # Invariants
//! - No machine register survives a collecting call by itself. Tagged homes
//!   survive only through the published root set. Interior pointers expire
//!   even if their physical bits survive in an untagged slot.
//! - A slow-path save never initializes a home on the fast continuation.
//!
//! # See also
//! - [super::Machine] joins the resulting facts across control flow.
//! - [crate::graph::metadata] encodes the physical root bitmap.

use super::{Facts, Fault, Kind, Location, Machine, NodeId, Repr, ResultPolicy};
use otter_vm::native_abi::{RuntimeStubClass, STUB_JIT_BACKEDGE_POLL};

impl Machine<'_> {
    /// Unknown words are addresses until their producer proves otherwise.
    /// Follow phis iteratively so a loop cannot hide a derived pointer.
    fn survives_move(&self, id: NodeId) -> bool {
        if self.graph.node(id).repr != Repr::Word {
            return true;
        }
        let mut pending: smallvec::SmallVec<[NodeId; 4]> = smallvec::smallvec![id];
        let mut visited = rustc_hash::FxHashSet::default();
        while let Some(value) = pending.pop() {
            let data = self.graph.node(value);
            match data.kind {
                Kind::LoadReceiverShape
                | Kind::LoadElementsLength { .. }
                | Kind::ProbeTypedView(_)
                | Kind::CheckLoopTripCount { .. }
                | Kind::LoadBackedgeFuel
                | Kind::DecrementBackedgeFuel => {}
                Kind::Phi if visited.insert(value) => pending.extend_from_slice(&data.inputs),
                Kind::Phi => {}
                _ => return false,
            }
        }
        true
    }

    pub(super) fn collect(&self, facts: &mut Facts) -> Result<(), Fault> {
        let data = self.graph.node(self.node);
        let properties = data.kind.properties();
        if !properties.may_collect
            && !matches!(data.kind, Kind::JumpLoop(_))
            && (!properties.call || matches!(data.kind, Kind::NativeLeaf(_)))
        {
            return Ok(());
        }
        let roots = self
            .allocation
            .rooted_tagged_homes(self.node)
            .ok_or_else(|| self.fault("missing root plan", None))?;
        self.relocate(facts, roots)
    }

    pub(super) fn relocate(&self, facts: &mut Facts, roots: &[u32]) -> Result<(), Fault> {
        let a = self.allocation;
        let data = self.graph.node(self.node);
        let saves = a.live_homes(self.node);
        let mut slow = facts.clone();
        let code = a.node(self.node);
        for &(reg, home) in saves {
            let value = self
                .read(facts, reg)
                .ok_or_else(|| self.fault("empty saved register", Some(reg)))?;
            if !matches!(reg, Location::Gp(_) | Location::Fp(_))
                || (code.result == Some(reg)
                    && matches!(
                        data.kind
                            .constraints(data.inputs.len(), &self.contract)
                            .result,
                        ResultPolicy::FixedGp(_)
                    ))
            {
                return Err(self.fault("invalid saved register", Some(reg)));
            }
            if matches!(home, Location::Constant(_)) {
                self.require(facts, home, value)?;
            } else {
                if a.spill.get(&value) != Some(&home) {
                    return Err(self.fault("wrong save home", Some(home)));
                }
                self.write(&mut slow, home, value)?;
            }
        }
        let mut previous = None;
        for &slot in roots {
            let home = Location::TaggedSlot(slot);
            if slot >= a.tagged_slots || previous.is_some_and(|last| last >= slot) {
                return Err(self.fault("invalid tagged root", Some(home)));
            }
            previous = Some(slot);
            let value = self
                .read(&slow, home)
                .ok_or_else(|| self.fault("uninitialized root", Some(home)))?;
            if self.graph.node(value).repr != Repr::Tagged || a.spill.get(&value) != Some(&home) {
                return Err(self.fault("noncanonical root", Some(home)));
            }
        }
        // A poll saves through the same canonical homes, but its leaf ABI
        // cannot move the heap. Hoisted slab addresses survive that call.
        let leaf_poll = matches!(data.kind, Kind::JumpLoop(_))
            && STUB_JIT_BACKEDGE_POLL.class == RuntimeStubClass::LeafNoAlloc;
        slow.retain(|loc, value| match loc {
            Location::TaggedSlot(slot) => roots.binary_search(slot).is_ok(),
            Location::UntaggedSlot(_) => leaf_poll || self.survives_move(*value),
            _ => false,
        });
        for &(reg, home) in saves {
            let value = facts[&reg];
            self.require(&slow, home, value)?;
            self.write(&mut slow, reg, value)?;
        }
        facts.retain(|loc, value| slow.get(loc) == Some(value));
        Ok(())
    }
}
