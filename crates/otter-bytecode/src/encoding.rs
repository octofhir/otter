//! Wordcode validation and canonical byte coordinates for diagnostics.
//!
//! # Contents
//! - [`verify_wordcode_function`] checks the storage, operand shapes and control flow.
//! - [`scan_wordcode`] serves module admission. Only explicit full layouts expand offsets.
//! - [`wordcode_instruction_bytes`] defines the coordinate widths.
//!
//! # Invariants
//! - The physical payload is bounded before reading operands. Register
//!   spans are checked as intervals. Explicit lists keep their source order.
//!   Logical count operands are implicit and never trusted from input.
//! - Freeze resolves relative edges from the next logical PC. Admission
//!   checks its first bad edge after checking that instruction's operands.
//!   A possible edge to the end requires reachability from every entry.
//! - No path from the entry or a handler target may run off the end.
//! - Handler ranges nest or are disjoint, innermost first, with targets
//!   outside their own protected range.
//! - Byte PCs are independent of compressed module storage. Each instruction
//!   accounts for two header bytes and each operand for one tag plus its
//!   payload (two bytes for a register, four for an index or immediate).
//!
//! # See also
//! - [`crate::binary`] owns module encoding and decoding.
//! - [`crate::opcode_schema`] defines operands and successors.

use crate::{
    ExceptionHandler, FunctionCode, Op,
    opcode_schema::{OperandKind, OperandShape, OperandSpec, SuccessorSpec, opcode_schema},
    wordcode::Instruction as WordInstruction,
};

/// Verify authoritative execution wordcode directly in logical-PC space.
///
/// # Errors
/// Returns [`VerifyError`] for malformed/noncanonical operand storage,
/// operand-shape or branch-target violations, or a reachable function end.
pub fn verify_wordcode_function(code: &FunctionCode) -> Result<(), VerifyError> {
    check_wordcode(code, true)
}

/// Validate physical storage and operand shapes without checking branch targets.
/// Only for trusted build products and deliberately incomplete test fixtures.
///
/// # Errors
/// Returns a storage, shape or byte range error. This does not admit a module.
pub fn verify_wordcode_storage(code: &FunctionCode) -> Result<(), VerifyError> {
    check_wordcode(code, false)
}

fn check_wordcode(code: &FunctionCode, check_flow: bool) -> Result<(), VerifyError> {
    scan_wordcode(
        code,
        check_flow,
        |error| error,
        |_, _, _, _, _, _| Ok(()),
        |_, _| Ok(()),
    )
}

