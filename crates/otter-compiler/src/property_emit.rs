//! Bytecode emission for evaluated member references.
//!
//! # Contents
//! - [MemberReference] is an ordinary object, a super pair or a private access.
//! - [MemberKey] retains a constant name or an evaluated key register.
//!
//! # Invariants
//! - A super reference's second register supplies the lexical call receiver.
//! - GetValue and PutValue consume the exact same base and key operands.
//! - Computed references defer coercion to each access. Definitions and
//!   patterns pass an already canonicalized key.
//!
//! # See also
//! [crate::expr::member] evaluates references. [crate::property_key] prepares
//! property names for class and object definitions and pattern extraction.

use crate::*;
use Operand::{ConstIndex as K, Register as R};

#[derive(Clone, Copy)]
pub(crate) enum MemberKey {
    Named(u32),
    Computed(u16),
}

impl MemberKey {
    fn operand(self) -> Operand {
        match self {
            Self::Named(index) => K(index),
            Self::Computed(reg) => R(reg),
        }
    }
    fn select(self, named: Op, computed: Op) -> Op {
        match self {
            Self::Named(_) => named,
            Self::Computed(_) => computed,
        }
    }
}

pub(crate) enum MemberReference {
    Public(u16, MemberKey),
    Super(u16, MemberKey),
    Private(u16, u16),
}

impl MemberReference {
    pub(crate) fn is_named_property(&self) -> bool {
        matches!(self, Self::Public(_, MemberKey::Named(_)))
    }

    /// Return the receiver for calls, including tagged templates.
    pub(crate) fn load(&self, cx: &mut FunctionContext, dst: u16, span: (u32, u32)) -> u16 {
        let (op, base, key, receiver) = match *self {
            Self::Public(base, key) => (
                key.select(Op::LoadProperty, Op::LoadElement),
                base,
                key.operand(),
                base,
            ),
            Self::Super(pair, key) => (
                key.select(Op::LoadSuperProperty, Op::LoadSuperElement),
                pair,
                key.operand(),
                pair.saturating_add(1),
            ),
            Self::Private(base, key) => (Op::PrivateGet, base, R(key), base),
        };
        cx.emit(op, [R(dst), R(base), key], span);
        receiver
    }

    pub(crate) fn store(self, cx: &mut FunctionContext, value: u16, span: (u32, u32)) {
        let strict = cx.strict_class_parts;
        let (op, base, key) = match self {
            Self::Public(base, MemberKey::Named(name)) => {
                let scratch = cx.alloc_scratch();
                let op = if strict {
                    Op::StorePropertyStrict
                } else {
                    Op::StoreProperty
                };
                cx.emit(op, [R(base), K(name), R(value), R(scratch)], span);
                return;
            }
            Self::Public(base, MemberKey::Computed(reg)) => (
                if strict {
                    Op::StoreElementStrict
                } else {
                    Op::StoreElement
                },
                base,
                R(reg),
            ),
            Self::Super(pair, key) => (
                key.select(Op::SetSuperProperty, Op::SetSuperElement),
                pair,
                key.operand(),
            ),
            Self::Private(base, key) => (Op::PrivateSet, base, R(key)),
        };
        cx.emit(op, [R(base), key, R(value)], span);
    }

    pub(crate) fn delete(
        self,
        cx: &mut FunctionContext,
        dst: u16,
        span: (u32, u32),
    ) -> Result<(), CompileError> {
        match self {
            Self::Public(base, key) => cx.emit(
                key.select(Op::DeleteProperty, Op::DeleteElement),
                [R(dst), R(base), key.operand()],
                span,
            ),
            Self::Super(..) => {
                cx.emit_throw_error(
                    otter_bytecode::ErrorKind::ReferenceError,
                    "Cannot delete a super property",
                    span,
                );
            }
            Self::Private(..) => {
                return Err(CompileError::Unsupported {
                    node: "delete private field".into(),
                    span,
                });
            }
        }
        Ok(())
    }
}

impl FunctionContext {
    pub(crate) fn emit_load_property(&mut self, dst: u16, base: u16, name: &str, span: (u32, u32)) {
        let key = MemberKey::Named(self.intern_string_constant(name));
        MemberReference::Public(base, key).load(self, dst, span);
    }
    pub(crate) fn emit_store_property(
        &mut self,
        base: u16,
        name: &str,
        src: u16,
        span: (u32, u32),
    ) {
        let key = MemberKey::Named(self.intern_string_constant(name));
        MemberReference::Public(base, key).store(self, src, span);
    }
}
