//! Authoritative compiler/wire wordcode storage and mutable construction.
//!
//! The compiler builds one [`FunctionCode`] through
//! [`FunctionCodeBuilder`]. The VM verifies and admits that frozen product
//! into its shared execution body. Binary modules use the same packed words.
//!
//! # Contents
//! - [`Instruction`] packs layout, work and contiguous call arguments beside
//!   a page-local site ordinal.
//! - [`FunctionCode`] — frozen instructions, overflow table and derived body facts.
//! - [`FunctionCodeBuilder`] — one word packer for typed register lists and decoded operands.
//!   Edits retain packed instructions and move only displaced overflow words.
//! - [`OperandView`] — borrowed schema-typed operand decoding.
//!
//! # Invariants
//! - Operand kinds and counts come from the opcode schema. Packing checks
//!   each typed operand as it emits the word.
//! - Zero to two operands occupy independent words. Longer instructions with
//!   a register pair pack it into word zero. Word one carries the third operand
//!   or the offset of the remaining tail. Other long forms spill as a whole.
//! - A nonempty sequence of ascending consecutive argument registers is
//!   recognized on freeze. This fact is never serialized or trusted on input.
//! - Frozen bodies use one canonical storage form: inline padding is zero and
//!   overflow ranges are dense, ordered, and wholly in bounds.
//! - Instruction position is the only logical PC. Freeze builds the sparse byte
//!   index, normal block boundaries and property site order beside the words.
//! - A frozen [`FunctionCode`] is the canonical compiler, wire, debug and VM
//!   execution representation, shared without an instruction copy.
//! - Parameter aliases are entry operands owned by the same storage as the words.
//! - Cloning a frozen body shares its arrays and its physical resource lease.
//!   Pool relocation changes only full-width indices on an exclusive owner.
//!   Admission never changes words or recomputes static site facts.
//!
//! # See also
//! - [`crate::opcode_schema`]
//! - [`crate::encoding`]

use crate::MappedArgumentBinding;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::sync::Arc;

#[path = "wordcode_calls.rs"]
mod calls;
pub use calls::{
    ArgumentRegisters, CallArguments, CallKind, CallOperands, MethodOperands, RegisterSpan,
};
#[path = "wordcode_handlers.rs"]
mod handlers;
pub use handlers::{CodeBlockControlFlowView, ExceptionTable};
#[path = "wordcode_coordinates.rs"]
mod coordinates;
#[path = "wordcode_sites.rs"]
mod sites;
#[path = "wordcode_storage.rs"]
mod storage;
pub use sites::{BodyFacts, PropertySite, SiteCounts, SiteKind};
use storage::Storage;

use crate::{Op, Operand, opcode_schema};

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

/// Derived once, never trusted from serialized input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Layout {
    Direct,
    Triple,
    PairAndTail,
    Overflow,
}

impl Layout {
    const fn of(op: Op, count: u8) -> Self {
        use opcode_schema::{OperandKind::Register, operand_kind_at};
        if count <= 2 {
            Self::Direct
        } else if matches!(
            (operand_kind_at(op, 0), operand_kind_at(op, 1)),
            (Some(Register), Some(Register))
        ) {
            if count == 3 {
                Self::Triple
            } else {
                Self::PairAndTail
            }
        } else {
            Self::Overflow
        }
    }

    const fn offset_index(self) -> Option<usize> {
        match self {
            Self::Direct | Self::Triple => None,
            Self::Overflow => Some(0),
            Self::PairAndTail => Some(1),
        }
    }
}

/// One logical instruction. Only the opcode, arity and payload are serialized.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Instruction {
    /// Opcode identity; operand formats come from its schema row.
    pub op: Op,
    operand_count: u8,
    #[serde(skip)]
    header: u8,
    #[serde(skip)]
    ordinal: u8,
    words: [u32; INLINE_OPERAND_WORDS],
}

// Ordinals belong to positions in a frozen body. Comparing instructions
// in isolation (including builder and wire records) compares their content.
impl PartialEq for Instruction {
    fn eq(&self, other: &Self) -> bool {
        self.op == other.op && self.operand_storage() == other.operand_storage()
    }
}
impl Eq for Instruction {}

impl<'de> Deserialize<'de> for Instruction {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Record {
            op: Op,
            operand_count: u8,
            words: [u32; INLINE_OPERAND_WORDS],
        }
        let record = Record::deserialize(deserializer)?;
        Ok(Self::from_raw_parts(
            record.op,
            record.operand_count,
            record.words,
        ))
    }
}

const _: [(); 12] = [(); std::mem::size_of::<Instruction>()];
const _: [(); 4] = [(); std::mem::align_of::<Instruction>()];

impl Instruction {
    const CALL_RANGE: u8 = 1 << 5;

    /// This frozen call's actuals name a single ascending register interval.
    /// The count and first register still live in the canonical operand tail.
    #[inline]
    #[must_use]
    pub const fn has_argument_range(&self) -> bool {
        self.header & Self::CALL_RANGE != 0
    }

