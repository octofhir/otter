//! Executable x86 private-LAB proofs of the production literal encoders.
//!
//! # Contents
//! - Exact empty/static shells, Int32, double and tagged slabs and multiword hole maps.
//! - Source-realm and limit misses, exact cursor progress and late results.
//! - The native base loads recover the live slab address or a null handle.
//!
//! # Invariants
//! - The expected slab offset comes from the low word of its actual LAB address.
//! - These poisoned host buffers never enter the GC cage or collector.
//! - The emitted System V fixture preserves all nonvolatile registers it uses.
//! - Tests execute the production fit encoder and inspect its complete bytes;
//!   real moving-GC and native-generation proofs belong to runtime fixtures.

use super::*;
use crate::CompiledCode;
use crate::allocation::{AllocationValue, EmptyLiteralLayout};
use crate::artifact::relocation::RelocationCapture;
use crate::entry::{VALUE_HOLE, VALUE_UNDEFINED};
use otter_gc::lab::LinearAllocationArea;
use otter_vm::jit::{
    JitAllocationSite, JitArrayLiteralAllocationPlan, JitEmptyArrayAllocationPlan,
    JitEmptyObjectAllocationPlan, JitObjectLiteralAllocationPlan, JitSiteMode,
};
use otter_vm::{
    Value,
    native_abi::{CallRequest, JitCtx, NativeResultPair, VmThread},
    value::tag,
};

const POISON: u64 = 0xcafe_1357_2468_abcd;
const OLD_RESULT: usize = 0x1357;

#[derive(Clone)]
enum Layout {
    Empty(EmptyLiteralLayout),
    Object(JitObjectLiteralAllocationPlan),
    Array(JitArrayLiteralAllocationPlan),
}

fn put32(words: &mut [u64], byte: u32, value: u32) {
    words[byte as usize / 8] |= u64::from(value) << (byte % 8 * 8);
}

/// The header word a cell of `site` is born with when the marking flag reads
/// `marking`: an old cell carved while marking runs is black.
fn born(site: JitAllocationSite, marking: u8, word: u64) -> u64 {
    if site.mode == JitSiteMode::Old && marking != 0 {
        word | u64::from(otter_vm::jit::JIT_GC_BLACK_COLOR)
            << (8 * otter_vm::jit::JIT_HEADER_FLAGS_BYTE)
    } else {
        word
    }
}

