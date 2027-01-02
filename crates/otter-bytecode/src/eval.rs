//! Dynamic compilation goals and the direct eval instruction operand.
//!
//! # Contents
//! - [SuperBinding] identifies the lexical home and constructor capability.
//! - [EvalFlags] carries the syntax permissions established by the caller.
//! - [EvalGoal] distinguishes lexical eval, global eval and script execution.
//! - [DynamicFunctionKind] selects the constructor grammar.
//!
//! # Invariants
//! Only direct eval borrows a caller chain. No GC
//! value crosses this interface.
//!
//! # See also
//! - [crate::Op::Eval]
//! - [crate::EvalCallerChain]

use crate::EvalCallerChain;

/// Lexical binding inherited by arrows and direct eval. The two-bit
/// representation is shared by the compiler and the eval instruction.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum SuperBinding {
    /// Ordinary function or global code.
    #[default]
    None = 0,
    /// Object method, instance member or base constructor.
    Instance = 1,
    /// Static method, field initializer or block.
    Static = 2,
    /// Instance home with permission to call super().
    Derived = 3,
}

impl SuperBinding {
    pub(crate) const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::None),
            1 => Some(Self::Instance),
            2 => Some(Self::Static),
            3 => Some(Self::Derived),
            _ => None,
        }
    }

    /// Whether this code can access a super property.
    #[must_use]
    pub const fn allows_property(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Whether this code can initialize a derived receiver with super().
    #[must_use]
    pub const fn allows_call(self) -> bool {
        matches!(self, Self::Derived)
    }
}

/// §19.2.1.1 early-error facts encoded in the direct eval instruction.
#[derive(Debug, Default, Clone, Copy)]
pub struct EvalFlags {
    /// The caller's parameter initializer binds arguments.
    pub forbid_var_arguments: bool,
    /// The caller supplies a new.target binding.
    pub new_target_allowed: bool,
    /// Field initializers suppress new.target and forbid arguments.
    pub in_class_field_initializer: bool,
    /// The caller supplies the exact lexical binding, including the static side.
    pub super_binding: SuperBinding,
}

impl EvalFlags {
    /// Encode the instruction immediate.
    #[must_use]
    pub const fn bits(self) -> i32 {
        self.forbid_var_arguments as i32
            | ((self.new_target_allowed as i32) << 2)
            | ((self.in_class_field_initializer as i32) << 3)
            | ((self.super_binding as i32) << 4)
    }

    /// Read the instruction immediate.
    #[must_use]
    pub const fn from_bits(bits: i32) -> Self {
        Self {
            forbid_var_arguments: bits & 1 != 0,
            new_target_allowed: bits & 4 != 0,
            in_class_field_initializer: bits & 8 != 0,
            super_binding: SuperBinding::from_tag(((bits >> 4) & 3) as u8)
                .expect("two-bit super binding"),
        }
    }
}

/// The lexical input to eval-goal lowering.
#[derive(Debug, Clone, Copy)]
pub enum EvalGoal<'a> {
    /// ScriptEvaluation of a host-supplied JavaScript string.
    Script,
    /// Global eval code.
    Indirect,
    /// Eval code that closes over the innermost context of its caller.
    Direct {
        /// Active lexical scopes and variable environment.
        caller: &'a EvalCallerChain,
        /// Strictness inherited from the calling function.
        strict: bool,
        /// Permissions of the syntactic call site.
        flags: EvalFlags,
    },
}

impl EvalGoal<'_> {
    /// Global code has none of the special permissions of a direct caller.
    #[must_use]
    pub fn flags(self) -> EvalFlags {
        match self {
            Self::Direct { flags, .. } => flags,
            _ => EvalFlags::default(),
        }
    }
}

/// §20.2.1.1.1 CreateDynamicFunction `kind` parameter: which function
/// goal symbol the synthesised source compiles under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DynamicFunctionKind {
    /// `Function(...)` — `normal`.
    Normal,
    /// `%GeneratorFunction%(...)` — `generator`.
    Generator,
    /// `%AsyncFunction%(...)` — `async`.
    Async,
    /// `%AsyncGeneratorFunction%(...)` — `async-generator`.
    AsyncGenerator,
}
