//! AArch64 named-property IC sites for the template compiler.
//!
//! # Contents
//! - An observed own-field bank gets one inline address calculation, with
//!   an exact live shape and bank guard. A cold site calls the shared IC
//!   directly. Both use the same slot and committed runtime miss.
//! - Exotic length reads, static intrinsic-prototype reads on non-ordinary
//!   receivers (primitive strings, functions, collections), and the value
//!   barrier after an inline store.
//!
//! # Invariants
//! - The observed bank selects emission. The live slot still supplies the
//!   shape, bank and displacement when the site executes.
//! - The inline path cannot collect or reenter and carries no safepoint. A
//!   field-summary membership miss uses a noncollecting metadata leaf. The
//!   receiver pointer is recomputed from the rooted frame slot on every access.
//! - The slot base derives from the fresh header (in-object slots) or the
//!   out-of-line slab handle — never a cached body pointer that the moving
//!   collector could dangle.
//! - Pointer-valued stores run the generational write barrier; primitive
//!   stores skip it. Every slot stores the complete runtime `Value` word.
//! - The active frame publishes and traces the complete register window.
//!   The shared routine receives boxed values read from that window;
//!   setters, proxies, exceptions, reentry and moving GC complete without
//!   replay.
//! - Every miss precedes effects.
//!
//! # See also
//! - [`super::values`] — slot compression/decompression primitives.
//! - `otter_vm::property_ic` — the slot layout the inline path reads.

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, aarch64::Assembler, dynasm};
use otter_vm::JitCompileSnapshot;
use otter_vm::jit::{JitInlineFieldBank, PROPERTY_IC_LAYOUT as IC};
use otter_vm::native_abi as abi;

use super::ic_probe;
use super::values::{CellTest, emit_cell_test, emit_load_symbol_u64, emit_store_reg};
use crate::artifact::relocation::{RelocationCapture, RelocationTarget};
use crate::entry::{OBJECT_BODY_TYPE_TAG, Unsupported, reg_offset};

/// Route the shared routine's `NativeResultPair` status in `x1`.
fn emit_shared_status(ops: &mut Assembler, throw_value: DynamicLabel, fatal: DynamicLabel) {
    dynasm!(ops
        ; .arch aarch64
        ; cbz x1, >completed
        ; cmp x1, abi::NativeResultStatus::Throw as u32
        ; b.eq =>throw_value
        ; b =>fatal
        ; completed:
    );
}

/// `X(slot)` = the site's IC slot address.
fn emit_slot_address(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    byte_pc: u32,
    ic_slot: u64,
    slot: u8,
) {
    emit_load_symbol_u64(
        ops,
        relocations,
        slot,
        ic_slot,
        RelocationTarget::PropertyIcSlot {
            function_id: view.code_block.id,
            byte_pc,
        },
    );
}

/// Inline own-field selection: `X(receiver)` an ordinary object whose shape
/// equals the slot's own-field pair and the current displacement selects the
/// expected bank. Returns the base register; w14 holds the byte displacement.
/// Neither input is clobbered on a miss.
fn emit_inline_own_field(
    ops: &mut Assembler,
    view: &JitCompileSnapshot,
    receiver: u8,
    slot: u8,
    bank: JitInlineFieldBank,
    miss: DynamicLabel,
) -> u8 {
    let layout = view.field_layout;
    emit_cell_test(ops, receiver, CellTest::IsNotCell, miss);
    dynasm!(ops ; .arch aarch64
        ; cbz X(receiver), =>miss
        ; ldrb w14, [X(receiver)]
        ; cmp w14, OBJECT_BODY_TYPE_TAG
        ; b.ne =>miss
        ; ldr w15, [X(receiver), view.object_shape_byte]
        ; ldp w13, w14, [X(slot), IC.inline_shape_byte as i32]
        ; cmp w15, w13
        ; b.ne =>miss
    );
    match bank {
        JitInlineFieldBank::Object => {
            dynasm!(ops ; .arch aarch64 ; tbnz w14, 31, =>miss);
            receiver
        }
        JitInlineFieldBank::Slab => {
            dynasm!(ops ; .arch aarch64
                ; tbz w14, 31, =>miss
                ; ldr w16, [X(receiver), layout.slab_handle_byte]
                ; cbz w16, =>miss
                ; and x17, X(receiver), #0xffff_ffff_0000_0000
                ; add x16, x17, x16
                ; mvn w14, w14);
            16
        }
    }
}

