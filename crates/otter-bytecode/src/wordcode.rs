//! Authoritative compiler/wire wordcode storage and mutable construction.
//!
//! Compiler and linker code build one [`FunctionCode`] through
//! [`FunctionCodeBuilder`]. The VM verifies and admits that frozen product
//! into its shared execution body; decoded operand DTOs are reserved
//! for cold serialization tooling.
//!
//! # Contents
//! - [`Instruction`] — compact opcode plus inline words or one overflow range.
//! - [`FunctionCode`] — frozen instruction array and shared overflow table.
//! - [`FunctionCodeBuilder`] — emission, patching, and linker transformation.
//! - [`OperandView`] — borrowed schema-typed operand decoding.
//!
//! # Invariants
//! - Operand kinds come only from the opcode schema.
//! - Up to three words are instruction-local; longer forms use one function-wide
//!   dense overflow table. Only the first word stores its offset in that case.
//! - Frozen bodies use one canonical storage form: inline padding is zero and
//!   overflow ranges are dense, ordered, and wholly in bounds.
//! - Instruction position is the only logical PC; records carry no PC field.
//! - A frozen [`FunctionCode`] is the canonical compiler, wire, debug and VM
//!   execution representation, shared without an instruction copy.
//! - Cloning a frozen body shares its arrays and its physical resource lease.
//!   Mutable builders always own separate arrays; admission never changes words.
//!
//! # See also
//! - [`crate::opcode_schema`]
//! - [`crate::encoding`]

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::sync::Arc;

#[path = "wordcode_storage.rs"]
mod storage;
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

/// Operand words stored directly in the common instruction record.
pub const INLINE_OPERAND_WORDS: usize = 3;

/// One compact logical instruction in authoritative compiler wordcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instruction {
    /// Opcode identity; operand formats come from its schema row.
    pub op: Op,
    operand_count: u8,
    #[serde(skip)]
    work_units: u8,
    words: [u32; INLINE_OPERAND_WORDS],
}

const _: [(); 16] = [(); std::mem::size_of::<Instruction>()];
const _: [(); 4] = [(); std::mem::align_of::<Instruction>()];

impl Instruction {
    /// Rebuild an instruction from the words a flat encoding stores.
    pub(crate) const fn from_raw_parts(
        op: Op,
        operand_count: u8,
        words: [u32; INLINE_OPERAND_WORDS],
    ) -> Self {
        Self {
            op,
            operand_count,
            work_units: work_units(op),
            words,
        }
    }

    /// The operand count selects the layout in memory and on the wire.
    pub(crate) const fn stored_words(count: u8) -> usize {
        if count as usize <= INLINE_OPERAND_WORDS {
            count as usize
        } else {
            1
        }
    }

    pub(crate) const fn operand_storage(&self) -> (u8, &[u32; INLINE_OPERAND_WORDS]) {
        (self.operand_count, &self.words)
    }

    /// Number of schema-typed operand words.
    #[must_use]
    pub const fn operand_count(self) -> usize {
        self.operand_count as usize
    }

    /// Whether all words are held directly in this record.
    #[must_use]
    pub const fn operands_are_inline(self) -> bool {
        self.operand_count() <= INLINE_OPERAND_WORDS
    }

    /// Static metering weight, prepared once with the opcode.
    #[inline]
    #[must_use]
    pub const fn work_units(self) -> u8 {
        self.work_units
    }

    /// Direct access for verified opcodes with at most three operands.
    #[inline]
    #[must_use]
    pub const fn inline_word(&self, index: usize) -> u32 {
        debug_assert!(index < self.operand_count as usize);
        debug_assert!(self.operand_count as usize <= INLINE_OPERAND_WORDS);
        self.words[index]
    }

    fn operand_word(self, overflow: &[u32], index: usize) -> Option<u32> {
        if index >= self.operand_count() {
            return None;
        }
        if self.operands_are_inline() {
            return self.words.get(index).copied();
        }
        let offset = usize::try_from(self.words[0]).ok()?;
        overflow.get(offset.checked_add(index)?).copied()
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
    }
}
impl Eq for FunctionCode {}

impl Serialize for FunctionCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("FunctionCode", 2)?;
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
            instructions: Box<[Instruction]>,
            overflow_operand_words: Box<[u32]>,
        }

        let mut serialized = SerializedFunctionCode::deserialize(deserializer)?;
        for instruction in &mut serialized.instructions {
            instruction.work_units = work_units(instruction.op);
        }
        let code =
            Self::from_frozen_parts(serialized.instructions, serialized.overflow_operand_words);
        crate::encoding::verify_wordcode_function(&code).map_err(serde::de::Error::custom)?;
        Ok(code)
    }
}

impl FunctionCode {
    /// Rebuild a body from the two arrays a flat encoding stores.
    pub(crate) fn from_raw_parts(
        instructions: Vec<Instruction>,
        overflow_operand_words: Vec<u32>,
    ) -> Self {
        Self::from_frozen_parts(
            instructions.into_boxed_slice(),
            overflow_operand_words.into_boxed_slice(),
        )
    }

