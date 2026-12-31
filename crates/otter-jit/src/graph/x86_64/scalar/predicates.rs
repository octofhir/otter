//! x86 tagged predicates with cold, typed NoAlloc content probes.
//!
//! # Contents
//! - Numeric, identity and single-unit Latin-1 equality, with a content leaf;
//!   SameValue, which differs from it only for Numbers.
//! - `Number.is*` and `Array.isArray`, including exits for possible prototype brands.
//! - Loose equality: the pairs that convert nothing inline; every coercing
//!   pair leaves through the eager deopt.
//! - Unary nullish equality preserves heap facts through a total native leaf.
//! - Truthiness of immediates, Numbers, strings and objects inline, and total
//!   leaf handling for native functions, BigInts and other immediates.
//! - Shared truthiness branches for Graph control.
//! - `typeof` tests through the VM's total leaf probe.
//!
//! # Invariants
//! - Inputs remain intact until the final tagged boolean is committed.
//! - Slow leaves see a live heap and preserve every control-flow-live register.
//! - A known string removes numeric dispatch. Short Latin-1 literals compare
//!   sequential content against scalar immediates.
//! - Numeric equality distinguishes NaN from identical words and equates ±0;
//!   SameValue compares float64 bits, with every NaN equal.
//! - Loose equality never runs JavaScript or enters the runtime: a pair
//!   that may convert leaves before any effect, and a site that left so
//!   lowers to its baseline operation.
//!
//! # See also
//! - `otter_vm::runtime_stubs` owns total value semantics and leaf signatures.

use super::*;
use crate::graph::string_values::LiteralLength;

