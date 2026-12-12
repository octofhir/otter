//! Graph IR of the graph tier: SSA value nodes in basic blocks, each block
//! ending in one control node, with deopt frame states attached to the nodes
//! that can leave optimized code.
//!
//! # Contents
//! - [`NodeId`], [`BlockId`], [`FrameStateId`] — dense arena indices.
//! - [`Repr`] — the machine representation of a node's result.
//! - [`Kind`] — every node operation, value and control alike.
//! - [`Node`], [`Block`], [`FrameState`], [`Graph`] — the arena.
//! - [`super::dump`] — opt-in complete constant and block declarations.
//! - [`InlineCaller`] / [`InlinedBody`] — how an inlined body's frames and
//!   nodes name the call they run for.
//! - [`Properties`] / [`Kind::properties`] — what a node may do (call,
//!   deopt eagerly or lazily, throw, read or write the heap, collect, run
//!   JavaScript).
//! - [`Kind::slow_path_stubs`] — the runtime stubs a node's code may call.
//! - [`Constraints`] / [`Kind::constraints`] — where the register allocator
//!   must put inputs, the result, and how many temporaries a node needs.
//! - Named-load plans and selected appends retain indices into their source
//!   body's geometry-certified programs.
//! - Field-summary checks and stores keep variable-length owner plans in
//!   exact slices. The common node record carries no space for those plans.
//!
//! # Invariants
//! - Constants live outside blocks and are materialized at each use; every
//!   other retained node is placed in exactly one block. Removed checks have
//!   no block or eager state and are absent from every block's body.
//! - Every block ends in exactly one control node; phis precede the body.
//! - A phi has one input per predecessor, in predecessor order. A loop
//!   header's last predecessor is its back edge.
//! - A node with [`Properties::eager_deopt`] has an eager frame state that
//!   resumes *before* its bytecode instruction; a node with
//!   [`Properties::lazy_deopt`] has a lazy frame state that resumes *after*
//!   it, with the node itself bound to the instruction's result register.
//! - A call ([`Properties::call`]) clobbers every allocatable register; the
//!   allocator spills every live value before it.
//! - A node whose slow-path stubs may reenter JavaScript is a call or
//!   [`Properties::runs_js`]; one whose stubs may allocate or collect is a
//!   call or [`Properties::may_collect`]. Only those nodes change
//!   JavaScript-visible state through the runtime; a collecting node that
//!   runs no JavaScript only moves cells.
//! - A frame state of an inlined body links to its caller's state after the
//!   call; the values of the whole chain stay live wherever it is read.
//!   Reconstruction operands are streamed in that order, expanding a shared
//!   virtual recipe only on its first occurrence in the chain.
//! - A named load's receiver shape is a live exact proof. Only a matching
//!   receiver shape guard may be omitted; holder and chain proofs stay live.
//! - A field-summary check reads metadata, never a field's current value.
//!   Its exact ordinary targets still need shape stability confirmation.
//!
//! # See also
//! - [`super::builder`] — builds the graph from bytecode and feedback.
//! - [`super::regalloc`] — assigns locations from [`Constraints`].

use otter_vm::jit::{
    JitBodyGuard, JitElementRepr, JitFieldTypeGuard, JitGuardWidth, JitHoleBitmap,
};
use smallvec::SmallVec;

/// Dense node index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct NodeId(pub(crate) u32);

pub(crate) use crate::field_store::FieldStoreOwner;

/// Dense block index; block order is emission order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct BlockId(pub(crate) u32);

/// Dense frame-state index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct FrameStateId(pub(crate) u32);

/// Machine representation of a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Repr {
    /// The node produces no value.
    None,
    /// A full tagged `Value` word; a GC root while live.
    Tagged,
    /// A signed 32-bit integer in the low word of a general register.
    Int32,
    /// An unboxed double in a floating-point register.
    Float64,
    /// A raw machine word that is never a GC root: a length, bit pattern, or
    /// transient storage address. A movable storage address must be consumed
    /// before a collecting call and reloaded from its rooted owner afterward.
    Word,
}

impl Repr {
    pub(crate) fn is_float(self) -> bool {
        self == Self::Float64
    }
}

/// One machine arithmetic or bitwise operation with a shifted right word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ShiftedIntOp {
    Add,
    Sub,
    AddChecked,
    SubChecked,
    And,
    Or,
    Xor,
}

impl ShiftedIntOp {
    pub(crate) fn checked(self) -> bool {
        matches!(self, Self::AddChecked | Self::SubChecked)
    }

    pub(crate) fn commutative(self) -> bool {
        !matches!(self, Self::Sub | Self::SubChecked)
    }
}

/// Shift of the right input word consumed by the same machine instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ShiftedIntValue {
    Left,
    SignedRight,
}

/// The live receiver proof at a named property access. A covered receiver is already
/// known to have one of the selected leading shapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum NamedPropertyReceiver {
    Unknown,
    Cell,
    Covered,
    Exact(u32),
}

impl NamedPropertyReceiver {
    pub(crate) const fn exact(self) -> Option<u32> {
        match self {
            Self::Exact(shape) => Some(shape),
            _ => None,
        }
    }

    pub(crate) const fn cell_proved(self) -> bool {
        !matches!(self, Self::Unknown)
    }
}

/// Selection into the source site's existing immutable store programs.
/// Static transitions use that program's immutable append geometry; every
/// miss-capable source/prototype/admission guard still precedes the write.
/// `GrowingPrograms` runs the site's programs like `Programs`, and one of
/// them appends a suffix slot: a receiver its guards prove that lacks the
/// suffix storage completes the same append through the committed store,
/// which allocates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum NamedStorePlan {
    Programs,
    GrowingPrograms,
    TransitionTagged(u8),
    TransitionDouble(u8),
}

impl NamedStorePlan {
    pub(crate) const fn program(self) -> Option<u8> {
        match self {
            Self::Programs | Self::GrowingPrograms => None,
            Self::TransitionTagged(index) | Self::TransitionDouble(index) => Some(index),
        }
    }

    /// Whether a proved append may complete through the collecting store.
    pub(crate) const fn grows(self) -> bool {
        matches!(self, Self::GrowingPrograms)
    }

    pub(crate) const fn is_double(self) -> bool {
        matches!(self, Self::TransitionDouble(_))
    }
}

/// A condition on numeric operands or the VM primitive ordering result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Condition {
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

impl Condition {
    /// Change the orientation of a comparison while keeping its truth value.
    pub(crate) fn reverse_operands(self) -> Self {
        match self {
            Self::Less => Self::Greater,
            Self::LessEqual => Self::GreaterEqual,
            Self::Greater => Self::Less,
            Self::GreaterEqual => Self::LessEqual,
            equal => equal,
        }
    }

    pub(crate) fn negate(self) -> Self {
        match self {
            Self::Equal => Self::NotEqual,
            Self::NotEqual => Self::Equal,
            Self::Less => Self::GreaterEqual,
            Self::LessEqual => Self::Greater,
            Self::Greater => Self::LessEqual,
            Self::GreaterEqual => Self::Less,
        }
    }
}

/// Native stack bytes a strict tail call keeps free above the stack limit
/// when it runs as an ordinary call. Past it the tail call replaces its
/// frame, so an unbounded chain of tail calls runs in bounded stack.
pub(crate) const TAIL_CALL_STACK_RESERVE: u32 = 4 << 20;

/// Why an eager deopt leaves optimized code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum DeoptReason {
    /// A value did not have the speculated type.
    WrongType,
    /// An object did not have one of the speculated shapes.
    WrongShape,
    /// Complete shape lookup found no ordinary own data property.
    OwnDataMiss,
    /// A value was not the speculated constant.
    WrongValue,
    /// Int32 arithmetic overflowed.
    Overflow,
    /// An int32 result would have been negative zero.
    MinusZero,
    /// An index was outside the speculated bounds.
    OutOfBounds,
    /// An element key was not an integral Number in the int32 range.
    InvalidIndex,
    /// A double did not convert exactly to int32.
    LostPrecision,
    /// The site had never executed when this code was compiled.
    InsufficientFeedback,
    /// The operation has no optimized form and resumes in the interpreter
    /// (suspension, irreducible entry).
    Unsupported,
    /// A shape fact the generation subscribed to changed: its dependency
    /// flag is set.
    DependencyChanged,
    /// A tracked literal allocation site has decided its placement.
    AllocationSiteDecided,
}

/// One branch condition of a [`Kind::Branch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum BranchKind {
    /// `ToBoolean(input0)`.
    Truthy,
    /// `input0 cond input1` on int32 operands.
    Int32(Condition),
    /// Bit 0..31 of a raw Int32 or a proved tagged Boolean is set.
    BitSet(u8),
    /// `input0 cond input1` on float64 operands; unordered satisfies only `!=`.
    Float64(Condition),
    /// `ToBoolean` of the float64 `input0`: neither zero nor NaN.
    Float64Truthy,
    /// `input0` and `input1` are the same tagged word.
    TaggedEqual,
    /// `input0` is `undefined` or `null`.
    Nullish,
    /// The word `input0` equals this constant.
    WordEqual(u32),
}

impl BranchKind {
    /// How many inputs the condition reads.
    pub(crate) fn operands(self) -> usize {
        match self {
            Self::Int32(_) | Self::Float64(_) | Self::TaggedEqual => 2,
            Self::Truthy
            | Self::Float64Truthy
            | Self::Nullish
            | Self::WordEqual(_)
            | Self::BitSet(_) => 1,
        }
    }
}

/// A `Math` method on float64 operands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MathOp {
    Abs,
    Sqrt,
    Floor,
    Ceil,
    Trunc,
    Round,
    Min,
    Max,
    Sin,
    Cos,
    Tan,
    Atan,
    Exp,
    Log,
    Atan2,
    Pow,
}

impl MathOp {
    /// The float64 operation of a `Math` method a builtin row reduces to.
    pub(crate) fn of_method(method: otter_bytecode::method_id::MathMethod) -> Option<Self> {
        use otter_bytecode::method_id::MathMethod as M;
        Some(match method {
            M::Abs => Self::Abs,
            M::Sqrt => Self::Sqrt,
            M::Floor => Self::Floor,
            M::Ceil => Self::Ceil,
            M::Trunc => Self::Trunc,
            M::Round => Self::Round,
            M::Min => Self::Min,
            M::Max => Self::Max,
            M::Sin => Self::Sin,
            M::Cos => Self::Cos,
            M::Tan => Self::Tan,
            M::Atan => Self::Atan,
            M::Exp => Self::Exp,
            M::Log => Self::Log,
            M::Atan2 => Self::Atan2,
            M::Pow => Self::Pow,
            _ => return None,
        })
    }

    /// The operands the method reads.
    pub(crate) fn arity(self) -> usize {
        match self {
            Self::Min | Self::Max | Self::Atan2 | Self::Pow => 2,
            _ => 1,
        }
    }

    /// The method's typed id, as the shared `Math` leaf takes it.
    pub(crate) fn method(self) -> otter_bytecode::method_id::MathMethod {
        use otter_bytecode::method_id::MathMethod as M;
        match self {
            Self::Abs => M::Abs,
            Self::Sqrt => M::Sqrt,
            Self::Floor => M::Floor,
            Self::Ceil => M::Ceil,
            Self::Trunc => M::Trunc,
            Self::Round => M::Round,
            Self::Min => M::Min,
            Self::Max => M::Max,
            Self::Sin => M::Sin,
            Self::Cos => M::Cos,
            Self::Tan => M::Tan,
            Self::Atan => M::Atan,
            Self::Exp => M::Exp,
            Self::Log => M::Log,
            Self::Atan2 => M::Atan2,
            Self::Pow => M::Pow,
        }
    }
}

/// Most elements a [`Kind::CallApplyArray`] passes as actual arguments: its
/// span is reserved at this fixed size.
pub(crate) const APPLY_ARRAY_MAX: u32 = 16;

/// Layout needed to recognize a fixed typed view and read its immutable count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct TypedViewLayout {
    pub(crate) map: u32,
    pub(crate) cached_base: u32,
    pub(crate) length: u32,
}

/// Checks still required before indexing an immutable String.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StringIndexGuard {
    TypeAndBounds,
    Bounds,
    /// The signed index compares below this very string's length.
    NonNegative,
}