/// Validate every word and its schema, check control flow when requested, and
/// admit the frozen byte-PC range. Only partial fixtures skip flow checks.
pub(crate) fn scan_wordcode<E>(
    code: &FunctionCode,
    check_flow: bool,
    map_error: impl Fn(VerifyError) -> E,
    mut operand: impl FnMut(usize, Op, usize, OperandSpec, u32, usize) -> Result<(), E>,
    mut instruction: impl FnMut(usize, &WordInstruction) -> Result<(), E>,
) -> Result<(), E> {
    let invalid_branch = code.facts().invalid_branch.filter(|_| check_flow);
    let (instructions, overflow_operand_words) = code.raw_parts();
    let mut next_overflow_offset = 0;
    for (instruction_index, instr) in instructions.iter().enumerate() {
        let words = checked_payload(
            instr,
            overflow_operand_words,
            &mut next_overflow_offset,
            instruction_index,
        )
        .map_err(&map_error)?;
        let invalid = |error| {
            map_error(VerifyError::InvalidOperandStorage {
                instruction_index,
                error,
            })
        };
        let mut visit = |index, spec: OperandSpec, word: u32, length: usize| {
            if spec.kind == OperandKind::Register
                && word > u32::from(u16::MAX) - (length - 1) as u32
            {
                return Err(invalid(OperandStorageError::InvalidOperandWord {
                    operand_index: index,
                    expected: spec.kind,
                    word,
                }));
            }
            operand(instruction_index, instr.op, index, spec, word, length)
        };
        match opcode_schema(instr.op).operand_shape {
            OperandShape::Fixed(specs) => {
                if instr.operand_count() != specs.len() {
                    return Err(map_error(VerifyError::InvalidOperandShape {
                        instruction_index,
                        expected: specs.len(),
                        actual: instr.operand_count(),
                    }));
                }
                let pair = (words.len() != specs.len()).then(|| {
                    let (a, b) = instr.register_pair();
                    [u32::from(a), u32::from(b)]
                });
                let values = pair.into_iter().flatten().chain(words.iter().copied());
                for (index, (&spec, word)) in specs.iter().zip(values).enumerate() {
                    visit(index, spec, word, 1)?;
                }
            }
            OperandShape::Variadic { prefix, tail, .. } => {
                let shape = crate::wordcode::ListShape::of(instr.op).expect("counted shape");
                let (dst, second) = instr.register_pair();
                visit(0, prefix[0], u32::from(dst), 1)?;
                if shape.literal() {
                    if second != 0 {
                        return Err(invalid(OperandStorageError::NonZeroInlinePadding {
                            word_index: 0,
                            word: u32::from(second) << 16,
                        }));
                    }
                } else {
                    visit(1, prefix[1], u32::from(second), 1)?;
                }
                let registers = if shape.extra() {
                    visit(2, prefix[2], words[0], 1)?;
                    &words[1..]
                } else {
                    words
                };
                if instr.has_register_range() {
                    visit(
                        prefix.len(),
                        tail,
                        registers[0],
                        instr.operand_count() - prefix.len(),
                    )?;
                } else {
                    let mut consecutive = !registers.is_empty();
                    for (i, &word) in registers.iter().enumerate() {
                        visit(prefix.len() + i, tail, word, 1)?;
                        consecutive &= word == registers[0] + i as u32;
                    }
                    if consecutive {
                        return Err(invalid(OperandStorageError::UnpackedRange));
                    }
                }
            }
        }
        if let Some((pc, delta)) = invalid_branch
            && pc as usize == instruction_index
        {
            return Err(map_error(VerifyError::InvalidControlFlowTarget {
                instruction_index,
                target: i64::from(pc) + 1 + i64::from(delta),
            }));
        }
        instruction(instruction_index, instr)?;
    }
    verify_wordcode_overflow_consumed(next_overflow_offset, overflow_operand_words.len())
        .map_err(&map_error)?;
    if check_flow {
        let handlers = code.handlers().as_slice();
        if !handlers.is_empty() {
            verify_exception_handlers(code, handlers).map_err(&map_error)?;
        }
        if instructions.is_empty() || code.facts().may_reach_end {
            verify_reachable_end(code, handlers).map_err(&map_error)?;
        }
    }
    code.byte_len()
        .ok_or_else(|| map_error(VerifyError::FunctionTooLarge))?;
    Ok(())
}

/// Verify a function's exception handler table against its verified code.
///
/// # Errors
/// Returns [`VerifyError`] for a range outside the code, a target outside the
/// code or inside its own range, ranges that overlap without nesting or list
/// an enclosing range first. Reachability is checked once for all roots.
fn verify_exception_handlers(
    code: &FunctionCode,
    handlers: &[ExceptionHandler],
) -> Result<(), VerifyError> {
    let len = u32::try_from(code.len()).map_err(|_| VerifyError::FunctionTooLarge)?;
    for (handler_index, handler) in handlers.iter().enumerate() {
        if handler.start >= handler.end || handler.end > len {
            return Err(VerifyError::InvalidHandlerRange {
                handler_index,
                start: handler.start,
                end: handler.end,
            });
        }
        if handler.target >= len || handler.covers(handler.target) {
            return Err(VerifyError::InvalidHandlerTarget {
                handler_index,
                target: handler.target,
            });
        }
    }
    // Sweep ranges by start, outer before inner: every range must sit inside
    // the innermost range still open at its start, and come before it in
    // the table.
    let mut order: Vec<usize> = (0..handlers.len()).collect();
    order.sort_by_key(|&index| {
        let handler = handlers[index];
        (
            handler.start,
            std::cmp::Reverse(handler.end),
            std::cmp::Reverse(index),
        )
    });
    let mut open: Vec<usize> = Vec::new();
    for handler_index in order {
        let handler = handlers[handler_index];
        while open
            .last()
            .is_some_and(|&outer| handlers[outer].end <= handler.start)
        {
            open.pop();
        }
        if let Some(&outer) = open.last()
            && (handler.end > handlers[outer].end || outer < handler_index)
        {
            return Err(VerifyError::HandlerNesting {
                handler_index: handler_index.max(outer),
                earlier_index: handler_index.min(outer),
            });
        }
        open.push(handler_index);
    }
    Ok(())
}