impl<'a> Codegen<'a> {
    pub(super) fn emit_predicate(&mut self, node: NodeId) -> Result<bool, Unsupported> {
        match self.graph.node(node).kind.clone() {
            Kind::ToBoolean | Kind::LogicalNot => {
                let value = Self::gp(self.loc(node).inputs[0]);
                let dst = Self::gp(self.loc(node).result.unwrap());
                let negate = self.graph.node(node).kind == Kind::LogicalNot;
                if self
                    .graph
                    .node(self.graph.node(node).inputs[0])
                    .kind
                    .produces_boolean()
                {
                    dynasm!(self.ops ; .arch x64 ; mov Rq(dst), Rq(value));
                    if negate {
                        dynasm!(self.ops ; .arch x64 ; xor Rq(dst), 1);
                    }
                } else {
                    self.emit_to_boolean(value, dst, negate);
                }
            }
            Kind::StrictEqual { negate, same_value } => {
                let a = Self::gp(self.loc(node).inputs[0]);
                let b = Self::gp(self.loc(node).inputs[1]);
                let dst = Self::gp(self.loc(node).result.unwrap());
                let double = self.loc(node).fp_temps[0];
                self.emit_strict_equal(node, [a, b], double, dst, negate, same_value);
            }
            Kind::StringEqualsLiteral { .. } => self.emit_string_literal_equality(node),
            Kind::StringLengthOrSentinel => {
                let assigned = self.loc(node);
                self.emit_string_length_or_sentinel(
                    Self::gp(assigned.inputs[0]),
                    Self::gp(assigned.result.expect("string length")),
                );
            }
            Kind::NumberTest(test) => {
                let value = Self::gp(self.loc(node).inputs[0]);
                let dst = Self::gp(self.loc(node).result.unwrap());
                let double = self.loc(node).fp_temps[0];
                self.emit_number_test(value, dst, double, test);
            }
            Kind::IsArray => {
                let value = Self::gp(self.loc(node).inputs[0]);
                let dst = Self::gp(self.loc(node).result.unwrap());
                let exit = self.eager_exit(node, DeoptReason::WrongType);
                self.emit_is_array(value, dst, exit);
            }
            Kind::LooseEqual { negate } => {
                let a = Self::gp(self.loc(node).inputs[0]);
                let b = Self::gp(self.loc(node).inputs[1]);
                let dst = Self::gp(self.loc(node).result.unwrap());
                let double = self.loc(node).fp_temps[0];
                self.emit_loose_equal(node, a, b, double, dst, negate)?;
            }
            Kind::NullishEqual {
                negate,
                object_or_nullish,
            } => self.emit_nullish_equal(node, negate, object_or_nullish),
            Kind::TypeOfCode | Kind::TestTypeOf { .. } => {
                let test = match self.graph.node(node).kind {
                    Kind::TestTypeOf { test } => Some(test),
                    _ => None,
                };
                let value = Self::gp(self.loc(node).inputs[0]);
                let dst = Self::gp(self.loc(node).result.unwrap());
                self.emit_typeof(node, value, dst, test);
            }
            Kind::TypeOfName => {
                let index = Self::gp(self.loc(node).inputs[0]);
                let dst = Self::gp(self.loc(node).result.unwrap());
                let table = self.view_of(node).typeof_string_table;
                let miss = self.eager_exit(node, DeoptReason::WrongValue);
                crate::x86_64::values::emit_load_symbol_u64(
                    &mut self.ops,
                    &mut self.relocations,
                    10,
                    table as u64,
                    crate::artifact::relocation::RelocationTarget::TypeofStringTable,
                );
                dynasm!(self.ops ; .arch x64 ; mov r10, [r10 + Rq(index) * 8]
                    ; cmp r10, tag::VALUE_UNDEFINED as i32 ; je =>miss ; mov Rq(dst), r10);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn emit_strict_equal(
        &mut self,
        node: NodeId,
        [a, b]: [u8; 2],
        double: u8,
        dst: u8,
        negate: bool,
        same_value: bool,
    ) {
        let non_number = self.ops.new_dynamic_label();
        let outcomes = self.equality_outcomes();
        if self.emit_known_string_equality(node, [a, b], outcomes) {
            let done = self.ops.new_dynamic_label();
            self.emit_equality_results(node, a, b, dst, negate, outcomes, done);
            dynasm!(self.ops ; .arch x64 ; =>done);
            self.emit_sink_register(dst);
            return;
        }
        self.load_immediate(10, tag::NUMBER_TAG);
        dynasm!(self.ops ; .arch x64
            ; test Rq(a), r10 ; jz =>non_number
            ; test Rq(b), r10 ; jz =>outcomes.differ
        );
        if same_value {
            self.emit_number_pair_same_value(a, b, double, outcomes);
        } else {
            self.emit_number_pair(a, b, double, outcomes);
        }
        dynasm!(self.ops ; .arch x64 ; =>non_number);
        self.load_immediate(10, tag::NUMBER_TAG);
        dynasm!(self.ops ; .arch x64
            ; test Rq(b), r10 ; jnz =>outcomes.differ
            ; cmp Rq(a), Rq(b) ; je =>outcomes.equal
        );
        self.load_immediate(10, tag::NOT_CELL_MASK);
        dynasm!(self.ops ; .arch x64
            ; test Rq(a), r10 ; jnz =>outcomes.differ
            ; test Rq(b), r10 ; jnz =>outcomes.differ
            ; test Rq(a), Rq(a) ; jz =>outcomes.differ
            ; test Rq(b), Rq(b) ; jz =>outcomes.differ
            ; movzx r10d, BYTE [Rq(a)] ; movzx r11d, BYTE [Rq(b)]
            ; cmp r10d, r11d ; jne =>outcomes.differ
        );
        self.emit_same_type_cells(a, b, outcomes);
        let done = self.ops.new_dynamic_label();
        self.emit_equality_results(node, a, b, dst, negate, outcomes, done);
        dynasm!(self.ops ; .arch x64 ; =>done);
        self.emit_sink_register(dst);
    }

    fn emit_known_string_equality(
        &mut self,
        node: NodeId,
        registers: [u8; 2],
        outcomes: EqualityOutcomes,
    ) -> bool {
        use crate::graph::string_values::{produces_string, short_literal};
        let inputs = &self.graph.node(node).inputs;
        let kinds = [inputs[0], inputs[1]].map(|input| &self.graph.node(input).kind);
        let strings = kinds.map(produces_string);
        let literals = [0, 1].map(|i| short_literal(kinds[i], self.view_of(inputs[i])));
        let Some(known) = literals
            .iter()
            .position(Option::is_some)
            .or_else(|| strings.iter().position(|&string| string))
        else {
            return false;
        };
        let other = 1 - known;
        let value = registers[other];
        let string = registers[known];
        dynasm!(self.ops ; .arch x64 ; cmp Rq(value), Rq(string) ; je =>outcomes.equal);
        let layout = self.view.string_layout;
        if !strings[other] {
            self.load_immediate(10, tag::NOT_CELL_MASK);
            dynasm!(self.ops ; .arch x64
                ; test Rq(value), r10 ; jnz =>outcomes.differ
                ; test Rq(value), Rq(value) ; jz =>outcomes.differ
                ; cmp BYTE [Rq(value) + 0], layout.string_type_tag as i8 ; jne =>outcomes.differ);
        }
        if let Some(literal) = literals[known] {
            self.emit_short_string_contents(
                value,
                literal.as_bytes(),
                LiteralLength::Read,
                outcomes,
            );
        } else {
            self.emit_string_equality(value, string, outcomes);
        }
        true
    }

    pub(in crate::graph::x86_64) fn emit_string_literal_equality(&mut self, node: NodeId) {
        let Kind::StringEqualsLiteral {
            literal,
            negate,
            value_is_string,
            length_proved,
        } = self.graph.node(node).kind
        else {
            unreachable!("literal equality emitter");
        };
        let assigned = self.allocation.node(node);
        let value = Self::gp(assigned.inputs[0]);
        let length = match (length_proved, assigned.inputs.get(1).copied()) {
            (true, _) => LiteralLength::Proved,
            (_, Some(register)) => LiteralLength::Register(Self::gp(register)),
            _ => LiteralLength::Read,
        };
        let cell_register = assigned.gp_temps[0];
        let destination = Self::gp(assigned.result.expect("string equality result"));
        let literal_kind = &self.graph.node(literal).kind;
        let Kind::LoadLiteral { byte_pc, .. } = *literal_kind else {
            unreachable!("literal comparison source");
        };
        let bytes = crate::graph::string_values::short_literal(literal_kind, self.view_of(literal))
            .expect("short literal admitted by Graph");
        let outcomes = self.equality_outcomes();
        let materialize = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let layout = self.view.string_layout;
        if matches!(length, LiteralLength::Read) && !value_is_string {
            self.load_immediate(10, tag::NOT_CELL_MASK);
            dynasm!(self.ops ; .arch x64
                ; test Rq(value), r10 ; jnz =>outcomes.differ
                ; test Rq(value), Rq(value) ; jz =>outcomes.differ
                ; cmp BYTE [Rq(value)], layout.string_type_tag as i8 ; jne =>outcomes.differ);
        }
        self.emit_short_string_contents(
            value,
            bytes.as_bytes(),
            length,
            EqualityOutcomes {
                leaf: materialize,
                ..outcomes
            },
        );
        self.defer(move |codegen| {
            dynasm!(codegen.ops ; .arch x64 ; =>materialize);
            codegen.emit_literal_cell(literal, byte_pc, cell_register)?;
            dynasm!(codegen.ops ; .arch x64 ; jmp =>outcomes.leaf);
            Ok(())
        });

        self.emit_equality_results(
            node,
            value,
            cell_register,
            destination,
            negate,
            outcomes,
            done,
        );
        dynasm!(self.ops ; .arch x64 ; =>done);
        self.emit_sink_register(destination);
    }

    fn emit_string_length_or_sentinel(&mut self, value: u8, result: u8) {
        let miss = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let layout = self.view.string_layout;
        self.emit_cell_guard(value, miss);
        dynasm!(self.ops ; .arch x64
            ; cmp BYTE [Rq(value)], layout.string_type_tag as i8 ; jne =>miss
            ; mov Rd(result), [Rq(value) + layout.string_len_byte as i32] ; jmp =>done
            ; =>miss ; mov Rd(result), -1
            ; =>done);
    }

    fn emit_short_string_contents(
        &mut self,
        value: u8,
        bytes: &[u8],
        length: LiteralLength,
        outcomes: EqualityOutcomes,
    ) {
        let layout = self.view.string_layout;
        let count = bytes.len() as i32;
        match length {
            LiteralLength::Register(length) => {
                dynasm!(self.ops ; .arch x64 ; cmp Rd(length), count ; jne =>outcomes.differ);
            }
            LiteralLength::Read => {
                dynasm!(self.ops ; .arch x64
                ; cmp DWORD [Rq(value) + layout.string_len_byte as i32], count
                ; jne =>outcomes.differ);
            }
            LiteralLength::Proved => {}
        }
        if !bytes.is_empty() {
            dynasm!(self.ops ; .arch x64
                ; cmp BYTE [Rq(value) + layout.string_repr_byte as i32], layout.seq_latin1_tag as i8
                ; jne =>outcomes.leaf);
            let mut offset = layout.tail_byte as i32;
            let mut remaining = bytes;
            for width in [4, 2, 1] {
                while remaining.len() >= width {
                    let (part, rest) = remaining.split_at(width);
                    match width {
                        4 => {
                            let expected = i32::from_le_bytes(part.try_into().unwrap());
                            dynasm!(self.ops ; .arch x64 ; cmp DWORD [Rq(value) + offset], DWORD expected);
                        }
                        2 => {
                            let expected = i16::from_le_bytes(part.try_into().unwrap());
                            dynasm!(self.ops ; .arch x64 ; cmp WORD [Rq(value) + offset], WORD expected);
                        }
                        _ => {
                            dynasm!(self.ops ; .arch x64 ; cmp BYTE [Rq(value) + offset], part[0] as i8)
                        }
                    }
                    dynasm!(self.ops ; .arch x64 ; jne =>outcomes.differ);
                    offset += width as i32;
                    remaining = rest;
                }
            }
        }
        dynasm!(self.ops ; .arch x64 ; jmp =>outcomes.equal);
    }

    /// `Rq(dst)` = `Rq(a) == Rq(b)` (`!=` when `negate`) as a tagged
    /// boolean: identity, two Numbers, `null`/`undefined` and two cells that
    /// convert nothing inline; every coercing pair, and `null`/`undefined`
    /// against a native function (the only possible `[[IsHTMLDDA]]`), leaves
    /// through the eager deopt.
    fn emit_loose_equal(
        &mut self,
        node: NodeId,
        a: u8,
        b: u8,
        double: u8,
        dst: u8,
        negate: bool,
    ) -> Result<(), Unsupported> {
        const NULLISH_BIT: i32 = 0x8;
        const NULLISH: i32 = tag::VALUE_UNDEFINED as i32;
        const _: () = assert!(tag::VALUE_NULL | NULLISH_BIT as u64 == tag::VALUE_UNDEFINED);
        const _: () = assert!(tag::VALUE_UNDEFINED | NULLISH_BIT as u64 == tag::VALUE_UNDEFINED);
        let nullish = |input: NodeId| {
            matches!(
                self.graph.node(input).kind,
                Kind::ConstTagged(bits) if bits == tag::VALUE_NULL || bits == tag::VALUE_UNDEFINED
            )
        };
        let inputs = &self.graph.node(node).inputs;
        let other = if nullish(inputs[1]) {
            Some(a)
        } else if nullish(inputs[0]) {
            Some(b)
        } else {
            None
        };
        if let Some(other) = other {
            // `==` against `null`/`undefined`: both of those, and only an
            // `[[IsHTMLDDA]]` native function among cells.
            let coerces = self.eager_exit(node, DeoptReason::WrongType);
            let done = self.ops.new_dynamic_label();
            let outcomes = self.equality_outcomes();
            let native_tag = i32::from(otter_vm::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG);
            dynasm!(self.ops ; .arch x64
                ; mov r11, Rq(other) ; or r11, NULLISH_BIT ; cmp r11, NULLISH ; je =>outcomes.equal
            );
            self.load_immediate(10, tag::NOT_CELL_MASK);
            dynasm!(self.ops ; .arch x64
                ; test Rq(other), r10 ; jnz =>outcomes.differ
                ; test Rq(other), Rq(other) ; jz =>outcomes.differ
                ; cmp BYTE [Rq(other)], native_tag as i8 ; je =>coerces
                ; jmp =>outcomes.differ
            );
            self.emit_equality_results(node, a, b, dst, negate, outcomes, done);
            dynasm!(self.ops ; .arch x64 ; =>done);
            self.emit_sink_register(dst);
            return Ok(());
        }
        let a_number = self.ops.new_dynamic_label();
        let b_number = self.ops.new_dynamic_label();
        let both_numbers = self.ops.new_dynamic_label();
        let a_nullish = self.ops.new_dynamic_label();
        let b_nullish = self.ops.new_dynamic_label();
        let nullish_against = self.ops.new_dynamic_label();
        let same_type = self.ops.new_dynamic_label();
        let coerces = self.eager_exit(node, DeoptReason::WrongType);
        let done = self.ops.new_dynamic_label();
        let outcomes = self.equality_outcomes();
        let native_tag = i32::from(otter_vm::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG);
        self.load_immediate(10, tag::NUMBER_TAG);
        dynasm!(self.ops ; .arch x64
            ; test Rq(a), r10 ; jnz =>a_number
            ; test Rq(b), r10 ; jnz =>b_number
            // Neither is a Number: identical words are equal.
            ; cmp Rq(a), Rq(b) ; je =>outcomes.equal
            ; mov r11, Rq(a) ; or r11, NULLISH_BIT ; cmp r11, NULLISH ; je =>a_nullish
            ; mov r11, Rq(b) ; or r11, NULLISH_BIT ; cmp r11, NULLISH ; je =>b_nullish
        );
        // Two booleans that are not the same word differ.
        let not_both_booleans = self.ops.new_dynamic_label();
        self.load_immediate(10, tag::VALUE_TRUE);
        dynasm!(self.ops ; .arch x64
            ; mov r11, Rq(a) ; or r11, 1 ; cmp r11, r10 ; jne =>not_both_booleans
            ; mov r11, Rq(b) ; or r11, 1 ; cmp r11, r10 ; je =>outcomes.differ
            ; =>not_both_booleans
        );
        // A boolean or function-id immediate converts or compares against a
        // converted cell: the lower tier decides.
        self.load_immediate(10, tag::NOT_CELL_MASK);
        dynasm!(self.ops ; .arch x64
            ; test Rq(a), r10 ; jnz =>coerces
            ; test Rq(b), r10 ; jnz =>coerces
            ; test Rq(a), Rq(a) ; jz =>coerces
            ; test Rq(b), Rq(b) ; jz =>coerces
            ; movzx r10d, BYTE [Rq(a)] ; movzx r11d, BYTE [Rq(b)]
            ; cmp r10d, r11d ; je =>same_type
        );
        // Cells of two types: a primitive on either side converts the other;
        // two objects are equal only when identical, and these are not.
        for primitive in self.view.primitive_cell_type_tags {
            dynasm!(self.ops ; .arch x64
                ; cmp r10d, DWORD i32::from(primitive) ; je =>coerces
                ; cmp r11d, DWORD i32::from(primitive) ; je =>coerces
            );
        }
        dynasm!(self.ops ; .arch x64 ; jmp =>outcomes.differ ; =>same_type);
        self.emit_same_type_cells(a, b, outcomes);
        dynasm!(self.ops ; .arch x64
            // `null`/`undefined` equals only the other of the two, or an
            // `[[IsHTMLDDA]]` native function.
            ; =>a_nullish
            ; mov r11, Rq(b) ; or r11, NULLISH_BIT ; cmp r11, NULLISH ; je =>outcomes.equal
            ; mov r11, Rq(b) ; jmp =>nullish_against
            ; =>b_nullish
            ; mov r11, Rq(a)
            ; =>nullish_against
        );
        self.load_immediate(10, tag::NOT_CELL_MASK);
        dynasm!(self.ops ; .arch x64
            ; test r11, r10 ; jnz =>outcomes.differ
            ; test r11, r11 ; jz =>outcomes.differ
            ; cmp BYTE [r11], native_tag as i8 ; je =>coerces
            ; jmp =>outcomes.differ
            // A Number against `null`/`undefined` differs; against anything
            // else that is not a Number, it converts.
            ; =>b_number
            ; mov r11, Rq(a) ; or r11, NULLISH_BIT ; cmp r11, NULLISH ; je =>outcomes.differ
            ; jmp =>coerces
            ; =>a_number
            ; test Rq(b), r10 ; jnz =>both_numbers
            ; mov r11, Rq(b) ; or r11, NULLISH_BIT ; cmp r11, NULLISH ; je =>outcomes.differ
            ; jmp =>coerces
            ; =>both_numbers
        );
        self.emit_number_pair(a, b, double, outcomes);
        self.emit_equality_results(node, a, b, dst, negate, outcomes, done);
        dynasm!(self.ops ; .arch x64 ; =>done);
        self.emit_sink_register(dst);
        Ok(())
    }

    fn equality_outcomes(&mut self) -> EqualityOutcomes {
        EqualityOutcomes {
            equal: self.ops.new_dynamic_label(),
            differ: self.ops.new_dynamic_label(),
            leaf: self.ops.new_dynamic_label(),
        }
    }

    /// Two Numbers in `Rq(a)` and `Rq(b)` by value, to `outcomes.equal` or
    /// `outcomes.differ`; NaN is unordered.
    fn emit_number_pair(&mut self, a: u8, b: u8, double: u8, outcomes: EqualityOutcomes) {
        let a_int = self.ops.new_dynamic_label();
        let a_ready = self.ops.new_dynamic_label();
        let b_int = self.ops.new_dynamic_label();
        let b_ready = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch x64
            ; mov r11, Rq(a) ; sar r11, 49 ; cmp r11, -1 ; je =>a_int
        );
        self.load_immediate(11, tag::DOUBLE_ENCODE_OFFSET);
        dynasm!(self.ops ; .arch x64
            ; mov r10, Rq(a) ; sub r10, r11 ; movq xmm15, r10 ; jmp =>a_ready
            ; =>a_int ; cvtsi2sd xmm15, Rd(a) ; =>a_ready
            ; mov r11, Rq(b) ; sar r11, 49 ; cmp r11, -1 ; je =>b_int
        );
        self.load_immediate(11, tag::DOUBLE_ENCODE_OFFSET);
        dynasm!(self.ops ; .arch x64
            ; mov r10, Rq(b) ; sub r10, r11 ; movq Rx(double), r10 ; jmp =>b_ready
            ; =>b_int ; cvtsi2sd Rx(double), Rd(b) ; =>b_ready
            ; ucomisd xmm15, Rx(double) ; jp =>outcomes.differ ; je =>outcomes.equal
            ; jmp =>outcomes.differ
        );
    }

    /// §7.2.11 SameValue of two Numbers, branching to `outcomes`: equal
    /// float64 bits, or two NaNs.
    fn emit_number_pair_same_value(
        &mut self,
        a: u8,
        b: u8,
        double: u8,
        outcomes: EqualityOutcomes,
    ) {
        let a_int = self.ops.new_dynamic_label();
        let a_ready = self.ops.new_dynamic_label();
        let b_int = self.ops.new_dynamic_label();
        let b_ready = self.ops.new_dynamic_label();
        let unordered = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch x64
            ; mov r11, Rq(a) ; sar r11, 49 ; cmp r11, -1 ; je =>a_int
        );
        self.load_immediate(11, tag::DOUBLE_ENCODE_OFFSET);
        dynasm!(self.ops ; .arch x64
            ; mov r10, Rq(a) ; sub r10, r11 ; movq xmm15, r10 ; jmp =>a_ready
            ; =>a_int ; cvtsi2sd xmm15, Rd(a) ; =>a_ready
            ; mov r11, Rq(b) ; sar r11, 49 ; cmp r11, -1 ; je =>b_int
        );
        self.load_immediate(11, tag::DOUBLE_ENCODE_OFFSET);
        dynasm!(self.ops ; .arch x64
            ; mov r10, Rq(b) ; sub r10, r11 ; movq Rx(double), r10 ; jmp =>b_ready
            ; =>b_int ; cvtsi2sd Rx(double), Rd(b) ; =>b_ready
            ; ucomisd xmm15, Rx(double) ; jp =>unordered ; jne =>outcomes.differ
            // Equal values with different bits are `+0` and `-0`.
            ; movq r10, xmm15 ; movq r11, Rx(double) ; cmp r10, r11
            ; je =>outcomes.equal ; jmp =>outcomes.differ
            ; =>unordered
            ; ucomisd xmm15, xmm15 ; jnp =>outcomes.differ
            ; ucomisd Rx(double), Rx(double) ; jnp =>outcomes.differ
            ; jmp =>outcomes.equal
        );
    }

    /// `Rq(dst)` = the tagged boolean of `test` on `Rq(value)`, with
    /// `Rx(double)` as scratch. A double's magnitude bits order like its
    /// magnitude, so finiteness and the safe range compare as integers.
    fn emit_number_test(
        &mut self,
        value: u8,
        dst: u8,
        double: u8,
        test: otter_vm::jit_static_native::JitNumberTest,
    ) {
        use otter_vm::jit_static_native::JitNumberTest;
        const INFINITY_BITS: u64 = 0x7ff0_0000_0000_0000;
        let int = self.ops.new_dynamic_label();
        let yes = self.ops.new_dynamic_label();
        let no = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        self.load_immediate(10, tag::NUMBER_TAG);
        dynasm!(self.ops ; .arch x64
            ; test Rq(value), r10 ; jz =>no
            ; mov r11, Rq(value) ; sar r11, 49 ; cmp r11, -1 ; je =>int
        );
        self.load_immediate(11, tag::DOUBLE_ENCODE_OFFSET);
        dynasm!(self.ops ; .arch x64
            ; mov r10, Rq(value) ; sub r10, r11 ; movq Rx(double), r10
            ; shl r10, 1 ; shr r10, 1
        );
        self.load_immediate(11, INFINITY_BITS);
        match test {
            JitNumberTest::NaN => dynasm!(self.ops ; .arch x64
                ; cmp r10, r11 ; ja =>yes ; jmp =>no
            ),
            JitNumberTest::Finite => dynasm!(self.ops ; .arch x64
                ; cmp r10, r11 ; jb =>yes ; jmp =>no
            ),
            JitNumberTest::Integer | JitNumberTest::SafeInteger => {
                dynasm!(self.ops ; .arch x64 ; cmp r10, r11 ; jae =>no);
                if test == JitNumberTest::SafeInteger {
                    self.load_immediate(11, 9_007_199_254_740_991_f64.to_bits());
                    dynasm!(self.ops ; .arch x64 ; cmp r10, r11 ; ja =>no);
                }
                // From 2^52 on every double is an integer; below it the
                // truncation round-trips through an integer register.
                self.load_immediate(11, 4_503_599_627_370_496_f64.to_bits());
                dynasm!(self.ops ; .arch x64
                    ; cmp r10, r11 ; jae =>yes
                    ; cvttsd2si r11, Rx(double) ; cvtsi2sd xmm15, r11
                    ; ucomisd xmm15, Rx(double) ; je =>yes ; jmp =>no
                );
            }
        }
        dynasm!(self.ops ; .arch x64 ; =>int);
        if test == JitNumberTest::NaN {
            dynasm!(self.ops ; .arch x64 ; jmp =>no);
        }
        dynasm!(self.ops ; .arch x64 ; =>yes);
        self.load_immediate(dst, tag::VALUE_TRUE);
        dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>no);
        self.load_immediate(dst, tag::VALUE_FALSE);
        dynasm!(self.ops ; .arch x64 ; =>done);
    }

