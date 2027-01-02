//! Authoritative compiler/wire wordcode storage and mutable construction.
//!
//! The compiler builds one [`FunctionCode`] through
//! [`FunctionCodeBuilder`]. The VM verifies and admits that frozen product
//! into its shared execution body. Binary modules use the same packed words.
//!
//! # Contents
//! - [`Instruction`] packs layout, work and register lists beside
//!   a page-local site ordinal.
//! - [`FunctionCode`] — frozen instructions, operand storage, handlers and derived body facts.
//! - [`FunctionCodeBuilder`] — one word packer for typed register lists and decoded operands.
//!   Edits retain packed instructions and move only displaced overflow words.
//! - [`OperandView`] — logical operand and register access for both mutable and frozen bodies.
//!
//! # Invariants
//! - Operand kinds and counts come from the opcode schema. Packing checks
//!   each typed operand as it emits the word.
//! - Fixed operations with up to two operands occupy independent words. Longer instructions with
//!   a register pair pack it into word zero. Word one carries the third operand
//!   or the offset of the remaining tail. Other long forms spill as a whole.
//! - Counted calls and literals carry their register count in the header.
//!   The emitter stores a nonempty consecutive list as its first register.
//!   Decoders verify the selected form before the body can execute.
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
pub use calls::{CallAction, CallOperands, MethodOperands};
#[path = "wordcode_lists.rs"]
mod lists;
pub(crate) use lists::ListShape;
pub use lists::{RegisterList, RegisterListBuilder, RegisterSpan};
#[path = "wordcode_coordinates.rs"]
mod coordinates;
#[path = "wordcode_sites.rs"]
mod sites;
#[path = "wordcode_storage.rs"]
mod storage;
pub use sites::{BodyFacts, PropertySite, SiteCounts, SiteKind};
use storage::Storage;

use crate::{ExceptionHandler, Op, Operand, opcode_schema};

#[path = "wordcode_instruction.rs"]
mod instruction;
pub use instruction::{INLINE_OPERAND_WORDS, Instruction, work_units};

/// Frozen compiler and execution wordcode with one physical shared owner.
#[derive(Debug, Clone, Default)]
pub struct FunctionCode {
    storage: Arc<Storage>,
}

impl PartialEq for FunctionCode {
    fn eq(&self, other: &Self) -> bool {
        self.raw_parts() == other.raw_parts()
            && self.storage.handlers == other.storage.handlers
            && self.mapped_argument_bindings() == other.mapped_argument_bindings()
    }
}
impl Eq for FunctionCode {}