/// Verify canonical offsets and padding before borrowing the physical payload.
fn checked_payload<'a>(
    instruction: &'a WordInstruction,
    overflow_operand_words: &'a [u32],
    next_overflow_offset: &mut usize,
    instruction_index: usize,
) -> Result<&'a [u32], VerifyError> {
    let (raw_operand_count, words) = instruction.operand_storage();
    let used = instruction.stored_words();
    for (word_index, word) in words.iter().copied().enumerate().skip(used) {
        if word != 0 {
            return Err(VerifyError::InvalidOperandStorage {
                instruction_index,
                error: OperandStorageError::NonZeroInlinePadding { word_index, word },
            });
        }
    }
    let full = instruction
        .full_words(overflow_operand_words)
        .ok_or_else(|| {
            let (overflow_offset, _) = instruction
                .spill()
                .expect("only spilled words can be missing");
            VerifyError::InvalidOperandStorage {
                instruction_index,
                error: OperandStorageError::OverflowOutOfBounds {
                    overflow_offset,
                    operand_count: raw_operand_count,
                    available_words: overflow_operand_words.len(),
                },
            }
        })?;
    if let Some((offset, len)) = instruction.spill() {
        if offset as usize != *next_overflow_offset {
            return Err(VerifyError::InvalidOperandStorage {
                instruction_index,
                error: OperandStorageError::NonCanonicalOverflowOffset {
                    expected: *next_overflow_offset,
                    actual: offset,
                },
            });
        }
        *next_overflow_offset += len;
    }
    Ok(full)
}

fn verify_wordcode_overflow_consumed(
    consumed_words: usize,
    total_words: usize,
) -> Result<(), VerifyError> {
    if consumed_words == total_words {
        return Ok(());
    }
    Err(VerifyError::TrailingOverflowOperandWords {
        first_unused_word: consumed_words,
        total_words,
    })
}

/// Walk normal successors from `roots`; no reachable path may run off the
/// end of the code.
fn verify_reachable_end(
    code: &FunctionCode,
    handlers: &[ExceptionHandler],
) -> Result<(), VerifyError> {
    let len = code.len();
    let mut seen = vec![false; len];
    let mut worklist = Vec::new();
    for root in handlers.iter().map(|h| h.target as usize).chain([0]) {
        if root >= len {
            return Err(VerifyError::ReachableFunctionEnd { predecessor: None });
        }
        if !seen[root] {
            seen[root] = true;
            worklist.push(root);
        }
    }
    while let Some(index) = worklist.pop() {
        let instruction = &code[index];
        for successor in opcode_schema(instruction.op).successor_shape.exact() {
            let target = match successor {
                SuccessorSpec::Fallthrough => index + 1,
                SuccessorSpec::RelativeTarget { operand_index, .. } => {
                    let delta = code
                        .operand_word(instruction, *operand_index)
                        .expect("verified branch operand") as i32;
                    (index + 1)
                        .checked_add_signed(delta as isize)
                        .expect("verified branch target")
                }
                SuccessorSpec::FrameReturn => continue,
            };
            if target >= len {
                return Err(VerifyError::ReachableFunctionEnd {
                    predecessor: Some(index),
                });
            }
            if !seen[target] {
                seen[target] = true;
                worklist.push(target);
            }
        }
    }
    Ok(())
}

