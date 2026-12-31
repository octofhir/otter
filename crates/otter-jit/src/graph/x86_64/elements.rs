//! x86-64 Graph indexed storage over the VM's current access declarations.
//!
//! # Contents
//! - Width-correct boxed, integer and floating element loads and stores.
//! - Numeric hole bitmaps and the array-index protector's undefined result,
//!   also for a plain Array's hole or index past its elements.
//! - SSE2 ToUint8Clamp with explicit ties-to-even rounding.
//! - Scalar tails and unaligned 64-byte clears of fixed integer views.
//!
//! # Invariants
//! - Bounds and storage guards, or an element-or-undefined read's own count
//!   compare, precede access; index high words are discarded.
//! - No derived base survives a collecting or reentrant operation.
//! - Clamping does not depend on MXCSR rounding or an untracked constant pool.
//! - Only results, declared FP temporaries and r10/r11/xmm15 are clobbered.
//!
//! # See also
//! - `otter_vm::jit::JitElementAccess` owns storage geometry and hole declarations.
//! - [`super::guards`] owns receiver, bounds, present and detach checks.

use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};
use otter_vm::{
    jit::{JitElementRepr as E, JitHoleBitmap},
    value::tag,
};

use super::Codegen;
use crate::{
    Unsupported,
    graph::{
        ir::{DeoptReason, Kind, NodeId},
        regalloc::Location,
    },
};