/// Every graph operation.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Kind {
    // ---- Constants (outside blocks) ----
    /// A tagged immediate (never a heap address).
    ConstTagged(u64),
    ConstInt32(i32),
    /// Float64 by bit pattern.
    ConstFloat64(u64),

    // ---- Frame ----
    /// Interpreter register `0` at function entry or OSR entry, read from
    /// the frame window.
    InitialRegister(u16),
    /// The frame's `this` binding from the record.
    LoadThis,
    /// This activation's explicit new.target binding.
    LoadNewTarget,
    /// The callee (SELF) from the record.
    LoadClosure,
    /// The string or BigInt literal loaded at this byte PC, read from its
    /// isolate-owned cell.
    LoadLiteral {
        byte_pc: u32,
        is_string: bool,
    },
    /// Live global binding at this source body's byte PC. A pre-effect
    /// guard resumes the canonical binding operation at that exact site.
    LoadGlobalBinding(u32),
    /// The global object of this source body's realm; eager deopt while
    /// another realm is active.
    LoadGlobalThis,
    /// Read a window-resident register.
    LoadWindow(u16),
    /// A merge of one value per predecessor.
    Phi,
    /// Input `n` when this branch kind's condition holds over the first `n`
    /// inputs, its operands, else input `n + 1`, picked without a branch.
    Select(BranchKind),

    // ---- Allocation ----
    /// One post-LICM fixed-shell group, preserving the first original source id.
    AllocationGroup(u32),
    /// Tagged cell at this byte offset from a fully published group first cell.
    AllocationProjection(u32),
    /// Fresh ordinary empty object in this exact source body's realm.
    NewObject,
    /// Fresh empty object whose `[[Prototype]]` is `null`: an object literal
    /// opening with `__proto__: null`.
    NewNullPrototypeObject,
    /// Fresh empty array shell; extra realms use the committed sidecar allocator.
    NewArrayEmpty,
    /// A fresh RegExp of the regex literal at this byte PC, born young from
    /// the site's baked image ([`otter_vm::jit::JitRegExpLiteralPlan`]).
    NewRegExp(u32),
    /// Static own-property values initialized from canonical tagged homes.
    /// `fields` holds one selected record per input in source order when the
    /// source body's geometry admits the native fit; otherwise only the
    /// committed allocation runs.
    NewObjectLiteral {
        fields: Option<Box<[FieldStoreOwner]>>,
    },
    /// Dense source-order elements initialized from canonical tagged homes.
    NewArrayLiteral,
    /// Fresh lexical environment for this source function's scope.
    NativeNewContext(u32),
    /// Per-iteration environment copy from a rooted context operand.
    CopyContext,
    /// Fresh callable; exact source owns the template, inputs bind context/this/new.target.
    NewClosure,
    /// The receiver of an inlined `[[Construct]]` whose new.target is
    /// input0: the plan's shape and in-object slots, all `undefined`, once
    /// the live family and prototype are proved. A failed proof, or a
    /// buffer the collector cannot refill, resumes the construct.
    NewReceiver(otter_vm::jit::JitReceiverAllocationPlan),
    /// The proofs of a [`Self::NewReceiver`] whose allocation escape analysis
    /// removed: the live `new.target` (input0) is the plan's family and its
    /// prototype holds. Eager deopt otherwise, which resumes the construct.
    CheckReceiverPlan(otter_vm::jit::JitReceiverAllocationPlan),
    /// A scalar-replaced ordinary object of the exact hidden class `shape`,
    /// whose slots hold the inputs in order. It is never placed or emitted:
    /// frame states name it, and a deopt materializes it.
    VirtualObject {
        shape: u32,
    },
    /// An unplaced closure recipe. Inputs bind the same lexical operands
    /// as NewClosure. Only deoptimization states name this virtual value.
    VirtualClosure {
        function_id: u32,
        pc: u32,
    },
    /// The rest list of the compiled function's actual arguments past its
    /// first `skip`, never allocated: nothing reads it but `CallForward`s of
    /// those actuals and frame states, and a deopt materializes it from the
    /// activation's actuals, which a rest-parameter function never changes.
    VirtualRestArray(u16),
    /// An immutable literal's elements in source order. Reified only by deopt.
    VirtualArray,
    /// `ArrayCreate(input0)` for the original `%Array%` constructor called
    /// with at most one argument: an array of that exact nonnegative int32
    /// length, all holes. Any other length resumes the operation.
    NewArrayWithLength,
    /// The rest parameter of a body with this many formals: an Array of the
    /// activation's actual arguments past them.
    NewRestArray(u16),

    /// Packed index/count for a proved range of ordinary own Int32s.
    /// A count of one selects the original scalar append.
    ArrayCharCodeSpan,
    /// String append with a scalar char result or a proved Array span.
    /// The original scalar read remains in source order on fallback.
    AppendArrayCharCodes,
    /// Primitive addition with a collecting string miss. Each true operand
    /// fact comes from an immutable literal or a dominating String proof.
    /// A third Int32 input authorizes reuse of a private Latin-1 append
    /// accumulator when nonzero. An optional fourth input is the raw indexed
    /// code unit already proved Latin-1 by the boxed right operand.
    PrimitiveAdd {
        input_strings: [bool; 2],
    },
    /// `ToString` of a Number: its decimal string from the isolate's cache,
    /// converted through a collecting miss.
    NumberToString,
    /// A binary operator over two BigInts; any other operand exits.
    BigIntBinary(otter_vm::bigint::ops::Operator),
    /// Primitive Number/String order, including unordered numeric operands.
    PrimitiveCompare(Condition),

    // ---- Int32 arithmetic ----
    /// Checked add; eager deopt on overflow.
    Int32Add,
    Int32Sub,
    /// Unchecked two's-complement add: the exact sum where the operands'
    /// ranges prove it fits int32, otherwise the `ToInt32` of it that every
    /// use applies (and no frame state records).
    Int32AddWrapping,
    /// Unchecked two's-complement subtract under the same contract.
    Int32SubWrapping,
    /// Two integer operands, the right one shifted by a nonzero constant.
    /// Checked operations retain the original add or subtract failure.
    Int32WithShift {
        op: ShiftedIntOp,
        shift: ShiftedIntValue,
        amount: u8,
    },
    /// Checked multiply; eager deopt on overflow and on a `-0` product.
    Int32Mul,
    /// Low 32 bits of a product. Exact signed arithmetic uses this form
    /// when the range and zero-sign proof also hold.
    Int32MulWrapping,
    /// Number of unit iterations that can update an Int32 accumulator
    /// at once. Inputs are index, exclusive limit, poll fuel, step and
    /// accumulator. One always preserves the original scalar checks.
    Int32LoopStep {
        descending: bool,
        subtract: bool,
    },
    /// AArch64 accumulator ± product, modulo 2^32. Inputs are the
    /// accumulator followed by the two factors.
    Int32MultiplyAccumulate {
        subtract: bool,
    },
    /// Multiply that deopts on overflow only: every use identifies a `-0`
    /// product with `0`.
    Int32MulIdentifyZeros,
    /// Checked exact division; deopt on a remainder, zero divisor, overflow
    /// or negative zero.
    Int32Div,
    /// Checked remainder; deopt on zero divisor or negative zero.
    Int32Mod,
    /// Checked negation; deopt on zero and on `i32::MIN`.
    Int32Negate,
    Int32BitAnd,
    Int32BitOr,
    Int32BitXor,
    Int32BitNot,
    /// Set or clear one payload bit of an already tagged Int32, preserving its tag.
    TaggedInt32Bit {
        bit: u8,
        set: bool,
    },
    Int32ShiftLeft,
    Int32ShiftRight,
    /// Logical shift right whose result must fit int32; deopts otherwise.
    Int32ShiftRightLogical,
    /// Low word of a logical shift. A truncating consumer observes the
    /// high bit as a sign bit, so a zero count cannot overflow.
    Int32ShiftRightLogicalWrapping,
    /// Logical shift right of int32 operands as a Float64: the unsigned
    /// result needs no check.
    Uint32ShiftRightToFloat64,
    /// Int32 compare producing a tagged boolean.
    Int32Compare(Condition),

    // ---- Float64 arithmetic ----
    Float64Add,
    Float64Sub,
    Float64Mul,
    Float64Div,
    Float64Negate,
    /// `fmod` through a leaf call.
    Float64Mod,
    /// `Math.<op>` of [`MathOp::arity`] float64 inputs, producing a float64:
    /// one instruction where the target has it, otherwise the shared typed
    /// `Math` leaf with every live register saved around it.
    Float64Math(MathOp),
    /// Float64 compare producing a tagged boolean; unordered satisfies only `!=`.
    Float64Compare(Condition),

    // ---- Conversions ----
    /// An exact int32 Number in either Value encoding to Int32; eager deopt
    /// for a fraction, out-of-range Number, negative zero or non-number.
    CheckedNumberToInt32,
    /// Tagged number (int32 or double) to Float64; eager deopt otherwise.
    CheckedTaggedToFloat64,
    /// Box an int32.
    Int32ToTagged,
    /// Encode a purified Double word, including integral values and -0.
    Float64ToTagged,
    Int32ToFloat64,
    /// ECMAScript `ToInt32` of a double.
    TruncateFloat64ToInt32,
    /// Exact double to int32; eager deopt when not exact or -0.
    CheckedFloat64ToInt32,
    /// An element index from a tagged Number: an int32, or a double holding
    /// an integer in the int32 range (`-0` is `0`). Eager deopt otherwise.
    CheckedTaggedToIndex,
    /// An element index from a double holding an integer in the int32 range
    /// (`-0` is `0`). Eager deopt otherwise.
    CheckedFloat64ToIndex,
    /// Length of a String, or -1 for every other tagged value.
    StringLengthOrSentinel,
    /// A short immutable Latin-1 literal; only non-sequential values
    /// materialize its existing rooted cell in the cold equality leaf.
    StringEqualsLiteral {
        literal: NodeId,
        negate: bool,
        value_is_string: bool,
        /// A dominating length dispatch established the exact case length.
        length_proved: bool,
    },
    /// `input0 === input1` (or `!==` when `negate`) on any two tagged values,
    /// producing a tagged boolean: numbers by value, strings and BigInts by
    /// content through a leaf probe, everything else by identity. With
    /// `same_value`, §7.2.11 SameValue instead: two NaNs are equal and `+0`
    /// differs from `-0`.
    StrictEqual {
        negate: bool,
        same_value: bool,
    },
    /// A `Number.is*` predicate of a tagged value, producing a tagged
    /// boolean; a value that is no Number answers `false`.
    NumberTest(otter_vm::jit_static_native::JitNumberTest),
    /// `Array.isArray` of a tagged value, producing a tagged boolean. Eager
    /// deopt for a Proxy, whose answer is its target's.
    IsArray,
    /// `input0 == input1` (or `!=` when `negate`) on any two tagged values,
    /// producing a tagged boolean: identity, two Numbers, `null`/`undefined`
    /// and two cells that convert nothing. Eager deopt for a pair that would
    /// convert, or `null`/`undefined` against a native function.
    LooseEqual {
        negate: bool,
    },
    /// Loose equality against null or undefined, including native HTML-DDA
    /// cells, without conversion, allocation or JavaScript execution.
    NullishEqual {
        negate: bool,
        /// Ordinary cells and nullish values exclude native HTML-DDA identity.
        object_or_nullish: bool,
    },
    /// `ToBoolean` producing a tagged boolean.
    ToBoolean,
    /// `!ToBoolean` producing a tagged boolean.
    LogicalNot,
    /// `typeof input0 === kind` (or `!==`), the encoded
    /// [`otter_bytecode::TypeOfTest`], producing a tagged boolean: decided
    /// from the value bits and the cell's type tag, with a leaf probe for
    /// the cells only the heap decides.
    TestTypeOf {
        test: i32,
    },

    /// Total ECMAScript typeof classification of input0, in TypeOfKind order.
    TypeOfCode,
    /// The traced string for the type code. An uninitialized cell exits before the read is exposed.
    TypeOfName,

    // ---- Checks ----
    /// Eager deopt unless input0 is a Number.
    CheckNumber,
    /// Eager deopt unless input0 is a primitive String. In particular, string
    /// feedback alone cannot justify converting the other operand of Add.
    CheckString,
    /// Eager deopt if input0 is one of the nullish categories in `mask`.
    CheckNotNullish {
        mask: u8,
    },
    /// The builder's proof that every shape-owned field summary still
    /// matches its snapshot. The generation subscribes to these summaries;
    /// [`super::dependency_checks`] turns the node into a
    /// [`Kind::CheckDependencies`] or removes it before allocation.
    CheckFieldTypes(Box<[JitFieldTypeGuard]>),
    /// Eager deopt unless input0 is an ordinary object with one of the
    /// shape handles (compressed offsets) and no object-local state
    /// overriding its slots; `writable` also requires that the object is
    /// not a prototype (whose slot writes must invalidate dependents), which
    /// its shapes already prove: they come from store handlers, which no
    /// prototype shape receives, and a shape's state never changes.
    /// The compare reads input0's map word (`otter_gc::cell_map`), which no
    /// cell other than an object of one of these shapes holds; `cell_proved`
    /// marks input0 as already proved a heap cell on every path here,
    /// leaving one load and the compares.
    CheckShapes {
        shapes: SmallVec<[u32; 4]>,
        writable: bool,
        cell_proved: bool,
    },
    /// Eager deopt unless the int32 index input0 lies in `0..input1`, where
    /// input1 is a `Word` element count.
    CheckBounds,
    /// Signed difference between a counted loop's limit and first value.
    /// An inclusive limit also proves that the last increment fits Int32.
    CheckLoopTripCount {
        inclusive: bool,
    },
    /// Prove `first + offset` is in bounds on each of `trips` iterations
    /// and that the increment for the final backedge fits Int32.
    CheckLoopIndexRange {
        min_offset: i64,
        max_offset: i64,
    },
    /// Proves that cached typed-view bases still name live backing stores.
    CheckArrayBufferProtector,
    /// No inherited indexed property can intercept an ordinary Array addition.
    CheckArrayIndexProtector,
    /// Prove the source realm and both cached array iteration method identities.
    CheckArrayIteration(u32),
    /// Eager deopt unless input0 is a heap cell of this body type whose
    /// instance guards hold, whose storage kind is one of the two numeric
    /// kinds for numeric storage that may have holes. A typed view also
    /// produces its checked cached element base as a `Word`.
    CheckElements {
        receiver: otter_vm::jit::JitElementReceiver,
        guards: [Option<JitBodyGuard>; 2],
        holes: Option<JitHoleBitmap>,
        /// For a typed view: the byte offset of its cached element base,
        /// which must be non-null under a dominating buffer protector check.
        cached_base: Option<u32>,
    },
    /// The immutable count of a matching fixed typed view with a cached
    /// base, or all ones. This Word never contains a storage pointer.
    ProbeTypedView(TypedViewLayout),
    /// Eager deopt if the boxed element at `input0 + input1 * 8` is a hole.
    CheckElementPresent,
    /// The boxed element at `input0 + input1 * 8`; eager deopt if it is a
    /// hole, which only the committed prototype lookup may answer.
    LoadPresentElement {
        /// Require a canonical Int32 value and return its unboxed word.
        exact_int32: bool,
    },
    /// The boxed element at `input0 + input1 * 8` when the int32 `input1` is
    /// below the element count `input2` and the slot holds a value; for a
    /// hole or a non-negative index at or past the count, `undefined` while
    /// the array-index protector holds. A negative index or a set protector
    /// deopts eagerly. The receiver's element check proved a plain Array
    /// without exotic state ([`otter_vm::jit::JitElementAccess::reads_absent`]),
    /// so the realm element prototypes alone answer an absent index.
    LoadElementOrUndefined,
    /// Eager deopt if the hole bitmap of numeric storage with element base
    /// input0 marks index input1.
    CheckHoleyElementPresent(JitHoleBitmap),

    // ---- Memory ----
    /// Read input0's shape-owned field without exposing a movable storage
    /// address. `atom` names the property, which is the field's alias class.
    LoadOwnField {
        field: otter_vm::object::FieldLocation,
        atom: u32,
    },
    /// Read a purely numeric field under its defining summary proof.
    /// Double-only words decode directly; a mixed domain first tests Int32.
    /// Undefined and every non-number are excluded by that same owner proof.
    LoadNumberOwnField {
        double_only: bool,
        field: otter_vm::object::FieldLocation,
        atom: u32,
    },
    /// Tagged live named storage of actual Array input0; miss before effects.
    LoadArrayExpando(otter_vm::jit::JitArrayLayout),
    /// The UTF-16 code unit of string input0 at int32 index input1, as an
    /// int32. Both operands arrive in tagged homes. Sequential bodies and
    /// their slices read inline; a rope or surrogate pair completes through
    /// the collecting string probe. Other receivers or indices exit eagerly.
    StringCharCodeAt {
        code_point: bool,
        guard: StringIndexGuard,
    },
    /// The `length` of the primitive string input0 as an int32. Eager deopt
    /// unless input0 is a string.
    LoadStringLength,
    /// The shared Latin-1 string for the low 16 bits of an Int32, or an eager exit.
    StringFromCharCode,
    /// Fresh sequential Latin-1 string from two to four packed bytes.
    StringFromLatin1Packet(u8),
    /// One UTF-16 unit of a length-one string, or -1 for all other inputs.
    StringUnitOrSentinel,
    /// The own-property bag of the closure or native function input0 whose
    /// named lookup starts there: the bag exists, no `[[Prototype]]` override
    /// is installed and the default realm is active. Eager deopt otherwise.
    LoadFunctionBag,
    /// [`Self::LoadFunctionBag`] of a function the generation holds as a
    /// constant: its bag, read from the code-retained identity cell at this
    /// address, while the default realm is active. Eager deopt otherwise. A
    /// bag the function released since keeps its emptied shape, which the
    /// following shape guard refuses.
    LoadFunctionBagCell(u64),
    /// Store input1 into input0's shape-owned field; a separate node owns its barrier.
    /// `owners` pairs each admitted receiver shape with its selected record;
    /// it is empty when no arm observes.
    StoreOwnField {
        field: otter_vm::object::FieldLocation,
        atom: u32,
        owners: Box<[(u32, FieldStoreOwner)]>,
    },
    /// Encode Float64 input1 as a Value-valid Double word in input0's field.
    /// The numeric word is observed after publication; it never needs a pointer barrier.
    StoreDoubleOwnField {
        field: otter_vm::object::FieldLocation,
        atom: u32,
        owners: Box<[(u32, FieldStoreOwner)]>,
    },
    /// Read an ordinary own data slot from the live shape directory. No cache,
    /// allocation or JavaScript. Other receivers/descriptors deopt before the get.
    LoadShapedProperty {
        atom: u32,
    },
    /// Execute a proved original RegExp exec and project the Int32 sum of
    /// its captures' UTF-16 lengths, including group zero. The consumed array
    /// and strings never exist. Eagerly resume the original call on a miss.
    RegExpCaptureLengthSum,
    /// Length after a pristine RegExp replaces its matches with the empty
    /// string. Only the observed length and original RegExp effects remain.
    RegExpDeleteLength,
    /// Read a named property of input0 through the selected feedback programs
    /// at `byte_pc`. Indices refer to the original source programs in their
    /// order. The live receiver proof can discharge receiver guards and
    /// leaves holder and chain guards in place. Eager deopt when no
    /// selected program matches. `dictionary` marks a selection with a
    /// dictionary-mode receiver's key-table probe, which needs two more
    /// temporaries. A `string_prototype_atom` plan only reads data owned by the
    /// primitive String receiver's prototype; success proves its type.
    LoadNamedProperty {
        byte_pc: u32,
        programs: SmallVec<[u32; 4]>,
        receiver: NamedPropertyReceiver,
        dictionary: bool,
        string_prototype_atom: Option<u32>,
    },
    /// Store input1 into the named property of receiver input0 through the
    /// feedback programs of the store site at `byte_pc`: an existing
    /// writable slot, or an appended slot with the child shape published and
    /// its edge barriered. `owners` holds one selected record per source
    /// program, in program order. A live exact receiver proof proves the
    /// receiver an ordinary object of that shape: only the programs that
    /// guard it run, without that guard. Eager deopt when no program
    /// matches; the value's own barrier is a separate node. A `fresh`
    /// receiver was bump-allocated on this path with no call, collection or
    /// poll since, so no code can have given it a prototype role or made it
    /// non-extensible: neither is re-checked. Static plans select one source
    /// program's immutable geometry; a Double plan consumes Float64 input1,
    /// every other plan consumes its Value-valid tagged word. All guards leave
    /// before the source operation's first effect.
    StoreNamedProperty {
        plan: NamedStorePlan,
        byte_pc: u32,
        owners: Box<[FieldStoreOwner]>,
        receiver: NamedPropertyReceiver,
        fresh: bool,
        /// The one program is the source's proved program for
        /// the exact receiver shape, not one of the site's own.
        proved: bool,
    },
    /// Store input1 into the own data property receiver input0 keeps in an
    /// exotic body slot (a RegExp's `lastIndex`). Eager deopt unless input0
    /// is a cell of the slot's type whose guard holds; the value's own
    /// barrier is a separate node.
    StoreBodySlot(otter_vm::jit::JitBodySlot),
    /// `[[Get]]` of the named property at the load site `pc` from receiver
    /// input0 through the compiler's load routine: the site's IC slot
    /// handlers, the isolate's shared property action table under the slot's
    /// atom, else the committed source operation in the runtime. A `length`
    /// site first reads an ordinary array's or a string's length inline.
    LoadPropertyCached {
        pc: u32,
        length: bool,
    },
    /// `[[Set]]` of input1 as the named property of receiver input0 at the
    /// store site `pc` through the compiler's store routine: the site's IC
    /// slot handlers, an existing writable own slot or an addition proved by
    /// the independent store fact in the shared action table, else the
    /// committed source operation in the runtime. Every hit barriers the
    /// storage it selected.
    StorePropertyCached {
        pc: u32,
    },
    /// `[[Set]]` of input2 at key input1 of receiver input0 at the element
    /// store site `pc` as a generic keyed store: an in-bounds store into
    /// an Array's dense storage of whatever kind it has, a hole included
    /// while no indexed accessor exists and the array has no exotic state;
    /// a name key through the isolate's shared property table; else the
    /// committed source operation in the runtime, which also grows storage.
    StoreKeyedCached {
        pc: u32,
    },
    /// An entry Array has precisely the ordinary packed Int32 prefix of
    /// length input1, or existing empty storage for index zero. Indexed
    /// prototype effects would fail before the loop is entered.
    CheckPackedAppendEntry,
    /// Write at the proved end of a packed Int32 Array. Operands are array,
    /// index, scalar value and capacity hint.
    StorePackedAppend,
    /// `[[Get]]` of key input1 of receiver input0 at the element load site
    /// `pc` as a generic keyed load: an in-bounds element of an Array's
    /// dense storage of whatever kind it has, a name key through the
    /// isolate's shared property table, else the committed source operation
    /// in the runtime (holes, accessors, strings, typed arrays, proxies).
    LoadKeyedCached {
        pc: u32,
    },
    /// Exact Int32 Number from an in-range own data element. A shape,
    /// bounds or value miss exits before the computed property read.
    LoadOwnInt32Element,
    /// Stable dense Int32/Float64/Tagged storage kind of input0 over the
    /// unit-stride range starting at input1 for input2 iterations. The
    /// trip count is a signed Int32 or widened Word. Zero requests the
    /// ordinary element read.
    DenseInt32ReadMode,
    /// Whether the receiver, start, ownership and exact callable allow
    /// reuse for a final Array slice. The byte PC selects its traced cell.
    CanReuseArraySlice(u32),
    /// Slice a private packed Int32 array after proving the original callable
    /// and default species. Return the compacted receiver as the sole result.
    PrivateArraySlice,
    /// `input0.method(input1, ...)` of the realm's original builtin method
    /// the form names, whose identity a preceding check proved, with one
    /// input per argument the method reads: the method's complete semantics
    /// through its runtime entry, without a native call frame. May run code
    /// (a `lastIndex` or argument coercion, a non-pristine RegExp's
    /// protocol) and throw.
    BuiltinMethod(crate::intrinsic_calls::IntrinsicMethodForm),
    /// Tagged word at `[input0 + offset]` (input0 a `Word` base or a tagged
    /// cell address).
    LoadTaggedField(i32),
    /// Load a tagged lexical slot at this byte offset in context input0.
    LoadContextSlot(i32),
    /// Store tagged input1 into this byte offset in context input0.
    StoreContextSlot(i32),
    /// Generational write barrier for storing input1 into object input0.
    WriteBarrier,
    /// Barrier for the tagged value input2 just stored at index input1 of the
    /// ordinary-array element base input0: a young or marking-visible cell
    /// marks the slot dirty and remembers the slab.
    ElementWriteBarrier,
    /// Parent context of context input0.
    LoadContextParent,
    /// The context closure input0 closes over, or `undefined` for a bare
    /// function value.
    LoadClosureContext,
    /// The `length` of the Array input0 as an int32. Eager deopt when input0
    /// is not an Array or its length exceeds the int32 range. A physical
    /// body proof skips only the receiver check, never the length-range check.
    LoadArrayLength {
        array_proved: bool,
    },
    /// The `length` of the typed view input0 as an int32: its element count
    /// while it owns no named property, its storage is a fixed-length local
    /// buffer and no buffer was ever detached. Eager deopt otherwise, or when
    /// the count exceeds the int32 range.
    LoadTypedArrayLength,
    /// The live element count of a proved indexed receiver input0, as a
    /// `Word`.
    LoadElementsLength {
        byte: u32,
        width: JitGuardWidth,
    },
    /// Element base of a proved receiver input0, a word at `byte` of its body.
    LoadElementsBase {
        byte: u32,
    },
    /// Load the non-null cached base of a fixed TypedArray. Its detach
    /// protector is checked separately. The receiver kind is either already
    /// proved or checked by the view count supplied as input1.
    LoadTypedElementsBase {
        byte: u32,
        view_length: bool,
    },
    /// The element at `input0 + input1 << stride` in the element's
    /// representation: a tagged value (eager deopt on a hole), an int32, or a
    /// double. A `Uint32` element deopts eagerly above `i32::MAX`.
    LoadElement(JitElementRepr),
    /// A `Uint32` element as a double.
    LoadElementUint32ToFloat64,
    /// A numeric element of bitmap-backed storage, boxed on a present read.
    /// A hole reads `undefined` while the array-index protector holds and
    /// deopts otherwise.
    LoadHoleyNumericElement {
        element: JitElementRepr,
        holes: JitHoleBitmap,
    },
    /// Store input2 at `input0 + input1 << stride`: tagged into a boxed
    /// element, an int32's low bits into an integer element (clamped for
    /// `Uint8Clamped`, which also takes a double), a double into a floating
    /// element.
    StoreElement(JitElementRepr),
    /// Clear one integer element or 64 bytes on a checked fixed local view.
    /// Inputs are the base, first checked index and fuel. Ascending loops
    /// also supply the length and exclusive Int32 limit. The returned
    /// element count advances both the induction and poll countdown.
    ClearTypedStep {
        shift: u8,
        descending: bool,
    },
    /// Forward copy of one or sixteen bytes. The first four inputs hold
    /// both checked bases and lengths, or (within one view) the base, length,
    /// source index and destination index. The remaining inputs carry the loop
    /// index, limit, available fuel and already loaded first byte. The result
    /// advances every unit-step index and charges the poll by exactly that much.
    CopyUint8Step {
        within: bool,
    },

    /// On an already equal scalar pair, return a packed checked byte sum
    /// and iteration count for one byte, one vector or a four-vector run.
    /// Inputs are the fixed local base and length, the two element indices,
    /// the induction and limit, poll fuel and first byte.
    Uint8EqualSumStep,

    // ---- Calls ----
    /// Exact two boxed operands of a pure declared native leaf. A pre-effect
    /// miss eagerly resumes this CallWithThis with its evaluated inputs.
    /// The C call clobbers registers but cannot collect or reenter.
    NativeLeaf(otter_vm::native_abi::RuntimeStubId),
    /// A registry builtin's allocating entry on three tagged operand words
    /// (an `AllocValue3` probe): its result, or a resume of the call it
    /// reduced on a miss.
    NativeAllocLeaf(otter_vm::native_abi::RuntimeStubId),
    /// `[[Call]]` of input0 with `undefined` as receiver and the remaining
    /// inputs as arguments, through the JavaScript call ABI, or with
    /// `construct` its `[[Construct]]` with input0 as `new.target`. With a
    /// `plan`, a callee proved to be the plan's function is entered through
    /// its current generation; any other callee through the generic entry.
    /// Its actual return site names the source record while the callee runs.
    CallJs {
        pc: u32,
        plan: crate::call_linkage::CallPlan,
        construct: bool,
        /// A strict tail call owned by this physical activation. Called frames
        /// transfer their actual span; constructors still complete ordinarily.
        tail: bool,
        /// Input1 is the receiver; otherwise the receiver is `undefined`.
        receiver: bool,
        /// The receiver is proved an Object: the callee is entered past a
        /// sloppy body's receiver test.
        receiver_object: bool,
        /// For a construct of a proven base constructor: how the receiver
        /// is allocated before the constructor is entered, so its prologue
        /// does not prepare one in the runtime.
        allocation: Option<otter_vm::jit::JitReceiverAllocationPlan>,
    },
    /// `[[Call]]` of input0 with input1 as receiver and the activation's own
    /// actual arguments, as `callee.apply(this, arguments)` passes them over
    /// an `arguments` object the body never materializes. The remaining
    /// inputs are the current values of the mapped formals at the argument
    /// indices `bindings`, which replace the actuals they alias. With a
    /// `plan`, a callee proved to be the plan's function is entered through
    /// its current generation; any other callee through the generic entry.
    CallForward {
        pc: u32,
        plan: crate::call_linkage::CallPlan,
        bindings: Box<[u16]>,
        /// Leading actuals left out: a rest parameter's list forwards the
        /// actuals past its formals. A forward with bindings skips none.
        skip: u16,
    },
    /// `[[Call]]` of input0 with input1 as receiver and the elements of
    /// input2 as actual arguments, as the realm's `Reflect.apply` passes
    /// them: input2 must be a plain dense Array of at most
    /// [`APPLY_ARRAY_MAX`] present elements in tagged or packed numeric
    /// storage, else the node deopts before any effect.
    CallApplyArray {
        pc: u32,
    },
    /// Eager deopt unless the callee of the call site at this byte PC is
    /// `%Function.prototype.call%`: input0 itself for an explicit-receiver
    /// call, or the `call` a method call reads from its closure receiver
    /// input0 through the pinned `%Function.prototype%`.
    CheckFunctionPrototypeCall(u32),
    /// Eager deopt unless input0 is a receiver of the guarded builtin method
    /// call at this byte PC and the method its pinned prototype holds is
    /// still that builtin: the receiver's body kind, the prototype's layout
    /// and the slot's native.
    CheckGuardedMethod(u32),
    /// Eager deopt unless input0 is the native function whose external
    /// reference index is the immediate.
    CheckNative(u32, DeoptReason),
    /// Eager deopt once the activation has materialized its arguments
    /// object: its actual arguments are then that object's elements.
    CheckArgumentsElided,
    /// Debit a deferred call site before evaluating its source operation.
    CountInlineCall,
    /// Eager deopt unless input0 is a symbol whose hidden-class atom is the
    /// immediate: the one key an element site's named programs serve.
    CheckSymbolAtom(u32),
    /// Eager deopt unless input0's tagged bits are the immediate: the int32
    /// index an element site's named programs serve.
    CheckTaggedBits(u64),
    /// Require the canonical tagged value true or false.
    CheckBoolean,
    /// Parse an evaluated argument to the proved builtin parseInt at radix 10.
    /// Short sequential Latin-1 strings and Int32 direct inputs stay native.
    ParseDecimalInt,
    /// Guard the exact bits of a Float64 value at a speculative loop entry.
    CheckFloat64Bits(u64),
    /// Eager deopt unless the native stack keeps [`TAIL_CALL_STACK_RESERVE`]
    /// bytes above its limit: a strict tail call then runs as an ordinary
    /// call, and past it the baseline replaces the frame.
    CheckStackHeadroom,
    /// The physical activation's actual argument count, an int32: the
    /// elided `arguments.length`.
    LoadArgumentCount,
    /// The physical activation's actual argument at int32 input0: the
    /// elided `arguments[i]`. Eager deopt once an arguments object exists
    /// or out of range, where the interpreter's ordinary `[[Get]]` applies.
    LoadActualArgument,
    /// The inlined body's actual argument at int32 input0 among the
    /// `count` inputs after it: the elided `arguments[i]` of a spliced
    /// call. Eager deopt out of range.
    SelectArgument {
        count: u8,
    },
    /// Eager deopt unless input0 is the function `function_id`: its
    /// function-id immediate, or a closure of it that needs no runtime setup.
    /// `cell`, when not zero, holds the last value proved here, which a
    /// repeated callee matches with one compare.
    CheckFunction {
        function_id: u32,
        cell: u64,
    },
    /// The constructor body of the class wrapper input0: `new C(...)`
    /// enters it with `C` as new.target. Eager deopt unless input0 is a
    /// class wrapper.
    LoadClassConstructor,
    /// Eager deopt unless input0 is the value the identity cell at this
    /// address holds; the collector keeps the cell's value current.
    CheckCellValue(u64),
    /// The value the code-retained identity cell at this address holds; the
    /// collector keeps the cell's value current.
    LoadCellValue(u64),
    /// Every closure of this source has the one context baked by the VM.
    CheckClosureContext(u32),
    /// The builder's proof that this slot of the context whose watch has this
    /// identity still holds the value the generation read as a constant. The
    /// generation subscribes to the slot; [`super::dependency_checks`] turns
    /// the node into a [`Kind::CheckDependencies`] or removes it before
    /// allocation.
    CheckContextSlot {
        watch: u32,
        slot: u16,
    },
    /// A store just wrote this slot of context input0: when the context's
    /// watch covers the slot, fire the slot's subscribers through the VM.
    NoteContextWrite(u16),
    /// Eager deopt when input0 is the hole of a binding still in its
    /// temporal dead zone.
    CheckNotHole,
    /// `input0 instanceof input1`: inline direct receiver-shape proof,
    /// shared ordinary prototype walk and committed runtime fallback.
    Instanceof,
    /// Append `input1` to Array `input0` with `%Array.prototype.push%`.
    /// A byte PC names the method lookup proof. Without one, an earlier
    /// check proved the already loaded callable. An append to tagged or
    /// absent storage of an Array whose dense prefix is its whole length
    /// inline, growing full storage into a nursery slab, any other dense
    /// state through the VM's allocating push. Eager deopt unless the
    /// receiver has ordinary indexed semantics and the array-index protector
    /// holds, or when the VM's push refuses the receiver's state.
    ArrayPush(Option<u32>),
    /// Append immutable code units from a counted String loop. Operands are
    /// the Array, first evaluated Int32 unit, index, bound and String. The
    /// indexed form has a proved private packed prefix; the push form proves
    /// ordinary indexed semantics at the operation. Returns the steps taken.
    ArrayAppendCodeUnits {
        indexed: bool,
    },
    /// A guarded Array push of several values through one dense reservation.
    /// The native fit publishes the whole initialized prefix at once; the
    /// collecting path uses the original evaluated span.
    ArrayPushMany(u32),
    /// `input0.pop()` at the guarded method call at this byte PC, whose
    /// callee is `%Array.prototype.pop%`: removal of a present tagged last
    /// element inline, any other present dense last element through the
    /// VM's pop leaf. Eager deopt unless the receiver is an Array that reads
    /// the builtin from its pinned prototype, or when the leaf refuses.
    ArrayPop(u32),
    /// The method the guarded method call at this byte PC reads from
    /// receiver input0: its proved shape, prototype chain and holder slot.
    /// Eager deopt when the receiver does not match. A proved receiver's
    /// method read from its code-retained cell takes no input; its exit is
    /// the dependency test a fact-breaking node before it requires.
    LoadGuardedMethod {
        byte_pc: u32,
        /// The site's method target whose guard and slot this load uses.
        target: u8,
        /// The receiver is already proved an ordinary object of the
        /// target's shape.
        receiver_proved: bool,
        /// The method is read from a code-retained cell the target's chain
        /// proof fixes, not from the holder's slot.
        cell_read: bool,
    },
    /// The compressed shape of input0 when it is an ordinary object that
    /// looks its properties up through its shape; zero otherwise.
    LoadReceiverShape,
    /// `ToNumber` of the tagged boolean input0 as an int32: 1 or 0.
    BooleanToInt32,
    /// The baseline operation for the bytecode instruction at `pc`, run on
    /// the frame window: input `i` is stored to window register
    /// `registers[i]` first, and the instruction's written registers are read
    /// back by `LoadWindow` nodes after it.
    Generic {
        pc: u32,
        registers: Box<[u16]>,
    },

    // ---- Back-edge countdown ----
    /// The shared back-edge countdown cell's value, as a `Word`.
    LoadBackedgeFuel,
    /// Input0 minus one, or minus the Int32 copy step in input1.
    DecrementBackedgeFuel,
    /// Write the `Word` countdown input0 back to the shared cell.
    StoreBackedgeFuel,

    // ---- Control ----
    Jump(BlockId),
    /// Back edge to a loop header; carries the interrupt poll. With an
    /// input, the loop's back-edge countdown is that `Word` register, which
    /// the poll tests; otherwise the poll counts in the shared cell.
    JumpLoop(BlockId),
    Branch {
        kind: BranchKind,
        if_true: BlockId,
        if_false: BlockId,
    },
    /// Return input0 to the caller.
    Return,
    /// Unconditional eager deopt.
    Deopt(DeoptReason),
    /// The builder's proof, after an operation that may have run code, that
    /// every one of these shapes still has each object it ever had. The
    /// generation subscribes to their stability;
    /// [`super::dependency_checks`] turns the node into a
    /// [`Kind::CheckDependencies`] or removes it before allocation.
    CheckStableShapes(SmallVec<[u32; 4]>),
    /// Eager deopt when the generation's dependency flag is set: a shape fact
    /// it subscribed to has changed since installation.
    CheckDependencies,
}

