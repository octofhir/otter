//! Property operations on the current activation.
//!
//! # Contents
//! - Named loads, projected receivers and field transitions.
//! - Computed access, including dense elements, and property tests.
//!
//! # Invariants
//! - Each instruction reads the inputs before a hit can overwrite them.
//! - A miss keeps its original site, guard outcome and key through publication.
//! - No raw receiver survives a collecting lookup. A getter uses the reloaded
//!   receiver register, and the setter result belongs only to its scratch slot.
//!
//! # See also
//! [crate::property_dispatch] owns observable property semantics.
//! [super] owns the program counter and delivery of the completed operation.

#![forbid(unsafe_code)]

use super::{
    CodeBlockInstruction, CommittedValueError, Fatal, Interpreter, JavaScript, Op, OpRun, OpStep,
    Value, VmError,
};
use crate::element_feedback::LoadMiss;
use crate::property_cache::{NamedMiss, ProjectedSource};
use crate::property_dispatch::{IndexedSet, StoreSite};
use crate::property_ic::{LoadHit, NamedStore};

impl Interpreter {
    pub(super) fn op_load_property(
        &mut self,
        run: &mut OpRun<'_, '_>,
        view: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let (dst, base, name) = view.triple();
        let receiver = run.activation.frame().registers.cells()[base as usize].get();
        let slot = view.property_slot().ok_or(Fatal(VmError::InvalidOperand))?;
        let key = || {
            run.context
                .property_atom(name)
                .ok_or(Fatal(VmError::InvalidOperand))
        };
        let (hit, atom) = if run.jit_installed {
            let atom = key()?;
            (
                slot.probe_named_load(atom.name(), receiver, &self.gc_heap),
                Some(atom),
            )
        } else if let Some(object) = receiver.as_object() {
            (slot.cached_named_load(object, &self.gc_heap), None)
        } else {
            let atom = key()?;
            let length = slot.interpreter_length(receiver, &self.gc_heap, atom.name() == "length");
            (length.map(LoadHit::Value), Some(atom))
        };
        if let Some(hit) = hit {
            return run.finish_get(dst, base, view.instruction_pc, hit);
        }
        let atom = match atom {
            Some(atom) => atom,
            None => key()?,
        };
        let pending = if !receiver.is_object()
            && let Some(source) = ProjectedSource::select(self, receiver, atom)
        {
            if let Some(hit) = source.hit(self, slot) {
                slot.record_hit();
                return run.finish_get(dst, base, view.instruction_pc, hit);
            }
            NamedMiss::Projected(source)
        } else {
            NamedMiss::Plain
        };
        run.publish(view.instruction_pc);
        let outcome = self.resolve_named_load(
            run.activation.stack(),
            run.context,
            base,
            receiver,
            atom,
            slot,
            pending,
        )?;
        run.finish_get(dst, base, view.instruction_pc, outcome)
    }

    pub(super) fn op_load_element(
        &mut self,
        run: &mut OpRun<'_, '_>,
        view: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let (dst, base, key) = view.triple();
        let registers = run.activation.frame().registers.cells();
        let receiver = registers[base as usize].get();
        let key = registers[key as usize].get();
        let feedback = run
            .jit_installed
            .then_some(run.function)
            .and_then(|f| f.feedback_recorder_at(view.instruction_pc as usize));
        let miss = match self.probe_element_load(feedback, receiver, key) {
            Ok(value) => return run.write_result(dst, value),
            Err(miss) => miss,
        };
        let slot = view.property_slot();
        let miss = if let LoadMiss::Object(_) = miss {
            let object = receiver.as_object().ok_or(Fatal(VmError::InvalidOperand))?;
            let bound = slot.and_then(|s| s.bound_atom(self, object, key));
            if let (Some(slot), Some(_)) = (slot, bound)
                && let Some(hit) = slot.native().probe_load_hit(object, &self.gc_heap)
            {
                slot.record_hit();
                return run.finish_get(dst, base, view.instruction_pc, hit);
            }
            LoadMiss::Object(bound)
        } else {
            miss
        };
        run.publish(view.instruction_pc);
        let outcome = self.with_handle_scope(|vm, scope| {
            let owner = vm.scoped_value(scope, receiver);
            vm.resolve_element_load(
                run.activation.stack(),
                run.context,
                scope,
                owner,
                key,
                miss,
                slot,
            )
        })?;
        run.finish_get(dst, base, view.instruction_pc, outcome)
    }

