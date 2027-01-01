//! Physical register lists shared by calls and literal initialization.
//!
//! # Contents
//! - [RegisterListBuilder] accumulates source registers during lowering.
//! - [RegisterList] lends a verified range or an ordered list to the VM.
//! - [ListShape] maps the schema's logical count and optional field to words.
//!
//! # Invariants
//! A list has a destination and optionally a second register in word zero.
//! Word one holds zero, a single payload word or the overflow offset. The
//! payload is an optional receiver or pool index followed by register data.
//! A nonempty consecutive run has one register word. All other lists keep
//! every occurrence in order. Logical arity adds the schema prefix to the stored count.
//!
//! # See also
//! [super::calls] binds call conventions. [crate::encoding] checks input.

#![forbid(unsafe_code)]

use super::{FunctionCode, FunctionCodeBuilder, Instruction, Op, Operand, checked_word};
use crate::opcode_schema::{OperandShape, opcode_schema};
use smallvec::SmallVec;

/// Nonempty interval encoded by its start and logical arity. Only the caller owns its values.
/// Publication checks the coordinates against the actual attached window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegisterSpan {
    pub(super) first: u16,
    pub(super) count: u16,
}

impl RegisterSpan {
    /// Coordinates in a register file. The owner checks its live extent.
    #[must_use]
    pub fn range(self) -> std::ops::Range<usize> {
        let start = usize::from(self.first);
        start..start + usize::from(self.count)
    }
}

/// Register coordinates independent of a particular borrow of the caller.
/// Calls and literal initializers borrow these coordinates without copying values.
#[derive(Clone, Copy)]
pub enum RegisterList<'code> {
    /// Adjacent actuals in source order.
    Consecutive(RegisterSpan),
    /// Individual register numbers, including repeated actuals.
    Words(&'code [u32]),
}

impl<'code> RegisterList<'code> {
    /// Index a verified sequence without materializing it.
    #[must_use]
    pub fn register(self, index: usize) -> usize {
        match self {
            Self::Consecutive(span) => {
                assert!(index < usize::from(span.count));
                usize::from(span.first) + index
            }
            Self::Words(words) => words[index] as usize,
        }
    }

    /// Number of registers in source order.
    #[must_use]
    pub fn len(self) -> usize {
        match self {
            Self::Consecutive(span) => usize::from(span.count),
            Self::Words(words) => words.len(),
        }
    }

    /// Whether no arguments were supplied.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// Separate the receiver of Function.prototype.call from the forwarded
    /// arguments. Each supplied register is consumed exactly once.
    #[must_use]
    pub fn split_receiver(self) -> (Option<u16>, Self) {
        match self {
            Self::Consecutive(span) => {
                let rest = if span.count == 1 {
                    Self::Words(&[])
                } else {
                    Self::Consecutive(RegisterSpan {
                        first: span.first + 1,
                        count: span.count - 1,
                    })
                };
                (Some(span.first), rest)
            }
            Self::Words(words) => match words.split_first() {
                Some((&first, rest)) => (Some(first as u16), Self::Words(rest)),
                None => (None, self),
            },
        }
    }
}

/// Registers as they are produced, independent of their eventual opcode.
/// A span extends in place. Only the first gap forces its prefix to expand.
#[derive(Debug, Default)]
pub struct RegisterListBuilder {
    words: SmallVec<[u32; 4]>,
    len: usize,
}

impl RegisterListBuilder {
    /// Append a source in evaluation order, retaining aliases and repeats.
    pub fn push(&mut self, register: u16) {
        let word = u32::from(register);
        if self.words.len() == 1 {
            let first = self.words[0];
            if word == first + self.len as u32 {
                self.len += 1;
                return;
            }
            self.words.extend(first + 1..first + self.len as u32);
        }
        self.words.push(word);
        self.len += 1;
    }

    /// First actual of a possible direct eval.
    #[must_use]
    pub fn first(&self) -> Option<u16> {
        self.words.first().map(|&r| r as u16)
    }
}

impl FromIterator<u16> for RegisterListBuilder {
    fn from_iter<T: IntoIterator<Item = u16>>(registers: T) -> Self {
        let mut list = Self::default();
        for register in registers {
            list.push(register);
        }
        list
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ListShape {
    pub prefix: usize,
    pub count: usize,
}

impl ListShape {
    pub(crate) const fn of(op: Op) -> Option<Self> {
        match opcode_schema(op).operand_shape {
            OperandShape::Variadic {
                prefix,
                count_operand_index,
                ..
            } => Some(Self {
                prefix: prefix.len(),
                count: count_operand_index,
            }),
            OperandShape::Fixed(_) => None,
        }
    }

    /// Index two, when present and distinct from the logical count.
    pub(crate) const fn extra(self) -> bool {
        self.prefix > 2 && self.count != 2
    }

    pub(crate) const fn literal(self) -> bool {
        self.count == 1
    }
}

impl FunctionCodeBuilder {
    /// Emit a counted instruction without materializing a count operand.
    /// Fixed fields are supplied in schema order with the count omitted.
    pub fn push_variadic(
        &mut self,
        op: Op,
        fixed: &[Operand],
        registers: &RegisterListBuilder,
    ) -> u32 {
        let shape = ListShape::of(op).expect("expected counted opcode");
        assert_eq!(fixed.len() + 1, shape.prefix);
        let pc = self.next_pc();
        let inst = self.pack_list(op, shape, fixed.iter().copied(), registers);
        self.instructions.push(inst);
        pc
    }

    pub(super) fn pack_list(
        &mut self,
        op: Op,
        shape: ListShape,
        mut fixed: impl Iterator<Item = Operand>,
        registers: &RegisterListBuilder,
    ) -> Instruction {
        let specs = opcode_schema(op).operand_shape.prefix();
        let mut next =
            |index: usize| checked_word(op, fixed.next().expect("fixed field"), specs[index]);
        let mut pair = next(0);
        if !shape.literal() {
            pair |= next(1) << 16;
        }
        let extra = shape.extra().then(|| next(2));
        Instruction::counted(
            op,
            shape,
            pair,
            extra,
            registers.len,
            &registers.words,
            &mut self.overflow_operand_words,
        )
    }
}

impl FunctionCode {
    pub(super) fn payload<'a>(&'a self, inst: &'a Instruction) -> &'a [u32] {
        inst.full_words(&self.storage.overflow_operand_words)
            .expect("verified payload")
    }

    /// Initializers for an array literal, excluding its destination.
    #[must_use]
    pub fn array_registers<'a>(&'a self, inst: &'a Instruction) -> RegisterList<'a> {
        debug_assert_eq!(inst.op, Op::NewArray);
        inst.register_list(self.payload(inst))
    }

    /// The first property key and ordered initializers of an object literal.
    #[must_use]
    pub fn object_registers<'a>(&'a self, inst: &'a Instruction) -> (u32, RegisterList<'a>) {
        debug_assert_eq!(inst.op, Op::NewObjectLiteral);
        let words = self.payload(inst);
        (words[0], inst.register_list(words))
    }
}