/// What a node may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Properties {
    /// Clobbers every allocatable register (a full call).
    pub(crate) call: bool,
    pub(crate) eager_deopt: bool,
    pub(crate) lazy_deopt: bool,
    pub(crate) can_throw: bool,
    /// Writes heap state another node may read.
    pub(crate) writes: bool,
    /// Must stay even when its value is unused.
    pub(crate) effectful: bool,
    /// Not a call, but its slow path enters the runtime, which may collect:
    /// exact-live registers are preserved through canonical homes and the
    /// safepoint roots the initialized tagged region.
    pub(crate) may_collect: bool,
    /// It may run JavaScript (a call, or a slow path that reenters through a
    /// stub declaring [`otter_vm::native_abi::RuntimeStubEffects::MAY_REENTER_JS`]):
    /// accessors, proxies and coercions can change any object's shape,
    /// prototype state or fields. A collecting node without it only
    /// allocates and collects, which moves cells but changes no
    /// JavaScript-visible state.
    pub(crate) runs_js: bool,
}

/// Where the allocator must put one input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputPolicy {
    /// Any general or floating-point register matching the input's repr.
    Register,
    /// Register, spill slot, or constant.
    Any,
    /// The value's canonical representation-specific home, or a rematerialized
    /// constant. Bulk consumers do not reserve an input register per value.
    Home,
    /// A constant stays one, for the instruction to encode; any other value
    /// is in a register.
    RegisterOrConstant,
    /// Only nonnegative Int32 constants up to this inclusive limit may
    /// stay immediate. A zero limit permits just the zero register.
    RegisterOrUnsigned(u16),
    /// This general register.
    FixedGp(u8),
    /// Encode a constant directly; otherwise use this general register.
    /// A constant does not reserve or displace the named register.
    FixedGpOrConstant(u8),
}

