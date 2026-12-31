//! Exact tagged-to-Int32 projection in the Graph machine body.
//!
//! # Contents
//! - Int32 inputs fall through; Double inputs branch into the current island.
//! - The island stores compact, register-only conversion records.
//! - Segmented bodies keep the conversion local to bound island size.
//!
//! # Invariants
//! - Both lanes join before the result's allocated definition spill.
//! - No source register is overwritten before the last cold guard passes.

use super::{Codegen, DeoptReason, Int32Projection, NodeId};
use crate::arm64::index::{emit_tagged_double_int32, emit_tagged_int32_lane};
use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};

impl Codegen<'_> {
    pub(super) fn emit_integer_projection(
        &mut self,
        node: NodeId,
        source: u8,
        destination: u8,
        fp: u8,
        accepts_negative_zero: bool,
    ) {
        let reason = if accepts_negative_zero {
            DeoptReason::InvalidIndex
        } else {
            DeoptReason::WrongType
        };
        let miss = self.eager_exit(node, reason);
        if self.far {
            let integer = self.ops.new_dynamic_label();
            let done = self.ops.new_dynamic_label();
            dynasm!(self.ops ; .arch aarch64
                ; asr x16, X(source), #49 ; cmn x16, #1 ; b.eq =>integer);
            emit_tagged_double_int32(
                &mut self.ops,
                source,
                destination,
                fp,
                miss,
                accepts_negative_zero,
            );
            dynasm!(self.ops ; .arch aarch64
                ; b =>done ; =>integer ; mov W(destination), W(source) ; =>done);
            return;
        }
        let slow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        emit_tagged_int32_lane(&mut self.ops, source, destination, slow);
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        self.integer_projections.push(Int32Projection {
            slow,
            done,
            miss,
            source,
            destination,
            fp,
            accepts_negative_zero,
        });
    }

    pub(super) fn flush_integer_projections(&mut self) {
        for projection in self.integer_projections.drain(..) {
            let Int32Projection {
                slow,
                done,
                miss,
                source,
                destination,
                fp,
                accepts_negative_zero,
            } = projection;
            dynasm!(self.ops ; .arch aarch64 ; =>slow);
            emit_tagged_double_int32(
                &mut self.ops,
                source,
                destination,
                fp,
                miss,
                accepts_negative_zero,
            );
            dynasm!(self.ops ; .arch aarch64 ; b =>done);
        }
    }
}