    pub(crate) const fn from_raw_parts(
        op: Op,
        operand_count: u8,
        words: [u32; INLINE_OPERAND_WORDS],
    ) -> Self {
        Self {
            op,
            operand_count,
            header: {
                let units = work_units(op);
                assert!(units < Self::CALL_RANGE);
                units | ((Layout::of(op, operand_count) as u8) << 6)
            },
            ordinal: 0,
            words,
        }
    }

    pub(crate) const fn stored_words(op: Op, count: u8) -> usize {
        match Layout::of(op, count) {
            Layout::Direct => count as usize,
            Layout::Overflow => 1,
            Layout::Triple | Layout::PairAndTail => 2,
        }
    }

    pub(crate) const fn operand_storage(&self) -> (u8, &[u32; INLINE_OPERAND_WORDS]) {
        (self.operand_count, &self.words)
    }

    /// Number of logical operands.
    #[must_use]
    pub const fn operand_count(self) -> usize {
        self.operand_count as usize
    }

    /// Whether the entire instruction is self-contained.
    #[must_use]
    pub const fn operands_are_inline(self) -> bool {
        self.layout().offset_index().is_none()
    }

    /// Static metering weight, prepared once with the opcode.
    #[inline]
    #[must_use]
    pub const fn work_units(self) -> u8 {
        self.header & (Self::CALL_RANGE - 1)
    }

    /// Ordinal in this instruction's family and page in the frozen body.
    /// Only meaningful for opcodes with a typed [SiteKind].
    #[inline]
    #[must_use]
    pub const fn site_ordinal(&self) -> usize {
        self.ordinal as usize
    }

    #[inline]
    const fn layout(&self) -> Layout {
        match self.header >> 6 {
            0 => Layout::Direct,
            1 => Layout::Triple,
            2 => Layout::PairAndTail,
            _ => Layout::Overflow,
        }
    }

    /// Fixed register prefix of a verified three-or-more operand instruction.
    #[inline]
    #[must_use]
    pub const fn register_pair(&self) -> (u16, u16) {
        debug_assert!(matches!(
            self.layout(),
            Layout::Triple | Layout::PairAndTail
        ));
        (self.words[0] as u16, (self.words[0] >> 16) as u16)
    }

    /// Two registers and a full-width register, constant or signed immediate.
    #[inline]
    #[must_use]
    pub const fn triple(&self) -> (u16, u16, u32) {
        debug_assert!(matches!(self.layout(), Layout::Triple));
        let (a, b) = self.register_pair();
        (a, b, self.words[1])
    }

    /// Direct operand of a verified instruction with zero to two operands.
    #[inline]
    #[must_use]
    pub const fn direct_word(&self, index: usize) -> u32 {
        debug_assert!(matches!(self.layout(), Layout::Direct) && index < self.operand_count());
        self.words[index]
    }

    /// First register of a verified instruction with a register prefix.
    #[inline]
    #[must_use]
    pub const fn first_register(&self) -> u16 {
        debug_assert!(self.operand_count() > 0 && !matches!(self.layout(), Layout::Overflow));
        self.words[0] as u16
    }

    pub(crate) const fn spill(&self) -> Option<(u32, usize)> {
        match self.layout().offset_index() {
            Some(i) => Some((self.words[i], self.operand_count() - i * 2)),
            None => None,
        }
    }

    /// The contiguous part of the operand list. Only a packed register
    /// pair can precede this slice. May be used before verification.
    pub(crate) fn full_words<'a>(&'a self, overflow: &'a [u32]) -> Option<&'a [u32]> {
        match self.layout() {
            Layout::Direct => Some(&self.words[..self.operand_count()]),
            Layout::Triple => Some(&self.words[1..]),
            Layout::Overflow | Layout::PairAndTail => {
                let (offset, len) = self.spill()?;
                overflow.get(offset as usize..)?.get(..len)
            }
        }
    }

    // Packed register halves are never pool indices.
    fn full_word_mut<'a>(
        &'a mut self,
        overflow: &'a mut [u32],
        index: usize,
    ) -> Option<&'a mut u32> {
        if index >= self.operand_count() {
            return None;
        }
        match self.layout() {
            Layout::Direct => Some(&mut self.words[index]),
            Layout::Triple | Layout::PairAndTail if index < 2 => None,
            Layout::Triple => Some(&mut self.words[1]),
            Layout::PairAndTail => {
                overflow.get_mut((self.words[1] as usize).checked_add(index - 2)?)
            }
            Layout::Overflow => overflow.get_mut((self.words[0] as usize).checked_add(index)?),
        }
    }

    fn operand_word(&self, overflow: &[u32], index: usize) -> Option<u32> {
        if index >= self.operand_count() {
            return None;
        }
        match self.layout() {
            Layout::Direct => Some(self.words[index]),
            Layout::Triple | Layout::PairAndTail if index < 2 => {
                Some((self.words[0] >> (16 * index)) & 0xffff)
            }
            Layout::Triple => Some(self.words[1]),
            Layout::PairAndTail => overflow
                .get((self.words[1] as usize).checked_add(index - 2)?)
                .copied(),
            Layout::Overflow => overflow
                .get((self.words[0] as usize).checked_add(index)?)
                .copied(),
        }
    }
}

