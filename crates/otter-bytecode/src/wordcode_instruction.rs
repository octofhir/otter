//! Physical instruction encoding for construction, admission and execution.
//!
//! # Contents
//! - [Instruction] packs the opcode, work charge, physical layout and operands.
//! - [Record] and the binary reader derive the same header from wire fields.
//! - Payload access, relocation and edits share the same spill coordinates.
//!
//! # Invariants
//! A record occupies twelve bytes. A fixed operation stores its logical arity.
//! A counted operation stores only the register count. Its layout identifies
//! both the optional field and the list representation before execution.
//! Only the logical operand API reconstructs a synthetic count operand.
//! Two inline words hold the entire payload or a prefix and a dense offset.
//! No physical field can include a VM address.
//!
//! # See also
//! [super::lists] collects register operands. [crate::encoding] verifies them.

#![forbid(unsafe_code)]

use super::{ListShape, Op, RegisterList, RegisterSpan};
use crate::opcode_schema::{OperandKind::Register, operand_kind_at};
use serde::{Deserialize, Serialize};

/// Static work charge for one executed opcode.
///
/// Prepared into the immutable instruction header by every wordcode producer.
#[must_use]
pub const fn work_units(op: Op) -> u8 {
    match op {
        Op::Call
        | Op::TailCall
        | Op::CallWithThis
        | Op::CallForwardArguments
        | Op::CallMethodValue
        | Op::CallSpread
        | Op::New
        | Op::NewSpread
        | Op::SuperConstructSpread
        | Op::Await
        | Op::Yield => 8,
        Op::LoadProperty
        | Op::StoreProperty
        | Op::LoadElement
        | Op::StoreElement
        | Op::HasProperty
        | Op::HasNamedProperty
        | Op::DeleteProperty
        | Op::GetIterator
        | Op::IteratorNext => 4,
        Op::Eval => 16,
        _ => 1,
    }
}

/// Physical payload width, independent of the logical arity.
pub const INLINE_OPERAND_WORDS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Layout {
    Flat,
    Pair,
    List,
    Range,
    FieldList,
    FieldRange,
}

impl Layout {
    const fn fixed(op: Op, n: u8) -> Self {
        if n > 2
            && matches!(
                (operand_kind_at(op, 0), operand_kind_at(op, 1)),
                (Some(Register), Some(Register))
            )
        {
            Self::Pair
        } else {
            Self::Flat
        }
    }

    const fn list(shape: ListShape, range: bool) -> Self {
        match (shape.extra(), range) {
            (false, false) => Self::List,
            (false, true) => Self::Range,
            (true, false) => Self::FieldList,
            (true, true) => Self::FieldRange,
        }
    }

    const fn counted(self) -> bool {
        !matches!(self, Self::Flat | Self::Pair)
    }

    const fn field(self) -> bool {
        matches!(self, Self::FieldList | Self::FieldRange)
    }
}

/// One logical instruction. Only counted opcodes need a wire length.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(into = "Record", try_from = "Record")]
pub struct Instruction {
    /// Opcode identity; operand formats come from its schema row.
    pub op: Op,
    // Fixed operand count or number of registers in a counted tail.
    len: u8,
    header: u8,
    pub(super) ordinal: u8,
    words: [u32; INLINE_OPERAND_WORDS],
}

// Ordinals belong to positions in a frozen body. Comparing instructions
// in isolation (including builder and wire records) compares their content.
impl PartialEq for Instruction {
    fn eq(&self, other: &Self) -> bool {
        self.op == other.op
            && self.len == other.len
            && self.has_register_range() == other.has_register_range()
            && self.words == other.words
    }
}
impl Eq for Instruction {}

/// Serde and the binary codec share the same arity and physical words.
#[derive(Serialize, Deserialize)]
struct Record {
    op: Op,
    list: Option<u32>,
    words: [u32; INLINE_OPERAND_WORDS],
}

impl From<Instruction> for Record {
    fn from(inst: Instruction) -> Self {
        Self {
            op: inst.op,
            list: inst.encoded_list(),
            words: inst.words,
        }
    }
}

impl TryFrom<Record> for Instruction {
    type Error = &'static str;
    fn try_from(value: Record) -> Result<Self, Self::Error> {
        let mut inst = Self::from_encoding(value.op, value.list).ok_or("invalid wordcode arity")?;
        inst.words = value.words;
        Ok(inst)
    }
}

const _: [(); 12] = [(); std::mem::size_of::<Instruction>()];
const _: [(); 4] = [(); std::mem::align_of::<Instruction>()];

impl Instruction {
    const fn new(op: Op, len: u8, layout: Layout, words: [u32; 2]) -> Self {
        let units = work_units(op);
        assert!(units < 32);
        Self {
            op,
            len,
            header: units | ((layout as u8) << 5),
            ordinal: 0,
            words,
        }
    }

