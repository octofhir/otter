//! Executable shared-probe geometry with no collector-owned test pointers.
//!
//! # Contents
//! - One exact key carries inherited reads and receiver append actions.
//! - Full input/canary preservation and untouched pre-effect refusals.
//! - Live inline/slab bounds and independent own writable authorization.
//! - Source-shape stability invalidation with independent holder/child bytes.
//!
//! # Invariants
//! The aligned host arena models the scalar native DTO; it never enters GC.
//! FieldLayout and source metadata come from the existing VM snapshot. The
//! model explicitly assigns nonoverlapping object/shape offsets; its shape-ID
//! offset is fixture-only. VM/runtime tests own actual
//! table publication, descriptor semantics, weak clearing and moving roots.
//!
//! # See also
//! - [`super::emit_store`] owns the emitted append and overwrite effects.

use super::*;
use crate::CompiledCode;
use otter_bytecode::{BytecodeModule, Function, FunctionCodeBuilder, Op, SourceKind};
use otter_vm::{ExecutionContext, Value, object::ShapeState};
use std::sync::atomic::AtomicU32;

const POISON: u64 = 0xbadc_0ffe_2468_1357;
const CANARY: u64 = 0x51a7_6d9b_2468_1357;
const SHAPE_ID_BYTE: u32 = 160;
const ROW_BYTES: usize = 64;
/// The matching (third) way of the table's one set.
const ROW: usize = 2 * ROW_BYTES;
const RECEIVER: usize = 512;
const HOLDER: usize = 1024;
const RECEIVER_SHAPE: usize = 1536;
const HOLDER_SHAPE: usize = 2048;
const CHILD: usize = 2560;
const ROOT: usize = 3072;
const SLAB: usize = 3584;

fn snapshot() -> JitCompileSnapshot {
    let mut code = FunctionCodeBuilder::new();
    code.push(Op::ReturnUndefined, &[]);
    ExecutionContext::from_module(
        BytecodeModule {
            module: "property-action-geometry.js".into(),
            template_sites: vec![],
            source_kind: SourceKind::JavaScript,
            functions: vec![Function {
                id: 0,
                name: "<main>".into(),
                locals: 1,
                code: code.finish(),
                ..Function::default()
            }],
            constants: vec![],
            module_resolutions: vec![],
            module_inits: vec![],
            lazy_environments: Vec::new(),
            function_source: None,
        },
        Default::default(),
    )
    .expect("verified layout")
    .jit_compile_snapshot(0)
    .map(|mut view| {
        // CodeBlock snapshots leave allocation geometry unset. This host model
        // explicitly separates header/type, shape/exotic/slab and inline banks.
        view.object_shape_byte = 8;
        view.object_exotic_handle_byte = 16;
        view.shape_state_byte = 8;
        view.shape_inline_capacity_byte = 9;
        view.shape_stable_byte = 10;
        view.shape_watched_byte = 11;
        view.shape_prototype_byte = 16;
        view.shape_lookup.parent_byte = 24;
        view.shape_lookup.field_byte = 28;
        // The real layout: shape, slab handle, exotic handle, then inline words.
        assert!(view.field_layout.slab_handle_byte >= view.object_shape_byte + 4);
        assert!(view.field_layout.slab_handle_byte + 4 <= view.object_exotic_handle_byte);
        assert!(view.object_exotic_handle_byte + 4 <= view.field_layout.inline_values_byte);
        view
    })
    .expect("VM source metadata and explicit host geometry")
}

fn put<T: Copy>(arena: &mut [u64], byte: usize, value: T) {
    assert!(byte + std::mem::size_of::<T>() <= std::mem::size_of_val(arena));
    // SAFETY: initialized aligned host words cover every DTO scalar. Byte-sized
    // fields can be unaligned; no reference to a fabricated VM body is formed.
    unsafe {
        arena
            .as_mut_ptr()
            .cast::<u8>()
            .add(byte)
            .cast::<T>()
            .write_unaligned(value)
    };
}
fn get<T: Copy>(arena: &[u64], byte: usize) -> T {
    assert!(byte + std::mem::size_of::<T>() <= std::mem::size_of_val(arena));
    // SAFETY: same initialized host arena as put; no collector consumes it.
    unsafe {
        arena
            .as_ptr()
            .cast::<u8>()
            .add(byte)
            .cast::<T>()
            .read_unaligned()
    }
}
fn offset(arena: &[u64], byte: usize) -> u32 {
    (arena.as_ptr() as usize + byte) as u32
}
fn address(arena: &[u64], byte: usize) -> u64 {
    (arena.as_ptr() as usize + byte) as u64
}
fn assert_stability(arena: &[u64], view: &JitCompileSnapshot, source: u8) {
    for (shape, expected) in [(RECEIVER_SHAPE, source), (HOLDER_SHAPE, 1), (CHILD, 1)] {
        assert_eq!(
            get::<u8>(arena, shape + view.shape_stable_byte as usize),
            expected,
            "shape at {shape}"
        );
    }
}
fn put_offset(arena: &mut [u64], field: usize, target: usize) {
    let compressed = offset(arena, target);
    put(arena, field, compressed);
}

