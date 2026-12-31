//! Source-owned intrinsic calls expressed as ordinary SSA operations.
//!
//! # Contents
//! - `Builder::emit_intrinsic_call` checks a held callable identity and lowers
//!   admitted fixed calls and constructions to the existing value/allocation IR.
//! - `tests` verifies evaluated operands, original source exits and nested splices.
//!
//! # Invariants
//! - Admission uses the shared intrinsic form policy and the current source realm.
//! - The callee is the evaluated SSA value; its guard precedes every effect and
//!   retains the eager call state, including ignored evaluated arguments.
//! - Allocation nodes keep their source's canonical root/reconstruction contract.
//! - Admitted allocation forms prove their exact physical body kind.
//! - Both apply forms use the loaded callable and share one guarded list call.
//!   The explicit method receiver is the target only for Function.prototype.apply.
//! - A refused proof or form leaves the existing native-kind call path intact.
//!
//! # See also
//! - `crate::intrinsic_calls` owns form admission for both generated tiers.
//! - `super::Builder::visit_call` owns the ordinary call and construct paths.
//! - `crate::graph::ir::Kind` owns allocation and conversion effects.

use otter_vm::{JitNativeCall, native_abi::ExitReason};

use crate::graph::ir::NodeId;

use super::{Builder, Instruction, Kind, Repr};
use crate::intrinsic_calls::{IntrinsicCallForm, proof_form};

impl Builder<'_> {
    /// Normalize already evaluated operands. Failure after the identity
    /// guard resumes the call with its loaded callable and all actuals.
    pub(super) fn emit_apply_value(
        &mut self,
        instruction: &Instruction,
        proof: otter_vm::JitIntrinsicCallProof,
        callee: NodeId,
        receiver: Option<NodeId>,
        arguments: &[u16],
    ) -> bool {
        use otter_vm::IntrinsicCallKind;
        if proof.identity_cell == 0
            || proof.realm_id != self.view.literal_allocations.realm_id
            || self.exited_for(ExitReason::IdentityGuard)
        {
            return false;
        }
        let (target, this, list) = match (proof.kind, receiver, arguments) {
            (IntrinsicCallKind::ReflectApply, _, &[target, this, list]) => {
                let value = self.read(target);
                (self.tagged(value), this, list)
            }
            (IntrinsicCallKind::FunctionApply, Some(target), &[this, list]) => (target, this, list),
            _ => return false,
        };
        self.add(
            Kind::CheckCellValue(proof.identity_cell),
            &[callee],
            Repr::None,
        );
        let [this, list] = [this, list].map(|register| {
            let value = self.read(register);
            self.tagged(value)
        });
        let inputs = [target, this, list];
        // An untouched literal or inlined rest list already has SSA operands.
        // The held cell proves apply, never the kind of the applied target.
        if let Some(values) = self.pristine_list_values(list) {
            self.emit_linked_receiver_call(
                target,
                this,
                &values,
                crate::call_linkage::CallPlan::Generic,
                Some(instruction.writes[0]),
            );
            return true;
        }
        let node = self.add(Kind::CallApplyArray { pc: self.pc }, &inputs, Repr::Tagged);
        let destination = instruction.writes[0];
        let lazy = self.lazy_state(Some((destination, node)));
        self.graph.node_mut(node).lazy = Some(lazy);
        self.write(destination, node);
        true
    }

    pub(super) fn emit_intrinsic_call(
        &mut self,
        instruction: &Instruction,
        callee: u16,
        arguments: &[u16],
        construct: bool,
    ) -> bool {
        let Some(&JitNativeCall::Intrinsic(proof)) =
            self.view.native_calls.get(&instruction.byte_pc)
        else {
            return false;
        };
        if self.exited_for(ExitReason::IdentityGuard) {
            return false;
        }
        if !construct && proof.kind == otter_vm::IntrinsicCallKind::ReflectApply {
            let callee = self.read(callee);
            let callee = self.tagged(callee);
            return self.emit_apply_value(instruction, proof, callee, None, arguments);
        }
        let Some(form) = proof_form(
            proof,
            self.view.literal_allocations.realm_id,
            construct,
            arguments.len(),
        ) else {
            return false;
        };
        let callee = self.read(callee);
        let callee = self.tagged(callee);
        self.add(
            Kind::CheckCellValue(proof.identity_cell),
            &[callee],
            Repr::None,
        );
        let result = match form {
            IntrinsicCallForm::ArrayEmpty | IntrinsicCallForm::ObjectEmpty => {
                let kind = if form == IntrinsicCallForm::ArrayEmpty {
                    Kind::NewArrayEmpty
                } else {
                    Kind::NewObject
                };
                let result = self.add(kind, &[], Repr::Tagged);
                if form == IntrinsicCallForm::ArrayEmpty {
                    self.prove_array_body(result);
                } else {
                    self.prove_ordinary_object(result);
                }
                result
            }
            IntrinsicCallForm::ArrayLength => {
                let value = self.read(arguments[0]);
                let value = self.tagged(value);
                let result = self.add(Kind::NewArrayWithLength, &[value], Repr::Tagged);
                self.prove_array_body(result);
                result
            }
            IntrinsicCallForm::Boolean => {
                if let Some(&register) = arguments.first() {
                    let value = self.read(register);
                    let value = self.tagged(value);
                    if self.graph.node(value).kind.produces_boolean() {
                        value
                    } else {
                        self.add(Kind::ToBoolean, &[value], Repr::Tagged)
                    }
                } else {
                    self.constant_tagged(otter_vm::Value::boolean(false).to_bits())
                }
            }
            IntrinsicCallForm::NumberZero => self.constant_int32(0),
        };
        self.write(instruction.writes[0], result);
        true
    }
}

#[cfg(test)]
#[path = "builder_intrinsic_call_tests.rs"]
mod tests;
