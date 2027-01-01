//! Canonical opcode declarations in wire order.
//!
//! # Contents
//! - Each row defines the Rust variant, mnemonic, operand layout and control flow.
//! - Fixed layouts list operands in execution order. Counted layouts name the
//!   count position in the prefix and append that many register reads.
//!
//! # Invariants
//! - The implicit discriminant is the row index. No separate enumeration or
//!   byte-to-row map participates in encoding, verification or execution.
//! - Named operand specs carry register roles, relocation and validation.
//!
//! # See also
//! - [`super::OpcodeSchema`] derives successors, effects and feedback.
//! - [`crate::wordcode`] stores the operands in the layout selected here.

use super::*;
use OperandShape::Fixed;

const fn counted(prefix: &'static [OperandSpec], count_operand_index: usize) -> OperandShape {
    // The list codec packs the destination and optional second register
    // into a pair. Only field 2 may accompany them outside the count.
    assert!(matches!(
        (count_operand_index, prefix.len()),
        (1, 2 | 3) | (2, 3) | (3, 4)
    ));
    assert!(matches!(prefix[0].kind, OperandKind::Register));
    assert!(count_operand_index == 1 || matches!(prefix[1].kind, OperandKind::Register));
    assert!(matches!(
        prefix[count_operand_index].kind,
        OperandKind::ConstIndex
    ));
    OperandShape::Variadic {
        prefix,
        count_operand_index,
        tail: R,
    }
}