fn prepare(arena: &mut [u64], view: &mut JitCompileSnapshot, proof: &AtomicU32) {
    assert!(
        view.shape_state_byte < SHAPE_ID_BYTE && view.shape_inline_capacity_byte < SHAPE_ID_BYTE
    );
    let first = address(arena, 0) & !u64::from(u32::MAX);
    assert_eq!(first, address(arena, SLAB + 256) & !u64::from(u32::MAX));
    view.cage_base = first as usize;
    for object in [RECEIVER, HOLDER] {
        put(arena, object, u64::from(OBJECT_BODY_TYPE_TAG));
    }
    for (object, shape) in [(RECEIVER, RECEIVER_SHAPE), (HOLDER, HOLDER_SHAPE)] {
        put_offset(arena, object + view.object_shape_byte as usize, shape);
    }
    for (shape, id) in [(RECEIVER_SHAPE, 7u64), (HOLDER_SHAPE, 8), (CHILD, 9)] {
        put(arena, shape + SHAPE_ID_BYTE as usize, id);
        put(arena, shape + view.shape_inline_capacity_byte as usize, 2u8);
        put(arena, shape + view.shape_stable_byte as usize, 1u8);
        put(arena, shape + view.shape_watched_byte as usize, 0u8);
        put(
            arena,
            shape + view.shape_state_byte as usize,
            ShapeState::EXTENSIBLE_MASK,
        );
    }
    put_offset(arena, ROOT + view.shape_prototype_byte as usize, HOLDER);
    put_offset(
        arena,
        CHILD + view.shape_lookup.parent_byte as usize,
        RECEIVER_SHAPE,
    );
    put(
        arena,
        CHILD + view.shape_lookup.field_byte as usize,
        otter_vm::object::FieldLocation::inline(1).cache_key(),
    );

    put(
        arena,
        HOLDER + view.field_layout.inline_values_byte as usize,
        Value::number_i32(77).to_bits(),
    );
    put(
        arena,
        RECEIVER + view.field_layout.inline_values_byte as usize,
        Value::number_i32(11).to_bits(),
    );
    put(
        arena,
        RECEIVER + view.field_layout.inline_values_byte as usize + 8,
        Value::UNDEFINED.to_bits(),
    );
    // Atom zero is the first real interned name. The first two ways collide
    // in one component; only the third full key matches.
    put(arena, 0, 7u64);
    put(arena, 8, 123u32);
    put(arena, ROW_BYTES, 123u64);
    put(arena, ROW_BYTES + 8, 0u32);
    let row = ROW;
    put(arena, row, 7u64);
    put(arena, row + 8, 0u32);
    put(arena, row + 12, PropertyLoadAction::InheritedData as u8);
    put(arena, row + 13, PropertyStoreAction::AddOwn as u8);
    put(arena, row + 14, 0u16);
    put(arena, row + 16, 1u16);
    put(arena, row + 18, true);
    // Slot 0 lies in the holder's inline bank.
    put(arena, row + 20, view.field_layout.inline_values_byte);
    put(arena, row + 24, view.field_layout.inline_values_byte + 8);
    put_offset(arena, row + 28, HOLDER_SHAPE);
    put_offset(arena, row + 32, ROOT);
    put_offset(arena, row + 36, CHILD);
    put(arena, row + 40, 0u32);
    put(arena, row + 44, 0u32);
    put(arena, row + 48, proof as *const AtomicU32 as usize);
    put(arena, row + 56, proof as *const AtomicU32 as usize);
    view.property_action_cache = Some(JitPropertyActionCache {
        table_addr: arena.as_ptr() as usize,
        entry_bytes: ROW_BYTES as u32,
        set_mask: 0,
        ways: 4,
        receiver_shape_id_byte: 0,
        atom_byte: 8,
        load_action_byte: 12,
        store_action_byte: 13,
        load_slot_byte: 14,
        load_writable_byte: 18,
        load_word_byte: 20,
        store_word_byte: 24,
        holder_shape_byte: 28,
        holder_root_byte: 32,
        target_shape_byte: 36,
        store_owner_byte: 40,
        load_validity_byte: 48,
        store_guard_byte: 56,
        shape_id_byte: SHAPE_ID_BYTE,
        hash_multiplier: 0x9e37_79b9_7f4a_7c15,
        hash_atom_shift: 32,
        hash_shift: 64,
    });
}

