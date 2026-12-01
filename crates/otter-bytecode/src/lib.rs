//! Otter foundation bytecode: container, opcode set, encoding, and dumps.
//!
//! This crate is the single source of truth for the new engine's
//! bytecode shape. It is consumed by `otter-compiler` (writers) and
//! `otter-vm` (readers / executors). It does **not** execute anything.
//!
//! # Contents
//! - [`Op`] — canonical opcode enum and executable operand contracts.
//! - [`FunctionCode`] / [`WordInstruction`] — authoritative compiler/wire
//!   wordcode and schema-driven operand access.
//! - [`Instruction`] — cold decoded wire/debug DTO.
//! - [`Function`] — one compiled function: registers, compiler wordcode,
//!   spans, scope descriptors, and constants index.
//! - [`ScopeDescriptor`] / [`SlotDescriptor`] — the static shape of every
//!   context a function creates; [`EvalCallerChain`] — the same descriptors
//!   along a live context chain, handed to the direct-eval compiler.
//! - [`ContextCoord`] and the other packed binding immediates, re-exported
//!   from [`opcode_schema`].
//! - [`BytecodeModule`] — top-level container the compiler emits and
//!   the VM consumes.
//! - [`VerifiedBytecodeModule`] — immutable admission proof carried by caches
//!   into the VM.
//! - [`commonjs`] — the CommonJS module wrapper text shared by the build-time
//!   builtin producer and the VM.
//! - [`disasm`] — text disassembler for CLI/debug output.
//! - [`dump`] — JSON dump for tooling and tests.
//! - [`opcode_schema`] — declarative opcode identity, wire-format, conservative
//!   effects, and tier-policy metadata.
//!
//! # Invariants
//! - An instruction's index in [`Function::code`] is its logical PC; spans
//!   inside [`Function::spans`] are sorted by logical PC.
//! - Decoded [`Instruction`] values and byte PCs never enter the hot execution
//!   representation.
//! - Compiler output is verified once at final VM admission; decoded cache
//!   artifacts retain the same proof through translation into VM execution
//!   records.
//! - Mnemonics are `SCREAMING_SNAKE_CASE` and match the strings the
//!   disassembler emits.
//! - [`Op`] discriminants own opcode bytes; [`opcode_schema`] rows, encoded
//!   wordcode and compiled call operands use the same current identity.
//! - Bindings live in registers or in context slots. A context slot is named
//!   by a register holding a context plus a [`ContextCoord`] hop count and
//!   slot; no instruction reads a register it does not name as an operand.
//! - Scope descriptors own their slot names, so a context's names stay
//!   valid after its chunk's constant pool is gone.
//!
//! # See also
//! - [Frontend and compilation](../../../docs/book/src/engine/frontend.md)

pub mod binary;
pub mod commonjs;
pub mod disasm;
pub mod dump;
pub mod encoding;
pub mod method_id;
pub mod opcode_audit;
pub mod opcode_schema;
pub mod scalar_semantics;
pub mod span_table;
pub mod verifier;
pub mod wordcode;

pub use opcode_schema::{
    BindingStoreFallback, ContextCoord, LookupGlobalMode, LookupRefTarget, MemberDefinition,
    MemberKind, StoreRefMode,
};
pub use span_table::{SpanIter, SpanTable};
pub use verifier::{
    BytecodeConstantKind, BytecodeRebaseError, BytecodeVerifyError, ScopeDescriptorDefect,
    VerifiedBytecodeModule, VerifiedFunction, verify_module, verify_module_at_base,
};

pub use wordcode::{
    FunctionCode, FunctionCodeBuilder, Instruction as WordInstruction,
    OperandView as WordOperandView,
};

use serde::{Deserialize, Serialize};

