#![forbid(unsafe_code)]

//! Otter foundation bytecode: container, opcode set, encoding, and dumps.
//!
//! This crate is the single source of truth for the new engine's
//! bytecode shape. It is consumed by `otter-compiler` (writers) and
//! `otter-vm` (readers / executors). It does **not** execute anything.
//!
//! # Contents
//! - [`ArgumentReadSource`] — proofs for local reads of an argument list.
//! - [`Op`] — canonical opcode enum and executable operand contracts.
//! - [`FunctionCode`] / [`WordInstruction`] — authoritative compiler/wire
//!   wordcode and schema-driven operand access.
//! - [`Instruction`] — logical instructions for constructing fixtures.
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
//! - Fixture [`Instruction`] values and byte PCs never enter the hot execution
//!   representation.
//! - Compiler output is verified once at final VM admission; decoded cache
//!   artifacts retain the same proof through translation into VM execution
//!   records.
//! - Mnemonics are `SCREAMING_SNAKE_CASE` and match the strings the
//!   disassembler emits.
//! - [`opcode_schema`] declares [`Op`], wire bytes, mnemonics and operand layouts
//!   together. Wordcode and compiled calls share this instruction identity.
//! - Bindings live in registers or in context slots. A context slot is named
//!   by a register holding a context plus a [`ContextCoord`] hop count and
//!   slot; no instruction reads a register it does not name as an operand.
//! - Scope descriptors own their slot names, so a context's names stay
//!   valid after its chunk's constant pool is gone.
//!
//! # See also
//! - [Frontend and compilation](../../../docs/book/src/engine/frontend.md)

mod argument_reads;
pub use argument_reads::ArgumentReadSource;
pub mod binary;
pub mod commonjs;
pub mod constructor;
pub mod disasm;
pub mod dump;
pub mod encoding;
mod eval;
mod intrinsics;
pub use eval::{EvalFlags, EvalGoal, SuperBinding};
pub use intrinsics::{ErrorKind, ToPrimitiveHint, WellKnown};
pub mod method_id;
pub mod opcode_schema;
mod relocation;
mod retained_bytes;
pub use relocation::BytecodeRebaseError;
pub use retained_bytes::ModuleBytes;
pub mod scalar_semantics;
mod shared_scope;
pub use shared_scope::{CONTEXT_EXTENSION_BIT, SharedScope};
pub mod span_table;
pub mod verifier;
pub mod wordcode;

pub use opcode_schema::{
    BindingStoreFallback, ContextCoord, IteratorCloseMode, LookupGlobalMode, LookupRefTarget,
    MemberDefinition, MemberKind, NamespaceMode, Op, PrimitiveLiteral, StoreRefMode,
};
pub use span_table::{SpanIter, SpanTable};
pub use verifier::{
    BytecodeConstantKind, BytecodeVerifyError, ScopeDescriptorDefect, VerifiedBytecodeModule,
    VerifiedFunction, verify_module, verify_module_at_base,
};

pub use wordcode::{
    FunctionCode, FunctionCodeBuilder, Instruction as WordInstruction,
    OperandView as WordOperandView,
};

use serde::{Deserialize, Serialize};

/// One logical instruction for building bytecode fixtures.
/// Production modules use [`FunctionCode`] throughout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instruction {
    /// Source instruction position supplied by the fixture.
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
    /// Unsigned index or count. The operand schema identifies relocatable
    /// module references and closed intrinsic domains.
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

/// UTF-8 metadata stored inline through one String-sized record.
pub use compact_str::CompactString;

/// Only spilled metadata owns a second allocation.
#[must_use]
pub fn text_heap_bytes(text: &CompactString) -> u64 {
    if text.is_heap_allocated() {
        text.capacity() as u64
    } else {
        0
    }
}

