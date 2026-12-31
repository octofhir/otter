//! CacheIR projections for named loads on primitive Numbers.
//!
//! # Contents
//! - Mutator preparation of the Number prototype's ordinary chain.
//! - Own-data and whole-chain-absence programs captured by the compiler.
//!
//! # Invariants
//! - Every program proves the primitive Number tag and the active realm.
//! - The pinned prototype is read live behind its shape and descriptor proof.
//! - Absence additionally retains and checks the complete prototype-chain proof.
//! - Accessors and unprovable chains use the canonical committed load.
//!
//! # See also
//! - `super::jit_intrinsic_properties` — cell receiver projections.

use super::jit_bake::Baker;
use crate::jit::{JitCacheIrOp as Op, JitCacheIrProgram};
use crate::{Interpreter, object, property_atom::AtomizedPropertyKey};

impl Interpreter {
    /// Prepare the prototype chain whose read-only proof the compiler captures.
    pub(super) fn prepare_number_property_chain(&mut self) {
        let Some(mut prototype) = self.realm_intrinsics().number_prototype() else {
            return;
        };
        self.migrate_slow_to_fast(&mut prototype);
        if object::prototype_validity::chain_validity(prototype, &self.gc_heap).is_none() {
            let _ = self.prove_chain(|vm| vm.realm_intrinsics().number_prototype());
        }
    }
}

impl Baker<'_> {
    /// One noncollecting Number lookup program, or no speculation for this key.
    pub(super) fn number_property_program(
        &mut self,
        key: AtomizedPropertyKey<'_>,
    ) -> Option<JitCacheIrProgram> {
        let prototype = self.env.number_prototype?;
        let heap = &self.env.heap;
        if !object::supports_fast_property_ic(prototype, heap) {
            return None;
        }
        let shape = object::keyed_shape(prototype, heap);
        let own = object::lookup_own_atom(prototype, heap, key);
        let mut ops = vec![Op::LoadNumberPrototype {
            proto_offset: prototype.offset(),
            active_realm: self.env.active_realm_id,
        }];
        match (own.hit, own.lookup) {
            (Some(hit), object::PropertyLookup::Data { .. }) => {
                let field = object::field_location_at(prototype, heap, u32::from(hit.slot));
                ops.push(Op::GuardShape {
                    object: 1,
                    shape: self.bake_shape(shape)?,
                });
                ops.push(Op::GuardAtomSlot {
                    object: 1,
                    atom: key.atom().id().raw(),
                    field,
                    writable: false,
                });
                ops.push(Op::LoadField { object: 1, field });
            }
            (_, object::PropertyLookup::Absent) => {
                // Capture is mutator-owned. Baking only reads the proof that
                // preparation published, then verifies this key on its chain.
                let validity = object::prototype_validity::current_chain_validity(prototype, heap)?;
                let mut current = prototype;
                for depth in 0..object::PROTO_CHAIN_HARD_CAP {
                    if !object::supports_fast_property_ic(current, heap)
                        || !matches!(
                            object::lookup_own_atom(current, heap, key).lookup,
                            object::PropertyLookup::Absent
                        )
                    {
                        return None;
                    }
                    if object::prototype_value_in(current, heap).is_none() {
                        break;
                    }
                    if depth + 1 == object::PROTO_CHAIN_HARD_CAP {
                        return None;
                    }
                    current = object::prototype_in(current, heap)?;
                }
                ops.push(Op::GuardShape {
                    object: 1,
                    shape: self.bake_shape(shape)?,
                });
                ops.push(Op::GuardPrototypeValidity {
                    validity: self.bake_prototype_validity(&validity)?,
                });
                ops.push(Op::LoadUndefined);
            }
            _ => return None,
        }
        Some(JitCacheIrProgram {
            ops: ops.into_boxed_slice(),
        })
    }
}
