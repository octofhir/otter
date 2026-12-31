//! Math intrinsic identities shared by the VM and code generators.
//!
//! # Contents
//! - Scalar Math widths and argument consumption.
//!
//! # Invariants
//! - Producers and consumers of encoded method ids must agree on discriminants.
//! - Native namespace registration alone requires no bytecode identity.
//!
//! # See also
//! - [crate::Op] for operations exposed to bytecode.

macro_rules! method_id_enum {
    (
        $(#[$meta:meta])*
        $name:ident {
            $( $variant:ident = $disc:expr => $str:expr, )+
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[allow(missing_docs)]
        #[repr(u32)]
        pub enum $name {
            $( $variant = $disc, )+
        }

        #[allow(clippy::should_implement_trait)]
        impl $name {
            /// Map a JS-visible method name to its typed id at
            /// compile time. Returns `None` for unknown names so
            /// the compiler can either reject or fall through.
            #[must_use]
            pub fn from_str(name: &str) -> Option<Self> {
                match name {
                    $( $str => Some(Self::$variant), )+
                    _ => None,
                }
            }

            /// Decode a discriminant produced by [`as_u32`](Self::as_u32).
            #[must_use]
            pub fn from_u32(value: u32) -> Option<Self> {
                match value {
                    $( $disc => Some(Self::$variant), )+
                    _ => None,
                }
            }

            /// Encode as the `u32` carried by `Operand::ConstIndex`.
            #[must_use]
            #[inline]
            pub fn as_u32(self) -> u32 {
                self as u32
            }

            /// JS-visible method name (for diagnostics).
            #[must_use]
            pub fn name(self) -> &'static str {
                match self {
                    $( Self::$variant => $str, )+
                }
            }
        }
    };
}

method_id_enum! {
    /// Typed dispatch key for the `Math` namespace's pure numeric methods.
    /// The compiler emits no dedicated opcode for them — calls flow through
    /// ordinary method dispatch — but the VM-side implementations key off this
    /// enum to keep one switch per method instead of a string compare.
    /// Namespace constants (`PI`, `E`, …) use ordinary property lookup.
    MathMethod {
        Abs = 0 => "abs",
        Acos = 1 => "acos",
        Acosh = 2 => "acosh",
        Asin = 3 => "asin",
        Asinh = 4 => "asinh",
        Atan = 5 => "atan",
        Atan2 = 6 => "atan2",
        Atanh = 7 => "atanh",
        Cbrt = 8 => "cbrt",
        Ceil = 9 => "ceil",
        Clz32 = 10 => "clz32",
        Cos = 11 => "cos",
        Cosh = 12 => "cosh",
        Exp = 13 => "exp",
        Expm1 = 14 => "expm1",
        Floor = 15 => "floor",
        Fround = 16 => "fround",
        Hypot = 17 => "hypot",
        Imul = 18 => "imul",
        Log = 19 => "log",
        Log10 = 20 => "log10",
        Log1p = 21 => "log1p",
        Log2 = 22 => "log2",
        Max = 23 => "max",
        Min = 24 => "min",
        Pow = 25 => "pow",
        Random = 26 => "random",
        Round = 27 => "round",
        Sign = 28 => "sign",
        Sin = 29 => "sin",
        Sinh = 30 => "sinh",
        Sqrt = 31 => "sqrt",
        Tan = 32 => "tan",
        Tanh = 33 => "tanh",
        Trunc = 34 => "trunc",
        F16round = 35 => "f16round",
    }
}

impl MathMethod {
    /// Number of operands in a numeric operation. Variadic methods have a
    /// two-operand form. The stateful random generator has no scalar entry.
    #[must_use]
    pub const fn scalar_arity(self) -> usize {
        use MathMethod::*;
        match self {
            Random => 0,
            Atan2 | Pow | Imul | Max | Min | Hypot => 2,
            Abs | Acos | Acosh | Asin | Asinh | Atan | Atanh | Cbrt | Ceil | Clz32 | Cos | Cosh
            | Exp | Expm1 | Floor | F16round | Fround | Log | Log10 | Log1p | Log2 | Round
            | Sign | Sin | Sinh | Sqrt | Tan | Tanh | Trunc => 1,
        }
    }

    /// Fixed-arity methods ignore trailing arguments before any coercion.
    #[must_use]
    pub const fn variadic(self) -> bool {
        matches!(self, Self::Min | Self::Max | Self::Hypot)
    }
}