/// The canonical engine opcode set; each discriminant is its current wire tag.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    /// No operation. Used as a placeholder; cost: one dispatch tick.
    Nop,
    /// `r<dst> = undefined`.
    LoadUndefined,
    /// `r<dst> = <array hole sentinel>`.
    ///
    /// Emitted by the compiler for elision elements in array
    /// literals (`[1, , 3]`) so the resulting `Op::NewArray` /
    /// `Op::ArrayPush` operand carries the internal `Value::Hole`
    /// instead of an explicit `undefined`. User code never observes
    /// this register slot directly — every array read path maps
    /// `Value::Hole` back to `undefined` per ECMA-262 §10.4.2.
    LoadHole,
    /// Return from the current function with `r<src>` as the
    /// completion value.
    Return,
    /// `r<dst> = constants[k<idx>]` (string constant).
    LoadString,
    /// `r<dst> = constants[k<idx>]` (number constant).
    LoadNumber,
    /// `r<dst> = imm:i32` (small-integer immediate via
    /// `Operand::ConstIndex` — the constant pool holds the literal).
    LoadInt32,
    /// `r<dst> = constants[k<idx>]` (BigInt constant). The
    /// constant carries the literal's decimal digits without the
    /// trailing `n` suffix; the runtime parses them at load time
    /// into a `Value::BigInt`. Compile-time validation guarantees
    /// the digits are syntactically valid.
    LoadBigInt,
    /// `r<dst> = constants[k<idx>]` (RegExp constant). The constant
    /// carries the WTF-16 pattern body and the ASCII flag string
    /// (`"dgimsuvy"` subset). The runtime compiles the regex once at
    /// load time; subsequent loads of the same constant share the
    /// compiled engine via the constant pool slot.
    LoadRegExp,
    /// `r<dst> = new Promise(executor)`. Operands: `dst,
    /// executor_reg, scratch_dst`.
    ///
    /// Builds a fresh pending promise, materialises native
    /// `resolve` / `reject` closures that capture the promise,
    /// writes the promise into `dst`, then invokes `executor` with
    /// `[resolve, reject]`. The executor's return value lands in
    /// `scratch_dst` (and is ignored). If the executor throws
    /// synchronously the throw propagates as a runtime error
    /// today; spec-faithful "reject the promise" treatment lands
    /// when try/catch around native calls is wired.
    PromiseNew,
    /// `r<dst> = Promise.<name>(args...)`. Operands:
    /// `dst, name_const, argc, args...`. Variadic, same shape as
    /// the other namespace-call shortcuts. Resolves `<name>` against
    /// the Promise statics dispatcher; unknown names surface as
    /// `UnknownIntrinsic`.
    PromiseCall,
    /// `r<dst> = true`.
    LoadTrue,
    /// `r<dst> = false`.
    LoadFalse,
    /// `r<dst> = r<src>.length` (string operand). Returns Number.
    LoadLength,
    /// `r<dst> = r<recv>[r<idx>]` for string operand. Out-of-range
    /// yields the empty string.
    GetStringIndex,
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
    CallMethodValue,

    // Polymorphic binary operators. Operands: `dst, lhs, rhs`.
    // Handle Number+Number and String+String operand pairs;
    // mixed types raise `TypeMismatch` until later slices add
    // coercion.
    /// `r<dst> = r<lhs> + r<rhs>` (Number+Number or String+String).
    Add,
    /// `r<dst> = r<lhs> - r<rhs>` (Number+Number).
    Sub,
    /// `r<dst> = r<lhs> * r<rhs>` (Number+Number).
    Mul,
    /// `r<dst> = r<lhs> / r<rhs>` (Number+Number).
    Div,
    /// `r<dst> = r<lhs> % r<rhs>` (Number+Number).
    Rem,
    /// `r<dst> = -r<src>` (Number).
    Neg,
    /// `r<dst> = r<lhs> ** r<rhs>` (Number).
    Pow,
    /// `r<dst> = r<lhs> & r<rhs>` after `ToInt32` on both operands.
    BitwiseAnd,
    /// `r<dst> = r<lhs> | r<rhs>` after `ToInt32` on both operands.
    BitwiseOr,
    /// `r<dst> = r<lhs> ^ r<rhs>` after `ToInt32` on both operands.
    BitwiseXor,
    /// `r<dst> = ~r<src>` after `ToInt32`.
    BitwiseNot,
    /// `r<dst> = r<lhs> << (r<rhs> & 31)` after `ToInt32` /
    /// `ToUint32` per spec.
    Shl,
    /// `r<dst> = r<lhs> >> (r<rhs> & 31)` (arithmetic / sign-
    /// preserving shift).
    Shr,
    /// `r<dst> = r<lhs> >>> (r<rhs> & 31)` (logical / zero-fill
    /// shift). The result is `ToUint32`, so values that would
    /// overflow `i32` are returned as a `Double`.
    Ushr,
    /// `r<dst> = ToNumber(r<src>)` (foundation subset).
    ToNumber,
    /// `r<dst> = (r<lhs> === r<rhs>)`. Returns Boolean.
    Equal,
    /// `r<dst> = (r<lhs> !== r<rhs>)`. Returns Boolean.
    NotEqual,
    /// `r<dst> = (r<lhs> < r<rhs>)`. Number+Number or String+String.
    LessThan,
    /// `r<dst> = (r<lhs> <= r<rhs>)`.
    LessEq,
    /// `r<dst> = (r<lhs> > r<rhs>)`.
    GreaterThan,
    /// `r<dst> = (r<lhs> >= r<rhs>)`.
    GreaterEq,

    // Immediate-right binary operators. Operands: `dst, lhs, imm`, where `imm`
    // is a signed 32-bit integer standing for the `Number` right operand. The
    // compiler folds a right operand that is an integer-valued literal into
    // these, saving the separate `LoadInt32` the register form would need. The
    // left operand keeps full operator semantics (a `String` left operand of
    // `+` still concatenates, an object still coerces through `valueOf`).
    /// `r<dst> = r<lhs> + imm`.
    AddImm,
    /// `r<dst> = r<lhs> - imm`.
    SubImm,
    /// `r<dst> = r<lhs> & imm` after `ToInt32` on the left operand.
    BitwiseAndImm,
    /// `r<dst> = (r<lhs> < imm)`. Returns Boolean.
    LessThanImm,
    /// `r<dst> = (r<lhs> === imm)`. Returns Boolean.
    EqualImm,
    /// `r<dst> = (r<lhs> !== imm)`. Returns Boolean.
    NotEqualImm,

    /// `r<dst> = null`.
    LoadNull,
    /// `r<dst> = !ToBoolean(r<src>)`.
    LogicalNot,
    /// `r<dst> = ToBoolean(r<src>)` — explicit coercion used by
    /// branch operands the compiler cannot statically prove are
    /// boolean.
    ToBoolean,
    /// Unconditional relative branch: `pc += imm32(rel)`.
    /// Operand: `Imm32(signed_offset)`. Offset is relative to the
    /// **next** instruction.
    Jump,
    /// Branch when `ToBoolean(r<cond>)` is true. Operands:
    /// `Imm32(signed_offset), Register(cond)`.
    JumpIfTrue,
    /// Branch when `ToBoolean(r<cond>)` is false.
    JumpIfFalse,
    /// Branch when `r<cond>` is `null` or `undefined`. Used for
    /// nullish coalescing `??`.
    JumpIfNullish,
    /// `r<dst> = locals[idx]`. Operands:
    /// `Register(dst), Imm32(local_index)`.
    LoadLocal,
    /// `locals[idx] = r<src>`. Operands:
    /// `Register(src), Imm32(local_index)`.
    StoreLocal,
    /// Throw a `ReferenceError` for a TDZ-violating local read.
    /// Operand: `Imm32(local_index)`. Used until full lexical
    /// environments arrive.
    TdzError,

    /// `r<dst> = function-value(constants[k<idx>])` closing over no
    /// context. The constant is a [`Constant::FunctionId`] referencing
    /// [`BytecodeModule::functions`]. [`Op::LoadClosureContext`] in the
    /// created function's frames reads `undefined`.
    MakeFunction,
    /// `r<dst> = closure(constants[k<fn>], context = r<ctx>)`. Operands:
    /// `Register(dst), ConstIndex(fn), Register(ctx)`.
    ///
    /// `ctx` holds the innermost context at the creation site, or
    /// `undefined`. The closure keeps exactly that one context; every
    /// outer binding the function body reaches is a [`ContextCoord`] hop
    /// from it. An arrow function additionally snapshots the activation's
    /// `this` and `new.target` values, which are immutable per activation.
    /// Allocates and may trigger a collection; never re-enters JavaScript.
    MakeClosure,
    /// `r<dst> = context of SELF`. Operands: `Register(dst)`.
    ///
    /// Reads the context the running closure was created over by
    /// [`Op::MakeClosure`], or `undefined` when it closes over none. A
    /// closure's context never changes after creation, so the read is
    /// pure. A function emits it once, at entry, when it reaches an outer
    /// binding or creates a closure over its incoming context.
    LoadClosureContext,
    /// `r<dst> = SELF`, the exact closure being executed. Operands:
    /// `Register(dst)`.
    ///
    /// A named function expression initializes its own name binding
    /// (§15.2.5 funcEnv) from this value.
    LoadSelf,
    /// `r<dst> = new context of Function::scopes[scope]` with parent
    /// `r<parent>`. Operands: `Register(dst), Register(parent),
    /// Imm32(scope)`.
    ///
    /// `parent` holds the enclosing context or `undefined`. `scope`
    /// indexes the executing function's [`Function::scopes`]; the context
    /// records that `(function, scope)` identity so run-time errors and
    /// direct eval can name its slots. Each slot starts as the TDZ hole
    /// when [`SlotKind::initial_hole`] says so and as `undefined`
    /// otherwise; the eval extension starts `undefined`. Allocates and may
    /// trigger a collection; never re-enters JavaScript.
    CreateContext,
    /// `r<dst> = copy of the context in r<src>` — §14.7.4.4
    /// CreatePerIterationEnvironment. Operands: `Register(dst),
    /// Register(src)`.
    ///
    /// The copy has the source's scope identity, parent, and slot values
    /// (holes included). Only a scope without an eval extension
    /// (`has_extension == false`) is copied. Allocates and may trigger a
    /// collection; never re-enters JavaScript.
    CopyContext,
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
    LoadContextSlot,
    /// [`Op::LoadContextSlot`] with the TDZ check (§9.1.1.1.6
    /// GetBindingValue). Operands: `Register(dst), Register(ctx),
    /// Imm32(coord)`.
    ///
    /// A hole raises `ReferenceError` naming the slot from its scope
    /// descriptor; a [`SlotKind::DerivedThis`] slot raises the
    /// "`super()` not called" `ReferenceError` instead.
    LoadContextSlotChecked,
    /// `ctx^depth.slots[slot] = r<value>` — binding initialization,
    /// which may replace the TDZ hole. Operands: `Register(value),
    /// Register(ctx), Imm32(coord)`.
    ///
    /// Write-barriered. A plain memory store: no binding semantics, never
    /// throws.
    StoreContextSlot,
    /// Assignment to a context-slot binding (§9.1.1.1.5
    /// SetMutableBinding). Operands: `Register(value), Register(ctx),
    /// Imm32(coord)`.
    ///
    /// A hole raises `ReferenceError` naming the slot; otherwise the
    /// write-barriered store of [`Op::StoreContextSlot`] runs.
    StoreContextSlotChecked,
    /// BindThisValue (§9.1.1.3.1) for a derived-constructor `this` held in
    /// a context slot (captured by an arrow or visible to a direct eval).
    /// Operands: `Register(value), Register(ctx), Imm32(coord)`.
    ///
    /// A slot that no longer holds the hole raises `ReferenceError`
    /// (`super()` called twice); otherwise stores `value` with the write
    /// barrier. A register-held derived `this` uses [`Op::BindThisValue`].
    BindThisContextSlot,
    /// Variadic call. Operands: `dst, callee, argc, args...`. The callee
    /// receives `this = undefined`; a non-callable callee throws
    /// `TypeError`.
    Call,
    /// Proper tail call (§15.10.3). Same operands and receiver as
    /// [`Op::Call`]. Emitted only for a call in tail position of a strict
    /// body that is neither a generator nor async, with no construct
    /// between it and the return, and always followed by
    /// `ReturnValue dst`. The callee **replaces** the current activation,
    /// so a chain of tail calls runs in constant native stack. A
    /// constructing activation calls ordinarily into `dst`, and the
    /// following return completes it.
    TailCall,
    /// Variadic call with an explicit receiver. Operands:
    /// `dst, callee, this, argc, args...`. Used by
    /// `Function.prototype.call` / `apply` lowering.
    CallWithThis,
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
    /// aliases: the `reg` of every [`ArgumentBindingStorage::Context`]
    /// binding. A function without context-held mapped formals names any
    /// register there, and the operand is not consulted.
    CallForwardArguments,
    /// `r<dst> = bound function`. Operands:
    /// `dst, callee, this, argc, args...`. Builds a
    /// `Value::BoundFunction` that, when invoked, forwards to
    /// `callee` with `this` and `args` prepended to call-site
    /// arguments. Used by `Function.prototype.bind` lowering.
    BindFunction,
    /// `r<dst> = current frame's `this` value`. Operand: `dst`.
    /// Module top level binds `this` to `undefined` (foundation
    /// strict default).
    LoadThis,
    /// `r<dst> = current constructor call's `new.target`, or
    /// `undefined` when the active frame was not entered through
    /// `[[Construct]]`. Operand: `dst`.
    LoadNewTarget,
    /// Throw `r<src>` as an exception. Operand: `Register(src)`.
    /// The innermost entry of the function's handler table covering this
    /// instruction receives the value; with none, the frame is popped and
    /// the search continues in the caller. An exception that reaches the
    /// bottom of the call stack surfaces through the public API as
    /// `OtterError::Runtime` with `code = "UNCAUGHT"`.
    Throw,
    /// Create the intrinsic error selected by a kind string constant. Operands:
    /// `Register(dst), ConstIndex(kind), Register(message)`. Implicit language
    /// failures use the source realm's canonical prototype and message coercion,
    /// independently of mutable global constructor bindings.
    NewError,
    /// Park a generator after call-time parameter/body-instantiation
    /// prologue. No operands.
    GeneratorStart,

    /// `r<dst>, r<dst + 1> = GetIterator(r<src>)`. Operands:
    /// `Register(dst), Register(src)`. Writes the iterator record into the
    /// register pair at `dst`. An ordinary Array whose iteration is not
    /// observable keeps the array in `dst` and an int32 cursor in `dst + 1`,
    /// with no iterator object (fast-array iteration mode). Any other
    /// source keeps an internal iterator value in `dst` (`String` walks code
    /// units, user objects route through `[@@iterator]`) and `undefined` in
    /// `dst + 1`.
    GetIterator,
    /// `r<dst> = GetAsyncIterator(r<src>)`. Operands:
    /// `Register(dst), Register(src)`. The runtime first observes
    /// `[@@asyncIterator]`; when absent it falls back to a sync
    /// iterator value for async-from-sync delegation.
    GetAsyncIterator,
    /// Drive an iterator one step. Operands:
    /// `Register(value_dst), Register(done_dst), Register(iter)`, where
    /// `iter` names a [`Op::GetIterator`] register pair. Writes the next
    /// value into `value_dst` and a `Boolean` into `done_dst`; once
    /// `done_dst` is `true` the value is `undefined` and further calls keep
    /// returning `done = true`. A fast-array record advances its cursor in
    /// place and holds `true` as its cursor once exhausted.
    IteratorNext,
    /// §7.4.11 IteratorClose for a normal completion: a done iterator is
    /// left alone; otherwise its `return` runs and must produce an Object.
    /// Operands: `Register(iter)`, an iterator register pair.
    IteratorClose,
    /// §7.4.11 IteratorClose for a throw completion: a done iterator is
    /// left alone; otherwise its `return` runs and every error it raises
    /// is discarded, so the caller rethrows the original value. Operands:
    /// `Register(iter)`, an iterator register pair.
    IteratorCloseThrow,
    /// §7.4.11 AsyncIteratorClose steps 3-5: read the iterator's
    /// `return`, and call it when it is neither `undefined` nor `null`.
    /// Operands: `Register(result_dst), Register(called_dst),
    /// Register(iter)`. `called_dst` is `false` when there was no
    /// `return` to call, in which case the caller skips the await and
    /// the result check.
    AsyncIteratorReturn,
    /// §7.4.11 AsyncIteratorClose step 8: the awaited result of an
    /// iterator's `return` must be an Object. Operands:
    /// `Register(result)`.
    CheckIteratorResult,
    /// Append `r<value>` to the array in `r<arr>`. Operands:
    /// `Register(arr), Register(value)`. No result. Used by the
    /// spread lowering for array literals.
    ArrayPush,
    /// Append every value `r<iterable>` iterates to the array in `r<arr>`:
    /// one `...spread` element of an array literal or argument list
    /// (§13.2.4.1 ArrayAccumulation). Operands: `Register(arr),
    /// Register(iterable)`. No result. GetIterator and every step run the
    /// observable protocol unless it is proven built-in; a spread never
    /// closes its iterator.
    SpreadAppend,
    /// Variadic-by-array call. Operands:
    /// `Register(dst), Register(callee), Register(this),
    /// Register(args)`. The args register holds a `Value::Array`
    /// whose elements become the call arguments, in order. Used
    /// by spread in call expressions (`f(...arr)` and friends).
    CallSpread,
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
    New,
    /// Fixed-arity derived-class `super(arg0, …)` construction. Operands:
    /// `Register(dst), Register(callee), ConstIndex(argc), Register(arg0), …`.
    /// Unlike [`Self::New`], the current frame's `new.target` is forwarded to
    /// the superclass constructor.
    SuperConstruct,
    /// Construct call with spread arguments. Operands:
    /// `Register(dst), Register(callee), Register(args)`. The args
    /// register holds a `Value::Array` whose elements become the
    /// constructor arguments, in order. Mirrors [`Self::CallSpread`]
    /// for `new C(...args)` style invocations.
    NewSpread,
    /// Derived-class `super(...args)` construct with spread
    /// arguments. Operands match [`Self::NewSpread`], but the VM
    /// forwards the current frame's `new.target` instead of using
    /// the superclass callee as `new.target`.
    SuperConstructSpread,
    /// Bind the derived-constructor `this` to the value produced by
    /// a `super(...)` call (§13.3.7.3 SuperCall, steps 7–9 —
    /// `BindThisValue`). Operand: `Register(src)`. Reads the super
    /// result from `src`, installs it as the frame's `this`, and marks
    /// `this` initialized. Throws a `ReferenceError` if `this` was
    /// already initialized (i.e. `super()` ran twice). A `this` held in
    /// a context slot binds through [`Op::BindThisContextSlot`]; the
    /// constructor's completion reads `this` through
    /// [`Op::ReturnDerived`].
    BindThisValue,
    /// `super.name` read (§13.3.5 MakeSuperPropertyReference +
    /// GetValue). Operands: `Register(dst), Register(home),
    /// ConstIndex(name)`. Resolves against
    /// `Object.getPrototypeOf(home)` but invokes any accessor getter
    /// with the *current* frame's `this` as the receiver. Throws a
    /// ReferenceError if `this` is in the TDZ and a TypeError if the
    /// resolved super-base is `null`/`undefined`.
    LoadSuperProperty,
    /// `super[key]` read — computed-key form of
    /// [`Self::LoadSuperProperty`]. Operands: `Register(dst),
    /// Register(home), Register(key)`.
    LoadSuperElement,
    /// `super.name = value` write (§13.3.5 + §6.2.5.5 PutValue
    /// step 6.b). Operands: `Register(home), ConstIndex(name),
    /// Register(value)`. Resolves any accessor setter against
    /// `Object.getPrototypeOf(home)` and invokes it with the current
    /// `this` as receiver; otherwise writes an own data property onto
    /// `this`. TDZ / null-base errors match [`Self::LoadSuperProperty`].
    SetSuperProperty,
    /// `super[key] = value` write — computed-key form of
    /// [`Self::SetSuperProperty`]. Operands: `Register(home),
    /// Register(key), Register(value)`.
    SetSuperElement,
    /// `r<dst> = bool` — whether the global environment currently has a
    /// binding named by the string constant (script lexicals or a
    /// global-object property, own or inherited). Snapshot taken when a
    /// strict unresolved-identifier assignment evaluates its LHS
    /// reference, BEFORE the RHS runs (§6.2.5.6 PutValue over an
    /// unresolvable reference). Operands: `Register(dst),
    /// ConstIndex(name)`.
    GlobalBindingExists,
    /// Strict global store gated on a pre-RHS existence snapshot: when
    /// `r<exists>` is false the store throws the unresolved-identifier
    /// ReferenceError even if the RHS created the property meanwhile.
    /// Operands: `Register(value), ConstIndex(name), Register(exists)`.
    StoreGlobalChecked,
    /// `r<dst> = ClassConstructor { ctor, prototype, statics }`.
    /// Operands: `Register(dst), Register(ctor), Register(prototype),
    /// Register(statics)`. Used by class lowering to package the
    /// constructor callable, instance-side prototype object, and
    /// static-side object into a single first-class value.
    MakeClass,
    /// `r<dst> = trailing-args-as-array`. Operand: `Register(dst)`.
    /// Reads the call's overflow argument list (the values past
    /// the declared `param_count`) that the dispatcher stashed on
    /// the current frame and materialises them as a fresh
    /// `JsArray`. Emitted by the compiler for the `...rest`
    /// parameter at function entry.
    CollectRest,
    /// Return `r<src>` from the current function. Reuses
    /// [`Op::Return`] semantics in `<main>`; in nested calls the
    /// dispatcher pops the frame and writes the value into the
    /// caller's `return_register`.
    ReturnValue,
    /// Return `undefined` from the current function. Convenience
    /// emitted at fall-through end of function bodies.
    ReturnUndefined,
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
    ReturnDerived,

    /// `r<dst> = new JsObject()`. Operand: `dst`.
    NewObject,
    /// `r<dst> = r<obj>.<name>`. Operands: `dst, obj, name_const`.
    /// Missing property reads as `undefined`. Non-object receivers
    /// raise `TypeMismatch`.
    LoadProperty,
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
    StoreProperty,
    /// [`Op::StoreProperty`] with strict-mode PutValue failure
    /// semantics forced regardless of the executing function's own
    /// strictness. §15.7.1 — class heritage and computed-key
    /// expressions are strict code even when lowered inline into a
    /// sloppy function's frame.
    StorePropertyStrict,
    /// `r<dst> = delete r<obj>.<name>` (boolean result).
    /// Operands: `dst, obj, name_const`.
    DeleteProperty,
    /// `r<dst> = Object.getPrototypeOf(r<obj>)`. Operands:
    /// `dst, obj`. Returns `null` when no prototype is set;
    /// raises `TypeMismatch` for non-object receivers.
    GetPrototype,
    /// `Object.setPrototypeOf(r<obj>, r<proto>)`. Operands:
    /// `obj, proto`. `proto` may be a `Value::Object` or
    /// `Value::Null`. Other types raise `TypeMismatch`.
    SetPrototype,
    /// Build a fresh dense array from `elem_count` register
    /// operands. Operands: `dst, count, elem0, elem1, …`.
    NewArray,
    /// `r<dst> = r<arr>[r<idx>]`. Operands: `dst, arr, idx`.
    /// `arr` must be `Value::Array`; `idx` must be `Value::Number`
    /// in `[0, u32::MAX]` (truncates to `u32`).
    LoadElement,
    /// `r<arr>[r<idx>] = r<src>`. Operands: `arr, idx, src`.
    StoreElement,
    /// [`Op::StoreElement`] with strict-mode PutValue failure
    /// semantics forced (§15.7.1 — see [`Op::StorePropertyStrict`]).
    StoreElementStrict,
    /// `r<dst> = r<arr>.length`. Operands: `dst, arr`.
    ArrayLength,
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
    HasProperty,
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
    Instanceof,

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
    /// [`ScopeFlags::var_scope`], or the global environment when there is
    /// none.
    ///
    /// `flags` carries the call site's §19.2.1.1 early-error context:
    /// bit 0 — declaring `arguments` is forbidden (parameter initializer
    /// of a function that binds `arguments`); bit 1 — inside a parameter
    /// initializer; bit 2 — `new.target` allowed; bit 3 — inside a class
    /// field initializer; bit 4 — `super.x` allowed; bit 5 — `super()`
    /// allowed. Other bits are zero.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-performeval>
    Eval,
    /// `r<dst> = (r<val> is the original %eval% intrinsic)`. Operands:
    /// `dst, val`. Lets a syntactic `eval(...)` site decide at runtime
    /// whether the resolved callee is the real `eval` (→ direct eval) or
    /// a shadowing value (→ an ordinary call), per §sec-function-calls
    /// step 6.a `SameValue(func, %eval%)`.
    IsEvalIntrinsic,

    /// `r<dst> = globalThis`. Operand: `Register(dst)`. Returns the
    /// active realm's `globalThis` object, which participates in ordinary
    /// identity and property operations.
    /// Global function calls resolve their callable before evaluating arguments.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-globalthis>
    LoadGlobalThis,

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
    LoadGlobalOrThrow,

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
    /// mapped formals' [`ArgumentBindingStorage::Context`] entries name; for
    /// unmapped kinds it is read but ignored (the compiler passes `dst`).
    CollectArguments,
    /// Read the activation's argument count while its implicit object is
    /// unobserved, or the live `length` property after materialization.
    /// Operand: `Register(dst)`.
    LoadArgumentsLength,
    /// Read an actual argument directly when the object remains unobserved
    /// and the key is an in-range index. Other keys materialize the activation's
    /// arguments object once and perform ordinary [[Get]]. Operands: dst, key.
    LoadArgumentsElement,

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
    LoadGlobalOrUndefined,

    /// Define/update a global `var` binding on `globalThis`.
    /// Operands: `ConstIndex(name), Register(value)`.
    ///
    /// This is distinct from `StoreProperty`: global declaration
    /// instantiation creates an own property on the global object and
    /// therefore ignores non-writable inherited properties.
    DefineGlobalVar,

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
    ImportMetaResolve,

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
    ImportNamespaceDynamic,

    /// Load an imported module's `module_env` object.
    /// Operands: `Register(dst), ConstIndex(target_const)`.
    ///
    /// The constant pool slot at `target_const` is a
    /// [`Constant::String`] holding the target module's canonical
    /// URL. The host resolved the request — specifier plus any
    /// `type` import attribute — before compilation, so the
    /// instruction names its target outright and the dispatcher
    /// writes `Value::Object(module_env)` into `dst` with a single
    /// lookup. A specifier alone would not identify the target: the
    /// same specifier imported under two types has two.
    ///
    /// Used by:
    /// - The `<entry>` synthesised driver to allocate fresh
    ///   `module_env` objects per module before invoking each
    ///   `<module-init>`.
    /// - `import * as ns from "./other.ts"` lowering — the load
    ///   binds `ns` to the source module's `module_env` directly.
    /// - `import { x } from "./other.ts"` lowering — the compiler
    ///   loads the source `module_env` once at the top of the
    ///   importing module's body, hoists the result into a module
    ///   context slot, then emits per-reference `LoadProperty` against
    ///   it. Live bindings fall out: every read traverses the
    ///   exporter's current `module_env.x`.
    /// - `import("./literal.ts")` (literal-string dynamic import).
    ///   The slice rejects non-literal `import(expr)` at compile
    ///   time so this is the only dynamic-import path the runtime
    ///   needs to support today.
    ImportNamespace,
    /// Resolve the *deferred* namespace object for a module imported
    /// via `import defer * as ns from "x"` and write it to `r<dst>`.
    /// Operands: `Register(dst), ConstIndex(target_url)`. Unlike
    /// [`Op::ImportNamespace`], the target module's body is **not**
    /// evaluated here; the returned exotic object triggers evaluation
    /// on first access (TC39 import defer).
    ImportNamespaceDeferred,
    /// Evaluate the module with the canonical URL in the constant
    /// operand (and its not-yet-evaluated, non-deferred dependency
    /// closure, in post-order). Idempotent: a module whose body has
    /// already run is skipped. Operands: `Register(dst),
    /// ConstIndex(url)`. Emitted by
    /// the synthesised `<entry>` driver in place of an inline
    /// module-init call so eager evaluation and deferred force-eval
    /// share one guarded primitive.
    EvaluateModule,
    /// Mark the module with the canonical URL in the constant operand as
    /// evaluated, without running it. Operand: `ConstIndex(url)`. Emitted
    /// by the async `<entry>` driver around an explicit module-init call
    /// so deferred force-eval treats the module as already evaluated and
    /// does not re-run it.
    MarkModuleEvaluated,
    /// Star re-export: copy each enumerable own **string** key of the
    /// source module environment `r<src>` onto the target module
    /// environment `r<target>`, excluding `"default"` and any key the
    /// target already owns. Operands: `Register(target), Register(src)`.
    ///
    /// Lowers `export * from "mod"` (§16.2.3.7 GetExportedNames star
    /// expansion) in the copy-at-evaluation module model: explicit
    /// local exports take precedence (skip-if-present), and `default`
    /// is never propagated through a star re-export.
    StarReexport,
    /// Resolve the Module Namespace Exotic Object (ECMA-262 §10.4.6)
    /// of an imported module and write it to `r<dst>`.
    /// Operands: `Register(dst), ConstIndex(target_url)`.
    /// Distinct from [`Op::ImportNamespace`], which yields the raw
    /// module environment used for named-import indirection; this
    /// yields the exotic object bound by `import * as ns` /
    /// `export * as ns`.
    ModuleNamespaceObject,
    /// Read named import binding `name` from the module environment in
    /// `r<record>` and write it to `r<dst>`. Operands:
    /// `Register(dst), Register(record), ConstIndex(name)`. Unlike
    /// [`Op::LoadProperty`], a binding still in its TDZ (the slot holds
    /// the hole) raises a `ReferenceError` (§9.1.1.5 GetBindingValue).
    LoadImportBinding,
    /// Wrap the value in `r<src>` as a fulfilled `Promise` and
    /// write to `r<dst>`. Operands:
    /// `Register(dst), Register(src)`.
    ///
    /// Used by the literal-string dynamic-import lowering: after
    /// [`Op::ImportNamespace`] resolves the namespace synchronously
    /// the compiler wraps the result in a pre-fulfilled promise so
    /// the surface matches `import("./x").then(ns => ...)`.
    PromiseFulfilledOf,

    /// `r<dst> = Temporal.<member>` (read accessor). Operand pair:
    /// `Register(dst), ConstIndex(member)`.
    TemporalLoad,
    /// Build a fresh `Map` / `Set` / `WeakMap` / `WeakSet`. Operands:
    /// `Register(dst), ConstIndex(kind_const), Register(iterable)`.
    /// `kind_const` is a string constant naming the collection kind
    /// (`"Map"`, `"Set"`, `"WeakMap"`, `"WeakSet"`); `iterable` is
    /// either `Value::Undefined` (no seed) or a `Value::Array` whose
    /// elements seed the collection. For `Map` / `WeakMap` each
    /// seed element must itself be a 2-element array `[key, value]`;
    /// for `Set` / `WeakSet` each element is added directly.
    NewCollection,
    /// Build a fresh `WeakRef`. Operands:
    /// `Register(dst), Register(target)`.
    ///
    /// The runtime validates that `target` can be held weakly by the
    /// current migrated GC value model.
    NewWeakRef,
    /// Build a fresh `FinalizationRegistry`. Operands:
    /// `Register(dst), Register(cleanup_callback)`.
    ///
    /// The runtime validates that `cleanup_callback` is callable.
    NewFinalizationRegistry,
    /// `r<dst> = Symbol.<name>` (well-known symbol read). Operands:
    /// `Register(dst), ConstIndex(name)`. Lowered by the compiler
    /// for static-member access on the `Symbol` namespace; the
    /// runtime resolves `<name>` against the well-known table per
    /// ECMA-262 §6.1.5.1.
    SymbolLoad,
    /// `r<dst> = typeof r<src>`. Operands:
    /// `Register(dst), Register(src)`. Returns one of `"undefined"`,
    /// `"object"`, `"boolean"`, `"number"`, `"bigint"`, `"string"`,
    /// `"symbol"`, `"function"` per ECMA-262 §13.5.3.
    TypeOf,
    /// `r<dst> = (typeof r<src> === <kind>)`, or its negation. Operands:
    /// `Register(dst), Register(src), Imm32(test)`, where `test` is a
    /// [`TypeOfTest`] encoding. The compiler fuses `typeof x ===`/`!==`/
    /// `==`/`!=` against one of the eight `typeof` result spellings into
    /// this test, so no result string is produced.
    TestTypeOf,
    /// `r<dst> = delete r<obj>[r<idx>]` (boolean result). Operands:
    /// `dst, obj, idx`. Indexed counterpart of
    /// [`Op::DeleteProperty`]; symbol- and string-keyed objects
    /// route to the matching delete path based on the value of
    /// `idx`.
    DeleteElement,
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
    /// [`Function::is_async`] flag is `true`; the compiler enforces
    /// this. The dispatcher does not validate the flag — the
    /// runtime simply uses the surrounding frame's async-state to
    /// decide where the suspension point's settlement lands.
    Await,
    /// `r<dst> = Object.is(r<x>, r<y>)`. Operands:
    /// `Register(dst), Register(x), Register(y)`. Dispatches to
    /// ECMA-262 §7.2.11 `SameValue` via
    /// [`otter_vm::abstract_ops::same_value`]. Distinguishes
    /// `+0` / `-0` and treats `NaN` as equal to itself.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-samevalue>
    /// - <https://tc39.es/ecma262/#sec-object.is>
    SameValue,
    /// `r<dst> = (r<x> == r<y>)`. Operands:
    /// `Register(dst), Register(x), Register(y)`. Implements
    /// ECMA-262 §7.2.13 `IsLooselyEqual` over operands the
    /// compiler has already coerced through
    /// `Op::ToPrimitive(default)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-islooselyequal>
    LooseEqual,
    /// `r<dst> = (r<x> != r<y>)`. Operands:
    /// `Register(dst), Register(x), Register(y)`. Negation of
    /// [`Self::LooseEqual`].
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-islooselyequal>
    LooseNotEqual,
    /// `r<dst> = String(args...)` / `String.<name>(args...)`.
    /// Operands: `Register(dst), ConstIndex(name), ConstIndex(argc),
    /// Register(arg0), …`.
    ///
    /// Variadic. Empty `name` (sentinel) selects the constructor
    /// form (coerces argument via §7.1.17 ToString); otherwise the
    /// runtime dispatches `fromCharCode` / `fromCodePoint` via
    /// `r<dst> = BigInt(args...)` / `BigInt.<name>(args...)`.
    /// Operands: `Register(dst), ConstIndex(name), ConstIndex(argc),
    /// Register(arg0), …`.
    ///
    /// Variadic. Empty `name` (sentinel) selects the constructor
    /// form; otherwise the runtime dispatches against
    /// [`crate::bigint::dispatch::call`] for `asIntN` / `asUintN`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-bigint-constructor>
    BigIntCall,
    /// `r<dst> = enumerable-string-keys(r<obj>)` — internal `for-in`
    /// snapshot. Operands: `Register(dst), Register(obj)`.
    ///
    /// §14.7.5.6 EnumerateObjectProperties: collect the enumerable
    /// own + inherited String-typed property keys of `obj` into a
    /// fresh array, walking the prototype chain and de-duplicating.
    /// The dispatcher uses the same helper that backs `for (k in o)`
    /// — it is **not** an alias for `Object.keys`, which is own-only.
    ///
    /// Spec primitive: emitted only by the compiler for `for-in`
    /// lowering. Not user-observable as a method name and therefore
    /// not interceptable by shadowing `Object.<anything>`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-enumerate-object-properties>
    /// - <https://tc39.es/ecma262/#sec-for-in-and-for-of-statements>
    ForInKeys,
    /// `r<target>` ←` enumerable own properties of r<src>`. Operands:
    /// `Register(target), Register(src)`.
    ///
    /// §7.3.31 CopyDataProperties: copy each enumerable own string-
    /// (and symbol-) keyed property of `src` onto `target` via
    /// `[[Set]]`. Null / undefined sources are no-ops. Spec primitive
    /// used by the compiler to lower `{ ...source }` object spread
    /// and rest binding patterns. Routes around any user shadow of
    /// `Object.assign`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-copydataproperties>
    CopyDataProperties,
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
    DefineOwnProperty,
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
    DefineMember,
    /// `r<dst> = name in r<object>` for a constant, non-index property name:
    /// §13.10.1 with `HasProperty(object, name)`, a TypeError when `object`
    /// is not an Object. The site owns a load inline cache, whose handler
    /// for the receiver's shape answers presence without reading the value.
    /// Operands: `Register(dst), Register(object), ConstIndex(name)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-relational-operators-runtime-semantics-evaluation>
    HasNamedProperty,
    /// `r<dst> = ArrayBuffer(args...)` / `ArrayBuffer.<name>(args...)`.
    /// Operands: `Register(dst), ConstIndex(name), ConstIndex(argc),
    /// Register(arg0), …`.
    ///
    /// Empty `name` selects the constructor (§25.1.4.1
    /// `ArrayBuffer(length, options?)`); otherwise the runtime
    /// dispatches `isView` per §25.1.4.3 against
    /// [`crate::binary::dispatch::array_buffer_call`].
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-arraybuffer-constructor>
    ArrayBufferCall,
    /// `r<dst> = new DataView(args...)`. Operands:
    /// `Register(dst), ConstIndex(name), ConstIndex(argc),
    /// Register(arg0), …`.
    ///
    /// Empty `name` selects the constructor (§25.3.1.1
    /// `DataView(buffer, byteOffset?, byteLength?)`). DataView has
    /// no spec-defined static methods; non-empty `name` raises
    /// `UnknownIntrinsic`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-dataview-constructor>
    DataViewCall,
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
    /// [`Function::is_generator`] flag is `true`; the compiler
    /// enforces that.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-yield>
    Yield,
    /// `r<dst> = SharedArrayBuffer(args...)`. Operands:
    /// `Register(dst), ConstIndex(name), ConstIndex(argc),
    /// Register(arg0), …`.
    ///
    /// Empty `name` selects the §25.2.1 constructor; otherwise
    /// dispatches `SharedArrayBuffer.<static>` (none today;
    /// reserved).
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-sharedarraybuffer-constructor>
    SharedArrayBufferCall,
    /// `r<dst> = ToPrimitive(r<src>, hint)`. Operands:
    /// `Register(dst), Register(src), ConstIndex(hint_const)`.
    ///
    /// `hint_const` references a [`Constant::String`] holding one
    /// of `"default"`, `"number"`, or `"string"` per §7.1.1 step 4.
    ///
    /// Already-primitive `src` short-circuits: the dispatcher writes
    /// `src` to `dst` and advances pc. Otherwise the dispatcher
    /// drives a multi-stage ladder over `[Symbol.toPrimitive]` and
    /// the OrdinaryToPrimitive `valueOf` / `toString` chain. The
    /// stages are tracked on the active frame's
    /// [`Frame::pending_to_primitive`](otter_vm::Frame) slot; pc
    /// stays on this opcode until the ladder produces a primitive
    /// value (or every stage is exhausted, in which case the
    /// dispatcher raises `TypeMismatch`).
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-toprimitive>
    /// - <https://tc39.es/ecma262/#sec-ordinarytoprimitive>
    ToPrimitive,

    /// Declare a global `var` binding if absent. Operands:
    /// `ConstIndex(name), Imm32(configurable)`.
    ///
    /// §9.1.1.4.17 CreateGlobalVarBinding — when `globalThis` has no
    /// own property `name` (and is extensible), define a writable /
    /// enumerable / configurable data property initialised to
    /// `undefined`. An existing own property is left untouched, so
    /// re-declaration (sibling scripts, Annex B extensions over a
    /// pre-existing global) never resets a live value.
    DeclareGlobalVar,

    /// Read an identifier with no static binding that a sloppy direct eval
    /// may have introduced (§9.1.2.1 GetIdentifierReference). Operands:
    /// `Register(dst), Register(ctx), ConstIndex(name), Imm32(depth)`.
    ///
    /// Probes the eval extension of every context at hops `[0, depth)`
    /// from `ctx`, innermost first; the first extension holding `name`
    /// supplies the value. Otherwise reads the global Environment Record
    /// like [`Op::LoadGlobalOrThrow`] (`ReferenceError` when absent).
    LoadLookupGlobal,

    /// PutValue counterpart of [`Op::LoadLookupGlobal`]. Operands:
    /// `Register(value), Register(ctx), ConstIndex(name), Imm32(mode)`,
    /// `mode` a packed [`LookupGlobalMode`] (`depth | strict << 31`).
    ///
    /// An extension hit at hops `[0, depth)` writes the entry; otherwise
    /// the global `SetMutableBinding` of [`Op::StoreGlobalBinding`] runs
    /// with the mode's strictness.
    StoreLookupGlobal,

    /// `typeof` flavour of [`Op::LoadLookupGlobal`]. Operands:
    /// `Register(dst), Register(ctx), ConstIndex(name), Imm32(depth)`. An
    /// unresolvable name yields `undefined` instead of throwing (§13.5.3).
    TypeofLookupGlobal,

    /// `delete` flavour of [`Op::LoadLookupGlobal`] — §19.2.1.3
    /// eval-created bindings are deletable. Operands: `Register(dst),
    /// Register(ctx), ConstIndex(name), Imm32(depth)`. An extension hit at
    /// hops `[0, depth)` removes the entry and yields `true`; otherwise
    /// the global delete runs (a global lexical yields `false`, an object
    /// property its `[[Delete]]` result).
    DeleteLookupGlobal,

    /// Mint a Private Name carrier (§6.2.12) — a symbol whose
    /// `private_name` marker keeps it out of Proxy traps and arms
    /// the §7.3.28 extensibility check. Operands:
    /// `Register(dst), ConstIndex(description)`.
    NewPrivateName,

    /// §9.1.1.4.18 CreateGlobalFunctionBinding. Operands:
    /// `ConstIndex(name), Register(value), Imm32(deletable)`.
    ///
    /// An absent or configurable existing own property is redefined
    /// as `{value, writable: true, enumerable: true, configurable:
    /// deletable}`; a non-configurable existing property must be a
    /// writable + enumerable data property (else `TypeError`,
    /// §9.1.1.4.16 CanDeclareGlobalFunction) and only receives the
    /// new value. Scripts pass `deletable = 0`, eval bodies `1`.
    DefineGlobalFunction,

    /// §9.1.1.4 CreateMutableBinding / CreateImmutableBinding on the
    /// global *declarative* record. Operands: `ConstIndex(name),
    /// Imm32(is_const)`.
    ///
    /// Validates §16.1.7 steps 4–5 first: an existing global lexical
    /// of the same name, a global `[[VarNames]]` entry, or a
    /// restricted global property (existing non-configurable own
    /// property of the global object) raises `SyntaxError`. The
    /// fresh cell starts as the TDZ hole.
    DeclareGlobalLex,

    /// §9.1.1.4 global-environment `SetMutableBinding`. Operands:
    /// `Register(value), ConstIndex(name), Imm32(strict)`.
    ///
    /// The declarative record is consulted first (`const` →
    /// `TypeError`, TDZ hole → `ReferenceError`, else cell write),
    /// then the object record: an existing property receives the
    /// value; an absent one is a `ReferenceError` in strict mode and
    /// a fresh global property otherwise.
    StoreGlobalBinding,

    /// §9.1.1.4 global-declarative `InitializeBinding` — write the
    /// initializer value through a lexical cell created by
    /// [`Op::DeclareGlobalLex`], clearing its TDZ hole. Operands:
    /// `Register(value), ConstIndex(name)`.
    InitGlobalLex,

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
    ValidateGlobalDecl,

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
    ToObject,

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
    ToNumeric,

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
    PrivateGet,

    /// `PrivateSet(r<obj>, r<key>, r<value>)` per §7.3.32. Absent
    /// private name throws TypeError (brand check); a private
    /// method (data element found on the prototype side) throws
    /// TypeError; an accessor without a setter throws TypeError; an
    /// accessor with one invokes it; an own field writes in place.
    /// Operands: `Register(obj), Register(key), Register(value)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-privateset>
    PrivateSet,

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
    YieldDelegate,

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
    DefineDataProperty,

    /// `SetFunctionName(r<fn>, r<key>, prefix)` per §10.2.10 — names
    /// an anonymous function from a run-time property key: a Symbol
    /// key gives `"[description]"` (or `""` for a description-less
    /// symbol), anything else coerces to string; a non-empty prefix
    /// (`"get"` / `"set"`) prepends with a space. Operands:
    /// `Register(fn), Register(key), ConstIndex(prefix)`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-setfunctionname>
    SetFunctionName,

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
    ClassCheck,
    /// `ToPropertyKey dst, src` — §7.1.19 with full user coercion
    /// (`@@toPrimitive` / `valueOf` / `toString`): `dst` receives the
    /// canonical property key as a Symbol or String value. Class
    /// field definitions evaluate their computed names through this
    /// at class-definition time.
    ToPropertyKey,
    /// `Increment dst, src, delta` — §13.4.2 UpdateExpression
    /// numeric step: `dst = ToNumeric(src) + delta` where `delta` is
    /// the Imm32 `+1` / `-1`. BigInt operands stay BigInt
    /// (§6.1.6.2.7), Numbers fold as f64.
    Increment,
    /// `PrivateBrandCheck obj, brand` — §7.3.31 PrivateElementFind
    /// own-only step for private METHODS / ACCESSORS: the receiver
    /// must carry the class's own brand marker (installed by
    /// InitializeInstanceElements after `super()` returns); a
    /// missing brand throws TypeError. Fields skip this (their own
    /// store lookup already fails).
    PrivateBrandCheck,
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
    LoadLookupSlot,
    /// `GetTemplateObject dst, site_const` — §13.2.8.4: the frozen
    /// (with frozen non-enumerable `.raw`) template-strings object
    /// for tagged-template site `site_const`, cached realm-wide per
    /// site.
    GetTemplateObject,
    /// Assign a context-slot binding that a sloppy direct eval may have
    /// shadowed, resolving the reference at the store. Operands:
    /// `Register(value), Register(ctx), ConstIndex(name), Imm32(coord),
    /// Imm32(fallback)`, `fallback` a [`BindingStoreFallback`].
    ///
    /// An extension hit at hops `[0, depth)` writes the entry; a miss
    /// applies `fallback` to the slot. An assignment whose right-hand side
    /// runs between resolution and store uses [`Op::ResolveLookupRef`] and
    /// [`Op::StoreRef`] instead (§13.15.2).
    StoreLookupSlot,
    /// Resolve the base of an assignment target before its right-hand side
    /// runs (§13.15.2, §9.1.2.1). Operands: `Register(ref), Register(ctx),
    /// ConstIndex(name), Imm32(target)`, `target` a packed
    /// [`LookupRefTarget`].
    ///
    /// Writes the eval extension that holds `name` among hops
    /// `[0, depth)`; otherwise, for a slot target, the context at hop
    /// `depth`; otherwise `undefined` (a global reference). The value is
    /// engine-internal and consumed only by [`Op::StoreRef`].
    ResolveLookupRef,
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
    StoreRef,
    /// CreateMutableBinding(`name`, deletable = true) for a sloppy direct
    /// eval's `var` or function declaration that no scope slot holds
    /// (§19.2.1.3 step 16). Operands: `Register(ctx), ConstIndex(name),
    /// Imm32(var_depth)`.
    ///
    /// Gives the context at hop `var_depth` an eval extension when it has
    /// none, then adds `name = undefined` when the extension lacks it; an
    /// existing entry keeps its value.
    DeclareEvalVar,
    /// `delete name` where `name` is a context-slot binding a sloppy direct
    /// eval may have shadowed. Operands: `Register(dst), Register(ctx),
    /// ConstIndex(name), Imm32(depth)`.
    ///
    /// An extension hit at hops `[0, depth)` removes the entry and yields
    /// `true`; a miss leaves the declarative slot intact and yields
    /// `false`.
    DeleteLookupSlot,
    /// Set-or-create `name` in the eval extension of the context at hop
    /// `var_depth` (Annex B.3.3.3 function sync inside a sloppy eval;
    /// §9.1.1.1.5 re-creates an entry a `delete` removed). Operands:
    /// `Register(value), Register(ctx), ConstIndex(name),
    /// Imm32(var_depth)`.
    StoreVarScope,
    /// Build an ordinary object from a static-key literal
    /// (`{ a: x, b: y }`) in one step. Operands:
    /// `dst, count, first_key_const, value0, value1, …`. The keys are the
    /// `count` string constants starting at `first_key_const`, in property
    /// order; the compiler emits it only for distinct, non-index,
    /// non-`__proto__` data keys, so the result equals `NewObject` followed by
    /// one `DefineDataProperty` per key.
    NewObjectLiteral,
    /// Build a fresh array from the constant array boilerplate
    /// `boilerplate_const`. Operands: `dst, boilerplate_const`. The compiler
    /// emits it only for literals whose every element is a primitive constant
    /// or a hole, so the result equals the matching `NewArray`; arrays of one
    /// site share the boilerplate's element storage until their first write.
    NewArrayBoilerplate,
}