/// Malformed or noncanonical operand storage in authoritative wordcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperandStorageError {
    /// An explicit list duplicates a canonical range encoding.
    UnpackedRange,
    /// An overflow range does not fit wholly in the shared table.
    OverflowOutOfBounds {
        /// Raw overflow-table offset.
        overflow_offset: u32,
        /// Raw operand count.
        operand_count: u8,
        /// Number of words available in the table.
        available_words: usize,
    },
    /// An overflow range is valid in isolation but is not the next dense range.
    NonCanonicalOverflowOffset {
        /// Required next dense word offset.
        expected: usize,
        /// Raw offset stored by the instruction.
        actual: u32,
    },
    /// An inline slot that is not active in this storage form is nonzero.
    NonZeroInlinePadding {
        /// Inline word position.
        word_index: usize,
        /// Noncanonical word value.
        word: u32,
    },
    /// A raw word cannot be represented by its schema-declared operand kind.
    InvalidOperandWord {
        /// Operand position.
        operand_index: usize,
        /// Schema-declared kind.
        expected: OperandKind,
        /// Invalid raw word.
        word: u32,
    },
}

impl std::fmt::Display for OperandStorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnpackedRange => f.write_str("consecutive registers require a range"),
            Self::OverflowOutOfBounds {
                overflow_offset,
                operand_count,
                available_words,
            } => write!(
                f,
                "overflow range {overflow_offset}..+{operand_count} exceeds {available_words} words"
            ),
            Self::NonCanonicalOverflowOffset { expected, actual } => write!(
                f,
                "overflow offset {actual} is noncanonical; expected dense offset {expected}"
            ),
            Self::NonZeroInlinePadding { word_index, word } => write!(
                f,
                "inactive inline operand word {word_index} is nonzero ({word})"
            ),
            Self::InvalidOperandWord {
                operand_index,
                expected,
                word,
            } => write!(
                f,
                "operand {operand_index} word {word} cannot be decoded as {expected:?}"
            ),
        }
    }
}

impl std::error::Error for OperandStorageError {}

/// Structural error in frozen wordcode or its handler table.
#[derive(Debug, PartialEq, Eq)]
pub enum VerifyError {
    /// The byte-PC range would exceed the u32 coordinate space.
    FunctionTooLarge,
    /// An instruction violates its authoritative operand shape.
    InvalidOperandShape {
        /// Dense source-order instruction index.
        instruction_index: usize,
        /// Number of operands declared by the schema.
        expected: usize,
        /// Number of operands in the instruction.
        actual: usize,
    },
    /// One instruction has malformed or noncanonical raw operand storage.
    InvalidOperandStorage {
        /// Dense source-order instruction index.
        instruction_index: usize,
        /// Exact storage violation.
        error: OperandStorageError,
    },
    /// The shared overflow table contains words not owned by an instruction.
    TrailingOverflowOperandWords {
        /// First word not consumed by canonical dense ranges.
        first_unused_word: usize,
        /// Total overflow-table word count.
        total_words: usize,
    },
    /// A relative branch or handler target falls outside `0..=len`.
    InvalidControlFlowTarget {
        /// Dense source-order instruction index.
        instruction_index: usize,
        /// Resolved signed target instruction index.
        target: i64,
    },
    /// A handler range is empty or extends past the code.
    InvalidHandlerRange {
        /// Index into the handler table.
        handler_index: usize,
        /// First covered instruction.
        start: u32,
        /// One past the last covered instruction.
        end: u32,
    },
    /// A handler target lies outside the code or inside its own range.
    InvalidHandlerTarget {
        /// Index into the handler table.
        handler_index: usize,
        /// Target instruction.
        target: u32,
    },
    /// Two handler ranges overlap without nesting, or an enclosing range
    /// precedes a range inside it.
    HandlerNesting {
        /// Later entry of the conflicting pair.
        handler_index: usize,
        /// Earlier entry of the conflicting pair.
        earlier_index: usize,
    },
    /// Normal control flow reaches the non-executable function-end boundary.
    ReachableFunctionEnd {
        /// Instruction whose successor reaches the end; `None` for an empty
        /// body or a handler target at the end.
        predecessor: Option<usize>,
    },
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FunctionTooLarge => write!(f, "function byte metadata exceeds u32::MAX"),
            Self::InvalidOperandShape {
                instruction_index,
                expected,
                actual,
            } => write!(
                f,
                "instruction {instruction_index} expects {expected} operands, got {actual}"
            ),
            Self::InvalidOperandStorage {
                instruction_index,
                error,
            } => write!(
                f,
                "invalid operand storage at instruction {instruction_index}: {error}"
            ),
            Self::TrailingOverflowOperandWords {
                first_unused_word,
                total_words,
            } => write!(
                f,
                "overflow operand words {first_unused_word}..{total_words} are unreferenced"
            ),
            Self::InvalidControlFlowTarget {
                instruction_index,
                target,
            } => write!(
                f,
                "invalid control-flow target {target} at instruction {instruction_index}"
            ),
            Self::InvalidHandlerRange {
                handler_index,
                start,
                end,
            } => write!(
                f,
                "exception handler {handler_index} covers invalid range {start}..{end}"
            ),
            Self::InvalidHandlerTarget {
                handler_index,
                target,
            } => write!(
                f,
                "exception handler {handler_index} targets invalid instruction {target}"
            ),
            Self::HandlerNesting {
                handler_index,
                earlier_index,
            } => write!(
                f,
                "exception handlers {earlier_index} and {handler_index} overlap without nesting inner-first"
            ),
            Self::ReachableFunctionEnd { predecessor } => write!(
                f,
                "normal control flow from {predecessor:?} reaches function end"
            ),
        }
    }
}