impl Codegen<'_> {
    pub(super) fn emit_elements(&mut self, node: NodeId) -> Result<bool, Unsupported> {
        let assigned = self.allocation.node(node);
        let input = |i| assigned.inputs[i];
        match self.graph.node(node).kind.clone() {
            Kind::LoadElementsLength { byte, width } => self.emit_body_load(
                Self::gp(input(0)),
                Self::gp(assigned.result.expect("element length")),
                byte,
                width,
            ),
            Kind::LoadElementsBase { byte } => crate::x86_64::fields::emit_nullable_dense_data(
                &mut self.ops,
                Self::gp(input(0)),
                Self::gp(assigned.result.expect("element base")),
                byte,
            ),
            Kind::LoadTypedElementsBase { byte, view_length } => {
                let receiver = Self::gp(input(0));
                let destination = Self::gp(assigned.result.expect("checked typed base"));
                let exit = self.eager_exit(node, DeoptReason::WrongShape);
                let width = otter_vm::jit::JitGuardWidth::Word64;
                if view_length {
                    let length = Self::gp(input(1));
                    dynasm!(self.ops ; .arch x64 ; test Rq(length), Rq(length) ; js =>exit);
                    self.emit_body_load(receiver, destination, byte, width);
                } else {
                    self.emit_body_load(receiver, 10, byte, width);
                    dynasm!(self.ops ; .arch x64 ; test r10, r10 ; jz =>exit ; mov Rq(destination), r10);
                }
            }
            Kind::LoadElement(element) => self.emit_load_element(
                node,
                element,
                Self::gp(input(0)),
                Self::gp(input(1)),
                assigned.result.expect("element result"),
            ),
            Kind::LoadElementUint32ToFloat64 => {
                let (base, index, result) = (
                    Self::gp(input(0)),
                    Self::gp(input(1)),
                    Self::fp(assigned.result.expect("uint32 double")),
                );
                dynasm!(self.ops ; .arch x64
                    ; mov r10d, Rd(index) ; mov r11d, [Rq(base) + r10 * 4]
                    ; cvtsi2sd Rx(result), r11);
            }
            Kind::LoadHoleyNumericElement { element, holes } => {
                let (base, index, result) = (
                    Self::gp(input(0)),
                    Self::gp(input(1)),
                    Self::gp(assigned.result.expect("holey result")),
                );
                let hole = self.ops.new_dynamic_label();
                let done = self.ops.new_dynamic_label();
                self.emit_hole_bit(holes, base, index);
                dynasm!(self.ops ; .arch x64 ; jc =>hole ; mov r10d, Rd(index));
                match element {
                    E::PackedInt32 => {
                        dynasm!(self.ops ; .arch x64 ; mov r11d, [Rq(base) + r10 * 8]);
                        crate::x86_64::values::emit_box_int32(&mut self.ops, 11, result, 10);
                    }
                    E::Float64 => {
                        dynasm!(self.ops ; .arch x64 ; movsd xmm15, [Rq(base) + r10 * 8]);
                        self.emit_box_float64(node, result, 15);
                    }
                    _ => unreachable!("bitmap-backed numeric element"),
                }
                dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>hole);
                self.emit_hole_undefined(node, result);
                dynasm!(self.ops ; .arch x64 ; =>done);
            }
            Kind::LoadElementOrUndefined => {
                let (base, index, length, result) = (
                    Self::gp(input(0)),
                    Self::gp(input(1)),
                    Self::gp(input(2)),
                    Self::gp(assigned.result.expect("element result")),
                );
                let absent = self.ops.new_dynamic_label();
                let done = self.ops.new_dynamic_label();
                let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                // Unsigned, so a negative index takes the absent path too and
                // leaves there; the element is read only below the count.
                self.load_immediate(11, tag::VALUE_HOLE);
                dynasm!(self.ops ; .arch x64
                    ; cmp Rd(index), Rd(length) ; jae =>absent
                    ; mov r10d, Rd(index) ; mov r10, [Rq(base) + r10 * 8]
                    ; cmp r10, r11 ; je =>absent
                    ; mov Rq(result), r10
                    ; =>done);
                self.deferred.push(Box::new(move |codegen| {
                    dynasm!(codegen.ops ; .arch x64
                        ; =>absent
                        ; test Rd(index), Rd(index) ; js =>exit
                        ; mov r10, [r15 + crate::entry::THREAD_OFFSET as i32]
                        ; mov r10, [r10 + crate::entry::VM_THREAD_ARRAY_INDEX_PROTECTOR_CELL_OFFSET as i32]
                        ; cmp BYTE [r10], 0 ; jne =>exit);
                    codegen.load_immediate(result, tag::VALUE_UNDEFINED);
                    dynasm!(codegen.ops ; .arch x64 ; jmp =>done);
                }));
            }
            Kind::StoreElement(element) => {
                self.emit_store_element(element, Self::gp(input(0)), Self::gp(input(1)), input(2))?
            }
            Kind::CopyUint8Step { within } => self.emit_copy_uint8_step(node, within),
            Kind::ClearTypedStep { shift, descending } => {
                self.emit_clear_typed_step(node, shift, descending)
            }
            Kind::Uint8EqualSumStep => self.emit_uint8_equal_sum(node),
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn emit_clear_typed_step(&mut self, node: NodeId, shift: u8, descending: bool) {
        let assigned = self.allocation.node(node);
        let gp = |n: usize| Self::gp(assigned.inputs[n]);
        let (base, index, fuel) = (gp(0), gp(1), gp(2));
        let result = Self::gp(assigned.result.expect("cleared element count"));
        let lanes = 64i32 >> shift;
        let scalar = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch x64 ; mov r10d, Rd(index));
        match shift {
            0 => dynasm!(self.ops ; .arch x64 ; lea r11, [Rq(base) + r10]),
            1 => dynasm!(self.ops ; .arch x64 ; lea r11, [Rq(base) + r10 * 2]),
            2 => dynasm!(self.ops ; .arch x64 ; lea r11, [Rq(base) + r10 * 4]),
            _ => unreachable!("integer view width"),
        }
        dynasm!(self.ops ; .arch x64 ; cmp Rq(fuel), lanes ; jl =>scalar);
        if descending {
            dynasm!(self.ops ; .arch x64
                ; cmp r10d, lanes - 1 ; jb =>scalar
                ; sub r11, 64i32 - (1 << shift));
        } else {
            let (length, limit) = (gp(3), gp(4));
            dynasm!(self.ops ; .arch x64
                ; add r10d, lanes
                ; cmp Rd(limit), r10d ; jb =>scalar
                ; cmp Rq(length), r10 ; jb =>scalar);
        }
        dynasm!(self.ops ; .arch x64
            ; pxor xmm15, xmm15
            ; movdqu [r11], xmm15 ; movdqu [r11 + 16], xmm15
            ; movdqu [r11 + 32], xmm15 ; movdqu [r11 + 48], xmm15
            ; mov Rd(result), lanes ; jmp =>done
            ; =>scalar);
        match shift {
            0 => dynasm!(self.ops ; .arch x64 ; mov BYTE [r11], 0),
            1 => dynasm!(self.ops ; .arch x64 ; mov WORD [r11], 0),
            2 => dynasm!(self.ops ; .arch x64 ; mov DWORD [r11], 0),
            _ => unreachable!("integer view width"),
        }
        dynasm!(self.ops ; .arch x64 ; mov Rd(result), 1 ; =>done);
    }

    /// Carry is the selected hole bit; BT avoids an implicit RCX shift clobber.
    pub(super) fn emit_hole_bit(&mut self, holes: JitHoleBitmap, base: u8, index: u8) {
        dynasm!(self.ops ; .arch x64
            ; mov r11d, [Rq(base) + holes.capacity_byte]
            ; lea r11, [Rq(base) + r11 * 8]
            ; mov r10d, Rd(index)
            ; bt QWORD [r11], r10);
    }

    fn emit_hole_undefined(&mut self, node: NodeId, destination: u8) {
        let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
        dynasm!(self.ops ; .arch x64
            ; mov r10, [r15 + crate::entry::THREAD_OFFSET as i32]
            ; mov r10, [r10 + crate::entry::VM_THREAD_ARRAY_INDEX_PROTECTOR_CELL_OFFSET as i32]
            ; cmp BYTE [r10], 0 ; jne =>exit);
        self.load_immediate(destination, tag::VALUE_UNDEFINED);
    }

    fn emit_load_element(
        &mut self,
        node: NodeId,
        element: E,
        base: u8,
        index: u8,
        result: Location,
    ) {
        dynasm!(self.ops ; .arch x64 ; mov r10d, Rd(index));
        match element {
            E::Boxed => {
                let destination = Self::gp(result);
                let hole = self.ops.new_dynamic_label();
                let done = self.ops.new_dynamic_label();
                self.load_immediate(11, tag::VALUE_HOLE);
                dynasm!(self.ops ; .arch x64
                    ; cmp [Rq(base) + r10 * 8], r11 ; je =>hole
                    ; mov Rq(destination), [Rq(base) + r10 * 8] ; jmp =>done ; =>hole);
                self.emit_hole_undefined(node, destination);
                dynasm!(self.ops ; .arch x64 ; =>done);
            }
            E::Int8 => {
                dynasm!(self.ops ; .arch x64 ; movsx Rd(Self::gp(result)), BYTE [Rq(base) + r10])
            }
            E::Uint8 | E::Uint8Clamped => {
                dynasm!(self.ops ; .arch x64 ; movzx Rd(Self::gp(result)), BYTE [Rq(base) + r10])
            }
            E::Int16 => {
                dynasm!(self.ops ; .arch x64 ; movsx Rd(Self::gp(result)), WORD [Rq(base) + r10 * 2])
            }
            E::Uint16 => {
                dynasm!(self.ops ; .arch x64 ; movzx Rd(Self::gp(result)), WORD [Rq(base) + r10 * 2])
            }
            E::Int32 => {
                dynasm!(self.ops ; .arch x64 ; mov Rd(Self::gp(result)), [Rq(base) + r10 * 4])
            }
            E::PackedInt32 => {
                dynasm!(self.ops ; .arch x64 ; mov Rd(Self::gp(result)), [Rq(base) + r10 * 8])
            }
            E::Uint32 => {
                let exit = self.eager_exit(node, DeoptReason::LostPrecision);
                dynasm!(self.ops ; .arch x64
                    ; mov r11d, [Rq(base) + r10 * 4] ; test r11d, r11d ; js =>exit
                    ; mov Rd(Self::gp(result)), r11d);
            }
            E::Float32 => {
                dynasm!(self.ops ; .arch x64 ; cvtss2sd Rx(Self::fp(result)), DWORD [Rq(base) + r10 * 4])
            }
            E::Float64 => {
                dynasm!(self.ops ; .arch x64 ; movsd Rx(Self::fp(result)), [Rq(base) + r10 * 8])
            }
        }
    }

    fn emit_store_element(
        &mut self,
        element: E,
        base: u8,
        index: u8,
        value: Location,
    ) -> Result<(), Unsupported> {
        dynasm!(self.ops ; .arch x64 ; mov r10d, Rd(index));
        match (element, value) {
            (E::Boxed, Location::Gp(value)) => {
                dynasm!(self.ops ; .arch x64 ; mov [Rq(base) + r10 * 8], Rq(value))
            }
            (E::Int8 | E::Uint8, Location::Gp(value)) => {
                dynasm!(self.ops ; .arch x64 ; mov BYTE [Rq(base) + r10], Rb(value))
            }
            (E::Int16 | E::Uint16, Location::Gp(value)) => {
                dynasm!(self.ops ; .arch x64 ; mov WORD [Rq(base) + r10 * 2], Rw(value))
            }
            (E::Int32 | E::Uint32, Location::Gp(value)) => {
                dynasm!(self.ops ; .arch x64 ; mov [Rq(base) + r10 * 4], Rd(value))
            }
            (E::PackedInt32, Location::Gp(value)) => dynasm!(self.ops ; .arch x64
                ; mov r11d, Rd(value) ; mov [Rq(base) + r10 * 8], r11),
            (E::Float32, Location::Fp(value)) => {
                dynasm!(self.ops ; .arch x64 ; cvtsd2ss xmm15, Rx(value) ; movss [Rq(base) + r10 * 4], xmm15)
            }
            (E::Float64, Location::Fp(value)) => {
                dynasm!(self.ops ; .arch x64 ; movsd [Rq(base) + r10 * 8], Rx(value))
            }
            (E::Uint8Clamped, Location::Gp(value)) => {
                let zero = self.ops.new_dynamic_label();
                let ready = self.ops.new_dynamic_label();
                dynasm!(self.ops ; .arch x64
                    ; mov r11d, Rd(value) ; test r11d, r11d ; js =>zero
                    ; cmp r11d, 255 ; jle =>ready ; mov r11d, 255 ; jmp =>ready
                    ; =>zero ; xor r11d, r11d ; =>ready
                    ; mov BYTE [Rq(base) + r10], r11b);
            }
            (E::Uint8Clamped, Location::Fp(value)) => {
                self.emit_clamped_double_store(base, index, value)
            }
            _ => return Err(Unsupported::OperandShape("x86 graph element store operand")),
        }
        Ok(())
    }

    fn emit_clamped_double_store(&mut self, base: u8, index: u8, value: u8) {
        let zero = self.ops.new_dynamic_label();
        let maximum = self.ops.new_dynamic_label();
        let increment = self.ops.new_dynamic_label();
        let store = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch x64
            ; pxor xmm15, xmm15 ; ucomisd Rx(value), xmm15 ; jp =>zero ; jbe =>zero);
        self.load_immediate(10, 255_f64.to_bits());
        dynasm!(self.ops ; .arch x64 ; movq xmm15, r10 ; ucomisd Rx(value), xmm15 ; jae =>maximum
            ; cvttsd2si r11d, Rx(value) ; cvtsi2sd xmm15, r11d);
        self.load_immediate(10, 0.5_f64.to_bits());
        dynasm!(self.ops ; .arch x64 ; sub rsp, 16 ; mov [rsp], r10);
        self.sp_delta += 16;
        dynasm!(self.ops ; .arch x64 ; addsd xmm15, QWORD [rsp] ; add rsp, 16);
        self.sp_delta -= 16;
        // This noncollecting packet contains only scalar bits. No exit or slot
        // access runs while it is reserved, so canonical frame geometry stays
        // balanced and no safepoint can observe it.
        dynasm!(self.ops ; .arch x64
            ; ucomisd Rx(value), xmm15 ; jb =>store ; ja =>increment
            ; test r11d, 1 ; jz =>store
            ; =>increment ; inc r11d ; jmp =>store
            ; =>zero ; xor r11d, r11d ; jmp =>store
            ; =>maximum ; mov r11d, 255
            ; =>store ; mov r10d, Rd(index) ; mov BYTE [Rq(base) + r10], r11b);
    }
}