impl Op {
    /// Canonical mnemonic spelling for disassembly and trace events.
    #[must_use]
    pub const fn mnemonic(self) -> &'static str {
        match self {
            Op::AddImm => "ADD_IMM",
            Op::SubImm => "SUB_IMM",
            Op::BitwiseAndImm => "BIT_AND_IMM",
            Op::LessThanImm => "LT_IMM",
            Op::EqualImm => "EQ_IMM",
            Op::NotEqualImm => "NE_IMM",
            Op::Nop => "NOP",
            Op::LoadUndefined => "LOAD_UNDEFINED",
            Op::LoadHole => "LOAD_HOLE",
            Op::Return => "RETURN",
            Op::LoadString => "LOAD_STRING",
            Op::LoadNumber => "LOAD_NUMBER",
            Op::LoadInt32 => "LOAD_INT32",
            Op::LoadBigInt => "LOAD_BIGINT",
            Op::LoadRegExp => "LOAD_REGEXP",
            Op::PromiseNew => "PROMISE_NEW",
            Op::PromiseCall => "PROMISE_CALL",
            Op::LoadTrue => "LOAD_TRUE",
            Op::LoadFalse => "LOAD_FALSE",
            Op::LoadLength => "LOAD_LENGTH",
            Op::GetStringIndex => "GET_STRING_INDEX",
            Op::CallMethodValue => "CALL_METHOD_VALUE",
            Op::CallWithThis => "CALL_WITH_THIS",
            Op::CallForwardArguments => "CALL_FORWARD_ARGUMENTS",
            Op::BindFunction => "BIND_FUNCTION",
            Op::LoadThis => "LOAD_THIS",
            Op::LoadNewTarget => "LOAD_NEW_TARGET",
            Op::Throw => "THROW",
            Op::NewError => "NEW_ERROR",
            Op::GeneratorStart => "GENERATOR_START",
            Op::GetIterator => "GET_ITERATOR",
            Op::GetAsyncIterator => "GET_ASYNC_ITERATOR",
            Op::IteratorNext => "ITERATOR_NEXT",
            Op::IteratorClose => "ITERATOR_CLOSE",
            Op::IteratorCloseThrow => "ITERATOR_CLOSE_THROW",
            Op::AsyncIteratorReturn => "ASYNC_ITERATOR_RETURN",
            Op::CheckIteratorResult => "CHECK_ITERATOR_RESULT",
            Op::ArrayPush => "ARRAY_PUSH",
            Op::SpreadAppend => "SPREAD_APPEND",
            Op::CallSpread => "CALL_SPREAD",
            Op::New => "NEW",
            Op::SuperConstruct => "SUPER_CONSTRUCT",
            Op::NewSpread => "NEW_SPREAD",
            Op::SuperConstructSpread => "SUPER_CONSTRUCT_SPREAD",
            Op::BindThisValue => "BIND_THIS_VALUE",
            Op::LoadSuperProperty => "LOAD_SUPER_PROPERTY",
            Op::LoadSuperElement => "LOAD_SUPER_ELEMENT",
            Op::SetSuperProperty => "SET_SUPER_PROPERTY",
            Op::SetSuperElement => "SET_SUPER_ELEMENT",
            Op::GlobalBindingExists => "GLOBAL_BINDING_EXISTS",
            Op::StoreGlobalChecked => "STORE_GLOBAL_CHECKED",
            Op::MakeClass => "MAKE_CLASS",
            Op::CollectRest => "COLLECT_REST",
            Op::Add => "ADD",
            Op::Sub => "SUB",
            Op::Mul => "MUL",
            Op::Div => "DIV",
            Op::Rem => "REM",
            Op::Neg => "NEG",
            Op::Pow => "POW",
            Op::BitwiseAnd => "BIT_AND",
            Op::BitwiseOr => "BIT_OR",
            Op::BitwiseXor => "BIT_XOR",
            Op::BitwiseNot => "BIT_NOT",
            Op::Shl => "SHL",
            Op::Shr => "SHR",
            Op::Ushr => "USHR",
            Op::ToNumber => "TO_NUMBER",
            Op::Equal => "EQ",
            Op::NotEqual => "NEQ",
            Op::LessThan => "LT",
            Op::LessEq => "LE",
            Op::GreaterThan => "GT",
            Op::GreaterEq => "GE",
            Op::LoadNull => "LOAD_NULL",
            Op::LogicalNot => "NOT",
            Op::ToBoolean => "TO_BOOLEAN",
            Op::Jump => "JUMP",
            Op::JumpIfTrue => "JUMP_IF_TRUE",
            Op::JumpIfFalse => "JUMP_IF_FALSE",
            Op::JumpIfNullish => "JUMP_IF_NULLISH",
            Op::LoadLocal => "LOAD_LOCAL",
            Op::StoreLocal => "STORE_LOCAL",
            Op::TdzError => "TDZ_ERROR",
            Op::MakeFunction => "MAKE_FUNCTION",
            Op::MakeClosure => "MAKE_CLOSURE",
            Op::LoadClosureContext => "LOAD_CLOSURE_CONTEXT",
            Op::LoadSelf => "LOAD_SELF",
            Op::CreateContext => "CREATE_CONTEXT",
            Op::CopyContext => "COPY_CONTEXT",
            Op::LoadContextSlot => "LOAD_CONTEXT_SLOT",
            Op::LoadContextSlotChecked => "LOAD_CONTEXT_SLOT_CHECKED",
            Op::StoreContextSlot => "STORE_CONTEXT_SLOT",
            Op::StoreContextSlotChecked => "STORE_CONTEXT_SLOT_CHECKED",
            Op::BindThisContextSlot => "BIND_THIS_CONTEXT_SLOT",
            Op::Call => "CALL",
            Op::TailCall => "TAIL_CALL",
            Op::ReturnValue => "RETURN_VALUE",
            Op::ReturnUndefined => "RETURN_UNDEFINED",
            Op::ReturnDerived => "RETURN_DERIVED",
            Op::NewObject => "NEW_OBJECT",
            Op::LoadProperty => "LOAD_PROPERTY",
            Op::StoreProperty => "STORE_PROPERTY",
            Op::StorePropertyStrict => "STORE_PROPERTY_STRICT",
            Op::DeleteProperty => "DELETE_PROPERTY",
            Op::GetPrototype => "GET_PROTOTYPE",
            Op::SetPrototype => "SET_PROTOTYPE",
            Op::NewArray => "NEW_ARRAY",
            Op::LoadElement => "LOAD_ELEMENT",
            Op::StoreElement => "STORE_ELEMENT",
            Op::StoreElementStrict => "STORE_ELEMENT_STRICT",
            Op::ArrayLength => "ARRAY_LENGTH",
            Op::Instanceof => "INSTANCEOF",
            Op::ImportNamespace => "IMPORT_NAMESPACE",
            Op::ImportNamespaceDeferred => "IMPORT_NAMESPACE_DEFERRED",
            Op::EvaluateModule => "EVALUATE_MODULE",
            Op::MarkModuleEvaluated => "MARK_MODULE_EVALUATED",
            Op::StarReexport => "STAR_REEXPORT",
            Op::ModuleNamespaceObject => "MODULE_NAMESPACE_OBJECT",
            Op::LoadImportBinding => "LOAD_IMPORT_BINDING",
            Op::PromiseFulfilledOf => "PROMISE_FULFILLED_OF",
            Op::Await => "AWAIT",
            Op::SymbolLoad => "SYMBOL_LOAD",
            Op::TypeOf => "TYPEOF",
            Op::TestTypeOf => "TEST_TYPEOF",
            Op::DeleteElement => "DELETE_ELEMENT",
            Op::NewCollection => "NEW_COLLECTION",
            Op::NewWeakRef => "NEW_WEAK_REF",
            Op::NewFinalizationRegistry => "NEW_FINALIZATION_REGISTRY",
            Op::TemporalLoad => "TEMPORAL_LOAD",
            Op::SameValue => "SAME_VALUE",
            Op::ToPrimitive => "TO_PRIMITIVE",
            Op::LooseEqual => "LOOSE_EQ",
            Op::LooseNotEqual => "LOOSE_NEQ",
            Op::ForInKeys => "FOR_IN_KEYS",
            Op::CopyDataProperties => "COPY_DATA_PROPERTIES",
            Op::DefineOwnProperty => "DEFINE_OWN_PROPERTY",
            Op::DefineMember => "DEFINE_MEMBER",
            Op::HasNamedProperty => "HAS_NAMED_PROPERTY",
            Op::BigIntCall => "BIGINT_CALL",
            Op::HasProperty => "HAS_PROPERTY",
            Op::ImportNamespaceDynamic => "IMPORT_NAMESPACE_DYNAMIC",
            Op::ImportMetaResolve => "IMPORT_META_RESOLVE",
            Op::LoadGlobalThis => "LOAD_GLOBAL_THIS",
            Op::LoadGlobalOrThrow => "LOAD_GLOBAL_OR_THROW",
            Op::LoadGlobalOrUndefined => "LOAD_GLOBAL_OR_UNDEFINED",
            Op::DefineGlobalVar => "DEFINE_GLOBAL_VAR",
            Op::DeclareGlobalVar => "DECLARE_GLOBAL_VAR",
            Op::LoadLookupGlobal => "LOAD_LOOKUP_GLOBAL",
            Op::StoreLookupGlobal => "STORE_LOOKUP_GLOBAL",
            Op::TypeofLookupGlobal => "TYPEOF_LOOKUP_GLOBAL",
            Op::DeleteLookupGlobal => "DELETE_LOOKUP_GLOBAL",
            Op::NewPrivateName => "NEW_PRIVATE_NAME",
            Op::DefineGlobalFunction => "DEFINE_GLOBAL_FUNCTION",
            Op::DeclareGlobalLex => "DECLARE_GLOBAL_LEX",
            Op::StoreGlobalBinding => "STORE_GLOBAL_BINDING",
            Op::InitGlobalLex => "INIT_GLOBAL_LEX",
            Op::ValidateGlobalDecl => "VALIDATE_GLOBAL_DECL",
            Op::ToObject => "TO_OBJECT",
            Op::ToNumeric => "TO_NUMERIC",
            Op::PrivateGet => "PRIVATE_GET",
            Op::PrivateSet => "PRIVATE_SET",
            Op::YieldDelegate => "YIELD_DELEGATE",
            Op::DefineDataProperty => "DEFINE_DATA_PROPERTY",
            Op::SetFunctionName => "SET_FUNCTION_NAME",
            Op::ClassCheck => "CLASS_CHECK",
            Op::ToPropertyKey => "TO_PROPERTY_KEY",
            Op::Increment => "INCREMENT",
            Op::PrivateBrandCheck => "PRIVATE_BRAND_CHECK",
            Op::LoadLookupSlot => "LOAD_LOOKUP_SLOT",
            Op::StoreLookupSlot => "STORE_LOOKUP_SLOT",
            Op::DeleteLookupSlot => "DELETE_LOOKUP_SLOT",
            Op::ResolveLookupRef => "RESOLVE_LOOKUP_REF",
            Op::StoreRef => "STORE_REF",
            Op::DeclareEvalVar => "DECLARE_EVAL_VAR",
            Op::StoreVarScope => "STORE_VAR_SCOPE",
            Op::NewObjectLiteral => "NEW_OBJECT_LITERAL",
            Op::NewArrayBoilerplate => "NEW_ARRAY_BOILERPLATE",
            Op::GetTemplateObject => "GET_TEMPLATE_OBJECT",
            Op::CollectArguments => "COLLECT_ARGUMENTS",
            Op::LoadArgumentsLength => "LOAD_ARGUMENTS_LENGTH",
            Op::LoadArgumentsElement => "LOAD_ARGUMENTS_ELEMENT",
            Op::Eval => "EVAL",
            Op::IsEvalIntrinsic => "IS_EVAL_INTRINSIC",
            Op::ArrayBufferCall => "ARRAY_BUFFER_CALL",
            Op::DataViewCall => "DATA_VIEW_CALL",
            Op::Yield => "YIELD",
            Op::SharedArrayBufferCall => "SHARED_ARRAY_BUFFER_CALL",
        }
    }

    /// Declared operand arity. Some call opcodes are variadic; the
    /// instruction stream stores a fixed prefix followed by `argc`
    /// register operands. `operand_count` returns the **prefix**
    /// length; consumers walk the variadic tail by reading `argc`.
    /// `CallWithThis` and `BindFunction` follow the same convention
    /// with an extra `this` register before `argc`.
    ///
    /// The opcode schema is the only source: every row declares an exact
    /// fixed shape or an exact variadic prefix.
    #[must_use]
    pub const fn operand_count(self) -> usize {
        match crate::opcode_schema::opcode_schema(self)
            .operand_shape
            .prefix()
        {
            Some(operands) => operands.len(),
            None => panic!("every opcode schema row declares its operand prefix"),
        }
    }

    /// Whether `operands[pos]` of this opcode is a reference into
    /// [`BytecodeModule::constants`] (vs. a raw count, immediate, or
    /// method-id value that happens to be encoded as
    /// [`Operand::ConstIndex`]).
    ///
    /// The module-graph linker uses this to decide which operand
    /// slots to offset when concatenating per-fragment constant
    /// pools into the unified [`BytecodeModule`]. Mis-classifying a
    /// raw count / method-id slot here corrupts the merged program
    /// (the `Math.abs` opcode, for example, would silently dispatch
    /// against a different `MathMethod` after fragment merge).
    ///
    /// # Operand-kind summary
    /// - **Pool ref** (this method returns `true`): the runtime
    ///   resolves the operand via
    ///   [`BytecodeModule::constants`]`[idx]` to a string, number,
    ///   bigint, regexp, or function-id constant.
    /// - **Raw count / immediate** (returns `false`): the operand
    ///   carries `argc`, a packed context coordinate, a method-id enum
    ///   (`MathMethod`, `JsonMethod`, `ObjectMethod`, …), or a
    ///   typed-array kind enum. The linker must leave these
    ///   unchanged.
    ///
    /// # See also
    /// - [`crate::Operand::ConstIndex`]
    /// - [`Op::operand_count`]
    #[must_use]
    pub const fn is_const_pool_operand(self, pos: usize) -> bool {
        match self {
            // [reg, const]
            Op::LoadString
            | Op::LoadNumber
            | Op::LoadBigInt
            | Op::LoadRegExp
            | Op::NewArrayBoilerplate
            | Op::MakeFunction
            | Op::ImportNamespace
            | Op::ImportNamespaceDeferred
            | Op::ModuleNamespaceObject
            | Op::SymbolLoad
            | Op::TemporalLoad
            | Op::LoadGlobalOrThrow
            | Op::LoadGlobalOrUndefined
            | Op::NewPrivateName => pos == 1,
            // [reg, ctx_reg, name_const, imm(, imm)]
            Op::LoadLookupSlot
            | Op::StoreLookupSlot
            | Op::DeleteLookupSlot
            | Op::LoadLookupGlobal
            | Op::TypeofLookupGlobal
            | Op::StoreLookupGlobal
            | Op::DeleteLookupGlobal
            | Op::ResolveLookupRef
            | Op::StoreRef
            | Op::StoreVarScope => pos == 2,
            // [ctx_reg, name_const, var_depth_imm]
            Op::DeclareEvalVar => pos == 1,
            // [name_const, value_reg]
            Op::DefineGlobalVar => pos == 0,
            Op::DeclareGlobalVar => pos == 0,
            // [name_const, value_reg, deletable_imm]
            Op::DefineGlobalFunction => pos == 0,
            // [name_const, is_const_imm] / [name_const, kind_imm]
            Op::DeclareGlobalLex | Op::ValidateGlobalDecl => pos == 0,
            // [value_reg, name_const(, strict_imm)]
            Op::StoreGlobalBinding | Op::InitGlobalLex => pos == 1,
            // [url_const]
            Op::MarkModuleEvaluated => pos == 0,
            // [gate_dst, url_const]
            Op::EvaluateModule => pos == 1,
            // [reg, reg, const]; `LoadSuperProperty` is [dst, home, name].
            Op::LoadProperty
            | Op::HasNamedProperty
            | Op::DeleteProperty
            | Op::ToPrimitive
            | Op::LoadSuperProperty => pos == 2,
            // [home, name_const, value]
            Op::SetSuperProperty => pos == 1,
            // [dst, name_const] / [value, name_const, exists]
            Op::GlobalBindingExists | Op::StoreGlobalChecked => pos == 1,
            // [dst, url_const, name_const]
            Op::LoadImportBinding => pos == 1 || pos == 2,
            // [reg, kind_const, reg]
            Op::NewCollection | Op::NewError => pos == 1,
            Op::SetFunctionName => pos == 2,
            // [reg, name_const, src_reg, scratch_dst]
            Op::StoreProperty | Op::StorePropertyStrict => pos == 1,
            // [reg, function_const, ctx_reg]
            Op::MakeClosure => pos == 1,
            // [reg, recv, name_const, argc, args...]
            Op::CallMethodValue => pos == 2,
            // [dst, count, first_key_const, values...]; the key run moves
            // with the constant pool as one block.
            Op::NewObjectLiteral => pos == 2,
            // Variadic *Call shapes whose pos=1 is a method-id enum
            // (e.g. `PromiseMethod::from_u32`), **not** a
            // constant-pool reference. The linker must NOT
            // offset these slots — doing so silently rebinds the
            // call to a different builtin method after merge.
            Op::PromiseCall
            | Op::BigIntCall
            | Op::ArrayBufferCall
            | Op::DataViewCall
            | Op::SharedArrayBufferCall => false,
            // No constant-pool refs in any other operand position.
            _ => false,
        }
    }

    /// Whether the opcode performs a control-flow transfer. The
    /// dispatcher uses this to advance `pc` by 1 only for non-jump
    /// opcodes; jumps mutate `pc` themselves (and the back-edge
    /// hook polls the interrupt flag).
    #[must_use]
    pub const fn is_branch(self) -> bool {
        matches!(
            self,
            Op::Jump
                | Op::JumpIfTrue
                | Op::JumpIfFalse
                | Op::JumpIfNullish
                | Op::Return
                | Op::ReturnValue
                | Op::ReturnUndefined
                | Op::ReturnDerived
                | Op::Throw
                | Op::Await
                | Op::Yield
        )
    }
}

