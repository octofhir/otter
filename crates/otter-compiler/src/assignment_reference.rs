//! Prepared identifier references shared by assignment forms.
//!
//! # Contents
//! - With/eval reference acquisition and strict global existence proofs.
//! - Reads through the selected reference for compound/logical assignment.
//! - PutValue through the selected reference after value evaluation.
//!
//! # Invariants
//! Reference selection precedes every intervening extraction or default
//! initializer. Canonical compiler registers retain selected object/environment
//! bases across effects and GC. Static lexical stores keep their TDZ and
//! immutable checks; declarations initialize through a separate owner.
//! A strict global existence proof is captured only on the selected global
//! fallback; with or eval-extension hits do not consult the ambient global.
//!
//! # See also
//! - `assignment` owns AST evaluation order and member targets.
//! - `binding_emit` owns static/eval binding bytecode.
//! - `with_statement` owns object environment record operations.

use crate::compiler::NameRef;

use crate::{CompileError, Compiler, Op, Operand};

/// A resolved identifier reference retained across value evaluation.
pub(crate) struct PreparedIdentifierTarget {
    pub(crate) name: String,
    pub(crate) reference: NameRef,
    pub(crate) with_ref: Option<u16>,
    eval_ref: Option<u16>,
    global: GlobalStore,
}

enum GlobalStore {
    Ordinary,
    Checked(u16),
    DeclaredVar,
    Import(crate::ImportBinding),
}

#[derive(Clone, Copy)]
pub(crate) enum IdentifierUse {
    Assignment,
    ReadModifyWrite,
    Var,
}

pub(crate) fn prepare_identifier_target(
    cx: &mut Compiler,
    name: String,
    usage: IdentifierUse,
    span: (u32, u32),
) -> Result<PreparedIdentifierTarget, CompileError> {
    let (reference, with_ref) = cx.resolve_identifier(&name, span)?;
    let eval_ref = cx.emit_resolve_ref(&name, &reference, span);
    let import = match reference {
        NameRef::Global(_) => cx.environment.and_then(|env| env.import(&name)),
        _ => None,
    };
    let global = if let Some(binding) = import {
        GlobalStore::Import(binding.clone())
    } else {
        match reference {
            NameRef::Binding(_) => GlobalStore::Ordinary,
            NameRef::Global(None)
                if matches!(usage, IdentifierUse::Var)
                    && cx.stack.len() == 1
                    && cx.script_global_vars.contains(&name) =>
            {
                GlobalStore::DeclaredVar
            }
            NameRef::Global(_) if matches!(usage, IdentifierUse::Assignment) && cx.is_strict => {
                let exists = cx.alloc_scratch();
                let mut selected_environment = Vec::new();
                if with_ref.is_some() || eval_ref.is_some() {
                    cx.emit_boolean(exists, false, span);
                }
                for base in [with_ref, eval_ref].into_iter().flatten() {
                    let fallback = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(base), span);
                    selected_environment.push(cx.emit_branch_placeholder(Op::Jump, None, span));
                    cx.patch_branch_to_here(fallback);
                }
                let name_idx = cx.intern_string_constant(&name);
                cx.emit(
                    Op::GlobalBindingExists,
                    [Operand::Register(exists), Operand::ConstIndex(name_idx)],
                    span,
                );
                for selected in selected_environment {
                    cx.patch_branch_to_here(selected);
                }
                GlobalStore::Checked(exists)
            }
            _ => GlobalStore::Ordinary,
        }
    };
    Ok(PreparedIdentifierTarget {
        name,
        reference,
        with_ref,
        eval_ref,
        global,
    })
}

pub(crate) fn store_prepared_identifier(
    cx: &mut Compiler,
    target: PreparedIdentifierTarget,
    value: u16,
    span: (u32, u32),
) {
    let mut with_store_done = None;
    if let Some(object) = target.with_ref {
        let fallback = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(object), span);
        crate::with_statement::emit_with_set_mutable_binding(cx, object, &target.name, value, span);
        with_store_done = Some(cx.emit_branch_placeholder(Op::Jump, None, span));
        cx.patch_branch_to_here(fallback);
    }
    match target.global {
        GlobalStore::Import(_) => {
            cx.emit_throw_error(
                otter_bytecode::ErrorKind::TypeError,
                &format!("Assignment to constant variable '{}'.", target.name),
                span,
            );
        }
        GlobalStore::DeclaredVar => {
            let name = cx.intern_string_constant(&target.name);
            cx.emit(
                Op::DefineGlobalVar,
                [Operand::ConstIndex(name), Operand::Register(value)],
                span,
            );
        }
        GlobalStore::Checked(exists) => {
            let mut extension_store_done = None;
            if let Some(ref_reg) = target.eval_ref {
                let global_fallback =
                    cx.emit_branch_placeholder(Op::JumpIfNullish, Some(ref_reg), span);
                cx.emit_store_ref(value, ref_reg, &target.name, &target.reference, span);
                extension_store_done = Some(cx.emit_branch_placeholder(Op::Jump, None, span));
                cx.patch_branch_to_here(global_fallback);
            }
            let name_idx = cx.intern_string_constant(&target.name);
            cx.emit(
                Op::StoreGlobalChecked,
                [
                    Operand::Register(value),
                    Operand::ConstIndex(name_idx),
                    Operand::Register(exists),
                ],
                span,
            );
            if let Some(done) = extension_store_done {
                cx.patch_branch_to_here(done);
            }
        }
        GlobalStore::Ordinary => {
            if let Some(ref_reg) = target.eval_ref {
                cx.emit_store_ref(value, ref_reg, &target.name, &target.reference, span);
            } else {
                cx.emit_name_assign(value, &target.name, &target.reference, span);
            }
            cx.emit_assignment_mirror(&target.name, &target.reference, value, span);
        }
    }
    if let Some(done) = with_store_done {
        cx.patch_branch_to_here(done);
    }
}

pub(crate) fn load_prepared_identifier(
    cx: &mut Compiler,
    target: &PreparedIdentifierTarget,
    dst: u16,
    span: (u32, u32),
) {
    let mut with_done = None;
    if let Some(object) = target.with_ref {
        let fallback = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(object), span);
        crate::with_statement::emit_with_get_binding_value(cx, dst, object, &target.name, span);
        with_done = Some(cx.emit_branch_placeholder(Op::Jump, None, span));
        cx.patch_branch_to_here(fallback);
    }
    if let GlobalStore::Import(binding) = &target.global {
        crate::expr::identifier::emit_import_read(cx, dst, binding, span);
    } else {
        cx.emit_name_load(dst, &target.name, &target.reference, false, span);
    }
    if let Some(done) = with_done {
        cx.patch_branch_to_here(done);
    }
}