fn executable(view: &JitCompileSnapshot, store: bool, alias: bool) -> CompiledCode {
    let mut ops = Assembler::new().unwrap();
    let entry = ops.offset();
    let miss = ops.new_dynamic_label();
    let done = ops.new_dynamic_label();
    let mut relocations = RelocationCapture::default();
    dynasm!(ops ; .arch aarch64 ; mov x12, x0 ; mov x9, x1 ; mov x3, x2 ; mov w14, wzr);
    for register in [4, 5, 6] {
        emit_load_u64(&mut ops, register, CANARY);
    }
    emit_load_u64(&mut ops, 7, CANARY);
    dynasm!(ops ; .arch aarch64 ; fmov d0, x7);
    if store {
        emit_store(
            &mut ops,
            &mut relocations,
            view,
            14,
            [12, 9],
            [10, 11, 13, 15],
            false,
            miss,
        );
        dynasm!(ops ; .arch aarch64 ; mov x0, #1);
    } else if alias {
        dynasm!(ops ; .arch aarch64 ; mov x9, x12);
        emit_load(
            &mut ops,
            &mut relocations,
            view,
            14,
            9,
            [10, 11, 13, 15],
            9,
            false,
            miss,
        );
        dynasm!(ops ; .arch aarch64 ; mov x0, x9);
    } else {
        emit_load(
            &mut ops,
            &mut relocations,
            view,
            14,
            12,
            [10, 11, 13, 15],
            0,
            false,
            miss,
        );
    }
    dynasm!(ops ; .arch aarch64 ; b =>done ; =>miss);
    emit_load_u64(&mut ops, 0, POISON);
    dynasm!(ops ; .arch aarch64 ; =>done
        ; stp x4, x5, [x3] ; str x6, [x3, #16] ; str d0, [x3, #24]
        ; str x12, [x3, #32] ; ret);
    CompiledCode::new(&crate::CodeMemory::new(), ops.finalize().unwrap(), entry).unwrap()
}
fn run(code: &CompiledCode, arena: &mut [u64], value: Value) -> u64 {
    let receiver = address(arena, RECEIVER);
    let mut observed = [0u64; 5];
    // SAFETY: this allocation-free emitted leaf has exactly this platform ABI;
    // code and all scalar inputs remain alive through the synchronous call.
    let call: extern "C" fn(u64, u64, *mut u64) -> u64 =
        unsafe { std::mem::transmute(code.entry_ptr()) };
    let result = call(receiver, value.to_bits(), observed.as_mut_ptr());
    assert_eq!(observed, [CANARY, CANARY, CANARY, CANARY, receiver]);
    result
}

#[test]
fn emitted_actions_keep_inherited_reads_append_slots_and_pre_effect_misses_independent() {
    let proof = AtomicU32::new(1);
    let mut arena = vec![0u64; 640];
    let mut view = snapshot();
    prepare(&mut arena, &mut view, &proof);
    let before = arena.clone();
    for alias in [false, true] {
        let code = executable(&view, false, alias);
        assert_eq!(
            run(&code, &mut arena, Value::UNDEFINED),
            Value::number_i32(77).to_bits()
        );
        assert_eq!(arena, before);
    }
    put(&mut arena, ROW + 12, PropertyLoadAction::OwnData as u8);
    put(&mut arena, ROW + 13, PropertyStoreAction::Unknown as u8);
    put(&mut arena, ROW + 18, false);
    put_offset(&mut arena, ROW + 28, RECEIVER_SHAPE);
    let own = executable(&view, false, true);
    let before_own = arena.clone();
    assert_eq!(
        run(&own, &mut arena, Value::UNDEFINED),
        Value::number_i32(11).to_bits()
    );
    assert_eq!(arena, before_own);
    // The same inherited action must decline a holder that is no longer
    // ordinary: becoming a dictionary installs another shape (a shape's
    // state never changes), which the recorded holder shape no longer names.
    prepare(&mut arena, &mut view, &proof);
    put(
        &mut arena,
        CHILD + view.shape_state_byte as usize,
        ShapeState::DICTIONARY_MASK,
    );
    put_offset(&mut arena, HOLDER + view.object_shape_byte as usize, CHILD);
    let held = executable(&view, false, false);
    let before_held = arena.clone();
    assert_eq!(run(&held, &mut arena, Value::UNDEFINED), POISON);
    assert_eq!(arena, before_held);
    prepare(&mut arena, &mut view, &proof);
    let code = executable(&view, true, false);
    assert_eq!(run(&code, &mut arena, Value::number_i32(999)), 1);
    assert_eq!(
        get::<u64>(
            &arena,
            RECEIVER + view.field_layout.inline_values_byte as usize + 8
        ),
        Value::number_i32(999).to_bits()
    );
    assert_eq!(
        get::<u64>(
            &arena,
            HOLDER + view.field_layout.inline_values_byte as usize
        ),
        Value::number_i32(77).to_bits()
    );
    assert_eq!(
        get::<u32>(&arena, RECEIVER + view.object_shape_byte as usize),
        offset(&arena, CHILD)
    );
    assert_stability(&arena, &view, 0);

    // Shape state is immutable and the table records no store fact for a
    // prototype, opaque, dictionary or non-extensible source shape, so the
    // probe tests none.
    for failure in [0, 1, 2, 3, 6, 7, 9] {
        prepare(&mut arena, &mut view, &proof);
        match failure {
            0 => put(&mut arena, ROW + 8, 10u32), // full key mismatch
            1 => put(&mut arena, ROW + 13, PropertyStoreAction::Unknown as u8),
            2 => {
                put(&mut arena, ROW + 36, 0u32);
                put(&mut arena, ROW + 56, 3u64); // runtime-only layout id
            }
            3 => proof.store(0, std::sync::atomic::Ordering::Relaxed),
            6 => put_offset(
                &mut arena,
                CHILD + view.shape_lookup.parent_byte as usize,
                HOLDER_SHAPE,
            ),
            7 => {
                put(&mut arena, ROW + 24, otter_vm::jit::slot_word::SLAB);
                put(
                    &mut arena,
                    RECEIVER + view.field_layout.slab_handle_byte as usize,
                    0u32,
                );
            }
            // Code relies on the shape staying stable: the runtime store
            // fires it.
            9 => put(
                &mut arena,
                RECEIVER_SHAPE + view.shape_watched_byte as usize,
                otter_vm::code_dependencies::ShapeFact::Stable as u8,
            ),
            _ => unreachable!(),
        }
        let before = arena.clone();
        let code = executable(&view, true, false);
        assert_eq!(
            run(&code, &mut arena, Value::number_i32(999)),
            POISON,
            "failure {failure}"
        );
        assert_eq!(arena, before, "pre-effect failure {failure}");
        assert_stability(&arena, &view, 1);
        proof.store(1, std::sync::atomic::Ordering::Relaxed);
    }
    prepare(&mut arena, &mut view, &proof);
    put(&mut arena, ROW + 12, PropertyLoadAction::Unknown as u8);
    put(&mut arena, ROW + 13, PropertyStoreAction::OwnWritable as u8);
    put(&mut arena, ROW + 16, 2u16);
    // Slot 2 is the first slab word; Top covers every value.
    put(
        &mut arena,
        ROW + 24,
        otter_vm::jit::slot_word::SLAB | otter_vm::jit::slot_word::ANY,
    );
    put(
        &mut arena,
        RECEIVER_SHAPE + view.shape_state_byte as usize,
        0u8,
    );
    let slab = offset(&arena, SLAB);
    put(
        &mut arena,
        RECEIVER + view.field_layout.slab_handle_byte as usize,
        slab,
    );
    put(
        &mut arena,
        SLAB + view.field_layout.slab_capacity_byte as usize,
        1u32,
    );
    let shape_before = get::<u32>(&arena, RECEIVER + view.object_shape_byte as usize);
    let code = executable(&view, true, false);
    assert_eq!(run(&code, &mut arena, Value::number_i32(555)), 1);
    assert_eq!(
        get::<u64>(&arena, SLAB + view.field_layout.slab_words_byte as usize),
        Value::number_i32(555).to_bits()
    );
    assert_eq!(
        get::<u32>(&arena, RECEIVER + view.object_shape_byte as usize),
        shape_before
    );
    assert_stability(&arena, &view, 1);
    put(
        &mut arena,
        SLAB + view.field_layout.slab_capacity_byte as usize,
        0u32,
    );
    let before = arena.clone();
    assert_eq!(run(&code, &mut arena, Value::number_i32(999)), POISON);
    assert_eq!(arena, before);
    assert_stability(&arena, &view, 1);
    // A summary holding Int32 alone covers an Int32 overwrite; any other
    // class misses before anything is written.
    put(
        &mut arena,
        SLAB + view.field_layout.slab_capacity_byte as usize,
        1u32,
    );
    put(
        &mut arena,
        ROW + 24,
        otter_vm::jit::slot_word::SLAB | otter_vm::jit::slot_word::INT32,
    );
    assert_eq!(run(&code, &mut arena, Value::number_i32(321)), 1);
    assert_eq!(
        get::<u64>(&arena, SLAB + view.field_layout.slab_words_byte as usize),
        Value::number_i32(321).to_bits()
    );
    let before = arena.clone();
    assert_eq!(run(&code, &mut arena, Value::UNDEFINED), POISON);
    assert_eq!(arena, before);
}

#[test]
fn shape_directory_reads_live_banks_and_rejects_accessor_and_shared_suffix() {
    let mut arena = vec![0u64; 640];
    let mut view = snapshot();
    view.shape_property_count_byte = 40;
    view.shape_lookup = otter_vm::object::ShapeLookupLayout {
        keys_byte: 24,
        parent_byte: 28,
        atom_byte: 32,
        accessor_byte: 36,
        field_byte: 44,
        capacity_byte: 4,
        entries_byte: 8,
        entry_bytes: 16,
    };
    let atom = 0x1_0431;
    let capacity = 8u32;
    let bucket = otter_vm::object::ShapeLookupLayout::atom_hash(atom) & (capacity * 2 - 1);
    let directory = ROOT;
    let bucket_byte = directory + 8 + capacity as usize * 16 + bucket as usize * 8;
    put(&mut arena, RECEIVER, u64::from(OBJECT_BODY_TYPE_TAG));
    put_offset(
        &mut arena,
        RECEIVER + view.object_shape_byte as usize,
        RECEIVER_SHAPE,
    );
    put(
        &mut arena,
        RECEIVER_SHAPE + view.shape_inline_capacity_byte as usize,
        2u8,
    );
    put(&mut arena, RECEIVER_SHAPE + 40, 4u32);
    put_offset(&mut arena, RECEIVER_SHAPE + 24, directory);
    put(&mut arena, directory + 4, capacity);
    put_offset(
        &mut arena,
        RECEIVER + view.field_layout.slab_handle_byte as usize,
        SLAB,
    );
    put(
        &mut arena,
        SLAB + view.field_layout.slab_capacity_byte as usize,
        2u32,
    );
    let inline_value = Value::number_i32(41).to_bits();
    let suffix_value = Value::number_i32(73).to_bits();
    put(
        &mut arena,
        RECEIVER + view.field_layout.inline_values_byte as usize + 8,
        inline_value,
    );
    put(
        &mut arena,
        SLAB + view.field_layout.slab_words_byte as usize + 8,
        suffix_value,
    );
    for alias in [false, true] {
        let mut ops = Assembler::new().unwrap();
        let entry = ops.offset();
        let miss = ops.new_dynamic_label();
        let done = ops.new_dynamic_label();
        dynasm!(ops ; .arch aarch64 ; mov x12, x0 ; mov x3, x2);
        for register in [4, 5, 6, 7] {
            emit_load_u64(&mut ops, register, CANARY);
        }
        dynasm!(ops ; .arch aarch64 ; fmov d0, x7);
        crate::arm64::shape_lookup::emit_load(
            &mut ops,
            &mut RelocationCapture::default(),
            &view,
            atom,
            12,
            [9, 10, 11, 15],
            if alias { 12 } else { 0 },
            None,
            miss,
        );
        if alias {
            dynasm!(ops ; .arch aarch64 ; mov x0, x12);
        }
        dynasm!(ops ; .arch aarch64 ; b =>done ; =>miss);
        emit_load_u64(&mut ops, 0, POISON);
        dynasm!(ops ; .arch aarch64 ; =>done ; ret);
        let code =
            CompiledCode::new(&crate::CodeMemory::new(), ops.finalize().unwrap(), entry).unwrap();
        // SAFETY: emitted allocation-free leaf follows the platform C ABI.
        let call: extern "C" fn(u64, u64, *mut u64) -> u64 =
            unsafe { std::mem::transmute(code.entry_ptr()) };
        let receiver = address(&arena, RECEIVER);
        let probe = || call(receiver, 0, std::ptr::null_mut());
        let packed = u64::from(atom) << 32;
        put(&mut arena, bucket_byte, packed | 2);
        assert_eq!(probe(), inline_value);
        put(&mut arena, bucket_byte, packed | 2);
        put(
            &mut arena,
            RECEIVER + view.field_layout.inline_values_byte as usize + 8,
            otter_vm::Value::double(41.0).to_bits(),
        );
        assert_eq!(
            probe(),
            otter_vm::Value::double(41.0).to_bits(),
            "directory preserves integral Double words"
        );
        put(
            &mut arena,
            RECEIVER + view.field_layout.inline_values_byte as usize + 8,
            Value::UNDEFINED.to_bits(),
        );
        assert_eq!(probe(), Value::UNDEFINED.to_bits());
        put(
            &mut arena,
            RECEIVER + view.field_layout.inline_values_byte as usize + 8,
            inline_value,
        );
        put(&mut arena, bucket_byte, packed | 4);
        assert_eq!(probe(), suffix_value);
        put(&mut arena, bucket_byte, packed | 5);
        assert_eq!(probe(), POISON);
        put(&mut arena, bucket_byte, packed | 2 | (1 << 16));
        assert_eq!(probe(), POISON);
        put(&mut arena, bucket_byte, 0u64);
        assert_eq!(probe(), POISON);
        // A short chain has no directory. The matching transition's count
        // selects its logical slot rather than the receiver's last slot.
        put(&mut arena, RECEIVER_SHAPE + 24, 0u32);
        put(&mut arena, RECEIVER_SHAPE + 32, atom);
        put(&mut arena, RECEIVER_SHAPE + 40, 2u32);
        put(
            &mut arena,
            RECEIVER_SHAPE + 44,
            otter_vm::object::FieldLocation::inline(1).cache_key(),
        );
        assert_eq!(probe(), inline_value);
        put(
            &mut arena,
            RECEIVER_SHAPE + 44,
            otter_vm::object::FieldLocation::inline(1).cache_key(),
        );
        put(
            &mut arena,
            RECEIVER + view.field_layout.inline_values_byte as usize + 8,
            otter_vm::Value::double(41.0).to_bits(),
        );
        assert_eq!(
            probe(),
            otter_vm::Value::double(41.0).to_bits(),
            "chain preserves integral Double words"
        );
        put(
            &mut arena,
            RECEIVER + view.field_layout.inline_values_byte as usize + 8,
            Value::UNDEFINED.to_bits(),
        );
        assert_eq!(probe(), Value::UNDEFINED.to_bits());
        put(
            &mut arena,
            RECEIVER + view.field_layout.inline_values_byte as usize + 8,
            inline_value,
        );
        put(
            &mut arena,
            RECEIVER_SHAPE + 44,
            otter_vm::object::FieldLocation::inline(1).cache_key(),
        );
        put(&mut arena, RECEIVER_SHAPE + 36, 1u8);
        assert_eq!(probe(), POISON);
        put(&mut arena, RECEIVER_SHAPE + 36, 0u8);
        put(&mut arena, RECEIVER_SHAPE + 40, 4u32);
        put_offset(&mut arena, RECEIVER_SHAPE + 24, directory);
    }
}

#[test]
fn own_hits_fill_the_keyed_site_cache_under_the_key_atom() {
    use otter_vm::jit::PROPERTY_IC_LAYOUT as IC;
    let proof = AtomicU32::new(1);
    let mut arena = vec![0u64; 640];
    let mut view = snapshot();
    prepare(&mut arena, &mut view, &proof);
    put(&mut arena, ROW + 12, PropertyLoadAction::OwnData as u8);
    put(&mut arena, ROW + 13, PropertyStoreAction::Unknown as u8);
    put_offset(&mut arena, ROW + 28, RECEIVER_SHAPE);
    let mut table = vec![0u64; 2 * IC.site_cache_entries as usize];
    let mut slot = vec![0u64; 64];
    slot[IC.site_cache_byte as usize / 8] = table.as_mut_ptr() as u64;
    let mut ops = Assembler::new().unwrap();
    let entry = ops.offset();
    let miss = ops.new_dynamic_label();
    let done = ops.new_dynamic_label();
    let mut relocations = RelocationCapture::default();
    dynasm!(ops ; .arch aarch64 ; mov x12, x0 ; mov x2, x1 ; mov w14, wzr);
    emit_site_load(
        &mut ops,
        &mut relocations,
        &view,
        14,
        12,
        [10, 11, 13, 15],
        0,
        false,
        Some(SiteFill::Keyed { site: 2, atom: 14 }),
        miss,
    );
    dynasm!(ops ; .arch aarch64 ; b =>done ; =>miss);
    emit_load_u64(&mut ops, 0, POISON);
    dynasm!(ops ; .arch aarch64 ; =>done ; ret);
    let code =
        CompiledCode::new(&crate::CodeMemory::new(), ops.finalize().unwrap(), entry).unwrap();
    // SAFETY: this allocation-free emitted leaf has exactly this platform ABI.
    let call: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.entry_ptr()) };
    let value = call(address(&arena, RECEIVER), slot.as_ptr() as u64);
    assert_eq!(value, Value::number_i32(11).to_bits());
    // Shape identity 7 XOR atom 0 selects entry 7: the identity, then the
    // slot word with the atom in its high half.
    assert_eq!(table[14], 7);
    assert_eq!(table[15], u64::from(view.field_layout.inline_values_byte));
}

#[test]
fn named_store_revalidates_a_displaced_action_row() {
    use otter_vm::jit::PROPERTY_IC_LAYOUT as IC;

    let proof = AtomicU32::new(1);
    let mut arena = vec![0u64; 640];
    let mut view = snapshot();
    prepare(&mut arena, &mut view, &proof);
    let mut table = vec![0u64; IC.site_cache_entries as usize];
    let mut site = vec![0u64; IC.site_cache_byte as usize / 8 + 1];
    site[IC.site_cache_byte as usize / 8] = table.as_mut_ptr() as u64;

    let mut ops = Assembler::new().unwrap();
    let entry = ops.offset();
    let miss = ops.new_dynamic_label();
    dynasm!(ops ; .arch aarch64 ; mov x12, x0 ; mov w14, wzr);
    emit_site_store(
        &mut ops,
        &mut RelocationCapture::default(),
        &view,
        14,
        [12, 1],
        [10, 11, 13, 15],
        false,
        Some(2),
        miss,
    );
    dynasm!(ops ; .arch aarch64 ; movz x0, 1 ; ret ; =>miss ; mov x0, xzr ; ret);
    let code =
        CompiledCode::new(&crate::CodeMemory::new(), ops.finalize().unwrap(), entry).unwrap();
    // SAFETY: the fixture and its site table remain allocated through the
    // synchronous call. The emitted leaf uses the platform argument ABI.
    let call: extern "C" fn(u64, u64, *const u64) -> u64 =
        unsafe { std::mem::transmute(code.entry_ptr()) };
    let store = |arena: &mut [u64]| {
        call(
            address(arena, RECEIVER),
            Value::number_i32(999).to_bits(),
            site.as_ptr(),
        )
    };

    assert_eq!(store(&mut arena), 1);
    assert_eq!(table[7], address(&arena, ROW));
    prepare(&mut arena, &mut view, &proof);
    arena.copy_within(ROW / 8..(ROW + ROW_BYTES) / 8, 0);
    // Same receiver shape, different atom. The stale locator alone is
    // insufficient to authorize this row.
    put(&mut arena, ROW + 8, 123u32);
    put(&mut arena, ROW + 24, view.field_layout.inline_values_byte);
    assert_eq!(store(&mut arena), 1);
    assert_eq!(table[7], address(&arena, 0));
    assert_eq!(
        get::<u64>(
            &arena,
            RECEIVER + view.field_layout.inline_values_byte as usize
        ),
        Value::number_i32(11).to_bits(),
    );
    assert_eq!(
        get::<u64>(
            &arena,
            RECEIVER + view.field_layout.inline_values_byte as usize + 8
        ),
        Value::number_i32(999).to_bits(),
    );
}