/// One cold decoded wire/debug instruction.
///
/// Runtime execution never stores this DTO: [`Function::code`] is authoritative
/// [`FunctionCode`]. The byte PC exists only while validating or displaying a
/// serialized byte stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instruction {
    /// Byte offset within the cold serialized instruction stream.
    pub pc: u32,
    /// Opcode.
    pub op: Op,
    /// Operands in declaration order.
    pub operands: Vec<Operand>,
}

/// One operand value with a kind tag for the JSON dump.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum Operand {
    /// Register index (locals + scratch live in one register window).
    Register(u16),
    /// Index into [`BytecodeModule::constants`].
    ConstIndex(u32),
    /// Inline signed 32-bit immediate (used by `LoadInt32`).
    Imm32(i32),
}

/// One source-span entry attached to a `pc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanEntry {
    /// Program counter.
    pub pc: u32,
    /// Byte offset range into the original source (`(start, end)`).
    pub span: (u32, u32),
}

/// One compiled function.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Function {
    /// Index into `BytecodeModule::functions`.
    pub id: u32,
    /// Display name; falls back to `<main>` for the script entry.
    pub name: String,
    /// Original source span.
    pub span: (u32, u32),
    /// Number of declared local registers.
    pub locals: u16,
    /// Number of scratch registers above the locals.
    pub scratch: u16,
    /// Number of declared parameters. The first `param_count`
    /// register slots are reserved for parameter binding.
    #[serde(default)]
    pub param_count: u16,
    /// ECMAScript `Function.prototype.length` metadata.
    #[serde(default)]
    pub length: u16,
    /// Scope descriptors of every context this function can create, in
    /// the order the compiler declared them.
    ///
    /// [`Op::CreateContext`] names an entry by index; a live context
    /// carries `(function id, scope index)` so run-time diagnostics and
    /// direct eval read slot names and kinds from here. Scopes that never
    /// own a slot or an eval extension are not listed.
    #[serde(default)]
    pub scopes: Vec<ScopeDescriptor>,
    /// `true` when this compiled function body executes as strict
    /// ECMAScript code. The compiler sets this from the source type
    /// and directive prologue; runtime call setup reads it for
    /// observable strict/sloppy semantics such as `this` binding and
    /// `arguments` object shape.
    #[serde(default)]
    pub is_strict: bool,
    /// `true` when this record is an arrow function. Arrow bodies
    /// inherit the enclosing function's `this` lexically, so
    /// `MakeClosure` snapshots the current frame's `this` into the
    /// resulting closure value at construction time. Regular
    /// function declarations and expressions have `false` here and
    /// receive `this` from the call site instead.
    #[serde(default)]
    pub is_arrow: bool,
    /// `true` when this record is a MethodDefinition body — a class
    /// or object-literal method / accessor. Methods are not
    /// constructors and §10.2.5 MakeConstructor never runs on them,
    /// so they carry no implicit `prototype` own property.
    #[serde(default)]
    pub is_method: bool,
    /// `true` when this function declares a rest parameter
    /// (`function f(a, b, ...rest) { … }`). The call dispatcher
    /// honours the flag by stashing arguments past `param_count`
    /// onto the new frame's `rest_args` slot for
    /// [`Op::CollectRest`] to materialise.
    #[serde(default)]
    pub has_rest: bool,
    /// `true` when this function was declared with the `async`
    /// keyword. The runtime treats async-call entry specially: it
    /// synthesises a fresh pending [`crate::Constant::FunctionId`]
    /// at the call site (well, the runtime allocates a pending
    /// promise — see `crates/otter-vm/src/lib.rs`'s
    /// `invoke()`), writes that promise into the caller's `dst`
    /// register, and parks the new frame so [`Op::Await`] can
    /// suspend it cleanly. A return / unhandled throw from an
    /// async frame settles its parked promise rather than writing
    /// the value back into the caller's register.
    #[serde(default)]
    pub is_async: bool,
    /// `true` when this function was declared with the `*` marker
    /// (`function*` / generator method / generator class member).
    /// The runtime treats generator-call entry specially: instead
    /// of running the body inline, it allocates a fresh
    /// `Value::Generator` whose paused frame mirrors the function
    /// call at entry. Subsequent `.next(value)` calls resume the
    /// paused frame on a sub-stack until either an
    /// [`Self::Yield`] dispatches (returning `{value, done: false}`)
    /// or the body returns (returning `{value, done: true}`).
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-generator-objects>
    #[serde(default)]
    pub is_generator: bool,
    /// `true` when this function is an `async function*` declaration
    /// — implies both [`Self::is_async`] and [`Self::is_generator`]
    /// for compile-time predicates, but the runtime entry path
    /// keys off this flag to wrap each `.next` / `.return` /
    /// `.throw` call in a Promise per §27.6.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-asyncgenerator-objects>
    #[serde(default)]
    pub is_async_generator: bool,
    /// `true` when this function is the synthesised
    /// `<module-init>` for an ES module fragment. Module-init
    /// functions take two implicit parameters (`module_env`,
    /// `import_meta`) that the linker's `<entry>` driver passes
    /// in; closures defined inside the body reach them through
    /// module-scope context slots.
    ///
    /// The flag is currently informational — the runtime treats
    /// the `<module-init>` body identically to any other call.
    /// It exists so the disassembler / dump can render the role,
    /// and so future slices that want to special-case module
    /// initialisation (e.g. capability gating, top-level await)
    /// have a stable hook.
    #[serde(default)]
    pub is_module: bool,
    /// `true` when this function is the constructor of a *derived*
    /// class (`class C extends B { … }`). Derived constructors start
    /// with `this` in the TDZ: reading `this` (or `super.foo`) before
    /// the `super(...)` call is a `ReferenceError`, and `this` is only
    /// bound once [`Op::BindThisValue`] runs with the `super()`
    /// result. Base-class constructors and ordinary functions leave
    /// this `false` and receive `this` pre-bound at call entry.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-runtime-semantics-classdefinitionevaluation>
    #[serde(default)]
    pub is_derived_constructor: bool,
    /// `true` when the function body references the `arguments`
    /// identifier and the function is not an arrow (arrows
    /// inherit `arguments` lexically per §10.2.1.4 — the foundation
    /// flags arrows as `false` and they read the enclosing function's
    /// `arguments` binding through its context slot).
    ///
    /// When set, the call dispatcher stashes the full incoming
    /// argv into the new frame's `incoming_args` so
    /// [`Op::CollectArguments`] can wrap it as an Array.
    #[serde(default)]
    pub needs_arguments: bool,
    /// `true` when the body may read `arguments.callee` (a literal
    /// `.callee` member or any computed `arguments[expr]` access). Gates
    /// the per-call recording of the invoked closure — hot
    /// arguments-using functions that never touch `callee` skip the
    /// cold-frame acquire entirely.
    pub uses_arguments_callee: bool,
    /// Arguments object shape requested by the compiler for this
    /// function. Strict functions, arrows, and non-simple parameter
    /// lists stay unmapped. Sloppy functions with simple parameters
    /// and a body reference to `arguments` may use the mapped form.
    #[serde(default)]
    pub arguments_object_kind: ArgumentsObjectKind,
    /// Indexed argument-to-parameter bindings for the sloppy mapped
    /// arguments object. Entries are in source parameter order after
    /// duplicate-name filtering: duplicate simple parameters keep
    /// only the last matching binding per ECMA-262
    /// CreateMappedArgumentsObject.
    #[serde(default)]
    pub mapped_argument_bindings: Vec<MappedArgumentBinding>,
    /// The source-module URL this function belongs to (e.g.
    /// `"file:///path/to/other.ts"`), recorded by the linker
    /// during module-fragment merging. The runtime threads this
    /// onto each call-frame's `module_url` field so `Op::ImportNamespace`
    /// can resolve specifiers against the correct referrer.
    /// Empty string for non-module functions (e.g. the linker's
    /// synthesised `<entry>` driver) — those frames inherit their
    /// caller's URL or stay empty.
    #[serde(default)]
    pub module_url: String,
    /// `true` when this function's own code (including class field
    /// initializers compiled into a constructor) contains a direct-eval
    /// call site.
    ///
    /// A direct eval reads the activation's `this`, `new.target`,
    /// `arguments` binding, and caller context, so such an activation must
    /// stay materialized: inlining, frame elision, and the
    /// activation-window `arguments` reads decline it. Scope visibility for
    /// the eval body comes from the context chain and [`Self::scopes`],
    /// not from this flag.
    #[serde(default)]
    pub contains_direct_eval: bool,
    /// `true` for runtime-internal code (the realm installers and the
    /// embedded Node library): like Node's primordials, it iterates built-in
    /// collections and iterators with their intrinsic algorithms even after
    /// user code replaces `@@iterator`, `next` or `return` on the realm's
    /// prototypes. Only an embedder sets it; compiled user code never does.
    #[serde(default)]
    pub primordial_iteration: bool,
    /// `true` when the body never reads its `this` binding (see
    /// [`Self::body_observes_this`]): a call then skips OrdinaryCallBindThis
    /// receiver conversion. The verifier rejects a body that contradicts it;
    /// `false` is always sound.
    #[serde(default)]
    pub ignores_this: bool,
    /// `true` when the body's directive prologue holds `"use asm"`: a call
    /// first offers the function to the host's asm.js linker, which may
    /// return the module's exports in place of running the body.
    #[serde(default)]
    pub asm_module: bool,
    /// Byte range into the bytecode source snapshot or the chunk's exact
    /// linked source for the function / class definition
    /// (§20.2.3.5 [[SourceText]]). Validated
    /// at compile time by slicing the source over `source_text_span` (or
    /// `span` when unset); `None` for synthesized functions with no
    /// backing source, which `toString` renders in the `NativeFunction`
    /// form. A range instead of an owned copy: every function shares the
    /// module-level source snapshot rather than retaining its own slice.
    #[serde(default)]
    pub source_text_range: Option<(u32, u32)>,
    /// Byte range to slice for [[SourceText]] when it differs from the
    /// executable `span`: a class constructor reports the whole
    /// `class … {}` definition, and a method / accessor reports its
    /// `MethodDefinition` (name and `get`/`set`/`*`/`async` prefixes
    /// included). Compile-internal — consumed before the module is
    /// serialized.
    #[serde(skip)]
    pub source_text_span: Option<(u32, u32)>,
    /// `Some` while the body is not compiled: the record carries the
    /// function's call-visible shape (name, length, kind, strictness) and
    /// a placeholder body, and the first call compiles the real one from
    /// the source range this names (see [`LazyFunction`]).
    #[serde(default)]
    pub lazy: Option<LazyFunction>,
    /// For a lazy record: what the analysis of the unit that parsed this
    /// function whole found about the functions inside it. The body compile
    /// leaves their bodies unparsed and takes these facts instead.
    #[serde(default)]
    pub preparse: Option<Box<Preparse>>,
    /// Authoritative execution wordcode.
    pub code: FunctionCode,
    /// Exception handlers, innermost first: a throw at instruction `pc`
    /// lands in the first entry whose range covers `pc`.
    #[serde(default)]
    pub handlers: Vec<ExceptionHandler>,
    /// `pc -> source span` table, delta-encoded.
    pub spans: SpanTable,
    /// Instruction PCs of arithmetic / comparison sites whose operands are
    /// both statically annotated (or provably) TypeScript `number`.
    ///
    /// Advisory only. Annotations are unsound by construction, so the entry is
    /// consumed exclusively where a representation guard already exists: it
    /// seeds an otherwise-empty feedback cell so the optimizing tier can lower
    /// the site on first compile instead of bailing for lack of a profile. A
    /// wrong annotation costs one deoptimization, after which the recorded
    /// feedback supersedes the seed permanently.
    #[serde(default)]
    pub number_hint_sites: Vec<u32>,
    /// Property sites whose receiver is a binding annotated with a locally
    /// declared TypeScript `class`.
    ///
    /// Advisory on exactly the same terms as [`Self::number_hint_sites`]: the
    /// annotation is unchecked, so the entry only seeds an empty inline-cache
    /// cell behind a shape guard that already exists. A wrong annotation misses
    /// that guard once and the recorded shape supersedes the seed.
    #[serde(default)]
    pub class_hint_sites: Vec<ClassHintSite>,
}