/// One compiled function.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Function {
    /// Index into `BytecodeModule::functions`.
    pub id: u32,
    /// Display name; falls back to `<main>` for the script entry.
    pub name: CompactString,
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
    /// Arguments object shape requested by the compiler for this
    /// function. Strict functions, arrows, and non-simple parameter
    /// lists stay unmapped. Sloppy functions with simple parameters
    /// and a body reference to `arguments` may use the mapped form.
    #[serde(default)]
    pub arguments_object_kind: ArgumentsObjectKind,
    /// The source-module URL this function belongs to (e.g.
    /// `"file:///path/to/other.ts"`), recorded by the linker
    /// during module-fragment merging. The runtime threads this
    /// onto each call-frame's `module_url` field so `Op::ImportNamespace`
    /// can resolve specifiers against the correct referrer.
    /// Empty string for non-module functions (e.g. the linker's
    /// synthesised `<entry>` driver) — those frames inherit their
    /// caller's URL or stay empty.
    #[serde(default)]
    pub module_url: CompactString,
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
    /// Skip receiver conversion only if the body never reads its frame
    /// receiver, snapshots it in an arrow or exposes it to direct eval.
    /// The verifier checks this declaration during operand validation.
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
    /// Strictly increasing PCs of arithmetic / comparison sites whose operands are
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
    /// Property sites in strictly increasing PC order whose receiver is a
    /// binding annotated with a locally declared TypeScript `class`.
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
    /// A method owns this binding. An arrow inherits its enclosing binding.
    pub super_binding: SuperBinding,
    /// A named function expression binds its own name.
    pub self_binding: bool,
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
        /// A direct eval in the arrow can use the enclosing new.target.
        new_target_allowed: bool,
        /// The arrow inherits the restrictions of a class initializer.
        in_field_initializer: bool,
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

/// Everything the body compile of one lazily compiled function needs.
#[derive(Debug, Clone, Copy)]
pub struct LazyCompileRequest<'a> {
    /// The whole source text of the module the function belongs to.
    pub source: &'a str,
    /// URL of that module.
    pub module_url: &'a str,
    /// The function's lazy record.
    pub function: &'a Function,
    /// The closure's context chain, innermost first.
    pub chain: &'a EvalCallerChain,
    /// The top-level facts of the function's module, when it has any.
    pub environment: Option<&'a LazyEnvironment>,
    /// Requests of this function's source module only, in source order.
    pub resolutions: &'a [ModuleResolution],
}

/// Compile-time facts of a module's top level that the body compile of a
/// lazily compiled function needs and its context chain does not carry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LazyEnvironment {
    /// URL of the source module these facts describe.
    pub module_url: String,
    /// ES-module import bindings in strictly increasing local name order.
    #[serde(default)]
    pub imports: Vec<(String, ImportBinding)>,
    /// A script's top-level lexical names (the global declarative record).
    #[serde(default)]
    pub script_lexicals: Vec<String>,
}

impl LazyEnvironment {
    /// Find the source binding before checking lexical shadowing.
    #[must_use]
    pub fn import(&self, local: &str) -> Option<&ImportBinding> {
        let index = self
            .imports
            .binary_search_by(|(name, _)| name.as_str().cmp(local))
            .ok()?;
        Some(&self.imports[index].1)
    }
}

