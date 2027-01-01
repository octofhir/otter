//! Call operands borrowed from frozen wordcode.
//!
//! # Contents
//! Register spans, explicit receivers, spread lists and method operands.
//!
//! # Invariants
//! Verification establishes arity, operand widths and list bounds. These views carry no runtime value or address into a frame.
//!
//! # See also
//! [super::lists] owns the common call and literal payload.

#![forbid(unsafe_code)]
use super::{FunctionCode, Instruction, Op, RegisterList};

/// One verified direct-call form. The VM resolves register values and
/// performs dynamic checks such as whether a caller can be replaced.
#[derive(Clone, Copy)]
pub enum CallAction<'a> {
    /// Ordinary call with an optional explicit receiver.
    Invoke {
        /// Register holding this, absent for a free call.
        receiver: Option<u16>,
        /// Ordered actuals.
        args: RegisterList<'a>,
    },
    /// Potential caller replacement, always a free call.
    Tail(RegisterList<'a>),
    /// Call with a materialized argument array.
    Spread {
        /// Explicit this register.
        receiver: u16,
        /// Array containing evaluated arguments.
        array: u16,
    },
    /// Constructor invocation with register arguments.
    Construct {
        /// Inherit new.target and the derived caller's identity.
        super_call: bool,
        /// Ordered actuals.
        args: RegisterList<'a>,
    },
    /// Constructor invocation with a materialized argument array.
    ConstructSpread {
        /// Inherit new.target and the derived caller's identity.
        super_call: bool,
        /// Array containing evaluated arguments.
        array: u16,
    },
    /// Observable apply method with the frame's own arguments binding.
    Forward {
        /// Receiver of the apply method.
        target: u16,
        /// Requested this value for the forwarded function.
        receiver: u16,
    },
}

/// Each direct call writes one destination and reads a callable register.
pub struct CallOperands<'a> {
    /// Destination register.
    pub dst: u16,
    /// Callable or observable apply method.
    pub callee: u16,
    /// Complete static convention.
    pub action: CallAction<'a>,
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
    pub args: RegisterList<'a>,
}

/// All readers below take an instruction from this verified function.
impl FunctionCode {
    /// Read a direct call, including construction, spread and tail forms.
    #[inline]
    #[must_use]
    pub fn call_operands<'a>(&'a self, inst: &'a Instruction) -> CallOperands<'a> {
        let (dst, callee) = inst.register_pair();
        let payload = self.payload(inst);
        let action = match inst.op {
            Op::Call | Op::CallWithThis => CallAction::Invoke {
                receiver: (inst.op == Op::CallWithThis).then(|| payload[0] as u16),
                args: inst.register_list(payload),
            },
            Op::TailCall => CallAction::Tail(inst.register_list(payload)),
            Op::CallSpread => CallAction::Spread {
                receiver: payload[0] as u16,
                array: payload[1] as u16,
            },
            Op::New | Op::SuperConstruct => CallAction::Construct {
                super_call: inst.op == Op::SuperConstruct,
                args: inst.register_list(payload),
            },
            Op::NewSpread | Op::SuperConstructSpread => CallAction::ConstructSpread {
                super_call: inst.op == Op::SuperConstructSpread,
                array: payload[0] as u16,
            },
            // The verifier has bound the context to the function's mapping.
            Op::CallForwardArguments => CallAction::Forward {
                target: payload[0] as u16,
                receiver: payload[1] as u16,
            },
            _ => unreachable!("expected direct call"),
        };
        CallOperands {
            dst,
            callee,
            action,
        }
    }

    /// Read the lookup and argument coordinates together.
    #[inline]
    #[must_use]
    pub fn method_operands<'a>(&'a self, inst: &'a Instruction) -> MethodOperands<'a> {
        debug_assert_eq!(inst.op, Op::CallMethodValue);
        let (dst, receiver) = inst.register_pair();
        let words = self.payload(inst);
        MethodOperands {
            dst,
            receiver,
            name: words[0],
            args: inst.register_list(words),
        }
    }
}