/// Frozen compiler and execution wordcode with one physical shared owner.
#[derive(Debug, Clone, Default)]
pub struct FunctionCode {
    storage: Arc<Storage>,
}

impl PartialEq for FunctionCode {
    fn eq(&self, other: &Self) -> bool {
        self.raw_parts() == other.raw_parts()
            && self.mapped_argument_bindings() == other.mapped_argument_bindings()
    }
}
impl Eq for FunctionCode {}

impl Serialize for FunctionCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("FunctionCode", 3)?;
        state.serialize_field("mapped_argument_bindings", self.mapped_argument_bindings())?;
        state.serialize_field("instructions", &self.storage.instructions)?;
        state.serialize_field(
            "overflow_operand_words",
            &self.storage.overflow_operand_words,
        )?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for FunctionCode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct SerializedFunctionCode {
            mapped_argument_bindings: Box<[MappedArgumentBinding]>,
            instructions: Box<[Instruction]>,
            overflow_operand_words: Box<[u32]>,
        }

        let serialized = SerializedFunctionCode::deserialize(deserializer)?;
        let code = Self::from_frozen_parts(
            serialized.instructions,
            serialized.overflow_operand_words,
            serialized.mapped_argument_bindings,
        );
        crate::encoding::verify_wordcode_function(&code).map_err(serde::de::Error::custom)?;
        Ok(code)
    }
}

impl FunctionCode {
    /// Freeze instructions, operand storage and parameter aliases as one body.
    pub(crate) fn from_raw_parts(
        instructions: Vec<Instruction>,
        overflow_operand_words: Vec<u32>,
        mapped_argument_bindings: Vec<MappedArgumentBinding>,
    ) -> Self {
        Self::from_frozen_parts(
            instructions.into_boxed_slice(),
            overflow_operand_words.into_boxed_slice(),
            mapped_argument_bindings.into_boxed_slice(),
        )
    }

    fn from_frozen_parts(
        instructions: Box<[Instruction]>,
        overflow_operand_words: Box<[u32]>,
        mapped_argument_bindings: Box<[MappedArgumentBinding]>,
    ) -> Self {
        Self {
            storage: Arc::new(Storage::new(
                instructions,
                overflow_operand_words,
                mapped_argument_bindings,
            )),
        }
    }

    /// Sloppy parameter aliases in ascending argument order. Duplicate names
    /// retain only the last binding. The owning function verifies the register
    /// and slot coordinates against its parameter and frame limits.
    #[must_use]
    pub fn mapped_argument_bindings(&self) -> &[MappedArgumentBinding] {
        &self.storage.mapped_argument_bindings
    }

    /// Static facts derived on freeze, never supplied by serialized input.
    #[must_use]
    pub fn facts(&self) -> &BodyFacts {
        &self.storage.facts
    }

    // Skip the untouched prefix before taking exclusive ownership. Even
    // shared bodies without relocated indices keep their original storage.
    pub(crate) fn relocate_pools(
        &mut self,
        constants: &std::ops::Range<u32>,
        templates: &std::ops::Range<u32>,
    ) -> Result<(), crate::BytecodeRebaseError> {
        use crate::BytecodeRebaseError as Error;
        if constants.start == 0 && templates.start == 0 {
            return Ok(());
        }
        let relocations = |op| {
            opcode_schema::opcode_schema(op)
                .operand_shape
                .prefix()
                .iter()
                .enumerate()
                .filter_map(|(index, spec)| {
                    let pool = match spec.pool? {
                        opcode_schema::OperandPool::Constants => constants,
                        opcode_schema::OperandPool::Templates => templates,
                    };
                    (pool.start != 0).then_some((index, pool))
                })
        };
        let Some(first) = self
            .iter()
            .position(|inst| relocations(inst.op).next().is_some())
        else {
            return Ok(());
        };
        let storage = Storage::exclusive(&mut self.storage, None).map_err(Error::Allocation)?;
        for (pc, inst) in storage.instructions.iter_mut().enumerate().skip(first) {
            for (index, pool) in relocations(inst.op) {
                let invalid = Error::InvalidOperand { pc, index };
                let slot = inst.full_word_mut(&mut storage.overflow_operand_words, index);
                let Some(slot) = slot else {
                    return Err(invalid);
                };
                if *slot >= pool.end - pool.start {
                    return Err(invalid);
                }
                *slot += pool.start;
            }
        }
        Ok(())
    }

    /// Admit the immutable physical owner before executable publication.
    /// Existing admitted clones share the same lease, including across snapshots.
    /// Unadmitted aliases detach before admission so a refused publication cannot
    /// attach a charge to an externally retained compiler DTO.
    ///
    /// # Errors
    /// Returns the original resource refusal before an owner is published.
    pub fn admit_storage(
        &mut self,
        account: &otter_resource::ResourceAccount,
    ) -> Result<(), otter_resource::ResourceError> {
        Storage::admit(&mut self.storage, account)
    }

    pub(crate) fn storage_identity(&self) -> usize {
        Arc::as_ptr(&self.storage) as usize
    }

