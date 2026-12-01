//! Equality operators of the graph tier: `===` and `==` over any two tagged
//! values, producing a tagged boolean.
//!
//! # Contents
//! - [`Codegen::emit_strict_equal`] — §7.2.16 IsStrictlyEqual inline, with
//!   the string/BigInt content leaf out of line; with `same_value`, §7.2.11
//!   SameValue, which differs only for Numbers.
//! - [`Codegen::emit_loose_equal`] — §7.2.15 IsLooselyEqual: every case
//!   that coerces nothing inline; every coercing case (and `[[IsHTMLDDA]]`)
//!   leaves through the eager deopt. Against a `null`/`undefined` constant,
//!   only the nullish test and the native-function check.
//!
//! # Invariants
//! - Both operands are read before the result is written; the result may
//!   share a register with an operand.
//! - Numbers compare by value whatever their encoding; NaN is unordered.
//!   SameValue compares their float64 bits instead, with every NaN equal.
//! - Two strings with recorded atoms are equal exactly when their atoms are;
//!   one-unit Latin-1 strings compare inline. Remaining content checks use
//!   the no-allocation leaf, which keeps every live register.
//! - A known string removes numeric dispatch. A short Latin-1 literal
//!   also supplies the length and bytes of a direct sequential comparison.
//! - Loose equality never runs JavaScript or enters the runtime: an operand
//!   pair whose comparison may run `ToPrimitive`/`ToNumber`, or
//!   `null`/`undefined` against a native function (the only cell that can
//!   be `[[IsHTMLDDA]]`), leaves through the node's eager deopt before any
//!   effect, and a site that left so lowers to its baseline operation.
//!
//! # See also
//! - [`super::super::ir::Kind::LooseEqual`] — the node.

use super::{
    Codegen, Condition, DOUBLE_OFFSET, DeoptReason, DynamicLabel, NUMBER_TAG, NodeId,
    RelocationTarget, THREAD_OFFSET, VALUE_FALSE, VALUE_NULL, VALUE_TRUE, VALUE_UNDEFINED,
    VM_THREAD_GC_HEAP_OFFSET, abi, emit_load_symbol_u64,
};
use crate::graph::string_values::LiteralLength;
use crate::{Unsupported, graph::ir::Kind};
use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};

/// `null | NULLISH_BIT == undefined | NULLISH_BIT == NULLISH`; no other
/// value maps there (cells never carry the immediate tag bit).
const NULLISH_BIT: u64 = 0x8;
const NULLISH: u32 = VALUE_UNDEFINED as u32;
const _: () = assert!(VALUE_NULL | NULLISH_BIT == VALUE_UNDEFINED);
const _: () = assert!(VALUE_UNDEFINED | NULLISH_BIT == VALUE_UNDEFINED);
const _: () = assert!(VALUE_TRUE | NULLISH_BIT != VALUE_UNDEFINED);
const _: () = assert!(VALUE_FALSE | NULLISH_BIT != VALUE_UNDEFINED);

/// Where an equality's inline tests send control.
#[derive(Clone, Copy)]
struct Outcomes {
    equal: DynamicLabel,
    differ: DynamicLabel,
    leaf: DynamicLabel,
}