impl std::error::Error for VerifyError {}

/// Canonical byte coordinates of a function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionLayout {
    /// End of the canonical byte-PC range.
    pub total_bytes: u32,
    /// Byte PC for every logical instruction index.
    pub instr_to_byte_pc: Box<[u32]>,
}

/// Verify the function and return its byte-PC layout.
///
/// # Errors
/// Returns [`VerifyError`] for invalid wordcode or u32 metadata overflow.
pub fn layout_wordcode_function(code: &FunctionCode) -> Result<FunctionLayout, VerifyError> {
    wordcode_layout(code, true)
}

/// Calculate a wordcode function's byte-PC layout without
/// validating control-flow targets.
///
/// Production loading should use [`layout_wordcode_function`]. This narrower
/// operation exists for compiler/backend negative-test fixtures that
/// deliberately carry malformed targets but still need the canonical encoded
/// size before the intended validation stage.
///
/// # Errors
/// Returns [`VerifyError`] for malformed/noncanonical operand storage,
/// operand-shape violations, or u32 metadata overflow. Control-flow targets
/// are intentionally not checked here.
pub fn measure_wordcode_function(code: &FunctionCode) -> Result<FunctionLayout, VerifyError> {
    wordcode_layout(code, false)
}

fn wordcode_layout(code: &FunctionCode, check_flow: bool) -> Result<FunctionLayout, VerifyError> {
    let mut instr_to_byte_pc = Vec::with_capacity(code.len());
    let mut total_bytes = 0u32;
    scan_wordcode(
        code,
        check_flow,
        |error| error,
        |_, _, _, _, _, _| Ok(()),
        |_, inst| {
            instr_to_byte_pc.push(total_bytes);
            total_bytes = total_bytes
                .checked_add(u32::from(wordcode_instruction_bytes(inst)))
                .ok_or(VerifyError::FunctionTooLarge)?;
            Ok(())
        },
    )?;
    debug_assert_eq!(code.byte_len(), Some(total_bytes));
    Ok(FunctionLayout {
        total_bytes,
        instr_to_byte_pc: instr_to_byte_pc.into_boxed_slice(),
    })
}

/// Width in canonical byte coordinates. Freeze precedes arity checks, so a
/// truncated prefix contributes no tail and fails normal shape verification.
#[must_use]
pub fn wordcode_instruction_bytes(instruction: &WordInstruction) -> u16 {
    let width = WORDCODE_WIDTHS[instruction.op as usize];
    width.prefix + (instruction.operand_count() as u16).saturating_sub(width.operands) * width.tail
}

#[derive(Clone, Copy)]
struct WordcodeWidth {
    prefix: u16,
    operands: u16,
    tail: u16,
}