/// Where the allocator must put the result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResultPolicy {
    None,
    Register,
    FixedGp(u8),
}

/// Register-allocation contract of one node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Constraints {
    pub(crate) inputs: SmallVec<[InputPolicy; 4]>,
    pub(crate) result: ResultPolicy,
    pub(crate) gp_temps: u8,
    pub(crate) fp_temps: u8,
    /// Implicit writes by the operation, reserved and evicted before inputs
    /// are assigned. A fixed result may occupy one of these registers only
    /// after the operation's guards have consumed the preserved inputs.
    pub(crate) fixed_gp_clobbers: SmallVec<[u8; 2]>,
}

impl Kind {
    /// Whether the node's tagged result is always `true` or `false`.
    pub(crate) fn produces_boolean(&self) -> bool {
        matches!(
            self,
            Self::Int32Compare(_)
                | Self::PrimitiveCompare(_)
                | Self::Float64Compare(_)
                | Self::StrictEqual { .. }
                | Self::StringEqualsLiteral { .. }
                | Self::NumberTest(_)
                | Self::IsArray
                | Self::LooseEqual { .. }
                | Self::NullishEqual { .. }
                | Self::ToBoolean
                | Self::LogicalNot
                | Self::TestTypeOf { .. }
                | Self::Instanceof
                | Self::BuiltinMethod(crate::intrinsic_calls::IntrinsicMethodForm::RegExpTest)
        )
    }

    /// The original `RegExp.prototype.exec` returns a fresh Array on a
    /// successful match and `null` on failure. Its committed entry has
    /// the same result contract after any observable coercion.
    pub(crate) fn produces_array_or_null(&self) -> bool {
        matches!(
            self,
            Self::BuiltinMethod(crate::intrinsic_calls::IntrinsicMethodForm::RegExpExec)
        )
    }

    pub(crate) fn is_constant(&self) -> bool {
        matches!(
            self,
            Self::ConstTagged(_) | Self::ConstInt32(_) | Self::ConstFloat64(_)
        )
    }

    /// A reconstruction-only value whose fields must be rewritten along
    /// with ordinary graph uses when a definition is replaced.
    pub(super) fn is_virtual_recipe(&self) -> bool {
        matches!(
            self,
            Self::VirtualObject { .. }
                | Self::VirtualClosure { .. }
                | Self::VirtualArray
                | Self::VirtualRestArray(_)
        )
    }