fn execute(
    layout: &Layout,
    site: JitAllocationSite,
    values: &[u64],
    fits: bool,
    expected_realm: u32,
    actual_realm: u32,
    regs: LabRegisters,
) {
    // The committed result register is excluded from all initialization temps.
    assert!(
        ![
            regs.buffer,
            regs.candidate,
            regs.end,
            regs.scratch,
            regs.size
        ]
        .contains(&0)
    );
    let numeric = values
        .iter()
        .all(|bits| *bits == VALUE_HOLE || *bits & tag::NUMBER_TAG != 0);
    let dense = match layout {
        Layout::Array(plan) => Some(if numeric { plan.numeric } else { plan.tagged }),
        _ => None,
    };
    let bytes = match layout {
        Layout::Empty(EmptyLiteralLayout::Object(plan)) => plan.cell_bytes,
        Layout::Empty(EmptyLiteralLayout::Array(plan)) => plan.cell_bytes,
        Layout::Object(plan) => plan.cell_bytes,
        Layout::Array(_) => {
            let plan = dense.unwrap();
            plan.shell.cell_bytes + plan.slab_bytes
        }
    };
    let mut words = vec![POISON; bytes as usize / 8 + 2];
    let start = words[1..].as_mut_ptr() as usize;
    // Odd input counts supply the old-window marking mask.
    let marking = u8::from(values.len() % 2 == 1);
    let mut lab = LinearAllocationArea::for_old(
        start,
        start + bytes as usize - usize::from(!fits),
        marking != 0,
    );
    // Both windows name one host buffer, so either placement carves it.
    let lab_ptr: *mut LinearAllocationArea = &mut lab;
    let mut thread = VmThread::empty();
    thread.active_realm_cell = std::ptr::addr_of!(actual_realm) as u64;
    let mut ctx = JitCtx {
        thread: &mut thread,
        native_frame: std::ptr::null_mut(),
        error: std::ptr::null_mut(),
        generated_depth_limit: u64::MAX,
        global_this_offset: std::ptr::null(),
        native_stack_limit: 0,
        generated_feedback_clean: 1,
        alloc_window: otter_vm::jit::JitMachineAllocationWindow {
            lab: lab_ptr,
            old_lab: lab_ptr,
        },
        runtime_stats: std::ptr::null_mut(),
        pending_call: CallRequest::EMPTY,
        completion: NativeResultPair::success(Value::UNDEFINED),
        completion_destination: u32::MAX,
        completion_generation: 0,
    };
    let mut ops = Assembler::new().unwrap();
    let entry = ops.offset();
    let slow = ops.new_dynamic_label();
    let done = ops.new_dynamic_label();
    let stack = (values.len() as u32 * 8).next_multiple_of(16);
    // Preserve the full nonvolatile bank because alternate allocator recipes
    // exercise RBX/R12 as well as volatile GP temporaries.
    dynasm!(ops ; .arch x64
        ; push rbx ; push rbp ; push r12 ; push r13 ; push r14 ; push r15
        ; mov r15, rdi ; sub rsp, stack as i32
    );
    for index in 0..values.len() {
        let byte = index as i32 * 8;
        dynasm!(ops ; .arch x64 ; mov r10, [rsi + byte] ; mov [rsp + byte], r10);
    }
    crate::x86_64::values::emit_load_u64(&mut ops, 0, OLD_RESULT as u64);
    let inputs = values
        .iter()
        .enumerate()
        .map(|(index, bits)| {
            if index.is_multiple_of(2) {
                AllocationValue::StackByte(index as u32 * 8)
            } else {
                AllocationValue::Constant(*bits)
            }
        })
        .collect::<Vec<_>>();
    let view = otter_vm::JitCompileSnapshot::without_feedback(0, 0, 0, vec![]);
    let transitions = crate::entry::TransitionTable::resolve();
    let mut relocations = RelocationCapture::default();
    match layout {
        Layout::Empty(plan) => emit_empty_literal(&mut ops, 15, expected_realm, *plan, regs, slow),
        Layout::Object(plan) => emit_object_literal(
            &mut ops,
            &mut relocations,
            &crate::routines::fixture_routines(&view, &transitions),
            &view,
            15,
            expected_realm,
            plan,
            site,
            &vec![
                crate::field_store::FieldStoreOwner {
                    owner_shape: 0,
                    stored_shapes: smallvec::SmallVec::new(),
                    nullish_mask: 0,
                    int32: false,
                    double: false,
                    int32_constant: None,
                };
                inputs.len()
            ],
            &inputs,
            regs,
            slow,
        ),
        Layout::Array(plan) => emit_array_literal(
            &mut ops,
            15,
            expected_realm,
            *plan,
            site,
            &inputs,
            regs,
            slow,
        ),
    }
    if matches!(
        layout,
        Layout::Array(_) | Layout::Empty(EmptyLiteralLayout::Array(_))
    ) {
        // The nullable Graph operation permits the result to reuse its input.
        let slab_byte = otter_vm::jit::JitArrayStorage::current().slab_byte;
        dynasm!(ops ; .arch x64 ; mov rax, Rq(regs.candidate));
        crate::x86_64::fields::emit_nullable_dense_data(&mut ops, 0, 0, slab_byte);
        if let Some(plan) = dense {
            crate::x86_64::fields::emit_dense_data(&mut ops, regs.candidate, 10);
            let offset = (plan.shell.cell_bytes + plan.data_byte) as i32;
            dynasm!(ops ; .arch x64
                ; lea r11, [Rq(regs.candidate) + offset]
                ; cmp r10, r11 ; jne =>slow
                ; cmp rax, r11 ; jne =>slow);
        } else {
            dynasm!(ops ; .arch x64 ; test rax, rax ; jnz =>slow);
        }
    }
    dynasm!(ops ; .arch x64
        ; mov rax, Rq(regs.candidate) ; jmp =>done ; =>slow ; =>done
        ; add rsp, stack as i32
        ; pop r15 ; pop r14 ; pop r13 ; pop r12 ; pop rbp ; pop rbx ; ret
    );
    let code =
        CompiledCode::new(&crate::CodeMemory::new(), ops.finalize().unwrap(), entry).unwrap();
    // SAFETY: the private System V function receives valid bounded host
    // inputs and LAB, preserves every nonvolatile GP and exact stack, and
    // neither calls the VM nor exposes the fabricated host cells to GC.
    let call: extern "sysv64" fn(*mut JitCtx, *const u64) -> usize =
        unsafe { std::mem::transmute(code.entry_ptr()) };
    let result = call(&mut ctx, values.as_ptr());
    let array = matches!(
        layout,
        Layout::Array(_) | Layout::Empty(EmptyLiteralLayout::Array(_))
    );
    // A tenured array is carved only numeric.
    let accepted = fits
        && actual_realm == expected_realm
        && (!array || expected_realm == 0)
        && !(site.mode == JitSiteMode::Old && matches!(layout, Layout::Array(_)) && !numeric);
    assert_eq!(result, if accepted { start } else { OLD_RESULT });
    assert_eq!(words[0], POISON);
    assert_eq!(*words.last().unwrap(), POISON);
    if !accepted {
        assert_eq!(lab.top, start, "miss has no publication effect");
        assert!(
            words.iter().all(|word| *word == POISON),
            "miss has no initialization effect"
        );
    } else {
        assert_eq!(lab.top, start + bytes as usize);
        let body = &words[1..words.len() - 1];
        if matches!(layout, Layout::Array(_)) {
            let byte = otter_vm::jit::JitArrayStorage::current().exotic_byte as usize;
            assert_eq!(
                byte + 4,
                otter_vm::jit::JitArrayLayout::current().expando_byte as usize
            );
            assert!(byte.is_multiple_of(8));
            assert_eq!(
                body[byte / 8],
                0,
                "native shell publishes both rare and expando edges null"
            );
        }

        let mut expected = vec![0; body.len()];
        match layout {
            Layout::Empty(EmptyLiteralLayout::Object(plan)) => {
                expected[0] = plan.header_word;
                put32(&mut expected, plan.shape_byte, plan.shape);
                for byte in plan.initial_value_bytes() {
                    expected[byte as usize / 8] = VALUE_UNDEFINED;
                }
            }
            Layout::Empty(EmptyLiteralLayout::Array(plan)) => {
                expected[0] = plan.header_word;
                expected[1] = plan.map_word;
            }
            Layout::Object(plan) => {
                expected[0] = born(site, marking, site.header_word(plan.header_word));
                put32(&mut expected, plan.shape_byte, plan.shape);
                for index in 0..plan.inline_capacity {
                    let byte = plan
                        .fields
                        .inline_byte(otter_vm::object::FieldLocation::inline(index));
                    expected[byte as usize / 8] = values
                        .get(index as usize)
                        .copied()
                        .unwrap_or(VALUE_UNDEFINED);
                }
            }
            Layout::Array(_) => {
                let plan = dense.unwrap();
                let slab = plan.shell.cell_bytes as usize / 8;
                let holes = values.iter().filter(|bits| **bits == VALUE_HOLE).count();
                let storage = otter_vm::jit::JitArrayStorage::current();
                // A hole contributes only a bitmap bit. A double anywhere
                // in the literal widens even the preceding integer slots.
                let int32 = numeric
                    && values.iter().all(|&bits| {
                        bits == VALUE_HOLE || Value::from_immediate_bits(bits).as_i32().is_some()
                    });
                let kind = u32::from(if !numeric {
                    storage.tagged_kind
                } else if int32 && holes == 0 {
                    storage.packed_int32_kind
                } else if int32 {
                    storage.holey_int32_kind
                } else if holes == 0 {
                    storage.numeric.packed_kind
                } else {
                    storage.numeric.holey_kind
                });
                expected[0] = born(site, marking, site.header_word(plan.shell.header_word));
                expected[slab] = if site.mode == JitSiteMode::Old {
                    born(site, marking, site.header_word(plan.slab_header_word))
                } else {
                    plan.slab_header_word
                };
                put32(
                    &mut expected,
                    plan.shell_slab_byte,
                    (start + plan.shell.cell_bytes as usize) as u32,
                );
                expected[1] = plan.shell.map_word;
                put32(&mut expected, plan.shell_length_byte, values.len() as u32);
                put32(&mut expected, plan.shell_len_byte, values.len() as u32);
                put32(&mut expected, plan.shell_capacity_byte, values.len() as u32);
                put32(&mut expected, plan.shell_kind_byte, kind);
                let tail = &mut expected[slab..];
                put32(tail, plan.capacity_byte, values.len() as u32);
                put32(tail, plan.len_byte, values.len() as u32);
                put32(
                    tail,
                    plan.hole_count_byte,
                    if numeric { holes as u32 } else { 0 },
                );
                put32(tail, plan.kind_byte, kind);
                put32(tail, plan.dirty_start_byte, u32::MAX);
                for (index, bits) in values.iter().copied().enumerate() {
                    tail[plan.data_byte as usize / 8 + index] = if !numeric {
                        bits
                    } else if bits == VALUE_HOLE {
                        0
                    } else if int32 {
                        let value = Value::from_immediate_bits(bits).as_i32().unwrap();
                        u64::from(value as u32)
                    } else {
                        Value::from_immediate_bits(bits)
                            .as_number()
                            .unwrap()
                            .as_f64()
                            .to_bits()
                    };
                    if numeric && bits == VALUE_HOLE {
                        tail[plan.bitmap_byte as usize / 8 + index / 64] |= 1 << (index % 64);
                    }
                }
            }
        }
        assert_eq!(
            body, expected,
            "entire shell/slab payload, including padding"
        );
    }
}