/// Where a static intrinsic read leaves its value.
#[derive(Clone, Copy)]
pub(super) enum IntrinsicLoadOutput {
    /// The register-window slot at this frame offset.
    Slot(u32),
    /// `x0`, as a method lookup hands its callee to the call. Only primitive
    /// string and RegExp receivers read here: the committed resolution of
    /// any other receiver records call feedback the optimizer consumes.
    Result,
}

impl IntrinsicLoadOutput {
    fn emit(self, ops: &mut Assembler) {
        match self {
            Self::Slot(offset) => dynasm!(ops ; .arch aarch64 ; str x9, [x19, offset]),
            Self::Result => dynasm!(ops ; .arch aarch64 ; mov x0, x9),
        }
    }
}

/// Static intrinsic-prototype reads: a receiver of an intrinsic body type
/// (primitive string, RegExp, closure, collection) reading a data slot of its
/// pinned realm prototype, a closure's own `prototype` slot, or a RegExp's
/// own `lastIndex` body slot. These
/// programs describe realm intrinsics, not site feedback; a miss falls
/// through to the site's IC. A hit leaves the value at `output` and branches
/// to `done`.
pub(super) fn emit_intrinsic_loads(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    byte_pc: u32,
    obj_off: u32,
    output: IntrinsicLoadOutput,
    done: DynamicLabel,
) {
    use crate::template::intrinsic_loads::{IntrinsicLoad, intrinsic_loads};
    use otter_vm::JitCacheIrOp as Op;
    let loads = intrinsic_loads(view, byte_pc, matches!(output, IntrinsicLoadOutput::Result));
    if loads.is_empty() {
        return;
    }
    // Every read proves a receiver that is not an ordinary object: an
    // immediate or an ordinary object skips them all at once.
    let skip = ops.new_dynamic_label();
    dynasm!(ops ; .arch aarch64 ; ldr x9, [x19, obj_off]);
    super::values::emit_cell_test(ops, 9, super::values::CellTest::IsNotCell, skip);
    dynasm!(ops ; .arch aarch64
        ; ldrb w16, [x9]
        ; cmp w16, OBJECT_BODY_TYPE_TAG
        ; b.eq =>skip
    );
    for (index, load) in loads.into_iter().enumerate() {
        let next = ops.new_dynamic_label();
        if index != 0 {
            dynasm!(ops ; .arch aarch64 ; ldr x9, [x19, obj_off]);
        }
        match load {
            IntrinsicLoad::ClosurePrototype => {
                ic_probe::emit_closure_prototype_load(ops, view, 9, 9, next);
            }
            // An exotic body's own data slot; the prefix above proved a cell.
            IntrinsicLoad::BodySlot(slot) => dynasm!(ops ; .arch aarch64
                ; ldrb w16, [x9]
                ; cmp w16, u32::from(slot.type_tag)
                ; b.ne =>next
                ; ldr x9, [x9, slot.byte]
            ),
            IntrinsicLoad::Holder {
                projection,
                guards,
                field,
            } => {
                match *projection {
                    Op::LoadIntrinsicPrototype { target, .. } => {
                        ic_probe::emit_intrinsic_prototype_header(
                            ops,
                            relocations,
                            view,
                            target,
                            byte_pc,
                            20,
                            next,
                        );
                    }
                    Op::LoadArrayExpando { layout, .. } => {
                        crate::arm64::property_ic::emit_array_expando(ops, layout, 9, 15, next);
                    }
                    _ => unreachable!("classified storage projection"),
                }
                for op in guards {
                    match *op {
                        Op::GuardShape { shape, .. } => {
                            ic_probe::emit_check_shape_identity(ops, view, 15, shape, next);
                        }
                        Op::GuardDictionaryLayout { layout, .. } => {
                            ic_probe::emit_dictionary_layout_guard(
                                ops,
                                relocations,
                                view,
                                15,
                                layout,
                                next,
                            );
                        }
                        Op::GuardPrototypeValidity { validity } => {
                            super::values::emit_prototype_validity_guard(
                                ops,
                                relocations,
                                validity,
                                14,
                                next,
                            );
                        }
                        _ => {}
                    }
                }
                ic_probe::emit_load_field(ops, relocations, view, 15, field, next);
            }
        }
        output.emit(ops);
        dynasm!(ops ; .arch aarch64 ; b =>done ; =>next);
    }
    dynasm!(ops ; .arch aarch64 ; =>skip);
}