    pub(super) fn op_store_element(
        &mut self,
        run: &mut OpRun<'_, '_>,
        view: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let (base, key, src) = view.triple();
        let registers = run.activation.frame().registers.cells();
        let receiver = registers[base as usize].get();
        let key = registers[key as usize].get();
        let value = registers[src as usize].get();
        let feedback = run
            .jit_installed
            .then_some(run.function)
            .and_then(|f| f.feedback_recorder_at(view.instruction_pc as usize));
        if let Some(cell) = feedback {
            cell.record_arith(value, value);
        }
        if let Err(miss) = self.probe_element_store(feedback, receiver, key, value) {
            let site = StoreSite::at(run.function, view);
            let inputs = IndexedSet {
                receiver,
                key,
                value,
            };
            if let Err(pending) = site.probe_miss(self, &inputs, miss) {
                run.publish(view.instruction_pc);
                self.finish_indexed_set(
                    run.activation.stack(),
                    run.context,
                    site,
                    inputs,
                    pending,
                )?;
            }
        }
        Ok(OpStep::Next)
    }

    pub(super) fn op_store_property(
        &mut self,
        run: &mut OpRun<'_, '_>,
        view: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let &[base, name, src, scratch] = view.wide::<4>().ok_or(Fatal(VmError::InvalidOperand))?;
        let slot = view.property_slot().ok_or(Fatal(VmError::InvalidOperand))?;
        let registers = run.activation.frame().registers.cells();
        let receiver = registers[base as usize].get();
        let value = registers[src as usize].get();
        let property = || {
            run.context
                .property_atom(name)
                .ok_or(Fatal(VmError::InvalidOperand))
        };
        let key = if let Some(object) = receiver.as_object() {
            let pending = slot.native().probe_store(object, &mut self.gc_heap, value);
            if matches!(pending, NamedStore::Complete) {
                return Ok(OpStep::Next);
            }
            let key = property()?;
            run.publish(view.instruction_pc);
            if pending
                .finish(object, &mut self.gc_heap, key, value)
                .map_err(|err| JavaScript(err.into()))?
            {
                return Ok(OpStep::Next);
            }
            key
        } else {
            let key = property()?;
            slot.record_attempt();
            if self.projected_store(slot, receiver, key, value) {
                return Ok(OpStep::Next);
            }
            run.publish(view.instruction_pc);
            key
        };
        let strict = view.op == Op::StorePropertyStrict || run.function.is_strict;
        if let Some(setter) = self.store_named_property(
            run.activation.stack(),
            run.context,
            receiver,
            key,
            value,
            slot,
            strict,
        )? {
            run.activation
                .stage_call(
                    setter,
                    otter_bytecode::wordcode::CallKind::Method(receiver),
                    scratch as u16,
                    otter_bytecode::wordcode::ArgumentRegisters::Words(&[src]),
                )
                .map_err(Fatal)?;
            return Ok(OpStep::Call);
        }
        Ok(OpStep::Next)
    }

    pub(super) fn op_has_property(
        &mut self,
        run: &mut OpRun<'_, '_>,
        view: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let (dst, left, right) = view.triple();
        let registers = run.activation.frame().registers.cells();
        let input = registers[left as usize].get();
        let value = if view.op == Op::HasNamedProperty {
            let slot = view.property_slot();
            let found = match slot.and_then(|s| s.probe_named_presence(input, &self.gc_heap)) {
                Some(present) => present,
                None => {
                    let key = run
                        .context
                        .property_atom(right)
                        .ok_or(Fatal(VmError::InvalidOperand))?;
                    run.publish(view.instruction_pc);
                    self.has_named_property_miss(
                        run.context,
                        run.activation.stack(),
                        input,
                        key,
                        slot,
                    )?
                }
            };
            Value::boolean(found)
        } else {
            let receiver = registers[right as usize].get();
            match self.probe_has_property(input, receiver) {
                Ok(found) => Value::boolean(found),
                Err(inherited) => {
                    run.publish(view.instruction_pc);
                    self.has_property_miss(
                        run.activation.stack(),
                        run.context,
                        input,
                        receiver,
                        inherited,
                    )?
                }
            }
        };
        run.write_result(dst, value)
    }
}