const RECIPES: [LabRegisters; 2] = [
    LabRegisters {
        buffer: 1,
        candidate: 2,
        end: 3,
        scratch: 6,
        size: 11,
    },
    LabRegisters {
        buffer: 12,
        candidate: 9,
        end: 7,
        scratch: 8,
        size: 11,
    },
];

#[test]
fn native_empty_fit_and_pre_effect_realm_limit_misses_keep_late_result() {
    let layouts = [
        Layout::Empty(EmptyLiteralLayout::Object(
            JitEmptyObjectAllocationPlan::new(4096),
        )),
        Layout::Empty(EmptyLiteralLayout::Array(
            JitEmptyArrayAllocationPlan::default(),
        )),
    ];
    for regs in RECIPES {
        for layout in &layouts {
            let site = JitAllocationSite::default();
            execute(layout, site, &[], true, 0, 0, regs);
            execute(layout, site, &[], false, 0, 0, regs);
            execute(layout, site, &[], true, 0, 1, regs);
            execute(layout, site, &[], true, 1, 1, regs);
        }
    }
}

#[test]
fn native_literal_bulk_homes_and_numeric_holes_initialize_and_count_exact_cells() {
    let fields = otter_vm::object::FieldLayout::current();
    let object = JitObjectLiteralAllocationPlan {
        shape: 4096,
        shape_byte: 8,
        cell_bytes: fields.cell_bytes(64) as u32,
        header_word: JitEmptyObjectAllocationPlan::new(4096).header_word & 0xffff_ffff
            | ((fields.cell_bytes(64) as u64) << 32),
        inline_capacity: 64,
        value_count: 63,
        fields,
    };
    let object_values = (0..63)
        .map(|index| Value::number_i32(index).to_bits())
        .collect::<Vec<_>>();
    let numeric = vec![
        Value::number_i32(-17).to_bits(),
        Value::number_f64(-0.0).to_bits(),
        Value::number_f64(f64::NAN).to_bits(),
        Value::number_f64(f64::INFINITY).to_bits(),
        Value::number_f64(0.5).to_bits(),
    ];
    let packed = [i32::MIN, -1, 0, i32::MAX].map(|n| Value::number_i32(n).to_bits());
    let mut holes = (0..240)
        .map(|index| Value::number_i32(index).to_bits())
        .collect::<Vec<_>>();
    for index in [0, 63, 64, 127, 239] {
        holes[index] = VALUE_HOLE;
    }
    let mut mixed_holes = holes.clone();
    mixed_holes[238] = Value::number_f64(-0.5).to_bits();
    let tagged = vec![
        VALUE_UNDEFINED,
        Value::number_i32(4).to_bits(),
        VALUE_HOLE,
        0x1000,
    ];
    fn array(values: &[u64]) -> (Layout, &[u64]) {
        (
            Layout::Array(JitArrayLiteralAllocationPlan::new(values.len()).unwrap()),
            values,
        )
    }
    for regs in RECIPES {
        for (layout, values) in [
            (Layout::Object(object.clone()), object_values.as_slice()),
            array(&packed),
            array(&numeric),
            array(&holes),
            array(&mixed_holes),
            array(&tagged),
        ] {
            for mode in [JitSiteMode::Young, JitSiteMode::Track, JitSiteMode::Old] {
                let site = JitAllocationSite {
                    id: 0x2a5,
                    record: 0,
                    mode,
                };
                execute(&layout, site, values, true, 0, 0, regs);
                execute(&layout, site, values, false, 0, 0, regs);
                execute(&layout, site, values, true, 0, 1, regs);
                execute(&layout, site, values, true, 1, 1, regs);
            }
        }
    }
}

