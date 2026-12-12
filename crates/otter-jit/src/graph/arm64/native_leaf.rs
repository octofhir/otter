//! AArch64 pure native leaf emission from canonical Graph homes.
//!
//! # Contents
//! - Two-value C calls with heap or isolate context and VM descriptor relocation.
//! - Full-word passive Probe status checks and exact eager-call recovery.
//! - Isolate leaves keep committed calls and rooted probes out of the hit path.
//! - Radix-ten parsing over sequential Latin-1 bytes, rejecting impossible
//!   first digits before checking the bounded numeric loop's length.
//!
//! # Invariants
//! The call allocation contract has homed every live and recovery-only value
//! before this emitter runs. No register save span, frame/window interop,
//! safepoint, collection, source stamp or JavaScript callback runs on a hit.
//! Success alone commits x0; a canonical-zero miss leaves before effects.
//!
//! # See also
//! - `super::super::native_leaf` owns declaration admission.
//! - `super::super::regalloc` owns call-clobber preservation and eager homes.

use super::*;
use crate::allocation::AllocationValue;

impl Codegen<'_> {
    pub(super) fn emit_parse_decimal_int(&mut self, node: NodeId) {
        let assigned = self.allocation.node(node);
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
        dynasm!(self.ops ; .arch aarch64
            ; asr x16, X(input), #49 ; cmn x16, #1 ; b.eq =>integer);
        self.emit_cell_receiver(input, cold);
        dynasm!(self.ops ; .arch aarch64
            ; ldrb w16, [X(input)] ; cmp w16, u32::from(string.string_type_tag) ; b.ne =>cold
            ; ldrb w16, [X(input), string.string_repr_byte]
            ; cmp w16, u32::from(string.seq_latin1_tag) ; b.ne =>cold
            ; ldr W(remaining), [X(input), string.string_len_byte]
            ; cbz W(remaining), =>nan
            ; add XSP(cursor), XSP(input), string.string_body_size
            ; ldrb w16, [X(cursor)], #1
            // The only Latin-1 whitespace above '9' is NBSP.
            ; cmp w16, #57 ; b.ls =>possible_number
            ; cmp w16, #0xa0 ; b.eq =>cold
            ; =>nan);
        self.load_immediate(result, otter_vm::Value::number_f64(f64::NAN).to_bits());
        dynasm!(self.ops ; .arch aarch64
            ; b =>done ; =>possible_number
            ; mov W(negative), wzr
            ; sub w17, w16, #48 ; cmp w17, #9 ; b.ls >digits
            ; cmp w16, #43 ; b.eq >sign
            ; cmp w16, #45 ; b.ne >other
            ; mov W(negative), #1
            ; sign:
            ; subs W(remaining), WSP(remaining), #1 ; b.eq =>nan
            ; ldrb w16, [X(cursor)], #1
            ; sub w17, w16, #48 ; cmp w17, #9 ; b.ls >digits
            ; b =>nan
            ; other:
            ; cmp w16, #0x20 ; b.ls =>cold ; b =>nan
            ; digits:
            ; cmp WSP(remaining), #9 ; b.hi =>cold
            ; subs W(remaining), WSP(remaining), #1 ; b.eq >complete
            ; digit:
            ; ldrb w16, [X(cursor)], #1
            ; sub w16, w16, #48 ; cmp w16, #9 ; b.hi >complete
            ; add w17, w17, w17, lsl #2
            ; add w17, w16, w17, lsl #1
            ; subs W(remaining), WSP(remaining), #1 ; b.ne <digit
            ; complete:
            ; cbz W(negative), >boxed
            ; cbz w17, =>minus_zero
            ; neg w17, w17
            ; boxed:
            ; orr XSP(result), x17, NUMBER_TAG ; b =>done
            ; =>integer ; mov X(result), X(input) ; b =>done
            ; =>minus_zero);
        self.load_immediate(result, otter_vm::Value::number_f64(-0.0).to_bits());
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        self.defer(move |codegen| {
            dynasm!(codegen.ops ; .arch aarch64 ; =>cold);
            let live = codegen.slow_path_registers(node, &[input]);
            let saved = codegen.emit_save_registers(&live);
            dynasm!(codegen.ops ; .arch aarch64
                ; mov x1, X(input)
                ; ldr x0, [x20, THREAD_OFFSET] ; ldr x0, [x0, VM_THREAD_GC_HEAP_OFFSET]);
            codegen.load_immediate(2, otter_vm::Value::number_i32(10).to_bits());
            let stub = otter_vm::runtime_stubs::PARSE_INT_LEAF;
            emit_load_symbol_u64(
                &mut codegen.ops,
                &mut codegen.relocations,
                16,
                stub.entry_addr() as u64,
                RelocationTarget::runtime_stub(stub.descriptor),
            );
            dynasm!(codegen.ops ; .arch aarch64 ; blr x16 ; mov x16, x0 ; mov x17, x1);
            codegen.emit_restore_registers(&live, saved);
            let miss = codegen.eager_exit(node, DeoptReason::WrongType);
            let fatal = codegen.cond_target(codegen.fatal);
            dynasm!(codegen.ops ; .arch aarch64
                ; cbz x17, >success
                ; cmp x17, abi::NativeResultStatus::SideExit as u32 ; b.ne =>fatal
                ; cbnz x16, =>fatal ; b =>miss
                ; success: ; mov X(result), x16 ; b =>done);
            Ok(())
        });
    }

    pub(super) fn emit_native_leaf(
        &mut self,
        node: NodeId,
        id: abi::RuntimeStubId,
    ) -> Result<(), Unsupported> {
        let (descriptor, address) = super::super::native_leaf::probe_target(id)?;
        let inputs = self.allocation.node(node).inputs.clone();
        if inputs.len() != 2
            || inputs
                .iter()
                .any(|input| !matches!(input, Location::TaggedSlot(_) | Location::Constant(_)))
            || self.allocation.node(node).result != Some(Location::Gp(0))
        {
            return Err(Unsupported::OperandShape(
                "Graph native leaf canonical operands",
            ));
        }
        self.emit_move(inputs[0], Location::Gp(1));
        self.emit_move(inputs[1], Location::Gp(2));
        dynasm!(self.ops ; .arch aarch64 ; ldr x0,[x20,THREAD_OFFSET]);
        if descriptor.signature == abi::RuntimeStubSignature::LeafValue2 {
            dynasm!(self.ops ; .arch aarch64 ; ldr x0,[x0,VM_THREAD_GC_HEAP_OFFSET]);
        }
        emit_load_symbol_u64(
            &mut self.ops,
            &mut self.relocations,
            16,
            address,
            RelocationTarget::runtime_stub(descriptor),
        );
        dynasm!(self.ops ; .arch aarch64 ; blr x16);
        let done = self.ops.new_dynamic_label();
        let miss = self.eager_exit(node, DeoptReason::WrongType);
        let miss = self.cond_target(miss);
        let fatal = self.cond_target(self.fatal);
        // The admitted passive subset of the sole Probe domain returns only
        // Success or canonical-zero SideExit. Malformed status/payload is fatal.
        dynasm!(self.ops ; .arch aarch64
            ; cbz x1,=>done
            ; cmp x1,#abi::NativeResultStatus::SideExit as u32
            ; b.ne =>fatal
            ; cbnz x0,=>fatal
            ; b =>miss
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
                    to: Location::Gp(1),
                },
                Move {
                    from: Location::Gp(inputs[1]),
                    to: Location::Gp(2),
                },
            ],
        );
        dynasm!(self.ops ; .arch aarch64 ; ldr x0, [x20, THREAD_OFFSET]);
        emit_load_symbol_u64(
            &mut self.ops,
            &mut self.relocations,
            16,
            leaf.entry_addr() as u64,
            RelocationTarget::runtime_stub(leaf.descriptor),
        );
        dynasm!(self.ops ; .arch aarch64 ; blr x16 ; mov x16, x0 ; mov x17, x1);
        self.emit_restore_registers(&live, saved);
        let cold = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let cold_target = self.cond_target(cold);
        dynasm!(self.ops ; .arch aarch64 ; cbnz x17, =>cold_target);
        if probe.is_some() {
            dynasm!(self.ops ; .arch aarch64 ; mov W(destination), w16);
        } else {
            dynasm!(self.ops ; .arch aarch64 ; mov X(destination), x16);
        }
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        self.defer(move |codegen| {
            let fatal = codegen.cond_target(codegen.fatal);
            dynasm!(codegen.ops ; .arch aarch64
                ; =>cold
                ; cmp x17, #abi::NativeResultStatus::SideExit as u32
                ; b.ne =>fatal
                ; cbnz x16, =>fatal);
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
                dynasm!(codegen.ops ; .arch aarch64 ; mov W(destination), W(destination));
            } else {
                codegen.emit_committed_call(
                    node,
                    fallback,
                    &inputs.map(CommittedArgument::Value),
                    Some(destination),
                )?;
            }
            dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
            Ok(())
        });
    }
}