impl Serialize for FunctionCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("FunctionCode", 4)?;
        state.serialize_field("handlers", &self.storage.handlers)?;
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
            handlers: Box<[ExceptionHandler]>,
            mapped_argument_bindings: Box<[MappedArgumentBinding]>,
            instructions: Box<[Instruction]>,
            overflow_operand_words: Box<[u32]>,
        }

        let serialized = SerializedFunctionCode::deserialize(deserializer)?;
        let code = Self::from_frozen_parts(
            serialized.instructions,
            serialized.overflow_operand_words,
            serialized.handlers,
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
        handlers: Vec<ExceptionHandler>,
        mapped_argument_bindings: Vec<MappedArgumentBinding>,
    ) -> Self {
        Self::from_frozen_parts(
            instructions.into_boxed_slice(),
            overflow_operand_words.into_boxed_slice(),
            handlers.into_boxed_slice(),
            mapped_argument_bindings.into_boxed_slice(),
        )
    }

    fn from_frozen_parts(
        instructions: Box<[Instruction]>,
        overflow_operand_words: Box<[u32]>,
        handlers: Box<[ExceptionHandler]>,
        mapped_argument_bindings: Box<[MappedArgumentBinding]>,
    ) -> Self {
        Self {
            storage: Arc::new(Storage::new(
                instructions,
                overflow_operand_words,
                handlers,
                mapped_argument_bindings,
            )),
        }
    }

    /// Protected ranges in lookup order, innermost first.
    pub fn handlers(&self) -> std::slice::Iter<'_, ExceptionHandler> {
        self.storage.handlers.iter()
    }

    /// Whether this body contains local exception destinations.
    #[must_use]
    pub fn has_handlers(&self) -> bool {
        !self.storage.handlers.is_empty()
    }

    /// Destination of a throw at the given logical instruction.
    #[must_use]
    pub fn handler_at(&self, pc: u32) -> Option<ExceptionHandler> {
        self.handlers().find(|h| h.covers(pc)).copied()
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
        if instruction.packed_prefix() || instruction.operands_are_inline() {
            return None;
        }
        instruction
            .full_words(&self.storage.overflow_operand_words)?
            .try_into()
            .ok()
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
    pub fn operands<'a>(&'a self, instruction: &'a Instruction) -> OperandView<'a> {
        OperandView {
            overflow: &self.storage.overflow_operand_words,
            instruction,
        }
    }

    /// Decode one operand.
    #[must_use]
    pub fn operand(&self, instruction: &Instruction, index: usize) -> Option<Operand> {
        self.operands(instruction).get(index)
    }

    /// Re-open this body for linker/compiler transformations.
    #[must_use]
    pub fn to_builder(&self) -> FunctionCodeBuilder {
        FunctionCodeBuilder {
            instructions: self.storage.instructions.to_vec(),
            overflow_operand_words: self.storage.overflow_operand_words.to_vec(),
            handlers: self.storage.handlers.to_vec(),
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
    /// Protected ranges in priority order, moved with their instructions.
    pub handlers: Vec<ExceptionHandler>,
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
            handlers: Vec::new(),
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

    /// Packing appends the new spill. Slide it into the old range and adjust
    /// only subsequent offsets. Inline edits never touch the overflow table.
    fn place_spill(&mut self, inst: &mut Instruction, start: usize, old_len: usize, next: usize) {
        let words = &mut self.overflow_operand_words;
        let new_len = inst.spill().map_or(0, |(_, len)| len);
        if let Some(offset) = inst.offset_mut() {
            *offset = u32::try_from(start).expect("wordcode overflow offset");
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
                if let Some(offset) = later.offset_mut() {
                    *offset = (*offset - old_len as u32)
                        .checked_add(new_len as u32)
                        .expect("function operand overflow table exceeds u32");
                }
            }
        }
    }

    fn instruction(&mut self, op: Op, operands: &[Operand]) -> Instruction {
        if let Some(shape) = ListShape::of(op) {
            let (prefix, tail) = operands.split_at(shape.prefix);
            assert_eq!(
                prefix[shape.count],
                Operand::ConstIndex(tail.len() as u32),
                "invalid {op:?} count"
            );
            let registers = tail
                .iter()
                .map(|operand| match *operand {
                    Operand::Register(reg) => reg,
                    _ => panic!("invalid {op:?} list register"),
                })
                .collect();
            return self.pack_list(
                op,
                shape,
                prefix
                    .iter()
                    .copied()
                    .enumerate()
                    .filter_map(|(i, x)| (i != shape.count).then_some(x)),
                &registers,
            );
        }
        let specs = opcode_schema::opcode_schema(op).operand_shape.prefix();
        assert_eq!(operands.len(), specs.len(), "invalid {op:?} fixed arity");
        let words = operands
            .iter()
            .zip(specs)
            .map(|(&operand, &spec)| checked_word(op, operand, spec));
        Instruction::fixed(op, words, &mut self.overflow_operand_words)
    }

    /// Borrow the same logical operands and register uses as a frozen body.
    #[must_use]
    pub fn operands(&self, pc: u32) -> Option<OperandView<'_>> {
        Some(OperandView {
            instruction: self.instructions.get(pc as usize)?,
            overflow: &self.overflow_operand_words,
        })
    }

    /// Decode one operand from the mutable body.
    #[must_use]
    pub fn operand(&self, pc: u32, index: usize) -> Option<Operand> {
        self.operands(pc)?.get(index)
    }

    /// Patch a fixed field without changing the physical layout. Count and
    /// list changes require replacing the instruction as a unit.
    pub fn set_operand(&mut self, pc: u32, index: usize, operand: Operand) -> bool {
        let Some(instruction) = self.instructions.get_mut(pc as usize) else {
            return false;
        };
        let shape = opcode_schema::opcode_schema(instruction.op).operand_shape;
        let Some(spec) = shape.prefix().get(index) else {
            return false;
        };
        if opcode_schema::OperandKind::of(&operand) != spec.kind
            || shape.variadic().is_some_and(|(count, _)| count == index)
        {
            return false;
        }
        let word = opcode_schema::encode_operand_word(operand);
        if index < 2 && instruction.packed_prefix() {
            instruction.set_register(index, word);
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
            if let Some((start, len)) = inst.spill() {
                let start = start as usize;
                if start != used {
                    overflow.copy_within(start..start + len, used);
                    *inst.offset_mut().expect("spilled operand offset") = used as u32;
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
            self.handlers,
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
            for h in &mut self.handlers {
                h.start += 1;
                h.end += 1;
                h.target += 1;
            }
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
            std::mem::take(&mut self.handlers).into_boxed_slice(),
            std::mem::take(&mut self.mapped_argument_bindings).into_boxed_slice(),
        );
        self.instructions.clear();
        self.overflow_operand_words.clear();
        code
    }
}

/// Fixed fields of an instruction, with its overflow slice resolved once.
/// Index by schema position. Counted tails use [RegisterList] instead.
#[derive(Clone, Copy)]
pub struct FixedOperands<'a> {
    pair: Option<(u16, u16)>,
    words: &'a [u32],
}

impl FixedOperands<'_> {
    /// A verified register, pool index or immediate at a fixed position.
    /// Only positions backed by an actual field are valid here.
    #[must_use]
    pub fn word(self, index: usize) -> u32 {
        match (self.pair, index) {
            (Some((first, _)), 0) => u32::from(first),
            (Some((_, second)), 1) => u32::from(second),
            (Some(_), _) => self.words[index - 2],
            (None, _) => self.words[index],
        }
    }
}