/// A function whose body is compiled on its first call.
///
/// The enclosing compile lowers everything a caller can observe before the
/// body runs — the closure, its `name`, `length`, constructibility and
/// [[SourceText]] — and records here what the body compile needs to parse
/// the function again on its own: the source range and the syntactic form
/// to parse it in, plus the compile-time facts of the code around it. The
/// bindings the body reaches outside itself come from the closure's context
/// chain at that first call, exactly as a direct eval's do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LazyFunction {
    /// Byte range of the text the body compile parses, in the module's
    /// source: the whole function or arrow expression, or a method's
    /// parameter list and body.
    pub range: (u32, u32),
    /// How the text is parsed back into one function node.
    pub form: LazyForm,
    /// The code around the function is strict.
    pub outer_strict: bool,
    /// The function carries a [[HomeObject]] (methods).
    pub has_home_object: bool,
    /// `super.x` resolves through the class statics side: a static method,
    /// or an arrow inside static class code.
    pub static_home: bool,
    /// A named function expression binds its own name.
    pub self_binding: bool,
    /// The compile unit reads a `.arguments` property somewhere.
    pub dot_arguments_observed: bool,
    /// The function lies inside a class field initializer.
    pub in_field_initializer: bool,
    /// The source parses with the Module goal.
    pub module_goal: bool,
    /// The source is TypeScript.
    pub typescript: bool,
    /// The source is JSX.
    pub jsx: bool,
}