    /// Whether two immutable bodies have exactly the same physical owner.
    #[must_use]
    pub fn shares_storage(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.storage, &other.storage)
    }

    /// Read one logical operand without constructing a decoded DTO.
    #[inline]
    #[must_use]
    pub fn operand_word(&self, instruction: &Instruction, index: usize) -> Option<u32> {
        instruction.operand_word(&self.storage.overflow_operand_words, index)
    }

    /// Borrow a fixed instruction whose entire payload is stored out of line.
    /// Resolve one range for all operands, including mixed register/constant
    /// forms which cannot start with a packed register pair.
    #[inline]
    #[must_use]
    pub fn wide_operands<'a, const N: usize>(
        &'a self,
        instruction: &'a Instruction,
    ) -> Option<&'a [u32; N]> {
        if instruction.layout() != Layout::Overflow {
            return None;
        }
        instruction
            .full_words(&self.storage.overflow_operand_words)?
            .try_into()
            .ok()
    }

    /// Contiguous words following the first two operands, including any
    /// variadic header. Callers borrow argument registers directly from here.
    #[inline]
    #[must_use]
    pub fn operand_tail<'a>(&'a self, instruction: &'a Instruction) -> Option<&'a [u32]> {
        let words = instruction.full_words(&self.storage.overflow_operand_words)?;
        if words.len() == instruction.operand_count() {
            words.get(2..)
        } else {
            Some(words)
        }
    }

    /// Instruction stream and overflow operands, excluding the entry aliases.
    pub(crate) fn raw_parts(&self) -> (&[Instruction], &[u32]) {
        (
            &self.storage.instructions,
            &self.storage.overflow_operand_words,
        )
    }

    /// Physical bytes in the shared operand table, excluding register pairs
    /// stored in the instruction stream and the shared owner header.
    #[must_use]
    pub fn overflow_bytes(&self) -> usize {
        std::mem::size_of_val(&*self.storage.overflow_operand_words)
    }

    /// Heap bytes this body retains for its owner's lifetime: the fixed
    /// instructions, overflow operands, entry aliases, derived indexes and
    /// shared header. A saturated count fails admission closed.
    #[must_use]
    pub fn retained_bytes(&self) -> u64 {
        self.storage.retained_bytes()
    }

    /// Number of logical instructions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.storage.instructions.len()
    }

    /// Whether the body contains no instructions.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.storage.instructions.is_empty()
    }

    /// Iterate in canonical logical-PC order.
    pub fn iter(&self) -> std::slice::Iter<'_, Instruction> {
        self.storage.instructions.iter()
    }

    /// Every instruction, indexed by logical PC.
    #[must_use]
    pub fn instructions(&self) -> &[Instruction] {
        &self.storage.instructions
    }

    /// Instruction at one logical PC.
    #[must_use]
    pub fn get(&self, pc: usize) -> Option<&Instruction> {
        self.storage.instructions.get(pc)
    }

    /// Borrow schema-typed operands for an instruction owned by this body.
    #[must_use]
    pub const fn operands<'a>(&'a self, instruction: &'a Instruction) -> OperandView<'a> {
        OperandView {
            code: self,
            instruction,
        }
    }

    /// Decode one operand.
    #[must_use]
    pub fn operand(&self, instruction: &Instruction, index: usize) -> Option<Operand> {
        let word = instruction.operand_word(&self.storage.overflow_operand_words, index)?;
        let kind = opcode_schema::operand_kind_at(instruction.op, index)?;
        opcode_schema::decode_operand_word(kind, word)
    }

    /// Re-open this body for linker/compiler transformations.
    #[must_use]
    pub fn to_builder(&self) -> FunctionCodeBuilder {
        FunctionCodeBuilder {
            instructions: self.storage.instructions.to_vec(),
            overflow_operand_words: self.storage.overflow_operand_words.to_vec(),
            mapped_argument_bindings: self.mapped_argument_bindings().to_vec(),
        }
    }
}

impl std::ops::Index<usize> for FunctionCode {
    type Output = Instruction;

    fn index(&self, index: usize) -> &Self::Output {
        &self.storage.instructions[index]
    }
}

impl From<Vec<crate::Instruction>> for FunctionCode {
    fn from(decoded: Vec<crate::Instruction>) -> Self {
        let mut builder = FunctionCodeBuilder::new();
        for instruction in decoded {
            builder.push(instruction.op, &instruction.operands);
        }
        builder.finish()
    }
}