    const fn layout(&self) -> Layout {
        match self.header >> 5 {
            0 => Layout::Flat,
            1 => Layout::Pair,
            2 => Layout::List,
            3 => Layout::Range,
            4 => Layout::FieldList,
            _ => Layout::FieldRange,
        }
    }

    /// Static metering weight, independent of the physical payload.
    #[must_use]
    pub const fn work_units(self) -> u8 {
        self.header & 31
    }

    /// Ordinal in this instruction's family and page in the frozen body.
    #[must_use]
    pub const fn site_ordinal(&self) -> usize {
        self.ordinal as usize
    }

    /// Number of logical operands, including the schema's count field.
    #[must_use]
    pub const fn operand_count(self) -> usize {
        if self.layout().counted() {
            self.op.operand_count() + self.len as usize
        } else {
            self.len as usize
        }
    }

    /// Whether the register sequence is represented by its start and length.
    #[must_use]
    pub const fn has_register_range(&self) -> bool {
        matches!(self.layout(), Layout::Range | Layout::FieldRange)
    }

    /// Fixed opcodes have no wire count. A list's low bit selects a span.
    pub(crate) fn encoded_list(&self) -> Option<u32> {
        self.layout()
            .counted()
            .then(|| u32::from(self.len) * 2 + u32::from(self.has_register_range()))
    }

    pub(crate) fn from_encoding(op: Op, list: Option<u32>) -> Option<Self> {
        match (ListShape::of(op), list) {
            (Some(shape), Some(encoded)) => {
                let len = u8::try_from(encoded >> 1).ok()?;
                len.checked_add(shape.prefix as u8)?;
                let range = encoded & 1 != 0;
                if (range && len == 0) || (!range && len == 1) {
                    return None;
                }
                Some(Self::new(op, len, Layout::list(shape, range), [0; 2]))
            }
            (None, None) => Some(Self::from_raw_parts(
                op,
                u8::try_from(op.operand_count()).ok()?,
                [0; 2],
            )),
            _ => None,
        }
    }

    pub(crate) const fn from_raw_parts(op: Op, count: u8, words: [u32; 2]) -> Self {
        Self::new(op, count, Layout::fixed(op, count), words)
    }

    /// Emit fixed operands and the register prefix, if present.
    pub(super) fn fixed(
        op: Op,
        mut words: impl Iterator<Item = u32>,
        overflow: &mut Vec<u32>,
    ) -> Self {
        let count = u8::try_from(op.operand_count()).expect("fixed arity");
        let mut inst = Self::from_raw_parts(op, count, [0; 2]);
        if inst.packed_prefix() {
            let first = words.next().expect("first register");
            let second = words.next().expect("second register");
            inst.words[0] = first | (second << 16);
        }
        inst.write_payload(overflow, words);
        inst
    }

    pub(super) fn counted(
        op: Op,
        shape: ListShape,
        pair: u32,
        field: Option<u32>,
        len: usize,
        registers: &[u32],
        overflow: &mut Vec<u32>,
    ) -> Self {
        assert!(
            shape.prefix + len <= u8::MAX as usize,
            "instruction arity exceeds u8"
        );
        debug_assert_eq!(field.is_some(), shape.extra());
        let mut inst = Self::new(
            op,
            len as u8,
            Layout::list(shape, registers.len() == 1),
            [pair, 0],
        );
        inst.write_payload(overflow, field.into_iter().chain(registers.iter().copied()));
        inst
    }

    fn write_payload(&mut self, overflow: &mut Vec<u32>, words: impl Iterator<Item = u32>) {
        if let Some(offset) = self.offset_mut() {
            *offset = u32::try_from(overflow.len()).expect("wordcode overflow offset");
            overflow.extend(words);
        } else {
            let start = self.packed_prefix() as usize;
            for (slot, word) in self.words[start..].iter_mut().zip(words) {
                *slot = word;
            }
        }
    }

    pub(super) const fn packed_prefix(&self) -> bool {
        !matches!(self.layout(), Layout::Flat)
    }

    /// Number of full-width physical words following the packed prefix.
    const fn payload_len(&self) -> usize {
        let n = self.len as usize;
        match self.layout() {
            Layout::Flat | Layout::List => n,
            Layout::Pair => n - 2,
            Layout::Range => 1,
            Layout::FieldList => n + 1,
            Layout::FieldRange => 2,
        }
    }

    pub(crate) const fn stored_words(&self) -> usize {
        let prefix = self.packed_prefix() as usize;
        if self.operands_are_inline() {
            prefix + self.payload_len()
        } else {
            prefix + 1
        }
    }

    pub(crate) fn encoded_words(&self) -> &[u32] {
        &self.words[..self.stored_words()]
    }

    pub(crate) fn encoded_words_mut(&mut self) -> &mut [u32] {
        let used = self.stored_words();
        &mut self.words[..used]
    }

