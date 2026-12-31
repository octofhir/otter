//! Exact numeric integer projections shared by native JIT tiers.
//!
//! # Contents
//! - [`emit_number_index`] accepts either legal numeric Value encoding.
//! - [`emit_tagged_double_int32`] preserves semantic Int32 facts.
//! - [`emit_index_key_atom`] names a signed Int32 key's property atom.
//!
//! # Invariants
//! - Index projection accepts `0..=i32::MAX`, treating negative zero as zero.
//! - Signed projection accepts the full Int32 range and rejects negative zero.
//! - The original key survives misses and hits with a distinct destination.
//! - Only explicit outputs/FP scratches and reserved r10/r11 change.
//! - Neither projection proves the physical Int32 tag of its input Value.
//! - An Int32 key's atom comes only from a matching line of the isolate's
//!   integer-key cache, whose hits are permanent; an unmatched line declines.

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm, x64::Assembler};
use otter_vm::value::tag::{DOUBLE_ENCODE_OFFSET, NUMBER_TAG};

/// Project a physical Int32 in place, or branch with the source untouched.
pub(crate) fn emit_tagged_int32_lane(
    ops: &mut Assembler,
    source: u8,
    destination: u8,
    double: DynamicLabel,
) {
    dynasm!(ops ; .arch x64
        ; mov r10, Rq(source) ; sar r10, 49 ; cmp r10, -1 ; jne =>double
        ; mov Rd(destination), Rd(source));
}

/// Project an exact signed Int32 Number, excluding negative zero. Only the
/// explicit destination/roundtrip FP register and r10/r11 change. The source
/// survives and the destination is written only after every guard passes.
fn emit_float64_int32(
    ops: &mut Assembler,
    source: u8,
    destination: u8,
    roundtrip: u8,
    miss: DynamicLabel,
    accepts_negative_zero: bool,
) {
    debug_assert_ne!(source, roundtrip);
    dynasm!(ops ; .arch x64
        ; cvttsd2si r10d, Rx(source) ; cvtsi2sd Rx(roundtrip), r10d
        ; ucomisd Rx(source), Rx(roundtrip) ; jp =>miss ; jne =>miss);
    if !accepts_negative_zero {
        let nonzero = ops.new_dynamic_label();
        dynasm!(ops ; .arch x64
            ; test r10d, r10d ; jnz =>nonzero
            ; movq r11, Rx(source) ; test r11, r11 ; js =>miss ; =>nonzero);
    }
    dynasm!(ops ; .arch x64 ; mov Rd(destination), r10d);
}

/// Project the non-Int32 lane of a tagged value to an exact signed Int32.
/// The caller has checked the Int32 tag. The source survives a miss and,
/// when distinct from the destination, a hit.
pub(crate) fn emit_tagged_double_int32(
    ops: &mut Assembler,
    source: u8,
    destination: u8,
    fp: u8,
    miss: DynamicLabel,
    accepts_negative_zero: bool,
) {
    debug_assert!(![10, 11].contains(&source));
    debug_assert_ne!(fp, 15);
    dynasm!(ops ; .arch x64
        ; mov r10, QWORD NUMBER_TAG as i64 ; test Rq(source), r10 ; jz =>miss
        ; mov r10, QWORD -(DOUBLE_ENCODE_OFFSET as i64)
        ; add r10, Rq(source) ; movq Rx(fp), r10);
    emit_float64_int32(ops, fp, destination, 15, miss, accepts_negative_zero);
}