impl<'a> IntoIterator for &'a FunctionCode {
    type Item = &'a Instruction;
    type IntoIter = std::slice::Iter<'a, Instruction>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Mutable single-owner construction surface for [`FunctionCode`].
#[derive(Debug, Default)]
pub struct FunctionCodeBuilder {
    /// Ordered incoming argument aliases, moved into the frozen body.
    pub mapped_argument_bindings: Vec<MappedArgumentBinding>,
    instructions: Vec<Instruction>,
    overflow_operand_words: Vec<u32>,
}

fn checked_word(op: Op, operand: Operand, spec: opcode_schema::OperandSpec) -> u32 {
    assert_eq!(
        opcode_schema::OperandKind::of(&operand),
        spec.kind,
        "invalid {op:?} operand"
    );
    opcode_schema::encode_operand_word(operand)
}

impl FunctionCodeBuilder {
    /// Construct an empty builder.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            instructions: Vec::new(),
            overflow_operand_words: Vec::new(),
            mapped_argument_bindings: Vec::new(),
        }
    }

    /// Logical PC assigned to the next instruction.
    #[must_use]
    pub fn next_pc(&self) -> u32 {
        u32::try_from(self.instructions.len()).expect("function exceeds u32 logical PCs")
    }

    /// Number of emitted instructions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.instructions.len()
    }

    /// Whether no instructions have been emitted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.instructions.is_empty()
    }

    /// Emit one verified-shape candidate and return its logical PC.
    pub fn push(&mut self, op: Op, operands: &[Operand]) -> u32 {
        let pc = self.next_pc();
        let instruction = self.instruction(op, operands);
        self.instructions.push(instruction);
        pc
    }

    /// Emit a counted register list. Pass only the other fixed operands,
    /// in schema order. The schema supplies the count position, including
    /// when another constant follows the count in an object literal.
    ///
    /// # Panics
    /// Panics on a non-register-list opcode, a malformed prefix or a total
    /// operand count that cannot fit in the instruction header.
    pub fn push_variadic(&mut self, op: Op, fixed: &[Operand], registers: &[u16]) -> u32 {
        use crate::opcode_schema::{OperandKind, OperandShape, opcode_schema};
        let OperandShape::Variadic {
            prefix,
            count_operand_index,
            tail,
        } = opcode_schema(op).operand_shape
        else {
            panic!("{op:?} has no variadic operands");
        };
        assert_eq!(tail.kind, OperandKind::Register);
        assert_eq!(fixed.len() + 1, prefix.len(), "invalid {op:?} prefix");
        let (before, after) = fixed.split_at(count_operand_index);
        let count = Operand::ConstIndex(registers.len() as u32);
        let header = before
            .iter()
            .chain([&count])
            .chain(after)
            .zip(prefix)
            .map(|(&operand, &spec)| checked_word(op, operand, spec));
        let words = header.chain(registers.iter().copied().map(u32::from));
        let pc = self.next_pc();
        let instruction = self.pack(op, prefix.len() + registers.len(), words);
        self.instructions.push(instruction);
        pc
    }

    /// Packing appends the new spill. Slide it into the old range and adjust
    /// only subsequent offsets. Inline edits never touch the overflow table.
    fn place_spill(&mut self, inst: &mut Instruction, start: usize, old_len: usize, next: usize) {
        let words = &mut self.overflow_operand_words;
        let new_len = inst.spill().map_or(0, |(_, len)| len);
        if let Some(slot) = inst.layout().offset_index() {
            inst.words[slot] = u32::try_from(start).expect("wordcode overflow offset");
        }
        // Overwrite the common suffix in place. Only the size difference
        // moves the following instructions' words.
        let common = new_len.min(old_len);
        if common != 0 {
            let from = words.len() - common;
            words.copy_within(from.., start + old_len - common);
            words.truncate(from);
        }
        if new_len > old_len {
            words[start..].rotate_right(new_len - old_len);
        } else if new_len < old_len {
            words.drain(start..start + (old_len - new_len));
        }
        if old_len != new_len {
            for later in &mut self.instructions[next..] {
                if let Some(slot) = later.layout().offset_index() {
                    later.words[slot] = (later.words[slot] - old_len as u32)
                        .checked_add(new_len as u32)
                        .expect("function operand overflow table exceeds u32");
                }
            }
        }
    }

    fn instruction(&mut self, op: Op, operands: &[Operand]) -> Instruction {
        let specs = opcode_schema::opcode_schema(op)
            .operand_shape
            .checked_specs(operands.len(), |index| match operands[index] {
                Operand::ConstIndex(count) => count,
                _ => panic!("invalid {op:?} count operand"),
            })
            .unwrap_or_else(|error| panic!("invalid {op:?} wordcode operands: {error}"));
        let words = operands
            .iter()
            .zip(specs)
            .map(|(&operand, spec)| checked_word(op, operand, spec));
        self.pack(op, operands.len(), words)
    }

    /// Both inputs provide the exact logical word stream. Only this method
    /// chooses inline fields and the part that belongs in overflow storage.
    fn pack(&mut self, op: Op, count: usize, mut words: impl Iterator<Item = u32>) -> Instruction {
        let count = u8::try_from(count).expect("instruction operand count exceeds u8");
        let mut inst = Instruction::from_raw_parts(op, count, [0; INLINE_OPERAND_WORDS]);
        let layout = inst.layout();
        if matches!(layout, Layout::Triple | Layout::PairAndTail) {
            let first = words.next().expect("first register");
            let second = words.next().expect("second register");
            inst.words[0] = first | (second << 16);
        }
        if let Some(i) = layout.offset_index() {
            inst.words[i] = u32::try_from(self.overflow_operand_words.len())
                .expect("function operand overflow table exceeds u32");
            self.overflow_operand_words.extend(words);
        } else if layout == Layout::Triple {
            inst.words[1] = words.next().expect("third operand");
        } else {
            for (slot, word) in inst.words.iter_mut().zip(words) {
                *slot = word;
            }
        }
        inst
    }

    /// Opcode at one logical PC.
    #[must_use]
    pub fn op(&self, pc: u32) -> Option<Op> {
        self.instructions
            .get(pc as usize)
            .map(|instruction| instruction.op)
    }

    /// Operand count at one logical PC.
    #[must_use]
    pub fn operand_count(&self, pc: u32) -> Option<usize> {
        self.instructions
            .get(pc as usize)
            .map(|instruction| instruction.operand_count())
    }

    /// Decode one operand from the mutable body.
    #[must_use]
    pub fn operand(&self, pc: u32, index: usize) -> Option<Operand> {
        let instruction = self.instructions.get(pc as usize)?;
        let word = instruction.operand_word(&self.overflow_operand_words, index)?;
        let kind = opcode_schema::operand_kind_at(instruction.op, index)?;
        opcode_schema::decode_operand_word(kind, word)
    }

    /// Replace one operand while preserving its schema-declared kind.
    pub fn set_operand(&mut self, pc: u32, index: usize, operand: Operand) -> bool {
        let Some(instruction) = self.instructions.get_mut(pc as usize) else {
            return false;
        };
        if index >= instruction.operand_count() {
            return false;
        }
        let Some(expected) = opcode_schema::operand_kind_at(instruction.op, index) else {
            return false;
        };
        if opcode_schema::OperandKind::of(&operand) != expected {
            return false;
        }
        let word = opcode_schema::encode_operand_word(operand);
        if index < 2 && matches!(instruction.layout(), Layout::Triple | Layout::PairAndTail) {
            let shift = index * 16;
            instruction.words[0] = (instruction.words[0] & !(0xffff << shift)) | (word << shift);
        } else if let Some(slot) =
            instruction.full_word_mut(&mut self.overflow_operand_words, index)
        {
            *slot = word;
        } else {
            return false;
        }
        true
    }

    /// Replace one instruction without decoding the rest of the body.
    pub fn replace(&mut self, pc: u32, op: Op, operands: &[Operand]) -> bool {
        let index = pc as usize;
        let Some(old) = self.instructions.get(index).copied() else {
            return false;
        };
        let end = self.overflow_operand_words.len();
        let mut new = self.instruction(op, operands);
        if !old.operands_are_inline() || !new.operands_are_inline() {
            let (start, len) = match old.spill() {
                Some((offset, len)) => (offset as usize, len),
                None => {
                    let start = self.instructions[index + 1..]
                        .iter()
                        .find_map(Instruction::spill)
                        .map_or(end, |(offset, _)| offset as usize);
                    (start, 0)
                }
            };
            self.place_spill(&mut new, start, len, index + 1);
        }
        self.instructions[index] = new;
        true
    }

    /// Compact in logical order. The compiler owns the old-to-new PC map.
    /// Each retained relative edge is relocated using its original source
    /// and displacement. Other operands remain in their encoded form.
    pub fn retain(
        &mut self,
        mut keep: impl FnMut(u32) -> bool,
        mut relocate: impl FnMut(u32, i32) -> i32,
    ) {
        use crate::opcode_schema::{SuccessorSpec, opcode_schema};
        let mut pc = 0;
        let mut used = 0;
        let overflow = &mut self.overflow_operand_words;
        self.instructions.retain_mut(|inst| {
            let old = pc;
            pc += 1;
            if !keep(old) {
                return false;
            }
            for edge in opcode_schema(inst.op).successor_shape.exact() {
                if let SuccessorSpec::RelativeTarget { operand_index, .. } = edge {
                    let delta = inst
                        .full_word_mut(overflow, *operand_index)
                        .expect("branch displacement");
                    *delta = relocate(old, *delta as i32) as u32;
                }
            }
            if let Some(slot) = inst.layout().offset_index() {
                let start = inst.words[slot] as usize;
                let len = inst.operand_count() - 2 * slot;
                if start != used {
                    overflow.copy_within(start..start + len, used);
                    inst.words[slot] = used as u32;
                }
                used += len;
            }
            true
        });
        overflow.truncate(used);
    }

    /// Iterate over compact instruction records in logical-PC order.
    pub fn iter(&self) -> std::slice::Iter<'_, Instruction> {
        self.instructions.iter()
    }

    /// Freeze the sole execution product.
    #[must_use]
    pub fn finish(self) -> FunctionCode {
        FunctionCode::from_raw_parts(
            self.instructions,
            self.overflow_operand_words,
            self.mapped_argument_bindings,
        )
    }

    /// [`Self::finish`] into an exactly sized copy, leaving this builder
    /// empty with reusable instruction and overflow capacity. The alias
    /// buffer moves into the body so the next function starts unmapped.
    /// An optional single-operand prologue is written directly to its
    /// final location. It uses no overflow storage, so every existing
    /// overflow offset and relative branch displacement stays valid.
    pub fn take_code(&mut self, prologue: Option<(Op, Operand)>) -> FunctionCode {
        let instructions = if let Some((op, operand)) = prologue {
            let mut body = Vec::with_capacity(self.instructions.len() + 1);
            body.push(self.instruction(op, &[operand]));
            body.extend_from_slice(&self.instructions);
            body.into_boxed_slice()
        } else {
            self.instructions.as_slice().into()
        };
        let code = FunctionCode::from_frozen_parts(
            instructions,
            self.overflow_operand_words.as_slice().into(),
            std::mem::take(&mut self.mapped_argument_bindings).into_boxed_slice(),
        );
        self.instructions.clear();
        self.overflow_operand_words.clear();
        code
    }
}