const WORDCODE_WIDTHS: [WordcodeWidth; crate::opcode_schema::OPCODE_SCHEMA.len()] = {
    use crate::opcode_schema::OPCODE_SCHEMA;

    let mut widths = [WordcodeWidth {
        prefix: 2,
        operands: 0,
        tail: 0,
    }; OPCODE_SCHEMA.len()];
    let mut row = 0;
    while row < widths.len() {
        let shape = OPCODE_SCHEMA[row].operand_shape;
        let prefix = shape.prefix();
        let mut index = 0;
        while index < prefix.len() {
            widths[row].prefix += operand_wire_bytes(prefix[index].kind);
            index += 1;
        }
        widths[row].operands = prefix.len() as u16;
        if let Some((_, tail)) = shape.variadic() {
            widths[row].tail = operand_wire_bytes(tail.kind);
        }
        row += 1;
    }
    widths
};

const fn operand_wire_bytes(kind: OperandKind) -> u16 {
    match kind {
        OperandKind::Register => 3,
        OperandKind::ConstIndex | OperandKind::Imm32 => 5,
    }
}

/// The current opcode byte, shared with schema rows and compiled calls.
#[must_use]
pub const fn op_to_byte(op: Op) -> u8 {
    op as u8
}

/// Decode an opcode byte through the canonical schema; unknown bytes fail.
#[must_use]
pub fn op_from_byte(byte: u8) -> Option<Op> {
    crate::opcode_schema::OPCODE_SCHEMA
        .get(byte as usize)
        .map(|schema| schema.op)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{Operand, wordcode::INLINE_OPERAND_WORDS};

    fn raw_wordcode(
        instruction: WordInstruction,
        overflow_operand_words: Vec<u32>,
    ) -> FunctionCode {
        FunctionCode::from_raw_parts(
            vec![instruction],
            overflow_operand_words,
            Vec::new(),
            Vec::new(),
        )
    }

    fn build_wordcode(instructions: Vec<(Op, Vec<Operand>)>) -> FunctionCode {
        let mut builder = crate::FunctionCodeBuilder::new();
        for (op, operands) in instructions {
            builder.push(op, &operands);
        }
        builder.finish()
    }

    #[test]
    fn wordcode_verifier_accepts_canonical_dense_overflow_storage() {
        let mut builder = crate::FunctionCodeBuilder::new();
        builder.push(
            Op::LoadString,
            &[Operand::Register(0), Operand::ConstIndex(0)],
        );
        for destination in [0, 5] {
            builder.push(
                Op::MakeClass,
                &[
                    Operand::Register(destination),
                    Operand::Register(destination + 1),
                    Operand::Register(destination + 2),
                    Operand::Register(destination + 3),
                    Operand::Register(destination + 4),
                ],
            );
        }
        builder.push(Op::ReturnUndefined, &[]);
        let code = builder.finish();

        assert_eq!(verify_wordcode_function(&code), Ok(()));
        assert_eq!(
            layout_wordcode_function(&code),
            Ok(FunctionLayout {
                total_bytes: 46,
                instr_to_byte_pc: Box::new([0, 10, 27, 44]),
            })
        );
    }

    #[test]
    fn wordcode_verifier_rejects_each_noncanonical_storage_form() {
        let padded_overflow = raw_wordcode(
            WordInstruction::from_raw_parts(Op::StoreProperty, 4, [0, 1]),
            vec![0; 5],
        );
        assert!(matches!(
            verify_wordcode_function(&padded_overflow),
            Err(VerifyError::InvalidOperandStorage {
                instruction_index: 0,
                error: OperandStorageError::NonZeroInlinePadding {
                    word_index: 1,
                    word: 1
                },
            })
        ));

        let out_of_bounds = raw_wordcode(
            WordInstruction::from_raw_parts(Op::MakeClass, 5, [0; INLINE_OPERAND_WORDS]),
            vec![0; 2],
        );
        assert!(matches!(
            verify_wordcode_function(&out_of_bounds),
            Err(VerifyError::InvalidOperandStorage {
                instruction_index: 0,
                error: OperandStorageError::OverflowOutOfBounds {
                    overflow_offset: 0,
                    operand_count: 5,
                    available_words: 2,
                },
            })
        ));

        let noncanonical_offset = raw_wordcode(
            WordInstruction::from_raw_parts(Op::MakeClass, 5, [0, 1]),
            vec![0; 6],
        );
        assert!(matches!(
            verify_wordcode_function(&noncanonical_offset),
            Err(VerifyError::InvalidOperandStorage {
                instruction_index: 0,
                error: OperandStorageError::NonCanonicalOverflowOffset {
                    expected: 0,
                    actual: 1,
                },
            })
        ));

        let nonzero_padding = raw_wordcode(
            WordInstruction::from_raw_parts(Op::ReturnUndefined, 0, [1, 0]),
            Vec::new(),
        );
        assert!(matches!(
            verify_wordcode_function(&nonzero_padding),
            Err(VerifyError::InvalidOperandStorage {
                instruction_index: 0,
                error: OperandStorageError::NonZeroInlinePadding {
                    word_index: 0,
                    word: 1,
                },
            })
        ));

        let invalid_register_word = raw_wordcode(
            WordInstruction::from_raw_parts(Op::LoadUndefined, 1, [u32::MAX, 0]),
            Vec::new(),
        );
        assert!(matches!(
            verify_wordcode_function(&invalid_register_word),
            Err(VerifyError::InvalidOperandStorage {
                instruction_index: 0,
                error: OperandStorageError::InvalidOperandWord {
                    operand_index: 0,
                    expected: OperandKind::Register,
                    word: u32::MAX,
                },
            })
        ));

        let trailing_overflow = raw_wordcode(
            WordInstruction::from_raw_parts(Op::ReturnUndefined, 0, [0; INLINE_OPERAND_WORDS]),
            vec![0],
        );
        assert!(matches!(
            verify_wordcode_function(&trailing_overflow),
            Err(VerifyError::TrailingOverflowOperandWords {
                first_unused_word: 0,
                total_words: 1,
            })
        ));
    }

    #[test]
    fn wordcode_verifier_rejects_hostile_raw_fields_without_panicking() {
        let hostile_bodies = [
            raw_wordcode(
                WordInstruction::from_raw_parts(Op::MakeClass, u8::MAX, [u32::MAX, 0]),
                Vec::new(),
            ),
            raw_wordcode(
                WordInstruction::from_raw_parts(Op::LoadUndefined, 1, [u32::MAX, 0]),
                Vec::new(),
            ),
            raw_wordcode(
                WordInstruction::from_raw_parts(Op::ReturnUndefined, 4, [0; INLINE_OPERAND_WORDS]),
                Vec::new(),
            ),
        ];

        for code in hostile_bodies {
            let result = std::panic::catch_unwind(|| verify_wordcode_function(&code));
            assert!(
                matches!(result, Ok(Err(_))),
                "hostile wordcode must return a typed error: {result:?}"
            );
        }
    }

    #[test]
    fn wordcode_measurement_rejects_malformed_storage_without_operand_view() {
        let code = raw_wordcode(
            WordInstruction::from_raw_parts(Op::MakeClass, 5, [u32::MAX - 1, 0]),
            Vec::new(),
        );

        assert!(matches!(
            measure_wordcode_function(&code),
            Err(VerifyError::InvalidOperandStorage {
                error: OperandStorageError::OverflowOutOfBounds { .. },
                ..
            })
        ));
    }

    #[test]
    fn wordcode_layout_always_verifies_control_flow() {
        let mut builder = crate::FunctionCodeBuilder::new();
        builder.push(Op::Jump, &[Operand::Imm32(-2)]);
        let code = builder.finish();

        assert!(matches!(
            layout_wordcode_function(&code),
            Err(VerifyError::InvalidControlFlowTarget {
                instruction_index: 0,
                target: -1,
            })
        ));
    }

    #[test]
    fn handler_table_rejects_bad_ranges_targets_and_nesting() {
        let code = build_wordcode(vec![
            (Op::LoadUndefined, vec![Operand::Register(0)]),
            (Op::LoadUndefined, vec![Operand::Register(0)]),
            (Op::ReturnUndefined, vec![]),
            (Op::ReturnUndefined, vec![]),
        ]);
        let handler = |start, end, target| ExceptionHandler {
            start,
            end,
            target,
            exception: 0,
        };
        assert!(verify_exception_handlers(&code, &[handler(0, 2, 3)]).is_ok());
        assert!(matches!(
            verify_exception_handlers(&code, &[handler(2, 2, 3)]),
            Err(VerifyError::InvalidHandlerRange { .. })
        ));
        assert!(matches!(
            verify_exception_handlers(&code, &[handler(0, 5, 3)]),
            Err(VerifyError::InvalidHandlerRange { .. })
        ));
        assert!(matches!(
            verify_exception_handlers(&code, &[handler(0, 2, 1)]),
            Err(VerifyError::InvalidHandlerTarget { .. })
        ));
        assert!(matches!(
            verify_exception_handlers(&code, &[handler(0, 2, 4)]),
            Err(VerifyError::InvalidHandlerTarget { .. })
        ));
        // Inner before outer is accepted; outer before inner or a partial
        // overlap is not.
        assert!(verify_exception_handlers(&code, &[handler(1, 2, 3), handler(0, 2, 3)]).is_ok());
        assert!(matches!(
            verify_exception_handlers(&code, &[handler(0, 2, 3), handler(1, 2, 3)]),
            Err(VerifyError::HandlerNesting { .. })
        ));
        assert!(matches!(
            verify_exception_handlers(&code, &[handler(0, 2, 3), handler(1, 3, 3)]),
            Err(VerifyError::HandlerNesting { .. })
        ));
    }

    #[test]
    fn handler_target_must_not_run_off_the_end() {
        let code = build_wordcode(vec![
            (Op::ReturnUndefined, vec![]),
            (Op::LoadUndefined, vec![Operand::Register(0)]),
        ]);
        let handler = ExceptionHandler {
            start: 0,
            end: 1,
            target: 1,
            exception: 0,
        };
        let mut code = code.to_builder();
        code.handlers.push(handler);
        assert!(matches!(
            verify_wordcode_function(&code.finish()),
            Err(VerifyError::ReachableFunctionEnd {
                predecessor: Some(1)
            })
        ));
    }

    #[test]
    fn wordcode_verifier_rejects_reachable_function_end() {
        let code = build_wordcode(vec![(Op::LoadUndefined, vec![Operand::Register(0)])]);
        assert!(matches!(
            verify_wordcode_function(&code),
            Err(VerifyError::ReachableFunctionEnd {
                predecessor: Some(0)
            })
        ));
    }

    #[test]
    fn every_opcode_byte_round_trips_through_its_own_schema() {
        for (index, schema) in crate::opcode_schema::OPCODE_SCHEMA.iter().enumerate() {
            assert_eq!(op_to_byte(schema.op) as usize, index);
            assert_eq!(op_from_byte(op_to_byte(schema.op)), Some(schema.op));
            assert_eq!(opcode_schema(schema.op).op, schema.op);
        }
        let first_unknown = u8::try_from(crate::opcode_schema::OPCODE_SCHEMA.len()).unwrap();
        assert!(op_from_byte(first_unknown).is_none());
        assert!(op_from_byte(u8::MAX).is_none());
    }

    #[test]
    fn every_opcode_preserves_typed_operands_in_wordcode() {
        use crate::opcode_schema::{OperandKind, OperandSpec};

        fn operand(spec: OperandSpec, index: usize) -> Operand {
            match spec.kind {
                OperandKind::Register => Operand::Register(2 + index as u16),
                OperandKind::ConstIndex => Operand::ConstIndex(11),
                OperandKind::Imm32 => Operand::Imm32(0),
            }
        }

        for schema in crate::opcode_schema::OPCODE_SCHEMA {
            let prefix = schema.operand_shape.prefix();
            let mut operands = prefix
                .iter()
                .copied()
                .enumerate()
                .map(|(index, spec)| operand(spec, index))
                .collect::<Vec<_>>();
            if let Some((count_index, tail)) = schema.operand_shape.variadic() {
                operands[count_index] = Operand::ConstIndex(5);
                for _ in 0..5 {
                    operands.push(operand(tail, operands.len()));
                }
            }
            let mut builder = crate::FunctionCodeBuilder::new();
            builder.push(schema.op, &operands);
            let code = builder.finish();
            let instruction = code.get(0).unwrap();
            assert_eq!(instruction.op, schema.op);
            assert_eq!(
                code.operands(instruction).iter().collect::<Vec<_>>(),
                operands
            );
        }
    }
}