/// Borrowed schema-decoded operands over authoritative wordcode.
#[derive(Clone, Copy)]
pub struct OperandView<'a> {
    overflow: &'a [u32],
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
        let word = self.instruction.operand_word(self.overflow, index)?;
        let kind = opcode_schema::operand_kind_at(self.instruction.op, index)?;
        opcode_schema::decode_operand_word(kind, word)
    }

    /// Opcode associated with this operand view.
    #[must_use]
    pub const fn op(self) -> Op {
        self.instruction.op
    }

    /// Resolve the physical fields of a fixed-arity instruction.
    #[must_use]
    pub fn fixed(self) -> FixedOperands<'a> {
        debug_assert!(
            opcode_schema::opcode_schema(self.op())
                .operand_shape
                .fixed()
                .is_some()
        );
        self.fields()
    }

    fn fields(self) -> FixedOperands<'a> {
        let inst = self.instruction;
        FixedOperands {
            pair: inst.packed_prefix().then(|| inst.register_pair()),
            words: inst
                .full_words(self.overflow)
                .expect("valid operand storage"),
        }
    }

    /// Visit register operands in declaration order. The index is the first
    /// logical operand of each use. A pair or a consecutive list contributes
    /// one range, while explicit lists retain every occurrence in order.
    pub fn register_uses(
        self,
    ) -> impl Iterator<Item = (usize, opcode_schema::RegisterAccess, std::ops::Range<usize>)> + 'a
    {
        let inst = self.instruction;
        let shape = opcode_schema::opcode_schema(inst.op).operand_shape;
        let prefix = shape.prefix();
        let fields = self.fields();
        let fixed = prefix.iter().enumerate().filter_map(move |(i, spec)| {
            let access = spec.register_access;
            let width = usize::from(access.width());
            if width == 0 {
                return None;
            }
            let start = fields.word(i) as usize;
            Some((i, access, start..start + width))
        });
        let tail = shape.variadic().into_iter().flat_map(move |(_, spec)| {
            let list = inst.register_list(fields.words);
            let count = match list {
                RegisterList::Consecutive(_) => 1,
                RegisterList::Words(regs) => regs.len(),
            };
            (0..count).map(move |i| {
                let range = match list {
                    RegisterList::Consecutive(span) => span.range(),
                    RegisterList::Words(regs) => {
                        let start = regs[i] as usize;
                        start..start + 1
                    }
                };
                (prefix.len() + i, spec.register_access, range)
            })
        });
        fixed.chain(tail)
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
        assert_eq!(code.operand(&code[1], 3), Some(Register(2)));
        assert!(builder.is_empty());
        assert!(builder.overflow_operand_words.is_empty());
    }

    #[test]
    fn register_packing_preserves_full_width_values_and_mixed_linker_patches() {
        use Operand::{ConstIndex, Imm32, Register};
        let mut builder = FunctionCodeBuilder::new();
        builder.push(
            Op::StoreProperty,
            &[Register(0), Register(2), ConstIndex(u32::MAX)],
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
        assert!(!builder.set_operand(4, 3, Register(0x8000)));
        let code = builder.finish();
        crate::encoding::verify_wordcode_function(&code).unwrap();
        assert_eq!(code[1].triple(), (u16::MAX, 0x8000, u32::MAX));
        assert_eq!(code.operand(&code[2], 2), Some(Imm32(-1)));
        assert_eq!(code.operand(&code[3], 1), Some(ConstIndex(0x8000_0001)));
        assert_eq!(code[4].register_pair(), (0, u16::MAX));
        assert_eq!(code.operand(&code[4], 3), Some(Register(2)));
        assert_eq!(code[0].triple(), (0, 2, u32::MAX));
        assert_eq!(code.raw_parts().1, &[4, 0x8000_0001, 5]);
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
        builder.push(Op::LoadImportBinding, &[R(2), Operand::Imm32(1)]);
        builder.push(Op::CallMethodValue, &[R(3), R(1), K(0), K(2), R(1), R(2)]);
        let original = builder.finish();
        let mut linked = original.clone();
        linked.relocate_pools(&(10..13), &(20..22)).unwrap();
        assert_eq!(original[0].direct_word(1), 1);
        assert_eq!(linked[0].direct_word(1), 21);
        assert_eq!(linked[1].triple(), (1, 0, 12));
        assert_eq!(linked.operand(&linked[2], 1), Some(Operand::Imm32(1)));
        assert_eq!(
            linked.operands(&linked[3]).iter().collect::<Vec<_>>(),
            [R(3), R(1), K(10), K(2), R(1), R(2)]
        );
        assert_eq!(linked.facts(), original.facts());
        let owner = linked.storage_identity();
        linked.relocate_pools(&(5..18), &(0..22)).unwrap();
        assert_eq!(linked.storage_identity(), owner);
        assert_eq!(linked[1].triple(), (1, 0, 17));
    }

    #[test]
    fn maximal_consecutive_call_is_inline() {
        use Operand::{ConstIndex, Register};
        let mut builder = FunctionCodeBuilder::new();
        let mut operands = vec![Register(7), Register(8), ConstIndex(252)];
        let registers: Vec<_> = (0..252).collect();
        operands.extend(registers.iter().copied().map(Register));
        builder.push_variadic(Op::Call, &operands[..2], &registers.into_iter().collect());
        builder.push(Op::ReturnUndefined, &[]);
        let code = builder.finish();
        crate::encoding::verify_wordcode_function(&code).unwrap();
        assert_eq!(code.overflow_bytes(), 0);
        assert_eq!(code.operands(&code[0]).iter().collect::<Vec<_>>(), operands);
        assert!(code.operand_word(&code[0], 255).is_none());
    }

    #[test]
    fn editing_spills_preserves_the_packed_tail_and_branch_target() {
        use Operand::{ConstIndex as K, Imm32 as I, Register as R};
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::Jump, &[I(2)]);
        code.push_variadic(Op::Call, &[R(0), R(1)], &[2, 3].into_iter().collect());
        code.push(Op::LoadUndefined, &[R(0)]);
        code.push_variadic(
            Op::NewObjectLiteral,
            &[R(3), K(7)],
            &[1, 2].into_iter().collect(),
        );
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
    fn reject_invalid_register_lists_before_execution() {
        use Operand::Register as R;
        let mut builder = FunctionCodeBuilder::new();
        builder.push_variadic(Op::Call, &[R(0), R(1)], &[2, 3].into_iter().collect());
        builder.push(Op::ReturnUndefined, &[]);
        let mut wire = serde_json::to_value(builder.finish()).unwrap();
        let invalid = |value: &serde_json::Value| {
            assert!(serde_json::from_value::<FunctionCode>(value.clone()).is_err());
        };
        // Empty span, explicit singleton, oversized logical arity.
        for tag in [1, 2, 507] {
            wire["instructions"][0]["list"] = tag.into();
            invalid(&wire);
        }
        // A valid base with an unrepresentable last register.
        wire["instructions"][0]["list"] = 5.into();
        wire["instructions"][0]["words"][1] = u16::MAX.into();
        invalid(&wire);
        // An explicit sequence that should have been encoded as a span.
        wire["instructions"][0]["list"] = 4.into();
        wire["instructions"][0]["words"][1] = 0.into();
        wire["overflow_operand_words"] = serde_json::json!([2, 3]);
        invalid(&wire);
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
        invalid["instructions"][0]["list"] = serde_json::json!(0);
        assert!(serde_json::from_value::<FunctionCode>(invalid).is_err());
    }
}
