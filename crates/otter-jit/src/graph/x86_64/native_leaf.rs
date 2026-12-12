//! x86-64 pure native leaf emission from canonical Graph homes.
//!
//! # Contents
//! - System V/Microsoft calls with heap or isolate context and relocation.
//! - Full-word passive Probe status checks and exact eager-call recovery.
//! - Isolate leaves keep committed calls and rooted probes out of the hit path.
//! - Radix-ten parsing over sequential Latin-1 bytes, rejecting impossible
//!   first digits before checking the bounded numeric loop's length.
//!
//! # Invariants
//! The call allocation contract has homed every live and recovery-only value
//! before this emitter runs. The platform helper alone owns Microsoft shadow
//! space/hidden pair return. No frame/window interop, safepoint, source stamp or
//! JavaScript callback runs on a hit. Success alone commits rax; canonical-zero
//! miss leaves before effects, after the platform helper restored RSP.
//!
//! # See also
//! - `super::super::native_leaf` owns declaration admission.
//! - `crate::x86_64::call_abi` owns actual C argument and aggregate placement.

use super::*;
use crate::allocation::AllocationValue;

impl Codegen<'_> {
    pub(super) fn emit_parse_decimal_int(&mut self, node: NodeId) {
        let assigned = self.loc(node);
        let input = Self::gp(assigned.inputs[0]);
        let result = Self::gp(assigned.result.expect("decimal result"));
        let [remaining, cursor, negative] = assigned.gp_temps[..3]
            .try_into()
            .expect("decimal temporaries");
        let string = self.view.string_layout;
        let cold = self.ops.new_dynamic_label();
        let integer = self.ops.new_dynamic_label();
        let nan = self.ops.new_dynamic_label();
        let possible_number = self.ops.new_dynamic_label();
        let minus_zero = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch x64
            ; mov r10, Rq(input) ; sar r10, 49 ; cmp r10, -1 ; je =>integer);
        self.emit_cell_guard(input, cold);
        dynasm!(self.ops ; .arch x64
            ; cmp BYTE [Rq(input)], string.string_type_tag as i8 ; jne =>cold
            ; cmp BYTE [Rq(input) + string.string_repr_byte as i32], string.seq_latin1_tag as i8 ; jne =>cold
            ; mov Rd(remaining), [Rq(input) + string.string_len_byte as i32]
            ; test Rd(remaining), Rd(remaining) ; jz =>nan
            ; lea Rq(cursor), [Rq(input) + string.string_body_size as i32]
            ; movzx r10d, BYTE [Rq(cursor)] ; inc Rq(cursor)
            // The only Latin-1 whitespace above '9' is NBSP.
            ; cmp r10d, 57 ; jbe =>possible_number
            ; cmp r10d, 0xa0 ; je =>cold
            ; =>nan);
        self.load_immediate(result, otter_vm::Value::number_f64(f64::NAN).to_bits());
        dynasm!(self.ops ; .arch x64
            ; jmp =>done ; =>possible_number
            ; xor Rd(negative), Rd(negative)
            ; lea r11d, [r10 - 48] ; cmp r11d, 9 ; jbe >digits
            ; cmp r10d, 43 ; je >sign
            ; cmp r10d, 45 ; jne >other
            ; mov Rd(negative), 1
            ; sign:
            ; dec Rd(remaining) ; jz =>nan
            ; movzx r10d, BYTE [Rq(cursor)] ; inc Rq(cursor)
            ; lea r11d, [r10 - 48] ; cmp r11d, 9 ; jbe >digits
            ; jmp =>nan
            ; other:
            ; cmp r10d, 0x20 ; jbe =>cold ; jmp =>nan
            ; digits:
            ; cmp Rd(remaining), 9 ; ja =>cold
            ; dec Rd(remaining) ; jz >complete
            ; digit:
            ; movzx r10d, BYTE [Rq(cursor)] ; inc Rq(cursor)
            ; sub r10d, 48 ; cmp r10d, 9 ; ja >complete
            ; imul r11d, r11d, 10 ; add r11d, r10d
            ; dec Rd(remaining) ; jnz <digit
            ; complete:
            ; test Rd(negative), Rd(negative) ; jz >boxed
            ; test r11d, r11d ; jz =>minus_zero
            ; neg r11d
            ; boxed:);
        crate::x86_64::values::emit_box_int32(&mut self.ops, 11, result, 10);
        dynasm!(self.ops ; .arch x64
            ; jmp =>done ; =>integer ; mov Rq(result), Rq(input) ; jmp =>done
            ; =>minus_zero);
        self.load_immediate(result, otter_vm::Value::number_f64(-0.0).to_bits());
        dynasm!(self.ops ; .arch x64 ; =>done);
        self.defer(move |codegen| {
            dynasm!(codegen.ops ; .arch x64 ; =>cold);
            let mut live = smallvec::SmallVec::<[(Location, Repr); 8]>::from_slice(
                codegen.allocation.live_registers(node),
            );
            if !live
                .iter()
                .any(|&(location, _)| location == Location::Gp(input))
            {
                live.push((Location::Gp(input), Repr::Tagged));
            }
            let saved = codegen.emit_save_registers(&live);
            dynasm!(codegen.ops ; .arch x64
                ; mov rsi, Rq(input)
                ; mov rdi, [r15 + crate::entry::THREAD_OFFSET as i32]
                ; mov rdi, [rdi + crate::entry::VM_THREAD_GC_HEAP_OFFSET as i32]);
            codegen.load_immediate(2, otter_vm::Value::number_i32(10).to_bits());
            let stub = otter_vm::runtime_stubs::PARSE_INT_LEAF;
            codegen.emit_scalar_vm_leaf(stub.descriptor, stub.entry_addr() as u64);
            dynasm!(codegen.ops ; .arch x64 ; mov r10, rax ; mov r11, rdx);
            codegen.emit_restore_registers(&live, saved);
            let miss = codegen.eager_exit(node, DeoptReason::WrongType);
            let fatal = codegen.fatal;
            dynasm!(codegen.ops ; .arch x64
                ; test r11, r11 ; jz >success
                ; cmp r11, abi::NativeResultStatus::SideExit as i32 ; jne =>fatal
                ; test r10, r10 ; jnz =>fatal ; jmp =>miss
                ; success: ; mov Rq(result), r10 ; jmp =>done);
            Ok(())
        });
    }

    pub(super) fn emit_native_leaf(
        &mut self,
        node: NodeId,
        id: abi::RuntimeStubId,
    ) -> Result<(), Unsupported> {
        let (descriptor, address) = super::super::native_leaf::probe_target(id)?;
        let inputs = self.loc(node).inputs.clone();
        if inputs.len() != 2
            || inputs
                .iter()
                .any(|input| !matches!(input, Location::TaggedSlot(_) | Location::Constant(_)))
            || self.loc(node).result != Some(Location::Gp(0))
        {
            return Err(Unsupported::OperandShape(
                "Graph native leaf canonical operands",
            ));
        }
        self.emit_move(inputs[0], Location::Gp(6));
        self.emit_move(inputs[1], Location::Gp(2));
        dynasm!(self.ops ; .arch x64 ; mov rdi,[r15+crate::entry::THREAD_OFFSET as i32]);
        if descriptor.signature == abi::RuntimeStubSignature::LeafValue2 {
            dynasm!(self.ops ; .arch x64 ; mov rdi,[rdi+crate::entry::VM_THREAD_GC_HEAP_OFFSET as i32]);
        }
        crate::x86_64::values::emit_load_runtime_stub(
            &mut self.ops,
            &mut self.relocations,
            address,
            descriptor,
        );
        crate::x86_64::call_abi::emit_runtime_call(&mut self.ops, descriptor);
        let done = self.ops.new_dynamic_label();
        let miss = self.eager_exit(node, DeoptReason::WrongType);
        let fatal = self.fatal;
        // Decode the passive subset of the VM-owned Probe domain after the
        // sole platform boundary has normalized the pair and restored RSP.
        dynasm!(self.ops ; .arch x64
            ; test rdx,rdx
            ; jz =>done
            ; cmp rdx,abi::NativeResultStatus::SideExit as i32
            ; jne =>fatal
            ; test rax,rax
            ; jnz =>fatal
            ; jmp =>miss
            ; =>done
        );
        Ok(())
    }
}