/// What a lazily compiled function's body compile needs to know about the
/// functions inside it without parsing their bodies: the names they reach
/// outside themselves and whether a direct eval in them does, as the
/// analysis of the whole unit found them.
///
/// The body compile blanks each skipped function's statements and lowers
/// the function to a lazy record of its own, carrying the facts of the
/// functions inside it in turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preparse {
    /// Spellings the skipped functions' name lists index.
    pub names: Vec<String>,
    /// The outermost skipped functions, in source order.
    pub skipped: Vec<SkippedFunction>,
}

/// One function a body compile leaves unparsed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedFunction {
    /// Source span of the function node.
    pub span: (u32, u32),
    /// Source range of the body statements a body compile blanks.
    pub blank: (u32, u32),
    /// Names it references and does not bind, indices into
    /// [`Preparse::names`].
    pub escape: Vec<u32>,
    /// Names it assigns and does not bind.
    pub escape_writes: Vec<u32>,
    /// A direct eval inside it reaches the scopes around it.
    pub escape_eval: bool,
    /// A direct eval appears anywhere inside it.
    pub contains_eval: bool,
    /// The skipped functions inside it, in source order.
    pub children: Vec<SkippedFunction>,
}

/// Syntactic form of a [`LazyFunction`]'s source range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LazyForm {
    /// A function expression (or an anonymous default-export
    /// declaration, which parses the same way).
    Function,
    /// A named function declaration: its name binds outside the function,
    /// so it parses as a statement.
    FunctionDeclaration,
    /// An arrow function. `await` and `yield` mean what they mean in the
    /// nearest enclosing non-arrow function.
    Arrow {
        /// That function is async.
        enclosing_async: bool,
        /// That function is a generator.
        enclosing_generator: bool,
        /// That function is a derived class constructor: `this` and
        /// `super()` are its.
        derived_constructor: bool,
    },
    /// An object literal method; the range is its parameters and body.
    ObjectMethod(LazyMethodKind),
    /// A class method; the range is its parameters and body.
    ClassMethod(LazyMethodKind),
}

/// Kind of a lazily compiled method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LazyMethodKind {
    /// An ordinary method (async and generator from the record).
    Method,
    /// A `get` accessor.
    Getter,
    /// A `set` accessor.
    Setter,
}

/// Compile-time facts of a module's top level that the body compile of a
/// lazily compiled function needs and its context chain does not carry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LazyEnvironment {
    /// URL of the source module these facts describe.
    pub module_url: String,
    /// ES-module import bindings, by importer-side name.
    #[serde(default)]
    pub imports: Vec<LazyImport>,
    /// `export { local as exported }` renames: each local binding with the
    /// exported names a write to it re-mirrors.
    #[serde(default)]
    pub reexports: Vec<(String, Vec<String>)>,
    /// A script's top-level lexical names (the global declarative record).
    #[serde(default)]
    pub script_lexicals: Vec<String>,
}

/// One ES-module import binding a lazily compiled body may read.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LazyImport {
    /// Importer-side binding name.
    pub alias: String,
    /// Import record number; its object lives in the module scope.
    pub record: u16,
    /// Exported name the binding reads; empty for a namespace import.
    pub source_name: String,
    /// `import * as ns`.
    pub is_namespace: bool,
    /// `import defer * as ns`.
    pub is_deferred: bool,
    /// Request specifier.
    pub specifier: String,
    /// Request `type` attribute.
    pub attr_type: Option<String>,
}

/// One entry of a function's exception handler table.
///
/// A throw raised by an instruction in `start..end` writes the thrown value
/// into register `exception` and continues at `target`. Ranges of one table
/// nest or are disjoint, and an inner range precedes every range enclosing
/// it, so the first covering entry is the innermost handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExceptionHandler {
    /// First covered instruction PC.
    pub start: u32,
    /// One past the last covered instruction PC.
    pub end: u32,
    /// Instruction PC the handler starts at.
    pub target: u32,
    /// Register receiving the thrown value.
    pub exception: u16,
}

impl ExceptionHandler {
    /// Whether a throw by the instruction at `pc` lands here.
    #[must_use]
    pub const fn covers(&self, pc: u32) -> bool {
        self.start <= pc && pc < self.end
    }
}

/// One property site whose receiver carries a class-typed annotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassHintSite {
    /// Instruction PC of the property access.
    pub pc: u32,
    /// Bytecode function id of the annotated class's constructor. Instances of
    /// that class are the shape the site is expected to see.
    pub class_function_id: u32,
}

/// One tagged-template call site (§13.2.8.4): cooked strings
/// (`None` for invalid escape sequences, observed as `undefined`)
/// plus the raw spellings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateSite {
    /// Exact UTF-16 cooked values; `None` = invalid escape (undefined).
    pub cooked: Vec<Option<Vec<u16>>>,
    /// Raw source spellings.
    pub raw: Vec<String>,
}

/// Runtime shape for a materialised `arguments` object.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArgumentsObjectKind {
    /// Strict/unmapped arguments object.
    #[default]
    Unmapped,
    /// Sloppy simple-parameter mapped arguments object.
    Mapped,
}

