//! Call operands borrowed from frozen wordcode.
//!
//! # Contents
//! Register spans, explicit receivers, spread lists and method operands.
//!
//! # Invariants
//! Verification establishes arity and operand widths. Only freeze proves
//! adjacency. These views carry no runtime value or address into a frame.
//!
//! # See also
//! [super::sites] derives the range bit in the existing body pass.

#![forbid(unsafe_code)]
use super::{FunctionCode, Instruction, Op};

/// Nonempty interval proved on freeze. Only the caller owns its values.
/// Publication checks the coordinates against the actual attached window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegisterSpan {
    first: u16,
    count: u16,
}

impl RegisterSpan {
    /// Coordinates in a register file. The owner checks its live extent.
    #[must_use]
    pub fn range(self) -> std::ops::Range<usize> {
        let start = usize::from(self.first);
        start..start + usize::from(self.count)
    }
}

/// Argument locations independent of a particular borrow of the caller.
/// A receiver consumed by a forwarding intrinsic is removed here, before
/// binding the remaining registers to the current frame.
#[derive(Clone, Copy)]
pub enum ArgumentRegisters<'code> {
    /// Adjacent actuals in source order.
    Consecutive(RegisterSpan),
    /// Individual register numbers, including repeated actuals.
    Words(&'code [u32]),
}

impl<'code> ArgumentRegisters<'code> {
    /// Argument count, excluding any explicit receiver.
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

/// How to supply this and new.target. Only a method carries a receiver.
#[derive(Clone, Copy)]
pub enum CallKind<R> {
    /// Ordinary call.
    Plain,
    /// Explicit receiver.
    Method(R),
    /// Base construction.
    Construct,
    /// Derived constructor's super call.
    Super,
}

/// Source of the actual arguments to a direct call.
pub enum CallArguments<'a> {
    /// Explicit operands of a normal call or construction.
    Registers(ArgumentRegisters<'a>),
    /// Tail replacement must retain its actuals after dropping the caller.
    Tail(ArgumentRegisters<'a>),
    /// Register holding the evaluated spread list.
    Spread(u16),
}

/// Direct call or construction with the argument header consumed.
pub struct CallOperands<'a> {
    /// Destination register.
    pub dst: u16,
    /// Callable register.
    pub callee: u16,
    /// Receiver convention and optional register.
    pub kind: CallKind<u16>,
    /// Actual locations.
    pub args: CallArguments<'a>,
}

/// Named call with a single property lookup.
#[derive(Clone, Copy)]
pub struct MethodOperands<'a> {
    /// Destination register.
    pub dst: u16,
    /// Receiver register.
    pub receiver: u16,
    /// Property constant.
    pub name: u32,
    /// Actual registers.
    pub args: ArgumentRegisters<'a>,
}

/// All readers below take an instruction from this verified function.
impl FunctionCode {
    /// Read a direct call, including construction, spread and tail forms.
    #[inline]
    #[must_use]
    pub fn call_operands<'a>(&'a self, inst: &'a Instruction) -> CallOperands<'a> {
        use CallArguments::{Registers, Spread, Tail};
        use CallKind::{Construct, Method, Plain, Super};
        let (dst, callee) = inst.register_pair();
        let words = self.operand_tail(inst).expect("verified call");
        let args = |start| inst.actuals(&words[start..]);
        let (kind, args) = match inst.op {
            Op::Call => (Plain, Registers(args(1))),
            Op::TailCall => (Plain, Tail(args(1))),
            Op::New => (Construct, Registers(args(1))),
            Op::SuperConstruct => (Super, Registers(args(1))),
            Op::CallWithThis => (Method(words[0] as u16), Registers(args(2))),
            Op::CallSpread => (Method(words[0] as u16), Spread(words[1] as u16)),
            Op::NewSpread => (Construct, Spread(words[0] as u16)),
            Op::SuperConstructSpread => (Super, Spread(words[0] as u16)),
            _ => unreachable!("expected direct call"),
        };
        CallOperands {
            dst,
            callee,
            kind,
            args,
        }
    }

    /// Read the lookup and argument coordinates together.
    #[inline]
    #[must_use]
    pub fn method_operands<'a>(&'a self, inst: &'a Instruction) -> MethodOperands<'a> {
        debug_assert_eq!(inst.op, Op::CallMethodValue);
        let (dst, receiver) = inst.register_pair();
        let words = self.operand_tail(inst).expect("verified method");
        MethodOperands {
            dst,
            receiver,
            name: words[0],
            args: inst.actuals(&words[2..]),
        }
    }

    /// Destination, apply method, target and explicit receiver. The verified
    /// mapped context is already identified by the function's binding map.
    #[inline]
    #[must_use]
    pub fn forward_operands(&self, inst: &Instruction) -> (u16, u16, u16, u16) {
        debug_assert_eq!(inst.op, Op::CallForwardArguments);
        let (dst, method) = inst.register_pair();
        let words = self.operand_tail(inst).expect("verified forward");
        (dst, method, words[0] as u16, words[1] as u16)
    }
}

impl Instruction {
    fn actuals<'a>(&self, words: &'a [u32]) -> ArgumentRegisters<'a> {
        if self.has_argument_range() {
            ArgumentRegisters::Consecutive(RegisterSpan {
                first: words[0] as u16,
                count: words.len() as u16,
            })
        } else {
            ArgumentRegisters::Words(words)
        }
    }
}