/// Selected records alone decide observation: an all-zero literal emits
/// neither the observer leaf nor the LAB buffer reload an observing one needs.
#[test]
fn zero_records_emit_no_observation_and_keep_the_buffer_live() {
    let fields = otter_vm::object::FieldLayout::current();
    let plan = JitObjectLiteralAllocationPlan {
        shape: 4096,
        shape_byte: 8,
        cell_bytes: fields.cell_bytes(4) as u32,
        header_word: JitEmptyObjectAllocationPlan::new(4096).header_word,
        inline_capacity: 4,
        value_count: 2,
        fields,
    };
    let regs = LabRegisters {
        buffer: 0,
        candidate: 1,
        end: 2,
        scratch: 3,
        size: 11,
    };
    let context = 15u8;
    let reload = {
        let mut ops = Assembler::new().unwrap();
        dynasm!(ops ; .arch x64 ; mov Rq(regs.buffer), [Rq(context) + crate::entry::ALLOC_WINDOW_LAB_OFFSET as i32]);
        ops.finalize().unwrap().to_vec()
    };
    let view = otter_vm::JitCompileSnapshot::without_feedback(0, 0, 0, vec![]);

    for observed in [false, true] {
        let records: Vec<_> = (0..2)
            .map(|index| crate::field_store::FieldStoreOwner {
                owner_shape: if observed && index == 1 { 8192 } else { 0 },
                stored_shapes: smallvec::smallvec![4096],
                nullish_mask: 0,
                int32: false,
                double: false,
                int32_constant: None,
            })
            .collect();
        let mut ops = Assembler::new().unwrap();
        let slow = ops.new_dynamic_label();
        let mut relocations = RelocationCapture::new(true);
        let transitions = crate::entry::TransitionTable::resolve();
        emit_object_literal(
            &mut ops,
            &mut relocations,
            &crate::routines::fixture_routines(&view, &transitions),
            &view,
            15,
            0,
            &plan,
            JitAllocationSite::default(),
            &records,
            &[
                AllocationValue::Constant(VALUE_UNDEFINED),
                AllocationValue::StackByte(0),
            ],
            regs,
            slow,
        );
        dynasm!(ops ; .arch x64 ; =>slow ; ret);
        let code = ops.finalize().unwrap();
        let reloads = code
            .windows(reload.len())
            .filter(|window| *window == reload.as_slice())
            .count();
        assert_eq!(
            reloads,
            1 + usize::from(observed),
            "probe, then publication"
        );
        let json = relocations.render(&code).unwrap().json;
        assert_eq!(json.contains("fieldObserve"), observed);
    }
}
