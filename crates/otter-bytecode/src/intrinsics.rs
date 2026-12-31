//! Fixed language identities shared by lowering, verification and execution.
//!
//! # Contents
//! - [`ToPrimitiveHint`] specifies the preferred type for object conversion.
//! - [`ErrorKind`] indexes intrinsic error prototypes.
//! - [`WellKnown`] indexes per-isolate symbol singletons.
//!
//! # Invariants
//! These are unsigned indices into closed sets. They never name module
//! constants and linking cannot relocate them. The verifier rejects invalid
//! indices. Only JS-visible strings use the names of these identities.
//!
//! # See also
//! - [`crate::opcode_schema::ImmediateDomain`] checks operand domains.
//! - [`crate::disasm`] renders the names without looking up a module.

use crate::Operand;

/// Preferred primitive type passed to ECMA-262 §7.1.1 `ToPrimitive`.
///
/// - [`Self::Default`] — the abstract operation infers a kind from
///   the receiver. Plain objects act as `Number`; `Date` instances
///   interpret the default hint as `String`.
/// - [`Self::Number`] — used by unary `+`, arithmetic, comparisons.
/// - [`Self::String`] — used by `String(x)`, `${x}` interpolation,
///   property keys.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-toprimitive>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ToPrimitiveHint {
    /// Caller passes `"default"`. The abstract operation defaults
    /// to `"number"` for plain objects.
    Default,
    /// Caller passes `"number"`. Drives `valueOf` first, then
    /// `toString`.
    Number,
    /// Caller passes `"string"`. Drives `toString` first, then
    /// `valueOf`.
    String,
}

impl ToPrimitiveHint {
    /// String token the hint is passed to user code as.
    ///
    /// Per §7.1.1 step 4, `[Symbol.toPrimitive]` receives one of
    /// `"default"`, `"number"`, or `"string"` as its sole argument.
    #[must_use]
    pub const fn as_token(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Number => "number",
            Self::String => "string",
        }
    }

    /// Decode the preferred type, independently of the module's constants.
    pub const fn from_index(index: u32) -> Option<Self> {
        match index {
            x if x == Self::Default as u32 => Some(Self::Default),
            x if x == Self::Number as u32 => Some(Self::Number),
            x if x == Self::String as u32 => Some(Self::String),
            _ => None,
        }
    }

    /// Encode the preferred type for ToPrimitive.
    pub const fn operand(self) -> Operand {
        Operand::ConstIndex(self as u32)
    }
}

/// A canonical ECMAScript or WebAssembly native error class.
///
/// `Error` is the base; every other intrinsic class derives from it both
/// structurally (their prototype chains pass through
/// `Error.prototype`) and behaviourally (they all share
/// `Error.prototype.toString`).
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-error-objects>
/// - <https://tc39.es/ecma262/#sec-native-error-types-used-in-this-standard>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[repr(u8)]
pub enum ErrorKind {
    /// `Error` — root of the hierarchy. §20.5.1.
    Error,
    /// `TypeError` — operand has the wrong type for an operation.
    /// §20.5.5.5.
    TypeError,
    /// `RangeError` — value is outside the allowed range. §20.5.5.2.
    RangeError,
    /// `SyntaxError` — parse failure for `eval` / regex /
    /// JSON-parse / template-tag input. §20.5.5.3.
    SyntaxError,
    /// `ReferenceError` — read of a non-existent binding /
    /// temporal-dead-zone access. §20.5.5.4.
    ReferenceError,
    /// `URIError` — `decodeURI` / `encodeURI` malformed input.
    /// §20.5.5.6.
    URIError,
    /// `EvalError` — historically `eval` errors; the spec keeps the
    /// constructor as a no-op subclass for backward compatibility.
    /// §20.5.5.1.
    EvalError,
    /// `AggregateError` — wraps a collection of errors per ECMA-262
    /// §20.5.7. Produced by [`Promise.any`](https://tc39.es/ecma262/#sec-promise.any)
    /// when every input rejects, and exposed for direct
    /// construction.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-aggregate-error-objects>
    AggregateError,
    /// `WebAssembly.CompileError` — module validation or compilation failure.
    WasmCompileError,
    /// `WebAssembly.LinkError` — import or instantiation linking failure.
    WasmLinkError,
    /// `WebAssembly.RuntimeError` — an actual WebAssembly runtime trap.
    WasmRuntimeError,
}

impl ErrorKind {
    /// Spec-canonical class name.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-error.prototype.name>
    #[must_use]
    pub const fn class_name(self) -> &'static str {
        match self {
            Self::Error => "Error",
            Self::TypeError => "TypeError",
            Self::RangeError => "RangeError",
            Self::SyntaxError => "SyntaxError",
            Self::ReferenceError => "ReferenceError",
            Self::URIError => "URIError",
            Self::EvalError => "EvalError",
            Self::AggregateError => "AggregateError",
            Self::WasmCompileError => "CompileError",
            Self::WasmLinkError => "LinkError",
            Self::WasmRuntimeError => "RuntimeError",
        }
    }

    /// Resolve a JS error class during structured cloning. WebAssembly
    /// names belong to their own namespace.
    pub fn from_class_name(name: &str) -> Option<Self> {
        Self::all()[..Self::WasmCompileError as usize]
            .iter()
            .copied()
            .find(|kind| kind.class_name() == name)
    }

    /// Only ECMAScript intrinsic classes are legal NewError operands.
    pub const fn from_index(index: u32) -> Option<Self> {
        if index < Self::WasmCompileError as u32 {
            Some(Self::all()[index as usize])
        } else {
            None
        }
    }

    /// The message is a separate register and can still require coercion.
    pub const fn operand(self) -> Operand {
        assert!((self as u32) < Self::WasmCompileError as u32);
        Operand::ConstIndex(self as u32)
    }

    /// Iterator over every variant in declaration order. Stable
    /// for the lifetime of the crate so registry construction
    /// stays deterministic.
    pub const fn all() -> &'static [Self] {
        &[
            Self::Error,
            Self::TypeError,
            Self::RangeError,
            Self::SyntaxError,
            Self::ReferenceError,
            Self::URIError,
            Self::EvalError,
            Self::AggregateError,
            Self::WasmCompileError,
            Self::WasmLinkError,
            Self::WasmRuntimeError,
        ]
    }
}