/// Kind of one scope that can own a context.
///
/// A function's own scopes chain outward `Lexical` → `Body` → `Params` →
/// `Callee` → `FunctionName` and then into the context its closure was
/// created over; `Block`, `Catch`, `ForHead`, `Switch`, `With`, `Class`,
/// and `ObjectHome` nest inside them. Each scope gets a context only when
/// it owns at least one slot or an eval-extension anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeKind {
    /// Self-name binding of a named function expression (§15.2.5
    /// funcEnv), outside every other scope of the function.
    FunctionName,
    /// The callee environment of a sloppy function with parameter
    /// expressions (§10.2.11 step 20): the extension anchor for a direct
    /// eval inside a parameter initializer, outside the parameters.
    Callee,
    /// Formal parameters and the `arguments` binding.
    Params,
    /// The body's VariableEnvironment: `var` and function declarations,
    /// and the extension anchor of a sloppy function whose own code
    /// contains a direct eval.
    Body,
    /// Top-level lexical declarations of a function body (§10.2.11 step
    /// 30 lexEnv).
    Lexical,
    /// A block statement.
    Block,
    /// A `catch` clause parameter.
    Catch,
    /// `let` / `const` declarations of a `for` / `for-in` / `for-of` head.
    ForHead,
    /// The CaseBlock of a `switch` statement.
    Switch,
    /// A `with` statement body; its slot holds the binding object.
    With,
    /// A class body: class name, private names, brand, home objects.
    Class,
    /// Home object of object-literal methods that reference `super`.
    ObjectHome,
    /// VariableEnvironment of a strict direct eval (§19.2.1.3).
    EvalVar,
    /// LexicalEnvironment of a direct eval body.
    EvalLexical,
    /// Module Environment Record bindings reached from nested code.
    Module,
}

/// Per-scope facts that shape context allocation and name resolution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScopeFlags {
    /// The scope's code is strict mode code.
    pub strict: bool,
    /// The context is a VariableEnvironment: a sloppy direct eval's `var`
    /// declarations extend the first context on its chain with this flag.
    pub var_scope: bool,
    /// The context can carry an eval extension — the bindings a sloppy
    /// direct eval creates at run time. `Lookup*` operations probe the
    /// extensions of exactly these contexts. Never set on a strict scope.
    pub has_extension: bool,
}

/// Binding kind of one context slot: its initial value, its checks, and
/// how an assignment through its name behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotKind {
    /// A `var` binding.
    Var,
    /// A function declaration binding.
    FunctionDecl,
    /// The implicit `arguments` binding.
    Arguments,
    /// A formal parameter. `checked` parameters start in the TDZ: a
    /// parameter list with expressions and no duplicates binds them one by
    /// one (§10.2.11 steps 21–26), so an earlier default can observe a
    /// later parameter uninitialized.
    Param {
        /// The slot starts as the hole and reads are TDZ-checked.
        checked: bool,
    },
    /// A `let` binding, including a class declaration's outer binding.
    Let,
    /// A `const` binding.
    Const,
    /// The immutable class-name binding inside a class scope (§15.7.14
    /// step 3), in its TDZ until the class definition completes.
    Class,
    /// A derived constructor's `this`, bound by `super()`.
    DerivedThis,
    /// A named function expression's immutable self-name binding.
    FnSelfName,
    /// A `catch` parameter. `simple` marks a single-identifier parameter,
    /// which Annex B.3.4 lets an eval `var` of the same name coexist with.
    CatchParam {
        /// The parameter is a single identifier, not a pattern.
        simple: bool,
    },
    /// The binding object of a `with` statement.
    WithObject,
    /// A private name carrier of a class scope.
    PrivateName,
    /// The private name carrier of an instance private method or accessor:
    /// an access through it brand-checks the receiver.
    PrivateMethod,
    /// The private-methods brand of a class scope.
    PrivateBrand,
    /// The home object of instance methods (`super` property base).
    SuperHome,
    /// The home object of static methods.
    SuperStaticHome,
    /// The parent constructor `super()` calls.
    SuperCtor,
    /// The class constructor, for `super()` and field initialization.
    ClassSelf,
    /// The module environment object.
    ModuleEnv,
    /// The module's `import.meta` object.
    ImportMeta,
    /// A compiler-private temporary.
    Synthetic,
}

impl SlotKind {
    /// Whether a fresh context starts this slot as the TDZ hole rather than
    /// `undefined`.
    #[must_use]
    pub const fn initial_hole(self) -> bool {
        matches!(
            self,
            Self::Let
                | Self::Const
                | Self::Class
                | Self::DerivedThis
                | Self::Param { checked: true }
        )
    }

    /// Store behavior of an assignment through this binding's name
    /// (§9.1.1.1.5 SetMutableBinding): `const` and class-name bindings
    /// always reject it; a function self-name rejects it only in strict
    /// code and otherwise ignores it.
    #[must_use]
    pub const fn store_fallback(self, strict: bool) -> opcode_schema::BindingStoreFallback {
        match self {
            Self::Const | Self::Class => opcode_schema::BindingStoreFallback::ImmutableThrow,
            Self::FnSelfName if strict => opcode_schema::BindingStoreFallback::ImmutableThrow,
            Self::FnSelfName => opcode_schema::BindingStoreFallback::ImmutableIgnore,
            _ => opcode_schema::BindingStoreFallback::Mutable,
        }
    }

    /// Whether an assignment through this binding's name never writes it.
    #[must_use]
    pub const fn is_const_like(self) -> bool {
        matches!(self, Self::Const | Self::Class | Self::FnSelfName)
    }
}

/// One named slot of a scope descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotDescriptor {
    /// Source-level binding name, or a compiler-private name for internal
    /// slots. Owned: contexts outlive their chunk's constant pool and are
    /// read by eval code compiled into other chunks.
    pub name: String,
    /// Binding kind.
    pub kind: SlotKind,
    /// A module-scope binding that a local `export` names: every store to
    /// it, including one compiled inside a direct eval, also updates the
    /// exported value.
    #[serde(default)]
    pub exported: bool,
}

/// Static description of one scope's context: kind, flags, and slots in
/// slot-index order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeDescriptor {
    /// Scope kind.
    pub kind: ScopeKind,
    /// Strictness, variable-environment, and extension facts.
    #[serde(default)]
    pub flags: ScopeFlags,
    /// Slots, indexed by the `slot` half of a [`ContextCoord`]. Names are
    /// unique within one scope.
    #[serde(default)]
    pub slots: Vec<SlotDescriptor>,
}

impl ScopeDescriptor {
    /// Heap bytes this descriptor retains beyond its own record.
    #[must_use]
    pub fn retained_bytes(&self) -> u64 {
        self.slots.iter().fold(
            (self.slots.capacity() as u64)
                .saturating_mul(std::mem::size_of::<SlotDescriptor>() as u64),
            |total, slot| total.saturating_add(slot.name.capacity() as u64),
        )
    }
}

/// The context chain a direct eval runs under, as the runtime hands it to
/// the eval compiler.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalCallerChain {
    /// One entry per live context from the call site's innermost context
    /// outward; an entry's index is its hop count from that context.
    pub scopes: Vec<EvalCallerScope>,
    /// Hop count of the VariableEnvironment context a sloppy eval body's
    /// `var`s extend, or `None` for the global environment.
    pub var_depth: Option<u32>,
}

impl EvalCallerChain {
    /// A hash of everything a compile against this chain reads from it.
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = rustc_hash::FxHasher::default();
        self.var_depth.hash(&mut hasher);
        self.scopes.len().hash(&mut hasher);
        for scope in &self.scopes {
            scope.descriptor.fingerprint().hash(&mut hasher);
            scope.extension_names.hash(&mut hasher);
        }
        hasher.finish()
    }
}

/// A scope descriptor shared by everything that reads it by name: the
/// context chains direct eval and lazily compiled bodies resolve outer
/// bindings through. One descriptor serves every compile against it; a
/// large scope builds its name index once, on its first lookup, and its
/// fingerprint once, on the first compile that keys a cache by it.
#[derive(Debug)]
pub struct SharedScope {
    descriptor: ScopeDescriptor,
    index: std::sync::OnceLock<rustc_hash::FxHashMap<Box<str>, u32>>,
    fingerprint: std::sync::OnceLock<u64>,
}

impl SharedScope {
    /// Scopes up to this size are searched linearly.
    const LINEAR_SLOTS: usize = 8;

    /// Share `descriptor`.
    #[must_use]
    pub fn new(descriptor: ScopeDescriptor) -> Self {
        Self {
            descriptor,
            index: std::sync::OnceLock::new(),
            fingerprint: std::sync::OnceLock::new(),
        }
    }

    /// A hash of everything a compile against this scope reads from it:
    /// kind, flags, and every slot's name, kind and export mark, in order.
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        *self.fingerprint.get_or_init(|| {
            use std::hash::{Hash, Hasher};
            let mut hasher = rustc_hash::FxHasher::default();
            self.descriptor.kind.hash(&mut hasher);
            self.descriptor.flags.hash(&mut hasher);
            self.descriptor.slots.len().hash(&mut hasher);
            for slot in &self.descriptor.slots {
                slot.name.hash(&mut hasher);
                slot.kind.hash(&mut hasher);
                slot.exported.hash(&mut hasher);
            }
            hasher.finish()
        })
    }

    /// The shared descriptor.
    #[must_use]
    pub fn descriptor(&self) -> &ScopeDescriptor {
        &self.descriptor
    }

    /// Index of the slot named `name`. Names are unique within a scope.
    #[must_use]
    pub fn slot_index(&self, name: &str) -> Option<usize> {
        let slots = &self.descriptor.slots;
        if slots.len() <= Self::LINEAR_SLOTS {
            return slots.iter().position(|slot| slot.name == name);
        }
        let index = self.index.get_or_init(|| {
            slots
                .iter()
                .enumerate()
                .map(|(position, slot)| (slot.name.as_str().into(), position as u32))
                .collect()
        });
        index.get(name).map(|&position| position as usize)
    }
}

impl From<ScopeDescriptor> for std::sync::Arc<SharedScope> {
    fn from(descriptor: ScopeDescriptor) -> Self {
        std::sync::Arc::new(SharedScope::new(descriptor))
    }
}

impl std::ops::Deref for SharedScope {
    type Target = ScopeDescriptor;
    fn deref(&self) -> &ScopeDescriptor {
        &self.descriptor
    }
}

impl Clone for SharedScope {
    fn clone(&self) -> Self {
        Self::new(self.descriptor.clone())
    }
}

impl PartialEq for SharedScope {
    fn eq(&self, other: &Self) -> bool {
        self.descriptor == other.descriptor
    }
}

impl Eq for SharedScope {}

impl Serialize for SharedScope {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.descriptor.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SharedScope {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        ScopeDescriptor::deserialize(deserializer).map(Self::new)
    }
}

mod shared_scope_serde {
    use super::SharedScope;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::sync::Arc;

    pub(super) fn serialize<S: Serializer>(
        scope: &Arc<SharedScope>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        scope.as_ref().serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Arc<SharedScope>, D::Error> {
        SharedScope::deserialize(deserializer).map(Arc::new)
    }
}

/// One live context on an [`EvalCallerChain`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalCallerScope {
    /// The context's scope descriptor, shared with the code that created
    /// the context.
    #[serde(with = "shared_scope_serde")]
    pub descriptor: std::sync::Arc<SharedScope>,
    /// Names currently held by the context's eval extension, in insertion
    /// order; empty when it has none.
    #[serde(default)]
    pub extension_names: Vec<String>,
}

/// One argument index aliased to one formal parameter binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappedArgumentBinding {
    /// Argument object index, stored as a decimal string property at runtime.
    pub argument_index: u16,
    /// Source formal name, retained for bytecode dumps and audits.
    pub formal_name: String,
    /// Storage backing the parameter binding.
    pub storage: ArgumentBindingStorage,
}

/// Storage location for a mapped formal parameter binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArgumentBindingStorage {
    /// Parameter lives in a frame register.
    Register {
        /// Frame register index.
        reg: u16,
    },
    /// Parameter lives in a slot of the parameter-scope context.
    Context {
        /// Frame register holding the parameter-scope context. Every
        /// context-held mapped formal of one function names the same
        /// register, and [`Op::CallForwardArguments`] names it explicitly.
        reg: u16,
        /// Slot index within that context.
        slot: u16,
    },
}

/// Source-language flavor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    /// JavaScript (`.js`, `.mjs`, `.cjs`).
    JavaScript,
    /// TypeScript (`.ts`, `.mts`, `.cts`).
    TypeScript,
}

/// Constant-pool entry referenced by [`Operand::ConstIndex`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum Constant {
    /// String used by an operand that needs a name. The same constant
    /// can also supply a JavaScript string value.
    String {
        /// WTF-16 code units.
        utf16: Vec<u16>,
    },
    /// String used only as a JavaScript value. Linking needs no property atom.
    StringLiteral {
        /// Exact WTF-16 code units.
        utf16: Vec<u16>,
    },
    /// Numeric constant stored as raw IEEE-754 bits to round-trip
    /// `NaN`, `±Infinity`, and `-0.0` losslessly through JSON.
    Number {
        /// `f64::to_bits` representation.
        bits: u64,
    },
    /// Reference to [`BytecodeModule::functions`] — a function
    /// declaration / expression captured at compile time.
    FunctionId {
        /// Index into `BytecodeModule::functions`.
        index: u32,
    },
    /// Decimal digits of a BigInt literal (no `n` suffix). The
    /// compiler validates the literal at intern time, so the
    /// runtime can fall through to a strict-parse path.
    BigInt {
        /// Decimal-digit string (e.g., `"9007199254740993"`,
        /// `"-1"`).
        decimal: String,
    },
    /// Regular-expression literal `/pattern/flags`. The pattern is
    /// stored as WTF-16 code units to round-trip surrogates through
    /// the JSON dump; flags are restricted to the ASCII subset
    /// `"dgimsuvy"`. The runtime compiles the pattern once on first
    /// load and caches the compiled engine.
    RegExp {
        /// WTF-16 code units of the pattern body (between the
        /// slashes, no flags).
        pattern_utf16: Vec<u16>,
        /// ASCII flag string (`"dgimsuvy"` subset). Validated at
        /// compile time so the runtime can rely on a clean parse.
        flags: String,
    },
    /// Element list of an array literal whose every element is a primitive
    /// constant or a hole, read by [`Op::NewArrayBoilerplate`].
    ArrayBoilerplate {
        /// Elements in index order.
        elements: Vec<BoilerplateElement>,
    },
}

/// One element of a [`Constant::ArrayBoilerplate`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum BoilerplateElement {
    /// A Number, as `f64::to_bits`.
    Number {
        /// `f64::to_bits` representation.
        bits: u64,
    },
    /// A string, as WTF-16 code units.
    String {
        /// WTF-16 code units.
        utf16: Vec<u16>,
    },
    /// `true` or `false`.
    Boolean {
        /// The boolean.
        value: bool,
    },
    /// `null`.
    Null,
    /// `undefined` (`void 0`).
    Undefined,
    /// An elision: no own element at this index.
    Hole,
}