    pub(crate) const fn operand_storage(&self) -> (u8, &[u32; INLINE_OPERAND_WORDS]) {
        (self.operand_count() as u8, &self.words)
    }

    /// Whether this instruction owns no shared overflow words.
    #[must_use]
    pub const fn operands_are_inline(self) -> bool {
        self.packed_prefix() as usize + self.payload_len() <= INLINE_OPERAND_WORDS
    }

    pub(crate) const fn spill(&self) -> Option<(u32, usize)> {
        if self.operands_are_inline() {
            None
        } else {
            Some((
                self.words[self.packed_prefix() as usize],
                self.payload_len(),
            ))
        }
    }

    pub(super) fn offset_mut(&mut self) -> Option<&mut u32> {
        if self.operands_are_inline() {
            return None;
        }
        let index = self.packed_prefix() as usize;
        Some(&mut self.words[index])
    }

    pub(crate) fn full_words<'a>(&'a self, overflow: &'a [u32]) -> Option<&'a [u32]> {
        let start = self.packed_prefix() as usize;
        let len = self.payload_len();
        if start + len <= INLINE_OPERAND_WORDS {
            Some(&self.words[start..start + len])
        } else {
            overflow.get(self.words[start] as usize..)?.get(..len)
        }
    }

    /// Packed destination and second register. A literal reserves the
    /// second half as zero padding.
    #[must_use]
    pub const fn register_pair(&self) -> (u16, u16) {
        debug_assert!(self.packed_prefix());
        (self.words[0] as u16, (self.words[0] >> 16) as u16)
    }

    /// Two registers and an inline full-width third operand.
    #[must_use]
    pub const fn triple(&self) -> (u16, u16, u32) {
        debug_assert!(matches!(self.layout(), Layout::Pair) && self.len == 3);
        let (a, b) = self.register_pair();
        (a, b, self.words[1])
    }

    /// Independent word of an inline fixed instruction.
    #[must_use]
    pub const fn direct_word(&self, index: usize) -> u32 {
        debug_assert!(
            !self.packed_prefix() && self.operands_are_inline() && index < self.len as usize
        );
        self.words[index]
    }

    /// Register at logical position zero of an inline or prefixed instruction.
    #[must_use]
    pub const fn first_register(&self) -> u16 {
        debug_assert!(self.packed_prefix() || (self.len > 0 && self.operands_are_inline()));
        self.words[0] as u16
    }

    pub(super) fn set_register(&mut self, index: usize, word: u32) {
        debug_assert!(self.packed_prefix() && index < 2 && word <= u32::from(u16::MAX));
        let shift = index * 16;
        self.words[0] = (self.words[0] & !(0xffff << shift)) | (word << shift);
    }

    /// A call or literal reads only the prepared header and physical words.
    pub(super) fn register_list<'a>(&self, payload: &'a [u32]) -> RegisterList<'a> {
        debug_assert!(self.layout().counted());
        let registers = &payload[usize::from(self.layout().field())..];
        if self.has_register_range() {
            RegisterList::Consecutive(RegisterSpan {
                first: registers[0] as u16,
                count: u16::from(self.len),
            })
        } else {
            RegisterList::Words(registers)
        }
    }

    /// Logical reads include synthetic counts and individual span registers.
    pub(super) fn operand_word(&self, overflow: &[u32], index: usize) -> Option<u32> {
        if index >= self.operand_count() {
            return None;
        }
        if self.layout().counted() {
            let shape = ListShape::of(self.op)?;
            if index == shape.count {
                return Some(u32::from(self.len));
            }
            if index >= shape.prefix {
                let payload = self.full_words(overflow)?;
                let regs = &payload[usize::from(shape.extra())..];
                let i = index - shape.prefix;
                return if self.has_register_range() {
                    regs[0].checked_add(i as u32)
                } else {
                    regs.get(i).copied()
                };
            }
        }
        if self.packed_prefix() && index < 2 {
            return Some((self.words[0] >> (index * 16)) & 0xffff);
        }
        self.full_words(overflow)?
            .get(index - 2 * self.packed_prefix() as usize)
            .copied()
    }

    /// Mutation by word is restricted to real full-width operands.
    /// List edits must reselect the canonical storage form.
    pub(super) fn full_word_mut<'a>(
        &'a mut self,
        overflow: &'a mut [u32],
        index: usize,
    ) -> Option<&'a mut u32> {
        if index >= self.operand_count()
            || (self.layout().counted() && (index != 2 || !self.layout().field()))
        {
            return None;
        }
        let prefix = self.packed_prefix() as usize;
        let i = index.checked_sub(prefix * 2)?;
        match self.spill() {
            Some((offset, _)) => overflow.get_mut((offset as usize).checked_add(i)?),
            None => self.words.get_mut(prefix + i),
        }
    }
}