/// Tag enumerating every well-known symbol the spec defines
/// (ECMA-262 §6.1.5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum WellKnown {
    /// `@@asyncDispose` — async explicit-resource-management hook
    /// (`await using`). Spec §6.1.5.1.
    AsyncDispose,
    /// `@@asyncIterator` — iterator factory for `for await … of`.
    /// Spec §27.1.2.1.
    AsyncIterator,
    /// `@@dispose` — explicit-resource-management hook (`using`).
    /// Spec §6.1.5.1.
    Dispose,
    /// `@@hasInstance` — `instanceof` override. Spec §22.2.1.2.
    HasInstance,
    /// `@@isConcatSpreadable` — `Array.prototype.concat` spread
    /// switch. Spec §23.1.1.5.
    IsConcatSpreadable,
    /// `@@iterator` — iterator factory for `for…of`, spread,
    /// destructuring. Spec §22.1.1.
    Iterator,
    /// `@@match` — `String.prototype.match` regex hook. Spec §22.1.3.
    Match,
    /// `@@matchAll` — `String.prototype.matchAll`. Spec §22.1.4.
    MatchAll,
    /// `@@replace` — `String.prototype.replace`. Spec §22.1.5.
    Replace,
    /// `@@search` — `String.prototype.search`. Spec §22.1.6.
    Search,
    /// `@@species` — subclass-aware constructor. Spec §22.1.7.
    Species,
    /// `@@split` — `String.prototype.split`. Spec §22.1.8.
    Split,
    /// `@@toPrimitive` — `ToPrimitive` hook. Spec §22.1.9.
    ToPrimitive,
    /// `@@toStringTag` — `Object.prototype.toString` tag.
    /// Spec §22.1.10.
    ToStringTag,
    /// `@@unscopables` — `with`-statement exclusion list.
    /// Spec §22.1.11.
    Unscopables,
}

impl WellKnown {
    /// JS-visible name on the `Symbol` namespace (e.g. `"iterator"`
    /// for `Symbol.iterator`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        self.description_text().split_at("Symbol.".len()).1
    }

    /// Description string used by `Symbol.<name>.description`
    /// (e.g. `"Symbol.iterator"`). Spec §6.1.5.1 mandates this
    /// exact wording.
    #[must_use]
    pub const fn description_text(self) -> &'static str {
        match self {
            WellKnown::AsyncDispose => "Symbol.asyncDispose",
            WellKnown::AsyncIterator => "Symbol.asyncIterator",
            WellKnown::Dispose => "Symbol.dispose",
            WellKnown::HasInstance => "Symbol.hasInstance",
            WellKnown::IsConcatSpreadable => "Symbol.isConcatSpreadable",
            WellKnown::Iterator => "Symbol.iterator",
            WellKnown::Match => "Symbol.match",
            WellKnown::MatchAll => "Symbol.matchAll",
            WellKnown::Replace => "Symbol.replace",
            WellKnown::Search => "Symbol.search",
            WellKnown::Species => "Symbol.species",
            WellKnown::Split => "Symbol.split",
            WellKnown::ToPrimitive => "Symbol.toPrimitive",
            WellKnown::ToStringTag => "Symbol.toStringTag",
            WellKnown::Unscopables => "Symbol.unscopables",
        }
    }

    /// Decode the fixed singleton index used by SymbolLoad and symbol bodies.
    pub const fn from_index(index: u32) -> Option<Self> {
        if (index as usize) < Self::all().len() {
            Some(Self::all()[index as usize])
        } else {
            None
        }
    }

    /// Select this intrinsic without a string or a module relocation.
    pub const fn operand(self) -> Operand {
        Operand::ConstIndex(self as u32)
    }

    /// Every well-known tag in declaration order. Used by the
    /// per-isolate symbol table builder.
    #[must_use]
    pub const fn all() -> &'static [WellKnown] {
        &[
            WellKnown::AsyncDispose,
            WellKnown::AsyncIterator,
            WellKnown::Dispose,
            WellKnown::HasInstance,
            WellKnown::IsConcatSpreadable,
            WellKnown::Iterator,
            WellKnown::Match,
            WellKnown::MatchAll,
            WellKnown::Replace,
            WellKnown::Search,
            WellKnown::Species,
            WellKnown::Split,
            WellKnown::ToPrimitive,
            WellKnown::ToStringTag,
            WellKnown::Unscopables,
        ]
    }
}