    fn from_frozen_parts(
        instructions: Box<[Instruction]>,
        overflow_operand_words: Box<[u32]>,
    ) -> Self {
        Self {
            storage: Arc::new(Storage::new(instructions, overflow_operand_words)),
        }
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

    /// Verified operand words, with no decoded operand materialization.
    #[must_use]
    pub fn operand_words<'a>(&'a self, instruction: &'a Instruction) -> &'a [u32] {
        let count = instruction.operand_count();
        if instruction.operands_are_inline() {
            &instruction.words[..count]
        } else {
            let start = instruction.words[0] as usize;
            &self.storage.overflow_operand_words[start..start + count]
        }
    }

    /// The two arrays a flat encoding stores.
    pub(crate) fn raw_parts(&self) -> (&[Instruction], &[u32]) {
        (
            &self.storage.instructions,
            &self.storage.overflow_operand_words,
        )
    }

    /// Heap bytes this body retains for its owner's lifetime: the fixed
    /// instruction records, overflow words and shared-owner header. Saturating, so a
    /// saturated total still exceeds any real budget and fails admission
    /// closed.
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
    instructions: Vec<Instruction>,
    overflow_operand_words: Vec<u32>,
}

impl FunctionCodeBuilder {
    /// Construct an empty builder.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            instructions: Vec::new(),
            overflow_operand_words: Vec::new(),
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

    /// Emit one verified-shape candidate at logical PC 0, ahead of every
    /// instruction emitted so far: each of those moves one PC later, and a
    /// relative jump between two of them keeps its offset.
    pub fn insert_first(&mut self, op: Op, operands: &[Operand]) {
        let mut instruction = self.instruction(op, operands);
        if !instruction.operands_are_inline() {
            // The builder appended this range last. Keep physical overflow
            // ranges in PC order, including when earlier records already spill.
            self.overflow_operand_words.rotate_right(operands.len());
            instruction.words[0] = 0;
            for previous in &mut self.instructions {
                if !previous.operands_are_inline() {
                    previous.words[0] = previous.words[0]
                        .checked_add(operands.len() as u32)
                        .expect("function operand overflow table exceeds u32");
                }
            }
        }
        self.instructions.insert(0, instruction);
    }

    fn instruction(&mut self, op: Op, operands: &[Operand]) -> Instruction {
        if let Err(error) = opcode_schema::verify_operand_shape(op, operands) {
            panic!("invalid {op:?} wordcode operands: {error}");
        }
        let operand_count =
            u8::try_from(operands.len()).expect("instruction operand count exceeds u8");
        let mut words = [0; INLINE_OPERAND_WORDS];
        if operands.len() <= INLINE_OPERAND_WORDS {
            for (slot, operand) in words.iter_mut().zip(operands) {
                *slot = opcode_schema::encode_operand_word(*operand);
            }
        } else {
            let offset = u32::try_from(self.overflow_operand_words.len())
                .expect("function operand overflow table exceeds u32");
            self.overflow_operand_words.extend(
                operands
                    .iter()
                    .copied()
                    .map(opcode_schema::encode_operand_word),
            );
            words[0] = offset;
        }
        Instruction::from_raw_parts(op, operand_count, words)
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
        let actual = match operand {
            Operand::Register(_) => opcode_schema::OperandKind::Register,
            Operand::ConstIndex(_) => opcode_schema::OperandKind::ConstIndex,
            Operand::Imm32(_) => opcode_schema::OperandKind::Imm32,
        };
        if actual != expected {
            return false;
        }
        let word = opcode_schema::encode_operand_word(operand);
        if instruction.operands_are_inline() {
            instruction.words[index] = word;
        } else {
            self.overflow_operand_words[instruction.words[0] as usize + index] = word;
        }
        true
    }

    /// Replace an instruction in place, rebuilding the body when its storage
    /// class changes. This is a cold compiler/linker patching operation.
    pub fn replace(&mut self, pc: u32, op: Op, operands: &[Operand]) -> bool {
        let index = pc as usize;
        if index >= self.instructions.len() {
            return false;
        }
        let mut rebuilt = FunctionCodeBuilder::new();
        for current in 0..self.instructions.len() {
            if current == index {
                rebuilt.push(op, operands);
            } else {
                let instruction = self.instructions[current];
                let decoded = (0..instruction.operand_count())
                    .map(|operand_index| {
                        let word = instruction
                            .operand_word(&self.overflow_operand_words, operand_index)
                            .expect("builder instruction operand word");
                        let kind = opcode_schema::operand_kind_at(instruction.op, operand_index)
                            .expect("builder instruction schema kind");
                        opcode_schema::decode_operand_word(kind, word)
                            .expect("builder instruction operand decode")
                    })
                    .collect::<Vec<_>>();
                rebuilt.push(instruction.op, &decoded);
            }
        }
        *self = rebuilt;
        true
    }

    /// Iterate over compact instruction records in logical-PC order.
    pub fn iter(&self) -> std::slice::Iter<'_, Instruction> {
        self.instructions.iter()
    }

    /// Freeze the sole execution product.
    #[must_use]
    pub fn finish(self) -> FunctionCode {
        FunctionCode::from_raw_parts(self.instructions, self.overflow_operand_words)
    }

    /// [`Self::finish`] into an exactly sized copy, leaving this builder
    /// empty with its capacity, for the next function to emit into.
    pub fn take_code(&mut self) -> FunctionCode {
        let code = FunctionCode::from_frozen_parts(
            self.instructions.as_slice().into(),
            self.overflow_operand_words.as_slice().into(),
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
    fn prepended_four_word_call_keeps_overflow_in_pc_order() {
        use Operand::{ConstIndex, Register};
        let mut builder = FunctionCodeBuilder::new();
        let call = [Register(0), Register(1), ConstIndex(1), Register(2)];
        builder.push(Op::Call, &call);
        builder.push(Op::ReturnUndefined, &[]);
        builder.insert_first(Op::Call, &call);
        assert!(builder.set_operand(0, 3, Register(u16::MAX)));
        let code = builder.finish();
        crate::encoding::verify_wordcode_function(&code).unwrap();
        assert_eq!(code.operand(&code[0], 3), Some(Register(u16::MAX)));
        assert_eq!(code.operand(&code[1], 3), Some(Register(2)));
        assert_eq!(code.operand_words(&code[1]), &[0, 1, 1, 2]);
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