/// Resolved import shared by initial lowering and lazy compilation.
/// The target URL already accounts for the request's import attributes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ImportBinding {
    /// Read a live export, including default and arbitrary string names.
    Named {
        /// Canonical module URL.
        target: String,
        /// Name in the exporting module.
        name: String,
    },
    /// Read the canonical namespace for this import phase.
    Namespace {
        /// Canonical module URL.
        target: String,
        /// Whether property access triggers evaluation.
        deferred: bool,
    },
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
    /// Static members and `super()` use the class constructor as their home.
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
    pub name: CompactString,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappedArgumentBinding {
    /// Argument object index, stored as a decimal string property at runtime.
    pub argument_index: u16,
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

/// Short names and literals use the space already required by a RegExp
/// constant. Longer strings retain only their own external buffer.
///
/// Constant-pool entry referenced by [`Operand::ConstIndex`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum Constant {
    /// String used by an operand that needs a name. The same constant
    /// can also supply a JavaScript string value.
    String {
        /// WTF-16 code units.
        utf16: smallvec::SmallVec<[u16; 16]>,
    },
    /// String used only as a JavaScript value. Linking needs no property atom.
    StringLiteral {
        /// Exact WTF-16 code units.
        utf16: smallvec::SmallVec<[u16; 16]>,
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

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Constant>() <= 56);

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
    /// module has no source. Embedded modules borrow their immutable image.
    #[serde(default)]
    pub function_source: Option<std::borrow::Cow<'static, str>>,
    /// Module-wide constant pool.
    #[serde(default)]
    pub constants: Vec<Constant>,
    /// Nonempty request lists in strictly increasing referrer order.
    /// Their source order is independent of initializer order.
    #[serde(default)]
    pub module_resolutions: Vec<ModuleRequests>,
    /// Module initializers in dependency order, empty for scripts.
    #[serde(default)]
    pub module_inits: Vec<ModuleInit>,
    /// Top-level facts the lazily compiled functions of each source module
    /// need, in strictly increasing URL order. Omit empty environments.
    #[serde(default)]
    pub lazy_environments: Vec<LazyEnvironment>,
}

/// Requests of one source, moved as a unit from its fragment into the graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleRequests {
    /// Canonical URL shared by all requests in this list.
    pub referrer: String,
    /// Source order is observable during module evaluation.
    pub edges: Vec<ModuleResolution>,
}

/// How a resolved request participates in graph evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModuleRequestKind {
    /// An ordinary static import or re-export.
    Eager,
    /// A static deferred namespace. Its async dependencies still run eagerly.
    Deferred,
    /// A literal dynamic import preloaded for lookup only.
    Dynamic,
}

/// One target within its referrer's request list.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModuleResolution {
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
    /// Static evaluation phase or dynamic preload.
    pub kind: ModuleRequestKind,
}

impl ModuleResolution {
    /// Look up the complete request within a single source's ordered list.
    #[must_use]
    pub fn target_for<'a>(
        edges: &'a [Self],
        specifier: &str,
        attr_type: Option<&str>,
    ) -> Option<&'a str> {
        edges
            .iter()
            .find(|edge| edge.specifier == specifier && edge.attr_type.as_deref() == attr_type)
            .map(|edge| edge.target.as_str())
    }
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
    /// Facts for first-call compilation. A standalone script may acquire
    /// its execution URL after compilation. A linked graph requires an exact
    /// source match even if only one module has imports.
    #[must_use]
    pub fn lazy_environment_for(&self, url: &str) -> Option<&LazyEnvironment> {
        if self.module_inits.is_empty()
            && let [only] = self.lazy_environments.as_slice()
        {
            return Some(only);
        }
        let index = self
            .lazy_environments
            .binary_search_by(|env| env.module_url.as_str().cmp(url))
            .ok()?;
        Some(&self.lazy_environments[index])
    }

    /// Position of a source's requests in this immutable linked module.
    /// Request groups are sorted by URL independently of initializer order.
    #[must_use]
    pub fn request_index(&self, referrer: &str) -> Option<usize> {
        self.module_resolutions
            .binary_search_by(|group| group.referrer.as_str().cmp(referrer))
            .ok()
    }

    /// Only the owning source's edges, without scanning unrelated requests.
    #[must_use]
    pub fn resolutions_for(&self, referrer: &str) -> &[ModuleResolution] {
        match self.request_index(referrer) {
            Some(index) => &self.module_resolutions[index].edges,
            None => &[],
        }
    }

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
}

impl Function {
    /// Register-window width: parameters, then locals, then scratch. `None`
    /// when it exceeds the `u16` frame header; module admission rejects that,
    /// so an admitted function always has one.
    #[must_use]
    pub fn register_count(&self) -> Option<u16> {
        self.param_count
            .checked_add(self.locals)?
            .checked_add(self.scratch)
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