pub(crate) fn emit_number_index(
    ops: &mut Assembler,
    source: u8,
    destination: u8,
    fp: u8,
    miss: DynamicLabel,
) {
    debug_assert_ne!(source, destination);
    debug_assert!(![10, 11].contains(&source) && ![10, 11].contains(&destination));
    let integer = ops.new_dynamic_label();
    let done = ops.new_dynamic_label();
    dynasm!(ops ; .arch x64
        ; mov r10, Rq(source) ; sar r10, 49 ; cmp r10, -1 ; je =>integer
        ; mov r10, QWORD NUMBER_TAG as i64 ; test Rq(source), r10 ; jz =>miss
        ; mov r10, QWORD DOUBLE_ENCODE_OFFSET as i64
        ; neg r10 ; add r10, Rq(source) ; movq Rx(fp), r10
        ; cvttsd2si Rd(destination), Rx(fp)
        ; test Rd(destination), Rd(destination) ; js =>miss
        ; cvtsi2sd Rx(fp), Rd(destination) ; movq r11, Rx(fp)
        ; btr r10, 63 ; cmp r10, r11 ; jne =>miss ; jmp =>done
        ; =>integer ; mov Rd(destination), Rd(source)
        ; test Rd(destination), Rd(destination) ; js =>miss
        ; =>done);
}