/// Top-level bytecode container produced by the compiler.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BytecodeModule {
    /// Module specifier (origin path or virtual name).
    pub module: String,
    /// §13.2.8.4 GetTemplateObject — one entry per tagged-template
    /// Parse Node. The runtime caches the frozen template object
    /// per site, so re-evaluating the same call site hands the tag
    /// the SAME object.
    #[serde(default)]
    pub template_sites: Vec<TemplateSite>,
    /// JavaScript or TypeScript.
    pub source_kind: SourceKind,
    /// Function table; index 0 is `<main>`.
    pub functions: Vec<Function>,
    /// One shared source snapshot each function's
    /// [`Function::source_text_range`] slices for [[SourceText]].
    /// `None` when the linked chunk owns the exact source or when the
    /// module has no source.
    #[serde(default)]
    pub function_source: Option<String>,
    /// Module-wide constant pool.
    #[serde(default)]
    pub constants: Vec<Constant>,
    /// Linker-populated map from `(referrer_module_url,
    /// specifier_text)` → resolved module URL. The runtime's
    /// [`Op::ImportNamespace`] dispatch consults this table by
    /// reading the caller frame's `module_url` and the operand's
    /// specifier constant.
    ///
    /// Stored as a flat list of `(referrer, specifier, target)`
    /// triples for stable JSON-dump shape; the runtime builds an
    /// in-memory hashmap on first use and caches it on the
    /// interpreter side. Empty for script-mode bytecode.
    #[serde(default)]
    pub module_resolutions: Vec<ModuleResolution>,
    /// Linker-populated map from module URL → function ID of that
    /// module's `<module-init>`. The synthesised `<entry>` driver
    /// reads this to call inits in post-order; runtime dynamic
    /// `import("./literal")` reads it to find the namespace's
    /// initialised `module_env` (registry built lazily on first
    /// import). Empty for script-mode bytecode.
    #[serde(default)]
    pub module_inits: Vec<ModuleInit>,
    /// Top-level facts the lazily compiled functions of each source module
    /// need, one entry per module URL that has any.
    #[serde(default)]
    pub lazy_environments: Vec<LazyEnvironment>,
}

/// One linker-resolved import edge: `(referrer module URL,
/// raw specifier text, `type` attribute) → target module URL`.
/// Stored as a flat vector inside [`BytecodeModule`] so the JSON dump
/// round-trips cleanly; the runtime constructs an in-memory hashmap
/// from these on first import.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModuleResolution {
    /// Module URL of the importing source (e.g.
    /// `"file:///path/to/main.ts"`).
    pub referrer: String,
    /// Raw specifier text from the import statement
    /// (`"./other.ts"`).
    pub specifier: String,
    /// `type` import attribute of the request, when it carries one:
    /// `import … with { type: "xml" }`. Part of the edge's key, not
    /// decoration — one specifier imported under two types in one
    /// module is two requests with two targets.
    #[serde(default)]
    pub attr_type: Option<String>,
    /// Resolved target module URL.
    pub target: String,
    /// `true` when this edge is a `import defer * as ns from "x"`
    /// deferred import. Eager module evaluation does **not** traverse
    /// deferred edges; the target is evaluated only when its deferred
    /// namespace is first accessed (TC39 import defer).
    #[serde(default)]
    pub deferred: bool,
    /// `true` when this edge comes from a literal `import("x")`
    /// expression preloaded into the graph. Like `deferred`, eager
    /// evaluation skips it — but unlike `import defer`, an async
    /// (top-level-await) target is **not** force-evaluated eagerly:
    /// `import()` evaluates its target on call and settles through
    /// the returned promise (§13.3.10).
    #[serde(default)]
    pub dynamic: bool,
    /// `true` when the runtime added this edge after linking purely so the
    /// `<entry>` driver / import-namespace dispatcher can resolve a module's
    /// environment by URL. A synthetic edge is `(referrer, url, url)` — its
    /// specifier equals its target — and is **not** a real `[[RequestedModules]]`
    /// dependency, so evaluation and dependency walks skip it. Real imports
    /// carry `synthetic == false`, including absolute-URL imports (remote
    /// http/https, hosted `otter:` specifiers) whose specifier also equals the
    /// resolved target and so cannot be told apart by shape alone.
    #[serde(default)]
    pub synthetic: bool,
}

/// One module's `<module-init>` entry record: `URL → function ID`.
/// Populated by the linker after merging module fragments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleInit {
    /// Module URL.
    pub url: String,
    /// Function ID of the module's `<module-init>` in the
    /// merged function table.
    pub function_id: u32,
}

impl BytecodeModule {
    /// Mark every function runtime-internal code that iterates with
    /// intrinsic algorithms (see [`Function::primordial_iteration`]).
    pub fn mark_primordial_iteration(&mut self) {
        for function in &mut self.functions {
            function.primordial_iteration = true;
        }
    }

    /// Convenience accessor for `<main>`.
    #[must_use]
    pub fn main(&self) -> &Function {
        &self.functions[0]
    }

    /// Heap bytes this module retains for its owner's lifetime: every
    /// function body, the constant pool, the shared source snapshot, and the
    /// linker tables, including unused Vec/String capacity and exception handlers.
    /// Excludes `size_of::<Self>()`, which the owning
    /// allocation accounts for. Saturating, so a saturated total still
    /// exceeds any real budget and fails admission closed.
    #[must_use]
    pub fn retained_bytes(&self) -> u64 {
        let mut total = self.module.capacity() as u64;
        total = total.saturating_add(
            (self.template_sites.capacity() as u64)
                .saturating_mul(std::mem::size_of::<TemplateSite>() as u64),
        );
        for site in &self.template_sites {
            total = total
                .saturating_add(
                    (site.cooked.capacity() as u64)
                        .saturating_mul(std::mem::size_of::<Option<Vec<u16>>>() as u64),
                )
                .saturating_add(
                    (site.raw.capacity() as u64)
                        .saturating_mul(std::mem::size_of::<String>() as u64),
                );
            for cooked in site.cooked.iter().flatten() {
                total = total.saturating_add((cooked.capacity() as u64).saturating_mul(2));
            }
            for raw in &site.raw {
                total = total.saturating_add(raw.capacity() as u64);
            }
        }
        total = total.saturating_add(
            (self.functions.capacity() as u64)
                .saturating_mul(std::mem::size_of::<Function>() as u64),
        );
        let mut wordcode_owners = rustc_hash::FxHashSet::default();
        for function in &self.functions {
            total = total.saturating_add(function.retained_bytes());
            if !wordcode_owners.insert(function.code.storage_identity()) {
                total = total.saturating_sub(function.code.retained_bytes());
            }
        }
        if let Some(source) = &self.function_source {
            total = total.saturating_add(source.capacity() as u64);
        }
        total = total.saturating_add(
            (self.constants.capacity() as u64)
                .saturating_mul(std::mem::size_of::<Constant>() as u64),
        );
        for constant in &self.constants {
            total = total.saturating_add(constant.retained_bytes());
        }
        total = total.saturating_add(
            (self.module_resolutions.capacity() as u64)
                .saturating_mul(std::mem::size_of::<ModuleResolution>() as u64),
        );
        for resolution in &self.module_resolutions {
            total = total
                .saturating_add(resolution.referrer.capacity() as u64)
                .saturating_add(resolution.specifier.capacity() as u64)
                .saturating_add(
                    resolution
                        .attr_type
                        .as_ref()
                        .map_or(0, |attr| attr.capacity() as u64),
                )
                .saturating_add(resolution.target.capacity() as u64);
        }
        total = total.saturating_add(
            (self.module_inits.capacity() as u64)
                .saturating_mul(std::mem::size_of::<ModuleInit>() as u64),
        );
        for init in &self.module_inits {
            total = total.saturating_add(init.url.capacity() as u64);
        }
        total
    }
}

impl Function {
    /// Whether the body can read its `this` binding: `LoadThis`, a direct
    /// eval, or the creation of an arrow function, which snapshots it. Every
    /// other function binds its own `this`. `constants` and `functions` are
    /// the owning module's, whose first function has id `function_base`; a
    /// creation they do not resolve counts as an arrow.
    #[must_use]
    pub fn body_observes_this(
        &self,
        constants: &[Constant],
        functions: &[Function],
        function_base: u32,
    ) -> bool {
        let creates_arrow = |instruction: &wordcode::Instruction| {
            let Some(Operand::ConstIndex(constant)) = self.code.operand(instruction, 1) else {
                return true;
            };
            let Some(Constant::FunctionId { index }) = constants.get(constant as usize) else {
                return true;
            };
            index
                .checked_sub(function_base)
                .and_then(|local| functions.get(local as usize))
                .is_none_or(|function| function.is_arrow)
        };
        self.contains_direct_eval
            || self.code.iter().any(|instruction| match instruction.op {
                Op::LoadThis => true,
                Op::MakeFunction | Op::MakeClosure => creates_arrow(instruction),
                _ => false,
            })
    }

    /// Register-window width: parameters, then locals, then scratch. `None`
    /// when it exceeds the `u16` frame header; module admission rejects that,
    /// so an admitted function always has one.
    #[must_use]
    pub fn register_count(&self) -> Option<u16> {
        self.param_count
            .checked_add(self.locals)?
            .checked_add(self.scratch)
    }

    /// Heap bytes this compiled function retains: name, wordcode body, span
    /// table, exception handlers, scope descriptors, mapped-arguments table,
    /// and annotation-hint tables, including retained Vec/String capacity. Excludes `size_of::<Self>()`, which the owning function table
    /// accounts for.
    #[must_use]
    pub fn retained_bytes(&self) -> u64 {
        let mut total =
            (self.name.capacity() as u64).saturating_add(self.module_url.capacity() as u64);
        total = total.saturating_add(
            (self.mapped_argument_bindings.capacity() as u64)
                .saturating_mul(std::mem::size_of::<MappedArgumentBinding>() as u64),
        );
        for binding in &self.mapped_argument_bindings {
            total = total.saturating_add(binding.formal_name.capacity() as u64);
        }
        total = total.saturating_add(
            (self.scopes.capacity() as u64)
                .saturating_mul(std::mem::size_of::<ScopeDescriptor>() as u64),
        );
        for scope in &self.scopes {
            total = total.saturating_add(scope.retained_bytes());
        }
        total
            .saturating_add(self.code.retained_bytes())
            .saturating_add(
                (self.handlers.capacity() as u64)
                    .saturating_mul(std::mem::size_of::<ExceptionHandler>() as u64),
            )
            .saturating_add(self.spans.retained_bytes())
            .saturating_add(
                (self.number_hint_sites.capacity() as u64)
                    .saturating_mul(std::mem::size_of::<u32>() as u64),
            )
            .saturating_add(
                (self.class_hint_sites.capacity() as u64)
                    .saturating_mul(std::mem::size_of::<ClassHintSite>() as u64),
            )
    }
}

impl Constant {
    /// Heap bytes this constant retains beyond its pool slot.
    #[must_use]
    pub fn retained_bytes(&self) -> u64 {
        match self {
            Self::String { utf16 } | Self::StringLiteral { utf16 } => {
                (utf16.capacity() as u64).saturating_mul(std::mem::size_of::<u16>() as u64)
            }
            Self::Number { .. } | Self::FunctionId { .. } => 0,
            Self::BigInt { decimal } => decimal.capacity() as u64,
            Self::RegExp {
                pattern_utf16,
                flags,
            } => ((pattern_utf16.capacity() as u64)
                .saturating_mul(std::mem::size_of::<u16>() as u64))
            .saturating_add(flags.capacity() as u64),
            Self::ArrayBoilerplate { elements } => elements.iter().fold(
                (elements.capacity() as u64)
                    .saturating_mul(std::mem::size_of::<BoilerplateElement>() as u64),
                |total, element| match element {
                    BoilerplateElement::String { utf16 } => total.saturating_add(
                        (utf16.capacity() as u64).saturating_mul(std::mem::size_of::<u16>() as u64),
                    ),
                    _ => total,
                },
            ),
        }
    }
}

/// One `typeof` result an [`Op::TestTypeOf`] compares against.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-typeof-operator>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TypeOfKind {
    /// `"undefined"` — also the Annex B `[[IsHTMLDDA]]` object.
    Undefined = 0,
    /// `"object"` — `null` and every non-callable object.
    Object = 1,
    /// `"boolean"`.
    Boolean = 2,
    /// `"number"`.
    Number = 3,
    /// `"bigint"`.
    BigInt = 4,
    /// `"string"`.
    String = 5,
    /// `"symbol"`.
    Symbol = 6,
    /// `"function"` — every object with a `[[Call]]`.
    Function = 7,
}

impl TypeOfKind {
    /// The kind whose `typeof` spelling is `name`, if any.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "undefined" => Self::Undefined,
            "object" => Self::Object,
            "boolean" => Self::Boolean,
            "number" => Self::Number,
            "bigint" => Self::BigInt,
            "string" => Self::String,
            "symbol" => Self::Symbol,
            "function" => Self::Function,
            _ => return None,
        })
    }

    /// The kind whose `typeof` spelling is `name`, as UTF-16 code units.
    #[must_use]
    pub fn from_units(units: &[u16]) -> Option<Self> {
        let text = String::from_utf16(units).ok()?;
        Self::from_name(&text)
    }

    /// The `typeof` spelling.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Undefined => "undefined",
            Self::Object => "object",
            Self::Boolean => "boolean",
            Self::Number => "number",
            Self::BigInt => "bigint",
            Self::String => "string",
            Self::Symbol => "symbol",
            Self::Function => "function",
        }
    }

    /// Every kind, in encoding order.
    pub const ALL: [Self; 8] = [
        Self::Undefined,
        Self::Object,
        Self::Boolean,
        Self::Number,
        Self::BigInt,
        Self::String,
        Self::Symbol,
        Self::Function,
    ];
}

/// The [`Op::TestTypeOf`] immediate: a [`TypeOfKind`] and whether the result
/// is negated (`!==` / `!=`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TypeOfTest {
    /// Kind the operand's `typeof` is compared with.
    pub kind: TypeOfKind,
    /// `true` for `!==` / `!=`.
    pub negate: bool,
}

impl TypeOfTest {
    const NEGATE_BIT: i32 = 1 << 8;

    /// The immediate operand word.
    #[must_use]
    pub const fn encode(self) -> i32 {
        (self.kind as i32) | if self.negate { Self::NEGATE_BIT } else { 0 }
    }

    /// Decode an immediate operand word.
    #[must_use]
    pub fn decode(word: i32) -> Option<Self> {
        let kind = *TypeOfKind::ALL.get(usize::try_from(word & 0xff).ok()?)?;
        if word & !(0xff | Self::NEGATE_BIT) != 0 {
            return None;
        }
        Some(Self {
            kind,
            negate: word & Self::NEGATE_BIT != 0,
        })
    }
}

#[cfg(test)]
#[path = "retained_bytes_tests.rs"]
mod retained_bytes_tests;
