//! Commit noncollecting heap operations from register operands.
//!
//! # Contents
//! - Each heap probe consumes the fetched instruction and its overflow operands.
//! - Literals, contexts and callables read all inputs before committing the destination.
//! - Lexical snapshots use the creating activation, including local arrow bindings.
//! - Mutable lexical stores preserve the pre-RHS existence snapshot.
//! - An unmodified key guard permits direct data handlers without binding.
//! - Indexed hits commit before constructing the site and operands for a miss.
//!
//! # Invariants
//! - All captured and indexed borrows end before the first mutation. A read
//!   following a store must bind the current receiver and representation.
//! - A hit advances and charges once. A miss keeps the original PC and
//!   its operands in the activation until the driver publishes.
//! - On a miss the driver owns the remaining effect on the same frame.
//!
//! # See also
//! - [super::register_run] evaluates each fetched word.
//! - [crate::property_dispatch::SetMiss] and [crate::property_ic::NamedStore] own admission.

#![forbid(unsafe_code)]

use super::register_run::{Action, Block};
use crate::executable::CodeBlockInstruction;
use crate::property_ic::NamedStore;
use crate::{CodeBlock, Value};

impl<'a> Block<'a, '_> {
    #[inline(always)]
    pub(super) fn store_indexed(
        &mut self,
        view: CodeBlockInstruction<'a>,
        tier: Option<&CodeBlock>,
    ) -> Action<'a> {
        let vm = &mut *self.vm;
        let (base, key, src) = view.triple();
        let (Some(receiver), Some(key), Some(value)) = (
            self.registers.get(base as usize),
            self.registers.get(key as usize),
            self.registers.get(src as usize),
        ) else {
            return Action::InvalidOperand;
        };
        let (receiver, key, value) = (receiver.get(), key.get(), value.get());
        let feedback = tier.and_then(|f| f.feedback_recorder_at(view.instruction_pc as usize));
        if let Some(cell) = feedback {
            cell.record_arith(value, value);
        }
        let Err(miss) = vm.probe_element_store(feedback, receiver, key, value) else {
            return Action::Fallthrough;
        };
        let site = crate::property_dispatch::StoreSite::at(self.function, view);
        let inputs = crate::property_dispatch::IndexedSet {
            receiver,
            key,
            value,
        };
        match site.probe_miss(vm, &inputs, miss) {
            Ok(()) => Action::Fallthrough,
            Err(pending) => Action::IndexedStore(site, inputs, pending),
        }
    }

    #[inline]
    pub(super) fn store_context(&mut self, view: &super::WordInstruction) -> Action<'a> {
        use crate::{Op, context_ops::SlotWrite};
        let mode = match view.op {
            Op::BindThisContextSlot => SlotWrite::BindThis,
            Op::StoreContextSlotChecked => SlotWrite::Checked,
            _ => SlotWrite::Unchecked,
        };
        let (src, base, coord) = view.triple();
        let ctx = self.registers[base as usize].get();
        let value = self.registers[src as usize].get();
        let vm = &mut *self.vm;
        vm.write_context_slot(ctx, coord as i32, value, mode)
            .map_or_else(Action::SlotFault, |()| Action::Fallthrough)
    }

    pub(super) fn place_callable(&mut self, view: CodeBlockInstruction<'a>) -> Action<'a> {
        let lexical = if view.op == crate::Op::MakeClosure {
            let (receiver, new_target) = (self.frame.this_value(), self.frame.new_target());
            Some(crate::closure::LexicalInputs {
                environment: self.registers[view.reg(2) as usize].get(),
                receiver,
                new_target,
            })
        } else {
            None
        };
        let vm = &mut *self.vm;
        let value = vm.try_place_callable(self.context, view.const_word(1), lexical);
        value.map_or(Action::Opcode, |value| self.write(view.reg(0), value))
    }

    pub(super) fn place_literal(&mut self, view: CodeBlockInstruction<'a>) -> Action<'a> {
        let vm = &mut *self.vm;
        let value = vm.try_place_literal(self.context, self.function, view, self.registers);
        value.map_or(Action::Opcode, |value| self.write(view.reg(0), value))
    }

    pub(super) fn place_context(&mut self, view: CodeBlockInstruction<'a>) -> Action<'a> {
        let vm = &mut *self.vm;
        let source = self.registers[view.reg(1) as usize].get();
        let value = if view.op == crate::Op::CreateContext {
            vm.try_place_context(self.function, view.const_word(2), source)
        } else {
            vm.try_copy_context(source)
        };
        value.map_or(Action::Opcode, |value| self.write(view.reg(0), value))
    }

    pub(super) fn store_global(&mut self, view: CodeBlockInstruction<'a>) -> Action<'a> {
        let vm = &mut *self.vm;
        let Some(&[src, name, mode]) = view.wide::<3>() else {
            return Action::InvalidOperand;
        };
        // Strict assignment observes existence before its RHS. A
        // later cache fill cannot retroactively authorize a write.
        let allowed = if view.op == crate::Op::StoreGlobalChecked {
            let Some(existed) = self.registers.get(mode as usize) else {
                return Action::InvalidOperand;
            };
            existed.get().as_boolean() == Some(true)
        } else {
            mode <= 1
        };
        let Some(src) = self.registers.get(src as usize) else {
            return Action::InvalidOperand;
        };
        if allowed && vm.try_store_global_lexical(self.function.id, name, src.get()) {
            Action::Fallthrough
        } else {
            Action::Opcode
        }
    }

    pub(super) fn has_property(&mut self, view: CodeBlockInstruction<'a>) -> Action<'a> {
        let vm = &mut *self.vm;
        let (_, key, receiver) = view.triple();
        let (Some(key), Some(receiver)) = (
            self.registers.get(key as usize),
            self.registers.get(receiver as usize),
        ) else {
            return Action::InvalidOperand;
        };
        match vm.probe_has_property(key.get(), receiver.get()) {
            Ok(found) => self.write(view.first_register(), Value::boolean(found)),
            Err(Some(atom)) => Action::HasPrototype(atom),
            Err(None) => Action::Opcode,
        }
    }

    pub(super) fn store_named(&mut self, view: CodeBlockInstruction<'a>) -> Action<'a> {
        let vm = &mut *self.vm;
        let Some(&[obj, name, src, _]) = view.wide::<4>() else {
            return Action::InvalidOperand;
        };
        let Some(slot) = view.property_slot() else {
            return Action::InvalidOperand;
        };
        let (Some(receiver), Some(value)) = (
            self.registers.get(obj as usize),
            self.registers.get(src as usize),
        ) else {
            return Action::InvalidOperand;
        };
        let (receiver, value) = (receiver.get(), value.get());
        if let Some(obj) = receiver.as_object() {
            return match slot.native().probe_store(obj, &mut vm.gc_heap, value) {
                NamedStore::Complete => Action::Fallthrough,
                pending => Action::NamedStore(slot, pending),
            };
        }
        let Some(key) = self.context.property_atom(name) else {
            return Action::InvalidOperand;
        };
        slot.record_attempt();
        if vm.projected_store(slot, receiver, key, value) {
            Action::Fallthrough
        } else {
            Action::NamedStore(slot, NamedStore::Miss)
        }
    }
}
