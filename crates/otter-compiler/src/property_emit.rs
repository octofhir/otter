//! Bytecode operations on a resolved property reference.
//!
//! # Contents
//! - [MemberReference] retains a base and a named, computed or private key.
//! - [FunctionContext] interns property names used by compiler-generated code.
//!
//! # Invariants
//! - This module only consumes registers and constant indices. It never
//!   evaluates an AST expression or performs an extra property lookup.
//! - Class code may require strict stores inside a sloppy function.
//!
//! # See also
//! - [crate::expr::member] prepares source references.
//! - [crate::binding_emit] resolves environment records.

use crate::*;

pub(crate) enum MemberReference {
    Named(u16, u32),
    Computed(u16, u16),
    Private(u16, u16),
}

impl MemberReference {
    /// Return the receiver for calls, including calls via tagged templates.
    pub(crate) fn load(&self, cx: &mut FunctionContext, dst: u16, span: (u32, u32)) -> u16 {
        let (op, base, key) = match *self {
            Self::Named(base, name) => (Op::LoadProperty, base, Operand::ConstIndex(name)),
            Self::Computed(base, key) => (Op::LoadElement, base, Operand::Register(key)),
            Self::Private(base, key) => (Op::PrivateGet, base, Operand::Register(key)),
        };
        cx.emit(
            op,
            [Operand::Register(dst), Operand::Register(base), key],
            span,
        );
        base
    }

    pub(crate) fn store(self, cx: &mut FunctionContext, value: u16, span: (u32, u32)) {
        let strict = cx.strict_class_parts;
        match self {
            Self::Named(base, name) => {
                let scratch = cx.alloc_scratch();
                let op = if strict {
                    Op::StorePropertyStrict
                } else {
                    Op::StoreProperty
                };
                cx.emit(
                    op,
                    [
                        Operand::Register(base),
                        Operand::ConstIndex(name),
                        Operand::Register(value),
                        Operand::Register(scratch),
                    ],
                    span,
                );
            }
            Self::Computed(base, key) => {
                let op = if strict {
                    Op::StoreElementStrict
                } else {
                    Op::StoreElement
                };
                cx.emit(
                    op,
                    [
                        Operand::Register(base),
                        Operand::Register(key),
                        Operand::Register(value),
                    ],
                    span,
                );
            }
            Self::Private(base, key) => {
                cx.emit(
                    Op::PrivateSet,
                    [
                        Operand::Register(base),
                        Operand::Register(key),
                        Operand::Register(value),
                    ],
                    span,
                );
            }
        }
    }

    pub(crate) fn delete(
        self,
        cx: &mut FunctionContext,
        dst: u16,
        span: (u32, u32),
    ) -> Result<(), CompileError> {
        let (op, base, key) = match self {
            Self::Named(base, name) => (Op::DeleteProperty, base, Operand::ConstIndex(name)),
            Self::Computed(base, key) => (Op::DeleteElement, base, Operand::Register(key)),
            Self::Private(..) => {
                return Err(CompileError::Unsupported {
                    node: "delete private field".into(),
                    span,
                });
            }
        };
        cx.emit(
            op,
            [Operand::Register(dst), Operand::Register(base), key],
            span,
        );
        Ok(())
    }
}

impl FunctionContext {
    pub(crate) fn emit_load_property(&mut self, dst: u16, base: u16, name: &str, span: (u32, u32)) {
        MemberReference::Named(base, self.intern_string_constant(name)).load(self, dst, span);
    }

    pub(crate) fn emit_store_property(
        &mut self,
        base: u16,
        name: &str,
        src: u16,
        span: (u32, u32),
    ) {
        MemberReference::Named(base, self.intern_string_constant(name)).store(self, src, span);
    }
}