/// Borrowed schema-decoded operands over authoritative wordcode.
#[derive(Clone, Copy)]
pub struct OperandView<'a> {
    code: &'a FunctionCode,
    instruction: &'a Instruction,
}

impl<'a> OperandView<'a> {
    /// Operand count.
    #[must_use]
    pub const fn len(self) -> usize {
        self.instruction.operand_count()
    }

    /// Whether there are no operands.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// Decode one operand.
    #[must_use]
    pub fn get(self, index: usize) -> Option<Operand> {
        self.code.operand(self.instruction, index)
    }

    /// Iterate without materialising a collection.
    pub fn iter(self) -> impl ExactSizeIterator<Item = Operand> + 'a {
        (0..self.len()).map(move |index| {
            self.get(index)
                .expect("frozen wordcode operand must match opcode schema")
        })
    }
}

impl std::fmt::Debug for OperandView<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_and_overflow_words_share_one_body() {
        let mut builder = FunctionCodeBuilder::new();
        builder.push(
            Op::Add,
            &[
                Operand::Register(0),
                Operand::Register(1),
                Operand::Register(2),
            ],
        );
        builder.push(
            Op::MakeClass,
            &[
                Operand::Register(3),
                Operand::Register(4),
                Operand::Register(5),
                Operand::Register(6),
                Operand::Register(7),
            ],
        );
        let code = builder.finish();
        assert!(code[0].operands_are_inline());
        assert!(!code[1].operands_are_inline());
        assert_eq!(
            code.operands(&code[1]).iter().collect::<Vec<_>>(),
            vec![
                Operand::Register(3),
                Operand::Register(4),
                Operand::Register(5),
                Operand::Register(6),
                Operand::Register(7),
            ]
        );
    }

    #[test]
    fn freezing_with_a_prologue_preserves_call_operands_and_empties_the_builder() {
        use Operand::{ConstIndex, Register};
        let mut builder = FunctionCodeBuilder::new();
        builder.push(
            Op::Call,
            &[Register(0), Register(1), ConstIndex(1), Register(2)],
        );
        builder.push(Op::ReturnUndefined, &[]);
        let code = builder.take_code(Some((Op::LoadClosureContext, Register(3))));
        crate::encoding::verify_wordcode_function(&code).unwrap();
        assert_eq!(code.operand(&code[0], 0), Some(Register(3)));
        assert_eq!(code.operand_tail(&code[1]), Some(&[1, 2][..]));
        assert!(builder.is_empty());
        assert!(builder.overflow_operand_words.is_empty());
    }

    #[test]
    fn register_packing_preserves_full_width_values_and_mixed_linker_patches() {
        use Operand::{ConstIndex, Imm32, Register};
        let mut builder = FunctionCodeBuilder::new();
        builder.push(
            Op::StoreProperty,
            &[Register(0), ConstIndex(u32::MAX), Register(2), Register(3)],
        );
        builder.push(
            Op::LoadProperty,
            &[Register(0), Register(1), ConstIndex(u32::MAX)],
        );
        builder.push(
            Op::AddImm,
            &[Register(3), Register(u16::MAX), Imm32(i32::MIN)],
        );
        builder.push(Op::MakeClosure, &[Register(4), ConstIndex(7), Register(5)]);
        builder.push(
            Op::Call,
            &[Register(0), Register(1), ConstIndex(1), Register(2)],
        );
        builder.push(Op::ReturnUndefined, &[]);
        assert!(builder.set_operand(1, 0, Register(u16::MAX)));
        assert!(builder.set_operand(1, 1, Register(0x8000)));
        assert!(builder.set_operand(2, 2, Imm32(-1)));
        assert!(builder.set_operand(3, 1, ConstIndex(0x8000_0001)));
        assert!(builder.set_operand(4, 1, Register(u16::MAX)));
        assert!(builder.set_operand(4, 3, Register(0x8000)));
        let code = builder.finish();
        crate::encoding::verify_wordcode_function(&code).unwrap();
        assert_eq!(code[1].triple(), (u16::MAX, 0x8000, u32::MAX));
        assert_eq!(code.operand(&code[2], 2), Some(Imm32(-1)));
        assert_eq!(code.operand(&code[3], 1), Some(ConstIndex(0x8000_0001)));
        assert_eq!(code[4].register_pair(), (0, u16::MAX));
        assert_eq!(code.operand_tail(&code[4]), Some(&[1, 0x8000][..]));
        assert_eq!(
            code.raw_parts().1,
            &[0, u32::MAX, 2, 3, 4, 0x8000_0001, 5, 1, 0x8000]
        );
        let bytes = serde_json::to_vec(&code).unwrap();
        assert_eq!(
            serde_json::from_slice::<FunctionCode>(&bytes).unwrap(),
            code
        );
    }

    #[test]
    fn relocation_preserves_aliases_sites_and_call_arguments() {
        use Operand::{ConstIndex as K, Register as R};
        let mut builder = FunctionCodeBuilder::new();
        builder.push(Op::GetTemplateObject, &[R(0), K(1)]);
        builder.push(Op::LoadProperty, &[R(1), R(0), K(2)]);
        builder.push(Op::LoadImportBinding, &[R(2), K(0), K(1)]);
        builder.push(Op::CallMethodValue, &[R(3), R(1), K(0), K(2), R(1), R(2)]);
        let original = builder.finish();
        let mut linked = original.clone();
        linked.relocate_pools(&(10..13), &(20..22)).unwrap();
        assert_eq!(original[0].direct_word(1), 1);
        assert_eq!(linked[0].direct_word(1), 21);
        assert_eq!(linked[1].triple(), (1, 0, 12));
        assert_eq!(linked.wide_operands(&linked[2]), Some(&[2, 10, 11]));
        assert_eq!(linked.operand_tail(&linked[3]), Some(&[10, 2, 1, 2][..]));
        assert_eq!(linked.facts(), original.facts());
        let owner = linked.storage_identity();
        linked.relocate_pools(&(5..18), &(0..22)).unwrap();
        assert_eq!(linked.storage_identity(), owner);
        assert_eq!(linked[1].triple(), (1, 0, 17));
    }

    #[test]
    fn maximal_call_keeps_the_register_prefix_out_of_the_spill() {
        use Operand::{ConstIndex, Register};
        let mut builder = FunctionCodeBuilder::new();
        let mut operands = vec![Register(7), Register(8), ConstIndex(252)];
        let registers: Vec<_> = (0..252).collect();
        operands.extend(registers.iter().copied().map(Register));
        builder.push_variadic(Op::Call, &operands[..2], &registers);
        builder.push(Op::ReturnUndefined, &[]);
        let code = builder.finish();
        crate::encoding::verify_wordcode_function(&code).unwrap();
        assert_eq!(code.overflow_bytes(), 253 * std::mem::size_of::<u32>());
        assert_eq!(code.operands(&code[0]).iter().collect::<Vec<_>>(), operands);
        assert!(code.operand_word(&code[0], 255).is_none());
    }

    #[test]
    fn editing_spills_preserves_the_packed_tail_and_branch_target() {
        use Operand::{ConstIndex as K, Imm32 as I, Register as R};
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::Jump, &[I(2)]);
        code.push_variadic(Op::Call, &[R(0), R(1)], &[2, 3]);
        code.push(Op::LoadUndefined, &[R(0)]);
        code.push_variadic(Op::NewObjectLiteral, &[R(3), K(7)], &[1, 2]);
        code.push(Op::Return, &[R(3)]);
        assert!(code.replace(2, Op::NewArray, &[R(0), K(1), R(2)]));
        assert!(code.replace(2, Op::Call, &[R(0), R(1), K(3), R(2), R(3), R(4)]));
        assert!(code.replace(2, Op::NewArray, &[R(0), K(1), R(1)]));
        code.retain(
            |pc| pc != 1,
            |pc, delta| {
                assert_eq!((pc, delta), (0, 2));
                delta - 1
            },
        );
        let mut expected = FunctionCodeBuilder::new();
        expected.push(Op::Jump, &[I(1)]);
        expected.push(Op::NewArray, &[R(0), K(1), R(1)]);
        expected.push(Op::NewObjectLiteral, &[R(3), K(2), K(7), R(1), R(2)]);
        expected.push(Op::Return, &[R(3)]);
        assert_eq!(code.finish(), expected.finish());
    }

    #[test]
    fn patch_preserves_authoritative_kind() {
        let mut builder = FunctionCodeBuilder::new();
        builder.push(Op::Jump, &[Operand::Imm32(0)]);
        assert!(builder.set_operand(0, 0, Operand::Imm32(-7)));
        assert!(!builder.set_operand(0, 0, Operand::Register(1)));
        assert_eq!(builder.operand(0, 0), Some(Operand::Imm32(-7)));
    }

    #[test]
    fn serde_rejects_noncanonical_function_code() {
        let mut builder = FunctionCodeBuilder::new();
        builder.push(Op::LoadUndefined, &[Operand::Register(0)]);
        builder.push(Op::ReturnUndefined, &[]);
        let code = builder.finish();

        let encoded = serde_json::to_value(&code).expect("serialize canonical wordcode");
        let round_trip: FunctionCode =
            serde_json::from_value(encoded.clone()).expect("deserialize canonical wordcode");
        assert_eq!(round_trip, code);

        let mut invalid = encoded;
        invalid["instructions"][0]["operand_count"] = serde_json::json!(0);
        assert!(serde_json::from_value::<FunctionCode>(invalid).is_err());
    }
}
