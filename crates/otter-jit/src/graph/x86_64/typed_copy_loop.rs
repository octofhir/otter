//! SSE2 single-byte and sixteen-byte steps for fixed typed-view copies.
//!
//! # Invariants
//! Wider writes prove bounds, loop limit, poll budget and forward-copy
//! ordering, including repeated earlier bytes within one view. The scalar path commits the already checked and loaded byte.

use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};

use super::{Codegen, NodeId, Repr};

impl Codegen<'_> {
    pub(super) fn emit_copy_uint8_step(&mut self, node: NodeId, within: bool) {
        let assigned = self.allocation.node(node);
        let gp = |index: usize| Self::gp(assigned.inputs[index]);
        let (source, target, source_len, target_len) = (gp(0), gp(1), gp(2), gp(3));
        let (index, fuel, first) = (gp(4), gp(6), gp(7));
        let result = Self::gp(assigned.result.expect("copy step"));
        let scalar = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch x64 ; cmp Rq(fuel), 16 ; jl =>scalar);
        if self.graph.node(self.graph.node(node).inputs[5]).repr == Repr::Float64 {
            let limit = Self::fp(assigned.inputs[5]);
            dynasm!(self.ops ; .arch x64
                ; cvttsd2si r11d, Rx(limit)
                ; cvtsi2sd xmm15, r11d ; ucomisd xmm15, Rx(limit) ; jp =>scalar ; jne =>scalar);
        } else {
            let limit = gp(5);
            dynasm!(self.ops ; .arch x64 ; mov r11d, Rd(limit));
        }
        dynasm!(self.ops ; .arch x64
            ; sub r11d, Rd(index) ; cmp r11d, 16 ; jl =>scalar);
        if within {
            self.emit_within_uint8_packet(
                [source, target, source_len, target_len],
                first,
                result,
                scalar,
                done,
            );
            return;
        }
        dynasm!(self.ops ; .arch x64
            ; lea r10d, [Rq(index) + 15]
            ; cmp Rq(source_len), r10 ; jbe =>scalar
            ; cmp Rq(target_len), r10 ; jbe =>scalar
            ; mov r11, Rq(target) ; sub r11, Rq(source) ; cmp r11, 16 ; jb =>scalar
            ; mov r10d, Rd(index)
            ; movdqu xmm15, [Rq(source) + r10] ; movdqu [Rq(target) + r10], xmm15
            ; mov Rd(result), 16 ; jmp =>done
            ; =>scalar ; mov r10d, Rd(index) ; mov [Rq(target) + r10], Rb(first)
            ; mov Rd(result), 1 ; =>done);
    }
    /// A same-view copy may read bytes already produced in this packet.
    /// Keep forward load/store order for those overlap distances.
    fn emit_within_uint8_packet(
        &mut self,
        [base, length, from, to]: [u8; 4],
        first: u8,
        result: u8,
        scalar: dynasmrt::DynamicLabel,
        done: dynasmrt::DynamicLabel,
    ) {
        let vector = self.ops.new_dynamic_label();
        let fill = self.ops.new_dynamic_label();
        let written = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch x64
            ; lea r10d, [Rq(from) + 15] ; test r10d, r10d ; js =>scalar
            ; cmp Rq(length), r10 ; jbe =>scalar
            ; lea r11d, [Rq(to) + 16] ; test r11d, r11d ; js =>scalar
            ; sub r11d, 1
            ; cmp Rq(length), r11 ; jbe =>scalar
            ; mov r10d, Rd(from) ; mov r11d, Rd(to)
            ; lea r10, [Rq(base) + r10] ; lea r11, [Rq(base) + r11]
            ; mov Rq(result), r11 ; sub Rq(result), r10
            ; jz =>written
            ; cmp Rq(result), 16 ; jae =>vector
            ; cmp Rq(result), 1 ; je =>fill);
        for offset in 0..16 {
            dynasm!(self.ops ; .arch x64
                ; movzx Rd(result), BYTE [r10 + offset] ; mov [r11 + offset], Rb(result));
        }
        dynasm!(self.ops ; .arch x64
            ; jmp =>written
            ; =>vector
            ; movdqu xmm15, [r10] ; movdqu [r11], xmm15 ; jmp =>written
            ; =>fill
            ; movzx Rd(result), BYTE [r10] ; movd xmm15, Rd(result)
            ; punpcklbw xmm15, xmm15 ; pshuflw xmm15, xmm15, 0 ; pshufd xmm15, xmm15, 0
            ; movdqu [r11], xmm15
            ; =>written
            ; mov Rd(result), 16 ; jmp =>done
            ; =>scalar ; mov r10d, Rd(to) ; mov [Rq(base) + r10], Rb(first)
            ; mov Rd(result), 1 ; =>done);
    }
}
