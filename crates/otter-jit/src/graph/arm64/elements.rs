//! AArch64 dense and typed element addresses.
//!
//! # Contents
//! - Scaled register and unsigned immediate loads and stores.
//! - Matching index checks and tagged hole handling.
//! - One-element or 64-byte clearing of fixed integer views.
//!
//! # Invariants
//! - The allocator leaves only unsigned 12-bit element indices immediate.
//!   Each instruction scales that index by the physical slot size.
//! - The original eager exit precedes publication of any checked result.
//!
//! # See also
//! - [`crate::graph::ir::InputPolicy::RegisterOrUnsigned`].

use super::{
    ARRAY_INDEX_PROTECTOR, Codegen, DeoptReason, Int32Operand, JitElementRepr, Location, NodeId,
    THREAD_OFFSET, Unsupported, VALUE_HOLE, VALUE_UNDEFINED,
};
use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};

// The immediate syntax takes bytes, the register form takes a shift.
// Keep both choices next to the opcode so signed and FP loads agree.
macro_rules! element {
    ($ops:expr, $base:expr, $index:expr, $shift:tt, $($op:tt)+) => {
        match $index {
            Int32Operand::Constant(index) => {
                let offset = (index as u32) << $shift;
                dynasm!($ops ; .arch aarch64 ; $($op)+, [X($base), offset]);
            }
            Int32Operand::Register(index) => {
                dynasm!($ops ; .arch aarch64 ; $($op)+, [X($base), W(index), uxtw #$shift]);
            }
        }
    };
}

impl<'a> Codegen<'a> {
    pub(super) fn emit_clear_typed_step(&mut self, node: NodeId, shift: u8, descending: bool) {
        let assigned = self.allocation.node(node);
        let gp = |n: usize| Self::gp(assigned.inputs[n]);
        let (base, index, fuel) = (gp(0), gp(1), gp(2));
        let result = Self::gp(assigned.result.expect("cleared element count"));
        let lanes = 64u32 >> shift;
        let scalar = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch aarch64
            ; add x16, XSP(base), W(index), uxtw shift as u32
            ; cmp XSP(fuel), lanes ; b.lt =>scalar);
        if descending {
            // The high endpoint was already checked. Move to the low
            // one only after proving the entire packet fits.
            dynasm!(self.ops ; .arch aarch64
                ; cmp WSP(index), lanes - 1 ; b.lo =>scalar
                ; sub x16, x16, 64u32 - (1 << shift));
        } else {
            let (length, limit) = (gp(3), gp(4));
            // The first index is nonnegative and below the signed limit,
            // so index + lanes fits u32 and the limit is positive.
            dynasm!(self.ops ; .arch aarch64
                ; add w17, WSP(index), lanes
                ; cmp W(limit), w17 ; b.lo =>scalar
                ; cmp XSP(length), w17, uxtw ; b.lo =>scalar);
        }
        dynasm!(self.ops ; .arch aarch64
            ; stp xzr, xzr, [x16]
            ; stp xzr, xzr, [x16, #16]
            ; stp xzr, xzr, [x16, #32]
            ; stp xzr, xzr, [x16, #48]
            ; mov W(result), lanes ; b =>done
            ; =>scalar);
        match shift {
            0 => dynasm!(self.ops ; .arch aarch64 ; strb wzr, [x16]),
            1 => dynasm!(self.ops ; .arch aarch64 ; strh wzr, [x16]),
            2 => dynasm!(self.ops ; .arch aarch64 ; str wzr, [x16]),
            _ => unreachable!("integer view width"),
        }
        dynasm!(self.ops ; .arch aarch64 ; mov W(result), #1 ; =>done);
    }

    pub(super) fn emit_index_bounds(&mut self, node: NodeId, index: Int32Operand, length: u8) {
        let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
        match index {
            Int32Operand::Constant(0) => dynasm!(self.ops ; .arch aarch64 ; cbz X(length), =>exit),
            Int32Operand::Constant(n) => dynasm!(self.ops ; .arch aarch64
                ; cmp XSP(length), n as u32 ; b.ls =>exit),
            // A negative index sign-extends above every valid length.
            Int32Operand::Register(i) => dynasm!(self.ops ; .arch aarch64
                ; cmp XSP(length), W(i), sxtw ; b.ls =>exit),
        }
    }

    pub(super) fn load_tagged_slot(&mut self, base: u8, index: Int32Operand) {
        element!(self.ops, base, index, 3, ldr x16);
    }

    pub(super) fn load_unsigned_double(&mut self, base: u8, index: Int32Operand, destination: u8) {
        element!(self.ops, base, index, 2, ldr w16);
        dynasm!(self.ops ; .arch aarch64 ; ucvtf D(destination), w16);
    }

    /// The element at `[X(base) + W(index) << stride]` into `result`.
    pub(super) fn emit_load_element(
        &mut self,
        node: NodeId,
        element: JitElementRepr,
        base: u8,
        index: Int32Operand,
        result: Location,
    ) {
        use JitElementRepr as E;
        match element {
            E::Boxed => {
                let destination = Self::gp(result);
                let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                let hole = self.ops.new_dynamic_label();
                let done = self.ops.new_dynamic_label();
                element!(self.ops, base, index, 3, ldr x16);

                dynasm!(self.ops
                    ; .arch aarch64
                    ; cmp x16, VALUE_HOLE as u32
                    ; b.eq =>hole
                    ; mov X(destination), x16
                    ; =>done
                );
                // A hole of a plain array reads `undefined` while no indexed
                // property exists on the realm's element prototypes and no
                // indexed accessor exists anywhere.
                self.deferred
                    .push(Box::new(move |codegen: &mut Codegen<'a>| {
                        dynasm!(codegen.ops
                            ; .arch aarch64
                            ; =>hole
                            ; ldr x16, [x20, THREAD_OFFSET]
                            ; ldr x16, [x16, ARRAY_INDEX_PROTECTOR]
                            ; ldrb w16, [x16]
                            ; cbnz w16, =>exit
                        );
                        codegen.load_immediate(destination, VALUE_UNDEFINED);
                        dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
                    }));
            }
            E::Int8 => {
                let destination = Self::gp(result);
                element!(self.ops, base, index, 0, ldrsb W(destination));
            }
            E::Uint8 | E::Uint8Clamped => {
                let destination = Self::gp(result);
                element!(self.ops, base, index, 0, ldrb W(destination));
            }
            E::Int16 => {
                let destination = Self::gp(result);
                element!(self.ops, base, index, 1, ldrsh W(destination));
            }
            E::Uint16 => {
                let destination = Self::gp(result);
                element!(self.ops, base, index, 1, ldrh W(destination));
            }
            E::Int32 => {
                let destination = Self::gp(result);
                element!(self.ops, base, index, 2, ldr W(destination));
            }
            E::PackedInt32 => {
                let destination = Self::gp(result);
                element!(self.ops, base, index, 3, ldr X(destination));
            }
            E::Uint32 => {
                let destination = Self::gp(result);
                let exit = self.eager_exit(node, DeoptReason::LostPrecision);
                element!(self.ops, base, index, 2, ldr w16);
                dynasm!(self.ops ; .arch aarch64
                    ; cmp w16, #0
                    ; b.lt =>exit
                    ; mov W(destination), w16
                );
            }
            E::Float32 => {
                let destination = Self::fp(result);
                element!(self.ops, base, index, 2, ldr s31);
                dynasm!(self.ops ; .arch aarch64
                    ; fcvt D(destination), s31
                );
            }
            E::Float64 => {
                let destination = Self::fp(result);
                element!(self.ops, base, index, 3, ldr D(destination));
            }
        }
    }

    /// Store `value` at `[X(base) + W(index) << stride]`; the builder already
    /// converted it to the element's representation.
    pub(super) fn emit_store_element(
        &mut self,
        element: JitElementRepr,
        base: u8,
        index: Int32Operand,
        value: Location,
    ) -> Result<(), Unsupported> {
        use JitElementRepr as E;
        match (element, value) {
            // WZR/XZR are valid data operands but not bases. Keep these
            // explicit so a constant zero never reaches a WSP comparison
            // for Uint8Clamped, where register 31 means the stack pointer.
            (E::Int8 | E::Uint8 | E::Uint8Clamped, Location::Constant(_)) => {
                element!(self.ops, base, index, 0, strb wzr);
            }
            (E::Int16 | E::Uint16, Location::Constant(_)) => {
                element!(self.ops, base, index, 1, strh wzr);
            }
            (E::Int32 | E::Uint32, Location::Constant(_)) => {
                element!(self.ops, base, index, 2, str wzr);
            }
            (E::PackedInt32, Location::Constant(_)) => {
                element!(self.ops, base, index, 3, str xzr);
            }
            (E::Boxed, Location::Gp(value)) => {
                element!(self.ops, base, index, 3, str X(value));
            }
            (E::Int8 | E::Uint8, Location::Gp(value)) => {
                element!(self.ops, base, index, 0, strb W(value));
            }
            (E::Int16 | E::Uint16, Location::Gp(value)) => {
                element!(self.ops, base, index, 1, strh W(value));
            }
            (E::Int32 | E::Uint32, Location::Gp(value)) => {
                element!(self.ops, base, index, 2, str W(value));
            }
            (E::PackedInt32, Location::Gp(value)) => {
                dynasm!(self.ops ; .arch aarch64
                ; mov w16, W(value));
                element!(self.ops, base, index, 3, str x16);
            }
            (E::Uint8Clamped, Location::Gp(value)) => {
                dynasm!(self.ops
                ; .arch aarch64
                ; cmp WSP(value), #0
                ; csel w16, wzr, W(value), lt
                ; mov w17, #255
                ; cmp w16, w17
                ; csel w16, w17, w16, gt
                );
                element!(self.ops, base, index, 0, strb w16);
            }
            // §7.1.12 ToUint8Clamp of a double: round half to even, NaN and
            // negatives to 0, saturated to 255.
            (E::Uint8Clamped, Location::Fp(value)) => {
                dynasm!(self.ops
                ; .arch aarch64
                ; fcvtnu w16, D(value)
                ; mov w17, #255
                ; cmp w16, w17
                ; csel w16, w17, w16, hi
                );
                element!(self.ops, base, index, 0, strb w16);
            }
            (E::Float32, Location::Fp(value)) => {
                dynasm!(self.ops
                ; .arch aarch64
                ; fcvt s31, D(value)
                );
                element!(self.ops, base, index, 2, str s31);
            }
            (E::Float64, Location::Fp(value)) => {
                element!(self.ops, base, index, 3, str D(value));
            }
            _ => return Err(Unsupported::OperandShape("graph element store operand")),
        }
        Ok(())
    }
}