impl Codegen<'_> {
    /// Run an isolate leaf returning the method's value or an Int32 projection.
    /// The transient untraced span owns each live register and operand once.
    /// A miss enters the committed method or a rooted operand-preparation probe.
    pub(super) fn emit_isolate_leaf_method(
        &mut self,
        node: NodeId,
        leaf: otter_vm::runtime_stubs::IsolateLeafStub2,
        fallback: abi::RuntimeStubDescriptor,
        inputs: [u8; 2],
        destination: u8,
    ) {
        debug_assert!(leaf.is_valid());
        let probe = (fallback.signature == abi::RuntimeStubSignature::AllocValue3).then(|| {
            crate::graph::frame::probe_operands(
                self.graph,
                self.allocation,
                self.slots,
                self.graph
                    .node(node)
                    .inputs
                    .as_slice()
                    .try_into()
                    .expect("two operands"),
                self.sp_delta,
            )
        });
        let live = self.slow_path_registers(node, &inputs);
        let saved = self.emit_save_registers(&live);
        super::super::moves::emit_pair(
            self,
            [
                Move {
                    from: Location::Gp(inputs[0]),
                    to: Location::Gp(6),
                },
                Move {
                    from: Location::Gp(inputs[1]),
                    to: Location::Gp(2),
                },
            ],
        );
        dynasm!(self.ops ; .arch x64 ; mov rdi, [r15 + crate::entry::THREAD_OFFSET as i32]);
        crate::x86_64::values::emit_load_runtime_stub(
            &mut self.ops,
            &mut self.relocations,
            leaf.entry_addr() as u64,
            leaf.descriptor,
        );
        crate::x86_64::call_abi::emit_runtime_call(&mut self.ops, leaf.descriptor);
        dynasm!(self.ops ; .arch x64 ; mov r10, rax ; mov r11, rdx);
        self.emit_restore_registers(&live, saved);
        let cold = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch x64 ; test r11, r11 ; jnz =>cold);
        if probe.is_some() {
            dynasm!(self.ops ; .arch x64 ; mov Rd(destination), r10d);
        } else {
            dynasm!(self.ops ; .arch x64 ; mov Rq(destination), r10);
        }
        dynasm!(self.ops ; .arch x64 ; =>done);
        self.defer(move |codegen| {
            let fatal = codegen.fatal;
            dynasm!(codegen.ops ; .arch x64
                ; =>cold
                ; cmp r11, abi::NativeResultStatus::SideExit as i32
                ; jne =>fatal
                ; test r10, r10 ; jnz =>fatal);
            if let Some([receiver, subject]) = probe {
                codegen.emit_probe_allocation(
                    node,
                    fallback,
                    [
                        receiver,
                        subject,
                        AllocationValue::Constant(crate::entry::VALUE_UNDEFINED),
                    ],
                    Some(destination),
                )?;
                dynasm!(codegen.ops ; .arch x64 ; mov Rd(destination), Rd(destination));
            } else {
                codegen.emit_committed_call(
                    node,
                    fallback,
                    &inputs.map(CommittedArgument::Value),
                    Some(destination),
                )?;
            }
            dynasm!(codegen.ops ; .arch x64 ; jmp =>done);
            Ok(())
        });
    }
}