    /// `Rq(dst)` = whether `Rq(value)` is an Array body, as a tagged
    /// boolean. Proxies and object bodies with exotic slots need the VM.
    fn emit_is_array(&mut self, value: u8, dst: u8, exit: DynamicLabel) {
        let exotic = self.view.object_exotic_handle_byte;
        let yes = self.ops.new_dynamic_label();
        let no = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        self.load_immediate(10, tag::NOT_CELL_MASK);
        dynasm!(self.ops ; .arch x64
            ; test Rq(value), r10 ; jnz =>no
            ; test Rq(value), Rq(value) ; jz =>no
            ; movzx r10d, BYTE [Rq(value)]
            ; cmp r10d, DWORD i32::from(otter_vm::array::ARRAY_BODY_TYPE_TAG) ; je =>yes
            ; cmp r10d, DWORD i32::from(otter_vm::proxy::PROXY_BODY_TYPE_TAG) ; je =>exit
            ; cmp r10d, DWORD crate::entry::OBJECT_BODY_TYPE_TAG as i32 ; jne =>no
            ; cmp DWORD [Rq(value) + exotic as i32], 0 ; jne =>exit
            ; =>no
        );
        self.load_immediate(dst, tag::VALUE_FALSE);
        dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>yes);
        self.load_immediate(dst, tag::VALUE_TRUE);
        dynasm!(self.ops ; .arch x64 ; =>done);
    }

    /// Two distinct cells whose type tags, in `r10d`, are equal: strings and
    /// BigInts compare by content, every other type by identity.
    fn emit_same_type_cells(&mut self, a: u8, b: u8, outcomes: EqualityOutcomes) {
        dynasm!(self.ops ; .arch x64
            ; cmp r10d, DWORD otter_vm::bigint::BIG_INT_BODY_TYPE_TAG as i32 ; je =>outcomes.leaf
            ; cmp r10d, DWORD otter_vm::string::JS_STRING_BODY_TYPE_TAG as i32
            ; jne =>outcomes.differ
        );
        self.emit_string_equality(a, b, outcomes);
    }

    fn emit_string_equality(&mut self, a: u8, b: u8, outcomes: EqualityOutcomes) {
        // Strings of different lengths differ without reading their units,
        // and two strings with recorded atoms are equal exactly when their
        // atoms are.
        let length = self.view.string_layout.string_len_byte as i32;
        let layout = self.view.string_layout;
        let atom = layout.atom_byte as i32;
        dynasm!(self.ops ; .arch x64
            ; mov r10d, DWORD [Rq(a) + length] ; cmp r10d, DWORD [Rq(b) + length]
            ; jne =>outcomes.differ
            ; cmp r10d, 1 ; jne >atoms
            ; cmp BYTE [Rq(a) + layout.string_repr_byte as i32], layout.seq_latin1_tag as i8 ; jne >atoms
            ; cmp BYTE [Rq(b) + layout.string_repr_byte as i32], layout.seq_latin1_tag as i8 ; jne >atoms
            ; movzx r10d, BYTE [Rq(a) + layout.tail_byte as i32]
            ; cmp r10b, BYTE [Rq(b) + layout.tail_byte as i32] ; je =>outcomes.equal ; jmp =>outcomes.differ
            ; atoms:
            ; mov r10d, DWORD [Rq(a) + atom] ; test r10d, r10d ; jz =>outcomes.leaf
            ; mov r11d, DWORD [Rq(b) + atom] ; test r11d, r11d ; jz =>outcomes.leaf
            ; cmp r10d, r11d ; je =>outcomes.equal ; jmp =>outcomes.differ
        );
    }

    /// Bind `outcomes.equal` and `outcomes.differ` to the tagged results,
    /// the first continuing at `done`, the second falling through; defer
    /// the content leaf of `outcomes.leaf`.
    #[allow(clippy::too_many_arguments)]
    fn emit_equality_results(
        &mut self,
        node: NodeId,
        a: u8,
        b: u8,
        dst: u8,
        negate: bool,
        outcomes: EqualityOutcomes,
        done: DynamicLabel,
    ) {
        let (equal_value, differ_value) = if negate {
            (tag::VALUE_FALSE, tag::VALUE_TRUE)
        } else {
            (tag::VALUE_TRUE, tag::VALUE_FALSE)
        };
        if let Some(sink) = self.sink {
            // Fused into its branch: each outcome jumps to its successor.
            let (on_equal, on_differ) = if negate {
                (sink.if_false, sink.if_true)
            } else {
                (sink.if_true, sink.if_false)
            };
            dynasm!(self.ops ; .arch x64
                ; =>outcomes.equal ; jmp =>on_equal
                ; =>outcomes.differ ; jmp =>on_differ);
        } else {
            dynasm!(self.ops ; .arch x64 ; =>outcomes.equal);
            self.load_immediate(dst, equal_value);
            dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>outcomes.differ);
            self.load_immediate(dst, differ_value);
        }
        self.defer_predicate_leaf(
            node,
            a,
            Some(b),
            outcomes.leaf,
            outcomes.equal,
            outcomes.differ,
            abi::STUB_STRICT_EQ_LEAF,
            otter_vm::runtime_stubs::STRICT_EQ_LEAF.entry_addr() as u64,
        );
    }

    pub(in super::super) fn emit_to_boolean(&mut self, value: u8, dst: u8, negate: bool) {
        let truthy = self.ops.new_dynamic_label();
        let falsy = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        self.emit_truthy_branch(value, truthy, falsy);
        dynasm!(self.ops ; .arch x64 ; =>truthy);
        self.load_immediate(
            dst,
            if negate {
                tag::VALUE_FALSE
            } else {
                tag::VALUE_TRUE
            },
        );
        dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>falsy);
        self.load_immediate(
            dst,
            if negate {
                tag::VALUE_TRUE
            } else {
                tag::VALUE_FALSE
            },
        );
        dynasm!(self.ops ; .arch x64 ; =>done);
    }

    /// Branch on `ToBoolean(Rq(value))`: booleans, `null`, `undefined`, int32
    /// Numbers, ordinary objects, arrays and closures inline, every other
    /// value through the compiler's truthiness routine, which preserves
    /// every allocatable register.
    pub(in super::super) fn emit_truthy_branch(
        &mut self,
        value: u8,
        if_true: DynamicLabel,
        if_false: DynamicLabel,
    ) {
        use crate::graph::x86_64::truthy::TRUTHY_VALUE;
        self.load_immediate(11, tag::NOT_CELL_MASK);
        let array_tag = self.view.array_layout.type_tag as i8;
        dynasm!(self.ops ; .arch x64
            ; test Rq(value), r11 ; jnz >scalar
            ; test Rq(value), Rq(value) ; jz >routine
            ; movzx r11d, BYTE [Rq(value)]
            ; cmp r11d, crate::entry::OBJECT_BODY_TYPE_TAG as i32 ; je =>if_true
            ; cmp r11b, array_tag ; je =>if_true
            ; cmp r11d, otter_vm::closure::JS_CLOSURE_BODY_TYPE_TAG as i32 ; je =>if_true
            ; jmp >routine
            ; scalar:
            ; cmp Rq(value), DWORD tag::VALUE_TRUE as i32 ; je =>if_true
            ; cmp Rq(value), DWORD tag::VALUE_FALSE as i32 ; je =>if_false
            ; mov r10, Rq(value) ; or r10, tag::UNDEFINED_TAG as i32
            ; cmp r10, tag::VALUE_UNDEFINED as i32 ; je =>if_false
            ; mov r10, Rq(value) ; sar r10, 49 ; cmp r10, -1 ; jne >routine
            ; test Rd(value), Rd(value) ; jz =>if_false ; jmp =>if_true
            ; routine:
            ; mov Rq(TRUTHY_VALUE), Rq(value)
        );
        crate::template::x86_64::shared_property::emit_call(
            &mut self.ops,
            &mut self.relocations,
            self.routines,
            crate::routines::Routine::Truthy,
        );
        dynasm!(self.ops ; .arch x64
            ; test Rd(TRUTHY_VALUE), Rd(TRUTHY_VALUE) ; jnz =>if_true ; jmp =>if_false
        );
    }

    #[allow(clippy::too_many_arguments)]
    /// `Rq(dst)` = `typeof Rq(value)` compared with the encoded
    /// `TypeOfTest`, as the leaf probe decides it. The probe reads the cell
    /// and allocates nothing; its only miss is a null heap, which generated
    /// code never passes.
    fn emit_typeof(&mut self, node: NodeId, value: u8, dst: u8, test: Option<i32>) {
        let live = self.allocation.live_registers(node);
        let saved = self.emit_save_registers(live);
        dynasm!(self.ops ; .arch x64
            ; mov rsi, Rq(value)
            ; mov rdi, [r15 + crate::entry::THREAD_OFFSET as i32]
            ; mov rdi, [rdi + crate::entry::VM_THREAD_GC_HEAP_OFFSET as i32]
        );
        self.load_immediate(2, u64::from(test.unwrap_or(0) as u32));
        let stub = if test.is_some() {
            otter_vm::runtime_stubs::TYPEOF_TEST_LEAF
        } else {
            otter_vm::runtime_stubs::TYPEOF_KIND_LEAF
        };
        self.emit_scalar_vm_leaf(stub.descriptor, stub.entry_addr() as u64);
        dynasm!(self.ops ; .arch x64 ; mov r10, rax);
        self.emit_restore_registers(live, saved);
        if test.is_some() {
            dynasm!(self.ops ; .arch x64 ; mov Rq(dst), r10);
        } else {
            dynasm!(self.ops ; .arch x64 ; mov Rd(dst), r10d);
        }
    }

    fn defer_predicate_leaf(
        &mut self,
        node: NodeId,
        a: u8,
        b: Option<u8>,
        slow: DynamicLabel,
        if_true: DynamicLabel,
        if_false: DynamicLabel,
        stub: abi::RuntimeStubDescriptor,
        entry: u64,
    ) {
        let live = self.allocation.live_registers(node);
        self.deferred.push(Box::new(move |codegen| {
            dynasm!(codegen.ops ; .arch x64 ; =>slow);
            let saved = codegen.emit_save_registers(live);
            // Park both sources before preparing potentially aliased ABI words.
            dynasm!(codegen.ops ; .arch x64 ; mov r10, Rq(a));
            if let Some(b) = b {
                dynasm!(codegen.ops ; .arch x64 ; mov r11, Rq(b));
            } else {
                codegen.load_immediate(11, tag::VALUE_UNDEFINED);
            }
            dynasm!(codegen.ops ; .arch x64
                ; mov rsi, r10 ; mov rdx, r11
                ; mov rdi, [r15 + crate::entry::THREAD_OFFSET as i32]
                ; mov rdi, [rdi + crate::entry::VM_THREAD_GC_HEAP_OFFSET as i32]
            );
            codegen.emit_scalar_vm_leaf(stub, entry);
            dynasm!(codegen.ops ; .arch x64 ; mov r10, rax);
            codegen.emit_restore_registers(live, saved);
            dynasm!(codegen.ops ; .arch x64
                ; cmp r10, DWORD tag::VALUE_TRUE as i32 ; je =>if_true ; jmp =>if_false
            );
        }));
    }
}

/// Where an equality's inline tests send control.
#[derive(Clone, Copy)]
struct EqualityOutcomes {
    equal: DynamicLabel,
    differ: DynamicLabel,
    leaf: DynamicLabel,
}