/// Emit `dst = obj.name`: inline own field, then the shared `LoadIC`.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_load_property(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    shared_probes: &crate::routines::RoutineRequest<'_>,
    view: &JitCompileSnapshot,
    dst: u16,
    object: u16,
    byte_pc: u32,
    array_length: bool,
    throw_value: DynamicLabel,
    fatal: DynamicLabel,
) -> Result<(), Unsupported> {
    use super::shared_property::{LOAD_RECEIVER, LOAD_SLOT};
    let access = view
        .property_accesses
        .get(&byte_pc)
        .filter(|access| access.ic_slot != 0 && view.cage_base != 0)
        .ok_or(Unsupported::OperandShape("named load without an IC slot"))?;
    let obj_off = reg_offset(object)?;
    let dst_off = reg_offset(dst)?;
    let done = ops.new_dynamic_label();

    if array_length {
        let have_length = ops.new_dynamic_label();
        let not_length = ops.new_dynamic_label();
        dynasm!(ops ; .arch aarch64 ; ldr x9, [x19, obj_off]);
        ic_probe::emit_exotic_length_fast(ops, view, have_length, not_length);
        dynasm!(ops
            ; .arch aarch64
            ; =>have_length
            ; str x9, [x19, dst_off]
            ; b =>done
            ; =>not_length
        );
    }

    emit_intrinsic_loads(
        ops,
        relocations,
        view,
        byte_pc,
        obj_off,
        IntrinsicLoadOutput::Slot(dst_off),
        done,
    );
    emit_slot_address(ops, relocations, view, byte_pc, access.ic_slot, LOAD_SLOT);
    dynasm!(ops ; .arch aarch64 ; ldr X(LOAD_RECEIVER), [x19, obj_off]);
    if let Some(bank) = access.inline_field {
        let shared = ops.new_dynamic_label();
        let base = emit_inline_own_field(ops, view, LOAD_RECEIVER, LOAD_SLOT, bank, shared);
        dynasm!(ops ; .arch aarch64
            ; ldr x9, [X(base), w14, uxtw]
            ; str x9, [x19, dst_off]
            ; b =>done
            ; =>shared);
    }
    super::shared_property::emit_call(
        ops,
        relocations,
        shared_probes,
        crate::routines::Routine::Load,
    );
    emit_shared_status(ops, throw_value, fatal);
    emit_store_reg(ops, 0, dst)?;
    dynasm!(ops ; .arch aarch64 ; =>done);
    Ok(())
}

/// Emit `obj.name = value`: inline own field, then the shared `StoreIC`.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_store_property(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    shared_probes: &crate::routines::RoutineRequest<'_>,
    view: &JitCompileSnapshot,
    object: u16,
    value: u16,
    byte_pc: u32,
    throw_value: DynamicLabel,
    fatal: DynamicLabel,
) -> Result<(), Unsupported> {
    use super::shared_property::{STORE_RECEIVER, STORE_SLOT, STORE_VALUE};
    let access = view
        .property_accesses
        .get(&byte_pc)
        .filter(|access| access.ic_slot != 0 && view.cage_base != 0)
        .ok_or(Unsupported::OperandShape("named store without an IC slot"))?;
    let obj_off = reg_offset(object)?;
    let src_off = reg_offset(value)?;
    let done = ops.new_dynamic_label();

    emit_slot_address(ops, relocations, view, byte_pc, access.ic_slot, STORE_SLOT);
    dynasm!(ops ; .arch aarch64 ; ldr X(STORE_RECEIVER), [x19, obj_off]);
    dynasm!(ops ; .arch aarch64 ; ldr X(STORE_VALUE), [x19, src_off]);
    if let Some(bank) = access.inline_field {
        let shared = ops.new_dynamic_label();
        let base = emit_inline_own_field(ops, view, STORE_RECEIVER, STORE_SLOT, bank, shared);
        dynasm!(ops ; .arch aarch64
            ; str X(STORE_VALUE), [X(base), w14, uxtw]
            ; ldr W(STORE_SLOT), [X(STORE_SLOT), IC.inline_owner_byte]);
        super::shared_property::emit_call(
            ops,
            relocations,
            shared_probes,
            crate::routines::Routine::StoreTail,
        );
        dynasm!(ops ; .arch aarch64 ; b =>done ; =>shared);
    }
    super::shared_property::emit_call(
        ops,
        relocations,
        shared_probes,
        crate::routines::Routine::Store,
    );
    emit_shared_status(ops, throw_value, fatal);
    dynasm!(ops ; .arch aarch64 ; =>done);
    Ok(())
}