    pub(crate) fn properties(&self) -> Properties {
        let eager = Properties {
            eager_deopt: true,
            ..Properties::default()
        };
        let pure = Properties::default();
        match self {
            Self::Int32WithShift { op, .. } => {
                if op.checked() {
                    eager
                } else {
                    pure
                }
            }
            Self::ConstTagged(_)
            | Self::ConstInt32(_)
            | Self::ConstFloat64(_)
            | Self::VirtualObject { .. }
            | Self::VirtualClosure { .. }
            | Self::VirtualArray
            | Self::VirtualRestArray(_)
            | Self::InitialRegister(_)
            | Self::LoadNewTarget
            | Self::LoadClosure
            | Self::LoadArgumentCount
            | Self::LoadLiteral { .. }
            | Self::LoadCellValue(_)
            | Self::LoadWindow(_)
            | Self::Phi
            | Self::Select(_)
            | Self::AllocationProjection(_)
            | Self::DecrementBackedgeFuel
            | Self::Int32AddWrapping
            | Self::Int32SubWrapping
            | Self::Int32MulWrapping
            | Self::Int32LoopStep { .. }
            | Self::Int32MultiplyAccumulate { .. }
            | Self::ArrayCharCodeSpan
            | Self::Uint8EqualSumStep
            | Self::DenseInt32ReadMode
            | Self::CanReuseArraySlice(_)
            | Self::StringLengthOrSentinel
            | Self::Int32BitAnd
            | Self::Int32BitOr
            | Self::Int32BitXor
            | Self::TaggedInt32Bit { .. }
            | Self::Int32BitNot
            | Self::Int32ShiftLeft
            | Self::Int32ShiftRight
            | Self::Int32ShiftRightLogicalWrapping
            | Self::Uint32ShiftRightToFloat64
            | Self::Int32Compare(_)
            | Self::Float64Add
            | Self::Float64Sub
            | Self::Float64Mul
            | Self::Float64Div
            | Self::Float64Negate
            | Self::Float64Compare(_)
            | Self::Int32ToTagged
            | Self::Float64ToTagged
            | Self::Int32ToFloat64
            | Self::TruncateFloat64ToInt32
            | Self::StrictEqual { .. }
            | Self::StringEqualsLiteral { .. }
            | Self::NumberTest(_)
            | Self::NullishEqual { .. }
            | Self::ToBoolean
            | Self::LogicalNot
            | Self::TestTypeOf { .. }
            | Self::LoadOwnField { .. }
            | Self::LoadNumberOwnField { .. }
            | Self::LoadTaggedField(_)
            | Self::LoadContextSlot(_)
            | Self::TypeOfCode
            | Self::StringUnitOrSentinel
            | Self::LoadContextParent
            | Self::LoadClosureContext
            | Self::LoadElementsLength { .. }
            | Self::LoadElementsBase { .. }
            | Self::ProbeTypedView(_)
            | Self::LoadReceiverShape
            | Self::BooleanToInt32
            | Self::LoadElementUint32ToFloat64 => pure,
            Self::TypeOfName | Self::LoadTypedElementsBase { .. } => eager,
            Self::LoadElement(element) => {
                if matches!(element, JitElementRepr::Boxed | JitElementRepr::Uint32) {
                    eager
                } else {
                    pure
                }
            }
            Self::Float64Mod | Self::Float64Math(_) => pure,
            Self::Int32Add
            | Self::Int32Sub
            | Self::Int32Mul
            | Self::Int32MulIdentifyZeros
            | Self::Int32Div
            | Self::Int32Mod
            | Self::Int32Negate
            | Self::Int32ShiftRightLogical
            | Self::CheckedNumberToInt32
            | Self::CheckedTaggedToFloat64
            | Self::CheckedFloat64ToInt32
            | Self::CheckedTaggedToIndex
            | Self::CheckedFloat64ToIndex
            | Self::CheckNumber
            | Self::CheckString
            | Self::IsArray
            | Self::CheckNotNullish { .. }
            | Self::CheckShapes { .. }
            | Self::CheckBounds
            | Self::CheckLoopTripCount { .. }
            | Self::CheckLoopIndexRange { .. }
            | Self::LoadOwnInt32Element
            | Self::CheckArrayBufferProtector
            | Self::CheckArrayIteration(_)
            | Self::CheckArrayIndexProtector
            | Self::CheckPackedAppendEntry
            | Self::CheckFunctionPrototypeCall(_)
            | Self::CheckGuardedMethod(_)
            | Self::CheckNative(..)
            | Self::CheckArgumentsElided
            | Self::CheckStackHeadroom
            | Self::LoadActualArgument
            | Self::SelectArgument { .. }
            | Self::CheckFunction { .. }
            | Self::LoadClassConstructor
            | Self::CheckCellValue(_)
            | Self::CheckSymbolAtom(_)
            | Self::CheckTaggedBits(_)
            | Self::CheckBoolean
            | Self::CheckFloat64Bits(_)
            | Self::CheckNotHole
            | Self::LoadGuardedMethod { .. }
            | Self::LoadShapedProperty { .. }
            | Self::LoadNamedProperty { .. }
            | Self::CheckElements { .. }
            | Self::CheckElementPresent
            | Self::LoadPresentElement { .. }
            | Self::LoadElementOrUndefined
            | Self::CheckHoleyElementPresent(_)
            | Self::LoadHoleyNumericElement { .. }
            | Self::LoadArrayLength { .. }
            | Self::LoadTypedArrayLength
            | Self::ParseDecimalInt
            | Self::StringFromCharCode
            | Self::LoadStringLength => eager,
            // A derived constructor changes its physical this binding at
            // super(); lexical capture must read the current binding here.
            Self::LoadThis => Properties {
                effectful: true,
                ..Properties::default()
            },
            Self::CountInlineCall => Properties {
                effectful: true,
                ..Properties::default()
            },
            Self::LoadArrayExpando(_) | Self::LoadFunctionBag | Self::LoadFunctionBagCell(_) => {
                Properties {
                    eager_deopt: true,
                    effectful: true,
                    ..Properties::default()
                }
            }
            Self::LoadGlobalThis => eager,
            Self::LoadGlobalBinding(_) => Properties {
                eager_deopt: true,
                effectful: true,
                ..Properties::default()
            },
            Self::PrimitiveCompare(_) => eager,
            Self::PrivateArraySlice => Properties {
                effectful: true,
                writes: true,
                ..Properties::default()
            },
            Self::AllocationGroup(_)
            | Self::PrimitiveAdd { .. }
            | Self::AppendArrayCharCodes
            | Self::NumberToString
            | Self::NativeAllocLeaf(_)
            | Self::StringCharCodeAt { .. }
            | Self::StorePackedAppend
            | Self::StringFromLatin1Packet(_)
            | Self::BigIntBinary(_)
            | Self::NativeNewContext(_)
            | Self::CopyContext
            | Self::NewClosure
            | Self::NewArrayWithLength
            | Self::NewRestArray(_)
            | Self::NewReceiver(_) => Properties {
                eager_deopt: true,
                writes: true,
                effectful: true,
                may_collect: true,
                ..Properties::default()
            },
            Self::CheckReceiverPlan(_) => Properties {
                eager_deopt: true,
                effectful: true,
                ..Properties::default()
            },
            // The committed store completing a proved append is the cached
            // store's own operation.
            Self::StoreNamedProperty {
                plan: NamedStorePlan::GrowingPrograms,
                ..
            } => Properties {
                eager_deopt: true,
                can_throw: true,
                writes: true,
                effectful: true,
                may_collect: true,
                runs_js: true,
                ..Properties::default()
            },
            Self::StoreNamedProperty { .. } | Self::StoreBodySlot(_) => Properties {
                eager_deopt: true,
                writes: true,
                effectful: true,
                ..Properties::default()
            },
            Self::RegExpCaptureLengthSum | Self::RegExpDeleteLength => Properties {
                eager_deopt: true,
                writes: true,
                effectful: true,
                may_collect: true,
                ..Properties::default()
            },
            // An allocation whose collecting miss can throw only the
            // out-of-memory RangeError.
            Self::NewObject
            | Self::NewNullPrototypeObject
            | Self::NewArrayEmpty
            | Self::NewRegExp(_)
            | Self::NewObjectLiteral { .. }
            | Self::NewArrayLiteral => Properties {
                eager_deopt: true,
                can_throw: true,
                writes: true,
                effectful: true,
                may_collect: true,
                ..Properties::default()
            },
            Self::LoadPropertyCached { .. }
            | Self::StorePropertyCached { .. }
            | Self::StoreKeyedCached { .. }
            | Self::LoadKeyedCached { .. }
            | Self::BuiltinMethod(_)
            | Self::Instanceof => Properties {
                eager_deopt: true,
                can_throw: true,
                writes: true,
                effectful: true,
                may_collect: true,
                runs_js: true,
                ..Properties::default()
            },
            // Every receiver state the inline paths and the VM's push and
            // pop entries refuse leaves before any effect; neither entry
            // runs JavaScript, and only the push allocates.
            Self::ArrayPush(_) | Self::ArrayAppendCodeUnits { .. } => Properties {
                eager_deopt: true,
                writes: true,
                effectful: true,
                may_collect: true,
                ..Properties::default()
            },
            Self::ArrayPushMany(_) => Properties {
                eager_deopt: true,
                can_throw: true,
                writes: true,
                effectful: true,
                may_collect: true,
                ..Properties::default()
            },
            Self::ArrayPop(_) => Properties {
                eager_deopt: true,
                writes: true,
                effectful: true,
                ..Properties::default()
            },
            // A pair that would convert leaves through the eager deopt.
            Self::LooseEqual { .. } => eager,
            Self::StoreOwnField { .. }
            | Self::StoreDoubleOwnField { .. }
            | Self::StoreContextSlot(_)
            | Self::StoreElement(_)
            | Self::ClearTypedStep { .. }
            | Self::CopyUint8Step { .. }
            | Self::WriteBarrier
            | Self::ElementWriteBarrier
            | Self::NoteContextWrite(_) => Properties {
                writes: true,
                effectful: true,
                ..Properties::default()
            },
            Self::NativeLeaf(_) => Properties {
                call: true,
                eager_deopt: true,
                effectful: true,
                ..Properties::default()
            },
            Self::CallJs { .. }
            | Self::CallForward { .. }
            | Self::CallApplyArray { .. }
            | Self::Generic { .. } => Properties {
                call: true,
                eager_deopt: true,
                lazy_deopt: true,
                can_throw: true,
                writes: true,
                effectful: true,
                may_collect: false,
                runs_js: true,
            },
            Self::Jump(_) | Self::JumpLoop(_) | Self::Branch { .. } | Self::Return => Properties {
                effectful: true,
                ..Properties::default()
            },
            Self::LoadBackedgeFuel | Self::StoreBackedgeFuel => Properties {
                effectful: true,
                ..Properties::default()
            },
            Self::Deopt(_)
            | Self::CheckStableShapes(_)
            | Self::CheckFieldTypes(_)
            | Self::CheckClosureContext(_)
            | Self::CheckContextSlot { .. }
            | Self::CheckDependencies => Properties {
                eager_deopt: true,
                effectful: true,
                ..Properties::default()
            },
        }
    }