macro_rules! opcodes {
    ($($(#[$doc:meta])* $name:ident => $mnemonic:literal, $shape:expr, $flow:ident;)+) => {
        /// The engine instruction set. Each discriminant is its wire byte.
        #[repr(u8)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum Op {
            $($(#[$doc])* $name,)+
        }

        impl Op {
            /// Canonical spelling for disassembly and step tracing.
            #[must_use]
            pub const fn mnemonic(self) -> &'static str {
                match self { $(Self::$name => $mnemonic,)+ }
            }

            /// Fixed operand count, or the prefix length for counted instructions.
            #[must_use]
            pub const fn operand_count(self) -> usize {
                opcode_schema(self).operand_shape.prefix().len()
            }
        }

        /// Dense instruction metadata indexed by opcode byte.
        pub const OPCODE_SCHEMA: &[OpcodeSchema] = &[
            $(OpcodeSchema::new(Op::$name, $shape, ControlFlow::$flow),)+
        ];
    };
}

opcodes! {
    /// `r<dst> = undefined`.
    LoadUndefined => "LOAD_UNDEFINED", Fixed(&[W]), Fallthrough;
    /// `r<dst> = <array hole sentinel>`.
    ///
    /// Emitted by the compiler for elision elements in array
    /// literals (`[1, , 3]`) so the resulting `Op::NewArray` /
    /// `Op::ArrayPush` operand carries the internal `Value::Hole`
    /// instead of an explicit `undefined`. User code never observes
    /// this register slot directly — every array read path maps
    /// `Value::Hole` back to `undefined` per ECMA-262 §10.4.2.
    LoadHole => "LOAD_HOLE", Fixed(&[W]), Fallthrough;
    /// Return from the current function with `r<src>` as the
    /// completion value.
    Return => "RETURN", Fixed(&[R]), Return;
    /// `r<dst> = constants[k<idx>]` (string constant).
    LoadString => "LOAD_STRING", Fixed(&[W, CONST]), Fallthrough;
    /// `r<dst> = constants[k<idx>]` (number constant).
    LoadNumber => "LOAD_NUMBER", Fixed(&[W, CONST]), Fallthrough;
    /// `r<dst> = imm:i32` (signed immediate stored in the instruction).
    LoadInt32 => "LOAD_INT32", Fixed(&[W, IMM]), Fallthrough;
    /// `r<dst> = constants[k<idx>]` (BigInt constant). The
    /// constant carries the literal's decimal digits without the
    /// trailing `n` suffix; the runtime parses them at load time
    /// into a `Value::BigInt`. Compile-time validation guarantees
    /// the digits are syntactically valid.
    LoadBigInt => "LOAD_BIGINT", Fixed(&[W, CONST]), Fallthrough;
    /// `r<dst> = constants[k<idx>]` (RegExp constant). The constant
    /// carries the WTF-16 pattern body and the ASCII flag string
    /// (`"dgimsuvy"` subset). The runtime compiles the regex once at
    /// load time; subsequent loads of the same constant share the
    /// compiled engine via the constant pool slot.
    LoadRegExp => "LOAD_REGEXP", Fixed(&[W, CONST]), Fallthrough;
    /// Load a verified [`crate::PrimitiveLiteral`]. Operands are Register(dst), Imm32(bits).
    LoadPrimitive => "LOAD_PRIMITIVE", Fixed(&[W, PRIMITIVE]), Fallthrough;
    /// Universal variadic method call. Operands:
    /// `dst, recv, name_const, argc, args...`.
    ///
    /// At runtime the dispatcher branches on the receiver kind:
    /// - Builtin prototype methods — dispatches through the matching
    ///   native method path.
    /// - `Object` — loads the property; raises `TypeMismatch` when
    ///   the property is missing or not callable; otherwise calls
    ///   the resolved function with `this` bound to the receiver.
    /// - `Function` / `Closure` / `BoundFunction` — dispatches the
    ///   `call`, `apply`, and `bind` shapes through the same path
    ///   so dynamic `f["call"](...)` keeps working.
    /// - Anything else — `TypeMismatch`.
    CallMethodValue => "CALL_METHOD_VALUE", counted(&[W, R, CONST, COUNT], 3), Call;

    // Polymorphic binary operators. Operands: `dst, lhs, rhs`.
    /// `r<dst> = r<lhs> + r<rhs>` (Number+Number or String+String).
    Add => "ADD", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = r<lhs> - r<rhs>` (Number+Number).
    Sub => "SUB", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = r<lhs> * r<rhs>` (Number+Number).
    Mul => "MUL", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = r<lhs> / r<rhs>` (Number+Number).
    Div => "DIV", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = r<lhs> % r<rhs>` (Number+Number).
    Rem => "REM", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = -r<src>` (Number).
    Neg => "NEG", Fixed(&[W, R]), Fallthrough;
    /// `r<dst> = r<lhs> ** r<rhs>` (Number).
    Pow => "POW", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = r<lhs> & r<rhs>` after `ToInt32` on both operands.
    BitwiseAnd => "BIT_AND", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = r<lhs> | r<rhs>` after `ToInt32` on both operands.
    BitwiseOr => "BIT_OR", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = r<lhs> ^ r<rhs>` after `ToInt32` on both operands.
    BitwiseXor => "BIT_XOR", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = ~r<src>` after `ToInt32`.
    BitwiseNot => "BIT_NOT", Fixed(&[W, R]), Fallthrough;
    /// `r<dst> = r<lhs> << (r<rhs> & 31)` after `ToInt32` /
    /// `ToUint32` per spec.
    Shl => "SHL", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = r<lhs> >> (r<rhs> & 31)` (arithmetic / sign-
    /// preserving shift).
    Shr => "SHR", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = r<lhs> >>> (r<rhs> & 31)` (logical / zero-fill
    /// shift). The result is `ToUint32`, so values that would
    /// overflow `i32` are returned as a `Double`.
    Ushr => "USHR", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = ToNumber(r<src>)` (foundation subset).
    ToNumber => "TO_NUMBER", Fixed(&[W, R]), Fallthrough;
    /// `r<dst> = (r<lhs> === r<rhs>)`. Returns Boolean.
    Equal => "EQ", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = (r<lhs> !== r<rhs>)`. Returns Boolean.
    NotEqual => "NEQ", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = (r<lhs> < r<rhs>)`. Number+Number or String+String.
    LessThan => "LT", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = (r<lhs> <= r<rhs>)`.
    LessEq => "LE", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = (r<lhs> > r<rhs>)`.
    GreaterThan => "GT", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = (r<lhs> >= r<rhs>)`.
    GreaterEq => "GE", Fixed(&[W, R, R]), Fallthrough;

    // Immediate-right binary operators. Operands: `dst, lhs, imm`, where `imm`
    // is a signed 32-bit integer standing for the `Number` right operand. The
    // compiler folds a right operand that is an integer-valued literal into
    // these, saving the separate `LoadInt32` the register form would need. The
    // left operand keeps full operator semantics (a `String` left operand of
    // `+` still concatenates, an object still coerces through `valueOf`).
    /// `r<dst> = r<lhs> + imm`.
    AddImm => "ADD_IMM", Fixed(&[W, R, IMM]), Fallthrough;
    /// `r<dst> = r<lhs> - imm`.
    SubImm => "SUB_IMM", Fixed(&[W, R, IMM]), Fallthrough;
    /// `r<dst> = r<lhs> & imm` after `ToInt32` on the left operand.
    BitwiseAndImm => "BIT_AND_IMM", Fixed(&[W, R, IMM]), Fallthrough;
    /// `r<dst> = (r<lhs> < imm)`. Returns Boolean.
    LessThanImm => "LT_IMM", Fixed(&[W, R, IMM]), Fallthrough;
    /// `r<dst> = (r<lhs> === imm)`. Returns Boolean.
    EqualImm => "EQ_IMM", Fixed(&[W, R, IMM]), Fallthrough;
    /// `r<dst> = (r<lhs> !== imm)`. Returns Boolean.
    NotEqualImm => "NE_IMM", Fixed(&[W, R, IMM]), Fallthrough;

    /// `r<dst> = !ToBoolean(r<src>)`.
    LogicalNot => "NOT", Fixed(&[W, R]), Fallthrough;
    /// Unconditional relative branch: `pc += imm32(rel)`.
    /// Operand: `Imm32(signed_offset)`. Offset is relative to the
    /// **next** instruction.
    Jump => "JUMP", Fixed(&[IMM]), Jump;
    /// Branch when `ToBoolean(r<cond>)` is true. Operands:
    /// `Imm32(signed_offset), Register(cond)`.
    JumpIfTrue => "JUMP_IF_TRUE", Fixed(&[IMM, R]), Branch;
    /// Branch when `ToBoolean(r<cond>)` is false.
    JumpIfFalse => "JUMP_IF_FALSE", Fixed(&[IMM, R]), Branch;
    /// Branch when `r<cond>` is `null` or `undefined`. Used for
    /// nullish coalescing `??`.
    JumpIfNullish => "JUMP_IF_NULLISH", Fixed(&[IMM, R]), Branch;
    /// Copy a frame register. Operands are Register(dst), Register(src).
    Move => "MOVE", Fixed(&[W, R]), Fallthrough;
    /// Throw a `ReferenceError` for a TDZ-violating local read.
    /// Operand: `Imm32(local_index)`. Used until full lexical
    /// environments arrive.
    TdzError => "TDZ_ERROR", Fixed(&[IMM]), Fallthrough;

    /// `r<dst> = function-value(constants[k<idx>])` closing over no
    /// context. The constant is a [`crate::Constant::FunctionId`] referencing
    /// [`crate::BytecodeModule::functions`]. [`Op::LoadClosureContext`] in the
    /// created function's frames reads `undefined`.
    MakeFunction => "MAKE_FUNCTION", Fixed(&[W, CONST]), Fallthrough;
    /// `r<dst> = closure(constants[k<fn>], context = r<ctx>)`. Operands:
    /// `Register(dst), ConstIndex(fn), Register(ctx)`.
    ///
    /// `ctx` holds the innermost context at the creation site, or
    /// `undefined`. The closure keeps exactly that one context; every
    /// outer binding the function body reaches is a [`ContextCoord`] hop
    /// from it. An arrow function additionally snapshots the activation's
    /// `this` and `new.target` values, which are immutable per activation.
    /// Allocates and may trigger a collection; never re-enters JavaScript.
    MakeClosure => "MAKE_CLOSURE", Fixed(&[W, CONST, R]), Fallthrough;
    /// `r<dst> = context of SELF`. Operands: `Register(dst)`.
    ///
    /// Reads the context the running closure was created over by
    /// [`Op::MakeClosure`], or `undefined` when it closes over none. A
    /// closure's context never changes after creation, so the read is
    /// pure. A function emits it once, at entry, when it reaches an outer
    /// binding or creates a closure over its incoming context.
    LoadClosureContext => "LOAD_CLOSURE_CONTEXT", Fixed(&[W]), Fallthrough;
    /// `r<dst> = SELF`, the exact closure being executed. Operands:
    /// `Register(dst)`.
    ///
    /// A named function expression initializes its own name binding
    /// (§15.2.5 funcEnv) from this value.
    LoadSelf => "LOAD_SELF", Fixed(&[W]), Fallthrough;
    /// `r<dst> = new context of Function::scopes[scope]` with parent
    /// `r<parent>`. Operands: `Register(dst), Register(parent),
    /// Imm32(scope)`.
    ///
    /// `parent` holds the enclosing context or `undefined`. `scope`
    /// indexes the executing function's [`crate::Function::scopes`]; the context
    /// records that `(function, scope)` identity so run-time errors and
    /// direct eval can name its slots. Each slot starts as the TDZ hole
    /// when [`crate::SlotKind::initial_hole`] says so and as `undefined`
    /// otherwise; the eval extension starts `undefined`. Allocates and may
    /// trigger a collection; never re-enters JavaScript.
    CreateContext => "CREATE_CONTEXT", Fixed(&[W, R, SCOPE]), Fallthrough;
    /// `r<dst> = copy of the context in r<src>` — §14.7.4.4
    /// CreatePerIterationEnvironment. Operands: `Register(dst),
    /// Register(src)`.
    ///
    /// The copy has the source's scope identity, parent, and slot values
    /// (holes included). Only a scope without an eval extension
    /// (`has_extension == false`) is copied. Allocates and may trigger a
    /// collection; never re-enters JavaScript.
    CopyContext => "COPY_CONTEXT", Fixed(&[W, R]), Fallthrough;
    /// `r<dst> = ctx^depth.slots[slot]` with no hole check. Operands:
    /// `Register(dst), Register(ctx), Imm32(coord)`, `coord` a packed
    /// [`ContextCoord`].
    ///
    /// Walks `depth` parent links from the context in `ctx`, then reads
    /// the slot. Emitted where the slot is statically initialized (a slot
    /// whose kind never holds the hole, or a read dominated by its
    /// initialization) and to read a raw derived-constructor `this` for
    /// [`Op::ReturnDerived`]. A plain memory load: no binding semantics,
    /// never throws.
    LoadContextSlot => "LOAD_CONTEXT_SLOT", Fixed(&[W, R, COORD]), Fallthrough;
    /// [`Op::LoadContextSlot`] with the TDZ check (§9.1.1.1.6
    /// GetBindingValue). Operands: `Register(dst), Register(ctx),
    /// Imm32(coord)`.
    ///
    /// A hole raises `ReferenceError` naming the slot from its scope
    /// descriptor; a [`crate::SlotKind::DerivedThis`] slot raises the
    /// "`super()` not called" `ReferenceError` instead.
    LoadContextSlotChecked => "LOAD_CONTEXT_SLOT_CHECKED", Fixed(&[W, R, COORD]), Fallthrough;
    /// `ctx^depth.slots[slot] = r<value>` — binding initialization,
    /// which may replace the TDZ hole. Operands: `Register(value),
    /// Register(ctx), Imm32(coord)`.
    ///
    /// Write-barriered. A plain memory store: no binding semantics, never
    /// throws.
    StoreContextSlot => "STORE_CONTEXT_SLOT", Fixed(&[R, R, COORD]), Fallthrough;
    /// Assignment to a context-slot binding (§9.1.1.1.5
    /// SetMutableBinding). Operands: `Register(value), Register(ctx),
    /// Imm32(coord)`.
    ///
    /// A hole raises `ReferenceError` naming the slot; otherwise the
    /// write-barriered store of [`Op::StoreContextSlot`] runs.
    StoreContextSlotChecked => "STORE_CONTEXT_SLOT_CHECKED", Fixed(&[R, R, COORD]), Fallthrough;
    /// BindThisValue (§9.1.1.3.1) for a derived-constructor `this` held in
    /// a context slot (captured by an arrow or visible to a direct eval).
    /// Operands: `Register(value), Register(ctx), Imm32(coord)`.
    ///
    /// A slot that no longer holds the hole raises `ReferenceError`
    /// (`super()` called twice); otherwise stores `value` with the write
    /// barrier. A register-held derived `this` uses [`Op::BindThisValue`].
    BindThisContextSlot => "BIND_THIS_CONTEXT_SLOT", Fixed(&[R, R, COORD]), Fallthrough;
    /// Variadic call. Operands: `dst, callee, argc, args...`. The callee
    /// receives `this = undefined`; a non-callable callee throws
    /// `TypeError`.
    Call => "CALL", counted(&[W, R, COUNT], 2), Call;
    /// Proper tail call (§15.10.3). Same operands and receiver as
    /// [`Op::Call`]. Emitted only for a call in tail position of a strict
    /// body that is neither a generator nor async, with no construct
    /// between it and the return, and always followed by
    /// `Return dst`. The callee **replaces** the current activation,
    /// so a chain of tail calls runs in constant native stack. A
    /// constructing activation calls ordinarily into `dst`, and the
    /// following return completes it.
    TailCall => "TAIL_CALL", counted(&[W, R, COUNT], 2), Return;
    /// Variadic call with an explicit receiver. Operands:
    /// `dst, callee, this, argc, args...`. Used by
    /// `Function.prototype.call` / `apply` lowering.
    CallWithThis => "CALL_WITH_THIS", counted(&[W, R, R, COUNT], 3), Call;
    /// `callee.apply(thisArg, arguments)` where `arguments` is the
    /// function's own object and every use of it in the body is such a
    /// forward. Operands: `dst, method, callee, this_arg, ctx`. `method`
    /// holds the observable `GetV(callee, "apply")` result. When it is
    /// %Function.prototype.apply%, the activation's actual arguments are
    /// forwarded to `callee` without materializing an arguments object;
    /// otherwise `method` is called with `callee` as receiver and
    /// `[this_arg, arguments]`, the arguments object being created once
    /// per activation. Emitted only for bodies whose prologue therefore
    /// skips [`Op::CollectArguments`].
    ///
    /// `ctx` names the parameter-scope context a mapped arguments object
    /// aliases: the `reg` of every [`crate::ArgumentBindingStorage::Context`]
    /// binding. A function without context-held mapped formals names any
    /// register there, and the operand is not consulted.
    CallForwardArguments => "CALL_FORWARD_ARGUMENTS", Fixed(&[W, R, R, R, R]), Call;
    /// `r<dst> = current frame's `this` value`. Operand: `dst`.
    /// Module top level binds `this` to `undefined` (foundation
    /// strict default).
    LoadThis => "LOAD_THIS", Fixed(&[W]), Fallthrough;
    /// `r<dst> = current constructor call's `new.target`, or
    /// `undefined` when the active frame was not entered through
    /// `[[Construct]]`. Operand: `dst`.
    LoadNewTarget => "LOAD_NEW_TARGET", Fixed(&[W]), Fallthrough;
    /// Throw `r<src>` as an exception. Operand: `Register(src)`.
    /// The innermost entry of the function's handler table covering this
    /// instruction receives the value; with none, the frame is popped and
    /// the search continues in the caller. An exception that reaches the
    /// bottom of the call stack surfaces through the public API as
    /// `OtterError::Runtime` with `code = "UNCAUGHT"`.
    Throw => "THROW", Fixed(&[R]), Throw;
    /// Create the intrinsic error selected by its [`crate::ErrorKind`] index.
    /// `Register(dst), ConstIndex(kind), Register(message)`. Implicit language
    /// failures use the source realm's canonical prototype and message coercion,
    /// independently of mutable global constructor bindings.
    NewError => "NEW_ERROR", Fixed(&[W, ERROR_KIND, R]), Fallthrough;
    /// Park a generator after call-time parameter/body-instantiation
    /// prologue. No operands.
    GeneratorStart => "GENERATOR_START", Fixed(&[]), Suspend;

    /// `r<dst>, r<dst + 1> = GetIterator(r<src>)`. Operands:
    /// `Register(dst), Register(src)`. Writes the iterator record into the
    /// register pair at `dst`. An ordinary Array whose iteration is not
    /// observable keeps the array in `dst` and an int32 cursor in `dst + 1`,
    /// with no iterator object (fast-array iteration mode). Any other
    /// source keeps an internal iterator value in `dst` and `undefined` in
    /// `dst + 1`. A user method's result is wrapped before the pair is written.
    GetIterator => "GET_ITERATOR", Fixed(&[ITER_W, R]), Fallthrough;
    /// `r<dst> = GetAsyncIterator(r<src>)`. Operands:
    /// `Register(dst), Register(src)`. The runtime first observes
    /// `[@@asyncIterator]`; when absent it falls back to a sync
    /// iterator value for async-from-sync delegation.
    GetAsyncIterator => "GET_ASYNC_ITERATOR", Fixed(&[W, R]), Fallthrough;
    /// Drive an iterator one step. Operands:
    /// `Register(value_dst), Register(done_dst), Register(iter)`, where
    /// `iter` names a [`Op::GetIterator`] register pair. Writes the next
    /// value into `value_dst` and a `Boolean` into `done_dst`; once
    /// `done_dst` is `true` the value is `undefined` and further calls keep
    /// returning `done = true`. A fast-array record advances its cursor in
    /// place and holds `true` as its cursor once exhausted.
    IteratorNext => "ITERATOR_NEXT", Fixed(&[W, W, ITER_RW]), Fallthrough;
    /// §7.4.11 Close a non-exhausted iterator. The completion mode
    /// determines whether a failed `return` replaces the incoming result.
    /// Operands are Register(iter) naming a pair and Imm32([IteratorCloseMode]).
    IteratorClose => "ITERATOR_CLOSE", Fixed(&[ITER_R, CLOSE_MODE]), Fallthrough;
    /// §7.4.11 AsyncIteratorClose steps 3-5: read the iterator's
    /// `return`, and call it when it is neither `undefined` nor `null`.
    /// Operands: `Register(result_dst), Register(called_dst),
    /// Register(iter)`. `called_dst` is `false` when there was no
    /// `return` to call, in which case the caller skips the await and
    /// the result check.
    AsyncIteratorReturn => "ASYNC_ITERATOR_RETURN", Fixed(&[W, W, R]), Fallthrough;
    /// §7.4.11 AsyncIteratorClose step 8: the awaited result of an
    /// iterator's `return` must be an Object. Operands:
    /// `Register(result)`.
    CheckIteratorResult => "CHECK_ITERATOR_RESULT", Fixed(&[R]), Fallthrough;
    /// Append `r<value>` to the array in `r<arr>`. Operands:
    /// `Register(arr), Register(value)`. No result. Used by the
    /// spread lowering for array literals.
    ArrayPush => "ARRAY_PUSH", Fixed(&[R, R]), Fallthrough;
    /// Append every value `r<iterable>` iterates to the array in `r<arr>`:
    /// one `...spread` element of an array literal or argument list
    /// (§13.2.4.1 ArrayAccumulation). Operands: `Register(arr),
    /// Register(iterable)`. No result. GetIterator and every step run the
    /// observable protocol unless it is proven built-in; a spread never
    /// closes its iterator.
    SpreadAppend => "SPREAD_APPEND", Fixed(&[R, R]), Fallthrough;
    /// Variadic-by-array call. Operands:
    /// `Register(dst), Register(callee), Register(this),
    /// Register(args)`. The args register holds a `Value::Array`
    /// whose elements become the call arguments, in order. Used
    /// by spread in call expressions (`f(...arr)` and friends).
    CallSpread => "CALL_SPREAD", Fixed(&[W, R, R, R]), Call;
    /// Construct call (the `new` expression). Operands:
    /// `Register(dst), Register(callee), ConstIndex(argc),
    /// Register(arg0), …`. The runtime allocates a fresh object
    /// whose `[[Prototype]]` is `callee.prototype` (or `null` when
    /// the callee has no `prototype` own property), invokes the
    /// callee with `this` bound to the new object, and writes the
    /// result. If the callee returns an object, that object becomes
    /// the result; otherwise the freshly allocated object is used,
    /// matching the spec's `OrdinaryCreateFromConstructor` behavior
    /// stripped down for the foundation slice.
    New => "NEW", counted(&[W, R, COUNT], 2), Call;
    /// Fixed-arity derived-class `super(arg0, …)` construction. Operands:
    /// `Register(dst), Register(callee), ConstIndex(argc), Register(arg0), …`.
    /// Unlike [`Self::New`], the current frame's `new.target` is forwarded to
    /// the superclass constructor.
    SuperConstruct => "SUPER_CONSTRUCT", counted(&[W, R, COUNT], 2), Call;
    /// Construct call with spread arguments. Operands:
    /// `Register(dst), Register(callee), Register(args)`. The args
    /// register holds a `Value::Array` whose elements become the
    /// constructor arguments, in order. Mirrors [`Self::CallSpread`]
    /// for `new C(...args)` style invocations.
    NewSpread => "NEW_SPREAD", Fixed(&[W, R, R]), Call;
    /// Derived-class `super(...args)` construct with spread
    /// arguments. Operands match [`Self::NewSpread`], but the VM
    /// forwards the current frame's `new.target` instead of using
    /// the superclass callee as `new.target`.
    SuperConstructSpread => "SUPER_CONSTRUCT_SPREAD", Fixed(&[W, R, R]), Call;
    /// Bind the derived-constructor `this` to the value produced by
    /// a `super(...)` call (§13.3.7.3 SuperCall, steps 7–9 —
    /// `BindThisValue`). Operand: `Register(src)`. Reads the super
    /// result from `src`, installs it as the frame's `this`, and marks
    /// `this` initialized. Throws a `ReferenceError` if `this` was
    /// already initialized (i.e. `super()` ran twice). A `this` held in
    /// a context slot binds through [`Op::BindThisContextSlot`]; the
    /// constructor's completion reads `this` through
    /// [`Op::ReturnDerived`].
    BindThisValue => "BIND_THIS_VALUE", Fixed(&[R]), Fallthrough;
    /// `super.name` read (§13.3.5 MakeSuperPropertyReference +
    /// GetValue). Operands: `Register(dst), Register(home),
    /// ConstIndex(name)`. Resolves against
    /// `Object.getPrototypeOf(home)` but invokes any accessor getter
    /// with the *current* frame's `this` as the receiver. Throws a
    /// ReferenceError if `this` is in the TDZ and a TypeError if the
    /// resolved super-base is `null`/`undefined`.
    LoadSuperProperty => "LOAD_SUPER_PROPERTY", Fixed(&[W, R, CONST]), Fallthrough;
    /// `super[key]` read — computed-key form of
    /// [`Self::LoadSuperProperty`]. Operands: `Register(dst),
    /// Register(home), Register(key)`.
    LoadSuperElement => "LOAD_SUPER_ELEMENT", Fixed(&[W, R, R]), Fallthrough;
    /// `super.name = value` write (§13.3.5 + §6.2.5.5 PutValue
    /// step 6.b). Operands: `Register(home), ConstIndex(name),
    /// Register(value)`. Resolves any accessor setter against
    /// `Object.getPrototypeOf(home)` and invokes it with the current
    /// `this` as receiver; otherwise writes an own data property onto
    /// `this`. TDZ / null-base errors match [`Self::LoadSuperProperty`].
    SetSuperProperty => "SET_SUPER_PROPERTY", Fixed(&[R, CONST, R]), Fallthrough;
    /// `super[key] = value` write — computed-key form of
    /// [`Self::SetSuperProperty`]. Operands: `Register(home),
    /// Register(key), Register(value)`.
    SetSuperElement => "SET_SUPER_ELEMENT", Fixed(&[R, R, R]), Fallthrough;
    /// `r<dst> = bool` — whether the global environment currently has a
    /// binding named by the string constant (script lexicals or a
    /// global-object property, own or inherited). Snapshot taken when a
    /// strict unresolved-identifier assignment evaluates its LHS
    /// reference, BEFORE the RHS runs (§6.2.5.6 PutValue over an
    /// unresolvable reference). Operands: `Register(dst),
    /// ConstIndex(name)`.
    GlobalBindingExists => "GLOBAL_BINDING_EXISTS", Fixed(&[W, CONST]), Fallthrough;
    /// Strict global store gated on a pre-RHS existence snapshot: when
    /// `r<exists>` is false the store throws the unresolved-identifier
    /// ReferenceError even if the RHS created the property meanwhile.
    /// Operands: `Register(value), ConstIndex(name), Register(exists)`.
    StoreGlobalChecked => "STORE_GLOBAL_CHECKED", Fixed(&[R, CONST, R]), Fallthrough;
    /// `r<dst> = ClassConstructor { ctor, prototype, statics }`.
    /// Operands: `Register(dst), Register(ctor), Register(prototype),
    /// Register(statics)`. Used by class lowering to package the
    /// constructor callable, instance-side prototype object, and
    /// static-side object into a single first-class value.
    MakeClass => "MAKE_CLASS", Fixed(&[W, R, R, R, R]), Fallthrough;
    /// `r<dst> = trailing-args-as-array`. Operand: `Register(dst)`.
    /// Reads the call's overflow argument list (the values past
    /// the declared `param_count`) that the dispatcher stashed on
    /// the current frame and materialises them as a fresh
    /// `JsArray`. Emitted by the compiler for the `...rest`
    /// parameter at function entry.
    CollectRest => "COLLECT_REST", Fixed(&[W]), Fallthrough;
    /// Return `undefined` from the current function. Convenience
    /// emitted at fall-through end of function bodies.
    ReturnUndefined => "RETURN_UNDEFINED", Fixed(&[]), Return;
    /// Return from a derived-class constructor (§10.2.2 `[[Construct]]`
    /// steps 10–12). Operands: `Register(value), Register(ctx),
    /// Imm32(coord)`.
    ///
    /// `value` is the completion value (`undefined` for a bare `return`
    /// or the fall-through end); `ctx` plus the [`crate::ContextCoord`]
    /// name the constructor's `DerivedThis` context slot. Both registers are
    /// read when this instruction executes, but the slot is read only when
    /// the frame actually completes: crossed `finally` blocks run first and
    /// may still call `super()` (directly or through an arrow). Then
    /// `[[Construct]]` yields `value` when it is an Object, the `this`
    /// binding when `value` is `undefined` (a hole raises `ReferenceError`),
    /// and raises `TypeError` otherwise. Both errors are raised after the
    /// frame is gone, so no handler of the returning function observes them.
    ReturnDerived => "RETURN_DERIVED", Fixed(&[R, R, COORD]), Return;

    /// `r<dst> = new JsObject()`. Operand: `dst`.
    NewObject => "NEW_OBJECT", Fixed(&[W]), Fallthrough;
    /// `r<dst> = r<obj>.<name>`. Operands: `dst, obj, name_const`.
    /// Missing property reads as `undefined`. Non-object receivers
    /// raise `TypeMismatch`.
    LoadProperty => "LOAD_PROPERTY", Fixed(&[W, R, CONST]), Fallthrough;
    /// `r<obj>.<name> = r<src>`. Operands:
    /// `obj, name_const, src, scratch_dst`.
    ///
    /// The fourth operand reserves a register that the runtime
    /// uses as the throwaway destination when an accessor setter is
    /// invoked on the receiver's prototype chain — the setter's
    /// completion value is discarded by §10.1.9 OrdinarySet, but the
    /// dispatch loop's `invoke` helper needs a register slot to
    /// write the return into. Data-property writes leave the slot
    /// untouched.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-ordinaryset>
    StoreProperty => "STORE_PROPERTY", Fixed(&[R, CONST, R, W]), Fallthrough;
    /// [`Op::StoreProperty`] with strict-mode PutValue failure
    /// semantics forced regardless of the executing function's own
    /// strictness. §15.7.1 — class heritage and computed-key
    /// expressions are strict code even when lowered inline into a
    /// sloppy function's frame.
    StorePropertyStrict => "STORE_PROPERTY_STRICT", Fixed(&[R, CONST, R, W]), Fallthrough;
    /// `r<dst> = delete r<obj>.<name>` (boolean result).
    /// Operands: `dst, obj, name_const`.
    DeleteProperty => "DELETE_PROPERTY", Fixed(&[W, R, CONST]), Fallthrough;
    /// `r<dst> = Object.getPrototypeOf(r<obj>)`. Operands:
    /// `dst, obj`. Returns `null` when no prototype is set;
    /// raises `TypeMismatch` for non-object receivers.
    GetPrototype => "GET_PROTOTYPE", Fixed(&[W, R]), Fallthrough;
    /// `Object.setPrototypeOf(r<obj>, r<proto>)`. Operands:
    /// `obj, proto`. `proto` may be a `Value::Object` or
    /// `Value::Null`. Other types raise `TypeMismatch`.
    SetPrototype => "SET_PROTOTYPE", Fixed(&[R, R]), Fallthrough;
    /// Build a fresh dense array from `elem_count` register
    /// operands. Operands: `dst, count, elem0, elem1, …`.
    NewArray => "NEW_ARRAY", counted(&[W, COUNT], 1), Fallthrough;
    /// `r<dst> = r<arr>[r<idx>]`. Operands: `dst, arr, idx`.
    /// `arr` must be `Value::Array`; `idx` must be `Value::Number`
    /// in `[0, u32::MAX]` (truncates to `u32`).
    LoadElement => "LOAD_ELEMENT", Fixed(&[W, R, R]), Fallthrough;
    /// `r<arr>[r<idx>] = r<src>`. Operands: `arr, idx, src`.
    StoreElement => "STORE_ELEMENT", Fixed(&[R, R, R]), Fallthrough;
    /// [`Op::StoreElement`] with strict-mode PutValue failure
    /// semantics forced (§15.7.1 — see [`Op::StorePropertyStrict`]).
    StoreElementStrict => "STORE_ELEMENT_STRICT", Fixed(&[R, R, R]), Fallthrough;
    /// `r<dst> = (r<lhs> in r<rhs>)`. Operands:
    /// `Register(dst), Register(lhs), Register(rhs)`.
    ///
    /// Implements ECMA-262 §13.10.1 (`RelationalExpression in
    /// ShiftExpression`). The right operand must be an Object;
    /// otherwise the dispatcher raises `TypeMismatch` (eventually
    /// `TypeError`). The left operand is coerced via §7.1.19
    /// ToPropertyKey: strings stay as-is, symbols stay as-is,
    /// numbers / booleans / null / undefined coerce to their display
    /// string. The runtime walks own + prototype-chain entries for
    /// the resolved key and writes a Boolean.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-relational-operators-runtime-semantics-evaluation>
    /// - <https://tc39.es/ecma262/#sec-hasproperty>
    HasProperty => "HAS_PROPERTY", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = (r<lhs> instanceof r<rhs>)`. Operands:
    /// `dst, lhs, rhs`. Foundation slice 19 semantics:
    ///
    /// - `rhs` carries a `prototype` property (set later by class
    ///   lowering): the runtime walks `lhs`'s prototype chain
    ///   looking for `rhs.prototype`.
    /// - When `rhs` is itself a plain object, the runtime treats
    ///   it as the "prototype to find" and walks `lhs`'s chain
    ///   looking for it directly. This keeps the opcode useful
    ///   before classes land.
    /// - Anything else returns `false`.
    Instanceof => "INSTANCEOF", Fixed(&[W, R, R]), Fallthrough;

    /// `r<dst> = eval(r<source>)` — direct eval (§19.2.1.1 PerformEval
    /// with `direct = true`). Operands: `Register(dst), Register(source),
    /// Register(ctx), Imm32(flags)`.
    ///
    /// A non-String `source` is the result unchanged. Otherwise the
    /// runtime compiles `source` against the context chain in `ctx` — the
    /// innermost context at the call site, or `undefined` — and runs the
    /// compiled `<main>` as a closure over `ctx` with the caller's `this`
    /// and `new.target`; its completion value lands in `dst`. The chain
    /// is the body's lexical heritage. A sloppy body's `var`s extend the
    /// first context on the chain whose scope sets
    /// [`crate::ScopeFlags::var_scope`], or the global environment when there is
    /// none.
    ///
    /// [`crate::EvalFlags`] encodes the direct caller's early-error context.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-performeval>
    Eval => "EVAL", Fixed(&[W, R, R, IMM]), Call;
    /// `r<dst> = (r<val> is the original %eval% intrinsic)`. Operands:
    /// `dst, val`. Lets a syntactic `eval(...)` site decide at runtime
    /// whether the resolved callee is the real `eval` (→ direct eval) or
    /// a shadowing value (→ an ordinary call), per §sec-function-calls
    /// step 6.a `SameValue(func, %eval%)`.
    IsEvalIntrinsic => "IS_EVAL_INTRINSIC", Fixed(&[W, R]), Fallthrough;

    /// `r<dst> = globalThis`. Operand: `Register(dst)`. Returns the
    /// active realm's `globalThis` object, which participates in ordinary
    /// identity and property operations.
    /// Global function calls resolve their callable before evaluating arguments.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-globalthis>
    LoadGlobalThis => "LOAD_GLOBAL_THIS", Fixed(&[W]), Fallthrough;

    /// `r<dst> = GetValue(ResolveBinding(const<name>))`.
    /// Throw `ReferenceError` when the
    /// global binding is unresolvable. Operands:
    /// `Register(dst), ConstIndex(name)`.
    ///
    /// The compiler emits this for free-identifier reads that did
    /// not resolve to a local, context slot or module import. Unresolvable
    /// reads throw in both strict and sloppy code. Intrinsic specialization
    /// follows the resulting callable identity at its ordinary call site.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-resolvebinding>
    /// - <https://tc39.es/ecma262/#sec-getvalue>
    LoadGlobalOrThrow => "LOAD_GLOBAL_OR_THROW", Fixed(&[W, CONST]), Fallthrough;

    /// `r<dst> = arguments` — materialise the current frame's
    /// incoming argument list as an arguments object. Operand:
    /// `Register(dst)`. The call boundary retains the activation's actual
    /// arguments. The compiler emits this operation when the implicit object
    /// must materialize (`needs_arguments = true`). Function metadata decides whether
    /// the object is strict/unmapped or sloppy/simple mapped.
    ///
    /// Spec: <https://tc39.es/ecma262/#sec-arguments-exotic-objects>
    /// (strict functions and non-simple parameter lists use
    /// the unmapped variant; sloppy simple-parameter functions may
    /// expose mapped indexed properties).
    /// Operands: `Register(dst), Register(ctx)`. `ctx` is the register the
    /// mapped formals' [`crate::ArgumentBindingStorage::Context`] entries name; for
    /// unmapped kinds it is read but ignored (the compiler passes `dst`).
    CollectArguments => "COLLECT_ARGUMENTS", Fixed(&[W, R]), Fallthrough;
    /// Read the activation's argument count while its implicit object is
    /// unobserved, or the live `length` property after materialization.
    /// Operand: `Register(dst)`.
    LoadArgumentsLength => "LOAD_ARGUMENTS_LENGTH", Fixed(&[W]), Fallthrough;
    /// Read an actual argument directly when the object remains unobserved
    /// and the key is an in-range index. Other keys materialize the activation's
    /// arguments object once and perform ordinary [[Get]]. Operands: dst, key.
    LoadArgumentsElement => "LOAD_ARGUMENTS_ELEMENT", Fixed(&[W, R]), Fallthrough;
    /// Read an actual through its live parameter context when mapped.
    /// Absent indices, non-index keys and a published arguments object
    /// require ordinary property semantics. Operands: dst, key, context.
    LoadMappedArgument => "LOAD_MAPPED_ARGUMENT", Fixed(&[W, R, R]), Fallthrough;

    /// `r<dst> = globalThis[const<name>]` returning `undefined` when
    /// the binding does not exist. Operands:
    /// `Register(dst), ConstIndex(name)`.
    ///
    /// Used by `typeof` on a free identifier so that
    /// `typeof Float16Array === "undefined"` evaluates to `true` per
    /// §13.5.3 (IsUnresolvableReference returns "undefined" rather
    /// than throwing).
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-typeof-operator>
    LoadGlobalOrUndefined => "LOAD_GLOBAL_OR_UNDEFINED", Fixed(&[W, CONST]), Fallthrough;

    /// Define/update a global `var` binding on `globalThis`.
    /// Operands: `ConstIndex(name), Register(value)`.
    ///
    /// This is distinct from `StoreProperty`: global declaration
    /// instantiation creates an own property on the global object and
    /// therefore ignores non-writable inherited properties.
    DefineGlobalVar => "DEFINE_GLOBAL_VAR", Fixed(&[CONST, R]), Fallthrough;

    /// `r<dst> = import.meta.resolve(r<spec>)`. Operands:
    /// `Register(dst), Register(specifier_reg)`.
    ///
    /// Resolves `specifier` against the active frame's
    /// `module_url` and writes the resulting absolute URL string.
    /// Foundation supports the relative-path form
    /// (`./foo` / `../bar`) and the absolute / `https://` /
    /// `file://` pass-through case; bare specifiers fall through
    /// to the loader's resolver when one is wired.
    ///
    /// # See also
    /// - <https://html.spec.whatwg.org/multipage/webappapis.html#hostmetagetimportmetaproperties>
    ImportMetaResolve => "IMPORT_META_RESOLVE", Fixed(&[W, R]), Fallthrough;

    /// `r<dst> = await import(r<spec>)` — runtime-resolved dynamic
    /// import. Operands: `Register(dst), Register(specifier_reg)`.
    ///
    /// Reads the string in `specifier_reg`, looks the result up
    /// against the active frame's module URL in the linker-built
    /// resolution table, and writes the target module's `module_env`
    /// into `dst`. Specifiers that aren't in the resolution table
    /// raise a `TypeError` (the foundation does not yet support
    /// re-entrant parse / compile / link for runtime-discovered
    /// modules — that's filed as part of the loader follow-up).
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-import-call-runtime-semantics-evaluation>
    ImportNamespaceDynamic => "IMPORT_NAMESPACE_DYNAMIC", Fixed(&[W, R, R]), Fallthrough;

    /// Resolve a linked module by canonical URL without evaluating it.
    /// Operands are Register(dst), ConstIndex(target_url), Imm32([NamespaceMode]).
    ImportNamespace => "IMPORT_NAMESPACE", Fixed(&[W, CONST, NAMESPACE_MODE]), Fallthrough;
    /// Evaluate the module with the canonical URL in the constant
    /// operand (and its not-yet-evaluated, non-deferred dependency
    /// closure, in post-order). Idempotent: a module whose body has
    /// already run is skipped. Operands: `Register(dst),
    /// ConstIndex(url)`. Emitted by
    /// the synthesised `<entry>` driver in place of an inline
    /// module-init call so eager evaluation and deferred force-eval
    /// share one guarded primitive.
    EvaluateModule => "EVALUATE_MODULE", Fixed(&[W, CONST]), Fallthrough;
    /// Mark the module with the canonical URL in the constant operand as
    /// evaluated, without running it. Operand: `ConstIndex(url)`. Emitted
    /// by the async `<entry>` driver around an explicit module-init call
    /// so deferred force-eval treats the module as already evaluated and
    /// does not re-run it.
    MarkModuleEvaluated => "MARK_MODULE_EVALUATED", Fixed(&[CONST]), Fallthrough;
    /// Merge host-provided star bindings into the current module's export table.
    /// Operands: `Register(module_env), Register(star_source)`. The linker
    /// completely resolves closed sources, which supply undefined here.
    StarReexport => "STAR_REEXPORT", Fixed(&[R, R]), Fallthrough;
    /// Read a live import through the target's export table. Operands:
    /// `Register(dst), ConstIndex(target_url), ConstIndex(name)`. Reading
    /// an uninitialized binding raises a ReferenceError (§9.1.1.5).
    LoadImportBinding => "LOAD_IMPORT_BINDING", Fixed(&[W, CONST, CONST]), Fallthrough;
    /// Load an intrinsic well-known symbol for a language operation.
    /// Operands are Register(dst) and a [`crate::WellKnown`] index. Ordinary JavaScript
    /// property reads still resolve the current Symbol binding.
    SymbolLoad => "SYMBOL_LOAD", Fixed(&[W, SYMBOL]), Fallthrough;
    /// `r<dst> = typeof r<src>`. Operands:
    /// `Register(dst), Register(src)`. Returns one of `"undefined"`,
    /// `"object"`, `"boolean"`, `"number"`, `"bigint"`, `"string"`,
    /// `"symbol"`, `"function"` per ECMA-262 §13.5.3.
    TypeOf => "TYPEOF", Fixed(&[W, R]), Fallthrough;
    /// `r<dst> = (typeof r<src> === <kind>)`, or its negation. Operands:
    /// `Register(dst), Register(src), Imm32(test)`, where `test` is a
    /// [`crate::TypeOfTest`] encoding. The compiler fuses `typeof x ===`/`!==`/
    /// `==`/`!=` against one of the eight `typeof` result spellings into
    /// this test, so no result string is produced.
    TestTypeOf => "TEST_TYPEOF", Fixed(&[W, R, IMM]), Fallthrough;
    /// `r<dst> = delete r<obj>[r<idx>]` (boolean result). Operands:
    /// `dst, obj, idx`. Indexed counterpart of
    /// [`Op::DeleteProperty`]; symbol- and string-keyed objects
    /// route to the matching delete path based on the value of
    /// `idx`.
    DeleteElement => "DELETE_ELEMENT", Fixed(&[W, R, R]), Fallthrough;
    /// Suspend the current async frame on the awaited value. Operands:
    /// `Register(dst), Register(src)`.
    ///
    /// The dispatcher reads `src`, wraps a non-promise value as
    /// `Promise.resolve(value)`, parks the current frame off the
    /// active stack, and attaches resume / reject handlers to the
    /// awaited promise. When the awaited promise fulfils, the
    /// resume handler enqueues an internal microtask that re-pushes
    /// the parked frame onto a fresh stack, writes the resolved
    /// value into `dst`, and continues from the next pc. Rejection
    /// re-enters the parked frame and immediately throws the
    /// rejection reason, threading through any in-frame `try`/
    /// `catch`/`finally` handlers exactly as a synchronous throw
    /// would.
    ///
    /// Only legal inside a function whose
    /// [`crate::Function::is_async`] flag is `true`; the compiler enforces
    /// this. The dispatcher does not validate the flag — the
    /// runtime simply uses the surrounding frame's async-state to
    /// decide where the suspension point's settlement lands.
    Await => "AWAIT", Fixed(&[W, R]), Suspend;
    /// `r<dst> = (r<x> == r<y>)`. Operands:
    /// `Register(dst), Register(x), Register(y)`. Implements
    /// ECMA-262 §7.2.13 `IsLooselyEqual` over operands the
    /// compiler has already coerced through
    /// `Op::ToPrimitive(default)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-islooselyequal>
    LooseEqual => "LOOSE_EQ", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = (r<x> != r<y>)`. Operands:
    /// `Register(dst), Register(x), Register(y)`. Negation of
    /// [`Self::LooseEqual`].
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-islooselyequal>
    LooseNotEqual => "LOOSE_NEQ", Fixed(&[W, R, R]), Fallthrough;
    /// `r<dst> = enumerable-string-keys(r<obj>)` — internal `for-in`
    /// snapshot. Operands: `Register(dst), Register(obj)`.
    ///
    /// The compiler supplies the result of ToObject and reuses it for
    /// deletion checks. The private array contains own and inherited
    /// enumerable string keys in traversal order and may be cached by shape.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-enumerate-object-properties>
    /// - <https://tc39.es/ecma262/#sec-for-in-and-for-of-statements>
    ForInKeys => "FOR_IN_KEYS", Fixed(&[W, R]), Fallthrough;
    /// Copy enumerable own properties of the source via CreateDataProperty.
    /// Operands are the fresh object, source and exclusion registers. An
    /// exclusion is undefined, a single property key or a private array of
    /// keys. Excluded keys are skipped before asking for a descriptor.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-copydataproperties>
    CopyDataProperties => "COPY_DATA_PROPERTIES", Fixed(&[R, R, R]), Fallthrough;
    /// `r<target>.[[DefineOwnProperty]](r<key>, r<desc>)`. Operands:
    /// `Register(target), Register(key), Register(desc)`.
    ///
    /// §10.1.6.1 OrdinaryDefineOwnProperty applied with the runtime
    /// descriptor object referenced by `desc` (read through full
    /// `[[Get]]` per §6.2.5.5 ToPropertyDescriptor). Spec primitive
    /// emitted by the compiler for class method installation and
    /// computed-key property definition; bypasses user shadows of
    /// `Object.defineProperty`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-ordinarydefineownproperty>
    /// - <https://tc39.es/ecma262/#sec-topropertydescriptor>
    DefineOwnProperty => "DEFINE_OWN_PROPERTY", Fixed(&[R, R, R]), Fallthrough;
    /// Define a class or object-literal member `r<value>` on `r<target>`
    /// under the property key `r<key>`: a data property `{ value, writable,
    /// enumerable, configurable: true }` (§10.2.8 DefineMethodProperty; §7.3.7
    /// for a field) or one accessor half `{ get | set, enumerable,
    /// configurable: true }` (§15.4.5), applied by DefinePropertyOrThrow. The descriptor is never
    /// an object, so nothing is read through `[[Get]]`. Operands:
    /// `Register(target), Register(key), Register(value),
    /// Imm32(MemberDefinition)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-definemethodproperty>
    /// - <https://tc39.es/ecma262/#sec-method-definitions-runtime-semantics-methoddefinitionevaluation>
    DefineMember => "DEFINE_MEMBER", Fixed(&[R, R, R, MEMBER_DEFINITION]), Fallthrough;
    /// `r<dst> = name in r<object>` for a constant, non-index property name:
    /// §13.10.1 with `HasProperty(object, name)`, a TypeError when `object`
    /// is not an Object. The site owns a load inline cache, whose handler
    /// for the receiver's shape answers presence without reading the value.
    /// Operands: `Register(dst), Register(object), ConstIndex(name)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-relational-operators-runtime-semantics-evaluation>
    HasNamedProperty => "HAS_NAMED_PROPERTY", Fixed(&[W, R, CONST]), Fallthrough;
    /// `yield r<src>` inside a generator body — pause the running
    /// frame and surface `r<src>` to the caller's `.next()` /
    /// iteration step. Operands:
    /// `Register(kind_dst), Register(value_dst), Register(src)`.
    ///
    /// On resume the runtime writes the resume kind into `kind_dst`
    /// (0 = next, 1 = throw, 2 = return) and the resume argument into
    /// `value_dst`, then continues at the next instruction. Abrupt
    /// resumes do not unwind anything themselves: the compiled code
    /// after the yield throws the value or performs the return.
    ///
    /// Only legal inside a function whose
    /// [`crate::Function::is_generator`] flag is `true`; the compiler
    /// enforces that.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-yield>
    Yield => "YIELD", Fixed(&[W, W, R]), Suspend;
    /// `r<dst> = ToPrimitive(r<src>, hint)`. Operands:
    /// Two registers followed by a [`crate::ToPrimitiveHint`] index.
    ///
    /// Primitive inputs are copied directly. For objects the caller keeps
    /// this PC while invoking `[Symbol.toPrimitive]` or the ordinary methods.
    /// Only a primitive result writes `dst`. A failed conversion throws from
    /// this instruction without publishing any intermediate object.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-toprimitive>
    /// - <https://tc39.es/ecma262/#sec-ordinarytoprimitive>
    ToPrimitive => "TO_PRIMITIVE", Fixed(&[W, R, HINT]), Fallthrough;

    /// Declare a global `var` binding if absent. Operands:
    /// `ConstIndex(name), Imm32(configurable)`.
    ///
    /// §9.1.1.4.17 CreateGlobalVarBinding — when `globalThis` has no
    /// own property `name` (and is extensible), define a writable /
    /// enumerable / configurable data property initialised to
    /// `undefined`. An existing own property is left untouched, so
    /// re-declaration (sibling scripts, Annex B extensions over a
    /// pre-existing global) never resets a live value.
    DeclareGlobalVar => "DECLARE_GLOBAL_VAR", Fixed(&[CONST, BINDING_FLAG]), Fallthrough;

    /// Read an identifier with no static binding that a sloppy direct eval
    /// may have introduced (§9.1.2.1 GetIdentifierReference). Operands:
    /// `Register(dst), Register(ctx), ConstIndex(name), Imm32(depth)`.
    ///
    /// Probes the eval extension of every context at hops `[0, depth)`
    /// from `ctx`, innermost first; the first extension holding `name`
    /// supplies the value. Otherwise reads the global Environment Record
    /// like [`Op::LoadGlobalOrThrow`] (`ReferenceError` when absent).
    LoadLookupGlobal => "LOAD_LOOKUP_GLOBAL", Fixed(&[W, R, CONST, DEPTH]), Fallthrough;

    /// PutValue counterpart of [`Op::LoadLookupGlobal`]. Operands:
    /// `Register(value), Register(ctx), ConstIndex(name), Imm32(mode)`,
    /// `mode` a packed [`LookupGlobalMode`] (`depth | strict << 31`).
    ///
    /// An extension hit at hops `[0, depth)` writes the entry; otherwise
    /// the global `SetMutableBinding` of [`Op::StoreGlobalBinding`] runs
    /// with the mode's strictness.
    StoreLookupGlobal => "STORE_LOOKUP_GLOBAL", Fixed(&[R, R, CONST, GLOBAL_MODE]), Fallthrough;

    /// `typeof` flavour of [`Op::LoadLookupGlobal`]. Operands:
    /// `Register(dst), Register(ctx), ConstIndex(name), Imm32(depth)`. An
    /// unresolvable name yields `undefined` instead of throwing (§13.5.3).
    TypeofLookupGlobal => "TYPEOF_LOOKUP_GLOBAL", Fixed(&[W, R, CONST, DEPTH]), Fallthrough;

    /// `delete` flavour of [`Op::LoadLookupGlobal`] — §19.2.1.3
    /// eval-created bindings are deletable. Operands: `Register(dst),
    /// Register(ctx), ConstIndex(name), Imm32(depth)`. An extension hit at
    /// hops `[0, depth)` removes the entry and yields `true`; otherwise
    /// the global delete runs (a global lexical yields `false`, an object
    /// property its `[[Delete]]` result).
    DeleteLookupGlobal => "DELETE_LOOKUP_GLOBAL", Fixed(&[W, R, CONST, DEPTH]), Fallthrough;

    /// Mint a Private Name carrier (§6.2.12) — a symbol whose
    /// `private_name` marker keeps it out of Proxy traps and arms
    /// the §7.3.28 extensibility check. Operands:
    /// `Register(dst), ConstIndex(description)`.
    NewPrivateName => "NEW_PRIVATE_NAME", Fixed(&[W, CONST]), Fallthrough;

    /// §9.1.1.4.18 CreateGlobalFunctionBinding. Operands:
    /// `ConstIndex(name), Register(value), Imm32(deletable)`.
    ///
    /// An absent or configurable existing own property is redefined
    /// as `{value, writable: true, enumerable: true, configurable:
    /// deletable}`; a non-configurable existing property must be a
    /// writable + enumerable data property (else `TypeError`,
    /// §9.1.1.4.16 CanDeclareGlobalFunction) and only receives the
    /// new value. Scripts pass `deletable = 0`, eval bodies `1`.
    DefineGlobalFunction => "DEFINE_GLOBAL_FUNCTION", Fixed(&[CONST, R, BINDING_FLAG]), Fallthrough;

    /// §9.1.1.4 CreateMutableBinding / CreateImmutableBinding on the
    /// global *declarative* record. Operands: `ConstIndex(name),
    /// Imm32(is_const)`.
    ///
    /// Validates §16.1.7 steps 4–5 first: an existing global lexical
    /// of the same name, a global `[[VarNames]]` entry, or a
    /// restricted global property (existing non-configurable own
    /// property of the global object) raises `SyntaxError`. The
    /// fresh cell starts as the TDZ hole.
    DeclareGlobalLex => "DECLARE_GLOBAL_LEX", Fixed(&[CONST, BINDING_FLAG]), Fallthrough;

    /// §9.1.1.4 global-environment `SetMutableBinding`. Operands:
    /// `Register(value), ConstIndex(name), Imm32(strict)`.
    ///
    /// The declarative record is consulted first (`const` →
    /// `TypeError`, TDZ hole → `ReferenceError`, else cell write),
    /// then the object record: an existing property receives the
    /// value; an absent one is a `ReferenceError` in strict mode and
    /// a fresh global property otherwise.
    StoreGlobalBinding => "STORE_GLOBAL_BINDING", Fixed(&[R, CONST, BINDING_FLAG]), Fallthrough;

    /// §9.1.1.4 global-declarative `InitializeBinding` — write the
    /// initializer value through a lexical cell created by
    /// [`Op::DeclareGlobalLex`], clearing its TDZ hole. Operands:
    /// `Register(value), ConstIndex(name)`.
    InitGlobalLex => "INIT_GLOBAL_LEX", Fixed(&[R, CONST]), Fallthrough;

    /// §16.1.7 GlobalDeclarationInstantiation steps 1–12 /
    /// §19.2.1.3 steps 5–11 — validate one declared name against the
    /// global environment *before any binding is created*, so a
    /// failing script instantiates nothing. Operands:
    /// `ConstIndex(name), Imm32(kind)` where kind 0 = lexical
    /// (SyntaxError on an existing lexical, `[[VarNames]]` entry, or
    /// restricted global property), 1 = var (SyntaxError on an
    /// existing lexical; TypeError when a fresh binding cannot be
    /// created on a non-extensible global), 2 = function (SyntaxError
    /// on an existing lexical; TypeError per §9.1.1.4.16
    /// CanDeclareGlobalFunction).
    ValidateGlobalDecl => "VALIDATE_GLOBAL_DECL", Fixed(&[CONST, DECLARATION_KIND]), Fallthrough;

    /// `r<dst> = ToObject(r<src>)` per §7.1.18. Primitives wrap in
    /// their `%X.prototype%` body with the matching internal data
    /// slot; objects pass through unchanged; `null` / `undefined`
    /// throw a TypeError. Operands: `Register(dst), Register(src)`.
    ///
    /// Emitted by the `with` statement lowering (§14.11.2 step 2)
    /// so a primitive scope expression resolves identifier lookups
    /// against its wrapper object.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-toobject>
    ToObject => "TO_OBJECT", Fixed(&[W, R]), Fallthrough;

    /// `r<dst> = ToNumeric(r<src>)` per §7.1.3, for an operand that
    /// is already primitive: Number and BigInt pass through,
    /// String / Boolean / null / undefined convert via ToNumber,
    /// and a Symbol throws TypeError. Emitted between the two
    /// `ToPrimitive` coercions of a numeric binary operator so
    /// `ToNumeric(lhs)` completes (and throws) before the right
    /// operand's `valueOf` runs (§13.15.3 ApplyStringOrNumeric
    /// BinaryOperator evaluation order). Operands:
    /// `Register(dst), Register(src)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-tonumeric>
    ToNumeric => "TO_NUMERIC", Fixed(&[W, R]), Fallthrough;

    /// `r<dst> = PrivateGet(r<obj>, r<key>)` per §7.3.31. `key`
    /// holds the class-evaluation private-name symbol. Resolves the
    /// private element on the receiver (own fields) or its
    /// prototype chain (methods / accessors): absent name throws
    /// TypeError (brand check), an accessor without a getter throws
    /// TypeError, an accessor with one invokes it with the receiver
    /// as `this`. Operands: `Register(dst), Register(obj),
    /// Register(key)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-privateget>
    PrivateGet => "PRIVATE_GET", Fixed(&[W, R, R]), Fallthrough;

    /// `PrivateSet(r<obj>, r<key>, r<value>)` per §7.3.32. Absent
    /// private name throws TypeError (brand check); a private
    /// method (data element found on the prototype side) throws
    /// TypeError; an accessor without a setter throws TypeError; an
    /// accessor with one invokes it; an own field writes in place.
    /// Operands: `Register(obj), Register(key), Register(value)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-privateset>
    PrivateSet => "PRIVATE_SET", Fixed(&[R, R, R]), Fallthrough;

    /// `yield*` delegating suspension per §27.5.3.7. Parks the
    /// generator frame with `r<src>` (the inner iterator result
    /// object) as the value surfaced verbatim from the outer
    /// `.next()`. On resume the runtime writes the resume kind code
    /// into `r<kind_dst>` (0 = next, 1 = throw, 2 = return) and the
    /// resume argument into `r<value_dst>` — abrupt resumes do NOT
    /// unwind the body; the compiled delegation loop forwards them
    /// to the inner iterator's `throw` / `return` method. Operands:
    /// `Register(kind_dst), Register(value_dst), Register(src)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-generator-function-definitions-runtime-semantics-evaluation>
    YieldDelegate => "YIELD_DELEGATE", Fixed(&[W, W, R]), Suspend;

    /// `CreateDataPropertyOrThrow(r<obj>, ToPropertyKey(r<key>),
    /// r<value>)` per §7.3.7 — defines an own
    /// `{writable, enumerable, configurable: true}` data property
    /// WITHOUT consulting setters on the prototype chain. Object
    /// literal property definitions lower through this (a
    /// `StoreProperty` would observably fire inherited setters,
    /// e.g. `Object.prototype.__proto__`). Operands:
    /// `Register(obj), Register(key), Register(value)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-createdatapropertyorthrow>
    DefineDataProperty => "DEFINE_DATA_PROPERTY", Fixed(&[R, R, R]), Fallthrough;

    /// `SetFunctionName(r<fn>, r<key>, prefix)` per §10.2.10 — names
    /// an anonymous function from a run-time property key: a Symbol
    /// key gives `"[description]"` (or `""` for a description-less
    /// symbol), anything else coerces to string; a non-empty prefix
    /// (`"get"` / `"set"`) prepends with a space. Operands:
    /// `Register(fn), Register(key), ConstIndex(prefix)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-setfunctionname>
    SetFunctionName => "SET_FUNCTION_NAME", Fixed(&[R, R, CONST]), Fallthrough;

    /// Class-definition runtime validation. Operands:
    /// `Imm32(kind), Register(reg)`.
    ///
    /// - kind 0 — §15.7.14 ClassDefinitionEvaluation step 6.f:
    ///   `extends` heritage must be `null` or a constructor
    ///   (arrows, generators, async functions and plain objects
    ///   throw TypeError before any prototype read).
    /// - kind 1 — §15.7.14 step 22 / ClassElementEvaluation: a
    ///   static element's computed key must not be `"prototype"`
    ///   (TypeError).
    ClassCheck => "CLASS_CHECK", Fixed(&[IMM, R]), Fallthrough;
    /// `ToPropertyKey dst, src` — §7.1.19 with full user coercion
    /// (`@@toPrimitive` / `valueOf` / `toString`): `dst` receives the
    /// canonical property key as a Symbol or String value. Class
    /// field definitions evaluate their computed names through this
    /// at class-definition time.
    ToPropertyKey => "TO_PROPERTY_KEY", Fixed(&[W, R]), Fallthrough;
    /// `Increment dst, src, delta` — §13.4.2 UpdateExpression
    /// numeric step: `dst = ToNumeric(src) + delta` where `delta` is
    /// the Imm32 `+1` / `-1`. BigInt operands stay BigInt
    /// (§6.1.6.2.7), Numbers fold as f64.
    Increment => "INCREMENT", Fixed(&[W, R, IMM]), Fallthrough;
    /// `PrivateBrandCheck obj, brand` — §7.3.31 PrivateElementFind
    /// own-only step for private METHODS / ACCESSORS: the receiver
    /// must carry the class's own brand marker (installed by
    /// InitializeInstanceElements after `super()` returns); a
    /// missing brand throws TypeError. Fields skip this (their own
    /// store lookup already fails).
    PrivateBrandCheck => "PRIVATE_BRAND_CHECK", Fixed(&[R, R]), Fallthrough;
    /// Read a context-slot binding that a sloppy direct eval may have
    /// shadowed. Operands: `Register(dst), Register(ctx), ConstIndex(name),
    /// Imm32(coord)`, `coord` a packed [`ContextCoord`].
    ///
    /// Probes the eval extension of every context at hops `[0, depth)`
    /// from `ctx`, innermost first; the first extension holding `name`
    /// supplies the value. Otherwise reads the slot with the TDZ check of
    /// [`Op::LoadContextSlotChecked`]. The declaring context's own
    /// extension is never probed: an eval `var` naming a slot of that
    /// scope rebinds the slot instead of creating an extension entry.
    LoadLookupSlot => "LOAD_LOOKUP_SLOT", Fixed(&[W, R, CONST, COORD]), Fallthrough;
    /// `GetTemplateObject dst, site_const` — §13.2.8.4: the frozen
    /// (with frozen non-enumerable `.raw`) template-strings object
    /// for tagged-template site `site_const`, cached realm-wide per
    /// site.
    GetTemplateObject => "GET_TEMPLATE_OBJECT", Fixed(&[W, TEMPLATE]), Fallthrough;
    /// Assign a context-slot binding that a sloppy direct eval may have
    /// shadowed, resolving the reference at the store. Operands:
    /// `Register(value), Register(ctx), ConstIndex(name), Imm32(coord),
    /// Imm32(fallback)`, `fallback` a [`BindingStoreFallback`].
    ///
    /// An extension hit at hops `[0, depth)` writes the entry; a miss
    /// applies `fallback` to the slot. An assignment whose right-hand side
    /// runs between resolution and store uses [`Op::ResolveLookupRef`] and
    /// [`Op::StoreRef`] instead (§13.15.2).
    StoreLookupSlot => "STORE_LOOKUP_SLOT", Fixed(&[R, R, CONST, COORD, FALLBACK]), Fallthrough;
    /// Resolve the base of an assignment target before its right-hand side
    /// runs (§13.15.2, §9.1.2.1). Operands: `Register(ref), Register(ctx),
    /// ConstIndex(name), Imm32(target)`, `target` a packed
    /// [`LookupRefTarget`].
    ///
    /// Writes the eval extension that holds `name` among hops
    /// `[0, depth)`; otherwise, for a slot target, the context at hop
    /// `depth`; otherwise `undefined` (a global reference). The value is
    /// engine-internal and consumed only by [`Op::StoreRef`].
    ResolveLookupRef => "RESOLVE_LOOKUP_REF", Fixed(&[W, R, CONST, REF_TARGET]), Fallthrough;
    /// PutValue through a base resolved by [`Op::ResolveLookupRef`].
    /// Operands: `Register(value), Register(ref), ConstIndex(name),
    /// Imm32(mode)`, `mode` a packed [`StoreRefMode`].
    ///
    /// An extension base sets `name`; an entry the right-hand side deleted
    /// is re-created by a sloppy store and raises `ReferenceError` in a
    /// strict one (§9.1.1.1.5). A context base stores `slots[mode.slot]`
    /// under `mode.fallback`. An `undefined` base runs the global
    /// `SetMutableBinding` of [`Op::StoreGlobalBinding`] with
    /// `mode.strict`; a strict store that must honour a pre-RHS
    /// unresolvable reference pairs [`Op::GlobalBindingExists`] with
    /// [`Op::StoreGlobalChecked`] instead.
    StoreRef => "STORE_REF", Fixed(&[R, R, CONST, REF_MODE]), Fallthrough;
    /// CreateMutableBinding(`name`, deletable = true) for a sloppy direct
    /// eval's `var` or function declaration that no scope slot holds
    /// (§19.2.1.3 step 16). Operands: `Register(ctx), ConstIndex(name),
    /// Imm32(var_depth)`.
    ///
    /// Gives the context at hop `var_depth` an eval extension when it has
    /// none, then adds `name = undefined` when the extension lacks it; an
    /// existing entry keeps its value.
    DeclareEvalVar => "DECLARE_EVAL_VAR", Fixed(&[R, CONST, DEPTH]), Fallthrough;
    /// `delete name` where `name` is a context-slot binding a sloppy direct
    /// eval may have shadowed. Operands: `Register(dst), Register(ctx),
    /// ConstIndex(name), Imm32(depth)`.
    ///
    /// An extension hit at hops `[0, depth)` removes the entry and yields
    /// `true`; a miss leaves the declarative slot intact and yields
    /// `false`.
    DeleteLookupSlot => "DELETE_LOOKUP_SLOT", Fixed(&[W, R, CONST, DEPTH]), Fallthrough;
    /// Set-or-create `name` in the eval extension of the context at hop
    /// `var_depth` (Annex B.3.3.3 function sync inside a sloppy eval;
    /// §9.1.1.1.5 re-creates an entry a `delete` removed). Operands:
    /// `Register(value), Register(ctx), ConstIndex(name),
    /// Imm32(var_depth)`.
    StoreVarScope => "STORE_VAR_SCOPE", Fixed(&[R, R, CONST, DEPTH]), Fallthrough;
    /// Build an ordinary object from a static-key literal
    /// (`{ a: x, b: y }`) in one step. Operands:
    /// `dst, count, first_key_const, value0, value1, …`. The keys are the
    /// `count` string constants starting at `first_key_const`, in property
    /// order; the compiler emits it only for distinct, non-index,
    /// non-`__proto__` data keys, so the result equals `NewObject` followed by
    /// one `DefineDataProperty` per key.
    NewObjectLiteral => "NEW_OBJECT_LITERAL", counted(&[W, COUNT, CONST], 1), Fallthrough;
    /// Build a fresh array from the constant array boilerplate
    /// `boilerplate_const`. Operands: `dst, boilerplate_const`. The compiler
    /// emits it only for literals whose every element is a primitive constant
    /// or a hole, so the result equals the matching `NewArray`; arrays of one
    /// site share the boilerplate's element storage until their first write.
    NewArrayBoilerplate => "NEW_ARRAY_BOILERPLATE", Fixed(&[W, CONST]), Fallthrough;
}
