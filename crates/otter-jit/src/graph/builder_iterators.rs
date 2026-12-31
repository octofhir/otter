//! Graph lowering for synchronous Array iterator records.
//!
//! # Contents
//! - `GetIterator` opens a register pair after guarding the array and realm.
//! - `SpreadAppend` shares the iterator proof and calls the dense copy probe.
//! - `IteratorNext` reads the live length, then a guarded own element, and
//!   produces the value, completion flag and next cursor together.
//!
//! # Invariants
//! - Only GetIterator can create an integer cursor. A generic or exhausted
//!   record resumes the exact source operation before any register changes.
//! - Empty and shortened arrays require no element-storage proof. Missing
//!   own elements resume the observable property lookup at the original index.
//!
//! # See also
//! - `otter_vm::iterator_record` defines the register pair shared by all tiers.

use super::{BranchKind, Builder, Condition, Instruction, JitElementReceiver, Kind, Repr, tag};
use otter_vm::native_abi::ExitReason;

impl Builder<'_> {
    fn guarded_array_iteration(&mut self, register: u16) -> Option<super::NodeId> {
        let iteration = self.view.array_iteration?;
        if self.exited_for(ExitReason::ShapeGuard)
            || self.exited_for(ExitReason::TypeMismatch)
            || self.exited_for(ExitReason::IdentityGuard)
        {
            return None;
        }
        let source = self.read(register);
        let source = self.tagged(source);
        // The array's own iterator lookup and the realm's cached
        // @@iterator and next must all still be the original builtins.
        self.add(
            Kind::CheckArrayIteration(iteration.realm),
            &[source],
            Repr::None,
        );
        self.prove_array_body(source);
        Some(source)
    }

    pub(super) fn visit_spread_append(&mut self, instruction: &Instruction) {
        let Some(source) = self.guarded_array_iteration(instruction.reads[1]) else {
            return self.generic(instruction);
        };
        let destination = self.read(instruction.reads[0]);
        let destination = self.tagged(destination);
        self.add(
            Kind::NativeAllocLeaf(otter_vm::native_abi::STUB_SPREAD_DENSE_ALLOC.id),
            &[destination, source, self.undefined],
            Repr::Tagged,
        );
    }

    pub(super) fn visit_call_spread(&mut self, instruction: &Instruction) {
        let Some(target) = self
            .view
            .native_calls
            .get(&instruction.byte_pc)
            .and_then(|call| call.leaf())
        else {
            return self.generic(instruction);
        };
        if target.leaf_stub_id != otter_vm::native_abi::STUB_ARRAY_PUSH_ALLOC.id
            || self.exited_for(ExitReason::IdentityGuard)
            || self.exited_for(ExitReason::TypeMismatch)
        {
            return self.generic(instruction);
        }
        let native = target.builtin_native_ref;
        let callee = self.read(instruction.reads[0]);
        let callee = self.tagged(callee);
        self.add(
            Kind::CheckNative(native, super::DeoptReason::WrongValue),
            &[callee],
            Repr::None,
        );
        let destination = self.read(instruction.reads[1]);
        let arguments = self.read(instruction.reads[2]);
        let destination = self.tagged(destination);
        let arguments = self.tagged(arguments);
        let push = self.constant_tagged(tag::VALUE_TRUE);
        let length = self.add(
            Kind::NativeAllocLeaf(otter_vm::native_abi::STUB_SPREAD_DENSE_ALLOC.id),
            &[destination, arguments, push],
            Repr::Tagged,
        );
        self.write(instruction.writes[0], length);
    }

    pub(super) fn visit_get_iterator(&mut self, instruction: &Instruction) {
        let Some(source) = self.guarded_array_iteration(instruction.reads[0]) else {
            return self.generic(instruction);
        };
        let record = instruction.writes[0];
        self.write(record, source);
        let zero = self.constant_int32(0);
        self.write(record + 1, zero);
    }

    pub(super) fn visit_iterator_next(&mut self, instruction: &Instruction) {
        if self.view.cage_base == 0 || self.exited_for(ExitReason::TypeMismatch) {
            return self.generic(instruction);
        }
        let access = self.element_access(instruction).ok().filter(|access| {
            matches!(access.receiver, JitElementReceiver::Header(_)) && !access.reads_absent
        });
        let record = instruction.reads[0];
        let cursor = record + 1;
        let index = self.read(cursor);
        let index = self.int32(index);
        let receiver = self.read(record);
        let receiver = self.tagged(receiver);
        let array_proved = self.known.get(receiver).is_some_and(|info| info.array_body);
        let length = self.add(
            Kind::LoadArrayLength { array_proved },
            &[receiver],
            Repr::Int32,
        );
        self.prove_array_body(receiver);

        let origin = self.current.expect("a live iterator step");
        let present = self.graph.new_block();
        let exhausted = self.graph.new_block();
        let join = self.graph.new_block();
        self.trailing[self.current_slot].extend([present, exhausted, join]);
        self.terminate(
            Kind::Branch {
                kind: BranchKind::Int32(Condition::Less),
                if_true: present,
                if_false: exhausted,
            },
            &[index, length],
        );
        self.graph.block_mut(present).predecessors.push(origin);
        self.graph.block_mut(exhausted).predecessors.push(origin);

        // All facts inherited at the branch survive both paths; the facts
        // gained only by the element read do not hold on the exhausted path.
        let shared = self.known.clone();
        self.current = Some(present);
        let value = if let Some(access) = access {
            let storage = self.elements_of(receiver, access);
            self.add(Kind::CheckBounds, &[index, storage.length], Repr::None);
            let value = self.present_element(storage, index, access);
            self.tagged(value)
        } else {
            // Empty or changing element representations still finish at the
            // length check. A present element uses the interpreter's same
            // noncollecting own-data probe; holes deopt before advancing.
            let boxed_index = self.tagged(index);
            self.add(
                Kind::NativeLeaf(otter_vm::native_abi::STUB_ITERATOR_DENSE_VALUE_LEAF.id),
                &[receiver, boxed_index],
                Repr::Tagged,
            )
        };
        let one = self.constant_int32(1);
        // index < length <= i32::MAX on this edge.
        let advanced = self.add(Kind::Int32AddWrapping, &[index, one], Repr::Int32);
        let advanced = self.tagged(advanced);
        let no = self.constant_tagged(tag::VALUE_FALSE);
        self.terminate(Kind::Jump(join), &[]);

        self.current = Some(exhausted);
        self.known = shared;
        let yes = self.constant_tagged(tag::VALUE_TRUE);
        let missing = self.constant_tagged(tag::VALUE_UNDEFINED);
        self.terminate(Kind::Jump(join), &[]);
        self.current = Some(join);
        self.graph
            .block_mut(join)
            .predecessors
            .extend([present, exhausted]);
        for (reg, inputs) in [
            (instruction.writes[0], [value, missing]),
            (instruction.writes[1], [no, yes]),
            (cursor, [advanced, yes]),
        ] {
            let phi = self.graph.add_node(Kind::Phi, &inputs, Repr::Tagged);
            self.graph.node_mut(phi).block = Some(join);
            self.graph.block_mut(join).phis.push(phi);
            self.write(reg, phi);
        }
    }
}