    /// Every runtime stub this node's code may call, on either target: its
    /// inline slow paths, the deferred code it queues and the shared routines
    /// it branches to. Deopt and exception exits are not slow paths: they
    /// leave the node and never return to the code after it. A
    /// [`Self::Generic`] node runs the baseline sequence of its instruction,
    /// which may call any stub.
    ///
    /// [`Properties`] follow from these: a node whose stubs may reenter
    /// JavaScript runs JavaScript, and one whose stubs may allocate or collect
    /// collects; both emitters check in debug builds that every stub they
    /// call for a node is listed here.
    pub(crate) fn slow_path_stubs(&self) -> &'static [otter_vm::native_abi::RuntimeStubDescriptor] {
        use otter_vm::native_abi as abi;
        match self {
            Self::NoteContextWrite(_) => &[abi::STUB_CONTEXT_SLOT_WRITTEN],
            Self::TypeOfCode => &[abi::STUB_TYPEOF_KIND_LEAF],
            Self::TestTypeOf { .. } | Self::NullishEqual { .. } => &[abi::STUB_TYPEOF_TEST_LEAF],
            Self::ToBoolean | Self::LogicalNot => &[abi::STUB_TO_BOOLEAN_LEAF],
            Self::Branch {
                kind: BranchKind::Truthy,
                ..
            } => &[abi::STUB_TO_BOOLEAN_LEAF],
            Self::Float64Mod => &[abi::STUB_NUMBER_REM_F64_LEAF],
            Self::Float64Math(_) => &[abi::STUB_MATH_F64_LEAF],
            Self::TruncateFloat64ToInt32 => &[abi::STUB_NUMBER_TO_INT32_F64_LEAF],
            Self::StrictEqual { .. } | Self::StringEqualsLiteral { .. } => {
                &[abi::STUB_STRICT_EQ_LEAF]
            }
            Self::LooseEqual { .. } => &[abi::STUB_STRICT_EQ_LEAF],
            Self::PrimitiveCompare(_) => &[abi::STUB_PRIMITIVE_STRING_ORDER],
            Self::StoreOwnField { .. } | Self::StoreDoubleOwnField { .. } => {
                &[abi::STUB_FIELD_TYPE_OBSERVE]
            }
            Self::StoreNamedProperty {
                plan: NamedStorePlan::GrowingPrograms,
                ..
            } => &[
                abi::STUB_FIELD_TYPE_OBSERVE,
                abi::STUB_SHAPE_LEFT,
                abi::STUB_WRITE_BARRIER,
                abi::STUB_JIT_STORE_PROPERTY,
            ],
            Self::StoreNamedProperty { .. } => &[
                abi::STUB_FIELD_TYPE_OBSERVE,
                abi::STUB_SHAPE_LEFT,
                abi::STUB_WRITE_BARRIER,
            ],
            Self::WriteBarrier => &[abi::STUB_WRITE_BARRIER],
            Self::ElementWriteBarrier => &[abi::STUB_ELEMENT_WRITE_BARRIER],
            Self::LoadPropertyCached { .. } => &[abi::STUB_JIT_LOAD_PROPERTY],
            Self::StorePropertyCached { .. } => &[
                abi::STUB_JIT_STORE_PROPERTY,
                abi::STUB_FIELD_TYPE_OBSERVE,
                abi::STUB_WRITE_BARRIER,
            ],
            Self::LoadKeyedCached { .. } => &[
                abi::STUB_JIT_LOAD_ELEMENT,
                abi::STUB_STRING_KEY_ATOM_LEAF,
                abi::STUB_KEYED_NAMED_LOAD_LEAF,
            ],
            Self::StoreKeyedCached { .. } => &[
                abi::STUB_JIT_STORE_ELEMENT,
                abi::STUB_ARRAY_PUSH_LEAF,
                abi::STUB_ARRAY_PUSH_ALLOC,
                abi::STUB_ELEMENT_WRITE_BARRIER,
                abi::STUB_STRING_KEY_ATOM_LEAF,
                abi::STUB_DICTIONARY_STRING_STORE_LEAF,
                abi::STUB_FIELD_TYPE_OBSERVE,
                abi::STUB_WRITE_BARRIER,
            ],
            Self::RegExpCaptureLengthSum => &[
                abi::STUB_REGEXP_CAPTURE_LENGTH_SUM,
                abi::STUB_REGEXP_CAPTURE_LENGTH_SUM_ALLOC,
            ],
            Self::RegExpDeleteLength => &[
                abi::STUB_REGEXP_DELETE_LENGTH,
                abi::STUB_REGEXP_DELETE_LENGTH_ALLOC,
            ],
            Self::BuiltinMethod(form) => {
                use crate::intrinsic_calls::IntrinsicMethodForm as Form;
                match form {
                    Form::ArraySpliceDiscard { .. } => &[abi::STUB_JIT_ARRAY_SPLICE_DISCARD],
                    Form::RegExpExec => &[abi::STUB_REGEXP_EXEC_LEAF, abi::STUB_JIT_REGEXP_EXEC],
                    Form::RegExpTest => &[abi::STUB_REGEXP_TEST_LEAF, abi::STUB_JIT_REGEXP_TEST],
                    Form::StringReplace
                    | Form::StringSplit
                    | Form::StringMatch
                    | Form::StringSearch => &[abi::STUB_JIT_STRING_METHOD],
                }
            }
            Self::Instanceof => &[
                abi::STUB_INSTANCEOF_LEAF,
                abi::STUB_JIT_OBJECT_PROTOCOL_VALUE,
            ],
            Self::ArrayPush(_) => &[
                abi::STUB_ARRAY_PUSH_ALLOC,
                abi::STUB_ELEMENT_WRITE_BARRIER,
                abi::STUB_WRITE_BARRIER,
            ],
            Self::ArrayAppendCodeUnits { .. } => &[abi::STUB_ARRAY_APPEND_CODE_UNITS],
            Self::ParseDecimalInt => &[abi::STUB_PARSE_INT_LEAF],
            Self::ArrayPop(_) => &[abi::STUB_ARRAY_POP_LEAF],
            Self::ArrayPushMany(_) => &[abi::STUB_JIT_ARRAY_PUSH_MANY],
            Self::NewObject => &[abi::STUB_JIT_NEW_OBJECT],
            Self::NewNullPrototypeObject => &[abi::STUB_JIT_NEW_NULL_PROTOTYPE_OBJECT],
            Self::NewArrayEmpty | Self::NewArrayLiteral => &[abi::STUB_JIT_NEW_ARRAY],
            Self::NewRegExp(_) => &[abi::STUB_JIT_REGEXP_LITERAL],
            Self::NewObjectLiteral { .. } => &[
                abi::STUB_JIT_NEW_OBJECT_LITERAL,
                abi::STUB_FIELD_TYPE_OBSERVE,
            ],
            Self::AllocationGroup(_) | Self::NewReceiver(_) => &[abi::STUB_ALLOC_GROUP_ENSURE],
            Self::NativeNewContext(_) => &[abi::STUB_CREATE_CONTEXT_ALLOC],
            Self::CopyContext => &[abi::STUB_COPY_CONTEXT_ALLOC],
            Self::NewClosure => &[abi::STUB_JIT_MAKE_FN, abi::STUB_JIT_MAKE_CLOSURE],
            Self::NewArrayWithLength => &[abi::STUB_ARRAY_CONSTRUCT_ALLOC],
            Self::NewRestArray(_) => &[abi::STUB_REST_ARRAY_ALLOC],
            Self::AppendArrayCharCodes => &[
                abi::STUB_STRING_ARRAY_SPAN_ALLOC,
                abi::STUB_STRING_CONCAT_ALLOC,
            ],
            Self::PrimitiveAdd { .. } => &[abi::STUB_STRING_CONCAT_ALLOC, abi::STUB_WRITE_BARRIER],
            Self::NumberToString => &[abi::STUB_NUMBER_TO_STRING_ALLOC],
            Self::StringCharCodeAt { .. } => &[abi::STUB_STRING_CODE_AT_ALLOC],
            Self::StorePackedAppend => &[abi::STUB_ARRAY_PUSH_ALLOC],
            Self::StringFromLatin1Packet(_) => &[abi::STUB_STRING_LATIN1_PACKET_ALLOC],
            Self::BigIntBinary(_) => &[abi::STUB_BIGINT_BINARY_ALLOC],
            Self::CallJs { tail: true, .. } => &[
                abi::STUB_JIT_CALL,
                abi::STUB_JIT_CALL_GENERIC,
                abi::STUB_JIT_CALL_NATIVE,
                abi::STUB_JIT_STAGE_TAIL_CALL,
            ],
            Self::CallJs { tail: false, .. }
            | Self::CallForward { .. }
            | Self::CallApplyArray { .. } => &[
                abi::STUB_JIT_CALL,
                abi::STUB_JIT_CALL_GENERIC,
                abi::STUB_JIT_CALL_NATIVE,
            ],
            Self::NativeLeaf(stub) | Self::NativeAllocLeaf(stub) => stub
                .checked_sub(1)
                .and_then(|index| abi::RUNTIME_STUB_DESCRIPTORS.get(index as usize))
                .map_or(&[], std::slice::from_ref),
            Self::JumpLoop(_) => &[abi::STUB_JIT_BACKEDGE_POLL],
            Self::Generic { .. } => abi::RUNTIME_STUB_DESCRIPTORS,
            _ => &[],
        }
    }

    /// Debug builds: panic unless every runtime stub id in `called`, the
    /// stubs this node's code was just emitted to call, is one of its
    /// [`Self::slow_path_stubs`].
    #[cfg(debug_assertions)]
    pub(crate) fn audit_stub_calls(&self, called: &[u32]) {
        let declared = self.slow_path_stubs();
        for &id in called {
            assert!(
                declared.iter().any(|stub| stub.id == id),
                "{self:?} calls runtime stub {} missing from its slow_path_stubs",
                otter_vm::native_abi::runtime_stub_name(id),
            );
        }
    }

    /// The allocation contract for a node with `input_count` inputs.
    pub(crate) fn constraints(
        &self,
        input_count: usize,
        target: &super::registers::RegisterContract,
    ) -> Constraints {
        use InputPolicy::{Any, FixedGp, FixedGpOrConstant, Register, RegisterOrConstant};
        let index = target
            .element_index_limit
            .map_or(Register, InputPolicy::RegisterOrUnsigned);
        let registers =
            |count: usize| -> SmallVec<[InputPolicy; 4]> { (0..count).map(|_| Register).collect() };
        let simple = |inputs: usize, result: ResultPolicy| Constraints {
            inputs: registers(inputs),
            result,
            gp_temps: 0,
            fp_temps: 0,
            fixed_gp_clobbers: SmallVec::new(),
        };
        match self {
            Self::ConstTagged(_)
            | Self::ConstInt32(_)
            | Self::ConstFloat64(_)
            | Self::Phi
            | Self::VirtualObject { .. }
            | Self::VirtualClosure { .. }
            | Self::VirtualArray
            | Self::VirtualRestArray(_) => Constraints {
                inputs: (0..input_count).map(|_| Any).collect(),
                result: ResultPolicy::Register,
                gp_temps: 0,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::ArrayCharCodeSpan => Constraints {
                inputs: registers(3),
                result: ResultPolicy::Register,
                gp_temps: 1,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::AppendArrayCharCodes => Constraints {
                inputs: [
                    InputPolicy::Home,
                    InputPolicy::Home,
                    Register,
                    InputPolicy::Home,
                    Register,
                ]
                .into_iter()
                .collect(),
                result: ResultPolicy::Register,
                gp_temps: 4,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::PrimitiveAdd { input_strings } => Constraints {
                inputs: (0..input_count)
                    .map(|index| {
                        if index < 2 {
                            InputPolicy::Any
                        } else {
                            Register
                        }
                    })
                    .collect(),
                result: ResultPolicy::Register,
                gp_temps: 4,
                fp_temps: u8::from(!input_strings[0] && !input_strings[1]),
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::NumberToString => Constraints {
                inputs: (0..input_count).map(|_| InputPolicy::Home).collect(),
                result: ResultPolicy::Register,
                gp_temps: 2,
                fp_temps: 1,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::StringFromLatin1Packet(_) => Constraints {
                inputs: smallvec::smallvec![InputPolicy::Home],
                result: ResultPolicy::Register,
                gp_temps: 4,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::NativeAllocLeaf(stub) => Constraints {
                inputs: (0..input_count).map(|_| InputPolicy::Home).collect(),
                result: ResultPolicy::Register,
                // Only the inline substring carve needs temporary registers.
                gp_temps: if *stub == otter_vm::native_abi::STUB_STRING_SLICE_ALLOC.id
                    || *stub == otter_vm::native_abi::STUB_STRING_SUBSTRING_ALLOC.id
                {
                    6
                } else {
                    0
                },
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::BigIntBinary(_) => Constraints {
                inputs: (0..input_count).map(|_| InputPolicy::Home).collect(),
                result: ResultPolicy::Register,
                gp_temps: 5,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::PrimitiveCompare(_) => simple(2, ResultPolicy::Register),
            Self::AllocationProjection(_) => simple(1, ResultPolicy::Register),
            Self::AllocationGroup(_)
            | Self::NewObject
            | Self::NewNullPrototypeObject
            | Self::NewArrayEmpty
            | Self::NewRegExp(_) => Constraints {
                inputs: SmallVec::new(),
                result: ResultPolicy::Register,
                gp_temps: 4,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::NewObjectLiteral { .. }
            | Self::NewArrayLiteral
            | Self::NativeNewContext(_)
            | Self::CopyContext
            | Self::NewArrayWithLength
            | Self::NewRestArray(_)
            | Self::NewClosure => Constraints {
                inputs: (0..input_count).map(|_| InputPolicy::Home).collect(),
                result: ResultPolicy::Register,
                gp_temps: 4,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::NewReceiver(_) => {
                let fixed = target.receiver_allocation;
                Constraints {
                    inputs: smallvec::smallvec![FixedGp(fixed.new_target)],
                    result: ResultPolicy::FixedGp(fixed.result),
                    gp_temps: 0,
                    fp_temps: 0,
                    fixed_gp_clobbers: fixed.clobbers.iter().copied().collect(),
                }
            }
            Self::CheckReceiverPlan(_) => {
                let fixed = target.receiver_allocation;
                Constraints {
                    inputs: smallvec::smallvec![FixedGp(fixed.new_target)],
                    result: ResultPolicy::None,
                    gp_temps: 0,
                    fp_temps: 0,
                    fixed_gp_clobbers: fixed.clobbers.iter().copied().collect(),
                }
            }
            Self::LoadGlobalBinding(_) => Constraints {
                inputs: SmallVec::new(),
                result: ResultPolicy::Register,
                gp_temps: 2,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::InitialRegister(_)
            | Self::LoadThis
            | Self::LoadNewTarget
            | Self::LoadClosure
            | Self::LoadLiteral { .. }
            | Self::LoadCellValue(_)
            | Self::LoadGlobalThis
            | Self::LoadWindow(_) => simple(0, ResultPolicy::Register),
            Self::Int32WithShift { .. } => simple(2, ResultPolicy::Register),
            Self::Int32MultiplyAccumulate { .. } => simple(3, ResultPolicy::Register),
            Self::Int32LoopStep { .. } => simple(5, ResultPolicy::Register),
            // The right operand may be a constant, encoded in the
            // instruction when it fits.
            Self::Int32Add
            | Self::Int32Sub
            | Self::Int32AddWrapping
            | Self::Int32SubWrapping
            | Self::Int32BitAnd
            | Self::Int32BitOr
            | Self::Int32BitXor
            | Self::Int32Compare(_) => Constraints {
                inputs: smallvec::smallvec![Register, RegisterOrConstant],
                result: ResultPolicy::Register,
                gp_temps: 0,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::Int32ShiftLeft
            | Self::Int32ShiftRight
            | Self::Int32ShiftRightLogical
            | Self::Int32ShiftRightLogicalWrapping
            | Self::Uint32ShiftRightToFloat64 => Constraints {
                inputs: smallvec::smallvec![
                    Register,
                    target
                        .variable_shift_count
                        .map_or(RegisterOrConstant, FixedGpOrConstant)
                ],
                result: ResultPolicy::Register,
                gp_temps: 0,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::Int32Mul
            | Self::Int32MulWrapping
            | Self::Int32MulIdentifyZeros
            | Self::Float64Add
            | Self::Float64Sub
            | Self::Float64Mul
            | Self::Float64Div
            | Self::Float64Compare(_) => simple(2, ResultPolicy::Register),
            Self::LoadElement(_)
            | Self::LoadPresentElement { .. }
            | Self::LoadElementUint32ToFloat64 => Constraints {
                inputs: smallvec::smallvec![Register, index],
                ..simple(0, ResultPolicy::Register)
            },
            Self::LoadElementOrUndefined => simple(3, ResultPolicy::Register),
            Self::LoadHoleyNumericElement { .. } => simple(2, ResultPolicy::Register),
            Self::CheckBounds => Constraints {
                inputs: smallvec::smallvec![index, Register],
                ..simple(0, ResultPolicy::None)
            },
            Self::CheckElementPresent => Constraints {
                inputs: smallvec::smallvec![Register, index],
                ..simple(0, ResultPolicy::None)
            },
            Self::CheckHoleyElementPresent(_) => simple(2, ResultPolicy::None),
            Self::CheckLoopTripCount { .. } => simple(2, ResultPolicy::Register),
            Self::CheckLoopIndexRange { .. } => simple(3, ResultPolicy::None),
            Self::StoreElement(_) => Constraints {
                inputs: smallvec::smallvec![
                    Register,
                    index,
                    target
                        .element_index_limit
                        .map_or(Register, |_| InputPolicy::RegisterOrUnsigned(0))
                ],
                ..simple(0, ResultPolicy::None)
            },
            Self::ElementWriteBarrier => simple(3, ResultPolicy::None),
            Self::CopyUint8Step { .. } => simple(8, ResultPolicy::Register),
            Self::ClearTypedStep { descending, .. } => {
                simple(if *descending { 3 } else { 5 }, ResultPolicy::Register)
            }
            Self::Uint8EqualSumStep => Constraints {
                fp_temps: 3,
                ..simple(8, ResultPolicy::Register)
            },
            Self::CheckFunctionPrototypeCall(_) | Self::CheckGuardedMethod(_) => Constraints {
                inputs: registers(1),
                result: ResultPolicy::None,
                gp_temps: 1,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::CheckFunction { .. }
            | Self::CheckCellValue(_)
            | Self::CheckSymbolAtom(_)
            | Self::CheckTaggedBits(_)
            | Self::CheckBoolean
            | Self::CheckFloat64Bits(_)
            | Self::CheckNotHole
            | Self::CheckNative(..) => simple(1, ResultPolicy::None),
            Self::LoadClassConstructor => simple(1, ResultPolicy::Register),
            Self::ParseDecimalInt => Constraints {
                inputs: registers(1),
                result: ResultPolicy::Register,
                gp_temps: 3,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::CountInlineCall
            | Self::CheckArgumentsElided
            | Self::CheckStackHeadroom
            | Self::CheckArrayBufferProtector
            | Self::CheckArrayIndexProtector => simple(0, ResultPolicy::None),
            Self::CheckPackedAppendEntry => simple(2, ResultPolicy::None),
            Self::LoadArgumentCount => simple(0, ResultPolicy::Register),
            Self::LoadActualArgument => simple(1, ResultPolicy::Register),
            Self::SelectArgument { count } => {
                simple(1 + usize::from(*count), ResultPolicy::Register)
            }
            Self::LoadGuardedMethod { .. } => Constraints {
                inputs: registers(input_count),
                result: ResultPolicy::Register,
                gp_temps: 1,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::LoadArrayExpando(_) | Self::LoadFunctionBag => simple(1, ResultPolicy::Register),
            Self::LoadFunctionBagCell(_) => simple(0, ResultPolicy::Register),
            Self::DenseInt32ReadMode => simple(3, ResultPolicy::Register),
            Self::CanReuseArraySlice(_) => simple(4, ResultPolicy::Register),
            Self::PrivateArraySlice => Constraints {
                inputs: registers(2),
                result: ResultPolicy::Register,
                gp_temps: 3,
                fp_temps: 1,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::LoadOwnInt32Element => Constraints {
                inputs: registers(input_count),
                result: ResultPolicy::Register,
                gp_temps: 2,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::StorePackedAppend => Constraints {
                inputs: registers(input_count),
                result: ResultPolicy::None,
                gp_temps: 4,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::StringCharCodeAt { .. } => Constraints {
                inputs: registers(input_count),
                result: ResultPolicy::Register,
                gp_temps: 1,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::LoadNamedProperty { dictionary, .. } => Constraints {
                inputs: registers(1),
                result: ResultPolicy::Register,
                gp_temps: if *dictionary { 4 } else { 2 },
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::StoreNamedProperty { plan, .. } => Constraints {
                // Register class follows each input's representation.
                inputs: registers(2),
                result: ResultPolicy::None,
                gp_temps: if plan.is_double() { 3 } else { 2 },
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::StoreBodySlot(_) => simple(2, ResultPolicy::None),
            Self::Instanceof => simple(2, ResultPolicy::Register),
            Self::ArrayPush(_) | Self::ArrayPop(_) => Constraints {
                inputs: registers(input_count),
                result: ResultPolicy::Register,
                // An append that grows its storage carves the new slab with
                // three more.
                gp_temps: if matches!(self, Self::ArrayPush(_)) {
                    6
                } else {
                    3
                },
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::ArrayAppendCodeUnits { .. } => Constraints {
                inputs: registers(5),
                result: ResultPolicy::Register,
                gp_temps: 3,
                fp_temps: 3,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::ArrayPushMany(_) => {
                let mut inputs = registers(1);
                let arguments = if input_count + 4 <= target.general.len() {
                    InputPolicy::Any
                } else {
                    InputPolicy::Home
                };
                inputs.resize(input_count, arguments);
                Constraints {
                    inputs,
                    result: ResultPolicy::Register,
                    gp_temps: 3,
                    fp_temps: 0,
                    fixed_gp_clobbers: SmallVec::new(),
                }
            }
            Self::LoadShapedProperty { .. } => Constraints {
                inputs: registers(1),
                result: ResultPolicy::Register,
                gp_temps: 4,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            // The probe routine preserves its receiver and every allocatable
            // register outside its result and declared clobbers; its miss
            // completes through the committed operation.
            Self::LoadPropertyCached { .. } => Constraints {
                inputs: smallvec::smallvec![FixedGp(target.property_probe.receiver)],
                result: ResultPolicy::FixedGp(target.property_probe.result),
                gp_temps: 0,
                fp_temps: 0,
                fixed_gp_clobbers: target.property_probe.clobbers.iter().copied().collect(),
            },
            // The probe routine preserves its inputs and every allocatable
            // register outside its declared clobbers; its miss completes
            // through the committed operation.
            Self::StorePropertyCached { .. } => {
                let probe = target.property_store_probe;
                Constraints {
                    inputs: smallvec::smallvec![FixedGp(probe.receiver), FixedGp(probe.value)],
                    result: ResultPolicy::None,
                    gp_temps: 0,
                    fp_temps: 0,
                    fixed_gp_clobbers: probe.clobbers.iter().copied().collect(),
                }
            }
            Self::StoreKeyedCached { .. } => Constraints {
                inputs: registers(3),
                result: ResultPolicy::None,
                // Decode the numeric index separately; misses retain the
                // original Tagged key for the committed operation.
                gp_temps: 3,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            // A name key's shaped table hit goes through the probe routine,
            // which preserves its inputs and every allocatable register
            // outside its declared clobbers.
            Self::LoadKeyedCached { .. } => {
                let probe = target.keyed_load_probe;
                Constraints {
                    inputs: smallvec::smallvec![FixedGp(probe.receiver), FixedGp(probe.key)],
                    result: ResultPolicy::Register,
                    gp_temps: 3,
                    fp_temps: 1,
                    fixed_gp_clobbers: probe.clobbers.iter().copied().collect(),
                }
            }
            Self::RegExpCaptureLengthSum | Self::RegExpDeleteLength => {
                simple(2, ResultPolicy::Register)
            }
            Self::BuiltinMethod(form) => {
                use crate::intrinsic_calls::IntrinsicMethodForm;
                if let IntrinsicMethodForm::ArraySpliceDiscard {
                    inline_delete: Some(delete),
                    ..
                } = form
                {
                    let inserts = form.arity() - 2;
                    Constraints {
                        inputs: (0..1 + form.arity())
                            .map(|index| {
                                if index < 2 {
                                    Register
                                } else {
                                    InputPolicy::Home
                                }
                            })
                            .collect(),
                        result: ResultPolicy::Register,
                        gp_temps: 3,
                        fp_temps: u8::from(usize::from(*delete) < inserts),
                        fixed_gp_clobbers: SmallVec::new(),
                    }
                } else {
                    simple(1 + form.arity(), ResultPolicy::Register)
                }
            }
            Self::Int32Div | Self::Int32Mod => {
                if let Some(pair) = target.integer_division {
                    Constraints {
                        // Both original operands remain readable by eager
                        // guards while implicit division writes its pair.
                        inputs: registers(2),
                        result: ResultPolicy::FixedGp(if matches!(self, Self::Int32Div) {
                            pair.quotient
                        } else {
                            pair.remainder
                        }),
                        gp_temps: 0,
                        fp_temps: 0,
                        fixed_gp_clobbers: smallvec::smallvec![pair.quotient, pair.remainder],
                    }
                } else {
                    Constraints {
                        inputs: registers(2),
                        result: ResultPolicy::Register,
                        gp_temps: 1,
                        fp_temps: 0,
                        fixed_gp_clobbers: SmallVec::new(),
                    }
                }
            }
            Self::StringLengthOrSentinel => simple(1, ResultPolicy::Register),
            Self::StringEqualsLiteral { .. } => Constraints {
                inputs: registers(input_count),
                result: ResultPolicy::Register,
                gp_temps: 1,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::StrictEqual { .. } | Self::LooseEqual { .. } => Constraints {
                inputs: registers(2),
                result: ResultPolicy::Register,
                gp_temps: 0,
                fp_temps: 1,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::NullishEqual { .. } | Self::IsArray => simple(1, ResultPolicy::Register),
            Self::NumberTest(_) => Constraints {
                inputs: registers(1),
                result: ResultPolicy::Register,
                gp_temps: 0,
                fp_temps: 1,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::CheckArrayIteration(_) => simple(1, ResultPolicy::None),
            Self::TypeOfName => simple(1, ResultPolicy::Register),
            Self::TypeOfCode | Self::TestTypeOf { .. } => Constraints {
                inputs: registers(1),
                result: ResultPolicy::Register,
                gp_temps: 1,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::Float64Mod => Constraints {
                inputs: registers(2),
                result: ResultPolicy::Register,
                gp_temps: 0,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::Float64Math(op) => Constraints {
                inputs: registers(op.arity()),
                result: ResultPolicy::Register,
                gp_temps: 0,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::Int32Negate
            | Self::Int32BitNot
            | Self::TaggedInt32Bit { .. }
            | Self::Float64Negate
            | Self::Int32ToTagged
            | Self::Int32ToFloat64
            | Self::TruncateFloat64ToInt32
            | Self::CheckedFloat64ToInt32
            | Self::CheckedFloat64ToIndex
            | Self::LoadTaggedField(_)
            | Self::LoadContextSlot(_)
            | Self::LoadContextParent
            | Self::LoadClosureContext
            | Self::LoadElementsLength { .. }
            | Self::LoadElementsBase { .. }
            | Self::LoadReceiverShape
            | Self::LoadArrayLength { .. }
            | Self::LoadTypedArrayLength
            | Self::StringFromCharCode
            | Self::LoadStringLength
            | Self::BooleanToInt32 => simple(1, ResultPolicy::Register),
            Self::LoadOwnField { .. } | Self::Float64ToTagged => simple(1, ResultPolicy::Register),
            Self::LoadNumberOwnField { .. } => simple(1, ResultPolicy::Register),
            Self::CheckedNumberToInt32
            | Self::CheckedTaggedToFloat64
            | Self::CheckedTaggedToIndex => Constraints {
                inputs: registers(1),
                result: ResultPolicy::Register,
                gp_temps: 0,
                fp_temps: 1,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::ToBoolean | Self::LogicalNot => simple(1, ResultPolicy::Register),
            Self::StringUnitOrSentinel => Constraints {
                gp_temps: 2,
                ..simple(1, ResultPolicy::Register)
            },
            Self::CheckNumber | Self::CheckString => simple(1, ResultPolicy::None),
            Self::CheckNotNullish { .. } => simple(1, ResultPolicy::None),
            Self::CheckShapes { .. } => simple(1, ResultPolicy::None),
            Self::ProbeTypedView(_) => simple(1, ResultPolicy::Register),
            Self::LoadTypedElementsBase { view_length, .. } => {
                simple(1 + usize::from(*view_length), ResultPolicy::Register)
            }
            Self::CheckElements { cached_base, .. } => simple(
                1,
                if cached_base.is_some() {
                    ResultPolicy::Register
                } else {
                    ResultPolicy::None
                },
            ),
            Self::StoreOwnField { owners, .. } => Constraints {
                gp_temps: u8::from(!owners.is_empty()),
                ..simple(2, ResultPolicy::None)
            },
            Self::StoreDoubleOwnField { owners, .. } => Constraints {
                gp_temps: 1 + u8::from(!owners.is_empty()),
                ..simple(2, ResultPolicy::None)
            },
            Self::StoreContextSlot(_) => simple(2, ResultPolicy::None),
            Self::WriteBarrier => simple(2, ResultPolicy::None),
            Self::NoteContextWrite(_) => simple(1, ResultPolicy::None),
            Self::NativeLeaf(_) => Constraints {
                inputs: (0..input_count).map(|_| InputPolicy::Home).collect(),
                result: ResultPolicy::FixedGp(target.call_result),
                gp_temps: 0,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::CallJs { receiver, .. } => {
                let mut inputs: SmallVec<[InputPolicy; 4]> =
                    smallvec::smallvec![FixedGp(target.call_callee)];
                if *receiver {
                    inputs.push(FixedGp(target.call_receiver));
                }
                inputs.extend((inputs.len()..input_count).map(|_| Any));
                Constraints {
                    inputs,
                    result: ResultPolicy::FixedGp(target.call_result),
                    gp_temps: 0,
                    fp_temps: 0,
                    fixed_gp_clobbers: SmallVec::new(),
                }
            }
            Self::CallForward { .. } => {
                let mut inputs: SmallVec<[InputPolicy; 4]> =
                    smallvec::smallvec![FixedGp(target.call_callee), FixedGp(target.call_receiver)];
                inputs.extend((inputs.len()..input_count).map(|_| Any));
                // The old stack pointer and the actual span's source survive
                // the copy that fills the span.
                Constraints {
                    inputs,
                    result: ResultPolicy::FixedGp(target.call_result),
                    gp_temps: 2,
                    fp_temps: 0,
                    fixed_gp_clobbers: SmallVec::new(),
                }
            }
            Self::CallApplyArray { .. } => Constraints {
                inputs: smallvec::smallvec![
                    FixedGp(target.call_callee),
                    FixedGp(target.call_receiver),
                    Any
                ],
                result: ResultPolicy::FixedGp(target.call_result),
                // The list, its element base and the copy cursor.
                gp_temps: 3,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::Generic { .. } => Constraints {
                inputs: (0..input_count).map(|_| Any).collect(),
                result: ResultPolicy::FixedGp(target.call_result),
                gp_temps: 0,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::JumpLoop(_) => simple(input_count, ResultPolicy::None),
            Self::LoadBackedgeFuel => simple(0, ResultPolicy::Register),
            Self::DecrementBackedgeFuel => simple(input_count, ResultPolicy::Register),
            Self::StoreBackedgeFuel => Constraints {
                inputs: registers(1),
                result: ResultPolicy::None,
                gp_temps: 1,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::Jump(_)
            | Self::Deopt(_)
            | Self::CheckStableShapes(_)
            | Self::CheckFieldTypes(_)
            | Self::CheckContextSlot { .. }
            | Self::CheckClosureContext(_)
            | Self::CheckDependencies => simple(0, ResultPolicy::None),
            Self::Select(_) => simple(input_count, ResultPolicy::Register),
            Self::Branch {
                kind: BranchKind::Int32(_),
                ..
            } => Constraints {
                inputs: smallvec::smallvec![Register, RegisterOrConstant],
                result: ResultPolicy::None,
                gp_temps: 0,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
            Self::Branch { .. } => simple(input_count, ResultPolicy::None),
            Self::Return => Constraints {
                inputs: smallvec::smallvec![FixedGp(target.call_result)],
                result: ResultPolicy::None,
                gp_temps: 0,
                fp_temps: 0,
                fixed_gp_clobbers: SmallVec::new(),
            },
        }
    }
}

/// One node in the arena.
#[derive(Debug, Clone)]
pub(crate) struct Node {
    pub(crate) kind: Kind,
    pub(crate) inputs: SmallVec<[NodeId; 3]>,
    pub(crate) repr: Repr,
    /// Frame state resumed before this node's instruction.
    pub(crate) eager: Option<FrameStateId>,
    /// Frame state resumed after this node's instruction.
    pub(crate) lazy: Option<FrameStateId>,
    /// Owning block; `None` for constants.
    pub(crate) block: Option<BlockId>,
    /// The bytecode instruction this node was built for, in its own body.
    pub(crate) pc: u32,
    /// The function body the node belongs to: `0` for the compiled
    /// function, `i` for [`Graph::inlined`]`[i - 1]`.
    pub(crate) origin: u16,
}

/// One basic block.
#[derive(Debug, Clone, Default)]
pub(crate) struct Block {
    pub(crate) predecessors: Vec<BlockId>,
    pub(crate) phis: Vec<NodeId>,
    pub(crate) body: Vec<NodeId>,
    /// The terminating control node.
    pub(crate) control: Option<NodeId>,
    /// Loop header whose last predecessor is the back edge.
    pub(crate) is_loop: bool,
}

/// Interpreter state to rebuild at a deopt.
#[derive(Debug, Clone)]
pub(crate) struct FrameState {
    /// Logical PC the interpreter resumes at.
    pub(crate) pc: u32,
    /// Byte PC of `pc`, for the VM's frame records.
    pub(crate) byte_pc: u32,
    pub(crate) function_id: u32,
    /// Interpreter register count of the frame.
    pub(crate) register_count: u16,
    /// Live registers and their values; every other register resumes as
    /// `undefined`.
    pub(crate) registers: Vec<(u16, NodeId)>,
    /// How the frame was entered when it runs an inlined call; `None` for
    /// the compiled function's own frame.
    pub(crate) caller: Option<InlineCaller>,
}

impl FrameState {
    /// This frame's entry bindings and live interpreter registers in recipe order.
    pub(super) fn values(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.caller
            .iter()
            .flat_map(|caller| {
                [caller.this, caller.closure, caller.new_target]
                    .into_iter()
                    .chain(caller.arguments.iter().flatten().copied())
            })
            .chain(self.registers.iter().map(|&(_, value)| value))
    }

    /// Apply `f` to every value this frame itself reads: its entry bindings,
    /// then its live registers.
    pub(crate) fn for_each_value_mut(&mut self, mut f: impl FnMut(&mut NodeId)) {
        if let Some(caller) = &mut self.caller {
            f(&mut caller.this);
            f(&mut caller.closure);
            f(&mut caller.new_target);
            for argument in caller.arguments.iter_mut().flatten() {
                f(argument);
            }
        }
        for (_, value) in &mut self.registers {
            f(value);
        }
    }
}

/// The call an inlined frame runs for.
#[derive(Debug, Clone)]
pub(crate) struct InlineCaller {
    /// The calling frame's state. It resumes after the call and stands on
    /// the call until this frame returns.
    pub(crate) state: FrameStateId,
    /// The calling frame's register the call writes.
    pub(crate) return_register: u16,
    /// The frame's `this` binding.
    pub(crate) this: NodeId,
    /// The exact callable the frame runs.
    pub(crate) closure: NodeId,
    /// The frame's `new.target`.
    pub(crate) new_target: NodeId,
    /// The call's actual arguments when legacy `fn.arguments` can read the
    /// frame or its body reads `arguments`; the rebuilt activation's
    /// incoming arguments.
    pub(crate) arguments: Option<SmallVec<[NodeId; 4]>>,
}

/// A point graph construction can return to; see [`Graph::checkpoint`].
#[derive(Debug)]
pub(crate) struct Checkpoint {
    nodes: usize,
    blocks: usize,
    frame_states: usize,
    inlined: usize,
    pub(crate) block: BlockId,
    body: usize,
}

/// One function body inlined into the graph.
#[derive(Debug, Clone, Copy)]
pub(crate) struct InlinedBody {
    pub(crate) function_id: u32,
    /// The origin of the body that calls it.
    pub(crate) parent: u16,
    /// The call instruction in the calling body: logical and byte PC.
    pub(crate) call_pc: u32,
    pub(crate) call_byte_pc: u32,
}

/// Every frame state's reconstruction operands, in state order.
#[derive(Debug, Default)]
pub(crate) struct StateValues {
    /// Start of each state's values; one more entry closes the last.
    starts: Vec<u32>,
    values: Vec<NodeId>,
    materializes: Vec<bool>,
}

impl StateValues {
    /// The values `state`'s chain reads, outermost frame first.
    pub(crate) fn of(&self, state: FrameStateId) -> &[NodeId] {
        let index = state.0 as usize;
        &self.values[self.starts[index] as usize..self.starts[index + 1] as usize]
    }

    /// A recipe that allocates needs collector-updated homes even for guards.
    pub(crate) fn materializes(&self, state: FrameStateId) -> bool {
        self.materializes[state.0 as usize]
    }
}

/// The whole graph of one compilation.
#[derive(Debug, Default)]
pub(crate) struct Graph {
    pub(crate) nodes: Vec<Node>,
    pub(crate) allocation_groups: Vec<super::allocation_groups::Group>,
    /// Fresh ordinary allocations reaching a computed store with wide records.
    pub(crate) growing_objects: rustc_hash::FxHashSet<NodeId>,
    pub(crate) blocks: Vec<Block>,
    pub(crate) frame_states: Vec<FrameState>,
    constants: rustc_hash::FxHashMap<(u8, u64), NodeId>,
    /// The instruction new nodes are built for.
    pub(crate) position: u32,
    /// The body new nodes are built for.
    pub(crate) origin: u16,
    /// Inlined bodies; origin `i > 0` names `inlined[i - 1]`.
    pub(crate) inlined: Vec<InlinedBody>,
}

impl Graph {
    /// A fresh ordinary object's identity survives property and prototype
    /// mutations. Its computed stores never address Array or typed storage.
    pub(super) fn keyed_store_has_ordinary_receiver(&self, node: NodeId) -> bool {
        matches!(
            self.node(self.node(node).inputs[0]).kind,
            Kind::NewObject | Kind::NewObjectLiteral { .. } | Kind::NewReceiver(_)
        )
    }

    /// Reuse arenas after a loop-fact trial. No value or block survives the
    /// retry; the next pass rebuilds the graph from bytecode.
    pub(super) fn clear(&mut self) {
        self.nodes.clear();
        self.blocks.clear();
        self.frame_states.clear();
        self.constants.clear();
        self.inlined.clear();
        self.allocation_groups.clear();
        self.position = 0;
        self.origin = 0;
    }

    /// The producer guarantees an unboxed code unit in 0..=65535.
    pub(super) fn is_utf16_unit(&self, id: NodeId) -> bool {
        matches!(
            self.node(id).kind,
            Kind::StringCharCodeAt {
                code_point: false,
                ..
            }
        )
    }

    pub(crate) fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id.0 as usize]
    }

    pub(crate) fn node_mut(&mut self, id: NodeId) -> &mut Node {
        &mut self.nodes[id.0 as usize]
    }

    pub(crate) fn block(&self, id: BlockId) -> &Block {
        &self.blocks[id.0 as usize]
    }

    pub(crate) fn block_mut(&mut self, id: BlockId) -> &mut Block {
        &mut self.blocks[id.0 as usize]
    }

    pub(crate) fn frame_state(&self, id: FrameStateId) -> &FrameState {
        &self.frame_states[id.0 as usize]
    }

    pub(crate) fn new_block(&mut self) -> BlockId {
        let id = BlockId(self.blocks.len() as u32);
        self.blocks.push(Block::default());
        id
    }

    pub(crate) fn add_frame_state(&mut self, state: FrameState) -> FrameStateId {
        let id = FrameStateId(self.frame_states.len() as u32);
        self.frame_states.push(state);
        id
    }

    /// Append a node without placing it.
    pub(crate) fn add_node(&mut self, kind: Kind, inputs: &[NodeId], repr: Repr) -> NodeId {
        let id = NodeId(self.nodes.len() as u32);
        self.nodes.push(Node {
            kind,
            inputs: inputs.iter().copied().collect(),
            repr,
            eager: None,
            lazy: None,
            block: None,
            pc: self.position,
            origin: self.origin,
        });
        id
    }

    /// The frame states of `id`'s inline chain, outermost first.
    pub(crate) fn state_chain(&self, id: FrameStateId) -> SmallVec<[FrameStateId; 4]> {
        let mut chain = SmallVec::new();
        let mut cursor = Some(id);
        while let Some(state) = cursor {
            chain.push(state);
            cursor = self
                .frame_state(state)
                .caller
                .as_ref()
                .map(|caller| caller.state);
        }
        chain.reverse();
        chain
    }

    /// Visit the values read by the reconstruction recipe, outermost frame
    /// first. Each virtual recipe contributes its fields at its first
    /// occurrence. Returning false stops at that operand.
    pub(super) fn all_state_operands(
        &self,
        id: FrameStateId,
        visit: impl FnMut(NodeId) -> bool,
    ) -> bool {
        self.visit_state_operands(id, visit).0
    }

    pub(super) fn state_reads(&self, state: FrameStateId, value: NodeId) -> bool {
        !self.all_state_operands(state, |operand| operand != value)
    }

    pub(super) fn for_each_state_operand(
        &self,
        state: FrameStateId,
        mut visit: impl FnMut(NodeId),
    ) {
        self.all_state_operands(state, |value| {
            visit(value);
            true
        });
    }

    fn visit_state_operands(
        &self,
        id: FrameStateId,
        mut visit: impl FnMut(NodeId) -> bool,
    ) -> (bool, bool) {
        let mut expanded: SmallVec<[NodeId; 4]> = SmallVec::new();
        let mut first_recipe = |value| {
            if expanded.contains(&value) {
                return false;
            }
            expanded.push(value);
            true
        };
        let complete = self.state_chain(id).into_iter().all(|state| {
            self.frame_state(state)
                .values()
                .all(|value| self.visit_value_recipe(value, &mut first_recipe, &mut visit))
        });
        (complete, !expanded.is_empty())
    }

    /// Visit the physical operands for one reconstruction value. The caller
    /// tracks which virtual recipes have been expanded in this traversal.
    pub(super) fn visit_value_recipe(
        &self,
        value: NodeId,
        first_recipe: &mut impl FnMut(NodeId) -> bool,
        visit: &mut impl FnMut(NodeId) -> bool,
    ) -> bool {
        let node = self.node(value);
        if !node.kind.is_virtual_recipe() {
            return visit(value);
        }
        !first_recipe(value)
            || node
                .inputs
                .iter()
                .copied()
                .all(|field| self.visit_value_recipe(field, first_recipe, visit))
    }

    /// Seal the physical reconstruction references for register allocation.
    pub(crate) fn all_state_values(&self) -> StateValues {
        let mut starts = Vec::with_capacity(self.frame_states.len() + 1);
        let mut values = Vec::new();
        let mut materializes = Vec::with_capacity(self.frame_states.len());
        for state in 0..self.frame_states.len() {
            starts.push(values.len() as u32);
            let (_, expands_recipe) =
                self.visit_state_operands(FrameStateId(state as u32), |value| {
                    values.push(value);
                    true
                });
            materializes.push(expands_recipe);
        }
        starts.push(values.len() as u32);
        StateValues {
            starts,
            values,
            materializes,
        }
    }

    /// The instruction of the compiled function itself that `node` runs
    /// under: its own for a node of that function, the outermost inlined
    /// call for a node of an inlined body.
    pub(crate) fn outer_pc(&self, node: NodeId) -> u32 {
        let data = self.node(node);
        self.outer_pc_at(data.origin, data.pc)
    }

    /// [`Self::outer_pc`] of instruction `pc` of the body `origin`.
    pub(crate) fn outer_pc_at(&self, mut origin: u16, mut pc: u32) -> u32 {
        while origin != 0 {
            let body = self.inlined[usize::from(origin) - 1];
            (origin, pc) = (body.parent, body.call_pc);
        }
        pc
    }

    /// The state [`Self::rollback`] returns the graph to, with `block`
    /// the open block construction continues in.
    pub(crate) fn checkpoint(&self, block: BlockId) -> Checkpoint {
        let data = self.block(block);
        Checkpoint {
            nodes: self.nodes.len(),
            blocks: self.blocks.len(),
            frame_states: self.frame_states.len(),
            inlined: self.inlined.len(),
            block,
            body: data.body.len(),
        }
    }

    /// Drop everything built since `checkpoint` and reopen its block.
    pub(crate) fn rollback(&mut self, checkpoint: Checkpoint) {
        self.nodes.truncate(checkpoint.nodes);
        self.blocks.truncate(checkpoint.blocks);
        self.frame_states.truncate(checkpoint.frame_states);
        self.inlined.truncate(checkpoint.inlined);
        // Constant interning only appends while the graph is being built.
        // A successful splice never copies or walks the constant table.
        self.constants
            .retain(|_, id| (id.0 as usize) < checkpoint.nodes);
        let block = self.block_mut(checkpoint.block);
        block.body.truncate(checkpoint.body);
        block.control = None;
    }

    /// The canonical constant node for `kind`.
    pub(crate) fn constant(&mut self, kind: Kind) -> NodeId {
        let (key, repr) = match kind {
            Kind::ConstTagged(bits) => ((0u8, bits), Repr::Tagged),
            Kind::ConstInt32(value) => ((1u8, u64::from(value as u32)), Repr::Int32),
            Kind::ConstFloat64(bits) => ((2u8, bits), Repr::Float64),
            _ => unreachable!("not a constant kind"),
        };
        if let Some(&id) = self.constants.get(&key) {
            return id;
        }
        let id = self.add_node(kind, &[], repr);
        self.constants.insert(key, id);
        id
    }
}