/// `Rd(atom)` = the property atom spelling the signed Int32 key in
/// `Rq(key)`, from the isolate's integer-key cache (`r15` holds the live
/// `JitCtx`); any other key, or an index the cache does not hold, goes to
/// `miss`. Only `Rd(atom)`, r10 and r11 change; the key survives.
pub(crate) fn emit_index_key_atom(ops: &mut Assembler, key: u8, atom: u8, miss: DynamicLabel) {
    debug_assert!(![10, 11].contains(&key) && ![10, 11, key].contains(&atom));
    let layout = otter_vm::jit::IndexAtomCacheLayout::CURRENT;
    dynasm!(ops ; .arch x64
        ; mov r10, Rq(key) ; sar r10, 49 ; cmp r10, -1 ; jne =>miss
        ; mov r10, [r15 + crate::entry::THREAD_OFFSET as i32]
        ; mov r10, [r10 + crate::entry::VM_THREAD_INDEX_ATOMS_OFFSET as i32]
        ; mov r11d, Rd(key) ; and r11d, layout.mask as i32
        ; shl r11d, layout.entry_shift as i8 ; add r10, r11
        ; cmp Rd(key), [r10 + layout.key_byte as i32] ; jne =>miss
        ; mov Rd(atom), [r10 + layout.atom_byte as i32]
        ; sub Rd(atom), 1 ; jb =>miss);
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_vm::Value;

    fn emit_exact_int32(
        ops: &mut Assembler,
        source: u8,
        destination: u8,
        fp: u8,
        miss: DynamicLabel,
    ) {
        let double = ops.new_dynamic_label();
        let done = ops.new_dynamic_label();
        emit_tagged_int32_lane(ops, source, destination, double);
        dynasm!(ops ; .arch x64 ; jmp =>done ; =>double);
        emit_tagged_double_int32(ops, source, destination, fp, miss, false);
        dynasm!(ops ; .arch x64 ; =>done);
    }

    #[test]
    fn native_exact_number_int32_accepts_double_and_preserves_source() {
        let mut ops = Assembler::new().unwrap();
        let entry = ops.offset();
        let miss = ops.new_dynamic_label();
        let check = ops.new_dynamic_label();
        let corrupt = ops.new_dynamic_label();
        dynasm!(ops ; .arch x64 ; mov r8, rdi ; mov r9, rsi ; movq xmm0, rsi);
        emit_exact_int32(&mut ops, 7, 2, 4, miss);
        dynasm!(ops ; .arch x64 ; jmp =>check ; =>miss ; mov rdx, -1
            ; =>check ; cmp rdi, r8 ; jne =>corrupt ; cmp rsi, r9 ; jne =>corrupt
            ; movq rax, xmm0 ; cmp rax, r9 ; jne =>corrupt ; mov rax, rdx ; ret
            ; =>corrupt ; mov rax, -2 ; ret);
        let code =
            crate::CompiledCode::new(&crate::CodeMemory::new(), ops.finalize().unwrap(), entry)
                .unwrap();
        // SAFETY: a noncollecting scalar leaf with two word inputs.
        let run: extern "sysv64" fn(u64, u64) -> u64 =
            unsafe { std::mem::transmute(code.entry_ptr()) };
        let mut aliased = Assembler::new().unwrap();
        let alias_entry = aliased.offset();
        let alias_miss = aliased.new_dynamic_label();
        emit_exact_int32(&mut aliased, 7, 7, 4, alias_miss);
        dynasm!(aliased ; .arch x64 ; =>alias_miss ; mov rax, rdi ; ret);
        let alias_code = crate::CompiledCode::new(
            &crate::CodeMemory::new(),
            aliased.finalize().unwrap(),
            alias_entry,
        )
        .unwrap();
        // SAFETY: the same leaf, reusing a dead input register for its result.
        let run_alias: extern "sysv64" fn(u64) -> u64 =
            unsafe { std::mem::transmute(alias_code.entry_ptr()) };
        let mut cases = Vec::new();
        for number in [i32::MIN, -71, -1, 0, 71, i32::MAX] {
            let expected = u64::from(number as u32);
            cases.push((Value::number_i32(number), expected));
            cases.push((Value::double(f64::from(number)), expected));
        }
        for number in [
            -0.0,
            -0.5,
            0.5,
            -2147483649.0,
            2147483648.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            cases.push((Value::double(number), u64::MAX));
        }
        cases.extend([
            (Value::undefined(), u64::MAX),
            (Value::null(), u64::MAX),
            (Value::boolean(true), u64::MAX),
        ]);
        // Exercise the cell encoding as raw machine input without constructing a handle.
        assert_eq!(run(0x1000, 0x1234_5678_9abc_def0), u64::MAX);
        assert_eq!(run_alias(0x1000), 0x1000);
        for (value, expected) in cases {
            assert_eq!(run(value.to_bits(), 0x1234_5678_9abc_def0), expected);
            assert_eq!(
                run_alias(value.to_bits()),
                if expected == u64::MAX {
                    value.to_bits()
                } else {
                    expected
                },
            );
        }
    }

    #[test]
    fn native_number_index_accepts_double_and_preserves_key_on_miss() {
        let mut ops = Assembler::new().unwrap();
        let entry = ops.offset();
        let miss = ops.new_dynamic_label();
        let check = ops.new_dynamic_label();
        let corrupt = ops.new_dynamic_label();
        dynasm!(ops ; .arch x64 ; mov r8, rdi ; mov r9, rsi ; movq xmm0, rsi);
        emit_number_index(&mut ops, 7, 2, 4, miss);
        dynasm!(ops ; .arch x64 ; jmp =>check ; =>miss ; mov rdx, -1
            ; =>check ; cmp rdi, r8 ; jne =>corrupt ; cmp rsi, r9 ; jne =>corrupt
            ; movq rax, xmm0 ; cmp rax, r9 ; jne =>corrupt ; mov rax, rdx ; ret
            ; =>corrupt ; mov rax, -2 ; ret);
        let code =
            crate::CompiledCode::new(&crate::CodeMemory::new(), ops.finalize().unwrap(), entry)
                .unwrap();
        // SAFETY: a noncollecting scalar leaf with two word inputs.
        let run: extern "sysv64" fn(u64, u64) -> u64 =
            unsafe { std::mem::transmute(code.entry_ptr()) };
        let mut cases = vec![(Value::number_i32(0), 0), (Value::number_i32(71), 71)];
        for number in [0.0, -0.0, 71.0, f64::from(i32::MAX)] {
            cases.push((Value::double(number), number as u64));
        }
        for number in [
            -1.0,
            -0.5,
            0.5,
            2147483648.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            cases.push((Value::double(number), u64::MAX));
        }
        cases.extend([
            (Value::number_i32(-1), u64::MAX),
            (Value::undefined(), u64::MAX),
            (Value::null(), u64::MAX),
            (Value::boolean(true), u64::MAX),
        ]);
        // Exercise the cell encoding as raw machine input without constructing a handle.
        assert_eq!(run(0x1000, 0x1234_5678_9abc_def0), u64::MAX);
        for (value, expected) in cases {
            assert_eq!(run(value.to_bits(), 0x1234_5678_9abc_def0), expected);
        }
    }
}