impl Codegen<'_> {
    /// `X(destination)` = the tagged boolean of `X(a) === X(b)` under
    /// `condition` (`Equal` for `===`, `NotEqual` for `!==`). Numbers compare
    /// by value, identical words are equal, two cells of one string or BigInt
    /// type compare by content through the leaf probe, and anything else
    /// differs.
    pub(super) fn emit_strict_equal(
        &mut self,
        node: NodeId,
        [a, b]: [u8; 2],
        double: u8,
        destination: u8,
        condition: Condition,
        same_value: bool,
    ) {
        let lhs_non_number = self.ops.new_dynamic_label();
        let cells = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let outcomes = self.equality_outcomes();
        if self.emit_known_string_equality(node, [a, b], outcomes) {
            self.emit_equality_results(node, [a, b], destination, condition, outcomes, done);
            dynasm!(self.ops ; .arch aarch64 ; =>done);
            self.emit_sink_register(destination);
            return;
        }
        self.load_immediate(16, NUMBER_TAG);
        dynasm!(self.ops
            ; .arch aarch64
            ; tst X(a), x16
            ; b.eq =>lhs_non_number
            ; tst X(b), x16
            ; b.eq =>outcomes.differ
        );
        if same_value {
            self.emit_number_pair_same_value([a, b], double, outcomes);
        } else {
            self.emit_number_pair_equal([a, b], double, destination, condition);
        }
        dynasm!(self.ops
            ; .arch aarch64
            ; b =>done
            ; =>lhs_non_number
            ; tst X(b), x16
            ; b.ne =>outcomes.differ
        );
        dynasm!(self.ops
            ; .arch aarch64
            ; tst X(a), #0xfffe_0000_0000_0007
            ; b.eq =>cells
            ; tst X(b), #0xfffe_0000_0000_0007
            ; b.eq =>cells
            // Two immediates: identity.
            ; cmp X(a), X(b)
            ; b.eq =>outcomes.equal
            ; b =>outcomes.differ
            ; =>cells
            ; cmp X(a), X(b)
            ; b.eq =>outcomes.equal
            // A cell differs from an immediate, and two cells of different
            // types, or of a type compared by identity, differ.
            ; tst X(a), #0xfffe_0000_0000_0007
            ; b.ne =>outcomes.differ
            ; tst X(b), #0xfffe_0000_0000_0007
            ; b.ne =>outcomes.differ
            ; ldrb w16, [X(a)]
            ; ldrb w17, [X(b)]
            ; cmp w16, w17
            ; b.ne =>outcomes.differ
        );
        self.emit_same_type_cells([a, b], outcomes);
        self.emit_equality_results(node, [a, b], destination, condition, outcomes, done);
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        self.emit_sink_register(destination);
    }

    fn emit_known_string_equality(
        &mut self,
        node: NodeId,
        registers: [u8; 2],
        outcomes: Outcomes,
    ) -> bool {
        use super::super::string_values::{produces_string, short_literal};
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
        dynasm!(self.ops ; .arch aarch64 ; cmp X(value), X(string) ; b.eq =>outcomes.equal);
        let layout = self.view.string_layout;
        if !strings[other] {
            dynasm!(self.ops ; .arch aarch64
                ; tst X(value), #0xfffe_0000_0000_0007 ; b.ne =>outcomes.differ
                ; cbz X(value), =>outcomes.differ
                ; ldrb w16, [X(value)]
                ; cmp w16, u32::from(layout.string_type_tag) ; b.ne =>outcomes.differ);
        }
        if let Some(literal) = literals[known] {
            self.emit_short_string_contents(
                value,
                literal.as_bytes(),
                LiteralLength::Read,
                outcomes,
            );
        } else {
            self.emit_string_equality([value, string], outcomes);
        }
        true
    }

    pub(in crate::graph::arm64) fn emit_string_literal_equality(&mut self, node: NodeId) {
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
            dynasm!(self.ops ; .arch aarch64
                ; tst X(value), #0xfffe_0000_0000_0007 ; b.ne =>outcomes.differ
                ; cbz X(value), =>outcomes.differ
                ; ldrb w16, [X(value)]
                ; cmp w16, u32::from(layout.string_type_tag) ; b.ne =>outcomes.differ);
        }
        self.emit_short_string_contents(
            value,
            bytes.as_bytes(),
            length,
            Outcomes {
                leaf: materialize,
                ..outcomes
            },
        );
        self.defer(move |codegen| {
            dynasm!(codegen.ops ; .arch aarch64 ; =>materialize);
            codegen.emit_literal_cell(literal, byte_pc, cell_register)?;
            dynasm!(codegen.ops ; .arch aarch64 ; b =>outcomes.leaf);
            Ok(())
        });
        let condition = if negate {
            Condition::NotEqual
        } else {
            Condition::Equal
        };
        self.emit_equality_results(
            node,
            [value, cell_register],
            destination,
            condition,
            outcomes,
            done,
        );
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        self.emit_sink_register(destination);
    }

    pub(super) fn emit_string_length_or_sentinel(&mut self, value: u8, result: u8) {
        let miss = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let layout = self.view.string_layout;
        self.emit_cell_receiver(value, miss);
        dynasm!(self.ops ; .arch aarch64
            ; ldrb w16, [X(value)] ; cmp w16, u32::from(layout.string_type_tag) ; b.ne =>miss
            ; ldr W(result), [X(value), layout.string_len_byte] ; b =>done
            ; =>miss ; movn W(result), 0
            ; =>done);
    }

    fn emit_short_string_contents(
        &mut self,
        value: u8,
        bytes: &[u8],
        length: LiteralLength,
        outcomes: Outcomes,
    ) {
        let layout = self.view.string_layout;
        let count = bytes.len() as u32;
        match length {
            LiteralLength::Register(length) => {
                dynasm!(self.ops ; .arch aarch64 ; cmp WSP(length), count ; b.ne =>outcomes.differ);
            }
            LiteralLength::Read => {
                dynasm!(self.ops ; .arch aarch64
                ; ldr w16, [X(value), layout.string_len_byte]
                ; cmp w16, count ; b.ne =>outcomes.differ);
            }
            LiteralLength::Proved => {}
        }
        if !bytes.is_empty() {
            dynasm!(self.ops ; .arch aarch64
                ; ldrb w16, [X(value), layout.string_repr_byte]
                ; cmp w16, u32::from(layout.seq_latin1_tag) ; b.ne =>outcomes.leaf);
            let mut offset = layout.string_body_size;
            let mut remaining = bytes;
            for width in [4, 2, 1] {
                while remaining.len() >= width {
                    let (part, rest) = remaining.split_at(width);
                    let mut word = [0; 4];
                    word[..width].copy_from_slice(part);
                    match width {
                        4 => dynasm!(self.ops ; .arch aarch64 ; ldr w16, [X(value), offset]),
                        2 => dynasm!(self.ops ; .arch aarch64 ; ldrh w16, [X(value), offset]),
                        _ => dynasm!(self.ops ; .arch aarch64 ; ldrb w16, [X(value), offset]),
                    }
                    crate::arm64::shape_compare::compare(&mut self.ops, u32::from_le_bytes(word));
                    dynasm!(self.ops ; .arch aarch64 ; b.ne =>outcomes.differ);
                    offset += width as u32;
                    remaining = rest;
                }
            }
        }
        dynasm!(self.ops ; .arch aarch64 ; b =>outcomes.equal);
    }

    /// `X(destination)` = the tagged boolean of `X(a) == X(b)`, negated
    /// when `negate` (`!=`). Identity, two Numbers, `null`/`undefined`
    /// against anything, and two cells that need no conversion decide
    /// inline; every coercing pair leaves through the eager deopt.
    pub(super) fn emit_loose_equal(
        &mut self,
        node: NodeId,
        [a, b]: [u8; 2],
        double: u8,
        destination: u8,
        negate: bool,
    ) -> Result<(), Unsupported> {
        let condition = if negate {
            Condition::NotEqual
        } else {
            Condition::Equal
        };
        if let Some(other) = self.nullish_constant_operand(node, [a, b]) {
            return self.emit_loose_equal_nullish(node, [a, b], other, destination, condition);
        }
        let a_number = self.ops.new_dynamic_label();
        let b_number = self.ops.new_dynamic_label();
        let a_nullish = self.ops.new_dynamic_label();
        let b_nullish = self.ops.new_dynamic_label();
        let same_type = self.ops.new_dynamic_label();
        let nullish_against = self.ops.new_dynamic_label();
        let both_numbers = self.ops.new_dynamic_label();
        let coerces = self.eager_exit(node, DeoptReason::WrongType);
        let done = self.ops.new_dynamic_label();
        let outcomes = self.equality_outcomes();
        let native_tag = u32::from(otter_vm::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG);
        self.load_immediate(16, NUMBER_TAG);
        dynasm!(self.ops
            ; .arch aarch64
            ; tst X(a), x16
            ; b.ne =>a_number
            ; tst X(b), x16
            ; b.ne =>b_number
            // Neither is a Number: identical words are equal.
            ; cmp X(a), X(b)
            ; b.eq =>outcomes.equal
            ; orr x17, X(a), NULLISH_BIT
            ; cmp x17, NULLISH
            ; b.eq =>a_nullish
            ; orr x17, X(b), NULLISH_BIT
            ; cmp x17, NULLISH
            ; b.eq =>b_nullish
        );
        // Two booleans that are not the same word differ.
        let not_both_booleans = self.ops.new_dynamic_label();
        self.load_immediate(16, otter_vm::value::tag::VALUE_TRUE);
        dynasm!(self.ops
            ; .arch aarch64
            ; orr x17, X(a), 1
            ; cmp x17, x16
            ; b.ne =>not_both_booleans
            ; orr x17, X(b), 1
            ; cmp x17, x16
            ; b.eq =>outcomes.differ
            ; =>not_both_booleans
        );
        // A boolean or function-id immediate converts or compares against
        // a converted cell: the lower tier decides.
        dynasm!(self.ops
            ; .arch aarch64
            ; tst X(a), #0xfffe_0000_0000_0007
            ; b.ne =>coerces
            ; tst X(b), #0xfffe_0000_0000_0007
            ; b.ne =>coerces
            ; ldrb w16, [X(a)]
            ; ldrb w17, [X(b)]
            ; cmp w16, w17
            ; b.eq =>same_type
        );
        // Cells of two types: a primitive on either side converts the other;
        // two objects are equal only when identical, and these are not.
        for tag in self.view.primitive_cell_type_tags {
            dynasm!(self.ops
                ; .arch aarch64
                ; cmp w16, u32::from(tag)
                ; b.eq =>coerces
                ; cmp w17, u32::from(tag)
                ; b.eq =>coerces
            );
        }
        dynasm!(self.ops ; .arch aarch64 ; b =>outcomes.differ ; =>same_type);
        self.emit_same_type_cells([a, b], outcomes);
        dynasm!(self.ops
            ; .arch aarch64
            // `null`/`undefined` equals only the other of the two, or an
            // `[[IsHTMLDDA]]` native function.
            ; =>a_nullish
            ; orr x17, X(b), NULLISH_BIT
            ; cmp x17, NULLISH
            ; b.eq =>outcomes.equal
            ; mov x17, X(b)
            ; b =>nullish_against
            ; =>b_nullish
            ; mov x17, X(a)
            ; =>nullish_against
        );
        dynasm!(self.ops
            ; .arch aarch64
            ; tst x17, #0xfffe_0000_0000_0007
            ; b.ne =>outcomes.differ
            ; ldrb w16, [x17]
            ; cmp w16, native_tag
            ; b.eq =>coerces
            ; b =>outcomes.differ
            // A Number against `null`/`undefined` differs; against anything
            // else that is not a Number, it converts.
            ; =>b_number
            ; orr x17, X(a), NULLISH_BIT
            ; cmp x17, NULLISH
            ; b.eq =>outcomes.differ
            ; b =>coerces
            ; =>a_number
            ; tst X(b), x16
            ; b.ne =>both_numbers
            ; orr x17, X(b), NULLISH_BIT
            ; cmp x17, NULLISH
            ; b.eq =>outcomes.differ
            ; b =>coerces
            ; =>both_numbers
        );
        self.emit_number_pair_equal([a, b], double, destination, condition);
        dynasm!(self.ops ; .arch aarch64 ; b =>done);
        self.emit_equality_results(node, [a, b], destination, condition, outcomes, done);
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        self.emit_sink_register(destination);
        Ok(())
    }

    /// The register of the operand compared against a `null` or `undefined`
    /// constant, when one of the two is that constant.
    fn nullish_constant_operand(&self, node: NodeId, [a, b]: [u8; 2]) -> Option<u8> {
        let nullish = |input: NodeId| {
            matches!(
                self.graph.node(input).kind,
                super::super::ir::Kind::ConstTagged(bits)
                    if bits == VALUE_NULL || bits == VALUE_UNDEFINED
            )
        };
        let inputs = &self.graph.node(node).inputs;
        if nullish(inputs[1]) {
            Some(a)
        } else if nullish(inputs[0]) {
            Some(b)
        } else {
            None
        }
    }

    /// `X(other) == null` (or `undefined`, which `==` cannot tell apart):
    /// true for both, false for every other immediate and for every cell
    /// but a native function, which may be `[[IsHTMLDDA]]` and leaves
    /// through the eager deopt.
    fn emit_loose_equal_nullish(
        &mut self,
        node: NodeId,
        [a, b]: [u8; 2],
        other: u8,
        destination: u8,
        condition: Condition,
    ) -> Result<(), Unsupported> {
        let coerces = self.eager_exit(node, DeoptReason::WrongType);
        let done = self.ops.new_dynamic_label();
        let outcomes = self.equality_outcomes();
        let native_tag = u32::from(otter_vm::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG);
        dynasm!(self.ops
            ; .arch aarch64
            ; orr x17, X(other), NULLISH_BIT
            ; cmp x17, NULLISH
            ; b.eq =>outcomes.equal
            ; tst X(other), #0xfffe_0000_0000_0007
            ; b.ne =>outcomes.differ
            ; cbz X(other), =>outcomes.differ
            ; ldrb w16, [X(other)]
            ; cmp w16, native_tag
            ; b.eq =>coerces
            ; b =>outcomes.differ
        );
        self.emit_equality_results(node, [a, b], destination, condition, outcomes, done);
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        self.emit_sink_register(destination);
        Ok(())
    }

    fn equality_outcomes(&mut self) -> Outcomes {
        Outcomes {
            equal: self.ops.new_dynamic_label(),
            differ: self.ops.new_dynamic_label(),
            leaf: self.ops.new_dynamic_label(),
        }
    }

    /// The comparison of two Numbers in `X(a)` and `X(b)` by value into
    /// `X(destination)`. `x16` holds `NUMBER_TAG`.
    fn emit_number_pair_equal(
        &mut self,
        [a, b]: [u8; 2],
        double: u8,
        destination: u8,
        condition: Condition,
    ) {
        let a_int = self.ops.new_dynamic_label();
        let a_done = self.ops.new_dynamic_label();
        let b_int = self.ops.new_dynamic_label();
        let b_done = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch aarch64
            ; cmp X(a), x16
            ; b.hs =>a_int
        );
        self.load_immediate(17, DOUBLE_OFFSET);
        dynasm!(self.ops
            ; .arch aarch64
            ; sub x17, X(a), x17
            ; fmov d31, x17
            ; b =>a_done
            ; =>a_int
            ; scvtf d31, W(a)
            ; =>a_done
            ; cmp X(b), x16
            ; b.hs =>b_int
        );
        self.load_immediate(17, DOUBLE_OFFSET);
        dynasm!(self.ops
            ; .arch aarch64
            ; sub x17, X(b), x17
            ; fmov D(double), x17
            ; b =>b_done
            ; =>b_int
            ; scvtf D(double), W(b)
            ; =>b_done
            ; fcmp d31, D(double)
        );
        self.emit_cset_bool(destination, condition, true);
    }

    /// §7.2.11 SameValue of two Numbers in `X(a)` and `X(b)`, branching to
    /// `outcomes`: equal float64 bits, or two NaNs. `x16` holds `NUMBER_TAG`.
    fn emit_number_pair_same_value(&mut self, [a, b]: [u8; 2], double: u8, outcomes: Outcomes) {
        let a_int = self.ops.new_dynamic_label();
        let a_done = self.ops.new_dynamic_label();
        let b_int = self.ops.new_dynamic_label();
        let b_done = self.ops.new_dynamic_label();
        let unordered = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch aarch64
            ; cmp X(a), x16
            ; b.hs =>a_int
        );
        self.load_immediate(17, DOUBLE_OFFSET);
        dynasm!(self.ops
            ; .arch aarch64
            ; sub x17, X(a), x17
            ; fmov d31, x17
            ; b =>a_done
            ; =>a_int
            ; scvtf d31, W(a)
            ; =>a_done
            ; cmp X(b), x16
            ; b.hs =>b_int
        );
        self.load_immediate(17, DOUBLE_OFFSET);
        dynasm!(self.ops
            ; .arch aarch64
            ; sub x17, X(b), x17
            ; fmov D(double), x17
            ; b =>b_done
            ; =>b_int
            ; scvtf D(double), W(b)
            ; =>b_done
            ; fcmp d31, D(double)
            ; b.vs =>unordered
            // Equal values with different bits are `+0` and `-0`.
            ; fmov x16, d31
            ; fmov x17, D(double)
            ; cmp x16, x17
            ; b.eq =>outcomes.equal
            ; b =>outcomes.differ
            ; =>unordered
            ; fcmp d31, d31
            ; b.vc =>outcomes.differ
            ; fcmp D(double), D(double)
            ; b.vc =>outcomes.differ
            ; b =>outcomes.equal
        );
    }

    /// Two distinct cells whose type tags, in `w16`, are equal: strings and
    /// BigInts compare by content, every other type by identity.
    fn emit_same_type_cells(&mut self, [a, b]: [u8; 2], outcomes: Outcomes) {
        dynasm!(self.ops
            ; .arch aarch64
            ; cmp w16, u32::from(otter_vm::bigint::BIG_INT_BODY_TYPE_TAG)
            ; b.eq =>outcomes.leaf
            ; cmp w16, u32::from(otter_vm::string::JS_STRING_BODY_TYPE_TAG)
            ; b.ne =>outcomes.differ
        );
        self.emit_string_equality([a, b], outcomes);
    }

    fn emit_string_equality(&mut self, [a, b]: [u8; 2], outcomes: Outcomes) {
        let layout = self.view.string_layout;
        let length = layout.string_len_byte;
        let atom = layout.atom_byte;
        dynasm!(self.ops
            ; .arch aarch64
            // Strings of different lengths differ without reading their
            // units, and two strings with recorded atoms are equal exactly
            // when their atoms are.
            ; ldr w16, [X(a), length]
            ; ldr w17, [X(b), length]
            ; cmp w16, w17
            ; b.ne =>outcomes.differ
            ; cmp w16, #1 ; b.ne >atoms
            // A one-byte sequential string contains its entire value here.
            ; ldrb w16, [X(a), layout.string_repr_byte]
            ; cmp w16, u32::from(layout.seq_latin1_tag) ; b.ne >atoms
            ; ldrb w17, [X(b), layout.string_repr_byte]
            ; cmp w17, w16 ; b.ne >atoms
            ; ldrb w16, [X(a), layout.string_body_size]
            ; ldrb w17, [X(b), layout.string_body_size]
            ; cmp w16, w17 ; b.eq =>outcomes.equal ; b =>outcomes.differ
            ; atoms:
            ; ldr w16, [X(a), atom]
            ; ldr w17, [X(b), atom]
            ; cbz w16, =>outcomes.leaf
            ; cbz w17, =>outcomes.leaf
            ; cmp w16, w17
            ; b.eq =>outcomes.equal
            ; b =>outcomes.differ
        );
    }

    /// Bind `outcomes.differ` and `outcomes.equal` to the tagged results
    /// under `condition`: the first continues at `done`, the second falls
    /// through. A producer fused into its branch jumps from each to its
    /// successor instead. Defer the content leaf of `outcomes.leaf`.
    fn emit_equality_results(
        &mut self,
        node: NodeId,
        [a, b]: [u8; 2],
        destination: u8,
        condition: Condition,
        outcomes: Outcomes,
        done: DynamicLabel,
    ) {
        let (when_equal, when_differ) = if condition == Condition::Equal {
            (VALUE_TRUE, VALUE_FALSE)
        } else {
            (VALUE_FALSE, VALUE_TRUE)
        };
        if let Some(sink) = self.sink {
            // Fused into its branch: each outcome jumps to its successor.
            let (on_equal, on_differ) = if condition == Condition::Equal {
                (sink.if_true, sink.if_false)
            } else {
                (sink.if_false, sink.if_true)
            };
            dynasm!(self.ops
                ; .arch aarch64
                ; =>outcomes.differ
                ; b =>on_differ
                ; =>outcomes.equal
                ; b =>on_equal
            );
        } else {
            dynasm!(self.ops ; .arch aarch64 ; =>outcomes.differ);
            self.load_immediate(destination, when_differ);
            dynasm!(self.ops ; .arch aarch64 ; b =>done ; =>outcomes.equal);
            self.load_immediate(destination, when_equal);
        }
        let live = self.allocation.node(node).live_registers.clone();
        self.deferred
            .push(Box::new(move |codegen: &mut Codegen<'_>| {
                dynasm!(codegen.ops ; .arch aarch64 ; =>outcomes.leaf);
                let saved = codegen.emit_save_registers(&live);
                // The probe reads two string or BigInt bodies and allocates
                // nothing; its only miss is a null heap, which generated
                // code never passes.
                dynasm!(codegen.ops
                    ; .arch aarch64
                    ; mov x16, X(a)
                    ; mov x17, X(b)
                    ; ldr x0, [x20, THREAD_OFFSET]
                    ; ldr x0, [x0, VM_THREAD_GC_HEAP_OFFSET]
                    ; mov x1, x16
                    ; mov x2, x17
                );
                emit_load_symbol_u64(
                    &mut codegen.ops,
                    &mut codegen.relocations,
                    16,
                    otter_vm::runtime_stubs::STRICT_EQ_LEAF.entry_addr() as u64,
                    RelocationTarget::runtime_stub(abi::STUB_STRICT_EQ_LEAF),
                );
                dynasm!(codegen.ops ; .arch aarch64 ; blr x16 ; mov x16, x0);
                codegen.emit_restore_registers(&live, saved);
                dynasm!(codegen.ops
                    ; .arch aarch64
                    ; cmp x16, VALUE_TRUE as u32
                    ; b.eq =>outcomes.equal
                    ; b =>outcomes.differ
                );
            }));
    }
}
